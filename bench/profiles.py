"""Print one column per results file, for comparing LintDrive builds and settings.

    python3 bench/profiles.py NAME=FILE [NAME=FILE ...]
"""

import sys

from scorecard import ROWS, fmt, get, load

cols = []
for arg in sys.argv[1:]:
    name, path = arg.split("=", 1)
    cols.append((name, load(path)))
print("| Workload | " + " | ".join(n for n, _ in cols) + " |")
print("| --- |" + " ---: |" * len(cols))
for label, path, unit, scale in ROWS:
    print(f"| {label} | " + " | ".join(fmt(get(d, path), unit, scale) for _, d in cols) + " |")
