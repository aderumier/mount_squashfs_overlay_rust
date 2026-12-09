//! Reader correctness against the reference squashfs-tools: every image
//! built by `mksquashfs` (all compressors and layouts) must read back exactly
//! like the source tree, and list exactly like `unsquashfs`.

#![cfg(unix)]

mod common;

use common::*;
use squashoverlay::layer::SquashLayer;
use squashoverlay::squashfs::{Archive, Kind};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Command;

fn scratch_file(name: &str) -> std::path::PathBuf {
    let d = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("copyfile");
    fs::create_dir_all(&d).unwrap();
    d.join(name.chars().take(100).collect::<String>())
}

fn rel(src: &Path, p: &Path) -> String {
    p.strip_prefix(src).unwrap().to_string_lossy().into_owned()
}

fn check_variant(v: &Variant) {
    let img = image(v);
    let src = source_tree();
    let arch = Archive::open(&img).unwrap_or_else(|e| panic!("{}: open: {e}", v.name));
    for path in walk(&src) {
        let r = rel(&src, &path);
        let meta = fs::symlink_metadata(&path).unwrap();
        let inode = arch.lookup(&r, false).unwrap_or_else(|e| panic!("{}: lookup {r}: {e}", v.name));
        let ctx = format!("{} {r}", v.name);
        assert_eq!(inode.perm as u32, meta.mode() & 0o7777, "{ctx}: perm");
        if !meta.file_type().is_symlink() {
            assert_eq!(inode.mtime as i64, meta.mtime(), "{ctx}: mtime");
        }
        if meta.is_dir() {
            assert_eq!(inode.kind, Kind::Dir, "{ctx}");
            let mut want: Vec<String> =
                fs::read_dir(&path).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            want.sort();
            let got: Vec<String> = arch.read_dir(&inode).unwrap().into_iter().map(|e| e.name).collect();
            assert_eq!(got, want, "{ctx}: listing");
        } else if meta.file_type().is_symlink() {
            assert_eq!(inode.kind, Kind::Symlink, "{ctx}");
            let want = fs::read_link(&path).unwrap();
            assert_eq!(inode.symlink_target().unwrap(), want.to_string_lossy().as_bytes(), "{ctx}");
        } else {
            assert_eq!(inode.kind, Kind::File, "{ctx}");
            let want = fs::read(&path).unwrap();
            assert_eq!(inode.size(), want.len() as u64, "{ctx}: size");
            let reader = arch.file_reader(&inode).unwrap();
            // Whole-file read.
            let mut got = vec![0u8; want.len() + 100];
            let n = reader.read_at(&mut got, 0).unwrap();
            assert_eq!(n, want.len(), "{ctx}: read_at length");
            assert!(got[..n] == want[..], "{ctx}: read_at content");
            // Parallel bulk copy (CoW path).
            let mut copy = Vec::new();
            reader.copy_to(&mut copy).unwrap();
            assert!(copy == want, "{ctx}: copy_to content");
            // Parallel positioned-write copy (the CoW path).
            let tmp = scratch_file(&format!("{}-{}", v.name, r.replace('/', "_")));
            let f = fs::File::create(&tmp).unwrap();
            reader.copy_to_file(&f).unwrap();
            drop(f);
            assert!(fs::read(&tmp).unwrap() == want, "{ctx}: copy_to_file content");
            fs::remove_file(&tmp).unwrap();
            // Random access: unaligned windows straddling block boundaries.
            let mut seed = want.len() as u64 | 1;
            for _ in 0..24 {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let off = if want.is_empty() { 0 } else { seed % (want.len() as u64 + 10) };
                let len = (seed >> 20) as usize % (BLOCK * 2 + 3);
                let mut buf = vec![0u8; len];
                let n = reader.read_at(&mut buf, off).unwrap();
                let lo = (off as usize).min(want.len());
                let hi = (off as usize + len).min(want.len());
                assert_eq!(n, hi - lo, "{ctx}: random read len @{off}+{len}");
                assert!(buf[..n] == want[lo..hi], "{ctx}: random read content @{off}+{len}");
            }
        }
    }
}

