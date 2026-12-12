//! WinFsp frontend (Windows). Pure Rust: the WinFsp DLL is located through
//! the registry and loaded at runtime (no import library, no C toolchain),
//! like go-winfsp does. Port of `mount_windows.go` + the gofs adapter
//! semantics used by `overlay_windows.go`.

#![allow(non_snake_case, clippy::missing_safety_doc)]

use crate::dlog;
use crate::overlay::{Attr, FileType, OpenFile, OpenMode, Overlay};
use std::ffi::c_void;
use std::io;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{GetSecurityDescriptorLength, PSECURITY_DESCRIPTOR};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, REG_SZ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};

type NTSTATUS = i32;
type BOOLEAN = u8;
type PWSTR = *const u16;

// ── NTSTATUS values ─────────────────────────────────────────────────
const STATUS_SUCCESS: NTSTATUS = 0;
const STATUS_BUFFER_OVERFLOW: NTSTATUS = 0x8000_0005u32 as i32;
const STATUS_END_OF_FILE: NTSTATUS = 0xC000_0011u32 as i32;
const STATUS_INVALID_PARAMETER: NTSTATUS = 0xC000_000Du32 as i32;
const STATUS_ACCESS_DENIED: NTSTATUS = 0xC000_0022u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: NTSTATUS = 0xC000_0034u32 as i32;
const STATUS_OBJECT_NAME_COLLISION: NTSTATUS = 0xC000_0035u32 as i32;
const STATUS_OBJECT_PATH_NOT_FOUND: NTSTATUS = 0xC000_003Au32 as i32;
const STATUS_MEDIA_WRITE_PROTECTED: NTSTATUS = 0xC000_00A2u32 as i32;
const STATUS_FILE_IS_A_DIRECTORY: NTSTATUS = 0xC000_00BAu32 as i32;
const STATUS_DIRECTORY_NOT_EMPTY: NTSTATUS = 0xC000_0101u32 as i32;
const STATUS_NOT_A_DIRECTORY: NTSTATUS = 0xC000_0103u32 as i32;
const STATUS_UNEXPECTED_IO_ERROR: NTSTATUS = 0xC000_00E9u32 as i32;

// ── Win32 file constants ────────────────────────────────────────────
const FILE_ATTRIBUTE_READONLY: u32 = 0x01;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
const FILE_ATTRIBUTE_ARCHIVE: u32 = 0x20;
const FILE_DIRECTORY_FILE: u32 = 0x01;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_WRITE_DATA: u32 = 0x02;
const FILE_APPEND_DATA: u32 = 0x04;

// ── WinFsp constants ────────────────────────────────────────────────
const FSP_FSCTL_VOLUME_PREFIX_SIZE: usize = 192;
const FSP_FSCTL_VOLUME_FSNAME_SIZE: usize = 16;
const FSP_CLEANUP_DELETE: u32 = 0x01;
const ATTR_CASE_PRESERVED_NAMES: u32 = 1 << 1;
const ATTR_UNICODE_ON_DISK: u32 = 1 << 2;
const ATTR_PERSISTENT_ACLS: u32 = 1 << 3;
const ATTR_READ_ONLY_VOLUME: u32 = 1 << 9;
const ATTR_PASS_QUERY_DIRECTORY_PATTERN: u32 = 1 << 11;
const ATTR_FLUSH_AND_PURGE_ON_CLEANUP: u32 = 1 << 14;
const ATTR_UM_FILE_CONTEXT_IS_USER_CONTEXT2: u32 = 1 << 16;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FSP_FSCTL_FILE_INFO {
    FileAttributes: u32,
    ReparseTag: u32,
    AllocationSize: u64,
    FileSize: u64,
    CreationTime: u64,
    LastAccessTime: u64,
    LastWriteTime: u64,
    ChangeTime: u64,
    IndexNumber: u64,
    HardLinks: u32,
    EaSize: u32,
}

#[repr(C)]
pub struct FSP_FSCTL_VOLUME_INFO {
    TotalSize: u64,
    FreeSize: u64,
    VolumeLabelLength: u16,
    VolumeLabel: [u16; 32],
}

#[repr(C)]
struct FSP_FSCTL_VOLUME_PARAMS {
    SizeOfVolumeParamsV1: u16,
    SectorSize: u16,
    SectorsPerAllocationUnit: u16,
    MaxComponentLength: u16,
    VolumeCreationTime: u64,
    VolumeSerialNumber: u32,
    TransactTimeout: u32,
    IrpTimeout: u32,
    IrpCapacity: u32,
    FileInfoTimeout: u32,
    FileSystemAttribute: u32,
    Prefix: [u16; FSP_FSCTL_VOLUME_PREFIX_SIZE],
    FileSystemName: [u16; FSP_FSCTL_VOLUME_FSNAME_SIZE],
    FileSystemAttribute2: u32,
    VolumeInfoTimeout: u32,
    DirInfoTimeout: u32,
    SecurityTimeout: u32,
    StreamInfoTimeout: u32,
    EaTimeout: u32,
    FsextControlCode: u32,
    Reserved32: [u32; 1],
    Reserved64: [u64; 2],
}
const _: () = assert!(std::mem::size_of::<FSP_FSCTL_VOLUME_PARAMS>() == 504);
const _: () = assert!(std::mem::size_of::<FSP_FSCTL_FILE_INFO>() == 72);

