//! Rolling per-endpoint upstream latency, so the hot path can be tuned from measurements.
//! Each endpoint keeps its last `WINDOW` samples in a fixed ring; recording is O(1) under a short lock.

use chrono::{SecondsFormat, Utc};
use serde_json::{json, Map, Value};
use std::{collections::BTreeMap, sync::Mutex};

const WINDOW: usize = 256;

#[derive(Default)]
struct Series {
    ring: Vec<f64>,
    next: usize,
    count: u64,
    errors: u64,
    last_ms: f64,
}

pub struct Stats {
    inner: Mutex<(String, BTreeMap<String, Series>)>,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            inner: Mutex::new((now(), BTreeMap::new())),
        }
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn pct(sorted: &[f64], p: f64) -> f64 {
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[i]
}

impl Stats {
    pub fn record(&self, key: &str, ms: f64, ok: bool) {
        let mut g = self.inner.lock().expect("stats lock");
        if !g.1.contains_key(key) {
            g.1.insert(key.to_owned(), Series::default());
        }
        let Some(s) = g.1.get_mut(key) else { return };
        if s.ring.len() < WINDOW {
            s.ring.push(ms);
        } else {
            s.ring[s.next] = ms;
        }
        s.next = (s.next + 1) % WINDOW;
        s.count += 1;
        s.errors += u64::from(!ok);
        s.last_ms = ms;
    }

    pub fn snapshot(&self) -> Value {
        let g = self.inner.lock().expect("stats lock");
        let mut eps = Map::new();
        for (k, s) in &g.1 {
            let mut v = s.ring.clone();
            v.sort_by(f64::total_cmp);
            eps.insert(
                k.clone(),
                json!({
                    "count": s.count,
                    "errors": s.errors,
                    "last_ms": s.last_ms,
                    "p50_ms": pct(&v, 0.50),
                    "p95_ms": pct(&v, 0.95),
                    "max_ms": v[v.len() - 1],
                    "window": v.len(),
                }),
            );
        }
        json!({"since": g.0, "window": WINDOW, "endpoints": eps})
    }

    pub fn reset(&self) {
        *self.inner.lock().expect("stats lock") = (now(), BTreeMap::new());
    }
}

/// Short stable name for an upstream path: query dropped, Binance prefixes folded.
pub fn binance_key(path: &str) -> String {
    let p = path.split('?').next().unwrap_or(path);
    for (prefix, tag) in [
        (
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/",
            "binance/",
        ),
        (
            "/bapi/defi/v1/public/wallet-direct/web-dex/agent/",
            "binance-dex/",
        ),
        ("/bapi/defi/v2/public/wallet-direct/agent/", "binance-tx/"),
    ] {
        if let Some(rest) = p.strip_prefix(prefix) {
            return format!("{tag}{rest}");
        }
    }
    format!("binance{p}")
}