macro_rules! variant_tests {
    ($($name:ident => $idx:expr),* $(,)?) => {
        $( #[test] fn $name() { check_variant(&VARIANTS[$idx]); } )*
    };
}

variant_tests! {
    reads_gzip => 0, reads_xz => 1, reads_xz_bcj => 2, reads_zstd => 3, reads_zstd_19 => 4,
    reads_lz4 => 5, reads_lz4_hc => 6, reads_lzo => 7, reads_lzma => 8, reads_uncompressed => 9,
    reads_no_fragments => 10, reads_always_fragments => 11, reads_block_4k => 12,
    reads_block_1m => 13, reads_no_sparse => 14,
}

#[test]
fn variant_table_is_fully_covered() {
    assert_eq!(VARIANTS.len(), 15, "add a reads_* test for every new variant");
}

/// Cross-check with `unsquashfs -lc`-style listing: the set of paths seen by
/// our reader must equal the one reported by the reference tool.
#[test]
fn listing_matches_unsquashfs() {
    let img = default_image();
    let out = Command::new("unsquashfs").args(["-no-progress", "-d", "", "-l"]).arg(&img).output().unwrap();
    assert!(out.status.success());
    let want: BTreeSet<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with('/'))
        .map(|l| l.trim_start_matches('/').to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let arch = Archive::open(&img).unwrap();
    let mut got = BTreeSet::new();
    let mut stack = vec![(String::new(), arch.inode(arch.root_ref()).unwrap())];
    while let Some((prefix, dir)) = stack.pop() {
        for e in arch.read_dir(&dir).unwrap() {
            let p = if prefix.is_empty() { e.name.clone() } else { format!("{prefix}/{}", e.name) };
            got.insert(p.clone());
            if e.kind == Kind::Dir {
                stack.push((p, arch.inode(e.inode_ref).unwrap()));
            }
        }
    }
    assert_eq!(got, want);
}

/// Content cross-check with files extracted by `unsquashfs`.
#[test]
fn content_matches_unsquashfs_extraction() {
    let img = image(&VARIANTS[1]); // xz
    let dir = scratch("unsq");
    let dest = dir.join("x");
    let st = Command::new("unsquashfs").args(["-no-progress", "-q", "-d"]).arg(&dest).arg(&img).status().unwrap();
    assert!(st.success());
    let layer = SquashLayer::open(&img).unwrap();
    for p in walk(&dest) {
        let m = fs::symlink_metadata(&p).unwrap();
        if m.is_file() {
            let r = format!("/{}", rel(&dest, &p));
            let mut got = Vec::new();
            layer.copy_to(&r, &mut got).unwrap();
            assert!(got == fs::read(&p).unwrap(), "{r}");
        }
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn symlinks_resolve_like_posix() {
    let layer = SquashLayer::open(default_image()).unwrap();
    let cfg = layer.stat("/Config.ini").unwrap();
    for p in ["/link_to_file", "/link_chain", "/SubDir/link_up", "/link_to_dir/link_up"] {
        let s = layer.stat(p).unwrap_or_else(|e| panic!("{p}: {e}"));
        assert_eq!((s.kind, s.size), (cfg.kind, cfg.size), "{p}");
    }
    assert_eq!(layer.lstat("/link_to_file").unwrap().kind, Kind::Symlink);
    assert_eq!(layer.read_link("/link_chain").unwrap(), "link_to_file");
    assert_eq!(layer.stat("/link_abs").unwrap().size, b"nested file\n".len() as u64);
    assert_eq!(layer.stat("/link_to_dir/File.TXT").unwrap().size, b"nested file\n".len() as u64);
    assert!(layer.stat("/link_dangling").is_err());
    assert!(layer.lstat("/link_dangling").is_ok());
    let mut buf = Vec::new();
    layer.copy_to("/link_to_dir/Deeper/readme.md", &mut buf).unwrap();
    assert_eq!(buf, b"# readme\n");
}

#[test]
fn rejects_garbage() {
    let dir = scratch("garbage");
    let p = dir.join("bad.squashfs");
    fs::write(&p, vec![0x42u8; 4096]).unwrap();
    assert!(Archive::open(&p).is_err());
    fs::write(&p, b"hsqs").unwrap();
    assert!(Archive::open(&p).is_err());
    // Truncated image: superblock ok, tables missing.
    let full = fs::read(default_image()).unwrap();
    fs::write(&p, &full[..200]).unwrap();
    assert!(Archive::open(&p).is_err() || SquashLayer::open(&p).unwrap().read_dir("/", false).is_err());
    let _ = fs::remove_dir_all(dir);
}

/// Concurrent readers on one archive (as the FUSE/WinFsp dispatchers do).
#[test]
fn concurrent_reads_are_consistent() {
    let layer = std::sync::Arc::new(SquashLayer::open(default_image()).unwrap());
    let src = source_tree();
    let files = ["multi_noise", "multi_text", "sparse", "frag_small_1", "frag_small_2", "SubDir/Deeper/data.bin"];
    std::thread::scope(|s| {
        for t in 0..8 {
            let layer = layer.clone();
            let src = &src;
            s.spawn(move || {
                for round in 0..20 {
                    let f = files[(t + round) % files.len()];
                    let want = fs::read(src.join(f)).unwrap();
                    let r = layer.open_file(&format!("/{f}")).unwrap();
                    let mut got = vec![0u8; want.len()];
                    let mut off = 0;
                    while off < want.len() {
                        let n = r.read_at(&mut got[off..(off + 4096 * (1 + t)).min(want.len())], off as u64).unwrap();
                        off += n;
                    }
                    assert!(got == want, "{f}");
                }
            });
        }
    });
}

/// Network-share regression guard (the image on SMB costs a round trip per
/// read): stat+open+read of every small file must read each 64 KiB page of
/// the image at most once, and a second pass must not touch the file at all.
#[test]
fn metadata_and_small_files_read_each_page_once() {
    for v in VARIANTS.iter().filter(|v| ["gzip", "zstd", "xz", "block-4k"].contains(&v.name)) {
        let img = image(v);
        let src = source_tree();
        let arch = Archive::open(&img).unwrap();
        let bs = arch.superblock().block_size as u64;
        // Pages these reads may touch: the superblock's, the metadata tables
        // (inode table to end), and each fragment block (spanning <= 2 pages).
        let sb = arch.superblock();
        let page = 64u64 << 10;
        let pages = 1 + (sb.bytes_used - 1) / page - sb.inode_table / page + 1 + 2 * sb.frag_count as u64;
        let pass = || {
            let mut buf = Vec::new();
            for path in walk(&src) {
                let inode = arch.lookup(&rel(&src, &path), false).unwrap();
                if inode.kind == Kind::File && inode.size() < bs {
                    let r = arch.file_reader(&inode).unwrap();
                    buf.resize(inode.size() as usize, 0);
                    assert_eq!(r.read_at(&mut buf, 0).unwrap(), buf.len());
                }
            }
        };
        let before = 0; // count the reads done by open() too
        pass();
        let first = arch.file_reads() - before;
        pass();
        let second = arch.file_reads() - before - first;
        eprintln!("{}: {first} file reads for {pages} pages, then {second}", v.name);
        assert!(first <= pages, "{}: {first} reads > {pages} pages", v.name);
        assert_eq!(second, 0, "{}: cached pass re-read the image", v.name);
    }
}
