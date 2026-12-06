# Reuse compiled matchers and scripts across events

**Starting point** · [crates/core/src/chat/automations/mod.rs](../../crates/core/src/chat/automations/mod.rs)

## Evidence

`process`, `process_webhook` and `process_internal_event` each fetch every enabled rule before checking its trigger. Chat processing compiles regexes per message. The other matchers in `crates/core/src/chat/automations/runtime.rs` compile JMESPath per rule and event. On a match the evaluator constructs and configures a Rhai engine and evaluates script source again.

## Resolution and acceptance criteria

Prepare reusable rule definitions by trigger and reuse compilation across events. Reflect saves, toggles, deletes and bulk replacement before processing subsequent events. Preserve rule ID order, fresh execution scopes, current variable values, limits, transactional effects, and the distinct live-state gates for internal and external events.

## Suggested regression benchmark

`bench_automation_dispatch(trigger, rule_count, match_fraction)` — warm an unchanged set of mixed-trigger rules, then send unique synthetic events with no matches and with a fixed number of matches. Track compilation count and time per dispatch separately from setup. Warm dispatch should compile zero unchanged definitions. Edit a rule between batches and verify the next event uses it.
