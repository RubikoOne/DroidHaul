//! ADB backend: talks to the adb server (127.0.0.1:5037) using its own wire protocol.
//!
//! File data moves over the "sync" service, which has no per-file database work on the
//! device, so small files go many times faster than over MTP. Folder creation, deletes
//! and renames run as shell commands. The adb server multiplexes, so separate
//! `AdbDevice` instances (one per thread) can work at the same time.

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};

use crate::backend::{Backend, Entry, Kind, Progress, SmallFile, sort_entries};
use crate::mtp::Cancelled;

const SERVER: &str = "127.0.0.1:5037";
/// Largest DATA packet the sync protocol allows.
const SYNC_DATA_MAX: usize = 64 * 1024;
/// Where Android keeps the user's shared storage.
pub const INTERNAL: &str = "/storage/emulated/0";
const ROOT_ID: &str = "";

#[derive(Clone, Debug, PartialEq)]
pub struct AdbInfo {
    pub serial: String,
    /// "device" when usable; "unauthorized" until the PC is approved on the device; "offline".
    pub state: String,
    /// Model with underscores turned back into spaces, e.g. "Pixel Tablet".
    pub model: String,
}

/// Locate adb.exe: on PATH, or in the usual SDK and platform-tools locations.
pub fn find_adb_exe() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|p| p.join("adb.exe")));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("Android/Sdk/platform-tools/adb.exe"));
    }
    if let Some(home) = std::env::var_os("ANDROID_HOME").or_else(|| std::env::var_os("ANDROID_SDK_ROOT")) {
        candidates.push(PathBuf::from(home).join("platform-tools/adb.exe"));
    }
    candidates.push(PathBuf::from("C:/platform-tools/adb.exe"));
    candidates.push(PathBuf::from("C:/Android/platform-tools/adb.exe"));
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent() {
            candidates.push(dir.join("adb.exe"));
            candidates.push(dir.join("platform-tools/adb.exe"));
        }
    candidates.into_iter().find(|p| p.is_file())
}

/// Make sure an adb server is listening, starting one if adb.exe can be found.
/// Returns false when ADB is not available at all.
pub fn ensure_server() -> bool {
    if TcpStream::connect_timeout(&SERVER.parse().unwrap(), Duration::from_millis(300)).is_ok() {
        return true;
    }
    let Some(adb) = find_adb_exe() else { return false };
    let mut cmd = std::process::Command::new(&adb);
    cmd.arg("start-server");
    // The server outlives us and keeps its working folder open. Left as ours (the install
    // folder), it stops Velopack from swapping that folder, and every update rolls back.
    if let Some(dir) = adb.parent() {
        cmd.current_dir(dir);
    }
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let started = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    started && TcpStream::connect_timeout(&SERVER.parse().unwrap(), Duration::from_secs(2)).is_ok()
}

/// Ask the adb server to redo the handshake with devices stuck "offline" (seen after the
/// server restarts in the middle of a transfer).
pub fn reconnect_offline() {
    if let Ok(mut s) = connect() {
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = send_request(&mut s, "host:reconnect-offline");
    }
}

/// The state the adb server reports for one device, if it lists it.
pub fn device_state(serial: &str) -> Option<String> {
    list_devices().ok()?.into_iter().find(|d| d.serial == serial).map(|d| d.state)
}

/// Devices the adb server knows about. Does not start a server.
pub fn list_devices() -> Result<Vec<AdbInfo>> {
    let text = host_query("host:devices-l")?;
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(serial), Some(state)) = (parts.next(), parts.next()) else { continue };
        let model = parts
            .find_map(|p| p.strip_prefix("model:"))
            .map(|m| m.replace('_', " "))
            .unwrap_or_else(|| serial.to_string());
        out.push(AdbInfo { serial: serial.to_string(), state: state.to_string(), model });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Server protocol

fn connect() -> io::Result<TcpStream> {
    let s = TcpStream::connect_timeout(&SERVER.parse().unwrap(), Duration::from_secs(3))?;
    s.set_nodelay(true)?;
    Ok(s)
}