#[repr(C)]
struct FSP_FSCTL_DIR_INFO {
    Size: u16,
    FileInfo: FSP_FSCTL_FILE_INFO,
    NextOffset: u64,
    Padding: [u64; 2],
    // followed by WCHAR FileNameBuf[]
}
const _: () = assert!(std::mem::size_of::<FSP_FSCTL_DIR_INFO>() == 104);

/// Leading fields of FSP_FILE_SYSTEM (we only need UserContext).
#[repr(C)]
pub struct FSP_FILE_SYSTEM {
    Version: u16,
    UserContext: *mut c_void,
}

type FS = *mut FSP_FILE_SYSTEM;
type Ctx = *mut c_void;
type FI = *mut FSP_FSCTL_FILE_INFO;

/// FSP_FILE_SYSTEM_INTERFACE: 33 named slots + 31 reserved.
#[repr(C)]
struct FSP_FILE_SYSTEM_INTERFACE {
    GetVolumeInfo: Option<unsafe extern "C" fn(FS, *mut FSP_FSCTL_VOLUME_INFO) -> NTSTATUS>,
    SetVolumeLabel: Option<unsafe extern "C" fn(FS, PWSTR, *mut FSP_FSCTL_VOLUME_INFO) -> NTSTATUS>,
    GetSecurityByName: Option<unsafe extern "C" fn(FS, PWSTR, *mut u32, PSECURITY_DESCRIPTOR, *mut usize) -> NTSTATUS>,
    Create: Option<unsafe extern "C" fn(FS, PWSTR, u32, u32, u32, PSECURITY_DESCRIPTOR, u64, *mut Ctx, FI) -> NTSTATUS>,
    Open: Option<unsafe extern "C" fn(FS, PWSTR, u32, u32, *mut Ctx, FI) -> NTSTATUS>,
    Overwrite: Option<unsafe extern "C" fn(FS, Ctx, u32, BOOLEAN, u64, FI) -> NTSTATUS>,
    Cleanup: Option<unsafe extern "C" fn(FS, Ctx, PWSTR, u32)>,
    Close: Option<unsafe extern "C" fn(FS, Ctx)>,
    Read: Option<unsafe extern "C" fn(FS, Ctx, *mut c_void, u64, u32, *mut u32) -> NTSTATUS>,
    Write: Option<unsafe extern "C" fn(FS, Ctx, *const c_void, u64, u32, BOOLEAN, BOOLEAN, *mut u32, FI) -> NTSTATUS>,
    Flush: Option<unsafe extern "C" fn(FS, Ctx, FI) -> NTSTATUS>,
    GetFileInfo: Option<unsafe extern "C" fn(FS, Ctx, FI) -> NTSTATUS>,
    SetBasicInfo: Option<unsafe extern "C" fn(FS, Ctx, u32, u64, u64, u64, u64, FI) -> NTSTATUS>,
    SetFileSize: Option<unsafe extern "C" fn(FS, Ctx, u64, BOOLEAN, FI) -> NTSTATUS>,
    CanDelete: Option<unsafe extern "C" fn(FS, Ctx, PWSTR) -> NTSTATUS>,
    Rename: Option<unsafe extern "C" fn(FS, Ctx, PWSTR, PWSTR, BOOLEAN) -> NTSTATUS>,
    GetSecurity: Option<unsafe extern "C" fn(FS, Ctx, PSECURITY_DESCRIPTOR, *mut usize) -> NTSTATUS>,
    SetSecurity: Option<unsafe extern "C" fn(FS, Ctx, u32, PSECURITY_DESCRIPTOR) -> NTSTATUS>,
    ReadDirectory: Option<unsafe extern "C" fn(FS, Ctx, PWSTR, PWSTR, *mut c_void, u32, *mut u32) -> NTSTATUS>,
    _rest: [usize; 64 - 19],
}
const _: () = assert!(std::mem::size_of::<FSP_FILE_SYSTEM_INTERFACE>() == 64 * std::mem::size_of::<usize>());

// ── DLL entry points ────────────────────────────────────────────────

struct Api {
    FspFileSystemCreate: unsafe extern "C" fn(PWSTR, *const FSP_FSCTL_VOLUME_PARAMS, *const FSP_FILE_SYSTEM_INTERFACE, *mut FS) -> NTSTATUS,
    FspFileSystemDelete: unsafe extern "C" fn(FS),
    FspFileSystemSetMountPoint: unsafe extern "C" fn(FS, PWSTR) -> NTSTATUS,
    FspFileSystemStartDispatcher: unsafe extern "C" fn(FS, u32) -> NTSTATUS,
    FspFileSystemStopDispatcher: unsafe extern "C" fn(FS),
    FspFileSystemAcquireDirectoryBuffer: unsafe extern "C" fn(*mut *mut c_void, BOOLEAN, *mut NTSTATUS) -> BOOLEAN,
    FspFileSystemFillDirectoryBuffer: unsafe extern "C" fn(*mut *mut c_void, *mut FSP_FSCTL_DIR_INFO, *mut NTSTATUS) -> BOOLEAN,
    FspFileSystemReleaseDirectoryBuffer: unsafe extern "C" fn(*mut *mut c_void),
    FspFileSystemReadDirectoryBuffer: unsafe extern "C" fn(*mut *mut c_void, PWSTR, *mut c_void, u32, *mut u32),
    FspFileSystemDeleteDirectoryBuffer: unsafe extern "C" fn(*mut *mut c_void),
    FspNtStatusFromWin32: unsafe extern "C" fn(u32) -> NTSTATUS,
}

