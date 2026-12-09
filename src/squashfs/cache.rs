//! Caches shared by an open archive:
//!
//! - [`Lru`]: a thread-safe LRU keyed by archive position (decompressed
//!   metadata and data blocks), O(log n) per operation.
//! - [`PageCache`]: 64 KiB pages of the raw image file, read once.
//!
//! The page cache matters when the image sits on a network share (SMB):
//! every metadata or fragment read would otherwise be a round trip, and
//! opening a file walks several of them. The image never changes while
//! mounted, so its pages can be kept for the life of the mount. Concurrent
//! readers of the same page wait for one read instead of issuing their own.
//! Bulk file data (whole blocks of large files, copy-on-write) bypasses the
//! page cache so it doesn't evict the metadata pages.

use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

struct LruInner<V> {
    /// key -> (value, last-use tick)
    map: HashMap<u64, (Arc<V>, u64)>,
    /// last-use tick -> key, oldest first
    order: BTreeMap<u64, u64>,
    tick: u64,
}

/// A thread-safe LRU keyed by archive position.
pub(crate) struct Lru<V> {
    inner: Mutex<LruInner<V>>,
    cap: usize,
}

impl<V> Lru<V> {
    pub(crate) fn new(cap: usize) -> Self {
        let inner = LruInner { map: HashMap::new(), order: BTreeMap::new(), tick: 0 };
        Lru { inner: Mutex::new(inner), cap: cap.max(1) }
    }

    pub(crate) fn get(&self, k: u64) -> Option<Arc<V>> {
        let mut g = self.inner.lock().unwrap();
        Self::touch(&mut g, k)
    }

    pub(crate) fn put(&self, k: u64, v: Arc<V>) {
        let mut g = self.inner.lock().unwrap();
        self.insert(&mut g, k, v);
    }

    /// Returns the cached value for `k`, inserting `make()` if absent.
    pub(crate) fn get_or_insert_with(&self, k: u64, make: impl FnOnce() -> V) -> Arc<V> {
        let mut g = self.inner.lock().unwrap();
        if let Some(v) = Self::touch(&mut g, k) {
            return v;
        }
        let v = Arc::new(make());
        self.insert(&mut g, k, v.clone());
        v
    }

    /// Removes `k` if it still maps to `v`.
    pub(crate) fn remove_if(&self, k: u64, v: &Arc<V>) {
        let mut g = self.inner.lock().unwrap();
        if let Some((cur, t)) = g.map.get(&k)
            && Arc::ptr_eq(cur, v)
        {
            let t = *t;
            g.order.remove(&t);
            g.map.remove(&k);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.lock().unwrap().map.len()
    }

    fn touch(g: &mut LruInner<V>, k: u64) -> Option<Arc<V>> {
        g.tick += 1;
        let tick = g.tick;
        let (v, old) = {
            let e = g.map.get_mut(&k)?;
            let old = std::mem::replace(&mut e.1, tick);
            (e.0.clone(), old)
        };
        g.order.remove(&old);
        g.order.insert(tick, k);
        Some(v)
    }

    fn insert(&self, g: &mut LruInner<V>, k: u64, v: Arc<V>) {
        g.tick += 1;
        let tick = g.tick;
        if let Some((_, old)) = g.map.insert(k, (v, tick)) {
            g.order.remove(&old);
        }
        g.order.insert(tick, k);
        while g.map.len() > self.cap {
            let Some((_, oldest)) = g.order.pop_first() else { break };
            g.map.remove(&oldest);
        }
    }
}

pub(crate) const PAGE_SIZE: u64 = 64 << 10;
/// Pages kept: 256 MiB of the image (only what is actually read).
pub(crate) const PAGE_CACHE_BYTES: u64 = 256 << 20;

struct Page {
    /// The page's bytes (shorter at the end of the file), or the read error.
    data: OnceLock<Result<Box<[u8]>, (io::ErrorKind, String)>>,
}

/// The image file, with a page cache for small scattered reads.
pub(crate) struct PageCache {
    file: File,
    size: u64,
    pages: Lru<Page>,
    /// Reads that reached the file (for tests and diagnostics).
    reads: AtomicU64,
}

impl PageCache {
    pub(crate) fn new(file: File, size: u64) -> Self {
        PageCache {
            file,
            size,
            pages: Lru::new((PAGE_CACHE_BYTES / PAGE_SIZE) as usize),
            reads: AtomicU64::new(0),
        }
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn file_reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    /// Reads `buf.len()` bytes at `off` straight from the file.
    pub(crate) fn read_direct(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        read_exact_at(&self.file, buf, off)
    }

    /// Reads `buf.len()` bytes at `off` through the page cache.
    pub(crate) fn read_cached(&self, buf: &mut [u8], off: u64) -> io::Result<()> {
        let end = off.checked_add(buf.len() as u64).filter(|&e| e <= self.size);
        if end.is_none() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past end of image"));
        }
        let mut done = 0usize;
        while done < buf.len() {
            let pos = off + done as u64;
            let index = pos / PAGE_SIZE;
            let page = self.page(index)?;
            let at = (pos % PAGE_SIZE) as usize;
            let n = (page.len() - at).min(buf.len() - done);
            buf[done..done + n].copy_from_slice(&page[at..at + n]);
            done += n;
        }
        Ok(())
    }

