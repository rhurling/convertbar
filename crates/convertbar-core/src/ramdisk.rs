//! The RAM disk a small remote job is staged on (ADR 0008): made for one job, removed after it.
//!
//! `RamDisks` holds the rules; `RamDiskTool` is the program that touches the system, given in at
//! server start like the ssh program. Without one there is no RAM disk on this machine.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::SystemRamDisk;

/// The folder inside staging a disk is mounted on. Only ever removed when empty.
pub const MOUNT_DIR: &str = "ramdisk";

/// Makes, measures and removes RAM disks. A disk is named by its device from the moment it exists:
/// macOS refuses to detach one by its mount path.
pub trait RamDiskTool: std::fmt::Debug + Send + Sync {
    /// The largest disk this machine allows: a quarter of its memory.
    fn max_bytes(&self) -> u64;
    /// Whether memory is short, so that a RAM disk would be swapped out to the SSD.
    fn memory_is_short(&self) -> bool;
    /// Makes an empty disk of `bytes` and returns its device.
    fn attach(&self, bytes: u64) -> Result<String, String>;
    /// Formats `device` and mounts it at `at`, an existing folder.
    fn mount(&self, device: &str, at: &Path) -> Result<(), String>;
    /// Unmounts and removes `device`. Device names are used again, so it touches nothing, and
    /// succeeds, unless `device` is a RAM disk that is mounted at `at` or nowhere.
    fn remove(&self, device: &str, at: &Path) -> Result<(), String>;
    /// The device of whatever is mounted at exactly `at`.
    fn mounted_at(&self, at: &Path) -> Option<String>;
    /// Free and total bytes of `device` mounted at `at`; `None` when it is not mounted there.
    fn space(&self, device: &str, at: &Path) -> Option<(u64, u64)>;
}

/// The server's RAM disks: at most one at a time, mounted at one fixed folder.
#[derive(Debug)]
pub struct RamDisks {
    tool: Box<dyn RamDiskTool>,
    mount: PathBuf,
    /// A disk that could not be removed. None is made while it is there, so they never pile up.
    stuck: Mutex<Option<String>>,
    /// Jobs that go to the SSD whatever their size. In memory only.
    ssd_only: Mutex<HashSet<String>>,
}

impl RamDisks {
    pub fn new(tool: Box<dyn RamDiskTool>, staging: &Path) -> Self {
        Self {
            tool,
            mount: staging.join(MOUNT_DIR),
            stuck: Mutex::new(None),
            ssd_only: Mutex::new(HashSet::new()),
        }
    }

    pub fn mount(&self) -> &Path {
        &self.mount
    }

    pub fn max_gb(&self) -> f64 {
        self.tool.max_bytes() as f64 / (1024.0 * 1024.0 * 1024.0)
    }

    /// The size of the disk this job is staged on, or `None` for the SSD: twice the source must
    /// fit into the set size less 3 % for the file system.
    pub fn size_for(&self, setting_gb: f64, job_id: &str, source_size: Option<i64>) -> Option<u64> {
        // Before anything else decides: a disk that is stuck keeps its memory, which may be the
        // very reason that memory is short.
        if !self.clear_stuck() {
            return None;
        }
        let source = u64::try_from(source_size?).ok().filter(|s| *s > 0)?;
        let size = crate::converter::gb_to_bytes(setting_gb).min(self.tool.max_bytes());
        let usable = size * 97 / 100;
        if source.saturating_mul(2) > usable
            || self.ssd_only.lock().unwrap().contains(job_id)
            || self.tool.memory_is_short()
        {
            return None;
        }
        Some(size)
    }

    /// Makes and mounts a disk, and returns its device.
    pub fn make(&self, bytes: u64) -> Result<String, String> {
        std::fs::create_dir_all(&self.mount)
            .map_err(|e| format!("{} cannot be created: {e}", self.mount.display()))?;
        let device = self.tool.attach(bytes)?;
        if let Err(e) = self.tool.mount(&device, &self.mount) {
            self.remove(&device);
            return Err(e);
        }
        Ok(device)
    }

    /// Removes a disk. One that will not go is logged and remembered: the job's result stands.
    pub fn remove(&self, device: &str) {
        let result = self.tool.remove(device, &self.mount);
        if let Err(e) = &result {
            eprintln!(
                "convertbar: the RAM disk {device} could not be removed, remote jobs use the SSD \
                 until it is gone: {e}"
            );
        }
        *self.stuck.lock().unwrap() = result.err().map(|_| device.to_string());
        let _ = std::fs::remove_dir(&self.mount);
    }

