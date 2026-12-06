# Load webhook payload details when an entry is inspected

**Starting point** · [crates/web/src/web/components/webhook_audit.rs](../../crates/web/src/web/components/webhook_audit.rs)

## Evidence

`audit_entries` calls `WebhookAudit::snapshot` in `crates/core/src/webhook_audit.rs`. The latter clones up to 25 records, each holding up to 128 KiB of body, under the recorder mutex. The view calls `format_payload` for every row, parsing and pretty-printing JSON even with all inspect dialogs closed. Each audit notification can repeat this work.

## Resolution and acceptance criteria

Build the table from lightweight summaries. Retrieve and format a selected record by stable ID when its details are requested, outside the recorder lock. Preserve newest-first ordering, retention, header redaction, raw and formatted displays, byte counts, and graceful handling of an evicted selection.

## Suggested regression benchmark

`bench_audit_table_update(body_size, inspecting)` — fill 25 slots with valid synthetic JSON of 1 KiB and 128 KiB, then append one record with the table visible. Measure payload bytes cloned and parsed, refresh time and record latency. Closed-dialog updates should process no historical bodies. Opening one entry should process only that payload.
