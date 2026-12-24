# Incident: generation stream goes silent

An editor uses `proxy.py` as a local OpenAI-compatible gateway. After a throughput update, provider traces show bytes sent while the editor waits forever for its first token. Stopping a generation sometimes leaves the next one stuck even after the provider recovers. It's worse when output is paused in a background tab. Restarting the gateway clears it.

Repair the adapter in place (Python 3.12 standard library). Keep `python3 proxy.py LISTEN_PORT UPSTREAM_PORT`, `Proxy(upstream_port, limit=2)`, its asyncio server callback `handle(reader, writer)` and synchronous `close()` for idle shutdown. Work against real loopback TCP, without external services.

* One HTTP/1.1 POST per downstream connection, Content-Length body, no pipelining. Clients keep their write side open until done; EOF or reset means cancellation. Forward the original request byte-for-byte once. Never replay a generation.
* Provider responses, including HTTP errors, are chunked (hex lengths up to 64 KiB, no extensions or trailers). Preserve status, content type and body bytes. Deliver each complete HTTP chunk's payload promptly, even partial UTF-8, comments and unfinished SSE lines. Consumers may need the prefix before the provider can continue. Return chunked HTTP and close downstream after the response.
* Send 502 if the provider drops before headers. On truncated or malformed chunks after headers, close the stream without a successful terminating chunk. Never invent a `[DONE]` event.
* Honor the upstream connection limit and reuse healthy keep-alive connections. Respect `Connection: close`, discard observed idle EOF, and never reuse an interrupted response. A quiet live generation may legitimately pause indefinitely.
* Bound read-ahead for a slow client. Other slots must make progress. Disconnects, including while blocked on writes, must promptly free capacity and stop abandoned upstream work. Leave no orphan tasks or sockets. Don't mask stalls with request deadlines, oversized buffers or disabled pooling.
