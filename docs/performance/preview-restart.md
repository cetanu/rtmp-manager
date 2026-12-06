# Bound preview restarts when FFmpeg repeatedly exits

**Starting point** · [crates/core/src/server/stream_actor.rs](../../crates/core/src/server/stream_actor.rs)

## Evidence

`check_preview_process_health` runs every 500 ms while staged. A successful spawn clears `consecutive_restart_failures` before the replacement has produced a playlist. A process that repeatedly starts and exits can therefore trigger file cleanup, process creation, and diagnostic logging indefinitely. Even after five spawn errors the health loop keeps inspecting and reporting the exited process.

## Resolution and acceptance criteria

Count an early exit as a failed recovery, reset the count only after observable recovery, and stop retrying or repeatedly reporting the terminal failure for that staging session. Keep a new stage able to recover and retain the existing status transitions for healthy streams.

## Suggested regression benchmark

`bench_preview_restart_churn(ticks)` — drive 120 health checks using a local child fixture that starts and immediately exits. Count spawn attempts, cleanup passes, and failure reports after the retry budget. Compare with a child that successfully produces a playlist and later fails.
