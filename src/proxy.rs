use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::config::{SharedState, normalize_base_url};

pub struct RunningServer {
    pub stop_tx: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
struct ProxyCtx {
    state: Arc<SharedState>,
    client: reqwest::Client,
}

pub async fn start_server(state: Arc<SharedState>) -> anyhow::Result<(String, RunningServer)> {
    let (host, port) = {
        let cfg = state.config.read().unwrap();
        (cfg.listen_host.clone(), cfg.listen_port)
    };
    let bind_addr = format!("{host}:{port}");
    let listener = TcpListener::bind(&bind_addr).await?;

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(32)
        .build()?;

    let ctx = ProxyCtx {
        state: state.clone(),
        client,
    };

    let app = Router::new()
        .route("/v1/models", get(list_models))
        .route("/models", get(list_models))
        .fallback(handle_proxy)
        .with_state(ctx);

    let (tx, rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let server = axum::serve(listener, app);
        let _ = server
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
    });

    Ok((
        format!("http://{bind_addr}/v1"),
        RunningServer {
            stop_tx: Some(tx),
        },
    ))
}

impl RunningServer {
    pub fn stop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn list_models(State(ctx): State<ProxyCtx>) -> impl IntoResponse {
    let cfg = ctx.state.config.read().unwrap().clone();
    let data: Vec<Value> = cfg
        .selected_models
        .iter()
        .map(|m| {
            let efforts = cfg.thinking_levels.get(m).cloned().unwrap_or_default();
            json!({
                "id": m,
                "object": "model",
                "created": 1700000000,
                "owned_by": "api-roller",
                "supported_reasoning_efforts": efforts,
            })
        })
        .collect();
    Json(json!({
        "object": "list",
        "data": data
    }))
}

async fn handle_proxy(State(ctx): State<ProxyCtx>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|p| p.as_str().to_string())
        .unwrap_or_else(|| parts.uri.path().to_string());
    let path_only = parts.uri.path().to_string();

