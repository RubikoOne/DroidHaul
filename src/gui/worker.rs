//! Background threads: a watcher that notices devices coming and going, and one or two
//! threads per connection that do the device work.
//!
//! MTP allows one operation at a time, so an MTP connection has a single thread that runs
//! transfer jobs and answers folder listings between files. The adb server multiplexes, so
//! an ADB connection gets a second thread for browsing that never waits on a transfer.

use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui;
use droidhaul::adb::{self, AdbDevice, AdbInfo};
use droidhaul::backend::{Backend, Entry, Kind};
use droidhaul::mtp::{self, MtpDevice};
use droidhaul::transfer::{Job, Step};

use crate::pane::{Crumb, Row, SEARCH_MAX_HITS, matches_filter};

#[derive(Clone, Debug, PartialEq)]
pub struct MtpInfo {
    pub id: String,
    pub name: String,
    pub serial: Option<String>,
}

/// One physical device, reachable over MTP, ADB or both.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceSlot {
    pub key: String,
    pub name: String,
    pub mtp: Option<MtpInfo>,
    pub adb: Option<AdbInfo>,
    /// How it is attached over USB, when Windows can tell.
    pub link: Option<droidhaul::usb::Link>,
}

impl DeviceSlot {
    pub fn adb_ready(&self) -> bool {
        self.adb.as_ref().is_some_and(|a| a.state == "device")
    }
}

#[derive(Clone, Debug)]
pub enum Target {
    Mtp(MtpInfo),
    /// `fallback` is the same device over MTP, used if ADB stops responding mid-job.
    Adb { serial: String, fallback: Option<MtpInfo> },
}

impl Target {
    pub fn kind(&self) -> Kind {
        match self {
            Target::Mtp(_) => Kind::Mtp,
            Target::Adb { .. } => Kind::Adb,
        }
    }

    fn open(&self) -> Result<Box<dyn Backend>> {
        match self {
            Target::Adb { serial, .. } => {
                // The adb server may have been killed or crashed; bring it back.
                adb::ensure_server();
                Ok(Box::new(AdbDevice::open(serial)?))
            }
            Target::Mtp(info) if info.id == droidhaul::demo::DEMO_ID => Ok(Box::new(droidhaul::demo::DemoDevice)),
            Target::Mtp(info) => match MtpDevice::open(&info.id) {
                Ok(d) => Ok(Box::new(d)),
                Err(first) => {
                    // Plugged into another port: same device under a new interface path.
                    let again = mtp::list_devices()?.into_iter().find(|d| {
                        d.is_mtp && d.id != info.id && (info.serial.is_some() && d.serial == info.serial)
                    });
                    match again {
                        Some(d) => Ok(Box::new(MtpDevice::open(&d.id)?)),
                        None => Err(first),
                    }
                }
            },
        }
    }
}

pub enum Cmd {
    List { req: u64, id: String },
    Space { storage_id: String },
    Mkdir { parent_id: String, name: String },
    Rename { entry: Entry, name: String },
    /// Add up the size of a folder and everything in it; answered with `Msg::FolderSize`.
    Measure { key: String, id: String },
    /// Forget measurements still in progress (the folder on screen changed).
    CancelMeasures,
    /// Put this job at the head of the queue; it starts between the files of the running one.
    Prioritize(u64),
    /// Look for names matching `query` in folder `id` and everything below it, answered with
    /// `Msg::SearchHits`. `hidden`: also look inside folders whose names start with a dot.
    Search { req: u64, id: String, query: String, hidden: bool },
    CancelSearch,
    /// Make a thumbnail of a photo or video, answered with `Msg::Thumb`. These wait until
    /// nothing else is to be done.
    Thumb { key: String, entry: Entry },
    /// Drop the thumbnails still waiting (the folder on screen changed).
    CancelThumbs,
    /// A transfer job; `true` puts it ahead of the queue (it then runs between the
    /// files of whatever job was running).
    Job(Box<Job>, bool),
}

pub enum Msg {
    Devices { slots: Vec<DeviceSlot>, adb_available: bool },
    Connected { session: u64 },
    ConnectFailed { session: u64, error: String },
    Lost { session: u64 },
    Back { session: u64 },
    /// ADB stayed unreachable, so the connection continues over MTP.
    SwitchedToMtp { session: u64 },
    Listing { session: u64, req: u64, result: Result<Vec<Entry>, String> },
    Space { session: u64, storage_id: String, value: Option<(u64, u64)> },
    OpDone { session: u64, result: Result<String, String> },
    JobDone { job: u64 },
    /// Progress or result of adding up a folder (`session` 0 for a folder on this PC).
    FolderSize { session: u64, key: String, size: FolderSize },
    /// A thumbnail, or `None` when there is none (`session` 0 for a file on this PC).
    Thumb { session: u64, key: String, image: Option<droidhaul::thumbs::Image> },
    /// More matches for a search (`session` 0 for one on this PC).
    SearchHits { session: u64, req: u64, hits: Vec<Row>, folders: u64, done: bool },
    /// A PC folder's contents, and (total, free) bytes on its drive.
    LocalListing { req: u64, result: Result<Vec<Row>, String>, space: Option<(u64, u64)> },
}

