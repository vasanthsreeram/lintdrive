"""TCP proxy that adds a fixed delay in each direction, to stand in for a
client far from the metadata server (e.g. the EU VPS talking to HQC1).

    python3 bench/latency-proxy.py LISTEN_PORT TARGET_HOST:TARGET_PORT RTT_MS

Each chunk is forwarded RTT_MS/2 after it arrives, in order, so a request and
its reply together gain RTT_MS. Bandwidth is not limited.
"""

import asyncio
import sys
import time

listen_port = int(sys.argv[1])
target_host, target_port = sys.argv[2].rsplit(":", 1)
one_way = float(sys.argv[3]) / 2000


async def pipe(reader, writer):
    queue = asyncio.Queue()

    async def recv():
        while True:
            data = await reader.read(1 << 16)
            await queue.put((time.monotonic() + one_way, data))
            if not data:
                return

    async def send():
        while True:
            due, data = await queue.get()
            wait = due - time.monotonic()
            if wait > 0:
                await asyncio.sleep(wait)
            if not data:
                writer.close()
                return
            writer.write(data)
            await writer.drain()

    try:
        await asyncio.gather(recv(), send())
    except (ConnectionError, OSError):
        writer.close()


async def handle(cr, cw):
    try:
        tr, tw = await asyncio.open_connection(target_host, int(target_port))
    except OSError:
        cw.close()
        return
    await asyncio.gather(pipe(cr, tw), pipe(tr, cw), return_exceptions=True)


async def main():
    server = await asyncio.start_server(handle, "127.0.0.1", listen_port)
    async with server:
        await server.serve_forever()


asyncio.run(main())
