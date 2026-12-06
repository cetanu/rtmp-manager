# Move backup passphrase derivation off the async worker

**Starting point** · [crates/core/src/config.rs](../../crates/core/src/config.rs)

## Evidence

`ConfigHandle::save_form` synchronously calls `merge_form` on the async worker under the update lock. Replacing a backup passphrase verifies the old value and derives a new one using two 600,000-iteration PBKDF2 operations in `crates/core/src/backup.rs`. Unrelated futures assigned to that worker can stall for the duration.

## Resolution and acceptance criteria

Run expensive verification and derivation on the blocking pool while retaining serialized config updates and the existing cryptographic parameters. Preserve blank, incorrect, changed and cleared passphrase semantics. Avoid dispatching unrelated ordinary saves to expensive crypto work.

## Suggested regression benchmark

`bench_save_passphrase_scheduler_delay()` — on a single-worker Tokio runtime rotate a configured passphrase while a short periodic timer records scheduling delay. Compare maximum tick delay with an ordinary settings save under the same load. Measure the save separately and verify the newly persisted credential.
