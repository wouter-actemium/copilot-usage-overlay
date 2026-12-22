//! Free-text notes typed into the overlay, stored as events in a local ActivityWatch bucket.

use reqwest::blocking::Client;
use serde_json::json;
use std::{env, time::Duration};

const AW: &str = "http://localhost:5600/api/0";

#[tauri::command]
pub async fn log_note(text: String) -> Result<(), String> {
    let text = text.trim().to_owned();
    if text.is_empty() { return Err("note is empty".into()); }
    tauri::async_runtime::spawn_blocking(move || post_note(&text)).await.map_err(|e| e.to_string())?
}

fn post_note(text: &str) -> Result<(), String> {
    let client = Client::builder().timeout(Duration::from_secs(3)).build().map_err(|e| e.to_string())?;
    let host = env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
    let bucket = format!("aw-note_{host}");
    let created = client.post(format!("{AW}/buckets/{bucket}"))
        .json(&json!({ "client": "copilot-overlay", "type": "note", "hostname": host }))
        .send().map_err(|e| e.to_string())?;
    // 304 means the bucket already exists.
    if !created.status().is_success() && created.status().as_u16() != 304 {
        return Err(format!("ActivityWatch bucket error: {}", created.status()));
    }
    // A short duration keeps the note visible on the ActivityWatch timeline.
    let event = json!([{ "timestamp": chrono::Utc::now().to_rfc3339(), "duration": 1.0, "data": { "note": text } }]);
    client.post(format!("{AW}/buckets/{bucket}/events")).json(&event).send().map_err(|e| e.to_string())?
        .error_for_status().map(|_| ()).map_err(|e| e.to_string())
}
