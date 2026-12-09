//! Shared test fixtures: a source tree full of squashfs edge cases, packed
//! with the reference `mksquashfs` using every compressor and layout option.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

#[cfg(unix)]
pub mod mount;
#[cfg(unix)]
pub mod scenario;

pub const BLOCK: usize = 128 * 1024;

/// Deterministic pseudo-random bytes (xorshift64*), incompressible.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut v = Vec::with_capacity(len + 8);
    while v.len() < len {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        v.extend_from_slice(&x.wrapping_mul(0x2545_F491_4F6C_DD1D).to_le_bytes());
    }
    v.truncate(len);
    v
}

/// Compressible text.
pub fn text(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut i = 0u64;
    while v.len() < len {
        v.extend_from_slice(format!("line {i}: the quick brown fox jumps over the lazy dog\n").as_bytes());
        i += 1;
    }
    v.truncate(len);
    v
}

/// The cargo temp dir; for a Windows build run under Wine, the Unix path
/// baked in at compile time is reached through Wine's Z: drive.
pub fn tmpdir() -> PathBuf {
    // Cross builds get target/<triple>/tmp; share the Linux fixtures.
    let t = env!("CARGO_TARGET_TMPDIR").replace("/x86_64-pc-windows-gnu/tmp", "/tmp").replace("/i686-pc-windows-gnu/tmp", "/tmp");
    let t = t.as_str();
    if cfg!(windows) && t.starts_with('/') { PathBuf::from(format!("Z:{}", t.replace('/', "\\"))) } else { PathBuf::from(t) }
}

fn root() -> PathBuf {
    let d = tmpdir().join("fixtures");
    fs::create_dir_all(&d).unwrap();
    d
}

/// A unique scratch directory for one test.
pub fn scratch(name: &str) -> PathBuf {
    let d = tmpdir().join("scratch").join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn write(p: &Path, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn set_mtime(p: &Path, secs: u64) {
    let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
    let f = fs::File::options().write(true).open(p).or_else(|_| fs::File::open(p)).unwrap();
    f.set_times(fs::FileTimes::new().set_modified(t).set_accessed(t)).unwrap();
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(p, fs::Permissions::from_mode(mode)).unwrap();
}

/// Builds (once) the edge-case source tree and returns its path.
pub fn source_tree() -> PathBuf {
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let src = root().join("src-v3");
    if src.join(".done").exists() {
        return src;
    }
    build_source_tree(&src);
    src
}

#[cfg(not(unix))]
fn build_source_tree(_: &Path) {
    panic!("fixtures missing: run `cargo test` on Linux first (needs mksquashfs and symlinks)");
}

#[cfg(unix)]
fn build_source_tree(src: &Path) {
    let _ = fs::remove_dir_all(src);
    let t = src;
    write(&t.join("empty"), b"");
    write(&t.join("one"), b"x");
    write(&t.join(".update-timestamp"), b"123456789012");
    write(&t.join("exact_block"), &noise(1, BLOCK));
    write(&t.join("block_plus_one"), &noise(2, BLOCK + 1));
    write(&t.join("multi_noise"), &noise(3, BLOCK * 3 + BLOCK / 2));
    write(&t.join("multi_text"), &text(BLOCK * 5 + 777));
    write(&t.join("frag_small_1"), &noise(4, 1000));
    write(&t.join("frag_small_2"), &text(5000));
    // Sparse file: zero blocks in the middle become sparse squashfs blocks.
    let mut sparse = noise(5, BLOCK);
    sparse.extend(vec![0u8; BLOCK * 2]);
    sparse.extend(noise(6, 4321));
    write(&t.join("sparse"), &sparse);
    write(&t.join("all_zero"), &vec![0u8; BLOCK * 2 + 10]);
    // Case-insensitive lookup material (as on the Windows drive).
    write(&t.join("Config.ini"), b"[main]\nkey=value\n");
    write(&t.join("SubDir/File.TXT"), b"nested file\n");
    write(&t.join("SubDir/Deeper/data.bin"), &noise(7, 70_000));
    write(&t.join("SubDir/Deeper/readme.md"), b"# readme\n");
    // Wine-prefix entries hidden in Windows mode.
    write(&t.join("system.reg"), b"REGEDIT4\n");
    write(&t.join("drive_c/windows/win.ini"), b"[windows]\n");
    write(&t.join("drive_c/game/game.exe"), &noise(8, 200_000));
    // Big directory: >256 entries forces several directory headers and
    // metadata spanning multiple 8 KiB blocks.
    for i in 0..600 {
        write(&t.join(format!("bigdir/entry_{i:04}_{}", "n".repeat(i % 40))), format!("{i}").as_bytes());
    }
    // Long and non-ASCII names.
    write(&t.join("names").join("l".repeat(255)), b"long");
    write(&t.join("names/héllo wörld ✓.txt"), "unicode".as_bytes());
    write(&t.join("names/with space & (parens)"), b"spaces");
    // Deep nesting.
    let mut deep = t.join("deep");
    for i in 0..12 {
        deep = deep.join(format!("level{i}"));
    }
    write(&deep.join("bottom.txt"), b"bottom");
    fs::create_dir_all(t.join("emptydir")).unwrap();
    // Symlinks.
    std::os::unix::fs::symlink("Config.ini", t.join("link_to_file")).unwrap();
    std::os::unix::fs::symlink("SubDir", t.join("link_to_dir")).unwrap();
    std::os::unix::fs::symlink("../Config.ini", t.join("SubDir/link_up")).unwrap();
    std::os::unix::fs::symlink("/SubDir/File.TXT", t.join("link_abs")).unwrap();
    std::os::unix::fs::symlink("does/not/exist", t.join("link_dangling")).unwrap();
    std::os::unix::fs::symlink("link_to_file", t.join("link_chain")).unwrap();
    // Permissions and times.
    write(&t.join("perms/exec.sh"), b"#!/bin/sh\necho hi\n");
    chmod(&t.join("perms/exec.sh"), 0o755);
    write(&t.join("perms/private"), b"secret");
    chmod(&t.join("perms/private"), 0o600);
    for (i, e) in walk(t).iter().enumerate() {
        if !fs::symlink_metadata(e).unwrap().file_type().is_symlink() {
            set_mtime(e, 1_600_000_000 + i as u64 * 3600);
        }
    }
    write(&t.join(".done"), b"");
    set_mtime(t, 1_700_000_000);
}

/// All paths under `dir` (recursive, not following symlinks), sorted.
pub fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn rec(d: &Path, out: &mut Vec<PathBuf>) {
        let mut es: Vec<_> = fs::read_dir(d).unwrap().map(|e| e.unwrap().path()).collect();
        es.sort();
        for e in es {
            out.push(e.clone());
            if fs::symlink_metadata(&e).unwrap().is_dir() {
                rec(&e, out);
            }
        }
    }
    rec(dir, &mut out);
    out
}

/// One archive layout: compressor plus extra mksquashfs flags.
#[derive(Clone, Copy, Debug)]
pub struct Variant {
    pub name: &'static str,
    pub args: &'static [&'static str],
}

