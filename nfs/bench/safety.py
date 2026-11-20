"""Write-safety checks for `juicefs nfs` on macOS. Run from the test directory
(see nfs/README.md) with the server already mounted at ./mnt-safety, the
JuiceFS binary at ./juicefs and the volume at meta.db."""
import hashlib, os, subprocess, sys, threading, time
from pathlib import Path

T = Path.cwd(); M = T / "mnt-safety"; ok = True
def check(name, cond, detail=""):
    global ok
    ok &= bool(cond)
    print(("PASS " if cond else "FAIL ") + name + (f"  ({detail})" if detail else ""), flush=True)

big = os.urandom(64 * 1024 * 1024 + 12345)
p = M / "safety-big.bin"
t = time.time(); p.write_bytes(big); wt = time.time() - t
check("64 MB write reads back identical at once", p.read_bytes() == big, f"write {wt:.2f}s")
check("size right after write", os.stat(p).st_size == len(big), os.stat(p).st_size)
q = M / "safety-renamed.bin"; os.rename(p, q)
check("rename straight after write keeps content", q.read_bytes() == big)
os.unlink(q); check("delete straight after write", not q.exists())

# Growing file: stat must never report a size that shrinks while writing.
f = open(M / "safety-grow.bin", "wb"); sizes = []
for i in range(40):
    f.write(os.urandom(256 * 1024)); f.flush()
    sizes.append(os.stat(M / "safety-grow.bin").st_size)
f.close()
check("size never shrinks during a long write", all(b >= a for a, b in zip(sizes, sizes[1:])), f"last {sizes[-1]}")
check("final size", os.stat(M / "safety-grow.bin").st_size == 40 * 256 * 1024)
os.unlink(M / "safety-grow.bin")

# Four writers to disjoint ranges of one file through separate descriptors.
n, chunk = 4, 8 * 1024 * 1024
parts = [os.urandom(chunk) for _ in range(n)]
path = M / "safety-parallel.bin"; open(path, "wb").close()
def writer(i):
    fd = os.open(path, os.O_WRONLY); os.pwrite(fd, parts[i], i * chunk); os.close(fd)
ths = [threading.Thread(target=writer, args=(i,)) for i in range(n)]
[t.start() for t in ths]; [t.join() for t in ths]
check("parallel writers to one file", path.read_bytes() == b"".join(parts))
os.unlink(path)

# Overwrite in place, then read immediately.
path = M / "safety-edit.txt"; path.write_text("first version"); path.write_text("second")
check("overwrite then read", path.read_text() == "second"); os.unlink(path)
print("ALL PASS" if ok else "SOME FAILED")
