//! An in-memory device for exercising the transfer engine without a phone.
//!
//! It behaves like a strict MTP device: object IDs change across a reconnect, creating a
//! second object with an existing name is an error, and faults can be queued per upload or
//! download to imitate cables being pulled, short writes and corrupted copies.

#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::SystemTime;

use anyhow::{Result, anyhow, bail};
use droidhaul::backend::{Backend, Entry, Kind, Progress, SmallFile};
use droidhaul::mtp::Cancelled;
use droidhaul::transfer::{self, Job, RemoteDir, RemoteItem, Snapshot, Step};

pub const STORAGE: &str = "Internal shared storage";

/// What happens to the next upload or download.
#[derive(Clone, Debug)]
pub enum Fault {
    /// Works normally.
    None,
    /// Fails with this message; the device stays connected.
    Error(String),
    /// The cable comes out halfway: half the data lands, then everything fails until
    /// [`FakeDevice::reconnect`].
    Disconnect,
    /// Reports success but only half the bytes are stored.
    Truncate,
    /// Reports success but one byte is stored wrong.
    Corrupt,
}

#[derive(Debug)]
struct DisconnectedError;
impl std::fmt::Display for DisconnectedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("device disconnected")
    }
}
impl std::error::Error for DisconnectedError {}

struct Obj {
    name: String,
    parent: Option<u64>,
    is_dir: bool,
    data: Vec<u8>,
    modified: Option<SystemTime>,
}

struct State {
    objs: HashMap<u64, Obj>,
    next: u64,
    /// Bumped on reconnect so old IDs stop working, as with MTP.
    epoch: u32,
    connected: bool,
    upload_faults: VecDeque<Fault>,
    download_faults: VecDeque<Fault>,
    can_rename: bool,
    free: Option<u64>,
    batch: usize,
    batch_calls: u32,
    /// Copies and moves within the device without the data leaving it.
    native: bool,
    native_calls: u32,
}

pub struct FakeDevice {
    s: RefCell<State>,
}

impl FakeDevice {
    pub fn new() -> FakeDevice {
        let dev = FakeDevice {
            s: RefCell::new(State {
                objs: HashMap::new(),
                next: 1,
                epoch: 0,
                connected: true,
                upload_faults: VecDeque::new(),
                download_faults: VecDeque::new(),
                can_rename: true,
                free: None,
                batch: 1,
                batch_calls: 0,
                native: true,
                native_calls: 0,
            }),
        };
        dev.insert(None, STORAGE, true, Vec::new());
        dev
    }

    // --- Test setup and inspection -----------------------------------------

    pub fn queue_upload_faults(&self, faults: impl IntoIterator<Item = Fault>) {
        self.s.borrow_mut().upload_faults.extend(faults);
    }
    pub fn queue_download_faults(&self, faults: impl IntoIterator<Item = Fault>) {
        self.s.borrow_mut().download_faults.extend(faults);
    }
    pub fn set_can_rename(&self, yes: bool) {
        self.s.borrow_mut().can_rename = yes;
    }
    pub fn set_free(&self, bytes: u64) {
        self.s.borrow_mut().free = Some(bytes);
    }
    pub fn set_batch(&self, n: usize) {
        self.s.borrow_mut().batch = n;
    }
    pub fn batch_calls(&self) -> u32 {
        self.s.borrow().batch_calls
    }
    pub fn set_native(&self, yes: bool) {
        self.s.borrow_mut().native = yes;
    }
    pub fn native_calls(&self) -> u32 {
        self.s.borrow().native_calls
    }
    /// Whether anything is at `path`.
    pub fn exists(&self, path: &str) -> bool {
        self.lookup(path).is_some()
    }

    /// Plug back in. Every object gets a new ID.
    pub fn reconnect(&self) {
        let mut s = self.s.borrow_mut();
        s.connected = true;
        s.epoch += 1;
    }

    /// Create a file (and any folders leading to it), e.g. `"Internal shared storage/DCIM/a.jpg"`.
    pub fn put_file(&self, path: &str, data: &[u8]) {
        let (dir, name) = path.rsplit_once('/').unwrap();
        let parent = self.mkdirs(dir);
        self.insert(Some(parent), name, false, data.to_vec());
    }

