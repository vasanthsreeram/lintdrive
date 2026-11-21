"""Acceptance checks for local-first mode (docs/local-first.md) on a Mac.

    python3 bench/local-first-checks.py --bin lintdrive-juicefs \
        --meta-host 127.0.0.1:55450 --meta-path vasanth@/lfmeta --work DIR

Starts two NFS servers on the same volume and mounts them:
A, local-first, whose metadata connection goes through a TCP proxy
(bench/latency-proxy.py, 0 ms) that the script stops to cut A off, and
B, a second client in the default mode. Checks: ordering of
create/rename/delete chains, offline writes then reconnect, conflicts kept on
both sides, kill -9 of A's server with acknowledged but unuploaded changes,
and nfs/bench/safety.py through A. Prints PASS/FAIL lines and writes JSON.
"""

import argparse
import hashlib
import json
import os
import shutil
import signal
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ok_all = True
results = {}


def check(name, cond, detail=""):
    global ok_all
    ok_all &= bool(cond)
    results[name] = {"pass": bool(cond), "detail": detail}
    print(("PASS " if cond else "FAIL ") + name + (f"  ({detail})" if detail else ""), flush=True)


def sha(p):
    return hashlib.sha256(Path(p).read_bytes()).hexdigest()


def snapshot(root):
    out = {}
    for d, dirs, files in os.walk(root):
        rel = os.path.relpath(d, root)
        for x in dirs:
            out[os.path.normpath(os.path.join(rel, x)) + "/"] = ""
        for f in files:
            if f.startswith("._") or f == ".DS_Store":
                continue
            out[os.path.normpath(os.path.join(rel, f))] = sha(os.path.join(d, f))
    return out


def wait_for(fn, timeout, interval=0.2):
    t0 = time.time()
    last = None
    while time.time() - t0 < timeout:
        try:
            last = fn()
            if last:
                return time.time() - t0
        except OSError:
            pass
        time.sleep(interval)
    return None


class Client:
    def __init__(self, args, name, port, meta, local_first):
        self.args, self.name, self.port, self.meta = args, name, port, meta
        w = Path(args.work)
        self.mnt, self.cache, self.log = w / "mnt" / name, w / "cache" / name, w / "log" / f"{name}.log"
        self.lf = (w / "lf" / name) if local_first else None
        self.proc = None

    def start(self):
        for d in (self.mnt, self.cache, self.log.parent):
            d.mkdir(parents=True, exist_ok=True)
        if subprocess.run(["nc", "-z", "127.0.0.1", str(self.port)], capture_output=True).returncode == 0:
            raise SystemExit(f"port {self.port} is already in use")
        cmd = [self.args.bin, "nfs", "--no-usage-report", "--backup-meta", "0", "--cache-dir", str(self.cache),
               "--cache-size", "2048", "--open-cache=1s", "--free-space-ratio=0.02", "--log", str(self.log)]
        if self.meta.startswith("ldrpc://"):
            cmd += ["--no-bgjob"]  # meta-serve runs the volume's background jobs
        if self.lf:
            cmd += ["--local-first", str(self.lf), "--device-name", "Mac A"]
        cmd += [self.meta, f"127.0.0.1:{self.port}"]
        self.proc = subprocess.Popen(cmd, stdout=open(str(self.log) + ".out", "ab"), stderr=subprocess.STDOUT)
        for _ in range(1500):
            if self.proc.poll() is not None:
                raise SystemExit(f"server {self.name} exited; see {self.log}.out")
            if subprocess.run(["nc", "-z", "127.0.0.1", str(self.port)], capture_output=True).returncode == 0:
                return
            time.sleep(0.02)
        raise SystemExit(f"server {self.name} did not start")

    def mount(self):
        subprocess.run(["mount_nfs", "-o", f"port={self.port},mountport={self.port},tcp,vers=3,nolocks,locallocks,"
                        "actimeo=1,rsize=1048576,wsize=1048576", "127.0.0.1:/", str(self.mnt)], check=True)

    def umount(self):
        if subprocess.run(["umount", str(self.mnt)], capture_output=True).returncode:
            subprocess.run(["umount", "-f", str(self.mnt)], capture_output=True)

    def up(self):
        self.start()
        self.mount()

    def down(self):
        self.umount()
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(20)
            except subprocess.TimeoutExpired:
                self.proc.kill()

    def kill9(self):
        self.proc.send_signal(signal.SIGKILL)
        self.proc.wait()

    def status(self):
        try:
            return json.loads((self.lf / "status.json").read_text())
        except (OSError, ValueError):
            return {}

    def settled(self, timeout=120):
        time.sleep(1.1)  # status.json is rewritten every second
        return wait_for(lambda: self.status().get("pending") == 0 and self.status().get("online"), timeout)


class Proxy:
    def __init__(self, port, target):
        self.port, self.target, self.p = port, target, None

    def up(self):
        self.p = subprocess.Popen([sys.executable, str(HERE / "latency-proxy.py"), str(self.port), self.target, "0"])
        wait_for(lambda: subprocess.run(["nc", "-z", "127.0.0.1", str(self.port)], capture_output=True).returncode == 0, 10, 0.05)

    def down(self):
        self.p.kill()
        self.p.wait()


