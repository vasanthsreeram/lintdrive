#!/usr/bin/env python3
"""Summarise pg-bench-host.sh results and project hosted per-op times.

  pg-bench-summary.py RESULTS_DIR LABEL [LABEL ...] --rtt NAME=MS [--rtt NAME=MS ...] --project LABEL

Projection = local median of the projected label + median round trips x RTT.
"""

import argparse
import json
import statistics
from pathlib import Path

OPS = ["getattr", "lookup", "readdir_100", "create_close_4k", "write_1mib_fsync", "rename", "editor_save",
       "mkdir", "unlink"]


def load(results, label):
    timing = json.loads((results / f"probe-{label}.json").read_text())
    counted = json.loads((results / f"probe-{label}-rt.json").read_text())
    return timing, counted


def rts(counted, op):
    samples = counted["ops"].get(op, {}).get("d1_requests") or []
    return statistics.median(samples) if samples else None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", type=Path)
    parser.add_argument("labels", nargs="+")
    parser.add_argument("--rtt", action="append", default=[])
    parser.add_argument("--project", required=True)
    args = parser.parse_args()
    data = {label: load(args.results, label) for label in args.labels}
    rtts = [(name, float(ms)) for name, ms in (r.split("=") for r in args.rtt)]

    print("| Op | " + " | ".join(f"{l} median / p95 ms (RTs)" for l in args.labels) + " |")
    print("|---|" + "---|" * len(args.labels))
    for op in OPS:
        cells = []
        for label in args.labels:
            timing, counted = data[label]
            o = timing["ops"].get(op, {})
            cells.append(f"{o.get('median_ms', '-')} / {o.get('p95_ms', '-')} ({rts(counted, op)})")
        print(f"| {op} | " + " | ".join(cells) + " |")
    for key, name in [("copy_472_fsync_s", "copy 472 files + fsync (s)"), ("git_clone_s", "git clone flask (s)")]:
        print(f"| {name} | " + " | ".join(str(data[l][0].get(key, '-')) for l in args.labels) + " |")
    print("| git status (median ms) | " + " | ".join(
        str(data[l][0].get("git_status", {}).get("median_ms", "-")) for l in args.labels) + " |")

    timing, counted = data[args.project]
    print()
    print(f"Projection from {args.project}: local median + RTs x RTT (inferred)")
    print("| Op | RTs | " + " | ".join(f"{n} ({ms} ms RTT)" for n, ms in rtts) + " |")
    print("|---|---|" + "---|" * len(rtts))
    for op in OPS:
        local = timing["ops"].get(op, {}).get("median_ms")
        n = rts(counted, op)
        if local is None or n is None:
            continue
        print(f"| {op} | {n:g} | " + " | ".join(f"{local + n * ms:.0f}" for _, ms in rtts) + " |")
    copy = timing.get("copy_472_fsync_s")
    n = rts(counted, "write_1mib_fsync")
    if copy is not None and n is not None:
        print(f"| copy 472 files (s, 472 x fsync-create RTs) | {472 * n:g} | " +
              " | ".join(f"{copy + 472 * n * ms / 1000:.0f}" for _, ms in rtts) + " |")


if __name__ == "__main__":
    main()
