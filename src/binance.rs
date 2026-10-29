use crate::{
    crypto,
    okx::{self, elapsed_ms},
    read_response_bounded,
    stats::{self, Stats},
    str_opt, str_req, str_req_any, val_str_any, val_str_opt, val_str_req, val_str_req_any,
    AppError, AppResult, MAX_UPSTREAM_BYTES,
};
use chrono::Utc;
use reqwest::{
    header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, COOKIE, SET_COOKIE},
    Method,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio::sync::Mutex as AsyncMutex;
use zeroize::Zeroizing;

pub const DEFAULT_BINANCE_ORIGIN: &str = "https://www.binance.com";
const API: &str = "/bapi/defi/v1/public/wallet-direct/agent-wallet";
const DEX: &str = "/bapi/defi/v1/public/wallet-direct/web-dex/agent";
const TX: &str = "/bapi/defi/v2/public/wallet-direct/agent";
const VER: &str = "1.13.1";
/// HTTP/2 PING cadence that keeps idle upstream connections warm, so a trigger after a long wait
/// skips the TCP + TLS handshake.
pub const H2_PING_SECS: u64 = 30;

#[derive(Clone)]
struct PendingLogin {
    qr_code_id: String,
    code_verifier: Zeroizing<String>,
    pending_session_id: Zeroizing<String>,
    expire_at_ms: Option<i64>,
}

#[derive(Default)]
struct WalletState {
    client_id: String,
    session_id: Zeroizing<String>,
    addresses: BTreeMap<String, String>,
    pending_login: Option<PendingLogin>,
    last_keepalive: Option<String>,
    session_expire_time: Option<Value>,
    inactive_sign_out_time: Option<Value>,
    sign_in_max_time: Option<Value>,
    dev_mode: Option<Value>,
}

pub struct WalletClient {
    pub name: String,
    pub profile_dir: PathBuf,
    http: reqwest::Client,
    origin: String,
    key: Zeroizing<[u8; 32]>,
    state: RwLock<WalletState>,
    persist_lock: AsyncMutex<()>,
    /// Binance rejects a second transaction from the same wallet while one is between preview and
    /// execute (error 351716), so writes from one wallet queue here instead of failing.
    write_lock: AsyncMutex<()>,
    stats: Arc<Stats>,
}

