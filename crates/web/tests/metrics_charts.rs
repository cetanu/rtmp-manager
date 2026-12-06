use rquickjs::{Context, Function, Object, Runtime};
use serde_json::json;

const METRICS_CHARTS_JS: &str = include_str!("../static/metrics-charts.js");

const TEST_HARNESS_JS: &str = r#"
(function () {
  const definedElements = new Map();
  globalThis.customElements = {
    define(name, ctor) {
      definedElements.set(name, ctor);
    },
    get(name) {
      return definedElements.get(name);
    },
  };

  globalThis.HTMLElement = class HTMLElement {
    constructor() {
      this.isConnected = true;
      this._cards = [];
    }
    querySelectorAll(selector) {
      if (selector === "[data-target-metric]") return this._cards;
      return [];
    }
    querySelector() {
      return null;
    }
  };

  globalThis.queueMicrotask = (fn) => fn();

  globalThis.MutationObserver = class MutationObserver {
    observe() {}
    disconnect() {}
  };

  globalThis.AbortController = class AbortController {
    constructor() {
      const listeners = [];
      this.signal = {
        aborted: false,
        addEventListener(type, fn) {
          if (type === "abort") listeners.push(fn);
        },
      };
      this._listeners = listeners;
    }
    abort() {
      this.signal.aborted = true;
      for (const fn of this._listeners) fn();
    }
  };

  const windowListeners = new Map();
  globalThis.window = {
    devicePixelRatio: 1,
    addEventListener(type, fn, opts) {
      let set = windowListeners.get(type);
      if (!set) {
        set = new Set();
        windowListeners.set(type, set);
      }
      set.add(fn);
      if (opts && opts.signal) {
        opts.signal.addEventListener("abort", () => set.delete(fn));
      }
    },
    dispatchResize() {
      const set = windowListeners.get("resize");
      if (!set) return;
      for (const fn of set) fn();
    },
  };

  globalThis.getComputedStyle = () => ({
    fontSize: "12px",
    fontFamily: "monospace",
  });

  globalThis.__activeEventSource = null;
  globalThis.EventSource = class EventSource {
    constructor(url) {
      this.url = url;
      this.closed = false;
      this._listeners = new Map();
      globalThis.__activeEventSource = this;
    }
    addEventListener(type, fn) {
      let list = this._listeners.get(type);
      if (!list) {
        list = [];
        this._listeners.set(type, list);
      }
      list.push(fn);
    }
    emit(type, data) {
      const list = this._listeners.get(type);
      if (!list) return;
      const event = { data };
      for (const fn of list) fn(event);
    }
    close() {
      this.closed = true;
    }
  };

  const nativeParse = JSON.parse;
  globalThis.__targetVisits = 0;

  function instrumentSample(sample) {
    if (!sample || !Array.isArray(sample.targets)) return;
    for (const target of sample.targets) {
      const rawName = target.name;
      Object.defineProperty(target, "name", {
        enumerable: true,
        configurable: true,
        get() {
          globalThis.__targetVisits += 1;
          return rawName;
        },
      });
    }
  }

  JSON.parse = function (text, reviver) {
    const parsed = nativeParse(text, reviver);
    if (parsed) {
      if (Array.isArray(parsed)) {
        for (const sample of parsed) instrumentSample(sample);
      } else {
        instrumentSample(parsed);
      }
    }
    return parsed;
  };

  function makeCard(name) {
    const bitrateEl = { textContent: "" };
    let currentPath = [];
    let lastSeriesPoints = [];
    let drawCount = 0;

    const context = {
      font: "",
      strokeStyle: "",
      fillStyle: "",
      lineWidth: 1,
      scale() {},
      clearRect() {
        drawCount += 1;
        lastSeriesPoints = [];
      },
      measureText() {
        return { width: 42 };
      },
      beginPath() {
        currentPath = [];
      },
      moveTo(x, y) {
        currentPath.push({ x, y });
      },
      lineTo(x, y) {
        currentPath.push({ x, y });
      },
      stroke() {
        // Series stroke uses lineWidth === 2 (grid lines use default lineWidth === 1).
        if (this.lineWidth === 2) {
          lastSeriesPoints = currentPath.slice();
        }
      },
      fillText() {},
      fillRect() {},
    };

    const canvas = {
      width: 0,
      height: 0,
      getBoundingClientRect() {
        return { width: 320, height: 112 };
      },
      getContext() {
        context.lineWidth = 1;
        return context;
      },
    };

    return {
      dataset: { targetMetric: name },
      _bitrateEl: bitrateEl,
      _getLastSeriesY() {
        return lastSeriesPoints.map((pt) => pt.y);
      },
      _getDrawCount() {
        return drawCount;
      },
      querySelector(selector) {
        if (selector === "[data-bitrate-out]") return bitrateEl;
        if (selector === "canvas") return canvas;
        return null;
      },
    };
  }

  globalThis.__mount = function (targetNames) {
    globalThis.__targetVisits = 0;
    const ElementCtor = customElements.get("rtmp-metrics");
    const el = new ElementCtor();
    el._cards = targetNames.map(makeCard);
    el.connectedCallback();
    globalThis.__mounted = {
      el,
      es: globalThis.__activeEventSource,
      cards: el._cards,
    };
  };

  globalThis.__emit = function (type, jsonStr) {
    globalThis.__mounted.es.emit(type, jsonStr);
  };

  globalThis.__resize = function () {
    window.dispatchResize();
  };

  globalThis.__unmount = function () {
    globalThis.__mounted.el.disconnectedCallback();
  };

  globalThis.__snapshot = function () {
    return {
      visits: globalThis.__targetVisits,
      readings: globalThis.__mounted.cards.map((c) => c._bitrateEl.textContent),
      seriesY: globalThis.__mounted.cards.map((c) => c._getLastSeriesY()),
      drawCounts: globalThis.__mounted.cards.map((c) => c._getDrawCount()),
    };
  };

  globalThis.__resetVisits = function () {
    globalThis.__targetVisits = 0;
  };
})();
"#;