/// What adding up a folder has found so far.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FolderSize {
    pub bytes: u64,
    pub files: u64,
    pub done: bool,
    /// Some folders inside could not be read, so the total is too low.
    pub partial: bool,
}

/// A folder being added up on a device thread, one listing per turn of its loop.
struct Measure {
    key: String,
    todo: Vec<String>,
    size: FolderSize,
    sent: Instant,
}

/// A device search, one folder listing per turn of the thread's loop.
struct DeviceSearch {
    req: u64,
    query: String,
    hidden: bool,
    /// Folders still to list, with the crumbs leading to them from the searched folder.
    todo: Vec<(Vec<Crumb>, String)>,
    hits: Vec<Row>,
    found: usize,
    folders: u64,
    sent: Instant,
}

/// Handles to the threads of one connection. Dropping it lets them finish and exit.
pub struct Session {
    pub id: u64,
    pub browse: Sender<Cmd>,
    pub jobs: Sender<Cmd>,
}

pub fn connect(id: u64, target: Target, tx: Sender<Msg>, ctx: egui::Context) -> Session {
    let (jobs, jobs_rx) = channel();
    {
        let (target, tx, ctx) = (target.clone(), tx.clone(), ctx.clone());
        std::thread::spawn(move || run(id, target, true, jobs_rx, tx, ctx));
    }
    let browse = match target.kind() {
        Kind::Mtp => jobs.clone(),
        Kind::Adb => {
            let (browse, browse_rx) = channel();
            let target = target.clone();
            std::thread::spawn(move || run(id, target, false, browse_rx, tx, ctx));
            browse
        }
    };
    Session { id, browse, jobs }
}

