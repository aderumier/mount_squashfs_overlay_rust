//! A small, read-only, lazily-loading squashfs (v4.0) reader in pure Rust.
//!
//! Only the superblock, id table and fragment table are read at open time;
//! inodes and directories are decoded on demand from the metadata tables.
//! File data is decompressed one block at a time (random access), with a
//! shared LRU cache of decompressed data/fragment blocks so that sequential
//! small reads never decompress the same block twice.
//!
//! Metadata and fragment reads go through a page cache of the image file
//! (see `cache.rs`), so an image on a network share costs one round trip
//! per 64 KiB page instead of one per inode or directory lookup.

mod cache;
mod compress;

use cache::{Lru, PageCache};

pub use compress::Compressor;
use compress::invalid;

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

const MAGIC: u32 = 0x7371_7368;
const METADATA_SIZE: usize = 8192;
const NO_FRAGMENT: u32 = 0xFFFF_FFFF;
const DATA_UNCOMPRESSED: u32 = 1 << 24;
const META_UNCOMPRESSED: u16 = 1 << 15;
const MAX_SYMLINK_HOPS: usize = 40;

#[derive(Debug, Clone)]
pub struct Superblock {
    pub inode_count: u32,
    pub mod_time: u32,
    pub block_size: u32,
    pub frag_count: u32,
    pub compressor: u16,
    pub block_log: u16,
    pub flags: u16,
    pub id_count: u16,
    pub root_inode: u64,
    pub bytes_used: u64,
    pub id_table: u64,
    pub inode_table: u64,
    pub dir_table: u64,
    pub frag_table: u64,
}

impl Superblock {
    fn parse(b: &[u8; 96]) -> io::Result<Self> {
        let r = Le(b);
        if r.u32(0) != MAGIC {
            return Err(invalid("not a squashfs archive (bad magic)".into()));
        }
        let (major, minor) = (r.u16(28), r.u16(30));
        if major != 4 || minor != 0 {
            return Err(invalid(format!("unsupported squashfs version {major}.{minor}")));
        }
        let sb = Superblock {
            inode_count: r.u32(4),
            mod_time: r.u32(8),
            block_size: r.u32(12),
            frag_count: r.u32(16),
            compressor: r.u16(20),
            block_log: r.u16(22),
            flags: r.u16(24),
            id_count: r.u16(26),
            root_inode: r.u64(32),
            bytes_used: r.u64(40),
            id_table: r.u64(48),
            inode_table: r.u64(64),
            dir_table: r.u64(72),
            frag_table: r.u64(80),
        };
        if !(4096..=1 << 20).contains(&sb.block_size)
            || sb.block_size != 1u32 << sb.block_log
        {
            return Err(invalid(format!("invalid block size {}", sb.block_size)));
        }
        Ok(sb)
    }
}

/// Little-endian field access over a byte slice.
struct Le<'a>(&'a [u8]);
impl Le<'_> {
    fn u16(&self, o: usize) -> u16 {
        u16::from_le_bytes(self.0[o..o + 2].try_into().unwrap())
    }
    fn u32(&self, o: usize) -> u32 {
        u32::from_le_bytes(self.0[o..o + 4].try_into().unwrap())
    }
    fn u64(&self, o: usize) -> u64 {
        u64::from_le_bytes(self.0[o..o + 8].try_into().unwrap())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dir,
    File,
    Symlink,
    BlockDev,
    CharDev,
    Fifo,
    Socket,
}

impl Kind {
    fn from_type(t: u16) -> io::Result<Self> {
        Ok(match t {
            1 | 8 => Kind::Dir,
            2 | 9 => Kind::File,
            3 | 10 => Kind::Symlink,
            4 | 11 => Kind::BlockDev,
            5 | 12 => Kind::CharDev,
            6 | 13 => Kind::Fifo,
            7 | 14 => Kind::Socket,
            _ => return Err(invalid(format!("bad inode type {t}"))),
        })
    }
}

#[derive(Debug, Clone)]
pub enum InodeData {
    Dir { block: u32, offset: u16, size: u32 },
    File { blocks_start: u64, size: u64, frag: u32, frag_off: u32, block_sizes: Arc<[u32]> },
    Symlink { target: Vec<u8> },
    Device { rdev: u32 },
    Ipc,
}

