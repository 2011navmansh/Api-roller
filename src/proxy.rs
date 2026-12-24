use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{any, get, post},
};
use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use crate::config::{SharedState, normalize_base_url};
use crate::thinking::rewrite_chat_body;

pub struct RunningServer {
    pub handle: JoinHandle<()>,
}

impl RunningServer {
    pub fn stop(&self) {
        self.handle.abort();
    }
}

#[derive(Clone)]
struct AppState {
    shared: Arc<SharedState>,
    client: Client,
}

struct ActiveGuard(Arc<SharedState>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0
            .active_requests
            .fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

pub async fn start_server(state: Arc<SharedState>) -> anyhow::Result<(String, RunningServer)> {
    let (host, port) = {
        let cfg = state.config.read().unwrap();
        (cfg.listen_host.clone(), cfg.listen_port)
    };

    let client = Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(Duration::from_secs(120))
        .pool_max_idle_per_host(32)
        .build()?;

    let app_state = AppState {
        shared: state.clone(),
        client,
    };

    let app = Router::new()
        .route("/v1/models", get(list_models))
        .route("/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/chat/completions", post(chat_completions))
        .route("/v1/responses", post(passthrough))
        .route("/responses", post(passthrough))
        .route("/v1/{*rest}", any(passthrough))
        .route("/{*rest}", any(passthrough))
        .route("/", get(|| async { "API Roller relay online" }))
        .with_state(app_state);

    let listener = TcpListener::bind(format!("{host}:{port}")).await?;
    let addr = listener.local_addr()?;
    let url = format!("http://{}:{}/v1", host, addr.port());

    let handle = tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            eprintln!("Server error: {e}");
        }
    });

    Ok((url, RunningServer { handle }))
}

async fn list_models(State(st): State<AppState>) -> impl IntoResponse {
    let cfg = st.shared.config.read().unwrap().clone();
    let mut data = Vec::new();
    for id in &cfg.selected_models {
        let levels = cfg.thinking_levels.get(id).cloned().unwrap_or_default();
        let mut supported = vec!["chat_completions".to_string()];
        if !levels.is_empty() && levels[0] != "default" {
            supported.push("reasoning_effort".to_string());
        }
        data.push(json!({
            "id": id,
            "object": "model",
            "created": 1730000000u64,
            "owned_by": "api-roller",
            "supported_parameters": supported,
            "thinking_levels": levels,
        }));
    }
    axum::Json(json!({ "object": "list", "data": data }))
}

fn mask_short(k: &str) -> String {
    let n = k.chars().count();
    if n <= 4 {
        return "****".to_string();
    }
    format!("...{}", k.chars().skip(n - 4).collect::<String>())
}

fn report_error(st: &SharedState, msg: &str) {
    let short: String = msg.chars().take(200).collect();
    st.log(format!("__TOAST_ERR__:{short}"));
}

async fn chat_completions(State(st): State<AppState>, req: Request) -> Response {
    st.shared
        .total_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _active_guard = ActiveGuard(st.shared.clone());

    let headers = req.headers().clone();
    let body_bytes = match axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return text_err(StatusCode::BAD_REQUEST, &format!("Invalid body: {e}")),
    };

    let body_val: Value = serde_json::from_slice(&body_bytes).unwrap_or(json!({}));
    let model = body_val
        .get("model")
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();

    // Clamp reasoning_effort to the model's known thinking levels (if any)
    let (selected, thinking_map) = {
        let cfg = st.shared.config.read().unwrap();
        (cfg.selected_models.clone(), cfg.thinking_levels.clone())
    };
    let payload = if !model.is_empty() && (selected.is_empty() || selected.contains(&model)) {
        let levels = thinking_map.get(&model).map(|v| v.as_slice()).unwrap_or(&[]);
        rewrite_chat_body(&body_bytes, &model, levels)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_else(|| body_val.clone())
    } else {
        body_val.clone()
    };

    forward(st, headers, "/chat/completions", payload, true).await
}

async fn passthrough(State(st): State<AppState>, req: Request) -> Response {
    let uri = req.uri().clone();
    let mut path = uri.path().to_string();
    if !path.starts_with("/v1") {
        path = format!("/v1{path}");
    }
    if let Some(q) = uri.query() {
        path.push('?');
        path.push_str(q);
    }
    let method = req.method().clone();
    let headers = req.headers().clone();
    let body_bytes = match axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return text_err(StatusCode::BAD_REQUEST, &format!("Invalid body: {e}")),
    };
    forward_raw(st, method, headers, &path, body_bytes.to_vec(), false).await
}

