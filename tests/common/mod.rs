//! Shared by the integration tests.

use std::path::Path;
use std::process::Command;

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
