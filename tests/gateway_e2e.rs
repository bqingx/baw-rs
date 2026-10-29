use axum::{
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, head, post},
    Json, Router,
};
use baw_rs::{
    cli::{build_request, Cli, Command},
    crypto,
    gateway::{GatewayState, MAX_BATCH_SIZE},
    http::{build_router, is_loopback_host, validate_loopback_bind},
    okx::OkxCreds,
};
use clap::Parser;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

#[derive(Default)]
struct MockCounters {
    binance_hits: AtomicUsize,
    settings_hits: AtomicUsize,
    tx_status_hits: AtomicUsize,
    sm_result_hits: AtomicUsize,
    okx_hits: AtomicUsize,
    seen_cookies: Mutex<Vec<String>>,
    seen_okx_headers: Mutex<Vec<BTreeMap<String, String>>>,
    seen_okx_queries: Mutex<Vec<BTreeMap<String, String>>>,
    last_binance_body: Mutex<Value>,
    delay_ms: AtomicUsize,
    rotate_cookie_once: Mutex<Option<String>>,
    rotate_cookie_for: Mutex<Option<(String, String)>>,
    fail_with_secret: Mutex<Option<String>>,
    expire_once_for: Mutex<Option<String>>,
    unconnected_for: Mutex<Option<String>>,
    place_order_inner_err: Mutex<Option<(String, String)>>,
    tx_replace_fail: Mutex<Option<String>>,
    cc_exec_pending_confirm: AtomicUsize,
    cc_exec_fail_status: Mutex<Option<(String, String)>>,
    cc_exec_hits: AtomicUsize,
    cc_preview_sim_fail: Mutex<Option<(String, String)>>,
    last_cc_preview_body: Mutex<Value>,
    last_sm_preview_body: Mutex<Value>,
    transfer_pending_confirm: AtomicUsize,
    okx_swap_override: Mutex<Option<Value>>,
    okx_quote_to_amount: Mutex<Option<String>>,
    binance_quote_to_amount: Mutex<Option<String>>,
    tx_status_sequence: Mutex<Vec<String>>,
    sm_direct_sig: Mutex<Option<String>>,
    dev_mode: Mutex<Option<Value>>,
    sm_preview_hits: AtomicUsize,
    sm_exec_hits: AtomicUsize,
    sm_result_status: Mutex<Option<String>>,
    approve_allowance: Mutex<Option<String>>,
    cc_inflight: Mutex<BTreeMap<String, usize>>,
    cc_overlap: AtomicUsize,
}

async fn spawn_mock_binance(counters: Arc<MockCounters>) -> String {
    let app = Router::new()
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/login",
            post(
                |State(_c): State<Arc<MockCounters>>, Json(b): Json<Value>| async move {
                    assert!(b["codeChallenge"].as_str().is_some_and(|s| s.len() > 20));
                    let mut resp = Json(json!({
                        "code": "000000",
                        "data": {
                            "connectionStatus": "UNCONNECTED",
                            "pairingRequired": true,
                            "qrInfo": {
                                "qrCodeId": "qr_12345",
                                "qrCodeUrl": "https://binance.com/qr/12345",
                                "expireAt": 9999999999999u64
                            }
                        }
                    }))
                    .into_response();
                    resp.headers_mut().insert(
                        "set-cookie",
                        HeaderValue::from_static(
                            "agentSessionId=sess_pending_cookie; Path=/; HttpOnly",
                        ),
                    );
                    resp
                },
            ),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/login/confirm",
            post(|Json(b): Json<Value>| async move {
                assert_eq!(b["qrCodeId"], "qr_12345");
                assert!(b["codeVerifier"].is_string());
                let mut resp = Json(json!({
                    "code": "000000",
                    "data": {"connectionStatus": "CONNECTED", "walletCreateStatus": "CREATED"}
                }))
                .into_response();
                resp.headers_mut().insert(
                    "set-cookie",
                    HeaderValue::from_static(
                        "agentSessionId=sess_verified_final; Path=/; HttpOnly",
                    ),
                );
                resp
            }),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/login/logout",
            post(|| async move { Json(json!({"code": "000000", "data": {}})) }),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/login/query",
            get(binance_login_query),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/mpc-wallet/list",
            post(binance_wallet_list),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/mpc-wallet/token/list",
            post(binance_token_list),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/agent-id/claimed",
            get(binance_agent_id),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/settings/query",
            get(binance_settings),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/trading-limit/query",
            get(binance_ok_generic),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/blockchain/gasPrice",
            post(binance_ok_post),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/order/tx-lock-status",
            post(binance_ok_post),
        )
        .route(
            "/bapi/defi/v2/public/wallet-direct/agent/tx-history-confirm",
            get(binance_ok_generic),
        )
        .route(
            "/bapi/defi/v2/public/wallet-direct/agent/tx-history-pending",
            get(binance_ok_generic),
        )
        .route(
            "/bapi/defi/v2/public/wallet-direct/agent/tx-status",
            get(binance_tx_status),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/approve-list",
            get(binance_ok_generic),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/approve-detail",
            get(binance_approve_detail),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/revoke",
            post(binance_ok_post),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/order/speedup",
            post(binance_tx_replace),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/order/cancel",
            post(binance_tx_replace),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/transfer",
            post(binance_transfer),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/web-dex/agent/quote",
            post(binance_quote),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/web-dex/agent/place-order",
            post(binance_place_order),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/web-dex/agent/batch-query-market-orders",
            post(binance_ok_post),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/contract-call/preview",
            post(binance_cc_preview),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/contract-call/execute",
            post(binance_cc_execute),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/sign-message/preview",
            post(binance_sm_preview),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/sign-message/execute",
            post(binance_sm_execute),
        )
        .route(
            "/bapi/defi/v1/public/wallet-direct/agent-wallet/sign-message/result",
            post(binance_sm_result),
        )
        .with_state(counters);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn record_cookie(c: &MockCounters, headers: &HeaderMap) -> String {
    c.binance_hits.fetch_add(1, Ordering::SeqCst);
    let ck = headers
        .get("cookie")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if !ck.is_empty() {
        c.seen_cookies.lock().unwrap().push(ck.clone());
    }
    ck
}

async fn maybe_delay(c: &MockCounters) {
    let ms = c.delay_ms.load(Ordering::SeqCst);
    if ms > 0 {
        tokio::time::sleep(Duration::from_millis(ms as u64)).await;
    }
}

async fn binance_login_query(State(c): State<Arc<MockCounters>>, h: HeaderMap) -> Response {
    let ck = record_cookie(&c, &h);
    maybe_delay(&c).await;
    let unconn = c
        .unconnected_for
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|tok| ck.contains(tok.as_str()));
    let conn_status = if unconn { "UNCONNECTED" } else { "CONNECTED" };
    let mut resp = Json(json!({
        "code": "000000",
        "data": {
            "connectionStatus": conn_status,
            "walletCreateStatus": "CREATED",
            "sessionExpireTime": 1790000000000u64,
            "inactiveSignOutTime": 1780000000000u64,
            "signInMaxTime": 1800000000000u64
        }
    }))
    .into_response();
    if ck.contains("secret_sess_w2_token") {
        if let Some(rot) = c.rotate_cookie_once.lock().unwrap().take() {
            resp.headers_mut().insert(
                "set-cookie",
                HeaderValue::from_str(&format!("agentSessionId={rot}; Path=/; HttpOnly")).unwrap(),
            );
        }
    }
    let matched_rot = {
        let mut g = c.rotate_cookie_for.lock().unwrap();
        if g.as_ref()
            .is_some_and(|(needle, _)| ck.contains(needle.as_str()))
        {
            g.take().map(|(_, rot)| rot)
        } else {
            None
        }
    };
    if let Some(rot) = matched_rot {
        resp.headers_mut().insert(
            "set-cookie",
            HeaderValue::from_str(&format!("agentSessionId={rot}; Path=/; HttpOnly")).unwrap(),
        );
    }
    resp
}

async fn binance_agent_id(State(c): State<Arc<MockCounters>>, h: HeaderMap) -> Response {
    let ck = record_cookie(&c, &h);
    let should_expire = {
        let mut g = c.expire_once_for.lock().unwrap();
        if g.as_ref().is_some_and(|tok| ck.contains(tok.as_str())) {
            g.take();
            true
        } else {
            false
        }
    };
    if should_expire {
        return Json(json!({"code": "100001005", "message": "session expired"})).into_response();
    }
    Json(json!({"code": "000000", "data": {"claimed": true, "agentId": "agent-001"}}))
        .into_response()
}

