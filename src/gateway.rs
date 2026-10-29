use crate::{
    binance::{parse_evm_gas_limit, WalletClient},
    crypto,
    okx::{self, elapsed_ms, OkxClient},
    stats::Stats,
    str_any, str_opt, str_req, str_req_any, val_str_any, val_str_opt, val_str_req, val_str_req_any,
    AppError, AppResult,
};
use futures_util::future::join_all;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    cmp::Ordering,
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub const MAX_BATCH_SIZE: usize = 64;

pub struct GatewayState {
    pub started_at: Instant,
    pub profiles_dir: PathBuf,
    pub instance_id: String,
    pub key: Zeroizing<[u8; 32]>,
    pub binance_origin: String,
    pub wallets: RwLock<BTreeMap<String, Arc<WalletClient>>>,
    pub okx: Arc<OkxClient>,
    pub stats: Arc<Stats>,
    pub keepalive_secs: u64,
    pub devmode_renew_secs: u64,
}

impl GatewayState {
    pub fn new(
        profiles_dir: PathBuf,
        instance_id: String,
        binance_origin: String,
        okx_origin: String,
        okx_creds: Option<okx::OkxCreds>,
        keepalive_secs: u64,
        devmode_renew_secs: u64,
    ) -> AppResult<Arc<Self>> {
        let key = crypto::derive_key(&instance_id);
        let stats = Arc::new(Stats::default());
        let okx = Arc::new(OkxClient::new(okx_origin, okx_creds, Arc::clone(&stats))?);
        let state = Arc::new(Self {
            started_at: Instant::now(),
            profiles_dir,
            instance_id,
            key,
            binance_origin,
            wallets: RwLock::new(BTreeMap::new()),
            okx,
            stats,
            keepalive_secs,
            devmode_renew_secs,
        });
        state.reload_wallets()?;
        Ok(state)
    }

