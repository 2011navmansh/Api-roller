use eframe::egui;
use reqwest::Client;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::runtime::Handle;

use crate::config::{ProviderConfig, SharedState, normalize_base_url};
use crate::proxy::{RunningServer, start_server};
use crate::thinking::{auto_detect_thinking, fetch_models};

struct FetchedModel {
    id: String,
    meta_efforts: Option<Vec<String>>,
}

struct SharedSlots {
    fetch_result: Mutex<Option<Option<Vec<FetchedModel>>>>,
    pending_server: Mutex<Option<(String, RunningServer)>>,
    active_server: Mutex<Option<RunningServer>>,
}

fn slots() -> &'static SharedSlots {
    static S: OnceLock<SharedSlots> = OnceLock::new();
    S.get_or_init(|| SharedSlots {
        fetch_result: Mutex::new(None),
        pending_server: Mutex::new(None),
        active_server: Mutex::new(None),
    })
}

pub struct ApiRollerApp {
    state: Arc<SharedState>,
    rt_handle: Handle,

    base_url: String,
    new_key_input: String,
    bulk_keys_input: String,
    key_edit_buffers: Vec<String>,

    port_input: String,

    fetched_models: Vec<FetchedModel>,
    selected_set: HashMap<String, bool>,
    model_provider_map: HashMap<String, usize>,
    search_query: String,
    fetching_models: bool,
    detecting_thinking: bool,
    status_msg: String,

    server_running: bool,
    server_url: String,

    log_rx: tokio::sync::broadcast::Receiver<String>,
    logs: Vec<String>,
}

impl ApiRollerApp {
    pub fn new(
        _cc: &eframe::CreationContext<'_>,
        state: Arc<SharedState>,
        rt_handle: Handle,
        log_rx: tokio::sync::broadcast::Receiver<String>,
    ) -> Self {
        let (base_url, keys, port, selected, model_provider) = {
            let cfg = state.config.read().unwrap();
            let p = cfg.providers.first().cloned().unwrap_or_default();
            (
                p.base_url,
                p.api_keys,
                cfg.listen_port.to_string(),
                cfg.selected_models.clone(),
                cfg.model_provider.clone(),
            )
        };

        let mut selected_set = HashMap::new();
        for m in selected {
            selected_set.insert(m.clone(), true);
        }

        Self {
            state,
            rt_handle,
            base_url,
            new_key_input: String::new(),
            bulk_keys_input: String::new(),
            key_edit_buffers: keys,
            fetched_models: Vec::new(),
            selected_set,
            model_provider_map: model_provider,
            search_query: String::new(),
            fetching_models: false,
            detecting_thinking: false,
            status_msg: "Ready. Base URL aur API keys daalein, phir Fetch Models karein.".to_string(),
            server_running: false,
            server_url: String::new(),
            port_input: port,
            log_rx,
            logs: Vec::new(),
        }
    }

    fn current_keys(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for k in &self.key_edit_buffers {
            let t = k.trim().to_string();
            if !t.is_empty() && !out.contains(&t) {
                out.push(t);
            }
        }
        out
    }

    fn add_keys_from_text(&mut self, text: &str) {
        let mut added = 0;
        for part in text.split([',', '\n', '\r', ' ']) {
            let k = part.trim().to_string();
            if k.is_empty() {
                continue;
            }
            if !self.key_edit_buffers.iter().any(|existing| existing.trim() == k) {
                // Insert at top so newest added key is at the top & prioritized
                self.key_edit_buffers.insert(0, k);
                added += 1;
            }
        }
        if added > 0 {
            self.persist_main_provider();
            let newest = self.current_keys().first().cloned();
            let all = self.current_keys();
            let st = self.state.clone();
            self.rt_handle.spawn(async move {
                if let Some(nk) = newest {
                    st.key_pool.lock().await.prioritize(&nk, &all);
                }
            });
            self.status_msg = format!("{added} nayi key(s) add hui! Sabse nayi key turant priority par hai.");
            self.state.log(format!("{added} API key(s) add ki gayi -> sabse nayi key priority par"));
        }
    }

    fn persist_main_provider(&self) {
        let mut cfg = self.state.config.read().unwrap().clone();
        let new_keys = self.current_keys();
        let base = normalize_base_url(&self.base_url);
        if cfg.providers.is_empty() {
            cfg.providers.push(ProviderConfig {
                base_url: base.clone(),
                api_keys: new_keys.clone(),
                ..Default::default()
            });
        } else {
            cfg.providers[0].base_url = base;
            cfg.providers[0].api_keys = new_keys.clone();
        }
        cfg.listen_port = self.port_input.trim().parse::<u16>().unwrap_or(8787);
        self.state.update_config_and_persist(cfg);
    }

