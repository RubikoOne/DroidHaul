//! Transfer engine tests against an in-memory device (see `fake/mod.rs`).

mod fake;

use std::fs;

use droidhaul::transfer::{Conflict, Job, Options, PART_SUFFIX, Phase, Spec};
use fake::{FakeDevice, Fault, STORAGE, TempDir, bytes, run};

const BIG: usize = 9 * 1024 * 1024; // above the engine's temporary-name threshold

fn opts(conflict: Conflict) -> Options {
    Options { conflict, verify: false, retries: 3, remove_source: false }
}

fn no_leftovers(names: &[String]) {
    let parts: Vec<_> = names.iter().filter(|n| n.ends_with(PART_SUFFIX)).collect();
    assert!(parts.is_empty(), "temporary files left behind: {parts:?}");
}

fn upload(dev: &FakeDevice, sources: Vec<std::path::PathBuf>, dest: &str, o: Options) -> droidhaul::transfer::Snapshot {
    let mut job = Job::new(1, Spec::Upload { sources, dest: dev.dir(dest) }, o);
    run(&mut job, dev)
}

fn download(dev: &FakeDevice, sources: &[&str], dest: &std::path::Path, o: Options) -> droidhaul::transfer::Snapshot {
    let sources = sources.iter().map(|p| dev.item(p)).collect();
    let mut job = Job::new(1, Spec::Download { sources, dest: dest.to_path_buf() }, o);
    run(&mut job, dev)
}

// ---------------------------------------------------------------------------
// Uploads

#[test]
fn upload_tree_lands_intact() {
    let dev = FakeDevice::new();
    dev.mkdirs(&format!("{STORAGE}/Download"));
    let pc = TempDir::new("up-tree");
    pc.write("Album/a.txt", b"hello");
    pc.write("Album/sub/b.bin", &bytes(100_000, 1));
    let big = pc.write("big.bin", &bytes(BIG, 2));
    let empty = pc.write("empty.txt", b"");

    let s = upload(&dev, vec![pc.path().join("Album"), big, empty], &format!("{STORAGE}/Download"), opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done, "{}", s.summary);
    assert_eq!((s.copied_files, s.failed_files, s.skipped_files), (4, 0, 0), "{:?}", s.problems);
    assert_eq!(s.total_bytes, 5 + 100_000 + BIG as u64);
    let d = format!("{STORAGE}/Download");
    assert_eq!(dev.read(&format!("{d}/Album/a.txt")).unwrap(), b"hello");
    assert_eq!(dev.read(&format!("{d}/Album/sub/b.bin")).unwrap(), bytes(100_000, 1));
    assert_eq!(dev.read(&format!("{d}/big.bin")).unwrap(), bytes(BIG, 2));
    assert_eq!(dev.read(&format!("{d}/empty.txt")).unwrap(), b"");
    no_leftovers(&dev.all_names());
}

#[test]
fn upload_merges_into_existing_folder() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/Music/Album/old.mp3"), b"old");
    let pc = TempDir::new("up-merge");
    pc.write("Album/new.mp3", b"new");

    let s = upload(&dev, vec![pc.path().join("Album")], &format!("{STORAGE}/Music"), opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done);
    assert_eq!(dev.names(&format!("{STORAGE}/Music/Album")), ["new.mp3", "old.mp3"]);
}

#[test]
fn upload_conflict_settings() {
    /// (setting, existing contents, expected names, expected contents of photo.jpg, skipped?)
    type Case = (Conflict, &'static [u8], &'static [&'static str], &'static [u8], bool);
    let cases: [Case; 6] = [
        (Conflict::SkipSameSize, b"OLDOLD", &["photo.jpg"], b"OLDOLD", true),
        (Conflict::SkipSameSize, b"OLD", &["photo.jpg"], b"NEWNEW", false),
        (Conflict::Skip, b"OLD", &["photo.jpg"], b"OLD", true),
        (Conflict::Replace, b"OLDOLD", &["photo.jpg"], b"NEWNEW", false),
        (Conflict::KeepBoth, b"OLDOLD", &["photo (2).jpg", "photo.jpg"], b"OLDOLD", false),
        (Conflict::KeepBoth, b"OLD", &["photo (2).jpg", "photo.jpg"], b"OLD", false),
    ];
    for (conflict, existing, names, contents, skipped) in cases {
        let dev = FakeDevice::new();
        let dir = format!("{STORAGE}/DCIM");
        dev.put_file(&format!("{dir}/photo.jpg"), existing);
        let pc = TempDir::new("up-conflict");
        let src = pc.write("photo.jpg", b"NEWNEW");

        let s = upload(&dev, vec![src], &dir, opts(conflict));

        assert_eq!(s.phase, Phase::Done, "{conflict:?}");
        assert_eq!(dev.names(&dir), names, "{conflict:?}");
        assert_eq!(dev.read(&format!("{dir}/photo.jpg")).unwrap(), contents, "{conflict:?}");
        assert_eq!(s.skipped_files, skipped as u64, "{conflict:?}");
        if conflict == Conflict::KeepBoth {
            assert_eq!(dev.read(&format!("{dir}/photo (2).jpg")).unwrap(), b"NEWNEW");
        }
    }
}

#[test]
fn failed_replacement_keeps_the_original() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Docs");
    dev.put_file(&format!("{dir}/report.pdf"), b"original");
    dev.queue_upload_faults([Fault::Error("I/O error".into())]);
    let pc = TempDir::new("up-keep");
    let src = pc.write("report.pdf", b"replacement");

    let s = upload(&dev, vec![src], &dir, Options { retries: 0, ..opts(Conflict::Replace) });

    assert_eq!(s.failed_files, 1);
    assert_eq!(dev.read(&format!("{dir}/report.pdf")).unwrap(), b"original");
    assert_eq!(dev.names(&dir), ["report.pdf"]);
}