static API: OnceLock<Api> = OnceLock::new();

fn api() -> &'static Api {
    API.get().expect("WinFsp not loaded")
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn from_wide(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    while unsafe { *p.add(n) } != 0 {
        n += 1;
    }
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, n) })
}

/// Reads HKLM\SOFTWARE\WinFsp\InstallDir (32-bit registry view).
fn install_dir() -> io::Result<String> {
    unsafe {
        let mut key: HKEY = null_mut();
        let name = wide("SOFTWARE\\WinFsp");
        let r = RegOpenKeyExW(HKEY_LOCAL_MACHINE, name.as_ptr(), 0, KEY_READ | KEY_WOW64_32KEY, &mut key);
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r as i32));
        }
        let mut buf = [0u16; 512];
        let mut size = (buf.len() * 2) as u32;
        let mut ty = 0u32;
        let value = wide("InstallDir");
        let r = RegQueryValueExW(key, value.as_ptr(), null(), &mut ty, buf.as_mut_ptr() as *mut u8, &mut size);
        RegCloseKey(key);
        if r != 0 {
            return Err(io::Error::from_raw_os_error(r as i32));
        }
        if ty != REG_SZ {
            return Err(io::Error::other("InstallDir is not a string"));
        }
        let mut n = size as usize / 2;
        while n > 0 && buf[n - 1] == 0 {
            n -= 1;
        }
        Ok(String::from_utf16_lossy(&buf[..n]))
    }
}

/// Locates and loads winfsp-<arch>.dll and resolves the entry points.
pub fn load() -> io::Result<()> {
    if API.get().is_some() {
        return Ok(());
    }
    let dll = if cfg!(target_arch = "x86_64") {
        "winfsp-x64.dll"
    } else if cfg!(target_arch = "aarch64") {
        "winfsp-a64.dll"
    } else {
        "winfsp-x86.dll"
    };
    let dir = install_dir().map_err(|e| io::Error::other(format!("WinFsp installation not found in registry: {e}")))?;
    let path = format!("{}\\bin\\{dll}", dir.trim_end_matches('\\'));
    let wpath = wide(&path);
    let h = unsafe { LoadLibraryExW(wpath.as_ptr(), null_mut(), LOAD_WITH_ALTERED_SEARCH_PATH) };
    if h.is_null() {
        return Err(io::Error::other(format!("cannot load {path}: {}", io::Error::last_os_error())));
    }
    macro_rules! sym {
        ($name:ident) => {{
            let p = unsafe { GetProcAddress(h, concat!(stringify!($name), "\0").as_ptr()) };
            match p {
                // SAFETY: the symbol has the signature declared in Api (winfsp.h).
                Some(f) => unsafe { std::mem::transmute::<unsafe extern "system" fn() -> isize, _>(f) },
                None => return Err(io::Error::other(concat!("WinFsp DLL lacks ", stringify!($name)))),
            }
        }};
    }
    let api = Api {
        FspFileSystemCreate: sym!(FspFileSystemCreate),
        FspFileSystemDelete: sym!(FspFileSystemDelete),
        FspFileSystemSetMountPoint: sym!(FspFileSystemSetMountPoint),
        FspFileSystemStartDispatcher: sym!(FspFileSystemStartDispatcher),
        FspFileSystemStopDispatcher: sym!(FspFileSystemStopDispatcher),
        FspFileSystemAcquireDirectoryBuffer: sym!(FspFileSystemAcquireDirectoryBuffer),
        FspFileSystemFillDirectoryBuffer: sym!(FspFileSystemFillDirectoryBuffer),
        FspFileSystemReleaseDirectoryBuffer: sym!(FspFileSystemReleaseDirectoryBuffer),
        FspFileSystemReadDirectoryBuffer: sym!(FspFileSystemReadDirectoryBuffer),
        FspFileSystemDeleteDirectoryBuffer: sym!(FspFileSystemDeleteDirectoryBuffer),
        FspNtStatusFromWin32: sym!(FspNtStatusFromWin32),
    };
    let _ = API.set(api);
    Ok(())
}

// ── helpers ─────────────────────────────────────────────────────────

fn status(e: &io::Error) -> NTSTATUS {
    if let Some(code) = e.raw_os_error() {
        return unsafe { (api().FspNtStatusFromWin32)(code as u32) };
    }
    use io::ErrorKind::*;
    match e.kind() {
        NotFound => STATUS_OBJECT_NAME_NOT_FOUND,
        AlreadyExists => STATUS_OBJECT_NAME_COLLISION,
        PermissionDenied => STATUS_ACCESS_DENIED,
        ReadOnlyFilesystem => STATUS_MEDIA_WRITE_PROTECTED,
        DirectoryNotEmpty => STATUS_DIRECTORY_NOT_EMPTY,
        IsADirectory => STATUS_FILE_IS_A_DIRECTORY,
        NotADirectory => STATUS_NOT_A_DIRECTORY,
        InvalidInput => STATUS_INVALID_PARAMETER,
        _ => STATUS_UNEXPECTED_IO_ERROR,
    }
}

