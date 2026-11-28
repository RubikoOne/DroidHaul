//! Command-line front end, mainly for testing and benchmarking the engine.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use droidcopy::adb::{self, AdbDevice};
use droidcopy::backend::Backend;
use droidcopy::human_size as human;
use droidcopy::mtp::{self, MtpDevice};
use droidcopy::transfer::{self, Conflict, Job, Options, Phase, RemoteDir, Spec, Step};

const USAGE: &str = "\
droidcopy-cli - Android file transfer over MTP or ADB

Usage: droidcopy-cli [options] <command>

Commands:
  devices                         List connected devices (MTP and ADB)
  usb                             Show the USB link speed of everything plugged in
  ls [device-path]                List a folder (default: the storages)
  pull <device-path>... <local-dir>  Copy files or folders from the device
  push <local-path>... <device-dir>  Copy files or folders to the device
  mkdir <device-dir> <name>       Create a folder
  rm <device-path>                Delete a file or folder (recursive)
  mv <device-path> <new-name>     Rename
  bench <device-dir>              Time a large file and many small files both ways
  torture <device-dir>            Round-trip awkward names, empty files and nesting

Options:
  --adb             Use ADB (USB debugging) instead of MTP
  --device <text>   Pick the device whose name or serial contains <text>
  --conflict <c>    skip-same-size (default), skip, replace, keep-both
  --verify          Read every copied file back and compare
  --big <MB>        bench: size of the large file (default 256)
  --small <count>   bench: number of 32 KB files (default 300)

Device paths look like: \"Internal shared storage/Download\"
";

struct Args {
    adb: bool,
    device: Option<String>,
    opts: Options,
    big_mb: u64,
    small_count: u32,
    rest: Vec<String>,
}