#[test]
fn short_upload_is_caught_and_copied_again() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.queue_upload_faults([Fault::Truncate]);
    let pc = TempDir::new("up-short");
    let src = pc.write("video.mp4", &bytes(50_000, 3));

    let s = upload(&dev, vec![src], &dir, opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done);
    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert!(s.retries >= 1);
    assert_eq!(dev.read(&format!("{dir}/video.mp4")).unwrap(), bytes(50_000, 3));
    no_leftovers(&dev.all_names());
}

#[test]
fn short_upload_that_keeps_failing_is_reported() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.queue_upload_faults(std::iter::repeat_n(Fault::Truncate, 10));
    let pc = TempDir::new("up-short-fail");
    let src = pc.write("video.mp4", &bytes(50_000, 3));

    let s = upload(&dev, vec![src], &dir, Options { retries: 1, ..opts(Conflict::SkipSameSize) });

    assert_eq!(s.phase, Phase::Done);
    assert_eq!((s.copied_files, s.failed_files), (0, 1));
    assert!(s.summary.contains("FAILED"), "{}", s.summary);
}

#[test]
fn verify_catches_a_corrupted_upload() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.queue_upload_faults([Fault::Corrupt]);
    let pc = TempDir::new("up-verify");
    let src = pc.write("data.bin", &bytes(4096, 4));

    let s = upload(&dev, vec![src], &dir, Options { verify: true, ..opts(Conflict::SkipSameSize) });

    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert!(s.retries >= 1);
    assert_eq!(dev.read(&format!("{dir}/data.bin")).unwrap(), bytes(4096, 4));
}

#[test]
fn upload_resumes_after_disconnect() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    // Second file: half of it lands, then the cable comes out and all IDs change.
    dev.queue_upload_faults([Fault::None, Fault::Disconnect]);
    let pc = TempDir::new("up-disconnect");
    pc.write("set/1.jpg", &bytes(3000, 1));
    pc.write("set/2.jpg", &bytes(3000, 2));
    pc.write("set/3.jpg", &bytes(3000, 3));

    let s = upload(&dev, vec![pc.path().join("set")], &dir, opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done, "{}", s.summary);
    assert_eq!((s.copied_files, s.failed_files), (3, 0), "{:?}", s.problems);
    for i in 1..=3u8 {
        assert_eq!(dev.read(&format!("{dir}/set/{i}.jpg")).unwrap(), bytes(3000, i));
    }
    no_leftovers(&dev.all_names());
}

#[test]
fn big_upload_interrupted_never_leaves_a_partial_file_under_its_name() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.queue_upload_faults([Fault::Disconnect]);
    let pc = TempDir::new("up-big-disconnect");
    let src = pc.write("movie.mkv", &bytes(BIG, 5));

    let mut job = Job::new(1, Spec::Upload { sources: vec![src], dest: dev.dir(&dir) }, opts(Conflict::SkipSameSize));
    loop {
        match job.step(&dev) {
            droidhaul::transfer::Step::Continue => {}
            droidhaul::transfer::Step::Disconnected => break,
            droidhaul::transfer::Step::Finished => panic!("should have disconnected"),
        }
    }
    // Only the temporary name exists while unplugged.
    assert_eq!(dev.names(&dir), [format!("movie.mkv{PART_SUFFIX}")]);

    dev.reconnect();
    job.reconnected();
    let s = run(&mut job, &dev);
    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert_eq!(dev.names(&dir), ["movie.mkv"]);
    assert_eq!(dev.read(&format!("{dir}/movie.mkv")).unwrap(), bytes(BIG, 5));
}