/// Unix time → Windows FILETIME (100 ns ticks since 1601).
pub fn filetime(t: SystemTime) -> u64 {
    const EPOCH_DIFF: u64 = 11_644_473_600;
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() + EPOCH_DIFF) * 10_000_000 + d.subsec_nanos() as u64 / 100,
        Err(_) => 0,
    }
}

fn from_filetime(ft: u64) -> Option<SystemTime> {
    const EPOCH_DIFF: u64 = 11_644_473_600 * 10_000_000;
    if ft == 0 || ft == u64::MAX {
        return None;
    }
    Some(UNIX_EPOCH + std::time::Duration::from_nanos(ft.saturating_sub(EPOCH_DIFF) * 100))
}

/// Stable per-path index number (gofs hashes the path the same way).
fn index_number(path: &str) -> u64 {
    path.to_lowercase().bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

/// A file's attributes: its files archive ones, as NTFS and Wine report the files copied onto a
/// disk (Yatagarasu lists its `language\*.set` and keeps only the archive ones: none found, it
/// crashed in its select screen); read-only too on a read-only mount.
fn attributes(kind: FileType, read_only: bool) -> u32 {
    if kind == FileType::Dir {
        FILE_ATTRIBUTE_DIRECTORY
    } else if read_only {
        FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_READONLY
    } else {
        FILE_ATTRIBUTE_ARCHIVE
    }
}

fn file_info(a: &Attr, path: &str, read_only: bool) -> FSP_FSCTL_FILE_INFO {
    let attrs = attributes(a.kind, read_only);
    FSP_FSCTL_FILE_INFO {
        FileAttributes: attrs,
        ReparseTag: 0,
        AllocationSize: a.size.div_ceil(4096) * 4096,
        FileSize: a.size,
        CreationTime: filetime(a.btime),
        LastAccessTime: filetime(a.atime),
        LastWriteTime: filetime(a.mtime),
        ChangeTime: filetime(a.mtime),
        IndexNumber: index_number(path),
        HardLinks: 0,
        EaSize: 0,
    }
}

/// Per-open-file context handed to WinFsp (UserContext2).
struct FileCtx {
    file: OpenFile,
    dir_buffer: Mutex<*mut c_void>,
}

struct Host {
    ov: Arc<Overlay>,
    /// Self-relative security descriptor returned for every file.
    sd: Vec<u8>,
    label: Mutex<Vec<u16>>,
}

unsafe fn host<'a>(fs: FS) -> &'a Host {
    unsafe { &*((*fs).UserContext as *const Host) }
}

unsafe fn ctx<'a>(c: Ctx) -> &'a FileCtx {
    unsafe { &*(c as *const FileCtx) }
}

impl Host {
    fn info(&self, f: &OpenFile) -> io::Result<FSP_FSCTL_FILE_INFO> {
        let a = f.attr(&self.ov)?;
        Ok(file_info(&a, &f.path(), self.ov.read_only()))
    }

    fn fill(&self, f: &OpenFile, out: FI) -> NTSTATUS {
        match self.info(f) {
            Ok(i) => {
                unsafe { *out = i };
                STATUS_SUCCESS
            }
            Err(e) => status(&e),
        }
    }

    unsafe fn copy_sd(&self, sd: PSECURITY_DESCRIPTOR, size: *mut usize) -> NTSTATUS {
        if size.is_null() {
            return STATUS_SUCCESS;
        }
        let have = unsafe { *size };
        unsafe { *size = self.sd.len() };
        if have < self.sd.len() {
            return STATUS_BUFFER_OVERFLOW;
        }
        if !sd.is_null() {
            unsafe { std::ptr::copy_nonoverlapping(self.sd.as_ptr(), sd as *mut u8, self.sd.len()) };
        }
        STATUS_SUCCESS
    }
}

fn into_ctx(file: OpenFile, out: *mut Ctx) {
    let b = Box::new(FileCtx { file, dir_buffer: Mutex::new(null_mut()) });
    unsafe { *out = Box::into_raw(b) as Ctx };
}

// ── callbacks ───────────────────────────────────────────────────────

unsafe extern "C" fn get_volume_info(fs: FS, vi: *mut FSP_FSCTL_VOLUME_INFO) -> NTSTATUS {
    let h = unsafe { host(fs) };
    let label = h.label.lock().unwrap();
    let vi = unsafe { &mut *vi };
    // Same figures as gofs (8 TB total/free).
    vi.TotalSize = 8 << 40;
    vi.FreeSize = vi.TotalSize;
    let n = label.len().min(32);
    vi.VolumeLabel[..n].copy_from_slice(&label[..n]);
    vi.VolumeLabelLength = (n * 2) as u16;
    STATUS_SUCCESS
}

unsafe extern "C" fn set_volume_label(fs: FS, label: PWSTR, vi: *mut FSP_FSCTL_VOLUME_INFO) -> NTSTATUS {
    let h = unsafe { host(fs) };
    *h.label.lock().unwrap() = unsafe { from_wide(label) }.encode_utf16().take(32).collect();
    unsafe { get_volume_info(fs, vi) }
}

unsafe extern "C" fn get_security_by_name(
    fs: FS,
    name: PWSTR,
    attrs: *mut u32,
    sd: PSECURITY_DESCRIPTOR,
    size: *mut usize,
) -> NTSTATUS {
    let h = unsafe { host(fs) };
    let path = unsafe { from_wide(name) };
    match h.ov.stat(&path) {
        Ok(a) => {
            if !attrs.is_null() {
                unsafe { *attrs = file_info(&a, &path, h.ov.read_only()).FileAttributes };
            }
            unsafe { h.copy_sd(sd, size) }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            // Distinguish a missing parent (path) from a missing leaf (name).
            let parent = path.rsplit_once('\\').map(|(p, _)| p).unwrap_or("");
            if !parent.is_empty() && !h.ov.exists(parent) {
                STATUS_OBJECT_PATH_NOT_FOUND
            } else {
                STATUS_OBJECT_NAME_NOT_FOUND
            }
        }
        Err(e) => status(&e),
    }
}

unsafe extern "C" fn create(
    fs: FS,
    name: PWSTR,
    options: u32,
    access: u32,
    _attrs: u32,
    _sd: PSECURITY_DESCRIPTOR,
    _alloc: u64,
    out: *mut Ctx,
    fi: FI,
) -> NTSTATUS {
    let h = unsafe { host(fs) };
    let path = unsafe { from_wide(name) };
    dlog!("Create: {path:?} options={options:#x} access={access:#x}");
    if h.ov.read_only() {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    let file = if options & FILE_DIRECTORY_FILE != 0 {
        if let Err(e) = h.ov.mkdir(&path, 0o755) {
            return status(&e);
        }
        h.ov.open(&path, OpenMode::default(), 0)
    } else {
        let m = OpenMode { write: true, create: true, exclusive: true, ..Default::default() };
        h.ov.open(&path, m, 0o644)
    };
    match file {
        Ok(f) => {
            let st = h.fill(&f, fi);
            into_ctx(f, out);
            st
        }
        Err(e) => status(&e),
    }
}

unsafe extern "C" fn open(fs: FS, name: PWSTR, options: u32, access: u32, out: *mut Ctx, fi: FI) -> NTSTATUS {
    let h = unsafe { host(fs) };
    let path = unsafe { from_wide(name) };
    dlog!("Open: {path:?} options={options:#x} access={access:#x}");
    let write = access & (FILE_WRITE_DATA | FILE_APPEND_DATA) != 0;
    // Lower files are copied up lazily on first write, so a write-access
    // open of a read-only mount only fails when data is actually written.
    let mode = OpenMode { write: write && !h.ov.read_only(), ..Default::default() };
    match h.ov.open(&path, mode, 0) {
        Ok(f) => {
            if options & FILE_DIRECTORY_FILE != 0 && !f.is_dir() {
                return STATUS_NOT_A_DIRECTORY;
            }
            if options & FILE_NON_DIRECTORY_FILE != 0 && f.is_dir() {
                return STATUS_FILE_IS_A_DIRECTORY;
            }
            let st = h.fill(&f, fi);
            into_ctx(f, out);
            st
        }
        Err(e) => status(&e),
    }
}

unsafe extern "C" fn overwrite(fs: FS, c: Ctx, _attrs: u32, _replace: BOOLEAN, _alloc: u64, fi: FI) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    if let Err(e) = c.file.set_len(&h.ov, 0) {
        return status(&e);
    }
    h.fill(&c.file, fi)
}

unsafe extern "C" fn cleanup(fs: FS, c: Ctx, _name: PWSTR, flags: u32) {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    if flags & FSP_CLEANUP_DELETE != 0 {
        let path = c.file.path();
        let r = if c.file.is_dir() { h.ov.remove_dir(&path) } else { h.ov.remove_file(&path) };
        dlog!("Cleanup delete {path:?}: {r:?}");
    }
}

unsafe extern "C" fn close(_fs: FS, c: Ctx) {
    let b = unsafe { Box::from_raw(c as *mut FileCtx) };
    let mut db = b.dir_buffer.lock().unwrap();
    if !db.is_null() {
        unsafe { (api().FspFileSystemDeleteDirectoryBuffer)(&mut *db) };
    }
}

unsafe extern "C" fn read(fs: FS, c: Ctx, buf: *mut c_void, off: u64, len: u32, done: *mut u32) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    c.file.follow_copy_up(&h.ov);
    let out = unsafe { std::slice::from_raw_parts_mut(buf as *mut u8, len as usize) };
    match c.file.read_at(out, off) {
        Ok(0) if len > 0 => STATUS_END_OF_FILE,
        Ok(n) => {
            unsafe { *done = n as u32 };
            STATUS_SUCCESS
        }
        Err(e) => status(&e),
    }
}