    fn collect_selected_models(&self) -> Vec<String> {
        let mut list: Vec<String> = Vec::new();
        for fm in &self.fetched_models {
            if self.selected_set.get(&fm.id).copied().unwrap_or(false) && !list.contains(&fm.id) {
                list.push(fm.id.clone());
            }
        }
        for k in &self.state.config.read().unwrap().selected_models {
            if self.selected_set.get(k).copied().unwrap_or(false) && !list.contains(k) {
                list.push(k.clone());
            }
        }
        list
    }

    fn save_selected_to_config(&mut self) {
        let selected = self.collect_selected_models();
        let mut cfg = self.state.config.read().unwrap().clone();
        cfg.selected_models = selected.clone();
        for m in &selected {
            self.model_provider_map.entry(m.clone()).or_insert(0);
            cfg.model_provider.entry(m.clone()).or_insert(0);
        }
        self.state.update_config_and_persist(cfg);
    }

    fn start_thinking_detection(&mut self, models: Vec<String>) {
        if models.is_empty() || self.detecting_thinking {
            return;
        }
        self.detecting_thinking = true;
        self.status_msg = format!("{} model(s) ke thinking levels auto-detect ho rahe hain...", models.len());
        let st = self.state.clone();
        self.rt_handle.spawn(async move {
            auto_detect_thinking(st.clone(), 0, models).await;
            st.log("__DETECT_DONE__");
        });
    }

    fn start_fetch_models(&mut self) {
        self.persist_main_provider();
        let keys = self.current_keys();
        if keys.is_empty() {
            self.status_msg = "Pehle kam se kam 1 API key daalein!".to_string();
            return;
        }
        let base = normalize_base_url(&self.base_url);
        self.fetching_models = true;
        self.status_msg = format!("Fetching models from {base}/models ...");
        let client = Client::new();
        let st = self.state.clone();
        self.rt_handle.spawn(async move {
            match fetch_models(&base, &keys, &client).await {
                Ok(list) => {
                    let models: Vec<FetchedModel> = list
                        .into_iter()
                        .map(|(id, meta_efforts)| FetchedModel { id, meta_efforts })
                        .collect();
                    let mut cfg = st.config.read().unwrap().clone();
                    for m in &models {
                        if let Some(e) = &m.meta_efforts {
                            cfg.thinking_levels.insert(m.id.clone(), e.clone());
                        }
                    }
                    let _ = cfg.save(&st.path);
                    *st.config.write().unwrap() = cfg;
                    st.log(format!("Fetched {} models.", models.len()));
                    *slots().fetch_result.lock().unwrap() = Some(Some(models));
                }
                Err(e) => {
                    st.log(format!("Model fetch error: {e}"));
                    *slots().fetch_result.lock().unwrap() = Some(None);
                }
            }
        });
    }
}

