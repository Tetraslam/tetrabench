#!/bin/sh
set -eu
python3 - <<'PY'
from pathlib import Path

path = Path('proxy.py')
source = path.read_text()
start = source.index('    async def checkout')
end = source.index('    def close', start)
source = source[:start] + '''    @staticmethod
    def healthy(reader, writer):
        return not (reader.at_eof() or reader.exception() or writer.is_closing())

    async def checkout(self):
        while self.idle:
            reader, writer = self.idle.pop()
            if self.healthy(reader, writer):
                return reader, writer
            writer.close()
        return await asyncio.open_connection('127.0.0.1', self.port)

    @asynccontextmanager
    async def lease(self):
        async with self.slots:
            reader, writer = await self.checkout()
            complete = False
            try:
                yield reader, writer
                complete = True
            finally:
                if complete and self.healthy(reader, writer):
                    self.idle.append((reader, writer))
                else:
                    writer.close()

''' + source[end:]
start = source.index('    pending = bytearray()')
end = source.index('async def relay', start)
source = source[:start] + '''    async for data in chunks(reader):
        await queue.put(data)
    # TaskGroup cancels the consumer on error. Only normal EOF needs a sentinel.
    await queue.put(None)


''' + source[end:]
path.write_text(source)
PY
