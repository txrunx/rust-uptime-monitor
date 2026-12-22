//! Tests against a fake website and a fake webhook.

use crate::tests::{listen, server, server_with, Server};
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use reqwest::Method;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

impl Server {
    pub async fn add_monitor(&self, cookie: &str, changes: Value) -> u64 {
        let (status, body, _) = self.call(cookie, Method::POST, "/api/uptime/monitors", monitor(changes)).await;
        assert_eq!(status, 200, "{body}");
        body["id"].as_u64().unwrap()
    }
    pub async fn check(&self, cookie: &str, id: u64) -> Value {
        let (status, body, _) =
            self.call(cookie, Method::POST, &format!("/api/uptime/monitors/{id}/check"), Value::Null).await;
        assert_eq!(status, 200, "{body}");
        body
    }
}

fn monitor(changes: Value) -> Value {
    let mut body = json!({
        "name": "Site", "kind": "http", "target": "http://127.0.0.1:1/", "interval_secs": 60, "timeout_secs": 5,
        "retries": 0, "expected_status": null, "keyword": null, "active": true, "public": false,
    });
    body.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
    body
}

/// A website whose status code the test can change.
async fn website() -> (String, Arc<AtomicU16>) {
    let status = Arc::new(AtomicU16::new(200));
    let answer = |State(s): State<Arc<AtomicU16>>| async move {
        (StatusCode::from_u16(s.load(Ordering::Relaxed)).unwrap(), "Welcome to the shop")
    };
    let address = listen(Router::new().route("/", get(answer)).with_state(status.clone())).await;
    (address, status)
}

#[tokio::test]
async fn pages_work_from_first_visit_to_outage() {
    let s = server_with("[uptime]\npublic_status_page = true").await;
    assert!(s.page("", "/").await.1.contains("Create the admin account"));
    let (_, cookie) = s.send_form("", "/setup", "name=Ann&email=ann%40example.com&password=correct+horse+battery").await;
    let form = "name=%3Cb%3EShop%3C%2Fb%3E&kind=http&target=http%3A%2F%2F127.0.0.1%3A1%2F&interval_secs=60\
        &timeout_secs=5&retries=0&expected_status=&keyword=";
    assert_eq!(s.send_form(&cookie, "/uptime/new", form).await.0, 303);
    assert_eq!(s.send_form(&cookie, "/uptime/1/check", "").await.0, 303);
    let list = s.page(&cookie, "/uptime").await.1;
    assert!(list.contains("&lt;b&gt;Shop&lt;/b&gt;") && !list.contains("<b>Shop"), "names are shown as text");
    assert!(list.contains("Down"));
    for path in ["/uptime/1", "/uptime/1?hours=1", "/uptime/1/edit", "/uptime/1/delete", "/uptime/outages", "/alerts",
        "/users", "/users/new", "/users/1/edit", "/account", "/status"] {
        let (status, body) = s.page(&cookie, path).await;
        assert_eq!(status, 200, "{path}");
        assert!(!body.contains("<script"), "{path}");
    }
}

#[tokio::test]
async fn a_rejected_form_keeps_what_was_typed() {
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let cookie = s.setup().await;
    let form = "name=Shop&kind=http&target=shop.example&interval_secs=abc&timeout_secs=5&retries=0&expected_status=&keyword=";
    let sent = s.request(&cookie, Method::POST, "/uptime/new").header("content-type", "application/x-www-form-urlencoded")
        .body(form).send().await.unwrap();
    assert_eq!(sent.status(), 422);
    let page = sent.text().await.unwrap();
    assert!(page.contains("shop.example") && page.contains("must be a whole number"));
}

