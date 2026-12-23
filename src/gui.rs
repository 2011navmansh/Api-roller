use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::window::{ResizeDirection, Window, WindowBuilder};
#[cfg(windows)]
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use wry::{
    NewWindowResponse, PageLoadEvent, ScrollBarStyle, Theme, WebContext, WebView,
    WebViewBuilder, WebViewBuilderExtWindows,
};

use crate::config::{ProviderConfig, SharedState, normalize_base_url};
use crate::proxy::{RunningServer, start_server};
use crate::thinking::{auto_detect_thinking, fetch_models};

const BG: (u8, u8, u8, u8) = (13, 13, 12, 255);

enum BridgeMsg {
    Js(String),
}

#[derive(Deserialize)]
struct IpcMsg {
    cmd: String,
    #[serde(default)]
    data: Value,
}

struct FetchedModel {
    id: String,
    meta_efforts: Option<Vec<String>>,
}

struct Engine {
    state: Arc<SharedState>,
    rt: tokio::runtime::Handle,
    fetched_models: Vec<FetchedModel>,
    server: Option<RunningServer>,
    server_url: String,
    proxy: EventLoopProxy<BridgeMsg>,
    last_fetch: Arc<Mutex<Option<(u64, Result<Vec<(String, Option<Vec<String>>)>, String>)>>>,
}

impl Engine {
    fn new(
        state: Arc<SharedState>,
        rt: tokio::runtime::Handle,
        proxy: EventLoopProxy<BridgeMsg>,
    ) -> Self {
        Self {
            state,
            rt,
            fetched_models: Vec::new(),
            server: None,
            server_url: String::new(),
            proxy,
            last_fetch: Arc::new(Mutex::new(None)),
        }
    }

    fn emit(&self, payload: Value) {
        let s = payload.to_string();
        let js = format!("window.__arReceive && window.__arReceive({s});");
        let _ = self.proxy.send_event(BridgeMsg::Js(js));
    }

    fn toast(&self, msg: &str, kind: &str) {
        self.emit(json!({"type": "toast", "msg": msg, "kind": kind}));
    }

    fn push_full(&mut self) {
        self.cleanup_fetch_result();
        self.emit(self.snapshot());
    }

    fn push_logs(&self) {
        let history = self.state.log_history.lock().map(|h| h.clone()).unwrap_or_default();
        self.emit(json!({"type": "logs", "logs": history}));
    }

    fn cleanup_fetch_result(&mut self) {
        let mut guard = match self.last_fetch.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        let ready = guard.as_ref().map(|(t, _)| t.elapsed() > Duration::from_millis(30)).unwrap_or(false);
        if !ready {
            return;
        }
        if let Some((_, res)) = guard.take() {
            match res {
                Ok(list) => {
                    for (id, _) in &list {
                        self.fetched_models.retain(|m| &m.id != id);
                    }
                    let models: Vec<FetchedModel> = list
                        .into_iter()
                        .map(|(id, meta_efforts)| FetchedModel { id, meta_efforts })
                        .collect();
                    self.emit(json!({
                        "type": "fetchDone",
                        "ok": true,
                        "count": models.len(),
                        "fetched": models.iter().map(|m| json!({"id": m.id, "meta": m.meta_efforts})).collect::<Vec<_>>(),
                        "thinking": self.state.config.read().unwrap().thinking_levels.clone(),
                    }));
                    self.state.log(format!("Fetched {} models from provider.", models.len()));
                }
                Err(e) => {
                    self.toast(&format!("Model fetch failed: {e}"), "err");
                    self.emit(json!({"type": "fetchDone", "ok": false}));
                }
            }
        }
    }

    fn base_provider(&self) -> ProviderConfig {
        self.state
            .config
            .read()
            .unwrap()
            .providers
            .first()
            .cloned()
            .unwrap_or_default()
    }

