use crate::{
    gateway::{BatchItem, GatewayState},
    str_req, val_str_req, AppError, AppResult,
};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::header::{HOST, ORIGIN},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv6Addr, SocketAddr},
    sync::Arc,
};

type QMap = BTreeMap<String, String>;
type St = Arc<GatewayState>;

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({"ok": false, "error": self.message})),
        )
            .into_response()
    }
}

pub fn validate_loopback_bind(bind: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = bind
        .parse()
        .map_err(|_| format!("invalid bind address '{bind}'"))?;
    if !addr.ip().is_loopback() {
        return Err(format!("non-loopback bind refused: '{bind}'"));
    }
    Ok(addr)
}

pub fn is_loopback_host(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if let Ok(ip) = s.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    if let Some(inner) = s.strip_prefix('[') {
        let Some((ip_part, rest)) = inner.split_once(']') else {
            return false;
        };
        let port_ok = rest.is_empty()
            || rest
                .strip_prefix(':')
                .is_some_and(|p| p.parse::<u16>().is_ok());
        return port_ok && ip_part.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
    }
    let (host, port_ok) = match s.split_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().is_ok()),
        None => (s, true),
    };
    port_ok
        && (host.eq_ignore_ascii_case("localhost")
            || host.eq_ignore_ascii_case("localhost.")
            || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

async fn reject_browser_csrf(req: Request, next: Next) -> Result<Response, AppError> {
    if let Some(hv) = req.headers().get(HOST) {
        let h = hv
            .to_str()
            .map_err(|_| AppError::forbidden("invalid Host header"))?;
        if !is_loopback_host(h) {
            return Err(AppError::forbidden("non-loopback Host header refused"));
        }
    }
    if let Some(auth) = req.uri().authority() {
        if !is_loopback_host(auth.as_str()) {
            return Err(AppError::forbidden("non-loopback authority refused"));
        }
    }
    if req.headers().contains_key(ORIGIN) {
        return Err(AppError::forbidden("browser Origin header refused"));
    }
    if req
        .headers()
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| !s.eq_ignore_ascii_case("none"))
    {
        return Err(AppError::forbidden("browser cross-origin request refused"));
    }
    Ok(next.run(req).await)
}

fn opt_json<T: DeserializeOwned + Default>(body: &Bytes) -> AppResult<T> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(T::default());
    }
    serde_json::from_slice(body)
        .map_err(|e| AppError::bad_request(format!("invalid JSON body: {e}")))
}

macro_rules! w_get {
    ($m:ident) => {
        |State(st): State<St>, Path(n): Path<String>| async move {
            Ok::<_, AppError>(Json(st.get_wallet(&n)?.$m().await?))
        }
    };
}
macro_rules! w_post {
    ($m:ident) => {
        |State(st): State<St>, Path(n): Path<String>, Json(b): Json<Value>| async move {
            Ok::<_, AppError>(Json(st.get_wallet(&n)?.$m(&b).await?))
        }
    };
}
macro_rules! w_qget {
    ($m:ident) => {
        |State(st): State<St>, Path(n): Path<String>, Query(q): Query<QMap>| async move {
            Ok::<_, AppError>(Json(st.get_wallet(&n)?.$m(&q).await?))
        }
    };
}
macro_rules! w_chain {
    ($m:ident) => {
        |State(st): State<St>, Path(n): Path<String>, Query(q): Query<QMap>| async move {
            let c = q.get("binanceChainId").map(String::as_str).unwrap_or("56");
            Ok::<_, AppError>(Json(st.get_wallet(&n)?.$m(c).await?))
        }
    };
}
macro_rules! w_rid {
    ($m:ident) => {
        |State(st): State<St>, Path(n): Path<String>, Json(b): Json<Value>| async move {
            Ok::<_, AppError>(Json(
                st.get_wallet(&n)?.$m(str_req(&b, "requestId")?).await?,
            ))
        }
    };
}
macro_rules! st_wpost {
    ($m:ident) => {
        |State(st): State<St>, Path(n): Path<String>, Json(b): Json<Value>| async move {
            let w = st.get_wallet(&n)?;
            Ok::<_, AppError>(Json(st.$m(&w, &b).await?))
        }
    };
}

