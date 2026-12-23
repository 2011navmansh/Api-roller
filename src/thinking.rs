use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{SharedState, normalize_base_url};

const CANDIDATE_EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

fn is_non_reasoning_kind(id: &str) -> bool {
    let low = id.to_lowercase();
    [
        "embed", "whisper", "tts", "dall-e", "image", "audio", "transcribe", "rerank", "moderation",
    ]
    .iter()
    .any(|k| low.contains(k))
}

/// Fetch available models from provider `/models` endpoint.
pub async fn fetch_models(
    base_url: &str,
    keys: &[String],
    client: &Client,
) -> anyhow::Result<Vec<(String, Option<Vec<String>>)>> {
    let base = normalize_base_url(base_url);
    let mut last_err = String::new();
    for key in keys.iter().take(5) {
        let resp = client
            .get(format!("{base}/models"))
            .bearer_auth(key)
            .timeout(Duration::from_secs(20))
            .send()
            .await;
        match resp {
            Ok(r) if r.status().is_success() => {
                let val: Value = r.json().await?;
                let mut out = Vec::new();
                if let Some(arr) = val.get("data").and_then(|d| d.as_array()) {
                    for m in arr {
                        if let Some(id) = m.get("id").and_then(|i| i.as_str()) {
                            let meta_efforts = extract_meta_efforts(m);
                            out.push((id.to_string(), meta_efforts));
                        }
                    }
                }
                out.sort_by(|a, b| a.0.cmp(&b.0));
                return Ok(out);
            }
            Ok(r) => {
                last_err = format!("HTTP {}", r.status());
            }
            Err(e) => {
                last_err = e.to_string();
            }
        }
    }
    anyhow::bail!("Failed to fetch models: {last_err}")
}

fn extract_meta_efforts(m: &Value) -> Option<Vec<String>> {
    if let Some(arr) = m.get("supported_reasoning_efforts").and_then(|v| v.as_array()) {
        let list: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();
        if !list.is_empty() {
            return Some(list);
        }
    }
    if let Some(reasoning) = m.get("reasoning") {
        for field in ["supported_efforts", "efforts", "allowed_efforts"] {
            if let Some(arr) = reasoning.get(field).and_then(|v| v.as_array()) {
                let list: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                    .collect();
                if !list.is_empty() {
                    return Some(list);
                }
            }
        }
    }
    None
}

/// Auto-detect thinking levels for all selected models concurrently (bounded RAM & speed).
pub async fn auto_detect_thinking(state: Arc<SharedState>, provider_idx: usize, models: Vec<String>) {
    let (base_url, keys) = {
        let cfg = state.config.read().unwrap();
        if let Some(p) = cfg.providers.get(provider_idx) {
            (p.base_url.clone(), p.api_keys.clone())
        } else {
            return;
        }
    };
    if keys.is_empty() {
        state.log("Thinking detection skipped: no API keys in the pool");
        return;
    }

    let base = normalize_base_url(&base_url);
    let client = Client::new();
    let sem = Arc::new(tokio::sync::Semaphore::new(8));
    let key_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));

    let tasks: Vec<_> = models
        .into_iter()
        .map(|model| {
            let sem = sem.clone();
            let base = base.clone();
            let keys = keys.clone();
            let client = client.clone();
            let key_idx = key_idx.clone();
            let state = state.clone();
            tokio::spawn(async move {
                let _permit = sem.acquire().await.ok();
                let levels = if is_non_reasoning_kind(&model) {
                    vec!["default".to_string()]
                } else {
                    detect_one(&client, &base, &keys, &key_idx, &model).await
                };
                state.log(format!("Model '{model}' thinking levels: {}", levels.join(", ")));
                (model, levels)
            })
        })
        .collect();

    let mut new_map = HashMap::new();
    for t in tasks {
        if let Ok((m, levels)) = t.await {
            new_map.insert(m, levels);
        }
    }

    {
        let mut cfg = state.config.write().unwrap();
        for (k, v) in new_map {
            cfg.thinking_levels.insert(k, v);
        }
        let _ = cfg.save(&state.path);
    }
    state.log("Thinking levels auto-detected for all selected models.");
}