fn parse_args() -> Result<Args> {
    let mut a = Args { adb: false, device: None, opts: Options::default(), big_mb: 256, small_count: 300, rest: vec![] };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| anyhow!("{name} needs a value"));
        match arg.as_str() {
            "--adb" => a.adb = true,
            "--device" => a.device = Some(value("--device")?),
            "--overwrite" => a.opts.conflict = Conflict::Replace,
            "--conflict" => {
                let v = value("--conflict")?;
                a.opts.conflict = Conflict::from_key(&v).ok_or_else(|| anyhow!("unknown --conflict '{v}'"))?;
            }
            "--verify" => a.opts.verify = true,
            "--big" => a.big_mb = value("--big")?.parse().context("--big")?,
            "--small" => a.small_count = value("--small")?.parse().context("--small")?,
            "-h" | "--help" => a.rest = vec!["help".into()],
            _ => a.rest.push(arg),
        }
    }
    Ok(a)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args = parse_args()?;
    let cmd = args.rest.first().map(String::as_str).unwrap_or("help");
    if cmd == "help" {
        print!("{USAGE}");
        return Ok(());
    }
    mtp::init_com()?;

    if cmd == "usb" {
        for (name, link) in droidcopy::usb::list_all() {
            let can = match (link.device_usb3, link.port_usb3) {
                (true, true) => "device and port support USB 3",
                (true, false) => "device supports USB 3, port does not",
                (false, true) => "port supports USB 3, device does not",
                (false, false) => "USB 2.0 device and port",
            };
            let warn = if link.held_back() { "  <- running slower than it could" } else { "" };
            println!("{:<16} {name}  ({can}){warn}", link.speed.label());
        }
        return Ok(());
    }

    if cmd == "devices" {
        for d in mtp::list_devices()? {
            let kind = if d.is_mtp { "MTP  " } else { "drive" };
            let link = droidcopy::usb::for_interface(&d.id).map(|l| format!("  {}", l.summary())).unwrap_or_default();
            println!("{kind}  {}  ({})  serial={}{link}", d.name, d.manufacturer, d.serial.as_deref().unwrap_or("?"));
        }
        if adb::ensure_server() {
            for d in adb::list_devices()? {
                let link = droidcopy::usb::for_serial(&d.serial).map(|l| format!("  {}", l.summary())).unwrap_or_default();
                println!("ADB    {}  serial={}  [{}]{link}", d.model, d.serial, d.state);
            }
        } else {
            println!("(ADB not available: adb.exe not found)");
        }
        return Ok(());
    }

    let mut target = Target { adb: args.adb, filter: args.device.clone() };
    let mut dev = target.open()?;
    let arg = |i: usize, what: &str| args.rest.get(i).cloned().ok_or_else(|| anyhow!("missing {what}\n\n{USAGE}"));

    match cmd {
        "ls" => {
            let path = args.rest.get(1).cloned().unwrap_or_default();
            let start = Instant::now();
            let folder = transfer::resolve(&*dev, &path)?;
            let entries = dev.list(&folder.entry.id)?;
            let took = start.elapsed().as_secs_f64();
            for e in &entries {
                let when = transfer::modified_string(e.modified);
                if e.is_dir {
                    let space = if folder.path.is_empty() {
                        dev.space(&e.id).map(|(cap, free)| format!("  {} free of {}", human(free), human(cap))).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    println!("{:>12}  {when:16}  {}/{space}", "<dir>", e.name);
                } else {
                    println!("{:>12}  {when:16}  {}", human(e.size), e.name);
                }
            }
            eprintln!("{} items in {took:.2}s", entries.len());
        }
        "pull" => {
            let n = args.rest.len();
            if n < 3 {
                bail!("pull needs a device path and a local folder");
            }
            let sources = args.rest[1..n - 1].iter().map(|p| transfer::resolve(&*dev, p)).collect::<Result<Vec<_>>>()?;
            let dest = PathBuf::from(&args.rest[n - 1]);
            run_job(&mut target, &mut dev, Spec::Download { sources, dest }, args.opts)?;
        }
        "push" => {
            let n = args.rest.len();
            if n < 3 {
                bail!("push needs a local path and a device folder");
            }
            let sources: Vec<PathBuf> = args.rest[1..n - 1].iter().map(PathBuf::from).collect();
            let dest = remote_dir(&*dev, &args.rest[n - 1])?;
            run_job(&mut target, &mut dev, Spec::Upload { sources, dest }, args.opts)?;
        }
        "mkdir" => {
            let folder = transfer::resolve(&*dev, &arg(1, "device folder")?)?;
            dev.mkdir(&folder.entry.id, &arg(2, "name")?)?;
        }
        "rm" => {
            let item = transfer::resolve(&*dev, &arg(1, "device path")?)?;
            if item.path.len() < 2 {
                bail!("refusing to delete a storage or the device root");
            }
            run_job(&mut target, &mut dev, Spec::Delete { targets: vec![item] }, args.opts)?;
        }
        "mv" => {
            let item = transfer::resolve(&*dev, &arg(1, "device path")?)?;
            dev.rename(&item.entry, &arg(2, "new name")?)?;
        }
        "bench" => bench(&mut target, &mut dev, &arg(1, "device folder")?, args.big_mb, args.small_count)?,
        "torture" => torture(&mut target, &mut dev, &arg(1, "device folder")?, args.opts)?,
        other => bail!("unknown command '{other}'\n\n{USAGE}"),
    }
    Ok(())
}

struct Target {
    adb: bool,
    filter: Option<String>,
}