pub fn build_router(state: St) -> Router {
    let wallet = Router::new()
        .route("/auth/signin", post(h_auth_signin))
        .route("/auth/verify", post(h_auth_verify))
        .route("/auth/signout", post(w_get!(auth_signout)))
        .route("/status", get(w_get!(status)))
        .route("/address", get(h_address))
        .route("/balance", get(h_balance))
        .route("/agent-id", get(w_get!(agent_id)))
        .route("/settings", get(w_get!(settings)))
        .route("/gas-price", get(w_chain!(gas_price)))
        .route("/tx-lock", get(w_chain!(tx_lock)))
        .route("/tx-history", get(w_qget!(tx_history)))
        .route("/approvals", get(h_approvals))
        .route("/approvals/detail", post(h_approvals_detail))
        .route("/approvals/revoke", post(w_post!(approvals_revoke)))
        .route("/transfer", post(w_post!(transfer)))
        .route("/binance/quote", post(w_post!(binance_quote)))
        .route("/binance/swap", post(w_post!(binance_swap)))
        .route("/binance/orders", get(w_qget!(binance_orders)))
        .route("/okx/quote", post(h_okx_quote))
        .route("/okx/swap", post(st_wpost!(okx_swap)))
        .route("/best-quote", post(st_wpost!(best_quote)))
        .route(
            "/contract-call/preview",
            post(w_post!(contract_call_preview)),
        )
        .route(
            "/contract-call/execute",
            post(w_rid!(contract_call_execute)),
        )
        .route("/contract-call/fire", post(w_post!(contract_call_fire)))
        .route("/sign-message/preview", post(w_post!(sign_message_preview)))
        .route("/sign-message/execute", post(w_rid!(sign_message_execute)))
        .route("/sign-message/fire", post(w_post!(sign_message_fire)))
        .route("/sign-message/result", get(h_sm_result))
        .route("/tx/speedup", post(w_post!(tx_speedup)))
        .route("/tx/cancel", post(w_post!(tx_cancel)));

    Router::new()
        .route(
            "/health",
            get(|State(st): State<St>| async move { Json(st.health()) }),
        )
        .route(
            "/wallets",
            get(|State(st): State<St>| async move { Json(st.list_wallets()) }),
        )
        .route("/wallets/reload", post(h_reload))
        .route("/warmup", post(h_warmup))
        .route("/keepalive", post(h_keepalive))
        .route(
            "/stats",
            get(|State(st): State<St>| async move { Json(st.stats.snapshot()) }),
        )
        .route(
            "/stats/reset",
            post(|State(st): State<St>| async move {
                st.stats.reset();
                Json(json!({"ok": true}))
            }),
        )
        .route("/batch", post(h_batch))
        .nest("/wallets/:name", wallet)
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(middleware::from_fn(reject_browser_csrf))
        .with_state(state)
}

async fn h_keepalive(State(st): State<St>) -> Json<Value> {
    let started = std::time::Instant::now();
    let results = st.run_keepalive_once().await;
    Json(json!({"results": results, "total_ms": crate::okx::elapsed_ms(started)}))
}

async fn h_reload(State(st): State<St>) -> AppResult<Json<Value>> {
    let st_load = Arc::clone(&st);
    let summary = tokio::task::spawn_blocking(move || st_load.reload_wallets())
        .await
        .map_err(|e| AppError::internal(format!("reload join error: {e}")))??;
    let bg = Arc::clone(&st);
    tokio::spawn(async move { bg.prime_wallets().await });
    Ok(Json(summary))
}

