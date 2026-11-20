"""Print the LintDrive vs FlashDrive scorecard from parity.py results.

    python3 bench/scorecard.py LINTDRIVE.json FLASHDRIVE.json [FLASHDRIVE_COLD.json]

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
    ("Second client: first recursive listing", "cold.first_recursive_listing_ms", "ms", 1),
    ("Second client: first small read, median", "cold.first_small_read.median", "ms", 1),
    ("Second client: first search, per file searched", "cold.first_search_per_file_ms", "ms", 1),
    ("Second client: warm search, median", "cold.warm_search.median", "ms", 1),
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
    if unit == "ms":
        return f"{v:,.3f} ms" if v < 1 else f"{v:,.1f} ms"
    return f"{v:,.2f} {unit}"


def main():
    ld = json.load(open(sys.argv[1]))
    fd = json.load(open(sys.argv[2]))
    ld["cold"] = ld.get("cold_b", {})
    fd["cold"] = json.load(open(sys.argv[3])).get("cold_b_preexisting", {}) if len(sys.argv) > 3 else {}
    for d in (ld, fd):
        c = d["cold"]
        if c.get("first_search_ms") and c.get("text_files"):
            c["first_search_per_file_ms"] = c["first_search_ms"] / c["text_files"]
    print("| Workload | LintDrive | FlashDrive | Result |")
    print("| --- | ---: | ---: | --- |")
    for label, path, unit, scale in ROWS:
        a, b = get(ld, path), get(fd, path)
        print(f"| {label} | {fmt(a, unit, scale)} | {fmt(b, unit, scale)} | {verdict(a, b, unit, scale < 0)} |")


if __name__ == "__main__":
    main()