impl Target {
    fn open(&mut self) -> Result<Box<dyn Backend>> {
        let matches = |name: &str, serial: &str| match &self.filter {
            Some(f) => {
                let f = f.to_lowercase();
                name.to_lowercase().contains(&f) || serial.to_lowercase().contains(&f)
            }
            None => true,
        };
        if self.adb {
            if !adb::ensure_server() {
                bail!("adb.exe was not found; install Android platform-tools");
            }
            let devices = adb::list_devices()?;
            let d = devices
                .iter()
                .find(|d| matches(&d.model, &d.serial))
                .ok_or_else(|| anyhow!("no matching ADB device (is USB debugging on?)"))?;
            if d.state != "device" {
                bail!("{} is '{}' (accept the USB debugging prompt on the device)", d.model, d.state);
            }
            eprintln!("device: {} over ADB", d.model);
            Ok(Box::new(AdbDevice::open(&d.serial)?))
        } else {
            let devices = mtp::list_devices()?;
            let d = devices
                .iter()
                .find(|d| d.is_mtp && matches(&d.name, d.serial.as_deref().unwrap_or("")))
                .ok_or_else(|| anyhow!("no matching MTP device is connected"))?;
            eprintln!("device: {} over MTP", d.name);
            Ok(Box::new(MtpDevice::open(&d.id)?))
        }
    }
}

fn remote_dir(dev: &dyn Backend, path: &str) -> Result<RemoteDir> {
    let item = transfer::resolve(dev, path)?;
    if item.path.is_empty() {
        bail!("pick a storage or a folder on it, not the device root");
    }
    let storage = transfer::resolve(dev, &item.path[0])?;
    Ok(RemoteDir { id: item.entry.id, path: item.path, storage_id: storage.entry.id })
}

/// Run a job to the end with a live progress line. Returns (snapshot, seconds).
fn run_job(target: &mut Target, dev: &mut Box<dyn Backend>, spec: Spec, opts: Options) -> Result<(transfer::Snapshot, f64)> {
    let mut job = Job::new(1, spec, opts);
    let snap = job.snap.clone();
    let done = Arc::new(AtomicBool::new(false));
    let printer = {
        let (snap, done) = (snap.clone(), done.clone());
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(250));
                let s = snap.lock().unwrap().clone();
                let line = match s.phase {
                    Phase::Scanning => format!("scanning... {} folders, {} files", s.folders_scanned, s.total_files),
                    Phase::WaitingForDevice => "waiting for the device to come back...".into(),
                    _ => format!(
                        "{}/{} files  {}/{}  {:.1} MB/s  {:.40}",
                        s.copied_files + s.skipped_files + s.failed_files,
                        s.total_files,
                        human(s.processed_bytes + s.current_done),
                        human(s.total_bytes),
                        s.rate / 1e6,
                        s.current
                    ),
                };
                eprint!("\r{line}\x1b[K");
                let _ = std::io::stderr().flush();
            }
        })
    };
    let start = Instant::now();
    loop {
        match job.step(&**dev) {
            Step::Continue => {}
            Step::Finished => break,
            Step::Disconnected => {
                let deadline = Instant::now() + Duration::from_secs(90);
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    if let Ok(d) = target.open() {
                        *dev = d;
                        job.reconnected();
                        break;
                    }
                    if Instant::now() > deadline {
                        job.cancel_now();
                        break;
                    }
                }
            }
        }
    }
    let secs = start.elapsed().as_secs_f64();
    done.store(true, Ordering::Relaxed);
    let _ = printer.join();
    let s = job.snapshot();
    eprintln!("\r\x1b[K");
    for p in &s.problems {
        if p.failed || !p.message.contains("same size") {
            eprintln!("{} {}: {}", if p.failed { "FAILED " } else { "skipped" }, p.path, p.message);
        }
    }
    let rate = s.copied_bytes as f64 / 1e6 / secs.max(0.001);
    eprintln!("{} in {secs:.2}s = {rate:.1} MB/s ({} retries)", s.summary, s.retries);
    Ok((s, secs))
}

// ---------------------------------------------------------------------------
// Benchmark and torture test

const SMALL_SIZE: usize = 32 * 1024;

