# Refresh automation memory only when the inspector needs it

**Starting point** · [crates/web/src/web/components/event_memory.rs](../../crates/web/src/web/components/event_memory.rs)

## Evidence

`memory_modal_content` mounts inside the dialog and subscribes to general chat changes. Each wake calls `automation_memory`. `memory_snapshot` in `crates/core/src/chat/automations/mod.rs` loads all rules and all scope rows, parses and pretty-prints JSON, groups and sorts entries. An ordinary incoming chat message can repeat that work while the dialog is closed.

## Resolution and acceptance criteria

Load current memory when the inspector opens. Avoid querying or formatting it while closed and limit open-view refreshes to relevant changes in memory or displayed rule metadata. Preserve grouping, ordering, empty-state handling, and updates made between closing and reopening.

## Suggested regression benchmark

`bench_memory_inspector_refresh(scope_count, open)` — populate 100 and 10,000 viewer scopes, mount the handlers page and publish 100 unrelated inbox revisions. Record memory queries, JSON bytes formatted and render time for closed and open states. Then mutate a displayed scope and verify an open inspector updates and a reopened one sees the change.
