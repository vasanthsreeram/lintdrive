#!/usr/bin/env python3
"""Raw latency of the D1 metadata Worker, per database, from this host.

    META_PASSWORD_FILE=token python3 scripts/d1-raw-latency.py \
        --host lintdrive-d1-meta.example.workers.dev --db apac-auto --db weur-auto --n 30

For each database it times, over one kept-alive HTTPS connection:
  edge     authenticated /health (no D1 call): client <-> Cloudflare colo RTT
  commit   /v1/txn with one upsert (a single D1 batch on the primary)
  read_*   /v1/get with consistency eventual (nearest replica) and strong (primary)

Client wall time and the Worker's own D1 time (x-worker-ms) are both reported.
The token is read from META_PASSWORD_FILE and never printed.
"""

import argparse
import http.client
import json
import math
import os
import socket
import statistics
import time
import uuid


def stats(xs):
    xs = sorted(xs)
    if not xs:
        return {}
    return {
        "n": len(xs),
        "median": round(statistics.median(xs), 1),
        "p95": round(xs[max(0, math.ceil(0.95 * len(xs)) - 1)], 1),
        "min": round(xs[0], 1),
    }


class Client:
    def __init__(self, host, token):
        self.host = host
        self.token = token
        self.conn = http.client.HTTPSConnection(host, timeout=30)

    def call(self, method, path, body=None, headers=None):
        h = {"Authorization": "Bearer " + self.token, "Content-Type": "application/json"}
        h.update(headers or {})
        data = None if body is None else json.dumps(body)
        t0 = time.perf_counter()
        self.conn.request(method, path, body=data, headers=h)
        resp = self.conn.getresponse()
        raw = resp.read()
        wall = (time.perf_counter() - t0) * 1000
        if resp.status != 200:
            raise RuntimeError(f"{path}: HTTP {resp.status} {raw[:120]!r}")
        hdr = {k.lower(): v for k, v in resp.getheaders()}
        return wall, hdr


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--host", required=True)
    ap.add_argument("--db", action="append", required=True)
    ap.add_argument("--n", type=int, default=30)
    ap.add_argument("--out")
    a = ap.parse_args()
    token = open(os.environ["META_PASSWORD_FILE"]).read().strip()
    c = Client(a.host, token)
    c.call("GET", "/health")  # TLS + connection warm-up
    out = {"host": socket.gethostname(), "worker": a.host, "dbs": {}}
    edge = [c.call("GET", "/health")[0] for _ in range(a.n)]
    out["edge_rtt_ms"] = stats(edge)
    for db in a.db:
        base = f"/db/{db}"
        c.call("POST", base + "/v1/init", {}, {"X-D1-Mode": "write"})
        key = ("FFFE" + uuid.uuid4().hex.upper())  # outside every JuiceFS volume prefix
        res = {"commit": ([], []), "read_eventual": ([], []), "read_strong": ([], [])}
        meta = {}
        for i in range(a.n):
            w, h = c.call("POST", base + "/v1/txn",
                          {"observed": [], "ops": [{"op": "set", "k": key, "v": "AAAA"}]},
                          {"X-D1-Mode": "write"})
            res["commit"][0].append(w)
            res["commit"][1].append(float(h.get("x-worker-ms", "nan")))
            meta["commit"] = {"colo": h.get("x-worker-colo"), "region": h.get("x-d1-served-by-region"),
                              "primary": h.get("x-d1-served-by-primary")}
        for mode, cons in (("read_eventual", "eventual"), ("read_strong", "strong")):
            for i in range(a.n):
                w, h = c.call("POST", base + "/v1/get", {"k": key},
                              {"X-D1-Mode": "read", "X-D1-Consistency": cons})
                res[mode][0].append(w)
                res[mode][1].append(float(h.get("x-worker-ms", "nan")))
                meta[mode] = {"colo": h.get("x-worker-colo"), "region": h.get("x-d1-served-by-region"),
                              "primary": h.get("x-d1-served-by-primary")}
        c.call("POST", base + "/v1/txn", {"observed": [], "ops": [{"op": "del", "k": key}]},
               {"X-D1-Mode": "write"})
        out["dbs"][db] = {
            name: {"client_ms": stats(v[0]), "worker_d1_ms": stats(v[1]), **meta.get(name, {})}
            for name, v in res.items()
        }
    text = json.dumps(out, indent=1)
    if a.out:
        open(a.out, "w").write(text)
    print(text)


if __name__ == "__main__":
    main()