pub const VARIANTS: &[Variant] = &[
    Variant { name: "gzip", args: &["-comp", "gzip"] },
    Variant { name: "xz", args: &["-comp", "xz"] },
    Variant { name: "xz-bcj", args: &["-comp", "xz", "-Xbcj", "x86"] },
    Variant { name: "zstd", args: &["-comp", "zstd"] },
    Variant { name: "zstd-19", args: &["-comp", "zstd", "-Xcompression-level", "19"] },
    Variant { name: "lz4", args: &["-comp", "lz4"] },
    Variant { name: "lz4-hc", args: &["-comp", "lz4", "-Xhc"] },
    Variant { name: "lzo", args: &["-comp", "lzo"] },
    Variant { name: "lzma", args: &["-comp", "lzma"] },
    Variant { name: "uncompressed", args: &["-noI", "-noD", "-noF", "-noX"] },
    Variant { name: "no-fragments", args: &["-comp", "zstd", "-no-fragments"] },
    Variant { name: "always-frag", args: &["-comp", "gzip", "-always-use-fragments"] },
    Variant { name: "block-4k", args: &["-comp", "zstd", "-b", "4096"] },
    Variant { name: "block-1m", args: &["-comp", "xz", "-b", "1M"] },
    Variant { name: "no-sparse", args: &["-comp", "gzip", "-no-sparse"] },
];

/// Builds (once) the fixture image for `v` and returns its path.
pub fn image(v: &Variant) -> PathBuf {
    let src = source_tree();
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap();
    let out = root().join(format!("{}-v3.squashfs", v.name));
    if out.exists() {
        return out;
    }
    assert!(cfg!(unix), "fixture {out:?} missing: run `cargo test` on Linux first");
    let tmp = out.with_extension("tmp");
    let _ = fs::remove_file(&tmp);
    let st = Command::new("mksquashfs")
        .arg(&src)
        .arg(&tmp)
        .args(["-noappend", "-quiet", "-no-progress", "-no-xattrs", "-processors", "2"])
        .args(v.args)
        .status()
        .expect("mksquashfs not found (install squashfs-tools)");
    assert!(st.success(), "mksquashfs failed for {}", v.name);
    fs::rename(&tmp, &out).unwrap();
    out
}

/// The default fixture image (zstd, like typical RetroBat .wsquashfs).
pub fn default_image() -> PathBuf {
    image(&VARIANTS[3])
}
