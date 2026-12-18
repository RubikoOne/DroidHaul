//! A made-up phone for screenshots and demos (`DROIDHAUL_DEMO=1`): realistic folders and
//! file names, transfers at a believable speed, and no real device or personal data involved.
//!
//! File contents are not stored; a file is just a size, and reading it produces filler bytes.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow, bail};

use crate::backend::{Backend, Entry, Kind, Progress};
use crate::mtp::Cancelled;

/// Interface path the window uses for the demo device.
pub const DEMO_ID: &str = "droidhaul-demo";
pub const DEMO_NAME: &str = "Pixel 9 Pro";
/// The window lists MTP devices from this root.
const ROOT: &str = crate::mtp::ROOT_ID;
const STORAGE: &str = "s";

const CAPACITY: u64 = 256 << 30;
const USED_BY_OTHER_DATA: u64 = 82 << 30;
/// Copy speed, bytes per second: roughly what MTP manages over USB 3.
const RATE: f64 = 110_000_000.0;

pub fn enabled() -> bool {
    std::env::var_os("DROIDHAUL_DEMO").is_some()
}

#[derive(Clone)]
struct Node {
    name: String,
    parent: String,
    is_dir: bool,
    size: u64,
    modified: SystemTime,
}

struct Tree {
    nodes: BTreeMap<String, Node>,
    next: u64,
}

fn tree() -> &'static Mutex<Tree> {
    static TREE: OnceLock<Mutex<Tree>> = OnceLock::new();
    TREE.get_or_init(|| Mutex::new(build()))
}

/// Seconds since the epoch for a date late in 2026, plus an offset.
fn date(day_offset: u64, seconds: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(1_780_000_000 + day_offset * 86_400 + seconds)
}

/// A small deterministic number generator so the demo looks the same every time.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self, below: u64) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) % below
    }
}

fn build() -> Tree {
    let mut t = Tree { nodes: BTreeMap::new(), next: 1 };
    let storage = t.add(ROOT, "Internal storage", true, 0, date(0, 0));
    debug_assert_eq!(storage, STORAGE);
    let mut rng = Lcg(7);

    for name in ["Alarms", "Android", "Audiobooks", "Documents", "Download", "Movies", "Music", "Notifications", "Pictures", "Podcasts", "Recordings", "Ringtones"] {
        t.add(STORAGE, name, true, 0, date(rng.next(90), rng.next(86_400)));
    }
    let dcim = t.add(STORAGE, "DCIM", true, 0, date(118, 3600));
    let camera = t.add(&dcim, "Camera", true, 0, date(118, 3600));
    t.add(&dcim, "Screenshots", true, 0, date(117, 7200));

    // A few weeks of photos and the odd video, newest last.
    let mut day = 96;
    let mut photos = 0;
    while photos < 64 {
        let at = date(day, 9 * 3600 + rng.next(11 * 3600));
        let stamp = chrono_like(at);
        if rng.next(9) == 0 {
            t.add(&camera, &format!("PXL_{stamp}.mp4"), false, 60_000_000 + rng.next(240_000_000), at);
        } else {
            t.add(&camera, &format!("PXL_{stamp}.jpg"), false, 2_400_000 + rng.next(4_800_000), at);
        }
        photos += 1;
        if rng.next(3) == 0 {
            day += 1;
        }
    }

    let download = t.child(STORAGE, "Download").unwrap();
    for (name, size) in [("Boarding pass.pdf", 182_000), ("Lease agreement.pdf", 1_240_000), ("Podcast episode 112.mp3", 48_200_000), ("Holiday photos.zip", 412_000_000)] {
        t.add(&download, name, false, size, date(80 + rng.next(30), rng.next(86_400)));
    }
    let music = t.child(STORAGE, "Music").unwrap();
    for album in ["Field Recordings", "Late Night Sessions", "Northern Lights"] {
        let a = t.add(&music, album, true, 0, date(rng.next(60), 0));
        for track in 1..=9 {
            t.add(&a, &format!("{track:02} Track {track}.flac"), false, 22_000_000 + rng.next(18_000_000), date(rng.next(60), 0));
        }
    }
    t
}

/// `20261104_142233123` from a time, without a date library.
fn chrono_like(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).unwrap().as_secs();
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}_{:02}{:02}{:02}{:03}", rem / 3600, rem / 60 % 60, rem % 60, (secs * 7) % 1000)
}

