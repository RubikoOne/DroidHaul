//! Transfer jobs: plan everything first, then copy one item per [`Job::step`] call.
//!
//! The step-wise design lets the owner of the device thread answer folder listings between
//! files, pause a job, and wait out a disconnect without losing its place.
//!
//! Every copied file is checked: its size at the destination must match the source, and
//! with [`Options::verify`] its contents are read back and compared byte for byte. A failed
//! file is retried; a failure that persists is recorded and the job moves on. Nothing is
//! ever reported as copied unless it is at the destination in full.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, bail};

use crate::backend::{Backend, Entry};
use crate::mtp::Cancelled;

/// Suffix for files being downloaded; renamed to the real name only once complete.
pub const PART_SUFFIX: &str = ".droidhaul-part";

/// What to do when the destination already has an item with the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    /// Skip when the sizes match (it is already there), otherwise replace it.
    SkipSameSize,
    /// Never touch existing files.
    Skip,
    /// Always replace.
    Replace,
    /// Copy under a new name such as `photo (2).jpg`.
    KeepBoth,
}

impl Conflict {
    pub const ALL: [Conflict; 4] = [Conflict::SkipSameSize, Conflict::Skip, Conflict::Replace, Conflict::KeepBoth];

    pub fn label(self) -> &'static str {
        match self {
            Conflict::SkipSameSize => "Skip identical, replace different",
            Conflict::Skip => "Skip existing files",
            Conflict::Replace => "Replace existing files",
            Conflict::KeepBoth => "Keep both (rename new copy)",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Conflict::SkipSameSize => "skip-same-size",
            Conflict::Skip => "skip",
            Conflict::Replace => "replace",
            Conflict::KeepBoth => "keep-both",
        }
    }

    pub fn from_key(s: &str) -> Option<Conflict> {
        Conflict::ALL.into_iter().find(|c| c.key() == s)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Options {
    pub conflict: Conflict,
    /// Read every copied file back and compare it byte for byte (about twice as slow).
    pub verify: bool,
    /// Extra attempts for a file that fails.
    pub retries: u32,
    /// Move rather than copy: once a file is confirmed at the destination, delete the
    /// original, then any source folders left empty.
    pub remove_source: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options { conflict: Conflict::SkipSameSize, verify: false, retries: 3, remove_source: false }
    }
}

/// A device folder, with the names leading to it so it can be found again after a reconnect.
#[derive(Clone, Debug)]
pub struct RemoteDir {
    pub id: String,
    /// Names from the device root, starting with the storage name.
    pub path: Vec<String>,
    pub storage_id: String,
}

/// A device item together with its path of names from the device root (including its own).
#[derive(Clone, Debug)]
pub struct RemoteItem {
    pub entry: Entry,
    pub path: Vec<String>,
}

#[derive(Clone, Debug)]
pub enum Spec {
    Upload { sources: Vec<PathBuf>, dest: RemoteDir },
    Download { sources: Vec<RemoteItem>, dest: PathBuf },
    Delete { targets: Vec<RemoteItem> },
    /// Copy or move items into another folder of the same device.
    Within { sources: Vec<RemoteItem>, dest: RemoteDir },
}

impl Spec {
    pub fn title(&self) -> String {
        let count = |n: usize| if n == 1 { "1 item".to_string() } else { format!("{n} items") };
        match self {
            Spec::Upload { sources, dest } => {
                let what = match sources.as_slice() {
                    [one] => format!("'{}'", one.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()),
                    many => count(many.len()),
                };
                format!("Copy {what} to {}", dest.path.last().map(String::as_str).unwrap_or("device"))
            }
            Spec::Download { sources, dest } => {
                let what = match sources.as_slice() {
                    [one] => format!("'{}'", one.entry.name),
                    many => count(many.len()),
                };
                let into = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| dest.display().to_string());
                format!("Copy {what} to {into}")
            }
            Spec::Delete { targets } => match targets.as_slice() {
                [one] => format!("Delete '{}'", one.entry.name),
                many => format!("Delete {}", count(many.len())),
            },
            Spec::Within { sources, dest } => {
                let what = match sources.as_slice() {
                    [one] => format!("'{}'", one.entry.name),
                    many => count(many.len()),
                };
                format!("Copy {what} to {}", dest.path.last().map(String::as_str).unwrap_or("device"))
            }
        }
    }

    /// The device folder this job writes into, if it writes to the device.
    fn remote_dest(&self) -> Option<&RemoteDir> {
        match self {
            Spec::Upload { dest, .. } | Spec::Within { dest, .. } => Some(dest),
            _ => None,
        }
    }

    pub fn is_upload(&self) -> bool {
        matches!(self, Spec::Upload { .. })
    }
}

// ---------------------------------------------------------------------------
// Shared state between the device thread (which runs jobs) and whoever displays them

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Queued,
    Scanning,
    Copying,
    Paused,
    WaitingForDevice,
    Done,
    Cancelled,
    Stopped,
}

impl Phase {
    pub fn finished(self) -> bool {
        matches!(self, Phase::Done | Phase::Cancelled | Phase::Stopped)
    }
}

#[derive(Clone, Debug)]
pub struct Problem {
    pub path: String,
    pub message: String,
    pub failed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub phase: Phase,
    pub folders_scanned: u64,
    pub total_files: u64,
    pub total_bytes: u64,
    /// Files copied (and verified).
    pub copied_files: u64,
    pub copied_bytes: u64,
    pub skipped_files: u64,
    pub failed_files: u64,
    /// Bytes accounted for so far (copied, skipped or failed), for the progress bar.
    pub processed_bytes: u64,
    /// Bytes moved in the current attempt, counted into the rate.
    pub moved_bytes: u64,
    pub current: String,
    pub current_size: u64,
    pub current_done: u64,
    pub started: Option<Instant>,
    pub finished: Option<Instant>,
    /// Smoothed transfer rate in bytes per second.
    pub rate: f64,
    pub problems: Vec<Problem>,
    pub retries: u64,
    /// Moves: originals that stayed where they were although their copy is fine.
    pub kept_originals: u64,
    /// Backups: files left out because an earlier run already copied them.
    pub known_skipped: u64,
    /// Backups: every file confirmed at the destination in this run, as (path shown,
    /// size). Filled in when the job ends.
    pub confirmed: Vec<(String, u64)>,
    pub summary: String,
}

impl Snapshot {
    pub fn fraction(&self) -> f32 {
        if self.total_bytes > 0 {
            ((self.processed_bytes + self.current_done) as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        } else if self.total_files > 0 {
            ((self.copied_files + self.skipped_files + self.failed_files) as f32 / self.total_files as f32).clamp(0.0, 1.0)
        } else if self.phase.finished() {
            1.0
        } else {
            0.0
        }
    }

    /// Seconds left at the current rate, once there is enough to go on.
    pub fn eta(&self) -> Option<f64> {
        let left = self.total_bytes.saturating_sub(self.processed_bytes + self.current_done);
        (self.rate > 1.0 && self.phase == Phase::Copying).then(|| left as f64 / self.rate)
    }
}

/// Run / pause / cancel flag shared between the UI and the device thread.
#[derive(Default)]
pub struct Control(AtomicU8);

impl Control {
    pub fn pause(&self) {
        let _ = self.0.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst);
    }
    pub fn resume(&self) {
        let _ = self.0.compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
    pub fn cancel(&self) {
        self.0.store(2, Ordering::SeqCst);
    }
    pub fn paused(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 1
    }
    pub fn cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst) == 2
    }
}

// ---------------------------------------------------------------------------
// The job

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// More to do; call `step` again.
    Continue,
    /// The device went away. Reconnect, call [`Job::reconnected`], then `step` again.
    Disconnected,
    Finished,
}

/// A device folder that an upload writes into.
struct Node {
    parent: Option<usize>,
    name: String,
    id: Option<String>,
    /// Lower-cased name -> entry, read when first needed.
    listing: Option<HashMap<String, Entry>>,
    failed: Option<String>,
}

