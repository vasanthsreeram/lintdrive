#!/usr/bin/env python3
"""Benchmark JuiceFS mounts (Postgres+R2 vs Cloudflare D1+R2) across regions.

Reuses the exact repository fixture and measurement methodology from
docs/storage-benchmark.md:
  - Raw metadata microbenchmarks (stat, listdir, create+unlink, rename)
  - 472-file repository copy (with fsync) and verification on an independent mount
  - Cold and warm walks (original rglob + scandir d_type) and 224-file text search
  - Small file read/write and cross-mount visibility
  - 161 MB model write, cold read, and warm repeat read with SHA-256 verification
  - D1 replica/primary telemetry via JFS_D1_STATS_FILE when using juicefs-d1

Never prints credentials, tokens, or META_PASSWORD.
"""

import argparse
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time
from time import perf_counter, sleep
from uuid import uuid4


MODEL = Path("models/mmproj-LFM3-Audio-2B-Q4_0.gguf")
TEXT = {".md", ".py", ".swift", ".ts", ".tsx"}
EXCLUDED = {
    ".git", ".env", ".ds_store", "thumbs.db", "desktop.ini",
    "node_modules", ".npm", ".pnpm-store", ".yarn", ".bun", "bower_components",
    "__pycache__", ".venv", "venv", ".tox", ".nox", ".pytest_cache",
    ".mypy_cache", ".ruff_cache", "target", ".gradle", ".dart_tool",
    ".pub-cache", ".build", ".next", ".nuxt", ".svelte-kit", ".turbo",
    ".parcel-cache", ".vite", ".nyc_output",
}
CACHED_FLAGS = ["--open-cache=1s", "--readdir-cache", "--skip-dir-mtime=0s"]
PROFILES = {
    "standard": {"writer": [], "reader": []},
    "cached": {"writer": CACHED_FLAGS, "reader": CACHED_FLAGS},
    "cached_writeback": {"writer": CACHED_FLAGS + ["--writeback"], "reader": CACHED_FLAGS},
}


def note(metric, value):
    print(json.dumps({"metric": metric, "value": value}), flush=True)


def include(name):
    return name.casefold() not in EXCLUDED and not name.startswith("._")


def original_walk(root):
    rows = []
    for entry in root.rglob("*"):
        relative = entry.relative_to(root)
        if all(map(include, relative.parts)) and entry.is_file() and not entry.is_symlink():
            rows.append(relative)
    return sorted(rows)


def scandir_walk(root):
    pending = [Path()]
    rows = []
    while pending:
        parent = pending.pop()
        with os.scandir(root / parent) as entries:
            for entry in entries:
                if not include(entry.name):
                    continue
                if entry.is_dir(follow_symlinks=False):
                    pending.append(parent / entry.name)
                elif entry.is_file(follow_symlinks=False):
                    rows.append(parent / entry.name)
    return sorted(rows)


def summary_ms(samples_sec):
    ordered = sorted(samples_sec)
    if not ordered:
        return {"samples": 0}
    res = {
        "samples": len(ordered),
        "median_ms": round(statistics.median(ordered) * 1000, 3),
        "min_ms": round(ordered[0] * 1000, 3),
        "max_ms": round(ordered[-1] * 1000, 3),
    }
    if len(ordered) >= 20:
        res["p95_ms"] = round(ordered[math.ceil(0.95 * len(ordered)) - 1] * 1000, 3)
    return res


def timed(fn):
    start = perf_counter()
    value = fn()
    return perf_counter() - start, value


def sha256_file(path):
    digest = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def run_cmd(stage, argv, env, timeout=180):
    proc = subprocess.run(
        argv,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        env=env,
        timeout=timeout,
        text=True,
    )
    if proc.returncode != 0:
        # Redact anything that looks like a secret/token before reporting.
        clues = sorted(set(re.findall(
            r"permission denied|access denied|unknown flag|invalid option|already exists|"
            r"connection refused|not supported|no such file|failed to mount|not empty|"
            r"operation not permitted|unauthorized|conflict|timeout|fusermount|HTTP [45]\d\d",
            proc.stdout,
            re.I,
        )))
        tail = [ln[-200:] for ln in proc.stdout.splitlines()[-4:] if "bearer" not in ln.lower()]
        raise RuntimeError(f"{stage} failed (exit {proc.returncode}): {'; '.join(clues)} | {' / '.join(tail)}")
    return proc.stdout


