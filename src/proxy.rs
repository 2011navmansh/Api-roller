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
    pub url: String,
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
        self.0.active_requests.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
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

    let app_state = AppState { shared: state.clone(), client };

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

    Ok((url, RunningServer { url, handle }))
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

fn is_retryable_status(code: u16) -> bool {
    code == 429 || code == 401 || code == 403 || code == 408 || code == 409 || code >= 500
}

async fn chat_completions(State(st): State<AppState>, req: Request) -> Response {
    st.shared.total_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let _active_guard = ActiveGuard(st.shared.clone());

    let headers = req.headers().clone();
    let body_bytes = match axum::body::to_bytes(req.into_body(), 32 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return text_err(StatusCode::BAD_REQUEST, &format!("Invalid body: {e}")),
    };

    let body_str = String::from_utf8_lossy(&body_bytes).to_string();
    let body_val: Value = serde_json::from_str(&body_str).unwrap_or(json!({}));
    let model = body_val.get("model").and_then(|m| m.as_str()).unwrap_or("").to_string();

    // Only rewrite reasoning_effort when needed (selected models with known thinking levels)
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

    forward_with_rotation(st, headers, "/chat/completions", payload, true).await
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
    forward_with_rotation_raw(st, method, headers, &path, body_bytes, false).await
}

async fn forward_with_rotation(
    st: AppState,
    headers: HeaderMap,
    path: &str,
    payload: Value,
    is_chat: bool,
) -> Response {
    let body_bytes = serde_json::to_vec(&payload).unwrap_or_default();
    forward_with_rotation_raw(st, reqwest::Method::POST, headers, path, body_bytes, is_chat).await
}