enum Kind {
    /// `src` is the PC folder it mirrors, removed after a move once it is empty.
    MakeRemoteDir { node: usize, src: Option<PathBuf> },
    /// `redo` names a copy that failed the final check and must be replaced whatever the
    /// conflict setting says.
    Upload { src: PathBuf, node: usize, redo: Option<String> },
    /// `src` is the device folder it mirrors, removed after a move once it is empty.
    MakeLocalDir { path: PathBuf, src: Option<RemoteItem> },
    Download { item: RemoteItem, dest: PathBuf },
    Delete { item: RemoteItem },
    /// One picked item of a copy or move within the device, into the root node.
    Within { item: RemoteItem },
    /// Relaying through the PC (the device can't copy or move by itself): first leg, the
    /// file into a temporary folder; an `Upload` of that file follows.
    Fetch { item: RemoteItem, dest: PathBuf },
    /// Relaying a device folder: make `node` and queue its contents.
    RelayDir { item: RemoteItem, node: usize },
}

/// Removing an original after a move.
#[derive(Clone)]
enum Cleanup {
    LocalFile(PathBuf, String),
    LocalDir(PathBuf),
    DeviceFile(RemoteItem, String),
    DeviceDir(RemoteItem),
}

struct Item {
    kind: Kind,
    /// Path shown to the user, relative to what they picked.
    shown: String,
    size: u64,
}

struct ScanTask {
    dir: RemoteItem,
    local: PathBuf,
    shown: String,
}

enum Outcome {
    Copied,
    /// A folder created or merged into; not counted as a file.
    Folder,
    Skipped(String),
    /// Skipped because an identical file is already there: as good as copied for a move.
    Same(String),
    Failed(String),
}

pub struct Job {
    pub id: u64,
    pub spec: Spec,
    pub opts: Options,
    pub title: String,
    pub control: Arc<Control>,
    pub snap: Arc<Mutex<Snapshot>>,
    planned: bool,
    scan: VecDeque<ScanTask>,
    /// Local names already used per download folder (lower-cased), to keep distinct device
    /// names distinct on Windows.
    local_names: HashMap<PathBuf, HashSet<String>>,
    items: Vec<Item>,
    next: usize,
    attempt: u32,
    nodes: Vec<Node>,
    rate_mark: (Instant, u64),
    stop: Option<String>,
    /// Files uploaded per destination folder, checked against a fresh listing at the end:
    /// node -> (name on the device, size, item index).
    landed: HashMap<usize, Vec<(String, u64, usize)>>,
    /// How often each item was re-copied after failing the final check.
    redone: HashMap<usize, u32>,
    /// Device object IDs from planning may be out of date (after a reconnect, or after
    /// switching from ADB to MTP); look items up again by path.
    ids_stale: bool,
    /// The device refused to rename a file; upload under final names directly.
    no_rename: bool,
    /// Items whose copy is confirmed at the destination (moves remove their originals).
    confirmed: HashSet<usize>,
    cleanup: Option<VecDeque<Cleanup>>,
    /// The device can't copy or move by itself: relay through the PC.
    no_native: bool,
    /// Relayed files in the temporary folder -> the device item they came from.
    relay_src: HashMap<PathBuf, RemoteItem>,
    relay_count: usize,
    /// Backups: files copied by earlier runs, as `known_key(path shown, size)`.
    known: HashSet<String>,
    /// Report confirmed files in the snapshot when the job ends.
    track: bool,
}

/// How a backup remembers a file it has copied: its path below the backed-up folder's
/// parent, and its size.
pub fn known_key(shown: &str, size: u64) -> String {
    format!("{}\t{size}", shown.to_lowercase())
}

/// Files at least this big go up under a temporary name and are renamed once complete, so
/// an interrupted copy (cable pulled, app closed, adb killed) never leaves a partial file
/// under the real name. Smaller files take too little time for the extra rename to pay.
const TEMP_NAME_MIN: u64 = 8 * 1024 * 1024;

/// Files up to this size go into batches when the backend supports them.
const BATCH_FILE_MAX: u64 = 1024 * 1024;
const BATCH_BYTES_MAX: u64 = 8 * 1024 * 1024;

impl Job {
    pub fn new(id: u64, spec: Spec, opts: Options) -> Job {
        let mut title = spec.title();
        if opts.remove_source && !matches!(spec, Spec::Delete { .. }) {
            title = title.replacen("Copy", "Move", 1);
        }
        let mut nodes = Vec::new();
        if let Some(dest) = spec.remote_dest() {
            nodes.push(Node {
                parent: None,
                name: dest.path.last().cloned().unwrap_or_default(),
                id: Some(dest.id.clone()),
                listing: None,
                failed: None,
            });
        }
        Job {
            id,
            spec,
            opts,
            title,
            control: Arc::new(Control::default()),
            snap: Arc::new(Mutex::new(Snapshot::default())),
            planned: false,
            scan: VecDeque::new(),
            local_names: HashMap::new(),
            items: Vec::new(),
            next: 0,
            attempt: 0,
            nodes,
            rate_mark: (Instant::now(), 0),
            stop: None,
            landed: HashMap::new(),
            redone: HashMap::new(),
            ids_stale: false,
            no_rename: false,
            confirmed: HashSet::new(),
            cleanup: None,
            no_native: false,
            relay_src: HashMap::new(),
            relay_count: 0,
            known: HashSet::new(),
            track: false,
        }
    }

    /// Make this a backup run: leave out files in `known` (see [`known_key`]), and list
    /// the files it confirms in [`Snapshot::confirmed`] when it ends.
    pub fn backup(&mut self, known: HashSet<String>) {
        self.known = known;
        self.track = true;
    }

    pub fn snapshot(&self) -> Snapshot {
        self.snap.lock().unwrap().clone()
    }

    fn update(&self, f: impl FnOnce(&mut Snapshot)) {
        f(&mut self.snap.lock().unwrap());
    }

    /// Mark the job as waiting for the device, or back to work.
    pub fn set_waiting(&self, waiting: bool) {
        self.update(|s| {
            if waiting {
                s.phase = Phase::WaitingForDevice;
            } else if s.phase == Phase::WaitingForDevice {
                s.phase = if self.planned { Phase::Copying } else { Phase::Scanning };
            }
        });
    }

    pub fn set_paused(&self, paused: bool) {
        self.update(|s| {
            if paused && !s.phase.finished() {
                s.phase = Phase::Paused;
            } else if !paused && s.phase == Phase::Paused {
                s.phase = if self.planned { Phase::Copying } else { Phase::Scanning };
            }
        });
    }

    /// Forget device object IDs, which may have changed across a reconnect (MTP).
    /// They are looked up again by name.
    pub fn reconnected(&mut self) {
        self.ids_stale = true;
        for node in self.nodes.iter_mut().skip(1) {
            node.id = None;
            node.listing = None;
        }
        if let Some(root) = self.nodes.first_mut() {
            root.listing = None;
            root.id = None;
        }
        self.set_waiting(false);
    }

    /// Stop with a cancelled state.
    pub fn cancel_now(&mut self) {
        self.finish(Phase::Cancelled);
    }

