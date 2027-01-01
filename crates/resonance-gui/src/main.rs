//! Resonance Desktop GUI (`resonance` binary).
//!
//! GPU-accelerated cross-platform desktop client built with Zed's GPUI + Longbridge's GPUI Kit.
//! Supports:
//! - **All-in-One Mode** (default when compiled with `embedded-server` feature): starts an
//!   embedded Resonance Core server in-process.
//! - **Remote Client Mode** (`--connect http://192.168.1.10:8765`, or default when compiled
//!   with `--no-default-features` for GUI-only installations): connects over HTTP/WebSocket
//!   to a headless `resonance-server` running on another machine.

#![cfg_attr(all(not(debug_assertions), target_os = "windows"), windows_subsystem = "windows")]

mod app;
mod branding;
mod discover_ui;
mod library_views;
mod local_output;
mod now_playing;
mod playlists_ui;
mod plugin_canvas;
mod plugins_ui;
mod theme;
mod theme_studio;
mod transport;
mod ui_prelude;
mod visualizers;

use crate::ui_prelude::*;
use clap::Parser;
#[cfg(feature = "embedded-server")]
use resonance_core::ResonanceConfig;
#[cfg(feature = "embedded-server")]
use std::path::PathBuf;
use std::sync::Arc;
use tracing::info;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "resonance",
    version = resonance_core::CLAP_VERSION_INFO,
    about = "Resonance lossless music player"
)]
struct Cli {
    /// Connect to a remote resonance-server (for example http://192.168.1.10:8765).
    /// When compiled with `embedded-server` and omitted, starts a local server automatically.
    #[arg(short, long)]
    connect: Option<String>,

    /// Path to TOML configuration file (all-in-one mode)
    #[cfg(feature = "embedded-server")]
    #[arg(long)]
    config: Option<PathBuf>,

    /// Port for the embedded server (default: 8765)
    #[cfg(feature = "embedded-server")]
    #[arg(short, long)]
    port: Option<u16>,

    /// Music directory to scan on startup (all-in-one mode)
    #[cfg(feature = "embedded-server")]
    #[arg(long = "music-dir")]
    music_dirs: Vec<PathBuf>,

    /// Reset all Resonance configuration, themes, database, plugins, and caches to factory defaults
    #[arg(long)]
    factory_reset: bool,

    /// Skip the interactive confirmation prompt for --factory-reset
    #[arg(short = 'y', long)]
    yes: bool,
}

const MAX_CRASH_LOG_BYTES: u64 = 256 * 1024;

fn crash_log_path() -> std::path::PathBuf {
    resonance_core::default_resonance_data_dir().join("crash.log")
}

fn append_crash_log(path: &std::path::Path, entry: &str) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > MAX_CRASH_LOG_BYTES
    {
        let _ = std::fs::write(path, "");
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        use std::io::Write as _;
        let _ = file.write_all(entry.as_bytes());
        let _ = file.flush();
    }
}

