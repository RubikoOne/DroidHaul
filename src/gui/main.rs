//! Desktop window: the PC on the left, the device on the right, transfers along the bottom.

// Release builds have no console window; debug builds keep one for log output.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backup;
mod dnd;
mod dragout;
mod local;
mod pane;
mod paste;
mod settings;
mod shot;
mod theme;
mod update;
mod worker;

/// Debug log to stderr when DROIDHAUL_DEBUG is set.
#[macro_export]
macro_rules! dlog {
    ($($t:tt)*) => {
        if std::env::var_os("DROIDHAUL_DEBUG").is_some() {
            eprintln!("[{:?}] {}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() % 100000, format!($($t)*));
        }
    };
}

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, Color32, Key, Rect, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use droidhaul::backend::Kind;
use droidhaul::transfer::{Conflict, Control, Job, Options, Phase, RemoteDir, RemoteItem, Snapshot, Spec};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use pane::{Action, Crumb, Env, Pane, PinView, Placeholder, Row, Side};
use settings::Settings;
use theme::{BODY, Pal, SMALL, font, icon, icon_button, semibold};
use worker::{Cmd, DeviceSlot, FolderSize, Msg, Session, Target};

fn main() -> eframe::Result {
    update::handle_installer_hooks();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("DroidHaul")
            .with_icon(egui::IconData {
                rgba: include_bytes!("../../assets/icon-64.rgba").to_vec(),
                width: 64,
                height: 64,
            })
            .with_inner_size([1200.0, 760.0])
            .with_min_inner_size([780.0, 480.0])
            // Makes winit initialise OLE; our own drop target then replaces winit's.
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("DroidHaul", options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

// ---------------------------------------------------------------------------
// State

#[derive(Clone, PartialEq)]
enum ConnState {
    Connecting,
    Ready,
    Lost,
    Failed(String),
}

struct Conn {
    session: Session,
    slot: String,
    name: String,
    kind: Kind,
    state: ConnState,
    root_id: String,
}

struct JobView {
    id: u64,
    title: String,
    spec: Spec,
    opts: Options,
    snap: Arc<Mutex<Snapshot>>,
    control: Arc<Control>,
    done: bool,
    /// Open this local file when the job finishes (double-clicked device file).
    open_after: Option<PathBuf>,
    /// Delete this temporary folder when the job finishes.
    cleanup: Option<PathBuf>,
    show_details: bool,
    /// Copying into a drag-and-drop staging folder.
    staging: bool,
    /// A clipboard copy that waits, paused and out of sight, until something pastes.
    standby: bool,
    /// A run of this saved backup (its ID): what it copies goes on its record.
    backup: Option<String>,
}

/// Device files on the clipboard, copied into a staging folder when something pastes them.
struct ClipStage {
    data: windows::Win32::System::Com::IDataObject,
    state: Arc<dragout::OutState>,
    items: Vec<RemoteItem>,
    temp: PathBuf,
    job: u64,
    /// Cut rather than copied: pasting moves the files.
    cut: bool,
}

/// Where a pinned or suggested folder leads.
enum PinTarget {
    Local(PathBuf),
    /// Names from the device root, storage first.
    Device(Vec<String>),
}

/// Common phone folders offered in the pin menu, below the storage that is open.
const SUGGESTED_PINS: [(&str, &[&str]); 4] = [
    ("Camera", &["DCIM", "Camera"]),
    ("Downloads", &["Download"]),
    ("Pictures", &["Pictures"]),
    ("WhatsApp media", &["Android", "media", "com.whatsapp", "WhatsApp", "Media"]),
];

// Only one dialog exists at a time, so the size difference between variants costs nothing.
#[allow(clippy::large_enum_variant)]
enum Dialog {
    NewFolder { side: Side, name: String },
    Rename { side: Side, row: Row, name: String },
    Delete { side: Side, rows: Vec<Row> },
}

/// A drag out of the window being staged: the top-level paths, the copy's progress, the
/// staging folder and the job ID.
type StagedDrag = (Vec<PathBuf>, Arc<Mutex<Snapshot>>, PathBuf, u64);

struct Toast {
    text: String,
    error: bool,
    at: Instant,
}

struct App {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    settings: Settings,
    devices: Vec<DeviceSlot>,
    adb_available: bool,
    conn: Option<Conn>,
    next_session: u64,
    /// Mode picked by hand for a device; otherwise the preference decides.
    chosen_mode: Option<(String, Kind)>,
    local: Pane,
    device: Pane,
    active: Side,
    /// Device folders still to open after a listing, by name (restoring the last place).
    pending_path: VecDeque<String>,
    space: Option<(u64, u64)>,
    jobs: Vec<JobView>,
    next_job: u64,
    strip_open: bool,
    dialog: Option<Dialog>,
    toasts: Vec<Toast>,
    drops: Arc<Mutex<dnd::Shared>>,
    /// Drags out of the window whose staging folders still need deleting.
    drag_outs: Vec<(Arc<dragout::OutState>, PathBuf, u64)>,
    /// The next job someone is waiting on (opening a file, a drop): run it first.
    next_urgent: bool,
    /// When the panes were last refreshed to show a running transfer's progress.
    live_refresh: Instant,
    drop_target: Option<(windows::Win32::Foundation::HWND, windows::Win32::System::Ole::IDropTarget)>,
    /// Set when Ctrl+V or Shift+Insert is pressed in the window.
    paste_key: Arc<AtomicBool>,
    script: VecDeque<String>,
    script_wait: Option<Instant>,
    /// Synthetic input for scripted tests, one batch per frame.
    inject: VecDeque<(Vec<egui::Event>, egui::Modifiers)>,
    updater: update::Updater,
    /// When the device root was last listed again while it showed no storages.
    empty_recheck: Instant,
    ctx: egui::Context,
    /// (total, free) bytes on the drive of the open PC folder.
    local_space: Option<(u64, u64)>,
    /// The user asked for `pending_path` (a pin or a typed path): say so if part is missing.
    pending_explicit: bool,
    /// Step into the device's only storage when the start page lists just one (right after connecting).
    enter_storage: bool,
    /// Bumped when the PC pane changes folder, so folder-size threads for the old one stop.
    local_measure_gen: Arc<AtomicU64>,
    /// Bumped when a PC search starts or stops; the thread of an older one stops.
    local_search_gen: Arc<AtomicU64>,
    /// Requests to the PC thumbnail thread, and the generation it serves (bumped when the
    /// PC pane changes folder).
    local_thumbs: (Sender<(u64, String, PathBuf)>, Arc<AtomicU64>),
    clip: Option<ClipStage>,
    /// When it was last checked that the clipboard still holds `clip`.
    clip_check: Instant,
    /// The next job starts paused (a clipboard copy waiting for a paste).
    next_paused: bool,
    /// The next job is a run of this saved backup, leaving out the files it already copied.
    next_backup: Option<(String, std::collections::HashSet<String>)>,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> App {
        theme::install(&cc.egui_ctx);
        let (tx, rx) = channel();
        worker::spawn_watcher(tx.clone(), cc.egui_ctx.clone());

        let drops = Arc::new(Mutex::new(dnd::Shared::default()));
        let mut drop_target = None;
        let mut paste_key = Arc::new(AtomicBool::new(false));
        if let Ok(handle) = cc.window_handle()
            && let RawWindowHandle::Win32(h) = handle.as_raw() {
                let hwnd = windows::Win32::Foundation::HWND(h.hwnd.get() as *mut _);
                drop_target = dnd::register(hwnd, drops.clone(), cc.egui_ctx.clone()).ok().map(|t| (hwnd, t));
                paste_key = paste::watch_shortcut(hwnd, cc.egui_ctx.clone());
            }

        let settings = Settings::load();
        let mut app = App {
            tx: tx.clone(),
            rx,
            devices: Vec::new(),
            adb_available: false,
            conn: None,
            next_session: 1,
            chosen_mode: None,
            local: Pane::new(Side::Local),
            device: Pane::new(Side::Device),
            active: Side::Local,
            pending_path: VecDeque::new(),
            space: None,
            jobs: Vec::new(),
            next_job: 1,
            strip_open: false,
            dialog: None,
            toasts: Vec::new(),
            drops,
            drop_target,
            paste_key,
            drag_outs: Vec::new(),
            next_urgent: false,
            live_refresh: Instant::now(),
            script: std::env::var("DROIDHAUL_SCRIPT").map(|s| s.split(';').map(|p| p.trim().to_string()).collect()).unwrap_or_default(),
            script_wait: None,
            inject: VecDeque::new(),
            updater: update::Updater::default(),
            empty_recheck: Instant::now(),
            ctx: cc.egui_ctx.clone(),
            local_space: None,
            pending_explicit: false,
            enter_storage: true,
            local_measure_gen: Arc::new(AtomicU64::new(0)),
            local_search_gen: Arc::new(AtomicU64::new(0)),
            local_thumbs: local::spawn_thumbnailer(tx.clone(), cc.egui_ctx.clone()),
            clip: None,
            clip_check: Instant::now(),
            next_paused: false,
            next_backup: None,
            settings,
        };
        sweep_old_clip_folders();
        if app.settings.check_updates && !droidhaul::demo::enabled() {
            app.updater.spawn_check(cc.egui_ctx.clone());
        }
        app.local.show_hidden = app.settings.show_hidden;
        app.local.grid = app.settings.local_grid;
        app.device.grid = app.settings.device_grid;
        app.device.show_hidden = app.settings.show_hidden;
        let start = app.settings.local_dir.clone().filter(|p| p.is_dir());
        match start {
            Some(p) => app.local_go(local_crumbs(&p), false),
            None => app.local_go(Vec::new(), false),
        }
        if droidhaul::demo::enabled() {
            app.start_demo();
        }
        app
    }

    /// Mock data for screenshots: a made-up phone opened at its camera folder, and a scratch
    /// folder of earlier backups on the PC side, shown as "Pictures › Phone backup".
    fn start_demo(&mut self) {
        self.settings.device_path = vec!["Internal storage".into(), "DCIM".into(), "Camera".into()];
        if let Ok(folder) = droidhaul::demo::make_local_folder() {
            let pictures = folder.parent().unwrap().to_path_buf();
            let crumbs = vec![
                Crumb { key: pictures.display().to_string(), name: "Pictures".into() },
                Crumb { key: folder.display().to_string(), name: "Phone backup".into() },
            ];
            self.local_go(crumbs, false);
        }
    }

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toasts.push(Toast { text: text.into(), error, at: Instant::now() });
    }

    fn ready(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.state == ConnState::Ready)
    }

    /// Connected over MTP, but the device offers no storages: a phone set to "Charging only"
    /// (or locked) still answers over MTP, just with nothing in it.
    fn no_storages(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| c.state == ConnState::Ready && c.kind == Kind::Mtp)
            && self.device.crumbs.is_empty()
            && !self.device.loading
            && self.device.error.is_none()
            && self.device.rows().is_empty()
    }

    /// The USB link of the device that is open.
    fn current_link(&self) -> Option<droidhaul::usb::Link> {
        let key = &self.conn.as_ref()?.slot;
        self.devices.iter().find(|d| &d.key == key)?.link
    }

    /// Jobs running or queued; a clipboard copy nobody has pasted yet doesn't count.
    fn active_jobs(&self) -> usize {
        self.jobs.iter().filter(|j| !j.done && !j.standby).count()
    }

    fn device_name(&self) -> String {
        self.conn
            .as_ref()
            .map(|c| c.name.clone())
            .or_else(|| self.devices.first().map(|d| d.name.clone()))
            .unwrap_or_else(|| "Device".into())
    }

    // -----------------------------------------------------------------------
    // Connections

    fn preferred_kind(&self, slot: &DeviceSlot) -> Kind {
        if let Some((key, kind)) = &self.chosen_mode
            && key == &slot.key {
                let possible = match kind {
                    Kind::Adb => slot.adb_ready(),
                    Kind::Mtp => slot.mtp.is_some(),
                };
                if possible {
                    return *kind;
                }
            }
        if slot.adb_ready() && (self.settings.prefer_adb || slot.mtp.is_none()) { Kind::Adb } else { Kind::Mtp }
    }

    fn connect(&mut self, slot: DeviceSlot, kind: Kind, ctx: &egui::Context) {
        dlog!("connect {} {:?}", slot.key, kind);
        let target = match (kind, &slot.mtp, &slot.adb) {
            (Kind::Adb, _, Some(a)) => Target::Adb { serial: a.serial.clone(), fallback: slot.mtp.clone() },
            (_, Some(m), _) => Target::Mtp(m.clone()),
            (_, None, Some(a)) => Target::Adb { serial: a.serial.clone(), fallback: None },
            _ => return,
        };
        let id = self.next_session;
        self.next_session += 1;
        // Clipboard items point at objects of the old connection.
        self.retire_clip();
        let session = worker::connect(id, target.clone(), self.tx.clone(), ctx.clone());
        let root_id = match target.kind() {
            Kind::Mtp => droidhaul::mtp::ROOT_ID.to_string(),
            Kind::Adb => String::new(),
        };
        // Keep the place when switching modes: folder names are the same either way.
        let names: Vec<String> = match &self.conn {
            Some(c) if c.slot == slot.key => self.device.crumbs.iter().map(|c| c.name.clone()).collect(),
            _ => self.settings.device_path.clone(),
        };
        self.conn = Some(Conn { session, slot: slot.key.clone(), name: slot.name.clone(), kind: target.kind(), state: ConnState::Connecting, root_id });
        self.space = None;
        self.pending_path = names.into();
        self.enter_storage = true;
        self.device.go(Vec::new(), false);
        self.device.clear_history();
    }

    fn on_devices(&mut self, slots: Vec<DeviceSlot>, adb_available: bool, ctx: &egui::Context) {
        dlog!("devices: {:?}", slots.iter().map(|s| (&s.key, s.mtp.is_some(), s.adb.as_ref().map(|a| &a.state))).collect::<Vec<_>>());
        self.devices = slots;
        self.adb_available = adb_available;
        let busy = self.active_jobs() > 0;
        if let Some(c) = &self.conn {
            let slot = self.devices.iter().find(|d| d.key == c.slot).cloned();
            match slot {
                // Gone, and nothing is waiting for it: forget it.
                None if !busy => {
                    self.conn = None;
                    self.device.go(Vec::new(), false);
                }
                // Switch to the faster mode when it becomes available (e.g. debugging was just allowed).
                Some(slot) if !busy && self.preferred_kind(&slot) != c.kind && !matches!(c.state, ConnState::Connecting) => {
                    let kind = self.preferred_kind(&slot);
                    self.connect(slot, kind, ctx);
                }
                Some(slot) if matches!(c.state, ConnState::Failed(_)) => {
                    let kind = self.preferred_kind(&slot);
                    self.connect(slot, kind, ctx);
                }
                _ => {}
            }
        }
        if self.conn.is_none()
            && let Some(slot) = self.devices.first().cloned() {
                let kind = self.preferred_kind(&slot);
                self.connect(slot, kind, ctx);
            }
    }

    fn session_id(&self) -> u64 {
        self.conn.as_ref().map(|c| c.session.id).unwrap_or(0)
    }

    // -----------------------------------------------------------------------
    // Navigation

    fn local_go(&mut self, crumbs: Vec<Crumb>, remember: bool) {
        self.local_measure_gen.fetch_add(1, Ordering::SeqCst);
        self.local_search_gen.fetch_add(1, Ordering::SeqCst);
        self.local_thumbs.1.fetch_add(1, Ordering::SeqCst);
        let req = self.local.go(crumbs, remember);
        self.load_local(req);
    }

    fn load_local(&mut self, req: u64) {
        match self.local.crumbs.last() {
            None => self.local.set_rows(local::roots()),
            Some(c) => {
                let path = PathBuf::from(&c.key);
                let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
                std::thread::spawn(move || {
                    let result = local::list(&path);
                    let space = local::disk_space(&path);
                    let _ = tx.send(Msg::LocalListing { req, result, space });
                    ctx.request_repaint();
                });
                self.settings.local_dir = Some(PathBuf::from(&c.key));
            }
        }
        if self.local.crumbs.is_empty() {
            self.settings.local_dir = None;
            self.local_space = None;
        }
    }

    fn device_go(&mut self, crumbs: Vec<Crumb>, remember: bool) {
        if let Some(c) = &self.conn {
            let _ = c.session.browse.send(Cmd::CancelMeasures);
            let _ = c.session.browse.send(Cmd::CancelSearch);
            let _ = c.session.browse.send(Cmd::CancelThumbs);
        }
        let req = self.device.go(crumbs, remember);
        self.load_device(req);
    }

    fn load_device(&mut self, req: u64) {
        let Some(conn) = &self.conn else { return };
        if conn.state == ConnState::Connecting {
            return;
        }
        let id = self.device.crumbs.last().map(|c| c.key.clone()).unwrap_or_else(|| conn.root_id.clone());
        dlog!("list req {req} id {id:?}");
        let _ = conn.session.browse.send(Cmd::List { req, id });
        if let Some(storage) = self.device.crumbs.first() {
            let _ = conn.session.browse.send(Cmd::Space { storage_id: storage.key.clone() });
        } else {
            self.space = None;
        }
    }

    fn reload(&mut self, side: Side) {
        match side {
            Side::Local => {
                let req = self.local.reload();
                self.load_local(req);
            }
            Side::Device => {
                let req = self.device.reload();
                self.load_device(req);
            }
        }
        // Search results may have changed too: search again.
        let pane = if side == Side::Local { &mut self.local } else { &mut self.device };
        if pane.search.is_some()
            && let Some((req, query)) = pane.begin_search() {
                self.search(side, req, query);
            }
    }

    /// Search the open folder and its subfolders; hits arrive as `Msg::SearchHits`.
    fn search(&mut self, side: Side, req: u64, query: String) {
        match side {
            Side::Local => {
                let Some(root) = self.local_dest(None) else { return };
                let generation = self.local_search_gen.fetch_add(1, Ordering::SeqCst) + 1;
                let (current, tx, ctx) = (self.local_search_gen.clone(), self.tx.clone(), self.ctx.clone());
                let show_hidden = self.local.show_hidden;
                std::thread::spawn(move || {
                    let send = |hits: Vec<Row>, folders: u64, done: bool| {
                        let _ = tx.send(Msg::SearchHits { session: 0, req, hits, folders, done });
                        ctx.request_repaint();
                    };
                    let (mut hits, mut found, mut folders) = (Vec::new(), 0usize, 0u64);
                    let mut todo: Vec<(Vec<Crumb>, PathBuf)> = vec![(Vec::new(), root)];
                    let mut sent = Instant::now();
                    while let Some((rel, dir)) = todo.pop() {
                        if current.load(Ordering::SeqCst) != generation {
                            return;
                        }
                        folders += 1;
                        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
                        for e in entries.flatten() {
                            let name = e.file_name().to_string_lossy().into_owned();
                            if name.ends_with(droidhaul::transfer::PART_SUFFIX) {
                                continue;
                            }
                            // Not following links keeps junction loops out.
                            let Ok(meta) = e.metadata() else { continue };
                            let row = local::row_for(&e.path(), &meta);
                            if row.hidden && !show_hidden {
                                continue;
                            }
                            if meta.is_dir() && !meta.file_type().is_symlink() {
                                let mut below = rel.clone();
                                below.push(Crumb { key: row.key.clone(), name: name.clone() });
                                todo.push((below, e.path()));
                            }
                            if pane::matches_filter(&name.to_lowercase(), &query) {
                                let mut row = row;
                                row.rel = rel.clone();
                                hits.push(row);
                                found += 1;
                            }
                        }
                        if found >= pane::SEARCH_MAX_HITS {
                            break;
                        }
                        if sent.elapsed() >= Duration::from_millis(250) {
                            sent = Instant::now();
                            send(std::mem::take(&mut hits), folders, false);
                        }
                    }
                    if current.load(Ordering::SeqCst) == generation {
                        send(hits, folders, true);
                    }
                });
            }
            Side::Device => {
                let (Some(conn), Some(here)) = (&self.conn, self.device.crumbs.last()) else { return };
                let cmd = Cmd::Search { req, id: here.key.clone(), query, hidden: self.device.show_hidden };
                let _ = conn.session.browse.send(cmd);
            }
        }
    }

    /// Ask for thumbnails of rows that came on screen in a grid.
    fn want_thumbs(&mut self, side: Side, rows: Vec<Row>) {
        match side {
            Side::Local => {
                let (requests, current) = &self.local_thumbs;
                let generation = current.load(Ordering::SeqCst);
                for r in rows {
                    if let Some(path) = r.path {
                        let _ = requests.send((generation, r.key, path));
                    }
                }
            }
            Side::Device => {
                let Some(conn) = &self.conn else { return };
                for r in rows {
                    if let Some(entry) = r.entry {
                        let _ = conn.session.browse.send(Cmd::Thumb { key: r.key, entry });
                    }
                }
            }
        }
    }

    fn stop_search(&mut self, side: Side) {
        match side {
            Side::Local => {
                self.local_search_gen.fetch_add(1, Ordering::SeqCst);
            }
            Side::Device => {
                if let Some(c) = &self.conn {
                    let _ = c.session.browse.send(Cmd::CancelSearch);
                }
            }
        }
    }

    fn pane_action(&mut self, side: Side, action: Action) {
        let pane = match side {
            Side::Local => &mut self.local,
            Side::Device => &mut self.device,
        };
        match action {
            Action::Focus => self.active = side,
            Action::Navigate(crumbs) => self.go(side, crumbs, true),
            Action::Back => {
                if let Some(c) = pane.take_back() {
                    self.go(side, c, false);
                }
            }
            Action::Forward => {
                if let Some(c) = pane.take_forward() {
                    self.go(side, c, false);
                }
            }
            Action::Up => {
                let mut c = pane.crumbs.clone();
                if c.pop().is_some() {
                    self.go(side, c, true);
                }
            }
            Action::Refresh => self.reload(side),
            Action::Open(row) => self.open(side, row),
            Action::Copy(rows) => self.copy(side, rows, None, false),
            Action::Move(rows) => self.copy(side, rows, None, true),
            Action::DropHere { rows, into, moving } => {
                let from = if side == Side::Device { Side::Local } else { Side::Device };
                self.copy(from, rows, into, moving);
            }
            Action::Paste(into) => match side {
                Side::Device => self.paste(into),
                Side::Local => self.paste_local(into),
            },
            Action::ClipCopy(rows) => self.clip_copy(side, rows, false),
            Action::ClipCut(rows) => self.clip_copy(side, rows, true),
            Action::MeasureSize(rows) => self.measure(side, rows),
            Action::PinHere => self.pin_here(side),
            Action::UnpinHere => self.unpin_here(side),
            Action::PinRow(row) => self.pin_row(side, row),
            Action::OpenPin(i) => self.open_pin(side, i),
            Action::Search { req, query } => self.search(side, req, query),
            Action::WantThumbs(rows) => self.want_thumbs(side, rows),
            Action::SetGrid(on) => {
                match side {
                    Side::Local => {
                        self.local.grid = on;
                        self.settings.local_grid = on;
                    }
                    Side::Device => {
                        self.device.grid = on;
                        self.settings.device_grid = on;
                    }
                }
                self.settings.save();
            }
            Action::StopSearch => self.stop_search(side),
            Action::RemovePin(i) => {
                match side {
                    Side::Local if i < self.settings.local_pins.len() => {
                        self.settings.local_pins.remove(i);
                    }
                    Side::Device if i < self.settings.device_pins.len() => {
                        self.settings.device_pins.remove(i);
                    }
                    _ => {}
                }
                self.settings.save();
            }
            Action::Delete(rows) => self.dialog = Some(Dialog::Delete { side, rows }),
            Action::Rename(row) => self.dialog = Some(Dialog::Rename { side, name: row.name.clone(), row }),
            Action::NewFolder => {
                let taken: Vec<String> = pane.rows().iter().map(|r| r.name.to_lowercase()).collect();
                let name = droidhaul::transfer::unique_name("New folder", |n| taken.contains(&n.to_lowercase()));
                self.dialog = Some(Dialog::NewFolder { side, name });
            }
            Action::Reveal(row) => {
                if let Some(p) = &row.path {
                    local::reveal(p);
                }
            }
            Action::TypedPath(text) => self.typed_path(side, text),
        }
    }

    fn go(&mut self, side: Side, crumbs: Vec<Crumb>, remember: bool) {
        match side {
            Side::Local => self.local_go(crumbs, remember),
            Side::Device => {
                self.pending_path.clear();
                self.device_go(crumbs, remember);
            }
        }
    }

    fn typed_path(&mut self, side: Side, text: String) {
        let text = text.trim().trim_matches('"').to_string();
        match side {
            Side::Local => {
                let p = PathBuf::from(&text);
                if text.is_empty() || text.eq_ignore_ascii_case("this pc") {
                    self.local_go(Vec::new(), true);
                } else if p.is_dir() {
                    self.local_go(local_crumbs(&p), true);
                } else {
                    self.toast(format!("Can't find the folder {text}"), true);
                }
            }
            Side::Device => {
                let device = self.device_name();
                let names: Vec<String> = text
                    .split(['/', '\\'])
                    .filter(|p| !p.is_empty() && !p.eq_ignore_ascii_case(&device))
                    .map(String::from)
                    .collect();
                self.device_go(Vec::new(), true);
                self.pending_path = names.into();
                self.pending_explicit = true;
            }
        }
    }

    fn open(&mut self, side: Side, row: Row) {
        match side {
            Side::Local => {
                if let Some(p) = &row.path {
                    local::open(p);
                }
            }
            Side::Device => {
                // Copy it to a temporary folder, then open it from there.
                let Some(item) = self.remote_item(&row) else { return };
                let dir = std::env::temp_dir().join("droidhaul-open").join(format!("{}", self.next_job));
                let file = dir.join(droidhaul::transfer::local_name(&row.name));
                let opts = Options { conflict: Conflict::Replace, ..self.options() };
                self.next_urgent = true;
                self.start_job(Spec::Download { sources: vec![item], dest: dir }, opts, Some(file), None);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Transfers

    fn options(&self) -> Options {
        Options { conflict: self.settings.conflict, verify: self.settings.verify, retries: 3, remove_source: false }
    }

    /// Options for a copy, or for a move when `moving`.
    fn options_for(&self, moving: bool) -> Options {
        Options { remove_source: moving, ..self.options() }
    }

    fn remote_item(&self, row: &Row) -> Option<RemoteItem> {
        let entry = row.entry.clone()?;
        let mut path: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
        path.extend(row.rel.iter().map(|c| c.name.clone()));
        path.push(row.name.clone());
        Some(RemoteItem { entry, path })
    }

    /// The device folder to copy into: a folder row, or the open folder.
    fn remote_dest(&self, into: Option<&Row>) -> Option<RemoteDir> {
        let storage = self.device.crumbs.first()?;
        let mut path: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
        let id = match into {
            Some(row) => {
                path.extend(row.rel.iter().map(|c| c.name.clone()));
                path.push(row.name.clone());
                row.key.clone()
            }
            None => self.device.crumbs.last()?.key.clone(),
        };
        Some(RemoteDir { id, path, storage_id: storage.key.clone() })
    }

    fn local_dest(&self, into: Option<&Row>) -> Option<PathBuf> {
        match into {
            Some(row) => row.path.clone(),
            None => self.local.crumbs.last().map(|c| PathBuf::from(&c.key)),
        }
    }

    /// Copy (or move) rows from `from` to the other side, into a folder row there or its
    /// open folder.
    fn copy(&mut self, from: Side, rows: Vec<Row>, into: Option<Row>, moving: bool) {
        if rows.is_empty() {
            return;
        }
        match from {
            Side::Local => {
                if !self.ready() {
                    self.toast("Connect the device first", true);
                    return;
                }
                let Some(dest) = self.remote_dest(into.as_ref()) else {
                    self.toast("Open a storage or folder on the device first", true);
                    return;
                };
                // Drives and the start page's folders can be copied, not moved.
                let moving = moving && !self.local.crumbs.is_empty();
                let sources: Vec<PathBuf> = rows.iter().filter_map(|r| r.path.clone()).collect();
                self.start_job(Spec::Upload { sources, dest }, self.options_for(moving), None, None);
            }
            Side::Device => {
                let Some(dest) = self.local_dest(into.as_ref()) else {
                    self.toast("Open a folder on this PC first", true);
                    return;
                };
                let moving = moving && !self.device.crumbs.is_empty();
                let sources: Vec<RemoteItem> = rows.iter().filter_map(|r| self.remote_item(r)).collect();
                self.start_job(Spec::Download { sources, dest }, self.options_for(moving), None, None);
            }
        }
    }

    fn start_job(&mut self, spec: Spec, opts: Options, open_after: Option<PathBuf>, cleanup: Option<PathBuf>) -> Option<u64> {
        let Some(conn) = &self.conn else {
            self.toast("Connect the device first", true);
            return None;
        };
        let id = self.next_job;
        self.next_job += 1;
        let mut job = Job::new(id, spec.clone(), opts);
        if std::mem::take(&mut self.next_paused) {
            job.control.pause();
        }
        let backup = self.next_backup.take().map(|(backup, known)| {
            job.backup(known);
            backup
        });
        let view = JobView {
            id,
            title: job.title.clone(),
            spec,
            opts,
            snap: job.snap.clone(),
            control: job.control.clone(),
            done: false,
            open_after,
            cleanup,
            show_details: false,
            staging: false,
            standby: false,
            backup,
        };
        let urgent = std::mem::take(&mut self.next_urgent);
        if conn.session.jobs.send(Cmd::Job(Box::new(job), urgent)).is_err() {
            self.toast("The connection to the device was closed", true);
            return None;
        }
        // Keep the list in the order the device thread runs them.
        let at = if urgent { self.first_active_index() } else { self.jobs.len() };
        self.jobs.insert(at, view);
        Some(id)
    }

    /// Where the running and queued transfers start in `jobs`.
    fn first_active_index(&self) -> usize {
        self.jobs.iter().position(|j| !j.done && !j.standby).unwrap_or(self.jobs.len())
    }

    /// The transfer the device thread is working on: the first one not paused.
    fn running_job(&self) -> Option<u64> {
        self.jobs.iter().find(|j| !j.done && !j.standby && !j.control.paused()).map(|j| j.id)
    }

    /// Run a queued transfer now: it goes ahead of the rest and starts between the files of
    /// the one running, which carries on afterwards.
    fn run_now(&mut self, id: u64) {
        let Some(conn) = &self.conn else { return };
        let _ = conn.session.jobs.send(Cmd::Prioritize(id));
        if let Some(pos) = self.jobs.iter().position(|j| j.id == id) {
            let view = self.jobs.remove(pos);
            view.control.resume();
            let at = self.first_active_index();
            self.jobs.insert(at, view);
        }
    }

    /// Pause every transfer, or resume them all when they are all paused already.
    fn pause_all(&mut self) {
        let active: Vec<&JobView> = self.jobs.iter().filter(|j| !j.done && !j.standby).collect();
        let resume = active.iter().all(|j| j.control.paused());
        for j in active {
            if resume {
                j.control.resume();
            } else {
                j.control.pause();
            }
        }
    }

    fn cancel_all(&mut self) {
        for j in self.jobs.iter().filter(|j| !j.done && !j.standby) {
            j.control.cancel();
        }
    }

    fn retry(&mut self, id: u64) {
        let Some(j) = self.jobs.iter().find(|j| j.id == id) else { return };
        // Files that made it are skipped, the rest are copied again.
        let opts = Options { conflict: Conflict::SkipSameSize, ..j.opts };
        let spec = j.spec.clone();
        self.start_job(spec, opts, None, None);
    }

    fn on_job_done(&mut self, job: u64) {
        let Some(j) = self.jobs.iter_mut().find(|j| j.id == job) else { return };
        j.done = true;
        let snap = j.snap.lock().unwrap().clone();
        let (open_after, cleanup) = (j.open_after.take(), j.cleanup.take());
        if let Some(id) = j.backup.clone() {
            if let Err(e) = backup::remember(&id, &snap.confirmed) {
                self.toast(format!("Couldn't update the backup's record: {e}"), true);
            }
            if snap.phase == Phase::Done
                && let Some(b) = self.settings.backups.iter_mut().find(|b| b.id == id)
            {
                b.last_run = Some(backup::now());
                self.settings.save();
            }
            if snap.phase == Phase::Done && snap.copied_files == 0 && snap.failed_files == 0 {
                self.toast("Nothing new to back up", false);
            }
        }
        let Some(j) = self.jobs.iter_mut().find(|j| j.id == job) else { return };
        let upload = matches!(j.spec, Spec::Upload { .. } | Spec::Delete { .. } | Spec::Within { .. });
        let staging = j.staging;
        // A move changed the side it came from as well.
        let both = j.opts.remove_source;
        if let Some(dir) = cleanup {
            let _ = std::fs::remove_dir_all(dir);
        }
        if let Some(file) = open_after
            && snap.phase == Phase::Done && file.exists() {
                local::open(&file);
            }
        if snap.failed_files > 0 {
            self.toast(snap.summary.clone(), true);
            self.strip_open = true;
        }
        if upload || both {
            self.reload(Side::Device);
        }
        if (!upload && !staging) || both {
            self.reload(Side::Local);
        }
    }

    // -----------------------------------------------------------------------
    // Messages from the threads

    fn pump(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx.try_recv() {
            let current = self.session_id();
            match &msg {
                Msg::Listing { session, req, result } => dlog!("listing s{session} r{req} (want s{current} r{}) ok={}", self.device.req, result.is_ok()),
                Msg::Connected { session } => dlog!("connected s{session}"),
                Msg::Lost { session } => dlog!("lost s{session}"),
                Msg::Back { session } => dlog!("back s{session}"),
                Msg::ConnectFailed { session, error } => dlog!("failed s{session}: {error}"),
                Msg::JobDone { job, .. } => dlog!("job done {job}"),
                _ => {}
            }
            match msg {
                Msg::Devices { slots, adb_available } => self.on_devices(slots, adb_available, ctx),
                Msg::Connected { session } if session == current => {
                    if let Some(c) = &mut self.conn {
                        c.state = ConnState::Ready;
                    }
                    let req = self.device.reload();
                    self.load_device(req);
                }
                Msg::ConnectFailed { session, error } if session == current => {
                    if let Some(c) = &mut self.conn {
                        c.state = ConnState::Failed(error);
                    }
                }
                Msg::Lost { session } if session == current => {
                    if let Some(c) = &mut self.conn {
                        c.state = ConnState::Lost;
                    }
                }
                Msg::SwitchedToMtp { session } if session == current => {
                    if let Some(c) = &mut self.conn {
                        c.kind = Kind::Mtp;
                        c.state = ConnState::Ready;
                        c.root_id = droidhaul::mtp::ROOT_ID.to_string();
                        // MTP allows one operation at a time: browse through the job thread.
                        c.session.browse = c.session.jobs.clone();
                    }
                    // Object IDs differ between the modes: find the same folder again by name.
                    let names: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
                    self.device_go(Vec::new(), false);
                    self.pending_path = names.into();
                    self.toast("ADB stopped responding, so the transfer continues over MTP", false);
                }
                Msg::Back { session } if session == current => {
                    if let Some(c) = &mut self.conn {
                        c.state = ConnState::Ready;
                    }
                    self.reload(Side::Device);
                    if self.active_jobs() > 0 {
                        self.toast("The device is back. Transfers continue.", false);
                    }
                }
                Msg::Listing { session, req, result } if session == current && req == self.device.req => {
                    self.on_device_listing(result);
                }
                Msg::Space { session, storage_id, value } if session == current => {
                    if self.device.crumbs.first().is_some_and(|c| c.key == storage_id) {
                        self.space = value;
                    }
                    if let Some((total, free)) = value {
                        for r in self.device.rows_mut().iter_mut().filter(|r| r.key == storage_id) {
                            r.note = format!("{} free of {}", droidhaul::human_size(free), droidhaul::human_size(total));
                        }
                    }
                }
                Msg::OpDone { session, result } if session == current => {
                    match result {
                        Ok(text) => self.toast(text, false),
                        Err(e) => self.toast(e, true),
                    }
                    self.reload(Side::Device);
                }
                Msg::JobDone { job, .. } => self.on_job_done(job),
                Msg::FolderSize { session: 0, key, size } => self.local.set_size(&key, size),
                Msg::SearchHits { session: 0, req, hits, folders, done } => self.local.add_hits(req, hits, folders, done),
                Msg::Thumb { session, key, image } if session == 0 || session == current => {
                    let texture = image.map(|img| {
                        let pixels = egui::ColorImage::from_rgba_unmultiplied([img.width as usize, img.height as usize], &img.rgba);
                        ctx.load_texture(format!("thumb:{key}"), pixels, egui::TextureOptions::LINEAR)
                    });
                    if session == 0 {
                        self.local.set_thumb(&key, texture);
                    } else {
                        self.device.set_thumb(&key, texture);
                    }
                }
                Msg::SearchHits { session, req, hits, folders, done } if session == current => {
                    self.device.add_hits(req, hits, folders, done);
                }
                Msg::FolderSize { session, key, size } if session == current => self.device.set_size(&key, size),
                Msg::LocalListing { req, result, space } if req == self.local.req => {
                    self.local_space = space;
                    match result {
                        Ok(rows) => self.local.set_rows(rows),
                        Err(e) => self.local.set_error(e),
                    }
                }
                _ => {}
            }
        }
    }

    fn on_device_listing(&mut self, result: Result<Vec<droidhaul::backend::Entry>, String>) {
        let at_root = self.device.crumbs.is_empty();
        match result {
            Ok(entries) => {
                let mut rows: Vec<Row> = entries
                    .into_iter()
                    .filter(|e| !e.name.ends_with(droidhaul::transfer::PART_SUFFIX))
                    .map(Row::from_entry)
                    .collect();
                if at_root {
                    for r in &mut rows {
                        r.icon = icon::HARD_DRIVE;
                        r.hidden = false;
                        if let Some(c) = &self.conn {
                            let _ = c.session.browse.send(Cmd::Space { storage_id: r.key.clone() });
                        }
                    }
                }
                // Restore the last place, or step into the only storage.
                let next = if let Some(name) = self.pending_path.front().cloned() {
                    match rows.iter().find(|r| r.is_dir && r.name.eq_ignore_ascii_case(&name)) {
                        Some(r) => {
                            self.pending_path.pop_front();
                            Some(r.clone())
                        }
                        // One storage, under another name: phones name it differently over MTP
                        // and ADB ("Internal storage" / "Internal shared storage"). A path that
                        // leaves the storage out ("DCIM/Camera") starts in it too.
                        None if at_root && rows.len() == 1 => {
                            if droidhaul::transfer::looks_like_storage(&name) {
                                self.pending_path.pop_front();
                            }
                            Some(rows[0].clone())
                        }
                        None => {
                            if self.pending_explicit {
                                let place = self.device.crumbs.last().map(|c| c.name.clone()).unwrap_or_else(|| self.device_name());
                                self.toast(format!("Couldn't find '{name}' in {place}"), true);
                            }
                            self.pending_path.clear();
                            None
                        }
                    }
                } else if at_root && rows.len() == 1 && self.enter_storage {
                    // Only right after connecting: going up to the device later must stay there.
                    Some(rows[0].clone())
                } else {
                    None
                };
                if at_root {
                    self.enter_storage = false;
                }
                self.device.set_rows(rows);
                if self.pending_path.is_empty() {
                    self.pending_explicit = false;
                }
                if let Some(r) = next {
                    let mut crumbs = self.device.crumbs.clone();
                    crumbs.push(Crumb { key: r.key, name: r.name });
                    self.device_go(crumbs, false);
                } else {
                    self.settings.device_path = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
                }
            }
            Err(e) => {
                self.pending_path.clear();
                self.pending_explicit = false;
                self.device.set_error(e);
            }
        }
    }

    fn take_external_drops(&mut self) {
        let (drops, errors) = {
            let mut s = self.drops.lock().unwrap();
            (std::mem::take(&mut s.drops), std::mem::take(&mut s.errors))
        };
        for e in errors {
            self.toast(e, true);
        }
        for d in drops {
            if d.side != Side::Device {
                continue;
            }
            let into = d.key.as_ref().and_then(|k| self.device.rows().iter().find(|r| &r.key == k).cloned());
            match self.remote_dest(into.as_ref()) {
                Some(dest) if self.ready() => {
                    self.start_job(Spec::Upload { sources: d.paths, dest }, self.options(), None, d.temp);
                }
                _ => {
                    self.toast("Open a folder on the device first, then drop the files there", true);
                    if let Some(t) = d.temp {
                        let _ = std::fs::remove_dir_all(t);
                    }
                }
            }
        }
    }

    /// Paste into the device pane: into a folder row, or the open folder. Device files cut
    /// or copied in DroidHaul move or copy within the device; files from the PC are copied
    /// up, or moved when they were cut.
    fn paste(&mut self, into: Option<Row>) {
        if !self.ready() {
            self.toast("Connect the device first", true);
            return;
        }
        let Some(dest) = self.remote_dest(into.as_ref()) else {
            self.toast("Open a storage or folder on the device first", true);
            return;
        };
        if let Some((items, cut)) = self.current_clip().map(|c| (c.items.clone(), c.cut)) {
            self.start_job(Spec::Within { sources: items, dest }, self.options_for(cut), None, None);
            if cut {
                // A cut is pasted once.
                self.retire_clip();
            }
            return;
        }
        match paste::read() {
            Ok(Some((sources, temp))) => {
                // Files inside a zip and the like were extracted to a temporary folder: those
                // can only be copied.
                let moving = temp.is_none() && paste::is_cut();
                if self.start_job(Spec::Upload { sources, dest }, self.options_for(moving), None, temp.clone()).is_none() {
                    if let Some(t) = temp {
                        let _ = std::fs::remove_dir_all(t);
                    }
                } else if moving {
                    paste::clear();
                }
            }
            Ok(None) => self.toast("There are no copied files to paste", false),
            Err(e) => self.toast(format!("Couldn't read the copied files: {e:#}"), true),
        }
    }

    /// Ctrl+V or Shift+Insert outside a text field pastes files into the device pane.
    fn paste_shortcut(&mut self, ctx: &egui::Context) {
        if !self.paste_key.swap(false, Ordering::SeqCst) || self.dialog.is_some() || ctx.wants_keyboard_input() {
            return;
        }
        match self.active {
            Side::Device => self.paste(None),
            Side::Local => self.paste_local(None),
        }
    }

    /// The device files this app put on the clipboard, if the clipboard still holds them.
    fn current_clip(&self) -> Option<&ClipStage> {
        self.clip.as_ref().filter(|c| dragout::on_clipboard(&c.data))
    }

    /// Paste into the PC pane: device files copied in DroidHaul go straight there.
    fn paste_local(&mut self, into: Option<Row>) {
        if let Some((items, cut)) = self.current_clip().map(|c| (c.items.clone(), c.cut)) {
            let Some(dest) = self.local_dest(into.as_ref()) else {
                self.toast("Open a folder on this PC first", true);
                return;
            };
            if !self.ready() {
                self.toast("Connect the device first", true);
                return;
            }
            self.start_job(Spec::Download { sources: items, dest }, self.options_for(cut), None, None);
            if cut {
                self.retire_clip();
            }
        } else if paste::has_files() {
            // Only the device can receive files from the PC; say where to paste instead.
            self.toast("To copy these files to the device, click the device pane and paste there", false);
        }
    }

    /// Ctrl+C or Ctrl+X: put the rows on the Windows clipboard. PC files go on as they are;
    /// device files are copied into a staging folder only once something pastes them. A cut
    /// is offered as a move: the originals go once whoever pastes reports moving them.
    fn clip_copy(&mut self, side: Side, rows: Vec<Row>, cut: bool) {
        let count = |n: usize| if n == 1 { "1 item".to_string() } else { format!("{n} items") };
        let verb = if cut { "Cut" } else { "Copied" };
        match side {
            Side::Local => {
                if self.local.crumbs.is_empty() {
                    return;
                }
                let files: Vec<PathBuf> = rows.iter().filter_map(|r| r.path.clone()).collect();
                if files.is_empty() {
                    return;
                }
                self.retire_clip();
                match dragout::copy_existing(files.clone(), cut) {
                    Ok(()) => self.toast(format!("{verb} {}", count(files.len())), false),
                    Err(e) => self.toast(format!("Couldn't copy to the clipboard: {e:#}"), true),
                }
            }
            Side::Device => {
                if self.device.crumbs.is_empty() || !self.ready() {
                    return;
                }
                let items: Vec<RemoteItem> = rows.iter().filter_map(|r| self.remote_item(r)).collect();
                if items.is_empty() {
                    return;
                }
                self.retire_clip();
                let temp = std::env::temp_dir().join("droidhaul-clip").join(format!("{}-{}", std::process::id(), self.next_job));
                if let Err(e) = std::fs::create_dir_all(&temp) {
                    self.toast(format!("Couldn't make a staging folder: {e}"), true);
                    return;
                }
                // Placeholders, so whatever reads the list before pasting sees real paths.
                let mut files = Vec::new();
                for item in &items {
                    let p = temp.join(droidhaul::transfer::local_name(&item.entry.name));
                    let _ = if item.entry.is_dir { std::fs::create_dir_all(&p) } else { std::fs::File::create(&p).map(|_| ()) };
                    files.push(p);
                }
                let opts = Options { conflict: Conflict::Replace, ..self.options() };
                self.next_paused = true;
                let Some(job) = self.start_job(Spec::Download { sources: items.clone(), dest: temp.clone() }, opts, None, None) else {
                    let _ = std::fs::remove_dir_all(&temp);
                    return;
                };
                let Some(view) = self.jobs.iter_mut().find(|j| j.id == job) else { return };
                view.title = match items.as_slice() {
                    [one] => format!("Copy '{}' for pasting", one.entry.name),
                    many => format!("Copy {} items for pasting", many.len()),
                };
                view.staging = true;
                view.standby = true;
                let (snap, control) = (view.snap.clone(), view.control.clone());
                match dragout::copy_staged(files, snap, control.clone(), cut) {
                    Ok((data, state)) => {
                        self.clip = Some(ClipStage { data, state, items: items.clone(), temp, job, cut });
                        self.toast(format!("{verb} {}. Paste in another folder, in the PC pane or in Explorer.", count(items.len())), false);
                    }
                    Err(e) => {
                        control.cancel();
                        self.jobs.retain(|j| j.id != job);
                        let _ = std::fs::remove_dir_all(&temp);
                        self.toast(format!("Couldn't copy to the clipboard: {e:#}"), true);
                    }
                }
            }
        }
    }

    /// Let go of the device files on the clipboard: take them off it if they are still
    /// there, drop a copy nobody pasted, and delete the staging folder once it is free.
    fn retire_clip(&mut self) {
        let Some(c) = self.clip.take() else { return };
        dragout::take_off_clipboard(&c.data);
        if let Some(j) = self.jobs.iter().find(|j| j.id == c.job)
            && j.standby {
                j.control.cancel();
                self.jobs.retain(|j| j.id != c.job);
            }
        self.drag_outs.push((c.state, c.temp, c.job));
    }

    /// Keep the clipboard copy's state in step: once something pastes, its copy shows in the
    /// transfers like any other; once the clipboard holds something else, let it go.
    fn watch_clip(&mut self) {
        // Something is pasting: its copy goes ahead of anything queued, as it is waited on.
        let mut pasting = Vec::new();
        for j in &mut self.jobs {
            if j.standby && !j.control.paused() {
                j.standby = false;
                if !j.control.cancelled() {
                    pasting.push(j.id);
                }
            }
        }
        for id in pasting {
            self.run_now(id);
        }
        // Explorer pasted cut device files and moved them out of the staging folder: the
        // originals on the device go now, as long as the staged copy was complete.
        let moved = self.clip.as_ref().is_some_and(|c| c.cut && c.state.moved.load(Ordering::SeqCst));
        if moved && let Some(c) = self.clip.take() {
            let staged_ok = self.jobs.iter().find(|j| j.id == c.job).is_some_and(|j| {
                let s = j.snap.lock().unwrap();
                s.phase == Phase::Done && s.failed_files == 0
            });
            let items = c.items.clone();
            self.clip = Some(c);
            self.retire_clip();
            if staged_ok
                && let Some(id) = self.start_job(Spec::Delete { targets: items.clone() }, self.options(), None, None)
                && let Some(v) = self.jobs.iter_mut().find(|j| j.id == id)
            {
                v.title = match items.as_slice() {
                    [one] => format!("Finish moving '{}' (remove the original)", one.entry.name),
                    many => format!("Finish moving {} items (remove the originals)", many.len()),
                };
            }
        }
        if self.clip.is_some() && self.clip_check.elapsed() >= Duration::from_secs(1) {
            self.clip_check = Instant::now();
            if self.current_clip().is_none() {
                self.retire_clip();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Folder sizes and pins

    /// Add up the size of the folders among `rows`, showing the total as it grows.
    fn measure(&mut self, side: Side, rows: Vec<Row>) {
        for r in rows.into_iter().filter(|r| r.is_dir) {
            match side {
                Side::Local => {
                    let Some(path) = r.path.clone() else { continue };
                    self.local.start_measure(&r.key);
                    let (tx, ctx, gen_now) = (self.tx.clone(), self.ctx.clone(), self.local_measure_gen.clone());
                    let mine = gen_now.load(Ordering::SeqCst);
                    let key = r.key.clone();
                    std::thread::spawn(move || {
                        let send = |size: FolderSize| {
                            let _ = tx.send(Msg::FolderSize { session: 0, key: key.clone(), size });
                            ctx.request_repaint();
                        };
                        let mut size = FolderSize::default();
                        let mut todo = vec![path];
                        let mut sent = Instant::now();
                        while let Some(dir) = todo.pop() {
                            if gen_now.load(Ordering::SeqCst) != mine {
                                return;
                            }
                            match std::fs::read_dir(&dir) {
                                Ok(entries) => {
                                    for e in entries.flatten() {
                                        // Not following links keeps junction loops out.
                                        match e.file_type() {
                                            Ok(t) if t.is_dir() => todo.push(e.path()),
                                            Ok(t) if t.is_file() => {
                                                if let Ok(m) = e.metadata() {
                                                    size.bytes += m.len();
                                                    size.files += 1;
                                                }
                                            }
                                            Ok(_) => {}
                                            Err(_) => size.partial = true,
                                        }
                                    }
                                }
                                Err(_) => size.partial = true,
                            }
                            if sent.elapsed() >= Duration::from_millis(300) {
                                sent = Instant::now();
                                send(size);
                            }
                        }
                        size.done = true;
                        send(size);
                    });
                }
                Side::Device => {
                    let (Some(conn), Some(entry)) = (&self.conn, &r.entry) else { continue };
                    let _ = conn.session.browse.send(Cmd::Measure { key: r.key.clone(), id: entry.id.clone() });
                    self.device.start_measure(&r.key);
                }
            }
        }
    }

    /// Save a backup of the open device folder into the open PC folder, and run it.
    fn create_backup(&mut self) {
        let (Some(conn), Some(pc)) = (&self.conn, self.local_dest(None)) else { return };
        let folder: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
        if folder.is_empty() {
            return;
        }
        let existing = self.settings.backups.iter().position(|b| b.device_key == conn.slot && same_names(&b.folder, &folder) && same_path(&b.pc, &pc));
        let index = match existing {
            Some(i) => i,
            None => {
                let b = backup::Backup {
                    id: backup::new_id(),
                    device_key: conn.slot.clone(),
                    device_name: conn.name.clone(),
                    folder,
                    pc,
                    remove_after: false,
                    last_run: None,
                };
                self.settings.backups.push(b);
                self.settings.save();
                self.settings.backups.len() - 1
            }
        };
        self.run_backup(index);
    }

    /// Copy what is new in a saved backup's device folder into its PC folder.
    fn run_backup(&mut self, index: usize) {
        let Some(b) = self.settings.backups.get(index).cloned() else { return };
        if !self.ready() || self.conn.as_ref().is_some_and(|c| c.slot != b.device_key) {
            self.toast(format!("Connect {} to run this backup", b.device_name), true);
            return;
        }
        if self.jobs.iter().any(|j| !j.done && j.backup.as_deref() == Some(b.id.as_str())) {
            self.toast("That backup is running already", false);
            return;
        }
        let name = b.folder.last().cloned().unwrap_or_default();
        let entry = droidhaul::backend::Entry { id: String::new(), name: name.clone(), is_dir: true, size: 0, modified: None };
        let source = RemoteItem { entry, path: b.folder.clone() };
        let opts = Options { conflict: Conflict::SkipSameSize, remove_source: b.remove_after, ..self.options() };
        self.next_backup = Some((b.id.clone(), backup::known(&b.id)));
        let Some(id) = self.start_job(Spec::Download { sources: vec![source], dest: b.pc.clone() }, opts, None, None) else {
            self.next_backup = None;
            return;
        };
        if let Some(v) = self.jobs.iter_mut().find(|j| j.id == id) {
            v.title = format!("Back up {}", b.title());
        }
    }

    fn remove_backup(&mut self, index: usize) {
        if index < self.settings.backups.len() {
            let b = self.settings.backups.remove(index);
            backup::forget(&b.id);
            self.settings.save();
        }
    }

    fn backups_ui(&mut self, ui: &mut Ui) {
        let pal = Pal::of(ui.ctx());
        ui.set_width(380.0);
        ui.add_space(4.0);
        ui.label(egui::RichText::new("Backups").font(semibold(BODY)));
        ui.label(
            egui::RichText::new("Each run copies only the files earlier runs haven't, even ones you have since moved on the PC.")
                .size(SMALL)
                .color(pal.muted),
        );
        ui.add_space(6.0);
        let current = self.conn.as_ref().map(|c| c.slot.clone());
        let mut run = None;
        let mut remove = None;
        let mut changed = false;
        for (i, b) in self.settings.backups.iter_mut().enumerate() {
            let here = current.as_deref() == Some(b.device_key.as_str());
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(b.title()).font(semibold(BODY)).color(if here { pal.text } else { pal.muted }));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_button(ui, icon::TRASH, "Forget this backup (the copies stay)", true).clicked() {
                        remove = Some(i);
                    }
                    if theme::secondary_button(ui, "Back up now", here).on_disabled_hover_text(format!("Connect {}", b.device_name)).clicked() {
                        run = Some(i);
                    }
                });
            });
            let from = format!("{} › {}", b.device_name, b.folder.join(" › "));
            ui.label(egui::RichText::new(format!("{from}  →  {}", b.pc.display())).size(SMALL).color(pal.text2));
            let last = match b.last_run {
                Some(t) => format!("Last backed up {}", droidhaul::format_local_time(std::time::UNIX_EPOCH + Duration::from_secs(t))),
                None => "Not backed up yet".to_string(),
            };
            ui.label(egui::RichText::new(last).size(SMALL).color(pal.muted));
            if ui
                .checkbox(&mut b.remove_after, egui::RichText::new("Remove from the device once backed up").size(SMALL))
                .on_hover_text("Each file is deleted from the device only after its copy on the PC has been checked.")
                .changed()
            {
                changed = true;
            }
        }
        if changed {
            self.settings.save();
        }
        ui.separator();
        let device_folder = self.device.crumbs.last().map(|c| c.name.clone());
        let pc_folder = self.local_dest(None);
        let open_names: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
        let saved_already = pc_folder.as_ref().is_some_and(|p| {
            self.settings.backups.iter().any(|b| current.as_deref() == Some(b.device_key.as_str()) && same_names(&b.folder, &open_names) && same_path(&b.pc, p))
        });
        match (device_folder, pc_folder) {
            (Some(_), Some(_)) if saved_already => {}
            (Some(d), Some(p)) if self.ready() => {
                let to = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
                if ui.button(format!("{}  Back up '{d}' to '{to}'", icon::PLUS)).on_hover_text(format!("Copies new files from {d} into {}", p.join(&d).display())).clicked() {
                    self.create_backup();
                    ui.close();
                }
            }
            _ => {
                ui.label(
                    egui::RichText::new("To add one, open the device folder on the right and the PC folder to keep it in on the left.")
                        .size(SMALL)
                        .color(pal.muted),
                );
            }
        }
        if let Some(i) = run {
            self.run_backup(i);
            ui.close();
        }
        if let Some(i) = remove {
            self.remove_backup(i);
        }
    }

    /// Pinned folders of one side, then (on the device) suggested ones not pinned yet.
    fn pin_list(&self, side: Side) -> Vec<(PinView, PinTarget)> {
        match side {
            Side::Local => self
                .settings
                .local_pins
                .iter()
                .map(|p| {
                    let label = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
                    (PinView { label, detail: p.display().to_string(), suggested: false }, PinTarget::Local(p.clone()))
                })
                .collect(),
            Side::Device => {
                let view = |names: &[String], suggested: bool, label: Option<&str>| PinView {
                    label: label.map(String::from).unwrap_or_else(|| names.last().cloned().unwrap_or_default()),
                    detail: names.join(" › "),
                    suggested,
                };
                let mut out: Vec<(PinView, PinTarget)> =
                    self.settings.device_pins.iter().map(|n| (view(n, false, None), PinTarget::Device(n.clone()))).collect();
                // Suggestions sit under the open storage, or the first one on the start page.
                let storage = match self.device.crumbs.first() {
                    Some(c) => Some(c.name.clone()),
                    None => self.device.rows().first().map(|r| r.name.clone()),
                };
                if let Some(storage) = storage.filter(|_| self.ready()) {
                    for (label, rest) in SUGGESTED_PINS {
                        let mut names = vec![storage.clone()];
                        names.extend(rest.iter().map(|s| s.to_string()));
                        if !self.settings.device_pins.iter().any(|p| same_names(p, &names)) {
                            out.push((view(&names, true, Some(label)), PinTarget::Device(names)));
                        }
                    }
                }
                out
            }
        }
    }

    fn pinned_here(&self, side: Side) -> bool {
        match side {
            Side::Local => self.local_dest(None).is_some_and(|here| self.settings.local_pins.iter().any(|p| same_path(p, &here))),
            Side::Device => {
                let here: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
                !here.is_empty() && self.settings.device_pins.iter().any(|p| same_names(p, &here))
            }
        }
    }

    fn pin_here(&mut self, side: Side) {
        match side {
            Side::Local => {
                let Some(here) = self.local_dest(None) else { return };
                self.add_pin(PinTarget::Local(here));
            }
            Side::Device => {
                let here: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
                if !here.is_empty() {
                    self.add_pin(PinTarget::Device(here));
                }
            }
        }
    }

    fn pin_row(&mut self, side: Side, row: Row) {
        match side {
            Side::Local => {
                if let Some(p) = row.path {
                    self.add_pin(PinTarget::Local(p));
                }
            }
            Side::Device => {
                let mut names: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
                names.extend(row.rel.iter().map(|c| c.name.clone()));
                names.push(row.name);
                self.add_pin(PinTarget::Device(names));
            }
        }
    }

    fn add_pin(&mut self, target: PinTarget) {
        let name = match target {
            PinTarget::Local(p) => {
                let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
                if !self.settings.local_pins.iter().any(|q| same_path(q, &p)) {
                    self.settings.local_pins.push(p);
                }
                name
            }
            PinTarget::Device(names) => {
                let name = names.last().cloned().unwrap_or_default();
                if !self.settings.device_pins.iter().any(|q| same_names(q, &names)) {
                    self.settings.device_pins.push(names);
                }
                name
            }
        };
        self.settings.save();
        self.toast(format!("Pinned '{name}'"), false);
    }

    fn unpin_here(&mut self, side: Side) {
        match side {
            Side::Local => {
                let Some(here) = self.local_dest(None) else { return };
                self.settings.local_pins.retain(|p| !same_path(p, &here));
            }
            Side::Device => {
                let here: Vec<String> = self.device.crumbs.iter().map(|c| c.name.clone()).collect();
                self.settings.device_pins.retain(|p| !same_names(p, &here));
            }
        }
        self.settings.save();
    }

    fn open_pin(&mut self, side: Side, i: usize) {
        let Some((view, target)) = self.pin_list(side).into_iter().nth(i) else { return };
        match target {
            PinTarget::Local(p) if p.is_dir() => self.local_go(local_crumbs(&p), true),
            PinTarget::Local(p) => self.toast(format!("The pinned folder {} isn't there anymore", p.display()), true),
            PinTarget::Device(names) => {
                if !self.ready() {
                    self.toast(format!("Connect the device to open {}", view.label), true);
                    return;
                }
                // Start from the deepest folder on screen that is on the way, then go by name.
                let mut shared = 0;
                while shared < names.len()
                    && shared < self.device.crumbs.len()
                    && self.device.crumbs[shared].name.eq_ignore_ascii_case(&names[shared])
                {
                    shared += 1;
                }
                let start = self.device.crumbs[..shared].to_vec();
                if shared == names.len() && start.len() == self.device.crumbs.len() {
                    return;
                }
                self.device_go(start, true);
                self.pending_path = names[shared..].iter().cloned().collect();
                self.pending_explicit = true;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Scripted runs for testing: DROIDHAUL_SCRIPT="local=C:\x;device=Internal shared storage/Download;
    // select=all@local;copy=local;wait=jobs;shot=out.png;exit"

    fn run_script(&mut self, ctx: &egui::Context) {
        if self.script.is_empty() {
            return;
        }
        if let Some(until) = self.script_wait {
            if Instant::now() < until {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            self.script_wait = None;
        }
        let busy = self.local.loading
            || self.device.loading
            || !self.pending_path.is_empty()
            || self.conn.as_ref().is_some_and(|c| c.state == ConnState::Connecting);
        let step = self.script.front().cloned().unwrap_or_default();
        let (cmd, arg) = step.split_once('=').unwrap_or((step.as_str(), ""));
        let needs_idle = !matches!(cmd, "sleep" | "exit");
        if busy && needs_idle {
            ctx.request_repaint_after(Duration::from_millis(100));
            return;
        }
        let side_of = |s: &str| if s.ends_with("device") { Side::Device } else { Side::Local };
        match cmd {
            "local" => self.typed_path(Side::Local, arg.to_string()),
            "device" => self.typed_path(Side::Device, arg.to_string()),
            "mode" => {
                if let Some(slot) = self.devices.first().cloned() {
                    let kind = if arg == "mtp" { Kind::Mtp } else { Kind::Adb };
                    self.chosen_mode = Some((slot.key.clone(), kind));
                    self.connect(slot, kind, ctx);
                }
            }
            "select" => {
                let (what, side) = arg.split_once('@').unwrap_or((arg, "local"));
                let pane = if side_of(side) == Side::Local { &mut self.local } else { &mut self.device };
                if what == "all" {
                    pane.selected = pane.rows().iter().filter(|r| pane.show_hidden || !r.hidden).map(|r| r.key.clone()).collect();
                } else {
                    let key = pane.rows().iter().find(|r| r.name == what).map(|r| r.key.clone());
                    if let Some(k) = key {
                        pane.selected.insert(k);
                    }
                }
            }
            "copy" => {
                let side = side_of(arg);
                let rows = if side == Side::Local { self.local.selected_rows() } else { self.device.selected_rows() };
                self.copy(side, rows, None, false);
            }
            "move" => {
                let side = side_of(arg);
                let rows = if side == Side::Local { self.local.selected_rows() } else { self.device.selected_rows() };
                self.copy(side, rows, None, true);
            }
            "delete" => {
                let rows = self.device.selected_rows();
                let targets: Vec<RemoteItem> = rows.iter().filter_map(|r| self.remote_item(r)).collect();
                self.start_job(Spec::Delete { targets }, self.options(), None, None);
            }
            "measure" | "clipcopy" | "clipcut" => {
                let side = side_of(arg);
                let rows = if side == Side::Local { self.local.selected_rows() } else { self.device.selected_rows() };
                match cmd {
                    "measure" => self.measure(side, rows),
                    "clipcopy" => self.clip_copy(side, rows, false),
                    _ => self.clip_copy(side, rows, true),
                }
            }
            // Paste the device files on the clipboard into a PC folder the way Explorer pastes
            // a cut: cutsim=<folder>
            "cutsim" => {
                if let Some(c) = &self.clip {
                    let _ = std::fs::create_dir_all(arg);
                    match dragout::simulate_cut_paste(&c.data, PathBuf::from(arg)) {
                        Ok(moved) => eprintln!("cutsim moved {} top-level items", moved.len()),
                        Err(e) => eprintln!("cutsim failed: {e:#}"),
                    }
                }
            }
            // Run the n-th transfer in the list next: runnow=<n>
            "runnow" => {
                let id = self.jobs.get(arg.parse::<usize>().unwrap_or(0)).map(|j| j.id);
                if let Some(id) = id {
                    self.run_now(id);
                }
            }
            "pauseall" => self.pause_all(),
            "pin" => self.pin_here(side_of(arg)),
            // openpin=<n>@device: entry n of the pin menu (pins first, then suggestions).
            "openpin" => {
                let (n, side) = arg.split_once('@').unwrap_or((arg, "device"));
                self.open_pin(side_of(side), n.parse().unwrap_or(0));
            }
            "pastelocal" => self.paste_local(None),
            "backupnew" => self.create_backup(),
            "backuprun" => self.run_backup(arg.parse().unwrap_or(0)),
            "backupremove" => {
                if let Some(b) = self.settings.backups.get_mut(arg.parse::<usize>().unwrap_or(0)) {
                    b.remove_after = true;
                }
            }
            // Grid of thumbnails on or off: grid=device:on
            "grid" => {
                let (side, on) = arg.split_once(':').unwrap_or((arg, "on"));
                self.pane_action(side_of(side), Action::SetGrid(on != "off"));
            }
            // Search the open folder and its subfolders: search=device:*.jpg
            "search" => {
                let (side, text) = arg.split_once(':').unwrap_or(("device", arg));
                let side = side_of(side);
                let pane = if side == Side::Local { &mut self.local } else { &mut self.device };
                pane.set_filter(text);
                if let Some((req, query)) = pane.begin_search() {
                    self.search(side, req, query);
                }
            }
            "mkdir" => self.make_folder(side_of(arg.split_once('@').map(|x| x.1).unwrap_or("device")), arg.split('@').next().unwrap_or("x").to_string()),
            "wait" if arg == "jobs" => {
                if self.active_jobs() > 0 {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    return;
                }
            }
            "sleep" => self.script_wait = Some(Instant::now() + Duration::from_secs_f32(arg.parse().unwrap_or(1.0))),
            "open" => self.strip_open = true,
            // As if Ctrl+V was pressed (the shortcut hook itself needs a real keystroke).
            "paste" => self.paste_key.store(true, Ordering::SeqCst),
            // Drop files as if dragged from Explorer: olesim=x,y,path|path...
            // Take the checked device items like an async Explorer drop would: dragsim=<folder>
            "dragsim" => {
                let rows = self.device.selected_rows();
                if let Some((files, snap, temp, job)) = self.stage_drag(rows) {
                    let dest = PathBuf::from(arg);
                    let _ = std::fs::create_dir_all(&dest);
                    match dragout::simulate_target(files, snap, dest) {
                        Ok(copied) => eprintln!("dragsim copied {} top-level items", copied.len()),
                        Err(e) => eprintln!("dragsim failed: {e:#}"),
                    }
                    let state = dragout::OutState::default();
                    self.drag_outs.push((Arc::new(state), temp, job));
                }
            }
            "olesim" => {
                let mut parts = arg.splitn(3, ',');
                let (x, y) = (parts.next().and_then(|v| v.parse::<f32>().ok()), parts.next().and_then(|v| v.parse::<f32>().ok()));
                let paths: Vec<PathBuf> = parts.next().unwrap_or("").split('|').map(PathBuf::from).collect();
                if let (Some((hwnd, target)), Some(x), Some(y)) = (&self.drop_target, x, y) {
                    let ppp = ctx.pixels_per_point();
                    if let Err(e) = dnd::simulate_drop(target, *hwnd, &paths, ((x * ppp) as i32, (y * ppp) as i32)) {
                        eprintln!("olesim failed: {e:#}");
                    }
                }
            }
            // Mouse input in points: click=x,y  dclick=x,y  rclick=x,y  drag=x1,y1,x2,y2
            "click" | "dclick" | "rclick" | "drag" => {
                let n: Vec<f32> = arg.split(',').filter_map(|v| v.trim().parse().ok()).collect();
                let p = |i: usize| egui::pos2(n[i], n[i + 1]);
                let button = |pos, pressed, b| egui::Event::PointerButton { pos, button: b, pressed, modifiers: egui::Modifiers::NONE };
                let mv = |pos| egui::Event::PointerMoved(pos);
                let b = if cmd == "rclick" { egui::PointerButton::Secondary } else { egui::PointerButton::Primary };
                let none = egui::Modifiers::NONE;
                if cmd == "drag" && n.len() == 4 {
                    self.inject.push_back((vec![mv(p(0))], none));
                    self.inject.push_back((vec![button(p(0), true, b)], none));
                    for k in 1..=12 {
                        let t = k as f32 / 12.0;
                        self.inject.push_back((vec![mv(p(0) + (p(2) - p(0)) * t)], none));
                    }
                    self.inject.push_back((vec![mv(p(2))], none));
                    self.inject.push_back((vec![button(p(2), false, b)], none));
                } else if n.len() == 2 {
                    let times = if cmd == "dclick" { 2 } else { 1 };
                    self.inject.push_back((vec![mv(p(0))], none));
                    for _ in 0..times {
                        self.inject.push_back((vec![button(p(0), true, b)], none));
                        self.inject.push_back((vec![button(p(0), false, b)], none));
                    }
                }
                self.script_wait = Some(Instant::now() + Duration::from_millis(400));
            }
            // A drag in steps, to look at it half-way: down=x,y  moveto=x,y  up=x,y
            // The mouse's side buttons: xback=x,y  xforward=x,y
            "down" | "moveto" | "up" | "xback" | "xforward" => {
                let n: Vec<f32> = arg.split(',').filter_map(|v| v.trim().parse().ok()).collect();
                if n.len() == 2 {
                    let pos = egui::pos2(n[0], n[1]);
                    let none = egui::Modifiers::NONE;
                    let button = |pressed, button| egui::Event::PointerButton { pos, button, pressed, modifiers: none };
                    match cmd {
                        "down" => self.inject.push_back((vec![button(true, egui::PointerButton::Primary)], none)),
                        "up" => self.inject.push_back((vec![button(false, egui::PointerButton::Primary)], none)),
                        "moveto" => {
                            // Glide there over a few frames, as a hand would.
                            let from = ctx.input(|i| i.pointer.latest_pos()).unwrap_or(pos);
                            for k in 1..=6 {
                                self.inject.push_back((vec![egui::Event::PointerMoved(from + (pos - from) * (k as f32 / 6.0))], none));
                            }
                        }
                        _ => {
                            let b = if cmd == "xback" { egui::PointerButton::Extra1 } else { egui::PointerButton::Extra2 };
                            self.inject.push_back((vec![egui::Event::PointerMoved(pos)], none));
                            self.inject.push_back((vec![button(true, b)], none));
                            self.inject.push_back((vec![button(false, b)], none));
                        }
                    }
                }
                self.script_wait = Some(Instant::now() + Duration::from_millis(300));
            }
            // key=ctrl+a, key=delete, key=enter ...
            "key" => {
                let mut modifiers = egui::Modifiers::NONE;
                let mut name = arg;
                for part in arg.split('+') {
                    match part.to_lowercase().as_str() {
                        "ctrl" => modifiers |= egui::Modifiers::COMMAND,
                        "shift" => modifiers |= egui::Modifiers::SHIFT,
                        "alt" => modifiers |= egui::Modifiers::ALT,
                        _ => name = part,
                    }
                }
                if let Some(key) = egui::Key::from_name(name).or_else(|| egui::Key::from_name(&name.to_uppercase())) {
                    let ev = |pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers };
                    self.inject.push_back((vec![ev(true)], modifiers));
                    self.inject.push_back((vec![ev(false)], modifiers));
                }
                self.script_wait = Some(Instant::now() + Duration::from_millis(300));
            }
            "shot" => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(PathBuf::from(arg))));
                // The image arrives a few frames later.
                self.script_wait = Some(Instant::now() + Duration::from_millis(600));
            }
            "exit" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            _ => {}
        }
        self.script.pop_front();
        ctx.request_repaint_after(Duration::from_millis(50));
    }

    fn handle_screenshots(&mut self, ctx: &egui::Context) {
        let shots: Vec<(Arc<egui::ColorImage>, PathBuf)> = ctx.input(|i| {
            i.raw
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Screenshot { image, user_data, .. } => {
                        let path = user_data.data.as_ref()?.downcast_ref::<PathBuf>()?.clone();
                        Some((image.clone(), path))
                    }
                    _ => None,
                })
                .collect()
        });
        for (image, path) in shots {
            if let Err(e) = shot::save_png(&image, &path) {
                eprintln!("screenshot failed: {e}");
            }
        }
    }

    fn make_folder(&mut self, side: Side, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        match side {
            Side::Local => {
                let Some(dir) = self.local_dest(None) else { return };
                match std::fs::create_dir(dir.join(&name)) {
                    Ok(()) => self.reload(Side::Local),
                    Err(e) => self.toast(format!("Couldn't create the folder: {e}"), true),
                }
            }
            Side::Device => {
                let (Some(conn), Some(parent)) = (&self.conn, self.device.crumbs.last()) else { return };
                let _ = conn.session.browse.send(Cmd::Mkdir { parent_id: parent.key.clone(), name });
            }
        }
    }
}