    pub fn step(&mut self, dev: &dyn Backend) -> Step {
        if self.control.cancelled() {
            self.finish(Phase::Cancelled);
            return Step::Finished;
        }
        if self.snap.lock().unwrap().phase.finished() {
            return Step::Finished;
        }
        self.update(|s| {
            if s.started.is_none() {
                s.started = Some(Instant::now());
            }
        });

        if !self.planned {
            return match self.plan_step(dev) {
                Ok(()) => Step::Continue,
                Err(e) if is_cancel(&e) => {
                    self.finish(Phase::Cancelled);
                    Step::Finished
                }
                Err(e) if dev.is_disconnect(&e) => Step::Disconnected,
                Err(e) => {
                    self.update(|s| s.summary = format!("Could not start: {e:#}"));
                    self.finish(Phase::Stopped);
                    Step::Finished
                }
            };
        }

        if let Some(reason) = self.stop.clone() {
            // Fail everything that is left in one go (device full and the like).
            while self.next < self.items.len() {
                let item = &self.items[self.next];
                let (shown, size) = (item.shown.clone(), item.size);
                self.record(&shown, size, Outcome::Failed(reason.clone()));
                self.next += 1;
            }
        }
        if self.next >= self.items.len() {
            // Uploads end with a check of every destination folder; anything missing or
            // short goes back into the queue.
            if let Some(&node) = self.landed.keys().next() {
                return match self.check_folder(dev, node) {
                    Ok(()) => Step::Continue,
                    Err(e) if dev.is_disconnect(&e) => {
                        self.set_waiting(true);
                        Step::Disconnected
                    }
                    Err(e) => {
                        // Could not list it: report rather than claim success.
                        for (name, size, _) in self.landed.remove(&node).unwrap_or_default() {
                            self.update(|s| {
                                s.copied_files -= 1;
                                s.copied_bytes -= size;
                                s.failed_files += 1;
                                s.problems.push(Problem {
                                    path: name,
                                    message: format!("could not confirm the copy: {e:#}"),
                                    failed: true,
                                });
                            });
                        }
                        Step::Continue
                    }
                };
            }
            // A move ends by removing the originals of everything confirmed.
            if self.opts.remove_source && !matches!(self.spec, Spec::Delete { .. }) {
                if self.cleanup.is_none() {
                    self.cleanup = Some(self.plan_cleanup());
                }
                if let Some(c) = self.cleanup.as_mut().unwrap().pop_front() {
                    return match self.clean(dev, c.clone()) {
                        Ok(()) => Step::Continue,
                        Err(e) if dev.is_disconnect(&e) => {
                            self.cleanup.as_mut().unwrap().push_front(c);
                            self.set_waiting(true);
                            Step::Disconnected
                        }
                        Err(_) => Step::Continue,
                    };
                }
            }
            self.finish(Phase::Done);
            return Step::Finished;
        }

        if self.attempt == 0 && !self.opts.verify && dev.batch_size() > 1 {
            let handled = match &self.items[self.next].kind {
                Kind::Upload { redo: None, .. } => self.upload_batch(dev),
                Kind::Download { .. } => self.download_batch(dev),
                _ => 0,
            };
            if handled > 0 {
                return Step::Continue;
            }
        }

        let index = self.next;
        let (shown, size) = (self.items[index].shown.clone(), self.items[index].size);
        self.update(|s| {
            s.phase = Phase::Copying;
            s.current = shown.clone();
            s.current_size = size;
            s.current_done = 0;
        });

        match self.run_item(dev, index) {
            Ok(outcome) => {
                // Uploads are confirmed by the final folder check instead.
                let confirmed = matches!(
                    (&self.items[index].kind, &outcome),
                    (Kind::Download { .. }, Outcome::Copied | Outcome::Same(_)) | (Kind::Upload { .. } | Kind::Within { .. }, Outcome::Same(_))
                );
                if confirmed {
                    self.confirmed.insert(index);
                }
                self.record(&shown, size, outcome);
                self.next += 1;
                self.attempt = 0;
                Step::Continue
            }
            Err(e) if is_cancel(&e) => {
                self.undo_current_bytes();
                self.finish(Phase::Cancelled);
                Step::Finished
            }
            Err(e) if dev.is_disconnect(&e) => {
                self.undo_current_bytes();
                self.set_waiting(true);
                Step::Disconnected
            }
            Err(e) => {
                self.undo_current_bytes();
                let message = format!("{e:#}");
                if is_out_of_space(&message) {
                    let full = if self.spec.is_upload() { "the device is full" } else { "this PC's drive is full" };
                    self.stop = Some(full.into());
                    self.record(&shown, size, Outcome::Failed(message));
                    self.next += 1;
                    return Step::Continue;
                }
                self.attempt += 1;
                if self.attempt <= self.opts.retries {
                    self.update(|s| s.retries += 1);
                    std::thread::sleep(Duration::from_millis(250 * self.attempt as u64));
                } else {
                    self.record(&shown, size, Outcome::Failed(message));
                    self.next += 1;
                    self.attempt = 0;
                }
                Step::Continue
            }
        }
    }

    fn undo_current_bytes(&self) {
        self.update(|s| {
            s.moved_bytes = s.moved_bytes.saturating_sub(s.current_done);
            s.current_done = 0;
        });
    }

    fn record(&self, shown: &str, size: u64, outcome: Outcome) {
        self.update(|s| {
            s.processed_bytes += size;
            s.current_done = 0;
            match outcome {
                Outcome::Copied => {
                    s.copied_files += 1;
                    s.copied_bytes += size;
                }
                Outcome::Folder => {}
                Outcome::Skipped(reason) | Outcome::Same(reason) => {
                    s.skipped_files += 1;
                    s.problems.push(Problem { path: shown.to_string(), message: reason, failed: false });
                }
                Outcome::Failed(error) => {
                    s.failed_files += 1;
                    s.problems.push(Problem { path: shown.to_string(), message: error, failed: true });
                }
            }
        });
    }

    fn finish(&mut self, phase: Phase) {
        let is_delete = matches!(self.spec, Spec::Delete { .. });
        let noun = if matches!(self.spec, Spec::Within { .. }) { "item" } else { "file" };
        let verb = if self.opts.remove_source && !is_delete { "moved" } else { "copied" };
        let relay = self.relay_root();
        if relay.exists() {
            let _ = fs::remove_dir_all(&relay);
        }
        let confirmed: Vec<(String, u64)> = if self.track {
            let mut v: Vec<(String, u64)> = self.confirmed.iter().map(|&i| (self.items[i].shown.clone(), self.items[i].size)).collect();
            v.sort();
            v
        } else {
            Vec::new()
        };
        self.update(|s| {
            if !s.phase.finished() {
                s.confirmed = confirmed;
            }
            if s.phase.finished() {
                return;
            }
            s.phase = phase;
            s.finished = Some(Instant::now());
            s.current.clear();
            let mut parts = vec![if is_delete {
                format!("{} deleted", plural(s.copied_files, "item"))
            } else {
                format!("{} {verb}", plural(s.copied_files, noun))
            }];
            if !is_delete {
                parts[0] += &format!(" ({})", crate::human_size(s.copied_bytes));
            }
            if s.skipped_files > 0 {
                parts.push(format!("{} skipped", s.skipped_files));
            }
            if s.kept_originals > 0 {
                parts.push(format!("{} originals kept", s.kept_originals));
            }
            if s.known_skipped > 0 {
                parts.push(format!("{} backed up before", s.known_skipped));
            }
            if s.failed_files > 0 {
                parts.push(format!("{} FAILED", s.failed_files));
            }
            let head = match phase {
                Phase::Cancelled => "Cancelled: ",
                Phase::Stopped if !s.summary.is_empty() => return,
                Phase::Stopped => "Stopped: ",
                _ => "",
            };
            s.summary = format!("{head}{}", parts.join(", "));
        });
    }

    /// Progress callback for the item being copied. Also keeps the rate up to date.
    fn bytes(&mut self, n: u64) -> bool {
        let mut s = self.snap.lock().unwrap();
        s.current_done += n;
        s.moved_bytes += n;
        let (at, mark) = self.rate_mark;
        let dt = at.elapsed().as_secs_f64();
        if dt >= 0.5 {
            let instant = (s.moved_bytes.saturating_sub(mark)) as f64 / dt;
            s.rate = if s.rate == 0.0 { instant } else { s.rate * 0.6 + instant * 0.4 };
            self.rate_mark = (Instant::now(), s.moved_bytes);
        }
        !self.control.cancelled()
    }

    // -----------------------------------------------------------------------
    // Planning