fn bench(target: &mut Target, dev: &mut Box<dyn Backend>, device_dir: &str, big_mb: u64, small_count: u32) -> Result<()> {
    let tag = format!("droidcopy-bench-{}", std::process::id());
    let tmp = std::env::temp_dir().join(&tag);
    let src = tmp.join("up");
    let down = tmp.join("down");
    eprintln!("generating test data in {} ...", tmp.display());
    fs::create_dir_all(src.join("small"))?;
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    write_random(&src.join("big.bin"), big_mb * 1024 * 1024, &mut rng)?;
    for i in 0..small_count {
        write_random(&src.join("small").join(format!("f{i:05}.bin")), SMALL_SIZE as u64, &mut rng)?;
    }

    let parent = transfer::resolve(&**dev, device_dir)?;
    let folder_id = dev.mkdir(&parent.entry.id, &tag)?;
    let mut path = parent.path.clone();
    path.push(tag.clone());
    let storage = transfer::resolve(&**dev, &path[0])?.entry.id;
    let dest = RemoteDir { id: folder_id.clone(), path: path.clone(), storage_id: storage };

    let mut rows = Vec::new();
    let opts = Options::default();
    let mut record = |name: &str, (s, secs): (transfer::Snapshot, f64)| -> Result<()> {
        if s.failed_files > 0 || s.skipped_files > 0 {
            bail!("{name}: {} failed, {} skipped", s.failed_files, s.skipped_files);
        }
        rows.push((name.to_string(), s.copied_bytes, secs));
        Ok(())
    };
    let outcome = (|| -> Result<()> {
        record("upload large file", run_job(target, dev, Spec::Upload { sources: vec![src.join("big.bin")], dest: dest.clone() }, opts)?)?;
        record("upload small files", run_job(target, dev, Spec::Upload { sources: vec![src.join("small")], dest: dest.clone() }, opts)?)?;
        let start = Instant::now();
        let small = transfer::find_by_path(&**dev, &[path.clone(), vec!["small".into()]].concat())?.unwrap();
        let listed = dev.list(&small.id)?.len();
        eprintln!("listed {listed} files in {:.3}s", start.elapsed().as_secs_f64());
        let big = transfer::find_by_path(&**dev, &[path.clone(), vec!["big.bin".into()]].concat())?.unwrap();
        let item = |e, name: &str| transfer::RemoteItem { entry: e, path: [path.clone(), vec![name.into()]].concat() };
        record("download large file", run_job(target, dev, Spec::Download { sources: vec![item(big, "big.bin")], dest: down.clone() }, opts)?)?;
        record("download small files", run_job(target, dev, Spec::Download { sources: vec![item(small, "small")], dest: down.clone() }, opts)?)?;
        eprintln!("verifying ...");
        let mut checked = 0;
        verify_tree(&src, &down, &mut checked)?;
        eprintln!("{checked} files match byte for byte");
        Ok(())
    })();

    eprintln!("cleaning up ...");
    let folder = dev.stat(&folder_id)?;
    if let Err(e) = dev.delete(&folder) {
        eprintln!("warning: could not remove '{tag}' from the device: {e:#}");
    }
    let _ = fs::remove_dir_all(&tmp);
    outcome?;

    println!("\n{:<28} {:>10} {:>9} {:>11}", "test", "size", "seconds", "MB/s");
    for (name, bytes, secs) in rows {
        println!("{name:<28} {:>10} {secs:>9.2} {:>11.1}", human(bytes), bytes as f64 / 1e6 / secs.max(0.001));
    }
    Ok(())
}