fn run(session: u64, target: Target, main: bool, rx: Receiver<Cmd>, tx: Sender<Msg>, ctx: egui::Context) {
    let send = |m: Msg| {
        let _ = tx.send(m);
        ctx.request_repaint();
    };
    let _ = mtp::init_com();
    let mut dev = match target.open() {
        Ok(d) => {
            if main {
                send(Msg::Connected { session });
            }
            Some(d)
        }
        Err(e) => {
            if main {
                send(Msg::ConnectFailed { session, error: format!("{e:#}") });
            }
            return;
        }
    };
    let mut jobs: VecDeque<Box<Job>> = VecDeque::new();
    let mut measures: VecDeque<Measure> = VecDeque::new();
    let mut search: Option<DeviceSearch> = None;
    let mut thumbs: VecDeque<(String, Entry)> = VecDeque::new();
    let mut target = target;
    let mut last_try = Instant::now();
    let mut lost_since: Option<Instant> = None;
    let mut nudged: Option<Instant> = None;
    // Testing aid: DROIDHAUL_TEST_ADB_DIE=<seconds> makes ADB "stop responding" after that long.
    let started = Instant::now();
    let die_after = std::env::var("DROIDHAUL_TEST_ADB_DIE").ok().and_then(|v| v.parse::<f32>().ok()).map(Duration::from_secs_f32);
    let adb_dead = |t: &Target| matches!(t, Target::Adb { .. }) && die_after.is_some_and(|d| started.elapsed() > d);

    loop {
        let runnable = dev.is_some() && (!measures.is_empty() || search.is_some() || !thumbs.is_empty() || jobs.iter().any(|j| !j.control.paused() || j.control.cancelled()));
        let cmd = if runnable {
            match rx.try_recv() {
                Ok(c) => Some(c),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) if jobs.is_empty() => return,
                Err(TryRecvError::Disconnected) => None,
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(300)) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) if jobs.is_empty() => return,
                Err(RecvTimeoutError::Disconnected) => {
                    std::thread::sleep(Duration::from_millis(300));
                    None
                }
            }
        };

        if let Some(cmd) = cmd {
            let cmd = match cmd {
                Cmd::Job(job, urgent) => {
                    if urgent {
                        jobs.push_front(job);
                    } else {
                        jobs.push_back(job);
                    }
                    continue;
                }
                Cmd::Measure { key, id } => {
                    measures.push_back(Measure { key, todo: vec![id], size: FolderSize::default(), sent: Instant::now() });
                    continue;
                }
                Cmd::CancelMeasures => {
                    measures.clear();
                    continue;
                }
                Cmd::Search { req, id, query, hidden } => {
                    search = Some(DeviceSearch {
                        req,
                        query,
                        hidden,
                        todo: vec![(Vec::new(), id)],
                        hits: Vec::new(),
                        found: 0,
                        folders: 0,
                        sent: Instant::now(),
                    });
                    continue;
                }
                Cmd::CancelSearch => {
                    search = None;
                    continue;
                }
                Cmd::Thumb { key, entry } => {
                    thumbs.push_back((key, entry));
                    continue;
                }
                Cmd::CancelThumbs => {
                    thumbs.clear();
                    continue;
                }
                Cmd::Prioritize(id) => {
                    if let Some(pos) = jobs.iter().position(|j| j.id == id)
                        && let Some(job) = jobs.remove(pos) {
                            jobs.push_front(job);
                        }
                    continue;
                }
                other => other,
            };
            if dev.is_none()
                && let Ok(d) = target.open() {
                    dev = Some(d);
                }
            let lost = match &dev {
                Some(d) => handle(&**d, cmd, session, &send),
                None => {
                    refuse(cmd, session, &send);
                    false
                }
            };
            if lost {
                dev = None;
                if main {
                    for j in &jobs {
                        j.set_waiting(true);
                    }
                    send(Msg::Lost { session });
                }
            }
            continue;
        }

        if dev.is_none() {
            // Jobs cancelled while the device is away end right here.
            let mut i = 0;
            while i < jobs.len() {
                if jobs[i].control.cancelled() {
                    let mut j = jobs.remove(i).unwrap();
                    j.cancel_now();
                    send(Msg::JobDone { job: j.id });
                } else {
                    i += 1;
                }
            }
            if main && last_try.elapsed() >= Duration::from_secs(1) {
                last_try = Instant::now();
                let since = *lost_since.get_or_insert_with(Instant::now);
                let reopened = if adb_dead(&target) { Err(anyhow::anyhow!("test: ADB is down")) } else { target.open() };
                if let Ok(d) = reopened {
                    dev = Some(d);
                    lost_since = None;
                    for j in jobs.iter_mut() {
                        j.reconnected();
                    }
                    send(Msg::Back { session });
                } else if let Target::Adb { serial, fallback } = &target {
                    // A device left "offline" by an adb server restart needs a fresh handshake.
                    let offline = adb::device_state(serial).is_none_or(|s| s == "offline");
                    if offline && since.elapsed() > Duration::from_secs(3) && nudged.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                        nudged = Some(Instant::now());
                        adb::reconnect_offline();
                    }
                    // Still nothing: carry on over MTP so the transfers finish.
                    if since.elapsed() > Duration::from_secs(12) && !jobs.is_empty()
                        && let Some(info) = fallback.clone() {
                            let mtp_target = Target::Mtp(info);
                            if let Ok(d) = mtp_target.open() {
                                target = mtp_target;
                                dev = Some(d);
                                lost_since = None;
                                for j in jobs.iter_mut() {
                                    j.reconnected();
                                }
                                send(Msg::SwitchedToMtp { session });
                            }
                        }
                }
            }
            continue;
        }

        if main && adb_dead(&target) && !jobs.is_empty() {
            dev = None;
            last_try = Instant::now();
            for j in &jobs {
                j.set_waiting(true);
            }
            send(Msg::Lost { session });
            continue;
        }
        // One folder of a search per turn, like measurements.
        if let Some(sr) = search.as_mut() {
            let d = dev.as_ref().unwrap();
            if let Some((rel, id)) = sr.todo.pop() {
                match d.list(&id) {
                    Ok(children) => {
                        sr.folders += 1;
                        for c in children {
                            if c.name.ends_with(droidhaul::transfer::PART_SUFFIX) {
                                continue;
                            }
                            let hidden = c.name.starts_with('.');
                            if c.is_dir && (sr.hidden || !hidden) {
                                let mut below = rel.clone();
                                below.push(Crumb { key: c.id.clone(), name: c.name.clone() });
                                sr.todo.push((below, c.id.clone()));
                            }
                            if (sr.hidden || !hidden) && matches_filter(&c.name.to_lowercase(), &sr.query) {
                                let mut row = Row::from_entry(c);
                                row.rel = rel.clone();
                                sr.hits.push(row);
                                sr.found += 1;
                            }
                        }
                    }
                    Err(e) if d.is_disconnect(&e) => {
                        sr.todo.push((rel, id));
                        dev = None;
                        last_try = Instant::now();
                        if main {
                            for j in &jobs {
                                j.set_waiting(true);
                            }
                            send(Msg::Lost { session });
                        }
                        continue;
                    }
                    // An unreadable folder is skipped.
                    Err(_) => {}
                }
            }
            let done = sr.todo.is_empty() || sr.found >= SEARCH_MAX_HITS;
            if done || sr.sent.elapsed() >= Duration::from_millis(250) {
                sr.sent = Instant::now();
                let hits = std::mem::take(&mut sr.hits);
                send(Msg::SearchHits { session, req: sr.req, hits, folders: sr.folders, done });
            }
            if done {
                search = None;
            }
        }

        // One thumbnail per turn, only when no search or measurement is under way.
        if search.is_none()
            && measures.is_empty()
            && let Some((key, entry)) = thumbs.pop_front()
        {
            let d = dev.as_ref().unwrap();
            match d.thumbnail(&entry) {
                Ok(found) => {
                    let image = found.and_then(|t| {
                        droidhaul::thumbs::decode(&t.bytes, droidhaul::thumbs::SIDE)
                            .ok()
                            .map(|img| droidhaul::thumbs::orient(img, t.orientation))
                    });
                    send(Msg::Thumb { session, key, image });
                }
                Err(e) if d.is_disconnect(&e) => {
                    thumbs.push_front((key, entry));
                    dev = None;
                    last_try = Instant::now();
                    if main {
                        for j in &jobs {
                            j.set_waiting(true);
                        }
                        send(Msg::Lost { session });
                    }
                    continue;
                }
                Err(_) => send(Msg::Thumb { session, key, image: None }),
            }
        }

        // One folder of a size measurement per turn, so listings and jobs keep moving.
        if let Some(m) = measures.front_mut() {
            let d = dev.as_ref().unwrap();
            if let Some(id) = m.todo.pop() {
                match d.list(&id) {
                    Ok(children) => {
                        for c in children {
                            if c.is_dir {
                                m.todo.push(c.id);
                            } else {
                                m.size.bytes += c.size;
                                m.size.files += 1;
                            }
                        }
                    }
                    Err(e) if d.is_disconnect(&e) => {
                        m.todo.push(id);
                        dev = None;
                        last_try = Instant::now();
                        if main {
                            for j in &jobs {
                                j.set_waiting(true);
                            }
                            send(Msg::Lost { session });
                        }
                        continue;
                    }
                    Err(_) => m.size.partial = true,
                }
            }
            m.size.done = m.todo.is_empty();
            if m.size.done || m.sent.elapsed() >= Duration::from_millis(300) {
                m.sent = Instant::now();
                send(Msg::FolderSize { session, key: m.key.clone(), size: m.size });
            }
            if m.size.done {
                measures.pop_front();
            }
        }

        for j in &jobs {
            j.set_paused(j.control.paused() && !j.control.cancelled());
        }
        let Some(pos) = jobs.iter().position(|j| !j.control.paused() || j.control.cancelled()) else { continue };
        match jobs[pos].step(&**dev.as_ref().unwrap()) {
            Step::Continue => {}
            Step::Finished => {
                let j = jobs.remove(pos).unwrap();
                send(Msg::JobDone { job: j.id });
            }
            Step::Disconnected => {
                dev = None;
                last_try = Instant::now();
                for j in &jobs {
                    j.set_waiting(true);
                }
                send(Msg::Lost { session });
            }
        }
    }
}