/// A decoded squashfs inode.
#[derive(Debug, Clone)]
pub struct Inode {
    pub kind: Kind,
    /// Permission bits (including setuid/setgid/sticky), without the type.
    pub perm: u16,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u32,
    pub number: u32,
    pub nlink: u32,
    pub data: InodeData,
}

impl Inode {
    /// Logical size: file length, symlink target length, 0 otherwise.
    pub fn size(&self) -> u64 {
        match &self.data {
            InodeData::File { size, .. } => *size,
            InodeData::Symlink { target } => target.len() as u64,
            _ => 0,
        }
    }
    pub fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }
    pub fn symlink_target(&self) -> Option<&[u8]> {
        match &self.data {
            InodeData::Symlink { target } => Some(target),
            _ => None,
        }
    }
}

/// One entry of a squashfs directory listing.
#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub inode_ref: u64,
    pub kind: Kind,
}

struct MetaBlock {
    data: Vec<u8>,
    /// Absolute archive position of the following metadata block.
    next: u64,
}

/// An open squashfs archive. Cheap to share via `Arc`; all methods take `&self`
/// and are safe to call concurrently.
pub struct Archive {
    img: PageCache,
    sb: Superblock,
    comp: Compressor,
    ids: Vec<u32>,
    frags: Vec<(u64, u32)>,
    meta_cache: Lru<MetaBlock>,
    data_cache: Lru<Vec<u8>>,
}

/// Decompressed metadata blocks kept (8 KiB each, so up to 128 MiB): every
/// path lookup walks the same inode and directory blocks.
const META_CACHE_BLOCKS: usize = 16384;
/// Decompressed data/fragment blocks kept for partial reads.
const DATA_CACHE_BLOCKS: usize = 64;
/// Files up to this size read their data through the page cache too: small
/// files are stored next to each other, so on a network share one 64 KiB
/// page serves several of them. Larger files read straight from the image
/// so that streaming them doesn't evict the metadata pages.
const PAGED_FILE_MAX: u64 = 2 << 20;

impl Archive {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Arc<Self>> {
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let img = PageCache::new(file, size);
        let mut b = [0u8; 96];
        img.read_cached(&mut b, 0)?;
        let sb = Superblock::parse(&b)?;
        let comp = Compressor::from_id(sb.compressor)?;
        let mut a = Archive {
            img,
            comp,
            ids: Vec::new(),
            frags: Vec::new(),
            meta_cache: Lru::new(META_CACHE_BLOCKS),
            data_cache: Lru::new(DATA_CACHE_BLOCKS),
            sb,
        };
        a.ids = a
            .read_lookup_table(a.sb.id_table, a.sb.id_count as usize, 4)?
            .chunks_exact(4)
            .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
            .collect();
        if a.sb.frag_count > 0 && a.sb.frag_table != u64::MAX {
            a.frags = a
                .read_lookup_table(a.sb.frag_table, a.sb.frag_count as usize, 16)?
                .chunks_exact(16)
                .map(|c| {
                    let r = Le(c);
                    (r.u64(0), r.u32(8))
                })
                .collect();
        }
        Ok(Arc::new(a))
    }

    pub fn superblock(&self) -> &Superblock {
        &self.sb
    }
    pub fn compressor(&self) -> Compressor {
        self.comp
    }
    /// Size in bytes of the archive file on disk.
    pub fn file_size(&self) -> u64 {
        self.img.size()
    }

    /// Number of reads that reached the image file since it was opened
    /// (cache misses plus bulk data reads).
    pub fn file_reads(&self) -> u64 {
        self.img.file_reads()
    }

    /// Reads a two-level table (array of u64 pointers to metadata blocks).
    fn read_lookup_table(&self, start: u64, count: usize, entry: usize) -> io::Result<Vec<u8>> {
        let bytes = count * entry;
        let nptr = bytes.div_ceil(METADATA_SIZE);
        let mut ptrs = vec![0u8; nptr * 8];
        self.img.read_cached(&mut ptrs, start)?;
        let mut out = Vec::with_capacity(bytes);
        for p in ptrs.chunks_exact(8) {
            let pos = u64::from_le_bytes(p.try_into().unwrap());
            out.extend_from_slice(&self.meta_block(pos)?.data);
        }
        if out.len() < bytes {
            return Err(invalid("lookup table truncated".into()));
        }
        out.truncate(bytes);
        Ok(out)
    }

