# squashoverlay (Rust) — build helpers
#   make            Windows mount.exe (cross-compiled, x86_64-pc-windows-gnu)
#   make linux      Linux binary (FUSE, for development/testing)
#   make test       full test suite (needs mksquashfs/unsquashfs, FUSE for mount tests)
#   make test-win   portable tests on the Windows build under Wine
#   make go-ref     build the Go original for differential tests/benchmarks
#   make compare    differential tests + benchmarks against the Go original
#   make netshare   simulated network-share benchmark (Go vs Rust)

WIN_TARGET := x86_64-pc-windows-gnu
GO_MOUNT_BIN ?= $(CURDIR)/target/go-ref/go-mount

.PHONY: all windows linux test test-win go-ref compare netshare clean
all: windows

windows:
	cargo build --release --target $(WIN_TARGET)
	cp target/$(WIN_TARGET)/release/mount.exe mount.exe
	@echo "Done: mount.exe"

linux:
	cargo build --release

test:
	cargo test --release

test-win:
	CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUNNER=wine WINEDEBUG=-all \
		cargo test --release --target $(WIN_TARGET) --lib --bins --test overlay_semantics

go-ref:
	scripts/build-go-reference.sh

compare: go-ref
	GO_MOUNT_BIN=$(GO_MOUNT_BIN) cargo test --release --test differential -- --nocapture
	GO_MOUNT_BIN=$(GO_MOUNT_BIN) BENCH_COMP=zstd cargo bench --bench compare
	GO_MOUNT_BIN=$(GO_MOUNT_BIN) BENCH_COMP=xz cargo bench --bench compare

netshare: go-ref
	GO_MOUNT_BIN=$(GO_MOUNT_BIN) cargo bench --bench netshare

clean:
	cargo clean
	rm -f mount.exe