    pub fn reload_wallets(&self) -> AppResult<Value> {
        let mut discovered = BTreeMap::new();
        if self.profiles_dir.exists() {
            let entries = fs::read_dir(&self.profiles_dir)
                .map_err(|e| AppError::internal(format!("cannot read profiles dir: {e}")))?;
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if let Some(name) = entry.file_name().to_str().filter(|n| !n.starts_with('.')) {
                        discovered.insert(name.to_owned(), path);
                    }
                }
            }
        }
        let (mut loaded, mut errors, mut decrypted) = (0usize, Vec::new(), Vec::new());
        for (name, dir) in &discovered {
            let sp = dir.join("session.json");
            let session = if sp.exists() {
                match crypto::load_session_file(&sp, &self.key) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        errors.push(json!({"wallet": name, "error": e}));
                        continue;
                    }
                }
            } else {
                None
            };
            decrypted.push((name.clone(), dir.clone(), session));
        }
        let mut prebuilt = BTreeMap::new();
        {
            let existing = self.wallets.read().expect("lock");
            for (name, dir, session) in &decrypted {
                if !existing.contains_key(name) {
                    let c = self.make_wallet(
                        name.clone(),
                        dir.clone(),
                        session.clone().unwrap_or_else(crypto::SessionData::empty),
                    )?;
                    prebuilt.insert(name.clone(), c);
                }
            }
        }
        let mut wallets = self.wallets.write().expect("lock");
        wallets.retain(|name, w| discovered.contains_key(name) || w.has_pending_login());
        for (name, dir, session) in decrypted {
            if let Some(existing) = wallets.get(&name) {
                existing.update_session_from_disk(session);
            } else if let Some(c) = prebuilt.remove(&name) {
                wallets.insert(name, c);
            } else {
                let c = self.make_wallet(
                    name.clone(),
                    dir,
                    session.unwrap_or_else(crypto::SessionData::empty),
                )?;
                wallets.insert(name, c);
            }
            loaded += 1;
        }
        let online = wallets.values().filter(|w| w.is_online()).count();
        Ok(json!({"loaded": loaded, "online": online, "errors": errors}))
    }

    fn make_wallet(
        &self,
        name: String,
        dir: PathBuf,
        s: crypto::SessionData,
    ) -> AppResult<Arc<WalletClient>> {
        Ok(Arc::new(WalletClient::new(
            name,
            dir,
            self.binance_origin.clone(),
            &self.instance_id,
            self.key.clone(),
            s,
            Arc::clone(&self.stats),
        )?))
    }

    fn online_wallets(&self) -> Vec<Arc<WalletClient>> {
        self.wallets
            .read()
            .expect("lock")
            .values()
            .filter(|w| w.is_online())
            .cloned()
            .collect()
    }

    /// Prime online wallets after startup or reload: cache chain addresses and read settings (so
    /// `/wallets` shows Developer Mode expiry) for whichever is still missing.
    pub async fn prime_wallets(&self) {
        join_all(self.online_wallets().into_iter().map(|w| async move {
            let addrs = async {
                if w.cached_addresses().is_empty() {
                    let _ = w.refresh_addresses().await;
                }
            };
            let settings = async {
                if !w.dev_mode_known() {
                    let _ = w.settings_query().await;
                }
            };
            tokio::join!(addrs, settings);
        }))
        .await;
    }

    pub fn spawn_keepalive(self: &Arc<Self>) {
        if self.keepalive_secs == 0 {
            return;
        }
        let state = Arc::clone(self);
        let period = Duration::from_secs(self.keepalive_secs);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(period);
            tick.tick().await;
            loop {
                tick.tick().await;
                let res = state.run_keepalive_once().await;
                let ok = res.iter().filter(|v| v["ok"] == true).count();
                eprintln!("baw-rs keepalive: {ok}/{} wallets renewed", res.len());
                for r in &res {
                    let (w, dm) = (r["wallet"].as_str().unwrap_or("?"), &r["devMode"]);
                    if dm["renewed"] == true {
                        eprintln!("baw-rs keepalive: {w} devMode renewed");
                    } else if let Some(e) = dm["error"].as_str() {
                        eprintln!("baw-rs keepalive: {w} devMode renew failed: {e}");
                    }
                }
            }
        });
    }

    pub async fn run_keepalive_once(&self) -> Vec<Value> {
        let renew = self.devmode_renew_secs;
        join_all(self.online_wallets().into_iter().map(|w| async move {
            let s = Instant::now();
            match w.keepalive_touch(renew).await {
                Ok((d, dev)) => json!({
                    "wallet": w.name,
                    "ok": true,
                    "ms": elapsed_ms(s),
                    "inactiveSignOutTime": d["inactiveSignOutTime"],
                    "sessionExpireTime": d["sessionExpireTime"],
                    "devMode": dev,
                }),
                Err(e) => {
                    json!({"wallet": w.name, "ok": false, "ms": elapsed_ms(s), "error": e.message})
                }
            }
        }))
        .await
    }

    pub fn get_wallet(&self, name: &str) -> AppResult<Arc<WalletClient>> {
        self.wallets
            .read()
            .expect("lock")
            .get(name)
            .cloned()
            .ok_or_else(|| AppError::not_found(format!("wallet '{name}' not found")))
    }

    pub fn get_or_create_wallet(&self, name: &str) -> AppResult<Arc<WalletClient>> {
        if let Ok(w) = self.get_wallet(name) {
            return Ok(w);
        }
        let valid = !name.is_empty()
            && !name.starts_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !valid {
            return Err(AppError::bad_request("invalid wallet name"));
        }
        let c = self.make_wallet(
            name.to_owned(),
            self.profiles_dir.join(name),
            crypto::SessionData::empty(),
        )?;
        let mut g = self.wallets.write().expect("lock");
        Ok(Arc::clone(g.entry(name.to_owned()).or_insert(c)))
    }

    pub fn health(&self) -> Value {
        let g = self.wallets.read().expect("lock");
        json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "uptime_secs": self.started_at.elapsed().as_secs(),
            "wallets_total": g.len(),
            "wallets_online": g.values().filter(|w| w.is_online()).count(),
            "okx_configured": self.okx.is_configured(),
            "keepalive_secs": self.keepalive_secs,
            "devmode_renew_secs": self.devmode_renew_secs,
        })
    }

    pub fn list_wallets(&self) -> Value {
        let items: Vec<Value> = self
            .wallets
            .read()
            .expect("lock")
            .values()
            .map(|w| w.summary())
            .collect();
        json!({"wallets": items})
    }

    pub async fn warmup(&self, filter: Option<Vec<String>>, include_okx: bool) -> Value {
        let started = Instant::now();
        let targets: Vec<_> = {
            let g = self.wallets.read().expect("lock");
            match filter {
                Some(ns) if !ns.is_empty() => ns.iter().filter_map(|n| g.get(n).cloned()).collect(),
                _ => g.values().filter(|w| w.is_online()).cloned().collect(),
            }
        };
        let wf = join_all(targets.into_iter().map(|w| async move { w.warmup().await }));
        let (wr, or) = if include_okx {
            let (w, o) = tokio::join!(wf, self.okx.warmup());
            (w, Some(o))
        } else {
            (wf.await, None)
        };
        json!({"wallets": wr, "okx": or, "total_ms": elapsed_ms(started)})
    }

    pub async fn okx_quote(&self, req: &Value) -> AppResult<Value> {
        let s = Instant::now();
        let (c, f, t, amt) = okx_pair(req, false)?;
        let (slip, imp) = okx_opts(req)?;
        let quote = self
            .okx
            .quote(&c, f, t, &amt, slip.as_deref(), imp.as_deref())
            .await?;
        Ok(json!({"provider": "okx", "ms": elapsed_ms(s), "quote": quote}))
    }

    pub async fn okx_swap(&self, wallet: &WalletClient, req: &Value) -> AppResult<Value> {
        let total = Instant::now();
        let (raw_chain, from_t, to_t, amount) = okx_pair(req, false)?;
        if okx::is_solana(&raw_chain) {
            return Err(AppError::bad_request(
                "okx/swap currently supports EVM chains only; use binance/swap on Solana (CT_501)",
            ));
        }
        let chain = okx::to_binance_chain(&raw_chain);
        let (slip_opt, imp) = okx_opts(req)?;
        let slip = slip_opt.unwrap_or_else(|| "1".into());
        let explicit_gas_limit = parse_evm_gas_limit(req.get("gasLimit"))?;
        let skip = req["skip_approve"]
            .as_bool()
            .or_else(|| req["skipApprove"].as_bool())
            .unwrap_or(false);
        let sender = match str_any(req, &["from", "userWalletAddress"]) {
            Some(a) => a.to_owned(),
            None => wallet.resolve_address(chain).await?,
        };

        let approve = if !skip && !okx::is_native(chain, from_t) {
            let app = self.okx.approve_transaction(chain, from_t, &amount).await?;
            // An existing allowance that already covers the amount makes the approve (and the wait
            // for it to confirm) pure latency. Unknown allowance falls back to approving.
            let allowance = match str_opt(&app, "dexContractAddress") {
                Some(spender) => wallet.erc20_allowance(chain, from_t, spender).await,
                None => None,
            };
            if allowance
                .as_deref()
                .is_some_and(|a| okx::cmp_nonneg_decimals(a, &amount) != Some(Ordering::Less))
            {
                Some(json!({
                    "skipped": true,
                    "spender": app["dexContractAddress"],
                    "allowance": allowance,
                }))
            } else {
                Some(
                    self.fire_okx_approve(wallet, req, chain, from_t, &sender, &app)
                        .await?,
                )
            }
        } else {
            None
        };

        let os = Instant::now();
        let recv = str_any(req, &["swapReceiverAddress", "receiver"]);
        let route = self
            .okx
            .swap(
                chain,
                from_t,
                to_t,
                &amount,
                &slip,
                &sender,
                recv,
                imp.as_deref(),
            )
            .await?;
        let okx_ms = elapsed_ms(os);

        ensure_no_extra_signature(&route)?;
        let tx = &route["tx"];
        let to = str_opt(tx, "to").ok_or_else(|| AppError::upstream("OKX swap missing tx.to"))?;
        let data =
            str_opt(tx, "data").ok_or_else(|| AppError::upstream("OKX swap missing tx.data"))?;
        ensure_valid_calldata(data)?;
        let tx_val = normalize_wei_value(tx.get("value"))?;
        if !okx::is_native(chain, from_t) && !is_zero_wei(&tx_val) {
            return Err(AppError::upstream(
                "OKX ERC-20 swap returned non-zero native tx.value",
            ));
        }
        if req["allowZeroMinOut"].as_bool() != Some(true) {
            if let Some(min_v) = tx.get("minReceiveAmount").filter(|v| !v.is_null()) {
                let min_s = normalize_wei_value(Some(min_v))?;
                if is_zero_wei(&min_s) {
                    return Err(AppError::upstream(
                        "OKX swap returned zero minReceiveAmount",
                    ));
                }
            }
        }

        let mut call = json!({
            "binanceChainId": chain,
            "from": sender,
            "to": to,
            "value": tx_val,
            "inputData": data,
        });
        if let Some(gl) = explicit_gas_limit {
            call["gasLimit"] = json!(gl);
        }

        let fired = wallet.contract_call_fire(&call).await?;
        Ok(json!({
            "txHash": fired["txHash"],
            "requestId": fired["requestId"],
            "okx_ms": okx_ms,
            "preview_ms": fired["preview_ms"],
            "execute_ms": fired["execute_ms"],
            "total_ms": elapsed_ms(total),
            "approve": approve,
            "route": route,
            "preview": fired["preview"],
            "execute": fired["execute"],
        }))
    }

    /// Fire OKX's approve transaction and wait for it to confirm before the swap may spend it.
    async fn fire_okx_approve(
        &self,
        wallet: &WalletClient,
        req: &Value,
        chain: &str,
        token: &str,
        sender: &str,
        app: &Value,
    ) -> AppResult<Value> {
        let data =
            str_opt(app, "data").ok_or_else(|| AppError::upstream("OKX approve missing data"))?;
        ensure_valid_calldata(data)?;
        let call = json!({
            "binanceChainId": chain,
            "from": sender,
            "to": token,
            "value": "0",
            "inputData": data
        });
        let mut fired = wallet.contract_call_fire(&call).await?;
        let tx_hash = str_opt(&fired, "txHash")
            .ok_or_else(|| AppError::upstream("OKX approve missing txHash"))?
            .to_owned();
        let timeout = req["approveTimeoutMs"].as_u64().unwrap_or(45_000);
        fired["confirmation"] = wallet.wait_tx_confirmed(chain, &tx_hash, timeout).await?;
        Ok(fired)
    }

    pub async fn best_quote(&self, wallet: &WalletClient, req: &Value) -> AppResult<Value> {
        let total = Instant::now();
        let chain = val_str_req_any(req, &["binanceChainId", "chainIndex"])?;
        let from_token = str_req_any(req, &["fromToken", "fromTokenAddress"])?;
        let to_token = str_req_any(req, &["toToken", "toTokenAddress"])?;
        if okx::normalize_token(&chain, from_token) == okx::normalize_token(&chain, to_token) {
            return Err(AppError::bad_request(
                "fromToken and toToken must be different",
            ));
        }
        let (slippage, imp) = okx_opts(req)?;
        let okx_amt = resolve_okx_amount(req, &chain, from_token, true);

        let ((b_res, b_ms), (o_res, o_ms)) = tokio::join!(
            async {
                let s = Instant::now();
                (wallet.binance_quote(req).await, elapsed_ms(s))
            },
            async {
                let s = Instant::now();
                let r = match &okx_amt {
                    Ok(a) => {
                        self.okx
                            .quote(
                                &chain,
                                from_token,
                                to_token,
                                a,
                                slippage.as_deref(),
                                imp.as_deref(),
                            )
                            .await
                    }
                    Err(e) => Err(e.clone()),
                };
                (r, elapsed_ms(s))
            },
        );

        let b_coin = b_res
            .as_ref()
            .ok()
            .and_then(|v| str_opt(v, "toCoinAmount"))
            .filter(|s| okx::cmp_nonneg_decimals(s, "0").is_some())
            .map(ToOwned::to_owned);
        let o_coin = o_res.as_ref().ok().and_then(|v| {
            let dec = opt_decimals(&v["toToken"], &["decimal"])
                .ok()
                .flatten()
                .or_else(|| opt_decimals(req, &["toTokenDecimals"]).ok().flatten())
                .or_else(|| {
                    okx::is_native(&chain, to_token).then(|| okx::native_decimals(&chain))
                })?;
            okx::base_units_to_decimal(str_opt(v, "toTokenAmount")?, dec)
        });

        let best = match (&b_coin, &o_coin) {
            (Some(b), Some(o)) if okx::cmp_nonneg_decimals(o, b) == Some(Ordering::Greater) => {
                "okx"
            }
            (Some(_), _) => "binance",
            (None, Some(_)) => "okx",
            (None, None) => "none",
        };
        let fmt = |res: AppResult<Value>, coin: Option<String>, ms: f64| match res {
            Ok(d) => {
                let out_f64 = coin
                    .as_deref()
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite());
                json!({"ok": true, "toAmount": out_f64, "toCoinAmount": coin, "ms": ms, "data": d})
            }
            Err(e) => json!({"ok": false, "ms": ms, "error": e.message}),
        };
        Ok(json!({
            "best": best,
            "binance": fmt(b_res, b_coin, b_ms),
            "okx": fmt(o_res, o_coin, o_ms),
            "binance_ms": b_ms,
            "okx_ms": o_ms,
            "total_ms": elapsed_ms(total),
        }))
    }

    pub async fn execute_batch(self: &Arc<Self>, items: Vec<BatchItem>) -> AppResult<Value> {
        if items.len() > MAX_BATCH_SIZE {
            return Err(AppError::bad_request(format!(
                "batch size {} exceeds limit {MAX_BATCH_SIZE}",
                items.len()
            )));
        }
        let total = Instant::now();
        let results = join_all(items.into_iter().map(|it| {
            let st = Arc::clone(self);
            async move {
                let s = Instant::now();
                match st.dispatch(&it.wallet, &it.action, &it.params).await {
                    Ok(data) => json!({
                        "wallet": it.wallet,
                        "action": it.action,
                        "ok": true,
                        "ms": elapsed_ms(s),
                        "data": data
                    }),
                    Err(e) => json!({
                        "wallet": it.wallet,
                        "action": it.action,
                        "ok": false,
                        "ms": elapsed_ms(s),
                        "error": e.message
                    }),
                }
            }
        }))
        .await;
        Ok(json!({"results": results, "total_ms": elapsed_ms(total)}))
    }

    async fn dispatch(&self, wallet_name: &str, action: &str, p: &Value) -> AppResult<Value> {
        let w = self.get_wallet(wallet_name)?;
        let chain = val_str_opt(p, "binanceChainId")?.unwrap_or_else(|| "56".into());
        match action {
            "status" => w.status().await,
            "address" => w.addresses(p["refresh"].as_bool().unwrap_or(false)).await,
            "balance" => {
                w.balance(val_str_opt(p, "binanceChainId")?.as_deref())
                    .await
            }
            "agent-id" => w.agent_id().await,
            "settings" => w.settings().await,
            "gas-price" => w.gas_price(&chain).await,
            "tx-lock" => w.tx_lock(&chain).await,
            "tx-history" => w.tx_history(&json_query_map(p)).await,
            "approvals" | "approvals-detail" => {
                if action == "approvals-detail"
                    || (str_opt(p, "tokenContract").is_some() && str_opt(p, "spender").is_some())
                {
                    let c = val_str_req(p, "binanceChainId")?;
                    return w
                        .approvals_detail(
                            &c,
                            str_req(p, "tokenContract")?,
                            str_req(p, "spender")?,
                            str_opt(p, "type").unwrap_or("approve"),
                        )
                        .await;
                }
                w.approvals_list(&json_query_map(p)).await
            }
            "approvals-revoke" => w.approvals_revoke(p).await,
            "transfer" => w.transfer(p).await,
            "binance-quote" => w.binance_quote(p).await,
            "binance-swap" => w.binance_swap(p).await,
            "binance-orders" => w.binance_orders(&json_query_map(p)).await,
            "okx-quote" => self.okx_quote(p).await,
            "okx-swap" => self.okx_swap(&w, p).await,
            "best-quote" => self.best_quote(&w, p).await,
            "contract-call-preview" => w.contract_call_preview(p).await,
            "contract-call-execute" => w.contract_call_execute(str_req(p, "requestId")?).await,
            "contract-call-fire" => w.contract_call_fire(p).await,
            "sign-message-preview" => w.sign_message_preview(p).await,
            "sign-message-execute" => w.sign_message_execute(str_req(p, "requestId")?).await,
            "sign-message-fire" => w.sign_message_fire(p).await,
            "sign-message-result" => w.sign_message_result(str_req(p, "orderId")?).await,
            "tx-speedup" => w.tx_speedup(p).await,
            "tx-cancel" => w.tx_cancel(p).await,
            "warmup" => Ok(w.warmup().await),
            other => Err(AppError::bad_request(format!(
                "unsupported batch action '{other}'"
            ))),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct BatchItem {
    pub wallet: String,
    pub action: String,
    #[serde(default)]
    pub params: Value,
}

fn ensure_no_extra_signature(route: &Value) -> AppResult<()> {
    for obj in [route, &route["tx"]] {
        if let Some(sig) = obj.get("signatureData").filter(|v| !v.is_null()) {
            let entries = sig
                .as_array()
                .ok_or_else(|| AppError::upstream("malformed OKX signatureData"))?;
            if entries
                .iter()
                .any(|v| v.as_str().is_none_or(|s| !s.trim().is_empty()))
            {
                return Err(AppError::upstream(
                    "OKX swap route requires extra signatureData; approve the token first",
                ));
            }
        }
    }
    Ok(())
}

fn ensure_valid_calldata(data: &str) -> AppResult<()> {
    let hex = data
        .strip_prefix("0x")
        .or_else(|| data.strip_prefix("0X"))
        .ok_or_else(|| AppError::upstream("OKX calldata missing 0x prefix"))?;
    if hex.len() < 8
        || hex.len() > 262_144
        || hex.len() % 2 != 0
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(AppError::upstream("malformed OKX calldata"));
    }
    Ok(())
}

fn normalize_wei_value(v: Option<&Value>) -> AppResult<String> {
    let Some(x) = v.filter(|x| !x.is_null()) else {
        return Ok("0".to_owned());
    };
    let s = match x {
        Value::String(s) => s.trim().to_owned(),
        Value::Number(n) => n.to_string(),
        _ => return Err(AppError::upstream("malformed OKX wei field")),
    };
    if s.is_empty() {
        return Ok("0".to_owned());
    }
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if h.is_empty() || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(AppError::upstream("malformed hex wei field"));
        }
        return Ok(s);
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::upstream("malformed decimal wei field"));
    }
    Ok(s)
}

