//! Shared by the integration tests.
// Each test file is its own crate and uses only part of this.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;

/// Put a copy of the program `from` at `to`, ready to run.
///
/// Through `cp`, not `std::fs::copy`: Linux will not start a file that any
/// process has open for writing ("Text file busy"), and a copy written by this
/// process leaves its handle in whatever another test thread forks meanwhile,
/// until that child gets to exec - so a start right after the copy failed now
/// and then. Written by another process, the handle never passes through this one.
pub fn install(from: &Path, to: &Path) {
    let status = Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(status.success(), "could not copy {} to {}", from.display(), to.display());
}

/// A copy of the program in a folder of its own, removed when it goes, with
/// HOME and XDG_DATA_HOME inside that folder too - so neither the profile nor
/// the per-user folder of whoever runs the tests is read or written.
pub struct Copy {
    pub dir: PathBuf,
    pub exe: PathBuf,
    /// One copy at a time. A portable profile's single-instance port is a
    /// hash of its folder into a range of a thousand, so two copies at once
    /// could each see the other - and a second launch hand itself to the
    /// first, the behaviour under test going off for the wrong reason.
    _turn: std::sync::MutexGuard<'static, ()>,
}

static TURN: Mutex<()> = Mutex::new(());

impl Copy {
    /// A portable copy: `portable.txt` beside it, so its profile is `dir`.
    pub fn new(tag: &str) -> Copy {
        let copy = Copy::bare(tag);
        std::fs::write(copy.dir.join("portable.txt"), "").unwrap();
        copy
    }

    /// A copy that is not portable yet.
    pub fn bare(tag: &str) -> Copy {
        // A test that failed while holding it poisons it; the next one can
        // still run.
        let turn = TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = std::env::temp_dir().join(format!("nt-{}-{tag}-{}", env!("CARGO_CRATE_NAME"), std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        // The program finds its folder through /proc/self/exe, which is the
        // resolved path - so the one compared against has to be too.
        let dir = dir.canonicalize().unwrap();
        let exe = dir.join("nanotorrent");
        install(Path::new(env!("CARGO_BIN_EXE_nanotorrent-gui")), &exe);
        Copy { dir, exe, _turn: turn }
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(&self.exe);
        cmd.args(args)
            .env("HOME", self.dir.join("home"))
            .env("XDG_DATA_HOME", self.dir.join("home").join("share"))
            .env_remove("NANOTORRENT_PORTABLE")
            .env_remove("NANOTORRENT_CONSOLE")
            .env_remove("APPIMAGE")
            .env_remove("RUST_LOG")
            // No display, so no window could open if anything tried.
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        cmd
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).stdin(Stdio::null()).output().unwrap()
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}
