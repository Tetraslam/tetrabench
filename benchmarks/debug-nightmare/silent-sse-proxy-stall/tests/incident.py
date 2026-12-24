"""Exercise the adapter as a server, without inspecting its pool or queue."""
import asyncio as aio
import os
import socket
import struct
import sys
from pathlib import Path

reward = Path(sys.argv[1]).resolve()
sys.path.insert(0, os.getcwd())
from proxy import Proxy

HOST = '127.0.0.1'
END = b'0\r\n\r\n'
PREFIX = [b': ping\r\n', b'data: "\xe2', b'\x82\xac"\r\n', b'\r\n', b'data: tail']
BLOCK = b'data: ' + b'z' * 65528 + b'\n\n'
COUNT = 256


def frame(data):
    return b'%x\r\n' % len(data) + data + b'\r\n'


def request(name):
    body = b'{"stream":true,"model":"' + name.encode() + b'"}'
    return (b'POST /v1/chat/completions HTTP/1.1\r\nHost: localhost\r\n'
            b'Content-Type: application/json\r\nContent-Length: %d\r\n\r\n' % len(body) + body)


async def body(reader):
    while True:
        size = int(await reader.readuntil(b'\r\n'), 16)
        data = await reader.readexactly(size)
        assert await reader.readexactly(2) == b'\r\n'
        if not size:
            assert await reader.read() == b''
            return
        yield data


async def expect(stream, expected):
    received = bytearray()
    while len(received) < len(expected):
        received.extend(await anext(stream))
    assert received == expected


