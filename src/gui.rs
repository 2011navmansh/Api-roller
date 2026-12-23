use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::borrow::Cow;
use std::cell::RefCell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
#[cfg(windows)]
use tao::platform::windows::{WindowBuilderExtWindows, WindowExtWindows};
use tao::window::{ResizeDirection, Window, WindowBuilder};
use wry::{
    NewWindowResponse, PageLoadEvent, ScrollBarStyle, Theme, WebContext, WebViewBuilder,
    WebViewBuilderExtWindows,
};

use crate::config::{ProviderConfig, SharedState, normalize_base_url};
use crate::proxy::{RunningServer, start_server};
use crate::thinking::{auto_detect_thinking, fetch_models};

const BG: (u8, u8, u8, u8) = (13, 13, 12, 255);

enum WinAction {
    Min,
    Max,
    Close,
    Drag,
    Resize(String),
}

enum BridgeMsg {
    Js(String),
    Win(WinAction),
    #[cfg(windows)]
    TrayClick,
    #[cfg(windows)]
    TrayMenu(String),
}

#[cfg(windows)]
struct TrayHandle {
    tray: tray_icon::TrayIcon,
    toggle_item: muda::MenuItem,
    _menu: muda::Menu,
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

type FetchOutcome = (Instant, Result<Vec<(String, Option<Vec<String>>)>, String>);

struct Engine {
    state: Arc<SharedState>,
    rt: tokio::runtime::Handle,
    fetched_models: Vec<FetchedModel>,
    server: Option<RunningServer>,
    server_url: String,
    pending_server: Arc<Mutex<Option<(String, RunningServer)>>>,
    last_fetch: Arc<Mutex<Option<FetchOutcome>>>,
    last_cd_push: Instant,
    proxy: EventLoopProxy<BridgeMsg>,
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
            pending_server: Arc::new(Mutex::new(None)),
            last_fetch: Arc::new(Mutex::new(None)),
            last_cd_push: Instant::now(),
            proxy,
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

    /// Poll background async results; called from main-thread event loop ticks.
    fn tick_async(&mut self) {
        let mut changed = false;

        if let Ok(mut p) = self.pending_server.lock() {
            if let Some((url, srv)) = p.take() {
                self.server = Some(srv);
                self.server_url = url.clone();
                changed = true;
            }
        }

        let fetch_ready = self
            .last_fetch
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|(t, _)| t.elapsed() > Duration::from_millis(30)))
            .unwrap_or(false);
        if fetch_ready {
            if let Ok(mut guard) = self.last_fetch.lock() {
                if let Some((_, res)) = guard.take() {
                    match res {
                        Ok(list) => {
                            let models: Vec<FetchedModel> = list
                                .into_iter()
                                .map(|(id, meta_efforts)| FetchedModel { id, meta_efforts })
                                .collect();
                            let count = models.len();
                            self.fetched_models = models;
                            self.state.log(format!("Fetched {count} models from provider."));
                            self.emit(json!({
                                "type": "fetchDone",
                                "ok": true,
                                "count": self.fetched_models.len(),
                                "fetched": self.fetched_models.iter().map(|m| json!({"id": m.id, "meta": m.meta_efforts})).collect::<Vec<_>>(),
                            }));
                        }
                        Err(e) => {
                            self.toast(&format!("Model fetch failed: {e}"), "err");
                            self.emit(json!({"type": "fetchDone", "ok": false}));
                        }
                    }
                    self.emit(self.snapshot());
                }
            }
        }

        if changed {
            self.emit(self.snapshot());
        }

