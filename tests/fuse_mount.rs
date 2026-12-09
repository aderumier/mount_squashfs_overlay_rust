//! End-to-end tests of the Rust binary through a real FUSE mount.
//! Skipped (with a message) when /dev/fuse or fusermount is unavailable.

#![cfg(unix)]

mod common;

use common::mount::{Impl, Mounted, fuse_available};
use common::scenario::{hash, run, tree};
use common::*;
use std::fs;
use std::io::ErrorKind;

macro_rules! need_fuse {
    () => {
        if !fuse_available() {
            eprintln!("skipping: FUSE not available");
            return;
        }
    };
}

#[test]
fn mounted_tree_matches_source() {
    need_fuse!();
    let work = scratch("fuse-tree");
    let m = Mounted::new(Impl::Rust, &default_image(), &work, None).unwrap();
    let src = source_tree();
    assert_eq!(tree(&m.mnt), tree(&src));
    // Symlinks are real symlinks on Linux.
    assert_eq!(fs::read_link(m.path("link_to_file")).unwrap().to_string_lossy(), "Config.ini");
    assert_eq!(fs::read(m.path("link_to_dir/File.TXT")).unwrap(), b"nested file\n");
    m.unmount();
}

#[test]
fn read_only_mount_returns_erofs() {
    need_fuse!();
    let work = scratch("fuse-ro");
    let m = Mounted::new(Impl::Rust, &default_image(), &work, None).unwrap();
    let e = fs::write(m.path("new"), b"x").unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc_erofs()), "{e}");
    assert!(fs::remove_file(m.path("one")).is_err());
    assert_eq!(fs::read(m.path("one")).unwrap(), b"x");
    m.unmount();
}

fn libc_erofs() -> i32 {
    30
}

#[test]
fn scenario_results_and_persistence() {
    need_fuse!();
    let work = scratch("fuse-scenario");
    let upper = work.join("upper");
    let m = Mounted::new(Impl::Rust, &default_image(), &work, Some(&upper)).unwrap();
    let trace = run(&m);
    let get = |k: &str| trace.iter().find(|l| l.starts_with(&format!("{k}:"))).cloned().unwrap_or_default();
    assert!(get("stat deleted").contains("NotFound"), "{trace:#?}");
    assert!(get("stat old name").contains("NotFound"));
    assert!(get("rw seek").contains("xyz"));
    let n = src_len("frag_small_2");
    assert_eq!(fs::read(m.path("frag_small_2")).unwrap().len(), n + 8);
    assert_eq!(fs::read(m.path("Config.ini")).unwrap(), b"recreated");
    assert_eq!(fs::metadata(m.path("frag_small_1")).unwrap().len(), 10);
    let view = tree(&m.mnt);
    m.unmount();

    // Upper directory holds exactly the expected artefacts.
    assert!(upper.join("SubDir/Deeper/.wh.readme.md").exists());
    assert!(upper.join(".wh.multi_text").exists());
    assert!(!upper.join(".wh.Config.ini").exists(), "re-created file clears whiteout");
    assert!(!upper.join("newdir").exists());

    // Everything survives a remount.
    let m = Mounted::new(Impl::Rust, &default_image(), &work, Some(&upper)).unwrap();
    assert_eq!(tree(&m.mnt), view);
    m.unmount();
}

fn src_len(rel: &str) -> usize {
    fs::read(source_tree().join(rel)).unwrap().len()
}

#[test]
fn large_directory_paging() {
    need_fuse!();
    let work = scratch("fuse-bigdir");
    let upper = work.join("upper");
    let m = Mounted::new(Impl::Rust, &default_image(), &work, Some(&upper)).unwrap();
    for i in 0..300 {
        fs::write(m.path(&format!("bigdir/zz_upper_{i:03}")), b"u").unwrap();
    }
    let mut names: Vec<_> = fs::read_dir(m.path("bigdir")).unwrap().map(|e| e.unwrap().file_name()).collect();
    let total = names.len();
    names.sort();
    names.dedup();
    assert_eq!((total, names.len()), (900, 900));
    m.unmount();
}

#[test]
fn errors_map_to_errno() {
    need_fuse!();
    let work = scratch("fuse-errno");
    let upper = work.join("upper");
    let m = Mounted::new(Impl::Rust, &default_image(), &work, Some(&upper)).unwrap();
    assert_eq!(fs::remove_dir(m.path("SubDir")).unwrap_err().raw_os_error(), Some(39)); // ENOTEMPTY
    assert_eq!(fs::create_dir(m.path("SubDir")).unwrap_err().kind(), ErrorKind::AlreadyExists);
    assert_eq!(fs::metadata(m.path("nope")).unwrap_err().kind(), ErrorKind::NotFound);
    assert!(fs::remove_file(m.path("SubDir")).is_err());
    m.unmount();
}

#[test]
fn concurrent_readers_through_fuse() {
    need_fuse!();
    let work = scratch("fuse-conc");
    let m = Mounted::new(Impl::Rust, &default_image(), &work, None).unwrap();
    let want = hash(&fs::read(source_tree().join("multi_noise")).unwrap());
    std::thread::scope(|s| {
        for _ in 0..8 {
            s.spawn(|| {
                for _ in 0..10 {
                    assert_eq!(hash(&fs::read(m.path("multi_noise")).unwrap()), want);
                }
            });
        }
    });
    m.unmount();
}