impl Tree {
    fn add(&mut self, parent: &str, name: &str, is_dir: bool, size: u64, modified: SystemTime) -> String {
        let id = if parent == ROOT { STORAGE.to_string() } else { format!("n{}", self.next) };
        self.next += 1;
        self.nodes.insert(id.clone(), Node { name: name.into(), parent: parent.into(), is_dir, size, modified });
        id
    }

    fn child(&self, parent: &str, name: &str) -> Option<String> {
        self.nodes.iter().find(|(_, n)| n.parent == parent && n.name.eq_ignore_ascii_case(name)).map(|(id, _)| id.clone())
    }

    fn entry(&self, id: &str) -> Option<Entry> {
        let n = self.nodes.get(id)?;
        Some(Entry { id: id.into(), name: n.name.clone(), is_dir: n.is_dir, size: n.size, modified: Some(n.modified) })
    }
}

/// Move `size` bytes at the demo rate, reporting progress in 1 MB steps.
fn pace(size: u64, progress: &mut Progress, mut each: impl FnMut(usize) -> Result<()>) -> Result<()> {
    const STEP: u64 = 1 << 20;
    let mut left = size;
    while left > 0 {
        let n = left.min(STEP);
        std::thread::sleep(Duration::from_secs_f64(n as f64 / RATE));
        each(n as usize)?;
        if !progress(n) {
            bail!(Cancelled);
        }
        left -= n;
    }
    Ok(())
}

pub struct DemoDevice;

impl Backend for DemoDevice {
    fn kind(&self) -> Kind {
        Kind::Mtp
    }

    fn root(&self) -> Entry {
        Entry { id: ROOT.into(), name: DEMO_NAME.into(), is_dir: true, size: 0, modified: None }
    }

    fn list(&self, dir_id: &str) -> Result<Vec<Entry>> {
        let t = tree().lock().unwrap();
        let mut v: Vec<Entry> = t.nodes.iter().filter(|(_, n)| n.parent == dir_id).filter_map(|(id, _)| t.entry(id)).collect();
        crate::backend::sort_entries(&mut v);
        Ok(v)
    }

    fn stat(&self, id: &str) -> Result<Entry> {
        tree().lock().unwrap().entry(id).ok_or_else(|| anyhow!("not found"))
    }

    fn space(&self, _storage_id: &str) -> Option<(u64, u64)> {
        let t = tree().lock().unwrap();
        let files: u64 = t.nodes.values().map(|n| n.size).sum();
        Some((CAPACITY, CAPACITY - USED_BY_OTHER_DATA - files))
    }

    fn download(&self, entry: &Entry, out: &mut dyn Write, progress: &mut Progress) -> Result<u64> {
        let size = self.stat(&entry.id)?.size;
        let filler = vec![0x5Au8; 1 << 20];
        pace(size, progress, |n| Ok(out.write_all(&filler[..n])?))?;
        Ok(size)
    }

    fn upload(
        &self,
        parent_id: &str,
        name: &str,
        src: &mut dyn Read,
        size: u64,
        modified: Option<SystemTime>,
        progress: &mut Progress,
    ) -> Result<String> {
        let mut buf = vec![0u8; 1 << 20];
        pace(size, progress, |n| Ok(src.read_exact(&mut buf[..n])?))?;
        let mut t = tree().lock().unwrap();
        if t.child(parent_id, name).is_some() {
            bail!("'{name}' already exists");
        }
        Ok(t.add(parent_id, name, false, size, modified.unwrap_or_else(SystemTime::now)))
    }

    fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        let mut t = tree().lock().unwrap();
        if t.child(parent_id, name).is_some() {
            bail!("'{name}' already exists");
        }
        Ok(t.add(parent_id, name, true, 0, SystemTime::now()))
    }

    fn delete(&self, entry: &Entry) -> Result<()> {
        let mut t = tree().lock().unwrap();
        let mut stack = vec![entry.id.clone()];
        while let Some(id) = stack.pop() {
            stack.extend(t.nodes.iter().filter(|(_, n)| n.parent == id).map(|(c, _)| c.clone()));
            t.nodes.remove(&id);
        }
        Ok(())
    }

    fn rename(&self, entry: &Entry, new_name: &str) -> Result<String> {
        let mut t = tree().lock().unwrap();
        let node = t.nodes.get_mut(&entry.id).ok_or_else(|| anyhow!("not found"))?;
        node.name = new_name.into();
        Ok(entry.id.clone())
    }

    /// Made-up previews: a soft gradient per photo, upright or sideways like real ones.
    fn thumbnail(&self, entry: &Entry) -> Result<Option<crate::thumbs::Encoded>> {
        use crate::thumbs;
        if entry.is_dir || !(thumbs::is_image(&entry.name) || thumbs::is_video(&entry.name)) {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(15));
        let seed = entry.name.bytes().fold(7u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
        let (w, h) = (160u32, 120u32);
        let base = [(seed % 160 + 60) as f32, (seed / 7 % 160 + 60) as f32, (seed / 49 % 160 + 60) as f32];
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let t = (x + y) as f32 / (w + h) as f32;
                let sky = y < h / 2;
                for c in base {
                    rgba.push(if sky { (c * (0.6 + 0.4 * t)) as u8 } else { (c * 0.45 * (1.2 - t)) as u8 });
                }
                rgba.push(255);
            }
        }
        let orientation = if seed % 4 == 0 { 6 } else { 1 };
        Ok(Some(thumbs::Encoded { bytes: thumbs::bmp(&thumbs::Image { width: w, height: h, rgba }), orientation }))
    }

    fn move_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        let mut t = tree().lock().unwrap();
        if t.child(dest_id, name).is_some() {
            bail!("'{name}' already exists");
        }
        let node = t.nodes.get_mut(&entry.id).ok_or_else(|| anyhow!("not found"))?;
        node.parent = dest_id.into();
        node.name = name.into();
        Ok(true)
    }

    fn copy_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        let mut t = tree().lock().unwrap();
        if t.child(dest_id, name).is_some() {
            bail!("'{name}' already exists");
        }
        let mut todo = vec![(entry.id.clone(), dest_id.to_string(), Some(name.to_string()))];
        while let Some((id, parent, rename)) = todo.pop() {
            let node = t.nodes.get(&id).cloned().ok_or_else(|| anyhow!("not found"))?;
            let copy = t.add(&parent, rename.as_deref().unwrap_or(&node.name), node.is_dir, node.size, node.modified);
            let children: Vec<String> = t.nodes.iter().filter(|(_, n)| n.parent == id).map(|(c, _)| c.clone()).collect();
            todo.extend(children.into_iter().map(|c| (c, copy.clone(), None)));
        }
        Ok(true)
    }

    fn is_disconnect(&self, _err: &anyhow::Error) -> bool {
        false
    }
}

/// Files for the PC side of a demo: a folder of a few earlier phone backups.
/// Returns the folder to show.
pub fn make_local_folder() -> std::io::Result<std::path::PathBuf> {
    let root = std::env::temp_dir().join("DroidHaul demo").join("Pictures").join("Phone backup");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root)?;
    for (i, name) in ["2026-09 Lake trip", "2026-10 Birthday", "Wallpapers"].into_iter().enumerate() {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir)?;
        set_folder_time(&dir, date(100 + 9 * i as u64, 15 * 3600));
    }
    for (i, (name, kb)) in [("PXL_20261012_101544210.jpg", 3900), ("PXL_20261012_102010877.jpg", 4100), ("PXL_20261015_184402316.mp4", 96_000)]
        .into_iter()
        .enumerate()
    {
        let f = std::fs::File::create(root.join(name))?;
        f.set_len(kb * 1024)?;
        f.set_modified(date(126 + 2 * i as u64, 10 * 3600 + 900 * i as u64))?;
    }
    Ok(root)
}

/// Folders need backup semantics to be opened for setting their time on Windows.
fn set_folder_time(dir: &std::path::Path, t: SystemTime) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    if let Ok(f) = std::fs::OpenOptions::new().write(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS).open(dir) {
        let _ = f.set_modified(t);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn camera_names_look_like_pixel_files() {
        let t = build();
        let dcim = t.child(STORAGE, "DCIM").unwrap();
        let camera = t.child(&dcim, "Camera").unwrap();
        let names: Vec<_> = t.nodes.values().filter(|n| n.parent == camera).map(|n| n.name.clone()).collect();
        assert_eq!(names.len(), 64);
        assert!(names.iter().all(|n| n.starts_with("PXL_2026") && (n.ends_with(".jpg") || n.ends_with(".mp4"))), "{names:?}");
    }
}
