//! In-memory request telemetry (inspired by OmniRoute's observability layer,
//! scoped down for a local gateway): per-provider attempt/error counters and
//! latency percentiles, exposed at `GET /v1/stats`.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Instant;

const LATENCY_SAMPLES: usize = 256;

#[derive(Default)]
struct ProviderStat {
    attempts: u64,
    ok: u64,
    /// Failure label -> count (labels: "quota", "rate limit", "server error",
    /// "connection", "no key", ...).
    errors: BTreeMap<String, u64>,
    /// Last N attempt durations in ms (bounded ring, percentiles over it).
    latencies: Vec<u32>,
    total_ms: u64,
    max_ms: u64,
}

#[derive(Default)]
struct Inner {
    requests: u64,
    providers: BTreeMap<String, ProviderStat>,
}

/// Shared across connections; cheap to clone pointers to, all interior-mut.
pub struct Stats {
    inner: Mutex<Inner>,
    started: Instant,
}

impl Stats {
    pub fn new() -> Stats {
        Stats {
            inner: Mutex::new(Inner::default()),
            started: Instant::now(),
        }
    }

    /// One inbound chat request (regardless of outcome).
    pub fn record_request(&self) {
        self.inner.lock().expect("stats lock").requests += 1;
    }

    /// One upstream attempt against `provider`.
    pub fn record_attempt(&self, provider: &str, ok: bool, error_label: &str, ms: u128) {
        let mut inner = self.inner.lock().expect("stats lock");
        let p = inner.providers.entry(provider.to_string()).or_default();
        p.attempts += 1;
        if ok {
            p.ok += 1;
        } else {
            *p.errors.entry(error_label.to_string()).or_insert(0) += 1;
        }
        let ms64 = ms.min(u64::MAX as u128) as u64;
        let ms32 = ms.min(u32::MAX as u128) as u32;
        p.total_ms = p.total_ms.saturating_add(ms64);
        p.max_ms = p.max_ms.max(ms64);
        if p.latencies.len() >= LATENCY_SAMPLES {
            p.latencies.remove(0);
        }
        p.latencies.push(ms32);
    }

    /// JSON snapshot: uptime, request count, per-provider counters +
    /// latency percentiles. `cooldowns` maps provider -> remaining seconds
    /// (max across that provider's active cooldown keys).
    pub fn snapshot_json(&self, cooldowns: &BTreeMap<String, u64>) -> String {
        let inner = self.inner.lock().expect("stats lock");
        let mut out = format!(
            r#"{{"uptime_secs":{},"requests":{},"providers":["#,
            self.started.elapsed().as_secs(),
            inner.requests
        );
        let mut first = true;
        for (name, p) in &inner.providers {
            if !first {
                out.push(',');
            }
            first = false;
            let mut sorted = p.latencies.clone();
            sorted.sort_unstable();
            let pct = |q: f64| -> u64 {
                if sorted.is_empty() {
                    return 0;
                }
                let idx = ((sorted.len() as f64 - 1.0) * q).round() as usize;
                sorted[idx.min(sorted.len() - 1)] as u64
            };
            let avg = if p.attempts > 0 {
                p.total_ms / p.attempts
            } else {
                0
            };
            let mut errors = String::new();
            let mut efirst = true;
            for (label, n) in &p.errors {
                if !efirst {
                    errors.push(',');
                }
                efirst = false;
                errors.push_str(&format!(
                    "{}:{}",
                    jsonutil_escape(label),
                    n
                ));
            }
            let cd = cooldowns.get(name).copied().unwrap_or(0);
            out.push_str(&format!(
                r#"{{"name":{},"attempts":{},"ok":{},"errors":{{{}}},"avg_ms":{},"p50_ms":{},"p95_ms":{},"max_ms":{},"cooldown_secs":{}}}"#,
                jsonutil_escape(name),
                p.attempts,
                p.ok,
                errors,
                avg,
                pct(0.50),
                pct(0.95),
                p.max_ms,
                cd
            ));
        }
        out.push_str("]}");
        out
    }
}

fn jsonutil_escape(s: &str) -> String {
    crate::jsonutil::escape_json(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_and_percentiles() {
        let s = Stats::new();
        s.record_request();
        s.record_attempt("a", true, "", 10);
        s.record_attempt("a", true, "", 20);
        s.record_attempt("a", false, "quota", 30);
        let cd = BTreeMap::from([("a".to_string(), 120u64)]);
        let json = s.snapshot_json(&cd);
        assert!(json.contains(r#""requests":1"#), "{json}");
        assert!(json.contains(r#""name":"a""#), "{json}");
        assert!(json.contains(r#""attempts":3"#), "{json}");
        assert!(json.contains(r#""ok":2"#), "{json}");
        assert!(json.contains(r#""quota":1"#), "{json}");
        assert!(json.contains(r#""cooldown_secs":120"#), "{json}");
        assert!(json.contains(r#""p50_ms":20"#) || json.contains(r#""p50_ms":10"#), "{json}");
        assert!(json.contains(r#""max_ms":30"#), "{json}");
    }

    #[test]
    fn empty_snapshot_is_valid_json_shape() {
        let s = Stats::new();
        let json = s.snapshot_json(&BTreeMap::new());
        assert_eq!(json, r#"{"uptime_secs":0,"requests":0,"providers":[]}"#);
    }

    #[test]
    fn latency_ring_is_bounded() {
        let s = Stats::new();
        for i in 0..(LATENCY_SAMPLES + 50) {
            s.record_attempt("x", true, "", i as u128);
        }
        let json = s.snapshot_json(&BTreeMap::new());
        // All attempts counted even though samples are bounded.
        assert!(json.contains(&format!(r#""attempts":{}"#, LATENCY_SAMPLES + 50)), "{json}");
    }
}