    fn plan_step(&mut self, dev: &dyn Backend) -> Result<()> {
        self.update(|s| s.phase = Phase::Scanning);
        match self.spec.clone() {
            Spec::Upload { sources, dest } => {
                for src in &sources {
                    let name = file_name(src)?;
                    self.plan_local(src, 0, name.clone())?;
                }
                self.check_space(dev, &dest)?;
                self.planned = true;
            }
            Spec::Within { sources, .. } => {
                for t in sources {
                    let shown = t.entry.name.clone();
                    let size = if t.entry.is_dir { 0 } else { t.entry.size };
                    self.items.push(Item { kind: Kind::Within { item: t }, shown, size: 0 });
                    self.update(|s| {
                        s.total_files += 1;
                        s.total_bytes += size;
                    });
                }
                self.planned = true;
            }
            Spec::Delete { targets } => {
                for t in targets {
                    let shown = t.entry.name.clone();
                    self.items.push(Item { kind: Kind::Delete { item: t }, shown, size: 0 });
                }
                self.update(|s| s.total_files = self.items.len() as u64);
                self.planned = true;
            }
            Spec::Download { sources, dest } => {
                if self.scan.is_empty() && self.items.is_empty() {
                    fs::create_dir_all(&dest).with_context(|| format!("could not create {}", dest.display()))?;
                    for src in sources {
                        // Known only by its path (a saved backup): find it now.
                        let src = if src.entry.id.is_empty() {
                            let entry = find_by_path(dev, &src.path)?
                                .ok_or_else(|| anyhow!("'{}' isn't on the device", src.path.join("/")))?;
                            RemoteItem { entry, path: src.path }
                        } else {
                            src
                        };
                        let local = self.local_target(&dest, &src.entry.name);
                        let shown = src.entry.name.clone();
                        if src.entry.is_dir {
                            let kind = Kind::MakeLocalDir { path: local.clone(), src: Some(src.clone()) };
                            self.items.push(Item { kind, shown: shown.clone(), size: 0 });
                            self.scan.push_back(ScanTask { dir: src, local, shown });
                        } else {
                            self.add_download(src, local, shown);
                        }
                    }
                }
                // One folder listing per step, so the device thread stays responsive.
                if let Some(task) = self.scan.pop_front() {
                    if self.control.cancelled() {
                        bail!(Cancelled);
                    }
                    match dev.list(&task.dir.entry.id) {
                        Ok(children) => {
                            self.update(|s| s.folders_scanned += 1);
                            for child in children {
                                let mut path = task.dir.path.clone();
                                path.push(child.name.clone());
                                let local = self.local_target(&task.local, &child.name);
                                let shown = format!("{}/{}", task.shown, child.name);
                                let item = RemoteItem { entry: child, path };
                                if item.entry.is_dir {
                                    self.items.push(Item {
                                        kind: Kind::MakeLocalDir { path: local.clone(), src: Some(item.clone()) },
                                        shown: shown.clone(),
                                        size: 0,
                                    });
                                    self.scan.push_back(ScanTask { dir: item, local, shown });
                                } else {
                                    self.add_download(item, local, shown);
                                }
                            }
                        }
                        Err(e) if dev.is_disconnect(&e) => {
                            self.scan.push_front(task);
                            return Err(e);
                        }
                        Err(e) => {
                            // An unreadable folder is reported; the rest goes ahead.
                            self.record(&task.shown, 0, Outcome::Failed(format!("could not read folder: {e:#}")));
                        }
                    }
                }
                if self.scan.is_empty() {
                    self.check_local_space(&dest)?;
                    self.planned = true;
                }
            }
        }
        Ok(())
    }

    /// Stop before copying anything when the PC's drive can't take the files that will
    /// actually be written (files the conflict setting skips don't count).
    fn check_local_space(&self, dest: &Path) -> Result<()> {
        let Some(free) = local_free(dest) else { return Ok(()) };
        let mut need = 0u64;
        for item in &self.items {
            let Kind::Download { dest, .. } = &item.kind else { continue };
            let existing = fs::metadata(dest).ok().filter(|m| m.is_file());
            let skipped = match (self.opts.conflict, existing) {
                (Conflict::Skip, Some(_)) => true,
                (Conflict::SkipSameSize, Some(m)) => m.len() == item.size,
                _ => false,
            };
            if !skipped {
                need += item.size;
            }
        }
        if need > free {
            bail!("not enough space on this PC: {} needed, {} free", crate::human_size(need), crate::human_size(free));
        }
        Ok(())
    }

    fn add_download(&mut self, item: RemoteItem, dest: PathBuf, shown: String) {
        let size = item.entry.size;
        if !self.known.is_empty() && self.known.contains(&known_key(&shown, size)) {
            self.update(|s| s.known_skipped += 1);
            return;
        }
        self.items.push(Item { kind: Kind::Download { item, dest }, shown, size });
        self.update(|s| {
            s.total_files += 1;
            s.total_bytes += size;
        });
    }

    /// Windows-safe local name for a device item, distinct from its siblings.
    fn local_target(&mut self, dir: &Path, name: &str) -> PathBuf {
        let used = self.local_names.entry(dir.to_path_buf()).or_default();
        let mut candidate = local_name(name);
        let mut n = 2;
        while used.contains(&candidate.to_lowercase()) {
            candidate = numbered(&local_name(name), n);
            n += 1;
        }
        used.insert(candidate.to_lowercase());
        dir.join(candidate)
    }

    fn plan_local(&mut self, src: &Path, parent: usize, shown: String) -> Result<()> {
        let meta = fs::metadata(src).with_context(|| format!("cannot read {}", src.display()))?;
        if meta.is_dir() {
            let node = self.nodes.len();
            self.nodes.push(Node { parent: Some(parent), name: file_name(src)?, id: None, listing: None, failed: None });
            self.items.push(Item { kind: Kind::MakeRemoteDir { node, src: Some(src.to_path_buf()) }, shown: shown.clone(), size: 0 });
            let mut children: Vec<_> = match fs::read_dir(src) {
                Ok(rd) => rd.filter_map(|e| e.ok()).collect(),
                Err(e) => {
                    self.record(&shown, 0, Outcome::Failed(format!("could not read folder: {e}")));
                    return Ok(());
                }
            };
            children.sort_by_key(|e| e.file_name());
            for child in children {
                let path = child.path();
                let child_shown = format!("{shown}/{}", child.file_name().to_string_lossy());
                // Junctions and symlinked folders can loop (e.g. "Application Data").
                let link = fs::symlink_metadata(&path).map(|m| m.file_type().is_symlink()).unwrap_or(false);
                if link && path.is_dir() {
                    self.record(&child_shown, 0, Outcome::Skipped("link to another folder".into()));
                    continue;
                }
                if let Err(e) = self.plan_local(&path, node, child_shown.clone()) {
                    self.record(&child_shown, 0, Outcome::Failed(format!("{e:#}")));
                }
            }
        } else {
            let size = meta.len();
            self.items.push(Item { kind: Kind::Upload { src: src.to_path_buf(), node: parent, redo: None }, shown, size });
            self.update(|s| {
                s.total_files += 1;
                s.total_bytes += size;
            });
        }
        Ok(())
    }