async fn binance_wallet_list(State(c): State<Arc<MockCounters>>, h: HeaderMap) -> Json<Value> {
    record_cookie(&c, &h);
    Json(json!({
        "code": "000000",
        "data": [{
            "subWalletList": [{
                "addresses": [
                    {"binanceChainId": "56", "address": "0x1111111111111111111111111111111111111111"},
                    {"binanceChainId": "1", "address": "0x1111111111111111111111111111111111111111"},
                    {"binanceChainId": "CT_501", "address": "11111111111111111111111111111112"}
                ]
            }]
        }]
    }))
}

async fn binance_token_list(State(c): State<Arc<MockCounters>>, h: HeaderMap) -> Json<Value> {
    record_cookie(&c, &h);
    maybe_delay(&c).await;
    Json(json!({
        "code": "000000",
        "data": {
            "tokenList": [
                {"binanceChainId": "56", "symbol": "BNB", "balance": "1.25"},
                {"binanceChainId": "1", "symbol": "ETH", "balance": "0.5"}
            ]
        }
    }))
}

async fn binance_settings(State(c): State<Arc<MockCounters>>, h: HeaderMap) -> Response {
    c.settings_hits.fetch_add(1, Ordering::SeqCst);
    record_cookie(&c, &h);
    maybe_delay(&c).await;
    if let Some(secret) = c.fail_with_secret.lock().unwrap().take() {
        return Json(json!({
            "code": "999999",
            "message": format!("upstream failed for session {secret}")
        }))
        .into_response();
    }
    let dev = c
        .dev_mode
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| json!({"enabled": true}));
    Json(json!({"code": "000000", "data": {"devMode": dev}})).into_response()
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

async fn binance_ok_generic(State(c): State<Arc<MockCounters>>, h: HeaderMap) -> Json<Value> {
    record_cookie(&c, &h);
    maybe_delay(&c).await;
    Json(json!({"code": "000000", "data": {"claimed": true, "agentId": "agent-001", "list": []}}))
}

async fn binance_approve_detail(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    record_cookie(&c, &h);
    Json(json!({
        "code": "000000",
        "data": {
            "claimed": true,
            "type": q.get("type").cloned().unwrap_or_default(),
            "permit2ContractAddress": "0x000000000022d473030f116ddee9f6b43ac78ba3",
            "status": "on-chain",
            "inactiveReason": null,
            "amount": c.approve_allowance.lock().unwrap().clone()
        }
    }))
}

async fn binance_tx_status(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    c.tx_status_hits.fetch_add(1, Ordering::SeqCst);
    record_cookie(&c, &h);
    let st = {
        let mut seq = c.tx_status_sequence.lock().unwrap();
        if seq.is_empty() {
            "confirmed".to_owned()
        } else {
            seq.remove(0)
        }
    };
    Json(json!({
        "code": "000000",
        "data": {"txHash": q.get("txHash"), "binanceChainId": q.get("binanceChainId"), "status": st}
    }))
}

async fn binance_ok_post(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    record_cookie(&c, &h);
    maybe_delay(&c).await;
    *c.last_binance_body.lock().unwrap() = body.clone();
    Json(json!({"code": "000000", "data": {"echo": body, "status": "OK"}}))
}

async fn binance_tx_replace(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    record_cookie(&c, &h);
    if let Some(reason) = c.tx_replace_fail.lock().unwrap().take() {
        return Json(
            json!({"code": "000000", "data": {"status": "SUBMIT_FAIL", "failReason": reason}}),
        );
    }
    Json(json!({"code": "000000", "data": {"echo": body, "status": "OK"}}))
}

async fn binance_transfer(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    record_cookie(&c, &h);
    if c.transfer_pending_confirm.swap(0, Ordering::SeqCst) > 0 {
        return Json(
            json!({"code": "000000", "data": {"status": "PENDING_CONFIRMATION", "txHash": Value::Null}}),
        );
    }
    Json(json!({"code": "000000", "data": {"txHash": "0xtx_transfer", "echo": body}}))
}

async fn binance_quote(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    record_cookie(&c, &h);
    maybe_delay(&c).await;
    *c.last_binance_body.lock().unwrap() = body.clone();
    let to_amt = c
        .binance_quote_to_amount
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "98.5".into());
    Json(json!({
        "code": "000000",
        "data": {
            "quoteId": "bq_001",
            "fromCoinAmount": body["amount"],
            "toCoinAmount": to_amt,
            "slippage": body["slippage"]
        }
    }))
}

async fn binance_place_order(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    record_cookie(&c, &h);
    *c.last_binance_body.lock().unwrap() = body.clone();
    if let Some((code, msg)) = c.place_order_inner_err.lock().unwrap().take() {
        return Json(json!({"code": "000000", "data": {"code": code, "message": msg}}));
    }
    Json(json!({
        "code": "000000",
        "data": {
            "orderId": "ord_001",
            "mev": body["mev"],
            "gasLevel": body["gasLevel"],
            "quoteId": body["quoteId"],
            "slippage": body["slippage"]
        }
    }))
}

async fn binance_cc_preview(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let ck = record_cookie(&c, &h);
    *c.last_cc_preview_body.lock().unwrap() = body.clone();
    if let Some((sim_code, sim_err)) = c.cc_preview_sim_fail.lock().unwrap().take() {
        return Json(json!({
            "code": "000000",
            "data": {
                "requestId": "req_cc_sim_bad",
                "simulationResult": {
                    "simulationCode": sim_code,
                    "simulationErrorDetail": sim_err
                }
            }
        }));
    }
    // Like Binance (error 351716), a wallet may only have one transaction between preview and execute.
    if std::mem::replace(c.cc_inflight.lock().unwrap().entry(ck).or_default(), 1) > 0 {
        c.cc_overlap.fetch_add(1, Ordering::SeqCst);
    }
    maybe_delay(&c).await;
    Json(json!({
        "code": "000000",
        "data": {
            "requestId": "req_cc_1",
            "echo": body,
            "simulationResult": {"simulationCode": "000000000", "simulationErrorDetail": Value::Null}
        }
    }))
}

async fn binance_cc_execute(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    c.cc_exec_hits.fetch_add(1, Ordering::SeqCst);
    let ck = record_cookie(&c, &h);
    c.cc_inflight.lock().unwrap().insert(ck, 0);
    if let Some((st, reason)) = c.cc_exec_fail_status.lock().unwrap().take() {
        return Json(json!({
            "code": "000000",
            "data": {"orderId": "cc_ord_fail", "status": st, "failReason": reason, "txHash": Value::Null}
        }));
    }
    if c.cc_exec_pending_confirm.swap(0, Ordering::SeqCst) > 0 {
        return Json(json!({
            "code": "000000",
            "data": {"orderId": "cc_ord_pending", "status": "PENDING_CONFIRMATION", "txHash": Value::Null}
        }));
    }
    Json(json!({
        "code": "000000",
        "data": {"txHash": "0xtx_cc_exec", "status": "BROADCASTED", "requestId": body["requestId"]}
    }))
}

async fn binance_sm_preview(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    record_cookie(&c, &h);
    c.sm_preview_hits.fetch_add(1, Ordering::SeqCst);
    if let Some(dm) = c.dev_mode.lock().unwrap().as_mut() {
        if dm["enabled"] == true {
            dm["expiresAt"] = json!(now_secs() + 7 * 86400);
        }
    }
    *c.last_sm_preview_body.lock().unwrap() = body.clone();
    Json(json!({"code": "000000", "data": {"requestId": "req_sm_1", "signType": body["signType"]}}))
}

async fn binance_sm_execute(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(_body): Json<Value>,
) -> Json<Value> {
    record_cookie(&c, &h);
    c.sm_exec_hits.fetch_add(1, Ordering::SeqCst);
    if let Some(sig) = c.sm_direct_sig.lock().unwrap().take() {
        return Json(
            json!({"code": "000000", "data": {"orderId": "sm_ord_direct", "status": "COMPLETED", "signature": sig}}),
        );
    }
    Json(
        json!({"code": "000000", "data": {"orderId": "sm_ord_1", "status": "PENDING_CONFIRMATION"}}),
    )
}

async fn binance_sm_result(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    c.sm_result_hits.fetch_add(1, Ordering::SeqCst);
    record_cookie(&c, &h);
    if let Some(st) = c.sm_result_status.lock().unwrap().clone() {
        return Json(
            json!({"code": "000000", "data": {"orderId": body["orderId"], "status": st, "signature": Value::Null}}),
        );
    }
    Json(
        json!({"code": "000000", "data": {"orderId": body["orderId"], "status": "COMPLETED", "signature": "0xsig123"}}),
    )
}