async fn forward(
    st: AppState,
    headers: HeaderMap,
    path: &str,
    payload: Value,
    is_chat: bool,
) -> Response {
    let body_bytes = serde_json::to_vec(&payload).unwrap_or_default();
    forward_raw(st, reqwest::Method::POST, headers, path, body_bytes, is_chat).await
}

/// Single key per request: round-robin pick, forward, return whatever upstream says.
/// There is NO automatic key switching / failover / cooldown.
async fn forward_raw(
    st: AppState,
    method: reqwest::Method,
    headers: HeaderMap,
    path: &str,
    body_bytes: Vec<u8>,
    is_chat: bool,
) -> Response {
    let (base_url, key_count) = {
        let cfg = st.shared.config.read().unwrap();
        let provider = cfg.providers.first().cloned().unwrap_or_default();
        (normalize_base_url(&provider.base_url), provider.api_keys.len())
    };
    if key_count == 0 {
        let msg = "No API keys configured in API Roller pool.";
        report_error(&st.shared, msg);
        return text_err(StatusCode::SERVICE_UNAVAILABLE, msg);
    }

    let key_opt = {
        let mut pool = st.shared.key_pool.lock().await;
        pool.next_key()
    };
    let Some(key) = key_opt else {
        let msg = "No API keys configured in API Roller pool.";
        report_error(&st.shared, msg);
        return text_err(StatusCode::SERVICE_UNAVAILABLE, msg);
    };

    let req_no = st.shared.total_requests.load(std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut last) = st.shared.last_active_key.lock() {
        *last = mask_short(&key);
    }
    st.shared.log(format!("Req #{req_no} -> key {}", mask_short(&key)));

    let url = format!("{}{}", base_url.trim_end_matches('/'), path);
    let mut upstream_req = st
        .client
        .request(
            reqwest::Method::from_bytes(method.as_str().as_bytes())
                .unwrap_or(reqwest::Method::POST),
            &url,
        )
        .bearer_auth(&key);

    for (k, v) in headers.iter() {
        let name = k.as_str().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "host"
                | "authorization"
                | "content-length"
                | "connection"
                | "accept-encoding"
                | "transfer-encoding"
                | "keep-alive"
                | "proxy-connection"
        ) {
            continue;
        }
        if let Ok(val) = reqwest::header::HeaderValue::from_bytes(v.as_bytes()) {
            if let Ok(name_parsed) = reqwest::header::HeaderName::from_bytes(name.as_bytes()) {
                upstream_req = upstream_req.header(name_parsed, val);
            }
        }
    }
    upstream_req = upstream_req.header(header::CONTENT_TYPE.as_str(), "application/json");
    if method == reqwest::Method::POST || method == reqwest::Method::PUT || method == reqwest::Method::PATCH {
        upstream_req = upstream_req.body(body_bytes);
    }

    // No TTFB timeout: slow thinking / queued requests are allowed to finish.
    let resp = match upstream_req.send().await {
        Ok(r) => r,
        Err(e) => {
            let short = short_err(&e.to_string());
            {
                let mut pool = st.shared.key_pool.lock().await;
                pool.mark_fail(&key, format!("Network error: {short}"));
            }
            st.shared.log(format!(
                "Key {} network error: {}",
                mask_short(&key),
                short
            ));
            report_error(
                &st.shared,
                &format!("Upstream connection error on {}: {short}", mask_short(&key)),
            );
            return text_err(
                StatusCode::BAD_GATEWAY,
                &format!("Upstream connection error: {short}"),
            );
        }
    };

    let status = resp.status();
    if status.is_success() {
        {
            let mut pool = st.shared.key_pool.lock().await;
            pool.mark_success(&key);
        }
        st.shared.log(format!(
            "Key {} OK (HTTP {}) streaming response",
            mask_short(&key),
            status.as_u16()
        ));

        let mut out_headers = HeaderMap::new();
        for (k, v) in resp.headers().iter() {
            let name = k.as_str().to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "content-length"
                    | "transfer-encoding"
                    | "connection"
                    | "content-encoding"
                    | "keep-alive"
                    | "trailer"
            ) {
                continue;
            }
            if let (Ok(hk), Ok(hv)) = (
                header::HeaderName::from_bytes(k.as_str().as_bytes()),
                header::HeaderValue::from_bytes(v.as_bytes()),
            ) {
                out_headers.insert(hk, hv);
            }
        }

        let is_sse = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.contains("text/event-stream"))
            .unwrap_or(is_chat);

        if is_sse {
            out_headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/event-stream; charset=utf-8"),
            );
            out_headers.insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-cache"),
            );
        }

        let clean_stream = clean_sse_stream(resp.bytes_stream(), is_sse);

        let mut builder = Response::builder().status(status.as_u16());
        if let Some(h) = builder.headers_mut() {
            h.extend(out_headers);
        }
        return builder
            .body(Body::from_stream(clean_stream))
            .unwrap_or_else(|_| {
                text_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to build streaming response",
                )
            });
    }

    // Non-2xx: capture body (bounded read) and relay it straight back to the client.
    // No rotation, no skip, no cooldown — the same key's error reaches the client as-is.
    let err_ct = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let err_bytes = match tokio::time::timeout(Duration::from_secs(15), resp.bytes()).await {
        Ok(Ok(b)) => b,
        _ => Bytes::new(),
    };
    let err_str = String::from_utf8_lossy(&err_bytes).to_string();
    let short_msg = extract_err_msg(&err_str);

    {
        let mut pool = st.shared.key_pool.lock().await;
        pool.mark_fail(&key, format!("HTTP {}: {}", status.as_u16(), short_msg));
    }
    st.shared.log(format!(
        "Upstream HTTP {} on key {} (passed through): {}",
        status.as_u16(),
        mask_short(&key),
        short_msg
    ));
    report_error(
        &st.shared,
        &format!(
            "Upstream HTTP {} on {}: {}",
            status.as_u16(),
            mask_short(&key),
            short_msg
        ),
    );

    let mut err_resp = Response::builder().status(status.as_u16());
    if let Some(h) = err_resp.headers_mut() {
        if let Ok(hv) = header::HeaderValue::from_str(&err_ct) {
            h.insert(header::CONTENT_TYPE, hv);
        }
    }
    err_resp
        .body(Body::from(err_bytes))
        .unwrap_or_else(|_| text_err(StatusCode::BAD_GATEWAY, "Upstream error"))
}

