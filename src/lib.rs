//! DroidHaul: a reliable file transfer client for Android devices on Windows.
//!
//! `backend` is the common device interface, implemented by `mtp` (Windows Portable
//! Devices; any phone in "File transfer" mode) and `adb` (Android Debug Bridge; needs USB
//! debugging, much faster with many files). `transfer` runs verified, retrying jobs on top.

pub mod adb;
pub mod backend;
pub mod demo;
pub mod mtp;
pub mod thumbs;
pub mod transfer;
pub mod usb;

use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};

/// Format a byte count for display, e.g. `1.5 GB`.
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

/// Format a duration in seconds as `1:05:09` or `5:09`.
pub fn human_duration(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// `YYYY-MM-DD HH:MM` in this PC's time zone.
pub fn format_local_time(t: SystemTime) -> String {
    let Ok(since) = t.duration_since(UNIX_EPOCH) else { return String::new() };
    let ticks = (since.as_nanos() / 100) as u64 + 116_444_736_000_000_000;
    let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    unsafe {
        let mut utc = SYSTEMTIME::default();
        let mut local = SYSTEMTIME::default();
        if FileTimeToSystemTime(&ft, &mut utc).is_err() || SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).is_err() {
            return String::new();
        }
        format!("{:04}-{:02}-{:02} {:02}:{:02}", local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute)
    }
}