impl WalletClient {
    pub fn new(
        name: String,
        profile_dir: PathBuf,
        origin: String,
        instance_id: &str,
        key: Zeroizing<[u8; 32]>,
        session: crypto::SessionData,
        stats: Arc<Stats>,
    ) -> AppResult<Self> {
        let (sys_ver, host) = crypto::system_info();
        let mut defaults = HeaderMap::new();
        defaults.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        for (k, v) in [
            ("agentclientsystem", sys_ver.as_str()),
            ("agentclientmac", instance_id),
            ("device_name", host.as_str()),
            ("system_lang", "en-US"),
            ("timezone", "UTC"),
            ("system_version", sys_ver.as_str()),
            ("version_code", VER),
            ("clientversion", VER),
            ("agentclienttype", "AGENT_CLI"),
            ("agentclientversion", VER),
        ] {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                defaults.insert(hn, hv);
            }
        }
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .tcp_nodelay(true)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .pool_idle_timeout(None)
            .tcp_keepalive(Duration::from_secs(60))
            .http2_keep_alive_interval(Duration::from_secs(H2_PING_SECS))
            .http2_keep_alive_timeout(Duration::from_secs(10))
            .http2_keep_alive_while_idle(true)
            .default_headers(defaults)
            .user_agent(concat!("baw-rs/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| AppError::internal("failed to build wallet HTTP client"))?;

        Ok(Self {
            name,
            profile_dir,
            http,
            origin: origin.trim_end_matches('/').to_owned(),
            key,
            state: RwLock::new(WalletState {
                client_id: session.client_id,
                session_id: session.session_id,
                ..Default::default()
            }),
            persist_lock: AsyncMutex::new(()),
            write_lock: AsyncMutex::new(()),
            stats,
        })
    }

    pub fn is_online(&self) -> bool {
        !self.state.read().expect("lock").session_id.is_empty()
    }

    pub fn has_pending_login(&self) -> bool {
        self.state.read().expect("lock").pending_login.is_some()
    }

    pub fn update_session_from_disk(&self, session: Option<crypto::SessionData>) {
        let mut g = self.state.write().expect("lock");
        match session {
            Some(s) => {
                if g.client_id != s.client_id || *g.session_id != *s.session_id {
                    g.addresses.clear();
                }
                g.client_id = s.client_id;
                g.session_id = s.session_id;
            }
            None if g.pending_login.is_none() => {
                if g.client_id.is_empty() {
                    g.client_id = crypto::random_uuid_v4();
                }
                g.session_id = Zeroizing::new(String::new());
                g.addresses.clear();
            }
            None => {}
        }
    }

    async fn persist_current_session(&self) -> Result<(), String> {
        let _guard = self.persist_lock.lock().await;
        let (cid, sid) = {
            let g = self.state.read().expect("lock");
            (g.client_id.clone(), g.session_id.clone())
        };
        let dir = self.profile_dir.clone();
        let key = self.key.clone();
        tokio::task::spawn_blocking(move || {
            let s = (!sid.is_empty()).then_some(sid.as_str());
            crypto::save_session_file_atomic(&dir, &cid, s, &key)
        })
        .await
        .map_err(|e| format!("persist task join error: {e}"))?
    }

    async fn clear_session_if_matches(&self, expected: &[&str]) {
        let cleared = {
            let mut g = self.state.write().expect("lock");
            if !g.session_id.is_empty()
                && expected
                    .iter()
                    .any(|e| !e.is_empty() && *g.session_id == *e)
            {
                g.session_id = Zeroizing::new(String::new());
                g.addresses.clear();
                true
            } else {
                false
            }
        };
        if cleared && self.profile_dir.join("session.json").exists() {
            if let Err(e) = self.persist_current_session().await {
                eprintln!("baw-rs session clear persist error ({}): {e}", self.name);
            }
        }
    }

    pub fn summary(&self) -> Value {
        let g = self.state.read().expect("lock");
        json!({
            "name": self.name,
            "online": !g.session_id.is_empty(),
            "addresses": g.addresses,
            "lastKeepalive": g.last_keepalive,
            "sessionExpireTime": g.session_expire_time,
            "inactiveSignOutTime": g.inactive_sign_out_time,
            "signInMaxTime": g.sign_in_max_time,
            "devMode": g.dev_mode.as_ref().map(dev_mode_view),
        })
    }

    pub fn dev_mode_known(&self) -> bool {
        self.state.read().expect("lock").dev_mode.is_some()
    }

    pub fn cached_addresses(&self) -> BTreeMap<String, String> {
        self.state.read().expect("lock").addresses.clone()
    }

    pub async fn resolve_address(&self, chain_id: &str) -> AppResult<String> {
        let cid = okx::to_binance_chain(chain_id);
        if let Some(a) = self.state.read().expect("lock").addresses.get(cid).cloned() {
            return Ok(a);
        }
        let mut map = self.refresh_addresses().await?;
        map.remove(cid).ok_or_else(|| {
            AppError::not_found(format!(
                "wallet {} has no address for chain {cid}",
                self.name
            ))
        })
    }

    async fn raw_request(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        require_auth: bool,
        auth_override: Option<&str>,
    ) -> AppResult<(Value, Option<String>)> {
        // A signed-out wallet is refused locally; only requests that reach Binance are timed.
        let local_refusal = require_auth && auth_override.is_none() && !self.is_online();
        let started = Instant::now();
        let res = self
            .raw_request_inner(method, path, body, require_auth, auth_override)
            .await;
        if !local_refusal {
            self.stats
                .record(&stats::binance_key(path), elapsed_ms(started), res.is_ok());
        }
        res
    }

    async fn raw_request_inner(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        require_auth: bool,
        auth_override: Option<&str>,
    ) -> AppResult<(Value, Option<String>)> {
        let (client_id, session_id) = {
            let g = self.state.read().expect("lock");
            let sid = match auth_override {
                Some(s) => Zeroizing::new(s.to_owned()),
                None => g.session_id.clone(),
            };
            (g.client_id.clone(), sid)
        };
        if require_auth && session_id.is_empty() {
            return Err(AppError::unauthorized(format!(
                "wallet '{}' is not signed in",
                self.name
            )));
        }

        let mut headers = HeaderMap::new();
        let mut cid =
            HeaderValue::from_str(&client_id).map_err(|_| AppError::internal("bad cid"))?;
        cid.set_sensitive(true);
        headers.insert("agentclientid", cid.clone());
        headers.insert("bnc-uuid", cid);
        headers.insert(
            "x-trace-id",
            HeaderValue::from_str(&crypto::random_trace_id()).unwrap(),
        );
        if !session_id.is_empty() {
            let ck = Zeroizing::new(format!("agentSessionId={}", *session_id));
            let mut hv =
                HeaderValue::from_str(&ck).map_err(|_| AppError::internal("bad cookie"))?;
            hv.set_sensitive(true);
            headers.insert(COOKIE, hv);
        }

        let mut req = self
            .http
            .request(method, format!("{}{path}", self.origin))
            .headers(headers);
        if let Some(b) = body {
            req = req.json(b);
        }
        let mut secs: Vec<String> = if session_id.is_empty() {
            vec![]
        } else {
            vec![(*session_id).clone()]
        };
        let red = |s: String, list: &[String]| {
            let refs: Vec<&str> = list.iter().map(String::as_str).collect();
            crypto::redact_secrets(&s, &refs)
        };
        let resp = req
            .send()
            .await
            .map_err(|e| AppError::upstream(red(format!("Binance: {e}"), &secs)))?;
        let status = resp.status();
        let new_cookie = extract_session_cookie(resp.headers());
        if let Some(nc) = &new_cookie {
            secs.push(nc.clone());
        }
        let bytes = read_response_bounded(resp, MAX_UPSTREAM_BYTES)
            .await
            .map_err(|e| AppError::upstream(red(format!("Binance read: {e}"), &secs)))?;
        if !status.is_success() {
            let snip = String::from_utf8_lossy(&bytes[..bytes.len().min(256)]);
            return Err(AppError::upstream(red(
                format!("Binance HTTP {}: {snip}", status.as_u16()),
                &secs,
            )));
        }
        let v: Value =
            serde_json::from_slice(&bytes).map_err(|_| AppError::upstream("bad Binance JSON"))?;
        let code = v["code"].as_str().unwrap_or("");
        if code == "100001005" && auth_override.is_none() {
            self.clear_session_if_matches(&[&session_id]).await;
            let msg = v["message"].as_str().unwrap_or("err");
            return Err(AppError::unauthorized(red(
                format!("Binance error {code}: {msg}"),
                &secs,
            )));
        }
        if auth_override.is_none() && !session_id.is_empty() {
            if let Some(rot) = new_cookie
                .as_ref()
                .filter(|s| crypto::is_valid_header_token(s))
            {
                let changed = {
                    let mut g = self.state.write().expect("lock");
                    if *g.session_id == *session_id && *g.session_id != *rot {
                        g.session_id = Zeroizing::new(rot.clone());
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    if let Err(e) = self.persist_current_session().await {
                        eprintln!("baw-rs cookie rotation persist error ({}): {e}", self.name);
                    }
                }
            }
        }
        if code != "000000" {
            let err = red(
                format!(
                    "Binance error {code}: {}",
                    v["message"].as_str().unwrap_or("err")
                ),
                &secs,
            );
            return Err(if code == "100001005" {
                AppError::unauthorized(err)
            } else {
                AppError::upstream(err)
            });
        }
        Ok((v.get("data").cloned().unwrap_or(Value::Null), new_cookie))
    }

    async fn get(&self, path: &str) -> AppResult<Value> {
        self.raw_request(Method::GET, path, None, true, None)
            .await
            .map(|(d, _)| d)
    }

    async fn api_get(&self, sub: &str) -> AppResult<Value> {
        self.get(&format!("{API}/{sub}")).await
    }

    async fn api_post(&self, sub: &str, body: Option<&Value>) -> AppResult<Value> {
        self.raw_request(Method::POST, &format!("{API}/{sub}"), body, true, None)
            .await
            .map(|(d, _)| d)
    }

    async fn dex_post(&self, sub: &str, body: &Value) -> AppResult<Value> {
        self.raw_request(
            Method::POST,
            &format!("{DEX}/{sub}"),
            Some(body),
            true,
            None,
        )
        .await
        .map(|(d, _)| d)
    }

    // ---------- Auth ----------

    pub async fn auth_signin(&self) -> AppResult<Value> {
        if self.is_online() {
            if let Ok(d) = self.api_get("login/query").await {
                if d["connectionStatus"] == "CONNECTED" && d["walletCreateStatus"] == "CREATED" {
                    self.record_login_meta(&d);
                    return Ok(json!({"status": "ALREADY_CONNECTED"}));
                }
            }
        }
        let (verifier, challenge) = crypto::pkce_pair();
        let body = json!({"isFirstLogin": true, "os": "Linux", "codeChallenge": challenge});
        let (data, ck) = self
            .raw_request(
                Method::POST,
                &format!("{API}/login"),
                Some(&body),
                false,
                Some(""),
            )
            .await?;
        if data["connectionStatus"] == "CONNECTED" {
            return Ok(json!({"status": "ALREADY_CONNECTED"}));
        }
        let qr = &data["qrInfo"];
        let qr_id = str_opt(qr, "qrCodeId")
            .ok_or_else(|| AppError::upstream("missing qrCodeId"))?
            .to_owned();
        self.state.write().expect("lock").pending_login = Some(PendingLogin {
            qr_code_id: qr_id.clone(),
            code_verifier: verifier,
            pending_session_id: Zeroizing::new(ck.unwrap_or_default()),
            expire_at_ms: parse_epoch_ms(&qr["expireAt"]),
        });
        Ok(json!({
            "status": "PENDING",
            "qrCodeId": qr_id,
            "qrCodeUrl": qr["qrCodeUrl"],
            "qrCodeSvg": str_opt(qr, "qrCodeUrl").and_then(qr_svg),
            "expireAt": qr["expireAt"],
            "pairingRequired": data["pairingRequired"],
        }))
    }

    async fn commit_session(&self, session_id: Option<&str>) -> AppResult<()> {
        {
            let mut g = self.state.write().expect("lock");
            g.session_id = Zeroizing::new(session_id.unwrap_or_default().to_owned());
            g.pending_login = None;
            g.addresses.clear();
        }
        self.persist_current_session()
            .await
            .map_err(AppError::internal)
    }

    pub async fn auth_verify(
        &self,
        qr_code_id: Option<String>,
        pairing_code: Option<String>,
        code_verifier: Option<String>,
    ) -> AppResult<Value> {
        let p = self.state.read().expect("lock").pending_login.clone();
        let explicit_qr = qr_code_id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let explicit_ver = code_verifier
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let (qr_id, matched) = match (explicit_qr, p) {
            (Some(qid), Some(pl)) if pl.qr_code_id == qid => (qid, Some(pl)),
            (Some(qid), Some(_)) if explicit_ver.is_some() => (qid, None),
            (Some(_), Some(_)) => {
                return Err(AppError::bad_request(
                    "qrCodeId does not match active pending login",
                ))
            }
            (Some(qid), None) => (qid, None),
            (None, Some(pl)) => (pl.qr_code_id.clone(), Some(pl)),
            (None, None) => return Err(AppError::bad_request("missing qrCodeId")),
        };

        if let Some(exp) = matched.as_ref().and_then(|x| x.expire_at_ms) {
            if Utc::now().timestamp_millis() > exp {
                let mut g = self.state.write().expect("lock");
                if g.pending_login
                    .as_ref()
                    .is_some_and(|pl| pl.qr_code_id == qr_id)
                {
                    g.pending_login = None;
                }
                return Err(AppError::bad_request("pending QR login expired"));
            }
        }

        let verifier = explicit_ver
            .or_else(|| matched.as_ref().map(|x| x.code_verifier.to_string()))
            .ok_or_else(|| AppError::bad_request("missing codeVerifier"))?;
        let mut cookie_val = matched
            .as_ref()
            .map(|x| x.pending_session_id.to_string())
            .unwrap_or_default();

        let mut body = json!({"qrCodeId": qr_id, "codeVerifier": verifier});
        if let Some(code) = pairing_code.filter(|s| !s.trim().is_empty()) {
            body["pairingCode"] = json!(code.trim().to_uppercase());
        }
        let (data, cookie) = self
            .raw_request(
                Method::POST,
                &format!("{API}/login/confirm"),
                Some(&body),
                false,
                Some(&cookie_val),
            )
            .await?;
        if let Some(c) = cookie.filter(|s| crypto::is_valid_header_token(s)) {
            cookie_val = c;
            let mut g = self.state.write().expect("lock");
            if let Some(pl) = g.pending_login.as_mut().filter(|pl| pl.qr_code_id == qr_id) {
                pl.pending_session_id = Zeroizing::new(cookie_val.clone());
            }
        }
        if data["connectionStatus"] != "CONNECTED" {
            return Ok(data);
        }
        if cookie_val.is_empty() {
            return Err(AppError::upstream("login confirmed without cookie"));
        }
        self.commit_session(Some(&cookie_val)).await?;
        let addresses = self.refresh_addresses().await.unwrap_or_default();
        Ok(json!({"status": "CONNECTED", "addresses": addresses, "data": data}))
    }

    pub async fn auth_signout(&self) -> AppResult<Value> {
        let prev_sid = self.state.read().expect("lock").session_id.clone();
        self.commit_session(None).await?;
        let remote_ok = if !prev_sid.is_empty() {
            self.raw_request(
                Method::POST,
                &format!("{API}/login/logout"),
                None,
                false,
                Some(&prev_sid),
            )
            .await
            .is_ok()
        } else {
            true
        };
        Ok(json!({"status": "LOGGED_OUT", "remoteOk": remote_ok}))
    }

    // ---------- Read-Only Queries ----------

    fn record_login_meta(&self, data: &Value) {
        let mut g = self.state.write().expect("lock");
        g.last_keepalive = Some(Utc::now().to_rfc3339());
        let set = |slot: &mut Option<Value>, k: &str| {
            if !data[k].is_null() {
                *slot = Some(data[k].clone());
            }
        };
        set(&mut g.session_expire_time, "sessionExpireTime");
        set(&mut g.inactive_sign_out_time, "inactiveSignOutTime");
        set(&mut g.sign_in_max_time, "signInMaxTime");
    }

    pub async fn status(&self) -> AppResult<Value> {
        let used_sid = self.state.read().expect("lock").session_id.clone();
        if used_sid.is_empty() {
            return Ok(json!({"status": "UNCONNECTED"}));
        }
        let (d, rotated) = self
            .raw_request(Method::GET, &format!("{API}/login/query"), None, true, None)
            .await?;
        self.record_login_meta(&d);
        let st = match (
            d["connectionStatus"].as_str(),
            d["walletCreateStatus"].as_str(),
        ) {
            (Some("CONNECTED"), Some("CREATED")) => "CONNECTED",
            (Some("CONNECTED"), _) => "CREATING",
            _ => {
                self.clear_session_if_matches(&[&used_sid, rotated.as_deref().unwrap_or("")])
                    .await;
                "UNCONNECTED"
            }
        };
        Ok(json!({
            "status": st,
            "connectionStatus": d["connectionStatus"],
            "walletCreateStatus": d["walletCreateStatus"],
            "sessionExpireTime": d["sessionExpireTime"],
            "inactiveSignOutTime": d["inactiveSignOutTime"],
            "signInMaxTime": d["signInMaxTime"],
        }))
    }

    pub async fn refresh_addresses(&self) -> AppResult<BTreeMap<String, String>> {
        let wallets = self.api_post("mpc-wallet/list", None).await?;
        let mut map = BTreeMap::new();
        for sub in wallets
            .get(0)
            .and_then(|w| w["subWalletList"].as_array())
            .into_iter()
            .flatten()
        {
            for row in sub["addresses"].as_array().into_iter().flatten() {
                if let (Some(c), Some(a)) =
                    (str_opt(row, "binanceChainId"), str_opt(row, "address"))
                {
                    map.insert(c.to_owned(), a.to_owned());
                }
            }
        }
        self.state.write().expect("lock").addresses = map.clone();
        Ok(map)
    }

    pub async fn addresses(&self, refresh: bool) -> AppResult<Value> {
        let c = self.cached_addresses();
        let map = if !refresh && !c.is_empty() {
            c
        } else {
            self.refresh_addresses().await?
        };
        Ok(json!({"addresses": map}))
    }

    pub async fn balance(&self, chain_id: Option<&str>) -> AppResult<Value> {
        let data = self.api_post("mpc-wallet/token/list", None).await?;
        if let Some(cid) = chain_id
            .filter(|s| !s.is_empty())
            .map(okx::to_binance_chain)
        {
            let list: Vec<_> = data["tokenList"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|t| t["binanceChainId"].as_str() == Some(cid))
                .cloned()
                .collect();
            return Ok(json!({"binanceChainId": cid, "tokenList": list}));
        }
        Ok(data)
    }

    pub async fn agent_id(&self) -> AppResult<Value> {
        self.api_get("agent-id/claimed").await
    }

    /// `settings/query`, remembering the Developer Mode state it reports for `/wallets`.
    pub async fn settings_query(&self) -> AppResult<Value> {
        let s = self.api_get("settings/query").await?;
        if s["devMode"].is_object() {
            self.state.write().expect("lock").dev_mode = Some(s["devMode"].clone());
        }
        Ok(s)
    }

    pub async fn settings(&self) -> AppResult<Value> {
        let (s, l) = tokio::join!(self.settings_query(), self.api_get("trading-limit/query"));
        Ok(json!({"settings": s?, "tradingLimit": l?}))
    }

    pub async fn gas_price(&self, chain: &str) -> AppResult<Value> {
        let cid = okx::to_binance_chain(chain);
        self.api_post("blockchain/gasPrice", Some(&json!({"binanceChainId": cid})))
            .await
    }

    pub async fn tx_lock(&self, chain: &str) -> AppResult<Value> {
        let cid = okx::to_binance_chain(chain);
        self.api_post(
            "order/tx-lock-status",
            Some(&json!({"binanceChainId": cid})),
        )
        .await
    }

    pub async fn tx_history(&self, params: &BTreeMap<String, String>) -> AppResult<Value> {
        let kind = params
            .get("type")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("confirmed");
        let build_list_pairs = || {
            let mut pairs = vec![
                ("hideRisk".to_owned(), "true".to_owned()),
                ("hideLowValue".to_owned(), "true".to_owned()),
            ];
            if !params.contains_key("size") {
                pairs.push(("size".into(), "20".into()));
            }
            for (k, v) in params.iter() {
                let val = v.trim();
                if k == "type" || val.is_empty() {
                    continue;
                }
                if k == "binanceChainId" || k == "binanceChainIds" {
                    let norm: Vec<&str> = val
                        .split(',')
                        .map(okx::to_binance_chain)
                        .filter(|s| !s.is_empty())
                        .collect();
                    pairs.push(("binanceChainIds".into(), norm.join(",")));
                } else {
                    pairs.push((k.clone(), val.to_owned()));
                }
            }
            pairs
        };
        match kind {
            "confirmed" | "confirm" => {
                let pairs = build_list_pairs();
                self.get(&append_query(&format!("{TX}/tx-history-confirm"), &pairs))
                    .await
            }
            "pending" => {
                let pairs = build_list_pairs();
                self.get(&append_query(&format!("{TX}/tx-history-pending"), &pairs))
                    .await
            }
            "all" => {
                let pairs = build_list_pairs();
                let p_url = append_query(&format!("{TX}/tx-history-pending"), &pairs);
                let c_url = append_query(&format!("{TX}/tx-history-confirm"), &pairs);
                let (p_res, c_res) = tokio::join!(self.get(&p_url), self.get(&c_url));
                let (pending, confirmed) = (p_res?, c_res?);
                let mut list = pending["list"].as_array().cloned().unwrap_or_default();
                if let Some(c_list) = confirmed["list"].as_array() {
                    list.extend(c_list.iter().cloned());
                }
                Ok(json!({"pending": pending, "confirmed": confirmed, "list": list}))
            }
            "status" => {
                let mut pairs = Vec::new();
                let has_tx_hash = params.get("txHash").is_some_and(|s| !s.trim().is_empty());
                for (k, v) in params.iter() {
                    let val = v.trim();
                    if k == "type" || val.is_empty() {
                        continue;
                    }
                    if k == "tx" {
                        if !has_tx_hash {
                            pairs.push(("txHash".into(), val.to_owned()));
                        }
                    } else if k == "binanceChainId" {
                        pairs.push((
                            "binanceChainId".into(),
                            okx::to_binance_chain(val).to_owned(),
                        ));
                    } else {
                        pairs.push((k.clone(), val.to_owned()));
                    }
                }
                self.get(&append_query(&format!("{TX}/tx-status"), &pairs))
                    .await
            }
            _ => Err(AppError::bad_request(format!(
                "invalid tx-history type '{kind}' (expected confirmed, pending, all, or status)"
            ))),
        }
    }

    pub async fn wait_tx_confirmed(
        &self,
        chain: &str,
        tx_hash: &str,
        timeout_ms: u64,
    ) -> AppResult<Value> {
        let cid = okx::to_binance_chain(chain);
        let dl = Instant::now() + Duration::from_millis(timeout_ms.min(120_000));
        let mut attempt = 0;
        let url = append_query(
            &format!("{TX}/tx-status"),
            &[
                ("txHash".into(), tx_hash.to_owned()),
                ("binanceChainId".into(), cid.to_owned()),
            ],
        );
        loop {
            let d = self.get(&url).await?;
            if let Some(raw) = d["status"].as_str() {
                let st = raw.to_ascii_lowercase();
                if matches!(st.as_str(), "confirmed" | "partial_success" | "success") {
                    return Ok(d);
                }
                if matches!(
                    st.as_str(),
                    "submit_fail" | "expire_fail" | "dropped" | "failed" | "reverted" | "replaced"
                ) {
                    return Err(AppError::upstream(format!(
                        "tx {tx_hash} failed with status '{raw}'"
                    )));
                }
            }
            if Instant::now() >= dl {
                return Err(AppError::upstream(format!(
                    "tx {tx_hash} confirmation timed out"
                )));
            }
            tokio::time::sleep(poll_delay(attempt, dl)).await;
            attempt += 1;
        }
    }

    pub async fn approvals_list(&self, params: &BTreeMap<String, String>) -> AppResult<Value> {
        let mut pairs: Vec<_> = params
            .iter()
            .filter(|(_, v)| !v.is_empty())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !params.contains_key("limit") {
            pairs.push(("limit".into(), "20".into()));
        }
        self.get(&append_query(&format!("{API}/approve-list"), &pairs))
            .await
    }

    pub async fn approvals_detail(
        &self,
        chain: &str,
        token: &str,
        spender: &str,
        typ: &str,
    ) -> AppResult<Value> {
        let cid = okx::to_binance_chain(chain);
        let addr = self.resolve_address(cid).await?;
        let pairs = [
            ("binanceChainId", cid),
            ("address", &addr),
            ("tokenContract", token),
            ("spender", spender),
            ("type", typ),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        self.get(&append_query(&format!("{API}/approve-detail"), &pairs))
            .await
    }

    /// Current ERC-20 allowance in base units as Binance reports it, or `None` when unknown.
    pub async fn erc20_allowance(&self, chain: &str, token: &str, spender: &str) -> Option<String> {
        let d = self
            .approvals_detail(chain, token, spender, "approve")
            .await
            .ok()?;
        if !matches!(d["status"].as_str(), None | Some("on-chain"))
            || !d["inactiveReason"].is_null()
        {
            return None;
        }
        let amt = d["amount"].as_str()?.trim();
        (!amt.is_empty() && amt.bytes().all(|b| b.is_ascii_digit())).then(|| amt.to_owned())
    }

    pub async fn approvals_revoke(&self, body: &Value) -> AppResult<Value> {
        let _w = self.write_lock.lock().await;
        let mut p = body.clone();
        if str_opt(&p, "feeLevel").is_none() {
            p["feeLevel"] = json!("MEDIUM");
        }
        if p["type"].as_str() == Some("permit2") && str_opt(&p, "permit2ContractAddress").is_none()
        {
            let chain = val_str_req(&p, "binanceChainId")?;
            let det = self
                .approvals_detail(
                    &chain,
                    str_req(&p, "tokenContract")?,
                    str_req(&p, "spender")?,
                    "permit2",
                )
                .await?;
            if let Some(addr) = str_opt(&det, "permit2ContractAddress") {
                p["permit2ContractAddress"] = json!(addr);
            }
        }
        self.api_post("revoke", Some(&p)).await
    }

    // ---------- Transfer & Binance DEX ----------

    pub async fn transfer(&self, req: &Value) -> AppResult<Value> {
        let _w = self.write_lock.lock().await;
        let chain = val_str_req(req, "binanceChainId")?;
        let fee = val_str_any(req, &["feeLevel", "gasLevel"])?.unwrap_or_else(|| "MEDIUM".into());
        let is_max = req["isMax"].as_bool() == Some(true);
        let amt = val_str_opt(req, "amount")?;
        if amt.is_none() && !is_max {
            return Err(AppError::bad_request(
                "transfer requires 'amount' or 'isMax: true'",
            ));
        }
        let mut body = json!({
            "binanceChainId": okx::to_binance_chain(&chain),
            "recipientAddress": str_req_any(req, &["recipientAddress", "recipient"])?,
            "feeLevel": fee,
        });
        if let Some(a) = amt {
            okx::decimal_to_base_units(&a, 36).map_err(AppError::bad_request)?;
            body["amount"] = json!(a);
        }
        if let Some(t) = str_opt(req, "tokenAddress") {
            body["tokenAddress"] = json!(t);
        }
        if is_max {
            body["isMax"] = json!(true);
        }
        let res = self.api_post("transfer", Some(&body)).await?;
        let allow_pending = req["allowPendingConfirmation"].as_bool() == Some(true);
        if let Some(st) = str_opt(&res, "status") {
            if st.eq_ignore_ascii_case("PENDING_CONFIRMATION") && !allow_pending {
                return Err(AppError::upstream(
                    "Binance transfer requires App confirmation (PENDING_CONFIRMATION)",
                ));
            }
            if matches!(
                st.to_ascii_uppercase().as_str(),
                "SUBMIT_FAIL"
                    | "EXPIRE_FAIL"
                    | "FAILED"
                    | "FAIL"
                    | "REJECTED"
                    | "EXPIRED"
                    | "REVERTED"
            ) {
                let reason = crate::str_any(&res, &["failReason", "error", "message"])
                    .unwrap_or("transfer failed");
                return Err(AppError::upstream(format!(
                    "Binance transfer failed ({st}): {reason}"
                )));
            }
        }
        Ok(res)
    }

    pub async fn binance_quote(&self, req: &Value) -> AppResult<Value> {
        let (_, body) = binance_dex_base(req)?;
        self.dex_post("quote", &body).await
    }

    pub async fn binance_swap(&self, req: &Value) -> AppResult<Value> {
        let started = Instant::now();
        let _w = self.write_lock.lock().await;
        let (chain, mut body) = binance_dex_base(req)?;
        body["mev"] = json!(req["mevProtection"]
            .as_bool()
            .or_else(|| req["mev"].as_bool())
            .unwrap_or(matches!(chain.as_str(), "1" | "56" | "CT_501")));
        if let Some(gl) = str_opt(req, "gasLevel") {
            body["gasLevel"] = json!(gl);
        }
        if let Some(qid) = str_opt(req, "quoteId") {
            body["quoteId"] = json!(qid);
        }
        let order = self.dex_post("place-order", &body).await?;
        if let Some(c) = str_opt(&order, "code").filter(|&c| c != "000000") {
            let msg = order["message"]
                .as_str()
                .unwrap_or("Order execution failed");
            return Err(AppError::upstream(format!(
                "Binance place-order error {c}: {msg}"
            )));
        }
        let ms = elapsed_ms(started);
        Ok(json!({"order": order, "order_ms": ms, "total_ms": ms}))
    }

    pub async fn binance_orders(&self, params: &BTreeMap<String, String>) -> AppResult<Value> {
        let get_trimmed = |k: &str| params.get(k).map(|s| s.trim()).filter(|s| !s.is_empty());
        let body = if let Some(oid) = get_trimmed("orderId") {
            json!({"orderId": oid, "page": 1, "pageSize": 1})
        } else {
            let num = |k, d| {
                get_trimmed(k)
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(d)
            };
            let mut b =
                json!({"page": num("page", 1), "pageSize": num("pageSize", 20), "sort": "DESC"});
            let chain = get_trimmed("binanceChainId").map(okx::to_binance_chain);
            if let Some(c) = chain {
                b["binanceChainId"] = json!(c);
            }
            let norm_chain = chain.unwrap_or("56");
            for (qk, bk) in [
                ("fromToken", "fromTokenAddress"),
                ("fromTokenAddress", "fromTokenAddress"),
                ("toToken", "toTokenAddress"),
                ("toTokenAddress", "toTokenAddress"),
            ] {
                if let Some(v) = get_trimmed(qk) {
                    b[bk] = json!(normalize_binance_token(norm_chain, v));
                }
            }
            if let Some(s) = get_trimmed("status") {
                b["statusList"] = json!([s]);
            }
            b
        };
        self.dex_post("batch-query-market-orders", &body).await
    }

    // ---------- Contract Call, Sign Message & Tx Mgmt ----------

    pub async fn contract_call_preview(&self, req: &Value) -> AppResult<Value> {
        let raw_chain = val_str_req(req, "binanceChainId")?;
        let chain = okx::to_binance_chain(&raw_chain);
        let from = match str_opt(req, "from") {
            Some(a) => a.to_owned(),
            None => self.resolve_address(chain).await?,
        };
        let mut body = json!({"binanceChainId": chain, "from": from});
        for k in ["to", "value", "inputData", "unsignedTx"] {
            if let Some(v) = req.get(k).filter(|v| !v.is_null()) {
                body[k] = if k == "value" && v.is_number() {
                    json!(v.to_string())
                } else {
                    v.clone()
                };
            }
        }
        if let Some(gl) = parse_evm_gas_limit(req.get("gasLimit"))? {
            if okx::is_solana(chain) {
                return Err(AppError::bad_request(
                    "gasLimit is only supported on EVM chains",
                ));
            }
            body["gasLimit"] = json!(gl);
        }
        self.api_post("contract-call/preview", Some(&body)).await
    }

    pub async fn contract_call_execute(&self, request_id: &str) -> AppResult<Value> {
        let _w = self.write_lock.lock().await;
        self.api_post(
            "contract-call/execute",
            Some(&json!({"requestId": request_id})),
        )
        .await
    }

    async fn exec_preview(&self, preview: &Value, sub: &str) -> AppResult<(String, Value, f64)> {
        let rid = str_opt(preview, "requestId")
            .ok_or_else(|| AppError::upstream("preview missing requestId"))?
            .to_owned();
        let es = Instant::now();
        let exec = self.api_post(sub, Some(&json!({"requestId": rid}))).await?;
        Ok((rid, exec, elapsed_ms(es)))
    }

    pub async fn contract_call_fire(&self, req: &Value) -> AppResult<Value> {
        let total = Instant::now();
        let _w = self.write_lock.lock().await;
        let (queue_ms, ps) = (elapsed_ms(total), Instant::now());
        let allow_pending = req["allowPendingConfirmation"].as_bool() == Some(true);
        let preview = self.contract_call_preview(req).await?;
        let preview_ms = elapsed_ms(ps);
        ensure_preview_simulation_ok(&preview)?;
        let (rid, execute, execute_ms) =
            self.exec_preview(&preview, "contract-call/execute").await?;
        ensure_execute_broadcast_ok(&execute, allow_pending)?;
        Ok(json!({
            "requestId": rid,
            "txHash": execute["txHash"],
            "status": execute["status"],
            "queue_ms": queue_ms,
            "preview_ms": preview_ms,
            "execute_ms": execute_ms,
            "total_ms": elapsed_ms(total),
            "preview": preview,
            "execute": execute,
        }))
    }

    pub async fn sign_message_preview(&self, req: &Value) -> AppResult<Value> {
        let raw_chain = val_str_req(req, "binanceChainId")?;
        let message = req
            .get("message")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AppError::bad_request("missing 'message'"))?;
        let body = json!({
            "binanceChainId": okx::to_binance_chain(&raw_chain),
            "message": message,
            "signType": str_opt(req, "signType").unwrap_or("EIP712"),
        });
        self.api_post("sign-message/preview", Some(&body)).await
    }

    pub async fn sign_message_execute(&self, request_id: &str) -> AppResult<Value> {
        self.api_post(
            "sign-message/execute",
            Some(&json!({"requestId": request_id})),
        )
        .await
    }

    pub async fn sign_message_result(&self, order_id: &str) -> AppResult<Value> {
        self.api_post("sign-message/result", Some(&json!({"orderId": order_id})))
            .await
    }

    pub async fn sign_message_fire(&self, req: &Value) -> AppResult<Value> {
        let (total, ps) = (Instant::now(), Instant::now());
        let preview = self.sign_message_preview(req).await?;
        let preview_ms = elapsed_ms(ps);
        let (rid, execute, execute_ms) =
            self.exec_preview(&preview, "sign-message/execute").await?;
        let mut result_val = if execute["signature"].is_string() {
            execute.clone()
        } else {
            Value::Null
        };
        if result_val.is_null() && req["waitResult"].as_bool() == Some(true) {
            if let Some(oid) = str_opt(&execute, "orderId") {
                let cap = req["timeoutMs"].as_u64().unwrap_or(10_000).min(120_000);
                let dl = Instant::now() + Duration::from_millis(cap);
                let mut attempt = 0;
                loop {
                    let r = self.sign_message_result(oid).await?;
                    let done = r["signature"].is_string()
                        || matches!(
                            r["status"].as_str(),
                            Some(
                                "COMPLETED"
                                    | "SUCCESS"
                                    | "SIGNED"
                                    | "FAILED"
                                    | "REJECTED"
                                    | "EXPIRED"
                            )
                        );
                    result_val = r;
                    if done || Instant::now() >= dl {
                        break;
                    }
                    tokio::time::sleep(poll_delay(attempt, dl)).await;
                    attempt += 1;
                }
            }
        }
        Ok(json!({
            "requestId": rid,
            "orderId": execute["orderId"],
            "preview_ms": preview_ms,
            "execute_ms": execute_ms,
            "total_ms": elapsed_ms(total),
            "preview": preview,
            "execute": execute,
            "result": result_val,
        }))
    }

    async fn tx_replace(&self, sub: &str, req: &Value, with_level: bool) -> AppResult<Value> {
        let _w = self.write_lock.lock().await;
        let mut body = json!({"originalTxHash": str_req_any(req, &["originalTxHash", "txHash"])?});
        if with_level {
            body["level"] =
                json!(val_str_any(req, &["level", "gasLevel"])?.unwrap_or_else(|| "HIGH".into()));
        }
        if let Some(c) = val_str_opt(req, "binanceChainId")? {
            body["binanceChainId"] = json!(okx::to_binance_chain(&c));
        }
        let res = self.api_post(sub, Some(&body)).await?;
        if res["status"].as_str() == Some("SUBMIT_FAIL") {
            let reason = res["failReason"]
                .as_str()
                .unwrap_or("transaction broadcast failed");
            return Err(AppError::upstream(format!(
                "Binance {sub} failed: {reason}"
            )));
        }
        Ok(res)
    }

    pub async fn tx_speedup(&self, req: &Value) -> AppResult<Value> {
        self.tx_replace("order/speedup", req, true).await
    }

    pub async fn tx_cancel(&self, req: &Value) -> AppResult<Value> {
        self.tx_replace("order/cancel", req, false).await
    }

    pub async fn warmup(&self) -> Value {
        let started = Instant::now();
        if !self.is_online() {
            return json!({"wallet": self.name, "online": false, "ok": false, "ms": 0.0});
        }
        match self.settings_query().await {
            Ok(_) => {
                json!({"wallet": self.name, "online": true, "ok": true, "ms": elapsed_ms(started)})
            }
            Err(e) => json!({
                "wallet": self.name,
                "online": self.is_online(),
                "ok": false,
                "ms": elapsed_ms(started),
                "error": e.message
            }),
        }
    }

    /// Touch a real business endpoint (`settings/query`) to slide Binance's 48h `inactiveSignOutTime`,
    /// then verify the session remains active via `login/query`. With `devmode_renew_secs > 0`, also
    /// renew Developer Mode once it is within that many seconds of its 7-day expiry.
    pub async fn keepalive_touch(&self, devmode_renew_secs: u64) -> AppResult<(Value, Value)> {
        let settings = self.settings_query().await?;
        let st = self.status().await?;
        if st["status"].as_str() == Some("UNCONNECTED") {
            return Err(AppError::unauthorized(format!(
                "wallet '{}' session unconnected",
                self.name
            )));
        }
        let dev = if devmode_renew_secs > 0 {
            self.renew_dev_mode_if_due(&settings["devMode"], devmode_renew_secs)
                .await
        } else {
            Value::Null
        };
        Ok((st, dev))
    }

    /// Developer Mode lapses after 7 days without external-sign activity, and a `sign-message/preview`
    /// counts as activity. Previewing an inert EIP-712 message (no `verifyingContract`, nothing to
    /// authorize) therefore renews it without ever producing a signature: the preview is never
    /// executed and its `requestId` simply expires. A disabled Developer Mode can only be re-enabled
    /// in the Binance App, so it is left alone.
    async fn renew_dev_mode_if_due(&self, dm: &Value, renew_secs: u64) -> Value {
        if dm["enabled"].as_bool() != Some(true) {
            return json!({"enabled": false, "renewed": false});
        }
        let expires_ms = parse_epoch_ms(&dm["expiresAt"]);
        let renew_ms = i64::try_from(renew_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let now_ms = Utc::now().timestamp_millis();
        if expires_ms.is_some_and(|e| e.saturating_sub(now_ms) > renew_ms) {
            return json!({"enabled": true, "renewed": false, "expiresAt": dm["expiresAt"]});
        }
        let renewed = async {
            let from = self.resolve_address(DEV_MODE_RENEW_CHAIN).await?;
            let req = json!({
                "binanceChainId": DEV_MODE_RENEW_CHAIN,
                "signType": "EIP712",
                "message": dev_mode_renew_message(&from, now_ms / 1000),
            });
            self.sign_message_preview(&req).await?;
            self.settings_query().await
        }
        .await;
        match renewed {
            Ok(s) => json!({
                "enabled": s["devMode"]["enabled"],
                "renewed": true,
                "previousExpiresAt": dm["expiresAt"],
                "expiresAt": s["devMode"]["expiresAt"],
            }),
            Err(e) => json!({
                "enabled": true,
                "renewed": false,
                "expiresAt": dm["expiresAt"],
                "error": e.message,
            }),
        }
    }
}

const DEV_MODE_RENEW_CHAIN: &str = "56";

/// Developer Mode as last seen, with the time left so a glance at `/wallets` shows when it lapses.
fn dev_mode_view(dm: &Value) -> Value {
    let remaining_hours = parse_epoch_ms(&dm["expiresAt"]).map(|e| {
        let h = (e - Utc::now().timestamp_millis()) as f64 / 3_600_000.0;
        (h * 10.0).round() / 10.0
    });
    json!({"enabled": dm["enabled"], "expiresAt": dm["expiresAt"], "remainingHours": remaining_hours})
}

/// Poll cadence for results that usually land within a block or two: tight at first, then easing
/// off so a slow confirmation does not hammer the API. Never sleeps past the deadline.
fn poll_delay(attempt: usize, deadline: Instant) -> Duration {
    const STEPS_MS: [u64; 5] = [100, 150, 250, 400, 600];
    let step = Duration::from_millis(STEPS_MS.get(attempt).copied().unwrap_or(1000));
    step.min(deadline.saturating_duration_since(Instant::now()))
}

/// `eth_signTypedData_v4` request for an inert message that binds to no contract and grants nothing.
pub fn dev_mode_renew_message(from: &str, issued_at: i64) -> String {
    let typed = json!({
        "types": {
            "EIP712Domain": [
                {"name": "name", "type": "string"},
                {"name": "version", "type": "string"},
                {"name": "chainId", "type": "uint256"}
            ],
            "Keepalive": [
                {"name": "purpose", "type": "string"},
                {"name": "issuedAt", "type": "uint256"}
            ]
        },
        "domain": {"name": "baw-rs devMode keepalive", "version": "1", "chainId": 56},
        "primaryType": "Keepalive",
        "message": {
            "purpose": "Renew Developer Mode. Preview only, never signed. Authorizes nothing.",
            "issuedAt": issued_at
        }
    });
    json!({"method": "eth_signTypedData_v4", "params": [from, typed.to_string()]}).to_string()
}

pub fn parse_evm_gas_limit(v: Option<&Value>) -> AppResult<Option<u64>> {
    let Some(x) = v.filter(|x| !x.is_null()) else {
        return Ok(None);
    };
    let g = x
        .as_u64()
        .or_else(|| x.as_str()?.trim().parse::<u64>().ok())
        .filter(|g| (21_000..=15_000_000).contains(g))
        .ok_or_else(|| AppError::bad_request("gasLimit must be an integer in 21000..=15000000"))?;
    Ok(Some(g))
}

pub fn ensure_preview_simulation_ok(preview: &Value) -> AppResult<()> {
    let Some(sim) = preview.get("simulationResult").filter(|v| v.is_object()) else {
        return Ok(());
    };
    let detail = || {
        str_opt(sim, "simulationErrorDetail")
            .or_else(|| str_opt(sim, "simulationError"))
            .or_else(|| str_opt(sim, "error"))
            .unwrap_or("simulation failed")
    };
    if let Some(code) = str_opt(sim, "simulationCode") {
        if code != "000000000" && code != "0" {
            return Err(AppError::upstream(format!(
                "contract-call preview simulation failed ({code}): {}",
                detail()
            )));
        }
    }
    for k in ["simulationErrorDetail", "simulationError", "error"] {
        if let Some(v) = sim
            .get(k)
            .filter(|v| !v.is_null() && *v != false && *v != "")
        {
            let msg = v
                .as_str()
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| v.to_string());
            return Err(AppError::upstream(format!(
                "contract-call preview simulation failed: {msg}"
            )));
        }
    }
    for k in ["status", "simulationStatus"] {
        if let Some(st) = str_opt(sim, k) {
            if matches!(
                st.to_ascii_uppercase().as_str(),
                "FAILED" | "FAIL" | "ERROR" | "REVERTED" | "SIMULATION_FAILED"
            ) {
                return Err(AppError::upstream(format!(
                    "contract-call preview simulation failed ({st}): {}",
                    detail()
                )));
            }
        }
    }
    for k in ["success", "simulationSuccess", "simulationPassed"] {
        if sim.get(k) == Some(&Value::Bool(false)) {
            return Err(AppError::upstream(format!(
                "contract-call preview simulation failed: {}",
                detail()
            )));
        }
    }
    Ok(())
}

pub fn ensure_execute_broadcast_ok(execute: &Value, allow_pending_confirm: bool) -> AppResult<()> {
    if let Some(st) = str_opt(execute, "status") {
        if st.eq_ignore_ascii_case("PENDING_CONFIRMATION") {
            if !allow_pending_confirm {
                return Err(AppError::upstream(
                    "Binance contract-call requires App confirmation (PENDING_CONFIRMATION)",
                ));
            }
            return Ok(());
        }
        if matches!(
            st.to_ascii_uppercase().as_str(),
            "SUBMIT_FAIL" | "EXPIRE_FAIL" | "FAILED" | "FAIL" | "REJECTED" | "EXPIRED" | "REVERTED"
        ) {
            let reason = crate::str_any(execute, &["failReason", "error", "message"])
                .unwrap_or("execution failed");
            return Err(AppError::upstream(format!(
                "Binance contract-call execute failed ({st}): {reason}"
            )));
        }
    }
    if !allow_pending_confirm && str_opt(execute, "txHash").is_none() {
        return Err(AppError::upstream(
            "Binance contract-call execute returned no txHash",
        ));
    }
    Ok(())
}

fn parse_epoch_ms(v: &Value) -> Option<i64> {
    let n = v
        .as_i64()
        .or_else(|| v.as_str()?.trim().parse::<i64>().ok())?;
    if n <= 0 {
        return None;
    }
    Some(if n >= 1_000_000_000_000 {
        n
    } else {
        n.saturating_mul(1000)
    })
}

fn binance_dex_base(req: &Value) -> AppResult<(String, Value)> {
    let raw_chain = val_str_req_any(req, &["binanceChainId", "chainIndex"])?;
    let chain = okx::to_binance_chain(&raw_chain).to_owned();
    let from_t = normalize_binance_token(
        &chain,
        str_req_any(req, &["fromToken", "fromTokenAddress"])?,
    );
    let to_t = normalize_binance_token(&chain, str_req_any(req, &["toToken", "toTokenAddress"])?);
    let same = if okx::is_solana(&chain) {
        from_t == to_t
    } else {
        from_t.eq_ignore_ascii_case(&to_t)
    };
    if same {
        return Err(AppError::bad_request(
            "fromToken and toToken must be different",
        ));
    }
    let amount = val_str_req_any(req, &["amount", "fromTokenQty"])?;
    okx::decimal_to_base_units(&amount, 36).map_err(AppError::bad_request)?;
    let slip = val_str_any(req, &["slippage", "slippagePercent"])?;
    let body = json!({
        "binanceChainId": chain,
        "fromToken": from_t,
        "toToken": to_t,
        "amount": amount,
        "slippage": format_binance_slippage(slip.as_deref())?,
    });
    Ok((chain, body))
}

/// Render the login URL as a standalone SVG so a chat UI can show a scannable code without extra tools.
fn qr_svg(url: &str) -> Option<String> {
    use qrcode::render::svg;
    let code = qrcode::QrCode::new(url.as_bytes()).ok()?;
    Some(
        code.render::<svg::Color>()
            .min_dimensions(320, 320)
            .quiet_zone(true)
            .build(),
    )
}

fn extract_session_cookie(headers: &HeaderMap) -> Option<String> {
    headers.get_all(SET_COOKIE).iter().find_map(|v| {
        v.to_str().ok()?.split(';').find_map(|p| {
            p.trim()
                .strip_prefix("agentSessionId=")
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        })
    })
}

fn append_query(base: &str, pairs: &[(String, String)]) -> String {
    if pairs.is_empty() {
        return base.to_owned();
    }
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    format!("{base}?{}", ser.finish())
}

pub fn normalize_binance_token(chain: &str, raw: &str) -> String {
    let r = raw.trim();
    if okx::is_solana(chain) {
        return if okx::is_sol_native_alias(r) {
            okx::SOL_NATIVE_BINANCE
        } else {
            r
        }
        .to_owned();
    }
    if r.eq_ignore_ascii_case("native")
        || r.eq_ignore_ascii_case("0x0000000000000000000000000000000000000000")
    {
        okx::NATIVE_TOKEN.to_owned()
    } else if r.starts_with("0x") || r.starts_with("0X") {
        r.to_ascii_lowercase()
    } else {
        r.to_owned()
    }
}

pub fn format_binance_slippage(raw: Option<&str>) -> AppResult<String> {
    match raw.map(str::trim) {
        None | Some("") => Ok("auto".to_owned()),
        Some(s) if s.eq_ignore_ascii_case("auto") => Ok("auto".to_owned()),
        Some(s) => okx::percent_to_ratio_decimal(s).map_err(AppError::bad_request),
    }
}