    /// Whether the disk has under 5 % free, or is not there to ask: a job must never go on with
    /// what a full disk may have cut short.
    pub fn is_full(&self, device: &str) -> bool {
        self.tool
            .space(device, &self.mount)
            .is_none_or(|(free, total)| free.saturating_mul(100) < total.saturating_mul(5))
    }

    /// Before the queue runs: removes the disk that a crashed or stopped server left mounted.
    pub fn remove_leftover(&self) {
        if let Some(device) = self.tool.mounted_at(&self.mount) {
            eprintln!("convertbar: {device} is mounted for RAM disks already, removing it");
            self.remove(&device);
        }
    }

    pub fn use_ssd_for(&self, job_id: &str) {
        self.ssd_only.lock().unwrap().insert(job_id.to_string());
    }

    /// Tries again to remove a stuck disk; false while there still is one.
    fn clear_stuck(&self) -> bool {
        let stuck = self.stuck.lock().unwrap().clone();
        if let Some(device) = stuck {
            self.remove(&device);
        }
        self.stuck.lock().unwrap().is_none()
    }
}

/// A `RamDiskTool` that hands out the mount folder itself, for the queue and server tests.
#[cfg(any(test, feature = "test-support"))]
pub mod testing {
    use super::*;
    use std::sync::Arc;

    pub const GIB: u64 = 1024 * 1024 * 1024;

    #[derive(Debug, Default)]
    pub struct FakeState {
        /// `attach <bytes>`, `mount <device>` and `remove <device>`, in order.
        pub calls: Vec<String>,
        pub memory_is_short: bool,
        pub attach_fails: bool,
        pub mount_fails: bool,
        pub remove_fails: bool,
        pub remove_takes: std::time::Duration,
        /// The disk is full once this folder exists on it.
        pub full_once: Option<&'static str>,
        mounted: Option<(String, PathBuf)>,
        made: u32,
    }

    #[derive(Clone, Debug, Default)]
    pub struct FakeRamDisk(pub Arc<Mutex<FakeState>>);

    impl FakeRamDisk {
        pub fn set(&self, change: impl FnOnce(&mut FakeState)) {
            change(&mut self.0.lock().unwrap());
        }

        pub fn calls(&self) -> Vec<String> {
            self.0.lock().unwrap().calls.clone()
        }

        /// A disk an earlier run left mounted at `at`, with a file on it.
        pub fn leave_mounted(&self, device: &str, at: &Path) {
            std::fs::create_dir_all(at).unwrap();
            std::fs::write(at.join("left"), "x").unwrap();
            self.set(|s| s.mounted = Some((device.to_string(), at.to_path_buf())));
        }
    }

    impl RamDiskTool for FakeRamDisk {
        fn max_bytes(&self) -> u64 {
            16 * GIB
        }

        fn memory_is_short(&self) -> bool {
            self.0.lock().unwrap().memory_is_short
        }

        fn attach(&self, bytes: u64) -> Result<String, String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(format!("attach {bytes}"));
            if s.attach_fails {
                return Err("no device".to_string());
            }
            s.made += 1;
            Ok(format!("/dev/disk9{}", s.made))
        }

        fn mount(&self, device: &str, at: &Path) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(format!("mount {device}"));
            if s.mount_fails {
                return Err("no file system".to_string());
            }
            assert!(s.mounted.is_none(), "a second disk while one is mounted");
            s.mounted = Some((device.to_string(), at.to_path_buf()));
            Ok(())
        }

        fn remove(&self, device: &str, _at: &Path) -> Result<(), String> {
            let mut s = self.0.lock().unwrap();
            s.calls.push(format!("remove {device}"));
            let takes = s.remove_takes;
            drop(s);
            std::thread::sleep(takes);
            let mut s = self.0.lock().unwrap();
            if s.remove_fails {
                return Err("resource busy".to_string());
            }
            // What was on the disk goes with it; the folder it was mounted on stays, empty.
            if let Some((_, at)) = s.mounted.take_if(|(d, _)| d == device) {
                std::fs::remove_dir_all(&at).unwrap();
                std::fs::create_dir(&at).unwrap();
            }
            Ok(())
        }

        fn mounted_at(&self, at: &Path) -> Option<String> {
            let s = self.0.lock().unwrap();
            let (device, mounted) = s.mounted.as_ref()?;
            (mounted == at).then(|| device.clone())
        }

        fn space(&self, device: &str, at: &Path) -> Option<(u64, u64)> {
            let s = self.0.lock().unwrap();
            s.mounted.as_ref().filter(|(d, m)| d == device && m == at)?;
            let full = s.full_once.is_some_and(|sub| at.join(sub).exists());
            // One byte short of 5 % free is full; exactly 5 % is not.
            Some((if full { 49 } else { 50 }, 1000))
        }
    }
}