async fn detect_one(
    client: &Client,
    base: &str,
    keys: &[String],
    key_idx: &Arc<std::sync::atomic::AtomicUsize>,
    model: &str,
) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut support_unsupported_msg: Option<String> = None;

    for &eff in CANDIDATE_EFFORTS {
        let body = json!({
            "model": model,
            "messages": [{"role": "user", "content": "Hi"}],
            "max_tokens": 1,
            "reasoning_effort": eff
        });

        let mut got_resp = false;
        let attempts = keys.len().min(3).max(1);
        for _ in 0..attempts {
            let i = key_idx.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % keys.len();
            let key = &keys[i];
            let res = tokio::time::timeout(
                Duration::from_secs(12),
                client
                    .post(format!("{base}/chat/completions"))
                    .bearer_auth(key)
                    .json(&body)
                    .send(),
            )
            .await;

            match res {
                Ok(Ok(r)) => {
                    let status = r.status().as_u16();
                    let text = r.text().await.unwrap_or_default();
                    got_resp = true;
                    if status == 200 {
                        found.push(eff.to_string());
                    } else if status == 401 || status == 403 || status == 429 {
                        continue;
                    } else {
                        if let Some(parsed) = parse_supported_from_error(&text) {
                            return parsed;
                        }
                        if text.to_lowercase().contains("reasoning_effort")
                            || text.to_lowercase().contains("reasoning effort")
                        {
                            support_unsupported_msg = Some(text.chars().take(120).collect());
                        }
                    }
                    break;
                }
                _ => continue,
            }
        }
        if !got_resp {
            continue;
        }
    }

    if found.is_empty() {
        if support_unsupported_msg.is_some() {
            return vec!["default".to_string()];
        }
        // Fallback: standard safe set that most OpenAI-compatible models accept
        return vec!["low".to_string(), "medium".to_string(), "high".to_string()];
    }

    let ordered = ["low", "medium", "high", "xhigh", "max"];
    let mut sorted: Vec<String> = Vec::new();
    for k in ordered {
        if found.iter().any(|f| f == k) {
            sorted.push(k.to_string());
        }
    }
    for f in found {
        if !sorted.contains(&f) {
            sorted.push(f);
        }
    }
    sorted
}

fn parse_supported_from_error(text: &str) -> Option<Vec<String>> {
    let low = text.to_lowercase();
    if !low.contains("reasoning_effort") && !low.contains("effort") {
        return None;
    }
    let mut found = Vec::new();
    for cand in ["none", "minimal", "low", "medium", "high", "xhigh", "max"] {
        if low.contains(&format!("\"{cand}\"")) || low.contains(&format!("'{cand}'")) {
            found.push(cand.to_string());
        }
    }
    if found.len() >= 2 {
        if found.iter().any(|f| f == "low") {
            found.retain(|f| f != "none");
        }
        return Some(found);
    }
    None
}

/// Clamp the client's requested reasoning_effort into the model's supported levels.
pub fn rewrite_chat_body(body: &[u8], model: &str, levels: &[String]) -> anyhow::Result<Vec<u8>> {
    let mut val: Value = serde_json::from_slice(body)?;
    let Some(obj) = val.as_object_mut() else {
        return Ok(body.to_vec());
    };

    let supported: Vec<String> = levels
        .iter()
        .filter(|l| l.as_str() != "default")
        .map(|l| l.to_lowercase())
        .collect();

    // Clamp `reasoning_effort` (or nested `reasoning.effort`)
    let requested = obj
        .get("reasoning_effort")
        .and_then(|v| v.as_str())
        .map(|s| s.to_lowercase())
        .or_else(|| {
            obj.get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_lowercase())
        });

    if let Some(req) = requested {
        let mapped = if supported.is_empty() {
            None
        } else if supported.contains(&req) {
            Some(req.clone())
        } else {
            Some(clamp_effort(&req, &supported))
        };
        if let Some(m) = mapped {
            if obj.contains_key("reasoning_effort") {
                obj.insert("reasoning_effort".to_string(), Value::String(m.clone()));
            }
            if let Some(reasoning) = obj.get_mut("reasoning").and_then(|r| r.as_object_mut()) {
                if reasoning.contains_key("effort") {
                    reasoning.insert("effort".to_string(), Value::String(m));
                }
            }
        }
    }

    // Some models reject reasoning_effort entirely (only "default" known).
    if levels.len() == 1 && levels[0] == "default" {
        obj.remove("reasoning_effort");
        if let Some(reasoning) = obj.get_mut("reasoning").and_then(|r| r.as_object_mut()) {
            reasoning.remove("effort");
        }
    }

    let _ = model;
    Ok(serde_json::to_vec(&val)?)
}

fn clamp_effort(req: &str, supported: &[String]) -> String {
    let order = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];
    let req_rank = order.iter().position(|x| *x == req).unwrap_or(3);
    // Pick the highest supported level that does not exceed the request; else the lowest supported.
    let mut best: Option<(usize, &String)> = None;
    for s in supported {
        let rank = order.iter().position(|x| *x == s.as_str()).unwrap_or(3);
        if rank <= req_rank && best.map(|(r, _)| rank > r).unwrap_or(true) {
            best = Some((rank, s));
        }
    }
    if let Some((_, s)) = best {
        return s.clone();
    }
    let mut lowest: Option<(usize, &String)> = None;
    for s in supported {
        let rank = order.iter().position(|x| *x == s.as_str()).unwrap_or(3);
        if lowest.map(|(r, _)| rank < r).unwrap_or(true) {
            lowest = Some((rank, s));
        }
    }
    lowest.map(|(_, s)| s.clone()).unwrap_or_else(|| req.to_string())
}