/// Same device folder: names compared the way the device does, ignoring case.
fn same_names(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Same PC folder, ignoring case and a trailing backslash.
fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| p.display().to_string().trim_end_matches('\\').to_lowercase();
    norm(a) == norm(b)
}

/// Delete clipboard staging folders left behind by an earlier run that didn't close cleanly.
fn sweep_old_clip_folders() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir().join("droidhaul-clip")) else { return };
    for e in entries.flatten() {
        let old = e.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|age| age > Duration::from_secs(24 * 3600)));
        if old {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Crumbs for a local folder: `C:\Users\Me` -> `C:`, `Users`, `Me`.
fn local_crumbs(path: &Path) -> Vec<Crumb> {
    use std::path::Component;
    let mut out = Vec::new();
    let mut acc = PathBuf::new();
    let mut prefix = String::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => {
                acc.push(p.as_os_str());
                prefix = p.as_os_str().to_string_lossy().into_owned();
            }
            Component::RootDir => {
                acc.push("\\");
                out.push(Crumb { key: acc.display().to_string(), name: prefix.clone() });
            }
            Component::Normal(n) => {
                acc.push(n);
                out.push(Crumb { key: acc.display().to_string(), name: n.to_string_lossy().into_owned() });
            }
            _ => {}
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Drawing

impl eframe::App for App {
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some((events, modifiers)) = self.inject.pop_front() {
            raw.events.extend(events);
            raw.modifiers = modifiers;
            ctx.request_repaint();
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.pump(ctx);
        self.take_external_drops();
        self.handle_screenshots(ctx);
        self.run_script(ctx);
        let pal = Pal::of(ctx);

        egui::TopBottomPanel::top("top")
            .frame(egui::Frame::new().fill(pal.window).inner_margin(egui::Margin { left: 14, right: 14, top: 10, bottom: 6 }))
            .show(ctx, |ui| self.top_bar(ui));
        egui::TopBottomPanel::bottom("transfers")
            .frame(egui::Frame::new().fill(pal.window).inner_margin(egui::Margin { left: 14, right: 14, top: 4, bottom: 12 }))
            .show(ctx, |ui| self.transfer_strip(ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(pal.window).inner_margin(egui::Margin { left: 14, right: 14, top: 4, bottom: 6 }))
            .show(ctx, |ui| self.panes(ui));

        self.dialogs(ctx);
        self.toasts_ui(ctx);
        self.publish_zones(ctx);
        self.drag_out_of_window(ctx);
        self.tidy_drag_outs();
        self.global_keys(ctx);
        self.paste_shortcut(ctx);
        self.watch_clip();
        if self.clip.is_some() {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        self.refresh_destinations();
        // Switching to "File transfer" resets the device's MTP session; asking again notices
        // that and reconnects.
        if self.no_storages() {
            if self.empty_recheck.elapsed() >= Duration::from_secs(2) {
                self.empty_recheck = Instant::now();
                self.reload(Side::Device);
            }
            ctx.request_repaint_after(Duration::from_secs(2));
        }
        if self.active_jobs() > 0 || !self.toasts.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    fn on_exit(&mut self) {
        // Pasting needs this process, so take the device files off the clipboard.
        if let Some(c) = self.clip.take() {
            dragout::take_off_clipboard(&c.data);
            if let Some(j) = self.jobs.iter().find(|j| j.id == c.job) {
                j.control.cancel();
            }
            let _ = std::fs::remove_dir_all(&c.temp);
        }
        self.settings.show_hidden = self.local.show_hidden;
        self.settings.save();
        self.updater.apply_on_exit();
    }
}

impl App {
    fn top_bar(&mut self, ui: &mut Ui) {
        let pal = Pal::of(ui.ctx());
        ui.horizontal(|ui| {
            ui.set_height(36.0);
            let name = self.conn.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "No device".into());
            let glyph = if name.to_lowercase().contains("tab") { icon::DEVICE_TABLET } else { icon::DEVICE_MOBILE };
            ui.label(egui::RichText::new(glyph).size(20.0).color(pal.text2));

            // Device name; a menu when more than one device is connected.
            if self.devices.len() > 1 {
                let resp = ui.add(egui::Button::new(egui::RichText::new(format!("{name}  {}", icon::CARET_DOWN)).font(semibold(15.0))).frame(false));
                let mut pick = None;
                egui::Popup::menu(&resp).show(|ui| {
                    for d in &self.devices {
                        if ui.button(&d.name).clicked() {
                            pick = Some(d.clone());
                        }
                    }
                });
                if let Some(slot) = pick {
                    if self.active_jobs() > 0 {
                        self.toast("Wait for the transfers to finish before switching devices", true);
                    } else {
                        let kind = self.preferred_kind(&slot);
                        self.connect(slot, kind, ui.ctx());
                    }
                }
            } else {
                ui.label(egui::RichText::new(&name).font(semibold(15.0)).color(if self.conn.is_some() { pal.text } else { pal.muted }));
            }
            ui.add_space(6.0);

            // Connection mode switch.
            let slot = self.conn.as_ref().and_then(|c| self.devices.iter().find(|d| d.key == c.slot)).cloned();
            if let (Some(conn_kind), Some(slot)) = (self.conn.as_ref().map(|c| c.kind), slot) {
                let busy = self.active_jobs() > 0;
                let mut switch = None;
                for (kind, label, available, why) in [
                    (Kind::Adb, format!("{} ADB", icon::LIGHTNING), slot.adb_ready(), adb_hint(&slot, self.adb_available)),
                    (Kind::Mtp, "MTP".to_string(), slot.mtp.is_some(), "This device isn't in File transfer mode".to_string()),
                ] {
                    let on = conn_kind == kind;
                    let (fill, color) = if on { (pal.accent_bg, pal.accent_text) } else { (pal.chip, if available { pal.text2 } else { pal.muted }) };
                    let resp = theme::chip(ui, &label, fill, color);
                    let tip = match kind {
                        Kind::Adb if available => "Fast mode over USB debugging. Best for many small files.".to_string(),
                        Kind::Mtp if available => "Standard File transfer mode. Works on every device; fast with big files.".to_string(),
                        _ => why,
                    };
                    let resp = resp.on_hover_text(tip);
                    if resp.clicked() && !on && available {
                        if busy {
                            self.toast("Wait for the transfers to finish before switching modes", true);
                        } else {
                            switch = Some(kind);
                        }
                    }
                }
                if let Some(kind) = switch {
                    self.chosen_mode = Some((slot.key.clone(), kind));
                    self.settings.prefer_adb = kind == Kind::Adb;
                    self.connect(slot, kind, ui.ctx());
                }
            }

            // USB link speed, so slow copies have an explanation.
            if let Some(link) = self.current_link() {
                let slower = link.held_back() || (link.speed < droidhaul::usb::Speed::Super && link.device_usb3);
                let (fill, color, text) = if slower {
                    (pal.chip, pal.warning, format!("{}  {}", icon::WARNING, link.summary()))
                } else {
                    (pal.chip, pal.text2, format!("{}  {}", icon::USB, link.summary()))
                };
                theme::chip(ui, &text, fill, color).on_hover_text(link.explanation());
            }

            let status = match self.conn.as_ref().map(|c| &c.state) {
                None if self.devices.is_empty() => (String::new(), pal.muted),
                None => ("Not connected".into(), pal.muted),
                Some(ConnState::Connecting) => ("Connecting…".into(), pal.muted),
                Some(ConnState::Ready) => (String::new(), pal.muted),
                Some(ConnState::Lost) => (format!("{}  Disconnected, waiting for the device", icon::PLUGS), pal.warning),
                Some(ConnState::Failed(_)) => (format!("{}  Couldn't connect", icon::WARNING), pal.danger),
            };
            if !status.0.is_empty() {
                ui.label(egui::RichText::new(status.0).size(SMALL).color(status.1));
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let gear = icon_button(ui, icon::GEAR, "Settings", true);
                egui::Popup::from_toggle_button_response(&gear)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| self.settings_ui(ui));
                let backups = icon_button(ui, icon::ARCHIVE, "Backups", true);
                egui::Popup::from_toggle_button_response(&backups)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| self.backups_ui(ui));
                if let Some(version) = self.updater.ready_version() {
                    ui.add_space(4.0);
                    let label = format!("{}  Update to {version}", icon::ARROW_UP);
                    let resp = theme::chip(ui, &label, pal.accent_bg, pal.accent_text)
                        .on_hover_text("Restart DroidHaul to install the new version. It also installs by itself when you close DroidHaul.");
                    if resp.clicked() {
                        if self.active_jobs() > 0 {
                            self.toast("Wait for the transfers to finish before restarting", true);
                        } else {
                            self.settings.show_hidden = self.local.show_hidden;
                            self.settings.save();
                            self.updater.restart_now();
                        }
                    }
                }
                if let Some((total, free)) = self.space {
                    ui.add_space(8.0);
                    let used = 1.0 - free as f32 / total.max(1) as f32;
                    theme::progress_bar(ui, 80.0, used, if used > 0.9 { pal.danger } else { pal.accent });
                    ui.label(egui::RichText::new(format!("{} free of {}", droidhaul::human_size(free), droidhaul::human_size(total))).size(SMALL).color(pal.text2));
                }
            });
        });
    }

    fn settings_ui(&mut self, ui: &mut Ui) {
        let pal = Pal::of(ui.ctx());
        ui.set_width(300.0);
        ui.add_space(4.0);
        ui.label(egui::RichText::new("When a file already exists").font(semibold(BODY)));
        for c in Conflict::ALL {
            if ui.radio(self.settings.conflict == c, c.label()).clicked() {
                self.settings.conflict = c;
                self.settings.save();
            }
        }
        ui.add_space(8.0);
        if ui.checkbox(&mut self.settings.verify, "Verify each copy by reading it back").changed() {
            self.settings.save();
        }
        ui.label(egui::RichText::new("Sizes are always checked. Reading back compares every byte but takes about twice as long.").size(SMALL).color(pal.muted));
        ui.add_space(6.0);
        let mut hidden = self.local.show_hidden;
        if ui.checkbox(&mut hidden, "Show hidden files").changed() {
            self.local.show_hidden = hidden;
            self.device.show_hidden = hidden;
            self.local.rebuild_view();
            self.device.rebuild_view();
            self.settings.show_hidden = hidden;
            self.settings.save();
        }
        if ui.checkbox(&mut self.settings.prefer_adb, "Use ADB when USB debugging is on").changed() {
            self.chosen_mode = None;
            self.settings.save();
        }
        let remember = ui
            .checkbox(&mut self.settings.remember_folders, "Open the last folders at startup")
            .on_hover_text("Untick to always start at This PC and the device root. The last folders are not saved.");
        if remember.changed() {
            self.settings.save();
        }
        if ui.checkbox(&mut self.settings.check_updates, "Check for updates at startup").changed() {
            self.settings.save();
        }
        ui.add_space(8.0);
        ui.separator();
        ui.label(egui::RichText::new("Shortcuts").font(semibold(SMALL)).color(pal.text2));
        for (k, what) in [
            ("Ctrl+Enter", "Copy selection to the other side"),
            ("Ctrl+X · Ctrl+C · Ctrl+V", "Cut · Copy · Paste"),
            ("Shift+drag", "Move instead of copy"),
            ("Space / Ctrl+A", "Check one / all"),
            ("Tab", "Switch pane"),
            ("Del · F2 · F5", "Delete · Rename · Refresh"),
            ("Ctrl+F · Ctrl+L", "Filter · Type a path"),
            ("Enter in the filter", "Search subfolders too"),
        ] {
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(k).size(SMALL).color(pal.text));
                ui.label(egui::RichText::new(what).size(SMALL).color(pal.muted));
            });
        }
        ui.add_space(6.0);
        ui.label(egui::RichText::new(format!("DroidHaul {}", env!("CARGO_PKG_VERSION"))).size(SMALL).color(pal.muted));
    }

    fn panes(&mut self, ui: &mut Ui) {
        let pal = Pal::of(ui.ctx());
        let full = ui.available_rect_before_wrap();
        let mid_w = 56.0;
        let left_w = ((full.width() - mid_w) * self.settings.split).round();
        let left = Rect::from_min_size(full.min, vec2(left_w, full.height()));
        let mid = Rect::from_min_max(pos2(left.max.x, full.min.y), pos2(left.max.x + mid_w, full.max.y));
        let right = Rect::from_min_max(pos2(mid.max.x, full.min.y), full.max);

        let device_name = self.device_name();
        let short = if device_name.chars().count() <= 16 { device_name.clone() } else { "device".to_string() };
        let ready = self.ready();
        let ext = self.drops.lock().unwrap().hover.clone();
        let ext_for = |side: Side| ext.as_ref().filter(|(s, _)| *s == side).map(|(_, k)| k.clone());

        let device_placeholder = self.device_placeholder();
        let local_env = Env {
            title_icon: icon::DESKTOP,
            root_name: "This PC",
            copy_label: format!("Copy to {short}"),
            move_label: format!("Move to {short}"),
            copy_to_right: true,
            other_can_receive: ready && !self.device.crumbs.is_empty(),
            can_receive: !self.local.crumbs.is_empty(),
            can_modify: !self.local.crumbs.is_empty(),
            active: self.active == Side::Local,
            placeholder: None,
            external_hover: ext_for(Side::Local),
            empty_hint: "",
            paste: self.clip.is_some(),
            pins: self.pin_list(Side::Local).into_iter().map(|(v, _)| v).collect(),
            pinned_here: self.pinned_here(Side::Local),
            free: self.local_space.filter(|_| !self.local.crumbs.is_empty()),
        };
        let device_env = Env {
            title_icon: if device_name.to_lowercase().contains("tab") { icon::DEVICE_TABLET } else { icon::DEVICE_MOBILE },
            root_name: &device_name,
            copy_label: "Copy to PC".into(),
            move_label: "Move to PC".into(),
            copy_to_right: false,
            other_can_receive: !self.local.crumbs.is_empty(),
            can_receive: ready && !self.device.crumbs.is_empty(),
            can_modify: ready && !self.device.crumbs.is_empty(),
            active: self.active == Side::Device,
            placeholder: device_placeholder,
            external_hover: ext_for(Side::Device),
            empty_hint: "Drop or paste files here to copy them to the device",
            paste: true,
            pins: self.pin_list(Side::Device).into_iter().map(|(v, _)| v).collect(),
            pinned_here: self.pinned_here(Side::Device),
            free: None,
        };

        // Distinct ids, or the two panes' widgets share interaction state.
        let mut local_ui = ui.new_child(egui::UiBuilder::new().max_rect(left).id_salt("local-pane"));
        let local_actions = self.local.ui(&mut local_ui, &local_env);
        let mut device_ui = ui.new_child(egui::UiBuilder::new().max_rect(right).id_salt("device-pane"));
        let device_actions = self.device.ui(&mut device_ui, &device_env);

        // Middle column: the two copy arrows; dragging it resizes the panes.
        let drag = ui.interact(mid, ui.id().with("splitter"), Sense::drag());
        if drag.dragged()
            && let Some(p) = drag.interact_pointer_pos() {
                self.settings.split = ((p.x - full.min.x - mid_w / 2.0) / (full.width() - mid_w)).clamp(0.25, 0.75);
            }
        if drag.hovered() || drag.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
        let to_device = !self.local.selected.is_empty() && local_env.other_can_receive;
        let to_pc = !self.device.selected.is_empty() && device_env.other_can_receive;
        let c = mid.center();
        if arrow_button(ui, pos2(c.x, c.y - 26.0), icon::ARROW_RIGHT, to_device, &format!("Copy checked items to {short}")).clicked() {
            let rows = self.local.selected_rows();
            self.copy(Side::Local, rows, None, false);
        }
        if arrow_button(ui, pos2(c.x, c.y + 26.0), icon::ARROW_LEFT, to_pc, "Copy checked items to this PC").clicked() {
            let rows = self.device.selected_rows();
            self.copy(Side::Device, rows, None, false);
        }

        // A floating label while dragging rows.
        if let Some(payload) = egui::DragAndDrop::payload::<pane::DragRows>(ui.ctx())
            && let Some(p) = ui.ctx().pointer_hover_pos() {
                let n = payload.rows.len();
                let verb = if ui.input(|i| i.modifiers.shift) { "Move" } else { "Copy" };
                let text = if n == 1 { format!("{verb} '{}'", payload.rows[0].name) } else { format!("{verb} {n} items") };
                let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, egui::Id::new("drag-label")));
                let galley = painter.layout_no_wrap(text, font(SMALL), pal.on_accent);
                let r = Rect::from_min_size(p + vec2(14.0, 10.0), galley.size() + vec2(18.0, 10.0));
                painter.rect_filled(r, 12.0, pal.accent);
                painter.galley(r.min + vec2(9.0, 5.0), galley, pal.on_accent);
            }

        for a in local_actions {
            self.pane_action(Side::Local, a);
        }
        for a in device_actions {
            self.pane_action(Side::Device, a);
        }
    }

    fn device_placeholder(&self) -> Option<Placeholder> {
        let hints = vec![
            "Connect your phone or tablet with a USB cable and unlock it.".to_string(),
            "When it asks what the USB connection is for, choose File transfer.".to_string(),
            "For much faster copies of many small files, turn on USB debugging in Developer options.".to_string(),
        ];
        match self.conn.as_ref().map(|c| &c.state) {
            None if self.devices.is_empty() => Some(Placeholder { icon: icon::USB, title: "No device connected".into(), lines: hints, busy: false }),
            None => Some(Placeholder { icon: icon::USB, title: "Not connected".into(), lines: hints, busy: false }),
            Some(ConnState::Connecting) => Some(Placeholder { icon: icon::USB, title: "Connecting…".into(), lines: Vec::new(), busy: true }),
            Some(ConnState::Failed(e)) => Some(Placeholder {
                icon: icon::WARNING,
                title: "Couldn't connect to the device".into(),
                lines: vec![e.clone(), "Unlock the device and check that File transfer is selected. It retries on its own.".into()],
                busy: false,
            }),
            Some(ConnState::Ready) if self.no_storages() => Some(Placeholder {
                icon: icon::USB,
                title: "Choose File transfer on the device".into(),
                lines: vec![
                    "It's connected, but only for charging, so its files aren't available yet.".into(),
                    "Unlock it, then tap the USB notification (or Settings → Connected devices → USB) and choose File transfer.".into(),
                    "DroidHaul notices the change by itself.".into(),
                ],
                busy: true,
            }),
            Some(ConnState::Lost) if self.device.rows().is_empty() => Some(Placeholder {
                icon: icon::PLUGS,
                title: "The device disconnected".into(),
                lines: vec!["Plug it back in. Transfers pick up where they stopped.".into()],
                busy: true,
            }),
            _ => None,
        }
    }

    fn transfer_strip(&mut self, ui: &mut Ui) {
        let pal = Pal::of(ui.ctx());
        let width = ui.available_width();
        egui::Frame::new()
            .fill(pal.pane)
            .stroke(Stroke::new(1.0, pal.border))
            .corner_radius(10.0)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(width - 26.0);
                let running: Vec<u64> = self.jobs.iter().filter(|j| !j.done && !j.standby).map(|j| j.id).collect();
                let main = running.first().copied().or_else(|| self.jobs.iter().rev().find(|j| !j.standby).map(|j| j.id));
                match main {
                    None => {
                        ui.horizontal(|ui| {
                            ui.set_height(28.0);
                            ui.label(egui::RichText::new(icon::INFO).color(pal.muted));
                            ui.label(egui::RichText::new("Check files on either side, then press an arrow or drag them across. You can also drop or paste (Ctrl+V) files from Explorer into the device pane.").size(SMALL).color(pal.muted));
                        });
                    }
                    Some(id) => {
                        let queued = running.len().saturating_sub(1);
                        let finished = self.jobs.iter().filter(|j| j.done).count();
                        ui.horizontal(|ui| {
                            self.job_row(ui, id, true);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let caret = if self.strip_open { icon::CARET_DOWN } else { icon::CARET_UP };
                                if icon_button(ui, caret, if self.strip_open { "Hide transfers" } else { "Show all transfers" }, true).clicked() {
                                    self.strip_open = !self.strip_open;
                                }
                                if running.len() > 1 {
                                    if icon_button(ui, icon::STOP_CIRCLE, "Cancel all transfers", true).clicked() {
                                        self.cancel_all();
                                    }
                                    let all_paused = self.jobs.iter().filter(|j| !j.done && !j.standby).all(|j| j.control.paused());
                                    let (glyph, tip) = if all_paused { (icon::PLAY_CIRCLE, "Resume all") } else { (icon::PAUSE_CIRCLE, "Pause all") };
                                    if icon_button(ui, glyph, tip, true).clicked() {
                                        self.pause_all();
                                    }
                                }
                                if queued > 0 {
                                    theme::chip(ui, &format!("+{queued} queued"), pal.chip, pal.text2);
                                }
                                let _ = finished;
                            });
                        });
                        if self.strip_open {
                            ui.add_space(4.0);
                            ui.separator();
                            if self.jobs.iter().any(|j| j.done) {
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new("All transfers").font(semibold(SMALL)).color(pal.text2));
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.small_button("Clear finished").clicked() {
                                            self.jobs.retain(|j| !j.done);
                                        }
                                    });
                                });
                            }
                            egui::ScrollArea::vertical().max_height(260.0).auto_shrink([false, true]).show(ui, |ui| {
                                // The queue in the order it runs (the first one is shown above),
                                // then finished transfers, newest first.
                                let mut ids: Vec<u64> = self.jobs.iter().filter(|j| !j.done && !j.standby && j.id != id).map(|j| j.id).collect();
                                ids.extend(self.jobs.iter().rev().filter(|j| j.done && !j.standby && j.id != id).map(|j| j.id));
                                for id in ids {
                                    ui.horizontal(|ui| self.job_row(ui, id, false));
                                    self.job_details(ui, id);
                                    ui.add_space(2.0);
                                }
                            });
                        }
                    }
                }
            });
    }

    /// One transfer: direction icon, title, progress, numbers and controls.
    fn job_row(&mut self, ui: &mut Ui, id: u64, primary: bool) {
        let pal = Pal::of(ui.ctx());
        let running = self.running_job();
        let Some(j) = self.jobs.iter().find(|j| j.id == id) else { return };
        let s = j.snap.lock().unwrap().clone();
        let paused = j.control.paused();
        let (glyph, color) = match (&j.spec, s.phase) {
            (_, Phase::Done) if s.failed_files > 0 => (icon::WARNING, pal.warning),
            (_, Phase::Done) => (icon::CHECK_CIRCLE, pal.success),
            (_, Phase::Cancelled | Phase::Stopped) => (icon::X_CIRCLE, pal.muted),
            (Spec::Upload { .. }, _) => (icon::ARROW_RIGHT, pal.accent),
            (Spec::Download { .. }, _) => (icon::ARROW_LEFT, pal.accent),
            (Spec::Delete { .. }, _) => (icon::TRASH, pal.accent),
            (Spec::Within { .. }, _) => (icon::COPY, pal.accent),
        };
        ui.set_height(30.0);
        ui.label(egui::RichText::new(glyph).size(17.0).color(color));
        let title_w = if primary { 260.0 } else { 240.0 };
        let (r, _) = ui.allocate_exact_size(vec2(title_w, 20.0), Sense::hover());
        theme::clipped_text(ui, r, &j.title, semibold(BODY), pal.text, Align2::LEFT_CENTER);

        let finished = s.phase.finished();
        if finished {
            let text = if s.summary.is_empty() { "Done".to_string() } else { s.summary.clone() };
            let c = if s.failed_files > 0 { pal.warning } else { pal.text2 };
            ui.label(egui::RichText::new(text).size(SMALL).color(c));
        } else {
            let bar_w = (ui.available_width() - 330.0).clamp(80.0, 420.0);
            let bar_color = if paused || s.phase == Phase::WaitingForDevice { pal.muted } else { pal.accent };
            theme::progress_bar(ui, bar_w, s.fraction(), bar_color);
            // Another transfer was put ahead of this one: it waits between files.
            let overtaken = running.is_some_and(|r| r != id) && !paused && matches!(s.phase, Phase::Copying | Phase::Scanning);
            let detail = match s.phase {
                Phase::Queued => "Waiting for the transfer before it".to_string(),
                _ if overtaken => "Waiting while another transfer runs first".to_string(),
                Phase::Scanning => format!("Looking through folders… {} files found", s.total_files),
                Phase::WaitingForDevice => "Waiting for the device to come back".to_string(),
                Phase::Paused => "Paused".to_string(),
                _ => {
                    let done = s.copied_files + s.skipped_files + s.failed_files;
                    let mut t = format!("{done}/{} · {:.1} MB/s", s.total_files, s.rate / 1e6);
                    if let Some(link) = self.current_link() {
                        t += &format!(" over {}", link.speed.label());
                    }
                    if let Some(eta) = s.eta() {
                        t += &format!(" · {} left", droidhaul::human_duration(eta));
                    }
                    t
                }
            };
            ui.label(egui::RichText::new(detail).size(SMALL).color(pal.text2));
        }

        let pause_icon = if paused { icon::PLAY } else { icon::PAUSE };
        if !finished && !primary && running != Some(id) && icon_button(ui, icon::ARROW_LINE_UP, "Run now", true).clicked() {
            self.run_now(id);
            return;
        }
        if !finished {
            if icon_button(ui, pause_icon, if paused { "Resume" } else { "Pause after the current file" }, true).clicked() {
                if paused {
                    j.control.resume();
                } else {
                    j.control.pause();
                }
            }
            if icon_button(ui, icon::X, "Cancel", true).clicked() {
                j.control.cancel();
            }
        } else {
            let failed = s.failed_files > 0;
            let has_problems = !s.problems.is_empty();
            if failed && secondary_small(ui, "Retry failed") {
                self.retry(id);
                return;
            }
            if has_problems && primary && secondary_small(ui, "Details") {
                self.strip_open = true;
                if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                    j.show_details = true;
                }
            }
            if primary
                && icon_button(ui, icon::X, "Dismiss", true).clicked() {
                    self.jobs.retain(|j| j.id != id);
                }
        }
    }

    fn job_details(&mut self, ui: &mut Ui, id: u64) {
        let pal = Pal::of(ui.ctx());
        let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) else { return };
        let s = j.snap.lock().unwrap().clone();
        if s.problems.is_empty() {
            return;
        }
        let failed: Vec<_> = s.problems.iter().filter(|p| p.failed).collect();
        let skipped = s.problems.len() - failed.len();
        let label = match (failed.len(), skipped) {
            (0, n) => format!("{n} skipped"),
            (f, 0) => format!("{f} failed"),
            (f, n) => format!("{f} failed, {n} skipped"),
        };
        let caret = if j.show_details { icon::CARET_DOWN } else { icon::CARET_RIGHT };
        if ui.add(egui::Button::new(egui::RichText::new(format!("    {caret}  {label}")).size(SMALL).color(pal.text2)).frame(false)).clicked() {
            j.show_details = !j.show_details;
        }
        if j.show_details {
            for p in s.problems.iter().filter(|p| p.failed).chain(s.problems.iter().filter(|p| !p.failed)).take(300) {
                ui.horizontal(|ui| {
                    ui.add_space(30.0);
                    let c = if p.failed { pal.danger } else { pal.muted };
                    ui.label(egui::RichText::new(&p.path).size(SMALL).color(pal.text));
                    ui.label(egui::RichText::new(&p.message).size(SMALL).color(c));
                });
            }
        }
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        let pal = Pal::of(ctx);
        let Some(dialog) = &mut self.dialog else { return };
        let mut close = false;
        let mut confirm = false;
        let modal = egui::Modal::new(egui::Id::new("dialog")).frame(
            egui::Frame::new().fill(pal.pane).corner_radius(12.0).inner_margin(egui::Margin::same(20)).stroke(Stroke::new(1.0, pal.border)),
        );
        let resp = modal.show(ctx, |ui| {
            ui.set_width(380.0);
            let title = if matches!(dialog, Dialog::NewFolder { .. }) { "New folder" } else { "Rename" };
            match dialog {
                Dialog::NewFolder { name, .. } | Dialog::Rename { name, .. } => {
                    ui.label(egui::RichText::new(title).font(semibold(16.0)));
                    ui.add_space(8.0);
                    let edit = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY).margin(vec2(8.0, 6.0)));
                    if !edit.has_focus() && ui.memory(|m| m.focused().is_none()) {
                        edit.request_focus();
                    }
                    if ui.input(|i| i.key_pressed(Key::Enter)) {
                        confirm = true;
                    }
                }
                Dialog::Delete { side, rows } => {
                    let what = match rows.as_slice() {
                        [one] => format!("'{}'", one.name),
                        many => format!("{} items", many.len()),
                    };
                    let (title, body) = match side {
                        Side::Device => (format!("Delete {what} from the device?"), "This can't be undone. Folders are deleted with everything in them."),
                        Side::Local => (format!("Move {what} to the Recycle Bin?"), "You can restore them from the Recycle Bin."),
                    };
                    ui.label(egui::RichText::new(title).font(semibold(16.0)));
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(body).color(pal.text2));
                    for r in rows.iter().take(5) {
                        ui.label(egui::RichText::new(format!("{}  {}", r.icon, r.name)).size(SMALL).color(pal.text2));
                    }
                    if rows.len() > 5 {
                        ui.label(egui::RichText::new(format!("and {} more", rows.len() - 5)).size(SMALL).color(pal.muted));
                    }
                }
            }
            ui.add_space(14.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = match dialog {
                    Dialog::NewFolder { .. } => "Create",
                    Dialog::Rename { .. } => "Rename",
                    Dialog::Delete { side: Side::Device, .. } => "Delete",
                    Dialog::Delete { .. } => "Move to Recycle Bin",
                };
                if theme::primary_button(ui, label, true).clicked() {
                    confirm = true;
                }
                if theme::secondary_button(ui, "Cancel", true).clicked() {
                    close = true;
                }
            });
        });
        if resp.should_close() {
            close = true;
        }
        if confirm {
            let dialog = self.dialog.take().unwrap();
            self.apply_dialog(dialog);
        } else if close {
            self.dialog = None;
        }
    }

    fn apply_dialog(&mut self, dialog: Dialog) {
        match dialog {
            Dialog::NewFolder { side, name } => self.make_folder(side, name),
            Dialog::Rename { side, row, name } => {
                let name = name.trim().to_string();
                if name.is_empty() || name == row.name {
                    return;
                }
                if name.contains(['/', '\\']) || (side == Side::Local && name.contains(['<', '>', ':', '"', '|', '?', '*'])) {
                    self.toast("That name has characters that aren't allowed", true);
                    return;
                }
                match side {
                    Side::Local => {
                        let Some(old) = row.path.clone() else { return };
                        let new = old.with_file_name(&name);
                        match std::fs::rename(&old, &new) {
                            Ok(()) => self.reload(Side::Local),
                            Err(e) => self.toast(format!("Couldn't rename: {e}"), true),
                        }
                    }
                    Side::Device => {
                        let (Some(conn), Some(entry)) = (&self.conn, row.entry.clone()) else { return };
                        let _ = conn.session.browse.send(Cmd::Rename { entry, name });
                    }
                }
            }
            Dialog::Delete { side, rows } => match side {
                Side::Device => {
                    let targets: Vec<RemoteItem> = rows.iter().filter_map(|r| self.remote_item(r)).collect();
                    self.start_job(Spec::Delete { targets }, self.options(), None, None);
                }
                Side::Local => {
                    let paths: Vec<PathBuf> = rows.iter().filter_map(|r| r.path.clone()).collect();
                    match local::recycle(&paths) {
                        Ok(()) => self.toast(format!("Moved {} to the Recycle Bin", if paths.len() == 1 { "1 item".into() } else { format!("{} items", paths.len()) }), false),
                        Err(e) => self.toast(e, true),
                    }
                    self.reload(Side::Local);
                }
            },
        }
    }

    fn toasts_ui(&mut self, ctx: &egui::Context) {
        self.toasts.retain(|t| t.at.elapsed() < Duration::from_secs(if t.error { 7 } else { 4 }));
        if self.toasts.is_empty() {
            return;
        }
        let pal = Pal::of(ctx);
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(Align2::RIGHT_BOTTOM, vec2(-22.0, -86.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                for t in &self.toasts {
                    egui::Frame::new()
                        .fill(pal.pane)
                        .stroke(Stroke::new(1.0, if t.error { pal.danger } else { pal.border }))
                        .corner_radius(8.0)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_max_width(380.0);
                            ui.horizontal(|ui| {
                                let (g, c) = if t.error { (icon::WARNING, pal.danger) } else { (icon::CHECK_CIRCLE, pal.success) };
                                ui.label(egui::RichText::new(g).color(c));
                                ui.add(egui::Label::new(egui::RichText::new(&t.text).color(pal.text)).wrap());
                            });
                        });
                    ui.add_space(6.0);
                }
            });
    }

    /// Tell the OLE drop target where drops can land.
    fn publish_zones(&mut self, ctx: &egui::Context) {
        let can_receive = self.ready() && !self.device.crumbs.is_empty();
        let ready = self.ready();
        let mut zones: Vec<dnd::Zone> = Vec::new();
        for (rect, key) in &self.device.zones {
            let accepts = if key.is_some() { ready } else { can_receive };
            zones.push(dnd::Zone { rect: *rect, side: Side::Device, key: key.clone(), accepts });
        }
        // Dropping onto the device pane's header or footer means "the open folder".
        zones.push(dnd::Zone { rect: self.device.rect, side: Side::Device, key: None, accepts: can_receive });
        let mut s = self.drops.lock().unwrap();
        s.zones = zones;
        s.pixels_per_point = ctx.pixels_per_point();
    }

    fn global_keys(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || ctx.wants_keyboard_input() {
            return;
        }
        if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Tab)) {
            self.active = if self.active == Side::Local { Side::Device } else { Side::Local };
        }
        let mut actions = Vec::new();
        let device_name = self.device_name();
        let ready = self.ready();
        let env = match self.active {
            Side::Local => Env {
                title_icon: icon::DESKTOP,
                root_name: "This PC",
                copy_label: String::new(),
                move_label: String::new(),
                copy_to_right: true,
                other_can_receive: ready && !self.device.crumbs.is_empty(),
                can_receive: !self.local.crumbs.is_empty(),
                can_modify: !self.local.crumbs.is_empty(),
                active: true,
                placeholder: None,
                external_hover: None,
                empty_hint: "",
                paste: self.active == Side::Device,
                pins: Vec::new(),
                pinned_here: false,
                free: None,
            },
            Side::Device => Env {
                title_icon: icon::DEVICE_TABLET,
                root_name: &device_name,
                copy_label: String::new(),
                move_label: String::new(),
                copy_to_right: false,
                other_can_receive: !self.local.crumbs.is_empty(),
                can_receive: ready && !self.device.crumbs.is_empty(),
                can_modify: ready && !self.device.crumbs.is_empty(),
                active: true,
                placeholder: self.device_placeholder(),
                external_hover: None,
                empty_hint: "",
                paste: self.active == Side::Device,
                pins: Vec::new(),
                pinned_here: false,
                free: None,
            },
        };
        match self.active {
            Side::Local => self.local.keyboard(ctx, &env, &mut actions),
            Side::Device => self.device.keyboard(ctx, &env, &mut actions),
        }
        let side = self.active;
        for a in actions {
            self.pane_action(side, a);
        }
    }
}