    fn check_space(&self, dev: &dyn Backend, dest: &RemoteDir) -> Result<()> {
        let need = self.snap.lock().unwrap().total_bytes;
        if let Some((_, free)) = dev.space(&dest.storage_id)
            && need > free {
                bail!(
                    "not enough space on the device: {} needed, {} free",
                    crate::human_size(need),
                    crate::human_size(free)
                );
            }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Executing items

    fn run_item(&mut self, dev: &dyn Backend, index: usize) -> Result<Outcome> {
        match &self.items[index].kind {
            Kind::MakeRemoteDir { node, .. } => self.make_remote_dir(dev, *node),
            Kind::Upload { src, node, redo } => {
                let (src, node, redo) = (src.clone(), *node, redo.clone());
                // The first leg of a relay failed and was counted already.
                if self.relay_src.contains_key(&src) && !src.exists() {
                    return Ok(Outcome::Folder);
                }
                self.upload(dev, index, &src, node, redo)
            }
            Kind::Within { item } => {
                let item = item.clone();
                self.within(dev, index, item)
            }
            Kind::Fetch { item, dest } => {
                let (item, dest) = (item.clone(), dest.clone());
                if let Some(dir) = dest.parent() {
                    fs::create_dir_all(dir).context("could not make a temporary folder on this PC")?;
                }
                // Left by an earlier attempt.
                let _ = fs::remove_file(&dest);
                // Counted as a file once it lands on the device, not here.
                match self.download(dev, item, &dest)? {
                    Outcome::Copied => Ok(Outcome::Folder),
                    other => Ok(other),
                }
            }
            Kind::RelayDir { item, node } => {
                let (item, node) = (item.clone(), *node);
                self.relay_dir(dev, index, item, node)
            }
            Kind::MakeLocalDir { path, .. } => {
                let path = path.clone();
                match fs::metadata(&path) {
                    Ok(m) if m.is_dir() => {}
                    Ok(_) => return Ok(Outcome::Failed("a file with this name is in the way".into())),
                    Err(_) => fs::create_dir_all(&path).with_context(|| format!("could not create {}", path.display()))?,
                }
                Ok(Outcome::Folder)
            }
            Kind::Download { item, dest } => {
                let (item, dest) = (item.clone(), dest.clone());
                self.download(dev, item, &dest)
            }
            Kind::Delete { item } => {
                let item = item.clone();
                let entry = self.fresh_entry(dev, &item)?;
                match entry {
                    Some(e) => {
                        dev.delete(&e)?;
                        Ok(Outcome::Copied)
                    }
                    None => Ok(Outcome::Skipped("already gone".into())),
                }
            }
        }
    }

    // -----------------------------------------------------------------------
    // Copying and moving within the device

    /// One picked item: let the device copy or move it itself, and check the result; or,
    /// when it can't (or a folder has to be merged), relay it through the PC.
    fn within(&mut self, dev: &dyn Backend, index: usize, item: RemoteItem) -> Result<Outcome> {
        let moving = self.opts.remove_source;
        let dest = self.spec.remote_dest().cloned().ok_or_else(|| anyhow!("no destination"))?;
        let parent = &item.path[..item.path.len().saturating_sub(1)];
        let same_folder = same_names(parent, &dest.path);
        if item.entry.is_dir && dest.path.len() >= item.path.len() && same_names(&dest.path[..item.path.len()], &item.path) {
            return Ok(Outcome::Failed("a folder can't go inside itself".into()));
        }
        if moving && same_folder {
            return Ok(Outcome::Skipped("already in this folder".into()));
        }
        let entry = if self.attempt > 0 || self.ids_stale {
            self.fresh_entry(dev, &item)?.ok_or_else(|| anyhow!("it is no longer on the device"))?
        } else {
            item.entry.clone()
        };
        let item = RemoteItem { entry: entry.clone(), path: item.path };
        let dest_id = self.node_id(dev, 0)?;
        self.nodes[0].listing = None;
        let existing = self.listing(dev, 0)?.get(&entry.name.to_lowercase()).cloned();
        let unique = |job: &mut Job| -> Result<String> {
            let listing = job.listing(dev, 0)?;
            Ok(unique_name(&entry.name, |n| listing.contains_key(&n.to_lowercase())))
        };

        let mut target = entry.name.clone();
        let mut replace: Option<Entry> = None;
        let mut relay = self.no_native;
        if same_folder {
            // A copy next to the original gets a new name.
            target = unique(self)?;
        } else if let Some(e) = existing {
            match (e.is_dir, entry.is_dir, self.opts.conflict) {
                (true, true, Conflict::KeepBoth) | (false, false, Conflict::KeepBoth) => target = unique(self)?,
                // Merge into the folder that is already there, file by file.
                (true, true, _) => relay = true,
                (true, false, _) => return Ok(Outcome::Failed("a folder with this name is in the way".into())),
                (false, true, _) => return Ok(Outcome::Failed("a file with this name is in the way".into())),
                (false, false, Conflict::Skip) => return Ok(Outcome::Skipped("already in that folder".into())),
                (false, false, Conflict::SkipSameSize) if e.size == entry.size => {
                    // Without comparing contents, a move keeps the original.
                    let why = if moving { "a file of the same name and size is there; original kept" } else { "already in that folder (same size)" };
                    return Ok(Outcome::Skipped(why.into()));
                }
                (false, false, _) => replace = Some(e),
            }
        }

        if !relay {
            let before = if entry.is_dir { Some(tree_size(dev, &entry.id)?) } else { None };
            // A file being replaced steps aside first, so a failure never costs it.
            let aside = match &replace {
                Some(old) => {
                    let name = format!("{}.droidhaul-old", old.name);
                    let id = dev.rename(old, &name).context("could not move the existing file aside")?;
                    Some(Entry { id, name, ..old.clone() })
                }
                None => None,
            };
            let put_back = |aside: &Option<Entry>| {
                if let (Some(a), Some(old)) = (aside, &replace) {
                    let _ = dev.rename(a, &old.name);
                }
            };
            let done = if moving { dev.move_within(&entry, &dest_id, &target) } else { dev.copy_within(&entry, &dest_id, &target) };
            match done {
                Ok(true) => {
                    self.nodes[0].listing = None;
                    let landed = self.listing(dev, 0)?.get(&target.to_lowercase()).cloned();
                    let (ok, bytes) = match (&landed, before) {
                        (Some(l), Some(want)) if l.is_dir => {
                            let got = tree_size(dev, &l.id)?;
                            (got == want, want.1)
                        }
                        (Some(l), None) => (!l.is_dir && l.size == entry.size, entry.size),
                        _ => (false, 0),
                    };
                    if !ok {
                        if !moving && let Some(l) = &landed {
                            // Remove the bad copy; the original is untouched.
                            let _ = dev.delete(l);
                        }
                        put_back(&aside);
                        let what = if landed.is_none() { "it isn't in the destination folder" } else { "the result doesn't match the original" };
                        return Ok(Outcome::Failed(format!("the device reported success, but {what}")));
                    }
                    if let Some(a) = &aside {
                        let _ = dev.delete(a);
                    }
                    let counted = if entry.is_dir { 0 } else { bytes };
                    self.update(|s| {
                        s.total_bytes += bytes - counted;
                        s.processed_bytes += bytes;
                        s.copied_bytes += bytes;
                    });
                    return Ok(Outcome::Copied);
                }
                Ok(false) => {
                    put_back(&aside);
                    self.no_native = true;
                }
                Err(e) if dev.is_disconnect(&e) => return Err(e),
                Err(_) => put_back(&aside),
            }
        }

        // Relay through the PC: this item's place in the totals goes to its files.
        let shown = self.items[index].shown.clone();
        if entry.is_dir {
            self.nodes.push(Node { parent: Some(0), name: target, id: None, listing: None, failed: None });
            let node = self.nodes.len() - 1;
            self.update(|s| s.total_files -= 1);
            self.items.push(Item { kind: Kind::RelayDir { item, node }, shown, size: 0 });
        } else {
            let size = entry.size;
            self.update(|s| {
                s.total_files -= 1;
                s.total_bytes -= size;
            });
            self.add_relay_file(item, 0, &target, shown);
        }
        Ok(Outcome::Folder)
    }

    /// Make the copy of a relayed device folder and queue what is in it.
    fn relay_dir(&mut self, dev: &dyn Backend, _index: usize, item: RemoteItem, node: usize) -> Result<Outcome> {
        if let Outcome::Failed(reason) = self.make_remote_dir(dev, node)? {
            return Ok(Outcome::Failed(reason));
        }
        let entry = if self.ids_stale {
            self.fresh_entry(dev, &item)?.ok_or_else(|| anyhow!("the folder is no longer on the device"))?
        } else {
            item.entry.clone()
        };
        let shown = self.items[_index].shown.clone();
        for child in dev.list(&entry.id)? {
            let mut path = item.path.clone();
            path.push(child.name.clone());
            let child_shown = format!("{shown}/{}", child.name);
            let name = child.name.clone();
            let child_item = RemoteItem { entry: child, path };
            if child_item.entry.is_dir {
                self.nodes.push(Node { parent: Some(node), name, id: None, listing: None, failed: None });
                let n = self.nodes.len() - 1;
                self.items.push(Item { kind: Kind::RelayDir { item: child_item, node: n }, shown: child_shown, size: 0 });
            } else {
                self.add_relay_file(child_item, node, &name, child_shown);
            }
        }
        Ok(Outcome::Folder)
    }

    /// Queue a device file to go through the PC: into the temporary folder, then up into
    /// `node` as `name`. Its bytes count twice, once per leg.
    fn add_relay_file(&mut self, item: RemoteItem, node: usize, name: &str, shown: String) {
        let tmp = self.relay_root().join(self.relay_count.to_string()).join(local_name(name));
        self.relay_count += 1;
        self.relay_src.insert(tmp.clone(), item.clone());
        let size = item.entry.size;
        self.items.push(Item { kind: Kind::Fetch { item, dest: tmp.clone() }, shown: shown.clone(), size });
        self.items.push(Item { kind: Kind::Upload { src: tmp, node, redo: None }, shown, size });
        self.update(|s| {
            s.total_files += 1;
            s.total_bytes += 2 * size;
        });
    }

    fn relay_root(&self) -> PathBuf {
        std::env::temp_dir().join("droidhaul-relay").join(format!("{}-{}", std::process::id(), self.id))
    }

    // -----------------------------------------------------------------------
    // Removing originals after a move

    /// Originals of every confirmed copy, then the source folders (deepest first), which
    /// go only if nothing is left in them.
    fn plan_cleanup(&self) -> VecDeque<Cleanup> {
        let mut files = Vec::new();
        let mut dirs: Vec<(usize, Cleanup)> = Vec::new();
        let mut seen = HashSet::new();
        for (i, item) in self.items.iter().enumerate() {
            match &item.kind {
                Kind::Upload { src, .. } if self.confirmed.contains(&i) && seen.insert(src.clone()) => {
                    match self.relay_src.get(src) {
                        Some(r) => files.push(Cleanup::DeviceFile(r.clone(), item.shown.clone())),
                        None => files.push(Cleanup::LocalFile(src.clone(), item.shown.clone())),
                    }
                }
                Kind::Download { item: r, .. } | Kind::Within { item: r } if self.confirmed.contains(&i) => {
                    files.push(Cleanup::DeviceFile(r.clone(), item.shown.clone()));
                }
                Kind::MakeRemoteDir { src: Some(p), .. } => dirs.push((p.components().count(), Cleanup::LocalDir(p.clone()))),
                Kind::MakeLocalDir { src: Some(r), .. } | Kind::RelayDir { item: r, .. } => {
                    dirs.push((r.path.len(), Cleanup::DeviceDir(r.clone())));
                }
                _ => {}
            }
        }
        dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
        files.into_iter().chain(dirs.into_iter().map(|(_, c)| c)).collect()
    }

    fn clean(&mut self, dev: &dyn Backend, c: Cleanup) -> Result<()> {
        self.update(|s| {
            s.phase = Phase::Copying;
            s.current = "Removing the originals...".into();
            s.current_size = 0;
        });
        let kept = |job: &Job, shown: &str, why: String| {
            job.update(|s| {
                s.kept_originals += 1;
                s.problems.push(Problem { path: shown.to_string(), message: format!("copied, but the original stayed: {why}"), failed: false });
            });
        };
        match c {
            Cleanup::LocalFile(path, shown) => {
                if let Err(e) = fs::remove_file(&path)
                    && e.kind() != io::ErrorKind::NotFound {
                        kept(self, &shown, e.to_string());
                    }
            }
            // Only once empty: anything still inside wasn't moved.
            Cleanup::LocalDir(path) => {
                let _ = fs::remove_dir(&path);
            }
            Cleanup::DeviceFile(item, shown) => match self.fresh_entry(dev, &item) {
                Ok(Some(e)) => {
                    if let Err(err) = dev.delete(&e) {
                        if dev.is_disconnect(&err) {
                            return Err(err);
                        }
                        kept(self, &shown, format!("{err:#}"));
                    }
                }
                Ok(None) => {}
                Err(err) if dev.is_disconnect(&err) => return Err(err),
                Err(err) => kept(self, &shown, format!("{err:#}")),
            },
            Cleanup::DeviceDir(item) => {
                if let Some(e) = self.fresh_entry(dev, &item)?
                    && dev.list(&e.id)?.is_empty() {
                        dev.delete(&e)?;
                    }
            }
        }
        Ok(())
    }

    /// The device item as it is now: re-found by path after a reconnect.
    fn fresh_entry(&self, dev: &dyn Backend, item: &RemoteItem) -> Result<Option<Entry>> {
        match dev.stat(&item.entry.id) {
            Ok(e) => Ok(Some(e)),
            Err(e) if dev.is_disconnect(&e) => Err(e),
            Err(_) => find_by_path(dev, &item.path),
        }
    }

    fn node_id(&mut self, dev: &dyn Backend, node: usize) -> Result<String> {
        if let Some(reason) = &self.nodes[node].failed {
            bail!("{reason}");
        }
        if let Some(id) = &self.nodes[node].id {
            return Ok(id.clone());
        }
        // Lost after a reconnect: look it up again by name.
        let id = match self.nodes[node].parent {
            None => {
                let path = self.spec.remote_dest().map(|d| d.path.clone()).unwrap_or_default();
                find_by_path(dev, &path)?.ok_or_else(|| anyhow!("the destination folder is gone"))?.id
            }
            Some(parent) => {
                let name = self.nodes[node].name.to_lowercase();
                let listing = self.listing(dev, parent)?;
                match listing.get(&name) {
                    Some(e) if e.is_dir => e.id.clone(),
                    _ => bail!("folder '{}' is missing on the device", self.nodes[node].name),
                }
            }
        };
        self.nodes[node].id = Some(id.clone());
        Ok(id)
    }

    fn listing(&mut self, dev: &dyn Backend, node: usize) -> Result<&mut HashMap<String, Entry>> {
        if self.nodes[node].listing.is_none() {
            let id = self.node_id(dev, node)?;
            let entries = dev.list(&id)?;
            self.nodes[node].listing = Some(entries.into_iter().map(|e| (e.name.to_lowercase(), e)).collect());
        }
        Ok(self.nodes[node].listing.as_mut().unwrap())
    }

    fn make_remote_dir(&mut self, dev: &dyn Backend, node: usize) -> Result<Outcome> {
        let parent = self.nodes[node].parent.unwrap();
        let name = self.nodes[node].name.clone();
        if let Some(reason) = self.nodes[parent].failed.clone() {
            self.nodes[node].failed = Some(reason.clone());
            return Ok(Outcome::Failed(reason));
        }
        let parent_id = self.node_id(dev, parent)?;
        let existing = self.listing(dev, parent)?.get(&name.to_lowercase()).cloned();
        match existing {
            // Merge into a folder that is already there.
            Some(e) if e.is_dir => {
                self.nodes[node].id = Some(e.id);
            }
            Some(_) => {
                let reason = format!("a file named '{name}' is in the way of this folder");
                self.nodes[node].failed = Some(reason.clone());
                return Ok(Outcome::Failed(reason));
            }
            None => {
                let id = dev.mkdir(&parent_id, &name)?;
                let entry = Entry { id: id.clone(), name: name.clone(), is_dir: true, size: 0, modified: None };
                self.listing(dev, parent)?.insert(name.to_lowercase(), entry);
                self.nodes[node].id = Some(id);
                self.nodes[node].listing = Some(HashMap::new());
            }
        }
        Ok(Outcome::Folder)
    }

    fn upload(&mut self, dev: &dyn Backend, index: usize, src: &Path, node: usize, redo: Option<String>) -> Result<Outcome> {
        if let Some(reason) = self.nodes[node].failed.clone() {
            return Ok(Outcome::Failed(format!("not copied: {reason}")));
        }
        let name = file_name(src)?;
        let meta = fs::metadata(src).with_context(|| format!("cannot read {}", src.display()))?;
        let size = meta.len();
        let modified = meta.modified().ok();
        let parent_id = self.node_id(dev, node)?;

        let mut target = redo.clone().unwrap_or_else(|| name.clone());
        let existing = self.listing(dev, node)?.get(&target.to_lowercase()).cloned();
        let mut replace: Option<Entry> = None;
        if let Some(e) = existing {
            match (self.opts.conflict, e.is_dir) {
                (_, true) => return Ok(Outcome::Failed("a folder with this name is in the way".into())),
                // A copy that failed the final check is replaced, whatever the setting.
                _ if redo.is_some() => replace = Some(e),
                (Conflict::KeepBoth, _) => {
                    let listing = self.listing(dev, node)?;
                    target = unique_name(&name, |n| listing.contains_key(&n.to_lowercase()));
                }
                (Conflict::Skip, false) => return Ok(Outcome::Skipped("already on the device".into())),
                (Conflict::SkipSameSize, false) if e.size == size => {
                    if !self.opts.remove_source {
                        return Ok(Outcome::Same("already on the device (same size)".into()));
                    }
                    // A move deletes the original, so a matching size isn't enough.
                    let mut cmp = Compare::new(File::open(src)?);
                    let read = dev.download(&e, &mut cmp, &mut |_| !self.control.cancelled());
                    return match read.and_then(|n| cmp.finish(n)) {
                        Ok(()) => Ok(Outcome::Same("already on the device".into())),
                        Err(err) if is_cancel(&err) || dev.is_disconnect(&err) => Err(err),
                        Err(_) => Ok(Outcome::Skipped("a different file of the same name and size is on the device; original kept".into())),
                    };
                }
                _ => replace = Some(e),
            }
        }

        // A replacement goes up under a temporary name first, so a failed copy never costs
        // the existing file; so does any big file, so it never shows up half-written.
        let use_temp = replace.is_some() || (size >= TEMP_NAME_MIN && !self.no_rename);
        let upload_name = if use_temp { format!("{target}{PART_SUFFIX}") } else { target.clone() };
        if use_temp {
            // A leftover from an earlier interrupted copy.
            let stale = self.listing(dev, node)?.remove(&upload_name.to_lowercase());
            if let Some(e) = stale {
                dev.delete(&e)?;
            }
        }

        let new_id = {
            let mut file = BufReader::with_capacity(1024 * 1024, File::open(src).context("cannot open the local file")?);
            let result = dev.upload(&parent_id, &upload_name, &mut file, size, modified, &mut |n| self.bytes(n));
            match result {
                Ok(id) => id,
                Err(e) => {
                    if !dev.is_disconnect(&e) {
                        // Do not leave a half-written object behind.
                        let _ = self.remove_leftover(dev, node, &upload_name);
                    }
                    return Err(e);
                }
            }
        };
        let mut landed = Entry { id: new_id, name: upload_name, is_dir: false, size, modified };

        if self.opts.verify {
            self.update(|s| s.current = format!("{} (verifying)", s.current));
            let mut cmp = Compare::new(File::open(src)?);
            let read = dev.download(&landed, &mut cmp, &mut |_| !self.control.cancelled());
            if let Err(e) = read.and_then(|n| cmp.finish(n)) {
                if is_cancel(&e) || dev.is_disconnect(&e) {
                    return Err(e);
                }
                let _ = dev.delete(&landed);
                bail!("verification failed: {e:#}");
            }
        }

        if let Some(old) = replace {
            dev.delete(&old).context("could not remove the old copy")?;
            landed.id = dev.rename(&landed, &target).context("could not rename the new copy into place")?;
            landed.name = target.clone();
        } else if use_temp {
            match dev.rename(&landed, &target) {
                Ok(id) => {
                    landed.id = id;
                    landed.name = target.clone();
                }
                Err(e) if dev.is_disconnect(&e) => return Err(e),
                Err(e) => {
                    // This device can't rename: remove the copy and send it again under its
                    // real name, and do that for the rest of the job.
                    let _ = dev.delete(&landed);
                    self.no_rename = true;
                    return Err(e.context("the device can't rename files; copying again under the final name"));
                }
            }
        }
        self.listing(dev, node)?.insert(target.to_lowercase(), landed);
        self.landed.entry(node).or_default().push((target, size, index));
        Ok(Outcome::Copied)
    }

    /// Send a run of small new files into one folder in a single batch.
    /// Returns how many items were handled (0: let the one-by-one path take over).
    fn upload_batch(&mut self, dev: &dyn Backend) -> usize {
        let Kind::Upload { node, .. } = self.items[self.next].kind else { return 0 };
        if self.nodes[node].failed.is_some() {
            return 0;
        }
        let Ok(parent_id) = self.node_id(dev, node) else { return 0 };
        if self.listing(dev, node).is_err() {
            return 0;
        }
        let mut files = Vec::new();
        let mut bytes = 0u64;
        let mut j = self.next;
        while j < self.items.len() && files.len() < dev.batch_size() {
            let item = &self.items[j];
            let Kind::Upload { src, node: n, redo: None } = &item.kind else { break };
            if *n != node || item.size > BATCH_FILE_MAX || bytes + item.size > BATCH_BYTES_MAX {
                break;
            }
            let Ok(name) = file_name(src) else { break };
            // Anything with a name clash goes the careful one-by-one way.
            if self.nodes[node].listing.as_ref().unwrap().contains_key(&name.to_lowercase()) {
                break;
            }
            let Ok(data) = fs::read(src) else { break };
            let modified = fs::metadata(src).and_then(|m| m.modified()).ok();
            bytes += data.len() as u64;
            files.push(crate::backend::SmallFile { name, data, modified });
            j += 1;
        }
        if files.len() < 2 {
            return 0;
        }
        let first = self.items[self.next].shown.clone();
        let more = files.len() - 1;
        self.update(|s| {
            s.phase = Phase::Copying;
            s.current = format!("{first} (+{more} more)");
            s.current_size = bytes;
            s.current_done = 0;
        });
        let results = dev.upload_batch(&parent_id, &files, &mut |n| self.bytes(n));
        let mut handled = 0;
        for (file, result) in files.into_iter().zip(results) {
            let Ok(id) = result else { break };
            let index = self.next;
            let (shown, size) = (self.items[index].shown.clone(), file.data.len() as u64);
            let entry = Entry { id, name: file.name.clone(), is_dir: false, size, modified: file.modified };
            self.nodes[node].listing.as_mut().unwrap().insert(file.name.to_lowercase(), entry);
            self.landed.entry(node).or_default().push((file.name, size, index));
            self.record(&shown, size, Outcome::Copied);
            self.next += 1;
            handled += 1;
        }
        if handled < more + 1 {
            // Bytes of the files that did not make it are counted again on their retry.
            self.undo_current_bytes();
        }
        handled
    }

    /// Read a run of small files in one batch. Same contract as `upload_batch`.
    fn download_batch(&mut self, dev: &dyn Backend) -> usize {
        let mut entries = Vec::new();
        let mut dests = Vec::new();
        let mut bytes = 0u64;
        let mut j = self.next;
        while j < self.items.len() && entries.len() < dev.batch_size() {
            let Kind::Download { item, dest } = &self.items[j].kind else { break };
            if item.entry.size > BATCH_FILE_MAX || bytes + item.entry.size > BATCH_BYTES_MAX {
                break;
            }
            // Name clashes go the careful one-by-one way.
            if fs::symlink_metadata(dest).is_ok() {
                break;
            }
            bytes += item.entry.size;
            entries.push(item.entry.clone());
            dests.push(dest.clone());
            j += 1;
        }
        if entries.len() < 2 {
            return 0;
        }
        let first = self.items[self.next].shown.clone();
        let more = entries.len() - 1;
        self.update(|s| {
            s.phase = Phase::Copying;
            s.current = format!("{first} (+{more} more)");
            s.current_size = bytes;
            s.current_done = 0;
        });
        let results = dev.download_batch(&entries, &mut |n| self.bytes(n));
        let mut handled = 0;
        for ((entry, dest), result) in entries.iter().zip(&dests).zip(results) {
            let Ok(data) = result else { break };
            if data.len() as u64 != entry.size {
                break;
            }
            let part = part_path(dest);
            let written = (|| -> io::Result<()> {
                let mut f = File::create(&part)?;
                f.write_all(&data)?;
                if let Some(t) = entry.modified {
                    let _ = f.set_modified(t);
                }
                drop(f);
                fs::rename(&part, dest)
            })();
            if written.is_err() {
                let _ = fs::remove_file(&part);
                break;
            }
            let shown = self.items[self.next].shown.clone();
            self.record(&shown, entry.size, Outcome::Copied);
            self.confirmed.insert(self.next);
            self.next += 1;
            handled += 1;
        }
        if handled < more + 1 {
            self.undo_current_bytes();
        }
        handled
    }

    /// Compare what the device lists in one folder against what was uploaded there.
    fn check_folder(&mut self, dev: &dyn Backend, node: usize) -> Result<()> {
        self.update(|s| {
            s.phase = Phase::Copying;
            s.current = "Checking the copied files...".into();
            s.current_size = 0;
        });
        let id = self.node_id(dev, node)?;
        let present: HashMap<String, Entry> = dev.list(&id)?.into_iter().map(|e| (e.name.to_lowercase(), e)).collect();
        self.nodes[node].listing = Some(present.clone());
        for (name, size, index) in self.landed.remove(&node).unwrap_or_default() {
            let problem = match present.get(&name.to_lowercase()) {
                Some(e) if !e.is_dir && e.size == size => {
                    self.confirmed.insert(index);
                    continue;
                }
                Some(e) if !e.is_dir => format!("the device has {} of {size} bytes", e.size),
                _ => "missing on the device after copying".to_string(),
            };
            let shown = self.items[index].shown.clone();
            let tries = self.redone.get(&index).copied().unwrap_or(0) + 1;
            let give_up = tries > self.opts.retries.max(1);
            self.update(|s| {
                s.copied_files -= 1;
                s.copied_bytes -= size;
                s.processed_bytes -= size;
                if give_up {
                    s.processed_bytes += size;
                    s.failed_files += 1;
                    s.problems.push(Problem { path: shown.clone(), message: problem.clone(), failed: true });
                } else {
                    s.retries += 1;
                }
            });
            if !give_up {
                let Kind::Upload { src, .. } = &self.items[index].kind else { continue };
                let kind = Kind::Upload { src: src.clone(), node, redo: Some(name) };
                self.redone.insert(self.items.len(), tries);
                self.items.push(Item { kind, shown, size });
            }
        }
        Ok(())
    }

    /// Delete a stale object called `name` in `node` (a leftover temporary or partial copy).
    fn remove_leftover(&mut self, dev: &dyn Backend, node: usize, name: &str) -> Result<()> {
        // Listings can be stale after a failure, so ask the device again.
        self.nodes[node].listing = None;
        let leftover = self.listing(dev, node)?.remove(&name.to_lowercase());
        if let Some(e) = leftover {
            dev.delete(&e)?;
        }
        Ok(())
    }

    fn download(&mut self, dev: &dyn Backend, item: RemoteItem, dest: &Path) -> Result<Outcome> {
        let mut dest = dest.to_path_buf();
        let size = item.entry.size;
        if let Ok(meta) = fs::metadata(&dest) {
            match (self.opts.conflict, meta.is_dir()) {
                (Conflict::KeepBoth, _) => {
                    let name = file_name(&dest)?;
                    let dir = dest.parent().unwrap().to_path_buf();
                    dest = dir.join(unique_name(&name, |n| dir.join(n).exists()));
                }
                (_, true) => return Ok(Outcome::Failed("a folder with this name is in the way".into())),
                (Conflict::Skip, false) => return Ok(Outcome::Skipped("already on this PC".into())),
                (Conflict::SkipSameSize, false) if meta.len() == size => {
                    if !self.opts.remove_source {
                        return Ok(Outcome::Same("already on this PC (same size)".into()));
                    }
                    // A move deletes the original, so a matching size isn't enough.
                    let mut cmp = Compare::new(File::open(&dest)?);
                    let read = dev.download(&item.entry, &mut cmp, &mut |_| !self.control.cancelled());
                    return match read.and_then(|n| cmp.finish(n)) {
                        Ok(()) => Ok(Outcome::Same("already on this PC".into())),
                        Err(e) if is_cancel(&e) || dev.is_disconnect(&e) => Err(e),
                        Err(_) => Ok(Outcome::Skipped("a different file of the same name and size is on this PC; original kept".into())),
                    };
                }
                _ => {}
            }
        }

        let entry = if self.attempt > 0 || self.ids_stale {
            // After a failure, make sure we read the object as it is now.
            self.fresh_entry(dev, &item)?.ok_or_else(|| anyhow!("the file is no longer on the device"))?
        } else {
            item.entry.clone()
        };
        let part = part_path(&dest);
        let result = (|| -> Result<()> {
            let mut file = io::BufWriter::with_capacity(1024 * 1024, File::create(&part).context("cannot create the local file")?);
            let got = dev.download(&entry, &mut file, &mut |n| self.bytes(n))?;
            file.flush()?;
            let file = file.into_inner().map_err(|e| e.into_error())?;
            if got != entry.size {
                bail!("the transfer ended early: got {got} of {} bytes", entry.size);
            }
            let on_disk = file.metadata()?.len();
            if on_disk != entry.size {
                bail!("only {on_disk} of {} bytes reached the disk", entry.size);
            }
            if let Some(t) = entry.modified {
                let _ = file.set_modified(t);
            }
            drop(file);
            if self.opts.verify {
                self.update(|s| s.current = format!("{} (verifying)", s.current));
                let mut cmp = Compare::new(File::open(&part)?);
                let n = dev.download(&entry, &mut cmp, &mut |_| !self.control.cancelled())?;
                cmp.finish(n).context("verification failed")?;
            }
            Ok(())
        })();
        if let Err(e) = result {
            let _ = fs::remove_file(&part);
            return Err(e);
        }
        // Same-volume rename; replaces an existing file atomically.
        fs::rename(&part, &dest).with_context(|| format!("could not move the finished file to {}", dest.display()))?;
        Ok(Outcome::Copied)
    }
}

// ---------------------------------------------------------------------------
// Helpers

/// Compares bytes written to it against a local file.
struct Compare {
    file: BufReader<File>,
    buf: Vec<u8>,
}

impl Compare {
    fn new(file: File) -> Compare {
        Compare { file: BufReader::with_capacity(1024 * 1024, file), buf: Vec::new() }
    }