impl eframe::App for ApiRollerApp {
    fn ui(&mut self, root_ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Ok(line) = self.log_rx.try_recv() {
            if line.contains("__DETECT_DONE__") {
                self.detecting_thinking = false;
                self.status_msg = "Selected models ke thinking levels auto-detect complete ho gaye.".to_string();
                continue;
            }
            self.logs.push(line);
            if self.logs.len() > 400 {
                self.logs.remove(0);
            }
        }

        if self.fetching_models {
            if let Ok(mut guard) = slots().fetch_result.try_lock() {
                if let Some(opt) = guard.take() {
                    self.fetching_models = false;
                    match opt {
                        Some(list) => {
                            for (id, _) in &list {
                                self.model_provider_map.insert(id.clone(), 0);
                            }
                            self.status_msg = format!(
                                "{} models mile! Search box se filter karein aur best models par tick lagayein.",
                                list.len()
                            );
                            self.fetched_models = list;
                        }
                        None => {
                            self.status_msg = "Fetch failed! Neeche logs mein reason dekhein.".to_string();
                        }
                    }
                }
            }
        }

        if let Ok(mut p_srv) = slots().pending_server.try_lock() {
            if let Some((url, srv)) = p_srv.take() {
                self.server_running = true;
                self.server_url = url;
                *slots().active_server.lock().unwrap() = Some(srv);
            }
        }

        let ctx = root_ui.ctx().clone();
        ctx.request_repaint_after(Duration::from_millis(250));
        let ctx = &ctx;

        egui::Frame::central_panel(&ctx.style()).show(root_ui, |ui| {
            ui.heading("API Roller — Multi-Key OpenAI Compatible Local Server");
            ui.label(egui::RichText::new(&self.status_msg).color(egui::Color32::LIGHT_BLUE));
            ui.separator();

            ui.horizontal_wrapped(|ui| {
                ui.label("Port:");
                let p_resp = ui.add(egui::TextEdit::singleline(&mut self.port_input).desired_width(60.0));
                if p_resp.lost_focus() {
                    self.persist_main_provider();
                }
                if !self.server_running {
                    if ui.button("Start Server").clicked() {
                        self.persist_main_provider();
                        self.save_selected_to_config();
                        let st = self.state.clone();
                        let missing_thinking: Vec<String> = {
                            let mut cfg = st.config.write().unwrap();
                            let mut seen = HashMap::new();
                            let mut unique = Vec::new();
                            for m in cfg.selected_models.clone() {
                                if seen.insert(m.clone()) {
                                    unique.push(m);
                                }
                            }
                            cfg.selected_models = unique.clone();
                            unique
                                .into_iter()
                                .filter(|m| {
                                    !cfg.thinking_levels.contains_key(m)
                                        || cfg.thinking_levels.get(m).unwrap().is_empty()
                                })
                                .collect()
                        };
                        self.rt_handle.spawn(async move {
                            match start_server(st.clone()).await {
                                Ok((url, server)) => {
                                    st.log(format!("Server start ho gaya: {url}"));
                                    *slots().pending_server.lock().unwrap() = Some((url, server));
                                }
                                Err(e) => {
                                    st.log(format!(
                                        "Server start FAILED: {e} (port busy? dusra port try karein)"
                                    ));
                                }
                            }
                        });
                        if !missing_thinking.is_empty() {
                            self.start_thinking_detection(missing_thinking);
                        }
                    }
                } else if ui.button("Stop Server").clicked() {
                    if let Some(mut srv) = slots().active_server.lock().unwrap().take() {
                        srv.stop();
                    }
                    self.server_running = false;
                    self.server_url.clear();
                    self.state.log("Server stop ho gaya.");
                }

                if self.server_running {
                    ui.label("  Local OpenAI URL (/v1):");
                    ui.label(egui::RichText::new(&self.server_url).strong().color(egui::Color32::GREEN));
                    if ui.button("Copy URL").clicked() {
                        ctx.copy_text(self.server_url.clone());
                    }
                }
            });

            ui.label("Kilo Code / Open Code mein daalein -> Base URL: upar wala /v1 URL, API Key: kuch bhi (dummy).");
            ui.separator();

            ui.columns(2, |cols| {
                let left = &mut cols[0];
                left.group(|ui| {
                    ui.label(egui::RichText::new("1. Provider Base URL & API Keys").strong());
                    ui.horizontal(|ui| {
                        ui.label("Base URL:");
                        if ui
                            .add(egui::TextEdit::singleline(&mut self.base_url).desired_width(300.0))
                            .lost_focus()
                        {
                            self.persist_main_provider();
                        }
                    });
                    ui.small("Example: https://api.openai.com/v1 (agar /v1 nahi likhenge to auto jud jayega)");

                    ui.add_space(4.0);
                    ui.label("API Keys (jitni chahiye — 10, 100, 500+). Enter dabane par update turant apply:");
                    egui::ScrollArea::vertical().max_height(170.0).id_salt("keys_scroll").show(ui, |ui| {
                        let mut remove_idx: Option<usize> = None;
                        let mut updated_key: Option<String> = None;
                        for (i, buf) in self.key_edit_buffers.iter_mut().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(format!("{}.", i + 1));
                                let resp = ui.add(
                                    egui::TextEdit::singleline(buf)
                                        .desired_width(260.0)
                                        .hint_text("sk-..."),
                                );
                                if resp.lost_focus() {
                                    updated_key = Some(buf.trim().to_string());
                                }
                                if ui.button("Delete").clicked() {
                                    remove_idx = Some(i);
                                }
                            });
                        }
                        if let Some(i) = remove_idx {
                            self.key_edit_buffers.remove(i);
                            self.persist_main_provider();
                            self.state.log("API key remove ki gayi.");
                        }
                        if let Some(nk) = updated_key {
                            self.persist_main_provider();
                            if !nk.is_empty() {
                                let st = self.state.clone();
                                let all = self.current_keys();
                                let key_for_pool = nk.clone();
                                self.rt_handle.spawn(async move {
                                    st.key_pool.lock().await.prioritize(&key_for_pool, &all);
                                });
                                self.status_msg =
                                    "Key edit hui! Nayi/edited key turant sabse upar priority par set ho gayi.".to_string();
                            }
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.new_key_input)
                                .desired_width(240.0)
                                .hint_text("Nayi API key yahan paste karein..."),
                        );
                        if ui.button("+ Add Key").clicked() {
                            let txt = self.new_key_input.clone();
                            self.add_keys_from_text(&txt);
                            self.new_key_input.clear();
                        }
                    });

                    ui.label("Bulk add (newline / comma separated):");
                    ui.add(
                        egui::TextEdit::multiline(&mut self.bulk_keys_input)
                            .desired_rows(3)
                            .hint_text("sk-key1\nsk-key2\nsk-key3..."),
                    );
                    if ui.button("Add Bulk Keys").clicked() {
                        let text = self.bulk_keys_input.clone();
                        self.add_keys_from_text(&text);
                        self.bulk_keys_input.clear();
                    }

                    ui.horizontal(|ui| {
                        if ui.button("Save Config Now").clicked() {
                            self.persist_main_provider();
                            self.save_selected_to_config();
                            self.status_msg = "Config config.json mein save ho gayi.".to_string();
                        }
                        ui.label("Hot-reload ON hai.");
                    });
                    ui.label(format!("Total keys loaded: {}", self.key_edit_buffers.len()));
                });

                let right = &mut cols[1];
                right.group(|ui| {
                    ui.label(egui::RichText::new("2. Fetch Models & Best Models Select Karein").strong());
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!self.fetching_models, egui::Button::new("Fetch Models")).clicked() {
                            self.start_fetch_models();
                        }
                        if ui
                            .add_enabled(
                                !self.detecting_thinking && !self.selected_set.is_empty(),
                                egui::Button::new("Auto-Detect Thinking"),
                            )
                            .clicked()
                        {
                            self.save_selected_to_config();
                            self.start_thinking_detection(self.collect_selected_models());
                        }
                    });

