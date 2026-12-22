//! Reports Teams calls and the focused Teams chat to a local ActivityWatch server as heartbeats.
//! The Teams log files carry no call or chat events, so calls are detected through Windows' per-app microphone/camera
//! usage and chats through the title of the focused Teams window.

use reqwest::blocking::Client;
use serde_json::{json, Value};
use std::{env, thread, time::Duration};

const AW: &str = "http://localhost:5600/api/0";
const POLL: Duration = Duration::from_secs(5);
/// Heartbeats closer together than this (seconds) with equal data are merged into one event.
const PULSE: u32 = 15;
const CAPABILITIES: &str = r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore";
const TEAMS_PACKAGE: &str = "MSTeams_8wekyb3d8bbwe";

pub(crate) struct Bucket {
    id: String,
    kind: &'static str,
    created: bool,
}

impl Bucket {
    pub(crate) fn with_id(id: String, kind: &'static str) -> Self {
        Bucket { id, kind, created: false }
    }

    fn new(name: &str, kind: &'static str) -> Self {
        let host = env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
        Bucket { id: format!("aw-teams-{name}_{host}"), kind, created: false }
    }

    fn ensure(&mut self, client: &Client) -> bool {
        if !self.created {
            let host = env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".into());
            let body = json!({ "client": "copilot-overlay", "type": self.kind, "hostname": host });
            // 304 means the bucket already exists.
            self.created = client.post(format!("{AW}/buckets/{}", self.id)).json(&body).send()
                .map(|r| r.status().is_success() || r.status().as_u16() == 304).unwrap_or(false);
        }
        self.created
    }

    pub(crate) fn heartbeat(&mut self, client: &Client, data: Value) {
        if !self.ensure(client) { return; }
        let event = json!({ "timestamp": chrono::Utc::now().to_rfc3339(), "duration": 0, "data": data });
        if client.post(format!("{AW}/buckets/{}/heartbeat?pulsetime={PULSE}", self.id)).json(&event).send().is_err() {
            self.created = false;
        }
    }
}

/// True while Windows reports the device as currently held open by Teams (no stop time recorded yet).
#[cfg(windows)]
pub(crate) fn device_in_use(device: &str) -> bool {
    use winreg::{enums::HKEY_CURRENT_USER, RegKey};
    let path = format!(r"{CAPABILITIES}\{device}\{TEAMS_PACKAGE}");
    let Ok(key) = RegKey::predef(HKEY_CURRENT_USER).open_subkey(path) else { return false };
    key.get_value::<u64, _>("LastUsedTimeStart").unwrap_or(0) > 0 && key.get_value::<u64, _>("LastUsedTimeStop").unwrap_or(1) == 0
}

#[cfg(windows)]
fn foreground_title() -> String {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowTextW};
    let mut buffer = [0u16; 512];
    let length = unsafe { GetWindowTextW(GetForegroundWindow(), &mut buffer) };
    String::from_utf16_lossy(&buffer[..length.max(0) as usize])
}

#[cfg(not(windows))]
pub(crate) fn device_in_use(_device: &str) -> bool { false }

#[cfg(not(windows))]
fn foreground_title() -> String { String::new() }

/// Title of a still-open visible window, or `None` when the handle is stale.
#[cfg(windows)]
fn window_title(hwnd: isize) -> Option<String> {
    use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::{GetWindowTextW, IsWindow, IsWindowVisible}};
    let handle = HWND(hwnd as *mut _);
    unsafe {
        if !IsWindow(Some(handle)).as_bool() || !IsWindowVisible(handle).as_bool() { return None; }
        let mut buffer = [0u16; 512];
        let length = GetWindowTextW(handle, &mut buffer);
        Some(String::from_utf16_lossy(&buffer[..length.max(0) as usize]))
    }
}

#[cfg(not(windows))]
fn window_title(_hwnd: isize) -> Option<String> { None }

/// The handle Teams logged for its newest call/meeting window, e.g. `(hwnd=0x00bb18b6; ...) Start using placement storage "window-id+Meeting"`.
fn meeting_hwnd(log: &str) -> Option<isize> {
    let line = log.lines().rev().find(|l| l.contains("Start using placement storage \"window-id+Meeting\""))?;
    let hex = line.split("hwnd=0x").nth(1)?;
    let digits: String = hex.chars().take_while(char::is_ascii_hexdigit).collect();
    isize::from_str_radix(&digits, 16).ok()
}

