//! The RAM disks of macOS: `hdiutil`, `newfs_hfs` and `mount`, all without root.
//!
//! Every program is run by its full path (launchd's `PATH` is short) and with a time limit: the
//! queue thread waits for it.

use std::ffi::{CStr, CString, OsStr};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

const HDIUTIL: &str = "/usr/bin/hdiutil";
const TIME_LIMIT: Duration = Duration::from_secs(30);
/// A just-ended encoder or the file system's own services can hold a disk for a moment.
const REMOVE_ATTEMPTS: u32 = 5;

#[derive(Debug)]
pub struct SystemRamDisk;

impl super::RamDiskTool for SystemRamDisk {
    fn max_bytes(&self) -> u64 {
        sysctl::<u64>(c"hw.memsize").unwrap_or(0) / 4
    }

    fn memory_is_short(&self) -> bool {
        // 1 is "normal"; 2 and 4 are "warning" and "critical".
        sysctl::<libc::c_int>(c"kern.memorystatus_vm_pressure_level") != Some(1)
    }

    fn attach(&self, bytes: u64) -> Result<String, String> {
        let image = format!("ram://{}", bytes / 512);
        let out = run(
            HDIUTIL,
            &["attach".as_ref(), "-nomount".as_ref(), image.as_ref()],
        )?;
        disk_device(&out)
            .map(str::to_string)
            .ok_or_else(|| format!("hdiutil named no disk device: {out:?}"))
    }

    fn mount(&self, device: &str, at: &Path) -> Result<(), String> {
        if self.mounted_at(at).is_some() {
            return Err(format!("{} already has a disk mounted on it", at.display()));
        }
        run(
            "/sbin/newfs_hfs",
            &["-v".as_ref(), "ConvertBar".as_ref(), device.as_ref()],
        )?;
        run(
            "/sbin/mount",
            &[
                "-t".as_ref(),
                "hfs".as_ref(),
                "-o".as_ref(),
                "nobrowse,nosuid,nodev".as_ref(),
                device.as_ref(),
                at.as_os_str(),
            ],
        )?;
        Ok(())
    }

    fn remove(&self, device: &str, at: &Path) -> Result<(), String> {
        let at = std::fs::canonicalize(at).unwrap_or_else(|_| at.to_path_buf());
        let mut last = String::new();
        for attempt in 0..REMOVE_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(300));
            }
            // Asked every time: a device that is gone, or has become another disk, is not ours.
            let info = run(HDIUTIL, &["info".as_ref()])?;
            match ram_disks(&info).into_iter().find(|(d, _)| *d == device) {
                Some((_, mount)) if mount.is_empty() || Path::new(mount) == at => {}
                _ => return Ok(()),
            }
            let unmounted = run("/sbin/umount", &[device.as_ref()]);
            match run(HDIUTIL, &["detach".as_ref(), device.as_ref()]) {
                Ok(_) => return Ok(()),
                Err(e) => last = unmounted.err().map_or(e.clone(), |u| format!("{u}; {e}")),
            }
        }
        Err(last)
    }

    fn mounted_at(&self, at: &Path) -> Option<String> {
        file_system_at(at).map(|fs| fs.device)
    }

    fn space(&self, device: &str, at: &Path) -> Option<(u64, u64)> {
        let fs = file_system_at(at).filter(|fs| fs.device == device)?;
        Some((fs.free, fs.total))
    }
}

/// The disk device a line of `hdiutil` output starts with, and nothing else.
fn disk_device(line: &str) -> Option<&str> {
    let device = line.split_whitespace().next()?;
    let number = device.strip_prefix("/dev/disk")?;
    (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(device)
}

/// The device and the mount folder ("" for none) of all RAM disks in `hdiutil info`, which lists
/// each image as a block of `key : value` lines followed by its devices.
fn ram_disks(info: &str) -> Vec<(&str, &str)> {
    let mut in_ram_image = false;
    let mut disks = Vec::new();
    for line in info.lines() {
        if let Some(image) = line.strip_prefix("image-path") {
            in_ram_image = image.trim_start_matches([' ', ':']).starts_with("ram://");
        } else if in_ram_image {
            let mount = line.splitn(3, '\t').nth(2).unwrap_or_default();
            disks.extend(disk_device(line).map(|d| (d, mount)));
        }
    }
    disks
}

struct FileSystem {
    device: String,
    free: u64,
    total: u64,
}

/// The file system mounted at exactly `at`; `None` when `at` is a folder of another one.
fn file_system_at(at: &Path) -> Option<FileSystem> {
    let at = std::fs::canonicalize(at).ok()?;
    let path = CString::new(at.as_os_str().as_bytes()).ok()?;
    let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `path` is a C string and `fs` has room for the answer, which is read only when the
    // call says that it wrote one.
    let fs = unsafe {
        if libc::statfs(path.as_ptr(), fs.as_mut_ptr()) != 0 {
            return None;
        }
        fs.assume_init()
    };
    // SAFETY: the kernel ends both names with a zero byte.
    let (on, from) = unsafe {
        (
            CStr::from_ptr(fs.f_mntonname.as_ptr()),
            CStr::from_ptr(fs.f_mntfromname.as_ptr()),
        )
    };
    if Path::new(OsStr::from_bytes(on.to_bytes())) != at {
        return None;
    }
    let block = u64::from(fs.f_bsize);
    Some(FileSystem {
        device: from.to_string_lossy().into_owned(),
        free: fs.f_bavail * block,
        total: fs.f_blocks * block,
    })
}

fn sysctl<T: Default>(name: &CStr) -> Option<T> {
    let mut value = T::default();
    let mut size = std::mem::size_of::<T>();
    // SAFETY: `value` is a plain integer of `size` bytes, and the kernel writes no more than that.
    let result = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (result == 0 && size == std::mem::size_of::<T>()).then_some(value)
}

/// Runs a system tool and returns what it printed, or its error.
fn run(program: &str, args: &[&OsStr]) -> Result<String, String> {
    let name = program.rsplit('/').next().unwrap_or(program);
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{name} could not be run: {e}"))?;
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        })
    };
    let stdout = read(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = read(child.stderr.take().map(|p| Box::new(p) as _));
    let status = crate::probe::wait_with_timeout(&mut child, TIME_LIMIT)
        .ok_or_else(|| format!("{name} did not end in {} s", TIME_LIMIT.as_secs()))?;
    let stdout = stdout.join().unwrap_or_default();
    if status.success() {
        return Ok(stdout);
    }
    let stderr = stderr.join().unwrap_or_default();
    Err(format!("{name} failed ({status}): {}", stderr.trim()))
}

