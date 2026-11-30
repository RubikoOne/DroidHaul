//! Transfer engine tests against an in-memory device (see `fake/mod.rs`).

mod fake;

use std::fs;

use droidhaul::transfer::{Conflict, Job, Options, PART_SUFFIX, Phase, Spec};
use fake::{FakeDevice, Fault, STORAGE, TempDir, bytes, run};

const BIG: usize = 9 * 1024 * 1024; // above the engine's temporary-name threshold

fn opts(conflict: Conflict) -> Options {
    Options { conflict, verify: false, retries: 3 }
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