    fn save_keys(&self, keys: Vec<String>, prioritize: Option<String>) {
        let mut cfg = self.state.config.read().unwrap().clone();
        if cfg.providers.is_empty() {
            cfg.providers.push(ProviderConfig {
                api_keys: keys.clone(),
                ..Default::default()
            });
        } else {
            cfg.providers[0].api_keys = keys.clone();
        }
        self.state.update_config_and_persist(cfg);
        let st = self.state.clone();
        self.rt.spawn(async move {
            let mut pool = st.key_pool.lock().await;
            if let Some(k) = prioritize {
                pool.prioritize(&k, &keys);
            } else {
                pool.sync_keys(&keys);
            }
        });
    }

    fn snapshot(&self) -> Value {
        let cfg = self.state.config.read().unwrap().clone();
        let p = cfg.providers.first().cloned().unwrap_or_default();
        let now = Instant::now();

        let pool = self.state.key_pool.try_lock().ok();
        let keys: Vec<Value> = p
            .api_keys
            .iter()
            .enumerate()
            .map(|(idx, k)| {
                let mut rank = idx;
                let mut ok = 0u64;
                let mut fail = 0u64;
                let mut cd_left = 0u64;
                let mut cd_total = 0u64;
                let mut last_err = String::new();
                if let Some(pool) = &pool {
                    if let Some(pos) = pool.ordered_keys.iter().position(|ok_k| ok_k == k) {
                        rank = pos;
                    }
                    if let Some(st) = pool.stats.get(k) {
                        ok = st.ok;
                        fail = st.fail;
                        last_err = st.last_error.clone();
                        if let Some(until) = st.cooldown_until {
                            if until > now {
                                cd_left = (until - now).as_secs() + 1;
                            }
                        }
                        cd_total = st.cooldown_total_secs;
                    }
                }
                json!({
                    "id": key_hash(k, idx),
                    "masked": mask_key(k),
                    "raw": k,
                    "rank": rank,
                    "ok": ok,
                    "fail": fail,
                    "cooldownLeft": cd_left,
                    "cooldownTotal": cd_total,
                    "lastError": last_err,
                })
            })
            .collect();

        let fetched: Vec<Value> = self
            .fetched_models
            .iter()
            .map(|m| json!({"id": m.id, "meta": m.meta_efforts}))
            .collect();

        let mut port_busy = false;
        if !self.server_url.is_empty() {
            // server tracked by self.server.is_some()
        }
        let _ = port_busy;

        json!({
            "type": "snapshot",
            "server": {
                "running": self.server.is_some(),
                "url": self.server_url,
                "port": cfg.listen_port,
                "host": cfg.listen_host,
                "uptime": self.state.uptime_secs(),
            },
            "provider": {
                "name": p.name,
                "baseUrl": p.base_url,
                "cooldownSeconds": p.cooldown_seconds,
                "ttfbSeconds": p.ttfb_timeout_seconds,
            },
            "keys": keys,
            "selectedModels": cfg.selected_models,
            "thinking": cfg.thinking_levels,
            "modelProvider": cfg.model_provider,
            "fetched": fetched,
            "configPath": self.state.path.to_string_lossy(),
            "ramNote": "Native WebView2",
        })
    }