    fn meta_block(&self, pos: u64) -> io::Result<Arc<MetaBlock>> {
        if let Some(b) = self.meta_cache.get(pos) {
            return Ok(b);
        }
        // Header and body are in the same (usually already cached) page.
        let mut h = [0u8; 2];
        self.img.read_cached(&mut h, pos)?;
        let h = u16::from_le_bytes(h);
        let len = (h & !META_UNCOMPRESSED) as usize;
        if len == 0 || len > METADATA_SIZE {
            return Err(invalid(format!("bad metadata block header at {pos}")));
        }
        let mut raw = vec![0u8; len];
        self.img.read_cached(&mut raw, pos + 2)?;
        let data = if h & META_UNCOMPRESSED != 0 {
            raw
        } else {
            self.comp.decompress(&raw, METADATA_SIZE)?
        };
        let b = Arc::new(MetaBlock { data, next: pos + 2 + len as u64 });
        self.meta_cache.put(pos, b.clone());
        Ok(b)
    }

    fn meta_reader(&self, table: u64, block: u64, offset: usize) -> MetaReader<'_> {
        MetaReader { arch: self, pos: table + block, offset, cur: None }
    }

    pub fn root_ref(&self) -> u64 {
        self.sb.root_inode
    }

    /// Decodes the inode referenced by `inode_ref` ((block << 16) | offset).
    pub fn inode(&self, inode_ref: u64) -> io::Result<Inode> {
        let mut r = self.meta_reader(self.sb.inode_table, inode_ref >> 16, (inode_ref & 0xFFFF) as usize);
        let h = r.bytes(16)?;
        let h = Le(&h);
        let itype = h.u16(0);
        let kind = Kind::from_type(itype)?;
        let id = |i: u16| self.ids.get(i as usize).copied().unwrap_or(0);
        let mut inode = Inode {
            kind,
            perm: h.u16(2) & 0o7777,
            uid: id(h.u16(4)),
            gid: id(h.u16(6)),
            mtime: h.u32(8),
            number: h.u32(12),
            nlink: 1,
            data: InodeData::Ipc,
        };
        let bs = self.sb.block_size as u64;
        match itype {
            1 => {
                let b = r.bytes(16)?;
                let b = Le(&b);
                inode.nlink = b.u32(4);
                inode.data = InodeData::Dir { block: b.u32(0), offset: b.u16(10), size: b.u16(8) as u32 };
            }
            8 => {
                let b = r.bytes(24)?;
                let b = Le(&b);
                inode.nlink = b.u32(0);
                inode.data = InodeData::Dir { block: b.u32(8), offset: b.u16(18), size: b.u32(4) };
            }
            2 | 9 => {
                let (blocks_start, size, frag, frag_off) = if itype == 2 {
                    let b = r.bytes(16)?;
                    let b = Le(&b);
                    (b.u32(0) as u64, b.u32(12) as u64, b.u32(4), b.u32(8))
                } else {
                    let b = r.bytes(40)?;
                    let b = Le(&b);
                    inode.nlink = b.u32(24);
                    (b.u64(0), b.u64(8), b.u32(28), b.u32(32))
                };
                let nblocks = if frag == NO_FRAGMENT { size.div_ceil(bs) } else { size / bs };
                let raw = r.bytes(nblocks as usize * 4)?;
                let block_sizes: Arc<[u32]> = raw
                    .chunks_exact(4)
                    .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
                    .collect();
                inode.data = InodeData::File { blocks_start, size, frag, frag_off, block_sizes };
            }
            3 | 10 => {
                let b = r.bytes(8)?;
                let b = Le(&b);
                inode.nlink = b.u32(0);
                let target = r.bytes(b.u32(4) as usize)?;
                inode.data = InodeData::Symlink { target };
            }
            4 | 5 | 11 | 12 => {
                let b = r.bytes(8)?;
                let b = Le(&b);
                inode.nlink = b.u32(0);
                inode.data = InodeData::Device { rdev: b.u32(4) };
            }
            _ => {
                let b = r.bytes(4)?;
                inode.nlink = Le(&b).u32(0);
            }
        }
        Ok(inode)
    }

    /// Lists a directory inode (excluding "." and "..").
    pub fn read_dir(&self, dir: &Inode) -> io::Result<Vec<DirEntry>> {
        let InodeData::Dir { block, offset, size } = dir.data else {
            return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory"));
        };
        let mut out = Vec::new();
        // The stored size counts 3 extra bytes for the implicit "." / "..".
        let total = (size as usize).saturating_sub(3);
        if total == 0 {
            return Ok(out);
        }
        let mut r = self.meta_reader(self.sb.dir_table, block as u64, offset as usize);
        let mut read = 0usize;
        while read < total {
            let h = r.bytes(12)?;
            let h = Le(&h);
            let count = h.u32(0) as usize + 1;
            let start = h.u32(4) as u64;
            read += 12;
            if count > 256 {
                return Err(invalid("corrupt directory header".into()));
            }
            for _ in 0..count {
                let e = r.bytes(8)?;
                let e = Le(&e);
                let name_len = e.u16(6) as usize + 1;
                let name = r.bytes(name_len)?;
                read += 8 + name_len;
                out.push(DirEntry {
                    name: String::from_utf8_lossy(&name).into_owned(),
                    inode_ref: (start << 16) | e.u16(0) as u64,
                    kind: Kind::from_type(e.u16(4))?,
                });
            }
        }
        Ok(out)
    }

    /// Resolves a relative, '/'-separated path ("" or "." is the root).
    /// When `follow` is true, symlinks (including the final component) are
    /// followed; intermediate symlinks are always followed.
    pub fn lookup(&self, path: &str, follow: bool) -> io::Result<Inode> {
        let mut hops = 0;
        self.lookup_from(Vec::new(), path, follow, &mut hops).map(|(i, _)| i)
    }

    /// Returns the inode and the canonical path components that led to it.
    fn lookup_from(
        &self,
        mut stack: Vec<(String, Inode)>,
        path: &str,
        follow: bool,
        hops: &mut usize,
    ) -> io::Result<(Inode, Vec<(String, Inode)>)> {
        let root = self.inode(self.root_ref())?;
        let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
        for (i, comp) in comps.iter().enumerate() {
            let last = i + 1 == comps.len();
            if *comp == ".." {
                stack.pop();
                continue;
            }
            let dir = stack.last().map(|(_, i)| i.clone()).unwrap_or_else(|| root.clone());
            if !dir.is_dir() {
                return Err(io::Error::new(io::ErrorKind::NotADirectory, "not a directory"));
            }
            let entries = self.read_dir(&dir)?;
            let e = entries
                .binary_search_by(|e| e.name.as_bytes().cmp(comp.as_bytes()))
                .ok()
                .map(|i| &entries[i])
                .or_else(|| entries.iter().find(|e| e.name == *comp))
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
            let inode = self.inode(e.inode_ref)?;
            if let (InodeData::Symlink { target }, true) = (&inode.data, !last || follow) {
                *hops += 1;
                if *hops > MAX_SYMLINK_HOPS {
                    return Err(io::Error::other("too many levels of symbolic links"));
                }
                let target = String::from_utf8_lossy(target).into_owned();
                let base = if target.starts_with('/') { Vec::new() } else { stack.clone() };
                let (resolved, new_stack) = self.lookup_from(base, &target, true, hops)?;
                stack = new_stack;
                if last {
                    return Ok((resolved, stack));
                }
                continue;
            }
            stack.push((e.name.clone(), inode));
        }
        let inode = stack.last().map(|(_, i)| i.clone()).unwrap_or(root);
        Ok((inode, stack))
    }

    /// Opens a regular file inode for random-access reading.
    pub fn file_reader(self: &Arc<Self>, inode: &Inode) -> io::Result<FileReader> {
        let InodeData::File { blocks_start, size, frag, frag_off, ref block_sizes } = inode.data else {
            return Err(io::Error::new(io::ErrorKind::IsADirectory, "not a regular file"));
        };
        let mut offsets = Vec::with_capacity(block_sizes.len());
        let mut pos = blocks_start;
        for &s in block_sizes.iter() {
            offsets.push(pos);
            pos += (s & !DATA_UNCOMPRESSED) as u64;
        }
        Ok(FileReader {
            arch: self.clone(),
            size,
            frag,
            frag_off,
            block_sizes: block_sizes.clone(),
            offsets,
            paged: size <= PAGED_FILE_MAX,
        })
    }

    /// Reads and decompresses one data or fragment block, via the block cache.
    /// `paged`: read the raw block through the page cache (fragments, small
    /// files) rather than straight from the image.
    fn data_block(&self, pos: u64, word: u32, expect: usize, paged: bool) -> io::Result<Arc<Vec<u8>>> {
        if let Some(b) = self.data_cache.get(pos) {
            return Ok(b);
        }
        let b = Arc::new(self.data_block_uncached(pos, word, expect, paged)?);
        self.data_cache.put(pos, b.clone());
        Ok(b)
    }

    fn data_block_uncached(&self, pos: u64, word: u32, expect: usize, paged: bool) -> io::Result<Vec<u8>> {
        let len = (word & !DATA_UNCOMPRESSED) as usize;
        if len > self.sb.block_size as usize {
            return Err(invalid(format!("bad data block size {len}")));
        }
        let mut raw = vec![0u8; len];
        self.read_raw(&mut raw, pos, paged)?;
        if word & DATA_UNCOMPRESSED != 0 {
            return Ok(raw);
        }
        let out = self.comp.decompress(&raw, self.sb.block_size as usize)?;
        if out.len() < expect {
            return Err(invalid(format!("short data block at {pos}: {} < {expect}", out.len())));
        }
        Ok(out)
    }

    fn read_raw(&self, buf: &mut [u8], pos: u64, paged: bool) -> io::Result<()> {
        if paged { self.img.read_cached(buf, pos) } else { self.img.read_direct(buf, pos) }
    }

    fn fragment(&self, idx: u32) -> io::Result<Arc<Vec<u8>>> {
        let &(start, word) = self
            .frags
            .get(idx as usize)
            .ok_or_else(|| invalid(format!("fragment index {idx} out of range")))?;
        self.data_block(start, word, 0, true)
    }
}

