//! Platform-independent overlay logic: a read-only squashfs lower layer plus
//! a persistent writable upper directory, with Docker/OCI whiteouts
//! (`.wh.<name>` hides a lower entry, `.wh..wh..opq` makes a directory opaque).
//!
//! Paths are overlay paths: rooted, '/' or '\\' separated ("/dir/file").
//! Both frontends (FUSE on Linux, WinFsp on Windows) are thin adapters over
//! [`Overlay`].

use crate::dlog;
use crate::layer::{SqStat, SquashLayer};
use crate::squashfs::{FileReader, Kind};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const WHITEOUT_PREFIX: &str = ".wh.";
pub const OPAQUE_WHITEOUT: &str = ".wh..wh..opq";
/// Prefix of temporary copy-up files. Starts with ".wh." so it is never listed.
const TMP_PREFIX: &str = ".wh..wh..tmp.";

/// Paths hidden from directory listings in Windows mode (Wine prefix
/// internals that must not leak through the drive; see overlay_windows.go).
pub const WINDOWS_HIDDEN: &[&str] =
    &["/dosdevices", "/drive_c/windows", "/.update-timestamp", "/system.reg", "/user.reg", "/userdef.reg"];

#[derive(Debug, Clone)]
pub struct Options {
    /// Deduplicate upper/lower directory entries case-insensitively (Windows).
    pub case_insensitive: bool,
    /// Follow symlinks when reporting metadata (Windows has no POSIX symlinks).
    pub follow_symlinks: bool,
    /// Absolute overlay paths hidden from listings (compared case-insensitively).
    pub hidden: Vec<String>,
}