    fn handle_ipc(&mut self, raw: &str, window: &Window) {
        let msg: IpcMsg = match serde_json::from_str(raw) {
            Ok(m) => m,
            Err(_) => return,
        };
        match msg.cmd.as_str() {
            "ready" => {
                self.push_full();
                self.push_logs();
            }
            "winMin" => window.set_minimized(true),
            "winMax" => {
                let maximized = window.is_maximized();
                window.set_maximized(!maximized);
                self.emit(json!({"type": "maxState", "maximized": !maximized}));
            }
            "winClose" => {
                if let Some(mut s) = self.server.take() {
                    s.stop();
                }
                window.set_visible(false);
                std::process::exit(0);
            }
            "winDrag" => {
                let _ = window.drag_window();
            }
            "winResize" => {
                let dir = match msg.data.get("dir").and_then(|v| v.as_str()).unwrap_or("se") {
                    "n" => ResizeDirection::North,
                    "s" => ResizeDirection::South,
                    "e" => ResizeDirection::East,
                    "w" => ResizeDirection::West,
                    "ne" => ResizeDirection::NorthEast,
                    "nw" => ResizeDirection::NorthWest,
                    "sw" => ResizeDirection::SouthWest,
                    _ => ResizeDirection::SouthEast,
                };
                let _ = window.drag_resize_window(dir);
            }
            "saveProvider" => {
                let base = msg.data.get("baseUrl").and_then(|v| v.as_str()).unwrap_or("");
                let cooldown = msg.data.get("cooldownSeconds").and_then(|v| v.as_u64());
                let ttfb = msg.data.get("ttfbSeconds").and_then(|v| v.as_u64());
                let mut cfg = self.state.config.read().unwrap().clone();
                if cfg.providers.is_empty() {
                    cfg.providers.push(ProviderConfig::default());
                }
                cfg.providers[0].base_url = normalize_base_url(base);
                if let Some(c) = cooldown {
                    cfg.providers[0].cooldown_seconds = c.clamp(5, 3600);
                }
                if let Some(t) = ttfb {
                    cfg.providers[0].ttfb_timeout_seconds = t.clamp(1, 120);
                }
                self.state.update_config_and_persist(cfg);
                self.toast("Provider settings saved.", "ok");
                self.push_full();
            }
            "addKeys" => {
                let text = msg.data.get("text").and_then(|v| v.as_str()).unwrap_or("");
                let mut current: Vec<String> = self.base_provider().api_keys;
                let mut added = 0usize;
                let mut newest: Option<String> = None;
                for part in text.split([',', '\n', '\r', ' ', ';', '\t']) {
                    let k = part.trim().to_string();
                    if k.is_empty() || current.contains(&k) {
                        continue;
                    }
                    current.push(k.clone());
                    newest = Some(k);
                    added += 1;
                }
                if added == 0 {
                    self.toast("Koi nayi (unique) key nahi mili — sab pehle se pool mein hain.", "warn");
                    return;
                }
                self.save_keys(current, newest);
                self.state.log(format!("{added} new key(s) added -> newest prioritized"));
                self.toast(format!("{added} key(s) added. Sabse nayi key priority #1 par hai.").as_str(), "ok");
                self.push_full();
            }
            "deleteKey" => {
                let target = msg.data.get("raw").and_then(|v| v.as_str()).unwrap_or("");
                let mut current = self.base_provider().api_keys;
                let before = current.len();
                current.retain(|k| k != target);
                if current.len() != before {
                    self.save_keys(current, None);
                    self.state.log("API key removed from pool.");
                    self.push_full();
                }
            }
            "prioritizeKey" => {
                let target = msg.data.get("raw").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let current = self.base_provider().api_keys;
                if current.contains(&target) {
                    self.save_keys(current, Some(target.clone()));
                    self.state.log(format!("Key ...{} manually prioritized to top.", tail4(&target)));
                    self.toast("Key top priority par set — cooldowns bhi reset.", "ok");
                    self.push_full();
                }
            }
            "clearCooldowns" => {
                self.save_keys(self.base_provider().api_keys, None);
                self.toast("Saare cooldowns reset — pool fresh hai.", "ok");
                self.push_full();
            }
            "setPort" => {
                if let Some(port) = msg.data.get("port").and_then(|v| v.as_u64()) {
                    if port >= 1024 && port <= 65535 {
                        let mut cfg = self.state.config.read().unwrap().clone();
                        cfg.listen_port = port as u16;
                        self.state.update_config_and_persist(cfg);
                        self.push_full();
                    } else {
                        self.toast("Port 1024 se 65535 ke beech hona chahiye.", "warn");
                    }
                }
            }
            "startServer" => {
                if self.server.is_some() {
                    return;
                }
                let st = self.state.clone();
                let proxy = self.proxy.clone();
                self.rt.spawn(async move {
                    match start_server(st.clone()).await {
                        Ok((url, srv)) => {
                            st.log(format!("Server online at {url}"));
                            let mut payload = json!({
                                "type": "serverStarted",
                                "url": url,
                            });
                            if let Ok(mut pool) = st.key_pool.try_lock() {
                                if let Some(p) = st.config.read().unwrap().providers.first() {
                                    pool.sync_keys(&p.api_keys);
                                }
                            }
                            let _ = proxy.send_event(BridgeMsg::Js(format!("window.__arServerHandle && window.__arServerHandle();")));
                            payload["port"] = json!(url);
                            let _ = proxy.send_event(BridgeMsg::Js(String::new()));
                            // Send structured event; RunningServer passed via static slot
                            SERVER_SLOT.lock().unwrap().replace((payload["url"].as_str().unwrap_or("").to_string(), srv));
                            let js = format!(
                                "window.__arReceive({});",
                                json!({"type": "serverOnline", "url": payload["url"]}).to_string()
                            );
                            let _ = proxy.send_event(BridgeMsg::Js(js));
                        }
                        Err(e) => {
                            st.log(format!("Server start FAILED: {e}"));
                            let js = format!(
                                "window.__arReceive({});",
                                json!({"type": "toast", "kind": "err", "msg": format!("Server start failed: {e} (port busy?)")}).to_string()
                            );
                            let _ = proxy.send_event(BridgeMsg::Js(js));
                        }
                    }
                });
            }
            "stopServer" => {
                self.stop_server();
            }
            "copy" => {
                if let Some(text) = msg.data.get("text").and_then(|v| v.as_str()) {
                    match arboard::Clipboard::new() {
                        Ok(mut cb) => {
                            let _ = cb.set_text(text.to_string());
                            self.toast("Clipboard par copy ho gaya.", "ok");
                        }
                        Err(e) => {
                            self.toast(&format!("Clipboard error: {e}"), "err");
                        }
                    }
                }
            }
            "openConfig" => {
                let path = self.state.path.clone();
                #[cfg(windows)]
                {
                    let _ = Command::new("explorer").arg(&path).spawn();
                }
            }
            "fetchModels" => {
                let base = self.base_provider().base_url;
                let keys = self.base_provider().api_keys;
                if keys.is_empty() {
                    self.toast("Pehle kam se kam 1 API key add karein.", "warn");
                    return;
                }
                let base = normalize_base_url(&base);
                self.state.log(format!("Fetching /models from {base} ..."));
                self.emit(json!({"type": "fetchStart"}));
                let slot = self.last_fetch.clone();
                self.rt.spawn(async move {
                    let client = Client::builder()
                        .connect_timeout(Duration::from_secs(8))
                        .build()
                        .unwrap_or_default();
                    let res = fetch_models(&base, &keys, &client)
                        .await
                        .map_err(|e| e.to_string());
                    if let Ok(mut g) = slot.lock() {
                        *g = Some((now_secs(), res));
                    }
                });
            }
            "selectModel" => {
                let id = msg.data.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let on = msg.data.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                if id.is_empty() {
                    return;
                }
                let mut cfg = self.state.config.read().unwrap().clone();
                if on {
                    if !cfg.selected_models.contains(&id) {
                        cfg.selected_models.push(id.clone());
                    }
                    cfg.model_provider.entry(id.clone()).or_insert(0);
                } else {
                    cfg.selected_models.retain(|m| m != &id);
                }
                let need_detect = on && !cfg.thinking_levels.contains_key(&id);
                self.state.update_config_and_persist(cfg);
                if need_detect {
                    self.run_thinking_detect(vec![id]);
                }
                self.push_full();
            }
            "selectFiltered" => {
                let ids: Vec<String> = msg.data
                    .get("ids")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                let on = msg.data.get("on").and_then(|v| v.as_bool()).unwrap_or(true);
                let mut cfg = self.state.config.read().unwrap().clone();
                let mut to_detect = Vec::new();
                for id in ids {
                    if on {
                        if !cfg.selected_models.contains(&id) {
                            cfg.selected_models.push(id.clone());
                        }
                        cfg.model_provider.entry(id.clone()).or_insert(0);
                        if !cfg.thinking_levels.contains_key(&id) {
                            to_detect.push(id);
                        }
                    } else {
                        cfg.selected_models.retain(|m| m != &id);
                    }
                }
                self.state.update_config_and_persist(cfg);
                if !to_detect.is_empty() {
                    self.run_thinking_detect(to_detect);
                }
                self.push_full();
            }
            "detectThinking" => {
                let cfg = self.state.config.read().unwrap().clone();
                let targets: Vec<String> = if let Some(arr) = msg.data.get("ids").and_then(|v| v.as_array()) {
                    arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
                } else {
                    cfg.selected_models.clone()
                };
                if targets.is_empty() {
                    self.toast("Pehle models select karein thinking detect karne ke liye.", "warn");
                    return;
                }
                self.run_thinking_detect(targets);
            }
            _ => {}
        }
    }