fn install_crash_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let timestamp = chrono::Utc::now().to_rfc3339();
        let backtrace = std::backtrace::Backtrace::force_capture();
        let entry = format!(
            "=== Resonance GUI panic ({timestamp}) ===\n\
             version: {}\n\
             thread: {thread_name}\n\
             location: {location}\n\
             message: {payload}\n\
             backtrace:\n{backtrace}\n\n",
            resonance_core::CLAP_VERSION_INFO,
        );
        append_crash_log(&crash_log_path(), &entry);
        default_hook(info);
    }));
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    install_crash_panic_hook();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,resonance=debug")),
        )
        .init();

    let cli = Cli::parse();

    if cli.factory_reset {
        if !cli.yes && !resonance_core::prompt_factory_reset_confirmation("Resonance")? {
            eprintln!("Factory reset cancelled.");
            return Ok(());
        }
        let cfg_dir = resonance_core::default_resonance_config_dir();
        let data_dir = resonance_core::default_resonance_data_dir();
        #[cfg(feature = "embedded-server")]
        let custom_cfg = cli.config.as_deref();
        #[cfg(not(feature = "embedded-server"))]
        let custom_cfg: Option<&std::path::Path> = None;

        let report = resonance_core::perform_local_factory_reset(&cfg_dir, &data_dir, custom_cfg)?;
        println!(
            "Factory reset complete ({} items removed). User music files were not touched.",
            report.removed_paths.len()
        );
        if !report.skipped_mounted_paths.is_empty() {
            eprintln!(
                "Skipped {} mounted or non-empty mount directories; unmount them manually if needed.",
                report.skipped_mounted_paths.len()
            );
        }
        return Ok(());
    }

    let tokio_rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?,
    );

    #[cfg(feature = "embedded-server")]
    let (server_url, mode_label, has_embedded_server, embedded_server) =
        if let Some(remote_url) = cli.connect {
            info!(url = %remote_url, "starting Resonance in remote client mode");
            (remote_url, "Remote Server".to_string(), false, None)
        } else {
            let mut config = ResonanceConfig::load_or_default(cli.config.as_deref())?;
            if let Some(port) = cli.port {
                config.server.port = port;
            }
            for dir in cli.music_dirs {
                if !config.library.folders.contains(&dir) {
                    config.library.folders.push(dir);
                }
            }

            let running = tokio_rt.block_on(resonance_server::start_server(config))?;
            let url = running.local_api_url.clone();
            info!(
                api = %url,
                lan_stream = %running.advertise_base_url,
                "starting Resonance in all-in-one mode"
            );
            (url, "Embedded Server mode".to_string(), true, Some(running))
        };

    #[cfg(not(feature = "embedded-server"))]
    let (server_url, mode_label, has_embedded_server) = {
        let saved_remote = theme::load_zone_preferences().last_remote_server_url;
        let remote_url = cli
            .connect
            .or(saved_remote)
            .unwrap_or_else(|| "http://127.0.0.1:8765".to_string());
        info!(
            url = %remote_url,
            "starting Resonance in remote client mode"
        );
        (remote_url, "Remote Client".to_string(), false)
    };

    #[cfg(target_os = "linux")]
    branding::ensure_linux_desktop_icon();

    let initial_theme = theme::ResonanceGuiTheme::load_active();
    let rt_for_ui = Arc::clone(&tokio_rt);

    application()
        .with_assets(assets::Assets)
        .run(move |cx| {
            init(cx);
            let _ = initial_theme.apply_to_gpui(None, cx);

            let window_options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    size(px(1440.0), px(900.0)),
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Resonance".into()),
                    ..Default::default()
                }),
                app_id: Some("resonance".into()),
                window_background: initial_theme.effective_window_backdrop(),
                ..Default::default()
            };

            let url_clone = server_url.clone();
            let mode_clone = mode_label.clone();
            let theme_clone = initial_theme.clone();
            let rt_clone = Arc::clone(&rt_for_ui);

            open_window(window_options, cx, move |window, cx| {
                let _ = theme_clone.apply_to_gpui(Some(window), cx);
                cx.new(|cx| {
                    app::ResonanceApp::new(
                        url_clone,
                        mode_clone,
                        has_embedded_server,
                        theme_clone,
                        rt_clone,
                        window,
                        cx,
                    )
                })
            })
            .detach_and_log_err(cx);
        });

    #[cfg(feature = "embedded-server")]
    if let Some(srv) = embedded_server {
        srv.shutdown();
    }

    Ok(())
}

#[cfg(test)]
mod crash_log_tests {
    use super::*;

    #[test]
    fn append_crash_log_creates_and_rotates_when_exceeding_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("crash.log");

        append_crash_log(&path, "first panic\n");
        let content = std::fs::read_to_string(&path).expect("read log");
        assert!(content.contains("first panic"));

        let big = "x".repeat((MAX_CRASH_LOG_BYTES as usize) + 64);
        std::fs::write(&path, &big).expect("seed oversized log");

        append_crash_log(&path, "after rotation\n");
        let rotated = std::fs::read_to_string(&path).expect("read rotated log");
        assert_eq!(rotated, "after rotation\n");
    }
}
