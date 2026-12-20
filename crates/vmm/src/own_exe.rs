// SPDX-License-Identifier: Apache-2.0
//! This executable: the build this process runs, to start again and to
//! name in a snapshot.
//!
//! An update replaces Spark's file while supervisors of the old build keep
//! their VMs running. Its path then names another file, or (on Linux) none:
//! `current_exe()` reads `/proc/self/exe`, which says `… (deleted)` once the
//! file is replaced. What this process starts and what it hashes must be the
//! build it runs, not whatever is at that path now:
//!
//! - on Linux, `/proc/self/exe` itself opens and executes the file the
//!   process runs, replaced or not;
//! - elsewhere the file is opened when the supervisor starts, before an
//!   update can replace it, and read from that handle. Starting it again
//!   still goes by its path: neither macOS nor Windows runs a program from a
//!   handle.

use std::fs::File;
use std::path::PathBuf;
use std::sync::OnceLock;

static FILE: OnceLock<Result<File, String>> = OnceLock::new();

/// Opens this executable now, for [`file()`] to read later. The supervisor
/// calls it as it starts.
pub fn remember() {
    let _ = file();
}

/// This executable's file, as [`remember`] opened it (or now, if it did not).
pub fn file() -> Result<&'static File, String> {
    FILE.get_or_init(open).as_ref().map_err(Clone::clone)
}

#[cfg(target_os = "linux")]
fn open() -> Result<File, String> {
    File::open(LINUX_SELF).map_err(|e| format!("this executable ({LINUX_SELF}): {e}"))
}

#[cfg(not(target_os = "linux"))]
fn open() -> Result<File, String> {
    let path = std::env::current_exe().map_err(|e| format!("this executable: {e}"))?;
    File::open(&path).map_err(|e| format!("this executable ({}): {e}", path.display()))
}

/// What names this executable on Linux even after it was replaced.
#[cfg(target_os = "linux")]
pub const LINUX_SELF: &str = "/proc/self/exe";

/// The program to start to run this executable again.
pub fn program() -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    return Ok(PathBuf::from(LINUX_SELF));
    #[cfg(not(target_os = "linux"))]
    std::env::current_exe()
}

/// What a process started from [`program`] is called (its `argv[0]`): the
/// executable's path, as it was always called, rather than `/proc/self/exe`.
#[cfg(unix)]
pub fn name() -> Option<PathBuf> {
    std::env::current_exe().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn the_file_is_this_executable() {
        let mut mine = Vec::new();
        let mut handle = file().unwrap();
        handle.read_to_end(&mut mine).unwrap();
        let on_disk = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        assert!(mine == on_disk, "the file read is not this executable");
        assert!(program().unwrap().exists());
    }
}
