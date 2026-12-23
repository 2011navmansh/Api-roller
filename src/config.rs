use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::Mutex;

fn default_cooldown() -> u64 {
    45
}
fn default_port() -> u16 {
    8787
}
fn default_host() -> String {
    "127.0.0.1".to_string()
}
fn default_provider_name() -> String {
    "Provider 1".to_string()
}
fn default_accent_color() -> String {
    "#d8ff3e".to_string()
}
fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderConfig {
    #[serde(default = "default_provider_name")]
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub api_keys: Vec<String>,
    /// Kept for config.json / UI compatibility. Keys never cool down automatically.
    #[serde(default = "default_cooldown")]
    pub cooldown_seconds: u64,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            name: default_provider_name(),
            base_url: "https://api.openai.com/v1".to_string(),
            api_keys: Vec::new(),
            cooldown_seconds: default_cooldown(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_host")]
    pub listen_host: String,
    #[serde(default = "default_port")]
    pub listen_port: u16,
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    #[serde(default)]
    pub selected_models: Vec<String>,
    /// model id -> supported thinking / reasoning_effort levels
    #[serde(default)]
    pub thinking_levels: HashMap<String, Vec<String>>,
    /// model id -> provider index in `providers`
    #[serde(default)]
    pub model_provider: HashMap<String, usize>,
    #[serde(default = "default_accent_color")]
    pub accent_color: String,
    #[serde(default = "default_true")]
    pub auto_start: bool,
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            listen_host: default_host(),
            listen_port: default_port(),
            providers: vec![ProviderConfig::default()],
            selected_models: Vec::new(),
            thinking_levels: HashMap::new(),
            model_provider: HashMap::new(),
            accent_color: default_accent_color(),
            auto_start: true,
            close_to_tray: true,
        }
    }
}

pub fn config_file_path() -> PathBuf {
    let app_dir = std::env::var("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("C:\\ProgramData"))
        .join("APIRoller");
    let path = app_dir.join("config.json");

    // Migrate legacy config.json sitting next to exe (if any)
    if !path.exists() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                let legacy = dir.join("config.json");
                if legacy.exists() {
                    if let Ok(txt) = std::fs::read_to_string(&legacy) {
                        let _ = std::fs::create_dir_all(&app_dir);
                        if std::fs::write(&path, &txt).is_ok() {
                            return path;
                        }
                    }
                }
            }
        }
    } else if let Some(p) = path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    path
}

