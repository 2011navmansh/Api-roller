#![windows_subsystem = "windows"]

mod config;
mod gui;
mod notify;
mod proxy;
mod thinking;

use config::{AppConfig, SharedState, config_file_path, spawn_config_watcher};
use std::sync::Arc;
use tokio::runtime::{Builder, Runtime};

fn main() -> anyhow::Result<()> {
    // Small tokio worker pool -> low CPU & RAM footprint
    let rt: Runtime = Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("ar-worker")
        .enable_all()
        .build()?;

    let path = config_file_path();
    let cfg = AppConfig::load_or_default(&path);
    let (state, log_rx) = SharedState::new(cfg, path);

    // Background config.json hot-reload watcher
    let st_watcher: Arc<SharedState> = state.clone();
    let (watch_tx, watch_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
    rt.spawn(async move {
        spawn_config_watcher(st_watcher, Some(watch_tx));
    });

    let rt_handle = rt.handle().clone();

    // Keeps `rt` alive in main stack frame for the entire WebView lifetime
    let res = gui::run_gui(state, rt_handle, log_rx, watch_rx);

    drop(rt);
    res
}
