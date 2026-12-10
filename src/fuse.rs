//! FUSE frontend (Linux/macOS, pure Rust via `fuser`, no libfuse needed).
//! Port of `fs.go` + `mount_linux.go`: maps inode-based FUSE requests onto
//! the path-based [`Overlay`].

use crate::dlog;
use crate::overlay::{Attr, FileType, OpenFile, OpenMode, Overlay};
use fuser::{
    AccessFlags, Config, Errno, FileAttr, FileHandle, Filesystem, FopenFlags, Generation, INodeNo, LockOwner,
    MountOption, OpenAccMode, OpenFlags, RenameFlags, ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory,
    ReplyEmpty, ReplyEntry, ReplyOpen, ReplyStatfs, ReplyWrite, Request, TimeOrNow, WriteFlags,
};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

const TTL: Duration = Duration::from_secs(1);

/// Maps an io::Error to an errno, by OS code or by kind.
pub fn errno(e: &io::Error) -> Errno {
    if let Some(c) = e.raw_os_error() {
        return Errno::from_i32(c);
    }
    use io::ErrorKind::*;
    Errno::from_i32(match e.kind() {
        NotFound => libc::ENOENT,
        PermissionDenied => libc::EACCES,
        AlreadyExists => libc::EEXIST,
        ReadOnlyFilesystem => libc::EROFS,
        DirectoryNotEmpty => libc::ENOTEMPTY,
        IsADirectory => libc::EISDIR,
        NotADirectory => libc::ENOTDIR,
        InvalidInput => libc::EINVAL,
        _ => libc::EIO,
    })
}

#[derive(Default)]
struct Inodes {
    by_path: HashMap<String, u64>,
    by_ino: HashMap<u64, String>,
    next: u64,
}

impl Inodes {
    fn get_or_insert(&mut self, path: &str) -> u64 {
        if let Some(&i) = self.by_path.get(path) {
            return i;
        }
        self.next += 1;
        let ino = self.next;
        self.by_path.insert(path.to_string(), ino);
        self.by_ino.insert(ino, path.to_string());
        ino
    }

    /// Re-points every path at or under `from` to live under `to`.
    fn rename(&mut self, from: &str, to: &str) {
        if let Some(ino) = self.by_path.remove(to) {
            self.by_ino.remove(&ino);
        }
        let prefix = format!("{from}/");
        let moved: Vec<(String, u64)> = self
            .by_path
            .iter()
            .filter(|(p, _)| *p == from || p.starts_with(&prefix))
            .map(|(p, &i)| (p.clone(), i))
            .collect();
        for (p, ino) in moved {
            self.by_path.remove(&p);
            let np = format!("{to}{}", &p[from.len()..]);
            self.by_path.insert(np.clone(), ino);
            self.by_ino.insert(ino, np);
        }
    }
}

pub struct OverlayFuse {
    ov: Arc<Overlay>,
    inodes: RwLock<Inodes>,
    handles: RwLock<HashMap<u64, Arc<OpenFile>>>,
    next_fh: AtomicU64,
    uid: u32,
    gid: u32,
}

fn child(parent: &str, name: &OsStr) -> String {
    let name = name.to_string_lossy();
    if parent == "/" { format!("/{name}") } else { format!("{parent}/{name}") }
}

fn ftype(k: FileType) -> fuser::FileType {
    match k {
        FileType::Dir => fuser::FileType::Directory,
        FileType::Symlink => fuser::FileType::Symlink,
        _ => fuser::FileType::RegularFile,
    }
}

impl OverlayFuse {
    pub fn new(ov: Arc<Overlay>) -> Self {
        let mut inodes = Inodes { next: 1, ..Default::default() };
        inodes.by_path.insert("/".into(), 1);
        inodes.by_ino.insert(1, "/".into());
        // SAFETY: getuid/getgid have no preconditions.
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        OverlayFuse { ov, inodes: RwLock::new(inodes), handles: RwLock::new(HashMap::new()), next_fh: AtomicU64::new(1), uid, gid }
    }

