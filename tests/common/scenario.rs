//! A scripted workload run through a mounted filesystem. Each step records
//! an observable outcome, so two implementations can be compared trace by
//! trace. Only behaviour shared by the Go and Rust versions is exercised here
//! (intentional differences live in differential.rs::known_differences).
#![allow(dead_code)]

use super::mount::Mounted;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

/// FNV-1a, enough to compare file contents in traces.
pub fn hash(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| (h ^ x as u64).wrapping_mul(0x100_0000_01b3))
}

fn res<T: std::fmt::Debug>(r: std::io::Result<T>) -> String {
    match r {
        Ok(v) => format!("ok {v:?}"),
        Err(e) => format!("err {:?}", e.kind()),
    }
}

/// Full recursive view: "path kind size hash" lines, sorted. Fixture
/// symlinks (named link_*) are skipped: Go reports them as their targets.
pub fn tree(root: &Path) -> Vec<String> {
    tree_except(root, &[])
}

/// Like [`tree`], skipping the given relative paths.
pub fn tree_except(root: &Path, skip: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    rec(root, root, skip, &mut out);
    out
}

fn rec(root: &Path, d: &Path, skip: &[&str], out: &mut Vec<String>) {
    {
        let mut es: Vec<_> = fs::read_dir(d).unwrap().map(|e| e.unwrap()).collect();
        es.sort_by_key(|e| e.file_name());
        for e in es {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("link_") {
                continue;
            }
            let p = e.path();
            let rel = p.strip_prefix(root).unwrap().to_string_lossy().into_owned();
            if skip.contains(&rel.as_str()) {
                continue;
            }
            match fs::metadata(&p) {
                Ok(m) if m.is_dir() => {
                    out.push(format!("{rel}/ dir"));
                    rec(root, &p, skip, out);
                }
                Ok(_) => match fs::read(&p) {
                    Ok(data) => out.push(format!("{rel} file {} {:016x}", data.len(), hash(&data))),
                    Err(e) => out.push(format!("{rel} read-error {:?}", e.kind())),
                },
                Err(e) => out.push(format!("{rel} stat-error {:?}", e.kind())),
            }
        }
    }
}

/// Runs the shared workload; returns the trace.
pub fn run(m: &Mounted) -> Vec<String> {
    let p = |r: &str| m.path(r);
    let mut t = Vec::new();
    let mut log = |step: &str, v: String| t.push(format!("{step}: {v}"));

    // Reads, including case-insensitive paths.
    for f in ["Config.ini", "multi_noise", "sparse", "frag_small_1", "subdir/file.txt", "SUBDIR/DEEPER/data.bin"] {
        log(&format!("read {f}"), res(fs::read(p(f)).map(|d| (d.len(), hash(&d)))));
    }
    log("stat missing", res(fs::metadata(p("nope")).map(|_| ())));
    log("bigdir count", res(fs::read_dir(p("bigdir")).map(|r| r.count())));
    // Partial reads at odd offsets.
    let f = fs::File::open(p("multi_text")).unwrap();
    let mut buf = vec![0u8; 70_000];
    for off in [0u64, 1, 131_071, 131_072, 400_000, 655_000] {
        log(&format!("pread multi_text@{off}"), res(f.read_at(&mut buf, off).map(|n| (n, hash(&buf[..n])))));
    }
    drop(f);

    // Writes (copy-on-write).
    // (O_APPEND itself is a known difference: Go fails it with EIO.)
    log("write at eof frag_small_2", res((|| {
        let f = fs::OpenOptions::new().write(true).open(p("frag_small_2"))?;
        f.write_all_at(b"APPENDED", f.metadata()?.len())
    })()));
    log("pwrite multi_noise", res((|| {
        let f = fs::OpenOptions::new().write(true).open(p("multi_noise"))?;
        f.write_all_at(b"PATCHED!", 200_000)
    })()));
    log("rw seek", res((|| {
        let mut f = fs::OpenOptions::new().read(true).write(true).open(p("one"))?;
        f.seek(SeekFrom::End(0))?;
        f.write_all(b"yz")?;
        f.seek(SeekFrom::Start(0))?;
        let mut s = String::new();
        f.read_to_string(&mut s)?;
        Ok(s)
    })()));
    log("create in lower dir", res(fs::write(p("SubDir/Deeper/new.sav"), b"save-data")));
    log("mkdir", res(fs::create_dir(p("newdir"))));
    log("write in new dir", res(fs::write(p("newdir/a"), b"aaa")));
    log("truncate lower", res(fs::OpenOptions::new().write(true).open(p("frag_small_1")).and_then(|f| f.set_len(10))));

    // Deletions.
    log("unlink lower", res(fs::remove_file(p("Config.ini"))));
    log("stat deleted", res(fs::metadata(p("Config.ini")).map(|_| ())));
    log("unlink case-variant", res(fs::remove_file(p("SubDir/Deeper/README.MD"))));
    log("unlink upper", res(fs::remove_file(p("newdir/a"))));
    log("rmdir upper empty", res(fs::remove_dir(p("newdir"))));
    log("recreate deleted", res(fs::write(p("Config.ini"), b"recreated")));

    // Renames.
    log("rename lower file", res(fs::rename(p("multi_text"), p("SubDir/moved.txt"))));
    log("rename upper file", res(fs::rename(p("SubDir/Deeper/new.sav"), p("SubDir/Deeper/renamed.sav"))));
    log("stat old name", res(fs::metadata(p("multi_text")).map(|_| ())));

    for d in ["", "SubDir", "SubDir/Deeper"] {
        let mut names: Vec<String> = fs::read_dir(p(d))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with("link_"))
            .collect();
        names.sort();
        log(&format!("ls /{d}"), names.join(","));
    }
    t
}
