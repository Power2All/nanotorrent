//! `--benchmark`, run as the program is run: a separate process, its own
//! profile, its own folders.
//!
//! The binary is copied into a folder of its own and made portable there, so
//! the profile it opens for the language and the download folder is a new one
//! in that folder - never the profile of whoever runs the tests, which is the
//! one `nanotorrent --benchmark` reads on a real machine.
//!
//! Unix only, like the headless tests: the Windows build is a GUI-subsystem
//! program, and what it prints to a pipe is not what is being tested here.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// A portable copy of the program, with a download folder and a second
/// folder, all removed when it goes.
struct Sandbox {
    dir: PathBuf,
    exe: PathBuf,
}

impl Sandbox {
    fn new(tag: &str) -> Sandbox {
        let dir = std::env::temp_dir().join(format!("nt-bench-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["downloads", "other"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        let exe = dir.join("nanotorrent");
        common::install(Path::new(env!("CARGO_BIN_EXE_nanotorrent-gui")), &exe);
        std::fs::write(dir.join("portable.txt"), "").unwrap();
        Sandbox { dir, exe }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(&self.exe)
            .args(args)
            // No display, so no window could open if anything tried.
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

/// Every line of the report is there, with a number in it, and the summary
/// names one of the two limits.
fn assert_report(out: &Output, folder: &Path) {
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "--benchmark failed: {out:?}");
    assert!(
        stdout.contains(&format!("disk tests in {}", folder.display())),
        "the report does not name the folder it wrote to:\n{stdout}"
    );
    for line in [
        "SHA-1), one core",
        "SHA-1), all ",
        "(SHA-256), one core",
        "disk write, flushed to the disk",
        "disk read",
        "This computer can keep up with downloads of about",
    ] {
        let found = stdout.lines().find(|l| l.contains(line));
        let found = found.unwrap_or_else(|| panic!("no {line:?} in the report:\n{stdout}"));
        assert!(found.contains("MB/s"), "{line:?} has no rate: {found:?}");
    }
    assert!(
        stdout.contains("The disk is the limit") || stdout.contains("The processor is the limit"),
        "the report does not say what the limit is:\n{stdout}"
    );
}

/// With no folder named, the disk test runs in the download folder the
/// profile names - the sandbox's own - and leaves nothing in it.
#[test]
fn benchmark_measures_in_the_download_folder() {
    let sb = Sandbox::new("default");
    let downloads = sb.dir.join("downloads");
    let set = sb.run(&["--set", "save-path", downloads.to_str().unwrap()]);
    assert!(set.status.success(), "--set save-path: {set:?}");

    let out = sb.run(&["--benchmark", "--quick"]);
    assert_report(&out, &downloads);
    assert!(is_empty(&downloads), "the test file was left behind");
    // The profile is the sandbox's, beside the copy - which is the point.
    assert!(sb.dir.join("NanoTorrent.sqlite").exists(), "the profile is not in the sandbox");
}

/// A folder on the command line wins over the download folder.
#[test]
fn benchmark_measures_in_a_named_folder() {
    let sb = Sandbox::new("named");
    let other = sb.dir.join("other");
    let out = sb.run(&["--benchmark", "--quick", other.to_str().unwrap()]);
    assert_report(&out, &other);
    assert!(is_empty(&other), "the test file was left behind");
}

/// `--help` lists it, so it can be found.
#[test]
fn help_mentions_the_benchmark() {
    let sb = Sandbox::new("help");
    let out = sb.run(&["--help"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("--benchmark"), "--help does not list --benchmark:\n{text}");
}
