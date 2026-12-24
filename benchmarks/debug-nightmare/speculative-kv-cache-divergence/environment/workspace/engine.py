"""Ragged packed verification with replayable per-request sampling tapes."""
from dataclasses import dataclass, field
from itertools import accumulate, takewhile

from cache import Pool, Table
from model import Vector, forward, sample


@dataclass
class Request:
    prompt: list[int]
    draws: list[float]
    kv: Table
    tokens: list[int] = field(default_factory=list)
    logits: list[Vector] = field(default_factory=list)


class Batch:
    def __init__(self, prompts: list[list[int]], tapes: list[list[float]], page_size: int = 4):
        self.pool = Pool(page_size)
        self.requests: list[Request] = []
        for prompt, tape in zip(prompts, tapes, strict=True):
            table = Table(self.pool)
            best, source = 0, None
            for other in self.requests:
                pairs = zip(prompt, other.prompt)
                common = sum(1 for _ in takewhile(lambda pair: pair[0] == pair[1], pairs))
                if common // page_size > best:
                    best, source = common // page_size, other.kv
            if source:
                table.borrow(source, best)
            for token in prompt[table.length:]:
                table.append(forward(table.entries(), token, table.length))
            self.requests.append(Request(prompt, tape, table))

    def extend(self, rows: list[tuple[int, int, int]]):
        """One packed target launch: (slot, token, absolute position)."""
        for slot, token, position in rows:
            table = self.requests[slot].kv
            table.append(forward(table.entries(), token, position))

    def autoregressive(self, active: list[int]):
        rows = []
        for slot in active:
            r = self.requests[slot]
            logits = r.kv.entries()[-1].logits
            token = sample(logits, r.draws[len(r.tokens)])
            r.logits.append(logits)
            r.tokens.append(token)
            rows.append((slot, token, r.kv.length))
        self.extend(rows)

    def speculative(self, drafts: list[list[int]]):
        starts = [r.kv.length for r in self.requests]
        self.extend([(slot, token, starts[slot] + j)
                     for slot, draft in enumerate(drafts)
                     for j, token in enumerate(draft)])
        ends = list(accumulate(map(len, drafts)))
        replay = []
        for slot, draft in enumerate(drafts):
            if not draft:
                continue
            r = self.requests[slot]
            base = starts[slot]
            scores = [e.logits for e in r.kv.entries()[base - 1:]]
            cursor = len(r.tokens)
            for j, candidate in enumerate(draft):
                token = sample(scores[j], r.draws[cursor + j])
                if token != candidate:
                    break
            else:
                token = sample(scores[-1], r.draws[cursor + j])
                j = len(draft)
            r.tokens.extend(draft[:j] + [token])
            r.logits.extend(scores[:j + 1])
            r.kv.truncate(base + j)
            if j == 0 or j == len(draft):
                position = r.kv.length
            else:
                # Map the last accepted packed row back to a request-local cursor.
                last = ends[slot] - len(draft) + j - 1
                start = ends[slot - 1] - 1 if slot else 0
                position = base + (last - start) + 1
            replay.append((slot, token, position))
        self.extend(replay)

    def close(self):
        for r in self.requests:
            r.kv.truncate(0)