#[test]
fn device_that_cannot_rename_still_gets_big_files() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.set_can_rename(false);
    let pc = TempDir::new("up-norename");
    let src = pc.write("big.iso", &bytes(BIG, 6));

    let s = upload(&dev, vec![src], &dir, opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert_eq!(dev.names(&dir), ["big.iso"]);
    assert_eq!(dev.read(&format!("{dir}/big.iso")).unwrap(), bytes(BIG, 6));
}

#[test]
fn not_enough_space_stops_before_copying() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.set_free(10);
    let pc = TempDir::new("up-space");
    let src = pc.write("big.bin", &bytes(100, 7));

    let s = upload(&dev, vec![src], &dir, opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Stopped);
    assert!(s.summary.contains("not enough space"), "{}", s.summary);
    assert!(dev.names(&dir).is_empty());
}

#[test]
fn device_filling_up_fails_the_rest_at_once() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.queue_upload_faults([Fault::None, Fault::Error("No space left on device".into())]);
    let pc = TempDir::new("up-full");
    pc.write("f/1", b"a");
    pc.write("f/2", b"b");
    pc.write("f/3", b"c");

    let s = upload(&dev, vec![pc.path().join("f")], &dir, opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (1, 2));
    assert_eq!(s.retries, 0, "a full device should not be retried");
    assert!(s.problems.iter().any(|p| p.message.contains("device is full")));
}

#[test]
fn small_files_go_up_in_batches() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    dev.set_batch(16);
    let pc = TempDir::new("up-batch");
    for i in 0..40 {
        pc.write(&format!("many/{i:02}.txt"), &bytes(100 + i, i as u8));
    }

    let s = upload(&dev, vec![pc.path().join("many")], &dir, opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (40, 0));
    assert!(dev.batch_calls() >= 3, "batches used: {}", dev.batch_calls());
    for i in 0..40 {
        assert_eq!(dev.read(&format!("{dir}/many/{i:02}.txt")).unwrap(), bytes(100 + i, i as u8));
    }
}

// ---------------------------------------------------------------------------
// Downloads

#[test]
fn download_tree_round_trip() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/DCIM/Camera/a.jpg"), &bytes(20_000, 1));
    dev.put_file(&format!("{STORAGE}/DCIM/Camera/b.jpg"), &bytes(BIG, 2));
    dev.mkdirs(&format!("{STORAGE}/DCIM/Empty"));
    let pc = TempDir::new("down-tree");

    let s = download(&dev, &[&format!("{STORAGE}/DCIM")], pc.path(), opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done, "{}", s.summary);
    assert_eq!((s.copied_files, s.failed_files), (2, 0));
    assert_eq!(fs::read(pc.path().join("DCIM/Camera/a.jpg")).unwrap(), bytes(20_000, 1));
    assert_eq!(fs::read(pc.path().join("DCIM/Camera/b.jpg")).unwrap(), bytes(BIG, 2));
    assert!(pc.path().join("DCIM/Empty").is_dir());
    no_leftovers(&pc.all_names());
}

#[test]
fn download_makes_names_windows_can_store() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Notes");
    dev.put_file(&format!("{dir}/a:b?.txt"), b"1");
    dev.put_file(&format!("{dir}/CON.txt"), b"2");
    dev.put_file(&format!("{dir}/trailing. "), b"3");
    let pc = TempDir::new("down-names");

    let s = download(&dev, &[&dir], pc.path(), opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (3, 0), "{:?}", s.problems);
    let notes = pc.path().join("Notes");
    assert_eq!(fs::read(notes.join("a_b_.txt")).unwrap(), b"1");
    assert_eq!(fs::read(notes.join("_CON.txt")).unwrap(), b"2");
    assert_eq!(fs::read(notes.join("trailing")).unwrap(), b"3");
}

#[test]
fn download_conflict_settings() {
    let dev = FakeDevice::new();
    let file = format!("{STORAGE}/doc.txt");
    dev.put_file(&file, b"device");

    for (conflict, expect, extra) in [
        (Conflict::Skip, &b"local!"[..], None),
        (Conflict::SkipSameSize, &b"local!"[..], None),
        (Conflict::Replace, &b"device"[..], None),
        (Conflict::KeepBoth, &b"local!"[..], Some("doc (2).txt")),
    ] {
        let pc = TempDir::new("down-conflict");
        pc.write("doc.txt", b"local!");
        let s = download(&dev, &[&file], pc.path(), opts(conflict));
        assert_eq!(s.phase, Phase::Done, "{conflict:?}");
        assert_eq!(fs::read(pc.path().join("doc.txt")).unwrap(), expect, "{conflict:?}");
        if let Some(extra) = extra {
            assert_eq!(fs::read(pc.path().join(extra)).unwrap(), b"device");
        }
    }
}