async fn spawn_mock_okx(counters: Arc<MockCounters>) -> String {
    let app = Router::new()
        .route(
            "/api/v6/dex/aggregator/quote",
            head(|| async { StatusCode::OK }).get(okx_quote),
        )
        .route("/api/v6/dex/aggregator/swap", get(okx_swap))
        .route(
            "/api/v6/dex/aggregator/approve-transaction",
            get(okx_approve),
        )
        .with_state(counters);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

fn record_okx(c: &MockCounters, h: &HeaderMap, q: &BTreeMap<String, String>) {
    c.okx_hits.fetch_add(1, Ordering::SeqCst);
    c.seen_okx_queries.lock().unwrap().push(q.clone());
    let mut map = BTreeMap::new();
    for k in [
        "ok-access-key",
        "ok-access-passphrase",
        "ok-access-timestamp",
        "ok-access-sign",
        "ok-access-project",
    ] {
        if let Some(v) = h.get(k).and_then(|x| x.to_str().ok()) {
            map.insert(k.to_owned(), v.to_owned());
        }
    }
    c.seen_okx_headers.lock().unwrap().push(map);
}

async fn okx_quote(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Response {
    record_okx(&c, &h, &q);
    if let Some(secret) = c.fail_with_secret.lock().unwrap().take() {
        return Json(json!({"code": "50011", "msg": format!("bad key {secret}")})).into_response();
    }
    let to_amt = c
        .okx_quote_to_amount
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| "101500000000000000000".into());
    Json(json!({
        "code": "0",
        "data": [{
            "chainIndex": q.get("chainIndex").cloned().unwrap_or_default(),
            "fromTokenAmount": q.get("amount").cloned().unwrap_or_default(),
            "toTokenAmount": to_amt,
            "toToken": {"decimal": "18", "tokenSymbol": "USDT"}
        }]
    }))
    .into_response()
}

async fn okx_swap(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    record_okx(&c, &h, &q);
    if let Some(ov) = c.okx_swap_override.lock().unwrap().take() {
        return Json(ov);
    }
    Json(json!({
        "code": "0",
        "data": [{
            "routerResult": {"toTokenAmount": "101500000000000000000"},
            "signatureData": [""],
            "tx": {
                "to": "0x2222222222222222222222222222222222222222",
                "data": "0xdeadbeef",
                "value": "0",
                "gas": "250000",
                "minReceiveAmount": "100000000000000000000"
            }
        }]
    }))
}

async fn okx_approve(
    State(c): State<Arc<MockCounters>>,
    h: HeaderMap,
    Query(q): Query<BTreeMap<String, String>>,
) -> Json<Value> {
    record_okx(&c, &h, &q);
    Json(json!({
        "code": "0",
        "data": [{
            "dexContractAddress": "0x3333333333333333333333333333333333333333",
            "data": "0x095ea7b300000000",
            "gasLimit": "60000"
        }]
    }))
}

fn write_wallet(
    dir: &std::path::Path,
    name: &str,
    client_id: &str,
    session_id: Option<&str>,
    key: &[u8; 32],
) {
    crypto::save_session_file_atomic(&dir.join(name), client_id, session_id, key).unwrap();
}

#[test]
fn baw_1_13_1_node_cross_crypto_and_plaintext_client_id() {
    let instance = "baw-cross-test-instance-1.13.1";
    let key = crypto::derive_key(instance);
    let enc_cid = "AAECAwQFBgcICQoLDA0ODz4vAWfWBx2xjtT99FLouIsjTNyrwU9jgSB634vDdzaAYLfIp1WC8WiICOMnN5/Pph+Rkjw=";
    let enc_sid =
        "AAECAwQFBgcICQoLDA0OD3x7QyW4WEPkxrmtpxeavechTK6iqggyz2cqnuGCLWjQOwcR4umMtXSFi5cWtAtryI0=";

    let dec_cid = crypto::decrypt(enc_cid, &key).unwrap();
    let dec_sid = crypto::decrypt(enc_sid, &key).unwrap();
    assert_eq!(dec_cid.as_str(), "11111111-2222-4333-8444-555555555555");
    assert_eq!(dec_sid.as_str(), "sess_node_baw_1_13_1_secret_token");

    let tmp = tempfile::tempdir().unwrap();
    let wdir = tmp.path().join("w_plain");
    std::fs::create_dir_all(&wdir).unwrap();
    std::fs::write(
        wdir.join("session.json"),
        json!({"clientId": "11111111-2222-4333-8444-555555555555", "sessionId": enc_sid})
            .to_string(),
    )
    .unwrap();
    let loaded = crypto::load_session_file(&wdir.join("session.json"), &key).unwrap();
    assert_eq!(loaded.client_id, "11111111-2222-4333-8444-555555555555");
    assert_eq!(
        loaded.session_id.as_str(),
        "sess_node_baw_1_13_1_secret_token"
    );

    crypto::save_session_file_atomic(
        &tmp.path().join("w_atomic"),
        &loaded.client_id,
        Some(&loaded.session_id),
        &key,
    )
    .unwrap();
    let meta = std::fs::metadata(tmp.path().join("w_atomic/session.json")).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
}

#[test]
fn loopback_bind_enforcement() {
    assert!(validate_loopback_bind("127.0.0.1:3788").is_ok());
    assert!(validate_loopback_bind("[::1]:3788").is_ok());
    assert!(validate_loopback_bind("0.0.0.0:3788").is_err());
    assert!(validate_loopback_bind("[::]:3788").is_err());
    assert!(validate_loopback_bind("10.0.0.1:3788").is_err());

    assert!(is_loopback_host("127.0.0.1:3788"));
    assert!(is_loopback_host("127.0.0.1"));
    assert!(is_loopback_host("localhost:3788"));
    assert!(is_loopback_host("LOCALHOST"));
    assert!(is_loopback_host("[::1]:3788"));
    assert!(is_loopback_host("::1"));
    assert!(!is_loopback_host("evil.example:3788"));
    assert!(!is_loopback_host("localhost.evil.example:3788"));
    assert!(!is_loopback_host("[2001:db8::1]:3788"));
    assert!(!is_loopback_host(""));
}

#[test]
fn solana_native_sol_vs_wsol_and_cli_request_encoding() {
    use baw_rs::{binance::normalize_binance_token, okx};

    assert_eq!(okx::to_okx_chain("CT_501"), "501");
    assert_eq!(okx::to_okx_chain(" solana "), "501");
    assert_eq!(okx::to_binance_chain("501"), "CT_501");
    assert_eq!(okx::to_binance_chain(" SOLANA "), "CT_501");
    assert_eq!(okx::normalize_token("56", " 0xAbCdEf "), "0xabcdef");
    assert_eq!(
        okx::normalize_token("56", " native "),
        "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
    );
    assert_eq!(normalize_binance_token("56", " 0xAbCdEf "), "0xabcdef");
    assert_eq!(
        okx::normalize_token("CT_501", "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"),
        "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
    );
    // Native SOL (43-char ...11 on Binance, 32-char 111...11 on OKX) vs SPL WSOL (44-char ...12 preserved!)
    assert_eq!(
        okx::normalize_token("CT_501", "native"),
        "11111111111111111111111111111111"
    );
    assert_eq!(
        okx::normalize_token("CT_501", "So11111111111111111111111111111111111111111"),
        "11111111111111111111111111111111"
    );
    assert_eq!(
        okx::normalize_token("CT_501", "So11111111111111111111111111111111111111112"),
        "So11111111111111111111111111111111111111112"
    );
    assert_eq!(
        normalize_binance_token("CT_501", "native"),
        "So11111111111111111111111111111111111111111"
    );
    assert_eq!(
        normalize_binance_token("CT_501", "11111111111111111111111111111111"),
        "So11111111111111111111111111111111111111111"
    );
    assert_eq!(
        normalize_binance_token("CT_501", "So11111111111111111111111111111111111111112"),
        "So11111111111111111111111111111111111111112"
    );
    assert_eq!(
        normalize_binance_token("56", "native"),
        "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
    );
    assert_eq!(
        normalize_binance_token("56", "0x0000000000000000000000000000000000000000"),
        "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
    );

    // CLI request builder URL-encoding and HTTP method checks
    let sm = Cli::try_parse_from([
        "baw-rs",
        "sign-message",
        "w1",
        "result",
        "--order-id",
        "a&b=c+1",
    ])
    .unwrap();
    let (is_post, path, _) = build_request(sm.command).unwrap();
    assert!(!is_post);
    assert_eq!(
        path,
        "/wallets/w1/sign-message/result?orderId=a%26b%3Dc%2B1"
    );

    let call_ok = Cli::try_parse_from(["baw-rs", "call", "get", "wallets/w1/settings"]).unwrap();
    let (is_post, path, _) = build_request(call_ok.command).unwrap();
    assert!(!is_post);
    assert_eq!(path, "/wallets/w1/settings");

    let (_, bad_wallet_path, _) = build_request(Command::Status {
        wallet: "bad name/1".into(),
    })
    .unwrap();
    assert_eq!(bad_wallet_path, "/wallets/bad%20name%2F1/status");

    let call_bad = Command::Call {
        method: "PUT".into(),
        path: "/health".into(),
        json: None,
    };
    assert!(build_request(call_bad).is_err());

    // Exact decimal slippage math (no IEEE-754 float noise) & arbitrary-precision comparisons
    assert_eq!(okx::percent_to_ratio_decimal("1.1").unwrap(), "0.011");
    assert_eq!(okx::percent_to_ratio_decimal("0.14").unwrap(), "0.0014");
    assert_eq!(okx::percent_to_ratio_decimal("25").unwrap(), "0.25");
    assert!(okx::percent_to_ratio_decimal("0").is_err());
    assert!(okx::percent_to_ratio_decimal("-5").is_err());
    assert!(okx::percent_to_ratio_decimal("100").is_err());
    assert_eq!(
        okx::base_units_to_decimal("100000000000000000000000002", 18).as_deref(),
        Some("100000000.000000000000000002")
    );
    assert_eq!(
        okx::cmp_nonneg_decimals(
            "100000000.000000000000000002",
            "100000000.000000000000000001"
        ),
        Some(std::cmp::Ordering::Greater)
    );
    assert!(!crypto::current_username().is_empty());
}

#[tokio::test]
async fn keepalive_renews_dev_mode_with_preview_only() {
    let counters = Arc::new(MockCounters::default());
    let binance_origin = spawn_mock_binance(Arc::clone(&counters)).await;
    let tmp = tempfile::tempdir().unwrap();
    let instance = "e2e-devmode-instance";
    let key = crypto::derive_key(instance);
    write_wallet(
        tmp.path(),
        "w1",
        "00000001-1111-4222-8333-444444444444",
        Some("secret_sess_w1_token"),
        &key,
    );
    let state = GatewayState::new(
        tmp.path().to_path_buf(),
        instance.into(),
        binance_origin,
        "http://127.0.0.1:9".into(),
        None,
        0,
        3 * 86400,
    )
    .unwrap();
    assert_eq!(state.health()["devmode_renew_secs"], 3 * 86400);

    // Far from expiry: nothing beyond the usual settings/login touch.
    let far = now_secs() + 6 * 86400;
    *counters.dev_mode.lock().unwrap() = Some(json!({"enabled": true, "expiresAt": far}));
    let r = state.run_keepalive_once().await;
    assert_eq!(r[0]["ok"], true);
    assert_eq!(r[0]["devMode"]["renewed"], false);
    assert_eq!(r[0]["devMode"]["expiresAt"], far);
    assert_eq!(counters.sm_preview_hits.load(Ordering::SeqCst), 0);

    // Within the window: one inert EIP-712 preview renews it, and nothing is ever executed.
    let near = now_secs() + 86400;
    *counters.dev_mode.lock().unwrap() = Some(json!({"enabled": true, "expiresAt": near}));
    let r = state.run_keepalive_once().await;
    let dm = &r[0]["devMode"];
    assert_eq!(dm["renewed"], true, "{dm}");
    assert_eq!(dm["previousExpiresAt"], near);
    assert!(dm["expiresAt"].as_i64().unwrap() >= now_secs() + 7 * 86400 - 60);
    assert_eq!(counters.sm_preview_hits.load(Ordering::SeqCst), 1);
    assert_eq!(counters.sm_exec_hits.load(Ordering::SeqCst), 0);
    let body = counters.last_sm_preview_body.lock().unwrap().clone();
    assert_eq!(body["binanceChainId"], "56");
    assert_eq!(body["signType"], "EIP712");
    let msg: Value = serde_json::from_str(body["message"].as_str().unwrap()).unwrap();
    assert_eq!(msg["method"], "eth_signTypedData_v4");
    assert_eq!(
        msg["params"][0],
        "0x1111111111111111111111111111111111111111"
    );
    let typed: Value = serde_json::from_str(msg["params"][1].as_str().unwrap()).unwrap();
    assert_eq!(typed["primaryType"], "Keepalive");
    assert!(typed["domain"].get("verifyingContract").is_none());
    let listed = &state.list_wallets()["wallets"][0]["devMode"];
    assert_eq!(listed["expiresAt"], dm["expiresAt"], "{listed}");
    assert!(listed["remainingHours"].as_f64().unwrap() > 167.0);

    // Disabled (or lapsed) Developer Mode is App-only to re-enable: leave it alone.
    *counters.dev_mode.lock().unwrap() = Some(json!({"enabled": false, "expiresAt": null}));
    let r = state.run_keepalive_once().await;
    assert_eq!(r[0]["devMode"]["enabled"], false);
    assert_eq!(r[0]["devMode"]["renewed"], false);
    assert_eq!(counters.sm_preview_hits.load(Ordering::SeqCst), 1);

    // Upstream latency is tracked per endpoint under short, query-free names.
    let st = state.stats.snapshot();
    let eps = &st["endpoints"];
    assert_eq!(eps["binance/sign-message/preview"]["count"], 1);
    assert_eq!(eps["binance/settings/query"]["count"], 4);
    assert_eq!(eps["binance/login/query"]["errors"], 0);
    assert!(eps["binance/login/query"]["p95_ms"].as_f64().unwrap() > 0.0);
}

// ---------- Gateway harness: mock Binance + OKX upstreams and a live gateway on loopback ----------

const INSTANCE: &str = "e2e-test-instance";
const USDT: &str = "0x55d398326f99059ff775485246999027b3197955";

struct Harness {
    counters: Arc<MockCounters>,
    state: Arc<GatewayState>,
    base: String,
    cli: reqwest::Client,
    tmp: tempfile::TempDir,
    key: Zeroizing<[u8; 32]>,
}

/// Gateway over `wallets` fake sessions (`w1`..), each online with `secret_sess_w{i}_token`.
async fn harness(wallets: usize) -> Harness {
    let counters = Arc::new(MockCounters::default());
    let binance_origin = spawn_mock_binance(Arc::clone(&counters)).await;
    let okx_origin = spawn_mock_okx(Arc::clone(&counters)).await;
    let tmp = tempfile::tempdir().unwrap();
    let key = crypto::derive_key(INSTANCE);
    for i in 1..=wallets {
        write_wallet(
            tmp.path(),
            &format!("w{i}"),
            &format!("0000000{i}-1111-4222-8333-444444444444"),
            Some(&format!("secret_sess_w{i}_token")),
            &key,
        );
    }
    let okx_creds = Some(OkxCreds {
        api_key: Zeroizing::new("okx_api_key_secret".into()),
        secret_key: Zeroizing::new("okx_secret_key_val".into()),
        passphrase: Zeroizing::new("okx_pass_val".into()),
        project_id: Some(Zeroizing::new("okx_proj_123".into())),
    });
    let state = GatewayState::new(
        tmp.path().to_path_buf(),
        INSTANCE.into(),
        binance_origin,
        okx_origin,
        okx_creds,
        0,
        0,
    )
    .unwrap();
    state.prime_wallets().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let cli = reqwest::Client::builder().no_proxy().build().unwrap();
    Harness {
        counters,
        state,
        base,
        cli,
        tmp,
        key,
    }
}

impl Harness {
    async fn get(&self, path: &str) -> reqwest::Response {
        self.cli
            .get(format!("{}{path}", self.base))
            .send()
            .await
            .unwrap()
    }

    async fn post(&self, path: &str, body: Value) -> reqwest::Response {
        self.cli
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    async fn post_empty(&self, path: &str) -> reqwest::Response {
        self.cli
            .post(format!("{}{path}", self.base))
            .send()
            .await
            .unwrap()
    }

    async fn get_json(&self, path: &str) -> Value {
        self.get(path).await.json().await.unwrap()
    }

    async fn post_json(&self, path: &str, body: Value) -> Value {
        self.post(path, body).await.json().await.unwrap()
    }

    fn write_wallet(&self, name: &str, session_id: &str) {
        let n = name.trim_start_matches('w');
        write_wallet(
            self.tmp.path(),
            name,
            &format!("0000000{n}-1111-4222-8333-444444444444"),
            Some(session_id),
            &self.key,
        );
    }

    fn disk_session_id(&self, name: &str) -> String {
        let path = self.tmp.path().join(name).join("session.json");
        crypto::load_session_file(&path, &self.key)
            .unwrap()
            .session_id
            .as_str()
            .to_owned()
    }

    fn hits(&self, counter: &AtomicUsize) -> usize {
        counter.load(Ordering::SeqCst)
    }
}

fn okx_usdt_sell(skip_approve: bool) -> Value {
    json!({
        "binanceChainId": "56",
        "fromToken": USDT,
        "toToken": "native",
        "amount": "1000",
        "skip_approve": skip_approve
    })
}

#[tokio::test]
async fn health_wallets_warmup_and_reload() {
    let h = harness(6).await;
    let health = h.get_json("/health").await;
    assert_eq!(health["ok"], true);
    assert_eq!(health["wallets_total"], 6);
    assert_eq!(health["wallets_online"], 6);
    assert_eq!(health["okx_configured"], true);

    // Priming caches addresses and Developer Mode, so /wallets needs no upstream call.
    let wallets = h.get_json("/wallets").await;
    assert_eq!(wallets["wallets"].as_array().unwrap().len(), 6);
    let w1 = &wallets["wallets"][0];
    assert_eq!(
        w1["addresses"]["56"],
        "0x1111111111111111111111111111111111111111"
    );
    assert_eq!(w1["devMode"]["enabled"], true, "{w1}");

    // /warmup: empty POST, malformed JSON -> 400 instead of silent fallback, valid JSON
    assert_eq!(h.post_empty("/warmup").await.status(), StatusCode::OK);
    let warm_bad = h
        .cli
        .post(format!("{}/warmup", h.base))
        .body("{\"wallets\":\"not_array\"}")
        .send()
        .await
        .unwrap();
    assert_eq!(warm_bad.status(), StatusCode::BAD_REQUEST);
    let warm = h
        .post_json("/warmup", json!({"wallets": ["w1"], "okx": true}))
        .await;
    assert_eq!(warm["wallets"][0]["ok"], true);
    assert_eq!(warm["okx"]["ok"], true);

    // /wallets/reload picks up a newly added wallet directory
    h.write_wallet("w7", "secret_sess_w7");
    let reload: Value = h.post_empty("/wallets/reload").await.json().await.unwrap();
    assert_eq!(reload["loaded"], 7);
}

#[tokio::test]
async fn okx_swap_skip_approve_is_exactly_three_upstream_calls() {
    let h = harness(1).await;
    let c = &h.counters;
    c.binance_hits.store(0, Ordering::SeqCst);
    let r = h
        .post_json(
            "/wallets/w1/okx/swap",
            json!({
                "binanceChainId": 56,
                "fromToken": USDT,
                "toToken": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                "amount": "1",
                "fromTokenDecimals": 18,
                "slippage": 2.5,
                "skip_approve": true
            }),
        )
        .await;
    assert_eq!(r["txHash"], "0xtx_cc_exec");
    assert_eq!(h.hits(&c.okx_hits), 1, "expected exactly 1 OKX HTTP call");
    assert_eq!(
        h.hits(&c.binance_hits),
        2,
        "expected exactly 2 Binance HTTP calls"
    );
    assert!(
        c.last_cc_preview_body
            .lock()
            .unwrap()
            .get("gasLimit")
            .is_none(),
        "default okx/swap must let Binance backend estimate gas instead of capping at raw tx.gas"
    );
    let q = c.seen_okx_queries.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        q.get("amount").map(String::as_str),
        Some("1000000000000000000")
    );
    assert_eq!(q.get("slippagePercent").map(String::as_str), Some("2.5"));
    let hdr = c.seen_okx_headers.lock().unwrap().last().cloned().unwrap();
    assert_eq!(
        hdr.get("ok-access-project").map(String::as_str),
        Some("okx_proj_123")
    );
}

#[tokio::test]
async fn okx_swap_approves_only_when_allowance_is_short() {
    let h = harness(1).await;
    let c = &h.counters;
    let body = json!({
        "binanceChainId": "56",
        "fromToken": USDT,
        "toToken": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
        "amount": "1000000000000000000",
        "slippage": "1",
        "skip_approve": false
    });

    // Unknown allowance: approve, then wait for tx-status ("submitted" -> "confirmed")
    c.binance_hits.store(0, Ordering::SeqCst);
    *c.tx_status_sequence.lock().unwrap() = vec!["submitted".into(), "confirmed".into()];
    let r = h.post_json("/wallets/w1/okx/swap", body.clone()).await;
    assert!(r["approve"]["txHash"].is_string(), "{r}");
    assert_eq!(r["approve"]["confirmation"]["status"], "confirmed");
    assert_eq!(h.hits(&c.tx_status_hits), 2);
    assert_eq!(h.hits(&c.okx_hits), 2);
    // approve-detail + approve preview/execute + 2x tx-status + swap preview/execute
    assert_eq!(h.hits(&c.binance_hits), 7);

    // Allowance below the amount: still approves
    *c.approve_allowance.lock().unwrap() = Some("999999999999999999".into());
    c.cc_exec_hits.store(0, Ordering::SeqCst);
    let r = h.post_json("/wallets/w1/okx/swap", body.clone()).await;
    assert!(r["approve"]["txHash"].is_string(), "{r}");
    assert_eq!(h.hits(&c.cc_exec_hits), 2);

    // Allowance already covers the amount: no approve transaction and no confirmation wait
    *c.approve_allowance.lock().unwrap() = Some("1000000000000000000".into());
    c.binance_hits.store(0, Ordering::SeqCst);
    c.cc_exec_hits.store(0, Ordering::SeqCst);
    c.tx_status_hits.store(0, Ordering::SeqCst);
    let r = h.post_json("/wallets/w1/okx/swap", body).await;
    assert_eq!(r["txHash"], "0xtx_cc_exec");
    assert_eq!(r["approve"]["skipped"], true, "{r}");
    assert_eq!(
        r["approve"]["spender"],
        "0x3333333333333333333333333333333333333333"
    );
    assert_eq!(h.hits(&c.cc_exec_hits), 1);
    assert_eq!(h.hits(&c.tx_status_hits), 0);
    assert_eq!(h.hits(&c.binance_hits), 3);

    // A failed approve (PENDING_CONFIRMATION or reverted) aborts BEFORE calling OKX /swap
    *c.approve_allowance.lock().unwrap() = None;
    c.okx_hits.store(0, Ordering::SeqCst);
    c.cc_exec_pending_confirm.store(1, Ordering::SeqCst);
    let r = h.post("/wallets/w1/okx/swap", okx_usdt_sell(false)).await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        h.hits(&c.okx_hits),
        1,
        "must stop after approve-transaction without hitting /swap"
    );

    c.okx_hits.store(0, Ordering::SeqCst);
    *c.tx_status_sequence.lock().unwrap() = vec!["reverted".into()];
    let r = h.post("/wallets/w1/okx/swap", okx_usdt_sell(false)).await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(h.hits(&c.okx_hits), 1);
}

