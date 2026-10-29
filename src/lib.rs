pub mod binance;
pub mod cli;
pub mod crypto;
pub mod gateway;
pub mod http;
pub mod okx;
pub mod stats;

use axum::http::StatusCode;
use serde_json::Value;

pub const MAX_UPSTREAM_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct AppError {
    pub status: StatusCode,
    pub message: String,
}

macro_rules! err_ctor {
    ($($fn:ident => $code:ident),* $(,)?) => {
        impl AppError {
            $(
                pub fn $fn(m: impl Into<String>) -> Self {
                    Self {
                        status: StatusCode::$code,
                        message: m.into(),
                    }
                }
            )*
        }
    };
}

err_ctor!(
    bad_request => BAD_REQUEST,
    unauthorized => UNAUTHORIZED,
    forbidden => FORBIDDEN,
    not_found => NOT_FOUND,
    upstream => BAD_GATEWAY,
    unavailable => SERVICE_UNAVAILABLE,
    internal => INTERNAL_SERVER_ERROR,
);

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

pub type AppResult<T> = Result<T, AppError>;

pub fn str_opt<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn str_any<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| str_opt(v, k))
}

pub fn str_req<'a>(v: &'a Value, k: &str) -> AppResult<&'a str> {
    str_opt(v, k).ok_or_else(|| AppError::bad_request(format!("missing '{k}'")))
}

pub fn str_req_any<'a>(v: &'a Value, keys: &[&str]) -> AppResult<&'a str> {
    str_any(v, keys).ok_or_else(|| AppError::bad_request(format!("missing '{}'", keys[0])))
}

/// Extract an optional string or JSON number as a trimmed non-empty `String`; reject booleans/objects/arrays.
pub fn val_str_opt(v: &Value, k: &str) -> AppResult<Option<String>> {
    match v.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)),
        Some(Value::Number(n)) => Ok(Some(n.to_string())),
        Some(_) => Err(AppError::bad_request(format!("invalid type for '{k}'"))),
    }
}

pub fn val_str_any(v: &Value, keys: &[&str]) -> AppResult<Option<String>> {
    for &k in keys {
        if let Some(s) = val_str_opt(v, k)? {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

pub fn val_str_req(v: &Value, k: &str) -> AppResult<String> {
    val_str_opt(v, k)?.ok_or_else(|| AppError::bad_request(format!("missing '{k}'")))
}

pub fn val_str_req_any(v: &Value, keys: &[&str]) -> AppResult<String> {
    val_str_any(v, keys)?.ok_or_else(|| AppError::bad_request(format!("missing '{}'", keys[0])))
}

/// Stream an upstream HTTP response body with a strict byte ceiling to prevent unbounded memory growth.
pub async fn read_response_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!(
                "response content-length {len} exceeds {max_bytes} bytes"
            ));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("response body exceeds {max_bytes} bytes"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}
