# Expire chat spam keys incrementally

**Starting point** · [crates/core/src/chat.rs](../../crates/core/src/chat.rs)

## Evidence

`ChatActor::handle_enqueue` calls `recent_messages.retain` before checking a single key. Every eligible incoming message traverses the hash table even when no key has expired. A burst of distinct authors or messages increases the cost of processing later arrivals on the same actor.

## Resolution and acceptance criteria

Keep the existing lookup key and expire entries in insertion or expiry order. Preserve the boundary of the configured time window, runtime window changes, and the rule that duplicate arrivals do not refresh their timestamp. Handle bursts expiring together without retaining stale keys indefinitely.

## Suggested regression benchmark

`bench_spam_window_admission(active_keys)` — prefill 100, 1,000 and 10,000 distinct keys with a controlled clock. Time batches of fresh and repeated keys before expiry, then advance past expiry and repeat. Record time per decision and keys examined. Steady admission should touch only the candidate and expired entries.
