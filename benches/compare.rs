//! Speed comparison: Go original vs Rust port, both mounted via FUSE on the
//! same image and driven by identical workloads. Also reports the Rust
//! library without FUSE and `unsquashfs` (C reference) as baselines.
//!
//!   GO_MOUNT_BIN=/path/to/go-mount cargo bench --bench compare
//!
//! Env: BENCH_COMP=zstd|xz|gzip (default zstd), BENCH_RUNS (default 3),
//!      BENCH_IMAGE=<existing image> (skips generation; must contain the
//!      same layout), BENCH_ONLY=<scenario substring>.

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

use common::mount::{Impl, Mounted, fuse_available, go_bin};
use common::{noise, text};
use squashoverlay::layer::SquashLayer;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MB: usize = 1 << 20;
const BIG: usize = 256 * MB;
const SMALL_FILES: usize = 4000;

fn bench_dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("bench");
    fs::create_dir_all(&d).unwrap();
    d
}

fn small_path(i: usize) -> String {
    format!("game/data/d{:02}/sub{}/file_{i:05}.dat", i % 40, i % 7)
}

fn build_image(comp: &str) -> PathBuf {
    if let Some(p) = std::env::var_os("BENCH_IMAGE") {
        return PathBuf::from(p);
    }
    let dir = bench_dir();
    let src = dir.join("src");
    if !src.join(".done").exists() {
        eprintln!("generating benchmark source tree (~{} MB)...", (2 * BIG) / MB + 100);
        let _ = fs::remove_dir_all(&src);
        fs::create_dir_all(src.join("game")).unwrap();
        let mut f = fs::File::create(src.join("game/big_noise.bin")).unwrap();
        for i in 0..(BIG / (16 * MB)) {
            f.write_all(&noise(100 + i as u64, 16 * MB)).unwrap();
        }
        let mut f = fs::File::create(src.join("game/big_text.bin")).unwrap();
        for i in 0..(BIG / (16 * MB)) {
            // Mix text and some noise so it compresses ~3-4x, like game assets.
            let mut chunk = text(12 * MB);
            chunk.extend(noise(200 + i as u64, 4 * MB));
            f.write_all(&chunk).unwrap();
        }
        for i in 0..SMALL_FILES {
            let p = src.join(small_path(i));
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let len = 1000 + (i * 7919) % 48_000;
            let data = if i % 2 == 0 { text(len) } else { noise(i as u64, len) };
            fs::write(p, data).unwrap();
        }
        fs::write(src.join(".done"), b"").unwrap();
    }
    let img = dir.join(format!("bench-{comp}.squashfs"));
    if !img.exists() {
        eprintln!("mksquashfs -comp {comp} ...");
        let tmp = img.with_extension("tmp");
        let st = Command::new("mksquashfs")
            .arg(&src)
            .arg(&tmp)
            .args(["-noappend", "-quiet", "-no-progress", "-no-xattrs", "-comp", comp])
            .status()
            .unwrap();
        assert!(st.success());
        fs::rename(tmp, &img).unwrap();
    }
    img
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

struct Row {
    name: String,
    unit: &'static str,
    higher_better: bool,
    go: Option<f64>,
    rust: f64,
}

fn secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

fn read_file(p: &Path) -> usize {
    let mut f = fs::File::open(p).unwrap();
    let mut buf = vec![0u8; MB];
    let mut n = 0;
    loop {
        let k = f.read(&mut buf).unwrap();
        if k == 0 {
            return n;
        }
        n += k;
    }
}

/// One scenario: given a fresh mount, returns (value).
type Scenario = (&'static str, &'static str, bool, bool, fn(&Mounted) -> f64);

fn scenarios() -> Vec<Scenario> {
    vec![
        ("seq read 256 MiB incompressible", "MB/s", true, false, |m| {
            let t = Instant::now();
            let n = read_file(&m.path("game/big_noise.bin"));
            n as f64 / MB as f64 / secs(t.elapsed())
        }),
        ("seq read 256 MiB compressible", "MB/s", true, false, |m| {
            let t = Instant::now();
            let n = read_file(&m.path("game/big_text.bin"));
            n as f64 / MB as f64 / secs(t.elapsed())
        }),
        ("random 4 KiB reads (x4000)", "ms", false, false, |m| {
            let f = fs::File::open(m.path("game/big_text.bin")).unwrap();
            let mut buf = vec![0u8; 4096];
            let mut x = 0x1234_5678u64;
            let t = Instant::now();
            for _ in 0..4000 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                f.read_at(&mut buf, x % (BIG as u64 - 4096)).unwrap();
            }
            secs(t.elapsed()) * 1000.0
        }),
        ("read 4000 small files", "ms", false, false, |m| {
            let t = Instant::now();
            for i in 0..SMALL_FILES {
                fs::read(m.path(&small_path(i))).unwrap();
            }
            secs(t.elapsed()) * 1000.0
        }),
        ("tree walk + stat (all entries)", "ms", false, false, |m| {
            fn walk(d: &Path) -> usize {
                let mut n = 0;
                for e in fs::read_dir(d).unwrap() {
                    let e = e.unwrap();
                    let md = fs::metadata(e.path()).unwrap();
                    n += 1;
                    if md.is_dir() {
                        n += walk(&e.path());
                    }
                }
                n
            }
            let t = Instant::now();
            walk(&m.mnt);
            secs(t.elapsed()) * 1000.0
        }),
        ("stat x20000, mixed-case paths", "ms", false, false, |m| {
            let paths: Vec<PathBuf> = (0..200)
                .map(|i| {
                    let p = small_path(i * 13);
                    m.path(&if i % 2 == 0 { p.to_uppercase().replace("FILE_", "file_") } else { p })
                })
                .collect();
            let t = Instant::now();
            for r in 0..100 {
                for p in &paths {
                    let _ = fs::metadata(p);
                }
                let _ = r;
            }
            secs(t.elapsed()) * 1000.0
        }),
        ("copy-on-write 256 MiB file (1-byte write)", "ms", false, true, |m| {
            let t = Instant::now();
            let f = fs::OpenOptions::new().write(true).open(m.path("game/big_text.bin")).unwrap();
            f.write_all_at(b"X", 0).unwrap();
            drop(f);
            secs(t.elapsed()) * 1000.0
        }),
        ("write 64 MiB new file", "MB/s", true, true, |m| {
            let data = noise(9, 4 * MB);
            let t = Instant::now();
            let mut f = fs::File::create(m.path("game/new_save.bin")).unwrap();
            for _ in 0..16 {
                f.write_all(&data).unwrap();
            }
            f.sync_all().unwrap();
            drop(f);
            64.0 / secs(t.elapsed())
        }),
    ]
}

