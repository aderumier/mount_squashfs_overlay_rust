//! squashoverlay: mount a squashfs archive with a persistent writable
//! overlay directory (Docker/OCI whiteouts), in pure Rust.
//!
//! * [`squashfs`] — lazy, random-access squashfs reader
//! * [`layer`]    — case-insensitive lower layer
//! * [`overlay`]  — platform-independent union logic
//! * `fuse` (Linux) / `winfsp` (Windows) — filesystem frontends

pub mod layer;
pub mod log;
pub mod migrate;
pub mod overlay;
pub mod squashfs;

#[cfg(unix)]
pub mod fuse;
#[cfg(windows)]
pub mod winfsp;
