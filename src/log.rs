//! Debug logging to stderr or to a `-log` file.

use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

static DEBUG: AtomicBool = AtomicBool::new(false);
static SINK: Mutex<Option<std::fs::File>> = Mutex::new(None);

pub fn set_debug(on: bool) {
    DEBUG.store(on, Ordering::Relaxed);
}

pub fn debug() -> bool {
    DEBUG.load(Ordering::Relaxed)
}

/// Redirects log output (and enables debug) to `f`.
pub fn set_file(f: std::fs::File) {
    *SINK.lock().unwrap() = Some(f);
    set_debug(true);
}

pub fn write(args: std::fmt::Arguments) {
    let mut g = SINK.lock().unwrap();
    match g.as_mut() {
        Some(f) => {
            let _ = writeln!(f, "{args}");
        }
        None => eprintln!("{args}"),
    }
}

/// Logs when debug output is enabled.
#[macro_export]
macro_rules! dlog {
    ($($t:tt)*) => {
        if $crate::log::debug() { $crate::log::write(format_args!($($t)*)) }
    };
}
