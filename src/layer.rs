//! Case-insensitive access to the read-only squashfs lower layer
//! (port of `squash.go`).

use crate::squashfs::{Archive, DirEntry, FileReader, Inode, Kind};
use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, RwLock};

/// A cached directory listing: entries in archive order (sorted by name)
/// plus a lowercase → index map for case-insensitive lookups.
struct DirListing {
    entries: Vec<DirEntry>,
    lower: HashMap<String, usize>,
}

impl DirListing {
    fn find(&self, name: &str) -> Option<&DirEntry> {
        if let Ok(i) = self.entries.binary_search_by(|e| e.name.as_bytes().cmp(name.as_bytes())) {
            return Some(&self.entries[i]);
        }
        self.lower.get(&name.to_lowercase()).map(|&i| &self.entries[i])
    }
}

/// The lower layer. Thread-safe; directory listings are cached forever
/// (the archive is immutable).
pub struct SquashLayer {
    arch: Arc<Archive>,
    dirs: RwLock<HashMap<u64, Arc<DirListing>>>,
}

/// Metadata of a squashfs entry.
#[derive(Debug, Clone)]
pub struct SqStat {
    pub kind: Kind,
    pub perm: u16,
    pub size: u64,
    pub mtime: u32,
    pub uid: u32,
    pub gid: u32,
    pub nlink: u32,
}

impl From<&Inode> for SqStat {
    fn from(i: &Inode) -> Self {
        SqStat {
            kind: i.kind,
            perm: i.perm,
            size: i.size(),
            mtime: i.mtime,
            uid: i.uid,
            gid: i.gid,
            nlink: i.nlink,
        }
    }
}