#[test]
fn download_resumes_after_disconnect() {
    let dev = FakeDevice::new();
    for i in 1..=3u8 {
        dev.put_file(&format!("{STORAGE}/Music/{i}.mp3"), &bytes(5000, i));
    }
    dev.queue_download_faults([Fault::None, Fault::Disconnect]);
    let pc = TempDir::new("down-disconnect");

    let s = download(&dev, &[&format!("{STORAGE}/Music")], pc.path(), opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (3, 0), "{:?}", s.problems);
    for i in 1..=3u8 {
        assert_eq!(fs::read(pc.path().join(format!("Music/{i}.mp3"))).unwrap(), bytes(5000, i));
    }
    no_leftovers(&pc.all_names());
}

#[test]
fn short_download_is_retried_and_never_left_behind() {
    let dev = FakeDevice::new();
    let file = format!("{STORAGE}/clip.mp4");
    dev.put_file(&file, &bytes(10_000, 9));
    dev.queue_download_faults([Fault::Truncate]);
    let pc = TempDir::new("down-short");

    let s = download(&dev, &[&file], pc.path(), opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (1, 0));
    assert!(s.retries >= 1);
    assert_eq!(fs::read(pc.path().join("clip.mp4")).unwrap(), bytes(10_000, 9));
    no_leftovers(&pc.all_names());
}

#[test]
fn verify_catches_a_corrupted_download() {
    let dev = FakeDevice::new();
    let file = format!("{STORAGE}/clip.mp4");
    dev.put_file(&file, &bytes(10_000, 9));
    // The first read is corrupted; the verification read-back then disagrees.
    dev.queue_download_faults([Fault::Corrupt]);
    let pc = TempDir::new("down-verify");

    let s = download(&dev, &[&file], pc.path(), Options { verify: true, ..opts(Conflict::SkipSameSize) });

    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert!(s.retries >= 1);
    assert_eq!(fs::read(pc.path().join("clip.mp4")).unwrap(), bytes(10_000, 9));
}

#[test]
fn small_files_come_down_in_batches() {
    let dev = FakeDevice::new();
    dev.set_batch(16);
    for i in 0..40usize {
        dev.put_file(&format!("{STORAGE}/many/{i:02}.txt"), &bytes(50 + i, i as u8));
    }
    let pc = TempDir::new("down-batch");

    let s = download(&dev, &[&format!("{STORAGE}/many")], pc.path(), opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (40, 0));
    assert!(dev.batch_calls() >= 3);
    for i in 0..40usize {
        assert_eq!(fs::read(pc.path().join(format!("many/{i:02}.txt"))).unwrap(), bytes(50 + i, i as u8));
    }
}

// ---------------------------------------------------------------------------
// Delete and cancel

#[test]
fn delete_removes_items_and_skips_ones_already_gone() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/Old/a.txt"), b"a");
    dev.put_file(&format!("{STORAGE}/b.txt"), b"b");
    dev.put_file(&format!("{STORAGE}/keep.txt"), b"k");
    let old = dev.item(&format!("{STORAGE}/Old"));
    let b = dev.item(&format!("{STORAGE}/b.txt"));
    // Gone before the job runs.
    let gone = dev.item(&format!("{STORAGE}/keep.txt"));
    let mut gone = gone;
    gone.path = vec![STORAGE.into(), "nothing-here.txt".into()];
    gone.entry.id = "99:999".into();

    let mut job = Job::new(1, Spec::Delete { targets: vec![old, b, gone] }, opts(Conflict::SkipSameSize));
    let s = run(&mut job, &dev);

    assert_eq!(s.phase, Phase::Done);
    assert_eq!((s.copied_files, s.skipped_files), (2, 1));
    assert_eq!(dev.names(STORAGE), ["keep.txt"]);
    assert!(s.summary.starts_with("2 items deleted"), "{}", s.summary);
}

#[test]
fn cancel_stops_the_job() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.mkdirs(&dir);
    let pc = TempDir::new("cancel");
    for i in 0..5 {
        pc.write(&format!("f/{i}"), b"x");
    }
    let mut job = Job::new(1, Spec::Upload { sources: vec![pc.path().join("f")], dest: dev.dir(&dir) }, opts(Conflict::SkipSameSize));
    while job.snapshot().copied_files < 2 {
        job.step(&dev);
    }
    job.control.cancel();
    let s = run(&mut job, &dev);

    assert_eq!(s.phase, Phase::Cancelled);
    assert!(s.summary.starts_with("Cancelled"), "{}", s.summary);
    assert!(dev.names(&format!("{dir}/f")).len() < 5);
}

// ---------------------------------------------------------------------------
// Moves: originals go only once their copy is confirmed

fn moving(conflict: Conflict) -> Options {
    Options { remove_source: true, ..opts(conflict) }
}

static NEXT_JOB: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(100);

