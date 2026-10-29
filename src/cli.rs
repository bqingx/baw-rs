use crate::{
    binance::DEFAULT_BINANCE_ORIGIN,
    crypto,
    gateway::GatewayState,
    http::{build_router, validate_loopback_bind},
    okx::{OkxCreds, DEFAULT_OKX_ORIGIN},
};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc, time::Duration};

#[derive(Parser, Debug)]
#[command(name = "baw-rs", version, about = "Lean multi-wallet gateway")]
pub struct Cli {
    #[arg(
        long,
        env = "BAW_URL",
        default_value = "http://127.0.0.1:3788",
        global = true
    )]
    pub url: String,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug)]
pub struct PairArgs {
    pub wallet: String,
    #[arg(long)]
    pub chain: String,
    #[arg(long)]
    pub from_token: String,
    #[arg(long)]
    pub to_token: String,
    #[arg(long)]
    pub amount: String,
    #[arg(long)]
    pub decimals: Option<u8>,
    #[arg(long)]
    pub slippage: Option<String>,
}

impl PairArgs {
    fn to_json(&self) -> Value {
        json!({
            "binanceChainId": self.chain, "fromToken": self.from_token, "toToken": self.to_token,
            "amount": self.amount, "fromTokenDecimals": self.decimals, "slippage": self.slippage,
        })
    }
}

/// `$HOME/.baw-profiles`, or `.baw-profiles` in the working directory when `HOME` is unset.
fn default_profiles_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| PathBuf::from(home).join(".baw-profiles"))
        .unwrap_or_else(|| PathBuf::from(".baw-profiles"))
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Start the resident local HTTP gateway
    Serve {
        #[arg(long, env = "BAW_BIND", default_value = "127.0.0.1:3788")]
        bind: String,
        #[arg(long, env = "BAW_PROFILES_DIR", default_value_os_t = default_profiles_dir())]
        profiles_dir: PathBuf,
        #[arg(long, env = "BAW_KEEPALIVE_SECS", default_value_t = 43200)]
        keepalive_secs: u64,
        /// Renew Developer Mode when it expires within this many seconds (0 disables)
        #[arg(long, env = "BAW_DEVMODE_RENEW_SECS", default_value_t = 0)]
        devmode_renew_secs: u64,
    },
    Health,
    Wallets,
    Reload,
    Warmup {
        #[arg(long)]
        wallets: Vec<String>,
    },
    Keepalive,
    Status {
        wallet: String,
    },
    Address {
        wallet: String,
        #[arg(long)]
        refresh: bool,
    },
    Balance {
        wallet: String,
        #[arg(long)]
        chain: Option<String>,
    },
    Transfer {
        wallet: String,
        #[arg(long)]
        chain: String,
        #[arg(long)]
        recipient: String,
        #[arg(long)]
        amount: Option<String>,
        #[arg(long)]
        token: Option<String>,
        #[arg(long, default_value = "MEDIUM")]
        gas_level: String,
        #[arg(long)]
        is_max: bool,
    },
    BinanceQuote(PairArgs),
    BinanceSwap {
        #[command(flatten)]
        pair: PairArgs,
        #[arg(long)]
        mev: Option<bool>,
        #[arg(long)]
        gas_level: Option<String>,
        #[arg(long)]
        quote_id: Option<String>,
    },
    OkxQuote(PairArgs),
    OkxSwap {
        #[command(flatten)]
        pair: PairArgs,
        #[arg(long)]
        skip_approve: bool,
    },
    BestQuote(PairArgs),
    ContractCall {
        wallet: String,
        #[arg(value_parser = ["preview", "execute", "fire"])]
        action: String,
        #[arg(long)]
        json: String,
    },
    SignMessage {
        wallet: String,
        #[arg(value_parser = ["preview", "execute", "fire", "result"])]
        action: String,
        #[arg(long)]
        json: Option<String>,
        #[arg(long)]
        order_id: Option<String>,
    },
    Batch {
        #[arg(long)]
        json: String,
    },
    /// Raw GET/POST to any gateway path (e.g. `baw-rs call GET /wallets/w1/settings`)
    Call {
        method: String,
        path: String,
        #[arg(long)]
        json: Option<String>,
    },
}

pub async fn run(cli: Cli) -> Result<(), String> {
    match cli.command {
        Command::Serve {
            bind,
            profiles_dir,
            keepalive_secs,
            devmode_renew_secs,
        } => serve(bind, profiles_dir, keepalive_secs, devmode_renew_secs).await,
        other => call_gateway(&cli.url, other).await,
    }
}