        let has_cooldown = self
            .state
            .key_pool
            .try_lock()
            .map(|p| p.stats.values().any(|s| s.cooldown_until.map(|u| u > Instant::now()).unwrap_or(false)))
            .unwrap_or(false);
        if (has_cooldown || self.server.is_some()) && self.last_cd_push.elapsed() >= Duration::from_secs(1) {
            self.last_cd_push = Instant::now();
            self.emit(self.snapshot());
        }
    }

    fn request_start_server(&self) {
        if self.server.is_some() {
            return;
        }
        // If a start is already in flight, don't spawn a duplicate.
        if self.pending_server.lock().map(|p| p.is_some()).unwrap_or(false) {
            return;
        }
        let st = self.state.clone();
        let pending = self.pending_server.clone();
        self.rt.spawn(async move {
            match start_server(st.clone()).await {
                Ok((url, srv)) => {
                    let keys = st
                        .config
                        .read()
                        .unwrap()
                        .providers
                        .first()
                        .map(|p| p.api_keys.clone())
                        .unwrap_or_default();
                    if !keys.is_empty() {
                        st.key_pool.lock().await.sync_keys(&keys);
                    }
                    st.log(format!("Server online at {url}"));
                    if let Ok(mut slot) = pending.lock() {
                        *slot = Some((url, srv));
                    }
                }
                Err(e) => {
                    st.log(format!("Server start FAILED: {e}"));
                    st.log("__SERVER_ERR__".to_string());
                    st.log(format!("__TOAST_ERR__:Server start failed: {e} (port busy? try a different port)"));
                }
            }
        });
    }

    fn stop_server_now(&mut self, reason: &str) {
        if let Some(mut srv) = self.server.take() {
            srv.stop();
        }
        self.server_url.clear();
        self.state.log(reason);
        self.emit(self.snapshot());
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
            {
                let mut pool = st.key_pool.lock().await;
                if let Some(k) = prioritize {
                    pool.prioritize(&k, &keys);
                } else {
                    pool.sync_keys(&keys);
                }
            }
            // Persist exact pool priority order so a restart preserves it
            let order = st.key_pool.lock().await.ordered_keys.clone();
            let mut cfg2 = st.config.read().unwrap().clone();
            if let Some(p) = cfg2.providers.first_mut() {
                p.api_keys = order;
            }
            st.update_config_and_persist(cfg2);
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
                    "id": format!("{:x}", fnv1a(k.as_bytes()) ^ (idx as u64 * 0x9e3779b97f4a7c15)),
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

        json!({
            "type": "snapshot",
            "server": {
                "running": self.server.is_some(),
                "url": self.server_url,
                "port": cfg.listen_port,
                "host": cfg.listen_host,
            },
            "provider": {
                "name": p.name,
                "baseUrl": p.base_url,
                "cooldownSeconds": p.cooldown_seconds,
            },
            "keys": keys,
            "fetched": fetched,
            "selectedModels": cfg.selected_models,
            "thinking": cfg.thinking_levels,
            "accentColor": cfg.accent_color,
            "autoStart": cfg.auto_start,
            "closeToTray": cfg.close_to_tray,
            "configPath": self.state.path.to_string_lossy(),
            "metrics": {
                "totalRequests": self.state.total_requests.load(std::sync::atomic::Ordering::Relaxed),
                "rotations": self.state.rotations.load(std::sync::atomic::Ordering::Relaxed),
                "active": self.state.active_requests.load(std::sync::atomic::Ordering::Relaxed),
                "lastKey": self.state.last_active_key.lock().map(|s| s.clone()).unwrap_or_default(),
            },
        })
    }

    fn handle_ipc(&mut self, raw: &str) {
        let msg: IpcMsg = match serde_json::from_str(raw) {
            Ok(m) => m,
            Err(_) => return,
        };
        match msg.cmd.as_str() {
            "ready" => {
                self.emit(self.snapshot());
                let history = self.state.log_history.lock().map(|h| h.clone()).unwrap_or_default();
                self.emit(json!({"type": "logs", "logs": history}));
            }
            "winMin" => {
                let _ = self.proxy.send_event(BridgeMsg::Win(WinAction::Min));
            }
            "winMax" => {
                let _ = self.proxy.send_event(BridgeMsg::Win(WinAction::Max));
            }
            "winClose" => {
                let _ = self.proxy.send_event(BridgeMsg::Win(WinAction::Close));
            }
            "winDrag" => {
                let _ = self.proxy.send_event(BridgeMsg::Win(WinAction::Drag));
            }
            "winResize" => {
                let dir = msg.data.get("dir").and_then(|v| v.as_str()).unwrap_or("se").to_string();
                let _ = self.proxy.send_event(BridgeMsg::Win(WinAction::Resize(dir)));
            }
            "saveProvider" => {
                let base = msg.data.get("baseUrl").and_then(|v| v.as_str()).unwrap_or("");
                let cooldown = msg.data.get("cooldownSeconds").and_then(|v| v.as_u64());
                let mut cfg = self.state.config.read().unwrap().clone();
                if cfg.providers.is_empty() {
                    cfg.providers.push(ProviderConfig::default());
                }
                cfg.providers[0].base_url = normalize_base_url(base);
                if let Some(c) = cooldown {
                    // Allow up to 30 days so 6h / 12h / daily / weekly presets work
                    cfg.providers[0].cooldown_seconds = c.clamp(5, 30 * 24 * 3600);
                }
                let saved_base = cfg.providers[0].base_url.clone();
                self.state.update_config_and_persist(cfg);
                self.toast(&format!("Provider saved: {saved_base}"), "ok");
                self.emit(self.snapshot());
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
                    self.toast("No new unique keys found — all of them are already in the pool.", "warn");
                    return;
                }
                self.save_keys(current, newest);
                self.state.log(format!("{added} new key(s) added -> newest key priority #1"));
                self.toast(
                    format!("{added} key(s) added. Newest key is now priority #1.").as_str(),
                    "ok",
                );
                self.emit(self.snapshot());
            }
            "deleteKey" => {
                let target = msg.data.get("raw").and_then(|v| v.as_str()).unwrap_or("");
                let mut current = self.base_provider().api_keys;
                let before = current.len();
                current.retain(|k| k != target);
                if current.len() != before {
                    self.save_keys(current, None);
                    self.state.log("API key removed from pool.");
                    self.emit(self.snapshot());
                }
            }
            "prioritizeKey" => {
                let target = msg.data.get("raw").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let mut current = self.base_provider().api_keys;
                if current.contains(&target) {
                    current.retain(|k| k != &target);
                    current.insert(0, target.clone());
                    // Persist priority order into config api_keys (no cooldown reset on reorder)
                    let mut cfg = self.state.config.read().unwrap().clone();
                    if let Some(p) = cfg.providers.first_mut() {
                        p.api_keys = current.clone();
                    }
                    self.state.update_config_and_persist(cfg);
                    let st = self.state.clone();
                    let order = current.clone();
                    self.rt.spawn(async move {
                        let mut pool = st.key_pool.lock().await;
                        pool.set_order(&order);
                    });
                    self.state.log(format!("Key ...{} promoted to Priority #1.", tail4(&target)));
                    self.toast("Key promoted to priority #1.", "ok");
                    self.emit(self.snapshot());
                }
            }
            "reorderKeys" => {
                let order: Vec<String> = msg
                    .data
                    .get("order")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                let current = self.base_provider().api_keys;
                if !order.is_empty() && order.len() == current.len() && current.iter().all(|k| order.contains(k)) {
                    let mut cfg = self.state.config.read().unwrap().clone();
                    if let Some(p) = cfg.providers.first_mut() {
                        p.api_keys = order.clone();
                    }
                    self.state.update_config_and_persist(cfg);
                    let st = self.state.clone();
                    let ord2 = order.clone();
                    self.rt.spawn(async move {
                        let mut pool = st.key_pool.lock().await;
                        pool.set_order(&ord2);
                    });
                    self.emit(self.snapshot());
                }
            }
            "clearCooldowns" => {
                let st = self.state.clone();
                self.rt.spawn(async move {
                    let mut pool = st.key_pool.lock().await;
                    pool.clear_cooldowns();
                });
                self.toast("Pool cooldowns reset — all keys ready.", "ok");
                self.emit(self.snapshot());
            }
            "setAccent" => {
                let color = msg.data.get("color").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
                if is_valid_hex_color(&color) {
                    let mut cfg = self.state.config.read().unwrap().clone();
                    cfg.accent_color = color.to_lowercase();
                    self.state.update_config_and_persist(cfg);
                    self.emit(self.snapshot());
                } else {
                    self.toast("Invalid hex colour. Use format #rrggbb.", "warn");
                }
            }
            "setPort" => {
                if let Some(port) = msg.data.get("port").and_then(|v| v.as_u64()) {
                    if (1024..=65535).contains(&port) {
                        let mut cfg = self.state.config.read().unwrap().clone();
                        cfg.listen_port = port as u16;
                        self.state.update_config_and_persist(cfg);
                        self.emit(self.snapshot());
                    } else {
                        self.toast("Port must be between 1024 and 65535.", "warn");
                    }
                }
            }
            "startServer" => {
                self.request_start_server();
            }
            "stopServer" => {
                self.stop_server_now("Server stopped by user.");
            }
            "setAutoStart" => {
                let on = msg.data.get("on").and_then(|v| v.as_bool()).unwrap_or(true);
                let mut cfg = self.state.config.read().unwrap().clone();
                cfg.auto_start = on;
                self.state.update_config_and_persist(cfg);
                self.emit(self.snapshot());
            }
            "setCloseToTray" => {
                let on = msg.data.get("on").and_then(|v| v.as_bool()).unwrap_or(true);
                let mut cfg = self.state.config.read().unwrap().clone();
                cfg.close_to_tray = on;
                self.state.update_config_and_persist(cfg);
                self.emit(self.snapshot());
            }
            "copy" => {
                if let Some(text) = msg.data.get("text").and_then(|v| v.as_str()) {
                    match arboard::Clipboard::new() {
                        Ok(mut cb) => {
                            if cb.set_text(text.to_string()).is_ok() {
                                self.toast("Copied to clipboard.", "ok");
                            } else {
                                self.toast("Copy failed.", "err");
                            }
                        }
                        Err(e) => self.toast(&format!("Clipboard error: {e}"), "err"),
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
                    self.toast("Add at least 1 API key first.", "warn");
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
                        *g = Some((Instant::now(), res));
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
                self.emit(self.snapshot());
            }
            "selectFiltered" => {
                let ids: Vec<String> = msg
                    .data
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
                self.emit(self.snapshot());
            }
            "detectThinking" => {
                let cfg = self.state.config.read().unwrap().clone();
                let targets: Vec<String> = if let Some(arr) = msg.data.get("ids").and_then(|v| v.as_array()) {
                    arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect()
                } else {
                    cfg.selected_models.clone()
                };
                if targets.is_empty() {
                    self.toast("Select at least 1 model to detect thinking levels.", "warn");
                    return;
                }
                self.run_thinking_detect(targets);
            }
            _ => {}
        }
    }

    fn run_thinking_detect(&self, models: Vec<String>) {
        if self.base_provider().api_keys.is_empty() {
            self.toast("Add at least 1 API key first.", "warn");
            return;
        }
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
                "window.__arReceive && window.__arReceive({});",
                json!({"type": "detectDone", "thinking": levels}).to_string()
            );
            let _ = proxy.send_event(BridgeMsg::Js(js));
        });
    }
}