def meta_ops_bench(writer, reader, samples=30):
    """Measure individual metadata operations (stat, listdir, create, rename, unlink, small 4 KiB R/W)."""
    wdir = writer / "meta-ops"
    rdir = reader / "meta-ops"
    wdir.mkdir()
    seed = wdir / "seed.bin"
    payload = os.urandom(4096)
    with seed.open("xb") as f:
        f.write(payload)
        f.flush()
        os.fsync(f.fileno())

    # Wait until reader observes seed.bin
    deadline = perf_counter() + 30
    while not (rdir / "seed.bin").exists():
        if perf_counter() > deadline:
            raise TimeoutError("reader did not observe seed.bin")
        sleep(0.02)

    stat_times = []
    listdir_times = []
    small_read_times = []
    for _ in range(samples):
        dt, _ = timed(lambda: (rdir / "seed.bin").stat())
        stat_times.append(dt)
        dt, _ = timed(lambda: os.listdir(rdir))
        listdir_times.append(dt)
        dt, data = timed(lambda: (rdir / "seed.bin").read_bytes())
        if data != payload:
            raise RuntimeError("small read content mismatch")
        small_read_times.append(dt)

    create_times = []
    rename_times = []
    unlink_times = []
    small_write_times = []
    for i in range(samples):
        src = wdir / f"op-{i:03d}.tmp"
        dst = wdir / f"op-{i:03d}.done"
        dt, _ = timed(lambda: src.open("xb").close())
        create_times.append(dt)
        dt, _ = timed(lambda: src.rename(dst))
        rename_times.append(dt)
        dt, _ = timed(lambda: dst.unlink())
        unlink_times.append(dt)

        wf = wdir / f"rw-{i:03d}.bin"
        def write_4k():
            with wf.open("xb") as f:
                f.write(payload)
                f.flush()
                os.fsync(f.fileno())
        dt, _ = timed(write_4k)
        small_write_times.append(dt)
        wf.unlink()

    return {
        "stat": summary_ms(stat_times),
        "listdir": summary_ms(listdir_times),
        "small_4k_read": summary_ms(small_read_times),
        "small_4k_write_fsync": summary_ms(small_write_times),
        "create_empty": summary_ms(create_times),
        "rename": summary_ms(rename_times),
        "unlink": summary_ms(unlink_times),
    }


def copy_tree(corpus, files, target, fsync=True):
    start = perf_counter()
    for rel in files:
        dest = target / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        data = (corpus / rel).read_bytes()
        with dest.open("xb") as f:
            f.write(data)
            if fsync:
                f.flush()
                os.fsync(f.fileno())
    return perf_counter() - start


def wait_verified(files, hashes, target, start, timeout=900):
    remaining = list(files)
    while remaining:
        if perf_counter() - start > timeout:
            return None
        pending = []
        for rel in remaining:
            try:
                if hashlib.sha256((target / rel).read_bytes()).hexdigest() != hashes[rel]:
                    pending.append(rel)
            except OSError:
                pending.append(rel)
        remaining = pending
        if remaining:
            sleep(0.05)
    return perf_counter() - start


def scan_tree(root, files, text_files, expected_hits, rounds=30):
    def search():
        return sum(b"chess" in (root / p).read_bytes().lower() for p in text_files)

    ops = {
        "original_walk": (lambda: original_walk(root), files),
        "scandir_walk": (lambda: scandir_walk(root), files),
        "search": (search, expected_hits),
    }

    def run_op(name):
        fn, expected = ops[name]
        dt, val = timed(fn)
        if val != expected:
            raise RuntimeError(f"{name} mismatch")
        return dt

    cold = {
        "cold_original_walk_ms": round(run_op("original_walk") * 1000, 3),
        "cold_scandir_walk_ms": round(run_op("scandir_walk") * 1000, 3),
        "cold_search_ms": round(run_op("search") * 1000, 3),
    }
    warm = {name: [] for name in ops}
    for _ in range(rounds):
        for name in ops:
            warm[name].append(run_op(name))
    return {**cold, "warm": {name: summary_ms(vals) for name, vals in warm.items()}}