    fn path(&self, ino: INodeNo) -> Result<String, Errno> {
        self.inodes.read().unwrap().by_ino.get(&ino.0).cloned().ok_or(Errno::ENOENT)
    }

    fn file_attr(&self, ino: u64, a: &Attr) -> FileAttr {
        let perm = match (a.kind, a.perm) {
            (FileType::Dir, 0) => 0o755,
            (FileType::Symlink, _) => 0o777,
            (_, 0) => 0o644,
            (_, p) => p,
        };
        FileAttr {
            ino: INodeNo(ino),
            size: a.size,
            blocks: a.size.div_ceil(512),
            atime: a.atime,
            mtime: a.mtime,
            ctime: a.ctime,
            crtime: a.btime,
            kind: ftype(a.kind),
            perm: perm as u16,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        }
    }

    fn entry(&self, path: &str, reply: ReplyEntry) {
        match self.ov.stat(path) {
            Ok(a) => {
                let ino = self.inodes.write().unwrap().get_or_insert(path);
                reply.entry(&TTL, &self.file_attr(ino, &a), Generation(0));
            }
            Err(e) => reply.error(errno(&e)),
        }
    }

    fn store(&self, f: OpenFile) -> u64 {
        let fh = self.next_fh.fetch_add(1, Ordering::Relaxed);
        self.handles.write().unwrap().insert(fh, Arc::new(f));
        fh
    }

    fn handle(&self, fh: FileHandle) -> Result<Arc<OpenFile>, Errno> {
        self.handles.read().unwrap().get(&fh.0).cloned().ok_or(Errno::EBADF)
    }
}

fn open_mode(flags: i32) -> OpenMode {
    let acc = flags & libc::O_ACCMODE;
    OpenMode {
        write: acc == libc::O_WRONLY || acc == libc::O_RDWR,
        create: flags & libc::O_CREAT != 0,
        truncate: flags & libc::O_TRUNC != 0,
        exclusive: flags & libc::O_EXCL != 0,
        append: flags & libc::O_APPEND != 0,
    }
}

fn time(t: TimeOrNow) -> SystemTime {
    match t {
        TimeOrNow::SpecificTime(t) => t,
        TimeOrNow::Now => SystemTime::now(),
    }
}

macro_rules! tri {
    ($reply:ident, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return $reply.error(e.into()),
        }
    };
}

macro_rules! io_tri {
    ($reply:ident, $e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => return $reply.error(errno(&e)),
        }
    };
}

