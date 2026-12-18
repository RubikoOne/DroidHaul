//! Preferences kept between runs in `%APPDATA%\DroidHaul\settings.txt` (one `key=value` per line).

use std::path::PathBuf;

use droidhaul::transfer::Conflict;

#[derive(Clone)]
pub struct Settings {
    pub local_dir: Option<PathBuf>,
    pub conflict: Conflict,
    pub verify: bool,
    pub show_hidden: bool,
    /// Use ADB when the device allows it.
    pub prefer_adb: bool,
    /// Names from the device root to the last folder shown.
    pub device_path: Vec<String>,
    /// Reopen the last folders on startup; when off they are neither saved nor restored.
    pub remember_folders: bool,
    pub split: f32,
    /// Look for a new version on GitHub when the app starts.
    pub check_updates: bool,
    /// Pinned folders on this PC.
    pub local_pins: Vec<PathBuf>,
    /// Pinned device folders, as names from the device root (storage first), so they work
    /// over MTP and ADB alike.
    pub device_pins: Vec<Vec<String>>,
    /// Each pane shows a grid of thumbnails rather than a list.
    pub local_grid: bool,
    pub device_grid: bool,
    pub backups: Vec<crate::backup::Backup>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            local_dir: None,
            conflict: Conflict::SkipSameSize,
            verify: false,
            show_hidden: false,
            prefer_adb: true,
            device_path: Vec::new(),
            remember_folders: true,
            split: 0.5,
            check_updates: true,
            local_pins: Vec::new(),
            device_pins: Vec::new(),
            local_grid: false,
            device_grid: false,
            backups: Vec::new(),
        }
    }
}

fn file() -> Option<PathBuf> {
    // A demo neither reads nor overwrites the real preferences.
    if droidhaul::demo::enabled() {
        return None;
    }
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("DroidHaul").join("settings.txt"))
}

impl Settings {
    pub fn load() -> Settings {
        let mut s = Settings::default();
        let Some(text) = file().and_then(|f| std::fs::read_to_string(f).ok()) else { return s };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            match key.trim() {
                "local_dir" if !value.is_empty() => s.local_dir = Some(PathBuf::from(value)),
                "conflict" => s.conflict = Conflict::from_key(value).unwrap_or(s.conflict),
                "verify" => s.verify = value == "1",
                "show_hidden" => s.show_hidden = value == "1",
                "prefer_adb" => s.prefer_adb = value != "0",
                "device_path" => s.device_path = value.split('/').filter(|p| !p.is_empty()).map(String::from).collect(),
                "remember_folders" => s.remember_folders = value != "0",
                "check_updates" => s.check_updates = value != "0",
                "split" => s.split = value.parse().unwrap_or(0.5f32).clamp(0.2, 0.8),
                "local_pin" if !value.is_empty() => s.local_pins.push(PathBuf::from(value)),
                "local_grid" => s.local_grid = value == "1",
                "device_grid" => s.device_grid = value == "1",
                "backup" => s.backups.extend(crate::backup::Backup::from_line(value)),
                "device_pin" => {
                    let names: Vec<String> = value.split('/').filter(|p| !p.is_empty()).map(String::from).collect();
                    if !names.is_empty() {
                        s.device_pins.push(names);
                    }
                }
                _ => {}
            }
        }
        if !s.remember_folders {
            s.local_dir = None;
            s.device_path.clear();
        }
        s
    }

    pub fn save(&self) {
        let Some(path) = file() else { return };
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        let flag = |b: bool| if b { "1" } else { "0" };
        let local_dir = if self.remember_folders {
            self.local_dir.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
        } else {
            String::new()
        };
        let device_path = if self.remember_folders { self.device_path.join("/") } else { String::new() };
        let mut text = format!(
            "local_dir={}\nconflict={}\nverify={}\nshow_hidden={}\nprefer_adb={}\ndevice_path={}\nremember_folders={}\nsplit={:.3}\ncheck_updates={}\n",
            local_dir,
            self.conflict.key(),
            flag(self.verify),
            flag(self.show_hidden),
            flag(self.prefer_adb),
            device_path,
            flag(self.remember_folders),
            self.split,
            flag(self.check_updates),
        );
        text += &format!("local_grid={}\ndevice_grid={}\n", flag(self.local_grid), flag(self.device_grid));
        for b in &self.backups {
            text += &format!("backup={}\n", b.to_line());
        }
        for p in &self.local_pins {
            text += &format!("local_pin={}\n", p.display());
        }
        for names in &self.device_pins {
            text += &format!("device_pin={}\n", names.join("/"));
        }
        let _ = std::fs::write(path, text);
    }
}
