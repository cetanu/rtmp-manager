# Stream HLS segments with bounded response buffering

**Starting point** · [crates/web/src/web/mod.rs](../../crates/web/src/web/mod.rs)

## Evidence

`get_preview_file` uses `tokio::fs::read` before constructing the HTTP response. Every concurrent segment request allocates a full file and waits for it to be read before the response body can start. Slow consumers can retain multiple complete segment buffers.

## Resolution and acceptance criteria

Stream segment files through a bounded, backpressure-aware body. Keep the allowlisted paths, missing-file responses, MIME types and current cache policy. Verify segment rotation and client disconnect release file handles. A small playlist may still use a single read.

## Suggested regression benchmark

`bench_preview_segment_response(segment_bytes, clients)` — use local 1 and 8 MiB fixtures with 1 and 16 slow-reading clients. Measure peak application memory above idle and time to first body bytes, then verify the complete response bytes. Incremental buffering per active client should remain bounded as segment size increases.