#[cfg(test)]
mod tests {
    use super::super::{RamDiskTool, RamDisks};
    use super::*;
    use std::io::Write;

    #[test]
    fn only_the_devices_of_ram_images_are_ram_disks() {
        // Captured from `hdiutil info` on macOS 27.3.1, shortened; the second image is an
        // ordinary .dmg with a partition.
        let info = "framework       : 710.60.3\n\
            ================================================\n\
            image-path      : ram://131072\n\
            blockcount      : 131072\n\
            /dev/disk4\t\t/Users/me/my staging/ramdisk\n\
            ================================================\n\
            image-path      : ram://2048\n\
            /dev/disk6\t\t\n\
            ================================================\n\
            image-path      : /Users/me/ram://odd.dmg\n\
            /dev/disk5\tGUID_partition_scheme\t\n\
            /dev/disk5s1\tApple_HFS\t/Volumes/Odd\n";
        assert_eq!(
            ram_disks(info),
            [
                ("/dev/disk4", "/Users/me/my staging/ramdisk"),
                ("/dev/disk6", "")
            ]
        );
        // What `hdiutil attach -nomount` prints, and what must never reach a later command.
        assert_eq!(
            disk_device("/dev/disk4          \t                               \t\n"),
            Some("/dev/disk4")
        );
        for bad in [
            "",
            "/dev/disk",
            "/dev/disk4s1",
            "/dev/disk4;x",
            "-force",
            "disk4",
        ] {
            assert_eq!(disk_device(bad), None, "{bad:?}");
        }
    }

    fn is_ram_disk(device: &str) -> bool {
        let info = run(HDIUTIL, &["info".as_ref()]).unwrap();
        ram_disks(&info).iter().any(|(d, _)| *d == device)
    }

    /// Removes the disk of a test that failed half-way.
    struct Remove(String, std::path::PathBuf);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = SystemRamDisk.remove(&self.0, &self.1);
        }
    }

    #[test]
    #[ignore = "makes real RAM disks; run on a Mac"]
    fn live_ram_disk_is_made_filled_and_removed_ten_times() {
        let tmp = tempfile::tempdir().unwrap();
        let ram = RamDisks::new(Box::new(SystemRamDisk), tmp.path());
        let bytes = 64 * 1024 * 1024;
        assert!(SystemRamDisk.max_bytes() > bytes);
        for round in 0..10 {
            let device = ram.make(bytes).unwrap();
            let _guard = Remove(device.clone(), ram.mount().to_path_buf());
            assert!(!ram.is_full(&device), "round {round}: an empty disk");
            assert_eq!(
                SystemRamDisk.mounted_at(ram.mount()).as_ref(),
                Some(&device)
            );
            assert_eq!(SystemRamDisk.mounted_at(tmp.path()), None);
            // Twice a source of the largest size that is let in must fit.
            let (free, _) = SystemRamDisk.space(&device, ram.mount()).unwrap();
            assert!(free >= bytes * 97 / 100, "round {round}: {free} free");

            let mut file = std::fs::File::create(ram.mount().join("fill")).unwrap();
            let chunk = vec![7u8; 1024 * 1024];
            while file.write_all(&chunk).is_ok() {}
            drop(file);
            assert!(ram.is_full(&device), "round {round}: a filled disk");

            ram.remove(&device);
            assert!(!is_ram_disk(&device), "round {round}");
            assert!(!ram.mount().exists(), "round {round}");
            assert!(ram.is_full(&device), "a disk that is gone has no room");
        }

        // A stuck disk's name can belong to another program's RAM disk by now.
        let elsewhere = tmp.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let other = SystemRamDisk.attach(bytes).unwrap();
        let guard = Remove(other.clone(), elsewhere.clone());
        SystemRamDisk.mount(&other, &elsewhere).unwrap();
        SystemRamDisk.remove(&other, ram.mount()).unwrap();
        assert!(is_ram_disk(&other), "not ours, so left alone");
        assert!(SystemRamDisk.mounted_at(&elsewhere).is_some());
        drop(guard);
        assert!(!is_ram_disk(&other));

        // A server that stopped in the middle of a job, and its next start.
        let device = ram.make(bytes).unwrap();
        let _guard = Remove(device.clone(), ram.mount().to_path_buf());
        std::fs::write(ram.mount().join("left"), "x").unwrap();
        RamDisks::new(Box::new(SystemRamDisk), tmp.path()).remove_leftover();
        assert!(!is_ram_disk(&device), "the leftover");
    }
}
