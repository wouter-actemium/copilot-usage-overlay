//! Detects when the workstation is locked, and after a long absence asks what the user was doing in a
//! bottom-right popup. The answer is logged as an event in a local ActivityWatch bucket.

use chrono::{DateTime, Timelike, Utc};
use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::json;
use std::{
    env,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
    thread,
    time::Duration,
};
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindowBuilder};

const AW: &str = "http://localhost:5600/api/0";
const POLL: Duration = Duration::from_secs(2);
/// Locked or mouse-idle periods shorter than this are not worth asking about.
const MIN_AWAY_SECS: i64 = 5 * 60;
const LABEL: &str = "away";
const POPUP_WIDTH: f64 = 360.0;
const POPUP_HEIGHT: f64 = 360.0;
const MARGIN: f64 = 12.0;
const COLLEAGUES_KEY: &str = "away_colleagues";
const LUNCH_MINUTES: i64 = 30;

static LOCKED: AtomicBool = AtomicBool::new(false);
static PENDING: Mutex<Option<Absence>> = Mutex::new(None);

#[derive(Clone, Serialize)]
pub struct Absence {
    /// Unix milliseconds.
    start: i64,
    end: i64,
    /// True for the "did you work through lunch?" prompt instead of an absence.
    lunch: bool,
    /// True when opened by hand: the user first picks how long they were away.
    manual: bool,
    /// Duration (ms) of the latest afk period in ActivityWatch, offered as a suggestion.
    suggested: Option<i64>,
}

pub fn is_locked() -> bool {
    LOCKED.load(Ordering::SeqCst)
}

/// Asks the session manager for the lock flag. The Windows 10/11 lock screen (LockApp) runs on the normal desktop,
/// so the input desktop alone cannot tell whether the session is locked.
#[cfg(windows)]
fn session_locked() -> bool {
    #[link(name = "wtsapi32")]
    extern "system" {
        fn WTSQuerySessionInformationW(server: isize, session: u32, class: i32, buffer: *mut *mut u8, bytes: *mut u32) -> i32;
        fn WTSFreeMemory(memory: *mut u8);
    }
    extern "system" {
        fn OpenInputDesktop(flags: u32, inherit: i32, access: u32) -> isize;
        fn SwitchDesktop(desktop: isize) -> i32;
        fn CloseDesktop(desktop: isize) -> i32;
    }
    const WTS_CURRENT_SESSION: u32 = 0xFFFF_FFFF;
    const WTS_SESSION_INFO_EX: i32 = 25;
    // WTSINFOEXW: level (u32) + padding, then SessionId, SessionState, SessionFlags; flag 0 means locked, 1 unlocked.
    const FLAGS_OFFSET: usize = 16;
    const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
    unsafe {
        let mut buffer: *mut u8 = std::ptr::null_mut();
        let mut bytes = 0u32;
        if WTSQuerySessionInformationW(0, WTS_CURRENT_SESSION, WTS_SESSION_INFO_EX, &mut buffer, &mut bytes) != 0 && !buffer.is_null() {
            let locked = bytes as usize >= FLAGS_OFFSET + 4 && (buffer.add(FLAGS_OFFSET) as *const i32).read_unaligned() == 0;
            WTSFreeMemory(buffer);
            if locked { return true; }
        }
        // The secure desktop (older Windows, Ctrl+Alt+Del screen) cannot be opened or switched to.
        let desktop = OpenInputDesktop(0, 0, DESKTOP_SWITCHDESKTOP);
        if desktop == 0 { return true; }
        let locked = SwitchDesktop(desktop) == 0;
        CloseDesktop(desktop);
        locked
    }
}

#[cfg(not(windows))]
fn session_locked() -> bool { false }

/// Bottom-right corner of the primary monitor's work area (so the taskbar is not covered), in physical pixels.
#[cfg(windows)]
fn work_area_corner() -> Option<(i32, i32)> {
    #[repr(C)]
    #[derive(Default)]
    struct Rect { left: i32, top: i32, right: i32, bottom: i32 }
    extern "system" {
        fn SystemParametersInfoW(action: u32, param: u32, pv: *mut Rect, flags: u32) -> i32;
    }
    const SPI_GETWORKAREA: u32 = 0x0030;
    let mut rect = Rect::default();
    (unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut rect, 0) } != 0).then_some((rect.right, rect.bottom))
}

#[cfg(not(windows))]
fn work_area_corner() -> Option<(i32, i32)> { None }

#[cfg(windows)]
fn cursor_position() -> Option<(i32, i32)> {
    #[repr(C)]
    struct Point { x: i32, y: i32 }
    extern "system" {
        fn GetCursorPos(point: *mut Point) -> i32;
    }
    let mut point = Point { x: 0, y: 0 };
    (unsafe { GetCursorPos(&mut point) } != 0).then_some((point.x, point.y))
}

#[cfg(not(windows))]
fn cursor_position() -> Option<(i32, i32)> { None }