fn send_request(s: &mut TcpStream, req: &str) -> Result<()> {
    s.write_all(format!("{:04x}{req}", req.len()).as_bytes())?;
    read_status(s).with_context(|| format!("adb: {}", req.split(':').next().unwrap_or(req)))
}

fn read_status(s: &mut impl Read) -> Result<()> {
    let mut status = [0u8; 4];
    s.read_exact(&mut status)?;
    match &status {
        b"OKAY" => Ok(()),
        b"FAIL" => Err(AdbError(read_hex_string(s).unwrap_or_default()).into()),
        other => bail!("adb server sent an unexpected reply {:?}", String::from_utf8_lossy(other)),
    }
}

fn read_hex_string(s: &mut impl Read) -> Result<String> {
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let len = usize::from_str_radix(std::str::from_utf8(&len)?, 16)?;
    let mut buf = vec![0u8; len];
    s.read_exact(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn host_query(req: &str) -> Result<String> {
    let mut s = connect().context("the adb server is not running")?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    send_request(&mut s, req)?;
    read_hex_string(&mut s)
}

/// A connection switched to one device and opened to one service.
fn open_service(serial: &str, service: &str) -> Result<TcpStream> {
    let mut s = connect().context("the adb server is not running")?;
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    send_request(&mut s, &format!("host:transport:{serial}"))?;
    send_request(&mut s, service)?;
    Ok(s)
}

/// An error message from the adb server or device ("device offline", "No such file...").
#[derive(Debug)]
pub struct AdbError(pub String);

impl std::fmt::Display for AdbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AdbError {}

/// Quote a string for the device's sh.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn join(parent: &str, name: &str) -> String {
    if parent.ends_with('/') { format!("{parent}{name}") } else { format!("{parent}/{name}") }
}

fn base_name(path: &str) -> String {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path).to_string()
}

// ---------------------------------------------------------------------------
// Sync protocol

struct Sync {
    r: BufReader<TcpStream>,
    w: TcpStream,
    buf: Vec<u8>,
}

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFLNK: u32 = 0o120000;

struct Stat {
    mode: u32,
    size: u64,
    mtime: i64,
}

impl Sync {
    fn open(serial: &str) -> Result<Sync> {
        let s = open_service(serial, "sync:")?;
        Ok(Sync { r: BufReader::with_capacity(256 * 1024, s.try_clone()?), w: s, buf: Vec::with_capacity(2 * 1024 * 1024) })
    }

    /// Queue one packet and send everything queued.
    fn send(&mut self, id: &[u8; 4], data: &[u8]) -> io::Result<()> {
        self.queue(id, data);
        self.flush()
    }

    /// Queue a packet without sending it. The adb server forwards each socket read as one
    /// USB message, and every message costs a round trip, so small packets are coalesced.
    fn queue(&mut self, id: &[u8; 4], data: &[u8]) {
        self.buf.extend_from_slice(id);
        self.buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(data);
    }

    fn flush(&mut self) -> io::Result<()> {
        if !self.buf.is_empty() {
            let result = self.w.write_all(&self.buf);
            self.buf.clear();
            result?;
        }
        Ok(())
    }

    fn id(&mut self) -> io::Result<[u8; 4]> {
        let mut id = [0u8; 4];
        self.r.read_exact(&mut id)?;
        Ok(id)
    }