/// Runs a copy or move within the device. Returns its result and its job ID.
fn within_job(dev: &FakeDevice, sources: &[&str], dest: &str, o: Options) -> (droidhaul::transfer::Snapshot, u64) {
    let id = NEXT_JOB.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let sources = sources.iter().map(|p| dev.item(p)).collect();
    let mut job = Job::new(id, Spec::Within { sources, dest: dev.dir(dest) }, o);
    (run(&mut job, dev), id)
}

fn within(dev: &FakeDevice, sources: &[&str], dest: &str, o: Options) -> droidhaul::transfer::Snapshot {
    within_job(dev, sources, dest, o).0
}

/// The temporary folder a relaying job uses is gone once it ends.
fn relay_folder_gone(job: u64) -> bool {
    !std::env::temp_dir().join("droidhaul-relay").join(format!("{}-{job}", std::process::id())).exists()
}

#[test]
fn move_to_pc_removes_device_originals_and_empty_folders() {
    let dev = FakeDevice::new();
    let album = format!("{STORAGE}/DCIM/Album");
    dev.put_file(&format!("{album}/a.jpg"), &bytes(5000, 1));
    dev.put_file(&format!("{album}/sub/b.jpg"), &bytes(7000, 2));
    let pc = TempDir::new("move-down");

    let s = download(&dev, &[&album], pc.path(), moving(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done, "{}", s.summary);
    assert_eq!((s.copied_files, s.failed_files, s.kept_originals), (2, 0, 0), "{:?}", s.problems);
    assert!(s.summary.contains("moved"), "{}", s.summary);
    assert_eq!(fs::read(pc.path().join("Album/sub/b.jpg")).unwrap(), bytes(7000, 2));
    assert!(!dev.exists(&album), "the emptied folder should be gone");
    assert!(dev.exists(&format!("{STORAGE}/DCIM")));
}

#[test]
fn move_to_pc_keeps_originals_that_did_not_copy() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.put_file(&format!("{dir}/one.bin"), &bytes(1000, 1));
    dev.put_file(&format!("{dir}/two.bin"), &bytes(1000, 2));
    dev.queue_download_faults([Fault::Error("read error".into())]);
    let pc = TempDir::new("move-down-fail");

    let o = Options { retries: 0, ..moving(Conflict::SkipSameSize) };
    let s = download(&dev, &[&format!("{dir}/one.bin"), &format!("{dir}/two.bin")], pc.path(), o);

    assert_eq!((s.copied_files, s.failed_files), (1, 1), "{:?}", s.problems);
    assert!(dev.exists(&format!("{dir}/one.bin")), "a file that failed must stay");
    assert!(!dev.exists(&format!("{dir}/two.bin")));
}

#[test]
fn move_to_pc_removes_originals_already_there() {
    let dev = FakeDevice::new();
    let file = format!("{STORAGE}/Download/same.bin");
    dev.put_file(&file, &bytes(3000, 4));
    let pc = TempDir::new("move-down-same");
    pc.write("same.bin", &bytes(3000, 4));

    let s = download(&dev, &[&file], pc.path(), moving(Conflict::SkipSameSize));

    assert_eq!(s.skipped_files, 1, "{:?}", s.problems);
    assert!(!dev.exists(&file), "an identical copy is already on the PC, so the original goes");
}

#[test]
fn move_keeps_an_original_when_a_different_file_of_the_same_size_is_there() {
    let dev = FakeDevice::new();
    let file = format!("{STORAGE}/Download/photo.jpg");
    dev.put_file(&file, &bytes(3000, 4));
    let pc = TempDir::new("move-down-clash");
    pc.write("photo.jpg", &bytes(3000, 9));

    let s = download(&dev, &[&file], pc.path(), moving(Conflict::SkipSameSize));

    assert_eq!(s.skipped_files, 1, "{:?}", s.problems);
    assert!(dev.exists(&file), "the contents differ, so the original must stay");
    assert_eq!(fs::read(pc.path().join("photo.jpg")).unwrap(), bytes(3000, 9), "the PC file is untouched");
}

#[test]
fn move_up_keeps_an_original_when_a_different_file_of_the_same_size_is_there() {
    let dev = FakeDevice::new();
    let dest = format!("{STORAGE}/Download");
    dev.put_file(&format!("{dest}/a.bin"), &bytes(2000, 1));
    dev.put_file(&format!("{dest}/b.bin"), &bytes(2000, 2));
    let pc = TempDir::new("move-up-clash");
    let same = pc.write("a.bin", &bytes(2000, 1));
    let different = pc.write("b.bin", &bytes(2000, 7));

    let s = upload(&dev, vec![same.clone(), different.clone()], &dest, moving(Conflict::SkipSameSize));

    assert_eq!(s.skipped_files, 2, "{:?}", s.problems);
    assert!(!same.exists(), "identical on the device, so the original goes");
    assert!(different.exists(), "the contents differ, so the original must stay");
}