fn ask(app: &AppHandle, absence: Absence) {
    let on_overlay_screen = absence.manual;
    *PENDING.lock().unwrap() = Some(absence);
    if let Err(e) = show_popup(app, on_overlay_screen) { eprintln!("away popup failed: {e}"); }
}

fn show_popup(app: &AppHandle, on_overlay_screen: bool) -> Result<(), String> {
    corner_popup(app, LABEL, "away.html", POPUP_WIDTH, POPUP_HEIGHT, on_overlay_screen)
}

/// Opens a borderless, always-on-top page in the bottom-right corner of the primary screen,
/// or of the screen the overlay is on.
pub fn corner_popup(app: &AppHandle, label: &str, page: &str, popup_width: f64, popup_height: f64, on_overlay_screen: bool) -> Result<(), String> {
    if let Some(old) = app.get_webview_window(label) { let _ = old.destroy(); }
    let window = WebviewWindowBuilder::new(app, label, WebviewUrl::App(page.into()))
        .title("Copilot Overlay")
        .inner_size(popup_width, popup_height)
        .decorations(false)
        .transparent(true)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .shadow(false)
        .focused(false)
        .visible(false)
        .build()
        .map_err(|e| e.to_string())?;
    // A hand-opened dialog goes to the screen the overlay is on; automatic ones use the primary screen.
    let overlay_monitor = if on_overlay_screen { app.get_webview_window("main").and_then(|w| w.current_monitor().ok().flatten()) } else { None };
    let monitor = match overlay_monitor.clone() {
        Some(m) => Some(m),
        None => app.primary_monitor().map_err(|e| e.to_string())?,
    };
    let scale = monitor.as_ref().map_or(1.0, |m| m.scale_factor());
    let corner = match &overlay_monitor {
        Some(m) => { let area = m.work_area(); Some((area.position.x + area.size.width as i32, area.position.y + area.size.height as i32)) }
        None => work_area_corner(),
    };
    let (right, bottom) = corner.or_else(|| {
        monitor.as_ref().map(|m| (m.position().x + m.size().width as i32, m.position().y + m.size().height as i32))
    }).ok_or("no monitor found")?;
    let width = (popup_width * scale).round() as u32;
    let height = (popup_height * scale).round() as u32;
    let x = right - width as i32 - (MARGIN * scale) as i32;
    let y = bottom - height as i32 - (MARGIN * scale) as i32;
    // The window is created on the primary screen. Moving it to a screen with another scale factor makes Windows
    // rescale it, so move first and then fix the size in physical pixels of the target screen.
    window.set_position(PhysicalPosition::new(x, y)).map_err(|e| e.to_string())?;
    window.set_size(PhysicalSize::new(width, height)).map_err(|e| e.to_string())?;
    window.set_position(PhysicalPosition::new(x, y)).map_err(|e| e.to_string())?;
    window.show().map_err(|e| e.to_string())
}

pub fn spawn(app: AppHandle) {
    thread::spawn(move || {
        let mut locked_since: Option<i64> = None;
        let mut cursor = cursor_position();
        let mut last_move = crate::now_ms();
        let mut start_day = None;
        let mut lunch_day = None;
        loop {
            let locked = session_locked();
            LOCKED.store(locked, Ordering::SeqCst);
            let now = crate::now_ms();
            let day = chrono::Local::now().date_naive();
            if !locked && start_day != Some(day) {
                if crate::open_db(&app).and_then(|conn| crate::workday::record_start(&conn, now)).is_ok() { start_day = Some(day); }
            }
            if !locked && lunch_day != Some(day) && PENDING.lock().unwrap().is_none() {
                let local = chrono::Local::now();
                if local.hour() > 12 || (local.hour() == 12 && local.minute() >= LUNCH_MINUTES as u32) {
                    let noon = local.with_hour(12).and_then(|t| t.with_minute(0)).and_then(|t| t.with_second(0)).map_or(now, |t| t.timestamp_millis());
                    // Only ask on days that started before lunch and where the question was not answered yet.
                    let ask_now = crate::open_db(&app).and_then(|conn| {
                        let started_before_lunch = crate::workday::day_start(&conn)?.is_some_and(|s| s < noon);
                        Ok(started_before_lunch && crate::workday::lunch_answer(&conn)?.is_none())
                    });
                    match ask_now {
                        Ok(true) => { ask(&app, Absence { start: noon, end: noon + LUNCH_MINUTES * 60_000, lunch: true, manual: false, suggested: None }); lunch_day = Some(day); }
                        Ok(false) => lunch_day = Some(day),
                        Err(_) => {}
                    }
                }
            }
            match (locked, locked_since) {
                (true, None) => locked_since = Some(now),
                (false, Some(start)) => {
                    locked_since = None;
                    if (now - start) / 1000 >= MIN_AWAY_SECS { ask(&app, Absence { start, end: now, lunch: false, manual: false, suggested: None }); }
                }
                _ => {}
            }
            // The lock prompt covers locked time, so mouse idleness is only measured while unlocked and out of a Teams call.
            let position = cursor_position();
            let in_call = !locked && crate::activity::device_in_use("microphone");
            if locked || in_call || position != cursor {
                if !locked && !in_call && now - last_move >= MIN_AWAY_SECS * 1000 && PENDING.lock().unwrap().is_none() {
                    ask(&app, Absence { start: last_move, end: now, lunch: false, manual: false, suggested: None });
                }
                cursor = position;
                last_move = now;
            }
            thread::sleep(POLL);
        }
    });
}