/// Wraps an upstream byte stream so a mid-stream upstream drop ends cleanly with a terminal
/// SSE error event + `[DONE]` instead of aborting the HTTP body mid-frame.
fn clean_sse_stream<S>(
    stream: S,
    is_sse: bool,
) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    enum State<S> {
        Active(std::pin::Pin<Box<S>>),
        Done,
    }
    let init = State::Active(Box::pin(stream));
    futures_util::stream::unfold(init, move |state| {
        let is_sse = is_sse;
        async move {
            match state {
                State::Active(mut s) => match s.next().await {
                    Some(Ok(bytes)) => Some((Ok(bytes), State::Active(s))),
                    Some(Err(e)) => {
                        if is_sse {
                            let msg = format!(
                                "data: {}\n\ndata: [DONE]\n\n",
                                json!({"error": {"message": format!("Upstream stream interrupted: {}", short_err(&e.to_string())), "type": "upstream_stream_error"}})
                            );
                            Some((Ok(Bytes::from(msg)), State::Done))
                        } else {
                            Some((
                                Err(std::io::Error::other(short_err(&e.to_string()))),
                                State::Done,
                            ))
                        }
                    }
                    None => None,
                },
                State::Done => None,
            }
        }
    })
}

fn extract_err_msg(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(msg) = v.pointer("/error/message").and_then(|m| m.as_str()) {
            return msg.chars().take(140).collect();
        }
        if let Some(msg) = v.get("message").and_then(|m| m.as_str()) {
            return msg.chars().take(140).collect();
        }
    }
    body.trim().chars().take(140).collect()
}

fn short_err(s: &str) -> String {
    s.chars().take(120).collect()
}

fn text_err(code: StatusCode, msg: &str) -> Response {
    let body = serde_json::to_vec(&json!({
        "error": {"message": msg, "type": "proxy_error", "code": code.as_u16()}
    }))
    .unwrap_or_default();
    Response::builder()
        .status(code.as_u16())
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}
