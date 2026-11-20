"""Print the LintDrive vs FlashDrive scorecard from parity.py results.

    python3 bench/scorecard.py FLASHDRIVE.json FLASHDRIVE_COLD.json NAME=LINTDRIVE.json [NAME=...]

A tie is within 10% or within 2 ms. Missing values print as "not measured".
"""

import json
import sys

ROWS = [
    # label, path, unit, scale
    ("Copy 472 files, writer acknowledges", "place_472.ack_ms", "s", 1e-3),
    ("Copy 472 files, all verified on second client", "place_472.b_all_verified_ms", "s", 1e-3),
    ("Warm walk (scandir), median", "warm_a.walk_scandir.median", "ms", 1),
    ("Warm recursive listing with stat, median", "warm_a.recursive_listing_stat.median", "ms", 1),
    ("Warm recursive listing with stat, p95", "warm_a.recursive_listing_stat.p95", "ms", 1),
    ("Warm search, 224 files (Python), median", "warm_a.search_python_224.median", "ms", 1),
    ("Warm search, rg, median", "warm_a.search_rg.median", "ms", 1),
    ("First small read after writing, median", "warm_a.small_read_first_after_write.median", "ms", 1),
    ("Repeat small read, median", "warm_a.small_read_repeat.median", "ms", 1),
    ("Second client: first recursive listing, per file", "cold.first_listing_per_file_ms", "ms/file", 1),
    ("Second client: first small read, median", "cold.first_small_read.median", "ms", 1),
    ("Second client: first search, per file searched", "cold.first_search_per_file_ms", "ms/file", 1),
    ("Second client: warm search, median, per file searched", "cold.warm_search_per_file_ms", "ms/file", 1),
    ("Rename, median", "rename.a.median", "ms", 1),
    ("Rename, p95", "rename.a.p95", "ms", 1),
    ("Rename visible on second client, median", "rename.b_visible_ms.median", "ms", 1),
    ("Write and fsync 161 MB, median", "big_161mb.median.write_fsync_ms", "s", 1e-3),
    ("161 MB readable on second client (from write start)", "big_161mb.median.b_size_visible_ms", "s", 1e-3),
    ("161 MB first read + checksum, second client", "big_161mb.median.b_first_read_sha_ms", "s", 1e-3),
    ("161 MB repeat read + checksum, writer", "big_161mb.median.a_repeat_read_sha_ms", "s", 1e-3),
    ("Parallel 1 MiB writes, 1 worker (MB/s, higher wins)", "parallel_1mib.1.median_mb_s", "MB/s", -1),
    ("Parallel 1 MiB writes, 4 workers (MB/s)", "parallel_1mib.4.median_mb_s", "MB/s", -1),
    ("Parallel 1 MiB writes, 16 workers (MB/s)", "parallel_1mib.16.median_mb_s", "MB/s", -1),
    ("New file visible on second client, median", "visibility.new_file_ms.median", "ms", 1),
    ("Edit visible on second client, median", "visibility.edit_ms.median", "ms", 1),
    ("Killed writer: resume and verify 8 MiB, median", "killed_writer.median_resume_ms", "ms", 1),
    ("Agent: git clone (flask, 236 files)", "agent.git_clone_ms", "s", 1e-3),
    ("Agent: git status, median", "agent.git_status.median", "ms", 1),
    ("Agent: rg over repo, median", "agent.rg_repo.median", "ms", 1),
    ("Agent: editor save (tmp+fsync+rename), median", "agent.edit_save.median", "ms", 1),
    ("Agent: edit visible on second client, median", "agent.edit_b_visible.median", "ms", 1),
    ("Agent: write 500 build files, acknowledged", "agent.build_500_files_ack_ms", "s", 1e-3),
    ("Agent: 500 build files on second client", "agent.build_b_visible_ms", "s", 1e-3),
    ("Agent: delete 500 build files", "agent.rm_500_files_ms", "ms", 1),
]


def get(d, path):
    for k in path.split("."):
        if not isinstance(d, dict) or k not in d:
            return None
        d = d[k]
    return d if isinstance(d, (int, float)) and not isinstance(d, bool) else None


def verdict(ld, fd, unit, higher_wins):
    if ld is None or fd is None:
        return "not compared"
    if higher_wins:
        ld, fd = -ld, -fd
    diff = abs(ld - fd)
    if diff <= 0.10 * max(abs(ld), abs(fd)) or (unit in ("ms", "s") and diff <= 2):
        return "tie"
    ratio = max(abs(ld), abs(fd)) / max(min(abs(ld), abs(fd)), 1e-9)
    return ("win" if ld < fd else "lose") + f" ({ratio:.1f}x)"


def fmt(v, unit, scale):
    if v is None:
        return "not measured"
    v = v * abs(scale) if scale > 0 else v
    if unit.startswith("ms"):
        return (f"{v:,.3f} " if v < 1 else f"{v:,.1f} ") + unit
    return f"{v:,.2f} {unit}"


def load(path, cold=None):
    d = json.load(open(path))
    d["cold"] = d.get("cold_b") or (json.load(open(cold)).get("cold_b_preexisting", {}) if cold else {})
    c = d["cold"]
    # FlashDrive's cold tree has fewer files than LintDrive's, so compare per file.
    if c.get("text_files"):
        if c.get("first_search_ms"):
            c["first_search_per_file_ms"] = c["first_search_ms"] / c["text_files"]
        if c.get("warm_search"):
            c["warm_search_per_file_ms"] = c["warm_search"]["median"] / c["text_files"]
    if c.get("files") and c.get("first_recursive_listing_ms"):
        c["first_listing_per_file_ms"] = c["first_recursive_listing_ms"] / c["files"]
    return d


def main():
    fd = load(sys.argv[1], sys.argv[2])
    lds = [(a.split("=", 1)[0], load(a.split("=", 1)[1])) for a in sys.argv[3:]]
    head = "| Workload | " + " | ".join(n for n, _ in lds) + " | FlashDrive | " + " | ".join("vs FlashDrive" if len(lds) == 1 else n + " vs FlashDrive" for n, _ in lds) + " |"
    print(head)
    print("| --- |" + " ---: |" * (len(lds) + 1) + " --- |" * len(lds))
    tally = {n: {} for n, _ in lds}
    for label, path, unit, scale in ROWS:
        b = get(fd, path)
        vals = [get(d, path) for _, d in lds]
        verdicts = [verdict(a, b, unit, scale < 0) for a in vals]
        for (n, _), v in zip(lds, verdicts):
            k = v.split(" ")[0] if v != "not compared" else v
            tally[n][k] = tally[n].get(k, 0) + 1
        print(f"| {label} | " + " | ".join(fmt(a, unit, scale) for a in vals) + f" | {fmt(b, unit, scale)} | " + " | ".join(verdicts) + " |")
    for n, t in tally.items():
        print(f"\n{n}: " + ", ".join(f"{k} {v}" for k, v in sorted(t.items())))


if __name__ == "__main__":
    main()
