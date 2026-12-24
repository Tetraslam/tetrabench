"""Loopback adapter for the editor's generation stream. One POST per client."""
import asyncio
import sys
from contextlib import asynccontextmanager

END = b"0\r\n\r\n"
BAD_GATEWAY = b"HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"


class Pool:
    def __init__(self, port, limit):
        self.port = port
        self.slots = asyncio.Semaphore(limit)
        self.idle = []

    async def checkout(self):
        if self.idle:
            return self.idle.pop()
        return await asyncio.open_connection('127.0.0.1', self.port)

    @asynccontextmanager
    async def lease(self):
        async with self.slots:
            reader, writer = await self.checkout()
            try:
                yield reader, writer
            finally:
                if not writer.is_closing():
                    self.idle.append((reader, writer))
                else:
                    writer.close()

    def close(self):
        while self.idle:
            self.idle.pop()[1].close()


async def chunks(reader):
    # Provider contract: hex length, no extensions or trailers, <=64 KiB.
    while True:
        size = int(await reader.readuntil(b'\r\n'), 16)
        if not 0 <= size <= 65536:
            raise ValueError('invalid chunk size')
        data = await reader.readexactly(size)
        if await reader.readexactly(2) != b'\r\n':
            raise ValueError('bad chunk terminator')
        if not size:
            return
        yield data


async def produce(reader, queue):
    pending = bytearray()
    try:
        async for data in chunks(reader):
            pending.extend(data)
            if pending.endswith(b'\n\n'):
                await queue.put(bytes(pending))
                pending.clear()
        if pending:
            await queue.put(bytes(pending))
    finally:
        await queue.put(None)


async def relay(reader, client):
    queue = asyncio.Queue(maxsize=4)
    async with asyncio.TaskGroup() as group:
        group.create_task(produce(reader, queue))
        while (data := await queue.get()) is not None:
            client.write(b'%x\r\n' % len(data) + data + b'\r\n')
            await client.drain()
    client.write(END)
    await client.drain()


class Proxy:
    def __init__(self, upstream_port, limit=2):
        self.pool = Pool(upstream_port, limit)

    async def exchange(self, request, client):
        committed = False
        try:
            async with self.pool.lease() as (reader, writer):
                writer.write(request)
                await writer.drain()
                head = await reader.readuntil(b'\r\n\r\n')
                lines = head[:-4].split(b'\r\n')
                headers = [h for h in lines if not h.lower().startswith(b'connection:')]
                client.write(b'\r\n'.join(headers) + b'\r\nConnection: close\r\n\r\n')
                committed = True
                await client.drain()
                await relay(reader, client)
                if b'connection: close' in head.lower():
                    writer.close()
        except (OSError, EOFError, ValueError, ExceptionGroup):
            if not committed:
                client.write(BAD_GATEWAY)

    async def handle(self, reader, writer):
        try:
            head = await reader.readuntil(b'\r\n\r\n')
            length = int(head.lower().split(b'content-length:')[1].splitlines()[0])
            request = head + await reader.readexactly(length)
            forward = asyncio.create_task(self.exchange(request, writer))
            gone = asyncio.create_task(reader.read(1))
            try:
                await asyncio.wait((forward, gone), return_when=asyncio.FIRST_COMPLETED)
            finally:
                for task in (forward, gone):
                    task.cancel()
                await asyncio.gather(forward, gone, return_exceptions=True)
        except (OSError, EOFError, ValueError, IndexError):
            pass
        finally:
            writer.close()

    def close(self):
        self.pool.close()


async def main(listen, provider):
    proxy = Proxy(provider)
    server = await asyncio.start_server(proxy.handle, '127.0.0.1', listen)
    try:
        async with server:
            await server.serve_forever()
    finally:
        proxy.close()


if __name__ == '__main__':
    asyncio.run(main(*map(int, sys.argv[1:])))
