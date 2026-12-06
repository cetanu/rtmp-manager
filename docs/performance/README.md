# Performance review tasks

Static review of revision `3740c29`. Priority reflects the affected path and how the work scales. Production frequency and timing have not been measured. Each linked file is a standalone assignment with a suggested benchmark. Use local synthetic fixtures and compare before and after on the same workload.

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