fn is_zero_wei(s: &str) -> bool {
    let digits = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .unwrap_or(s);
    digits.bytes().all(|b| b == b'0')
}

fn okx_opts(req: &Value) -> AppResult<(Option<String>, Option<String>)> {
    let slip = match val_str_any(req, &["slippagePercent", "slippage"])? {
        None => None,
        Some(s) if s.eq_ignore_ascii_case("auto") => None,
        Some(s) => Some(okx::normalize_slippage_percent(&s).map_err(AppError::bad_request)?),
    };
    let imp = match val_str_opt(req, "priceImpactProtectionPercent")? {
        None => None,
        Some(p) => Some(okx::normalize_impact_percent(&p).map_err(AppError::bad_request)?),
    };
    Ok((slip, imp))
}

fn okx_pair(req: &Value, human_default: bool) -> AppResult<(String, &str, &str, String)> {
    let chain = val_str_req_any(req, &["chainIndex", "binanceChainId"])?;
    let from_t = str_req_any(req, &["fromTokenAddress", "fromToken"])?;
    let to_t = str_req_any(req, &["toTokenAddress", "toToken"])?;
    if okx::normalize_token(&chain, from_t) == okx::normalize_token(&chain, to_t) {
        return Err(AppError::bad_request(
            "fromToken and toToken must be different",
        ));
    }
    let amt = resolve_okx_amount(req, &chain, from_t, human_default)?;
    Ok((chain, from_t, to_t, amt))
}