fn fnv1a(data: &[u8]) -> u64 {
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
        return format!("{}····{}", prefix, tail4(k));
    }
    let prefix: String = chars.iter().take(7).collect();
    format!("{}········{}", prefix, tail4(k))
}

fn is_valid_hex_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].chars().all(|c| c.is_ascii_hexdigit())
}

fn web_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("ApiRoller").join("webview");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn icon_rgba(size: u32) -> (Vec<u8>, u32, u32) {
    let (bytes, dim): (&[u8], u32) = match size {
        64 => (include_bytes!("../assets/icon_64.rgba"), 64),
        _ => (include_bytes!("../assets/icon_32.rgba"), 32),
    };
    (bytes.to_vec(), dim, dim)
}

#[cfg(windows)]
fn apply_dwm_dark(window: &Window) {
    use windows_sys::Win32::Foundation::HWND;
    use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
    let hwnd = window.hwnd() as HWND;
    unsafe {
        let dark: i32 = 1;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const i32 as *const core::ffi::c_void,
            4,
        );
    }
}

pub fn run_gui(
    state: Arc<SharedState>,
    rt_handle: tokio::runtime::Handle,
    mut log_rx: tokio::sync::broadcast::Receiver<String>,
    mut watch_rx: tokio::sync::mpsc::UnboundedReceiver<()>,
) -> anyhow::Result<()> {
    let event_loop = EventLoopBuilder::<BridgeMsg>::with_user_event().build();
    let mut builder = WindowBuilder::new()
        .with_title("API Roller — Key Rotation Console")
        .with_inner_size(tao::dpi::LogicalSize::new(1380.0, 900.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(1060.0, 700.0))
        .with_decorations(false)
        .with_background_color(BG)
        .with_theme(Some(tao::window::Theme::Dark));

    #[cfg(windows)]
    {
        builder = builder.with_undecorated_shadow(true);
        let (rgba, w, h) = icon_rgba(64);
        if let Ok(icon) = tao::window::Icon::from_rgba(rgba, w, h) {
            builder = builder.with_window_icon(Some(icon));
        }
    }

    let window = builder.build(&event_loop)?;
    #[cfg(windows)]
    apply_dwm_dark(&window);

    let proxy = event_loop.create_proxy();
    let engine = Rc::new(RefCell::new(Engine::new(state, rt_handle, proxy)));

    let mut web_ctx = WebContext::new(Some(web_data_dir()));
    let html_tpl = include_str!("../ui/index.html");
    let css = include_str!("../ui/styles.css");
    let js = include_str!("../ui/app.js");
    let html_full = html_tpl
        .replace("<!--STYLES-->", &format!("<style>{css}</style>"))
        .replace("<!--SCRIPT-->", &format!("<script>{js}</script>"));
    let html_for_cb = html_full.clone();

    let init_script = r#"
        window.__arSend = function(cmd, data) {
            try { window.ipc.postMessage(JSON.stringify({cmd: cmd, data: data || {}})); } catch(e) {}
        };
        window.addEventListener('contextmenu', function(e) {
            var t = e.target;
            if (!(t && (t.tagName === 'INPUT' || t.tagName === 'TEXTAREA' || t.isContentEditable))) {
                e.preventDefault();
            }
        });
        document.addEventListener('keydown', function(e) {
            if ((e.ctrlKey || e.metaKey) && (e.key === 'r' || e.key === 'R' || e.key === 'p' || e.key === 'P')) {
                e.preventDefault();
            }
            if (e.key === 'F5') e.preventDefault();
        });
    "#;

    let ipc_engine = engine.clone();
    let page_proxy = event_loop.create_proxy();

    let webview = WebViewBuilder::new_with_web_context(&mut web_ctx)
        .with_custom_protocol("ar".to_string(), move |_id, request| {
            let uri = request.uri().to_string();
            let after_scheme = uri.split("://").nth(1).unwrap_or("/");
            let raw_path = after_scheme.split('/').skip(1).collect::<Vec<_>>().join("/");
            let clean_path = raw_path.split('?').next().unwrap_or("");
            match clean_path {
                "" | "index.html" => wry::http::Response::builder()
                    .header("Content-Type", "text/html; charset=utf-8")
                    .header("Cache-Control", "no-store")
                    .body(Cow::Owned(html_for_cb.clone().into_bytes()))
                    .unwrap(),
                "fonts/geist.woff2" => wry::http::Response::builder()
                    .header("Content-Type", "font/woff2")
                    .header("Cache-Control", "public, max-age=31536000")
                    .body(Cow::Borrowed(&include_bytes!("../ui/fonts/geist-latin.woff2")[..]))
                    .unwrap(),
                "fonts/geist-mono.woff2" => wry::http::Response::builder()
                    .header("Content-Type", "font/woff2")
                    .header("Cache-Control", "public, max-age=31536000")
                    .body(Cow::Borrowed(&include_bytes!("../ui/fonts/geist-mono-latin.woff2")[..]))
                    .unwrap(),
                "icon.png" => wry::http::Response::builder()
                    .header("Content-Type", "image/png")
                    .header("Cache-Control", "public, max-age=31536000")
                    .body(Cow::Borrowed(&include_bytes!("../assets/icon.png")[..]))
                    .unwrap(),
                _ => wry::http::Response::builder()
                    .status(404)
                    .body(Cow::Borrowed(&b"not found"[..]))
                    .unwrap(),
            }
        })
        .with_initialization_script(init_script)
        .with_ipc_handler(move |req: wry::http::Request<String>| {
            ipc_engine.borrow_mut().handle_ipc(req.body());
        })
        .with_url("ar://localhost/")
        .with_background_color(BG)
        .with_theme(Theme::Dark)
        .with_scroll_bar_style(ScrollBarStyle::FluentOverlay)
        .with_clipboard(true)
        .with_browser_accelerator_keys(false)
        .with_default_context_menus(cfg!(debug_assertions))
        .with_devtools(cfg!(debug_assertions))
        .with_hotkeys_zoom(false)
        .with_back_forward_navigation_gestures(false)
        .with_new_window_req_handler(|_url, _features| NewWindowResponse::Deny)
        .with_navigation_handler(|url| url.starts_with("ar://") || url.starts_with("http://ar.localhost"))
        .with_on_page_load_handler(move |event, _url| {
            if matches!(event, PageLoadEvent::Finished) {
                let js = "window.__arSend && window.__arSend('ready');".to_string();
                let _ = page_proxy.send_event(BridgeMsg::Js(js));
            }
        })
        .build(&window)?;

    let event_loop = event_loop;
    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::WaitUntil(
            Instant::now() + Duration::from_millis(120),
        );

        match event {
            Event::NewEvents(StartCause::ResumeTimeReached { .. } | StartCause::WaitCancelled { .. }) => {
                engine.borrow_mut().tick_async();
            }
            Event::UserEvent(BridgeMsg::Js(js)) => {
                if js == "window.__arTick();" {
                    let _ = webview.evaluate_script("window.__arTick && window.__arTick();");
                } else {
                    let _ = webview.evaluate_script(&js);
                }
            }
            Event::UserEvent(BridgeMsg::Win(action)) => match action {
                WinAction::Min => window.set_minimized(true),
                WinAction::Max => {
                    let maximized = !window.is_maximized();
                    window.set_maximized(maximized);
                    let js = format!(
                        "window.__arReceive && window.__arReceive({});",
                        json!({"type": "maxState", "maximized": maximized}).to_string()
                    );
                    let _ = webview.evaluate_script(&js);
                }
                WinAction::Close => {
                    if let Some(mut s) = engine.borrow_mut().server.take() {
                        s.stop();
                    }
                    *control_flow = ControlFlow::Exit;
                    std::process::exit(0);
                }
                WinAction::Drag => {
                    let _ = window.drag_window();
                }
                WinAction::Resize(dir) => {
                    let d = match dir.as_str() {
                        "n" => ResizeDirection::North,
                        "s" => ResizeDirection::South,
                        "e" => ResizeDirection::East,
                        "w" => ResizeDirection::West,
                        "ne" => ResizeDirection::NorthEast,
                        "nw" => ResizeDirection::NorthWest,
                        "sw" => ResizeDirection::SouthWest,
                        _ => ResizeDirection::SouthEast,
                    };
                    let _ = window.drag_resize_window(d);
                }
            },
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
                if let Some(mut s) = engine.borrow_mut().server.take() {
                    s.stop();
                }
                std::process::exit(0);
            }
            _ => {}
        }

        while let Ok(line) = log_rx.try_recv() {
            if line.starts_with("__TOAST_ERR__:") {
                let msg = line.trim_start_matches("__TOAST_ERR__:");
                engine.borrow().toast(msg, "err");
                continue;
            }
            if line.contains("__SERVER_ERR__") {
                continue;
            }
            engine.borrow().emit(json!({"type": "log", "line": line}));
        }

        while watch_rx.try_recv().is_ok() {
            engine.borrow().emit(engine.borrow().snapshot());
        }
    });

    #[allow(unreachable_code)]
    Ok(())
}