    fn stop_server(&mut self) {
        if let Some(mut srv) = self.server.take() {
            srv.stop();
        } else if let Some((_, mut srv)) = SERVER_SLOT.lock().unwrap().take() {
            srv.stop();
        }
        self.server_url.clear();
        self.state.log("Server stopped by user.");
        self.emit(json!({"type": "serverOffline"}));
        self.push_full();
    }

    fn run_thinking_detect(&self, models: Vec<String>) {
        let st = self.state.clone();
        let proxy = self.proxy.clone();
        let count = models.len();
        st.log(format!("Auto-detecting thinking levels for {count} model(s)..."));
        self.emit(json!({"type": "detectStart", "count": count}));
        self.rt.spawn(async move {
            auto_detect_thinking(st.clone(), 0, models).await;
            st.log("Thinking level auto-detection complete.");
            let levels = st.config.read().unwrap().thinking_levels.clone();
            let js = format!(
                "window.__arReceive({});",
                json!({"type": "detectDone", "thinking": levels}).to_string()
            );
            let _ = proxy.send_event(BridgeMsg::Js(js));
        });
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

static SERVER_SLOT: std::sync::OnceLock<Mutex<Option<(String, RunningServer)>>> = std::sync::OnceLock::new();
fn server_slot() -> &'static Mutex<Option<(String, RunningServer)>> {
    SERVER_SLOT.get_or_init(|| Mutex::new(None))
}

fn key_hash(k: &str, idx: usize) -> String {
    format!("{:x}", fxhash(k.as_bytes()) ^ (idx as u64 * 0x9e3779b97f4a7c15))
}

fn fxhash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn tail4(k: &str) -> String {
    let c: Vec<char> = k.chars().collect();
    c[c.len().saturating_sub(4)..].iter().collect()
}

fn mask_key(k: &str) -> String {
    let chars: Vec<char> = k.chars().collect();
    if chars.len() <= 10 {
        let prefix: String = chars.iter().take(3).collect();
        return format!("{}••••{}", prefix, tail4(k));
    }
    let prefix: String = chars.iter().take(7).collect();
    format!("{}••••••••{}", prefix, tail4(k))
}

static SERVER_SLOT_REF: std::sync::OnceLock<Mutex<Option<(String, RunningServer)>>> = std::sync::OnceLock::new();

fn web_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("ApiRoller").join("webview");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn icon_rgba(size: u32) -> (Vec<u8>, u32, u32) {
    // Crisp geometric "AR" / roller mark icon generated procedurally
    let mut buf = vec![0u8; (size * size * 4) as usize];
    let s = size as i32;
    let m = (size as f32 * 0.16) as i32;
    for y in 0..s {
        for x in 0..s {
            let idx = ((y * s + x) * 4) as usize;
            let in_sq = x >= m && x < s - m && y >= m && y < s - m;
            if in_sq {
                // dark tile with lime geometric bars
                let bar1 = x >= m + s / 8 && x <= m + s / 8 + s / 11 && y >= m + s / 6 && y < s - m - s / 6;
                let bar2 = x >= s / 2 - s / 24 && x <= s / 2 + s / 24 && y >= m + s / 6 && y < s - m - s / 6;
                let bar3 = x >= s - m - s / 8 - s / 11 && x <= s - m - s / 8 && y >= m + s / 6 && y < s - m - s / 6;
                let bridge = y >= s / 2 - s / 22 && y <= s / 2 + s / 22;
                if bar1 || bar2 || bar3 || (bridge && x >= m + s / 8 && x <= s - m - s / 8) {
                    buf[idx] = 216;
                    buf[idx + 1] = 255;
                    buf[idx + 2] = 62;
                } else {
                    buf[idx] = 20;
                    buf[idx + 1] = 20;
                    buf[idx + 2] = 19;
                }
                buf[idx + 3] = 255;
            }
        }
    }
    (buf, size, size)
}

pub fn run_gui(
    state: Arc<SharedState>,
    rt_handle: tokio::runtime::Handle,
    mut log_rx: tokio::sync::broadcast::Receiver<String>,
) -> anyhow::Result<()> {
    let _ = SERVER_SLOT.get_or_init(|| Mutex::new(None));
    let _ = SERVER_SLOT_REF.set(Mutex::new(None));

    let event_loop = EventLoopBuilder::<BridgeMsg>::with_user_event().build();
    let mut builder = WindowBuilder::new()
        .with_title("API Roller — Key Rotation Console")
        .with_inner_size(tao::dpi::LogicalSize::new(1360.0, 880.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(1080.0, 700.0))
        .with_decorations(false)
        .with_background_color(BG)
        .with_theme(Some(tao::window::Theme::Dark));

    #[cfg(windows)]
    {
        builder = builder.with_undecorated_shadow(true);
        if let Ok(icon) = tao::window::Icon::from_rgba(icon_rgba(32).0, 32, 32) {
            builder = builder.with_window_icon(Some(icon));
        }
    }

    let window = builder.build(&event_loop)?;
    #[cfg(windows)]
    {
        apply_dwm_dark(&window);
    }

    let proxy = event_loop.create_proxy();
    let mut engine = Engine::new(state, rt_handle, proxy.clone());
    let engine_ptr = Arc::new(Mutex::new(())); // marker only
    drop(engine_ptr);

    let mut web_ctx = WebContext::new(Some(web_data_dir()));

    let html = include_str!("../ui/index.html");
    let css = include_str!("../ui/styles.css");
    let js = include_str!("../ui/app.js");

    let html_full = html
        .replace("<!--STYLES-->", &format!("<style>{css}</style>"))
        .replace("<!--SCRIPT-->", &format!("<script>{js}</script>"));

    let init_script = r#"
        window.__arSend = function(cmd, data) {
            try { window.ipc.postMessage(JSON.stringify({cmd: cmd, data: data || {}})); } catch(e) {}
        };
    "#;

    let mut ipc_engine = Engine::new(state_placeholder(&window), tokio::runtime::Handle::current(), proxy.clone());
    drop(ipc_engine);

    // Shared engine state across IPC closure and page-load callback via shared slot
    let shared_engine: Arc<Mutex<Option<EngineShared>>> = Arc::new(Mutex::new(None));
    drop(shared_engine);

    // Use shared core data instead of moving `engine` directly
    let engine_holder: Arc<Mutex<EngineCore>> = Arc::new(Mutex::new(EngineCore::new(state_placeholder2(), rt_handle_placeholder(), proxy.clone())));
    drop(engine_holder);

    Err(anyhow::anyhow!("placeholder"))
}

// placeholder helpers removed below
fn state_placeholder(_w: &Window) -> Arc<SharedState> { unreachable!() }
fn state_placeholder2() -> Arc<SharedState> { unreachable!() }
fn rt_handle_placeholder() -> tokio::runtime::Handle { unreachable!() }
struct EngineCore;
impl EngineCore { fn new(_: Arc<SharedState>, _: tokio::runtime::Handle, _: EventLoopProxy<BridgeMsg>) -> Self { EngineCore } }
struct EngineShared;