/// Sequential reader over the metadata tables.
struct MetaReader<'a> {
    arch: &'a Archive,
    pos: u64,
    offset: usize,
    cur: Option<Arc<MetaBlock>>,
}

impl MetaReader<'_> {
    fn bytes(&mut self, mut n: usize) -> io::Result<Vec<u8>> {
        let mut out = Vec::with_capacity(n);
        while n > 0 {
            let blk = match &self.cur {
                Some(b) => b.clone(),
                None => {
                    let b = self.arch.meta_block(self.pos)?;
                    self.cur = Some(b.clone());
                    b
                }
            };
            if self.offset >= blk.data.len() {
                if self.offset > blk.data.len() {
                    return Err(invalid("metadata offset past end of block".into()));
                }
                self.pos = blk.next;
                self.offset = 0;
                self.cur = None;
                continue;
            }
            let take = n.min(blk.data.len() - self.offset);
            out.extend_from_slice(&blk.data[self.offset..self.offset + take]);
            self.offset += take;
            n -= take;
        }
        Ok(out)
    }
}

/// Random-access reader for one regular file. `read_at` takes `&self`, so a
/// reader may be shared between threads.
pub struct FileReader {
    arch: Arc<Archive>,
    size: u64,
    frag: u32,
    frag_off: u32,
    block_sizes: Arc<[u32]>,
    offsets: Vec<u64>,
    /// Data read through the page cache (small file, see PAGED_FILE_MAX).
    paged: bool,
}