#[test]
fn move_to_device_removes_pc_originals() {
    let dev = FakeDevice::new();
    let dest = format!("{STORAGE}/Download");
    dev.mkdirs(&dest);
    let pc = TempDir::new("move-up");
    pc.write("Trip/a.txt", b"hello");
    pc.write("Trip/deep/b.bin", &bytes(50_000, 3));

    let s = upload(&dev, vec![pc.path().join("Trip")], &dest, moving(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done, "{}", s.summary);
    assert_eq!((s.copied_files, s.failed_files, s.kept_originals), (2, 0, 0), "{:?}", s.problems);
    assert_eq!(dev.read(&format!("{dest}/Trip/deep/b.bin")).unwrap(), bytes(50_000, 3));
    assert!(!pc.path().join("Trip").exists(), "left behind: {:?}", pc.all_names());
}

#[test]
fn move_to_device_keeps_a_file_whose_copy_never_checked_out() {
    let dev = FakeDevice::new();
    let dest = format!("{STORAGE}/Download");
    dev.mkdirs(&dest);
    let pc = TempDir::new("move-up-bad");
    let bad = pc.write("bad.bin", &bytes(40_000, 5));
    let good = pc.write("good.bin", &bytes(40_000, 6));
    // Every attempt at bad.bin is stored short.
    dev.queue_upload_faults([Fault::Truncate, Fault::None, Fault::Truncate, Fault::Truncate]);

    let s = upload(&dev, vec![bad.clone(), good.clone()], &dest, Options { retries: 1, ..moving(Conflict::SkipSameSize) });

    assert_eq!(s.failed_files, 1, "{:?}", s.problems);
    assert!(bad.exists(), "the original of a failed copy must stay");
    assert!(!good.exists());
}

// ---------------------------------------------------------------------------
// Copying and moving within the device

#[test]
fn copy_within_uses_the_device_and_checks_the_result() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/Music/Album/01.flac"), &bytes(20_000, 1));
    dev.put_file(&format!("{STORAGE}/Music/Album/cd2/02.flac"), &bytes(30_000, 2));
    dev.mkdirs(&format!("{STORAGE}/Backup"));

    let s = within(&dev, &[&format!("{STORAGE}/Music/Album")], &format!("{STORAGE}/Backup"), opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done, "{}", s.summary);
    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert!(dev.native_calls() > 0);
    assert_eq!(dev.read(&format!("{STORAGE}/Backup/Album/cd2/02.flac")).unwrap(), bytes(30_000, 2));
    assert!(dev.exists(&format!("{STORAGE}/Music/Album/01.flac")), "a copy leaves the original");
}

#[test]
fn move_within_uses_the_device() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/Download/a.pdf"), &bytes(9000, 1));
    dev.mkdirs(&format!("{STORAGE}/Documents"));

    let s = within(&dev, &[&format!("{STORAGE}/Download/a.pdf")], &format!("{STORAGE}/Documents"), moving(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert!(s.summary.contains("1 item moved"), "{}", s.summary);
    assert!(!dev.exists(&format!("{STORAGE}/Download/a.pdf")));
    assert_eq!(dev.read(&format!("{STORAGE}/Documents/a.pdf")).unwrap(), bytes(9000, 1));
}

#[test]
fn copy_within_relays_through_the_pc_when_the_device_cannot() {
    let dev = FakeDevice::new();
    dev.set_native(false);
    dev.put_file(&format!("{STORAGE}/Music/Album/01.flac"), &bytes(20_000, 1));
    dev.put_file(&format!("{STORAGE}/Music/Album/cd2/02.flac"), &bytes(BIG, 2));
    dev.mkdirs(&format!("{STORAGE}/Backup"));

    let (s, job) = within_job(&dev, &[&format!("{STORAGE}/Music/Album")], &format!("{STORAGE}/Backup"), opts(Conflict::SkipSameSize));

    assert_eq!(s.phase, Phase::Done, "{}", s.summary);
    assert_eq!((s.copied_files, s.failed_files), (2, 0), "{:?}", s.problems);
    assert_eq!(dev.read(&format!("{STORAGE}/Backup/Album/01.flac")).unwrap(), bytes(20_000, 1));
    assert_eq!(dev.read(&format!("{STORAGE}/Backup/Album/cd2/02.flac")).unwrap(), bytes(BIG, 2));
    assert!(dev.exists(&format!("{STORAGE}/Music/Album/cd2/02.flac")));
    assert!((s.fraction() - 1.0).abs() < 1e-6, "progress ends full: {}", s.fraction());
    assert!(relay_folder_gone(job));
    no_leftovers(&dev.all_names());
}

#[test]
fn move_within_relays_and_removes_the_originals() {
    let dev = FakeDevice::new();
    dev.set_native(false);
    dev.put_file(&format!("{STORAGE}/DCIM/Trip/a.jpg"), &bytes(4000, 1));
    dev.put_file(&format!("{STORAGE}/DCIM/Trip/b.jpg"), &bytes(5000, 2));
    dev.mkdirs(&format!("{STORAGE}/Pictures"));

    let (s, job) = within_job(&dev, &[&format!("{STORAGE}/DCIM/Trip")], &format!("{STORAGE}/Pictures"), moving(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files, s.kept_originals), (2, 0, 0), "{:?}", s.problems);
    assert!(!dev.exists(&format!("{STORAGE}/DCIM/Trip")));
    assert_eq!(dev.read(&format!("{STORAGE}/Pictures/Trip/b.jpg")).unwrap(), bytes(5000, 2));
    assert!(relay_folder_gone(job));
}

#[test]
fn moving_into_an_existing_folder_merges() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/A/Photos/new.jpg"), &bytes(1000, 1));
    dev.put_file(&format!("{STORAGE}/A/Photos/same.jpg"), &bytes(2000, 2));
    dev.put_file(&format!("{STORAGE}/B/Photos/same.jpg"), &bytes(2000, 2));
    dev.put_file(&format!("{STORAGE}/B/Photos/old.jpg"), &bytes(3000, 3));

    let s = within(&dev, &[&format!("{STORAGE}/A/Photos")], &format!("{STORAGE}/B"), moving(Conflict::SkipSameSize));

    assert_eq!(s.failed_files, 0, "{:?}", s.problems);
    let mut names = dev.names(&format!("{STORAGE}/B/Photos"));
    names.sort();
    assert_eq!(names, ["new.jpg", "old.jpg", "same.jpg"]);
    assert!(!dev.exists(&format!("{STORAGE}/A/Photos")), "everything was moved or already there");
}