def visibility_test(writer, reader, rounds=10, timeout=30):
    listed_vals, open_vals, edit_vals = [], [], []
    timeouts = 0
    for i in range(rounds):
        name = f"vis-{i:02d}.txt"
        os.listdir(reader)  # warm listing
        (writer / name).write_bytes(b"before")
        start = perf_counter()
        opened = None
        listed = None
        while listed is None and perf_counter() - start < timeout:
            if opened is None:
                try:
                    if (reader / name).read_bytes() == b"before":
                        opened = perf_counter() - start
                except OSError:
                    pass
            if name in os.listdir(reader):
                listed = perf_counter() - start
            else:
                sleep(0.01)
        if listed is None:
            timeouts += 1
        else:
            listed_vals.append(listed)
        if opened is not None:
            open_vals.append(opened)
        (writer / name).write_bytes(b"after!")
        start = perf_counter()
        while perf_counter() - start < timeout:
            try:
                if (reader / name).read_bytes() == b"after!":
                    edit_vals.append(perf_counter() - start)
                    break
            except OSError:
                pass
            sleep(0.01)
    return {
        "listing": summary_ms(listed_vals),
        "open_by_name": summary_ms(open_vals),
        "edit": summary_ms(edit_vals),
        "listing_timeouts": timeouts,
    }


