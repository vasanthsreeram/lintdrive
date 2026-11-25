#!/usr/bin/env python3
"""Loopback Postgres wire proxy that counts client round trips (Query and Sync messages) and statements.

  pg-wire-counter.py LISTEN_PORT UPSTREAM_PORT STATS_FILE

STATS_FILE is rewritten after every counted message as {"reads": round_trips, "writes": 0, ...}, the shape
cf-native-benchmark.py --stats-file expects. Binds 127.0.0.1 only. Never logs message bodies.
"""

import asyncio
import json
import os
import socket
import struct
import sys

COUNTS = {"round_trips": 0, "simple_queries": 0, "syncs": 0, "executes": 0, "parses": 0, "connections": 0}


def publish(path):
    body = dict(COUNTS, reads=COUNTS["round_trips"], writes=0)
    tmp = f"{path}.tmp"
    with open(tmp, "w") as f:
        json.dump(body, f)
    os.replace(tmp, path)


def count(kind):
    if kind == b"Q":
        COUNTS["simple_queries"] += 1
        COUNTS["round_trips"] += 1
    elif kind == b"S":
        COUNTS["syncs"] += 1
        COUNTS["round_trips"] += 1
    elif kind == b"E":
        COUNTS["executes"] += 1
    elif kind == b"P":
        COUNTS["parses"] += 1


async def client_to_server(reader, writer, stats):
    buf = bytearray()
    startup = True
    while data := await reader.read(65536):
        writer.write(data)
        buf += data
        changed = False
        while True:
            if startup:
                if len(buf) < 4:
                    break
                n = struct.unpack("!I", buf[:4])[0]
                if len(buf) < n:
                    break
                code = struct.unpack("!I", buf[4:8])[0] if n >= 8 else 0
                del buf[:n]
                if code not in (80877103, 80877104):
                    startup = False
                continue
            if len(buf) < 5:
                break
            n = struct.unpack("!I", buf[1:5])[0]
            if len(buf) < n + 1:
                break
            count(bytes(buf[:1]))
            changed = True
            del buf[:n + 1]
        if changed:
            publish(stats)
        await writer.drain()
    writer.close()


async def server_to_client(reader, writer):
    while data := await reader.read(65536):
        writer.write(data)
        await writer.drain()
    writer.close()


async def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    listen, upstream, stats = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
    publish(stats)

    async def handle(c_reader, c_writer):
        COUNTS["connections"] += 1
        publish(stats)
        try:
            s_reader, s_writer = await asyncio.open_connection("127.0.0.1", upstream)
        except OSError:
            c_writer.close()
            return
        for w in (c_writer, s_writer):
            sock = w.get_extra_info("socket")
            if sock is not None:
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        await asyncio.gather(client_to_server(c_reader, s_writer, stats), server_to_client(s_reader, c_writer),
                             return_exceptions=True)

    server = await asyncio.start_server(handle, "127.0.0.1", listen)
    async with server:
        await server.serve_forever()


if __name__ == "__main__":
    asyncio.run(main())
