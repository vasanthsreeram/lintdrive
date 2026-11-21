"""Metadata round trips per file operation, read from a counting proxy
(bench/latency-proxy.py ... COUNT_FILE) between the mount's server and its
metadata service.

    python3 bench/rt-probe.py --dir MNT/folder --count COUNT_FILE --n 5 --out out.json

For each operation: wall time, round trips while the operation ran
(foreground) and round trips in the 2.5 s after it started (all, including
background flushes). Medians over N samples; the counter must settle (no new
round trips for 0.3 s) before each sample.
"""

import argparse
import json
import os
import statistics
import shutil
import time
from pathlib import Path

now = time.perf_counter


def count(path):
    try:
        return int(Path(path).read_text() or 0)
    except (OSError, ValueError):
        return 0


def settle(path, quiet=0.3, limit=10):
    t0, last, since = now(), count(path), now()
    while now() - t0 < limit:
        time.sleep(0.02)
        c = count(path)
        if c != last:
            last, since = c, now()
        elif now() - since >= quiet:
            return


def fsync_write(path, body):
    with open(path, "wb") as f:
        f.write(body)
        f.flush()
        os.fsync(f.fileno())


ap = argparse.ArgumentParser()
ap.add_argument("--dir", required=True)
ap.add_argument("--count", required=True)
ap.add_argument("--n", type=int, default=5)
ap.add_argument("--out", required=True)
a = ap.parse_args()
d = Path(a.dir)
shutil.rmtree(d, ignore_errors=True)
d.mkdir(parents=True)
blob, mib = os.urandom(4096), os.urandom(1 << 20)
(d / "e.py").write_bytes(blob)


def save(i):
    fsync_write(d / "e.py.swp", blob + b"%d" % i)
    os.rename(d / "e.py.swp", d / "e.py")


ops = [
    ("create, write 4 KiB, close", lambda i: (d / f"c{i}").write_bytes(blob), None),
    ("create, write 4 KiB, fsync", lambda i: fsync_write(d / f"f{i}", blob), None),
    ("rename", lambda i: os.rename(d / f"c{i}", d / f"r{i}"), None),
    ("editor save (tmp+fsync+rename)", save, None),
    ("mkdir", lambda i: (d / f"dir{i}").mkdir(), None),
    ("unlink", lambda i: os.unlink(d / f"r{i}"), None),
    ("stat after 1.2 s cache expiry", lambda i: os.stat(d / f"f{i}"), 1.2),
    ("write 1 MiB + fsync", lambda i: fsync_write(d / f"m{i}", mib), None),
]
rows = []
for name, fn, pause in ops:
    wall, fg, window = [], [], []
    for i in range(a.n):
        settle(a.count)
        if pause:
            time.sleep(pause)
        c0 = count(a.count)
        t0 = now()
        fn(i)
        wall.append((now() - t0) * 1000)
        fg.append(count(a.count) - c0)
        time.sleep(max(0, 2.5 - (now() - t0)))
        window.append(count(a.count) - c0)
    row = {"op": name, "wall_ms": round(statistics.median(wall), 2), "round_trips": statistics.median(fg),
           "round_trips_2_5s": statistics.median(window), "samples_rt": fg}
    rows.append(row)
    print(json.dumps(row), flush=True)
shutil.rmtree(d, ignore_errors=True)
json.dump(rows, open(a.out, "w"), indent=1)
