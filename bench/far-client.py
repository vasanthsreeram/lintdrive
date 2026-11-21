"""Far-client scorecard: per-operation timings on a writer mount, and how long
a second, independent mount (observer) takes to see each change.

    python3 bench/far-client.py --a WRITER/dir --b OBSERVER/dir --corpus DATA/corpus \
        --repo DATA/flask.git [--status LOCAL_FIRST_DIR/status.json] --out out.json

Per-operation values are medians over --n samples (ms). Bulk operations
(copy the corpus, git clone, delete 500 files) are single timings; after each,
the writer creates a marker file and the observer polls for it. Local-first
uploads in order, so the marker appearing means everything before it is on
the shared volume; the count is then checked. With --status, the time until
the writer's upload queue is empty is recorded too.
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
ap = argparse.ArgumentParser()
ap.add_argument("--a", required=True)
ap.add_argument("--b", required=True)
ap.add_argument("--corpus", required=True)
ap.add_argument("--repo", required=True)
ap.add_argument("--status")
ap.add_argument("--n", type=int, default=5)
ap.add_argument("--timeout", type=float, default=900)
ap.add_argument("--out", required=True)
a = ap.parse_args()
A, B = Path(a.a), Path(a.b)
shutil.rmtree(A, ignore_errors=True)
A.mkdir(parents=True)
r = {"host": os.uname().nodename}


def save():
    json.dump(r, open(a.out, "w"), indent=1)


def med(fn, n=a.n):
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


def pending():
    if not a.status:
        return 0
    try:
        return json.load(open(a.status))["pending"]
    except (OSError, ValueError, KeyError):
        return -1


def drain(t_end):
    """seconds from t_end until the writer's upload queue is empty"""
    if not a.status:
        return None
    # status.json is rewritten every second: skip a copy from before t_end
    while now() - t_end < 1.2 and pending() == 0:
        time.sleep(0.1)
    while pending() != 0:
        if now() - t_end > a.timeout:
            return None
        time.sleep(0.2)
    return round(now() - t_end, 2)


def seen(rel, t_end, gone=False):
    """seconds from t_end until the observer sees rel (or no longer sees it)"""
    p = B / rel
    while True:
        try:
            exists = p.exists()
        except OSError:
            exists = False
        if exists != gone:
            return round(now() - t_end, 2)
        if now() - t_end > a.timeout:
            return None
        time.sleep(0.1)


def count(root):
    return sum(len(f) for _, _, f in os.walk(root))


blob = os.urandom(4096)
mib = os.urandom(1 << 20)
d = A / "ops"
d.mkdir()
r["create_small_close_ms"] = med(lambda i: (d / f"c{i}").write_bytes(blob))
r["create_small_fsync_ms"] = med(lambda i: fsync_write(d / f"f{i}", blob))
r["write_1mib_fsync_ms"] = med(lambda i: fsync_write(d / f"m{i}", mib))
r["rename_ms"] = med(lambda i: os.rename(d / f"c{i}", d / f"r{i}"))
(d / "e.py").write_bytes(blob)


def save(i):
    fsync_write(d / "e.py.swp", blob + b"%d" % i)
    os.rename(d / "e.py.swp", d / "e.py")


r["editor_save_ms"] = med(save)
r["mkdir_ms"] = med(lambda i: (d / f"dir{i}").mkdir())
r["unlink_ms"] = med(lambda i: os.unlink(d / f"r{i}"))

save()
# a single new file: time until the observer sees it
vis = []
for i in range(3):
    t0 = now()
    (d / f"vis{i}").write_bytes(blob)
    vis.append(seen(f"ops/vis{i}", now()))
r["second_client_new_file_s"] = vis

save()
# copy the corpus
n_corpus = count(a.corpus)
t0 = now()
shutil.copytree(a.corpus, A / "corpus")
r["copy_corpus_s"] = round(now() - t0, 2)
r["copy_corpus_files"] = n_corpus
(A / "corpus.done").write_bytes(b"x")
t_end = now()
r["copy_corpus_queue_drain_s"] = drain(t_end)
r["copy_corpus_second_client_s"] = seen("corpus.done", t_end)
r["copy_corpus_second_client_files"] = count(B / "corpus")

save()
# git clone
t0 = now()
subprocess.run(["git", "clone", "-q", "--no-hardlinks", a.repo, str(A / "repo")], check=True)
r["git_clone_s"] = round(now() - t0, 2)
(A / "repo.done").write_bytes(b"x")
t_end = now()
r["git_clone_queue_drain_s"] = drain(t_end)
r["git_clone_second_client_s"] = seen("repo.done", t_end)
r["git_status_ms"] = med(lambda i: subprocess.run(["git", "-C", str(A / "repo"), "status", "--porcelain"],
                                                     capture_output=True, check=True), 3)

save()
# delete 500 files that are already on the shared volume
dd = A / "del"
dd.mkdir()
for i in range(500):
    (dd / f"f{i:03d}.o").write_bytes(blob[:512])
(A / "del.ready").write_bytes(b"x")
drain(now())
seen("del.ready", now())
t0 = now()
shutil.rmtree(dd)
r["delete_500_s"] = round(now() - t0, 2)
t_end = now()
r["delete_500_queue_drain_s"] = drain(t_end)
r["delete_500_second_client_s"] = seen("del", t_end, gone=True)
json.dump(r, open(a.out, "w"), indent=1)
print(json.dumps(r))