impl FileReader {
    pub fn size(&self) -> u64 {
        self.size
    }

    fn block_len(&self, i: usize) -> usize {
        let bs = self.arch.sb.block_size as u64;
        (self.size - i as u64 * bs).min(bs) as usize
    }

    /// Returns the decompressed content of logical block `i` (the last
    /// partial block may come from a fragment).
    fn block(&self, i: usize, cached: bool) -> io::Result<Arc<Vec<u8>>> {
        let want = self.block_len(i);
        if i < self.block_sizes.len() {
            let word = self.block_sizes[i];
            if word & !DATA_UNCOMPRESSED == 0 {
                return Ok(Arc::new(vec![0u8; want])); // sparse block
            }
            return if cached {
                self.arch.data_block(self.offsets[i], word, want, self.paged)
            } else {
                self.arch.data_block_uncached(self.offsets[i], word, want, self.paged).map(Arc::new)
            };
        }
        if self.frag == NO_FRAGMENT {
            return Err(invalid("block index past end of file".into()));
        }
        let f = self.arch.fragment(self.frag)?;
        let start = self.frag_off as usize;
        f.get(start..start + want)
            .map(|s| Arc::new(s.to_vec()))
            .ok_or_else(|| invalid("fragment too short".into()))
    }

    /// Decompresses logical block `i` straight into `dst` (exactly
    /// `block_len(i)` bytes), bypassing the shared cache.
    fn block_into(&self, i: usize, dst: &mut [u8]) -> io::Result<()> {
        debug_assert_eq!(dst.len(), self.block_len(i));
        if i >= self.block_sizes.len() {
            dst.copy_from_slice(&self.block(i, true)?); // fragment tail (cached)
            return Ok(());
        }
        let word = self.block_sizes[i];
        let len = (word & !DATA_UNCOMPRESSED) as usize;
        if len == 0 {
            dst.fill(0); // sparse
        } else if word & DATA_UNCOMPRESSED != 0 {
            if len != dst.len() {
                return Err(invalid(format!("uncompressed block {i}: {len} != {}", dst.len())));
            }
            self.arch.read_raw(dst, self.offsets[i], self.paged)?;
        } else {
            let data = self.arch.data_block_uncached(self.offsets[i], word, dst.len(), self.paged)?;
            dst.copy_from_slice(&data[..dst.len()]);
        }
        Ok(())
    }