#[test]
fn copying_next_to_the_original_picks_a_new_name() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/Download");
    dev.put_file(&format!("{dir}/a.txt"), b"abc");

    let s = within(&dev, &[&format!("{dir}/a.txt")], &dir, opts(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    let mut names = dev.names(&dir);
    names.sort();
    assert_eq!(names, ["a (2).txt", "a.txt"]);
}

#[test]
fn a_folder_cannot_move_into_itself() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/A/sub/x.txt"), b"x");

    let s = within(&dev, &[&format!("{STORAGE}/A")], &format!("{STORAGE}/A/sub"), moving(Conflict::SkipSameSize));

    assert_eq!(s.failed_files, 1);
    assert!(dev.exists(&format!("{STORAGE}/A/sub/x.txt")));
}

#[test]
fn replacing_within_never_loses_the_old_file_and_leaves_nothing_behind() {
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/A/f.bin"), &bytes(800, 1));
    dev.put_file(&format!("{STORAGE}/B/f.bin"), &bytes(600, 2));

    let s = within(&dev, &[&format!("{STORAGE}/A/f.bin")], &format!("{STORAGE}/B"), opts(Conflict::Replace));

    assert_eq!((s.copied_files, s.failed_files), (1, 0), "{:?}", s.problems);
    assert_eq!(dev.names(&format!("{STORAGE}/B")), ["f.bin"]);
    assert_eq!(dev.read(&format!("{STORAGE}/B/f.bin")).unwrap(), bytes(800, 1));
}

#[test]
fn move_survives_a_disconnect() {
    let dev = FakeDevice::new();
    let dir = format!("{STORAGE}/DCIM/Camera");
    for i in 0..4u8 {
        dev.put_file(&format!("{dir}/p{i}.jpg"), &bytes(BIG, i));
    }
    dev.queue_download_faults([Fault::None, Fault::Disconnect]);
    let pc = TempDir::new("move-disconnect");

    let s = download(&dev, &[&dir], pc.path(), moving(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files, s.kept_originals), (4, 0, 0), "{:?}", s.problems);
    for i in 0..4u8 {
        assert_eq!(fs::read(pc.path().join(format!("Camera/p{i}.jpg"))).unwrap(), bytes(BIG, i));
    }
    assert!(!dev.exists(&dir));
    let parts: Vec<_> = pc.all_names().into_iter().filter(|n| n.ends_with(PART_SUFFIX)).collect();
    assert!(parts.is_empty(), "{parts:?}");
}

