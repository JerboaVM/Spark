// SPDX-License-Identifier: Apache-2.0
//! The private directory a VM is staged in.
//!
//! It holds what must not outlive the VM or be visible to anyone else: the
//! configuration handed to the VMM child and the private copies of drives
//! marked `copy_on_start`. It is removed when the value is dropped.
//!
//! A process that is killed (`SIGKILL`, as a daemon stops a VM by force)
//! drops nothing, so on Unix the first workspace a process makes also
//! removes those that processes of the same user, now gone, left behind.

use crate::jsonconfig::Config;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Workspace(PathBuf);

impl Workspace {
    /// Creates a fresh directory only its owner can enter.
    pub fn new() -> Result<Self, String> {
        #[cfg(unix)]
        {
            static SWEPT: std::sync::Once = std::sync::Once::new();
            SWEPT.call_once(|| {
                sweep(&std::env::temp_dir());
            });
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let base = std::env::temp_dir();
        // `create` fails on an existing name, so a planted directory is
        // never adopted; the loop only rides out an unlikely collision.
        for attempt in 0..16u32 {
            let path = base.join(format!(
                "spark-{}-{:08x}",
                std::process::id(),
                nanos.wrapping_add(attempt)
            ));
            #[cfg_attr(not(unix), allow(unused_mut))]
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(format!("{}: {e}", path.display())),
            }
        }
        Err(format!("{}: no free workspace name", base.display()))
    }

    /// Removes everything a previous VM left, keeping the directory.
    pub fn path(&self) -> &std::path::Path {
        &self.0
    }

    pub fn clear(&self) {
        for entry in std::fs::read_dir(&self.0).into_iter().flatten().flatten() {
            let path = entry.path();
            if std::fs::remove_file(&path).is_err() {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }

    /// Validates `config` and makes it startable from this directory: every
    /// `copy_on_start` drive is copied here and the configuration points at
    /// the copy. `cancel` abandons the copies between drives.
    pub fn stage(&self, mut config: Config, cancel: &AtomicBool) -> Result<Config, String> {
        config.validate()?;
        for (i, drive) in config.drives.iter_mut().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return Err("start cancelled".into());
            }
            if !drive.copy_on_start {
                continue;
            }
            let copy = self.0.join(format!("disk-{i}.img"));
            // On file systems that can, this is a copy-on-write clone.
            std::fs::copy(&drive.path_on_host, &copy)
                .map_err(|e| format!("{}: {e}", drive.path_on_host.display()))?;
            let mut permissions = std::fs::metadata(&copy)
                .map_err(|e| format!("{}: {e}", copy.display()))?
                .permissions();
            // The source may be read-only; the copy is the VM's to write,
            // unless the drive itself is read-only.
            #[cfg(unix)]
            std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
            #[cfg(not(unix))]
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(&copy, permissions)
                .map_err(|e| format!("{}: {e}", copy.display()))?;
            drive.path_on_host = copy;
            drive.copy_on_start = false;
        }
        Ok(config)
    }

    /// Writes `config` where the VMM child reads it.
    pub fn write_config(&self, config: &Config) -> Result<PathBuf, String> {
        let path = self.0.join("config.json");
        let text = serde_json::to_vec(config).map_err(|e| e.to_string())?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&path)
            .and_then(|mut f| std::io::Write::write_all(&mut f, &text))
            .map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(path)
    }
}

/// The process id in a workspace's name, `spark-<pid>-<8 hex digits>`,
/// exactly as [`Workspace::new`] writes it; `None` for any other name.
fn owner_pid(name: &str) -> Option<u32> {
    let rest = name.strip_prefix("spark-")?;
    let (pid, suffix) = rest.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let hex = |s: &str| s.len() == 8 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if !digits(pid) || (pid.len() > 1 && pid.starts_with('0')) || !hex(suffix) {
        return None;
    }
    pid.parse().ok().filter(|&pid| pid > 0)
}

