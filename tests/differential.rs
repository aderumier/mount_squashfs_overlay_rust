//! Differential tests: the original Go implementation (Linux build, set
//! `GO_MOUNT_BIN=/path/to/go-mount`) and the Rust port are mounted on the same
//! image and driven by the same workload; their observable behaviour must be
//! identical. Skipped when GO_MOUNT_BIN or FUSE is unavailable.
//!
//! Build the Go reference with:
//!   CGO_ENABLED=1 go build -tags "xz zstd" -o go-mount .    (in the Go repo)

#![cfg(unix)]

mod common;

use common::mount::{Impl, Mounted, fuse_available, go_bin};
use common::scenario::{run, tree_except};

/// Paths that differ for known reasons (see `known_differences`).
const SKIP: &[&str] = &["perms/private"];

fn tree(p: &std::path::Path) -> Vec<String> {
    tree_except(p, SKIP)
}
use common::*;
use std::fs;

macro_rules! need_go {
    () => {
        if !fuse_available() || go_bin().is_none() {
            eprintln!("skipping: needs FUSE and GO_MOUNT_BIN");
            return;
        }
    };
}

fn diff(a: &[String], b: &[String]) -> String {
    let mut s = String::new();
    for i in 0..a.len().max(b.len()) {
        let (x, y) = (a.get(i), b.get(i));
        if x != y {
            s += &format!("  go:   {x:?}\n  rust: {y:?}\n");
        }
    }
    s
}

/// Same image, empty overlay directory: identical view for every compressor.
#[test]
fn identical_view_with_empty_overlay() {
    need_go!();
    // Every variant the Go build can open (it lacks lz4, lzo and lzma).
    for v in ["gzip", "xz", "xz-bcj", "zstd", "zstd-19", "uncompressed", "no-fragments", "always-frag", "block-4k", "block-1m", "no-sparse"] {
        let v = VARIANTS.iter().find(|x| x.name == v).unwrap();
        let img = image(v);
        let views: Vec<Vec<String>> = [Impl::Go, Impl::Rust]
            .iter()
            .map(|&imp| {
                let work = scratch(&format!("diff-ro-{}-{}", v.name, imp.name()));
                let upper = work.join("upper");
                fs::create_dir_all(&upper).unwrap();
                let m = Mounted::new(imp, &img, &work, Some(&upper)).unwrap();
                let t = tree(&m.mnt);
                m.unmount();
                t
            })
            .collect();
        assert!(views[0] == views[1], "{}: views differ:\n{}", v.name, diff(&views[0], &views[1]));
    }
}

#[test]
fn identical_workload_traces_and_state() {
    need_go!();
    let img = default_image();
    let mut results = Vec::new();
    for imp in [Impl::Go, Impl::Rust] {
        let work = scratch(&format!("diff-rw-{}", imp.name()));
        let upper = work.join("upper");
        let m = Mounted::new(imp, &img, &work, Some(&upper)).unwrap();
        let trace = run(&m);
        let view = tree(&m.mnt);
        m.unmount();
        // Persisted state, seen through a fresh mount of the same implementation.
        let m = Mounted::new(imp, &img, &work, Some(&upper)).unwrap();
        let remount = tree(&m.mnt);
        m.unmount();
        // Overlay directory content (whiteouts + copied-up files).
        let upper_tree = tree(&upper);
        results.push((trace, view, remount, upper_tree));
    }
    let (g, r) = (&results[0], &results[1]);
    assert!(g.0 == r.0, "workload traces differ:\n{}", diff(&g.0, &r.0));
    assert!(g.1 == r.1, "mounted views differ:\n{}", diff(&g.1, &r.1));
    assert!(g.2 == r.2, "views after remount differ:\n{}", diff(&g.2, &r.2));
    assert!(g.3 == r.3, "overlay directories differ:\n{}", diff(&g.3, &r.3));
}