    pub fn mkdirs(&self, path: &str) -> u64 {
        let mut current: Option<u64> = None;
        for name in path.split('/') {
            current = Some(match self.child(current, name) {
                Some(id) => id,
                None => self.insert(current, name, true, Vec::new()),
            });
        }
        current.unwrap()
    }

    /// Contents of a file, or `None` if there is no such file.
    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        let id = self.lookup(path)?;
        let s = self.s.borrow();
        let o = &s.objs[&id];
        (!o.is_dir).then(|| o.data.clone())
    }

    /// Names in a folder, sorted.
    pub fn names(&self, path: &str) -> Vec<String> {
        let Some(id) = self.lookup(path) else { return vec![] };
        let s = self.s.borrow();
        let mut v: Vec<String> = s.objs.values().filter(|o| o.parent == Some(id)).map(|o| o.name.clone()).collect();
        v.sort();
        v
    }

    /// Every object name on the device, for checking that no temporary files were left.
    pub fn all_names(&self) -> Vec<String> {
        self.s.borrow().objs.values().map(|o| o.name.clone()).collect()
    }

    pub fn dir(&self, path: &str) -> RemoteDir {
        let item = transfer::resolve(self, path).unwrap();
        RemoteDir { id: item.entry.id, path: item.path, storage_id: self.id_str(self.lookup(STORAGE).unwrap()) }
    }

    pub fn item(&self, path: &str) -> RemoteItem {
        transfer::resolve(self, path).unwrap()
    }

    // --- Internals ---------------------------------------------------------

    fn insert(&self, parent: Option<u64>, name: &str, is_dir: bool, data: Vec<u8>) -> u64 {
        let mut s = self.s.borrow_mut();
        let id = s.next;
        s.next += 1;
        s.objs.insert(id, Obj { name: name.to_string(), parent, is_dir, data, modified: None });
        id
    }

    fn child(&self, parent: Option<u64>, name: &str) -> Option<u64> {
        let s = self.s.borrow();
        s.objs.iter().find(|(_, o)| o.parent == parent && o.name.eq_ignore_ascii_case(name)).map(|(id, _)| *id)
    }

    fn lookup(&self, path: &str) -> Option<u64> {
        let mut current = None;
        for name in path.split('/') {
            current = Some(self.child(current, name)?);
        }
        current
    }

    fn id_str(&self, id: u64) -> String {
        format!("{}:{id}", self.s.borrow().epoch)
    }

    fn parse(&self, id: &str) -> Result<u64> {
        let (epoch, n) = id.split_once(':').ok_or_else(|| anyhow!("bad id {id}"))?;
        if epoch.parse::<u32>()? != self.s.borrow().epoch {
            bail!("object {id} not found");
        }
        let n: u64 = n.parse()?;
        if !self.s.borrow().objs.contains_key(&n) {
            bail!("object {id} not found");
        }
        Ok(n)
    }

    /// `None` for the root pseudo-folder.
    fn parse_dir(&self, id: &str) -> Result<Option<u64>> {
        if id == "root" {
            return Ok(None);
        }
        let n = self.parse(id)?;
        if !self.s.borrow().objs[&n].is_dir {
            bail!("{id} is not a folder");
        }
        Ok(Some(n))
    }

    fn check_connected(&self) -> Result<()> {
        if self.s.borrow().connected { Ok(()) } else { Err(DisconnectedError.into()) }
    }

    fn entry(&self, id: u64) -> Entry {
        let s = self.s.borrow();
        let o = &s.objs[&id];
        Entry { id: format!("{}:{id}", s.epoch), name: o.name.clone(), is_dir: o.is_dir, size: o.data.len() as u64, modified: o.modified }
    }

    fn delete_tree(&self, id: u64) {
        let children: Vec<u64> = self.s.borrow().objs.iter().filter(|(_, o)| o.parent == Some(id)).map(|(c, _)| *c).collect();
        for c in children {
            self.delete_tree(c);
        }
        self.s.borrow_mut().objs.remove(&id);
    }
}

impl Backend for FakeDevice {
    fn kind(&self) -> Kind {
        Kind::Mtp
    }