/// Push a tree of awkward files, pull it back, compare. Then run the same push again to
/// check that nothing is copied twice.
fn torture(target: &mut Target, dev: &mut Box<dyn Backend>, device_dir: &str, opts: Options) -> Result<()> {
    let tag = format!("droidcopy-torture-{}", std::process::id());
    let tmp = std::env::temp_dir().join(&tag);
    let root = tmp.join("up").join(&tag);
    let down = tmp.join("down");
    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let names = [
        "empty.txt",
        "spaces in name.txt",
        "ünïcödé €uro.txt",
        "日本語のファイル.txt",
        "emoji 😀 file.txt",
        "semi;colon,comma.txt",
        "apos'trophe.txt",
        "dollar $HOME.txt",
        "back`tick.txt",
        "percent %d.txt",
        "hash #1 & amp.txt",
        "brackets [1] (2) {3}.txt",
        ".hidden",
        "no_extension",
        "UPPER.TXT",
        "double..dots..txt",
        "very long name that goes on and on and on and on and on and on and on and on and on and on and on and on and on and on.bin",
        "1MB-exact.bin",
        "odd-size.bin",
    ];
    for (i, dir) in ["", "nested/one", "nested/one/two/three", "Ölçü klasörü"].iter().enumerate() {
        let d = root.join(dir);
        fs::create_dir_all(&d)?;
        for (j, n) in names.iter().enumerate() {
            let size = match *n {
                "empty.txt" => 0,
                "1MB-exact.bin" => 1024 * 1024,
                "odd-size.bin" => 1024 * 1024 + 7 + i as u64,
                _ => (j as u64 * 997 + i as u64 * 31) % 70_000,
            };
            write_random(&d.join(n), size, &mut rng)?;
        }
    }
    fs::create_dir_all(root.join("empty folder"))?;

    let dest = remote_dir(&**dev, device_dir)?;
    let (s, _) = run_job(target, dev, Spec::Upload { sources: vec![root.clone()], dest: dest.clone() }, opts)?;
    let pushed = s.copied_files;
    let mut path = dest.path.clone();
    path.push(tag.clone());
    let remote = transfer::find_by_path(&**dev, &path)?.ok_or_else(|| anyhow!("pushed folder missing"))?;
    let result = (|| -> Result<()> {
        if s.failed_files > 0 {
            bail!("{} files failed to upload", s.failed_files);
        }
        let item = transfer::RemoteItem { entry: remote.clone(), path: path.clone() };
        let (s2, _) = run_job(target, dev, Spec::Download { sources: vec![item], dest: down.clone() }, opts)?;
        if s2.failed_files > 0 {
            bail!("{} files failed to download", s2.failed_files);
        }
        let mut checked = 0;
        verify_tree(&root, &down.join(&tag), &mut checked)?;
        if !down.join(&tag).join("empty folder").is_dir() {
            bail!("the empty folder did not make the round trip");
        }
        eprintln!("round trip OK: {pushed} files up, {} down, {checked} identical", s2.copied_files);
        let (s3, _) = run_job(target, dev, Spec::Upload { sources: vec![root.clone()], dest: dest.clone() }, opts)?;
        if s3.copied_files != 0 || s3.skipped_files != pushed {
            bail!("second push copied {} and skipped {} (expected 0 and {pushed})", s3.copied_files, s3.skipped_files);
        }
        eprintln!("second push skipped all {pushed} files");
        let _ = dev.delete(&remote);
        Ok(())
    })();
    let _ = fs::remove_dir_all(&tmp);
    result?;
    println!("torture test passed");
    Ok(())
}

fn verify_tree(original: &Path, copy: &Path, checked: &mut u32) -> Result<()> {
    for item in fs::read_dir(original)? {
        let a = item?.path();
        let b = copy.join(a.file_name().unwrap());
        if a.is_dir() {
            verify_tree(&a, &b, checked)?;
        } else {
            if fs::read(&a)? != fs::read(&b).with_context(|| format!("missing {}", b.display()))? {
                bail!("content mismatch: {}", b.display());
            }
            *checked += 1;
        }
    }
    Ok(())
}

/// Fill a file with incompressible pseudo-random bytes (xorshift64).
fn write_random(path: &Path, size: u64, state: &mut u64) -> Result<()> {
    let mut file = fs::File::create(path)?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut left = size;
    while left > 0 {
        let n = left.min(buf.len() as u64) as usize;
        for chunk in buf[..n].chunks_mut(8) {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            let bytes = state.to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
        file.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}
