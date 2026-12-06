# Keep the SRT listener responsive at FFmpeg capacity

**Starting point** · [crates/core/src/server/srt.rs](../../crates/core/src/server/srt.rs)

## Evidence

`run_srt_server` accepts an authenticated socket and then waits for `FFMPEG_SLOTS.acquire_owned()` inside the only loop polling incoming connection requests. When all ten permits are in use, an accepted connection waits without a bridge and the listener stops handling further requests until capacity returns.

## Resolution and acceptance criteria

Make a bounded admission decision before confirming a connection. When capacity is exhausted, respond promptly and continue polling. Preserve authentication, release a reserved slot on handshake failure, and keep the process limit shared with relays and direct tests. Avoid creating an unlimited collection of pending connection tasks.

## Suggested regression benchmark

`bench_srt_admission_at_capacity(request_count)` — hold every bridge permit, submit successive valid local connections, and measure time to a definitive response. Release one slot and verify the next eligible connection can use it. Under saturation there should be no accepted sockets waiting indefinitely for a bridge.