    fn root(&self) -> Entry {
        Entry { id: "root".into(), name: String::new(), is_dir: true, size: 0, modified: None }
    }

    fn list(&self, dir_id: &str) -> Result<Vec<Entry>> {
        self.check_connected()?;
        let parent = self.parse_dir(dir_id)?;
        let ids: Vec<u64> = self.s.borrow().objs.iter().filter(|(_, o)| o.parent == parent).map(|(id, _)| *id).collect();
        let mut v: Vec<Entry> = ids.into_iter().map(|id| self.entry(id)).collect();
        droidhaul::backend::sort_entries(&mut v);
        Ok(v)
    }

    fn stat(&self, id: &str) -> Result<Entry> {
        self.check_connected()?;
        Ok(self.entry(self.parse(id)?))
    }

    fn space(&self, _storage_id: &str) -> Option<(u64, u64)> {
        self.s.borrow().free.map(|f| (u64::MAX, f))
    }

    fn download(&self, entry: &Entry, out: &mut dyn Write, progress: &mut Progress) -> Result<u64> {
        self.check_connected()?;
        let id = self.parse(&entry.id)?;
        let data = self.s.borrow().objs[&id].data.clone();
        let fault = self.s.borrow_mut().download_faults.pop_front().unwrap_or(Fault::None);
        match fault {
            Fault::None => {}
            Fault::Error(m) => bail!("{m}"),
            Fault::Disconnect => {
                out.write_all(&data[..data.len() / 2])?;
                self.s.borrow_mut().connected = false;
                return Err(DisconnectedError.into());
            }
            Fault::Truncate => {
                out.write_all(&data[..data.len() / 2])?;
                return Ok((data.len() / 2) as u64);
            }
            Fault::Corrupt => {
                let mut d = data.clone();
                if let Some(b) = d.first_mut() {
                    *b ^= 0xFF;
                }
                out.write_all(&d)?;
                return Ok(d.len() as u64);
            }
        }
        out.write_all(&data)?;
        if !progress(data.len() as u64) {
            bail!(Cancelled);
        }
        Ok(data.len() as u64)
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
        self.check_connected()?;
        let parent = self.parse_dir(parent_id)?.ok_or_else(|| anyhow!("cannot create files in the root"))?;
        if self.child(Some(parent), name).is_some() {
            bail!("'{name}' already exists");
        }
        let mut data = Vec::new();
        src.take(size).read_to_end(&mut data)?;
        if data.len() as u64 != size {
            bail!("source ended early");
        }
        let fault = self.s.borrow_mut().upload_faults.pop_front().unwrap_or(Fault::None);
        match fault {
            Fault::None => {}
            Fault::Error(m) => bail!("{m}"),
            Fault::Disconnect => {
                let half = data[..data.len() / 2].to_vec();
                self.insert(Some(parent), name, false, half);
                self.s.borrow_mut().connected = false;
                return Err(DisconnectedError.into());
            }
            Fault::Truncate => data.truncate(data.len() / 2),
            Fault::Corrupt => {
                if let Some(b) = data.first_mut() {
                    *b ^= 0xFF;
                }
            }
        }
        if !progress(size) {
            bail!(Cancelled);
        }
        let id = self.insert(Some(parent), name, false, data);
        self.s.borrow_mut().objs.get_mut(&id).unwrap().modified = modified;
        Ok(self.id_str(id))
    }

    fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        self.check_connected()?;
        let parent = self.parse_dir(parent_id)?;
        if self.child(parent, name).is_some() {
            bail!("'{name}' already exists");
        }
        let id = self.insert(parent, name, true, Vec::new());
        Ok(self.id_str(id))
    }

    fn delete(&self, entry: &Entry) -> Result<()> {
        self.check_connected()?;
        let id = self.parse(&entry.id)?;
        self.delete_tree(id);
        Ok(())
    }

    fn rename(&self, entry: &Entry, new_name: &str) -> Result<String> {
        self.check_connected()?;
        if !self.s.borrow().can_rename {
            bail!("operation not supported");
        }
        let id = self.parse(&entry.id)?;
        let parent = self.s.borrow().objs[&id].parent;
        if self.child(parent, new_name).is_some_and(|other| other != id) {
            bail!("'{new_name}' already exists");
        }
        self.s.borrow_mut().objs.get_mut(&id).unwrap().name = new_name.to_string();
        Ok(self.id_str(id))
    }

    fn move_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        self.check_connected()?;
        if !self.s.borrow().native {
            return Ok(false);
        }
        self.s.borrow_mut().native_calls += 1;
        let id = self.parse(&entry.id)?;
        let dest = self.parse_dir(dest_id)?;
        if self.child(dest, name).is_some() {
            bail!("'{name}' already exists");
        }
        let mut s = self.s.borrow_mut();
        let o = s.objs.get_mut(&id).unwrap();
        o.parent = dest;
        o.name = name.to_string();
        Ok(true)
    }

    fn copy_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        self.check_connected()?;
        if !self.s.borrow().native {
            return Ok(false);
        }
        self.s.borrow_mut().native_calls += 1;
        let id = self.parse(&entry.id)?;
        let dest = self.parse_dir(dest_id)?;
        if self.child(dest, name).is_some() {
            bail!("'{name}' already exists");
        }
        let mut todo = vec![(id, dest, Some(name.to_string()))];
        while let Some((id, parent, rename)) = todo.pop() {
            let (obj_name, is_dir, data, modified) = {
                let s = self.s.borrow();
                let o = &s.objs[&id];
                (o.name.clone(), o.is_dir, o.data.clone(), o.modified)
            };
            let copy = self.insert(parent, rename.as_deref().unwrap_or(&obj_name), is_dir, data);
            self.s.borrow_mut().objs.get_mut(&copy).unwrap().modified = modified;
            let children: Vec<u64> = self.s.borrow().objs.iter().filter(|(_, o)| o.parent == Some(id)).map(|(c, _)| *c).collect();
            todo.extend(children.into_iter().map(|c| (c, Some(copy), None)));
        }
        Ok(true)
    }

    fn is_disconnect(&self, err: &anyhow::Error) -> bool {
        err.chain().any(|c| c.downcast_ref::<DisconnectedError>().is_some())
    }

    fn batch_size(&self) -> usize {
        self.s.borrow().batch
    }

    fn upload_batch(&self, parent_id: &str, files: &[SmallFile], progress: &mut Progress) -> Vec<Result<String>> {
        self.s.borrow_mut().batch_calls += 1;
        let mut out = Vec::new();
        for f in files {
            let r = self.upload(parent_id, &f.name, &mut &f.data[..], f.data.len() as u64, f.modified, progress);
            let stop = r.is_err();
            out.push(r);
            if stop {
                break;
            }
        }
        out
    }

    fn download_batch(&self, entries: &[Entry], progress: &mut Progress) -> Vec<Result<Vec<u8>>> {
        self.s.borrow_mut().batch_calls += 1;
        let mut out = Vec::new();
        for e in entries {
            let mut data = Vec::new();
            let r = self.download(e, &mut data, progress).map(|_| data);
            let stop = r.is_err();
            out.push(r);
            if stop {
                break;
            }
        }
        out
    }
}

/// Drive a job to the end, plugging the device back in whenever it drops out.
pub fn run(job: &mut Job, dev: &FakeDevice) -> Snapshot {
    for _ in 0..100_000 {
        match job.step(dev) {
            Step::Continue => {}
            Step::Disconnected => {
                dev.reconnect();
                job.reconnected();
            }
            Step::Finished => return job.snapshot(),
        }
    }
    panic!("job did not finish");
}

/// Deterministic test data.
pub fn bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}

/// A scratch folder under the system temp directory, removed when dropped.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(tag: &str) -> TempDir {
        static N: AtomicU32 = AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("droidhaul-test-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn write(&self, rel: &str, data: &[u8]) -> PathBuf {
        let p = self.0.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, data).unwrap();
        p
    }

    /// Every file name below this folder.
    pub fn all_names(&self) -> Vec<String> {
        fn walk(dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                out.push(e.file_name().to_string_lossy().into_owned());
                if e.path().is_dir() {
                    walk(&e.path(), out);
                }
            }
        }
        let mut v = Vec::new();
        walk(&self.0, &mut v);
        v
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