fn log_to_activitywatch(absence: &Absence, kind: &str, detail: &str) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(3)).build().map_err(|e| e.to_string())?;
    let host = env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
    let bucket = format!("aw-away-reason_{host}");
    let body = json!({ "client": "copilot-overlay", "type": "away.reason", "hostname": host });
    // 304 means the bucket already exists.
    let created = client.post(format!("{AW}/buckets/{bucket}")).json(&body).send().map_err(|e| e.to_string())?;
    if !created.status().is_success() && created.status().as_u16() != 304 {
        return Err(format!("ActivityWatch bucket error: {}", created.status()));
    }
    let start = DateTime::<Utc>::from_timestamp_millis(absence.start).ok_or("invalid start time")?;
    let event = json!([{
        "timestamp": start.to_rfc3339(),
        "duration": (absence.end - absence.start) as f64 / 1000.0,
        "data": { "status": "away", "reason": kind, "detail": detail },
    }]);
    client.post(format!("{AW}/buckets/{bucket}/events")).json(&event).send().map_err(|e| e.to_string())?
        .error_for_status().map(|_| ()).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn away_pending() -> Option<Absence> {
    PENDING.lock().unwrap().clone()
}

/// `kind` is restroom, coffee, lunch, assistance, custom or unknown; `detail` is the colleague or free text.
#[tauri::command]
pub fn away_submit(app: AppHandle, kind: String, detail: String, non_work: bool) -> Result<(), String> {
    let absence = PENDING.lock().unwrap().take();
    if let Some(window) = app.get_webview_window(LABEL) { let _ = window.close(); }
    let Some(absence) = absence else { return Ok(()) };
    if non_work { crate::workday::add_nonwork(&crate::open_db(&app)?, absence.start, absence.end)?; }
    log_to_activitywatch(&absence, &kind, &detail)
}

/// Duration (ms) of the most recent afk period in the local ActivityWatch afk bucket.
fn latest_afk_ms() -> Option<i64> {
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(3)).build().ok()?;
    let host = env::var("COMPUTERNAME").ok()?;
    let events: Vec<serde_json::Value> = client.get(format!("{AW}/buckets/aw-watcher-afk_{host}/events")).query(&[("limit", "20")])
        .send().ok()?.json().ok()?;
    let seconds = events.iter().find(|e| e["data"]["status"] == "afk")?["duration"].as_f64()?;
    Some((seconds * 1000.0) as i64).filter(|ms| *ms > 0)
}

/// Opens the away dialog by hand, ending now, with the latest afk period from ActivityWatch as a suggestion.
#[tauri::command]
pub async fn away_open_manual(app: AppHandle) -> Result<(), String> {
    let suggested = tauri::async_runtime::spawn_blocking(latest_afk_ms).await.map_err(|e| e.to_string())?;
    let now = crate::now_ms();
    ask(&app, Absence { start: now, end: now, lunch: false, manual: true, suggested });
    Ok(())
}

/// Sets how long the manually opened absence lasted, counted back from when the dialog was opened.
#[tauri::command]
pub fn away_set_duration(minutes: i64) -> Result<(), String> {
    let mut pending = PENDING.lock().unwrap();
    let absence = pending.as_mut().ok_or("no pending absence")?;
    absence.start = absence.end - minutes.clamp(1, 24 * 60) * 60_000;
    absence.manual = false;
    Ok(())
}

#[tauri::command]
pub fn away_cancel(app: AppHandle) {
    PENDING.lock().unwrap().take();
    if let Some(window) = app.get_webview_window(LABEL) { let _ = window.close(); }
}

#[tauri::command]
pub fn lunch_submit(app: AppHandle, worked: bool) -> Result<(), String> {
    PENDING.lock().unwrap().take();
    if let Some(window) = app.get_webview_window(LABEL) { let _ = window.close(); }
    crate::workday::set_lunch_answer(&crate::open_db(&app)?, worked)
}

#[tauri::command]
pub fn away_colleagues(app: AppHandle) -> Result<Vec<String>, String> {
    let json: Option<String> = crate::open_db(&app)?
        .query_row("SELECT value FROM settings WHERE key=?1", params![COLLEAGUES_KEY], |r| r.get(0))
        .optional().map_err(|e| e.to_string())?;
    Ok(json.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default())
}

#[tauri::command]
pub fn away_set_colleagues(app: AppHandle, names: Vec<String>) -> Result<(), String> {
    let json = serde_json::to_string(&names).map_err(|e| e.to_string())?;
    crate::open_db(&app)?
        .execute("INSERT OR REPLACE INTO settings (key,value) VALUES (?1,?2)", params![COLLEAGUES_KEY, json])
        .map(|_| ()).map_err(|e| e.to_string())
}