    /// After the stream ends: the local file must end too.
    fn finish(mut self, _written: u64) -> Result<()> {
        let mut one = [0u8; 1];
        if self.file.read(&mut one)? != 0 {
            bail!("the copy is shorter than the original");
        }
        Ok(())
    }
}

impl Write for Compare {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.buf.resize(data.len(), 0);
        self.file.read_exact(&mut self.buf).map_err(|_| io::Error::other("the copy is longer than the original"))?;
        if self.buf != data {
            return Err(io::Error::other("the copy differs from the original"));
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Walk from the device root by names (case-insensitive).
pub fn find_by_path(dev: &dyn Backend, path: &[String]) -> Result<Option<Entry>> {
    let mut current = dev.root();
    for (depth, name) in path.iter().enumerate() {
        let lower = name.to_lowercase();
        let mut entries = dev.list(&current.id)?;
        match entries.iter().position(|e| e.name.to_lowercase() == lower) {
            Some(i) => current = entries.swap_remove(i),
            // The only storage, under the name the other connection gives it.
            None if depth == 0 && entries.len() == 1 && entries[0].is_dir && looks_like_storage(name) => {
                current = entries.swap_remove(0);
            }
            None => return Ok(None),
        }
    }
    Ok(Some(current))
}

/// Whether a name is likely a storage's: phones call the same one "Internal storage" over
/// MTP and "Internal shared storage" over ADB, so paths saved in one mode name it differently.
pub fn looks_like_storage(name: &str) -> bool {
    let n = name.to_lowercase();
    ["storage", "card", "internal", "phone"].iter().any(|w| n.contains(w))
}

/// Resolve a `/`-separated path such as `Internal shared storage/Download`.
pub fn resolve(dev: &dyn Backend, path: &str) -> Result<RemoteItem> {
    let names: Vec<String> = path.split(['/', '\\']).filter(|p| !p.is_empty()).map(String::from).collect();
    let entry = find_by_path(dev, &names)?.ok_or_else(|| anyhow!("'{path}' not found on the device"))?;
    Ok(RemoteItem { entry, path: names })
}

fn is_cancel(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<Cancelled>().is_some())
}

fn is_out_of_space(message: &str) -> bool {
    let m = message.to_lowercase();
    m.contains("no space left")
        || m.contains("disk is full")
        || m.contains("0x80070070")
        || m.contains("storage is full")
        || m.contains("not enough space on the disk")
}

/// Same device path: names compared ignoring case, as devices do.
fn same_names(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Number of files and bytes in a device folder and everything in it.
fn tree_size(dev: &dyn Backend, id: &str) -> Result<(u64, u64)> {
    let (mut files, mut bytes) = (0, 0);
    let mut todo = vec![id.to_string()];
    while let Some(dir) = todo.pop() {
        for e in dev.list(&dir)? {
            if e.is_dir {
                todo.push(e.id);
            } else {
                files += 1;
                bytes += e.size;
            }
        }
    }
    Ok((files, bytes))
}

/// Free bytes on the PC volume holding `path`.
pub fn local_free(path: &Path) -> Option<u64> {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&windows::core::HSTRING::from(path.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

pub fn part_path(dest: &Path) -> PathBuf {
    let mut s = dest.as_os_str().to_owned();
    s.push(PART_SUFFIX);
    PathBuf::from(s)
}

fn file_name(path: &Path) -> Result<String> {
    match path.file_name() {
        Some(n) => Ok(n.to_string_lossy().into_owned()),
        None => bail!("'{}' has no file name", path.display()),
    }
}

fn plural(n: u64, word: &str) -> String {
    if n == 1 { format!("1 {word}") } else { format!("{n} {word}s") }
}

/// `photo.jpg` -> `photo (n).jpg`.
pub fn numbered(name: &str, n: u32) -> String {
    match name.rfind('.') {
        Some(dot) if dot > 0 => format!("{} ({n}){}", &name[..dot], &name[dot..]),
        _ => format!("{name} ({n})"),
    }
}

/// First of `name`, `name (2)`, `name (3)`... for which `taken` is false.
pub fn unique_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    (2..).map(|n| numbered(name, n)).find(|c| !taken(c)).unwrap()
}

/// Make a device file name safe to create on Windows.
pub fn local_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c < ' ' { '_' } else { c })
        .collect();
    let trimmed = cleaned.trim_end_matches(['.', ' ']);
    let base = if trimmed.is_empty() { "_".to_string() } else { trimmed.to_string() };
    // Reserved device names cannot be used as file names, even with an extension.
    let stem = base.split('.').next().unwrap_or("").to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    if reserved { format!("_{base}") } else { base }
}

/// Time helper shared by the front ends.
pub fn modified_string(t: Option<SystemTime>) -> String {
    let Some(t) = t else { return String::new() };
    crate::format_local_time(t)
}
