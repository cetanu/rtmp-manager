# Serve conditional alert media requests from metadata

**Starting point** · [crates/web/src/web/alerts.rs](../../crates/web/src/web/alerts.rs)

## Evidence

`serve_alert_media` fetches the full SQLite row and calls `alerts::etag` before checking `If-None-Match`. In `crates/core/src/chat/automations/alerts.rs` that function hashes the whole base64 payload and MIME type. A 304 for a 10 MiB asset still reads and hashes roughly 13 MiB of text. The response requests revalidation with `private, no-cache`.

## Resolution and acceptance criteria

Compute or maintain the representation validator when content changes. Make a conditional hit require only a metadata lookup and ensure a 200 response pairs the correct validator with its bytes during replacement. Cover uploads, imports, deletion, missing names, weak tags, tag lists and wildcard handling.

## Suggested regression benchmark

`bench_alert_media_revalidation(asset_bytes)` — warm an asset, then repeatedly issue matching conditional GETs for 64 KiB and 10 MiB fixtures. Record latency, bytes loaded into application memory and bytes hashed per 304. Body-dependent work should disappear. Replace the content and confirm the old validator gets the new bytes.