#[test]
fn relay_survives_a_disconnect() {
    let dev = FakeDevice::new();
    dev.set_native(false);
    dev.put_file(&format!("{STORAGE}/A/Trip/a.bin"), &bytes(BIG, 1));
    dev.put_file(&format!("{STORAGE}/A/Trip/b.bin"), &bytes(BIG, 2));
    dev.mkdirs(&format!("{STORAGE}/B"));
    dev.queue_upload_faults([Fault::Disconnect]);

    let (s, job) = within_job(&dev, &[&format!("{STORAGE}/A/Trip")], &format!("{STORAGE}/B"), moving(Conflict::SkipSameSize));

    assert_eq!((s.copied_files, s.failed_files, s.kept_originals), (2, 0, 0), "{:?}", s.problems);
    assert_eq!(dev.read(&format!("{STORAGE}/B/Trip/a.bin")).unwrap(), bytes(BIG, 1));
    assert_eq!(dev.read(&format!("{STORAGE}/B/Trip/b.bin")).unwrap(), bytes(BIG, 2));
    assert!(!dev.exists(&format!("{STORAGE}/A/Trip")));
    assert!(relay_folder_gone(job));
    no_leftovers(&dev.all_names());
}

// ---------------------------------------------------------------------------
// Backups: only files earlier runs haven't copied

fn by_path(path: &str) -> droidhaul::transfer::RemoteItem {
    let names: Vec<String> = path.split('/').map(String::from).collect();
    let entry = droidhaul::backend::Entry { id: String::new(), name: names.last().unwrap().clone(), is_dir: true, size: 0, modified: None };
    droidhaul::transfer::RemoteItem { entry, path: names }
}

fn backup(dev: &FakeDevice, folder: &str, dest: &std::path::Path, known: &std::collections::HashSet<String>) -> droidhaul::transfer::Snapshot {
    let mut job = Job::new(1, Spec::Download { sources: vec![by_path(folder)], dest: dest.to_path_buf() }, opts(Conflict::SkipSameSize));
    job.backup(known.clone());
    run(&mut job, dev)
}

#[test]
fn backups_copy_only_what_earlier_runs_did_not() {
    let dev = FakeDevice::new();
    let camera = format!("{STORAGE}/DCIM/Camera");
    dev.put_file(&format!("{camera}/a.jpg"), &bytes(1000, 1));
    dev.put_file(&format!("{camera}/b.jpg"), &bytes(2000, 2));
    let pc = TempDir::new("backup");
    let mut known = std::collections::HashSet::new();

    let first = backup(&dev, &camera, pc.path(), &known);
    assert_eq!((first.copied_files, first.failed_files), (2, 0), "{:?}", first.problems);
    assert_eq!(first.confirmed, vec![("Camera/a.jpg".to_string(), 1000), ("Camera/b.jpg".to_string(), 2000)]);
    for (shown, size) in &first.confirmed {
        known.insert(droidhaul::transfer::known_key(shown, *size));
    }

    // The user sorts a.jpg into another folder; the phone takes a new photo.
    fs::remove_file(pc.path().join("Camera/a.jpg")).unwrap();
    dev.put_file(&format!("{camera}/c.jpg"), &bytes(3000, 3));
    let second = backup(&dev, &camera, pc.path(), &known);

    assert_eq!((second.copied_files, second.known_skipped), (1, 2), "{}", second.summary);
    assert!(second.summary.contains("2 backed up before"), "{}", second.summary);
    assert_eq!(second.confirmed, vec![("Camera/c.jpg".to_string(), 3000)]);
    assert!(!pc.path().join("Camera/a.jpg").exists(), "a file backed up before isn't copied again");
    assert_eq!(fs::read(pc.path().join("Camera/c.jpg")).unwrap(), bytes(3000, 3));
}

#[test]
fn a_backup_of_a_missing_folder_says_so() {
    let dev = FakeDevice::new();
    let pc = TempDir::new("backup-missing");
    let s = backup(&dev, &format!("{STORAGE}/DCIM/Camera"), pc.path(), &Default::default());
    assert_eq!(s.phase, Phase::Stopped);
    assert!(s.summary.contains("isn't on the device"), "{}", s.summary);
}

#[test]
fn paths_saved_under_the_other_modes_storage_name_still_resolve() {
    // Samsung phones call the storage "Internal storage" over MTP and
    // "Internal shared storage" over ADB; pins and backups keep the name they were made with.
    let dev = FakeDevice::new();
    dev.put_file(&format!("{STORAGE}/DCIM/a.jpg"), &bytes(10, 1));
    let names = |p: &str| p.split('/').map(String::from).collect::<Vec<_>>();
    let found = droidhaul::transfer::find_by_path(&dev, &names("Internal storage/DCIM/a.jpg")).unwrap();
    assert_eq!(found.map(|e| e.name), Some("a.jpg".to_string()));
    // A first name that isn't a storage's is not taken as one.
    assert!(droidhaul::transfer::find_by_path(&dev, &names("Elsewhere/DCIM/a.jpg")).unwrap().is_none());
    assert!(droidhaul::transfer::find_by_path(&dev, &names("Internal storage/DCIM/b.jpg")).unwrap().is_none());
}