pub fn main() {
    let comp = std::env::var("BENCH_COMP").unwrap_or_else(|_| "zstd".into());
    let runs: usize = std::env::var("BENCH_RUNS").ok().and_then(|s| s.parse().ok()).unwrap_or(3);
    let only = std::env::var("BENCH_ONLY").ok();
    if !fuse_available() {
        eprintln!("FUSE not available; nothing to compare");
        return;
    }
    let img = build_image(&comp);
    // Warm the host page cache for the archive file so both sides start equal.
    read_file(&img);
    let imps: Vec<Impl> = if go_bin().is_some() { vec![Impl::Go, Impl::Rust] } else {
        eprintln!("GO_MOUNT_BIN not set: Rust only");
        vec![Impl::Rust]
    };
    let work = bench_dir().join("work");
    let mut rows: Vec<Row> = Vec::new();

    // Mount latency.
    let mut startup = std::collections::HashMap::new();
    for &imp in &imps {
        let mut v = Vec::new();
        for i in 0..runs.max(5) {
            let w = work.join(format!("start-{}-{i}", imp.name()));
            let _ = fs::remove_dir_all(&w);
            fs::create_dir_all(&w).unwrap();
            let m = Mounted::new(imp, &img, &w, Some(&w.join("upper"))).unwrap();
            let t = Instant::now();
            fs::read_dir(&m.mnt).unwrap().count();
            v.push((secs(m.startup) + secs(t.elapsed())) * 1000.0);
            m.unmount();
        }
        startup.insert(imp, median(v));
    }
    rows.push(Row {
        name: "mount + first listing".into(),
        unit: "ms",
        higher_better: false,
        go: startup.get(&Impl::Go).copied(),
        rust: startup[&Impl::Rust],
    });

    for (name, unit, higher, writes, f) in scenarios() {
        if only.as_deref().is_some_and(|o| !name.contains(o)) {
            continue;
        }
        let mut res = std::collections::HashMap::new();
        for &imp in &imps {
            let mut v = Vec::new();
            for i in 0..runs {
                let w = work.join(format!("{}-{i}", imp.name()));
                let _ = fs::remove_dir_all(&w);
                fs::create_dir_all(&w).unwrap();
                let upper = w.join("upper");
                let m = Mounted::new(imp, &img, &w, Some(&upper)).unwrap();
                v.push(f(&m));
                m.unmount();
                if writes {
                    let _ = fs::remove_dir_all(&upper);
                }
            }
            eprintln!("  {name:<44} {:<5} {:>10.1} {unit}", imp.name(), median(v.clone()));
            res.insert(imp, median(v));
        }
        rows.push(Row { name: name.into(), unit, higher_better: higher, go: res.get(&Impl::Go).copied(), rust: res[&Impl::Rust] });
    }
    let _ = fs::remove_dir_all(&work);

    // Baselines without FUSE.
    let layer = SquashLayer::open(&img).unwrap();
    let lib_seq = median((0..runs).map(|_| {
        let r = layer.open_file("/game/big_text.bin").unwrap();
        let mut buf = vec![0u8; 128 * 1024];
        let t = Instant::now();
        let mut off = 0u64;
        loop {
            let n = r.read_at(&mut buf, off).unwrap();
            if n == 0 { break; }
            off += n as u64;
        }
        off as f64 / MB as f64 / secs(t.elapsed())
    }).collect());
    let lib_copy = median((0..runs).map(|_| {
        let t = Instant::now();
        let n = layer.copy_to("/game/big_text.bin", &mut std::io::sink()).unwrap();
        n as f64 / MB as f64 / secs(t.elapsed())
    }).collect());
    let unsq = median((0..runs).map(|_| {
        let t = Instant::now();
        let st = Command::new("unsquashfs").args(["-cat"]).arg(&img).arg("game/big_text.bin")
            .stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap();
        assert!(st.success());
        BIG as f64 / MB as f64 / secs(t.elapsed())
    }).collect());

    println!("\n## squashoverlay: Go vs Rust ({comp} image, median of {runs} runs, FUSE on Linux)\n");
    println!("| scenario | unit | Go | Rust | Rust vs Go |");
    println!("|---|---|---:|---:|---:|");
    for r in &rows {
        let (go, ratio) = match r.go {
            Some(g) => {
                let speedup = if r.higher_better { r.rust / g } else { g / r.rust };
                (format!("{g:.1}"), format!("{speedup:.2}x {}", if speedup >= 1.0 { "faster" } else { "slower" }))
            }
            None => ("-".into(), "-".into()),
        };
        println!("| {} | {} | {go} | {:.1} | {ratio} |", r.name, r.unit, r.rust);
    }
    println!("\nBaselines (no FUSE):");
    println!("- Rust library sequential read_at: {lib_seq:.0} MB/s");
    println!("- Rust library parallel copy_to (CoW path): {lib_copy:.0} MB/s");
    println!("- unsquashfs -cat (C reference): {unsq:.0} MB/s");
}
}