impl App {
    /// A row drag that leaves the window becomes a Windows drag, so files can be dropped
    /// on the desktop, in Explorer or in other apps.
    fn drag_out_of_window(&mut self, ctx: &egui::Context) {
        let Some(payload) = egui::DragAndDrop::payload::<pane::DragRows>(ctx) else { return };
        let outside = ctx.input(|i| {
            let rect = i.screen_rect().shrink(2.0);
            i.pointer.primary_down() && i.pointer.latest_pos().is_none_or(|p| !rect.contains(p))
        });
        if !outside {
            return;
        }
        egui::DragAndDrop::clear_payload(ctx);
        let rows = payload.rows.clone();
        let result = match payload.from {
            // PC files already exist: hand over their paths as they are.
            Side::Local => {
                let files: Vec<PathBuf> = rows.iter().filter_map(|r| r.path.clone()).collect();
                let done = Arc::new(Mutex::new(Snapshot { phase: Phase::Done, ..Default::default() }));
                dragout::run(files, done).map(|_| ())
            }
            Side::Device => match self.stage_drag(rows) {
                Some((files, snap, temp, job)) => dragout::run(files, snap).map(|(effect, state)| {
                    let dropped = effect.0 != 0 && state.dropping.load(std::sync::atomic::Ordering::SeqCst);
                    if !dropped {
                        // Cancelled: stop copying.
                        if let Some(j) = self.jobs.iter().find(|j| j.id == job) {
                            j.control.cancel();
                        }
                    }
                    self.drag_outs.push((state, temp, job));
                }),
                None => Ok(()),
            },
        };
        if let Err(e) = result {
            self.toast(format!("Couldn't start dragging: {e:#}"), true);
        }
        // Windows kept the button-up for itself; tell egui the drag is over.
        let pos = ctx.input(|i| i.pointer.latest_pos()).unwrap_or_default();
        let release = egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        };
        self.inject.push_back((vec![release, egui::Event::PointerGone], egui::Modifiers::NONE));
        ctx.request_repaint();
    }

    /// Start copying device rows into a fresh staging folder for a drag out of the window.
    /// Returns the staged top-level paths, the copy's progress, the folder and the job ID.
    fn stage_drag(&mut self, rows: Vec<Row>) -> Option<StagedDrag> {
        let sources: Vec<RemoteItem> = rows.iter().filter_map(|r| self.remote_item(r)).collect();
        if sources.is_empty() {
            return None;
        }
        let temp = std::env::temp_dir().join("droidhaul-drag").join(format!("{}-{}", std::process::id(), self.next_job));
        if std::fs::create_dir_all(&temp).is_err() {
            return None;
        }
        // Placeholders so drop targets that look before the drop see real paths.
        let mut files = Vec::new();
        for s in &sources {
            let p = temp.join(droidhaul::transfer::local_name(&s.entry.name));
            let _ = if s.entry.is_dir { std::fs::create_dir_all(&p) } else { std::fs::File::create(&p).map(|_| ()) };
            files.push(p);
        }
        let opts = Options { conflict: Conflict::Replace, ..self.options() };
        self.next_urgent = true;
        let job = self.start_job(Spec::Download { sources, dest: temp.clone() }, opts, None, None)?;
        let view = self.jobs.iter_mut().find(|j| j.id == job)?;
        view.title = match rows.as_slice() {
            [one] => format!("Copy '{}' for drag and drop", one.name),
            many => format!("Copy {} items for drag and drop", many.len()),
        };
        view.staging = true;
        Some((files, view.snap.clone(), temp, job))
    }

    /// Delete staging folders once the copy is done and the drop target has taken the files.
    fn tidy_drag_outs(&mut self) {
        let jobs = &self.jobs;
        self.drag_outs.retain(|(state, temp, job)| {
            let copy_done = jobs.iter().find(|j| j.id == *job).is_none_or(|j| j.done);
            let started = state.async_started.load(std::sync::atomic::Ordering::SeqCst);
            let taken = !started || state.async_done.load(std::sync::atomic::Ordering::SeqCst);
            if copy_done && taken {
                let _ = std::fs::remove_dir_all(temp);
                false
            } else {
                true
            }
        });
    }
}

