//! Uptime monitor: checks sites and ports on a schedule, keeps history, sends alerts.

mod chart;
mod pages;
mod probe;
#[cfg(test)]
mod tests;

pub use pages::MENU;

use crate::auth::{Role, User};
use crate::config::Config;
use crate::db::{require, Reader, Writer};
use crate::error::{AppError, Result};
use crate::jobs::{Claim, Jobs};
use crate::clock::duration;
use crate::input::check_url;
use crate::{alerts, now_ms, App};
use std::sync::Arc;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use probe::Outcome;
use redb::{ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;

const MONITORS: &str = "uptime_monitors";
const STATES: &str = "uptime_states";
const INCIDENTS: &str = "uptime_incidents";
/// (monitor, time) -> (result, response time)
const CHECKS: TableDefinition<(u64, u64), (u8, u32)> = TableDefinition::new("uptime_checks");
/// (monitor, day) -> (up, total), so long ranges don't re-read every check.
const DAILY: TableDefinition<(u64, u64), (u32, u32)> = TableDefinition::new("uptime_daily");

const DOWN: u8 = 0;
const UP: u8 = 1;
/// Failed, but still within the allowed retries. Not counted as downtime.
const RETRY: u8 = 2;

const DAY_MS: u64 = 86_400_000;
const RETRY_SECS: u64 = 20;
const RECENT_BARS: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Http,
    Tcp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Monitor {
    pub id: u64,
    /// Goes up on every edit, so a check started before the edit is ignored.
    revision: u64,
    pub created: u64,
    #[serde(flatten)]
    pub settings: MonitorSettings,
}

impl std::ops::Deref for Monitor {
    type Target = MonitorSettings;
    fn deref(&self) -> &MonitorSettings {
        &self.settings
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorSettings {
    pub name: String,
    pub kind: Kind,
    pub target: String,
    pub interval_secs: u64,
    pub timeout_secs: u64,
    pub retries: u32,
    pub expected_status: Option<u16>,
    pub keyword: Option<String>,
    pub active: bool,
    /// Shown on the public status page.
    pub public: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Pending,
    Up,
    Down,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorState {
    pub status: Status,
    since: u64,
    failures: u32,
    last_check: Option<u64>,
    last_ms: Option<u32>,
    message: String,
    incident: Option<u64>,
}

impl MonitorState {
    fn new() -> Self {
        Self {
            status: Status::Pending, since: now_ms(), failures: 0,
            last_check: None, last_ms: None, message: "Waiting for the first check".into(), incident: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Incident {
    id: u64,
    monitor_id: u64,
    monitor_name: String,
    pub started: u64,
    pub ended: Option<u64>,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    WentDown { reason: String },
    Recovered { down_ms: u64 },
}

/// Remembers which monitors are being checked, so none is checked twice at once.
pub type Engine = Arc<Jobs>;

pub fn engine() -> Engine {
    Jobs::new(32)
}

pub fn create_tables(w: &Writer) -> Result<()> {
    w.0.open_table(CHECKS)?;
    w.0.open_table(DAILY)?;
    Ok(())
}

impl MonitorSettings {
    fn cleaned(mut self) -> Result<Self> {
        self.name = self.name.trim().to_owned();
        self.target = self.target.trim().to_owned();
        self.keyword = self.keyword.map(|k| k.trim().to_owned()).filter(|k| !k.is_empty());
        if self.name.is_empty() || self.name.chars().count() > 100 {
            return Err(AppError::invalid("Name must be 1 to 100 characters"));
        }
        match self.kind {
            Kind::Http => check_url(&self.target)?,
            Kind::Tcp => {
                let ok = self.target.len() <= 300
                    && self.target.rsplit_once(':').is_some_and(|(host, port)| {
                        !host.is_empty() && !host.contains(['/', ' ']) && port.parse::<u16>().is_ok_and(|p| p > 0)
                    });
                if !ok {
                    return Err(AppError::invalid("Enter a host and port, like example.com:5432"));
                }
                (self.expected_status, self.keyword) = (None, None);
            }
        }
        if !(20..=86_400).contains(&self.interval_secs) {
            return Err(AppError::invalid("Check interval must be 20 seconds to 1 day"));
        }
        if !(1..=60).contains(&self.timeout_secs) || self.timeout_secs > self.interval_secs {
            return Err(AppError::invalid("Timeout must be 1 to 60 seconds and no longer than the interval"));
        }
        if self.retries > 10 {
            return Err(AppError::invalid("Retries must be 0 to 10"));
        }
        if self.expected_status.is_some_and(|s| !(100..=599).contains(&s)) {
            return Err(AppError::invalid("Expected status must be 100 to 599"));
        }
        if self.keyword.as_ref().is_some_and(|k| k.chars().count() > 200) {
            return Err(AppError::invalid("Keyword must be at most 200 characters"));
        }
        Ok(self)
    }

    /// Whether earlier results no longer describe what is being watched.
    fn needs_fresh_start(&self, old: &Self) -> bool {
        (self.kind, &self.target, self.expected_status, &self.keyword, self.active)
            != (old.kind, &old.target, old.expected_status, &old.keyword, old.active)
    }
}

fn is_due(monitor: &Monitor, state: &MonitorState, now: u64) -> bool {
    let retrying = state.failures > 0 && state.status != Status::Down;
    let wait = if retrying { monitor.interval_secs.min(RETRY_SECS) } else { monitor.interval_secs };
    monitor.active && state.last_check.is_none_or(|last| now.saturating_sub(last) >= wait * 1000)
}

/// Saves one result and works out whether the monitor went down or came back.
fn record(w: &Writer, checked: &Monitor, outcome: &Outcome, now: u64) -> Result<Option<Change>> {
    match w.get::<Monitor>(MONITORS, checked.id)? {
        Some(current) if current.revision == checked.revision => {}
        _ => return Ok(None),
    }
    let mut state: MonitorState = w.get(STATES, checked.id)?.unwrap_or_else(MonitorState::new);
    let mut change = None;
    let code = if outcome.ok {
        if state.status == Status::Down {
            let down_ms = close_incident(w, &mut state, now)?;
            change = Some(Change::Recovered { down_ms });
        }
        if state.status != Status::Up {
            (state.status, state.since) = (Status::Up, now);
        }
        state.failures = 0;
        UP
    } else {
        state.failures = state.failures.saturating_add(1);
        if state.status == Status::Down {
            DOWN
        } else if state.failures > checked.retries {
            let incident = Incident {
                id: w.next_id(INCIDENTS)?, monitor_id: checked.id, monitor_name: checked.name.clone(),
                started: now, ended: None, reason: outcome.message.clone(),
            };
            w.put(INCIDENTS, incident.id, &incident)?;
            (state.status, state.since, state.incident) = (Status::Down, now, Some(incident.id));
            change = Some(Change::WentDown { reason: outcome.message.clone() });
            DOWN
        } else {
            RETRY
        }
    };
    (state.last_check, state.last_ms, state.message) = (Some(now), Some(outcome.ms), outcome.message.clone());
    w.put(STATES, checked.id, &state)?;
    w.0.open_table(CHECKS)?.insert((checked.id, now), (code, outcome.ms))?;
    if code != RETRY {
        let mut daily = w.0.open_table(DAILY)?;
        let key = (checked.id, now / DAY_MS);
        let (up, total) = daily.get(key)?.map_or((0, 0), |v| v.value());
        daily.insert(key, (up + u32::from(code == UP), total + 1))?;
    }
    Ok(change)
}

fn close_incident(w: &Writer, state: &mut MonitorState, now: u64) -> Result<u64> {
    let Some(id) = state.incident.take() else { return Ok(0) };
    let Some(mut incident) = w.get::<Incident>(INCIDENTS, id)? else { return Ok(0) };
    incident.ended = Some(now);
    w.put(INCIDENTS, id, &incident)?;
    Ok(now.saturating_sub(incident.started))
}

async fn check_now(app: App, claim: Claim, monitor: Monitor) -> Result<()> {
    let _turn = claim.turn().await?;
    let outcome = probe::probe(&app.http, &monitor).await;
    let change = app.db.write(|w| record(w, &monitor, &outcome, now_ms()))?;
    let (name, target) = (&monitor.name, &monitor.target);
    match change {
        Some(Change::WentDown { reason }) => alerts::send(&app, "down", format!("DOWN: {name} ({target}). {reason}")),
        Some(Change::Recovered { down_ms }) => {
            alerts::send(&app, "up", format!("UP: {name} ({target}) is back after {}", duration(down_ms)));
        }
        None => {}
    }
    Ok(())
}

fn load_states(r: &Reader) -> Result<Vec<(Monitor, MonitorState)>> {
    r.list::<Monitor>(MONITORS)?
        .into_iter()
        .map(|m| {
            let state = r.get(STATES, m.id)?.unwrap_or_else(MonitorState::new);
            Ok((m, state))
        })
        .collect()
}

pub async fn run_scheduler(app: App) {
    let mut every_second = tokio::time::interval(Duration::from_secs(1));
    every_second.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every_second.tick().await;
        let monitors = match app.db.read(load_states) {
            Ok(monitors) => monitors,
            Err(_) => continue, // already logged
        };
        let now = now_ms();
        for (monitor, state) in monitors {
            if !is_due(&monitor, &state, now) {
                continue;
            }
            if let Some(claim) = app.apps.uptime.claim(monitor.id) {
                tokio::spawn(check_now(app.clone(), claim, monitor));
            }
        }
    }
}

pub fn remove_old_checks(app: &App) -> Result<()> {
    let oldest = now_ms().saturating_sub(app.config.uptime.keep_days * DAY_MS);
    app.db.write(|w| {
        w.0.open_table(CHECKS)?.retain(|(_, at), _| at >= oldest)?;
        w.0.open_table(DAILY)?.retain(|(_, day), _| day >= oldest / DAY_MS)?;
        for incident in w.list::<Incident>(INCIDENTS)? {
            if incident.ended.is_some_and(|end| end < oldest) {
                w.delete(INCIDENTS, incident.id)?;
            }
        }
        Ok(())
    })
}

fn percent(up: u64, total: u64) -> Option<f64> {
    (total > 0).then(|| up as f64 * 100.0 / total as f64)
}

/// Uptime over the last `days` calendar days (UTC), today included.
fn uptime_days(r: &Reader, id: u64, days: u64, now: u64) -> Result<Option<f64>> {
    let today = now / DAY_MS;
    let (mut up, mut total) = (0u64, 0u64);
    for row in r.0.open_table(DAILY)?.range((id, today.saturating_sub(days - 1))..=(id, today))? {
        let (u, t) = row?.1.value();
        up += u64::from(u);
        total += u64::from(t);
    }
    Ok(percent(up, total))
}

/// A monitor with everything the overview shows about it.
#[derive(Serialize)]
struct Summary {
    #[serde(flatten)]
    monitor: Monitor,
    state: MonitorState,
    /// Failing, but not yet counted as down.
    retrying: bool,
    uptime_24h: Option<f64>,
    uptime_30d: Option<f64>,
    avg_ms_24h: Option<u64>,
    recent: Vec<Recent>,
}

#[derive(Serialize)]
struct Recent {
    at: u64,
    result: u8,
    ms: u32,
}

fn summary(r: &Reader, monitor: Monitor, state: MonitorState, now: u64) -> Result<Summary> {
    let id = monitor.id;
    let (mut up, mut total, mut sum_ms) = (0u64, 0u64, 0u64);
    let checks = r.0.open_table(CHECKS)?;
    for row in checks.range((id, now.saturating_sub(DAY_MS))..=(id, now))? {
        let (code, ms) = row?.1.value();
        total += u64::from(code != RETRY);
        if code == UP {
            up += 1;
            sum_ms += u64::from(ms);
        }
    }
    let mut recent = Vec::new();
    for row in checks.range((id, 0)..=(id, u64::MAX))?.rev().take(RECENT_BARS) {
        let row = row?;
        let (result, ms) = row.1.value();
        recent.push(Recent { at: row.0.value().1, result, ms });
    }
    recent.reverse();
    Ok(Summary {
        retrying: state.failures > 0 && state.status != Status::Down,
        uptime_24h: percent(up, total),
        uptime_30d: uptime_days(r, id, 30, now)?,
        avg_ms_24h: sum_ms.checked_div(up),
        recent, monitor, state,
    })
}

fn load_summary(r: &Reader, id: u64) -> Result<Summary> {
    let monitor: Monitor = require(r.get(MONITORS, id)?, "Monitor")?;
    let state = r.get(STATES, id)?.unwrap_or_else(MonitorState::new);
    summary(r, monitor, state, now_ms())
}

async fn list(State(app): State<App>, _user: User) -> Result<Json<Vec<Summary>>> {
    let now = now_ms();
    app.db.read(|r| load_states(r)?.into_iter().map(|(m, s)| summary(r, m, s, now)).collect::<Result<_>>().map(Json))
}

async fn create(State(app): State<App>, user: User, Json(body): Json<MonitorSettings>) -> Result<Json<Monitor>> {
    user.need(Role::Editor)?;
    let settings = body.cleaned()?;
    app.db.write(|w| {
        let monitor = Monitor { id: w.next_id(MONITORS)?, revision: 1, created: now_ms(), settings };
        w.put(MONITORS, monitor.id, &monitor)?;
        w.put(STATES, monitor.id, &MonitorState::new())?;
        Ok(Json(monitor))
    })
}

async fn update(
    State(app): State<App>, user: User, Path(id): Path<u64>, Json(body): Json<MonitorSettings>,
) -> Result<Json<Monitor>> {
    user.need(Role::Editor)?;
    let settings = body.cleaned()?;
    app.db.write(|w| {
        let mut monitor: Monitor = require(w.get(MONITORS, id)?, "Monitor")?;
        if settings.needs_fresh_start(&monitor.settings) {
            if let Some(mut state) = w.get::<MonitorState>(STATES, id)? {
                close_incident(w, &mut state, now_ms())?;
            }
            w.put(STATES, id, &MonitorState::new())?;
        }
        monitor.settings = settings;
        monitor.revision += 1;
        w.put(MONITORS, id, &monitor)?;
        Ok(Json(monitor))
    })
}

async fn remove(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Value>> {
    user.need(Role::Editor)?;
    app.db.write(|w| {
        if !w.delete(MONITORS, id)? {
            return Err(AppError::not_found("Monitor"));
        }
        w.delete(STATES, id)?;
        w.0.open_table(CHECKS)?.retain_in((id, 0)..=(id, u64::MAX), |_, _| false)?;
        w.0.open_table(DAILY)?.retain_in((id, 0)..=(id, u64::MAX), |_, _| false)?;
        for incident in w.list::<Incident>(INCIDENTS)? {
            if incident.monitor_id == id {
                w.delete(INCIDENTS, incident.id)?;
            }
        }
        Ok(Json(json!({ "ok": true })))
    })
}

async fn check(State(app): State<App>, user: User, Path(id): Path<u64>) -> Result<Json<Summary>> {
    user.need(Role::Editor)?;
    let monitor: Monitor = app.db.read(|r| require(r.get(MONITORS, id)?, "Monitor"))?;
    if !monitor.active {
        return Err(AppError::invalid("This monitor is paused"));
    }
    let claim = app.apps.uptime
        .claim(id)
        .ok_or_else(|| AppError::new(StatusCode::CONFLICT, "A check is already running"))?;
    check_now(app.clone(), claim, monitor).await?;
    app.db.read(|r| load_summary(r, id)).map(Json)
}

#[derive(Deserialize)]
struct Range {
    #[serde(default = "one_day")]
    hours: u64,
}
fn one_day() -> u64 {
    24
}

#[derive(Serialize)]
struct Point {
    at: u64,
    avg_ms: Option<u64>,
    up: u64,
    down: u64,
}

#[derive(Serialize)]
struct History {
    step_ms: u64,
    points: Vec<Point>,
    uptime: Option<f64>,
    incidents: Vec<Incident>,
}

/// Averages checks into 96 points, so every range draws equally fast.
async fn history(
    State(app): State<App>, _user: User, Path(id): Path<u64>, Query(range): Query<Range>,
) -> Result<Json<History>> {
    if !(1..=24 * 90).contains(&range.hours) {
        return Err(AppError::invalid("Range must be 1 hour to 90 days"));
    }
    let now = now_ms();
    let step = range.hours * 3_600_000 / 96;
    let start = now - step * 96;
    app.db.read(|r| {
        require(r.get::<Monitor>(MONITORS, id)?, "Monitor")?;
        let mut buckets: HashMap<u64, (u64, u64, u64)> = HashMap::new();
        let (mut up_all, mut total_all) = (0, 0);
        for row in r.0.open_table(CHECKS)?.range((id, start)..=(id, now))? {
            let row = row?;
            let ((_, at), (code, ms)) = (row.0.value(), row.1.value());
            let (up, down, sum) = buckets.entry(((at - start) / step).min(95)).or_default();
            match code {
                UP => {
                    *up += 1;
                    *sum += u64::from(ms);
                }
                DOWN => *down += 1,
                _ => continue,
            }
            up_all += u64::from(code == UP);
            total_all += 1;
        }
        let points = (0..96)
            .map(|i| {
                let (up, down, sum) = buckets.get(&i).copied().unwrap_or_default();
                Point { at: start + i * step, avg_ms: sum.checked_div(up), up, down }
            })
            .collect();
        let mut incidents: Vec<Incident> = r.list(INCIDENTS)?;
        incidents.retain(|i| i.monitor_id == id && i.ended.is_none_or(|end| end >= start));
        incidents.reverse();
        Ok(Json(History { step_ms: step, points, uptime: percent(up_all, total_all), incidents }))
    })
}

async fn incidents(State(app): State<App>, _user: User) -> Result<Json<Vec<Incident>>> {
    app.db.read(|r| {
        let all: Vec<Incident> = r.list(INCIDENTS)?;
        Ok(Json(all.into_iter().rev().take(50).collect()))
    })
}

#[derive(Serialize)]
struct PublicMonitor {
    name: String,
    status: Status,
    uptime_30d: Option<f64>,
}

/// Open to everyone, so it leaves out addresses and error details.
async fn public_status(State(app): State<App>) -> Result<Json<Vec<PublicMonitor>>> {
    let now = now_ms();
    app.db.read(|r| {
        let mut items = Vec::new();
        for (monitor, state) in load_states(r)? {
            if monitor.public && monitor.active {
                let uptime_30d = uptime_days(r, monitor.id, 30, now)?;
                items.push(PublicMonitor { name: monitor.settings.name, status: state.status, uptime_30d });
            }
        }
        Ok(Json(items))
    })
}

pub fn routes(config: &Config) -> Router<App> {
    let router = Router::new()
        .route("/api/uptime/monitors", get(list).post(create))
        .route("/api/uptime/monitors/{id}", put(update).delete(remove))
        .route("/api/uptime/monitors/{id}/check", post(check))
        .route("/api/uptime/monitors/{id}/history", get(history))
        .route("/api/uptime/incidents", get(incidents))
        .merge(pages::routes());
    if !config.uptime.public_status_page {
        return router;
    }
    router.route("/status", get(pages::status)).route("/api/uptime/public", get(public_status))
}