fn newest_teams_log() -> Option<String> {
    let dir = env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)?
        .join("Packages").join(TEAMS_PACKAGE).join("LocalCache").join("Microsoft").join("MSTeams").join("Logs");
    let newest = std::fs::read_dir(dir).ok()?.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("MSTeams_") && e.file_name().to_string_lossy().ends_with(".log"))
        .max_by_key(|e| e.metadata().and_then(|m| m.modified()).ok())?;
    std::fs::read(newest.path()).ok().map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// Who or what the call is with: the first segment of the call window title, e.g. "Echo | Tenant | mail | Microsoft Teams".
fn call_name(title: &str) -> Option<String> {
    let parts: Vec<&str> = title.split(" | ").map(str::trim).collect();
    if parts.len() < 2 || parts[parts.len() - 1] != "Microsoft Teams" { return None; }
    Some(parts[0].to_owned()).filter(|name| !name.is_empty())
}

/// Resolves the call partner, re-reading the log only while no live call window is known.
fn call_partner(window: &mut Option<isize>) -> Option<String> {
    let title = window.and_then(window_title).or_else(|| {
        *window = newest_teams_log().and_then(|log| meeting_hwnd(&log));
        window.and_then(window_title)
    })?;
    call_name(&title)
}

/// The conversation name when the focused window is a Teams chat, e.g. "Chat | Jane Doe | Tenant | mail | Microsoft Teams".
/// Only the conversation name is kept; tenant and account segments are dropped.
fn chat_name(title: &str) -> Option<String> {
    let parts: Vec<&str> = title.split(" | ").map(str::trim).collect();
    if parts.len() < 3 || parts[0] != "Chat" || parts[parts.len() - 1] != "Microsoft Teams" { return None; }
    Some(parts[1].to_owned())
}

pub fn spawn() {
    thread::spawn(|| {
        let client = Client::builder().timeout(Duration::from_secs(3)).build().expect("http client");
        let mut calls = Bucket::new("call", "teams.call");
        let mut chats = Bucket::new("chat", "teams.chat");
        let mut call_window = None;
        loop {
            if device_in_use("microphone") {
                let partner = call_partner(&mut call_window);
                calls.heartbeat(&client, json!({ "status": "in-call", "with": partner, "camera": device_in_use("webcam") }));
            } else {
                call_window = None;
            }
            if let Some(name) = chat_name(&foreground_title()) {
                chats.heartbeat(&client, json!({ "status": "chat", "chat": name }));
            }
            thread::sleep(POLL);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{call_name, chat_name, meeting_hwnd};

    #[test]
    fn finds_newest_meeting_window_handle() {
        let log = "t <INFO> Window: (hwnd=0x00000010; name=a; tags=) Start using placement storage \"window-id+Meeting\"\n\
                   t <INFO> Window: (hwnd=0x000602ce; name=b; tags=Main) Start using placement storage \"window-id+Main\"\n\
                   t <INFO> Window: (hwnd=0x00bb18b6; name=c; tags=) Start using placement storage \"window-id+Meeting\"\n";
        assert_eq!(meeting_hwnd(log), Some(0x00bb18b6));
        assert_eq!(meeting_hwnd("nothing here"), None);
    }

    #[test]
    fn call_name_is_first_title_segment() {
        assert_eq!(call_name("Echo | VINCI Energies | me@example.com | Microsoft Teams").as_deref(), Some("Echo"));
        assert_eq!(call_name("index.html - Visual Studio Code"), None);
    }

    #[test]
    fn extracts_chat_name_only() {
        assert_eq!(chat_name("Chat | VAN DAMME Stef | VINCI Energies | me@example.com | Microsoft Teams").as_deref(), Some("VAN DAMME Stef"));
    }

    #[test]
    fn ignores_other_windows_and_views() {
        assert_eq!(chat_name("Calendar | VINCI Energies | me@example.com | Microsoft Teams"), None);
        assert_eq!(chat_name("Chat | Microsoft Teams"), None);
        assert_eq!(chat_name("index.html - Visual Studio Code"), None);
    }
}
