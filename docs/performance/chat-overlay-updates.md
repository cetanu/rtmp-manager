# Avoid replaying the chat backlog on each overlay change

**Starting point** · [crates/web/src/web/mod.rs](../../crates/web/src/web/mod.rs)

## Evidence

`overlay_events` asks the serialized chat actor for a snapshot and renders a complete HTML fragment per subscriber per observed revision. In `crates/core/src/chat.rs`, `ChatInbox::snapshot` loads every stored message when queue mode is off. `crates/web/static/overlay-events.js` then replaces the entire message element. The optional display limit hides rows with CSS after delivery. One new message can reread, transmit and rebuild thousands of unchanged rows for each viewer.

## Resolution and acceptance criteria

Support incremental updates for steady appends and share common update preparation across subscribers. Use a coherent snapshot for initial load and resynchronization. Preserve ordering, queue-mode highlighting, acknowledgements, clears, poll and pomodoro displays, and URL display options. Verify reconnects and missed updates converge on the current display.

## Suggested regression benchmark

`bench_overlay_append(history_len, viewers)` — connect 1 and 8 consumers to fixtures with 100 and 10,000 history rows in non-queue mode. After initial sync append one message at a time. Track database rows materialized, render calls, SSE bytes per viewer and DOM nodes replaced. Per-append work for a caught-up viewer should be independent of history length.
