//! CLI entry point — drop-in replacement for EmulatorLauncher's mount.exe.
//!
//! mount [-debug] [-log <file>] -drive <X:> [-extractionpath <dir>] [-overlay <dir>] <squashfs-file>

use squashoverlay::dlog;
use squashoverlay::layer::SquashLayer;
use squashoverlay::migrate::migrate_deletions;
use squashoverlay::overlay::{Options, Overlay};
use std::path::PathBuf;
use std::process::exit;
use std::sync::Arc;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn usage() {
    eprint!(
        "squashoverlay v{VERSION} - mount a squashfs file as a Windows drive with persistent writable overlay

Usage:
  mount.exe [-debug] [-log <file>] -drive <X:> [-extractionpath <dir>] [-overlay <dir>]
            [-volprefix <prefix>] [-local] [-fileinfotimeout <ms>] <squashfs-file>

Flags:
  -drive <X:>            Drive letter to mount at (required; a directory on Linux)
  -extractionpath <dir>  Accepted for compatibility with EmulatorLauncher; ignored
  -overlay <dir>         Persistent writable overlay directory (omit for read-only)
  -volprefix <prefix>    Windows: network volume prefix (default \\mount\\<drive letter>: the drive
                         is \\\\mount\\<letter>, one Defender exclusion \\\\mount\\ for every image)
  -local                 Windows: a local disk instead of a network drive
  -fileinfotimeout <ms>  Windows: file information cache time (default 4294967295: forever;
                         0: no cache)
  -debug                 Verbose output to stderr
  -log <file>            Write verbose output to <file> (implies -debug)

The process runs until killed; killing it unmounts the drive.
Requires WinFsp >= 1.10 on Windows: https://github.com/winfsp/winfsp/releases
"
    );
}

fn fatal(msg: String) -> ! {
    eprintln!("error: {msg}");
    exit(1);
}

#[derive(Default)]
struct Args {
    debug: bool,
    log: Option<String>,
    drive: Option<String>,
    overlay: Option<String>,
    volprefix: Option<String>,
    local: bool,
    file_info_timeout: Option<u32>,
    positional: Vec<String>,
}

/// Parses Go `flag`-style arguments: `-name value`, `--name value`,
/// `-name=value`; boolean `-debug` / `-debug=true`.
fn parse_args(argv: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args::default();
    let mut it = argv.peekable();
    while let Some(arg) = it.next() {
        if !arg.starts_with('-') || arg == "-" || !a.positional.is_empty() {
            a.positional.push(arg);
            continue;
        }
        if arg == "--" {
            a.positional.extend(it.by_ref());
            break;
        }
        let body = arg.trim_start_matches('-');
        let (name, inline) = match body.split_once('=') {
            Some((n, v)) => (n, Some(v.to_string())),
            None => (body, None),
        };
        let mut value = |n: &str| inline.clone().or_else(|| it.next()).ok_or(format!("flag needs an argument: -{n}"));
        match name {
            "debug" => a.debug = inline.as_deref().map(|v| v == "true" || v == "1").unwrap_or(true),
            "log" => a.log = Some(value(name)?),
            "drive" => a.drive = Some(value(name)?),
            "overlay" => a.overlay = Some(value(name)?),
            "volprefix" => a.volprefix = Some(value(name)?),
            "local" => a.local = inline.as_deref().map(|v| v == "true" || v == "1").unwrap_or(true),
            "fileinfotimeout" => {
                let v = value(name)?;
                a.file_info_timeout = Some(v.parse().map_err(|_| format!("invalid value {v:?} for -fileinfotimeout"))?);
            }
            "extractionpath" => {
                value(name)?;
            }
            "h" | "help" => {
                usage();
                exit(0);
            }
            _ => return Err(format!("flag provided but not defined: -{name}")),
        }
    }
    Ok(a)
}

/// "z" / "z:" / "Z:\" → "Z:" (port of Go's normalizeDrive).
fn normalize_drive(s: &str) -> String {
    let s = s.strip_suffix('\\').unwrap_or(s);
    let s = s.strip_suffix('/').unwrap_or(s);
    let mut s = s.to_uppercase();
    if !s.ends_with(':') {
        s.push(':');
    }
    s
}

/// Windows: the network volume prefix (`\mount\<letter>` by default: the drive is
/// `\\mount\<letter>`; `-volprefix`), or `None` for a local disk (`-local`).
#[cfg_attr(not(windows), allow(dead_code))]
fn volume_prefix(args: &Args, drive: &str) -> Option<String> {
    match &args.volprefix {
        Some(p) if !p.is_empty() => Some(p.clone()),
        _ if args.local => None,
        _ => Some(format!("\\mount\\{}", drive.trim_end_matches(':').to_lowercase())),
    }
}