/// Answer one browsing command. Returns true when the device turned out to be gone.
fn handle(dev: &dyn Backend, cmd: Cmd, session: u64, send: &dyn Fn(Msg)) -> bool {
    let mut lost = false;
    let mut check = |e: &anyhow::Error| {
        lost |= dev.is_disconnect(e);
        friendly(e)
    };
    match cmd {
        Cmd::List { req, id } => {
            let result = dev.list(&id).map_err(|e| check(&e));
            send(Msg::Listing { session, req, result });
        }
        Cmd::Space { storage_id } => {
            send(Msg::Space { session, value: dev.space(&storage_id), storage_id });
        }
        Cmd::Mkdir { parent_id, name } => {
            let result = dev.mkdir(&parent_id, &name).map(|_| format!("Created folder {name}")).map_err(|e| check(&e));
            send(Msg::OpDone { session, result });
        }
        Cmd::Rename { entry, name } => {
            let result = dev.rename(&entry, &name).map(|_| format!("Renamed to {name}")).map_err(|e| check(&e));
            send(Msg::OpDone { session, result });
        }
        Cmd::Job(..) | Cmd::Measure { .. } | Cmd::CancelMeasures | Cmd::Prioritize(_) | Cmd::Search { .. } | Cmd::CancelSearch | Cmd::Thumb { .. } | Cmd::CancelThumbs => unreachable!(),
    }
    lost
}