impl AppConfig {
    pub fn load_or_default(path: &PathBuf) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_default(),
            Err(_) => {
                let cfg = Self::default();
                let _ = cfg.save(path);
                cfg
            }
        }
    }

    pub fn save(&self, path: &PathBuf) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let pretty = serde_json::to_string_pretty(self)?;
        // Atomic write via temp file + rename so hot-reload never reads a half-written file
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, pretty)?;
        if std::fs::rename(&tmp, path).is_err() {
            std::fs::write(path, serde_json::to_string_pretty(self)?)?;
            let _ = std::fs::remove_file(&tmp);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
pub struct KeyStats {
    pub ok: u64,
    pub fail: u64,
    pub last_error: String,
    pub last_used_secs: u64,
}

#[derive(Default)]
pub struct KeyPoolState {
    /// Keys ordered by priority (index 0 = newest/prioritized)
    pub ordered_keys: Vec<String>,
    pub cursor: usize,
    pub stats: HashMap<String, KeyStats>,
    pub last_seen_keys: Vec<String>,
}

impl KeyPoolState {
    pub fn sync_keys(&mut self, current_keys: &[String]) {
        let new_keys: Vec<String> = current_keys
            .iter()
            .filter(|k| !self.ordered_keys.contains(k))
            .cloned()
            .collect();

        // Preserve existing priority order; drop removed keys; append unknowns in order
        self.ordered_keys.retain(|k| current_keys.contains(k));
        for k in current_keys {
            if !self.ordered_keys.contains(k) {
                self.ordered_keys.push(k.clone());
            }
        }

        if !new_keys.is_empty() && !self.last_seen_keys.is_empty() {
            // Newly added keys go straight to priority #1 (most recent first)
            let mut front = new_keys;
            front.reverse();
            let front_set = front.clone();
            let mut combined = front;
            combined.extend(self.ordered_keys.drain(..).filter(|k| !front_set.contains(k)));
            self.ordered_keys = combined;
            self.cursor = 0;
        }

        self.cursor = if self.ordered_keys.is_empty() {
            0
        } else {
            self.cursor % self.ordered_keys.len()
        };
        self.stats.retain(|k, _| current_keys.contains(k));
        self.last_seen_keys = self.ordered_keys.clone();
    }

    pub fn prioritize(&mut self, key: &str, all_keys: &[String]) {
        self.ordered_keys.retain(|k| k != key && all_keys.contains(k));
        self.ordered_keys.insert(0, key.to_string());
        for k in all_keys {
            if !self.ordered_keys.contains(k) {
                self.ordered_keys.push(k.clone());
            }
        }
        self.cursor = 0;
        self.last_seen_keys = self.ordered_keys.clone();
    }

    pub fn set_order(&mut self, order: &[String]) {
        let mut next: Vec<String> = Vec::with_capacity(order.len());
        for k in order {
            if self.ordered_keys.contains(k) && !next.contains(k) {
                next.push(k.clone());
            }
        }
        for k in &self.ordered_keys {
            if !next.contains(k) {
                next.push(k.clone());
            }
        }
        self.ordered_keys = next;
        self.cursor = 0;
        self.last_seen_keys = self.ordered_keys.clone();
    }

    /// Round-robin selection. No skipping, no failover, no cooldowns:
    /// every request simply takes the next key in the priority order.
    pub fn next_key(&mut self) -> Option<String> {
        let n = self.ordered_keys.len();
        if n == 0 {
            return None;
        }
        let idx = self.cursor % n;
        let key = self.ordered_keys[idx].clone();
        self.cursor = (idx + 1) % n;
        Some(key)
    }

    pub fn mark_success(&mut self, key: &str) {
        let st = self.stats.entry(key.to_string()).or_default();
        st.ok += 1;
        st.last_used_secs = now_epoch_secs();
    }

    pub fn mark_fail(&mut self, key: &str, err: String) {
        let st = self.stats.entry(key.to_string()).or_default();
        st.fail += 1;
        st.last_error = err;
        st.last_used_secs = now_epoch_secs();
    }
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub struct SharedState {
    pub config: Arc<RwLock<AppConfig>>,
    pub key_pool: Mutex<KeyPoolState>,
    pub path: PathBuf,
    pub log_tx: tokio::sync::broadcast::Sender<String>,
    pub log_history: std::sync::Mutex<Vec<String>>,
    pub total_requests: std::sync::atomic::AtomicU64,
    pub rotations: std::sync::atomic::AtomicU64,
    pub active_requests: std::sync::atomic::AtomicU64,
    pub last_active_key: std::sync::Mutex<String>,
}

impl SharedState {
    pub fn new(
        config: AppConfig,
        path: PathBuf,
    ) -> (Arc<Self>, tokio::sync::broadcast::Receiver<String>) {
        let (tx, rx) = tokio::sync::broadcast::channel(256);
        let st = Arc::new(Self {
            config: Arc::new(RwLock::new(config)),
            key_pool: Mutex::new(KeyPoolState::default()),
            path,
            log_tx: tx,
            log_history: std::sync::Mutex::new(Vec::new()),
            total_requests: std::sync::atomic::AtomicU64::new(0),
            rotations: std::sync::atomic::AtomicU64::new(0),
            active_requests: std::sync::atomic::AtomicU64::new(0),
            last_active_key: std::sync::Mutex::new(String::new()),
        });
        (st, rx)
    }

    pub fn log(&self, msg: impl Into<String>) {
        let line = msg.into();
        if let Ok(mut h) = self.log_history.lock() {
            h.push(line.clone());
            if h.len() > 600 {
                let excess = h.len() - 600;
                h.drain(0..excess);
            }
        }
        let _ = self.log_tx.send(line);
    }

    pub fn update_config_and_persist(&self, cfg: AppConfig) {
        if let Err(e) = cfg.save(&self.path) {
            self.log(format!("Config save error: {e}"));
        }
        *self.config.write().unwrap() = cfg;
    }
}

pub fn normalize_base_url(url: &str) -> String {
    let mut u = url.trim().trim_end_matches('/').to_string();
    if !u.ends_with("/v1") && !u.ends_with("/openai") {
        // Keep as-is if user gave custom path ending in versioned segment, otherwise append /v1
        if !u.rsplit('/').next().unwrap_or("").starts_with('v')
            || u.rsplit('/').next().unwrap_or("").len() > 4
        {
            u.push_str("/v1");
        }
    }
    u
}

/// Background watcher: reload config.json if user edits it externally (~1s check).
pub fn spawn_config_watcher(
    state: Arc<SharedState>,
    notify_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
) {
    tokio::spawn(async move {
        let mut last_known_text = std::fs::read_to_string(&state.path).unwrap_or_default();
        let mut interval = tokio::time::interval(Duration::from_millis(1000));
        loop {
            interval.tick().await;
            let Ok(text) = std::fs::read_to_string(&state.path) else {
                continue;
            };
            if text == last_known_text {
                continue;
            }
            if let Ok(new_cfg) = serde_json::from_str::<AppConfig>(&text) {
                let old_cfg = state.config.read().unwrap().clone();
                let keys_changed = new_cfg
                    .providers
                    .iter()
                    .map(|p| &p.api_keys)
                    .collect::<Vec<_>>()
                    != old_cfg
                        .providers
                        .iter()
                        .map(|p| &p.api_keys)
                        .collect::<Vec<_>>();
                {
                    let mut pool = state.key_pool.lock().await;
                    if let Some(p) = new_cfg.providers.first() {
                        pool.sync_keys(&p.api_keys);
                        if keys_changed {
                            // Edited key on same slot -> move new value to priority #1
                            if let Some(old_p) = old_cfg.providers.first() {
                                if old_p.api_keys.len() == p.api_keys.len() {
                                    for (idx, k) in p.api_keys.iter().enumerate() {
                                        if &old_p.api_keys[idx] != k {
                                            pool.prioritize(k, &p.api_keys);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if keys_changed {
                    state.log("External config.json key change detected -> newest key moved to top priority");
                }
                *state.config.write().unwrap() = new_cfg;
                last_known_text = text;
                if let Some(tx) = &notify_tx {
                    let _ = tx.send(());
                }
            }
        }
    });
}
