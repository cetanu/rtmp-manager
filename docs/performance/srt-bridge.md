# Release SRT bridge resources when FFmpeg closes stdin

**Starting point** · [crates/core/src/server/srt.rs](../../crates/core/src/server/srt.rs)

## Evidence

`handle_srt_session` matches only the outer error of `timeout(..., stdin.write_all(&bytes))`. A completed write returning `BrokenPipe` arrives as `Ok(Err(_))` and falls through. A still-connected publisher can keep the read loop, ingest accounting, and shared FFmpeg slot busy after forwarding has stopped.

## Resolution and acceptance criteria

Handle write errors and timeout separately and enter the existing child cleanup path on either. Preserve ordered forwarding and backpressure for healthy sessions. Verify the enclosing task releases its permit even if the publisher keeps sending.

## Suggested regression benchmark

`bench_srt_bridge_closed_stdin(packet_rate)` — use a local source and a sink that fails after a fixed packet count. Measure time and excess packet reads between the first failed write and permit release while the source stays active. Both should be independent of the remaining stream duration.