def fsync_write(p, data):
    with open(p, "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())


def same_on_b(a_root, b_root, timeout=90):
    want = snapshot(a_root)
    t = wait_for(lambda: snapshot(b_root) == want, timeout, 0.5)
    got = snapshot(b_root) if t is None else want
    diff = sorted(set(want.items()) ^ set(got.items()))[:6]
    return t, len(want), diff


def ordering(a, b, run):
    A, B = a.mnt / run / "order", b.mnt / run / "order"
    A.mkdir(parents=True)
    (A / "keep").mkdir()
    fsync_write(A / "keep" / "shared.txt", b"v1")
    a.settled()
    t0 = time.time()
    # create -> rename -> delete
    fsync_write(A / "x1", b"1"); os.rename(A / "x1", A / "x2"); os.unlink(A / "x2")
    # create -> rename -> rename back -> edit
    fsync_write(A / "y1", b"1"); os.rename(A / "y1", A / "y2"); os.rename(A / "y2", A / "y1"); fsync_write(A / "y1", b"y-final")
    # new directory tree renamed before upload, then a file in it deleted
    (A / "d1" / "sub").mkdir(parents=True)
    fsync_write(A / "d1" / "sub" / "f", b"f"); fsync_write(A / "d1" / "g", b"g")
    os.rename(A / "d1", A / "d2"); os.unlink(A / "d2" / "g")
    # editor save over a file already on the shared volume
    fsync_write(A / "keep" / "shared.txt.swp", b"edited"); os.rename(A / "keep" / "shared.txt.swp", A / "keep" / "shared.txt")
    # delete and re-create
    fsync_write(A / "z", b"first"); os.unlink(A / "z"); fsync_write(A / "z", b"second")
    # 200 files, half renamed, a quarter deleted
    (A / "many").mkdir()
    for i in range(200):
        (A / "many" / f"f{i}").write_bytes(os.urandom(100 + i))
    for i in range(0, 200, 2):
        os.rename(A / "many" / f"f{i}", A / "many" / f"r{i}")
    for i in range(1, 200, 4):
        os.unlink(A / "many" / f"f{i}")
    ack = time.time() - t0
    time.sleep(1.1)
    pending = a.status().get("pending", 0)
    t = a.settled()
    tb, n, diff = same_on_b(A, B)
    check("ordering: chains end the same on the second client", tb is not None,
          f"{n} entries, acknowledged in {ack:.2f}s with {pending} pending, uploaded in {t and round(t, 1)}s, B matched {tb and round(tb, 1)}s; diff {diff}")


def offline_and_conflict(a, b, proxy, run):
    A, B = a.mnt / run / "conflict", b.mnt / run / "conflict"
    A.mkdir(parents=True)
    fsync_write(A / "plan.md", b"base")
    fsync_write(A / "gone.md", b"base")
    (A / "keepdir").mkdir()
    fsync_write(A / "keepdir" / "x", b"x")
    a.settled()
    wait_for(lambda: (B / "plan.md").read_bytes() == b"base" and (B / "keepdir" / "x").exists(), 30)
    os.listdir(A)
    proxy.down()  # A loses the metadata server
    time.sleep(1.5)
    t0 = time.time()
    fsync_write(A / "plan.md", b"mine")
    os.unlink(A / "gone.md")
    fsync_write(A / "both-new.txt", b"mine too")
    (A / "offline-dir").mkdir()
    fsync_write(A / "offline-dir" / "a", b"a")
    os.rename(A / "offline-dir" / "a", A / "offline-dir" / "b")
    os.unlink(A / "keepdir" / "x"); os.rmdir(A / "keepdir")
    read_back = (A / "plan.md").read_bytes() == b"mine" and (A / "offline-dir" / "b").read_bytes() == b"a"
    listing = sorted(os.listdir(A))
    offline_s = time.time() - t0
    time.sleep(4)
    st = a.status()
    check("offline: writes, renames, deletes and reads go on", read_back and offline_s < 2,
          f"{offline_s * 1000:.0f} ms for 8 operations; listing {listing}")
    check("offline: status shows pending changes", st.get("online") is False and st.get("pending", 0) > 0,
          json.dumps({k: st.get(k) for k in ("pending", "oldest_pending_seconds", "online")}))
    # Meanwhile, on the other device:
    time.sleep(1.1)
    fsync_write(B / "plan.md", b"theirs")
    fsync_write(B / "gone.md", b"edited elsewhere")
    fsync_write(B / "both-new.txt", b"their new")
    fsync_write(B / "keepdir" / "added-there", b"t")
    t1 = time.time()
    proxy.up()
    t = a.settled()
    check("offline: uploads after reconnect", t is not None, f"pending 0 after {t and round(t, 1)} s")
    want = {"plan.md": b"theirs", "plan (from Mac A).md": b"mine", "gone.md": b"edited elsewhere",
            "both-new.txt": b"their new", "both-new (from Mac A).txt": b"mine too",
            "offline-dir/b": b"a", "keepdir/added-there": b"t"}

    def matches(root):
        return all((root / k).read_bytes() == v for k, v in want.items()) and not (root / "offline-dir" / "a").exists() \
            and not (root / "keepdir" / "x").exists()
    tb = wait_for(lambda: matches(B), 30)
    ta = wait_for(lambda: matches(A), 30)
    check("conflict: both versions kept on the second client", tb is not None, f"{sorted(os.listdir(B))}")
    check("conflict: both versions shown on the local-first client", ta is not None, f"{sorted(os.listdir(A))}")
    check("conflict: counted in status", a.status().get("conflicts", 0) >= 4, str(a.status().get("conflicts")))


def crash(a, b, proxy, run):
    A, B = a.mnt / run / "crash", b.mnt / run / "crash"
    A.mkdir(parents=True)
    a.settled()
    proxy.down()  # nothing can upload, so the changes are only in A's journal
    time.sleep(1.5)
    files = {f"f{i}.bin": os.urandom(1000 + 37 * i) for i in range(30)}
    files["big.bin"] = os.urandom(20 << 20)
    for k, v in files.items():
        fsync_write(A / k, v)
    with open(A / "closed-only.txt", "wb") as f:  # closed, not fsynced
        f.write(b"close is a commit")
    files["closed-only.txt"] = b"close is a commit"
    os.rename(A / "f0.bin", A / "renamed.bin")
    files["renamed.bin"] = files.pop("f0.bin")
    os.unlink(A / "f1.bin")
    files.pop("f1.bin")
    time.sleep(1.1)
    pending = a.status().get("pending")
    a.kill9()
    a.umount()
    proxy.up()
    a.up()
    t0 = time.time()
    intact = all((A / k).read_bytes() == v for k, v in files.items()) and not (A / "f0.bin").exists() and not (A / "f1.bin").exists()
    check("crash: acknowledged changes intact after kill -9 and restart", intact, f"{len(files)} files, {pending} pending at kill")
    t = a.settled()
    tb = wait_for(lambda: sorted(os.listdir(B)) == sorted(files) and all((B / k).read_bytes() == v for k, v in files.items()), 60, 0.5)
    check("crash: replayed to the second client", tb is not None,
          f"uploaded {t and round(t, 1)} s after restart; B matched {tb and round(time.time() - t0, 1)} s after restart")


def safety(a, run):
    d = Path(a.args.work) / "safety-cwd"
    d.mkdir(exist_ok=True)
    m = a.mnt / run / "safety"
    m.mkdir(parents=True)
    link = d / "mnt-safety"
    if link.is_symlink() or link.exists():
        link.unlink()
    link.symlink_to(m)
    r = subprocess.run([sys.executable, str(HERE.parent / "nfs" / "bench" / "safety.py")], cwd=d, capture_output=True, text=True)
    print(r.stdout, end="")
    check("nfs/bench/safety.py through local-first", "ALL PASS" in r.stdout, r.stdout.strip().splitlines()[-1] if r.stdout else r.stderr[-300:])


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--meta-host", required=True, help="HOST:PORT of Postgres")
    ap.add_argument("--meta-db", default="vasanth@/lfmeta", help="USER@/DB")
    ap.add_argument("--proxy-port", type=int, default=55461)
    ap.add_argument("--ldrpc", action="store_true",
                    help="--meta-host is a meta-serve address (ldrpc://, TLS and device sign-in from the environment)")
    ap.add_argument("--prefix", default="lf-chk", help="name prefix for the two clients")
    ap.add_argument("--work", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--checks", default="ordering,conflict,crash,safety")
    args = ap.parse_args()
    user, db = args.meta_db.split("@/")
    url = lambda hp: f"ldrpc://{hp}" if args.ldrpc else f"postgres://{user}@{hp}/{db}?sslmode=disable"
    proxy = Proxy(args.proxy_port, args.meta_host)
    proxy.up()
    a = Client(args, f"{args.prefix}-a", 18471, url(f"127.0.0.1:{args.proxy_port}"), True)
    b = Client(args, f"{args.prefix}-b", 18472, url(args.meta_host), False)
    shutil.rmtree(a.lf, ignore_errors=True)
    a.up()
    b.up()
    run = f"lf-chk-{int(time.time())}"
    try:
        for c in args.checks.split(","):
            {"ordering": lambda: ordering(a, b, run), "conflict": lambda: offline_and_conflict(a, b, proxy, run),
             "crash": lambda: crash(a, b, proxy, run), "safety": lambda: safety(a, run)}[c]()
    finally:
        Path(args.out).write_text(json.dumps({"run": run, "results": results, "all_pass": ok_all}, indent=1))
        a.down()
        b.down()
        proxy.down()
    print("ALL PASS" if ok_all else "SOME FAILED")


if __name__ == "__main__":
    main()
