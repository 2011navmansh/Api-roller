#![windows_subsystem = "windows"]

mod config;
mod gui;
mod proxy;
mod thinking;

use config::{AppConfig, SharedState, config_file_path, spawn_config_watcher};
use std::sync::Arc;
use tokio::runtime::Runtime;

fn main() -> anyhow::Result<()> {
    // Keep small tokio worker pool -> low RAM footprint
    let rt = Runtime::new()?;

    let path = config_file_path();
    let cfg = AppConfig::load_or_default(&path);
    let (state, log_rx) = SharedState::new(cfg, path.clone());

    // Background config.json hot-reload watcher
    let st_watcher: Arc<SharedState> = state.clone();
    rt.spawn(async move {
        spawn_config_watcher(st_watcher);
    });

    let rt_handle = rt.handle().clone();
    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("API Roller - OpenAI Key Rotation Server")
            .with_inner_size([1240.0, 820.0])
            .with_min_inner_size([980.0, 680.0]),
        ..Default::default()
    };

    // Keep `rt` alive for the whole GUI lifetime so server + background tasks keep running
    let res = eframe::run_native(
        "API Roller",
        native_options,
        Box::new(move |cc| {
            Ok(Box::new(gui::ApiRollerApp::new(
                cc,
                state.clone(),
                rt_handle.clone(),
                log_rx.resubscribe(),
            )))
        }),
    );

    drop(rt);
    res.map_err(|e| anyhow::anyhow!("GUI error: {e}"))
}