fn main() {
    let args = parse_args(std::env::args().skip(1)).unwrap_or_else(|e| {
        eprintln!("{e}");
        usage();
        exit(2);
    });
    if let Some(log) = &args.log {
        match std::fs::OpenOptions::new().create(true).append(true).open(log) {
            Ok(f) => squashoverlay::log::set_file(f),
            Err(e) => fatal(format!("cannot open log file {log:?}: {e}")),
        }
    }
    if args.debug {
        squashoverlay::log::set_debug(true);
    }
    let Some(sq_arg) = args.positional.first() else {
        eprintln!("error: squashfs file argument is required\n");
        usage();
        exit(1);
    };
    let Some(drive) = &args.drive else {
        eprintln!("error: -drive is required\n");
        usage();
        exit(1);
    };
    let squash_file = std::path::absolute(sq_arg).unwrap_or_else(|e| fatal(format!("invalid squashfs path: {e}")));
    if let Err(e) = std::fs::metadata(&squash_file) {
        fatal(format!("cannot open squashfs file {squash_file:?}: {e}"));
    }
    // On Windows the target is a drive letter; on Linux it is a directory.
    let target = if cfg!(windows) { normalize_drive(drive) } else { drive.clone() };

    let upper = args.overlay.as_ref().map(|o| {
        let p = PathBuf::from(o);
        if let Err(e) = std::fs::create_dir_all(&p) {
            fatal(format!("cannot create overlay dir {o:?}: {e}"));
        }
        if let Err(e) = migrate_deletions(&p) {
            fatal(format!("failed to migrate .deletions: {e}"));
        }
        std::path::absolute(&p).unwrap_or(p)
    });

    dlog!("squashoverlay v{VERSION}");
    dlog!("  squashfs    : {}", squash_file.display());
    dlog!("  drive       : {target}");
    match &upper {
        Some(u) => dlog!("  upper dir   : {}", u.display()),
        None => dlog!("  upper dir   : (none — read-only)"),
    }

    let squash = SquashLayer::open(&squash_file)
        .unwrap_or_else(|e| fatal(format!("failed to open squashfs {squash_file:?}: {e}")));
    let opts = if cfg!(windows) { Options::windows() } else { Options::linux() };
    let ov = Arc::new(Overlay::new(squash, upper, opts));
    dlog!("Mounting {} at {target} ...", squash_file.display());

    #[cfg(windows)]
    let res = {
        let mut options = squashoverlay::winfsp::MountOptions::default();
        if let Some(t) = args.file_info_timeout {
            options.file_info_timeout = t;
        }
        options.volume_prefix = volume_prefix(&args, &target);
        squashoverlay::winfsp::mount(ov, &target, &options)
    };
    #[cfg(unix)]
    let res = squashoverlay::fuse::mount(ov, std::path::Path::new(&target));
    if let Err(e) = res {
        fatal(format!("mount failed: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(v: &[&str]) -> Args {
        parse_args(v.iter().map(|s| s.to_string())).unwrap()
    }

    #[test]
    fn normalize_drive_matches_go() {
        for (i, o) in [("z", "Z:"), ("z:", "Z:"), ("Z:\\", "Z:"), ("Z:/", "Z:"), ("q:", "Q:")] {
            assert_eq!(normalize_drive(i), o, "{i}");
        }
    }

    #[test]
    fn parses_emulatorlauncher_invocation() {
        let a = parse(&["-drive", "Z:", "-extractionpath", "C:\\Temp\\work", "-overlay", "C:\\saves\\g", "C:\\roms\\g.squashfs"]);
        assert_eq!(a.drive.as_deref(), Some("Z:"));
        assert_eq!(a.overlay.as_deref(), Some("C:\\saves\\g"));
        assert_eq!(a.positional, vec!["C:\\roms\\g.squashfs"]);
        assert!(!a.debug);
    }

    #[test]
    fn parses_go_flag_variants() {
        let a = parse(&["--debug", "-drive=Y:", "--overlay=o", "f.sq"]);
        assert!(a.debug);
        assert_eq!(a.drive.as_deref(), Some("Y:"));
        assert_eq!(a.overlay.as_deref(), Some("o"));
        let a = parse(&["-debug=false", "-drive", "x", "f"]);
        assert!(!a.debug);
        assert!(parse_args(["-bogus".to_string()].into_iter()).is_err());
        assert!(parse_args(["-drive".to_string()].into_iter()).is_err());
    }

    #[test]
    fn network_drive_by_default() {
        let a = parse(&["-drive", "Z:", "f.sq"]);
        assert_eq!(volume_prefix(&a, "Z:").as_deref(), Some("\\mount\\z"));
        assert_eq!(a.file_info_timeout, None);
        let a = parse(&["-drive", "Z:", "-local", "f.sq"]);
        assert_eq!(volume_prefix(&a, "Z:"), None);
        let a = parse(&["-drive", "Z:", "-volprefix", "\\games\\z", "f.sq"]);
        assert_eq!(volume_prefix(&a, "Z:").as_deref(), Some("\\games\\z"));
    }

    #[test]
    fn file_info_timeout_flag() {
        assert_eq!(parse(&["-fileinfotimeout", "0", "f.sq"]).file_info_timeout, Some(0));
        assert_eq!(parse(&["-fileinfotimeout=4294967295", "f.sq"]).file_info_timeout, Some(u32::MAX));
        assert!(parse_args(["-fileinfotimeout", "x", "f"].iter().map(|s| s.to_string())).is_err());
    }
}
