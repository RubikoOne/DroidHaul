//! Saved backups: a device folder kept copied into a PC folder, run on demand.
//!
//! Each backup keeps a record of the files it has copied (one line per file, see
//! [`droidhaul::transfer::known_key`]) in `%APPDATA%\DroidHaul\backups\<id>.txt`, so a run
//! leaves out what earlier runs copied, even files since moved or renamed on the PC.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// One saved backup.
#[derive(Clone, Debug, PartialEq)]
pub struct Backup {
    /// Names its record file.
    pub id: String,
    /// The device it belongs to (its serial, or interface path) and its name.
    pub device_key: String,
    pub device_name: String,
    /// The device folder, as names from the device root (storage first).
    pub folder: Vec<String>,
    /// The PC folder it is copied into (as a folder of the same name inside it).
    pub pc: PathBuf,
    /// Delete each photo from the device once its copy is confirmed.
    pub remove_after: bool,
    /// When it last finished, in seconds since 1970.
    pub last_run: Option<u64>,
}

impl Backup {
    /// One settings line (tab separated, as none of the parts can hold a tab).
    pub fn to_line(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}",
            self.id,
            self.device_key,
            self.device_name,
            self.folder.join("/"),
            self.pc.display(),
            if self.remove_after { 1 } else { 0 },
            self.last_run.map(|t| t.to_string()).unwrap_or_default()
        )
    }

    pub fn from_line(line: &str) -> Option<Backup> {
        let p: Vec<&str> = line.split('\t').collect();
        if p.len() < 7 || p[0].is_empty() {
            return None;
        }
        Some(Backup {
            id: p[0].to_string(),
            device_key: p[1].to_string(),
            device_name: p[2].to_string(),
            folder: p[3].split('/').filter(|s| !s.is_empty()).map(String::from).collect(),
            pc: PathBuf::from(p[4]),
            remove_after: p[5] == "1",
            last_run: p[6].parse().ok(),
        })
    }

    /// "Camera → Photos".
    pub fn title(&self) -> String {
        let to = self.pc.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| self.pc.display().to_string());
        format!("{} → {to}", self.folder.last().map(String::as_str).unwrap_or("?"))
    }
}

fn dir() -> PathBuf {
    if droidhaul::demo::enabled() {
        return std::env::temp_dir().join("droidhaul-demo-backups");
    }
    std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("DroidHaul").join("backups")
}

fn record(id: &str) -> PathBuf {
    dir().join(format!("{id}.txt"))
}

pub fn new_id() -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    format!("{:x}{:05x}", t.as_secs(), t.subsec_micros())
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The files earlier runs of backup `id` copied.
pub fn known(id: &str) -> HashSet<String> {
    std::fs::read_to_string(record(id)).map(|t| t.lines().filter(|l| !l.is_empty()).map(String::from).collect()).unwrap_or_default()
}

/// Add the files a run confirmed to its record.
pub fn remember(id: &str, confirmed: &[(String, u64)]) -> std::io::Result<()> {
    if confirmed.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir())?;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(record(id))?;
    for (shown, size) in confirmed {
        writeln!(f, "{}", droidhaul::transfer::known_key(shown, *size))?;
    }
    Ok(())
}

pub fn forget(id: &str) {
    let _ = std::fs::remove_file(record(id));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_line_round_trips() {
        let b = Backup {
            id: "abc123".into(),
            device_key: "R5CX12345".into(),
            device_name: "Pixel 9 Pro".into(),
            folder: vec!["Internal shared storage".into(), "DCIM".into(), "Camera".into()],
            pc: PathBuf::from(r"D:\Photos\Phone"),
            remove_after: true,
            last_run: Some(1_797_000_000),
        };
        assert_eq!(Backup::from_line(&b.to_line()), Some(b.clone()));
        let fresh = Backup { remove_after: false, last_run: None, ..b };
        assert_eq!(Backup::from_line(&fresh.to_line()), Some(fresh.clone()));
        assert_eq!(fresh.title(), "Camera → Phone");
        assert_eq!(Backup::from_line("garbage"), None);
    }
}
