use crate::{crypto, read_response_bounded, stats::Stats, AppError, AppResult, MAX_UPSTREAM_BYTES};
use chrono::{SecondsFormat, Utc};
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::{json, Value};
use std::{
    cmp::Ordering,
    sync::Arc,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub const DEFAULT_OKX_ORIGIN: &str = "https://web3.okx.com";
pub const NATIVE_TOKEN: &str = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
pub const SOL_NATIVE_OKX: &str = "11111111111111111111111111111111";
pub const SOL_NATIVE_BINANCE: &str = "So11111111111111111111111111111111111111111";
const ZERO_ADDR: &str = "0x0000000000000000000000000000000000000000";
const PREFIX: &str = "/api/v6/dex/aggregator/";
const SLIPPAGE_SCALE: u128 = 100_000_000;

#[derive(Clone)]
pub struct OkxCreds {
    pub api_key: Zeroizing<String>,
    pub secret_key: Zeroizing<String>,
    pub passphrase: Zeroizing<String>,
    pub project_id: Option<Zeroizing<String>>,
}

impl OkxCreds {
    pub fn from_env() -> Option<Self> {
        let e = |k| {
            std::env::var(k)
                .ok()
                .filter(|s| !s.is_empty())
                .map(Zeroizing::new)
        };
        Some(Self {
            api_key: e("OKX_API_KEY")?,
            secret_key: e("OKX_SECRET_KEY")?,
            passphrase: e("OKX_PASSPHRASE")?,
            project_id: e("OKX_PROJECT_ID"),
        })
    }

    pub fn secrets(&self) -> Vec<&str> {
        let mut v = vec![
            self.api_key.as_str(),
            self.secret_key.as_str(),
            self.passphrase.as_str(),
        ];
        if let Some(p) = &self.project_id {
            v.push(p.as_str());
        }
        v
    }
}

pub struct OkxClient {
    http: reqwest::Client,
    origin: String,
    creds: Option<OkxCreds>,
    stats: Arc<Stats>,
}

impl OkxClient {
    pub fn new(origin: String, creds: Option<OkxCreds>, stats: Arc<Stats>) -> AppResult<Self> {
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .pool_idle_timeout(None)
            .tcp_keepalive(Duration::from_secs(60))
            .http2_keep_alive_interval(Duration::from_secs(crate::binance::H2_PING_SECS))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .user_agent(concat!("baw-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| AppError::internal("failed to build OKX client"))?;
        Ok(Self {
            http,
            origin: origin.trim_end_matches('/').to_owned(),
            creds,
            stats,
        })
    }

    pub fn is_configured(&self) -> bool {
        self.creds.is_some()
    }

    async fn get(&self, ep: &str, query: &[(&str, String)]) -> AppResult<Value> {
        if !self.is_configured() {
            return self.get_inner(ep, query).await;
        }
        let started = Instant::now();
        let res = self.get_inner(ep, query).await;
        self.stats
            .record(&format!("okx/{ep}"), elapsed_ms(started), res.is_ok());
        res
    }

    async fn get_inner(&self, ep: &str, query: &[(&str, String)]) -> AppResult<Value> {
        let creds = self.creds.as_ref().ok_or_else(|| {
            AppError::unavailable(
                "OKX credentials not configured (OKX_API_KEY/SECRET_KEY/PASSPHRASE)",
            )
        })?;
        let mut url = url::Url::parse(&format!("{}{PREFIX}{ep}", self.origin))
            .map_err(|_| AppError::internal("invalid OKX URL"))?;
        url.query_pairs_mut()
            .extend_pairs(query.iter().map(|(k, v)| (*k, v.as_str())));
        let target = match url.query() {
            Some(q) if !q.is_empty() => format!("{}?{q}", url.path()),
            _ => url.path().to_owned(),
        };

        let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let sign = crypto::hmac_sha256_b64(
            creds.secret_key.as_bytes(),
            format!("{ts}GET{target}").as_bytes(),
        );
        let mut headers = HeaderMap::new();
        for (k, v) in [
            ("ok-access-key", creds.api_key.as_str()),
            ("ok-access-passphrase", creds.passphrase.as_str()),
            ("ok-access-timestamp", ts.as_str()),
            ("ok-access-sign", sign.as_str()),
        ] {
            let mut hv =
                HeaderValue::from_str(v).map_err(|_| AppError::internal("bad OKX header"))?;
            hv.set_sensitive(true);
            headers.insert(k, hv);
        }
        if let Some(p) = &creds.project_id {
            let mut hv =
                HeaderValue::from_str(p).map_err(|_| AppError::internal("bad OKX header"))?;
            hv.set_sensitive(true);
            headers.insert("ok-access-project", hv);
        }

        let sec = creds.secrets();
        let red = |s: String| crypto::redact_secrets(&s, &sec);
        let resp = self
            .http
            .get(url)
            .headers(headers)
            .send()
            .await
            .map_err(|e| AppError::upstream(red(format!("OKX request failed: {e}"))))?;
        let st = resp.status();
        let body = read_response_bounded(resp, MAX_UPSTREAM_BYTES)
            .await
            .map_err(|e| AppError::upstream(red(format!("OKX read: {e}"))))?;
        if !st.is_success() {
            let snip = String::from_utf8_lossy(&body[..body.len().min(256)]);
            return Err(AppError::upstream(red(format!(
                "OKX HTTP {}: {snip}",
                st.as_u16()
            ))));
        }
        let v: Value =
            serde_json::from_slice(&body).map_err(|_| AppError::upstream("bad OKX JSON"))?;
        if v["code"].as_str() != Some("0") {
            return Err(AppError::upstream(red(format!(
                "OKX error {}: {}",
                v["code"].as_str().unwrap_or("?"),
                v["msg"].as_str().unwrap_or("err")
            ))));
        }
        v["data"]
            .as_array()
            .and_then(|a| a.first())
            .cloned()
            .ok_or_else(|| AppError::upstream("OKX empty data"))
    }

    pub async fn quote(
        &self,
        chain: &str,
        from: &str,
        to: &str,
        amount: &str,
        slip: Option<&str>,
        impact: Option<&str>,
    ) -> AppResult<Value> {
        let mut q = base_query(chain, from, to, amount, impact);
        if let Some(s) = slip.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto")) {
            q.push(("slippagePercent", s.to_owned()));
        }
        self.get("quote", &q).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn swap(
        &self,
        chain: &str,
        from: &str,
        to: &str,
        amount: &str,
        slip: &str,
        sender: &str,
        receiver: Option<&str>,
        impact: Option<&str>,
    ) -> AppResult<Value> {
        let mut q = base_query(chain, from, to, amount, impact);
        q.extend([
            ("slippagePercent", slip.to_owned()),
            ("userWalletAddress", sender.to_owned()),
            ("swapReceiverAddress", receiver.unwrap_or(sender).to_owned()),
            ("autoSlippage", "false".into()),
        ]);
        self.get("swap", &q).await
    }

    pub async fn approve_transaction(
        &self,
        chain: &str,
        token: &str,
        amount: &str,
    ) -> AppResult<Value> {
        let chain_idx = to_okx_chain(chain);
        let q = [
            ("chainIndex", chain_idx.to_owned()),
            ("tokenContractAddress", normalize_token(chain_idx, token)),
            ("approveAmount", amount.to_owned()),
        ];
        self.get("approve-transaction", &q).await
    }

    pub async fn warmup(&self) -> Value {
        let s = Instant::now();
        if !self.is_configured() {
            return json!({"configured": false, "ok": false, "ms": 0.0, "error": "OKX not configured"});
        }
        match self
            .http
            .head(format!("{}{PREFIX}quote", self.origin))
            .send()
            .await
        {
            Ok(r) => json!({
                "configured": true,
                "ok": true,
                "status": r.status().as_u16(),
                "ms": elapsed_ms(s)
            }),
            Err(e) => {
                let sec = self
                    .creds
                    .as_ref()
                    .map(OkxCreds::secrets)
                    .unwrap_or_default();
                json!({
                    "configured": true,
                    "ok": false,
                    "ms": elapsed_ms(s),
                    "error": crypto::redact_secrets(&e.to_string(), &sec)
                })
            }
        }
    }
}

fn base_query(
    chain: &str,
    from: &str,
    to: &str,
    amount: &str,
    impact: Option<&str>,
) -> Vec<(&'static str, String)> {
    let chain_idx = to_okx_chain(chain);
    let mut q = vec![
        ("chainIndex", chain_idx.to_owned()),
        ("fromTokenAddress", normalize_token(chain_idx, from)),
        ("toTokenAddress", normalize_token(chain_idx, to)),
        ("amount", amount.to_owned()),
        ("swapMode", "exactIn".into()),
    ];
    if let Some(p) = impact.filter(|s| !s.is_empty()) {
        q.push(("priceImpactProtectionPercent", p.to_owned()));
    }
    q
}

pub fn to_okx_chain(chain: &str) -> &str {
    let c = chain.trim();
    if is_solana(c) {
        "501"
    } else {
        c
    }
}

pub fn to_binance_chain(chain: &str) -> &str {
    let c = chain.trim();
    if is_solana(c) {
        "CT_501"
    } else {
        c
    }
}

pub fn is_solana(chain: &str) -> bool {
    let c = chain.trim();
    c == "501" || c.eq_ignore_ascii_case("CT_501") || c.eq_ignore_ascii_case("solana")
}

pub fn is_sol_native_alias(raw: &str) -> bool {
    let r = raw.trim();
    r.eq_ignore_ascii_case("native")
        || r == SOL_NATIVE_OKX
        || r == SOL_NATIVE_BINANCE
        || r.eq_ignore_ascii_case(ZERO_ADDR)
        || r.eq_ignore_ascii_case(NATIVE_TOKEN)
}

pub fn normalize_token(chain: &str, raw: &str) -> String {
    let r = raw.trim();
    if is_solana(chain) {
        return if is_sol_native_alias(r) {
            SOL_NATIVE_OKX
        } else {
            r
        }
        .to_owned();
    }
    if r.eq_ignore_ascii_case(ZERO_ADDR) || r.eq_ignore_ascii_case("native") {
        NATIVE_TOKEN.to_owned()
    } else if r.starts_with("0x") || r.starts_with("0X") {
        r.to_ascii_lowercase()
    } else {
        r.to_owned()
    }
}

pub fn is_native(chain: &str, raw: &str) -> bool {
    let norm = normalize_token(chain, raw);
    norm == NATIVE_TOKEN || norm == SOL_NATIVE_OKX
}

pub fn native_decimals(chain: &str) -> u8 {
    if is_solana(chain) {
        9
    } else {
        18
    }
}

pub fn decimal_to_base_units(raw: &str, decimals: u8) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() || decimals > 36 || t.len() > 128 {
        return Err("invalid amount or decimals".into());
    }
    let (w, f) = match t.split_once('.') {
        Some((w, f)) if !f.is_empty() => (w, f),
        Some(_) => return Err("invalid decimal amount".into()),
        None => (t, ""),
    };
    let ok = !w.is_empty()
        && w.bytes().all(|b| b.is_ascii_digit())
        && f.bytes().all(|b| b.is_ascii_digit())
        && f.len() <= usize::from(decimals);
    if !ok {
        return Err("invalid decimal amount".into());
    }
    let digits = format!("{w}{f}{}", "0".repeat(usize::from(decimals) - f.len()));
    let out = digits.trim_start_matches('0');
    if out.is_empty() {
        Err("amount must be positive".into())
    } else {
        Ok(out.to_owned())
    }
}

/// Parse a percentage in `(0, 100)` with up to 8 fractional digits into exact `10^-8` scaled integer units.
fn parse_percent_scaled(raw: &str, allow_hundred: bool) -> Result<u128, String> {
    let units = decimal_to_base_units(raw, 8).map_err(|_| format!("invalid percentage '{raw}'"))?;
    let n: u128 = units
        .parse()
        .map_err(|_| format!("percentage '{raw}' overflow"))?;
    let max = 100 * SLIPPAGE_SCALE;
    if n == 0 || (allow_hundred && n > max) || (!allow_hundred && n >= max) {
        return Err(format!("percentage '{raw}' out of range (expected 0..100)"));
    }
    Ok(n)
}

/// Validate and canonicalize a slippage percentage string in `(0, 100)` without floating-point noise.
pub fn normalize_slippage_percent(raw: &str) -> Result<String, String> {
    let n = parse_percent_scaled(raw, false)?;
    base_units_to_decimal(&n.to_string(), 8).ok_or_else(|| "invalid slippage".into())
}

/// Validate a price-impact protection percentage in `(0, 100]`.
pub fn normalize_impact_percent(raw: &str) -> Result<String, String> {
    let n = parse_percent_scaled(raw, true)?;
    base_units_to_decimal(&n.to_string(), 8).ok_or_else(|| "invalid price impact percentage".into())
}

/// Convert a percentage in `(0, 100)` into Binance's exact decimal ratio in `(0, 1)` (e.g. `"1.1"` -> `"0.011"`).
pub fn percent_to_ratio_decimal(raw: &str) -> Result<String, String> {
    let n = parse_percent_scaled(raw, false)?;
    let full = format!("0.{n:010}");
    Ok(full.trim_end_matches('0').to_owned())
}

/// Convert raw integer base units into an exact canonical decimal string without `f64` precision loss.
pub fn base_units_to_decimal(units: &str, decimals: u8) -> Option<String> {
    let t = units.trim();
    if t.is_empty() || decimals > 36 || !t.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let u = t.trim_start_matches('0');
    if u.is_empty() {
        return Some("0".to_owned());
    }
    let dec = usize::from(decimals);
    if dec == 0 {
        return Some(u.to_owned());
    }
    let padded = format!("{u:0>width$}", width = dec + 1);
    let (whole, frac) = padded.split_at(padded.len() - dec);
    let whole_norm = {
        let w = whole.trim_start_matches('0');
        if w.is_empty() {
            "0"
        } else {
            w
        }
    };
    let frac_norm = frac.trim_end_matches('0');
    if frac_norm.is_empty() {
        Some(whole_norm.to_owned())
    } else {
        Some(format!("{whole_norm}.{frac_norm}"))
    }
}

/// Exact arbitrary-precision comparison of two non-negative decimal strings.
pub fn cmp_nonneg_decimals(a: &str, b: &str) -> Option<Ordering> {
    fn split_decimal(s: &str) -> Option<(&str, &str)> {
        let t = s.trim();
        if t.is_empty() {
            return None;
        }
        let (w, f) = match t.split_once('.') {
            Some((w, f)) if !w.is_empty() && !f.is_empty() => (w, f),
            Some(_) => return None,
            None => (t, ""),
        };
        if !w.bytes().all(|c| c.is_ascii_digit()) || !f.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        Some((w.trim_start_matches('0'), f.trim_end_matches('0')))
    }
    let (aw, af) = split_decimal(a)?;
    let (bw, bf) = split_decimal(b)?;
    Some(
        aw.len()
            .cmp(&bw.len())
            .then_with(|| aw.cmp(bw))
            .then_with(|| af.cmp(bf)),
    )
}

pub fn elapsed_ms(started: Instant) -> f64 {
    (started.elapsed().as_secs_f64() * 1000.0 * 100.0).round() / 100.0
}