fn opt_decimals(v: &Value, keys: &[&str]) -> AppResult<Option<u8>> {
    for &k in keys {
        if let Some(x) = v.get(k).filter(|x| !x.is_null()) {
            let n = x
                .as_u64()
                .or_else(|| x.as_str()?.trim().parse().ok())
                .ok_or_else(|| AppError::bad_request(format!("invalid '{k}'")))?;
            let d = u8::try_from(n)
                .ok()
                .filter(|&d| d <= 36)
                .ok_or_else(|| AppError::bad_request(format!("'{k}' out of range (0..=36)")))?;
            return Ok(Some(d));
        }
    }
    Ok(None)
}

fn is_pos_int(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && s.bytes().any(|b| b != b'0')
}

fn resolve_okx_amount(
    req: &Value,
    chain: &str,
    from_token: &str,
    human_default: bool,
) -> AppResult<String> {
    if let Some(amt) = val_str_opt(req, "okxAmount")? {
        return if is_pos_int(&amt) {
            Ok(amt)
        } else {
            Err(AppError::bad_request(
                "okxAmount must be a positive integer in base units",
            ))
        };
    }
    let dec_opt = opt_decimals(req, &["fromTokenDecimals", "decimals"])?;
    let amt = val_str_req_any(req, &["amount", "fromTokenQty"])?;
    if let Some(dec) = dec_opt {
        return okx::decimal_to_base_units(&amt, dec).map_err(AppError::bad_request);
    }
    if !human_default {
        return if is_pos_int(&amt) {
            Ok(amt)
        } else {
            Err(AppError::bad_request(
                "decimal amount requires fromTokenDecimals",
            ))
        };
    }
    if okx::is_native(chain, from_token) {
        return okx::decimal_to_base_units(&amt, okx::native_decimals(chain))
            .map_err(AppError::bad_request);
    }
    Err(AppError::bad_request(
        "non-native best-quote requires fromTokenDecimals (or okxAmount)",
    ))
}

fn json_query_map(v: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (k, val) in v.as_object().into_iter().flatten() {
        if let Some(s) = val.as_str() {
            out.insert(k.clone(), s.to_owned());
        } else if val.is_number() || val.is_boolean() {
            out.insert(k.clone(), val.to_string());
        }
    }
    out
}