#[tokio::test]
async fn okx_route_guards_and_failed_simulation_never_execute() {
    let h = harness(1).await;
    let c = &h.counters;
    // Explicit gasLimit is forwarded to the preview
    let mut with_gas = okx_usdt_sell(true);
    with_gas["gasLimit"] = json!("500000");
    let _ = h.post("/wallets/w1/okx/swap", with_gas).await;
    assert_eq!(c.last_cc_preview_body.lock().unwrap()["gasLimit"], 500000);

    // signatureData, ERC-20 non-zero tx.value and zero minReceiveAmount abort BEFORE execute
    for bad_route in [
        json!({"code": "0", "data": [{"signatureData": ["0xpermit_payload"], "tx": {"to": "0x2222222222222222222222222222222222222222", "data": "0xdeadbeef", "value": "0", "minReceiveAmount": "1"}}]}),
        json!({"code": "0", "data": [{"tx": {"to": "0x2222222222222222222222222222222222222222", "data": "0xdeadbeef", "value": "100", "minReceiveAmount": "1"}}]}),
        json!({"code": "0", "data": [{"tx": {"to": "0x2222222222222222222222222222222222222222", "data": "0xdeadbeef", "value": "0", "minReceiveAmount": "0"}}]}),
    ] {
        c.cc_exec_hits.store(0, Ordering::SeqCst);
        *c.okx_swap_override.lock().unwrap() = Some(bad_route);
        let r = h.post("/wallets/w1/okx/swap", okx_usdt_sell(true)).await;
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(h.hits(&c.cc_exec_hits), 0);
    }

    c.cc_exec_hits.store(0, Ordering::SeqCst);
    *c.cc_preview_sim_fail.lock().unwrap() =
        Some(("351805".into(), "execution reverted: out of gas".into()));
    let r = h
        .post(
            "/wallets/w1/contract-call/fire",
            json!({"binanceChainId": "56", "to": "0x2222", "inputData": "0xdeadbeef", "value": "0"}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        h.hits(&c.cc_exec_hits),
        0,
        "failed preview simulation must NEVER broadcast execute"
    );

    // PENDING_CONFIRMATION on the final swap is a 502 directly and ok:false inside /batch
    c.cc_exec_pending_confirm.store(1, Ordering::SeqCst);
    let r = h.post("/wallets/w1/okx/swap", okx_usdt_sell(true)).await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    c.cc_exec_pending_confirm.store(1, Ordering::SeqCst);
    let b = h
        .post_json(
            "/batch",
            json!({"requests": [{"wallet": "w1", "action": "okx-swap", "params": okx_usdt_sell(true)}]}),
        )
        .await;
    assert_eq!(b["results"][0]["ok"], false);
}

#[tokio::test]
async fn best_quote_and_input_validation() {
    let h = harness(1).await;
    let c = &h.counters;
    let best = h
        .post_json(
            "/wallets/w1/best-quote",
            json!({
                "binanceChainId": "56",
                "fromToken": USDT,
                "toToken": "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
                "amount": "1",
                "fromTokenDecimals": 18,
                "slippage": "AUTO"
            }),
        )
        .await;
    assert_eq!(best["best"], "okx");
    assert_eq!(best["binance"]["ok"], true);
    assert_eq!(best["okx"]["ok"], true);

    // Solana native SOL = 9 decimals
    c.seen_okx_queries.lock().unwrap().clear();
    let best_sol = h
        .post_json(
            "/wallets/w1/best-quote",
            json!({
                "binanceChainId": "CT_501",
                "fromToken": "So11111111111111111111111111111111111111111",
                "toToken": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "amount": "1"
            }),
        )
        .await;
    assert_eq!(best_sol["okx"]["ok"], true);
    let sol_q = c.seen_okx_queries.lock().unwrap().last().cloned().unwrap();
    assert_eq!(sol_q.get("amount").map(String::as_str), Some("1000000000"));
    assert_eq!(
        sol_q.get("fromTokenAddress").map(String::as_str),
        Some("11111111111111111111111111111111")
    );

    // Non-native without decimals won't fake 18
    let best_no_dec = h
        .post_json(
            "/wallets/w1/best-quote",
            json!({"binanceChainId": "1", "fromToken": "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48", "toToken": "native", "amount": "100"}),
        )
        .await;
    assert_eq!(best_no_dec["best"], "binance");
    assert_eq!(best_no_dec["okx"]["ok"], false);

    // Out-of-range decimals (>36 or 256) and slippage (-5, 0, 150) rejected with 400
    let r = h
        .post(
            "/wallets/w1/okx/quote",
            json!({"chainIndex": "56", "fromToken": "0xaaa", "toToken": "0xbbb", "amount": "1", "fromTokenDecimals": 256}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    for bad_slip in [json!("-5"), json!(0), json!("150")] {
        let r_b = h
            .post(
                "/wallets/w1/binance/quote",
                json!({"binanceChainId": "56", "fromToken": "native", "toToken": "0xbbb", "amount": "1", "slippage": bad_slip}),
            )
            .await;
        assert_eq!(r_b.status(), StatusCode::BAD_REQUEST);
        let r_o = h
            .post(
                "/wallets/w1/okx/quote",
                json!({"chainIndex": "56", "fromToken": "0xaaa", "toToken": "0xbbb", "amount": "1000", "slippage": bad_slip}),
            )
            .await;
        assert_eq!(r_o.status(), StatusCode::BAD_REQUEST);
    }

    // Arbitrary-precision comparison beyond the 53-bit f64 mantissa (27 significant digits)
    *c.binance_quote_to_amount.lock().unwrap() = Some("100000000.000000000000000001".into());
    *c.okx_quote_to_amount.lock().unwrap() = Some("100000000000000000000000002".into());
    let best_big = h
        .post_json(
            "/wallets/w1/best-quote",
            json!({"binanceChainId": "56", "fromToken": "native", "toToken": "0xbbb", "amount": "1"}),
        )
        .await;
    *c.binance_quote_to_amount.lock().unwrap() = None;
    *c.okx_quote_to_amount.lock().unwrap() = None;
    assert_eq!(best_big["best"], "okx");
    assert_eq!(
        best_big["okx"]["toCoinAmount"],
        "100000000.000000000000000002"
    );

    // Whitespace trimming, blank token 400, identical tokens 400, zero amount 400
    let r = h
        .post(
            "/wallets/w1/binance/quote",
            json!({"binanceChainId": "56", "fromToken": "   ", "toToken": "0xbbb", "amount": "1"}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = h
        .post(
            "/wallets/w1/binance/quote",
            json!({"binanceChainId": " 56 ", "fromToken": " native ", "toToken": " 0xBBB ", "amount": " 1.5 "}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::OK);
    let last_bq = c.last_binance_body.lock().unwrap().clone();
    assert_eq!(
        last_bq["fromToken"],
        "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"
    );
    assert_eq!(last_bq["toToken"], "0xbbb");
    for ep in ["binance/quote", "okx/quote", "best-quote"] {
        let r = h
            .post(
                &format!("/wallets/w1/{ep}"),
                json!({
                    "binanceChainId": "56",
                    "fromToken": "native",
                    "toToken": "0xEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE",
                    "amount": "1"
                }),
            )
            .await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
    let r = h
        .post(
            "/wallets/w1/binance/quote",
            json!({"binanceChainId": "56", "fromToken": "native", "toToken": "0xbbb", "amount": "0"}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn transfer_swap_contract_call_and_sign_message_writes() {
    let h = harness(1).await;
    let c = &h.counters;
    let to = "0x4444444444444444444444444444444444444444";
    let r = h
        .post(
            "/wallets/w1/transfer",
            json!({"binanceChainId": 56, "recipient": to}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "empty amount");
    c.transfer_pending_confirm.store(1, Ordering::SeqCst);
    let r = h
        .post(
            "/wallets/w1/transfer",
            json!({"binanceChainId": 56, "recipient": to, "amount": "0.1"}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let tr = h
        .post_json(
            "/wallets/w1/transfer",
            json!({"binanceChainId": 56, "recipient": to, "amount": 0.1}),
        )
        .await;
    assert_eq!(tr["txHash"], "0xtx_transfer");

    // Binance 1-call swap with exact decimal slippage
    c.binance_hits.store(0, Ordering::SeqCst);
    let bswap = h
        .post_json(
            "/wallets/w1/binance/swap",
            json!({"binanceChainId": "56", "fromToken": "native", "toToken": "0xbbb", "amount": "1", "slippage": "1.1", "mevProtection": true, "gasLevel": "HIGH"}),
        )
        .await;
    assert_eq!(h.hits(&c.binance_hits), 1);
    assert_eq!(bswap["order"]["orderId"], "ord_001");
    assert_eq!(bswap["order"]["slippage"], "0.011");

    // Inner place-order failure code must return HTTP 502 instead of 200
    *c.place_order_inner_err.lock().unwrap() =
        Some(("351999".into(), "Liquidity insufficient".into()));
    let r = h
        .post(
            "/wallets/w1/binance/swap",
            json!({"binanceChainId": "56", "fromToken": "native", "toToken": "0xbbb", "amount": "1"}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    let direct = h
        .post_json(
            "/wallets/w1/binance/swap",
            json!({"binanceChainId": "56", "fromToken": "0xaaa", "toToken": "0xbbb", "amount": "1", "quoteId": "bq_cached"}),
        )
        .await;
    assert_eq!(direct["order"]["quoteId"], "bq_cached");

    let cc = json!({"binanceChainId": "56", "to": "0x2222", "inputData": "0x1234", "value": 0});
    let fire = h.post_json("/wallets/w1/contract-call/fire", cc).await;
    assert_eq!(fire["txHash"], "0xtx_cc_exec");
    assert!(fire["queue_ms"].as_f64().unwrap() < 50.0);

    // PENDING_CONFIRMATION passes only when explicitly allowed; SUBMIT_FAIL is a 502
    let cc = json!({"binanceChainId": "56", "to": "0x2222", "inputData": "0x1234", "value": "0"});
    c.cc_exec_pending_confirm.store(1, Ordering::SeqCst);
    let mut allow = cc.clone();
    allow["allowPendingConfirmation"] = json!(true);
    let r = h.post_json("/wallets/w1/contract-call/fire", allow).await;
    assert_eq!(r["status"], "PENDING_CONFIRMATION");
    *c.cc_exec_fail_status.lock().unwrap() =
        Some(("SUBMIT_FAIL".into(), "insufficient gas".into()));
    let r = h.post("/wallets/w1/contract-call/fire", cc).await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);

    // Direct EIP-712 signature short-circuits without hitting sign-message/result
    let sm = json!({"binanceChainId": "56", "message": "{\"types\":{}}", "signType": "EIP712", "waitResult": true});
    *c.sm_direct_sig.lock().unwrap() = Some("0xdirect_sig".into());
    let r = h
        .post_json("/wallets/w1/sign-message/fire", sm.clone())
        .await;
    assert_eq!(r["result"]["signature"], "0xdirect_sig");
    assert_eq!(h.hits(&c.sm_result_hits), 0);

    // Pending confirmation polls sign-message/result, and EXPIRED stops immediately
    let r = h.post_json("/wallets/w1/sign-message/fire", sm).await;
    assert_eq!(r["result"]["signature"], "0xsig123");
    c.sm_result_hits.store(0, Ordering::SeqCst);
    *c.sm_result_status.lock().unwrap() = Some("EXPIRED".into());
    let r = h
        .post_json(
            "/wallets/w1/sign-message/fire",
            json!({"binanceChainId": "56", "message": "{\"types\":{}}", "waitResult": true, "timeoutMs": 5000}),
        )
        .await;
    assert_eq!(r["result"]["status"], "EXPIRED");
    assert_eq!(h.hits(&c.sm_result_hits), 1);

    // Raw personal_sign messages keep their newlines
    let raw = "Sign in to Example DApp\nNonce: 98765\n";
    let _ = h
        .post(
            "/wallets/w1/sign-message/preview",
            json!({"binanceChainId": "56", "signType": "PERSONAL_SIGN", "message": raw}),
        )
        .await;
    assert_eq!(c.last_sm_preview_body.lock().unwrap()["message"], raw);
}

#[tokio::test]
async fn queries_revoke_tx_replace_and_split_preview_execute() {
    let h = harness(1).await;
    let c = &h.counters;
    for path in [
        "/wallets/w1/gas-price?binanceChainId=56",
        "/wallets/w1/tx-lock?binanceChainId=56",
        "/wallets/w1/binance/orders?binanceChainId=56",
    ] {
        assert_eq!(h.get_json(path).await["status"], "OK", "{path}");
    }
    let th = h
        .get_json("/wallets/w1/tx-history?type=confirmed&binanceChainId=56")
        .await;
    assert!(th["list"].is_array());
    let ap = h.get_json("/wallets/w1/approvals?binanceChainId=56").await;
    assert!(ap["list"].is_array());
    let apd = h
        .post_json(
            "/wallets/w1/approvals/detail",
            json!({"binanceChainId": "56", "tokenContract": "0xaaa", "spender": "0xbbb"}),
        )
        .await;
    assert_eq!(apd["claimed"], true);

    // Permit2 revoke auto-fills permit2ContractAddress
    let rev = h
        .post_json(
            "/wallets/w1/approvals/revoke",
            json!({"binanceChainId": "56", "tokenContract": "0xaaa", "spender": "0xbbb", "type": "permit2"}),
        )
        .await;
    assert_eq!(
        rev["echo"]["permit2ContractAddress"],
        "0x000000000022d473030f116ddee9f6b43ac78ba3"
    );

    // tx speedup / cancel, with SUBMIT_FAIL as 502
    let su = h
        .post_json(
            "/wallets/w1/tx/speedup",
            json!({"originalTxHash": "0xabc", "binanceChainId": "56", "level": "HIGH"}),
        )
        .await;
    assert_eq!(su["status"], "OK");
    *c.tx_replace_fail.lock().unwrap() = Some("nonce already used".into());
    let cancel = json!({"originalTxHash": "0xabc", "binanceChainId": "56"});
    let r = h.post("/wallets/w1/tx/cancel", cancel.clone()).await;
    assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        h.post_json("/wallets/w1/tx/cancel", cancel).await["status"],
        "OK"
    );

    // Pre-armed preview, executed separately
    let ccp = h
        .post_json(
            "/wallets/w1/contract-call/preview",
            json!({"binanceChainId": "56", "to": "0x2222", "inputData": "0x1234", "value": "0"}),
        )
        .await;
    let cce = h
        .post_json(
            "/wallets/w1/contract-call/execute",
            json!({"requestId": ccp["requestId"]}),
        )
        .await;
    assert_eq!(cce["txHash"], "0xtx_cc_exec");

    let smp = h
        .post_json(
            "/wallets/w1/sign-message/preview",
            json!({"binanceChainId": "56", "message": "{}", "signType": "EIP712"}),
        )
        .await;
    let sme = h
        .post_json(
            "/wallets/w1/sign-message/execute",
            json!({"requestId": smp["requestId"]}),
        )
        .await;
    let smr = h
        .get_json(&format!(
            "/wallets/w1/sign-message/result?orderId={}",
            sme["orderId"].as_str().unwrap()
        ))
        .await;
    assert_eq!(smr["signature"], "0xsig123");

    // tx-history type=all / type=status / invalid type, and binance/orders normalization
    let all = h
        .get_json("/wallets/w1/tx-history?type=all&binanceChainId=501")
        .await;
    assert!(all["pending"].is_object());
    assert!(all["confirmed"].is_object());
    assert!(all["list"].is_array());
    let st = h
        .get_json("/wallets/w1/tx-history?type=status&tx=0xabc999&binanceChainId=501")
        .await;
    assert_eq!(st["txHash"], "0xabc999");
    assert_eq!(st["binanceChainId"], "CT_501");
    let r = h.get("/wallets/w1/tx-history?type=bogus").await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let _ = h
        .get("/wallets/w1/binance/orders?binanceChainId=501&fromToken=native")
        .await;
    let last = c.last_binance_body.lock().unwrap().clone();
    assert_eq!(last["binanceChainId"], "CT_501");
    assert_eq!(
        last["fromTokenAddress"],
        "So11111111111111111111111111111111111111111"
    );
}

#[tokio::test]
async fn auth_signin_verify_signout() {
    let h = harness(1).await;
    let signin: Value = h
        .post_empty("/wallets/w_new/auth/signin")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(signin["qrCodeId"], "qr_12345");
    let svg = signin["qrCodeSvg"].as_str().unwrap();
    assert!(svg.contains("<svg") && svg.len() < 64 * 1024);
    // reload must keep the pending login
    let _ = h.post_empty("/wallets/reload").await;

    let verify_bad = h
        .cli
        .post(format!("{}/wallets/w_new/auth/verify", h.base))
        .body("{\"pairingCode\":123456}")
        .send()
        .await
        .unwrap();
    assert_eq!(verify_bad.status(), StatusCode::BAD_REQUEST);
    let r = h
        .post(
            "/wallets/w_new/auth/verify",
            json!({"qrCodeId": "qr_wrong_other", "pairingCode": "AB12CD"}),
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let oversize = h
        .cli
        .post(format!("{}/warmup", h.base))
        .body(vec![b' '; 300 * 1024])
        .send()
        .await
        .unwrap();
    assert_eq!(oversize.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let verify = h
        .post_json(
            "/wallets/w_new/auth/verify",
            json!({"pairingCode": "AB12CD"}),
        )
        .await;
    assert_eq!(verify["status"], "CONNECTED");
    let mode = std::fs::metadata(h.tmp.path().join("w_new/session.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let signout: Value = h
        .post_empty("/wallets/w_new/auth/signout")
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(signout["status"], "LOGGED_OUT");
    assert!(h.disk_session_id("w_new").is_empty());

    // get_or_create_wallet preserves an existing pending_login (no TOCTOU overwrite)
    let _ = h.post_empty("/wallets/w_toctou/auth/signin").await;
    let w = h.state.get_or_create_wallet("w_toctou").unwrap();
    assert!(w.has_pending_login());
}

#[tokio::test]
async fn expired_or_unconnected_session_is_cleared_on_disk() {
    let h = harness(7).await;
    let c = &h.counters;
    // 100001005 clears the session on disk so /wallets/reload will not resurrect it
    *c.expire_once_for.lock().unwrap() = Some("secret_sess_w7_token".into());
    let r = h.get("/wallets/w7/agent-id").await;
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    assert!(
        h.disk_session_id("w7").is_empty(),
        "100001005 must clear sessionId on disk"
    );
    let reload: Value = h.post_empty("/wallets/reload").await.json().await.unwrap();
    assert_eq!(reload["online"], 6);

    // UNCONNECTED during keepalive does the same
    h.write_wallet("w7", "secret_sess_w7_v2");
    let _ = h.post_empty("/wallets/reload").await;
    *c.unconnected_for.lock().unwrap() = Some("secret_sess_w7_v2".into());
    let ka: Value = h.post_empty("/keepalive").await.json().await.unwrap();
    *c.unconnected_for.lock().unwrap() = None;
    let w7 = ka["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["wallet"] == "w7")
        .unwrap();
    assert_eq!(w7["ok"], false);
    assert!(h.disk_session_id("w7").is_empty());
}

#[tokio::test]
async fn keepalive_and_set_cookie_rotation() {
    let h = harness(6).await;
    let c = &h.counters;
    c.settings_hits.store(0, Ordering::SeqCst);
    *c.rotate_cookie_once.lock().unwrap() = Some("rotated_session_w2_v2".into());
    let ka_resp: Value = h.post_empty("/keepalive").await.json().await.unwrap();
    let ka = ka_resp["results"].as_array().unwrap();
    assert_eq!(ka.len(), 6);
    assert_eq!(h.hits(&c.settings_hits), 6);
    assert!(ka.iter().any(|x| x["wallet"] == "w2"
        && x["ok"] == true
        && x["inactiveSignOutTime"] == 1780000000000u64));
    c.seen_cookies.lock().unwrap().clear();
    let _ = h.get("/wallets/w2/agent-id").await;
    assert!(c
        .seen_cookies
        .lock()
        .unwrap()
        .iter()
        .any(|ck| ck.contains("rotated_session_w2_v2")));
    assert_eq!(h.disk_session_id("w2"), "rotated_session_w2_v2");
}

#[tokio::test]
async fn upstream_stats_track_and_reset() {
    let h = harness(1).await;
    *h.counters.tx_status_sequence.lock().unwrap() = vec!["confirmed".into()];
    let r = h
        .post_json("/wallets/w1/okx/swap", okx_usdt_sell(false))
        .await;
    assert_eq!(r["txHash"], "0xtx_cc_exec", "{r}");
    let stats = h.get_json("/stats").await;
    let eps = &stats["endpoints"];
    assert!(eps["okx/swap"]["count"].as_u64().unwrap() >= 1);
    assert!(
        eps["binance/contract-call/execute"]["count"]
            .as_u64()
            .unwrap()
            >= 1
    );
    assert!(eps["binance-tx/tx-status"]["count"].as_u64().unwrap() >= 1);
    assert!(eps.as_object().unwrap().keys().all(|k| !k.contains('?')));
    let _ = h.post_empty("/stats/reset").await;
    let stats = h.get_json("/stats").await;
    assert!(stats["endpoints"].as_object().unwrap().is_empty());
}

#[tokio::test]
async fn csrf_rebinding_batch_limit_and_secret_redaction() {
    let h = harness(1).await;
    let c = &h.counters;
    for (hdr, val) in [
        ("Origin", "https://evil.example"),
        ("Sec-Fetch-Site", "cross-site"),
    ] {
        let r = h
            .cli
            .post(format!("{}/wallets/w1/auth/signout", h.base))
            .header(hdr, val)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{hdr}");
    }
    let rebind = h
        .cli
        .get(format!("{}/wallets", h.base))
        .header("Host", "rebind.evil.example:3788")
        .send()
        .await
        .unwrap();
    assert_eq!(rebind.status(), StatusCode::FORBIDDEN);

    let too_many: Vec<Value> = (0..=MAX_BATCH_SIZE)
        .map(|_| json!({"wallet": "w1", "action": "status"}))
        .collect();
    let r = h.post("/batch", json!({"requests": too_many})).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);

    *c.fail_with_secret.lock().unwrap() = Some("secret_sess_w1_token".into());
    let err_b = h.get_json("/wallets/w1/settings").await;
    assert_eq!(err_b["ok"], false);
    let msg = err_b["error"].as_str().unwrap();
    assert!(!msg.contains("secret_sess_w1_token") && msg.contains("[REDACTED]"));

    *c.fail_with_secret.lock().unwrap() = Some("okx_api_key_secret".into());
    let err_o = h
        .post_json(
            "/wallets/w1/okx/quote",
            json!({"chainIndex": "56", "fromToken": "0xaaa", "toToken": "0xbbb", "amount": "1000"}),
        )
        .await;
    assert_eq!(err_o["ok"], false);
    let msg = err_o["error"].as_str().unwrap();
    assert!(!msg.contains("okx_api_key_secret") && msg.contains("[REDACTED]"));
}

#[tokio::test]
async fn batch_runs_wallets_concurrently() {
    let h = harness(6).await;
    h.counters.delay_ms.store(120, Ordering::SeqCst);
    let mut requests: Vec<Value> = (1..=5)
        .map(|i| json!({"wallet": format!("w{i}"), "action": "balance", "params": {"binanceChainId": "56"}}))
        .collect();
    requests.push(json!({"wallet": "w6", "action": "approvals-detail", "params": {"binanceChainId": 56, "tokenContract": "0xaaa", "spender": "0xbbb"}}));
    let t0 = Instant::now();
    let res = h.post_json("/batch", json!({"requests": requests})).await;
    let wall_ms = t0.elapsed().as_millis();
    let results = res["results"].as_array().unwrap();
    assert_eq!(results.len(), 6);
    assert!(results.iter().all(|r| r["ok"] == true));
    assert!(
        wall_ms < 450,
        "expected 6 concurrent 120ms requests to finish well under 720ms serial (got {wall_ms}ms)"
    );
}

#[tokio::test]
async fn same_wallet_writes_queue_while_other_wallets_stay_concurrent() {
    let h = harness(2).await;
    let c = &h.counters;
    c.delay_ms.store(150, Ordering::SeqCst);
    let fire = |w: &str| json!({"wallet": w, "action": "contract-call-fire", "params": {"binanceChainId": "56", "to": "0x2222", "inputData": "0x", "value": "0"}});
    let res = h
        .post_json(
            "/batch",
            json!({"requests": [fire("w1"), fire("w1"), fire("w2")]}),
        )
        .await;
    let r = res["results"].as_array().unwrap();
    assert!(r.iter().all(|x| x["ok"] == true), "{res}");
    assert_eq!(
        h.hits(&c.cc_overlap),
        0,
        "one wallet must never have two transactions between preview and execute"
    );
    let queued = r[..2]
        .iter()
        .map(|x| x["data"]["queue_ms"].as_f64().unwrap())
        .fold(0.0, f64::max);
    assert!(
        queued >= 100.0,
        "second w1 write should wait for the first ({queued}ms)"
    );
    assert!(r[2]["data"]["queue_ms"].as_f64().unwrap() < 50.0);
}

#[tokio::test]
async fn cas_cookie_rotation_never_resurrects_a_signed_out_session() {
    let h = harness(7).await;
    let c = &h.counters;
    *c.rotate_cookie_for.lock().unwrap() = Some((
        "secret_sess_w7_token".into(),
        "zombie_cookie_after_signout".into(),
    ));
    c.delay_ms.store(120, Ordering::SeqCst);
    let slow_status = h.get("/wallets/w7/status");
    let signout = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        h.post_empty("/wallets/w7/auth/signout").await
    };
    let (slow, so) = tokio::join!(slow_status, signout);
    c.delay_ms.store(0, Ordering::SeqCst);
    assert_eq!(slow.status(), StatusCode::OK);
    assert_eq!(so.status(), StatusCode::OK);
    assert_eq!(
        h.get_json("/wallets/w7/status").await["status"],
        "UNCONNECTED"
    );
    assert!(
        h.disk_session_id("w7").is_empty(),
        "slow in-flight Set-Cookie must never resurrect signed-out session on disk"
    );
}