unsafe extern "C" fn write(
    fs: FS,
    c: Ctx,
    buf: *const c_void,
    off: u64,
    len: u32,
    to_eof: BOOLEAN,
    constrained: BOOLEAN,
    done: *mut u32,
    fi: FI,
) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    if h.ov.read_only() {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    let size = match c.file.attr(&h.ov) {
        Ok(a) => a.size,
        Err(e) => return status(&e),
    };
    let mut off = off;
    let mut len = len as u64;
    if constrained != 0 {
        if off >= size {
            unsafe { *done = 0 };
            return h.fill(&c.file, fi);
        }
        len = len.min(size - off);
    } else if to_eof != 0 {
        off = size;
    }
    let data = unsafe { std::slice::from_raw_parts(buf as *const u8, len as usize) };
    match c.file.write_at(&h.ov, data, off) {
        Ok(n) => {
            unsafe { *done = n as u32 };
            h.fill(&c.file, fi)
        }
        Err(e) => status(&e),
    }
}

unsafe extern "C" fn flush(fs: FS, c: Ctx, fi: FI) -> NTSTATUS {
    if c.is_null() {
        return STATUS_SUCCESS; // volume flush
    }
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    if let Err(e) = c.file.sync() {
        return status(&e);
    }
    h.fill(&c.file, fi)
}

