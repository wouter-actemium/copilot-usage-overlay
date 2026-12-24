//! Tracks when the working day started and which absences were marked as non-working time,
//! so the frontend can predict when the 8 working hours are done.

use chrono::{Local, NaiveDate, TimeZone};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use tauri::AppHandle;

pub const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS workday (date TEXT PRIMARY KEY, start INTEGER NOT NULL);
    CREATE TABLE IF NOT EXISTS nonwork (start INTEGER NOT NULL, end INTEGER NOT NULL);
    CREATE INDEX IF NOT EXISTS nonwork_start ON nonwork(start);
    CREATE TABLE IF NOT EXISTS lunch (date TEXT PRIMARY KEY, worked INTEGER NOT NULL);";

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Workday {
    /// Unix milliseconds of the first activity today, if any.
    start: Option<i64>,
    /// Non-working intervals (unix milliseconds) that ended after the day started.
    nonwork: Vec<(i64, i64)>,
    /// True when the user said they worked through lunch today.
    lunch_worked: bool,
}

/// Lunch answer for today: `None` while the user has not been asked yet.
pub fn lunch_answer(conn: &Connection) -> Result<Option<bool>, String> {
    conn.query_row("SELECT worked FROM lunch WHERE date=?1", params![today().to_string()], |r| r.get::<_, i64>(0))
        .optional().map(|v| v.map(|w| w != 0)).map_err(|e| e.to_string())
}

pub fn set_lunch_answer(conn: &Connection, worked: bool) -> Result<(), String> {
    conn.execute("INSERT OR REPLACE INTO lunch (date, worked) VALUES (?1, ?2)", params![today().to_string(), worked as i64])
        .map(|_| ()).map_err(|e| e.to_string())
}

/// Start of today: the earlier of ActivityWatch's first activity and the locally recorded one.
pub fn day_start(conn: &Connection) -> Result<Option<i64>, String> {
    let stored: Option<i64> = conn.query_row("SELECT start FROM workday WHERE date=?1", params![today().to_string()], |r| r.get(0))
        .optional().map_err(|e| e.to_string())?;
    Ok(match (activitywatch_start(), stored) {
        (Some(aw), Some(own)) => Some(aw.min(own)),
        (aw, own) => aw.or(own),
    })
}

fn today() -> NaiveDate {
    Local::now().date_naive()
}

fn midnight(date: NaiveDate) -> i64 {
    Local.from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap()).earliest().map_or(0, |t| t.timestamp_millis())
}

/// Remembers `now` as the start of today if no start was recorded yet.
pub fn record_start(conn: &Connection, now: i64) -> Result<(), String> {
    conn.execute("INSERT OR IGNORE INTO workday (date, start) VALUES (?1, ?2)", params![today().to_string(), now])
        .map(|_| ()).map_err(|e| e.to_string())
}

pub fn add_nonwork(conn: &Connection, start: i64, end: i64) -> Result<(), String> {
    conn.execute("INSERT INTO nonwork (start, end) VALUES (?1, ?2)", params![start, end]).map(|_| ()).map_err(|e| e.to_string())
}

const AW: &str = "http://localhost:5600/api/0";

/// Start of the first not-afk period today according to the ActivityWatch afk watcher.
fn activitywatch_start() -> Option<i64> {
    let client = reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(3)).build().ok()?;
    let buckets: serde_json::Value = client.get(format!("{AW}/buckets/")).send().ok()?.json().ok()?;
    let from = chrono::DateTime::from_timestamp_millis(midnight(today()))?.to_rfc3339();
    buckets.as_object()?.iter()
        .filter(|(id, bucket)| id.starts_with("aw-watcher-afk") && bucket.get("type").and_then(|v| v.as_str()) == Some("afkstatus"))
        .filter_map(|(id, _)| {
            let events: Vec<serde_json::Value> = client.get(format!("{AW}/buckets/{id}/events")).query(&[("start", from.as_str()), ("limit", "-1")])
                .send().ok()?.json().ok()?;
            events.iter()
                .filter(|e| e["data"]["status"] == "not-afk")
                .filter_map(|e| chrono::DateTime::parse_from_rfc3339(e["timestamp"].as_str()?).ok())
                .map(|t| t.timestamp_millis().max(midnight(today())))
                .min()
        })
        .min()
}

#[tauri::command]
pub fn workday_done_close(app: AppHandle) {
    if let Some(window) = tauri::Manager::get_webview_window(&app, "done") { let _ = window.close(); }
}

#[tauri::command]
pub async fn workday_celebrate(app: AppHandle) -> Result<(), String> {
    let key = format!("workday_done_{}", today());
    let conn = crate::open_db(&app)?;
    let seen: Option<String> = conn.query_row("SELECT value FROM settings WHERE key=?1", params![key], |r| r.get(0))
        .optional().map_err(|e| e.to_string())?;
    if seen.is_some() { return Ok(()); }
    conn.execute("INSERT OR REPLACE INTO settings (key,value) VALUES (?1,'1')", params![key]).map_err(|e| e.to_string())?;
    crate::away::corner_popup(&app, "done", "done.html", 300.0, 150.0, false)
}

#[tauri::command]
pub async fn workday_info(app: AppHandle) -> Result<Workday, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let conn = crate::open_db(&app)?;
        let start = day_start(&conn)?;
        let mut stmt = conn.prepare("SELECT start, end FROM nonwork WHERE end > ?1 ORDER BY start").map_err(|e| e.to_string())?;
        let nonwork = stmt.query_map(params![start.unwrap_or_else(|| midnight(today()))], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        Ok(Workday { start, nonwork, lunch_worked: lunch_answer(&conn)? == Some(true) })
    }).await.map_err(|e| e.to_string())?
}
