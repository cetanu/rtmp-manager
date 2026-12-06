# Update the live log viewer without rebuilding the ring per entry

**Starting point** · [crates/web/src/web/components/log_viewer.rs](../../crates/web/src/web/components/log_viewer.rs)

## Evidence

`system_log_stream` subscribes to `LogBuffer`, discards each received entry, snapshots the entire ring, and formats every line again. `crates/core/src/log_buffer.rs` deep-clones up to 500 entries under the same mutex used by writers. A backlog of notifications can trigger repeated renders of effectively identical snapshots per viewer.

## Resolution and acceptance criteria

Use the delivered entries for ordinary updates or coalesce a burst before reading the ring. Bound visible history at 500, handle a lagged subscriber by recovering the current ordered tail, and ensure initial subscription and concurrent writes produce neither gaps nor repeated lines.

## Suggested regression benchmark

`bench_live_log_burst(viewers, entries)` — prefill the ring, attach 1 and 4 viewers, then emit individual entries and a burst larger than capacity. Count formatted rows, deep snapshots and writer latency through viewer catch-up. Compare each final visible tail with the buffer.
