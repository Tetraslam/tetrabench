"""Runs the submission. Untrusted once `fusion` is imported: the parent owns the clock,
the expected answers, and the comparison.

Request:  u64 length, u8 check flag, marshal of (worlds as raw columns, steps).
Response: u8 status, u64 length, body. Status 0 is raw doubles, 1 an error message.
"""

import marshal
import os
import struct
import sys
import traceback
from array import array

RESULT = ("x", "y", "angle", "vx", "vy", "omega", "load")
INTS = ("body", "spring_a", "spring_b")


def pack(worlds):
    return [
        {k: v if k == "params" else v.tobytes() for k, v in world.items()}
        for world in worlds
    ]


def unpack(raw):
    return [
        {
            k: v if k == "params" else array("i" if k in INTS else "d", v)
            for k, v in world.items()
        }
        for world in raw
    ]


def answer(simulate, check, payload):
    raw, steps = marshal.loads(payload)
    worlds = unpack(raw)
    results = simulate(worlds, steps)
    if len(results) != len(worlds):
        raise ValueError(f"expected {len(worlds)} results, got {len(results)}")
    body = bytearray()
    for index, (world, result) in enumerate(zip(raw, results)):
        for name in RESULT:
            column = result[name]
            if not (isinstance(column, array) and column.typecode == "d"):
                column = array("d", column)
            data = column.tobytes()
            # Particles are counted in 4-byte ints, bodies in 8-byte doubles.
            expected = 2 * len(world["body"]) if name == "load" else len(world["x"])
            if len(data) != expected:
                raise ValueError(f"result {index}: `{name}` has the wrong length")
            body += data
    if check and pack(worlds) != raw:
        raise ValueError("simulate modified its inputs")
    return bytes(body)


def main():
    root, requests, responses = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    source = os.fdopen(requests, "rb")
    sink = os.fdopen(responses, "wb")

    def send(status, body):
        sink.write(struct.pack("<BQ", status, len(body)) + body)
        sink.flush()

    try:
        sys.path.insert(0, root)
        from fusion import simulate
    except BaseException:
        send(1, traceback.format_exc()[-3000:].encode())
        return
    send(0, b"")
    while header := source.read(9):
        length, check = struct.unpack("<QB", header)
        try:
            body = answer(simulate, check, source.read(length))
        except BaseException:
            send(1, traceback.format_exc()[-3000:].encode())
        else:
            send(0, body)


if __name__ == "__main__":
    main()