impl App {
    /// While files are arriving in a folder that is on screen, show them as they land.
    fn refresh_destinations(&mut self) {
        if self.live_refresh.elapsed() < Duration::from_millis(2000) {
            return;
        }
        self.live_refresh = Instant::now();
        let local_here = self.local.crumbs.last().map(|c| PathBuf::from(&c.key));
        let device_here = self.device.crumbs.last().map(|c| c.key.clone());
        let (mut local, mut device) = (false, false);
        for j in self.jobs.iter().filter(|j| !j.done && !j.staging) {
            if j.snap.lock().unwrap().phase != Phase::Copying {
                continue;
            }
            match &j.spec {
                Spec::Download { dest, .. } => local |= local_here.as_ref() == Some(dest),
                Spec::Upload { dest, .. } | Spec::Within { dest, .. } => device |= device_here.as_ref() == Some(&dest.id),
                Spec::Delete { .. } => {}
            }
        }
        // A search on screen would start over each time.
        if local && !self.local.loading && self.local.search.is_none() {
            self.reload(Side::Local);
        }
        if device && !self.device.loading && self.device.search.is_none() {
            self.reload(Side::Device);
        }
    }
}

fn adb_hint(slot: &DeviceSlot, adb_available: bool) -> String {
    match &slot.adb {
        Some(a) if a.state == "unauthorized" => "Unlock the device and allow USB debugging for this computer".into(),
        Some(a) => format!("USB debugging is {} right now", a.state),
        None if !adb_available => "Fast mode needs Android platform-tools (adb) installed".into(),
        None => "Turn on USB debugging in Developer options for fast mode".into(),
    }
}

fn secondary_small(ui: &mut Ui, label: &str) -> bool {
    theme::secondary_button(ui, label, true).clicked()
}

/// Round arrow button in the middle column.
fn arrow_button(ui: &mut Ui, center: egui::Pos2, glyph: &str, enabled: bool, tip: &str) -> egui::Response {
    let pal = Pal::of(ui.ctx());
    let rect = Rect::from_center_size(center, vec2(40.0, 40.0));
    let resp = ui.interact(rect, ui.id().with(("arrow", glyph)), if enabled { Sense::click() } else { Sense::hover() });
    let (fill, color, stroke) = if enabled {
        let f = if resp.hovered() { pal.accent.gamma_multiply(0.9) } else { pal.accent };
        (f, pal.on_accent, Stroke::NONE)
    } else {
        (pal.pane, pal.border_strong, Stroke::new(1.0, pal.border))
    };
    ui.painter().circle(center, 19.0, fill, stroke);
    ui.painter().text(center, Align2::CENTER_CENTER, glyph, font(18.0), color);
    let _ = StrokeKind::Inside;
    let _ = Color32::TRANSPARENT;
    resp.on_hover_text(tip)
}