def large_file_test(corpus, writer, reader, rounds=3):
    source = corpus / MODEL
    data = source.read_bytes()
    expected = hashlib.sha256(data).hexdigest()
    samples = []
    for i in range(rounds):
        name = f"model-{i}.gguf"
        start = perf_counter()
        with (writer / name).open("xb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        write_s = perf_counter() - start
        first_s = None
        readable_s = None
        while perf_counter() - start < 600:
            try:
                dt, digest = timed(lambda: sha256_file(reader / name))
                if digest == expected:
                    first_s = dt
                    readable_s = perf_counter() - start
                    break
            except OSError:
                pass
            sleep(0.05)
        repeat_s, digest = timed(lambda: sha256_file(reader / name))
        samples.append({
            "write_fsync_s": round(write_s, 3),
            "other_mount_verified_s": None if readable_s is None else round(readable_s, 3),
            "first_read_sha_s": None if first_s is None else round(first_s, 3),
            "repeat_read_sha_s": round(repeat_s, 3),
            "match": digest == expected,
        })
    return {
        "bytes": len(data),
        "samples": samples,
        "median_write_fsync_s": round(statistics.median(r["write_fsync_s"] for r in samples), 3),
        "median_first_read_s": round(statistics.median(r["first_read_sha_s"] for r in samples if r["first_read_sha_s"] is not None), 3),
        "median_repeat_read_s": round(statistics.median(r["repeat_read_sha_s"] for r in samples), 3),
    }


NOCACHE_FLAGS = ["--attr-cache=0", "--entry-cache=0", "--dir-entry-cache=0", "--open-cache=0"]


def read_stats(path):
    try:
        d = json.loads(Path(path).read_text())
        return d.get("reads", 0) + d.get("writes", 0)
    except (OSError, ValueError):
        return None


def probe_ops(writer, reader, w_stats, r_stats, corpus, files, repo, n, rt_samples, workloads, reads_only=False,
              writes_only=False):
    """Per-operation latency (median/p95) plus D1 requests per op, in the op definitions of
    bench/eu-probe.py (branch meta-rpc) so results line up with the Postgres/meta-serve runs.
    Read ops run on `reader` (all FUSE/JuiceFS caches off); write ops on `writer` (LintDrive
    cached profile, durable: no --writeback)."""
    tag = uuid4().hex[:8]
    wd = writer / f"probe-{tag}"
    rd = reader / f"probe-{tag}"
    wd.mkdir()
    blob = os.urandom(4096)
    mib = os.urandom(1 << 20)
    lst = wd / "list"
    lst.mkdir()
    for i in range(100):
        (lst / f"s{i:03d}").write_bytes(blob)
    deadline = perf_counter() + 60
    while not (rd / "list" / "s099").exists():
        if perf_counter() > deadline:
            raise TimeoutError("reader did not see the probe directory")
        sleep(0.05)

    def fsync_write(path, body):
        with open(path, "wb") as f:
            f.write(body)
            f.flush()
            os.fsync(f.fileno())

    def measure(fn, count):
        times = []
        for i in range(count):
            t0 = perf_counter()
            fn(i)
            times.append(perf_counter() - t0)
        return summary_ms(times)

    def round_trips(fn, stats_file, base):
        rts = []
        for j in range(rt_samples):
            sleep(0.35)
            before = read_stats(stats_file)
            fn(base + j)
            sleep(0.35)
            after = read_stats(stats_file)
            if before is not None and after is not None:
                rts.append(after - before)
        return sorted(rts)

    out = {"ops": {}}
    reads_done = writes_only
    dfd = None if reads_done else os.open(rd / "list", os.O_RDONLY)
    ffd = None if reads_done else os.open(rd / "list" / "s000", os.O_RDONLY)
    try:
        reads = {
            "getattr": lambda i: os.fstat(ffd),
            "lookup": lambda i: os.stat(f"s{i % 100:03d}", dir_fd=dfd),
            "readdir_100": lambda i: os.listdir(rd / "list"),
        }
        for name, fn in ([] if reads_done else reads.items()):
            fn(0)
            out["ops"][name] = measure(fn, n)
            out["ops"][name]["d1_requests"] = round_trips(fn, r_stats, 0)
    finally:
        for fd in (ffd, dfd):
            if fd is not None:
                os.close(fd)

    out["reader_hits_after_reads"] = json.loads(Path(r_stats).read_text()) if Path(r_stats).is_file() else None
    if reads_only:
        shutil.rmtree(wd)
        return out

    (wd / "e.py").write_bytes(blob)

    def save(i):
        fsync_write(wd / "e.py.swp", blob + b"%d" % i)
        os.rename(wd / "e.py.swp", wd / "e.py")

    writes = [
        ("create_close_4k", lambda i: (wd / f"c{i}").write_bytes(blob)),
        ("write_1mib_fsync", lambda i: fsync_write(wd / f"m{i}", mib)),
        ("rename", lambda i: os.rename(wd / f"c{i}", wd / f"r{i}")),
        ("editor_save", save),
        ("mkdir", lambda i: (wd / f"dir{i}").mkdir()),
        ("unlink", lambda i: os.unlink(wd / f"r{i}")),
    ]
    for name, fn in writes:
        out["ops"][name] = measure(fn, n)
        out["ops"][name]["d1_requests"] = round_trips(fn, w_stats, n)

    note("progress", {"stage": "ops", "ops": out["ops"]})
    if "copy" in workloads:
        t0 = perf_counter()
        copy_tree(corpus, files, wd / "tree", fsync=True)
        out["copy_472_fsync_s"] = round(perf_counter() - t0, 3)
        note("progress", {"stage": "copy", "s": out["copy_472_fsync_s"]})
    try:
        git_workload(out, wd, repo, workloads)
    except (subprocess.CalledProcessError, OSError) as err:
        out["git_error"] = str(err)[:300]
    if os.environ.get("PROBE_RMTREE") != "1":
        return out  # opt-in: the volume is destroyed afterwards, so the slow per-file delete is optional
    t0 = perf_counter()
    shutil.rmtree(wd)
    out["rmtree_s"] = round(perf_counter() - t0, 3)
    return out


def git_workload(out, wd, repo, workloads):
    if "git" in workloads and repo:
        t0 = perf_counter()
        subprocess.run(["git", "clone", "-q", "--no-hardlinks", str(repo), str(wd / "repo")], check=True)
        out["git_clone_s"] = round(perf_counter() - t0, 3)
        out["repo_files"] = sum(len(f) for root, _, f in os.walk(wd / "repo") if ".git" not in Path(root).parts)
        st = ["git", "-C", str(wd / "repo"), "status", "--porcelain"]
        subprocess.run(st, capture_output=True, check=True)
        gs = []
        for _ in range(5):
            t0 = perf_counter()
            subprocess.run(st, capture_output=True, check=True)
            gs.append(perf_counter() - t0)
        out["git_status"] = summary_ms(gs)
        note("progress", {"stage": "git", "clone_s": out["git_clone_s"]})


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--juicefs-bin", required=True, help="Path to juicefs / juicefs-d1 binary")
    parser.add_argument("--meta", required=True, help="Credential-free JuiceFS metadata URI")
    parser.add_argument("--corpus", type=Path, required=True, help="Path to benchmark corpus directory")
    parser.add_argument("--label", required=True, help="Run label (e.g. sg01-d1-apac-auto)")
    parser.add_argument("--profiles", default="standard,cached", help="Comma-separated profiles: standard,cached,cached_writeback")
    parser.add_argument("--meta-samples", type=int, default=30)
    parser.add_argument("--walk-rounds", type=int, default=30)
    parser.add_argument("--large-rounds", type=int, default=3)
    parser.add_argument("--skip-large", action="store_true")
    parser.add_argument("--skip-copy", action="store_true", help="Read-only benchmark against an existing --tree-subdir")
    parser.add_argument("--tree-subdir", default="", help="Existing subdir inside mount for read-only cross-region testing")
    parser.add_argument("--mode", choices=["full", "probe"], default="full",
                        help="probe: per-op latency and D1 requests per op (eu-probe op definitions)")
    parser.add_argument("--repo", type=Path, help="probe: local git repository to clone (e.g. flask.git)")
    parser.add_argument("--workloads", default="copy,git", help="probe: comma-separated subset of copy,git ('' for none)")
    parser.add_argument("--rt-samples", type=int, default=3, help="probe: samples used to count D1 requests per op")
    parser.add_argument("--out", type=Path, help="probe: write the result JSON here")
    parser.add_argument("--reader-meta", help="probe: metadata URI for the reader mount (default --meta)")
    parser.add_argument("--reads-only", action="store_true", help="probe: skip write ops and workloads")
    parser.add_argument("--single-mount", action="store_true",
                        help="probe: one mount at a time (read ops on an uncached mount, then write ops on a cached "
                             "mount) for metadata engines that allow one client connection")
    parser.add_argument("--stats-file", type=Path,
                        help="probe: external round-trip counter file (e.g. pg-wire-counter.py) for every mount")
    args = parser.parse_args()

    profiles = [p.strip() for p in args.profiles.split(",") if p.strip() in PROFILES]
    if not profiles:
        parser.error("No valid profiles selected.")

    everything = scandir_walk(args.corpus)
    files = [p for p in everything if p != MODEL]
    text_files = [p for p in files if p.suffix in TEXT]
    hashes = {p: hashlib.sha256((args.corpus / p).read_bytes()).hexdigest() for p in files}
    expected_hits = sum(b"chess" in (args.corpus / p).read_bytes().lower() for p in text_files)

    env = dict(os.environ)
    workdir = Path(tempfile.mkdtemp(prefix="lintdrive-cf-bench-"))
    mounts = []

    def mount_one(tag, extra_flags, meta=None):
        mp = workdir / f"mnt-{tag}"
        cache_dir = workdir / f"cache-{tag}"
        stats_file = workdir / f"stats-{tag}.json"
        mp.mkdir(parents=True)
        m_env = dict(env, JFS_D1_STATS_FILE=str(stats_file))
        if args.stats_file:
            stats_file = args.stats_file
        run_cmd(
            f"mount {tag}",
            [
                args.juicefs_bin, "mount",
                "--background",
                "--backup-meta", "0",
                "--no-usage-report",
                "--cache-dir", str(cache_dir),
                "--cache-size", "1024",
                "--log", "/dev/null",
                *extra_flags,
                meta or args.meta,
                str(mp),
            ],
            m_env,
        )
        if not mp.is_mount():
            raise RuntimeError(f"mount {tag} was not registered")
        mounts.append((mp, stats_file))
        return mp, stats_file

    def unmount_one(mp, stats_file):
        subprocess.run(
            [args.juicefs_bin, "umount", str(mp)],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=600,
        )
        mounts[:] = [(p, s) for p, s in mounts if p != mp]
        if args.stats_file:
            return json.loads(stats_file.read_text()) if stats_file.is_file() else None
        deadline = perf_counter() + 5.0
        while not stats_file.is_file() and perf_counter() < deadline:
            sleep(0.05)
        if stats_file.is_file():
            try:
                return json.loads(stats_file.read_text())
            except Exception:
                return None
        return None

    note("run", {
        "label": args.label,
        "host": socket.gethostname(),
        "files": len(files),
        "bytes": sum((args.corpus / p).stat().st_size for p in files),
        "search_files": len(text_files),
        "search_hits": expected_hits,
        "profiles": profiles,
    })

    if args.mode == "probe" and args.single_mount:
        try:
            workloads = {w for w in args.workloads.split(",") if w}
            reader, r_stats = mount_one("probe-reader", NOCACHE_FLAGS, args.reader_meta)
            res = probe_ops(reader, reader, r_stats, r_stats, args.corpus, files, args.repo,
                            args.meta_samples, args.rt_samples, workloads, reads_only=True)
            res["reader_d1_stats"] = unmount_one(reader, r_stats)
            if not args.reads_only:
                sleep(float(os.environ.get("SINGLE_MOUNT_SETTLE_S", "10")))
                writer, w_stats = mount_one("probe-writer", CACHED_FLAGS)
                wres = probe_ops(writer, writer, w_stats, w_stats, args.corpus, files, args.repo,
                                 args.meta_samples, args.rt_samples, workloads, writes_only=True)
                res["ops"].update(wres.pop("ops"))
                res.update(wres)
                res["writer_d1_stats"] = unmount_one(writer, w_stats)
            res["label"] = args.label
            res["single_mount"] = True
            note("probe_result", res)
            if args.out:
                args.out.write_text(json.dumps(res, indent=1))
        finally:
            for mp, sf in reversed(list(mounts)):
                unmount_one(mp, sf)
            shutil.rmtree(workdir, ignore_errors=True)
        note("finished", {"label": args.label})
        return

    if args.mode == "probe":
        try:
            writer, w_stats = mount_one("probe-writer", CACHED_FLAGS)
            reader, r_stats = mount_one("probe-reader", NOCACHE_FLAGS, args.reader_meta)
            workloads = {w for w in args.workloads.split(",") if w}
            res = probe_ops(writer, reader, w_stats, r_stats, args.corpus, files, args.repo,
                            args.meta_samples, args.rt_samples, workloads, args.reads_only)
            res["label"] = args.label
            res["reader_d1_stats"] = unmount_one(reader, r_stats)
            res["writer_d1_stats"] = unmount_one(writer, w_stats)
            note("probe_result", res)
            if args.out:
                args.out.write_text(json.dumps(res, indent=1))
        finally:
            for mp, sf in reversed(list(mounts)):
                unmount_one(mp, sf)
            shutil.rmtree(workdir, ignore_errors=True)
        note("finished", {"label": args.label})
        return

    trial_root_name = f"bench-{uuid4().hex[:8]}"
    try:
        for profile in profiles:
            flags = PROFILES[profile]
            writer, w_stats = mount_one(f"{profile}-writer", flags["writer"])
            reader, r_stats = mount_one(f"{profile}-reader", flags["reader"])

            work_w = writer / f"{trial_root_name}-{profile}"
            work_r = reader / f"{trial_root_name}-{profile}"
            work_w.mkdir()

            res = {"profile": profile}
            res["meta_ops"] = meta_ops_bench(work_w, work_r, samples=args.meta_samples)
            note("progress", {"label": args.label, "profile": profile, "stage": "meta_ops"})

            if not args.skip_copy:
                t0 = perf_counter()
                res["copy_472_fsync_s"] = round(copy_tree(args.corpus, files, work_w / "tree", fsync=True), 3)
                verified = wait_verified(files, hashes, work_r / "tree", t0)
                res["copy_472_verified_other_mount_s"] = None if verified is None else round(verified, 3)
                note("progress", {"label": args.label, "profile": profile, "stage": "copy", "copy_s": res["copy_472_fsync_s"]})

                # Remount fresh reader with empty cache for cold walk/search
                res["reader_pre_stats"] = unmount_one(reader, r_stats)
                shutil.rmtree(workdir / f"cache-{profile}-reader", ignore_errors=True)
                shutil.rmtree(workdir / f"mnt-{profile}-reader", ignore_errors=True)
                reader, r_stats = mount_one(f"{profile}-reader", flags["reader"])
                work_r = reader / f"{trial_root_name}-{profile}"

                res["fresh_reader_scan"] = scan_tree(work_r / "tree", files, text_files, expected_hits, rounds=args.walk_rounds)
                res["writer_scan"] = scan_tree(work_w / "tree", files, text_files, expected_hits, rounds=args.walk_rounds)
                note("progress", {"label": args.label, "profile": profile, "stage": "scan"})
            elif args.tree_subdir:
                res["fresh_reader_scan"] = scan_tree(reader / args.tree_subdir, files, text_files, expected_hits, rounds=args.walk_rounds)

            (work_w / "vis").mkdir()
            sleep(1.5)
            res["visibility"] = visibility_test(work_w / "vis", work_r / "vis")

            if not args.skip_large and (args.corpus / MODEL).is_file():
                (work_w / "large").mkdir()
                sleep(1.0)
                res["large_file"] = large_file_test(args.corpus, work_w / "large", work_r / "large", rounds=args.large_rounds)

            shutil.rmtree(work_w, ignore_errors=True)
            res["reader_d1_stats"] = unmount_one(reader, r_stats)
            res["writer_d1_stats"] = unmount_one(writer, w_stats)
            note("profile_result", res)
    finally:
        for mp, sf in reversed(list(mounts)):
            unmount_one(mp, sf)
        shutil.rmtree(workdir, ignore_errors=True)

    note("finished", {"label": args.label})


if __name__ == "__main__":
    main()