class Rig:
    def __init__(self):
        self.seen = {}
        self.connections = 0
        self.live = set()
        self.clients = []
        self.errors = []
        self.next_part = aio.Queue()
        self.progress = {}
        self.half_close = aio.Event()
        self.fin = aio.Event()

    async def provider(self, reader, writer):
        self.connections += 1
        number = self.connections
        self.live.add(number)
        writer.get_extra_info('socket').setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 262144)
        try:
            while True:
                head = await reader.readuntil(b'\r\n\r\n')
                length = int(head.split(b'Content-Length: ')[1].splitlines()[0])
                data = await reader.readexactly(length)
                name = data.split(b'"')[-2].decode()
                assert head + data == request(name) and name not in self.seen, name
                self.seen[name] = number
                if name == 'drop':
                    return
                status = b'429 Too Many Requests' if name == 'quota' else b'200 OK'
                mode = b'close' if name == 'retire' else b'keep-alive'
                writer.write(b'HTTP/1.1 ' + status + b'\r\nConnection: ' + mode +
                             b'\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n')
                if name == 'tokens':
                    for part in PREFIX:
                        writer.write(frame(part))
                        await writer.drain()
                        await self.next_part.get()
                elif name.startswith('hold'):
                    writer.write(frame(b': waiting\n\n'))
                    assert not await reader.read(1), 'request on unfinished response'
                    return
                elif name in ('paused', 'abort'):
                    for i in range(COUNT):
                        writer.write(frame(BLOCK))
                        await writer.drain()
                        self.progress[name] = i + 1
                elif name in ('truncated', 'bad'):
                    writer.write(frame(b'first\n\n'))
                    await self.next_part.get()
                    writer.write(b'20\r\nshort' if name == 'truncated' else b'xyz\r\n')
                    if name == 'bad':
                        assert not await reader.read(1)
                    return
                else:
                    writer.write(frame(name.encode() + b'\n\n'))
                writer.write(END)
                await writer.drain()
                if name == 'fin':
                    await self.half_close.wait()
                    writer.write_eof()
                    self.fin.set()
                if name in ('retire', 'fin'):
                    assert not await reader.read(1), 'reused closed connection'
                    return
        except (ConnectionError, aio.IncompleteReadError):
            pass
        except Exception as error:
            self.errors.append(error)
        finally:
            self.live.remove(number)
            writer.close()

    async def connect(self, name):
        reader, writer = await aio.open_connection(HOST, self.port, limit=32768)
        self.clients.append(writer)
        writer.write(request(name))
        await writer.drain()
        return reader, writer

    async def start(self, name, pair=None):
        reader, writer = pair or await self.connect(name)
        head = (await reader.readuntil(b'\r\n\r\n')).lower()
        code = {'quota': 429, 'drop': 502}.get(name, 200)
        assert head.startswith(b'http/1.1 %d ' % code), head
        if code != 502:
            assert b'content-type: text/event-stream\r\n' in head
            assert b'transfer-encoding: chunked\r\n' in head
        return reader, writer

    async def normal(self, name, pair=None):
        reader, writer = await self.start(name, pair)
        assert b''.join([piece async for piece in body(reader)]) == name.encode() + b'\n\n'
        writer.close()
        return self.seen[name]

    async def tokens(self):
        reader, writer = await self.start('tokens')
        stream = body(reader)
        for expected in PREFIX:
            await expect(stream, expected)
            self.next_part.put_nowait(None)
        assert await anext(stream, None) is None
        writer.close()

    async def reuse(self):
        first = await self.normal('warm')
        assert await self.normal('quota') == first
        assert await self.normal('retire') == first
        second = await self.normal('fin')
        assert second != first
        self.half_close.set()
        await self.fin.wait()
        await aio.sleep(.05)
        assert await self.normal('fresh') != second

    async def failures(self):
        reader, writer = await self.start('drop')
        assert await reader.read() == b''
        writer.close()
        for name in ('bad', 'truncated'):
            reader, writer = await self.start(name)
            stream = body(reader)
            await expect(stream, b'first\n\n')
            self.next_part.put_nowait(None)
            assert await reader.read() == b'', 'false success or invalid bytes'
            writer.close()
            assert await self.normal('after-' + name) != self.seen[name]

    async def abandon(self):
        for i in range(3):
            name = 'hold-' + str(i)
            reader, writer = await self.start(name)
            await expect(body(reader), b': waiting\n\n')
            writer.close()
            await writer.wait_closed()
            await aio.sleep(.04)
            assert await self.normal('next-' + str(i)) != self.seen[name]
            assert self.seen[name] not in self.live

    async def pressure(self):
        for name in ('paused', 'abort'):
            reader, writer = await self.start(name)
            while name not in self.progress:
                await aio.sleep(.005)
            await aio.sleep(.2)
            assert self.progress[name] < COUNT, 'unbounded read-ahead'
            spare = await self.normal('parallel-' + name)
            assert spare != self.seen[name]
            if name == 'paused':
                stream = body(reader)
                await expect(stream, BLOCK * COUNT)
                assert await anext(stream, None) is None
                writer.close()
                continue
            held, other = await self.start('hold-spare')
            await expect(body(held), b': waiting\n\n')
            queued = await self.connect('queued')
            await aio.sleep(.08)
            assert 'queued' not in self.seen, 'exceeded pool limit'
            writer.get_extra_info('socket').setsockopt(socket.SOL_SOCKET, socket.SO_LINGER,
                                                       struct.pack('ii', 1, 0))
            writer.transport.abort()
            assert await self.normal('queued', queued) != self.seen[name]
            other.close()


async def main():
    rig = Rig()
    loop = aio.get_running_loop()
    loop.set_exception_handler(lambda _, ctx: rig.errors.append(ctx))
    provider = await aio.start_server(rig.provider, HOST, 0)
    proxy = Proxy(provider.sockets[0].getsockname()[1], limit=2)

    async def accept(reader, writer):
        writer.get_extra_info('socket').setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 262144)
        await proxy.handle(reader, writer)

    gateway = await aio.start_server(accept, HOST, 0)
    rig.port = gateway.sockets[0].getsockname()[1]
    baseline = len(os.listdir('/proc/self/fd'))
    try:
        for case in (rig.tokens, rig.reuse, rig.abandon, rig.failures, rig.pressure):
            print(case.__name__)
            async with aio.timeout(6 if case == rig.pressure else 2):
                await case()
            assert not rig.errors, rig.errors
        await aio.sleep(.1)
        proxy.close()
        await aio.sleep(.1)
        assert not rig.live and not rig.errors, (rig.live, rig.errors)
        pending = aio.all_tasks() - {aio.current_task()}
        assert not pending, pending
        assert len(os.listdir('/proc/self/fd')) <= baseline, 'leaked descriptors'
    finally:
        for client in rig.clients:
            client.close()
        gateway.close()
        provider.close()
        proxy.close()


if __name__ == '__main__':
    aio.run(main())
    reward.write_text('{"reward":1.0}\n')