async fn serve(
    bind: String,
    profiles_dir: PathBuf,
    keepalive_secs: u64,
    devmode_renew_secs: u64,
) -> Result<(), String> {
    let addr = validate_loopback_bind(&bind)?;
    if devmode_renew_secs > 0 && (keepalive_secs == 0 || devmode_renew_secs <= keepalive_secs) {
        eprintln!(
            "baw-rs warning: BAW_DEVMODE_RENEW_SECS ({devmode_renew_secs}) should exceed a non-zero \
             BAW_KEEPALIVE_SECS ({keepalive_secs}), or Developer Mode may lapse between heartbeats"
        );
    }
    let b_orig = std::env::var("BAW_ORIGIN").unwrap_or_else(|_| DEFAULT_BINANCE_ORIGIN.into());
    let o_orig = std::env::var("OKX_ORIGIN").unwrap_or_else(|_| DEFAULT_OKX_ORIGIN.into());
    let state = GatewayState::new(
        profiles_dir,
        crypto::resolve_instance_id(),
        b_orig,
        o_orig,
        OkxCreds::from_env(),
        keepalive_secs,
        devmode_renew_secs,
    )
    .map_err(|e| e.message)?;
    let bg = Arc::clone(&state);
    tokio::spawn(async move { bg.prime_wallets().await });
    state.spawn_keepalive();
    let h = state.health();
    eprintln!(
        "baw-rs v{} on http://{addr} (wallets: {}/{} online, okx: {}, keepalive: {keepalive_secs}s, devmode renew: {devmode_renew_secs}s)",
        env!("CARGO_PKG_VERSION"),
        h["wallets_online"],
        h["wallets_total"],
        h["okx_configured"]
    );
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    let sig = async {
        let mut t = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = async { if let Some(s) = t.as_mut() { s.recv().await; } else { std::future::pending::<()>().await; } } => {},
        }
    };
    axum::serve(listener, build_router(state))
        .with_graceful_shutdown(sig)
        .await
        .map_err(|e| format!("server: {e}"))
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn enc_path(s: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub fn build_request(cmd: Command) -> Result<(bool, String, Option<Value>), String> {
    let pj = |s: &str| serde_json::from_str::<Value>(s).map_err(|e| format!("invalid JSON: {e}"));
    let get = |p: String| (false, p, None);
    let post = |p: String, b: Value| (true, p, Some(b));
    let wp = |w: &str, s: &str| format!("/wallets/{}/{s}", enc_path(w));
    Ok(match cmd {
        Command::Serve { .. } => unreachable!(),
        Command::Health => get("/health".into()),
        Command::Wallets => get("/wallets".into()),
        Command::Reload => (true, "/wallets/reload".into(), None),
        Command::Warmup { wallets } => post(
            "/warmup".into(),
            json!({"wallets": (!wallets.is_empty()).then_some(wallets), "okx": true}),
        ),
        Command::Keepalive => (true, "/keepalive".into(), None),
        Command::Status { wallet } => get(wp(&wallet, "status")),
        Command::Address { wallet, refresh } => {
            get(wp(&wallet, &format!("address?refresh={refresh}")))
        }
        Command::Balance { wallet, chain } => {
            let q = chain
                .map(|c| format!("?binanceChainId={}", enc(&c)))
                .unwrap_or_default();
            get(wp(&wallet, &format!("balance{q}")))
        }
        Command::Transfer {
            wallet,
            chain,
            recipient,
            amount,
            token,
            gas_level,
            is_max,
        } => post(
            wp(&wallet, "transfer"),
            json!({"binanceChainId": chain, "recipientAddress": recipient, "amount": amount, "tokenAddress": token, "feeLevel": gas_level, "isMax": is_max}),
        ),
        Command::BinanceQuote(p) => post(wp(&p.wallet, "binance/quote"), p.to_json()),
        Command::BinanceSwap {
            pair,
            mev,
            gas_level,
            quote_id,
        } => {
            let mut b = pair.to_json();
            b["mevProtection"] = json!(mev);
            b["gasLevel"] = json!(gas_level);
            b["quoteId"] = json!(quote_id);
            post(wp(&pair.wallet, "binance/swap"), b)
        }
        Command::OkxQuote(p) => post(wp(&p.wallet, "okx/quote"), p.to_json()),
        Command::OkxSwap { pair, skip_approve } => {
            let mut b = pair.to_json();
            b["skip_approve"] = json!(skip_approve);
            post(wp(&pair.wallet, "okx/swap"), b)
        }
        Command::BestQuote(p) => post(wp(&p.wallet, "best-quote"), p.to_json()),
        Command::ContractCall {
            wallet,
            action,
            json,
        } => post(wp(&wallet, &format!("contract-call/{action}")), pj(&json)?),
        Command::SignMessage {
            wallet,
            action,
            json,
            order_id,
        } => {
            if action == "result" {
                let oid = order_id.ok_or("sign-message result requires --order-id")?;
                get(wp(
                    &wallet,
                    &format!("sign-message/result?orderId={}", enc(&oid)),
                ))
            } else {
                let s = json.ok_or("sign-message requires --json")?;
                post(wp(&wallet, &format!("sign-message/{action}")), pj(&s)?)
            }
        }
        Command::Batch { json } => post("/batch".into(), pj(&json)?),
        Command::Call { method, path, json } => {
            let is_post = if method.eq_ignore_ascii_case("POST") {
                true
            } else if method.eq_ignore_ascii_case("GET") {
                if json.is_some() {
                    return Err("GET does not accept --json".into());
                }
                false
            } else {
                return Err(format!(
                    "unsupported HTTP method '{method}' (expected GET or POST)"
                ));
            };
            let norm_path = if path.starts_with('/') {
                path
            } else {
                format!("/{path}")
            };
            (is_post, norm_path, json.as_deref().map(pj).transpose()?)
        }
    })
}

async fn call_gateway(base: &str, cmd: Command) -> Result<(), String> {
    let (is_post, path, body) = build_request(cmd)?;
    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let req = if is_post {
        http.post(&url)
    } else {
        http.get(&url)
    };
    let req = if let Some(b) = body {
        req.json(&b)
    } else {
        req
    };
    let resp = req
        .send()
        .await
        .map_err(|e| format!("gateway request failed ({url}): {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("response read failed: {e}"))?;
    match serde_json::from_str::<Value>(&text) {
        Ok(v) => println!("{}", serde_json::to_string_pretty(&v).unwrap_or(text)),
        Err(_) => println!("{text}"),
    }
    if !status.is_success() {
        return Err(format!("gateway returned HTTP {}", status.as_u16()));
    }
    Ok(())
}