    fn is_compressed(&self, i: usize) -> bool {
        self.block_sizes.get(i).is_some_and(|&w| w & DATA_UNCOMPRESSED == 0 && w != 0)
    }

    /// Fills whole blocks `first..` into consecutive slices of `dst`,
    /// decompressing in parallel when several blocks are compressed.
    fn blocks_into(&self, first: usize, dst: &mut [u8]) -> io::Result<()> {
        let nblocks = dst.len().div_ceil(self.arch.sb.block_size as usize);
        let compressed = (first..first + nblocks).filter(|&i| self.is_compressed(i)).count();
        let workers = parallelism().min(compressed);
        if workers <= 1 {
            return self.blocks_into_serial(first, dst);
        }
        let mut jobs: Vec<(usize, &mut [u8])> = Vec::new();
        let mut rest = dst;
        let mut i = first;
        while !rest.is_empty() {
            let n = self.block_len(i).min(rest.len());
            let (a, b) = rest.split_at_mut(n);
            jobs.push((i, a));
            rest = b;
            i += 1;
        }
        let mut groups: Vec<Vec<(usize, &mut [u8])>> = (0..workers).map(|_| Vec::new()).collect();
        for (k, j) in jobs.into_iter().enumerate() {
            groups[k % workers].push(j);
        }
        std::thread::scope(|s| {
            let hs: Vec<_> = groups
                .into_iter()
                .map(|g| s.spawn(move || g.into_iter().try_for_each(|(i, d)| self.block_into(i, d))))
                .collect();
            hs.into_iter().try_for_each(|h| h.join().expect("decompress thread panicked"))
        })
    }

    /// Serial fill of whole blocks `first..` into `dst`; runs of adjacent
    /// stored-uncompressed blocks are read with a single positioned read.
    fn blocks_into_serial(&self, first: usize, dst: &mut [u8]) -> io::Result<()> {
        let raw = |i: usize| {
            self.block_sizes.get(i).is_some_and(|&w| {
                w & DATA_UNCOMPRESSED != 0 && (w & !DATA_UNCOMPRESSED) as usize == self.block_len(i)
            })
        };
        let (mut i, mut o) = (first, 0usize);
        while o < dst.len() {
            let len = self.block_len(i);
            if raw(i) {
                let (start, mut end, mut j) = (self.offsets[i], o + len, i);
                while end < dst.len()
                    && raw(j + 1)
                    && self.offsets[j + 1] == self.offsets[j] + self.block_len(j) as u64
                {
                    j += 1;
                    end += self.block_len(j);
                }
                self.arch.read_raw(&mut dst[o..end], start, self.paged)?;
                o = end;
                i = j + 1;
            } else {
                self.block_into(i, &mut dst[o..o + len])?;
                o += len;
                i += 1;
            }
        }
        Ok(())
    }

