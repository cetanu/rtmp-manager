# Build target bitrate series in one pass per update

**Starting point** · [crates/web/static/metrics-charts.js](../../crates/web/static/metrics-charts.js)

## Evidence

For every target card, `render` copies and reverses the samples array, maps every sample through `targets.find` to find the latest value, then repeats those searches for the chart. With S samples and T targets, a redraw can perform O(S × T²) name comparisons. The active stream sends a sample every second.

## Resolution and acceptance criteria

Build the per-name series and latest-known values without repeatedly scanning each target list. Preserve zero values for missing chart points and the latest known reading on a target card. Handle initial history, live samples, rolling eviction, and resize.

## Suggested regression benchmark

`bench_metrics_target_render(samples, targets)` — feed the component 300 historical samples followed by single updates with 1, 5 and 10 target cards. Include missing and reordered targets. Count target visits and measure scripting time separately from canvas painting. Target visits should grow linearly with sample-target pairs.
