use super::{Kind, Monitor};
use crate::web::read_body;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;

/// Pages are searched for a keyword only this far.
const MAX_BODY: usize = 1024 * 1024;

#[derive(Debug, Clone)]
pub struct Outcome {
    pub ok: bool,
    pub ms: u32,
    pub message: String,
}

pub async fn probe(http: &reqwest::Client, monitor: &Monitor) -> Outcome {
    let started = Instant::now();
    let limit = Duration::from_secs(monitor.timeout_secs);
    let result = tokio::time::timeout(limit, async {
        match monitor.kind {
            Kind::Http => check_http(http, monitor).await,
            Kind::Tcp => match TcpStream::connect(&monitor.target).await {
                Ok(_) => Ok("Port is open".to_owned()),
                Err(_) => Err("Could not connect".to_owned()),
            },
        }
    })
    .await
    .unwrap_or_else(|_| Err(format!("No answer within {} s", monitor.timeout_secs)));
    let ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;
    let ok = result.is_ok();
    Outcome { ok, ms, message: result.unwrap_or_else(|e| e) }
}

async fn check_http(http: &reqwest::Client, monitor: &Monitor) -> Result<String, String> {
    let mut response = http.get(&monitor.target).send().await.map_err(|e| {
        if e.is_redirect() { "Too many redirects" } else { "Could not connect" }.to_owned()
    })?;
    let status = response.status();
    let expected = match monitor.expected_status {
        Some(code) => status.as_u16() == code,
        None => status.is_success(),
    };
    if !expected {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    if let Some(keyword) = &monitor.keyword {
        let body = read_body(&mut response, MAX_BODY).await?;
        if !String::from_utf8_lossy(&body).contains(keyword.as_str()) {
            return Err("Keyword not found on the page".into());
        }
    }
    Ok(format!("HTTP {}", status.as_u16()))
}
