"""Compare ways of mounting one JuiceFS volume over NFS on macOS.

Run from a directory holding: lintdrive-juicefs, juicefs, rclone, a formatted
volume at meta.db, the 472-file fixture at repo/ (also copied to repo/ inside
the volume) and path-benchmark.py. See nfs/README.md.
"""

import importlib.util
import json
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path

T = Path.cwd()
FLASHDRIVE = os.environ.get("FLASHDRIVE_TREE")
NFS_OPTS = "tcp,vers=3,nolocks,locallocks,actimeo=1"
GATEWAY_ENV = dict(os.environ, MINIO_ROOT_USER="localbench", MINIO_ROOT_PASSWORD="localbench-only-123")
RCLONE_ENV = dict(os.environ, RCLONE_CONFIG_JFS_TYPE="s3", RCLONE_CONFIG_JFS_PROVIDER="Minio",
                  RCLONE_CONFIG_JFS_ENDPOINT="http://127.0.0.1:19001",
                  RCLONE_CONFIG_JFS_ACCESS_KEY_ID="localbench",
                  RCLONE_CONFIG_JFS_SECRET_ACCESS_KEY="localbench-only-123")

spec = importlib.util.spec_from_file_location("pb", T / "path-benchmark.py")
pb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(pb)
INVENTORY = pb.fixture_paths(T / "repo")
TEXT = [p for p in INVENTORY if p.suffix in pb.TEXT]
HITS = sum(b"chess" in (T / "repo" / p).read_bytes().lower() for p in TEXT)


def ms(fn):
    t = time.perf_counter_ns()
    fn()
    return (time.perf_counter_ns() - t) / 1e6


def median_ms(fn, n=30):
    fn()
    return statistics.median(ms(fn) for _ in range(n))


def search(root):
    hits = sum(b"chess" in (root / p).read_bytes().lower() for p in TEXT)
    assert hits == HITS, (hits, HITS)


def opens(root):
    for p in TEXT:
        os.close(os.open(root / p, os.O_RDONLY))


def warm(root):
    return {
        "search_ms": median_ms(lambda: search(root)),
        "open_close_ms": median_ms(lambda: opens(root)),
        "stat_ms": median_ms(lambda: [os.stat(root / p) for p in TEXT]),
        "walk_ms": median_ms(lambda: pb.scandir_walk(root)),
    }


class Server:
    def __init__(self, name, port, start):
        self.name, self.port, self.start_cmd, self.proc = name, port, start, None
        self.mnt = T / f"mnt-{port}"

    def up(self):
        self.mnt.mkdir(exist_ok=True)
        self.proc = subprocess.Popen(self.start_cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, env=RCLONE_ENV)
        for _ in range(100):
            if subprocess.run(["nc", "-z", "127.0.0.1", str(self.port)], capture_output=True).returncode == 0:
                break
            time.sleep(0.1)
        subprocess.run(["mount_nfs", "-o", f"port={self.port},mountport={self.port},{NFS_OPTS}",
                        "127.0.0.1:/", str(self.mnt)], check=True)
        return self.mnt

    def down(self):
        subprocess.run(["umount", str(self.mnt)], capture_output=True)
        if self.proc:
            self.proc.terminate()
            self.proc.wait()
        # Start the next run without rclone's on-disk VFS cache.
        subprocess.run(["rm", "-rf", str(T / f"vfs-{self.port}")])
        time.sleep(0.5)


def lintdrive(port, flush="1s"):
    return [str(T / "lintdrive-juicefs"), "nfs", "--cache-dir", str(T / f"cache-{port}"), "--open-cache=1s",
            f"--write-flush-delay={flush}", "--log", str(T / f"nfs-{port}.log"), f"sqlite3://{T}/meta.db", f"127.0.0.1:{port}"]


def rclone(port):
    return [str(T / "rclone"), "serve", "nfs", "jfs:bench", "--addr", f"127.0.0.1:{port}",
            "--vfs-cache-mode", "full", "--cache-dir", str(T / f"vfs-{port}"), "--dir-cache-time", "1s"]