                    ui.horizontal(|ui| {
                        ui.label("Search model:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.search_query)
                                .desired_width(160.0)
                                .hint_text("claude, gpt, deepseek..."),
                        );
                        if ui.button("Select Filtered").clicked() {
                            let q = self.search_query.to_lowercase();
                            for fm in &self.fetched_models {
                                if q.is_empty() || fm.id.to_lowercase().contains(&q) {
                                    self.selected_set.insert(fm.id.clone(), true);
                                    self.model_provider_map.insert(fm.id.clone(), 0);
                                }
                            }
                            self.save_selected_to_config();
                        }
                        if ui.button("Deselect Filtered").clicked() {
                            let q = self.search_query.to_lowercase();
                            for fm in &self.fetched_models {
                                if q.is_empty() || fm.id.to_lowercase().contains(&q) {
                                    self.selected_set.insert(fm.id.clone(), false);
                                }
                            }
                            self.save_selected_to_config();
                        }
                    });

                    let total_selected = self.selected_set.values().filter(|v| **v).count();
                    ui.label(format!(
                        "Selected models: {} (sirf yahi /v1/models mein dikhenge)",
                        total_selected
                    ));

                    let q = self.search_query.to_lowercase();
                    let cfg_levels = self.state.config.read().unwrap().thinking_levels.clone();

                    egui::ScrollArea::vertical().max_height(330.0).id_salt("models_scroll").show(ui, |ui| {
                        let mut changed = false;
                        let mut auto_detect_for: Vec<String> = Vec::new();
                        for fm in &self.fetched_models {
                            if !q.is_empty() && !fm.id.to_lowercase().contains(&q) {
                                continue;
                            }
                            ui.horizontal_wrapped(|ui| {
                                let sel = self.selected_set.entry(fm.id.clone()).or_insert(false);
                                if ui.checkbox(sel, &fm.id).changed() {
                                    changed = true;
                                    if *sel && !cfg_levels.contains_key(&fm.id) {
                                        auto_detect_for.push(fm.id.clone());
                                    }
                                }
                                if let Some(effs) = cfg_levels.get(&fm.id) {
                                    ui.small(format!("[Thinking: {}]", effs.join("/")));
                                } else if let Some(meta) = &fm.meta_efforts {
                                    ui.small(format!("[Thinking: {}]", meta.join("/")));
                                } else {
                                    ui.small("[Thinking: auto-detect pending]");
                                }
                            });
                        }
                        if changed {
                            self.save_selected_to_config();
                        }
                        if !auto_detect_for.is_empty() {
                            self.start_thinking_detection(auto_detect_for);
                        }
                    });
                });
            });

            ui.separator();
            ui.label(egui::RichText::new("3. Live Server & Rotation Logs").strong());
            egui::ScrollArea::vertical()
                .max_height(140.0)
                .stick_to_bottom(true)
                .id_salt("logs_scroll")
                .show(ui, |ui| {
                    for line in &self.logs {
                        ui.monospace(line);
                    }
                });
        });
    }
}
