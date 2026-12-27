//! Overlay behaviour, ported from the Go implementation (fs.go,
//! overlay_windows.go, squash.go, migrate.go and the tests/ programs).
//! Tests marked "FIX" cover places where the Rust port intentionally
//! improves on a Go bug; everything else pins Go-compatible behaviour.

//! Runs on Linux and (against fixtures built on Linux) on the Windows
//! build under Wine: CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER=wine.

mod common;

use common::*;
use squashoverlay::layer::{SquashLayer, to_fs_path};
use squashoverlay::migrate::migrate_deletions;
use squashoverlay::overlay::{FileType, OpenMode, Options, Overlay};
use std::fs;
use std::io::ErrorKind;
use std::path::PathBuf;

struct Fx {
    ov: Overlay,
    upper: PathBuf,
    dir: PathBuf,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn fx(name: &str, opts: Options) -> Fx {
    let dir = scratch(name);
    let upper = dir.join("upper");
    fs::create_dir_all(&upper).unwrap();
    let ov = Overlay::new(SquashLayer::open(default_image()).unwrap(), Some(upper.clone()), opts);
    Fx { ov, upper, dir }
}

fn win(name: &str) -> Fx {
    fx(name, Options::windows())
}
fn lin(name: &str) -> Fx {
    fx(name, Options::linux())
}

fn read_all(ov: &Overlay, p: &str) -> Vec<u8> {
    let f = ov.open(p, OpenMode::default(), 0).unwrap();
    let mut out = Vec::new();
    let mut buf = vec![0u8; 50_000];
    loop {
        let n = f.read_at(&mut buf, out.len() as u64).unwrap();
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
    }
    out
}

fn names(ov: &Overlay, p: &str) -> Vec<String> {
    ov.read_dir(p).unwrap().into_iter().map(|(n, _)| n).collect()
}

fn src(rel: &str) -> Vec<u8> {
    fs::read(source_tree().join(rel)).unwrap()
}

fn rw() -> OpenMode {
    OpenMode { write: true, ..Default::default() }
}

// ── path helpers (tests/test_tofspath.go, tests/test_mergeDir.go) ──────

#[test]
fn to_fs_path_matches_go() {
    for (i, o) in [
        ("/", "."),
        ("\\", "."),
        ("", "."),
        ("/dir/file", "dir/file"),
        ("\\dir\\file", "dir/file"),
        ("//dir/file", "dir/file"),
        ("\\/autorun.cmd", "autorun.cmd"),
    ] {
        assert_eq!(to_fs_path(i), o, "{i:?}");
    }
}

// ── lower layer access (squash.go) ──────────────────────────────────

#[test]
fn reads_through_to_squashfs() {
    let f = win("readthrough");
    assert_eq!(read_all(&f.ov, "/multi_text"), src("multi_text"));
    assert_eq!(read_all(&f.ov, "\\SubDir\\Deeper\\data.bin"), src("SubDir/Deeper/data.bin"));
    let a = f.ov.stat("/multi_noise").unwrap();
    assert_eq!((a.kind, a.size, a.in_upper), (FileType::File, src("multi_noise").len() as u64, false));
    assert!(f.ov.stat("/").unwrap().is_dir());
    assert_eq!(f.ov.stat("/nope").unwrap_err().kind(), ErrorKind::NotFound);
    // Reading never touches the upper directory.
    assert_eq!(fs::read_dir(&f.upper).unwrap().count(), 0);
}

#[test]
fn case_insensitive_lookup() {
    let f = win("caseins");
    assert_eq!(read_all(&f.ov, "/subdir/file.txt"), b"nested file\n");
    assert_eq!(read_all(&f.ov, "/SUBDIR/DEEPER/README.MD"), b"# readme\n");
    assert_eq!(read_all(&f.ov, "/config.INI"), src("Config.ini"));
    assert!(f.ov.stat("/SUBDIR").unwrap().is_dir());
    assert_eq!(names(&f.ov, "/subdir/deeper"), vec!["data.bin", "readme.md"]);
}

#[test]
fn dir_entry_matches_the_listing() {
    let f = win("direntry");
    fs::write(f.upper.join("zz_upper_only"), b"u").unwrap();
    f.ov.remove_file("/multi_text").unwrap();
    // every listed entry found alone, with its listed spelling and kind
    for dir in ["/", "/SubDir", "/bigdir"] {
        for (name, a) in f.ov.read_dir(dir).unwrap() {
            let (spelled, b) = f.ov.dir_entry(dir, &name).unwrap_or_else(|| panic!("{dir} {name}"));
            assert_eq!((spelled.as_str(), a.kind, a.size), (name.as_str(), b.kind, b.size));
        }
    }
    // another case: the image's spelling
    assert_eq!(f.ov.dir_entry("/subdir/deeper", "README.MD").unwrap().0, "readme.md");
    // an upper entry asked in upper case (WinFsp's patterns): its own spelling (a
    // case-insensitive upper layer: Windows)
    #[cfg(windows)]
    assert_eq!(f.ov.dir_entry("/", "ZZ_UPPER_ONLY").unwrap().0, "zz_upper_only");
    assert_eq!(f.ov.dir_entry("/", "zz_upper_only").unwrap().0, "zz_upper_only");
    assert_eq!(f.ov.dir_entry("/", "config.ini").unwrap().0, "Config.ini");
    // absent, whited out, markers, dot entries: none
    assert!(f.ov.dir_entry("/", "missing").is_none());
    assert!(f.ov.dir_entry("/", "multi_text").is_none());
    assert!(f.ov.dir_entry("/", ".wh.multi_text").is_none());
    assert!(f.ov.dir_entry("/SubDir", ".").is_none());
}

#[test]
fn resolve_path_returns_canonical_case() {
    let l = SquashLayer::open(default_image()).unwrap();
    assert_eq!(l.resolve_path("/subdir/deeper/README.md"), "/SubDir/Deeper/readme.md");
    assert_eq!(l.resolve_path("/SubDir/File.TXT"), "/SubDir/File.TXT"); // already canonical
    assert_eq!(l.resolve_path("/missing/x"), "/missing/x"); // not found → unchanged
    assert_eq!(l.resolve_path("\\config.ini"), "/Config.ini");
}

#[cfg(unix)]
#[test]
fn symlinks_followed_on_windows_kept_on_linux() {
    let w = win("symw");
    assert_eq!(w.ov.stat("/link_to_file").unwrap().kind, FileType::File);
    assert_eq!(read_all(&w.ov, "/link_to_dir/File.TXT"), b"nested file\n");
    let l = lin("syml");
    assert_eq!(l.ov.stat("/link_to_file").unwrap().kind, FileType::Symlink);
    assert_eq!(l.ov.read_link("/link_to_file").unwrap(), "Config.ini");
}

// ── directory merging (fs.go Readdir / overlay_windows.go mergeDir) ──

#[test]
fn merge_dir_unions_and_sorts() {
    let f = win("merge");
    fs::write(f.upper.join("zz_upper_only"), b"u").unwrap();
    fs::write(f.upper.join("AA_upper"), b"u").unwrap();
    let n = names(&f.ov, "/");
    let mut sorted = n.clone();
    sorted.sort();
    assert_eq!(n, sorted, "listing must be sorted");
    assert!(n.contains(&"zz_upper_only".into()) && n.contains(&"AA_upper".into()));
    assert!(n.contains(&"multi_text".into()));
    assert_eq!(names(&f.ov, "/bigdir").len(), 600);
}

#[test]
fn upper_entry_shadows_lower() {
    let f = win("shadow");
    fs::write(f.upper.join("Config.ini"), b"upper wins").unwrap();
    assert_eq!(read_all(&f.ov, "/Config.ini"), b"upper wins");
    let e: Vec<_> = f.ov.read_dir("/").unwrap().into_iter().filter(|(n, _)| n == "Config.ini").collect();
    assert_eq!(e.len(), 1);
    assert!(e[0].1.in_upper);
}

#[test]
fn windows_merge_dedupes_case_insensitively() {
    let f = win("dedupe-win");
    fs::write(f.upper.join("config.ini"), b"lower-case upper copy").unwrap();
    let n = names(&f.ov, "/");
    assert_eq!(n.iter().filter(|x| x.eq_ignore_ascii_case("config.ini")).count(), 1, "{n:?}");
}

#[cfg(unix)] // needs a case-sensitive host filesystem
#[test]
fn linux_merge_is_case_sensitive() {
    let f = lin("dedupe-lin");
    fs::write(f.upper.join("config.ini"), b"x").unwrap();
    let n = names(&f.ov, "/");
    assert!(n.contains(&"config.ini".into()) && n.contains(&"Config.ini".into()), "{n:?}");
}

#[test]
fn windows_hides_wine_prefix_entries() {
    let w = win("hidden");
    let n = names(&w.ov, "/");
    assert!(!n.iter().any(|x| x == "system.reg" || x == ".update-timestamp"), "{n:?}");
    assert_eq!(names(&w.ov, "/drive_c"), vec!["game"]);
    // Hidden from listings only: direct access still works (as in Go).
    assert!(w.ov.stat("/system.reg").is_ok());
    let l = lin("hidden-lin");
    assert!(names(&l.ov, "/").contains(&"system.reg".into()));
}

#[test]
fn whiteout_hides_case_insensitively() {
    let f = win("wh-case");
    fs::write(f.upper.join(".wh.config.ini"), b"").unwrap();
    assert!(!names(&f.ov, "/").iter().any(|x| x.eq_ignore_ascii_case("config.ini")));
    // Path lookups find whiteouts through the host filesystem: case-insensitive
    // on NTFS (Windows), exact + canonical case elsewhere — same as Go.
    #[cfg(windows)]
    assert_eq!(f.ov.stat("/Config.ini").unwrap_err().kind(), ErrorKind::NotFound);
    fs::write(f.upper.join(".wh.Config.ini"), b"").unwrap();
    assert_eq!(f.ov.stat("/Config.ini").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(f.ov.stat("/config.ini").unwrap_err().kind(), ErrorKind::NotFound);
}

#[test]
fn opaque_dir_hides_all_lower_entries() {
    let f = win("opaque");
    fs::create_dir_all(f.upper.join("SubDir")).unwrap();
    fs::write(f.upper.join("SubDir/.wh..wh..opq"), b"").unwrap();
    fs::write(f.upper.join("SubDir/mine"), b"m").unwrap();
    assert_eq!(names(&f.ov, "/SubDir"), vec!["mine"]);
}

#[test]
fn whiteout_markers_never_listed() {
    let f = win("nomarkers");
    fs::write(f.upper.join(".wh.one"), b"").unwrap();
    fs::write(f.upper.join(".wh..wh..opq"), b"").unwrap();
    assert!(!names(&f.ov, "/").iter().any(|n| n.starts_with(".wh.")));
}

// ── copy-on-write ───────────────────────────────────────────────────

#[test]
fn write_copies_up_and_preserves_lower() {
    let f = win("cow");
    let h = f.ov.open("/multi_noise", rw(), 0).unwrap();
    h.write_at(&f.ov, b"PATCH", 10).unwrap();
    drop(h);
    let mut want = src("multi_noise");
    want[10..15].copy_from_slice(b"PATCH");
    assert_eq!(fs::read(f.upper.join("multi_noise")).unwrap(), want);
    assert_eq!(read_all(&f.ov, "/multi_noise"), want);
    // The archive itself is untouched.
    let mut orig = Vec::new();
    f.ov.squash.copy_to("/multi_noise", &mut orig).unwrap();
    assert_eq!(orig, src("multi_noise"));
}

#[cfg(unix)]
#[test]
fn cow_preserves_permissions() {
    let f = lin("cow-perm");
    let h = f.ov.open("/perms/exec.sh", rw(), 0).unwrap();
    h.write_at(&f.ov, b"#", 0).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(fs::metadata(f.upper.join("perms/exec.sh")).unwrap().permissions().mode() & 0o777, 0o755);
}

#[test]
fn cow_of_case_variant_path_uses_requested_name() {
    let f = win("cow-case");
    let h = f.ov.open("/subdir/file.txt", rw(), 0).unwrap();
    h.write_at(&f.ov, b"N", 0).unwrap();
    assert_eq!(read_all(&f.ov, "/SubDir/File.TXT").len(), b"nested file\n".len());
}

/// FIX: Go copied a file up as soon as it was opened with write access;
/// the port copies lazily on the first write.
#[test]
fn open_for_write_without_writing_does_not_copy() {
    let f = win("lazy-cow");
    let h = f.ov.open("/multi_text", rw(), 0).unwrap();
    assert!(h.is_lower());
    let mut b = [0u8; 4];
    h.read_at(&mut b, 0).unwrap();
    drop(h);
    assert!(!f.upper.join("multi_text").exists());
}

/// FIX: Go copied the whole file before truncating it.
#[test]
fn truncating_open_creates_empty_upper_without_copy() {
    let f = win("trunc-open");
    let h = f.ov.open("/multi_noise", OpenMode { write: true, truncate: true, ..Default::default() }, 0).unwrap();
    assert!(!h.is_lower());
    assert_eq!(fs::metadata(f.upper.join("multi_noise")).unwrap().len(), 0);
    assert_eq!(f.ov.stat("/multi_noise").unwrap().size, 0);
}

#[test]
fn set_len_and_truncate_path() {
    let f = win("setlen");
    let h = f.ov.open("/multi_text", rw(), 0).unwrap();
    h.set_len(&f.ov, 100).unwrap();
    assert_eq!(read_all(&f.ov, "/multi_text"), src("multi_text")[..100]);
    f.ov.truncate("/frag_small_2", 10).unwrap();
    assert_eq!(read_all(&f.ov, "/frag_small_2"), src("frag_small_2")[..10]);
    f.ov.truncate("/multi_noise", 0).unwrap();
    assert_eq!(f.ov.stat("/multi_noise").unwrap().size, 0);
}

#[test]
fn two_handles_share_one_copy() {
    let f = win("two-handles");
    let a = f.ov.open("/frag_small_2", rw(), 0).unwrap();
    let b = f.ov.open("/frag_small_2", rw(), 0).unwrap();
    a.write_at(&f.ov, b"AAAA", 0).unwrap();
    b.write_at(&f.ov, b"BB", 2).unwrap(); // must not re-copy over A's write
    let got = read_all(&f.ov, "/frag_small_2");
    assert_eq!(&got[..4], b"AABB");
}

/// The upper index (names of the upper directories, read once): lookups made
/// before a change through the overlay must not hide it.
#[test]
fn upper_index_follows_overlay_changes() {
    let f = win("index");
    assert!(f.ov.exists("/multi_text"));
    assert!(!f.ov.exists("/newdir/new.txt"));
    f.ov.mkdir("/newdir", 0o755).unwrap();
    drop(f.ov.open("/newdir/new.txt", OpenMode { write: true, create: true, ..Default::default() }, 0o644).unwrap());
    assert!(f.ov.stat("/newdir/new.txt").unwrap().in_upper);
    f.ov.remove_file("/multi_text").unwrap();
    assert!(!f.ov.exists("/multi_text"));
    assert!(!names(&f.ov, "/").contains(&"multi_text".to_string()));
    drop(f.ov.open("/multi_text", OpenMode { write: true, create: true, ..Default::default() }, 0o644).unwrap());
    assert_eq!(f.ov.stat("/multi_text").unwrap().size, 0);
    f.ov.rename("/newdir/new.txt", "/moved.txt", false).unwrap();
    assert!(f.ov.exists("/moved.txt") && !f.ov.exists("/newdir/new.txt"));
    let h = f.ov.open("/frag_small_2", rw(), 0).unwrap();
    assert!(!f.ov.stat("/frag_small_2").unwrap().in_upper);
    h.write_at(&f.ov, b"x", 0).unwrap();
    assert!(f.ov.stat("/frag_small_2").unwrap().in_upper);
}

/// With Windows' cache on, WinFsp writes a file's cached pages through any of its
/// opens: a read-only open of an image file, written after another open copied
/// it up, must write into that copy (not copy the image's file over it).
#[test]
fn read_only_lower_handle_writes_into_existing_copy() {
    let f = win("ro-lower-write");
    let ro = f.ov.open("/frag_small_2", OpenMode::default(), 0).unwrap();
    assert!(ro.is_lower());
    let w = f.ov.open("/frag_small_2", rw(), 0).unwrap();
    w.write_at(&f.ov, b"AAAA", 0).unwrap();
    ro.write_at(&f.ov, b"BB", 2).unwrap();
    let got = read_all(&f.ov, "/frag_small_2");
    assert_eq!(&got[..4], b"AABB");
}

/// FIX (Windows cache): a read-only open of a file of the upper layer was a
/// read-only handle; WinFsp's cache writing another open's data through it
/// failed and the data was lost (a zero-filled DLL in the save folder).
#[cfg(windows)]
#[test]
fn read_only_upper_handle_can_be_written_through() {
    let f = win("ro-upper-write");
    fs::write(f.upper.join("saved.bin"), vec![0u8; 8192]).unwrap();
    let ro = f.ov.open("/saved.bin", OpenMode::default(), 0).unwrap();
    assert!(!ro.is_lower());
    ro.write_at(&f.ov, b"DATA", 4096).unwrap();
    drop(ro);
    let got = fs::read(f.upper.join("saved.bin")).unwrap();
    assert_eq!(&got[4096..4100], b"DATA");
}

/// FIX: Go's CoW temp file was "<name>.tmp", clobbering a real file of that name.
#[test]
fn cow_never_clobbers_or_leaks_temp_files() {
    let f = win("cow-tmp");
    fs::write(f.upper.join("multi_text.tmp"), b"user data").unwrap();
    let h = f.ov.open("/multi_text", rw(), 0).unwrap();
    h.write_at(&f.ov, b"x", 0).unwrap();
    assert_eq!(fs::read(f.upper.join("multi_text.tmp")).unwrap(), b"user data");
    let leftovers: Vec<_> = fs::read_dir(&f.upper)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".wh..wh..tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

// ── creation ────────────────────────────────────────────────────────

#[test]
fn create_new_file_in_lower_only_dir() {
    let f = win("create");
    let h = f.ov.open("/SubDir/Deeper/new.sav", OpenMode { write: true, create: true, ..Default::default() }, 0o644).unwrap();
    h.write_at(&f.ov, b"save", 0).unwrap();
    assert_eq!(fs::read(f.upper.join("SubDir/Deeper/new.sav")).unwrap(), b"save");
    assert!(names(&f.ov, "/SubDir/Deeper").contains(&"new.sav".into()));
    assert!(names(&f.ov, "/SubDir/Deeper").contains(&"data.bin".into()));
}

#[test]
fn exclusive_create_fails_on_existing() {
    let f = win("excl");
    let m = OpenMode { write: true, create: true, exclusive: true, ..Default::default() };
    assert_eq!(f.ov.open("/Config.ini", m, 0o644).err().unwrap().kind(), ErrorKind::AlreadyExists);
}

#[test]
fn mkdir_and_existing_mkdir() {
    let f = win("mkdir");
    f.ov.mkdir("/newdir/", 0o755).unwrap();
    assert!(f.upper.join("newdir").is_dir());
    assert_eq!(f.ov.mkdir("/SubDir", 0o755).unwrap_err().kind(), ErrorKind::AlreadyExists);
}

#[test]
fn nothing_is_created_under_a_file_or_a_missing_directory() {
    let f = win("under-a-file");
    // Left 4 Dead Survivors creates "left4dead2.exe\\platform\\config": the upper directories
    // made for it turned its executable into a directory
    for p in ["/SubDir/File.TXT/platform", "/SubDir/File.TXT/platform/config", "/missing/dir"] {
        assert_eq!(f.ov.mkdir(p, 0o755).unwrap_err().kind(), ErrorKind::NotFound, "mkdir {p}");
        let create = OpenMode { write: true, create: true, ..Default::default() };
        assert_eq!(f.ov.open(p, create, 0o644).err().unwrap().kind(), ErrorKind::NotFound, "create {p}");
        assert_eq!(f.ov.rename("/SubDir/File.TXT", p, false).unwrap_err().kind(), ErrorKind::NotFound, "rename {p}");
    }
    assert_eq!(f.ov.stat("/SubDir/File.TXT").unwrap().kind, FileType::File);
    assert!(!f.upper.join("SubDir").exists() && !f.upper.join("missing").exists());
}

// ── deletion & whiteouts ────────────────────────────────────────────

#[test]
fn delete_lower_file_plants_canonical_whiteout() {
    let f = win("unlink");
    f.ov.remove_file("/subdir/FILE.txt").unwrap();
    assert!(f.upper.join("SubDir/.wh.File.TXT").exists(), "whiteout must use squashfs casing");
    for p in ["/SubDir/File.TXT", "/subdir/file.txt"] {
        assert_eq!(f.ov.stat(p).unwrap_err().kind(), ErrorKind::NotFound, "{p}");
    }
    assert!(!names(&f.ov, "/SubDir").contains(&"File.TXT".into()));
    assert_eq!(f.ov.open("/SubDir/File.TXT", OpenMode::default(), 0).err().unwrap().kind(), ErrorKind::NotFound);
}

#[test]
fn delete_upper_only_file_leaves_no_whiteout() {
    let f = win("unlink-upper");
    fs::write(f.upper.join("mine"), b"x").unwrap();
    f.ov.remove_file("/mine").unwrap();
    assert!(!f.upper.join("mine").exists() && !f.upper.join(".wh.mine").exists());
}

#[test]
fn delete_copied_up_file_removes_both() {
    let f = win("unlink-both");
    f.ov.open("/one", rw(), 0).unwrap().write_at(&f.ov, b"y", 0).unwrap();
    f.ov.remove_file("/one").unwrap();
    assert!(!f.upper.join("one").exists() && f.upper.join(".wh.one").exists());
    assert!(!f.ov.exists("/one"));
}

#[test]
fn recreate_after_delete_clears_whiteout() {
    let f = win("recreate");
    f.ov.remove_file("/Config.ini").unwrap();
    let m = OpenMode { write: true, create: true, ..Default::default() };
    let h = f.ov.open("/config.ini", m, 0o644).unwrap();
    h.write_at(&f.ov, b"new", 0).unwrap();
    assert!(!f.upper.join(".wh.Config.ini").exists());
    assert_eq!(read_all(&f.ov, "/config.ini"), b"new");
}

#[test]
fn deleting_missing_entry_is_not_found() {
    let f = win("unlink-missing");
    assert_eq!(f.ov.remove_file("/nope").unwrap_err().kind(), ErrorKind::NotFound);
    assert_eq!(f.ov.remove_file("/SubDir").unwrap_err().kind(), ErrorKind::IsADirectory);
}

/// FIX: Go's Linux Rmdir planted a whiteout on a non-empty lower directory,
/// silently deleting everything in it.
#[test]
fn rmdir_refuses_non_empty() {
    let f = lin("rmdir-nonempty");
    assert_eq!(f.ov.remove_dir("/SubDir").unwrap_err().kind(), ErrorKind::DirectoryNotEmpty);
    assert!(f.ov.exists("/SubDir/File.TXT"));
}

#[test]
fn rmdir_after_emptying_lower_dir() {
    let f = win("rmdir");
    for n in names(&f.ov, "/SubDir/Deeper") {
        f.ov.remove_file(&format!("/SubDir/Deeper/{n}")).unwrap();
    }
    f.ov.remove_dir("/SubDir/Deeper").unwrap();
    assert!(f.upper.join("SubDir/.wh.Deeper").exists());
    assert!(!f.ov.exists("/SubDir/Deeper"));
    f.ov.remove_dir("/emptydir").unwrap();
    assert!(!names(&f.ov, "/").contains(&"emptydir".into()));
}

/// FIX (Windows): Go only checked the entry itself for a whiteout, so files
/// under a deleted lower directory stayed reachable by full path. FUSE hides
/// this (the kernel looks up component by component); WinFsp opens by full path.
#[test]
fn whiteout_hides_descendants() {
    let f = win("wh-desc");
    fs::write(f.upper.join(".wh.SubDir"), b"").unwrap();
    assert!(!f.ov.exists("/SubDir/File.TXT"));
    assert!(!f.ov.exists("/subdir/deeper/readme.md"));
}

/// Re-creating a deleted lower directory must not resurrect its content.
/// (Go gets this right only because its failed os.Remove leaves the old
/// whiteouts behind; the port marks the new directory opaque explicitly.)
#[test]
fn mkdir_over_deleted_lower_dir_is_opaque() {
    let f = win("mkdir-opq");
    for n in names(&f.ov, "/SubDir/Deeper") {
        f.ov.remove_file(&format!("/SubDir/Deeper/{n}")).unwrap();
    }
    f.ov.remove_dir("/SubDir/Deeper").unwrap();
    f.ov.mkdir("/SubDir/Deeper", 0o755).unwrap();
    assert!(names(&f.ov, "/SubDir/Deeper").is_empty());
    assert!(f.upper.join("SubDir/Deeper/.wh..wh..opq").exists());
}

// ── rename ──────────────────────────────────────────────────────────

#[test]
fn rename_lower_file() {
    let f = win("mv-lower");
    f.ov.rename("/multi_text", "/SubDir/moved.txt", false).unwrap();
    assert_eq!(read_all(&f.ov, "/SubDir/moved.txt"), src("multi_text"));
    assert!(!f.ov.exists("/multi_text"));
    assert!(f.upper.join(".wh.multi_text").exists());
}

#[test]
fn rename_upper_file() {
    let f = win("mv-upper");
    fs::write(f.upper.join("a"), b"A").unwrap();
    f.ov.rename("/a", "/b", false).unwrap();
    assert!(!f.upper.join("a").exists() && !f.upper.join(".wh.a").exists());
    assert_eq!(read_all(&f.ov, "/b"), b"A");
}

#[test]
fn rename_back_restores_name() {
    let f = win("mv-back");
    f.ov.rename("/Config.ini", "/x.ini", false).unwrap();
    f.ov.rename("/x.ini", "/Config.ini", false).unwrap();
    assert_eq!(read_all(&f.ov, "/Config.ini"), src("Config.ini"));
    assert!(!f.ov.exists("/x.ini"));
}

/// FIX: Go could not rename a directory that lived in squashfs (CopyTo on a dir).
#[test]
fn rename_lower_directory_moves_whole_tree() {
    let f = win("mv-dir");
    fs::create_dir_all(f.upper.join("SubDir")).unwrap();
    fs::write(f.upper.join("SubDir/upper_file"), b"u").unwrap();
    f.ov.remove_file("/SubDir/link_up").unwrap();
    f.ov.rename("/SubDir", "/Renamed", false).unwrap();
    assert!(!f.ov.exists("/SubDir"));
    assert_eq!(read_all(&f.ov, "/Renamed/Deeper/data.bin"), src("SubDir/Deeper/data.bin"));
    assert_eq!(read_all(&f.ov, "/Renamed/upper_file"), b"u");
    assert_eq!(names(&f.ov, "/Renamed"), vec!["Deeper", "File.TXT", "upper_file"]);
}

#[test]
fn rename_replace_semantics() {
    let f = win("mv-replace");
    assert_eq!(f.ov.rename("/one", "/Config.ini", false).unwrap_err().kind(), ErrorKind::AlreadyExists);
    f.ov.rename("/one", "/Config.ini", true).unwrap();
    assert_eq!(read_all(&f.ov, "/Config.ini"), b"x");
    assert!(!f.ov.exists("/one"));
}

/// patches/004-gofs-rename-over-empty-dir.patch: an empty target directory
/// never blocks a rename (RPCS3 savedata swap).
#[test]
fn rename_over_empty_directory() {
    let f = win("mv-emptydir");
    f.ov.mkdir("/save", 0o755).unwrap();
    fs::write(f.upper.join("save/data"), b"d").unwrap();
    f.ov.mkdir("/.backup_", 0o755).unwrap();
    f.ov.rename("/save", "/.backup_", false).unwrap();
    assert_eq!(read_all(&f.ov, "/.backup_/data"), b"d");
    // Non-empty target still collides.
    f.ov.mkdir("/a", 0o755).unwrap();
    fs::write(f.upper.join("a/x"), b"").unwrap();
    f.ov.mkdir("/b", 0o755).unwrap();
    fs::write(f.upper.join("b/y"), b"").unwrap();
    assert!(f.ov.rename("/a", "/b", false).is_err());
    // Lower empty dir as target.
    f.ov.rename("/a", "/emptydir", false).unwrap();
    assert_eq!(names(&f.ov, "/emptydir"), vec!["x"]);
}

#[test]
fn rename_case_only_on_windows() {
    let f = win("mv-case");
    f.ov.rename("/Config.ini", "/CONFIG.INI", false).unwrap();
    let n = names(&f.ov, "/");
    assert_eq!(n.iter().filter(|x| x.eq_ignore_ascii_case("config.ini")).count(), 1, "{n:?}");
    assert_eq!(read_all(&f.ov, "/CONFIG.INI"), src("Config.ini"));
}

// ── attributes ──────────────────────────────────────────────────────

#[test]
fn chmod_and_times_on_lower_are_accepted() {
    let f = lin("attrs");
    f.ov.chmod("/Config.ini", 0o600).unwrap();
    f.ov.set_times("/Config.ini", None, Some(std::time::SystemTime::now())).unwrap();
    assert!(fs::read_dir(&f.upper).unwrap().next().is_none(), "no copy-up for metadata changes");
}

#[test]
fn cow_preserves_mtime() {
    let f = lin("mtime");
    let before = f.ov.stat("/frag_small_1").unwrap().mtime;
    f.ov.copy_up("/frag_small_1").unwrap();
    assert_eq!(f.ov.stat("/frag_small_1").unwrap().mtime, before);
}

// ── read-only mode ──────────────────────────────────────────────────

#[test]
fn read_only_mount_rejects_writes() {
    let ov = Overlay::new(SquashLayer::open(default_image()).unwrap(), None, Options::windows());
    assert_eq!(read_all(&ov, "/Config.ini"), src("Config.ini"));
    let ro = ErrorKind::ReadOnlyFilesystem;
    assert_eq!(ov.open("/Config.ini", rw(), 0).err().unwrap().kind(), ro);
    assert_eq!(ov.open("/new", OpenMode { create: true, ..Default::default() }, 0).err().unwrap().kind(), ro);
    assert_eq!(ov.mkdir("/d", 0o755).unwrap_err().kind(), ro);
    assert_eq!(ov.remove_file("/one").unwrap_err().kind(), ro);
    assert_eq!(ov.rename("/one", "/two", true).unwrap_err().kind(), ro);
    assert_eq!(ov.truncate("/one", 0).unwrap_err().kind(), ro);
    assert!(names(&ov, "/").contains(&"Config.ini".into()));
}

// ── .deletions migration (migrate.go) ───────────────────────────────

#[test]
fn migrates_retrobat_deletions() {
    let f = win("migrate");
    fs::write(f.upper.join(".deletions"), "\\Config.ini\r\n\n  \\SubDir\\File.TXT  \n\\\\deep\\x\\y.bin\n\\\n").unwrap();
    migrate_deletions(&f.upper).unwrap();
    assert!(!f.upper.join(".deletions").exists());
    assert!(f.upper.join(".wh.Config.ini").exists());
    assert!(f.upper.join("SubDir/.wh.File.TXT").exists());
    assert!(f.upper.join("deep/x/.wh.y.bin").exists());
    assert!(!f.ov.exists("/Config.ini") && !f.ov.exists("/SubDir/File.TXT"));
    // No file: no-op.
    migrate_deletions(&f.upper).unwrap();
}

// ── concurrency ─────────────────────────────────────────────────────

#[test]
fn concurrent_cow_writers() {
    let f = win("conc-cow");
    let ov = &f.ov;
    std::thread::scope(|s| {
        for t in 0..8u8 {
            s.spawn(move || {
                let h = ov.open("/multi_noise", rw(), 0).unwrap();
                h.write_at(ov, &[t; 16], t as u64 * 16).unwrap();
            });
        }
    });
    let got = read_all(ov, "/multi_noise");
    let want = src("multi_noise");
    assert_eq!(got.len(), want.len());
    for t in 0..8u8 {
        assert_eq!(&got[t as usize * 16..t as usize * 16 + 16], &[t; 16], "writer {t} lost");
    }
    assert_eq!(&got[128..], &want[128..]);
}

// An open of the image's file, opened before another open copied the file up and
// rewrote it, reads the copy (WinFsp reads a file's pages through any of its opens).
#[test]
fn lower_open_reads_copy_made_by_another_open() {
    let f = win("follow-copy-up");
    let old = f.ov.open("/multi_text", OpenMode::default(), 0).unwrap();
    assert!(old.is_lower());
    let w = f.ov.open("/multi_text", rw(), 0).unwrap();
    w.set_len(&f.ov, 0).unwrap();
    w.write_at(&f.ov, b"NEW DATA", 0).unwrap();
    old.follow_copy_up(&f.ov);
    let mut buf = [0u8; 16];
    let n = old.read_at(&mut buf, 0).unwrap();
    assert_eq!(&buf[..n], b"NEW DATA");
}
