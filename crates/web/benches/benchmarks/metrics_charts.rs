use criterion::{BenchmarkId, Criterion, Throughput};
use rquickjs::{Context, Function, Runtime};
use serde_json::json;
use std::hint::black_box;
use std::time::{Duration, Instant};

const METRICS_CHARTS_JS: &str = include_str!("../../static/metrics-charts.js");
const HISTORY_SAMPLES: usize = 300;
const LIVE_UPDATES: usize = 30;
const TARGET_COUNTS: &[usize] = &[1, 5, 10];

const HARNESS_JS: &str = r#"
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

  const noopContext = {
    font: "",
    strokeStyle: "",
    fillStyle: "",
    lineWidth: 1,
    scale() {},
    clearRect() {},
    measureText() {
      return { width: 42 };
    },
    beginPath() {},
    moveTo() {},
    lineTo() {},
    stroke() {},
    fillText() {},
    fillRect() {},
  };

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
  globalThis.__countVisits = false;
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
    if (globalThis.__countVisits && parsed) {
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
    const canvas = {
      width: 0,
      height: 0,
      getBoundingClientRect() {
        return { width: 320, height: 112 };
      },
      getContext() {
        return noopContext;
      },
    };
    return {
      dataset: { targetMetric: name },
      _bitrateEl: bitrateEl,
      querySelector(selector) {
        if (selector === "[data-bitrate-out]") return bitrateEl;
        if (selector === "canvas") return canvas;
        return null;
      },
    };
  }

  globalThis.__mountMetrics = function (targetNames) {
    const ElementCtor = customElements.get("rtmp-metrics");
    const el = new ElementCtor();
    el._cards = targetNames.map(makeCard);
    el.connectedCallback();
    return {
      el,
      es: globalThis.__activeEventSource,
      cards: el._cards,
    };
  };

  globalThis.__runWorkload = function (targetNames, historyJson, liveJsons, countVisits) {
    globalThis.__countVisits = Boolean(countVisits);
    globalThis.__targetVisits = 0;
    const mounted = globalThis.__mountMetrics(targetNames);
    mounted.es.emit("metrics_history", historyJson);
    for (let i = 0; i < liveJsons.length; i += 1) {
      mounted.es.emit("metrics_sample", liveJsons[i]);
    }
    window.dispatchResize();
    const readings = mounted.cards.map((card) => card._bitrateEl.textContent);
    mounted.el.disconnectedCallback();
    globalThis.__countVisits = false;
    return {
      visits: globalThis.__targetVisits,
      readings,
    };
  };
})();
"#;

fn format_rate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.2} Mbps", bps as f64 / 1_000_000.0)
    } else if bps >= 1_000 {
        format!("{} Kbps", ((bps as f64) / 1_000.0).round() as u64)
    } else {
        format!("{bps} bps")
    }
}

fn synthetic_sample(seq: usize, target_names: &[String]) -> serde_json::Value {
    let target_count = target_names.len();
    let mut targets = Vec::with_capacity(target_count);
    for offset in 0..target_count {
        let idx = if seq.is_multiple_of(2) {
            (offset + seq) % target_count
        } else {
            (target_count - 1 - ((offset + seq) % target_count)) % target_count
        };
        let is_missing = if target_count > 1 {
            (seq + idx).is_multiple_of(5)
        } else {
            seq.is_multiple_of(7)
        };
        if is_missing {
            continue;
        }
        let outbound_bps = 2_000_000u64 + ((seq * 131 + idx * 997) % 4_000_000) as u64;
        targets.push(json!({
            "name": target_names[idx],
            "outbound_bps": outbound_bps,
        }));
    }

    json!({
        "timestamp_ms": 1_700_000_000_000u64 + (seq as u64) * 1_000,
        "ingest_bps": 6_000_000u64,
        "ingest_bytes": (seq as u64 + 1) * 750_000,
        "egress_bytes": (seq as u64 + 1) * 750_000 * (targets.len() as u64),
        "webhooks_received": 0,
        "webhooks_rejected": 0,
        "automations_executed": 0,
        "automations_failed": 0,
        "chat_messages_received": 0,
        "targets": targets,
    })
}

