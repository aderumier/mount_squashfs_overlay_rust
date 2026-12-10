# squashoverlay (Rust)

Pure-Rust rewrite of [mount_squashfs_overlay](https://github.com/aderumier/mount_squashfs_overlay):
a drop-in replacement for the `mount.exe` used by
[EmulatorLauncher](https://github.com/RetroBat-Official/emulatorlauncher).
It mounts a read-only squashfs archive as a Windows drive letter, with a
persistent writable overlay directory on top using Docker/OCI whiteouts
(`.wh.<name>` / `.wh..wh..opq`).

```
mount.exe [-debug] [-log <file>] -drive <X:> [-local] [-volprefix <prefix>] [-fileinfotimeout <ms>] [-extractionpath <dir>] [-overlay <dir>] <squashfs-file>
```

Same flags and behaviour as the Go version. A RetroBat `.deletions` file is
still migrated to whiteouts on first mount. Overlay directories are
interchangeable with the Go version in both directions; the differential
tests check this.

## Windows Defender

Defender's real-time protection scans the files programs open on the mounted
image: a cost on every first read (a game loading thousands of files from the
image). To stop it, add an exclusion once, in a PowerShell run as administrator:

- **Local disk** (`-local`): Defender names the files of a WinFsp local disk
  `\Device\Volume{<GUID>}\<path>`, never by the drive letter or a folder the
  volume is mounted on, and WinFsp makes a new GUID at every mount: an exclusion
  of `Z:\` or of a folder does not match. Exclude every volume Defender knows by
  no drive letter:

  ```
  Add-MpPreference -ExclusionPath '\Device\Volume{*}\*'
  ```

  Files of the disks that have a drive letter (`C:`...) are still scanned with it.
  Other volumes mounted with no letter (other WinFsp file systems, a disk
  mounted on a folder) are excluded too.
- **Network drive** (the default, `\\mount\<letter>`): exclude the prefix:

  ```
  Add-MpPreference -ExclusionPath '\\mount\'
  ```

Checked with the EICAR test file inside an image: read through a local disk
it is blocked, and with the volume exclusion it is not. Through a network drive
it was not blocked even without an exclusion. `Get-MpPreference` (as
administrator) lists the exclusions (`ExclusionPath`), and
`Remove-MpPreference -ExclusionPath '<path>'` removes one. `MpCmdRun
-CheckExclusion` cannot check the volume exclusion (it fails with exit code 2).

On a network drive, the first read of a file through an overlapped handle
completes after `ReadFile` returns (`ERROR_IO_PENDING`), where a local disk has
completed it already. A program that checks the result at once without waiting
(`GetOverlappedResult` with no wait) takes it as an error or an empty file:
Unreal Engine 4.12 games failed with "Invalid Json Token". Use `-local` for
those.

## Architecture

| module | role |
|---|---|
| `src/squashfs/` | Lazy, random-access squashfs 4.0 reader. Only the superblock, id and fragment tables are read at open. Pure-Rust decompressors for **gzip, xz, zstd, lz4, lzo, lzma**. `cache.rs` holds the image page cache and the block LRUs. |
| `src/layer.rs` | Lower layer: case-insensitive path resolution with per-directory cached indexes (port of `squash.go`). |
| `src/overlay.rs` | Platform-independent union logic: whiteouts, opaque dirs, atomic copy-on-write, rename, merge. Shared by both frontends. |
| `src/winfsp.rs` | Windows frontend. Native WinFsp callbacks; the WinFsp DLL is found through the registry and loaded at runtime (no import library or C toolchain, like go-winfsp). |
| `src/fuse.rs` | Linux frontend via `fuser` (pure Rust, no libfuse), for development and tests. |

Performance design:
- **Image page cache** (64 KiB pages, 256 MiB LRU, each page read once even under concurrent misses). It carries the metadata tables, fragment blocks and the data of files up to 2 MiB. On a network share this turns a round trip per inode or directory lookup into one per page. Large files and copy-on-write bypass it, so streaming a big file doesn't evict the metadata pages.
- **Metadata block cache**: 16384 decompressed 8 KiB blocks, plus a per-directory index kept for the life of the mount.
- Large reads decompress whole blocks straight into the caller's buffer, in parallel.
- Small or partial reads go through a shared LRU block cache.
- Copy-up uses parallel decompression plus positioned writes into a temporary file, renamed into place.

## Build

```
make            # mount.exe for Windows (cross-compiled from Linux, ~720 KB)
make linux      # Linux binary (mount point is a directory: -drive /mnt/x)
```

Requires WinFsp >= 1.10 on Windows. Cross-compiling needs
`rustup target add x86_64-pc-windows-gnu` and mingw-w64.

## Tests

`make test` (needs `squashfs-tools`; mount tests also need `/dev/fuse` and are skipped without it):

- **`tests/squashfs_reference.rs`** (also guards the network-share case: a cold stat+open+read of every small file must read each image page at most once, and a second pass must not touch the image file at all): 15 archive layouts built by the reference `mksquashfs` (every compressor, xz+BCJ, uncompressed, no/always fragments, 4K and 1M blocks, sparse, 600-entry dirs, 255-char and Unicode names, deep nesting, symlinks). Each one must read back byte-identical to the source tree: whole-file reads, random windows straddling block boundaries, both copy paths. Also cross-checked against `unsquashfs` listing and extraction, plus a concurrency test.
- **`tests/overlay_semantics.rs`**: 45 tests pinning the Go overlay semantics (whiteouts, CoW, rename, merge rules, Windows hidden paths, `.deletions` migration, read-only mode). Tests marked `FIX` cover deliberate bug fixes. `make test-win` runs the 42 portable ones on the **Windows build under Wine**.
- **`tests/fuse_mount.rs`**: end-to-end through a real mount, including persistence across remounts.
- **`tests/differential.rs`**: mounts the **Go original** and the Rust port on the same images, runs the same workload, and requires identical traces, mounted views, post-remount views and overlay directories. Covers 11 layouts. `make compare` builds the Go reference (`scripts/build-go-reference.sh`) and runs it.

### Known differences from the Go version

Asserted by `differential.rs::known_differences`:

| behaviour | Go | Rust |
|---|---|---|
| read-only mount (no `-overlay`) | host root leaks into the mount (`"" + path` used as upper path) | archive only |
| lz4 / lzo / lzma archives | cannot open | supported |
| rmdir of a non-empty lower dir | succeeds and hides all content | `ENOTEMPTY` / `STATUS_DIRECTORY_NOT_EMPTY` |
| rename of a lower directory | EIO | whole merged tree moved |
| append (`O_APPEND`, Linux) | EIO (`WriteAt` on an append fd) | works |
| open for write without writing | copies the whole file up | copy deferred to first write |
| truncate-on-open of a lower file | copies, then truncates | creates an empty upper file |
| CoW temp file | `<name>.tmp` (clobbers a real file of that name) | hidden unique temp name |
| file under a deleted dir, opened by full path (WinFsp) | still visible | hidden |
| squashfs symlinks (Linux) | reported as their target | real symlinks (followed on Windows, as before) |

## Speed: Go vs Rust

`make compare` runs `benches/compare.rs`: both implementations mounted through FUSE
on the same ~600 MB image (2×256 MiB files + 4000 small files), fresh mount
per run, median of 5. Linux, 2026-12-09:

| scenario | zstd: Go | zstd: Rust | | xz: Go | xz: Rust | |
|---|---:|---:|---:|---:|---:|---:|
| mount + first listing (ms) | 4.7 | 4.5 | 1.0x | 6.0 | 5.1 | 1.2x |
| seq read 256 MiB incompressible (MB/s) | 4086 | 4303 | 1.1x | 3812 | 4538 | 1.2x |
| seq read 256 MiB compressible (MB/s) | 1355 | 2930 | **2.2x** | 734 | 2912 | **4.0x** |
| random 4 KiB reads ×4000 (ms) | 511 | 369 | 1.4x | 1143 | 749 | 1.5x |
| read 4000 small files (ms) | 2921 | 541 | **5.4x** | 24427 | 679 | **36x** |
| tree walk + stat (ms) | 2045 | 142 | **14x** | 14042 | 163 | **86x** |
| stat ×20000, mixed case (ms) | 155 | 27 | 5.7x | 1324 | 28 | 48x |
| copy-on-write 256 MiB file (ms) | 53.5 | 38.3 | 1.4x | 160 | 50.5 | 3.2x |
| write 64 MiB new file (MB/s) | 368 | 1032 | 2.8x | 409 | 1344 | 3.3x |

Go's figures vary by ±30% between runs on the same machine; the Rust figures are steadier.
These are Linux/FUSE numbers. The squashfs and overlay layers are shared with
the Windows build, but WinFsp adds its own overhead on top.

### Image on a network share

The same mount on a real image read over SMB 3.1.1 (gigabit, 117 MB/s raw),
cold cache. The image is a 13 GB, 40,540-inode arcade game (zstd).
`go` is v1.1.0 and `go+cache` adds the pending metadata and page cache patch.
Command: `scripts/realshare.py <image> go=...:go rust=...:rust`.

| scenario | go | go+cache | rust |
|---|---:|---:|---:|
| mount + list root | 17 ms | 38 ms | 21 ms |
| walk + stat all 40,539 entries | 42,641 ms | 2,375 ms | 2,024 ms |
| open+read all 30,587 files ≤ 1 MiB (1.7 GB) | 66,143 ms | 28,396 ms | 27,835 ms |
| sequential read 512 MiB | 795 ms | 793 ms | 790 ms |

The small-file pass is about half bandwidth (1.7 GB at 117 MB/s is 14 s)
and half round trips. Tried and dropped: a 1 MiB readahead on sequential page
misses. It saved ~600 SMB reads but fetched 300 MB more, and was 3.5 s slower.

`benches/netshare.rs` reproduces this without a share. It serves the image
through a FUSE layer that adds a fixed delay to every read, and counts the
reads (`NET_LATENCY_MS`, `NET_FILES`, `GO_MOUNT_BINS=label=path,...`).

