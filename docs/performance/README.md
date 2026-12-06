# Performance review tasks

Static review of revision `3740c29`. Priority reflects the affected path and how the work scales. Production frequency and timing have not been measured. Each linked file is a standalone assignment with a suggested benchmark. Use local synthetic fixtures and compare before and after on the same workload.

## Start here

These issues can hold stream resources, delay a stop request, or make an ordinary chat update grow with the entire session history.

- [Bound shutdown time across relay targets](relay-shutdown.md)
- [Bound preview restarts when FFmpeg repeatedly exits](preview-restart.md)
- [Release SRT bridge resources when FFmpeg closes stdin](srt-bridge.md)
- [Keep the SRT listener responsive at FFmpeg capacity](srt-admission.md)
- [Avoid replaying the chat backlog on each overlay change](chat-overlay-updates.md)

## Repeated work during live operation

- [Expire chat spam keys incrementally](spam-window.md)
- [Reuse compiled matchers and scripts across events](automation-compilation.md)
- [Restrict alert metadata queries to referenced media](alert-validation.md)
- [Serve conditional alert media requests from metadata](conditional-media.md)
- [Refresh automation memory only when the inspector needs it](automation-memory.md)
- [Update the live log viewer without rebuilding the ring per entry](log-viewer.md)
- [Load webhook payload details when an entry is inspected](webhook-inspector.md)

## Workload-dependent improvements

- [Stream HLS segments with bounded response buffering](preview-segments.md)
- [Build target bitrate series in one pass per update](metrics-charts.md)
- [Move backup passphrase derivation off the async worker](settings-kdf.md)