    /// Reads up to `buf.len()` bytes at `off`. Returns 0 at end of file.
    /// Partially covered blocks go through the shared cache (so sequential
    /// small reads decompress each block once); fully covered blocks are
    /// decompressed straight into `buf`, in parallel.
    pub fn read_at(&self, buf: &mut [u8], off: u64) -> io::Result<usize> {
        if off >= self.size || buf.is_empty() {
            return Ok(0);
        }
        let bs = self.arch.sb.block_size as u64;
        let end = (off + buf.len() as u64).min(self.size);
        let total = (end - off) as usize;
        let buf = &mut buf[..total];
        let mut pos = off;
        // Leading partial block.
        if pos % bs != 0 || end - pos < self.block_len((pos / bs) as usize) as u64 {
            let i = (pos / bs) as usize;
            let in_blk = (pos % bs) as usize;
            let blk = self.block(i, true)?;
            let n = ((end - pos) as usize).min(blk.len() - in_blk);
            buf[..n].copy_from_slice(&blk[in_blk..in_blk + n]);
            pos += n as u64;
        }
        if pos >= end {
            return Ok(total);
        }
        // Whole blocks, then a trailing partial block.
        let first = (pos / bs) as usize;
        let mut whole_end = (end / bs) * bs;
        if end == self.size {
            whole_end = end; // the last (short) block is whole too
        }
        if whole_end > pos {
            let d = (pos - off) as usize;
            self.blocks_into(first, &mut buf[d..d + (whole_end - pos) as usize])?;
            pos = whole_end;
        }
        if pos < end {
            let blk = self.block((pos / bs) as usize, true)?;
            let d = (pos - off) as usize;
            let n = (end - pos) as usize;
            buf[d..].copy_from_slice(&blk[..n]);
        }
        Ok(total)
    }

    /// Writes the whole file to `w` in large parallel-decompressed batches
    /// (bypassing the shared cache so bulk copies don't evict it).
    pub fn copy_to<W: Write>(&self, w: &mut W) -> io::Result<u64> {
        let bs = self.arch.sb.block_size as u64;
        let batch = bs * (parallelism() as u64 * 4).max(8);
        let mut buf = vec![0u8; batch.min(self.size) as usize];
        let mut pos = 0u64;
        while pos < self.size {
            let n = (self.size - pos).min(batch) as usize;
            self.blocks_into((pos / bs) as usize, &mut buf[..n])?;
            w.write_all(&buf[..n])?;
            pos += n as u64;
        }
        Ok(self.size)
    }

    /// Copies the whole file into `f` (which must be empty): worker threads
    /// each decompress blocks and write them at their offsets, so
    /// decompression and disk writes overlap. Used for copy-on-write.
    pub fn copy_to_file(&self, f: &File) -> io::Result<u64> {
        let bs = self.arch.sb.block_size as u64;
        let nblocks = self.size.div_ceil(bs) as usize;
        let workers = parallelism().min(nblocks.max(1));
        if workers <= 1 {
            let mut w = io::BufWriter::with_capacity(1 << 20, f);
            self.copy_to(&mut w)?;
            w.flush()?;
            return Ok(self.size);
        }
        // Workers grab runs of blocks; each run is decompressed into a
        // reusable buffer and written with one positioned write.
        const RUN: usize = 8;
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            let hs: Vec<_> = (0..workers)
                .map(|_| {
                    s.spawn(|| -> io::Result<()> {
                        let mut buf = vec![0u8; bs as usize * RUN];
                        loop {
                            let i = next.fetch_add(RUN, std::sync::atomic::Ordering::Relaxed);
                            if i >= nblocks {
                                return Ok(());
                            }
                            let j = (i + RUN).min(nblocks);
                            let start = i as u64 * bs;
                            let len = ((j as u64 * bs).min(self.size) - start) as usize;
                            for k in i..j {
                                let o = (k - i) * bs as usize;
                                self.block_into(k, &mut buf[o..o + self.block_len(k)])?;
                            }
                            write_all_at(f, &buf[..len], start)?;
                        }
                    })
                })
                .collect();
            hs.into_iter().try_for_each(|h| h.join().expect("copy thread panicked"))
        })?;
        Ok(self.size)
    }
}

fn parallelism() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(16))
}

#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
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
