# Restrict alert metadata queries to referenced media

**Starting point** · [crates/core/src/chat/automations/alerts.rs](../../crates/core/src/chat/automations/alerts.rs)

## Evidence

`validate_media` loads metadata for the whole library before examining any alert. The production automation evaluators call it even for successful scripts returning zero alerts. With listeners, `AlertQueue::enqueue` loads the library again to decide repeat policy, including for text-only alerts. The existing `list` already excludes media bodies.

## Resolution and acceptance criteria

Skip metadata reads when no media names occur. For named media, resolve only the distinct referenced names and the fields needed at validation or enqueue time. Keep type checks, missing-file errors, repeat-policy changes and suppression against both playing and waiting alerts.

## Suggested regression benchmark

`bench_alert_metadata_lookup(library_size, alert_kind)` — seed 10 and 10,000 metadata entries and exercise validation and enqueue with an attached listener. Compare empty results, text-only alerts and a repeated reference to one file. Record queries and rows returned per batch. Expect zero media reads without references and rows proportional to referenced names otherwise.
