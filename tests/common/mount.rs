//! Spawning real `mount` binaries (Rust or Go) on FUSE for black-box tests
//! and benchmarks.
#![allow(dead_code)]

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Impl {
    Rust,
    Go,
}

impl Impl {
    pub fn name(self) -> &'static str {
        match self {
            Impl::Rust => "rust",
            Impl::Go => "go",
        }
    }
}

/// Path of the Go reference binary (Linux build of the original project),
/// from `GO_MOUNT_BIN`.
pub fn go_bin() -> Option<PathBuf> {
    std::env::var_os("GO_MOUNT_BIN").map(PathBuf::from).filter(|p| p.exists())
}

pub fn rust_bin() -> PathBuf {
    if let Some(p) = option_env!("CARGO_BIN_EXE_mount") {
        return PathBuf::from(p);
    }
    // Benches don't get CARGO_BIN_EXE_*; use the release binary next to us.
    let exe = std::env::current_exe().unwrap();
    let dir = exe.parent().unwrap().parent().unwrap();
    dir.join("mount")
}

pub fn fuse_available() -> bool {
    Path::new("/dev/fuse").exists()
        && (which("fusermount3") || which("fusermount"))
        && std::fs::OpenOptions::new().read(true).write(true).open("/dev/fuse").is_ok()
}

fn which(b: &str) -> bool {
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(b).exists()))
        .unwrap_or(false)
}

pub struct Mounted {
    pub imp: Impl,
    pub mnt: PathBuf,
    pub upper: Option<PathBuf>,
    child: Child,
    pub startup: Duration,
}

impl Mounted {
    /// Mounts `image` with `imp`, using `work` as scratch space. `upper`
    /// is the overlay directory (None = read-only).
    pub fn new(imp: Impl, image: &Path, work: &Path, upper: Option<&Path>) -> std::io::Result<Self> {
        let bin = match imp {
            Impl::Go => go_bin().expect("GO_MOUNT_BIN not set"),
            Impl::Rust => rust_bin(),
        };
        Self::with_bin(imp, &bin, image, work, upper)
    }

    /// Like `new`, with an explicit binary (e.g. another Go build).
    pub fn with_bin(imp: Impl, bin: &Path, image: &Path, work: &Path, upper: Option<&Path>) -> std::io::Result<Self> {
        let (mnt, drive_arg) = match imp {
            // Go's normalizeDrive upper-cases the -drive value and appends
            // ':', so on Linux it mounts at "<cwd>/MNT:".
            Impl::Go => (work.join("MNT:"), "mnt".to_string()),
            Impl::Rust => (work.join("mnt"), work.join("mnt").to_string_lossy().into_owned()),
        };
        std::fs::create_dir_all(&mnt)?;
        let parent_dev = std::fs::metadata(work)?.dev();
        let mut cmd = Command::new(bin);
        cmd.current_dir(work).arg("-drive").arg(&drive_arg);
        if let Some(u) = upper {
            cmd.arg("-overlay").arg(u);
        }
        if std::env::var_os("MOUNT_DEBUG").is_some() {
            cmd.arg("-debug");
        } else {
            cmd.stderr(Stdio::null());
        }
        cmd.arg(image).stdout(Stdio::null());
        let t0 = Instant::now();
        let mut child = cmd.spawn()?;
        loop {
            if std::fs::metadata(&mnt).map(|m| m.dev() != parent_dev).unwrap_or(false) {
                break;
            }
            if let Some(st) = child.try_wait()? {
                return Err(std::io::Error::other(format!("{} exited early: {st}", imp.name())));
            }
            if t0.elapsed() > Duration::from_secs(15) {
                let _ = child.kill();
                return Err(std::io::Error::other("mount timeout"));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let startup = t0.elapsed();
        Ok(Mounted { imp, mnt, upper: upper.map(Path::to_path_buf), child, startup })
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.mnt.join(rel.trim_start_matches('/'))
    }

    pub fn unmount(mut self) {
        self.do_unmount();
    }

    fn do_unmount(&mut self) {
        for bin in ["fusermount3", "fusermount"] {
            if Command::new(bin).arg("-u").arg("-z").arg(&self.mnt).stderr(Stdio::null()).status().is_ok_and(|s| s.success()) {
                break;
            }
        }
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(5) {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            self.do_unmount();
        }
    }
}