fn new_js_context() -> (Runtime, Context) {
    let runtime = Runtime::new().expect("create QuickJS runtime");
    let context = Context::full(&runtime).expect("create QuickJS context");
    context.with(|ctx| {
        ctx.eval::<(), _>(TEST_HARNESS_JS)
            .expect("evaluate test harness");
        ctx.eval::<(), _>(METRICS_CHARTS_JS)
            .expect("evaluate metrics-charts.js");
    });
    (runtime, context)
}

fn expected_y(value: u64, maximum: u64) -> f64 {
    // Matches metrics-charts.js: height = 112, top = 12, plotHeight = 112 - 12 - 28 = 72
    let top = 12.0;
    let plot_height = 72.0;
    let max_val = maximum.max(1_000_000) as f64;
    top + plot_height * (1.0 - (value as f64) / max_val)
}

fn assert_y_close(actual: &[f64], expected: &[f64]) {
    assert_eq!(actual.len(), expected.len(), "series length mismatch");
    for (idx, (a, e)) in actual.iter().zip(expected.iter()).enumerate() {
        assert!(
            (a - e).abs() < 1e-6,
            "point {idx} mismatch: actual={a}, expected={e}"
        );
    }
}

#[test]
fn history_handles_missing_reordered_duplicate_and_zero_targets() {
    let (_rt, ctx) = new_js_context();
    ctx.with(|ctx| {
        let mount: Function = ctx.globals().get("__mount").unwrap();
        let emit: Function = ctx.globals().get("__emit").unwrap();
        let snapshot: Function = ctx.globals().get("__snapshot").unwrap();
        let unmount: Function = ctx.globals().get("__unmount").unwrap();

        mount
            .call::<_, ()>((vec![
                "twitch".to_string(),
                "youtube".to_string(),
                "kick".to_string(),
            ],))
            .unwrap();

        // Sample 0: twitch=2Mbps, youtube=4Mbps, unknown target ignored
        // Sample 1: reordered, youtube=0bps (explicit zero), twitch missing, duplicate youtube ignored
        // Sample 2: kick missing everywhere, twitch missing (keeps latest 2Mbps), youtube missing (keeps latest 0bps)
        let history = json!([
            {
                "timestamp_ms": 1000,
                "targets": [
                    { "name": "twitch", "outbound_bps": 2_000_000 },
                    { "name": "youtube", "outbound_bps": 4_000_000 },
                    { "name": "untracked", "outbound_bps": 9_000_000 }
                ]
            },
            {
                "timestamp_ms": 2000,
                "targets": [
                    { "name": "youtube", "outbound_bps": 0 },
                    { "name": "youtube", "outbound_bps": 8_000_000 }
                ]
            },
            {
                "timestamp_ms": 3000,
                "targets": []
            }
        ]);

        emit.call::<_, ()>(("metrics_history", history.to_string()))
            .unwrap();

        let snap: Object = snapshot.call(()).unwrap();
        let readings: Vec<String> = snap.get("readings").unwrap();
        let series_y: Vec<Vec<f64>> = snap.get("seriesY").unwrap();
        let visits: usize = snap.get("visits").unwrap();

        assert_eq!(readings, vec!["2.00 Mbps", "0 bps", "0 bps"]);
        // twitch: [2M, 0, 0] with max=2M
        assert_y_close(
            &series_y[0],
            &[
                expected_y(2_000_000, 2_000_000),
                expected_y(0, 2_000_000),
                expected_y(0, 2_000_000),
            ],
        );
        // youtube: [4M, 0, 0] with max=4M (first duplicate wins: 0, not 8M)
        assert_y_close(
            &series_y[1],
            &[
                expected_y(4_000_000, 4_000_000),
                expected_y(0, 4_000_000),
                expected_y(0, 4_000_000),
            ],
        );
        // kick: [0, 0, 0] with min=1M
        assert_y_close(
            &series_y[2],
            &[
                expected_y(0, 1_000_000),
                expected_y(0, 1_000_000),
                expected_y(0, 1_000_000),
            ],
        );
        // Exactly 5 target entries across all 3 samples -> 5 visits.
        assert_eq!(visits, 5);

        unmount.call::<_, ()>(()).unwrap();
    });
}

