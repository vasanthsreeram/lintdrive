"""Same-host head-to-head of two mounted drives: a writing mount (A) and a
second, independent mount of the same drive (B).

Run on the Mac with the system Python (3.9+):

    python3 bench/parity.py --name lintdrive --a MNT_A/bp-run --b MNT_B/bp-run \
        --corpus DATA/corpus --repo-mirror DATA/repo.git --out results.json

A and B must name the same folder in the drive as seen by each mount. Every
read-back is checksummed. B-side timings measure when bytes written on A can
be read by another client, which for both products means they have left the
writing machine's client. --b-timeout bounds each B-side wait.
"""

import argparse
import hashlib
import json
import os
import shutil
import signal
import statistics
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

TEXT = {".md", ".py", ".swift", ".ts", ".tsx"}
MODEL = "models/mmproj-LFM3-Audio-2B-Q4_0.gguf"
NEEDLE = b"chess"
now = time.perf_counter


def ms(t0):
    return round((now() - t0) * 1000, 3)


def summary(xs):
    xs = sorted(xs)
    if not xs:
        return None
    p95 = xs[max(0, (len(xs) * 95 + 99) // 100 - 1)]
    return {"n": len(xs), "median": round(statistics.median(xs), 3), "p95": round(p95, 3),
            "min": round(xs[0], 3), "max": round(xs[-1], 3)}


def sha(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def sha_bytes(b):
    return hashlib.sha256(b).hexdigest()


def inventory(root):
    out = []
    for d, dirs, files in os.walk(root):
        dirs[:] = [x for x in dirs if x != ".git"]
        for f in files:
            if not f.startswith("._") and f != ".DS_Store":
                out.append(os.path.relpath(os.path.join(d, f), root))
    return sorted(out)


def scandir_walk(root):
    pending, rows = [root], 0
    while pending:
        with os.scandir(pending.pop()) as it:
            for e in it:
                if e.is_dir(follow_symlinks=False):
                    pending.append(e.path)
                else:
                    rows += 1
    return rows


def recursive_listing(root):
    # Like `ls -lR` / `find -ls`: every entry is stat'ed.
    n = 0
    for d, dirs, files in os.walk(root):
        for f in files:
            os.lstat(os.path.join(d, f))
            n += 1
    return n


def search(root, paths):
    return sum(NEEDLE in (root / p).read_bytes().lower() for p in paths)


def fsync_write(path, data):
    with open(path, "wb") as f:
        f.write(data)
        f.flush()
        os.fsync(f.fileno())


def wait_for(fn, timeout, interval=0.02):
    """Polls fn() until truthy. Returns seconds taken, or None on timeout."""
    t0 = now()
    while now() - t0 < timeout:
        try:
            if fn():
                return now() - t0
        except OSError:
            pass
        time.sleep(interval)
    return None


class Bench:
    def __init__(self, args):
        self.a, self.b = Path(args.a), Path(args.b) if args.b else None
        self.corpus = Path(args.corpus)
        self.args = args
        self.r = {"name": args.name, "a": str(self.a), "b": str(self.b), "started": time.strftime("%Y-%m-%dT%H:%M:%S%z")}
        self.src = sorted(inventory(self.corpus / "repositories"))
        self.src_sha = {p: sha(self.corpus / "repositories" / p) for p in self.src}
        self.text = [p for p in self.src if Path(p).suffix in TEXT]
        self.hits = search(self.corpus / "repositories", self.text)
        self.r["fixture"] = {"files": len(self.src), "bytes": sum((self.corpus / "repositories" / p).stat().st_size for p in self.src),
                             "text_files": len(self.text), "hits": self.hits}

    def save(self):
        Path(self.args.out).write_text(json.dumps(self.r, indent=1))

    def log(self, k, v):
        self.r[k] = v
        print(k, json.dumps(v)[:400], flush=True)
        self.save()

    def b_ok(self, rel, digest):
        p = self.b / rel
        return p.exists() and sha(p) == digest

    # 472 source files: copy, ack, then readable and identical on B.
    def place(self):
        dst = self.a / "src"
        t0 = now()
        for p in self.src:
            (dst / p).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(self.corpus / "repositories" / p, dst / p)
        ack = ms(t0)
        bad = [p for p in self.src if sha(dst / p) != self.src_sha[p]]
        out = {"ack_ms": ack, "a_verified": not bad}
        if self.b:
            pending = set(self.src)
            deadline = t0 + self.args.b_timeout_place
            while pending and now() < deadline:
                for p in list(pending):
                    try:
                        if self.b_ok(f"src/{p}", self.src_sha[p]):
                            pending.discard(p)
                    except OSError:
                        pass
                if pending:
                    time.sleep(0.2)
            out["b_all_verified_ms"] = None if pending else ms(t0)
            out["b_missing_at_timeout"] = len(pending)
        self.log("place_472", out)

    def warm_a(self):
        root = self.a / "src"
        n = self.args.n
        res = {}
        for label, fn, expect in [
            ("walk_scandir", lambda: scandir_walk(root), len(self.src)),
            ("recursive_listing_stat", lambda: recursive_listing(root), len(self.src)),
            ("search_python_224", lambda: search(root, self.text), self.hits),
        ]:
            fn()
            xs = []
            for _ in range(n):
                t0 = now()
                assert fn() == expect, label
                xs.append(ms(t0))
            res[label] = summary(xs)
        rg = self.args.rg
        xs = []
        for _ in range(n):
            t0 = now()
            subprocess.run([rg, "-l", "-i", "--no-ignore", "--hidden", "chess", str(root)], capture_output=True)
            xs.append(ms(t0))
        res["search_rg"] = summary(xs)
        # small reads: first read of each of n files since they were written, then repeats
        files = self.text[: n]
        first = []
        for p in files:
            t0 = now()
            d = (root / p).read_bytes()
            first.append(ms(t0))
            assert sha_bytes(d) == self.src_sha[p]
        rep = []
        for p in files:
            t0 = now()
            (root / p).read_bytes()
            rep.append(ms(t0))
        res["small_read_first_after_write"] = summary(first)
        res["small_read_repeat"] = summary(rep)
        self.log("warm_a", res)

    def cold_b(self, subset=None):
        """First operations on B over the tree written by A (or a given pre-existing tree)."""
        root = (self.b / "src") if subset is None else Path(subset)
        paths = self.text if subset is None else [p for p in self.text if (root / p).exists()]
        files = inventory(root)
        res = {"files": len(files), "text_files": len(paths)}
        t0 = now()
        n = recursive_listing(root)
        res["first_recursive_listing_ms"] = ms(t0)
        reads = []
        for p in paths[:20]:
            t0 = now()
            d = (root / p).read_bytes()
            reads.append(ms(t0))
            assert sha_bytes(d) == self.src_sha[p], p
        res["first_small_read"] = summary(reads)
        t0 = now()
        hits = search(root, paths)
        res["first_search_ms"] = ms(t0)
        res["first_search_hits"] = hits
        expect = search(self.corpus / "repositories", paths)
        res["hits_match"] = hits == expect
        xs = []
        for _ in range(self.args.n):
            t0 = now()
            search(root, paths)
            xs.append(ms(t0))
        res["warm_search"] = summary(xs)
        xs = []
        for _ in range(self.args.n):
            t0 = now()
            recursive_listing(root)
            xs.append(ms(t0))
        res["warm_recursive_listing"] = summary(xs)
        self.log("cold_b" if subset is None else "cold_b_preexisting", res)

    def rename(self):
        d = self.a / "rename"
        d.mkdir(exist_ok=True)
        xs, vis = [], []
        for i in range(self.args.n):
            src, dst = d / f"r{i}.md", d / f"r{i}-renamed.md"
            fsync_write(src, b"rename %d\n" % i)
            t0 = now()
            os.rename(src, dst)
            xs.append(ms(t0))
            if self.b:
                t = wait_for(lambda: (self.b / "rename" / dst.name).exists(), self.args.b_timeout)
                vis.append(None if t is None else t * 1000)
                if sum(v is None for v in vis) >= 3:
                    self.b = None  # B does not see this tree; stop waiting for it
                    self.b_gave_up = True
        self.log("rename", {"a": summary(xs), "b_visible_ms": summary([v for v in vis if v is not None]),
                            "b_not_visible": sum(v is None for v in vis)})

    def big(self):
        data = (self.corpus / MODEL).read_bytes()
        digest = sha_bytes(data)
        rows = []
        for i in range(3):
            name = f"big-{i}.gguf"
            t0 = now()
            fsync_write(self.a / name, data)
            row = {"write_fsync_ms": ms(t0)}
            if self.b:
                t = wait_for(lambda: (self.b / name).exists() and (self.b / name).stat().st_size == len(data), self.args.b_timeout)
                row["b_size_visible_ms"] = None if t is None else round(t * 1000 + row["write_fsync_ms"], 1)
                if t is not None:
                    t1 = now()
                    ok = sha(self.b / name) == digest
                    row["b_first_read_sha_ms"] = ms(t1)
                    row["b_first_read_ok"] = ok
                    t1 = now()
                    row["b_repeat_read_ok"] = sha(self.b / name) == digest
                    row["b_repeat_read_sha_ms"] = ms(t1)
            t1 = now()
            row["a_read_ok"] = sha(self.a / name) == digest
            row["a_repeat_read_sha_ms"] = ms(t1)
            rows.append(row)
            print("big", row, flush=True)
        keys = rows[0].keys()
        self.log("big_161mb", {"runs": rows, "median": {k: statistics.median([r[k] for r in rows]) for k in keys
                                                       if all(isinstance(r.get(k), (int, float)) and not isinstance(r.get(k), bool) for r in rows)}})

    def parallel(self):
        out = {}
        for workers in (1, 4, 16):
            runs = []
            for rep in range(3):
                blobs = [os.urandom(1 << 20) for _ in range(workers)]
                names = [f"par-{workers}-{rep}-{i}.dat" for i in range(workers)]
                t0 = now()
                with ThreadPoolExecutor(workers) as ex:
                    list(ex.map(lambda x: fsync_write(self.a / x[0], x[1]), zip(names, blobs)))
                secs = now() - t0
                row = {"mb_s": round(workers / secs * 1.048576, 1), "ack_ms": round(secs * 1000, 1)}
                if self.b:
                    t = wait_for(lambda: all((self.b / n).exists() and (self.b / n).stat().st_size == len(bl) for n, bl in zip(names, blobs)), self.args.b_timeout)
                    if t is not None:
                        row["b_verified"] = all(sha(self.b / n) == sha_bytes(bl) for n, bl in zip(names, blobs))
                        row["b_visible_ms"] = round((now() - t0) * 1000, 1)
                    else:
                        row["b_visible_ms"] = None
                runs.append(row)
            out[str(workers)] = {"runs": runs, "median_mb_s": statistics.median(r["mb_s"] for r in runs)}
        self.log("parallel_1mib", out)

    def visibility(self):
        if not self.b:
            return
        d = self.a / "vis"
        d.mkdir(exist_ok=True)
        wait_for(lambda: (self.b / "vis").is_dir(), self.args.b_timeout)
        new, edit, miss_new, miss_edit = [], [], 0, 0
        for i in range(self.args.n):
            name = f"v{i}.txt"
            os.listdir(self.b / "vis") if (self.b / "vis").exists() else None
            body = b"before %d\n" % i
            t0 = now()
            fsync_write(d / name, body)
            t = wait_for(lambda: (self.b / "vis" / name).read_bytes() == body, self.args.b_timeout)
            if t is None:
                miss_new += 1
            else:
                new.append(ms(t0))
                body2 = b"after! %d\n" % i
                t0 = now()
                with open(d / name, "r+b") as f:  # in-place edit, same length
                    f.write(body2)
                    f.flush()
                    os.fsync(f.fileno())
                t = wait_for(lambda: (self.b / "vis" / name).read_bytes() == body2, self.args.b_timeout)
                if t is None:
                    miss_edit += 1
                else:
                    edit.append(ms(t0))
            if miss_new >= 3:
                break
        self.log("visibility", {"new_file_ms": summary(new), "edit_ms": summary(edit),
                                "new_not_visible": miss_new, "edit_not_visible": miss_edit})

    def killed_writer(self):
        """A writer flushes a 1 MiB prefix, keeps writing, and is SIGKILLed. A new
        process checks the prefix, rewrites to 8 MiB, fsyncs and verifies."""
        rows = []
        for i in range(3):
            path = self.a / f"killed-{i}.bin"
            prefix = os.urandom(1 << 20)
            rest = os.urandom(7 << 20)
            child = subprocess.Popen([sys.executable, "-c", (
                "import os,sys,time\n"
                "p,pre=sys.argv[1],sys.stdin.buffer.read()\n"
                "f=open(p,'wb');f.write(pre);f.flush();os.fsync(f.fileno())\n"
                "print('flushed',flush=True)\n"
                "while True:\n f.write(os.urandom(65536));f.flush();time.sleep(0.01)\n"), str(path)],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE)
            child.stdin.write(prefix)
            child.stdin.close()
            child.stdout.readline()
            time.sleep(0.3)
            child.send_signal(signal.SIGKILL)
            child.wait()
            t0 = now()
            with open(path, "r+b") as f:
                ok_prefix = f.read(1 << 20) == prefix
                f.seek(1 << 20)
                f.write(rest)
                f.truncate(8 << 20)
                f.flush()
                os.fsync(f.fileno())
            ok = sha(path) == sha_bytes(prefix + rest)
            row = {"resume_verify_ms": ms(t0), "prefix_intact": ok_prefix, "verified": ok}
            if self.b:
                want = sha_bytes(prefix + rest)
                t = wait_for(lambda: (self.b / path.name).stat().st_size == 8 << 20 and sha(self.b / path.name) == want, self.args.b_timeout, 0.1)
                row["b_verified_ms"] = None if t is None else round((now() - t0) * 1000, 1)
            rows.append(row)
        self.log("killed_writer", {"runs": rows, "median_resume_ms": statistics.median(r["resume_verify_ms"] for r in rows)})

    def agent(self):
        """Clone a medium repository, git status, rg, edit/save cycles, build-style writes."""
        mirror = self.args.repo_mirror
        dst = self.a / "agent-repo"
        res = {}
        t0 = now()
        subprocess.run(["git", "clone", "-q", "--no-hardlinks", mirror, str(dst)], check=True)
        res["git_clone_ms"] = ms(t0)
        files = inventory(dst)
        res["repo_files"] = len(files)
        ref = Path(self.args.repo_ref)
        res["checkout_matches_reference"] = all(sha(dst / p) == sha(ref / p) for p in files)
        xs = []
        subprocess.run(["git", "-C", str(dst), "status", "--porcelain"], capture_output=True, check=True)
        for _ in range(self.args.n):
            t0 = now()
            r = subprocess.run(["git", "-C", str(dst), "status", "--porcelain"], capture_output=True, check=True)
            xs.append(ms(t0))
            assert r.stdout == b"", r.stdout[:200]
        res["git_status"] = summary(xs)
        xs = []
        for _ in range(self.args.n):
            t0 = now()
            subprocess.run([self.args.rg, "-c", "def ", str(dst)], capture_output=True)
            xs.append(ms(t0))
        res["rg_repo"] = summary(xs)
        # editor-style save: write temp, fsync, rename over, then read back.
        target = next(p for p in files if p.endswith(".py"))
        orig = (dst / target).read_bytes()
        xs, vis, miss = [], [], 0
        for i in range(self.args.n):
            body = orig + b"\n# edit %d\n" % i
            t0 = now()
            tmp = dst / (target + ".swp")
            fsync_write(tmp, body)
            os.rename(tmp, dst / target)
            assert (dst / target).read_bytes() == body
            xs.append(ms(t0))
            if self.b:
                t = wait_for(lambda: (self.b / "agent-repo" / target).read_bytes() == body, self.args.b_timeout)
                if t is None:
                    miss += 1
                    if miss >= 3:
                        break
                else:
                    vis.append(ms(t0))
        res["edit_save"] = summary(xs)
        res["edit_b_visible"] = summary(vis)
        res["edit_b_not_visible"] = miss
        (dst / target).write_bytes(orig)
        t0 = now()
        r = subprocess.run(["git", "-C", str(dst), "status", "--porcelain"], capture_output=True, check=True)
        res["git_status_after_edits_ms"] = ms(t0)
        # build-style output: 500 small files in 25 directories, then fsync none (like a compiler)
        out = dst / "build-out"
        blobs = {f"d{i % 25}/obj{i}.o": os.urandom(1024 + (i * 97) % 7168) for i in range(500)}
        t0 = now()
        for rel, b in blobs.items():
            (out / rel).parent.mkdir(parents=True, exist_ok=True)
            (out / rel).write_bytes(b)
        res["build_500_files_ack_ms"] = ms(t0)
        res["build_a_verified"] = all((out / rel).read_bytes() == b for rel, b in blobs.items())
        if self.b:
            bo = self.b / "agent-repo" / "build-out"
            t = wait_for(lambda: all((bo / rel).exists() for rel in blobs), self.args.b_timeout_place, 0.2)
            if t is not None:
                res["build_b_verified"] = all((bo / rel).read_bytes() == b for rel, b in blobs.items())
                res["build_b_visible_ms"] = ms(t0)
            else:
                res["build_b_visible_ms"] = None
        t0 = now()
        shutil.rmtree(out)
        res["rm_500_files_ms"] = ms(t0)
        self.log("agent", res)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--name", required=True)
    ap.add_argument("--a", required=True)
    ap.add_argument("--b")
    ap.add_argument("--corpus", required=True)
    ap.add_argument("--repo-mirror")
    ap.add_argument("--repo-ref")
    ap.add_argument("--rg", default="rg")
    ap.add_argument("--out", required=True)
    ap.add_argument("--n", type=int, default=20)
    ap.add_argument("--b-timeout", type=float, default=30)
    ap.add_argument("--b-timeout-place", type=float, default=300)
    ap.add_argument("--b-restart", help="shell command run before cold_b to give B a fresh start and empty cache")
    ap.add_argument("--b-preexisting", help="a tree already on the server, never read on B, for cold reads")
    ap.add_argument("--phases", default="place,warm_a,cold_b,rename,big,parallel,visibility,killed_writer,agent")
    args = ap.parse_args()
    Path(args.a).mkdir(parents=True, exist_ok=True)
    bench = Bench(args)
    if args.out and Path(args.out).exists():
        bench.r.update(json.loads(Path(args.out).read_text()))
    for phase in args.phases.split(","):
        if phase == "cold_b":
            if args.b_preexisting:
                bench.cold_b(args.b_preexisting)
            elif args.b and bench.r.get("place_472", {}).get("b_all_verified_ms"):
                if args.b_restart:
                    subprocess.run(args.b_restart, shell=True, check=True)
                bench.cold_b()
            continue
        try:
            getattr(bench, phase)()
        except Exception as e:  # record and keep going; a failure is a result
            bench.log(phase + "_error", repr(e)[:500])


if __name__ == "__main__":
    main()