def cold_and_io(server, big):
    out = {"first_search_ms": [], "first_read_100mb_ms": []}
    for _ in range(3):
        root = server.up()
        out["first_search_ms"].append(ms(lambda: search(root / "repo")))
        out["first_read_100mb_ms"].append(ms(lambda: (root / "big.bin").read_bytes()))
        server.down()
    root = server.up()
    target = root / f"copy-{server.port}"
    subprocess.run(["rm", "-rf", str(target)])

    def copy():
        subprocess.run(["cp", "-R", str(T / "repo"), str(target)], check=True)
        subprocess.run(["sync"])
    out["copy_472_files_ms"] = ms(copy)
    ok = subprocess.run(["diff", "-rq", str(T / "repo"), str(target)], capture_output=True).returncode == 0
    out["copy_verified"] = ok

    def write_big():
        with open(root / f"w-{server.port}.bin", "wb") as f:
            f.write(big)
            f.flush()
            os.fsync(f.fileno())
    out["write_100mb_ms"] = ms(write_big)
    out["write_verified"] = (root / f"w-{server.port}.bin").read_bytes() == big
    subprocess.run(["rm", "-rf", str(target), str(root / f"w-{server.port}.bin")])
    server.down()
    out["first_search_ms"] = statistics.median(out["first_search_ms"])
    out["first_read_100mb_ms"] = statistics.median(out["first_read_100mb_ms"])
    return out


def visibility(server):
    root = server.up()
    new, edit = [], []
    for i in range(8):
        name = f"vis-{server.port}-{i}.txt"
        os.listdir(root)
        Path("/tmp/vis.txt").write_text("before")
        subprocess.run([str(T / "rclone"), "copyto", "/tmp/vis.txt", f"jfs:bench/{name}"], check=True, env=RCLONE_ENV, capture_output=True)
        t = time.perf_counter()
        while name not in os.listdir(root) and time.perf_counter() - t < 60:
            time.sleep(0.05)
        new.append(time.perf_counter() - t)
        (root / name).read_text()
        Path("/tmp/vis.txt").write_text("after!")
        subprocess.run([str(T / "rclone"), "copyto", "/tmp/vis.txt", f"jfs:bench/{name}"], check=True, env=RCLONE_ENV, capture_output=True)
        t = time.perf_counter()
        while (root / name).read_text() != "after!" and time.perf_counter() - t < 60:
            time.sleep(0.05)
        edit.append(time.perf_counter() - t)
        (root / name).unlink()
    server.down()
    return {"new_file_visible_s": statistics.median(new), "edit_visible_s": statistics.median(edit)}


def main():
    gateway = subprocess.Popen([str(T / "juicefs"), "gateway", "--cache-dir", str(T / "cache-gw"), "--open-cache=1s",
                                f"sqlite3://{T}/meta.db", "127.0.0.1:19001"],
                               env=GATEWAY_ENV, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    time.sleep(3)
    big = os.urandom(100 * 1024 * 1024)
    setup = Server("setup", 19010, lintdrive(19010))
    root = setup.up()
    (root / "big.bin").write_bytes(big)
    setup.down()

    servers = [
        Server("rclone chain (gateway + rclone serve nfs)", 19002, rclone(19002)),
        Server("LintDrive NFS, flush every write", 19004, lintdrive(19004, "0")),
        Server("LintDrive NFS", 19003, lintdrive(19003)),
    ]
    results = {"Mac SSD": warm(T / "repo")}
    if FLASHDRIVE:
        results["FlashDrive (writing mount)"] = warm(Path(FLASHDRIVE))
    for s in servers:
        root = s.up()
        r = warm(root / "repo")
        s.down()
        r.update(cold_and_io(s, big))
        results[s.name] = r
        print(s.name, json.dumps(r), flush=True)
    results["LintDrive NFS"].update(visibility(servers[-1]))
    gateway.terminate()
    json.dump(results, open(T / "nfs-compare.json", "w"), indent=1)
    for k, v in results.items():
        print(f"{k:45s} " + "  ".join(f"{a} {b:.2f}" if isinstance(b, float) else f"{a} {b}" for a, b in v.items()))


if __name__ == "__main__":
    sys.exit(main())
