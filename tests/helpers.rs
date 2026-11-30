//! Small pure helpers shared by the CLI and the window.

use droidhaul::transfer::{Conflict, Phase, Snapshot, local_name, numbered, unique_name};
use droidhaul::{human_duration, human_size};

#[test]
fn numbered_names() {
    assert_eq!(numbered("photo.jpg", 2), "photo (2).jpg");
    assert_eq!(numbered("archive.tar.gz", 3), "archive.tar (3).gz");
    assert_eq!(numbered("README", 2), "README (2)");
    assert_eq!(numbered(".hidden", 2), ".hidden (2)");
}

#[test]
fn unique_names_skip_taken_ones() {
    let taken = ["a.txt", "a (2).txt"];
    assert_eq!(unique_name("a.txt", |n| taken.contains(&n)), "a (3).txt");
    assert_eq!(unique_name("b.txt", |n| taken.contains(&n)), "b.txt");
}

#[test]
fn local_names_are_valid_on_windows() {
    assert_eq!(local_name("normal.txt"), "normal.txt");
    assert_eq!(local_name("what?.txt"), "what_.txt");
    assert_eq!(local_name("a<b>c:d\"e|f*g"), "a_b_c_d_e_f_g");
    assert_eq!(local_name("tab\there"), "tab_here");
    assert_eq!(local_name("dots..."), "dots");
    assert_eq!(local_name("..."), "_");
    assert_eq!(local_name("CON"), "_CON");
    assert_eq!(local_name("nul.txt"), "_nul.txt");
    assert_eq!(local_name("COM1.log"), "_COM1.log");
    assert_eq!(local_name("COMPUTER.txt"), "COMPUTER.txt");
    assert_eq!(local_name("日本語.txt"), "日本語.txt");
}

#[test]
fn conflict_keys_round_trip() {
    for c in Conflict::ALL {
        assert_eq!(Conflict::from_key(c.key()), Some(c));
    }
    assert_eq!(Conflict::from_key("nonsense"), None);
}

#[test]
fn sizes_and_durations_read_well() {
    assert_eq!(human_size(0), "0 B");
    assert_eq!(human_size(1023), "1023 B");
    assert_eq!(human_size(1536), "1.5 KB");
    assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0 GB");
    assert_eq!(human_duration(9.0), "0:09");
    assert_eq!(human_duration(309.4), "5:09");
    assert_eq!(human_duration(3909.0), "1:05:09");
    assert_eq!(human_duration(-3.0), "0:00");
}

#[test]
fn progress_fraction_and_eta() {
    let mut s = Snapshot { total_bytes: 1000, processed_bytes: 250, current_done: 250, ..Default::default() };
    assert_eq!(s.fraction(), 0.5);
    assert_eq!(s.eta(), None, "no ETA until copying at a known rate");
    s.phase = Phase::Copying;
    s.rate = 100.0;
    assert_eq!(s.eta(), Some(5.0));

    let empty_done = Snapshot { phase: Phase::Done, ..Default::default() };
    assert_eq!(empty_done.fraction(), 1.0);
}
