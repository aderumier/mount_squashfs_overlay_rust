#!/usr/bin/env bash
# Builds the original Go implementation for Linux (cgofuse/libfuse2) so the
# differential tests and benchmarks can compare against it:
#
#   scripts/build-go-reference.sh            # -> target/go-ref/go-mount
#   GO_MOUNT_BIN=target/go-ref/go-mount cargo test --release
#   GO_MOUNT_BIN=target/go-ref/go-mount cargo bench --bench compare
#
# GO_SRC=<local checkout> builds a copy of that tree instead (uncommitted
# changes included; the checkout itself is not modified), and OUT=<path>
# names the binary.
#
# Needs: git, go >= 1.25, a C compiler and libfuse2 headers (fuse2 dev pkg).
#
# One logic-neutral patch is applied: fs.go's fillStat reports uid/gid 0,
# which (with default_permissions) makes every write through a non-root
# Linux mount fail with EACCES. The patch reports the mounting user instead,
# so the overlay logic itself can be exercised. The Windows build is unaffected.
set -euo pipefail
cd "$(dirname "$0")/.."
REPO=${GO_REPO:-https://github.com/aderumier/mount_squashfs_overlay}
DIR=$PWD/target/go-ref
OUT=$(realpath -m "${OUT:-$DIR/go-mount}")
mkdir -p "$DIR"
if [ -n "${GO_SRC:-}" ]; then
    rm -rf "$DIR/src-local" && mkdir -p "$DIR/src-local"
    (cd "$GO_SRC" && git ls-files -co --exclude-standard | grep -v '\.exe$' | tar -cf - -T -) | tar -xf - -C "$DIR/src-local"
    cd "$DIR/src-local"
else
    if [ ! -d "$DIR/src/.git" ]; then
        git clone --depth 1 "$REPO" "$DIR/src"
    fi
    cd "$DIR/src"
    git checkout -- fs.go
fi
sed -i 's/\tstat.Uid = 0/\tstat.Uid = uint32(os.Getuid())/; s/\tstat.Gid = 0/\tstat.Gid = uint32(os.Getgid())/' fs.go
grep -q 'stat.Uid = uint32(os.Getuid())' fs.go || { echo "uid patch did not apply" >&2; exit 1; }
CGO_ENABLED=1 GOFLAGS=-mod=vendor go build -tags "xz zstd" -o "$OUT" .
echo "built $OUT"