unsafe extern "C" fn get_file_info(fs: FS, c: Ctx, fi: FI) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    h.fill(&c.file, fi)
}

unsafe extern "C" fn set_basic_info(
    fs: FS,
    c: Ctx,
    _attrs: u32,
    _creation: u64,
    access: u64,
    write: u64,
    _change: u64,
    fi: FI,
) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    let (a, m) = (from_filetime(access), from_filetime(write));
    if a.is_some() || m.is_some() {
        let done = c.file.set_times(a, m).unwrap_or(false);
        if !done {
            let _ = h.ov.set_times(&c.file.path(), a, m);
        }
    }
    h.fill(&c.file, fi)
}

unsafe extern "C" fn set_file_size(fs: FS, c: Ctx, size: u64, alloc: BOOLEAN, fi: FI) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    if h.ov.read_only() {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    let cur = match c.file.attr(&h.ov) {
        Ok(a) => a.size,
        Err(e) => return status(&e),
    };
    // Allocation size changes only matter when they shrink the file.
    if alloc == 0 || size < cur {
        if let Err(e) = c.file.set_len(&h.ov, size) {
            return status(&e);
        }
    }
    h.fill(&c.file, fi)
}

unsafe extern "C" fn can_delete(fs: FS, c: Ctx, _name: PWSTR) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    if h.ov.read_only() {
        return STATUS_MEDIA_WRITE_PROTECTED;
    }
    if c.file.is_dir() {
        match h.ov.read_dir(&c.file.path()) {
            Ok(v) if !v.is_empty() => return STATUS_DIRECTORY_NOT_EMPTY,
            Err(e) => return status(&e),
            _ => {}
        }
    }
    STATUS_SUCCESS
}

unsafe extern "C" fn rename(fs: FS, c: Ctx, name: PWSTR, new_name: PWSTR, replace: BOOLEAN) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    let (src, dst) = unsafe { (from_wide(name), from_wide(new_name)) };
    dlog!("Rename: {src:?} -> {dst:?} replace={replace}");
    match h.ov.rename(&src, &dst, replace != 0) {
        Ok(()) => {
            *c.file.path.lock().unwrap() = crate::overlay::normalize(&dst);
            STATUS_SUCCESS
        }
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => STATUS_OBJECT_NAME_COLLISION,
        Err(e) => status(&e),
    }
}

unsafe extern "C" fn get_security(fs: FS, _c: Ctx, sd: PSECURITY_DESCRIPTOR, size: *mut usize) -> NTSTATUS {
    unsafe { host(fs).copy_sd(sd, size) }
}

unsafe extern "C" fn set_security(_fs: FS, _c: Ctx, _info: u32, _sd: PSECURITY_DESCRIPTOR) -> NTSTATUS {
    STATUS_SUCCESS // ACLs are not persisted; accept silently
}

/// A directory query's pattern naming one entry: no wildcard (`* ?` and the DOS `< > "`),
/// not a dot entry.
fn exact_name(pattern: &str) -> bool {
    !pattern.is_empty() && !pattern.contains(['*', '?', '<', '>', '"']) && pattern != "." && pattern != ".."
}