#[test]
fn live_samples_rolling_eviction_and_resize_preserve_semantics() {
    let (_rt, ctx) = new_js_context();
    ctx.with(|ctx| {
        let mount: Function = ctx.globals().get("__mount").unwrap();
        let emit: Function = ctx.globals().get("__emit").unwrap();
        let resize: Function = ctx.globals().get("__resize").unwrap();
        let reset_visits: Function = ctx.globals().get("__resetVisits").unwrap();
        let snapshot: Function = ctx.globals().get("__snapshot").unwrap();
        let unmount: Function = ctx.globals().get("__unmount").unwrap();

        mount
            .call::<_, ()>((vec!["ephemeral".to_string(), "steady".to_string()],))
            .unwrap();

        // Build 300 historical samples:
        // - "ephemeral" appears ONLY at sample 0 (5 Mbps)
        // - "steady" appears at sample 0 (2 Mbps) and sample 150 (3 Mbps)
        let mut history = Vec::with_capacity(300);
        for i in 0..300u64 {
            let mut targets = Vec::new();
            if i == 0 {
                targets.push(json!({ "name": "ephemeral", "outbound_bps": 5_000_000 }));
                targets.push(json!({ "name": "steady", "outbound_bps": 2_000_000 }));
            } else if i == 150 {
                targets.push(json!({ "name": "steady", "outbound_bps": 3_000_000 }));
            }
            history.push(json!({
                "timestamp_ms": 10_000 + i * 1_000,
                "targets": targets,
            }));
        }

        emit.call::<_, ()>(("metrics_history", serde_json::to_string(&history).unwrap()))
            .unwrap();

        let snap: Object = snapshot.call(()).unwrap();
        let readings: Vec<String> = snap.get("readings").unwrap();
        let series_y: Vec<Vec<f64>> = snap.get("seriesY").unwrap();
        assert_eq!(readings, vec!["5.00 Mbps", "3.00 Mbps"]);
        assert_eq!(series_y[0].len(), 300);
        assert_eq!(series_y[1].len(), 300);

        // Duplicate timestamp_ms must be ignored (no eviction, no length growth).
        let dup_sample = json!({
            "timestamp_ms": 10_000 + 299 * 1_000,
            "targets": [{ "name": "steady", "outbound_bps": 9_000_000 }],
        });
        emit.call::<_, ()>(("metrics_sample", dup_sample.to_string()))
            .unwrap();
        let snap: Object = snapshot.call(()).unwrap();
        let readings: Vec<String> = snap.get("readings").unwrap();
        assert_eq!(readings, vec!["5.00 Mbps", "3.00 Mbps"]);

        // Null sample must be ignored cleanly.
        emit.call::<_, ()>(("metrics_sample", "null")).unwrap();

        // Live sample #300 without either target evicts sample 0:
        // - "ephemeral" has no remaining readings in window -> drops to "0 bps"
        // - "steady" still has its reading at original index 150 -> stays "3.00 Mbps"
        reset_visits.call::<_, ()>(()).unwrap();
        let evicting_sample = json!({
            "timestamp_ms": 10_000 + 300 * 1_000,
            "targets": [],
        });
        emit.call::<_, ()>(("metrics_sample", evicting_sample.to_string()))
            .unwrap();

        let snap: Object = snapshot.call(()).unwrap();
        let readings: Vec<String> = snap.get("readings").unwrap();
        let series_y: Vec<Vec<f64>> = snap.get("seriesY").unwrap();
        let visits: usize = snap.get("visits").unwrap();
        assert_eq!(readings, vec!["0 bps", "3.00 Mbps"]);
        assert_eq!(series_y[0].len(), 300);
        assert_eq!(series_y[1].len(), 300);
        assert_eq!(visits, 0);

        // Resize must redraw both canvases with ZERO target visits and identical readings.
        let draw_counts_before: Vec<usize> = snap.get("drawCounts").unwrap();
        reset_visits.call::<_, ()>(()).unwrap();
        resize.call::<_, ()>(()).unwrap();

        let snap_after_resize: Object = snapshot.call(()).unwrap();
        let readings_after: Vec<String> = snap_after_resize.get("readings").unwrap();
        let draw_counts_after: Vec<usize> = snap_after_resize.get("drawCounts").unwrap();
        let visits_after_resize: usize = snap_after_resize.get("visits").unwrap();
        assert_eq!(readings_after, vec!["0 bps", "3.00 Mbps"]);
        assert_eq!(visits_after_resize, 0);
        assert_eq!(draw_counts_after[0], draw_counts_before[0] + 1);
        assert_eq!(draw_counts_after[1], draw_counts_before[1] + 1);

        // A second metrics_history (e.g. SSE reconnect) cleanly replaces prior state.
        let reconnect_history = json!([
            {
                "timestamp_ms": 999_000,
                "targets": [{ "name": "ephemeral", "outbound_bps": 1_500_000 }]
            }
        ]);
        emit.call::<_, ()>(("metrics_history", reconnect_history.to_string()))
            .unwrap();
        let snap_reconnect: Object = snapshot.call(()).unwrap();
        let readings_reconnect: Vec<String> = snap_reconnect.get("readings").unwrap();
        let series_reconnect: Vec<Vec<f64>> = snap_reconnect.get("seriesY").unwrap();
        assert_eq!(readings_reconnect, vec!["1.50 Mbps", "0 bps"]);
        assert_eq!(series_reconnect[0].len(), 1);
        assert_eq!(series_reconnect[1].len(), 1);

        unmount.call::<_, ()>(()).unwrap();
    });
}