fn refuse(cmd: Cmd, session: u64, send: &dyn Fn(Msg)) {
    let gone = "The device is disconnected. Waiting for it to come back.".to_string();
    match cmd {
        Cmd::List { req, .. } => send(Msg::Listing { session, req, result: Err(gone) }),
        Cmd::Space { storage_id } => send(Msg::Space { session, storage_id, value: None }),
        Cmd::Mkdir { .. } | Cmd::Rename { .. } => send(Msg::OpDone { session, result: Err(gone) }),
        Cmd::Job(..) | Cmd::Measure { .. } | Cmd::CancelMeasures | Cmd::Prioritize(_) | Cmd::Search { .. } | Cmd::CancelSearch | Cmd::Thumb { .. } | Cmd::CancelThumbs => unreachable!(),
    }
}

/// Error text for people: the outermost context plus the root cause, without HRESULT noise.
pub fn friendly(e: &anyhow::Error) -> String {
    let text = format!("{e:#}");
    text.replace(" (0x", " (code 0x")
}

// ---------------------------------------------------------------------------
// Device watcher

pub fn spawn_watcher(tx: Sender<Msg>, ctx: egui::Context) {
    std::thread::spawn(move || {
        let _ = mtp::init_com();
        let mut adb_available = adb::ensure_server();
        let mut last: Option<(Vec<DeviceSlot>, bool)> = None;
        let mut rounds = 0u32;
        loop {
            if !adb_available && rounds % 10 == 9 {
                adb_available = adb::ensure_server();
            }
            rounds += 1;
            let slots = scan(adb_available);
            if last.as_ref() != Some(&(slots.clone(), adb_available)) {
                last = Some((slots.clone(), adb_available));
                let _ = tx.send(Msg::Devices { slots, adb_available });
                ctx.request_repaint();
            }
            std::thread::sleep(Duration::from_millis(1500));
        }
    });
}

fn scan(adb_available: bool) -> Vec<DeviceSlot> {
    if droidhaul::demo::enabled() {
        let info = MtpInfo { id: droidhaul::demo::DEMO_ID.into(), name: droidhaul::demo::DEMO_NAME.into(), serial: None };
        let link = droidhaul::usb::Link { speed: droidhaul::usb::Speed::Super, device_usb3: true, port_usb3: true };
        return vec![DeviceSlot { key: "demo".into(), name: info.name.clone(), mtp: Some(info), adb: None, link: Some(link) }];
    }
    let mtps: Vec<MtpInfo> = mtp::list_devices()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| d.is_mtp)
        .map(|d| MtpInfo { id: d.id, name: d.name, serial: d.serial })
        .collect();
    let mut adbs: Vec<AdbInfo> = if adb_available { adb::list_devices().unwrap_or_default() } else { Vec::new() };
    // Wireless debugging and emulators are not USB devices this app handles.
    adbs.retain(|a| !a.serial.contains(':') && !a.serial.starts_with("emulator-"));

    let mut slots = Vec::new();
    for m in mtps {
        let paired = adbs
            .iter()
            .position(|a| m.serial.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&a.serial)))
            .map(|i| adbs.remove(i));
        slots.push(DeviceSlot { key: m.serial.clone().unwrap_or_else(|| m.id.clone()), name: m.name.clone(), mtp: Some(m), adb: paired, link: None });
    }
    // Pair by name when Windows did not tell us the serial.
    for a in std::mem::take(&mut adbs) {
        let norm = |s: &str| s.to_lowercase().replace([' ', '_'], "");
        if let Some(slot) = slots.iter_mut().find(|s| s.adb.is_none() && norm(&s.name) == norm(&a.model)) {
            slot.adb = Some(a);
        } else {
            slots.push(DeviceSlot { key: a.serial.clone(), name: a.model.clone(), mtp: None, adb: Some(a), link: None });
        }
    }
    for slot in &mut slots {
        slot.link = slot
            .mtp
            .as_ref()
            .and_then(|m| droidhaul::usb::for_interface(&m.id))
            .or_else(|| slot.adb.as_ref().and_then(|a| droidhaul::usb::for_serial(&a.serial)));
    }
    slots.sort_by(|a, b| a.name.cmp(&b.name).then(a.key.cmp(&b.key)));
    slots
}