unsafe extern "C" fn read_directory(
    fs: FS,
    c: Ctx,
    pattern: PWSTR,
    marker: PWSTR,
    buf: *mut c_void,
    len: u32,
    done: *mut u32,
) -> NTSTATUS {
    let (h, c) = unsafe { (host(fs), ctx(c)) };
    let api = api();
    let mut db = c.dir_buffer.lock().unwrap();
    let mut result = STATUS_SUCCESS;
    // A null marker starts a new enumeration: rebuild the buffer.
    if unsafe { (api.FspFileSystemAcquireDirectoryBuffer)(&mut *db, marker.is_null() as u8, &mut result) } != 0 {
        let path = c.file.path();
        let fill = |name: &str, info: FSP_FSCTL_FILE_INFO, db: &mut *mut c_void, result: &mut NTSTATUS| -> bool {
            let name16: Vec<u16> = name.encode_utf16().collect();
            let size = std::mem::size_of::<FSP_FSCTL_DIR_INFO>() + name16.len() * 2;
            let mut raw = vec![0u64; size.div_ceil(8)];
            let di = raw.as_mut_ptr() as *mut FSP_FSCTL_DIR_INFO;
            unsafe {
                (*di).Size = size as u16;
                (*di).FileInfo = info;
                let names = (di as *mut u8).add(std::mem::size_of::<FSP_FSCTL_DIR_INFO>()) as *mut u16;
                std::ptr::copy_nonoverlapping(name16.as_ptr(), names, name16.len());
                (api.FspFileSystemFillDirectoryBuffer)(db, di, result) != 0
            }
        };
        let ro = h.ov.read_only();
        // a pattern without wildcards (FindFirstFile of one name): that entry only, WinFsp
        // filters what is filled with the pattern anyway (a whole listing of thousands of
        // names for each lookup: 23 ms each, KanColle Arcade's 14000 sprites)
        let exact = (!pattern.is_null()).then(|| unsafe { from_wide(pattern) }).filter(|p| exact_name(p));
        if let Some(name) = exact {
            if let Some((name, a)) = h.ov.dir_entry(&path, &name) {
                let child = format!("{}/{name}", path.trim_end_matches('/'));
                fill(&name, file_info(&a, &child, ro), &mut db, &mut result);
            }
        } else { match h.ov.read_dir(&path) {
            Ok(entries) => {
                let is_root = crate::overlay::components(&path).is_empty();
                let mut ok = true;
                if !is_root {
                    let self_info = h.info(&c.file).unwrap_or_default();
                    ok = fill(".", self_info, &mut db, &mut result) && fill("..", self_info, &mut db, &mut result);
                }
                for (name, a) in &entries {
                    if !ok {
                        break;
                    }
                    let child = format!("{}/{name}", path.trim_end_matches('/'));
                    ok = fill(name, file_info(a, &child, ro), &mut db, &mut result);
                }
            }
            Err(e) => result = status(&e),
        } }
        unsafe { (api.FspFileSystemReleaseDirectoryBuffer)(&mut *db) };
    }
    if result != STATUS_SUCCESS {
        return result;
    }
    unsafe { (api.FspFileSystemReadDirectoryBuffer)(&mut *db, marker, buf, len, done) };
    STATUS_SUCCESS
}

// ── mount ───────────────────────────────────────────────────────────

fn security_descriptor() -> io::Result<Vec<u8>> {
    // Full access for SYSTEM, Administrators and Everyone (as WinFsp's memfs).
    let sddl = wide("O:BAG:BAD:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FA;;;WD)");
    let mut psd: PSECURITY_DESCRIPTOR = null_mut();
    let mut len = 0u32;
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut psd, &mut len)
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let n = unsafe { GetSecurityDescriptorLength(psd) } as usize;
    let v = unsafe { std::slice::from_raw_parts(psd as *const u8, n) }.to_vec();
    unsafe { LocalFree(psd as _) };
    Ok(v)
}

static STOP_EVENT: OnceLock<usize> = OnceLock::new();

unsafe extern "system" fn ctrl_handler(_ty: u32) -> i32 {
    if let Some(&ev) = STOP_EVENT.get() {
        unsafe { SetEvent(ev as HANDLE) };
    }
    1
}

/// How the volume is presented to Windows.
pub struct MountOptions {
    /// `\\server\share` prefix (e.g. `\\mount\z`): a network drive, its files
    /// `\\mount\z\...` whatever the letter (one Windows Defender exclusion
    /// `\\mount\` covers every image: a local disk's letter exists only in the
    /// user's session, Defender's service never matches it). `None`: a local disk.
    pub volume_prefix: Option<String>,
    /// How long Windows caches file information, in ms (`u32::MAX`: forever).
    /// With 0 or a finite time the cache manager sent every read to the file
    /// system: about 50 us per read instead of a few, and a game reading its
    /// archives in 3000-byte pieces (Gouketsuji Ichizoku, Type X2) loaded for
    /// minutes. Forever is right here: the image never changes and every write of
    /// the overlay goes through the mount.
    pub file_info_timeout: u32,
}

impl Default for MountOptions {
    fn default() -> Self {
        MountOptions { volume_prefix: None, file_info_timeout: u32::MAX }
    }
}

