"""Print one column per results file, for comparing LintDrive builds and settings.

    python3 bench/profiles.py NAME=FILE [NAME=FILE ...]
"""

import json
import sys

from scorecard import ROWS, fmt, get

cols = []
for arg in sys.argv[1:]:
    name, path = arg.split("=", 1)
    d = json.load(open(path))
    d["cold"] = d.get("cold_b") or d.get("cold_b_preexisting") or {}
    c = d["cold"]
    if c.get("first_search_ms") and c.get("text_files"):
        c["first_search_per_file_ms"] = c["first_search_ms"] / c["text_files"]
    cols.append((name, d))
print("| Workload | " + " | ".join(n for n, _ in cols) + " |")
print("| --- |" + " ---: |" * len(cols))
for label, path, unit, scale in ROWS:
    print(f"| {label} | " + " | ".join(fmt(get(d, path), unit, scale) for _, d in cols) + " |")
