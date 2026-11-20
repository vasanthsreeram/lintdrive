"""Time from starting a LintDrive NFS client (empty cache) to reading a known
file with the right checksum. Repeats --n times.

    LD_BIN=... LD_META=... LD_WORK=... python3 bench/first-file.py REL_PATH SHA256 [--n 20]
"""

import argparse
import hashlib
import json
import os
import statistics
import subprocess
import time
from pathlib import Path

ap = argparse.ArgumentParser()
ap.add_argument("rel")
ap.add_argument("sha")
ap.add_argument("--n", type=int, default=20)
ap.add_argument("--port", default="19671")
args = ap.parse_args()
script = Path(__file__).with_name("lintdrive-mount.sh")
mnt = Path(os.environ["LD_WORK"]) / "mnt" / "bp-first"
xs = []
for _ in range(args.n):
    subprocess.run(["sh", str(script), "down", "bp-first", args.port], check=True)
    subprocess.run(["rm", "-rf", str(Path(os.environ["LD_WORK"]) / "cache" / "bp-first")], check=True)
    t0 = time.perf_counter()
    subprocess.run(["sh", str(script), "up", "bp-first", args.port], check=True)
    digest = hashlib.sha256((mnt / args.rel).read_bytes()).hexdigest()
    xs.append((time.perf_counter() - t0) * 1000)
    assert digest == args.sha
subprocess.run(["sh", str(script), "down", "bp-first", args.port], check=True)
xs.sort()
print(json.dumps({"start_to_first_file_ms": {"n": len(xs), "median": round(statistics.median(xs), 1),
                                            "p95": round(xs[(len(xs) * 95 + 99) // 100 - 1], 1)}}))
