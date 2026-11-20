"""Offline and reconnect behaviour of a mounted drive.

    python3 bench/offline.py MOUNT_DIR "CMD TO GO OFFLINE" "CMD TO RECONNECT"

Warms a small file, cuts the network with the given command, then tries a
cached read, a listing, a new write and a stat in child processes with a
10-second limit each. Reconnects and measures how long until a write and
read-back succeed again. The mount must be a hard NFS mount, so an operation
that cannot reach the server waits rather than fails.
"""

import json
import os
import subprocess
import sys
import time

root, offline, online = sys.argv[1], sys.argv[2], sys.argv[3]
os.makedirs(root, exist_ok=True)
warm = os.path.join(root, "warm.txt")
with open(warm, "wb") as f:
    f.write(b"cached before going offline\n")
    os.fsync(f.fileno())
open(warm, "rb").read()


def attempt(code, limit=10):
    t = time.time()
    p = subprocess.Popen([sys.executable, "-c", code, root])
    try:
        p.wait(limit)
        return {"ok": p.returncode == 0, "s": round(time.time() - t, 3)}
    except subprocess.TimeoutExpired:
        # The child may stay blocked in the kernel until the server returns.
        return {"ok": False, "s": None, "note": f"no answer within {limit} s"}


ops = {
    "cached_read": "import sys;assert open(sys.argv[1]+'/warm.txt','rb').read().startswith(b'cached')",
    "listing": "import os,sys;os.listdir(sys.argv[1])",
    "stat": "import os,sys;os.stat(sys.argv[1]+'/warm.txt')",
    "new_write_fsync": "import os,sys;f=open(sys.argv[1]+'/offline-new.txt','wb');f.write(b'x');os.fsync(f.fileno())",
}
out = {}
subprocess.run(offline, shell=True, check=True)
time.sleep(1)
for name, code in ops.items():
    out[name] = attempt(code)
    print(name, out[name], flush=True)
t = time.time()
subprocess.run(online, shell=True, check=True)
probe = "import os,sys;p=sys.argv[1]+'/reconnect.txt';f=open(p,'wb');f.write(b'back');os.fsync(f.fileno());f.close();assert open(p,'rb').read()==b'back'"
while time.time() - t < 120:
    r = attempt(probe, 30)
    if r["ok"]:
        break
out["reconnect_write_readback_s"] = round(time.time() - t, 3)
out["offline_new_file_after_reconnect"] = os.path.exists(os.path.join(root, "offline-new.txt"))
print(json.dumps(out, indent=1))
