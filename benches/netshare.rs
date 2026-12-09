//! Image on a network share (SMB): the squashfs image is served through a
//! small FUSE layer that adds a fixed latency to every read and bypasses the
//! kernel page cache (direct I/O), so each read the mount makes costs one
//! "round trip", as on a share. Go and Rust mounts are compared on that.
//!
//!   GO_MOUNT_BINS="go=/path/go-mount,go+cache=/path/go-mount-patched" \
//!       cargo bench --bench netshare
//!
//! (GO_MOUNT_BIN alone also works.) Env: NET_LATENCY_MS (default 1),
//! NET_FILES (small files opened per pass, default 400), NET_RUNS (default 1).

#![cfg_attr(not(unix), allow(unused))]

#[cfg(not(unix))]
fn main() {
    eprintln!("benchmarks need Linux (FUSE + mksquashfs)");
}

#[cfg(unix)]
fn main() {
    imp::main()
}

#[cfg(unix)]
#[path = "../tests/common/mod.rs"]
mod common;

#[cfg(unix)]
mod imp {
    use crate::common;
    use common::mount::{Impl, Mounted, fuse_available, rust_bin};
    use common::{noise, text};
    use fuser::{
        Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
        MountOption, OpenFlags, ReplyAttr, ReplyData, ReplyDirectory, ReplyEntry, ReplyOpen, Request,
    };
    use std::ffi::OsStr;
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant, SystemTime};

    const DIRS: usize = 100;
    const FILES: usize = 20_000;

    /// Exposes one file, `image`, whose every read sleeps `latency` first.
    struct SlowFs {
        file: File,
        size: u64,
        latency: Duration,
        reads: Arc<AtomicU64>,
    }

    const TTL: Duration = Duration::from_secs(3600);

    impl SlowFs {
        fn attr(&self, ino: u64) -> FileAttr {
            let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let (kind, size, perm) = if ino == 1 { (FileType::Directory, 0, 0o755) } else { (FileType::RegularFile, self.size, 0o444) };
            FileAttr {
                ino: INodeNo(ino),
                size,
                blocks: size.div_ceil(512),
                atime: t,
                mtime: t,
                ctime: t,
                crtime: t,
                kind,
                perm,
                nlink: 1,
                uid: unsafe { libc::getuid() },
                gid: unsafe { libc::getgid() },
                rdev: 0,
                blksize: 4096,
                flags: 0,
            }
        }
    }

    impl Filesystem for SlowFs {
        fn lookup(&self, _r: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
            if parent.0 == 1 && name == "image" {
                reply.entry(&TTL, &self.attr(2), Generation(0));
            } else {
                reply.error(Errno::ENOENT);
            }
        }
        fn getattr(&self, _r: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
            reply.attr(&TTL, &self.attr(ino.0));
        }
        fn open(&self, _r: &Request, _ino: INodeNo, _f: OpenFlags, _k: bool, reply: ReplyOpen) {
            reply.opened(FileHandle(0), FopenFlags::FOPEN_DIRECT_IO);
        }
        fn read(
            &self,
            _r: &Request,
            _ino: INodeNo,
            _fh: FileHandle,
            offset: u64,
            size: u32,
            _f: OpenFlags,
            _l: Option<LockOwner>,
            reply: ReplyData,
        ) {
            self.reads.fetch_add(1, Ordering::Relaxed);
            std::thread::sleep(self.latency);
            let n = (self.size.saturating_sub(offset)).min(size as u64) as usize;
            let mut buf = vec![0u8; n];
            match self.file.read_exact_at(&mut buf, offset) {
                Ok(()) => reply.data(&buf),
                Err(_) => reply.error(Errno::EIO),
            }
        }
        fn readdir(&self, _r: &Request, _ino: INodeNo, _fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
            let all = [(1, FileType::Directory, "."), (1, FileType::Directory, ".."), (2, FileType::RegularFile, "image")];
            for (i, (ino, k, n)) in all.iter().enumerate().skip(offset as usize) {
                if reply.add(INodeNo(*ino), i as u64 + 1, *k, n) {
                    break;
                }
            }
            reply.ok();
        }
    }

    fn small_path(i: usize) -> String {
        format!("game/d{:03}/f{i:05}.dat", i % DIRS)
    }

    fn build_image(dir: &Path) -> PathBuf {
        let img = dir.join("net-zstd.squashfs");
        if img.exists() {
            return img;
        }
        let src = dir.join("src");
        let _ = fs::remove_dir_all(&src);
        eprintln!("generating {FILES} small files + 64 MiB file...");
        for i in 0..FILES {
            let p = src.join(small_path(i));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let len = 500 + (i * 7919) % 20_000;
            fs::write(&p, if i % 2 == 0 { text(len) } else { noise(i as u64, len) }).unwrap();
        }
        let mut f = File::create(src.join("game/big.bin")).unwrap();
        for i in 0..4 {
            let mut c = text(12 << 20);
            c.extend(noise(900 + i, 4 << 20));
            f.write_all(&c).unwrap();
        }
        let ok = Command::new("mksquashfs")
            .arg(&src)
            .arg(&img)
            .args(["-comp", "zstd", "-noappend", "-quiet", "-no-progress"])
            .status()
            .unwrap()
            .success();
        assert!(ok, "mksquashfs failed");
        img
    }

    fn read_all(p: &Path) -> usize {
        let mut v = Vec::new();
        File::open(p).unwrap_or_else(|e| panic!("{p:?}: {e}")).read_to_end(&mut v).unwrap();
        v.len()
    }

    struct Row {
        name: &'static str,
        /// (seconds, image reads) per implementation
        cells: Vec<(f64, u64)>,
    }

    pub fn main() {
        if !fuse_available() {
            eprintln!("FUSE not available, skipping");
            return;
        }
        let latency = Duration::from_micros(
            (std::env::var("NET_LATENCY_MS").ok().and_then(|s| s.parse::<f64>().ok()).unwrap_or(1.0) * 1000.0) as u64,
        );
        let nfiles: usize = std::env::var("NET_FILES").ok().and_then(|s| s.parse().ok()).unwrap_or(400);
        let runs: usize = std::env::var("NET_RUNS").ok().and_then(|s| s.parse().ok()).unwrap_or(1);

        let mut impls: Vec<(String, Impl, PathBuf)> = Vec::new();
        if let Ok(list) = std::env::var("GO_MOUNT_BINS") {
            for item in list.split(',').filter(|s| !s.is_empty()) {
                let (label, path) = item.split_once('=').expect("GO_MOUNT_BINS: label=path,...");
                impls.push((label.to_string(), Impl::Go, PathBuf::from(path)));
            }
        } else if let Some(p) = common::mount::go_bin() {
            impls.push(("go".into(), Impl::Go, p));
        }
        impls.push(("rust".into(), Impl::Rust, rust_bin()));

        let dir = common::tmpdir().join("netshare");
        fs::create_dir_all(&dir).unwrap();
        let img = build_image(&dir);
        let size = fs::metadata(&img).unwrap().len();

        // The "share": a slow FUSE mount exposing the image.
        let share = dir.join("share");
        let _ = Command::new("fusermount3").arg("-u").arg("-z").arg(&share).status();
        fs::create_dir_all(&share).unwrap();
        let reads = Arc::new(AtomicU64::new(0));
        let fs_impl = SlowFs { file: File::open(&img).unwrap(), size, latency, reads: reads.clone() };
        let mut cfg = Config::default();
        cfg.mount_options = vec![MountOption::FSName("slowshare".into()), MountOption::RO];
        cfg.n_threads = Some(8);
        let session = fuser::spawn_mount(fs_impl, &share, &cfg).expect("mount slow share");
        let remote = share.join("image");

        let names = [
            "mount + list root",
            "open+read small files, cold",
            "open+read neighbouring files",
            "stat every entry (tree walk)",
            "sequential read 64 MiB",
        ];
        let mut rows: Vec<Row> = names.iter().map(|n| Row { name: n, cells: Vec::new() }).collect();
        let step = FILES / nfiles;
        for (label, imp, bin) in &impls {
            eprintln!("== {label}");
            let mut samples: Vec<Vec<(f64, u64)>> = vec![Vec::new(); names.len()];
            for _ in 0..runs {
                let work = dir.join(format!("work-{label}"));
                let _ = fs::remove_dir_all(&work);
                fs::create_dir_all(&work).unwrap();
                let mut k = 0;
                let mut measure = |samples: &mut Vec<Vec<(f64, u64)>>, f: &mut dyn FnMut()| {
                    let (r0, t0) = (reads.load(Ordering::Relaxed), Instant::now());
                    f();
                    samples[k].push((t0.elapsed().as_secs_f64(), reads.load(Ordering::Relaxed) - r0));
                    k += 1;
                };
                let mut m = None;
                measure(&mut samples, &mut || {
                    let mm = Mounted::with_bin(*imp, bin, &remote, &work, None).expect("mount");
                    fs::read_dir(mm.path("/")).unwrap().count();
                    m = Some(mm);
                });
                let m = m.unwrap();
                measure(&mut samples, &mut || {
                    for i in (0..FILES).step_by(step) {
                        read_all(&m.path(&small_path(i)));
                    }
                });
                measure(&mut samples, &mut || {
                    for i in (0..FILES).step_by(step) {
                        read_all(&m.path(&small_path(i + 1)));
                    }
                });
                measure(&mut samples, &mut || {
                    fn walk(d: &Path) -> usize {
                        let mut n = 0;
                        for e in fs::read_dir(d).unwrap() {
                            let e = e.unwrap();
                            let md = fs::symlink_metadata(e.path()).unwrap();
                            n += 1;
                            if md.is_dir() {
                                n += walk(&e.path());
                            }
                        }
                        n
                    }
                    walk(&m.path("/"));
                });
                measure(&mut samples, &mut || {
                    read_all(&m.path("game/big.bin"));
                });
                m.unmount();
            }
            for (row, s) in rows.iter_mut().zip(samples) {
                let mut t: Vec<f64> = s.iter().map(|x| x.0).collect();
                t.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let mut r: Vec<u64> = s.iter().map(|x| x.1).collect();
                r.sort();
                row.cells.push((t[t.len() / 2], r[r.len() / 2]));
            }
        }
        drop(session);

        println!(
            "## Image on a simulated network share ({:.1} ms per read, {nfiles} files per pass, median of {runs})\n",
            latency.as_secs_f64() * 1000.0
        );
        let mut head = String::from("| scenario |");
        let mut sep = String::from("|---|");
        for (label, _, _) in &impls {
            head += &format!(" {label}: time | {label}: reads |");
            sep += "---:|---:|";
        }
        println!("{head}\n{sep}");
        for row in &rows {
            let mut line = format!("| {} |", row.name);
            for (t, r) in &row.cells {
                line += &format!(" {:.0} ms | {r} |", t * 1000.0);
            }
            println!("{line}");
        }
    }
}