    fn u32(&mut self) -> io::Result<u32> {
        let mut b = [0u8; 4];
        self.r.read_exact(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn u64(&mut self) -> io::Result<u64> {
        let mut b = [0u8; 8];
        self.r.read_exact(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn bytes(&mut self, n: usize) -> io::Result<Vec<u8>> {
        let mut v = vec![0u8; n];
        self.r.read_exact(&mut v)?;
        Ok(v)
    }

    /// After a FAIL id: read the message.
    fn fail(&mut self) -> anyhow::Error {
        match self.u32().and_then(|n| self.bytes(n as usize)) {
            Ok(msg) => AdbError(String::from_utf8_lossy(&msg).into_owned()).into(),
            Err(e) => e.into(),
        }
    }

    /// STA2: stat following symlinks. `Ok(None)` when the path does not exist.
    fn stat(&mut self, path: &str) -> Result<Option<Stat>> {
        self.send(b"STA2", path.as_bytes())?;
        let id = self.id()?;
        if &id != b"STA2" {
            bail!("unexpected reply to stat");
        }
        let error = self.u32()?;
        let _dev = self.u64()?;
        let _ino = self.u64()?;
        let mode = self.u32()?;
        let _nlink = self.u32()?;
        let _uid = self.u32()?;
        let _gid = self.u32()?;
        let size = self.u64()?;
        let _atime = self.u64()?;
        let mtime = self.u64()? as i64;
        let _ctime = self.u64()?;
        if error != 0 {
            return Ok(None);
        }
        Ok(Some(Stat { mode, size, mtime }))
    }

    /// LIS2: list a directory with 64-bit sizes.
    fn list(&mut self, path: &str) -> Result<Vec<(String, Stat)>> {
        self.send(b"LIS2", path.as_bytes())?;
        let mut out = Vec::new();
        loop {
            let id = self.id()?;
            let error = self.u32()?;
            let _dev = self.u64()?;
            let _ino = self.u64()?;
            let mode = self.u32()?;
            let _nlink = self.u32()?;
            let _uid = self.u32()?;
            let _gid = self.u32()?;
            let size = self.u64()?;
            let _atime = self.u64()?;
            let mtime = self.u64()? as i64;
            let _ctime = self.u64()?;
            let namelen = self.u32()? as usize;
            match &id {
                b"DONE" => return Ok(out),
                b"DNT2" => {}
                _ => bail!("unexpected reply to list"),
            }
            let name = String::from_utf8_lossy(&self.bytes(namelen)?).into_owned();
            if error == 0 && name != "." && name != ".." {
                out.push((name, Stat { mode, size, mtime }));
            }
        }
    }

    fn recv(&mut self, path: &str, out: &mut dyn Write, progress: &mut Progress) -> Result<u64> {
        self.send(b"RECV", path.as_bytes())?;
        self.read_recv(out, progress)
    }

    /// Read the reply to one RECV: DATA packets, then DONE (or FAIL).
    fn read_recv(&mut self, out: &mut dyn Write, progress: &mut Progress) -> Result<u64> {
        let mut total = 0u64;
        let mut chunk = vec![0u8; SYNC_DATA_MAX];
        loop {
            let id = self.id()?;
            match &id {
                b"DATA" => {
                    let n = self.u32()? as usize;
                    if n > chunk.len() {
                        chunk.resize(n, 0);
                    }
                    self.r.read_exact(&mut chunk[..n])?;
                    out.write_all(&chunk[..n])?;
                    total += n as u64;
                    if !progress(n as u64) {
                        bail!(Cancelled);
                    }
                }
                b"DONE" => {
                    self.u32()?;
                    return Ok(total);
                }
                b"FAIL" => return Err(self.fail()),
                _ => bail!("unexpected reply while receiving a file"),
            }
        }
    }

    fn send_file(
        &mut self,
        path: &str,
        src: &mut dyn Read,
        size: u64,
        mtime: u32,
        progress: &mut Progress,
    ) -> Result<()> {
        self.write_send(path, src, size, mtime, progress)?;
        self.flush()?;
        self.read_okay()
    }

    /// Queue SEND, the DATA packets and DONE for one file without waiting for the reply.
    /// Data goes out in ~1 MB writes; the tail may stay queued until the next `flush`.
    fn write_send(
        &mut self,
        path: &str,
        src: &mut dyn Read,
        size: u64,
        mtime: u32,
        progress: &mut Progress,
    ) -> Result<()> {
        const FLUSH_AT: usize = 1024 * 1024;
        self.queue(b"SEND", format!("{path},{}", 0o100660).as_bytes());
        let mut chunk = vec![0u8; SYNC_DATA_MAX];
        let mut sent = 0u64;
        while sent < size {
            let want = (size - sent).min(SYNC_DATA_MAX as u64) as usize;
            let n = src.read(&mut chunk[..want]).context("could not read the local file")?;
            if n == 0 {
                self.buf.clear();
                bail!("the local file got shorter while it was being copied");
            }
            self.queue(b"DATA", &chunk[..n]);
            if self.buf.len() >= FLUSH_AT {
                self.flush()?;
            }
            sent += n as u64;
            if !progress(n as u64) {
                self.buf.clear();
                bail!(Cancelled);
            }
        }
        // DONE carries the modification time where other packets carry a length.
        self.buf.extend_from_slice(b"DONE");
        self.buf.extend_from_slice(&mtime.to_le_bytes());
        if self.buf.len() >= FLUSH_AT {
            self.flush()?;
        }
        Ok(())
    }

    fn read_okay(&mut self) -> Result<()> {
        match &self.id()? {
            b"OKAY" => {
                self.u32()?;
                Ok(())
            }
            b"FAIL" => Err(self.fail()),
            _ => bail!("unexpected reply after sending a file"),
        }
    }
}

fn unix_mtime(modified: Option<SystemTime>) -> u32 {
    modified
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or_else(|| SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as u32)
}

impl Drop for Sync {
    fn drop(&mut self) {
        let _ = self.w.shutdown(Shutdown::Both);
    }
}

// ---------------------------------------------------------------------------
// Device

pub struct AdbDevice {
    serial: String,
    sync: RefCell<Option<Sync>>,
    shell_v2: bool,
    space_cache: RefCell<Vec<CachedSpace>>,
}

/// Storage ID, when it was read, and (capacity, free).
type CachedSpace = (String, Instant, Option<(u64, u64)>);

impl AdbDevice {
    pub fn open(serial: &str) -> Result<AdbDevice> {
        let features: HashSet<String> = host_query(&format!("host-serial:{serial}:features"))
            .context("could not reach the device over ADB")?
            .split(',')
            .map(|s| s.trim().to_string())
            .collect();
        if !features.contains("stat_v2") || !features.contains("ls_v2") {
            bail!("this device's adbd is too old (needs Android 11 or newer for ADB mode)");
        }
        let dev = AdbDevice {
            serial: serial.to_string(),
            sync: RefCell::new(None),
            shell_v2: features.contains("shell_v2"),
            space_cache: RefCell::new(Vec::new()),
        };
        // Fail early if the device is unauthorized or offline.
        dev.with_sync(|s| s.stat("/")).context("could not open a file session over ADB")?;
        Ok(dev)
    }

    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Run `f` on the cached sync connection, opening one if needed. Any error drops the
    /// connection, since a failed command can leave it mid-stream.
    fn with_sync<T>(&self, f: impl FnOnce(&mut Sync) -> Result<T>) -> Result<T> {
        let mut slot = self.sync.borrow_mut();
        if slot.is_none() {
            *slot = Some(Sync::open(&self.serial)?);
        }
        let result = f(slot.as_mut().unwrap());
        if result.is_err() {
            *slot = None;
        }
        result
    }

    /// Run a shell command. Returns (exit code, stdout, stderr).
    pub fn shell(&self, cmd: &str) -> Result<(i32, String, String)> {
        if self.shell_v2 {
            let s = open_service(&self.serial, &format!("shell,v2,raw:{cmd}"))?;
            s.set_read_timeout(Some(Duration::from_secs(600)))?;
            let mut r = BufReader::new(s);
            let (mut out, mut err) = (Vec::new(), Vec::new());
            loop {
                let mut head = [0u8; 5];
                if r.read_exact(&mut head).is_err() {
                    bail!("the shell connection closed early");
                }
                let len = u32::from_le_bytes(head[1..5].try_into().unwrap()) as usize;
                let mut data = vec![0u8; len];
                r.read_exact(&mut data)?;
                match head[0] {
                    1 => out.extend_from_slice(&data),
                    2 => err.extend_from_slice(&data),
                    3 => {
                        let code = data.first().copied().unwrap_or(255) as i32;
                        return Ok((
                            code,
                            String::from_utf8_lossy(&out).into_owned(),
                            String::from_utf8_lossy(&err).into_owned(),
                        ));
                    }
                    _ => {}
                }
            }
        } else {
            const MARK: &str = "__DROIDHAUL_EXIT_";
            let s = open_service(&self.serial, &format!("shell:{cmd} 2>&1; echo {MARK}$?"))?;
            s.set_read_timeout(Some(Duration::from_secs(600)))?;
            let mut text = String::new();
            BufReader::new(s).read_to_string(&mut text)?;
            let pos = text.rfind(MARK).ok_or_else(|| anyhow!("the shell connection closed early"))?;
            let code = text[pos + MARK.len()..].trim().parse().unwrap_or(255);
            text.truncate(pos);
            Ok((code, text.clone(), text))
        }
    }

    /// Path for `name` in folder `dest_id`, which must not be taken yet.
    fn free_target(&self, dest_id: &str, name: &str) -> Result<String> {
        if dest_id == ROOT_ID {
            bail!("open a storage first");
        }
        if name.contains('/') {
            bail!("names cannot contain '/'");
        }
        let target = join(dest_id, name);
        if self.with_sync(|s| s.stat(&target))?.is_some() {
            bail!("something named '{name}' is already there");
        }
        Ok(target)
    }

    /// Run a shell command that must succeed; stderr becomes the error.
    fn run(&self, cmd: &str) -> Result<String> {
        let (code, out, err) = self.shell(cmd)?;
        if code != 0 {
            let msg = if err.trim().is_empty() { out.trim() } else { err.trim() };
            return Err(AdbError(if msg.is_empty() { format!("command failed ({code})") } else { msg.to_string() }).into());
        }
        Ok(out)
    }

    fn entry_from(path: String, st: &Stat) -> Entry {
        let is_dir = st.mode & S_IFMT == S_IFDIR;
        Entry {
            name: base_name(&path),
            id: path,
            is_dir,
            size: if is_dir { 0 } else { st.size },
            modified: (st.mtime > 0).then(|| UNIX_EPOCH + Duration::from_secs(st.mtime as u64)),
        }
    }

    fn storages(&self) -> Result<Vec<Entry>> {
        let mut out = vec![Entry {
            id: INTERNAL.into(),
            name: "Internal shared storage".into(),
            is_dir: true,
            size: 0,
            modified: None,
        }];
        // SD cards and USB drives appear as /storage/XXXX-XXXX.
        if let Ok(list) = self.with_sync(|s| s.list("/storage")) {
            for (name, st) in list {
                if st.mode & S_IFMT == S_IFDIR && name != "emulated" && name != "self" {
                    out.push(Entry {
                        id: format!("/storage/{name}"),
                        name: format!("SD card ({name})"),
                        is_dir: true,
                        size: 0,
                        modified: None,
                    });
                }
            }
        }
        Ok(out)
    }
}

impl Backend for AdbDevice {
    fn kind(&self) -> Kind {
        Kind::Adb
    }

    fn root(&self) -> Entry {
        Entry { id: ROOT_ID.into(), name: String::new(), is_dir: true, size: 0, modified: None }
    }

    fn list(&self, dir_id: &str) -> Result<Vec<Entry>> {
        if dir_id == ROOT_ID {
            return self.storages();
        }
        let raw = self.with_sync(|s| s.list(dir_id))?;
        let mut entries = Vec::with_capacity(raw.len());
        for (name, st) in raw {
            let path = join(dir_id, &name);
            let mut e = Self::entry_from(path.clone(), &st);
            // Resolve symlinks so linked folders can be opened.
            if st.mode & S_IFMT == S_IFLNK
                && let Ok(Some(target)) = self.with_sync(|s| s.stat(&path)) {
                    e = Self::entry_from(path, &target);
                }
            e.name = name;
            entries.push(e);
        }
        if entries.is_empty() {
            // LIS2 answers an unreadable or missing folder with an empty list.
            if self.with_sync(|s| s.stat(dir_id))?.is_none() {
                bail!("folder not found on the device");
            }
        }
        sort_entries(&mut entries);
        Ok(entries)
    }

    fn stat(&self, id: &str) -> Result<Entry> {
        match self.with_sync(|s| s.stat(id))? {
            Some(st) => Ok(Self::entry_from(id.to_string(), &st)),
            None => Err(AdbError(format!("'{}' not found on the device", base_name(id))).into()),
        }
    }

    fn space(&self, storage_id: &str) -> Option<(u64, u64)> {
        if storage_id == ROOT_ID {
            return None;
        }
        if let Some((_, at, v)) = self.space_cache.borrow().iter().find(|(id, _, _)| id == storage_id)
            && at.elapsed() < Duration::from_secs(5) {
                return *v;
            }
        let value = self.run(&format!("stat -f -c '%S %b %a' {}", shell_quote(storage_id))).ok().and_then(|out| {
            let n: Vec<u64> = out.split_whitespace().filter_map(|x| x.parse().ok()).collect();
            (n.len() == 3).then(|| (n[0] * n[1], n[0] * n[2]))
        });
        let mut cache = self.space_cache.borrow_mut();
        cache.retain(|(id, _, _)| id != storage_id);
        cache.push((storage_id.to_string(), Instant::now(), value));
        value
    }

    fn download(&self, entry: &Entry, out: &mut dyn Write, progress: &mut Progress) -> Result<u64> {
        self.with_sync(|s| s.recv(&entry.id, out, progress))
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
        if parent_id == ROOT_ID {
            bail!("open a storage first");
        }
        let path = join(parent_id, name);
        let mtime = unix_mtime(modified);
        self.with_sync(|s| s.send_file(&path, src, size, mtime, progress))?;
        Ok(path)
    }

    fn mkdir(&self, parent_id: &str, name: &str) -> Result<String> {
        if parent_id == ROOT_ID {
            bail!("open a storage first");
        }
        let path = join(parent_id, name);
        self.run(&format!("mkdir -p -- {}", shell_quote(&path))).with_context(|| format!("could not create folder '{name}'"))?;
        Ok(path)
    }

    fn delete(&self, entry: &Entry) -> Result<()> {
        if entry.id.is_empty() || entry.id == "/" || entry.id.matches('/').count() < 3 {
            bail!("refusing to delete '{}'", entry.id);
        }
        let flag = if entry.is_dir { "-rf" } else { "-f" };
        self.run(&format!("rm {flag} -- {}", shell_quote(&entry.id)))?;
        if self.with_sync(|s| s.stat(&entry.id))?.is_some() {
            bail!("the device did not delete it");
        }
        Ok(())
    }

    fn rename(&self, entry: &Entry, new_name: &str) -> Result<String> {
        if new_name.contains('/') {
            bail!("names cannot contain '/'");
        }
        let parent = entry.id.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
        let target = join(parent, new_name);
        let exists_check = !entry.name.eq_ignore_ascii_case(new_name);
        if exists_check && self.with_sync(|s| s.stat(&target))?.is_some() {
            bail!("something named '{new_name}' already exists there");
        }
        self.run(&format!("mv -- {} {}", shell_quote(&entry.id), shell_quote(&target)))?;
        Ok(target)
    }

    fn thumbnail(&self, entry: &Entry) -> Result<Option<crate::thumbs::Encoded>> {
        use crate::thumbs;
        // adb has no thumbnails; a photo's start holds the camera's preview.
        if entry.is_dir || !thumbs::is_image(&entry.name) {
            return Ok(None);
        }
        let whole = entry.size <= thumbs::WHOLE_MAX;
        let head = if whole {
            let mut data = Vec::with_capacity(entry.size as usize);
            self.with_sync(|s| s.recv(&entry.id, &mut data, &mut |_| true))?;
            data
        } else {
            let cmd = format!("exec:head -c {} {}", thumbs::HEAD_BYTES, shell_quote(&entry.id));
            let mut s = open_service(&self.serial, &cmd)?;
            let mut data = Vec::new();
            s.read_to_end(&mut data)?;
            data
        };
        Ok(thumbs::from_head(&entry.name, head, whole))
    }

    fn move_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        let target = self.free_target(dest_id, name)?;
        self.run(&format!("mv -- {} {}", shell_quote(&entry.id), shell_quote(&target))).context("could not move it")?;
        Ok(true)
    }

    fn copy_within(&self, entry: &Entry, dest_id: &str, name: &str) -> Result<bool> {
        let target = self.free_target(dest_id, name)?;
        let (from, to) = (shell_quote(&entry.id), shell_quote(&target));
        // Keep modification times where the device's cp knows how.
        let kept = self.run(&format!("cp -r --preserve=t -- {from} {to}"));
        if let Err(e) = kept {
            let text = format!("{e:#}").to_lowercase();
            if !(text.contains("preserve") || text.contains("unknown option") || text.contains("invalid option") || text.contains("unrecognized")) {
                return Err(e.context("could not copy it"));
            }
            self.run(&format!("cp -r -- {from} {to}")).context("could not copy it")?;
        }
        Ok(true)
    }

    fn is_disconnect(&self, err: &anyhow::Error) -> bool {
        is_disconnect_error(err)
    }

    fn batch_size(&self) -> usize {
        64
    }

    /// Pipelined: every file is written before any reply is read, so the device never
    /// waits on a USB round trip between files.
    fn upload_batch(&self, parent_id: &str, files: &[SmallFile], progress: &mut Progress) -> Vec<Result<String>> {
        let mut slot = self.sync.borrow_mut();
        if slot.is_none() {
            match Sync::open(&self.serial) {
                Ok(s) => *slot = Some(s),
                Err(e) => return vec![Err(e)],
            }
        }
        let s = slot.as_mut().unwrap();
        let paths: Vec<String> = files.iter().map(|f| join(parent_id, &f.name)).collect();
        let mut write_error = None;
        for (f, path) in files.iter().zip(&paths) {
            let size = f.data.len() as u64;
            if let Err(e) = s.write_send(path, &mut &f.data[..], size, unix_mtime(f.modified), &mut |_| true) {
                write_error = Some(e);
                break;
            }
        }
        if write_error.is_none()
            && let Err(e) = s.flush() {
                write_error = Some(e.into());
            }
        let mut out = Vec::with_capacity(files.len());
        for (f, path) in files.iter().zip(&paths) {
            match s.read_okay() {
                Ok(()) => {
                    progress(f.data.len() as u64);
                    out.push(Ok(path.clone()));
                }
                Err(e) => {
                    out.push(Err(e));
                    break;
                }
            }
        }
        if out.len() < files.len() || out.last().is_some_and(|r| r.is_err()) {
            // adbd ends the session after a failure.
            *slot = None;
            // Prefer the device's own message; otherwise report why writing stopped.
            if let (Some(e), Some(last)) = (write_error, out.last_mut()) {
                let from_device = last.as_ref().err().is_some_and(|l| l.chain().any(|c| c.is::<AdbError>()));
                if !from_device {
                    *last = Err(e);
                }
            }
        }
        out
    }

    fn download_batch(&self, entries: &[Entry], progress: &mut Progress) -> Vec<Result<Vec<u8>>> {
        let mut slot = self.sync.borrow_mut();
        if slot.is_none() {
            match Sync::open(&self.serial) {
                Ok(s) => *slot = Some(s),
                Err(e) => return vec![Err(e)],
            }
        }
        let s = slot.as_mut().unwrap();
        for e in entries {
            if let Err(err) = s.send(b"RECV", e.id.as_bytes()) {
                *slot = None;
                return vec![Err(err.into())];
            }
        }
        let mut out = Vec::with_capacity(entries.len());
        for e in entries {
            let mut data = Vec::with_capacity(e.size as usize);
            match s.read_recv(&mut data, progress) {
                Ok(_) => out.push(Ok(data)),
                Err(err) => {
                    out.push(Err(err));
                    break;
                }
            }
        }
        if out.len() < entries.len() || out.last().is_some_and(|r| r.is_err()) {
            *slot = None;
        }
        out
    }
}

pub fn is_disconnect_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(e) = cause.downcast_ref::<io::Error>() {
            return matches!(
                e.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::WouldBlock
                    | io::ErrorKind::NotConnected
            );
        }
        if let Some(AdbError(msg)) = cause.downcast_ref::<AdbError>() {
            let m = msg.to_lowercase();
            return m.contains("device offline")
                || (m.contains("not found") && m.contains("device '"))
                || m.contains("no devices")
                || m.contains("unauthorized")
                || m.contains("closed");
        }
        false
    })
}