#[test]
fn target_visits_scale_linearly_with_sample_target_pairs() {
    let (_rt, ctx) = new_js_context();

    for target_count in [1usize, 5, 10] {
        ctx.with(|ctx| {
            let mount: Function = ctx.globals().get("__mount").unwrap();
            let emit: Function = ctx.globals().get("__emit").unwrap();
            let resize: Function = ctx.globals().get("__resize").unwrap();
            let snapshot: Function = ctx.globals().get("__snapshot").unwrap();
            let unmount: Function = ctx.globals().get("__unmount").unwrap();

            let target_names: Vec<String> =
                (0..target_count).map(|i| format!("target_{i}")).collect();
            mount.call::<_, ()>((target_names.clone(),)).unwrap();

            let mut all_samples = Vec::with_capacity(330);
            let mut total_pairs = 0usize;
            for seq in 0..330usize {
                let mut targets = Vec::new();
                for offset in 0..target_count {
                    let idx = (offset + seq) % target_count;
                    if target_count > 1 && (seq + idx).is_multiple_of(5) {
                        continue;
                    }
                    targets.push(json!({
                        "name": target_names[idx],
                        "outbound_bps": 2_000_000 + (seq * 1_000 + idx * 500),
                    }));
                }
                total_pairs += targets.len();
                all_samples.push(json!({
                    "timestamp_ms": 1_700_000_000_000u64 + (seq as u64) * 1_000,
                    "targets": targets,
                }));
            }

            let history_json = serde_json::to_string(&all_samples[..300]).unwrap();
            emit.call::<_, ()>(("metrics_history", history_json))
                .unwrap();

            for sample in &all_samples[300..] {
                emit.call::<_, ()>(("metrics_sample", serde_json::to_string(sample).unwrap()))
                    .unwrap();
            }

            resize.call::<_, ()>(()).unwrap();

            let snap: Object = snapshot.call(()).unwrap();
            let visits: usize = snap.get("visits").unwrap();
            assert_eq!(
                visits, total_pairs,
                "target visits must equal sample-target pairs for {target_count} targets"
            );

            unmount.call::<_, ()>(()).unwrap();
        });
    }
}