async fn forward_with_rotation_raw(
    st: AppState,
    method: reqwest::Method,
    headers: HeaderMap,
    path: &str,
    body_bytes: Vec<u8>,
    is_chat: bool,
) -> Response {
    let (base_url, provider_keys, cooldown_secs) = {
        let cfg = st.shared.config.read().unwrap();
        let provider = cfg.providers.first().cloned().unwrap_or_default();
        (normalize_base_url(&provider.base_url), provider.api_keys.len(), provider.cooldown_seconds)
    };
    if provider_keys == 0 {
        return text_err(StatusCode::SERVICE_UNAVAILABLE, "No API keys configured in API Roller pool.");
    }

    // Try each pool key at most once per request (up to 32 keys per pass) — no fixed TTFB/6s cutoff.
    let max_attempts = provider_keys.clamp(1, 32);
    let mut exclude: Vec<String> = Vec::new();
    let mut last_status = StatusCode::BAD_GATEWAY;
    let mut last_err_body = Bytes::from_static(b"All upstream API keys failed");
    let mut last_err_text = String::new();

    for attempt in 0..max_attempts {
        let key_opt = {
            let mut pool = st.shared.key_pool.lock().await;
            pool.next_key(cooldown_secs, &exclude)
        };
        let Some(key) = key_opt else { break };

        st.shared.rotations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(mut last) = st.shared.last_active_key.lock() {
            *last = mask_short(&key);
        }
        st.shared.log(format!(
            "Req #{} -> key {} (attempt {})",
            st.shared.total_requests.load(std::sync::atomic::Ordering::Relaxed),
            mask_short(&key),
            attempt + 1
        ));

        let url = format!("{}{}", base_url.trim_end_matches('/'), path);
        let mut upstream_req = st
            .client
            .request(
                reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::POST),
                &url,
            )
            .bearer_auth(&key);

        for (k, v) in headers.iter() {
            let name = k.as_str().to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "host" | "authorization" | "content-length" | "connection" | "accept-encoding"
                    | "transfer-encoding" | "keep-alive" | "proxy-connection"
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
            upstream_req = upstream_req.body(body_bytes.clone());
        }

        // NO time-to-first-byte timeout: slow thinking / queued requests are allowed to finish.
        // Only network/transport errors or error HTTP statuses trigger key rotation.
        let send_result = upstream_req.send().await;

        let resp = match send_result {
            Ok(r) => r,
            Err(e) => {
                {
                    let mut pool = st.shared.key_pool.lock().await;
                    pool.mark_cooldown(&key, cooldown_secs);
                    if let Some(s) = pool.stats.get_mut(&key) {
                        s.last_error = format!("Connection error: {}", short_err(&e.to_string()));
                    }
                }
                st.shared.log(format!(
                    "Key {} network error ({}) -> cooldown {}s, switching key",
                    mask_short(&key), short_err(&e.to_string()), cooldown_secs
                ));
                exclude.push(key);
                continue;
            }
        };

        let status = resp.status();
        if status.is_success() {
            {
                let mut pool = st.shared.key_pool.lock().await;
                pool.mark_success(&key);
            }
            st.shared.log(format!("Key {} OK (HTTP {}) streaming response", mask_short(&key), status.as_u16()));

            let mut out_headers = HeaderMap::new();
            for (k, v) in resp.headers().iter() {
                let name = k.as_str().to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "content-length" | "transfer-encoding" | "connection" | "content-encoding"
                        | "keep-alive" | "trailer"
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
                out_headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("text/event-stream; charset=utf-8"));
                out_headers.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-cache"));
            }

            // Forward chunks as they arrive with no artificial timeout; if upstream drops mid-stream
            // emit a terminal SSE error event + [DONE] so clients don't report a raw "Connection lost".
            let clean_stream = clean_sse_stream(resp.bytes_stream(), is_sse);

            let mut builder = Response::builder().status(status.as_u16());
            if let Ok(h) = builder.headers_mut() {
                *h = out_headers;
            }
            return builder.body(Body::from_stream(clean_stream)).unwrap_or_else(|_| {
                text_err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to build streaming response")
            });
        }

        // Non-2xx: capture body (bounded read) so we can relay error details if all keys fail
        let retryable = is_retryable_status(status.as_u16());
        let err_bytes = match tokio::time::timeout(Duration::from_secs(15), resp.bytes()).await {
            Ok(Ok(b)) => b,
            _ => Bytes::new(),
        };
        let err_str = String::from_utf8_lossy(&err_bytes).to_string();
        let short_msg = extract_err_msg(&err_str);

        if retryable {
            {
                let mut pool = st.shared.key_pool.lock().await;
                pool.mark_cooldown(&key, cooldown_secs);
                if let Some(s) = pool.stats.get_mut(&key) {
                    s.last_error = format!("HTTP {}: {}", status.as_u16(), short_msg);
                }
            }
            st.shared.log(format!(
                "Key {} HTTP {} ({}) -> cooldown {}s, rotating",
                mask_short(&key), status.as_u16(), short_msg, cooldown_secs
            ));
            last_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            last_err_body = err_bytes;
            last_err_text = err_str;
            exclude.push(key);
            continue;
        }

        // Non-retryable client error (400 bad request params, 404 model not found, 422 etc.)
        // Do NOT rotate keys (all keys will fail identically); pass response straight back.
        st.shared.log(format!(
            "Upstream HTTP {} on key {} (non-retryable): {}",
            status.as_u16(), mask_short(&key), short_msg
        ));
        {
            let mut pool = st.shared.key_pool.lock().await;
            pool.mark_success(&key); // not a key fault; don't mark key failed
            if let Some(s) = pool.stats.get_mut(&key) {
                s.fail = s.fail.saturating_sub(1); // keep fail count for actual key errors
            }
        }
        let mut out_headers = HeaderMap::new();
        out_headers.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
        return Response::builder()
            .status(status.as_u16())
            .body(Body::from(err_bytes))
            .unwrap_or_else(|_| text_err(StatusCode::BAD_GATEWAY, "Upstream error"));
    }

    st.shared.log(format!(
        "All tried keys exhausted ({} attempts) -> returning last upstream error HTTP {}",
        max_attempts, last_status.as_u16()
    ));
    let mut resp = Response::builder().status(last_status.as_u16());
    if let Ok(h) = resp.headers_mut() {
        h.insert(header::CONTENT_TYPE, header::HeaderValue::from_static("application/json"));
    }
    let body_out = if last_err_body.is_empty() && !last_err_text.is_empty() {
        Bytes::from(last_err_text)
    } else if last_err_body.is_empty() {
        Bytes::from(serde_json::to_vec(&json!({
            "error": {"message": "All API keys in the pool failed or are rate-limited. Try again shortly.", "type": "rate_limit_error"}
        })).unwrap_or_default())
    } else {
        last_err_body
    };
    resp.body(Body::from(body_out))
        .unwrap_or_else(|_| text_err(StatusCode::BAD_GATEWAY, "Upstream keys exhausted"))
}

/// Wraps an upstream byte stream into a clean SSE stream that never aborts the HTTP body mid-frame.
/// On upstream read error it emits a terminal SSE error event + `[DONE]` and then ends cleanly.
fn clean_sse_stream<S>(stream: S, is_sse: bool) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    S: futures_util::Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
{
    enum State<S> {
        Active(S),
        Tail(std::vec::IntoIter<Vec<u8>>),
        Done,
    }
    let init = State::Active(stream);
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
                            let items = vec![msg.into_bytes()];
                            let mut iter = State::Tail(items.into_iter());
                            // Emit first chunk immediately by recursing once
                            if let State::Tail(ref mut inner) = iter {
                                if let Some(first) = inner.next() {
                                    return Some((Ok(Bytes::from(first)), iter));
                                }
                            }
                            None
                        } else {
                            Some((Err(std::io::Error::new(std::io::ErrorKind::Other, short_err(&e.to_string())))), State::Done)
                        }
                    }
                    None => Some((Ok(Bytes::new()), State::Done)).filter(|_| false),
                },
                State::Tail(mut iter) => match iter.next() {
                    Some(b) => Some((Ok(Bytes::from(b)), State::Tail(iter))),
                    None => None,
                },
                State::Done => None,
            }
        }
    })
}

fn empty_marker_stream() -> futures_util::stream::Empty<Result<Bytes, std::io::Error>> {
    futures_util::stream::empty()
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