impl SquashLayer {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        Ok(SquashLayer { arch: Archive::open(path)?, dirs: RwLock::new(HashMap::new()) })
    }

    pub fn archive(&self) -> &Arc<Archive> {
        &self.arch
    }

    /// Size of the raw archive file.
    pub fn size(&self) -> u64 {
        self.arch.file_size()
    }

    fn listing(&self, dir_ref: u64, dir: &Inode) -> io::Result<Arc<DirListing>> {
        if let Some(l) = self.dirs.read().unwrap().get(&dir_ref) {
            return Ok(l.clone());
        }
        let entries = self.arch.read_dir(dir)?;
        let mut lower = HashMap::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            lower.entry(e.name.to_lowercase()).or_insert(i);
        }
        let l = Arc::new(DirListing { entries, lower });
        Ok(self.dirs.write().unwrap().entry(dir_ref).or_insert(l).clone())
    }

    /// Walks `path` (any of "/a/b", "\\a\\b", "a/b"), matching every component
    /// exactly first and case-insensitively second. Returns the inode reference,
    /// the inode and the canonical (archive-cased) relative path components.
    fn walk(&self, path: &str, follow: bool, hops: &mut usize) -> io::Result<(u64, Inode, Vec<String>)> {
        let root_ref = self.arch.root_ref();
        let mut stack: Vec<(String, u64, Inode)> = Vec::new();
        let root = self.arch.inode(root_ref)?;
        let norm = path.replace('\\', "/");
        let comps: Vec<&str> = norm.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
        for (i, comp) in comps.iter().enumerate() {
            let last = i + 1 == comps.len();
            if *comp == ".." {
                stack.pop();
                continue;
            }
            let (dref, dir) = match stack.last() {
                Some((_, r, d)) => (*r, d),
                None => (root_ref, &root),
            };
            if !dir.is_dir() {
                return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory"));
            }
            let listing = self.listing(dref, dir)?;
            let e = listing.find(comp).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            let inode = self.arch.inode(e.inode_ref)?;
            if inode.kind == Kind::Symlink && (!last || follow) {
                *hops += 1;
                if *hops > 40 {
                    return Err(io::Error::other("too many levels of symbolic links"));
                }
                let target = String::from_utf8_lossy(inode.symlink_target().unwrap_or_default()).into_owned();
                let joined = if target.starts_with('/') {
                    target
                } else {
                    let mut p: Vec<&str> = stack.iter().map(|(n, _, _)| n.as_str()).collect();
                    p.push(&target);
                    p.join("/")
                };
                let rest: Vec<&str> = comps[i + 1..].to_vec();
                let full = if rest.is_empty() { joined } else { format!("{joined}/{}", rest.join("/")) };
                return self.walk(&full, follow, hops);
            }
            stack.push((e.name.clone(), e.inode_ref, inode));
        }
        match stack.pop() {
            Some((name, r, inode)) => {
                let mut names: Vec<String> = stack.into_iter().map(|(n, _, _)| n).collect();
                names.push(name);
                Ok((r, inode, names))
            }
            None => Ok((root_ref, root, Vec::new())),
        }
    }

    fn resolve(&self, path: &str, follow: bool) -> io::Result<(u64, Inode)> {
        let mut hops = 0;
        self.walk(path, follow, &mut hops).map(|(r, i, _)| (r, i))
    }

    /// Stat following symlinks.
    pub fn stat(&self, path: &str) -> io::Result<SqStat> {
        self.resolve(path, true).map(|(_, i)| SqStat::from(&i))
    }

    /// Stat without following a final symlink.
    pub fn lstat(&self, path: &str) -> io::Result<SqStat> {
        self.resolve(path, false).map(|(_, i)| SqStat::from(&i))
    }

    /// Lists a directory: (name, metadata) of every entry, in archive order.
    /// With `follow`, symlink entries report their target's metadata (entries
    /// whose target cannot be resolved are reported as symlinks).
    pub fn read_dir(&self, path: &str, follow: bool) -> io::Result<Vec<(String, SqStat)>> {
        let (r, dir) = self.resolve(path, true)?;
        let listing = self.listing(r, &dir)?;
        let prefix = to_fs_path(path);
        let mut out = Vec::with_capacity(listing.entries.len());
        for e in &listing.entries {
            let inode = self.arch.inode(e.inode_ref)?;
            let st = if follow && inode.kind == Kind::Symlink {
                let child = if prefix == "." { e.name.clone() } else { format!("{prefix}/{}", e.name) };
                self.stat(&child).unwrap_or_else(|_| SqStat::from(&inode))
            } else {
                SqStat::from(&inode)
            };
            out.push((e.name.clone(), st));
        }
        Ok(out)
    }

    /// Opens a regular file (following symlinks) for random-access reads.
    pub fn open_file(&self, path: &str) -> io::Result<FileReader> {
        let (_, inode) = self.resolve(path, true)?;
        self.arch.file_reader(&inode)
    }

    /// Returns the symlink target stored at `path` (not followed).
    pub fn read_link(&self, path: &str) -> io::Result<String> {
        let (_, inode) = self.resolve(path, false)?;
        inode
            .symlink_target()
            .map(|t| String::from_utf8_lossy(t).into_owned())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "not a symlink"))
    }

    /// Copies the full content of `path` into the empty file `f`
    /// (parallel decompression + positioned writes).
    pub fn copy_to_file(&self, path: &str, f: &std::fs::File) -> io::Result<u64> {
        self.open_file(path)?.copy_to_file(f)
    }

    /// Streams the full content of `path` to `w` using parallel decompression.
    pub fn copy_to<W: Write>(&self, path: &str, w: &mut W) -> io::Result<u64> {
        self.open_file(path)?.copy_to(w)
    }

    /// Returns `path` with archive-canonical casing for every component, in
    /// the same rooted form ("/a/B"). Returns the input unchanged if it is not
    /// found or already canonical (mirrors Go's `ResolvePath`).
    pub fn resolve_path(&self, path: &str) -> String {
        match self.walk_names(path) {
            Some(names) => {
                let p = format!("/{}", names.join("/"));
                if to_fs_path(&p) == to_fs_path(path) { path.to_string() } else { p }
            }
            None => path.to_string(),
        }
    }

    fn walk_names(&self, path: &str) -> Option<Vec<String>> {
        let mut hops = 0;
        // Intermediate symlinks are followed by `walk`, which would rewrite the
        // path; canonicalise component-by-component without following instead.
        let norm = path.replace('\\', "/");
        let comps: Vec<&str> = norm.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
        let mut names = Vec::with_capacity(comps.len());
        let mut cur = String::new();
        for c in comps {
            let parent = if cur.is_empty() { ".".to_string() } else { cur.clone() };
            let (r, dir) = self.walk(&parent, true, &mut hops).ok().map(|(r, i, _)| (r, i))?;
            if !dir.is_dir() {
                return None;
            }
            let l = self.listing(r, &dir).ok()?;
            let e = l.find(c)?;
            names.push(e.name.clone());
            cur = if cur.is_empty() { e.name.clone() } else { format!("{cur}/{}", e.name) };
        }
        Some(names)
    }
}

/// Converts an overlay path ("/dir/file" or "\\dir\\file") to an fs-style
/// relative path ("dir/file"); the root maps to ".". Port of Go's `toFSPath`.
pub fn to_fs_path(p: &str) -> String {
    let p = p.replace('\\', "/");
    let p = p.trim_start_matches('/');
    if p.is_empty() { ".".to_string() } else { p.to_string() }
}