#[tokio::test]
async fn a_monitor_goes_down_after_its_retries_then_recovers_with_alerts() {
    let received: Arc<Mutex<Vec<Value>>> = Default::default();
    let save = |State(all): State<Arc<Mutex<Vec<Value>>>>, Json(body): Json<Value>| async move {
        all.lock().unwrap().push(body);
    };
    let hook = listen(Router::new().route("/", post(save)).with_state(received.clone())).await;
    let (site, status) = website().await;
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let admin = s.setup().await;
    let alerts = json!({ "enabled": true, "format": "json", "url": format!("http://{hook}/") });
    assert_eq!(s.call(&admin, Method::PUT, "/api/alerts", alerts).await.0, 200);
    let id = s.add_monitor(&admin, json!({ "target": format!("http://{site}/"), "retries": 1 })).await;

    assert_eq!(s.check(&admin, id).await["state"]["status"], "up");
    status.store(500, Ordering::Relaxed);
    let first_miss = s.check(&admin, id).await;
    assert_eq!((&first_miss["state"]["status"], &first_miss["retrying"]), (&json!("up"), &json!(true)));
    let down = s.check(&admin, id).await;
    assert_eq!((&down["state"]["status"], &down["state"]["message"]), (&json!("down"), &json!("HTTP 500")));
    assert_eq!(down["uptime_24h"], 50.0, "the retry is not counted");
    status.store(200, Ordering::Relaxed);
    assert_eq!(s.check(&admin, id).await["state"]["status"], "up");

    let (_, incidents, _) = s.call(&admin, Method::GET, "/api/uptime/incidents", Value::Null).await;
    assert_eq!(incidents.as_array().unwrap().len(), 1);
    assert!(incidents[0]["ended"].is_u64());
    for _ in 0..50 {
        if received.lock().unwrap().len() == 2 { break; }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut events: Vec<_> = received.lock().unwrap().iter().map(|m| m["event"].as_str().unwrap().to_owned()).collect();
    events.sort();
    assert_eq!(events, ["down", "up"]);
}

#[tokio::test]
async fn the_scheduler_checks_new_monitors_by_itself() {
    let (site, _) = website().await;
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let admin = s.setup().await;
    s.add_monitor(&admin, json!({ "target": format!("http://{site}/") })).await;
    crate::start_jobs(&s.app);
    for _ in 0..60 {
        let (_, list, _) = s.call(&admin, Method::GET, "/api/uptime/monitors", Value::Null).await;
        if list[0]["state"]["status"] == "up" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("never checked");
}

#[tokio::test]
async fn status_codes_keywords_and_ports_are_checked() {
    let (site, status) = website().await;
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let admin = s.setup().await;
    let url = format!("http://{site}/");
    status.store(404, Ordering::Relaxed);
    for (changes, expected) in [
        (json!({ "target": url }), "down"),
        (json!({ "target": url, "expected_status": 404 }), "up"),
        (json!({ "target": url, "expected_status": 404, "keyword": "shop" }), "up"),
        (json!({ "target": url, "expected_status": 404, "keyword": "bank" }), "down"),
        (json!({ "kind": "tcp", "target": site }), "up"),
        (json!({ "kind": "tcp", "target": "127.0.0.1:1" }), "down"),
    ] {
        let id = s.add_monitor(&admin, changes.clone()).await;
        assert_eq!(s.check(&admin, id).await["state"]["status"], expected, "{changes}");
    }
}

#[tokio::test]
async fn bad_monitor_settings_are_refused() {
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let admin = s.setup().await;
    for changes in [json!({ "name": " " }), json!({ "target": "example.com" }), json!({ "target": "file:///etc/passwd" }),
        json!({ "kind": "tcp", "target": "example.com" }), json!({ "interval_secs": 1 }), json!({ "timeout_secs": 61 }),
        json!({ "expected_status": 700 }), json!({ "retries": 11 })] {
        let sent = s.call(&admin, Method::POST, "/api/uptime/monitors", monitor(changes.clone())).await;
        assert_eq!(sent.0, 422, "{changes}");
    }
}

#[tokio::test]
async fn editing_the_address_ends_the_outage_and_starts_fresh() {
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let admin = s.setup().await;
    let id = s.add_monitor(&admin, json!({})).await;
    assert_eq!(s.check(&admin, id).await["state"]["status"], "down");
    let path = format!("/api/uptime/monitors/{id}");
    s.call(&admin, Method::PUT, &path, monitor(json!({ "target": "http://127.0.0.1:2/" }))).await;
    let (_, list, _) = s.call(&admin, Method::GET, "/api/uptime/monitors", Value::Null).await;
    assert_eq!(list[0]["state"]["status"], "pending");
    let (_, incidents, _) = s.call(&admin, Method::GET, "/api/uptime/incidents", Value::Null).await;
    assert!(incidents[0]["ended"].is_u64());
}

#[tokio::test]
async fn deleting_a_monitor_deletes_its_history() {
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let admin = s.setup().await;
    let id = s.add_monitor(&admin, json!({})).await;
    s.check(&admin, id).await;
    s.call(&admin, Method::DELETE, &format!("/api/uptime/monitors/{id}"), Value::Null).await;
    let (_, incidents, _) = s.call(&admin, Method::GET, "/api/uptime/incidents", Value::Null).await;
    assert_eq!(incidents, json!([]));
    let history = s.call(&admin, Method::GET, &format!("/api/uptime/monitors/{id}/history"), Value::Null).await;
    assert_eq!(history.0, 404);
}

#[tokio::test]
async fn the_public_page_shows_only_public_names() {
    let s = server_with("[uptime]\npublic_status_page = true").await;
    let admin = s.setup().await;
    s.add_monitor(&admin, json!({ "name": "Shop", "public": true })).await;
    s.add_monitor(&admin, json!({ "name": "Secret" })).await;
    let (status, body, _) = s.call("", Method::GET, "/api/uptime/public", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!([{ "name": "Shop", "status": "pending", "uptime_30d": null }]));
    let page = s.page("", "/status").await.1;
    assert!(page.contains("Shop") && !page.contains("Secret") && !page.contains("127.0.0.1"));
}

#[tokio::test]
async fn roles_limit_who_changes_monitors() {
    let s = server().await;
    let admin = s.setup().await;
    s.add_monitor(&admin, json!({})).await;
    let (viewer, editor) = (s.add_user(&admin, "viewer").await, s.add_user(&admin, "editor").await);
    let create = |who| s.call(who, Method::POST, "/api/uptime/monitors", monitor(json!({})));
    assert_eq!((create(viewer.as_str()).await.0, create(editor.as_str()).await.0), (403, 200));
    assert_eq!(s.call(&viewer, Method::PUT, "/api/uptime/monitors/1", monitor(json!({}))).await.0, 403);
    assert_eq!(s.call(&viewer, Method::DELETE, "/api/uptime/monitors/1", Value::Null).await.0, 403);
    for path in ["/uptime/new", "/uptime/1/edit", "/uptime/1/delete", "/alerts"] {
        assert_eq!(s.page(&viewer, path).await.0, 403, "{path}");
    }
    for path in ["/uptime/1/delete", "/uptime/1/check", "/uptime/1/pause", "/alerts/test"] {
        assert_eq!(s.send_form(&viewer, path, "").await.0, 403, "{path}");
    }
    for path in ["/api/uptime/monitors", "/uptime"] {
        assert_eq!(s.page(&viewer, path).await.0, 200, "{path}");
    }
    assert_eq!(s.page(&editor, "/api/alerts").await.0, 403);
    assert_eq!(s.call(&editor, Method::POST, "/api/alerts/test", Value::Null).await.0, 403);
    for path in ["/api/uptime/monitors", "/api/uptime/monitors/1/history", "/api/uptime/incidents", "/api/alerts"] {
        assert_eq!(s.call("session=forged", Method::GET, path, Value::Null).await.0, 401, "{path}");
    }
}

#[test]
fn settings_are_checked() {
    let parse = |more: &str| crate::config::Config::parse(&format!("[client]\nname = \"A\"\n{more}"));
    assert!(!parse("").unwrap().uptime.public_status_page);
    assert!(parse("[uptime]\nkeep_days = 0").is_err());
}
