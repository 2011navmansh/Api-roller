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
            Json(json!({"error": {"message": "API Roller: No API keys in the pool. Add an API key in the GUI first."}})),
        )
            .into_response();
    }

    // Auto-map & sanitize thinking / OpenAI-compatible params so client never misconfigures
    let is_responses_api = path_only.ends_with("/responses");
    if let Some(obj) = json_body.as_mut() {
        if let Some(obj_map) = obj.as_object_mut() {
            // Convert Anthropic / Qwen style thinking toggles into standard OpenAI effort
            if let Some(th) = obj_map.remove("thinking") {
                if let Some(t) = th.as_str() {
                    let mapped: String = match t.to_lowercase().as_str() {
                        "enabled" | "enable" | "true" => "medium".to_string(),
                        "disabled" | "disable" | "false" => "none".to_string(),
                        other => other.to_string(),
                    };
                    obj_map.entry("reasoning_effort").or_insert(json!(mapped));
                } else if th.get("type").and_then(|t| t.as_str()).is_some() {
                    let ty = th["type"].as_str().unwrap_or("");
                    if ty == "enabled" {
                        obj_map.entry("reasoning_effort").or_insert(json!("medium"));
                    } else if ty == "disabled" {
                        obj_map.entry("reasoning_effort").or_insert(json!("none"));
                    }
                } else if th.as_bool() == Some(true) {
                    obj_map.entry("reasoning_effort").or_insert(json!("medium"));
                }
            }
            if let Some(v) = obj_map.remove("enable_thinking") {
                if v.as_bool() == Some(false) {
                    obj_map.entry("reasoning_effort").or_insert(json!("none"));
                }
            }

            // Extract effort from reasoning object OR reasoning_effort
            let mut eff: Option<String> = obj_map
                .get("reasoning_effort")
                .and_then(|e| e.as_str())
                .map(|s| s.to_string());
            if eff.is_none() {
                if let Some(e) = obj_map
                    .get("reasoning")
                    .and_then(|r| r.get("effort"))
                    .and_then(|e| e.as_str())
                {
                    eff = Some(e.to_string());
                }
            }

            let levels = cfg_snapshot.thinking_levels.get(&model_name).cloned();
            let non_reasoning = model_is_non_reasoning(&model_name)
                || levels.as_ref().map(|l| l.len() == 1 && l[0] == "default").unwrap_or(false);

            if non_reasoning {
                // Non-reasoning models reject reasoning fields on strict providers -> strip completely
                obj_map.remove("reasoning_effort");
                obj_map.remove("reasoning");
            } else if is_responses_api {
                // Responses API expects `reasoning: {"effort": "..."}` and NOT `reasoning_effort`
                obj_map.remove("reasoning_effort");
                if let Some(req_eff) = eff {
                    let mapped = levels
                        .as_ref()
                        .filter(|l| !l.is_empty() && !(l.len() == 1 && l[0] == "default"))
                        .and_then(|l| map_effort(&req_eff, l))
                        .unwrap_or_else(|| normalize_level(&req_eff));
                    if mapped != "default" {
                        obj_map.insert("reasoning".to_string(), json!({"effort": mapped}));
                    } else {
                        obj_map.remove("reasoning");
                    }
                }
            } else {
                // /chat/completions expects `reasoning_effort` (top-level). Remove `reasoning` object
                // because strict OpenAI-compatible providers reject it on chat/completions.
                obj_map.remove("reasoning");
                if let Some(req_eff) = eff {
                    let mapped = levels
                        .as_ref()
                        .filter(|l| !l.is_empty() && !(l.len() == 1 && l[0] == "default"))
                        .and_then(|l| map_effort(&req_eff, l))
                        .unwrap_or_else(|| normalize_level(&req_eff));
                    if mapped == "default" {
                        obj_map.remove("reasoning_effort");
                    } else {
                        obj_map.insert("reasoning_effort".to_string(), Value::String(mapped));
                    }
                }
            }

            // max_completion_tokens <-> max_tokens compatibility handled on 400 retry as well
            if !is_responses_api {
                if obj_map.get("max_tokens").is_none() {
                    if let Some(mct) = obj_map.get("max_completion_tokens").cloned() {
                        obj_map.insert("max_tokens".to_string(), mct);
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
    let mut repaired_400 = false;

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
                    "Key ...{} did not respond within {}s -> cooldown + switching to next key",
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
            ctx.state.log(format!("Key ...{} SUCCESS ({})", tail_key(&key), status.as_u16()));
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
        let header_retry = parse_retry_after_headers(resp.headers());
        let err_text = tokio::time::timeout(Duration::from_secs(3), resp.text())
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        let retry_after = header_retry.or_else(|| parse_retry_after_text(&err_text));

        // 400 parameter error -> repair JSON body once and retry SAME key immediately (no cooldown!)
        if status.as_u16() == 400 && !repaired_400 && is_post_json {
            if let Some(fixed) = repair_body_for_400(&body_bytes, &err_text, &path_only) {
                repaired_400 = true;
                body_bytes = fixed;
                ctx.state.log(format!(
                    "HTTP 400 param fix: {} -> retrying immediately with same key",
                    err_text.chars().take(120).collect::<String>()
                ));
                // Re-send on same key
                let method2 = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())
                    .unwrap_or(reqwest::Method::POST);
                let mut rb2 = ctx
                    .client
                    .request(method2, &target_url)
                    .bearer_auth(&key)
                    .header("Content-Type", content_type.clone())
                    .body(body_bytes.clone());
                if let Some(ac) = parts.headers.get("anthropic-version") {
                    rb2 = rb2.header("anthropic-version", ac);
                }
                let r2 = tokio::time::timeout(ttfb, rb2.send()).await;
                match r2 {
                    Ok(Ok(r2)) if r2.status().is_success() => {
                        let status2 = r2.status();
                        ctx.state.log(format!("Repair retry SUCCESS ({})", status2.as_u16()));
                        if let Ok(mut pool) = ctx.state.key_pool.try_lock() {
                            pool.mark_success(&key);
                        }
                        let resp_status = StatusCode::from_u16(status2.as_u16()).unwrap_or(StatusCode::OK);
                        let mut builder = Response::builder().status(resp_status);
                        if let Some(ct) = r2.headers().get("content-type").and_then(|h| h.to_str().ok()) {
                            if let Ok(hv) = HeaderValue::from_str(ct) {
                                builder = builder.header("content-type", hv);
                            }
                        }
                        return builder.body(Body::from_stream(r2.bytes_stream())).unwrap_or_else(|_| {
                            (StatusCode::INTERNAL_SERVER_ERROR, "Response build error").into_response()
                        });
                    }
                    Ok(Ok(r2)) => {
                        let st2 = r2.status();
                        let txt2 = tokio::time::timeout(Duration::from_secs(3), r2.text())
                            .await.ok().and_then(|x| x.ok()).unwrap_or_default();
                        last_error_body = txt2;
                        last_status = StatusCode::from_u16(st2.as_u16()).unwrap_or(StatusCode::BAD_REQUEST);
                    }
                    _ => {
                        last_error_body = "Repair retry timeout/error".to_string();
                        last_status = StatusCode::BAD_GATEWAY;
                    }
                }
                // 400 was a client request error, do NOT put key in cooldown; try next key if multiple or return
                if attempt + 1 < max_attempts {
                    continue;
                }
                break;
            }
        }

        // Pure 400 bad-request (not key quota/auth) -> return to client without burning/cooling keys
        if status.as_u16() == 400 || status.as_u16() == 422 {
            last_error_body = err_text.clone();
            last_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_REQUEST);
            if let Ok(mut pool) = ctx.state.key_pool.try_lock() {
                if let Some(s) = pool.stats.get_mut(&key) {
                    s.fail += 1;
                    s.last_error = format!("HTTP {}", status.as_u16());
                }
            }
            // Try other providers/keys only if model mapping differs? No: 400 is request-specific -> return now
            ctx.state.log(format!("HTTP {} (client request issue, key will not be put on cooldown)", status.as_u16()));
            break;
        }

        last_error_body = err_text.clone();
        last_status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);

        // Respect upstream retry-after for 429/rate-limit, or provider preset otherwise (cap at 30 days)
        let cd = retry_after
            .map(|s| s.clamp(5, 30 * 24 * 3600))
            .unwrap_or(provider.cooldown_seconds)
            .max(1);
        ctx.state.log(format!(
            "Key ...{} ERROR {} -> {}s cooldown, switching to next key",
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
        "All API keys failed: {}",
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

fn model_is_non_reasoning(model: &str) -> bool {
    let m = model.to_lowercase();
    // Explicit non-reasoning families that reject reasoning_effort
    (m.contains("gpt-4o") || m.contains("gpt-4.1") || m.contains("gpt-4-turbo") || m.contains("gpt-3.5")
        || m.contains("deepseek-chat") || m.contains("deepseek-v3") && !m.contains("thinking")
        || m.contains("llama-3") || m.contains("mistral") || m.contains("mixtral") || m.contains("qwen2.5-coder")
        || m.contains("gemini-1.5") || m.contains("gemini-2.0-flash") || m.contains("claude-3-haiku"))
        && !m.contains("thinking") && !m.contains("reasoning")
}

fn repair_body_for_400(body: &[u8], err: &str, path: &str) -> Option<Vec<u8>> {
    let mut v: Value = serde_json::from_slice(body).ok()?;
    let map = v.as_object_mut()?;
    let e = err.to_lowercase();
    let is_resp = path.ends_with("/responses");
    let mut changed = false;

    // 1. reasoning_effort / reasoning unsupported or invalid value
    if e.contains("reasoning_effort") || e.contains("reasoning.effort") || e.contains("reasoning") {
        if e.contains("unsupported") || e.contains("unrecognized") || e.contains("extra") || e.contains("does not support") || e.contains("unknown parameter") {
            if map.remove("reasoning_effort").is_some() { changed = true; }
            if map.remove("reasoning").is_some() { changed = true; }
        } else if e.contains("invalid") || e.contains("not one of") || e.contains("expected") {
            // Try removing unsupported level and let model default handle it
            map.remove("reasoning_effort");
            if let Some(r) = map.get_mut("reasoning").and_then(|r| r.as_object_mut()) {
                r.remove("effort");
            }
            changed = true;
        }
    }

    // 2. max_tokens vs max_completion_tokens
    if e.contains("max_tokens") && e.contains("max_completion_tokens") {
        if map.get("max_completion_tokens").is_some() && (e.contains("use max_completion_tokens") || e.contains("not supported")) {
            let mt = map.remove("max_tokens");
            if let Some(mt) = mt { map.insert("max_completion_tokens".to_string(), mt); changed = true; }
        } else if map.get("max_tokens").is_some() && e.contains("unsupported") {
            let mt = map.remove("max_tokens");
            if let Some(mt) = mt { map.insert("max_completion_tokens".to_string(), mt); changed = true; }
        } else {
            if map.remove("max_completion_tokens").is_some() { changed = true; }
        }
    }

    // 3. temperature / top_p / penalties unsupported with this model (o1/o3/gpt-5 reasoning etc.)
    for p in ["temperature", "top_p", "presence_penalty", "frequency_penalty", "logprobs", "top_logprobs", "logit_bias", "user", "n", "stream_options"] {
        if e.contains(p) && (e.contains("unsupported") || e.contains("does not support") || e.contains("unrecognized") || e.contains("not support") || e.contains("extra") || e.contains("unknown parameter") || e.contains("only the default")) {
            if map.remove(p).is_some() { changed = true; }
        }
    }

    // 4. Responses API vs Chat Completions specific field drift
    if is_resp && e.contains("messages") {
        if let Some(msgs) = map.remove("messages") {
            map.insert("input".to_string(), msgs);
            changed = true;
        }
    }
    if !is_resp && e.contains("input") && map.get("input").is_some() && map.get("messages").is_none() {
        let inp = map.remove("input").unwrap();
        map.insert("messages".to_string(), inp);
        changed = true;
    }

    // Generic: strip unknown parameter mentioned in quotes
    if !changed {
        for marker in ["unknown parameter: '", "unrecognized request argument supplied: ", "extra inputs are not permitted"] {
            if let Some(idx) = e.find(marker) {
                let rest = &e[idx + marker.len()..];
                let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
                if !name.is_empty() && map.remove(&name).is_some() {
                    changed = true;
                }
            }
        }
    }

    if changed { serde_json::to_vec(&v).ok() } else { None }
}

fn parse_retry_after_headers(headers: &axum::http::HeaderMap) -> Option<u64> {
    for name in ["retry-after-ms", "x-ratelimit-retry-after-ms"] {
        if let Some(ms) = headers.get(name).and_then(|v| v.to_str().ok()).and_then(|s| s.parse::<u64>().ok()) {
            return Some((ms + 999) / 1000);
        }
    }
    if let Some(s) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        let t = s.trim();
        if let Ok(sec) = t.parse::<u64>() {
            return Some(sec);
        }
        // HTTP-date (e.g. "Wed, 23 Dec 2026 12:00:00 GMT") via chrono-less rough parse
        if let Some(sec) = parse_http_date_delay(t) {
            return Some(sec);
        }
    }
    // reset timestamp headers (seconds or epoch ms)
    for name in ["x-ratelimit-reset-requests", "x-ratelimit-reset-tokens", "x-ratelimit-reset"] {
        if let Some(val) = headers.get(name).and_then(|v| v.to_str().ok()) {
            if let Some(d) = parse_duration_phrase(val) {
                return Some(d);
            }
            if let Ok(n) = val.trim().parse::<u64>() {
                let now = now_epoch_secs();
                if n > 1_000_000_000_000 {
                    let sec = (n + 999) / 1000;
                    if sec > now { return Some(sec - now); }
                } else if n > now {
                    return Some(n - now);
                }
            }
        }
    }
    None
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse strings like "2h 30m", "6 hours", "45s", "1d 12h", "PT6H" into seconds.
fn parse_duration_phrase(input: &str) -> Option<u64> {
    let s = input.trim().to_lowercase();
    if s.is_empty() { return None; }

    // ISO-8601 duration like PT6H, PT1H30M, P7D
    if s.starts_with('p') {
        let mut total = 0u64;
        let mut num = String::new();
        for c in s[1..].chars() {
            if c.is_ascii_digit() || c == '.' {
                num.push(c);
            } else {
                let v: f64 = num.parse().ok()?;
                num.clear();
                total += match c {
                    'd' => (v * 86400.0) as u64,
                    'h' => (v * 3600.0) as u64,
                    'm' => (v * 60.0) as u64,
                    's' => v as u64,
                    _ => return None,
                };
            }
        }
        return if total > 0 { Some(total) } else { None };
    }

    // Scan number + unit pairs, e.g. "retry after 6 hours 12 minutes" or "in 1h 30m"
    let tokens: Vec<&str> = s.split(|c: char| !c.is_ascii_alphanumeric() && c != '.').filter(|t| !t.is_empty()).collect();
    let mut total = 0u64;
    let mut i = 0;
    while i < tokens.len() {
        if let Ok(val) = tokens[i].parse::<f64>() {
            let unit = tokens.get(i + 1).copied().unwrap_or("s");
            let mult: f64 = if unit.starts_with("ms") || unit == "millisecond" || unit == "milliseconds" {
                i += 1; 0.001
            } else if unit.starts_with("sec") || unit == "s" {
                if i + 1 < tokens.len() { i += 1; }
                1.0
            } else if unit.starts_with("min") || unit == "m" {
                if i + 1 < tokens.len() { i += 1; }
                60.0
            } else if unit.starts_with("h") {
                if i + 1 < tokens.len() { i += 1; }
                3600.0
            } else if unit.starts_with("d") {
                if i + 1 < tokens.len() { i += 1; }
                86400.0
            } else if unit.starts_with("week") || unit.starts_with("wk") {
                if i + 1 < tokens.len() { i += 1; }
                604800.0
            } else {
                1.0
            };
            total += (val * mult).round() as u64;
        }
        i += 1;
    }
    if total > 0 { Some(total) } else { None }
}

fn parse_retry_after_text(body: &str) -> Option<u64> {
    let low = body.to_lowercase();
    let markers = ["try again after ", "try again in ", "retry after ", "retry in ", "resets in ", "reset after ", "available in ", "after "];
    for m in markers {
        if let Some(pos) = low.find(m) {
            let rest = &low[pos + m.len()..(pos + m.len() + 90).min(low.len())];
            if let Some(sec) = parse_duration_phrase(rest) {
                if sec > 0 { return Some(sec.min(30 * 24 * 3600)); }
            }
        }
    }
    None
}

fn parse_http_date_delay(date_str: &str) -> Option<u64> {
    // Minimal IMF-fixdate parser: "Wed, 23 Dec 2026 12:00:00 GMT"
    let parts: Vec<&str> = date_str.split_whitespace().collect();
    if parts.len() < 5 { return None; }
    let day: i64 = parts[1].parse().ok()?;
    let months = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
    let mon = (months.iter().position(|m| m.eq_ignore_ascii_case(parts[2]))? + 1) as i64;
    let year: i64 = parts[3].parse().ok()?;
    let hms: Vec<u64> = parts[4].split(':').filter_map(|x| x.parse().ok()).collect();
    if hms.len() != 3 { return None; }
    // days from civil algorithm (Howard Hinnant)
    let y = year - if mon <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = mon + if mon > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let target_epoch = (days * 86400 + hms[0] as i64 * 3600 + hms[1] as i64 * 60 + hms[2] as i64) as u64;
    let now = now_epoch_secs();
    if target_epoch > now { Some(target_epoch - now) } else { None }
}

fn map_effort(req: &str, supported: &[String]) -> Option<String> {
    let real: Vec<&String> = supported.iter().filter(|s| s.as_str() != "default").collect();
    if real.is_empty() {
        return Some("default".to_string());
    }
    let req_n = normalize_level(req);
    if req_n == "default" {
        return Some("default".to_string());
    }
    for s in &real {
        if normalize_level(s) == req_n {
            return Some((*s).clone());
        }
    }
    // Clamp to nearest lower supported, or closest available
    let target_rank = effort_rank(&req_n);
    let mut best = real[0].clone();
    let mut best_diff = i32::MAX;
    for s in &real {
        let d = (effort_rank(s) - target_rank).abs();
        // Prefer lower effort on tie to be conservative
        let score = if effort_rank(s) <= target_rank { d } else { d + 100 };
        if score < best_diff {
            best_diff = score;
            best = (*s).clone();
        }
    }
    Some(best)
}