/// Mounts `ov` at drive letter `drive` (e.g. "Z:") and blocks until the
/// process is interrupted (Ctrl+C / Ctrl+Break / console close). Killing
/// the process also unmounts: WinFsp tears the volume down.
pub fn mount(ov: Arc<Overlay>, drive: &str, options: &MountOptions) -> io::Result<()> {
    load()?;
    let api = api();
    let read_only = ov.read_only();
    let host = Box::new(Host { ov, sd: security_descriptor()?, label: Mutex::new("squashfs".encode_utf16().collect()) });

    let mut params: FSP_FSCTL_VOLUME_PARAMS = unsafe { std::mem::zeroed() };
    params.SizeOfVolumeParamsV1 = std::mem::size_of::<FSP_FSCTL_VOLUME_PARAMS>() as u16;
    params.SectorSize = 512;
    params.SectorsPerAllocationUnit = 1;
    params.MaxComponentLength = 255;
    params.VolumeCreationTime = filetime(SystemTime::now());
    params.VolumeSerialNumber = (params.VolumeCreationTime / 10_000_000) as u32;
    params.FileSystemAttribute = ATTR_CASE_PRESERVED_NAMES
        | ATTR_UNICODE_ON_DISK
        | ATTR_PERSISTENT_ACLS
        | ATTR_FLUSH_AND_PURGE_ON_CLEANUP
        | ATTR_UM_FILE_CONTEXT_IS_USER_CONTEXT2
        | ATTR_PASS_QUERY_DIRECTORY_PATTERN
        | if read_only { ATTR_READ_ONLY_VOLUME } else { 0 };
    for (d, s) in params.FileSystemName.iter_mut().zip("WinFSP".encode_utf16()) {
        *d = s;
    }
    params.FileInfoTimeout = options.file_info_timeout;
    if let Some(prefix) = &options.volume_prefix {
        // WinFsp wants it with a single leading backslash: \server\share
        let prefix = format!("\\{}", prefix.trim_start_matches('\\'));
        let units: Vec<u16> = prefix.encode_utf16().collect();
        if units.len() >= FSP_FSCTL_VOLUME_PREFIX_SIZE {
            return Err(io::Error::other(format!("volume prefix too long: {prefix}")));
        }
        params.Prefix[..units.len()].copy_from_slice(&units);
    }

    let iface = Box::new(FSP_FILE_SYSTEM_INTERFACE {
        GetVolumeInfo: Some(get_volume_info),
        SetVolumeLabel: Some(set_volume_label),
        GetSecurityByName: Some(get_security_by_name),
        Create: Some(create),
        Open: Some(open),
        Overwrite: Some(overwrite),
        Cleanup: Some(cleanup),
        Close: Some(close),
        Read: Some(read),
        Write: Some(write),
        Flush: Some(flush),
        GetFileInfo: Some(get_file_info),
        SetBasicInfo: Some(set_basic_info),
        SetFileSize: Some(set_file_size),
        CanDelete: Some(can_delete),
        Rename: Some(rename),
        GetSecurity: Some(get_security),
        SetSecurity: Some(set_security),
        ReadDirectory: Some(read_directory),
        _rest: [0; 64 - 19],
    });

    // a network volume (with a prefix) is made on WinFsp's network device
    let device = wide(if options.volume_prefix.is_some() { "WinFsp.Net" } else { "WinFsp.Disk" });
    let mut fs: FS = null_mut();
    let st = unsafe { (api.FspFileSystemCreate)(device.as_ptr(), &params, &*iface, &mut fs) };
    if st != STATUS_SUCCESS {
        return Err(io::Error::other(format!("FspFileSystemCreate failed: NTSTATUS {st:#010x}")));
    }
    unsafe { (*fs).UserContext = &*host as *const Host as *mut c_void };
    let mp = wide(drive);
    let st = unsafe { (api.FspFileSystemSetMountPoint)(fs, mp.as_ptr()) };
    if st != STATUS_SUCCESS {
        unsafe { (api.FspFileSystemDelete)(fs) };
        return Err(io::Error::other(format!("cannot mount at {drive}: NTSTATUS {st:#010x}")));
    }
    let st = unsafe { (api.FspFileSystemStartDispatcher)(fs, 0) };
    if st != STATUS_SUCCESS {
        unsafe { (api.FspFileSystemDelete)(fs) };
        return Err(io::Error::other(format!("cannot start dispatcher: NTSTATUS {st:#010x}")));
    }
    match &options.volume_prefix {
        Some(p) => dlog!("Mounted successfully at {drive} (network drive \\{}). Waiting for interrupt...", p.trim_start_matches('\\')),
        None => dlog!("Mounted successfully at {drive}. Waiting for interrupt..."),
    }

    let ev = unsafe { CreateEventW(null(), 1, 0, null()) };
    let _ = STOP_EVENT.set(ev as usize);
    unsafe {
        SetConsoleCtrlHandler(Some(ctrl_handler), 1);
        WaitForSingleObject(ev, INFINITE);
    }
    dlog!("Unmounting...");
    unsafe {
        (api.FspFileSystemStopDispatcher)(fs);
        (api.FspFileSystemDelete)(fs);
        CloseHandle(ev);
    }
    drop(iface);
    drop(host);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_roundtrip() {
        let t = UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        assert_eq!(filetime(t), 132_444_736_000_000_000); // (1.6e9 + 11644473600) * 1e7
        assert_eq!(from_filetime(filetime(t)), Some(t));
        assert_eq!(from_filetime(0), None);
    }

    #[test]
    fn files_are_archive() {
        assert_eq!(attributes(FileType::File, false), FILE_ATTRIBUTE_ARCHIVE);
        assert_eq!(attributes(FileType::File, true), FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_READONLY);
        assert_eq!(attributes(FileType::Dir, false), FILE_ATTRIBUTE_DIRECTORY);
    }
}

#[cfg(test)]
mod pattern_tests {
    use super::exact_name;

    #[test]
    fn exact_names_only() {
        assert!(exact_name("spr_gam_eq0117_table.bin"));
        assert!(exact_name("README.MD"));
        assert!(exact_name("a b.txt"));
        for p in ["", "*", "*.bin", "spr_?.bin", "<.bin", "a>b", "\"x", ".", ".."] {
            assert!(!exact_name(p), "{p}");
        }
    }
}
