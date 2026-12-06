# Bound shutdown time across relay targets

**Starting point** · [crates/core/src/server/relay.rs](../../crates/core/src/server/relay.rs)

## Evidence

`cancel_relays` signals one supervisor and waits up to five seconds before signalling the next. With ten targets the waits can sum to 50 seconds inside the stream actor. `StreamHandle::stop_publishing` in `crates/core/src/server/stream_actor.rs` times out its reply after ten seconds. Dropping the timed-out join handle detaches the supervisor. `supervise_relay` also awaits a shared FFmpeg permit without observing cancellation.

## Resolution and acceptance criteria

Signal all supervisors first, make permit waits interruptible, and join within a shared deadline. Ensure timeout cleanup actually terminates owned tasks and children, releases slots, and unregisters bitrate entries. A cancelled waiter must never start another FFmpeg process. Verify stop, disconnect, and application shutdown through their existing callers.

## Suggested regression benchmark

`bench_cancel_relays(targets, exit_delay)` — use 1, 5, and 10 local supervisors with a fixed simulated cleanup delay. Record time to last cancellation signal and full completion. Include a saturated semaphore and an unresponsive supervisor. Completion should track the slowest cleanup or one deadline, with zero surviving workers.