/// Go-written overlay directories must be readable by the Rust port
/// (upgrade path for existing RetroBat saves), and vice versa.
#[test]
fn overlay_dirs_are_interchangeable() {
    need_go!();
    let img = default_image();
    for (writer, reader) in [(Impl::Go, Impl::Rust), (Impl::Rust, Impl::Go)] {
        let work = scratch(&format!("diff-x-{}-{}", writer.name(), reader.name()));
        let upper = work.join("upper");
        let m = Mounted::new(writer, &img, &work, Some(&upper)).unwrap();
        run(&m);
        let want = tree(&m.mnt);
        m.unmount();
        let m = Mounted::new(reader, &img, &work, Some(&upper)).unwrap();
        let got = tree(&m.mnt);
        m.unmount();
        assert!(want == got, "{writer:?} -> {reader:?}:\n{}", diff(&want, &got));
    }
}

/// Intentional behaviour changes. Rust's behaviour is asserted; Go's is
/// recorded in the report so a regression in either direction is visible.
#[test]
fn known_differences() {
    need_go!();
    let img = default_image();
    let mut report = String::from("\nbehaviour                                  | go                       | rust\n");
    type Case = (&'static str, fn(&Mounted) -> String, &'static str);
    let cases: &[Case] = &[
        ("rmdir non-empty lower dir", |m| r(fs::remove_dir(m.path("SubDir"))), "err DirectoryNotEmpty"),
        ("rename lower directory", |m| r(fs::rename(m.path("SubDir"), m.path("Moved"))), "ok"),
        ("squashfs symlink type", |m| {
            if fs::symlink_metadata(m.path("link_to_file")).unwrap().file_type().is_symlink() { "symlink" } else { "file" }.into()
        }, "symlink"),
        ("open O_WRONLY w/o write copies up", |m| {
            drop(fs::OpenOptions::new().write(true).open(m.path("multi_noise")).unwrap());
            if m.upper.as_ref().unwrap().join("multi_noise").exists() { "copied" } else { "not copied" }.into()
        }, "not copied"),
        ("append (O_APPEND) to a file", |m| r((|| {
            use std::io::Write;
            fs::OpenOptions::new().append(true).open(m.path("frag_small_2"))?.write_all(b"x")
        })()), "ok"),
    ];
    // Read-only mount (no -overlay): Go's upper path becomes "" + path, so the
    // host's root directory leaks into the mount.
    let mut got = Vec::new();
    for imp in [Impl::Go, Impl::Rust] {
        let work = scratch(&format!("diff-known-ro-{}", imp.name()));
        let m = Mounted::new(imp, &img, &work, None).unwrap();
        got.push(if m.path("etc").exists() || m.path("usr").exists() { "host / leaks in" } else { "archive only" }.to_string());
        m.unmount();
    }
    report += &format!("{:<42} | {:<24} | {}\n", "read-only mount content", got[0], got[1]);
    assert_eq!(got[1], "archive only");
    // Compressor support.
    for v in ["lz4", "lzo", "lzma"] {
        let img = image(VARIANTS.iter().find(|x| x.name == v).unwrap());
        let got: Vec<String> = [Impl::Go, Impl::Rust]
            .iter()
            .map(|&imp| {
                let work = scratch(&format!("diff-known-{v}-{}", imp.name()));
                match Mounted::new(imp, &img, &work, None) {
                    Ok(m) => {
                        let ok = fs::read(m.path("SubDir/Deeper/data.bin")).is_ok();
                        m.unmount();
                        if ok { "reads" } else { "mounts, read fails" }.to_string()
                    }
                    Err(_) => "cannot open".to_string(),
                }
            })
            .collect();
        report += &format!("{:<42} | {:<24} | {}\n", format!("{v} archive"), got[0], got[1]);
        assert_eq!(got[1], "reads", "{v}");
    }
    for (name, f, want_rust) in cases {
        let mut got: Vec<String> = Vec::new();
        for imp in [Impl::Go, Impl::Rust] {
            let work = scratch(&format!("diff-known-{}", imp.name()));
            let upper = work.join("upper");
            let m = Mounted::new(imp, &img, &work, Some(&upper)).unwrap();
            got.push(f(&m));
            m.unmount();
        }
        let short = |x: &String| x.chars().take(24).collect::<String>();
        report += &format!("{name:<42} | {:<24} | {}\n", short(&got[0]), short(&got[1]));
        assert_eq!(&got[1], want_rust, "{name}");
    }
    eprintln!("{report}");
}

fn r(x: std::io::Result<()>) -> String {
    match x {
        Ok(()) => "ok".into(),
        Err(e) => format!("err {:?}", e.kind()),
    }
}
