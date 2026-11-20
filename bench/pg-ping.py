"""Round-trip time of a trivial PostgreSQL query and of a one-row durable
commit, from wherever the NFS server runs. No driver needed (trust auth only).

    python3 bench/pg-ping.py HOST PORT USER DB [N]
"""

import socket
import statistics
import struct
import sys
import time

host, port, user, db = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4]
n = int(sys.argv[5]) if len(sys.argv) > 5 else 50
s = socket.create_connection((host, port))
s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
params = b"user\0" + user.encode() + b"\0database\0" + db.encode() + b"\0\0"
s.sendall(struct.pack("!ii", 8 + len(params), 196608) + params)
buf = b""


def until_ready():
    global buf
    while True:
        while len(buf) >= 5:
            t, ln = buf[0:1], struct.unpack("!i", buf[1:5])[0]
            if len(buf) < 1 + ln:
                break
            msg, buf = buf[: 1 + ln], buf[1 + ln:]
            if t == b"E":
                raise SystemExit(msg[5:].replace(b"\0", b" ").decode(errors="replace"))
            if t == b"Z":
                return
        buf += s.recv(65536)


def q(sql):
    body = sql.encode() + b"\0"
    s.sendall(b"Q" + struct.pack("!i", 4 + len(body)) + body)
    until_ready()


until_ready()
q("create temp table if not exists bp_ping_tmp(v int)")
q("create table if not exists bp_ping(v int)")
for name, sql in (("select 1", "select 1"), ("insert + commit", "insert into bp_ping values (1)")):
    xs = []
    for _ in range(n):
        t0 = time.perf_counter()
        q(sql)
        xs.append((time.perf_counter() - t0) * 1000)
    xs.sort()
    print(f"{name}: median {statistics.median(xs):.2f} ms, p95 {xs[int(len(xs) * 0.95) - 1]:.2f} ms, n={n}")
q("drop table bp_ping")