    let mut body_bytes = match axum::body::to_bytes(body, 64 * 1024 * 1024).await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": {"message": format!("Failed to read body: {e}")}})),
            )
                .into_response();
        }
    };

    // Parse JSON body once (for chat/completions & responses)
    let is_post_json = parts.method == axum::http::Method::POST
        && (path_only.ends_with("/chat/completions")
            || path_only.ends_with("/responses")
            || path_only.ends_with("/completions"));

    let mut json_body: Option<Value> = if is_post_json {
        serde_json::from_slice(&body_bytes).ok()
    } else {
        None
    };

    // Determine model -> which provider's key pool to use
    let cfg_snapshot = ctx.state.config.read().unwrap().clone();
    let model_name = json_body
        .as_ref()
        .and_then(|v| v.get("model"))
        .and_then(|m| m.as_str())
        .unwrap_or("")
        .to_string();

    let provider = if !model_name.is_empty() {
        cfg_snapshot.provider_for_model(&model_name)
    } else {
        cfg_snapshot.providers.first().cloned().unwrap_or_default()
    };

    if provider.api_keys.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": {"message": "API Roller: Is provider mein koi API key nahi hai. GUI mein key add karein."}})),
        )
            .into_response();
    }

    // Auto-map thinking / reasoning_effort so client never misconfigures
    if let Some(obj) = json_body.as_mut() {
        if let Some(obj_map) = obj.as_object_mut() {
            let supported = cfg_snapshot.thinking_levels.get(&model_name).cloned();
            if let Some(levels) = &supported {
                // Sync reasoning.effort <-> reasoning_effort
                if let Some(eff) = obj_map
                    .get("reasoning")
                    .and_then(|r| r.get("effort"))
                    .and_then(|e| e.as_str())
                    .map(|s| s.to_string())
                {
                    obj_map.insert("reasoning_effort".to_string(), Value::String(eff));
                }
                if let Some(req_eff) = obj_map
                    .get("reasoning_effort")
                    .and_then(|e| e.as_str())
                    .map(|s| s.to_lowercase())
                {
                    if req_eff == "default" || !levels.is_empty() {
                        let mapped = map_effort(&req_eff, levels);
                        match mapped {
                            Some(e) if !levels.is_empty() => {
                                obj_map.insert("reasoning_effort".to_string(), Value::String(e));
                            }
                            _ => {
                                obj_map.remove("reasoning_effort");
                            }
                        }
                    }
                }
            }
        }
        body_bytes = serde_json::to_vec(&json_body).unwrap_or(body_bytes);
    }

    // Upstream target URL: strip leading /v1 if provider base already ends with /v1
    let base = normalize_base_url(&provider.base_url);
    let suffix = if path_and_query.starts_with("/v1") && base.ends_with("/v1") {
        path_and_query.trim_start_matches("/v1").to_string()
    } else {
        path_and_query.clone()
    };
    let target_url = format!("{base}{suffix}");

    let content_type = parts
        .headers
        .get("content-type")
        .and_then(|h| h.to_str().ok())
        .unwrap_or("application/json")
        .to_string();

    let max_attempts = provider.api_keys.len().max(1);
    let mut tried: Vec<String> = Vec::new();
    let ttfb = Duration::from_secs(provider.ttfb_timeout_seconds.max(1));

    // Sync pool keys with provider keys (newest edited/added key goes first automatically)
    {
        let mut pool = ctx.state.key_pool.lock().await;
        pool.sync_keys(&provider.api_keys);
    }

    let mut last_error_body = String::from("Unknown upstream error");
    let mut last_status = StatusCode::BAD_GATEWAY;

    if path_only.ends_with("/chat/completions") || path_only.ends_with("/responses") || path_only.ends_with("/completions") {
        ctx.state.total_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ctx.state.active_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let _guard = RequestGuard { state: ctx.state.clone(), track: path_only.ends_with("/chat/completions") || path_only.ends_with("/responses") || path_only.ends_with("/completions") };

    for attempt in 0..max_attempts {
        if attempt > 0 {
            ctx.state.rotations.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let key = {
            let mut pool = ctx.state.key_pool.lock().await;
            pool.next_key(provider.cooldown_seconds, &tried)
        };
        let Some(key) = key else {
            break;
        };
        tried.push(key.clone());
        if let Ok(mut last) = ctx.state.last_active_key.lock() {
            *last = tail_key(&key);
        }

        let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())
            .unwrap_or(reqwest::Method::POST);
        let mut rb = ctx
            .client
            .request(method, &target_url)
            .bearer_auth(&key)
            .header("Content-Type", content_type.clone());
        // Pass anthropic/api-key style headers only for non-bearer clients if present
        if let Some(ac) = parts.headers.get("anthropic-version") {
            rb = rb.header("anthropic-version", ac);
        }
        if is_post_json || parts.method == axum::http::Method::POST {
            rb = rb.body(body_bytes.clone());
        }

        ctx.state.log(format!(
            "[{}] Attempt {}/{} key ...{}",
            path_only,
            attempt + 1,
            max_attempts,
            tail_key(&key)
        ));

        // 6-second TTFB timeout: if key takes > 6s to respond, switch automatically
        let send_result = tokio::time::timeout(ttfb, rb.send()).await;
        let resp = match send_result {
            Err(_elapsed) => {
                ctx.state.log(format!(
                    "Key ...{} ne {}s mein response nahi diya -> cooldown + next key switch",
                    tail_key(&key),
                    ttfb.as_secs()
                ));
                let mut pool = ctx.state.key_pool.lock().await;
                pool.mark_cooldown(&key, provider.cooldown_seconds.min(15).max(5));
                if let Some(s) = pool.stats.get_mut(&key) {
                    s.last_error = format!("TTFB timeout ({}s)", ttfb.as_secs());
                }
                last_error_body = format!("Timeout after {}s on key ...{}", ttfb.as_secs(), tail_key(&key));
                continue;
            }
            Ok(Err(e)) => {
                ctx.state.log(format!("Key ...{} network error: {e} -> next key", tail_key(&key)));
                let mut pool = ctx.state.key_pool.lock().await;
                pool.mark_cooldown(&key, 10);
                if let Some(s) = pool.stats.get_mut(&key) {
                    s.last_error = "Network error".to_string();
                }
                last_error_body = format!("Network error: {e}");
                continue;
            }
            Ok(Ok(r)) => r,
        };

        let status = resp.status();
        if status.is_success() {
            ctx.state.log(format!("Key ...{} se SUCCESS ({})", tail_key(&key), status.as_u16()));
            if let Ok(mut pool) = ctx.state.key_pool.try_lock() {
                pool.mark_success(&key);
            }
            let resp_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK);
            let mut builder = Response::builder().status(resp_status);
            if let Some(ct) = resp.headers().get("content-type").and_then(|h| h.to_str().ok()) {
                if let Ok(hv) = HeaderValue::from_str(ct) {
                    builder = builder.header("content-type", hv);
                }
            }
            let stream = resp.bytes_stream();
            let body_stream = Body::from_stream(stream);
            return builder.body(body_stream).unwrap_or_else(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "Response build error").into_response()
            });
        }

        // Non-success: 429 / 401 / 403 / 5xx -> cooldown & rotate to next key immediately
        let retry_after = resp
            .headers()
            .get("retry-after")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        let err_text = tokio::time::timeout(Duration::from_secs(3), resp.text())
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        last_error_body = err_text.clone();
        last_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);

        let cd = retry_after.unwrap_or(provider.cooldown_seconds);
        ctx.state.log(format!(
            "Key ...{} ERROR {} -> {}s cooldown, next key par switch",
            tail_key(&key),
            status.as_u16(),
            cd
        ));
        {
            let mut pool = ctx.state.key_pool.lock().await;
            pool.mark_cooldown(&key, cd);
            let msg = format!("HTTP {}", status.as_u16());
            if let Some(s) = pool.stats.get_mut(&key) {
                s.last_error = msg;
            }
        }
    }

    ctx.state.log(format!(
        "Saari API keys fail ho gayi: {}",
        last_error_body.chars().take(200).collect::<String>()
    ));

    let parsed: Option<Value> = serde_json::from_str(&last_error_body).ok();
    if let Some(p) = parsed {
        (last_status, Json(p)).into_response()
    } else {
        (
            last_status,
            Json(json!({
                "error": {
                    "message": format!("API Roller: all {} key(s) failed. Last error: {}", max_attempts, last_error_body.chars().take(400).collect::<String>()),
                    "type": "upstream_error"
                }
            })),
        )
            .into_response()
    }
}