    /// Returns page `index`, read once; other callers wait for that read.
    fn page(&self, index: u64) -> io::Result<PageRef> {
        let p = self.pages.get_or_insert_with(index, || Page { data: OnceLock::new() });
        let r = p.data.get_or_init(|| {
            let off = index * PAGE_SIZE;
            let mut buf = vec![0u8; PAGE_SIZE.min(self.size - off) as usize];
            self.read_direct(&mut buf, off)
                .map(|()| buf.into_boxed_slice())
                .map_err(|e| (e.kind(), e.to_string()))
        });
        match r {
            Ok(_) => Ok(PageRef(p)),
            Err((kind, msg)) => {
                // not kept: the next caller retries the read
                let e = io::Error::new(*kind, msg.clone());
                self.pages.remove_if(index, &p);
                Err(e)
            }
        }
    }
}

struct PageRef(Arc<Page>);

impl std::ops::Deref for PageRef {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self.0.data.get() {
            Some(Ok(b)) => b,
            _ => unreachable!("PageRef only wraps pages read successfully"),
        }
    }
}

#[cfg(unix)]
pub(crate) fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, off)
}

#[cfg(windows)]
pub(crate) fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_read(buf, off) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn lru_evicts_least_recently_used() {
        let l = Lru::new(2);
        l.put(1, Arc::new("a"));
        l.put(2, Arc::new("b"));
        assert!(l.get(1).is_some()); // 2 is now the oldest
        l.put(3, Arc::new("c"));
        assert!(l.get(2).is_none());
        assert!(l.get(1).is_some() && l.get(3).is_some());
        assert_eq!(l.len(), 2);
    }

    #[test]
    fn page_cache_reads_each_page_once() {
        let dir = std::env::temp_dir().join(format!("sqo-pc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("img");
        let size = 3 * PAGE_SIZE as usize + 1234;
        let data: Vec<u8> = (0..size).map(|i| (i * 7 + i / 977) as u8).collect();
        File::create(&path).unwrap().write_all(&data).unwrap();
        let pc = PageCache::new(File::open(&path).unwrap(), size as u64);
        std::thread::scope(|s| {
            for t in 0..8u64 {
                let (pc, data) = (&pc, &data);
                s.spawn(move || {
                    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ t;
                    for _ in 0..2000 {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let off = (x % size as u64) as usize;
                        let n = ((x >> 32) as usize % (3 * PAGE_SIZE as usize)).min(size - off);
                        let mut buf = vec![0u8; n];
                        pc.read_cached(&mut buf, off as u64).unwrap();
                        assert_eq!(buf, data[off..off + n]);
                    }
                });
            }
        });
        assert_eq!(pc.file_reads(), 4, "one read per page");
        assert!(pc.read_cached(&mut [0u8; 2], size as u64 - 1).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