/// Whether a process with this id exists (of any user).
#[cfg(unix)]
fn process_exists(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists.
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    // EPERM: it exists, and belongs to someone else.
    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Removes, from `base`, the workspaces of processes that no longer exist:
/// only directories (never a link) with a workspace's exact name, owned by
/// this user (any user, for root, which hands its workspaces to the VM's
/// identity) and private to it, as [`Workspace::new`] makes them. What is
/// inside is removed without following links. Returns
/// how many it removed. A process id that has been reused keeps its
/// directory until that process is gone too.
#[cfg(unix)]
fn sweep(base: &std::path::Path) -> usize {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: a plain query.
    let me = unsafe { libc::geteuid() };
    let mut removed = 0;
    for entry in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(owner_pid) else {
            continue;
        };
        if pid == std::process::id() || process_exists(pid) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        // Root hands a workspace to the identity its VMM runs as
        // (`run_as`), so the one it made may now be that user's.
        let ours = meta.uid() == me || me == 0;
        if !meta.file_type().is_dir() || !ours || meta.mode() & 0o077 != 0 {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn copy_on_start_drives_are_private_copies() {
        let source = Workspace::new().unwrap();
        let kernel = source.0.join("kernel");
        let disk = source.0.join("disk.img");
        std::fs::write(&kernel, b"kernel").unwrap();
        std::fs::write(&disk, vec![7u8; 1024]).unwrap();
        let config: Config = serde_json::from_value(json!({
            "boot-source": {"kernel_image_path": kernel},
            "drives": [{"drive_id": "rootfs", "path_on_host": disk, "is_root_device": true, "copy_on_start": true}],
            "security": {"version": 1}
        }))
        .unwrap();

        let work = Workspace::new().unwrap();
        let staged = work.stage(config.clone(), &AtomicBool::new(false)).unwrap();
        let copy = &staged.drives[0].path_on_host;
        assert!(copy.starts_with(work.0.as_path()) && !staged.drives[0].copy_on_start);
        std::fs::write(copy, vec![9u8; 1024]).unwrap();
        assert_eq!(std::fs::read(&disk).unwrap(), vec![7u8; 1024]);

        let written = work.write_config(&staged).unwrap();
        assert_eq!(
            Config::read(&written).unwrap().drives[0].path_on_host,
            *copy
        );
        assert!(work.stage(config, &AtomicBool::new(true)).is_err());

        let path = work.0.clone();
        work.clear();
        assert!(path.is_dir() && std::fs::read_dir(&path).unwrap().next().is_none());
        drop(work);
        assert!(!path.exists());
    }

    #[test]
    fn only_exact_workspace_names_name_a_process() {
        assert_eq!(owner_pid("spark-1234-0a1b2c3d"), Some(1234));
        for name in [
            "spark-1234-0A1B2C3D",
            "spark-1234-0a1b2c3",
            "spark-1234-0a1b2c3d0",
            "spark-01234-0a1b2c3d",
            "spark-0-0a1b2c3d",
            "spark--0a1b2c3d",
            "spark-12a4-0a1b2c3d",
            "spark-1234",
            "spark-user-1234",
            "spark-usernet-1234-0.json",
            "xspark-1234-0a1b2c3d",
        ] {
            assert_eq!(owner_pid(name), None, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn workspaces_of_dead_processes_are_swept_and_nothing_else() {
        use std::os::unix::fs::PermissionsExt;
        let base = Workspace::new().unwrap();
        let at = |name: &str| base.0.join(name);
        // A process that has exited: its id is free (until reused).
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let private = |name: &str| {
            std::fs::create_dir(at(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            std::fs::write(at(name).join("config.json"), b"{}").unwrap();
            std::fs::set_permissions(at(name), std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        // Left by a dead process: removed, with what it holds.
        private(&format!("spark-{dead}-0000abcd"));
        // A living process's (this one's, and its parent's): kept.
        private(&format!("spark-{}-0000abcd", std::process::id()));
        // SAFETY: a plain query.
        let parent = unsafe { libc::getppid() };
        private(&format!("spark-{parent}-0000abcd"));
        // Not a workspace's exact name: kept.
        private(&format!("spark-{dead}-0000ABCF"));
        private(&format!("spark-{dead}-keep"));
        // Readable by others, so not made by Workspace::new: kept.
        private(&format!("spark-{dead}-0000beef"));
        std::fs::set_permissions(
            at(&format!("spark-{dead}-0000beef")),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        // A link with a workspace's name: kept, and what it points at too.
        let target = at("target");
        private("target");
        std::os::unix::fs::symlink(&target, at(&format!("spark-{dead}-0000cafe"))).unwrap();
        // A file with a workspace's name: kept.
        std::fs::write(at(&format!("spark-{dead}-0000f00d")), b"").unwrap();

        assert_eq!(sweep(&base.0), 1);
        assert!(!at(&format!("spark-{dead}-0000abcd")).exists());
        for kept in [
            format!("spark-{}-0000abcd", std::process::id()),
            format!("spark-{parent}-0000abcd"),
            format!("spark-{dead}-0000ABCF"),
            format!("spark-{dead}-keep"),
            format!("spark-{dead}-0000beef"),
            format!("spark-{dead}-0000f00d"),
            "target/config.json".to_string(),
        ] {
            assert!(at(&kept).exists(), "{kept}");
        }
        assert!(std::fs::symlink_metadata(at(&format!("spark-{dead}-0000cafe"))).is_ok());
    }
}
