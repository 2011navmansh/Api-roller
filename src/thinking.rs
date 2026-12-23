use futures_util::StreamExt;
use reqwest::Client;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::config::{SharedState, normalize_base_url};

const CANDIDATE_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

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
    anyhow::bail!("Models fetch nahi ho paye: {last_err}")
}

fn extract_meta_efforts(m: &Value) -> Option<Vec<String>> {
    // OpenRouter / some providers: supported_parameters contains reasoning_effort
    // Some providers also provide `reasoning` object or `supported_reasoning_efforts`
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
        state.log("Thinking detect skip: koi API key nahi hai");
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
    state.log("Saare selected models ke thinking levels auto-detect ho gaye.");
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
        for _ in 0..keys.len().min(3).max(1) {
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
                        // Key problem, try next key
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
                _ => continue, // timeout or network err -> try next key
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

    // Put default marker first if low/medium/high exist, sorted logically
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
    // Look for lists like: ["low", "medium", "high"] or one of low, medium, high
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
