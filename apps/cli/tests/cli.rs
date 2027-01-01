//! End-to-end tests driving the compiled `virtualburn` binary.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "virtualburn-cli-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_virtualburn"))
        .args(args)
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn presets_lists_media_and_capacities() {
    let output = run(&["presets"]);
    assert!(output.status.success());
    let text = stdout(&output);
    for expected in ["cd-r", "cd-700", "360000", "dvd+r", "dvd+r-sl", "2295104"] {
        assert!(
            text.contains(expected),
            "presets output missing {expected}:\n{text}"
        );
    }
}

#[test]
fn help_for_each_command() {
    for args in [
        vec!["--help"],
        vec!["presets", "--help"],
        vec!["create", "--help"],
        vec!["estimate", "--help"],
        vec!["emulate", "--help"],
    ] {
        let output = run(&args);
        assert!(output.status.success(), "{args:?} failed");
        assert!(stdout(&output).contains("virtualburn"));
    }
    let output = run(&["frobnicate"]);
    assert!(!output.status.success());
}

#[test]
fn create_and_estimate_from_directory() {
    let dir = TempDir::new();
    let source = dir.0.join("source");
    std::fs::create_dir_all(source.join("nested/deep")).unwrap();
    std::fs::create_dir_all(source.join("empty-dir")).unwrap();
    std::fs::write(source.join("readme.txt"), b"hello").unwrap();
    std::fs::write(source.join("nested/deep/data.bin"), vec![1u8; 5000]).unwrap();
    std::fs::write(source.join("empty file.txt"), b"").unwrap();

    let iso = dir.0.join("disc.iso");
    let output = run(&[
        "create",
        "--input",
        source.to_str().unwrap(),
        "--output",
        iso.to_str().unwrap(),
        "--media",
        "cd-r",
        "--preset",
        "cd-700",
        "--label",
        "CLI TEST",
    ]);
    assert!(
        output.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let size = std::fs::metadata(&iso).unwrap().len();
    assert!(size > 0 && size % 2048 == 0);
    let bytes = std::fs::read(&iso).unwrap();
    assert_eq!(&bytes[16 * 2048 + 1..16 * 2048 + 6], b"CD001");
    assert!(stdout(&output).contains("Created"));

    let output = run(&[
        "estimate",
        "--input",
        source.to_str().unwrap(),
        "--media",
        "dvd+r",
    ]);
    assert!(output.status.success());
    let text = stdout(&output);
    assert!(text.contains("Fits:          yes"), "{text}");

    // Re-creating over an existing output refuses without --force.
    let output = run(&[
        "create",
        "--input",
        source.to_str().unwrap(),
        "--output",
        iso.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--force"));
    let output = run(&[
        "create",
        "--input",
        source.to_str().unwrap(),
        "--output",
        iso.to_str().unwrap(),
        "--force",
    ]);
    assert!(output.status.success());

    // A tiny custom capacity does not fit and exits non-zero.
    let output = run(&[
        "estimate",
        "--input",
        source.to_str().unwrap(),
        "--capacity-sectors",
        "25",
    ]);
    assert!(!output.status.success());
    assert!(stdout(&output).contains("Fits:          no"));
}

#[test]
fn create_rejects_bad_options() {
    let dir = TempDir::new();
    let file = dir.0.join("a.txt");
    std::fs::write(&file, b"a").unwrap();
    let iso = dir.0.join("disc.iso");

    // Unknown media.
    let output = run(&[
        "create",
        "--input",
        file.to_str().unwrap(),
        "--output",
        iso.to_str().unwrap(),
        "--media",
        "bluray",
    ]);
    assert!(!output.status.success());
    assert!(!iso.exists());

    // Preset from the wrong family.
    let output = run(&[
        "create",
        "--input",
        file.to_str().unwrap(),
        "--output",
        iso.to_str().unwrap(),
        "--media",
        "cd-r",
        "--preset",
        "dvd-r-sl",
    ]);
    assert!(!output.status.success());
    assert!(!iso.exists());

    // Missing input.
    let output = run(&[
        "create",
        "--input",
        dir.0.join("missing").to_str().unwrap(),
        "--output",
        iso.to_str().unwrap(),
    ]);
    assert!(!output.status.success());
    assert!(!iso.exists());
}

#[test]
fn emulate_scripted_burn_session() {
    let dir = TempDir::new();
    let backing = dir.0.join("demo.vb");
    let backing_arg = backing.to_string_lossy().into_owned();
    let output = run(&[
        "emulate",
        "--output",
        &backing_arg,
        "--capacity-sectors",
        "1000",
        "--sectors",
        "40",
    ]);
    assert!(
        output.status.success(),
        "emulate failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = stdout(&output);
    for expected in [
        "TEST UNIT READY",
        "sense 02/3A/00",
        "sense 06/28/00",
        "current profile 0009h",
        "WRITE (10)",
        "CLOSE TRACK/SESSION",
        "disc status 2 (2=complete)",
        "byte-identical",
        "sense 07/27/00",
    ] {
        assert!(
            text.contains(expected),
            "emulate output missing {expected}:\n{text}"
        );
    }
    assert!(backing.exists());
    // Second run without --force refuses to clobber.
    let output = run(&["emulate", "--output", &backing_arg]);
    assert!(!output.status.success());
}
