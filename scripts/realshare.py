"""Go vs Rust mount on a real squashfs image on an SMB share, cold cache.

usage: scripts/realshare.py <image on a CIFS mount> <label=binary:go|rust>...
  e.g. scripts/realshare.py "/mnt/roms/game.squashfs" \
         go=target/go-ref/go-mount:go rust=target/release/mount:rust

Each mount starts with the image evicted from the page cache
(posix_fadvise DONTNEED, no root needed). SMB reads/bytes come from
/proc/fs/cifs/Stats. Nothing is written to the share (overlay is local).
"""
import os, re, subprocess, sys, time, shutil

img = sys.argv[1]
impls = []
for a in sys.argv[2:]:
    label, rest = a.split("=", 1)
    path, kind = rest.rsplit(":", 1)
    impls.append((label, path, kind))
WORK = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "target", "tmp", "realshare")
SMALL = 1 << 20  # files read during the "game start" pass

def cifs():
    s = open("/proc/fs/cifs/Stats").read()
    r = sum(int(x) for x in re.findall(r"^Reads: (\d+)", s, re.M))
    b = sum(int(x) for x in re.findall(r"Bytes read: (\d+)", s))
    return r, b

def evict():
    fd = os.open(img, os.O_RDONLY)
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    os.close(fd)

def mount(path, kind):
    shutil.rmtree(WORK, ignore_errors=True)
    os.makedirs(WORK + "/upper")
    if kind == "go":
        mnt, drive = WORK + "/MNT:", "mnt"
    else:
        mnt = drive = WORK + "/mnt"
    os.makedirs(mnt, exist_ok=True)
    dev = os.stat(WORK).st_dev
    p = subprocess.Popen([path, "-drive", drive, "-overlay", WORK + "/upper", img],
                         cwd=WORK, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    while os.stat(mnt).st_dev == dev:
        if p.poll() is not None:
            raise SystemExit(f"{path} exited")
        time.sleep(0.002)
    return p, mnt

def walk(root):
    files, n = [], 0
    stack = [root]
    while stack:
        d = stack.pop()
        with os.scandir(d) as it:
            for e in it:
                st = e.stat(follow_symlinks=False)
                n += 1
                if e.is_dir(follow_symlinks=False):
                    stack.append(e.path)
                elif e.is_file(follow_symlinks=False):
                    files.append((e.path, st.st_size))
    return n, files

results = {}
for label, path, kind in impls:
    evict()
    row = []
    def step(name, f):
        r0, b0, t0 = *cifs(), time.time()
        out = f()
        row.append((name, time.time() - t0, cifs()[0] - r0, cifs()[1] - b0))
        return out
    p, mnt = step("mount + list root", lambda: mount(path, kind))
    os.listdir(mnt)
    n, files = step("walk + stat all entries", lambda: walk(mnt))
    small = [f for f, s in files if s <= SMALL]
    def read_small():
        for f in small:
            with open(f, "rb") as h:
                h.read()
    step(f"open+read {len(small)} files <= 1 MiB", read_small)
    big = max(files, key=lambda x: x[1])
    def read_big():
        with open(big[0], "rb") as h:
            got = 0
            while got < 512 << 20:
                b = h.read(4 << 20)
                if not b:
                    break
                got += len(b)
    step("sequential read 512 MiB of largest file", read_big)
    subprocess.run(["fusermount3", "-u", "-z", mnt])
    p.wait(timeout=10)
    results[label] = row
    print(f"{label}: {n} entries, {len(small)} small files", file=sys.stderr)
    for name, t, r, b in row:
        print(f"  {name:45} {t*1000:9.0f} ms  {r:7} SMB reads  {b/1e6:8.1f} MB", file=sys.stderr)

print(f"\n## {os.path.basename(img)} on SMB (cold cache)\n")
labels = [i[0] for i in impls]
print("| scenario | " + " | ".join(f"{l}: time | {l}: SMB reads" for l in labels) + " |")
print("|---|" + "---:|---:|" * len(labels))
for k in range(len(results[labels[0]])):
    name = results[labels[0]][k][0]
    print(f"| {name} | " + " | ".join(f"{results[l][k][1]*1000:.0f} ms | {results[l][k][2]}" for l in labels) + " |")
