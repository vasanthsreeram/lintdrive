"""Per-operation timings for the metadata-bound workloads, small enough to run
with a far metadata server (see bench/latency-proxy.py).

    python3 bench/eu-probe.py --dir MNT/folder --repo DATA/flask.git --n 5 --out out.json

Each value is the median over N samples (ms). The `repo` workload clones a
small repository and times `git status` back to back, as parity.py does.
"""

import argparse
import json
import os
import shutil
import statistics
import subprocess
import time
from pathlib import Path

now = time.perf_counter


def med(fn, n):
    xs = []
    for i in range(n):
        t0 = now()
        fn(i)
        xs.append((now() - t0) * 1000)
    return round(statistics.median(xs), 1)


def fsync_write(path, body):
    with open(path, "wb") as f:
        f.write(body)
        f.flush()
        os.fsync(f.fileno())


ap = argparse.ArgumentParser()
ap.add_argument("--dir", required=True)
ap.add_argument("--repo")
ap.add_argument("--n", type=int, default=5)
ap.add_argument("--out", required=True)
a = ap.parse_args()
d = Path(a.dir)
shutil.rmtree(d, ignore_errors=True)
d.mkdir(parents=True)
n = a.n
blob = os.urandom(4096)
mib = os.urandom(1 << 20)
r = {}
r["create_small_close_ms"] = med(lambda i: (d / f"c{i}").write_bytes(blob), n)
r["create_small_fsync_ms"] = med(lambda i: fsync_write(d / f"f{i}", blob), n)
r["write_1mib_fsync_ms"] = med(lambda i: fsync_write(d / f"m{i}", mib), n)
r["rename_ms"] = med(lambda i: os.rename(d / f"c{i}", d / f"r{i}"), n)
(d / "e.py").write_bytes(blob)


def save(i):
    fsync_write(d / "e.py.swp", blob + b"%d" % i)
    os.rename(d / "e.py.swp", d / "e.py")


r["editor_save_ms"] = med(save, n)
r["mkdir_ms"] = med(lambda i: (d / f"dir{i}").mkdir(), n)
r["delete_ms"] = med(lambda i: os.unlink(d / f"r{i}"), n)


def stat_cold(i):
    time.sleep(1.2)  # past actimeo=1 and the 1 s entry cache
    t0 = now()
    os.stat(d / f"f{i}")
    return (now() - t0) * 1000


r["stat_after_cache_expiry_ms"] = round(statistics.median(stat_cold(i) for i in range(n)), 1)


def read_cold(i):
    time.sleep(1.2)
    t0 = now()
    (d / f"f{i}").read_bytes()
    return (now() - t0) * 1000


r["small_read_after_cache_expiry_ms"] = round(statistics.median(read_cold(i) for i in range(n)), 1)
if a.repo:
    t0 = now()
    subprocess.run(["git", "clone", "-q", "--no-hardlinks", a.repo, str(d / "repo")], check=True)
    r["git_clone_ms"] = round((now() - t0) * 1000, 1)
    r["repo_files"] = sum(len(f) for root, _, f in os.walk(d / "repo") if ".git" not in Path(root).parts)
    subprocess.run(["git", "-C", str(d / "repo"), "status", "--porcelain"], capture_output=True, check=True)
    r["git_status_ms"] = med(lambda i: subprocess.run(["git", "-C", str(d / "repo"), "status", "--porcelain"], capture_output=True, check=True), n)
t0 = now()
shutil.rmtree(d)
r["rmtree_ms"] = round((now() - t0) * 1000, 1)
json.dump(r, open(a.out, "w"), indent=1)
print(json.dumps(r))