fn build_fixture(target_count: usize) -> (Vec<String>, String, Vec<String>, Vec<String>, usize) {
    let target_names: Vec<String> = (0..target_count).map(|i| format!("target_{i}")).collect();
    let mut all_samples = Vec::with_capacity(HISTORY_SAMPLES + LIVE_UPDATES);
    let mut total_pairs = 0usize;

    for seq in 0..(HISTORY_SAMPLES + LIVE_UPDATES) {
        let sample = synthetic_sample(seq, &target_names);
        total_pairs += sample["targets"].as_array().map_or(0, Vec::len);
        all_samples.push(sample);
    }

    let history_json =
        serde_json::to_string(&all_samples[..HISTORY_SAMPLES]).expect("serialize history");
    let live_jsons: Vec<String> = all_samples[HISTORY_SAMPLES..]
        .iter()
        .map(|sample| serde_json::to_string(sample).expect("serialize live sample"))
        .collect();

    let window = &all_samples[all_samples.len().saturating_sub(HISTORY_SAMPLES)..];
    let expected_readings: Vec<String> = target_names
        .iter()
        .map(|name| {
            let latest_bps = window
                .iter()
                .rev()
                .find_map(|sample| {
                    sample["targets"]
                        .as_array()
                        .and_then(|targets| {
                            targets
                                .iter()
                                .find(|t| t["name"].as_str() == Some(name.as_str()))
                        })
                        .and_then(|t| t["outbound_bps"].as_u64())
                })
                .unwrap_or(0);
            format_rate(latest_bps)
        })
        .collect();

    (
        target_names,
        history_json,
        live_jsons,
        expected_readings,
        total_pairs,
    )
}

pub fn register(criterion: &mut Criterion) {
    let runtime = Runtime::new().expect("create QuickJS runtime");
    let context = Context::full(&runtime).expect("create QuickJS context");

    context.with(|ctx| {
        ctx.eval::<(), _>(HARNESS_JS)
            .expect("evaluate metrics charts benchmark harness");
        ctx.eval::<(), _>(METRICS_CHARTS_JS)
            .expect("evaluate metrics-charts.js");
    });

    let mut group = criterion.benchmark_group("bench_metrics_target_render");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));

    for &target_count in TARGET_COUNTS {
        let (target_names, history_json, live_jsons, expected_readings, total_pairs) =
            build_fixture(target_count);

        // Functional verification & target-visit count check (scripting only, no canvas painting).
        let visits = context.with(|ctx| {
            let run: Function = ctx
                .globals()
                .get("__runWorkload")
                .expect("get __runWorkload");
            let result: rquickjs::Object = run
                .call((
                    target_names.clone(),
                    history_json.clone(),
                    live_jsons.clone(),
                    true,
                ))
                .expect("run verification workload");
            let readings: Vec<String> = result.get("readings").expect("get readings");
            assert_eq!(
                readings, expected_readings,
                "rendered target bitrate readings must match expected latest values"
            );
            result.get::<_, usize>("visits").expect("get visits")
        });
        eprintln!(
            "metrics_charts [{target_count} targets]: target_visits={visits} (sample_target_pairs={total_pairs}, ratio={:.2}x)",
            visits as f64 / total_pairs as f64
        );
        assert_eq!(
            visits, total_pairs,
            "target visits must scale linearly (1:1) with sample-target pairs"
        );
        let _ = black_box((visits, total_pairs));

        group.throughput(Throughput::Elements(total_pairs as u64));
        group.bench_with_input(
            BenchmarkId::new(
                "samples_300_plus_30_live",
                format!("{target_count}_targets"),
            ),
            &target_count,
            |b, _| {
                b.iter_custom(|iters| {
                    context.with(|ctx| {
                        let run: Function = ctx
                            .globals()
                            .get("__runWorkload")
                            .expect("get __runWorkload");
                        let start = Instant::now();
                        for _ in 0..iters {
                            let result: rquickjs::Object = run
                                .call((
                                    target_names.clone(),
                                    history_json.clone(),
                                    live_jsons.clone(),
                                    false,
                                ))
                                .expect("run benchmark workload");
                            black_box(result);
                        }
                        start.elapsed()
                    })
                });
            },
        );
    }

    group.finish();
}