impl Filesystem for OverlayFuse {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let p = tri!(reply, self.path(parent));
        self.entry(&child(&p, name), reply);
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        if let Some(h) = fh.and_then(|fh| self.handle(fh).ok()) {
            if let Ok(a) = h.attr(&self.ov) {
                return reply.attr(&TTL, &self.file_attr(ino.0, &a));
            }
        }
        let p = tri!(reply, self.path(ino));
        let a = io_tri!(reply, self.ov.stat(&p));
        reply.attr(&TTL, &self.file_attr(ino.0, &a));
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let p = tri!(reply, self.path(ino));
        let h = fh.and_then(|fh| self.handle(fh).ok());
        if let Some(size) = size {
            if self.ov.read_only() {
                return reply.error(Errno::EROFS);
            }
            match &h {
                Some(h) if !h.is_dir() => io_tri!(reply, h.set_len(&self.ov, size)),
                _ => io_tri!(reply, self.ov.truncate(&p, size)),
            }
        }
        if let Some(m) = mode {
            io_tri!(reply, self.ov.chmod(&p, m));
        }
        if atime.is_some() || mtime.is_some() {
            let (a, m) = (atime.map(time), mtime.map(time));
            let done = h.as_ref().map(|h| h.set_times(a, m)).transpose();
            if !matches!(done, Ok(Some(true))) {
                io_tri!(reply, self.ov.set_times(&p, a, m));
            }
        }
        let a = match h.as_ref().map(|h| h.attr(&self.ov)) {
            Some(Ok(a)) => a,
            _ => io_tri!(reply, self.ov.stat(&p)),
        };
        reply.attr(&TTL, &self.file_attr(ino.0, &a));
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let p = tri!(reply, self.path(ino));
        let t = io_tri!(reply, self.ov.read_link(&p));
        reply.data(t.as_bytes());
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let p = child(&tri!(reply, self.path(parent)), name);
        io_tri!(reply, self.ov.mkdir(&p, mode & !umask & 0o7777));
        self.entry(&p, reply);
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let p = child(&tri!(reply, self.path(parent)), name);
        io_tri!(reply, self.ov.remove_file(&p));
        reply.ok();
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let p = child(&tri!(reply, self.path(parent)), name);
        io_tri!(reply, self.ov.remove_dir(&p));
        reply.ok();
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        _owner: fuser::Owner,
        reply: ReplyEntry,
    ) {
        let p = child(&tri!(reply, self.path(parent)), link_name);
        if self.ov.read_only() {
            return reply.error(Errno::EROFS);
        }
        io_tri!(reply, self.ov.symlink(&target.to_string_lossy(), &p));
        self.entry(&p, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<fuser::Owner>,
        reply: ReplyEmpty,
    ) {
        let src = child(&tri!(reply, self.path(parent)), name);
        let dst = child(&tri!(reply, self.path(newparent)), newname);
        if flags.contains(RenameFlags::RENAME_EXCHANGE) {
            return reply.error(Errno::from_i32(libc::EINVAL));
        }
        let replace = !flags.contains(RenameFlags::RENAME_NOREPLACE);
        io_tri!(reply, self.ov.rename(&src, &dst, replace));
        self.inodes.write().unwrap().rename(&src, &dst);
        let prefix = format!("{src}/");
        for h in self.handles.read().unwrap().values() {
            let mut hp = h.path.lock().unwrap();
            if *hp == src || hp.starts_with(&prefix) {
                *hp = format!("{dst}{}", &hp[src.len()..]);
            }
        }
        reply.ok();
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let p = tri!(reply, self.path(ino));
        let f = io_tri!(reply, self.ov.open(&p, open_mode(flags.0), 0o644));
        reply.opened(FileHandle(self.store(f)), FopenFlags::empty());
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        thread_local! {
            static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        let h = tri!(reply, self.handle(fh));
        h.follow_copy_up(&self.ov);
        BUF.with_borrow_mut(|buf| {
            if buf.len() < size as usize {
                buf.resize(size as usize, 0);
            }
            match h.read_at(&mut buf[..size as usize], offset) {
                Ok(n) => reply.data(&buf[..n]),
                Err(e) => reply.error(errno(&e)),
            }
        });
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let h = tri!(reply, self.handle(fh));
        let n = io_tri!(reply, h.write_at(&self.ov, data, offset));
        reply.written(n as u32);
    }

    fn flush(&self, _req: &Request, _ino: INodeNo, _fh: FileHandle, _lo: LockOwner, reply: ReplyEmpty) {
        reply.ok();
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        self.handles.write().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn fsync(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _datasync: bool, reply: ReplyEmpty) {
        let h = tri!(reply, self.handle(fh));
        io_tri!(reply, h.sync());
        reply.ok();
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let p = tri!(reply, self.path(ino));
        let f = io_tri!(reply, self.ov.open(&p, OpenMode::default(), 0));
        if !f.is_dir() {
            return reply.error(Errno::from_i32(libc::ENOTDIR));
        }
        reply.opened(FileHandle(self.store(f)), FopenFlags::empty());
    }

    fn readdir(&self, _req: &Request, ino: INodeNo, fh: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let p = tri!(reply, self.path(ino));
        let h = tri!(reply, self.handle(fh));
        dlog!("READDIR path={p:?} ofst={offset}");
        let mut cache = h.dir_cache.lock().unwrap();
        if offset == 0 || cache.is_none() {
            *cache = Some(io_tri!(reply, self.ov.read_dir(&p)));
        }
        let entries = cache.as_ref().unwrap();
        let parent_ino = {
            let (pp, _) = p.rsplit_once('/').unwrap_or(("", ""));
            let pp = if pp.is_empty() { "/" } else { pp };
            self.inodes.read().unwrap().by_path.get(pp).copied().unwrap_or(1)
        };
        let mut all: Vec<(u64, fuser::FileType, &str)> = vec![
            (ino.0, fuser::FileType::Directory, "."),
            (parent_ino, fuser::FileType::Directory, ".."),
        ];
        let mut inodes = self.inodes.write().unwrap();
        for (name, a) in entries.iter().skip((offset as usize).saturating_sub(2)) {
            let ino = inodes.get_or_insert(&child(&p, OsStr::new(name)));
            all.push((ino, ftype(a.kind), name));
        }
        drop(inodes);
        // `all` holds ".", ".." and the entries from index max(offset,2) on;
        // each entry's FUSE offset is its absolute index + 1.
        for (i, (ino, kind, name)) in all.into_iter().enumerate() {
            let abs = if i < 2 { i as u64 } else { offset.max(2) + (i as u64 - 2) };
            if abs < offset {
                continue;
            }
            if reply.add(INodeNo(ino), abs + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(&self, _req: &Request, _ino: INodeNo, fh: FileHandle, _flags: OpenFlags, reply: ReplyEmpty) {
        self.handles.write().unwrap().remove(&fh.0);
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        const BS: u64 = 4096;
        reply.statfs(self.ov.squash.size() / BS, 1 << 20, 1 << 20, 1 << 16, 1 << 16, BS as u32, 255, BS as u32);
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        _owner: fuser::Owner,
        reply: ReplyCreate,
    ) {
        let p = child(&tri!(reply, self.path(parent)), name);
        let mut m = open_mode(flags);
        m.create = true;
        let f = io_tri!(reply, self.ov.open(&p, m, mode & !umask & 0o7777));
        let a = io_tri!(reply, f.attr(&self.ov));
        let ino = self.inodes.write().unwrap().get_or_insert(&p);
        let fh = self.store(f);
        reply.created(&TTL, &self.file_attr(ino, &a), Generation(0), FileHandle(fh), FopenFlags::empty());
    }
}

fn config(read_only: bool) -> Config {
    let mut c = Config::default();
    c.mount_options = vec![MountOption::FSName("squashoverlay".into()), MountOption::DefaultPermissions];
    if read_only {
        c.mount_options.push(MountOption::RO);
    }
    // 4 dispatcher threads measured best: enough to overlap the kernel's
    // concurrent readahead requests, few enough to avoid contention (see
    // benches/compare.rs). Large reads are additionally decompressed in
    // parallel inside FileReader::read_at.
    c.n_threads = Some(std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(4));
    c
}

/// Mounts the overlay at `mountpoint` and blocks until it is unmounted.
pub fn mount(ov: Arc<Overlay>, mountpoint: &Path) -> io::Result<()> {
    let ro = ov.read_only();
    fuser::mount(OverlayFuse::new(ov), mountpoint, &config(ro))
}

/// Mounts in a background thread; dropping the session unmounts.
pub fn spawn_mount(ov: Arc<Overlay>, mountpoint: &Path) -> io::Result<fuser::BackgroundSession> {
    let ro = ov.read_only();
    fuser::spawn_mount(OverlayFuse::new(ov), mountpoint, &config(ro))
}

#[allow(unused)]
fn _assert_acc(_: OpenAccMode) {}