#[derive(Deserialize)]
struct WarmupReq {
    #[serde(default)]
    wallets: Option<Vec<String>>,
    #[serde(default = "yes")]
    okx: bool,
}
impl Default for WarmupReq {
    fn default() -> Self {
        Self {
            wallets: None,
            okx: true,
        }
    }
}
fn yes() -> bool {
    true
}
async fn h_warmup(State(st): State<St>, body: Bytes) -> AppResult<Json<Value>> {
    let r: WarmupReq = opt_json(&body)?;
    Ok(Json(st.warmup(r.wallets, r.okx).await))
}

#[derive(Deserialize)]
struct BatchReq {
    requests: Vec<BatchItem>,
}
async fn h_batch(State(st): State<St>, Json(req): Json<BatchReq>) -> AppResult<Json<Value>> {
    Ok(Json(st.execute_batch(req.requests).await?))
}

async fn h_auth_signin(State(st): State<St>, Path(n): Path<String>) -> AppResult<Json<Value>> {
    Ok(Json(st.get_or_create_wallet(&n)?.auth_signin().await?))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct VerifyReq {
    qr_code_id: Option<String>,
    pairing_code: Option<String>,
    code_verifier: Option<String>,
}
async fn h_auth_verify(
    State(st): State<St>,
    Path(n): Path<String>,
    body: Bytes,
) -> AppResult<Json<Value>> {
    let r: VerifyReq = opt_json(&body)?;
    Ok(Json(
        st.get_wallet(&n)?
            .auth_verify(r.qr_code_id, r.pairing_code, r.code_verifier)
            .await?,
    ))
}

async fn h_address(
    State(st): State<St>,
    Path(n): Path<String>,
    Query(q): Query<QMap>,
) -> AppResult<Json<Value>> {
    let refresh = q.get("refresh").is_some_and(|v| v == "true" || v == "1");
    Ok(Json(st.get_wallet(&n)?.addresses(refresh).await?))
}

async fn h_balance(
    State(st): State<St>,
    Path(n): Path<String>,
    Query(q): Query<QMap>,
) -> AppResult<Json<Value>> {
    Ok(Json(
        st.get_wallet(&n)?
            .balance(q.get("binanceChainId").map(String::as_str))
            .await?,
    ))
}

async fn h_okx_quote(
    State(st): State<St>,
    Path(n): Path<String>,
    Json(b): Json<Value>,
) -> AppResult<Json<Value>> {
    let _ = st.get_wallet(&n)?;
    Ok(Json(st.okx_quote(&b).await?))
}

async fn h_sm_result(
    State(st): State<St>,
    Path(n): Path<String>,
    Query(q): Query<QMap>,
) -> AppResult<Json<Value>> {
    let oid = q
        .get("orderId")
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AppError::bad_request("missing orderId"))?;
    Ok(Json(st.get_wallet(&n)?.sign_message_result(oid).await?))
}

async fn h_approvals(
    State(st): State<St>,
    Path(n): Path<String>,
    Query(q): Query<QMap>,
) -> AppResult<Json<Value>> {
    let w = st.get_wallet(&n)?;
    if let (Some(c), Some(t), Some(s)) = (
        q.get("binanceChainId").filter(|s| !s.is_empty()),
        q.get("tokenContract").filter(|s| !s.is_empty()),
        q.get("spender").filter(|s| !s.is_empty()),
    ) {
        let typ = q
            .get("type")
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("approve");
        return Ok(Json(w.approvals_detail(c, t, s, typ).await?));
    }
    Ok(Json(w.approvals_list(&q).await?))
}

async fn h_approvals_detail(
    State(st): State<St>,
    Path(n): Path<String>,
    Json(b): Json<Value>,
) -> AppResult<Json<Value>> {
    let typ = str_req(&b, "tokenContract").and_then(|t| {
        Ok((
            val_str_req(&b, "binanceChainId")?,
            t,
            str_req(&b, "spender")?,
            b["type"].as_str().unwrap_or("approve"),
        ))
    })?;
    Ok(Json(
        st.get_wallet(&n)?
            .approvals_detail(&typ.0, typ.1, typ.2, typ.3)
            .await?,
    ))
}