struct RequestGuard {
    state: Arc<SharedState>,
    track: bool,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        if self.track {
            self.state.active_requests.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn tail_key(k: &str) -> String {    let chars: Vec<char> = k.chars().collect();
    let start = chars.len().saturating_sub(4);
    chars[start..].iter().collect()
}

fn effort_rank(e: &str) -> i32 {
    match e {
        "none" => 0,
        "minimal" => 1,
        "default" => 2,
        "low" => 3,
        "medium" => 4,
        "high" => 5,
        "xhigh" | "extra" | "extra_high" | "extrahigh" => 6,
        "max" => 7,
        _ => 4,
    }
}

fn normalize_level(e: &str) -> String {
    match e.to_lowercase().replace([' ', '-'], "_").as_str() {
        "x_high" | "extrahigh" | "extra_high" => "xhigh".to_string(),
        other => other.to_string(),
    }
}

fn map_effort(req: &str, supported: &[String]) -> Option<String> {
    if supported.is_empty() {
        return None;
    }
    let req_n = normalize_level(req);
    if req_n == "default" {
        return Some(supported[0].clone());
    }
    for s in supported {
        if normalize_level(s) == req_n {
            return Some(s.clone());
        }
    }
    // Clamp to nearest lower supported, or lowest available
    let target_rank = effort_rank(&req_n);
    let mut best = supported[0].clone();
    let mut best_diff = i32::MAX;
    for s in supported {
        let d = (effort_rank(s) - target_rank).abs();
        // Prefer lower effort on tie to be conservative
        let score = if effort_rank(s) <= target_rank { d } else { d + 100 };
        if score < best_diff {
            best_diff = score;
            best = s.clone();
        }
    }
    Some(best)
}