impl Options {
    pub fn linux() -> Self {
        Options { case_insensitive: false, follow_symlinks: false, hidden: Vec::new() }
    }
    pub fn windows() -> Self {
        Options {
            case_insensitive: true,
            follow_symlinks: true,
            hidden: WINDOWS_HIDDEN.iter().map(|s| s.to_string()).collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileType {
    Dir,
    File,
    Symlink,
    Other,
}

/// Unified metadata for an entry from either layer.
#[derive(Debug, Clone)]
pub struct Attr {
    pub kind: FileType,
    pub size: u64,
    pub perm: u32,
    pub mtime: SystemTime,
    pub atime: SystemTime,
    pub ctime: SystemTime,
    pub btime: SystemTime,
    pub in_upper: bool,
}

impl Attr {
    pub fn is_dir(&self) -> bool {
        self.kind == FileType::Dir
    }

    fn from_sq(s: &SqStat) -> Self {
        let t = UNIX_EPOCH + Duration::from_secs(s.mtime as u64);
        let kind = match s.kind {
            Kind::Dir => FileType::Dir,
            Kind::File => FileType::File,
            Kind::Symlink => FileType::Symlink,
            _ => FileType::Other,
        };
        Attr { kind, size: if kind == FileType::Dir { 0 } else { s.size }, perm: s.perm as u32, mtime: t, atime: t, ctime: t, btime: t, in_upper: false }
    }

    pub fn from_meta(m: &fs::Metadata) -> Self {
        let ft = m.file_type();
        let kind = if ft.is_dir() {
            FileType::Dir
        } else if ft.is_symlink() {
            FileType::Symlink
        } else if ft.is_file() {
            FileType::File
        } else {
            FileType::Other
        };
        let mtime = m.modified().unwrap_or(UNIX_EPOCH);
        #[cfg(unix)]
        let (perm, ctime) = {
            use std::os::unix::fs::MetadataExt;
            (m.mode() & 0o7777, UNIX_EPOCH + Duration::new(m.ctime().max(0) as u64, m.ctime_nsec().clamp(0, 999_999_999) as u32))
        };
        #[cfg(not(unix))]
        let (perm, ctime) = (if m.permissions().readonly() { 0o444 } else { 0o666 } | if ft.is_dir() { 0o111 } else { 0 }, mtime);
        Attr {
            kind,
            size: if kind == FileType::Dir { 0 } else { m.len() },
            perm,
            mtime,
            atime: m.accessed().unwrap_or(mtime),
            ctime,
            btime: m.created().unwrap_or(mtime),
            in_upper: true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct OpenMode {
    pub write: bool,
    pub create: bool,
    pub truncate: bool,
    pub exclusive: bool,
    pub append: bool,
}

pub fn erofs() -> io::Error {
    io::Error::new(io::ErrorKind::ReadOnlyFilesystem, "read-only file system")
}
fn not_found() -> io::Error {
    io::Error::from(io::ErrorKind::NotFound)
}

/// The overlay filesystem.
pub struct Overlay {
    pub squash: SquashLayer,
    upper: Option<PathBuf>,
    pub opts: Options,
    /// Serialises copy-ups so two handles never copy the same file twice.
    copy_lock: Mutex<()>,
    tmp_counter: AtomicU64,
    /// Names in the upper directories, read once per directory.
    index: UpperIndex,
}

/// The names of the upper layer's directories (entries, whiteouts, opaque
/// markers), each directory read once on first use, `None` for one the upper
/// layer does not have. A lookup of a lower-only path then costs no file system
/// call: on Windows each one goes through NTFS and Defender's filter (~30 us),
/// ~5 per lookup made Rust's tree walk slower than Go's (which skips the
/// ancestors' whiteout and opaque checks).
///
/// Every change of the upper layer through the overlay clears it (they are
/// rare: saves, copy-ups); changes made by other programs in the upper directory
/// while mounted are not seen (unsupported, as with Linux overlayfs).
#[derive(Default)]
struct UpperIndex {
    dirs: Mutex<HashMap<String, Option<Arc<HashSet<String>>>>>,
    /// Bumped by every change: a listing read across a change is not kept.
    generation: AtomicU64,
}

/// Splits an overlay path into normalised components.
pub fn components(p: &str) -> Vec<&str> {
    p.split(['/', '\\']).filter(|c| !c.is_empty() && *c != ".").collect()
}

/// Normalises an overlay path to "/a/b" form ("/" for the root).
pub fn normalize(p: &str) -> String {
    let c = components(p);
    if c.is_empty() { "/".into() } else { format!("/{}", c.join("/")) }
}

fn parent_and_name(p: &str) -> (String, String) {
    let c = components(p);
    match c.split_last() {
        Some((name, parent)) => {
            (if parent.is_empty() { "/".into() } else { format!("/{}", parent.join("/")) }, name.to_string())
        }
        None => ("/".into(), String::new()),
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

fn exists_nofollow(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

impl Overlay {
    pub fn new(squash: SquashLayer, upper: Option<PathBuf>, opts: Options) -> Self {
        Overlay { squash, upper, opts, copy_lock: Mutex::new(()), tmp_counter: AtomicU64::new(0), index: UpperIndex::default() }
    }

    // ── upper index ──────────────────────────────────────────────────

    /// Index key of a name (case-folded on a case-insensitive upper directory).
    fn name_key(&self, name: &str) -> String {
        if self.opts.case_insensitive { name.to_lowercase() } else { name.to_string() }
    }

    /// The names in upper directory `dir` (components), `None` if the upper
    /// layer has no such directory.
    fn upper_names(&self, dir: &[&str]) -> Option<Arc<HashSet<String>>> {
        let upper = self.upper.as_deref()?;
        let key = self.name_key(&dir.join("/"));
        if let Some(v) = self.index.dirs.lock().unwrap().get(&key) {
            return v.clone();
        }
        let generation = self.index.generation.load(Ordering::Acquire);
        let mut path = upper.to_path_buf();
        path.extend(dir);
        let names = fs::read_dir(&path)
            .ok()
            .map(|rd| Arc::new(rd.flatten().map(|e| self.name_key(&e.file_name().to_string_lossy())).collect::<HashSet<_>>()));
        let mut dirs = self.index.dirs.lock().unwrap();
        if self.index.generation.load(Ordering::Acquire) == generation {
            dirs.insert(key, names.clone());
        }
        names
    }

    /// Whether upper directory `dir` holds an entry `name` (index only).
    fn upper_has(&self, dir: &[&str], name: &str) -> bool {
        self.upper_names(dir).is_some_and(|n| n.contains(&self.name_key(name)))
    }

    /// The upper layer changed through the overlay: listings read again.
    fn upper_changed(&self) {
        let mut dirs = self.index.dirs.lock().unwrap();
        self.index.generation.fetch_add(1, Ordering::AcqRel);
        dirs.clear();
    }

    /// Whether the lower entry spelled `comps` is visible through the upper
    /// layer: no ancestor directory is opaque and no component is whited out.
    /// The walk stops at the first upper directory that does not exist: the
    /// markers of the deeper components would live inside it.
    fn spelling_visible(&self, comps: &[&str]) -> bool {
        for (i, name) in comps.iter().enumerate() {
            let Some(names) = self.upper_names(&comps[..i]) else {
                return true;
            };
            if names.contains(OPAQUE_WHITEOUT) || names.contains(&self.name_key(&format!("{WHITEOUT_PREFIX}{name}"))) {
                return false;
            }
        }
        true
    }

    pub fn read_only(&self) -> bool {
        self.upper.is_none()
    }

    pub fn upper_dir(&self) -> Option<&Path> {
        self.upper.as_deref()
    }

    /// OS path of `p` inside the upper directory.
    pub fn upper_path(&self, p: &str) -> Option<PathBuf> {
        let mut out = self.upper.clone()?;
        for c in components(p) {
            out.push(c);
        }
        Some(out)
    }

    fn need_upper(&self) -> io::Result<&Path> {
        self.upper.as_deref().ok_or_else(erofs)
    }

    fn upper_meta(&self, p: &str) -> Option<fs::Metadata> {
        // absent from the index: no file system call
        if let Some((name, dir)) = components(p).split_last() {
            if !self.upper_has(dir, name) {
                return None;
            }
        }
        let up = self.upper_path(p)?;
        if self.opts.follow_symlinks { fs::metadata(&up).ok() } else { fs::symlink_metadata(&up).ok() }
    }

    // ── whiteouts ────────────────────────────────────────────────────

    fn whiteout_path(&self, p: &str) -> Option<PathBuf> {
        let (parent, name) = parent_and_name(p);
        if name.is_empty() {
            return None;
        }
        let mut wp = self.upper_path(&parent)?;
        wp.push(format!("{WHITEOUT_PREFIX}{name}"));
        Some(wp)
    }

    /// Reports whether `p` itself carries a whiteout (exact or canonical case).
    pub fn has_whiteout(&self, p: &str) -> bool {
        if components(p).is_empty() || self.upper.is_none() {
            return false;
        }
        let marked = |p: &str| {
            let c = components(p);
            c.split_last().is_some_and(|(name, dir)| self.upper_has(dir, &format!("{WHITEOUT_PREFIX}{name}")))
        };
        if marked(p) {
            return true;
        }
        let canon = self.squash.resolve_path(p);
        canon != p && marked(&canon)
    }

    /// Reports whether the lower-layer entry at `p` is visible, i.e. neither
    /// `p` nor any ancestor is whited out, and no ancestor is opaque.
    pub fn lower_visible(&self, p: &str) -> bool {
        if self.upper.is_none() {
            return true;
        }
        let exact = components(p);
        if !self.spelling_visible(&exact) {
            return false;
        }
        // The canonical (archive-cased) spelling names other upper paths only
        // on a case-sensitive upper directory: on Windows (NTFS) they are the
        // same files, already checked.
        if cfg!(windows) {
            return true;
        }
        let canon_s = self.squash.resolve_path(p);
        let canon = components(&canon_s);
        canon == exact || canon.len() != exact.len() || self.spelling_visible(&canon)
    }

    fn lower_stat(&self, p: &str) -> Option<SqStat> {
        let st = if self.opts.follow_symlinks { self.squash.stat(p) } else { self.squash.lstat(p) };
        st.ok().filter(|_| self.lower_visible(p))
    }

    fn create_whiteout(&self, p: &str) -> io::Result<()> {
        let wp = self.whiteout_path(p).ok_or_else(erofs)?;
        if let Some(d) = wp.parent() {
            fs::create_dir_all(d)?;
        }
        let r = File::create(&wp).map(|_| ());
        self.upper_changed();
        r
    }

    /// Removes the whiteout for `p` (exact and canonical case).
    fn remove_whiteout(&self, p: &str) {
        if let Some(w) = self.whiteout_path(p) {
            let _ = fs::remove_file(w);
        }
        let canon = self.squash.resolve_path(p);
        if canon != p {
            if let Some(w) = self.whiteout_path(&canon) {
                let _ = fs::remove_file(w);
            }
        }
        self.upper_changed();
    }

    fn make_opaque(&self, dir: &str) -> io::Result<()> {
        let d = self.upper_path(dir).ok_or_else(erofs)?;
        let r = File::create(d.join(OPAQUE_WHITEOUT)).map(|_| ());
        self.upper_changed();
        r
    }

    // ── metadata ─────────────────────────────────────────────────────

    /// Upper layer first, then whiteout check, then squashfs.
    pub fn stat(&self, p: &str) -> io::Result<Attr> {
        if let Some(m) = self.upper_meta(p) {
            return Ok(Attr::from_meta(&m));
        }
        if components(p).is_empty() {
            return self.squash.stat("/").map(|s| Attr::from_sq(&s));
        }
        self.lower_stat(p).map(|s| Attr::from_sq(&s)).ok_or_else(not_found)
    }

    pub fn exists(&self, p: &str) -> bool {
        self.stat(p).is_ok()
    }

    /// Merged directory listing: sorted (name, attr) pairs, whiteouts applied,
    /// upper entries shadowing lower ones.
    pub fn read_dir(&self, p: &str) -> io::Result<Vec<(String, Attr)>> {
        let dir_attr = self.stat(p)?;
        if !dir_attr.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory"));
        }
        let norm = normalize(p);
        let key = |n: &str| if self.opts.case_insensitive { n.to_lowercase() } else { n.to_string() };
        let hidden = |name: &str| {
            !self.opts.hidden.is_empty() && {
                let child = join(&norm, name);
                self.opts.hidden.iter().any(|h| h.eq_ignore_ascii_case(&child))
            }
        };
        let mut seen = std::collections::HashSet::new();
        let mut whiteouts = std::collections::HashSet::new();
        let mut opaque = false;
        let mut out: Vec<(String, Attr)> = Vec::new();

        let in_upper = self.upper_names(&components(&norm)).is_some();
        if let Some(up) = self.upper_path(p).filter(|_| in_upper) {
            if let Ok(rd) = fs::read_dir(&up) {
                for de in rd.flatten() {
                    let name = de.file_name().to_string_lossy().into_owned();
                    if hidden(&name) {
                        continue;
                    }
                    if name == OPAQUE_WHITEOUT {
                        opaque = true;
                    } else if let Some(target) = name.strip_prefix(WHITEOUT_PREFIX) {
                        whiteouts.insert(target.to_lowercase());
                    } else {
                        let meta = if self.opts.follow_symlinks { fs::metadata(de.path()) } else { de.metadata() };
                        if let Ok(m) = meta {
                            seen.insert(key(&name));
                            out.push((name, Attr::from_meta(&m)));
                        }
                    }
                }
            }
        }

        if !opaque && self.lower_visible(&norm) {
            if let Ok(entries) = self.squash.read_dir(&norm, self.opts.follow_symlinks) {
                for (name, st) in entries {
                    if hidden(&name) || seen.contains(&key(&name)) || whiteouts.contains(&name.to_lowercase()) {
                        continue;
                    }
                    out.push((name, Attr::from_sq(&st)));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(out)
    }

    /// The entry `name` of directory `dir` as [`Self::read_dir`] lists it (the same
    /// whiteouts, opaque directories and hidden paths; a lower entry with its spelling in
    /// the image), without the whole listing: a lookup of one name in a directory of
    /// thousands (a game's FindFirstFile on each file it opens) read it all each time.
    /// The name the upper layer's entry for `p` is spelled with (its directory's listing).
    fn upper_spelling(&self, p: &str) -> Option<String> {
        let up = self.upper_path(p)?;
        let want = up.file_name()?.to_string_lossy().into_owned();
        fs::read_dir(up.parent()?).ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).find(|n| n.eq_ignore_ascii_case(&want))
    }

    pub fn dir_entry(&self, dir: &str, name: &str) -> Option<(String, Attr)> {
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
            return None;
        }
        if name == OPAQUE_WHITEOUT || name.starts_with(WHITEOUT_PREFIX) {
            return None;
        }
        let child = join(&normalize(dir), name);
        if self.opts.hidden.iter().any(|h| h.eq_ignore_ascii_case(&child)) {
            return None;
        }
        if let Some(m) = self.upper_meta(&child) {
            // its own spelling, not the query's: WinFsp upper-cases the patterns of a
            // case-insensitive drive (Dance Dance Revolution 2013's AVS, case-sensitive with
            // posix=1, read nothing of its /dev/nvram after GetLongPathName spelled it DEV\NVRAM)
            let spelled = self.upper_spelling(&child).unwrap_or_else(|| name.to_string());
            return Some((spelled, Attr::from_meta(&m)));
        }
        // a dangling link: listed as itself
        let st = self.lower_stat(&child).or_else(|| self.squash.lstat(&child).ok().filter(|_| self.lower_visible(&child)))?;
        let canon = self.squash.resolve_path(&child);
        let spelled = components(&canon).last().map_or_else(|| name.to_string(), |n| n.to_string());
        Some((spelled, Attr::from_sq(&st)))
    }

    pub fn read_link(&self, p: &str) -> io::Result<String> {
        if let Some(up) = self.upper_path(p) {
            if exists_nofollow(&up) {
                return fs::read_link(up).map(|t| t.to_string_lossy().into_owned());
            }
        }
        if !self.lower_visible(p) {
            return Err(not_found());
        }
        self.squash.read_link(p)
    }

    // ── copy-up ──────────────────────────────────────────────────────

    /// A new entry's parent must be a directory of the merged view, as on a real file system:
    /// the upper directories made for it would otherwise turn a lower file into a directory
    /// (Left 4 Dead Survivors creates `left4dead2.exe\platform\config`: its executable
    /// disappeared from the drive).
    fn parent_is_dir(&self, p: &str) -> io::Result<()> {
        let (parent, _) = parent_and_name(p);
        if components(&parent).is_empty() || self.stat(&parent).is_ok_and(|a| a.is_dir()) {
            Ok(())
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn ensure_upper_parent(&self, p: &str) -> io::Result<PathBuf> {
        self.need_upper()?;
        let (parent, _) = parent_and_name(p);
        let up = self.upper_path(&parent).ok_or_else(erofs)?;
        let r = fs::create_dir_all(&up);
        self.upper_changed();
        r?;
        Ok(self.upper_path(p).unwrap())
    }

    fn tmp_path(&self, dir: &Path) -> PathBuf {
        let n = self.tmp_counter.fetch_add(1, Ordering::Relaxed);
        dir.join(format!("{TMP_PREFIX}{}.{n}", std::process::id()))
    }

    /// Copies the lower file `src` to the upper path of `dst` (atomic: data is
    /// written to a temporary file and renamed into place, so a failed copy
    /// never leaves a truncated file behind).
    pub fn copy_up_at(&self, src: &str, dst: &str) -> io::Result<()> {
        let st = self.squash.stat(src)?;
        let up = self.ensure_upper_parent(dst)?;
        let tmp = self.tmp_path(up.parent().unwrap());
        let res = (|| {
            let f = File::create(&tmp)?;
            self.squash.copy_to_file(src, &f)?;
            let mtime = UNIX_EPOCH + Duration::from_secs(st.mtime as u64);
            let _ = f.set_times(fs::FileTimes::new().set_modified(mtime).set_accessed(mtime));
            drop(f);
            set_perm(&tmp, if st.perm == 0 { 0o644 } else { st.perm as u32 });
            fs::rename(&tmp, &up)
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        self.upper_changed();
        dlog!("copy_up {src:?} -> {dst:?}: {res:?}");
        res
    }

    /// Makes sure regular file `p` exists in the upper layer (copying it up
    /// from squashfs if needed) and returns its upper path.
    pub fn copy_up(&self, p: &str) -> io::Result<PathBuf> {
        let up = self.upper_path(p).ok_or_else(erofs)?;
        let _g = self.copy_lock.lock().unwrap();
        if !exists_nofollow(&up) {
            if self.lower_stat(p).is_none() {
                return Err(not_found());
            }
            self.copy_up_at(p, p)?;
        }
        Ok(up)
    }

    /// Recursively materialises the merged content of directory `p` in the
    /// upper layer (used before renaming a directory that has lower content).
    fn copy_up_tree(&self, p: &str) -> io::Result<()> {
        let up = self.upper_path(p).ok_or_else(erofs)?;
        let r = fs::create_dir_all(&up);
        self.upper_changed();
        r?;
        for (name, attr) in self.read_dir(p)? {
            let child = join(&normalize(p), &name);
            if attr.in_upper && attr.kind != FileType::Dir {
                continue;
            }
            match attr.kind {
                FileType::Dir => self.copy_up_tree(&child)?,
                FileType::File => {
                    self.copy_up(&child)?;
                }
                FileType::Symlink => {
                    #[cfg(unix)]
                    {
                        let t = self.squash.read_link(&child)?;
                        let r = std::os::unix::fs::symlink(t, up.join(&name));
                        self.upper_changed();
                        r?;
                    }
                }
                FileType::Other => {}
            }
        }
        Ok(())
    }

    // ── open / create ────────────────────────────────────────────────

    /// Opens an existing entry or creates a file, per `mode`.
    pub fn open(&self, p: &str, mode: OpenMode, perm: u32) -> io::Result<OpenFile> {
        if (mode.write || mode.create || mode.truncate) && self.read_only() {
            return Err(erofs());
        }
        let existing = self.stat(p);
        match existing {
            Ok(_) if mode.create && mode.exclusive => Err(io::ErrorKind::AlreadyExists.into()),
            Ok(a) if a.is_dir() => Ok(OpenFile::dir(p)),
            Ok(a) if a.in_upper => {
                let up = self.upper_path(p).unwrap();
                let f = open_upper(&up, mode)?;
                Ok(OpenFile::upper(p, f))
            }
            Ok(_) if mode.truncate => {
                // Truncating a lower file: no need to copy its data up.
                let up = self.ensure_upper_parent(p)?;
                let _g = self.copy_lock.lock().unwrap();
                let f = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&up);
                self.upper_changed();
                Ok(OpenFile::upper(p, f?))
            }
            Ok(_) => {
                let generation = self.index.generation.load(Ordering::Acquire);
                let reader = self.squash.open_file(p)?;
                let f = OpenFile::lower(p, reader);
                f.seen_generation.store(generation, Ordering::Relaxed);
                Ok(f)
            }
            Err(_) if mode.create => self.create(p, perm).map(|f| OpenFile::upper(p, f)),
            Err(e) => Err(e),
        }
    }

    /// Creates (or truncates) a regular file in the upper layer.
    pub fn create(&self, p: &str, perm: u32) -> io::Result<File> {
        self.parent_is_dir(p)?;
        let up = self.ensure_upper_parent(p)?;
        self.remove_whiteout(p);
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(perm);
        }
        let _ = perm;
        let r = o.open(up);
        self.upper_changed();
        r
    }

    pub fn mkdir(&self, p: &str, perm: u32) -> io::Result<()> {
        self.need_upper()?;
        if self.exists(p) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        self.parent_is_dir(p)?;
        let up = self.upper_path(p).unwrap();
        let r = fs::create_dir_all(&up);
        self.upper_changed();
        r?;
        set_perm(&up, perm | 0o700);
        // Re-creating a deleted lower directory must not resurrect its old
        // content: mark the new directory opaque.
        let had_lower = self.squash.stat(p).is_ok_and(|s| s.kind == Kind::Dir);
        self.remove_whiteout(p);
        if had_lower {
            self.make_opaque(p)?;
        }
        Ok(())
    }

    #[cfg(unix)]
    pub fn symlink(&self, target: &str, p: &str) -> io::Result<()> {
        if self.exists(p) {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let up = self.ensure_upper_parent(p)?;
        self.remove_whiteout(p);
        let r = std::os::unix::fs::symlink(target, up);
        self.upper_changed();
        r
    }

    // ── deletion ─────────────────────────────────────────────────────

    /// Removes a non-directory entry.
    pub fn remove_file(&self, p: &str) -> io::Result<()> {
        self.need_upper()?;
        let a = self.stat(p)?;
        if a.is_dir() {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory"));
        }
        self.remove_entry(p, false)
    }

    /// Removes an empty directory.
    pub fn remove_dir(&self, p: &str) -> io::Result<()> {
        self.need_upper()?;
        let a = self.stat(p)?;
        if !a.is_dir() {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory"));
        }
        if components(p).is_empty() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "cannot remove root"));
        }
        if !self.read_dir(p)?.is_empty() {
            return Err(io::Error::new(io::ErrorKind::DirectoryNotEmpty, "directory not empty"));
        }
        self.remove_entry(p, true)
    }

    /// Removes whatever is at `p` (file or directory) in the upper layer and
    /// plants a whiteout if a lower entry would otherwise show through.
    fn remove_entry(&self, p: &str, dir: bool) -> io::Result<()> {
        if let Some(up) = self.upper_path(p) {
            if let Ok(m) = fs::symlink_metadata(&up) {
                let r = if m.is_dir() && dir {
                    // Only whiteouts / opaque markers can remain inside.
                    fs::remove_dir_all(&up)
                } else {
                    fs::remove_file(&up)
                };
                self.upper_changed();
                r?;
            }
        }
        if self.squash.lstat(p).is_ok() && self.lower_visible(p) {
            self.create_whiteout(&self.squash.resolve_path(p))?;
        }
        dlog!("remove {p:?}");
        Ok(())
    }

    // ── rename ───────────────────────────────────────────────────────

    pub fn rename(&self, src: &str, dst: &str, replace: bool) -> io::Result<()> {
        self.need_upper()?;
        let (src, dst) = (normalize(src), normalize(dst));
        let sa = self.stat(&src)?;
        self.parent_is_dir(&dst)?;
        let same_entry = if self.opts.case_insensitive {
            src.to_lowercase() == dst.to_lowercase()
        } else {
            src == dst
        };
        if src == dst {
            return Ok(());
        }
        if !same_entry {
            if let Ok(da) = self.stat(&dst) {
                if da.is_dir() {
                    if !sa.is_dir() {
                        return Err(io::Error::new(io::ErrorKind::IsADirectory, "target is a directory"));
                    }
                    // An empty target directory may always be replaced (see
                    // patches/004-gofs-rename-over-empty-dir.patch).
                    self.remove_dir(&dst).map_err(|e| {
                        if e.kind() == io::ErrorKind::DirectoryNotEmpty {
                            if replace { e } else { io::ErrorKind::AlreadyExists.into() }
                        } else {
                            e
                        }
                    })?;
                } else {
                    if !replace {
                        return Err(io::ErrorKind::AlreadyExists.into());
                    }
                    if sa.is_dir() {
                        return Err(io::Error::new(io::ErrorKind::NotADirectory, "target is not a directory"));
                    }
                    self.remove_entry(&dst, false)?;
                }
            }
        }

        // Materialise the source in the upper layer, then move it.
        let src_lower = self.squash.lstat(&src).is_ok() && self.lower_visible(&src);
        if sa.is_dir() {
            if src_lower {
                self.copy_up_tree(&src)?;
            }
        } else if !sa.in_upper {
            self.copy_up(&src)?;
        }
        let src_up = self.upper_path(&src).unwrap();
        let dst_up = self.ensure_upper_parent(&dst)?;
        self.remove_whiteout(&dst);
        let r = fs::rename(&src_up, &dst_up);
        self.upper_changed();
        r?;
        if src_lower {
            self.create_whiteout(&self.squash.resolve_path(&src))?;
        }
        if sa.is_dir() && self.squash.stat(&dst).is_ok_and(|s| s.kind == Kind::Dir) {
            self.make_opaque(&dst)?;
        }
        dlog!("rename {src:?} -> {dst:?}");
        Ok(())
    }

    // ── attributes ───────────────────────────────────────────────────

    pub fn truncate(&self, p: &str, size: u64) -> io::Result<()> {
        self.need_upper()?;
        let a = self.stat(p)?;
        if a.is_dir() {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory"));
        }
        let up = if !a.in_upper && size == 0 {
            let up = self.ensure_upper_parent(p)?;
            let r = File::create(&up);
            self.upper_changed();
            r?;
            up
        } else {
            self.copy_up(p)?
        };
        OpenOptions::new().write(true).open(up)?.set_len(size)
    }

    /// Changes permissions of an upper entry; lower-only entries silently
    /// accept the request (as in the Go version).
    pub fn chmod(&self, p: &str, perm: u32) -> io::Result<()> {
        if let Some(up) = self.upper_path(p) {
            if exists_nofollow(&up) {
                set_perm(&up, perm);
            }
        }
        Ok(())
    }

    pub fn set_times(&self, p: &str, atime: Option<SystemTime>, mtime: Option<SystemTime>) -> io::Result<()> {
        if let Some(up) = self.upper_path(p) {
            if exists_nofollow(&up) {
                let mut t = fs::FileTimes::new();
                if let Some(a) = atime {
                    t = t.set_accessed(a);
                }
                if let Some(m) = mtime {
                    t = t.set_modified(m);
                }
                let f = if fs::metadata(&up)?.is_dir() { File::open(&up)? } else { OpenOptions::new().write(true).open(&up)? };
                return f.set_times(t);
            }
        }
        Ok(())
    }
}

fn open_upper(up: &Path, mode: OpenMode) -> io::Result<File> {
    // Windows: opened read-write when it can be, even for reading. With Windows'
    // cache on (winfsp::MountOptions::file_info_timeout), WinFsp writes a file's
    // cached pages through any of its opens, a read-only one included: the data
    // written by another open was lost when that write failed.
    if cfg!(windows) && !(mode.write || mode.truncate || mode.append) {
        if let Ok(f) = OpenOptions::new().read(true).write(true).open(up) {
            return Ok(f);
        }
    }
    let mut o = OpenOptions::new();
    o.read(true);
    if mode.write || mode.truncate || mode.append {
        o.write(true);
    }
    if mode.truncate {
        o.truncate(true);
    }
    match o.open(up) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied && !(mode.write || mode.truncate) => {
            OpenOptions::new().write(true).open(up)
        }
        r => r,
    }
}

fn set_perm(p: &Path, perm: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(p, fs::Permissions::from_mode(perm & 0o7777));
    }
    #[cfg(not(unix))]
    let _ = (p, perm);
}

enum Backing {
    Dir,
    Upper(File),
    Lower(FileReader),
}

/// An open file or directory handle. Lower files are copied up lazily on the
/// first write/truncate, so opening for write without writing costs nothing.
pub struct OpenFile {
    /// Current overlay path (frontends update it on rename).
    pub path: Mutex<String>,
    /// Path of the lower file this handle reads from (for copy-up).
    lower_src: String,
    backing: RwLock<Backing>,
    /// Lower handles: the upper index generation when the handle last looked for an
    /// upper copy of its file (`follow_copy_up`).
    seen_generation: AtomicU64,
    /// Cached merged directory listing (directories only).
    pub dir_cache: Mutex<Option<Vec<(String, Attr)>>>,
}

impl OpenFile {
    fn new(p: &str, b: Backing) -> Self {
        OpenFile {
            path: Mutex::new(normalize(p)),
            lower_src: normalize(p),
            backing: RwLock::new(b),
            seen_generation: AtomicU64::new(0),
            dir_cache: Mutex::new(None),
        }
    }
    fn dir(p: &str) -> Self {
        Self::new(p, Backing::Dir)
    }
    fn upper(p: &str, f: File) -> Self {
        Self::new(p, Backing::Upper(f))
    }
    fn lower(p: &str, r: FileReader) -> Self {
        Self::new(p, Backing::Lower(r))
    }

    pub fn is_dir(&self) -> bool {
        matches!(*self.backing.read().unwrap(), Backing::Dir)
    }
    pub fn is_lower(&self) -> bool {
        matches!(*self.backing.read().unwrap(), Backing::Lower(_))
    }
    pub fn path(&self) -> String {
        self.path.lock().unwrap().clone()
    }

    pub fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        match &*self.backing.read().unwrap() {
            Backing::Dir => Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
            Backing::Lower(r) => r.read_at(buf, off),
            Backing::Upper(f) => read_full_at(f, buf, off),
        }
    }

    /// A lower-backed handle switched to the upper layer's copy of its file when
    /// another open copied it up since: its reads returned the image's data (with
    /// Windows' cache on, WinFsp reads and writes a file's pages through any of its
    /// opens, the oldest one included).
    pub fn follow_copy_up(&self, ov: &Overlay) {
        let generation = ov.index.generation.load(Ordering::Acquire);
        if self.seen_generation.swap(generation, Ordering::AcqRel) == generation || !self.is_lower() {
            return;
        }
        let path = self.path();
        if !ov.upper_meta(&path).is_some_and(|m| m.is_file()) {
            return;
        }
        let Some(up) = ov.upper_path(&path) else { return };
        let mut b = self.backing.write().unwrap();
        if !matches!(*b, Backing::Lower(_)) {
            return;
        }
        if let Ok(f) = open_upper(&up, OpenMode::default()) {
            dlog!("{path:?}: reads from the upper copy (copied up by another open)");
            *b = Backing::Upper(f);
        }
    }

    /// Switches a lower-backed handle to the upper layer.
    fn upgrade(&self, ov: &Overlay, empty: bool) -> io::Result<()> {
        let mut b = self.backing.write().unwrap();
        if !matches!(*b, Backing::Lower(_)) {
            return Ok(());
        }
        let path = self.path();
        let up = ov.upper_path(&path).ok_or_else(erofs)?;
        if empty {
            let _g = ov.copy_lock.lock().unwrap();
            if !exists_nofollow(&up) {
                ov.ensure_upper_parent(&path)?;
                let r = File::create(&up);
                ov.upper_changed();
                r?;
            }
        } else {
            let _g = ov.copy_lock.lock().unwrap();
            if !exists_nofollow(&up) {
                ov.copy_up_at(&self.lower_src, &path)?;
            }
        }
        ov.remove_whiteout(&path);
        *b = Backing::Upper(OpenOptions::new().read(true).write(true).open(&up)?);
        Ok(())
    }

    pub fn write_at(&self, ov: &Overlay, buf: &[u8], off: u64) -> io::Result<usize> {
        self.upgrade(ov, false)?;
        match &*self.backing.read().unwrap() {
            Backing::Upper(f) => write_all_at(f, buf, off).map(|_| buf.len()),
            Backing::Dir => Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
            Backing::Lower(_) => unreachable!(),
        }
    }

    pub fn set_len(&self, ov: &Overlay, size: u64) -> io::Result<()> {
        self.upgrade(ov, size == 0)?;
        match &*self.backing.read().unwrap() {
            Backing::Upper(f) => f.set_len(size),
            _ => Err(io::Error::new(io::ErrorKind::IsADirectory, "is a directory")),
        }
    }

    pub fn sync(&self) -> io::Result<()> {
        match &*self.backing.read().unwrap() {
            Backing::Upper(f) => f.sync_all(),
            _ => Ok(()),
        }
    }

    /// Metadata through the handle (falls back to a path stat).
    pub fn attr(&self, ov: &Overlay) -> io::Result<Attr> {
        if let Backing::Upper(f) = &*self.backing.read().unwrap() {
            if let Ok(m) = f.metadata() {
                return Ok(Attr::from_meta(&m));
            }
        }
        ov.stat(&self.path())
    }

    pub fn set_times(&self, atime: Option<SystemTime>, mtime: Option<SystemTime>) -> io::Result<bool> {
        if let Backing::Upper(f) = &*self.backing.read().unwrap() {
            let mut t = fs::FileTimes::new();
            if let Some(a) = atime {
                t = t.set_accessed(a);
            }
            if let Some(m) = mtime {
                t = t.set_modified(m);
            }
            f.set_times(t)?;
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(unix)]
fn read_full_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    let mut n = 0;
    while n < buf.len() {
        match f.read_at(&mut buf[n..], off + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
}

#[cfg(windows)]
fn read_full_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    let mut n = 0;
    while n < buf.len() {
        match f.seek_read(&mut buf[n..], off + n as u64) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.raw_os_error() == Some(38) => break, // ERROR_HANDLE_EOF
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

#[cfg(windows)]
fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}
