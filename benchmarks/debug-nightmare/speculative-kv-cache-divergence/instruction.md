# Incident: replay drift in packed target verification

A serving optimization shipped with a replay regression. Identical prompts and sampling tapes sometimes produce different continuations under `Batch.speculative` and `Batch.autoregressive`. In one trace the first mismatch appeared a round after a rejected suffix. In another, closing a batch of requests with the same system prompt left the page pool inconsistent. Single-request greedy smoke tests didn't catch this.

Repair the Python 3.12 engine in the workspace. Keep `model.py` frozen and preserve the public interfaces. No dependencies, extra randomness or fallback to serial autoregressive generation.

* Each nonempty prompt is prefilled once, borrowing the longest available complete prefix pages from earlier requests. Partial pages are private. Positions are absolute, zero-based per request.
* A round supplies one draft per slot, possibly different lengths. Empty means paused. Run the entire proposal batch through `Batch.extend` in one slot-major launch before deciding acceptance. Compare proposals to target samples using the supplied uniform tape, committing the matching prefix and the first mismatching target token. If all K match, emit one extra target sample. Tapes have sufficient draws. Each emitted token consumes exactly one draw, regardless of rejected work.
* Retain accepted KV, discard only rejected entries, then use one more packed `extend` for the correction or extra token of each active slot. Keep the existing `forward` and `Table.append` path, one evaluation per input row. Don't rebuild history or copy shared pages. Page refs count live table owners; release unused pages immediately and all pages on `close()`.
* After every call, `Request.tokens` must match ordinary autoregressive sampling exactly. `Request.logits` stores the raw vector **before** each emitted token. These and all cached keys, values and next-token logits must agree with full causal evaluation to absolute error 1e-9. Calls may interleave ordinary and speculative decoding.

For a small replay, try `Batch([[1,2,3,4]] * 2, [[0.01] * 20, [0.02] * 20])` with drafts `[[18,17], [0,18]]`. Inspect both page tables before and after, then advance both slots once.
