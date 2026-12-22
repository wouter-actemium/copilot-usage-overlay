//! Keep-awake mode: blocks sleep and screen-off, and simulates idle-resetting input so auto-lock and
//! chat presence (Teams/Slack "away") are not triggered either.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::Duration,
};

static ENABLED: AtomicBool = AtomicBool::new(false);
const TICK: Duration = Duration::from_secs(5);

#[cfg(windows)]
fn apply(active: bool) {
    use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};
    unsafe {
        SetThreadExecutionState(if active { ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED } else { ES_CONTINUOUS });
    }
}

/// F15 has no visible effect in applications but resets the system idle timer.
#[cfg(windows)]
fn nudge_input() {
    extern "system" {
        fn keybd_event(key: u8, scan_code: u8, flags: u32, extra_info: usize);
    }
    const VK_F15: u8 = 0x7E;
    unsafe {
        keybd_event(VK_F15, 0, 0, 0);
        keybd_event(VK_F15, 0, 2, 0);
    }
}

#[cfg(not(windows))]
fn apply(_active: bool) {}

#[cfg(not(windows))]
fn nudge_input() {}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::SeqCst);
}

/// Execution state is per thread, so one dedicated thread owns it and refreshes it on every tick.
pub fn spawn() {
    thread::spawn(|| {
        let mut was_active = false;
        loop {
            // Paused while the computer is locked, resumed automatically on unlock.
            let active = ENABLED.load(Ordering::SeqCst) && !crate::away::is_locked();
            if active {
                apply(true);
                nudge_input();
            } else if was_active {
                apply(false);
            }
            was_active = active;
            thread::sleep(TICK);
        }
    });
}
