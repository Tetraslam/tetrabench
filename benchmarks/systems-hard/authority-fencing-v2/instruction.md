# Fence the publisher

A worker can pause for longer than its lease. Its replacement can even have
the same name. Implement `authority.py` so only the current grant can publish
and a worker that lost a commit acknowledgement can safely retry.

Export one function, `apply(path, key, op, now, owner="", token=0, ttl=0, value="")`.
Use Python 3.12's standard library. Keep all durable state in the SQLite file
at `path` (initially absent or empty). Independent processes may start together.
Each call must appear atomic in real-time order, including initialization,
and survive process exit once it returns. Handle ordinary lock contention.
Keys and files are independent.

Time is supplied in integer ticks. For each key, advance its clock to
`max(previous_clock, now)` **before** deciding a request, even on rejection.
Use that clock `t` for all arithmetic. A grant is live only while `t < deadline`.
There are two clock-neutral operations: reading and retrying a committed token.

| `op` | Additional inputs | Result and effect |
| --- | --- | --- |
| `acquire` | `owner, ttl` | Return `None` if live, even for the same owner. Otherwise issue the next integer token (1, 2, … per key), set deadline `t + ttl`, and return the token. |
| `renew` | `owner, token, ttl` | For the live owner **and** token, set deadline `max(deadline, t + ttl)` and return `True`. Otherwise return `False`. |
| `commit` | `owner, token, value` | For the live owner **and** token, publish `(token, value)`, close the grant immediately and return `True`. Otherwise return `False`, subject to the retry rule below. |
| `read` | none | Return the latest published `(token, value)` tuple or `None`. Grants never clear publications. |

For `commit` on any previously committed token of this key, return `True`
iff both owner and value match that original commit exactly. Change nothing,
even if `now` is far ahead or newer tokens have committed. Rejected requests
do not reserve tokens or values.

Inputs are well formed. `path`, `key`, `owner` and `value` are strings;
keys and supplied owners are nonempty. `now` is nonnegative; supplied
tokens and TTLs are positive integers. All times, sums and tokens fit signed
64-bit integers. Unused arguments take their defaults.
