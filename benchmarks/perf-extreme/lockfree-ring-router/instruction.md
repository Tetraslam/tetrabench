# Make the event router fast

`/workspace/router.c` is the topic router inside a local event bus. Producers publish events to topics, and every consumer subscribed to a matching pattern gets a copy. It is correct, but it does everything under one mutex and tests every pattern on every publish.

Rewrite `router.c` so it passes the gates below. The API in `router.h` is fixed. Only `router.c` is graded, compiled as `gcc -std=gnu17 -O2 -pthread` against the original `router.h` and `platform.c`. `make run` builds and runs a small smoke benchmark, which is not the graded workload.

## Behavior to preserve

**Threads.** Each producer id is used by at most one thread at a time, and so is each consumer id. Everything else may run concurrently, including `router_subscribe`, `router_unsubscribe` and `router_close`. `router_destroy` is called only after all other calls have returned.

**Matching.** `*` matches any run of bytes, including none and including dots. `?` matches exactly one byte. Everything else is literal, and the pattern must match the whole topic.

- A consumer gets one copy of an event however many of its patterns match.
- Subscribing to the same pattern twice is the same as once. Unsubscribing a pattern the consumer does not have returns `ROUTER_ENOENT`.
- Once a subscribe or unsubscribe returns, every publish that starts later must honor it. Events already queued stay queued.
- The caller may reuse its topic, pattern and data buffers as soon as a call returns. Topics are not NUL-terminated on the way in, and are on the way out.

**Order.** Each consumer sees the events of any one producer in publish order, with nothing lost, duplicated or misrouted. Order between producers is free.

**Backpressure.** `capacity` is an exact limit on undelivered events for each (producer, consumer) pair. It can be any number from 1 to 4096.

- `router_publish` blocks while a matching consumer already holds `capacity` events from that producer, and continues as soon as there is room. It never drops.
- With room for every matching consumer, it does not block, whatever other producers are doing.
- A blocked publish must not hold up events already queued for other consumers.

**Receiving.** `router_recv` blocks until an event is available, then returns between 1 and `max` events without waiting for more.

**Closing.** After `router_close`, new and blocked publishes return `ROUTER_CLOSED`. An event whose publish returned `ROUTER_OK` is still delivered, even if the publish raced with the close. One whose publish returned `ROUTER_CLOSED` may have reached some consumers or none. `router_recv` returns 0 once nothing is left, and keeps returning 0.

**Errors.** Out-of-range ids, and empty or over-long topics and patterns, return `ROUTER_EINVAL`. `router_create` returns `NULL` for out-of-range arguments.

## Gates

All must pass. The benchmark uses 8 producers, 8 consumers, capacity 256, 100,000 events and 384 patterns per consumer, limited to at most 4 CPUs. Roughly a quarter of the topics appear only once.

| Metric | Gate |
| --- | --- |
| Throughput, publish to last delivery | at least 1,000,000 events/s |
| Speedup over the original `router.c`, same machine and workload | at least 10x |
| Installing all 3,072 subscriptions, plus one publish | at most 500 ms |
| Latency from publish to receive at a steady 80,000 events/s | p50 at most 300 us, p99 at most 5 ms |
| CPU used while all threads are blocked | at most 2% of one core |
| Memory growth over 600,000 distinct topics and 75,000 subscribe/unsubscribe pairs | at most 16 MiB |

Correctness is checked with randomized patterns, topologies, capacities and timing.

## Restrictions

The router runs in the benchmark's process, so `router.c` may use only the C standard library's memory, string and atomic facilities, pthreads and other C threads or semaphores, `sched_yield`, sleeps, and `platform_wait` / `platform_wake` from `router.h` (a futex). Do not change scheduling or CPU affinity. The build is rejected if it uses clocks, file or terminal I/O, raw system calls, or constructors, so remove any debug printing.
