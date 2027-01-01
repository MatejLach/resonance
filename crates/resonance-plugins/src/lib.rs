//! Isolated WebAssembly (`.rplugin`) plugin architecture for Resonance.
//!
//! Provides:
//! - Single-file portable `.rplugin` ZIP archive packaging and validation (`package`)
//! - Strict SSRF/allowlist network firewall & schema-driven setting validation (`security`)
//! - Memory-bounded, fuel-metered `wasmi` WebAssembly sandbox (`sandbox`)
//! - `PluginManager` implementing `AudioDspPipeline`, `MusicSource`, `PluginRenderer`,
//!   fault auto-disable isolation, and one-click Bit-Perfect Mode restoration (`manager`)
//! - Catalog packager for official standalone plugins in the top-level `plugins/` directory (`reference_plugins`)

pub mod dsp_intrinsics;
pub mod manager;
pub mod metadata_cache;
pub mod net_bridge;
pub mod package;
pub mod reference_plugins;
pub mod sandbox;
pub mod security;

pub use manager::{CachedRemoteTrack, PluginManager, PluginRenderer, ZoneDspHandle};
pub use metadata_cache::{CachedPluginEditorial, CachedPluginLyrics, PluginMetadataCache};
pub use package::{
    LoadedPluginPackage, build_rplugin_bytes, pack_plugin_directory, parse_rplugin_bytes,
    parse_rplugin_file,
};
pub use reference_plugins::{
    REFERENCE_PLUGIN_CATALOG, ReferencePluginSpec, airplay_rplugin, build_reference_rplugin_by_id,
    chromecast_rplugin, convolution_rplugin, emby_rplugin, headphone_crossfeed_rplugin,
    jellyfin_rplugin, lastfm_rplugin, mastodon_discover_rplugin, parametric_eq_rplugin,
    plex_rplugin, software_volume_rplugin, sonos_rplugin, subsonic_rplugin, tone_eq_rplugin,
    upsampler_rplugin, wikipedia_rplugin,
};
pub use sandbox::{
    CompiledWasmPlugin, HostBridge, OfflineHostBridge, PluginHttpRequest, PluginHttpResponse,
    SandboxLimits, WasmDspInstance,
};
pub use security::{validate_and_merge_settings, validate_outbound_url};

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_audio::AudioDspPipeline;
    use resonance_core::{
        PluginsConfig, ServerEvent, UpdatePluginSettingsRequest,
    };
    use resonance_db::Database;
    use serde_json::json;
    use tempfile::tempdir;
    use tokio::sync::broadcast;

    async fn test_manager() -> (PluginManager, tempfile::TempDir) {
        let dir = tempdir().unwrap();
        let db = Database::connect_in_memory().await.unwrap();
        let cfg = PluginsConfig {
            plugins_dir: dir.path().join("plugins"),
            enabled: true,
            strict_bit_perfect_mode: true,
            max_plugin_memory_mb: 16,
            max_dsp_fuel_per_packet: 5_000_000,
            max_rpc_fuel_per_call: 20_000_000,
        };
        let (tx, _) = broadcast::channel::<ServerEvent>(64);
        let mgr = PluginManager::new(db, cfg, tx).await.unwrap();
        (mgr, dir)
    }

    #[tokio::test]
    async fn test_software_volume_and_crossfeed_dsp_and_bit_perfect_mode_restore() {
        let (mgr, _dir) = test_manager().await;
        assert!(mgr.is_strict_bit_perfect_mode());
        assert!(mgr.active_stages().is_empty());

        // Install Software Volume .rplugin
        let sw_vol_bytes = software_volume_rplugin().unwrap();
        let info = mgr.install_from_bytes(&sw_vol_bytes, false, false).await.unwrap();
        assert_eq!(info.id, "org.resonance.dsp.software-volume");
        assert!(info.affects_bit_perfect);
        assert!(!info.enabled);

        // Trying to enable while strict Bit-Perfect Mode is active without allow_non_bit_perfect fails
        let blocked = mgr.enable_plugin(&info.id, false).await;
        assert!(blocked.is_err());
        assert!(mgr.active_stages().is_empty());

        // Enabling with explicit confirmation activates the isolated WASM DSP sandbox
        let enabled_info = mgr.enable_plugin(&info.id, true).await.unwrap();
        assert!(enabled_info.enabled);
        assert!(!mgr.is_strict_bit_perfect_mode());
        assert_eq!(mgr.active_stages().len(), 1);
        assert_eq!(mgr.software_volume(), Some(80));

        // Process stereo samples: at 50% volume, power taper gain = (0.5)^2 = 0.25
        mgr.set_software_volume(50).unwrap();
        assert_eq!(mgr.software_volume(), Some(50));
        let mut buf = vec![0.8_f64, -0.8_f64, 0.4_f64, -0.4_f64];
        mgr.process_interleaved_f64(&mut buf, 2, 48_000).unwrap();
        assert!((buf[0] - 0.2).abs() < 1e-6, "expected 0.2, got {}", buf[0]);
        assert!((buf[1] + 0.2).abs() < 1e-6, "expected -0.2, got {}", buf[1]);

        // Install & enable Headphone Crossfeed alongside Software Volume
        let cf_bytes = headphone_crossfeed_rplugin().unwrap();
        let cf_info = mgr.install_from_bytes(&cf_bytes, true, true).await.unwrap();
        assert!(cf_info.enabled);
        assert_eq!(mgr.active_stages().len(), 2);

        // Hard-panned Left-only signal must bleed low-pass crossfeed into Right channel
        mgr.prepare_stream(48_000, 2, 24).unwrap();
        mgr.set_software_volume(100).unwrap();
        let mut stereo = vec![0.0_f64; 128];
        for i in 0..64 {
            stereo[i * 2] = 0.8; // Left only
            stereo[i * 2 + 1] = 0.0; // Right silent
        }
        mgr.process_interleaved_f64(&mut stereo, 2, 48_000).unwrap();
        // Last frame's right channel should now contain noticeable crossfeed energy
        assert!(
            stereo[127] > 0.1,
            "expected crossfeed bleed into right ear, got {}",
            stereo[127]
        );

        // One-click Restore Bit-Perfect Mode disables ALL signal-modifying plugins
        let bp_resp = mgr.set_bit_perfect_mode(true).await.unwrap();
        assert!(bp_resp.strict_bit_perfect_mode);
        assert_eq!(bp_resp.disabled_plugin_ids.len(), 2);
        assert!(mgr.active_stages().is_empty());
        assert!(mgr.status().signal_path_bit_perfect);
    }

    #[tokio::test]
    async fn test_sandbox_isolates_infinite_loop_oob_panic_and_memory_bomb_without_crashing() {
        let (mgr, _dir) = test_manager().await;

        // Infinite loop DSP plugin -> trapped by deterministic fuel exhaustion & auto-disabled
        let loop_manifest = r#"
id = "org.evil.infinite-loop"
name = "Infinite Loop DSP"
version = "0.1.0"
api_version = 1
author = "Attacker"
description = "Tries to freeze the audio thread forever"
capabilities = ["audio_dsp"]
affects_bit_perfect = false
"#;
        let loop_wat = r#"
(module
  (memory (export "memory") 1)
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32)
    (loop $forever (br $forever))
    i32.const 0
  )
)
"#;
        let loop_wasm = wat::parse_str(loop_wat).unwrap();
        let loop_pkg = build_rplugin_bytes(loop_manifest, &loop_wasm, &[]).unwrap();
        let installed = mgr.install_from_bytes(&loop_pkg, true, true).await.unwrap();
        // Host must refuse bit-perfect spoofing
        assert!(installed.affects_bit_perfect);
        assert_eq!(mgr.active_stages().len(), 1);

        let mut samples = vec![0.5, -0.5, 0.25, -0.25];
        // Processing returns Ok(()) while trapping and auto-disabling the rogue plugin
        mgr.process_interleaved_f64(&mut samples, 2, 44_100).unwrap();
        assert!(mgr.active_stages().is_empty());
        let after = mgr.get_plugin_info("org.evil.infinite-loop").unwrap();
        assert!(!after.enabled);
        assert_eq!(after.fault_count, 1);
        assert!(after.last_error.as_deref().unwrap_or("").contains("fuel"));

        // Out-of-bounds memory panic / unreachable trap -> contained cleanly
        let trap_manifest = r#"
id = "org.evil.panic-trap"
name = "Panic DSP"
version = "0.1.0"
api_version = 1
author = "Attacker"
description = "Triggers unreachable trap"
capabilities = ["audio_dsp"]
"#;
        let trap_wat = r#"
(module
  (memory (export "memory") 1)
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32)
    unreachable
  )
)
"#;
        let trap_pkg = build_rplugin_bytes(trap_manifest, &wat::parse_str(trap_wat).unwrap(), &[]).unwrap();
        mgr.install_from_bytes(&trap_pkg, true, true).await.unwrap();
        mgr.process_interleaved_f64(&mut samples, 2, 44_100).unwrap();
        assert!(mgr.active_stages().is_empty());
        let trap_info = mgr.get_plugin_info("org.evil.panic-trap").unwrap();
        assert!(!trap_info.enabled);
        assert_eq!(trap_info.fault_count, 1);

        // Memory bomb (trying to grow linear memory by 1024 pages = 64 MiB when limit is 16 MiB)
        let oom_manifest = r#"
id = "org.evil.memory-bomb"
name = "Memory Bomb DSP"
version = "0.1.0"
api_version = 1
author = "Attacker"
description = "Attempts to allocate 64 MiB beyond 16 MiB cap"
capabilities = ["audio_dsp"]
"#;
        let oom_wat = r#"
(module
  (memory (export "memory") 1)
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32)
    ;; memory.grow(1024) returns -1 because StoreLimits caps memory at 16 MiB
    (if (i32.eq (memory.grow (i32.const 1024)) (i32.const -1))
      (then (return (i32.const 42)))
    )
    (i32.const 0)
  )
)
"#;
        let oom_pkg = build_rplugin_bytes(oom_manifest, &wat::parse_str(oom_wat).unwrap(), &[]).unwrap();
        mgr.install_from_bytes(&oom_pkg, true, true).await.unwrap();
        mgr.process_interleaved_f64(&mut samples, 2, 44_100).unwrap();
        assert!(mgr.active_stages().is_empty());
        let oom_info = mgr.get_plugin_info("org.evil.memory-bomb").unwrap();
        assert!(!oom_info.enabled);
        assert!(oom_info.last_error.as_deref().unwrap_or("").contains("42"));
    }

    #[tokio::test]
    async fn test_music_source_plugin_sync_and_stream_with_secret_redaction() {
        let (mgr, _dir) = test_manager().await;

        // A real WASM music_source plugin returning test_connection, list_catalog, search, resolve_stream
        let manifest = r#"
id = "org.example.mock-lossless"
name = "Mock Lossless Service"
version = "1.0.0"
api_version = 1
author = "Third-Party Dev"
description = "Demonstrates a sandboxed lossless streaming source plugin"
capabilities = ["music_source"]
affects_bit_perfect = false

[permissions]
allowed_hosts = ["api.example.invalid"]
allow_lan = false
kv_storage = true

[[settings]]
key = "api_token"
label = "API Token"
kind = "secret"
"#;
        let resp_json = serde_json::json!({
            "ok": true,
            "message": "Authenticated with Mock Lossless",
            "account": "audiophile@example.org",
            "tracks": [{
                "external_id": "trk-99",
                "title": "Blue in Green (24/96)",
                "artist": "Miles Davis",
                "album": "Kind of Blue",
                "track_number": 3,
                "duration_ms": 337000,
                "codec": "flac",
                "sample_rate": 96000,
                "bit_depth": 24,
                "channels": 2
            }],
            "next_cursor": null,
            "inline_base64": "ZkxhQw=="
        })
        .to_string();
        let resp_len = resp_json.len();
        let escaped = resp_json.replace('\\', "\\\\").replace('"', "\\\"");
        let wat = format!(
            r#"
(module
  (memory (export "memory") 2)
  (data (i32.const 4096) "{escaped}")
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_source_call") (param i32 i32) (result i64)
    ;; Return packed (4096 << 32) | {resp_len}
    (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {resp_len}))
  )
)
"#
        );
        let pkg = build_rplugin_bytes(manifest, &wat::parse_str(&wat).unwrap(), &[]).unwrap();

        // Notice: non-bit-perfect-blocking source plugin installs & enables cleanly even while Bit-Perfect Mode is ON
        let info = mgr.install_from_bytes(&pkg, true, false).await.unwrap();
        assert!(info.enabled);
        assert!(!info.affects_bit_perfect);
        assert!(mgr.is_strict_bit_perfect_mode());

        // Set secret token and verify it is never returned in PluginInfo
        let mut settings = serde_json::Map::new();
        settings.insert("api_token".into(), json!("super-secret-oauth-token"));
        let updated = mgr
            .update_settings(
                &info.id,
                UpdatePluginSettingsRequest {
                    settings,
                    priority: None,
                },
            )
            .await
            .unwrap();
        assert!(!updated.settings.contains_key("api_token"));
        assert_eq!(updated.configured_secrets, vec!["api_token".to_string()]);

        // Test connection, search, catalog sync, and inline stream resolution
        let test_res = mgr.test_source(&info.id).await.unwrap();
        assert!(test_res.ok);
        assert_eq!(test_res.account.as_deref(), Some("audiophile@example.org"));

        let search_res = mgr.search_source(&info.id, "Blue", 10).await.unwrap();
        assert_eq!(search_res.tracks.len(), 1);
        assert_eq!(search_res.tracks[0].sample_rate, 96_000);

        let sync_res = mgr.sync_source(&info.id).await.unwrap();
        assert_eq!(sync_res.synced_tracks, 1);

        // Bit-Perfect Mode restore must not disable pure music_source plugins
        let bp = mgr.set_bit_perfect_mode(true).await.unwrap();
        assert!(bp.disabled_plugin_ids.is_empty());
        assert!(mgr.get_plugin_info(&info.id).unwrap().enabled);
    }

    #[tokio::test]
    async fn test_renderer_protocol_plugin_discovery_and_transport() {
        let (mgr, _dir) = test_manager().await;
        let manifest = r#"
id = "org.example.custom-streamer"
name = "Custom LAN Streamer"
version = "1.0.0"
api_version = 1
author = "Third-Party Dev"
description = "Adds a custom LAN lossless speaker protocol"
capabilities = ["renderer_protocol"]
affects_bit_perfect = false

[permissions]
allow_lan = true
"#;
        let resp_json = serde_json::json!({
            "ok": true,
            "status": "playing",
            "position_ms": 12345,
            "duration_ms": 240000,
            "hardware_volume": 72,
            "muted": false,
            "track_finished": false,
            "devices": [{
                "id": "studio-dac-1",
                "name": "Living Room Custom DAC",
                "address": "http://192.168.1.99:9000",
                "manufacturer": "CustomAudio",
                "model": "Ref-1"
            }]
        })
        .to_string();
        let resp_len = resp_json.len();
        let escaped = resp_json.replace('\\', "\\\\").replace('"', "\\\"");
        let wat = format!(
            r#"
(module
  (memory (export "memory") 2)
  (data (i32.const 4096) "{escaped}")
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_renderer_call") (param i32 i32) (result i64)
    (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {resp_len}))
  )
)
"#
        );
        let pkg = build_rplugin_bytes(manifest, &wat::parse_str(&wat).unwrap(), &[]).unwrap();
        mgr.install_from_bytes(&pkg, true, false).await.unwrap();

        let discovered = mgr
            .discover_renderer_devices("org.example.custom-streamer")
            .await
            .unwrap();
        assert_eq!(discovered.len(), 1);
        let (dev, renderer) = &discovered[0];
        assert_eq!(dev.name, "Living Room Custom DAC");
        assert_eq!(dev.renderer_kind, resonance_core::RendererKind::Plugin);

        let snap = renderer.poll_state().await.unwrap();
        assert_eq!(snap.status, resonance_core::PlaybackStatus::Playing);
        assert_eq!(snap.position_ms, 12345);
        assert_eq!(snap.hardware_volume, Some(72));
    }

    #[tokio::test]
    async fn test_per_zone_independent_dsp_chains_and_multiple_instances() {
        let (mgr, _dir) = test_manager().await;
        let sw_bytes = software_volume_rplugin().unwrap();
        mgr.install_from_bytes(&sw_bytes, false, false).await.unwrap();

        let zone_a = mgr.zone_pipeline("zone-headphones");
        let zone_b = mgr.zone_pipeline("zone-living-room");
        assert!(zone_a.active_stages().is_empty());
        assert!(zone_b.active_stages().is_empty());

        // Add TWO independent instances of Software Volume to Zone A (each 50% -> 0.25 * 0.25 = 0.0625)
        let mut s1 = serde_json::Map::new();
        s1.insert("volume".into(), json!(50));
        let st1 = mgr
            .add_zone_dsp_instance(
                "zone-headphones",
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: "org.resonance.dsp.software-volume".into(),
                    label: Some("Headroom Trim".into()),
                    enabled: true,
                    settings: s1.clone(),
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();
        assert!(!st1.bit_perfect_mode);
        assert!(!st1.signal_path_bit_perfect);
        assert_eq!(st1.instances.len(), 1);
        let id1 = st1.instances[0].instance_id.clone();

        let st2 = mgr
            .add_zone_dsp_instance(
                "zone-headphones",
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: "org.resonance.dsp.software-volume".into(),
                    label: Some("Master Level".into()),
                    enabled: true,
                    settings: s1,
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(st2.instances.len(), 2);
        let id2 = st2.instances[1].instance_id.clone();

        // Zone A has 2 active stages, while Zone B remains bit-perfect
        assert_eq!(zone_a.active_stages().len(), 2);
        assert!(zone_b.active_stages().is_empty());

        let input = vec![0.8_f64, -0.8_f64, 0.4_f64, -0.4_f64];
        let mut out_a = Vec::new();
        let mut out_b = Vec::new();
        zone_a
            .process_or_transform_f64(&input, 2, 48_000, &mut out_a)
            .unwrap();
        zone_b
            .process_or_transform_f64(&input, 2, 48_000, &mut out_b)
            .unwrap();

        // Zone A: 0.8 * 0.25 * 0.25 = 0.05
        assert!((out_a[0] - 0.05).abs() < 1e-6, "got {}", out_a[0]);
        // Zone B: completely untouched bit-perfect
        assert_eq!(out_b, input);

        // Reorder instances in Zone A
        let reordered = mgr
            .reorder_zone_dsp_instances(
                "zone-headphones",
                resonance_core::ReorderZoneDspRequest {
                    instance_ids: vec![id2.clone(), id1.clone()],
                },
            )
            .await
            .unwrap();
        assert_eq!(reordered.instances[0].instance_id, id2);
        assert_eq!(reordered.instances[1].instance_id, id1);

        // A/B disable one instance -> only one 0.25 gain remains (0.8 * 0.25 = 0.2)
        mgr.update_zone_dsp_instance(
            "zone-headphones",
            &id1,
            resonance_core::UpdateZoneDspInstanceRequest {
                enabled: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        zone_a
            .process_or_transform_f64(&input, 2, 48_000, &mut out_a)
            .unwrap();
        assert!((out_a[0] - 0.2).abs() < 1e-6, "got {}", out_a[0]);

        // Per-zone Bit-Perfect Mode bypasses Zone A without touching other zones
        let bp_a = mgr
            .set_zone_bit_perfect_mode("zone-headphones", true)
            .await
            .unwrap();
        assert!(bp_a.bit_perfect_mode);
        assert!(bp_a.signal_path_bit_perfect);
        assert!(zone_a.active_stages().is_empty());
    }

    #[tokio::test]
    async fn test_abi_v1_upsampler_2x_sample_rate_conversion() {
        let (mgr, _dir) = test_manager().await;
        let up_bytes = upsampler_rplugin().unwrap();
        mgr.install_from_bytes(&up_bytes, false, false).await.unwrap();

        mgr.add_zone_dsp_instance(
            "zone-dac",
            resonance_core::AddZoneDspInstanceRequest {
                plugin_id: "org.resonance.dsp.upsampler".into(),
                label: Some("2x Linear-Phase SRC".into()),
                enabled: true,
                settings: serde_json::Map::new(),
                allow_non_bit_perfect: true,
            },
        )
        .await
        .unwrap();

        let pipe = mgr.zone_pipeline("zone-dac");
        let out_fmt = pipe.negotiate_output_format(44_100, 2, 24).unwrap();
        assert_eq!(out_fmt.sample_rate, 88_200);
        assert_eq!(out_fmt.channels, 2);
        assert_eq!(out_fmt.bit_depth, 24);

        pipe.prepare_stream(44_100, 2, 24).unwrap();
        pipe.reset();

        // Feed 32 frames of constant DC = 0.5 on L, -0.5 on R
        let mut input = Vec::with_capacity(64);
        for _ in 0..32 {
            input.push(0.5_f64);
            input.push(-0.5_f64);
        }
        let mut output = Vec::new();
        let (out_ch, out_sr) = pipe
            .process_or_transform_f64(&input, 2, 44_100, &mut output)
            .unwrap();
        assert_eq!(out_ch, 2);
        assert_eq!(out_sr, 88_200);
        assert_eq!(output.len(), 128, "expected 64 stereo frames (128 samples)");

        // After 3-frame filter warmup, DC level must converge to exact unity 0.5 / -0.5
        let last_l = output[output.len() - 2];
        let last_r = output[output.len() - 1];
        assert!((last_l - 0.5).abs() < 1e-6, "expected 0.5, got {last_l}");
        assert!((last_r + 0.5).abs() < 1e-6, "expected -0.5, got {last_r}");

        // Live telemetry must report real-time speed > 0
        let tel = pipe.telemetry().expect("expected DSP telemetry");
        assert!(tel.processing_speed_x > 0.0);
        assert_eq!(tel.clipped_samples, 0);
    }

    #[tokio::test]
    async fn test_abi_v1_convolution_wav_ir_blob_and_host_fft() {
        let (mgr, _dir) = test_manager().await;
        let conv_bytes = convolution_rplugin().unwrap();
        mgr.install_from_bytes(&conv_bytes, false, false).await.unwrap();

        let status = mgr
            .add_zone_dsp_instance(
                "zone-room",
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: "org.resonance.dsp.convolution".into(),
                    label: Some("Living Room Dirac IR".into()),
                    enabled: true,
                    settings: serde_json::Map::new(),
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();
        let inst_id = status.instances[0].instance_id.clone();

        // Build a synthetic mono 16-bit PCM WAV impulse response: [0.0, 0.0, 0.5, 0.0, 0.25]
        let ir_samples: [i16; 5] = [0, 0, 16_384, 0, 8_192];
        let data_bytes: Vec<u8> = ir_samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36u32 + data_bytes.len() as u32).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(data_bytes.len() as u32).to_le_bytes());
        wav.extend_from_slice(&data_bytes);

        let blob_info = mgr
            .upload_zone_dsp_blob(
                "zone-room",
                &inst_id,
                "ir_file",
                resonance_core::UploadPluginBlobRequest {
                    filename: "room_48k.wav".into(),
                    data_base64: base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &wav,
                    ),
                },
            )
            .await
            .unwrap();
        assert_eq!(blob_info.filename, "room_48k.wav");
        assert_eq!(blob_info.byte_len, wav.len());

        let pipe = mgr.zone_pipeline("zone-room");
        pipe.prepare_stream(48_000, 2, 24).unwrap();
        pipe.reset();

        // Feed unit impulse split across TWO tiny 3-frame packets to test overlap-add tail
        let pkt1 = vec![1.0, -1.0, 0.0, 0.0, 0.0, 0.0]; // frames 0, 1, 2
        let pkt2 = vec![0.0, 0.0, 0.0, 0.0, 0.0, 0.0]; // frames 3, 4, 5
        let mut out1 = Vec::new();
        let mut out2 = Vec::new();
        pipe.process_or_transform_f64(&pkt1, 2, 48_000, &mut out1)
            .unwrap();
        pipe.process_or_transform_f64(&pkt2, 2, 48_000, &mut out2)
            .unwrap();

        // Frame 0 & 1 == 0.0; Frame 2 == 0.5 / -0.5; Frame 3 == 0.0; Frame 4 == 0.25 / -0.25
        assert!(out1[0].abs() < 1e-6);
        assert!(out1[2].abs() < 1e-6);
        assert!((out1[4] - 0.5).abs() < 1e-5, "frame 2 L={}", out1[4]);
        assert!((out1[5] + 0.5).abs() < 1e-5, "frame 2 R={}", out1[5]);
        assert!(out2[0].abs() < 1e-6);
        assert!((out2[2] - 0.25).abs() < 1e-5, "frame 4 L (overlap-add tail)={}", out2[2]);
        assert!((out2[3] + 0.25).abs() < 1e-5, "frame 4 R (overlap-add tail)={}", out2[3]);

        // Verify clipping telemetry tracking
        pipe.record_quantize_stats(3, 1.25);
        let tel = pipe.telemetry().unwrap();
        assert_eq!(tel.clipped_samples, 3);
        assert!(tel.peak_dbfs > 0.0);
    }

    #[tokio::test]
    async fn test_abi_v1_channel_count_transform_stereo_to_mono() {
        let (mgr, _dir) = test_manager().await;
        let manifest = r#"
id = "org.example.mono-matrix"
name = "Stereo to Mono Matrix"
version = "1.0.0"
api_version = 1
author = "Tester"
description = "Downmixes stereo to mono using variable channel count"
capabilities = ["audio_dsp"]
"#;
        let wat = r#"
(module
  (memory (export "memory") 2)
  (data (i32.const 0) "{\"channels\":1}")
  (global $heap (mut i32) (i32.const 4096))
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param $len i32) (result i32)
    (local $p i32)
    (local.set $p (global.get $heap))
    (global.set $heap (i32.add (local.get $p) (local.get $len)))
    (local.get $p)
  )
  (func (export "res_dsp_negotiate_output") (param i32 i32 i32 i32 i32) (result i32)
    (local $i i32)
    (local.set $i (i32.const 0))
    (block $d
      (loop $l
        (br_if $d (i32.ge_u (local.get $i) (i32.const 14)))
        (i32.store8 (i32.add (local.get 3) (local.get $i)) (i32.load8_u (local.get $i)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $l)
      )
    )
    (i32.const 14)
  )
  (func (export "res_dsp_transform_f64")
    (param $in i32) (param $frames i32) (param $ch i32) (param $rate i32) (param $out i32) (param $cap i32)
    (result i32)
    (local $i i32) (local $l f64) (local $r f64)
    (local.set $i (i32.const 0))
    (block $d
      (loop $l
        (br_if $d (i32.ge_s (local.get $i) (local.get $frames)))
        (local.set $l (f64.load (i32.add (local.get $in) (i32.shl (local.get $i) (i32.const 4)))))
        (local.set $r (f64.load (i32.add (local.get $in) (i32.add (i32.shl (local.get $i) (i32.const 4)) (i32.const 8)))))
        (f64.store (i32.add (local.get $out) (i32.shl (local.get $i) (i32.const 3)))
          (f64.mul (f64.const 0.5) (f64.add (local.get $l) (local.get $r))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $l)
      )
    )
    (local.get $frames)
  )
)
"#;
        let pkg = build_rplugin_bytes(manifest, &wat::parse_str(wat).unwrap(), &[]).unwrap();
        mgr.install_from_bytes(&pkg, false, false).await.unwrap();
        mgr.add_zone_dsp_instance(
            "zone-kitchen",
            resonance_core::AddZoneDspInstanceRequest {
                plugin_id: "org.example.mono-matrix".into(),
                label: Some("Kitchen Mono Sum".into()),
                enabled: true,
                settings: serde_json::Map::new(),
                allow_non_bit_perfect: true,
            },
        )
        .await
        .unwrap();

        let pipe = mgr.zone_pipeline("zone-kitchen");
        let fmt = pipe.negotiate_output_format(48_000, 2, 24).unwrap();
        assert_eq!(fmt.channels, 1);
        assert_eq!(fmt.sample_rate, 48_000);

        let stereo = vec![0.8_f64, 0.2_f64, -0.6_f64, 0.2_f64];
        let mut mono = Vec::new();
        let (out_ch, out_sr) = pipe
            .process_or_transform_f64(&stereo, 2, 48_000, &mut mono)
            .unwrap();
        assert_eq!(out_ch, 1);
        assert_eq!(out_sr, 48_000);
        assert_eq!(mono.len(), 2);
        assert!((mono[0] - 0.5).abs() < 1e-9);
        assert!((mono[1] + 0.2).abs() < 1e-9);
    }

    #[tokio::test]
    async fn test_abi_v1_parametric_eq_dsp_curves_auto_headroom_and_autoeq_import() {
        let (mgr, _dir) = test_manager().await;
        let pkg = parametric_eq_rplugin().unwrap();
        let info = mgr.install_from_bytes(&pkg, false, false).await.unwrap();
        assert_eq!(info.id, "org.resonance.dsp.parametric-eq");
        assert!(info.ui.is_some(), "parametric EQ must expose declarative [ui] schema");
        let ui = info.ui.as_ref().unwrap();
        assert!(
            ui.elements
                .iter()
                .any(|e| matches!(e, resonance_core::PluginUiElement::CurvePlot { .. }))
        );
        assert!(
            ui.elements
                .iter()
                .any(|e| matches!(e, resonance_core::PluginUiElement::Table { rows, .. } if rows.len() == 10))
        );

        // Attach to a zone with +6 dB peaking boost at 1000 Hz on Band 6
        let mut init_settings = serde_json::Map::new();
        init_settings.insert("b6_freq".into(), json!(1000.0));
        init_settings.insert("b6_gain".into(), json!(6.0));
        init_settings.insert("b6_q".into(), json!(1.41));

        let status = mgr
            .add_zone_dsp_instance(
                "zone-headphones",
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: info.id.clone(),
                    label: Some("HD 650 Parametric EQ".into()),
                    enabled: true,
                    settings: init_settings,
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();
        let inst_id = status.instances[0].instance_id.clone();

        // Evaluate curves via res_ui_evaluate
        let eval = mgr
            .evaluate_zone_dsp_ui(
                "zone-headphones",
                &inst_id,
                resonance_core::PluginUiEvaluateRequest {
                    settings: None,
                    sample_rate: Some(48_000),
                },
            )
            .await
            .unwrap();
        assert_eq!(eval.plots.len(), 1);
        let plot = &eval.plots[0];
        assert_eq!(plot.plot_id, "eq_response");
        assert_eq!(plot.handles.len(), 10);
        assert!((plot.handles[5].x - 1000.0).abs() < 1.0);
        assert!((plot.handles[5].y - 6.0).abs() < 0.05);
        let combined = plot
            .curves
            .iter()
            .find(|c| c.id == "combined")
            .expect("combined curve present");
        assert_eq!(combined.points.len(), 128);
        // Find point nearest 1000 Hz -> must be close to +6.0 dB
        let near_1k = combined
            .points
            .iter()
            .min_by(|a, b| (a[0] - 1000.0).abs().partial_cmp(&(b[0] - 1000.0).abs()).unwrap())
            .unwrap();
        assert!(
            (near_1k[1] - 6.0).abs() < 0.25,
            "combined curve at ~1 kHz should be ~+6 dB, got {:?}",
            near_1k
        );

        // Verify real-time WASM 64-bit biquad audio processing boosts 1 kHz sine by ~2x (+6 dB)
        //    while leaving 80 Hz sine near unity (1.0x)
        let pipe = mgr.zone_pipeline("zone-headphones");
        pipe.prepare_stream(48_000, 2, 24).unwrap();
        let frames = 2048usize;
        let mut buf_1k = vec![0.0_f64; frames * 2];
        let mut buf_80 = vec![0.0_f64; frames * 2];
        for i in 0..frames {
            let s1k = 0.25 * (2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 48_000.0).sin();
            let s80 = 0.25 * (2.0 * std::f64::consts::PI * 80.0 * (i as f64) / 48_000.0).sin();
            buf_1k[i * 2] = s1k;
            buf_1k[i * 2 + 1] = s1k;
            buf_80[i * 2] = s80;
            buf_80[i * 2 + 1] = s80;
        }
        pipe.process_interleaved_f64(&mut buf_1k, 2, 48_000).unwrap();
        let peak_1k = buf_1k[frames..]
            .iter()
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            (peak_1k - 0.5).abs() < 0.04,
            "+6 dB at 1 kHz should boost 0.25 amplitude to ~0.50, got {peak_1k}"
        );

        pipe.reset();
        pipe.process_interleaved_f64(&mut buf_80, 2, 48_000).unwrap();
        let peak_80 = buf_80[frames..]
            .iter()
            .fold(0.0_f64, |acc, &v| acc.max(v.abs()));
        assert!(
            (peak_80 - 0.25).abs() < 0.03,
            "80 Hz should stay near 0.25 amplitude, got {peak_80}"
        );

        // Action: auto_headroom -> sets preamp_db to ~ -6.0 dB
        let ah = mgr
            .execute_zone_dsp_ui_action(
                "zone-headphones",
                &inst_id,
                resonance_core::PluginUiActionRequest {
                    action_id: "auto_headroom".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(ah.ok);
        let pre = ah.updated_settings["preamp_db"].as_f64().unwrap();
        assert!(
            (pre + 6.0).abs() <= 0.15,
            "auto_headroom should set preamp near -6.0 dB, got {pre}"
        );

        // Action: import_autoeq -> parses real AutoEQ / REW preset lines
        let autoeq_preset = "\
Preamp: -5.4 dB
Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70
Filter 2: ON PK Fc 240 Hz Gain -2.3 dB Q 1.20
Filter 3: ON HSC Fc 8000 Hz Gain 2.0 dB Q 0.71
Filter 4: OFF PK Fc 1000 Hz Gain 3.0 dB Q 2.00";
        let imp = mgr
            .execute_zone_dsp_ui_action(
                "zone-headphones",
                &inst_id,
                resonance_core::PluginUiActionRequest {
                    action_id: "import_autoeq".into(),
                    input_text: Some(autoeq_preset.into()),
                },
            )
            .await
            .unwrap();
        assert!(imp.ok, "import_autoeq failed: {}", imp.message);
        assert!((imp.updated_settings["preamp_db"].as_f64().unwrap() + 5.4).abs() < 0.05);
        assert_eq!(imp.updated_settings["b1_type"].as_str(), Some("low_shelf"));
        assert!((imp.updated_settings["b1_freq"].as_f64().unwrap() - 105.0).abs() < 0.1);
        assert!((imp.updated_settings["b1_gain"].as_f64().unwrap() - 5.5).abs() < 0.05);
        assert!((imp.updated_settings["b2_gain"].as_f64().unwrap() + 2.3).abs() < 0.05);
        assert_eq!(imp.updated_settings["b3_type"].as_str(), Some("high_shelf"));
        assert_eq!(imp.updated_settings["b4_enabled"].as_bool(), Some(false));

        // Action: flatten -> resets preamp and all band gains back to 0.0 dB
        let flat = mgr
            .execute_zone_dsp_ui_action(
                "zone-headphones",
                &inst_id,
                resonance_core::PluginUiActionRequest {
                    action_id: "flatten".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(flat.ok);
        assert_eq!(flat.updated_settings["preamp_db"].as_f64(), Some(0.0));
        assert_eq!(flat.updated_settings["b1_gain"].as_f64(), Some(0.0));
        assert_eq!(flat.updated_settings["b6_gain"].as_f64(), Some(0.0));
    }

    #[test]
    fn test_all_standalone_plugin_directories_pack_cleanly() {
        let workspace_plugins_dir =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../plugins");
        let tmp = tempdir().unwrap();

        assert!(
            REFERENCE_PLUGIN_CATALOG.len() >= 12,
            "expected 3 Music Source + 3 Output Protocol + 6 DSP official plugins"
        );

        for spec in REFERENCE_PLUGIN_CATALOG {
            let src_dir = workspace_plugins_dir.join(spec.dir);
            assert!(
                src_dir.join("manifest.toml").is_file(),
                "missing manifest.toml in {}",
                src_dir.display()
            );
            assert!(
                src_dir.join("plugin.wasm").is_file() || src_dir.join("plugin.wat").is_file(),
                "missing plugin.wasm or plugin.wat in {}",
                src_dir.display()
            );
            let out_path = tmp.path().join(spec.filename);
            let packed = pack_plugin_directory(&src_dir, &out_path)
                .unwrap_or_else(|e| panic!("failed packing {}: {e}", src_dir.display()));
            assert_eq!(packed.manifest.id, spec.id);
            assert!(out_path.is_file());
            let reparsed = parse_rplugin_file(&out_path).unwrap();
            assert_eq!(reparsed.digest_blake3, packed.digest_blake3);
        }
    }

    #[tokio::test]
    async fn test_jellyfin_plugin_password_quick_connect_sync_and_bit_perfect_stream() {
        use axum::{
            Json, Router,
            extract::{Path, Query},
            http::{HeaderMap, StatusCode},
            routing::{get, post},
        };
        use std::collections::HashMap;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let sample_flac_bytes: Arc<Vec<u8>> = Arc::new(
            [b"fLaC".as_slice(), &[0x80, 0x00, 0x00, 0x22, 0x10, 0x00, 0xDE, 0xAD, 0xBE, 0xEF]]
                .concat(),
        );
        let static_true_seen = Arc::new(AtomicBool::new(false));
        let flac_for_route = Arc::clone(&sample_flac_bytes);
        let static_flag = Arc::clone(&static_true_seen);

        let app = Router::new()
            .route(
                "/Users/AuthenticateByName",
                post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert!(auth.starts_with("MediaBrowser "), "missing MediaBrowser auth header");
                    if body["Username"] == "audiophile" && body["Pw"] == "supersecret" {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "AccessToken": "jf-pw-token-123",
                                "User": { "Id": "user-42", "Name": "Audiophile" }
                            })),
                        )
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({ "error": "bad credentials" })))
                    }
                }),
            )
            .route(
                "/QuickConnect/Initiate",
                post(|| async {
                    Json(json!({
                        "Secret": "qc-secret-xyz",
                        "Code": "482913"
                    }))
                }),
            )
            .route(
                "/Users/AuthenticateWithQuickConnect",
                post(|Json(body): Json<serde_json::Value>| async move {
                    if body["Secret"] == "qc-secret-xyz" {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "AccessToken": "jf-qc-token-999",
                                "User": { "Id": "user-42", "Name": "QuickConnect User" }
                            })),
                        )
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }),
            )
            .route(
                "/System/Info/Public",
                get(|| async {
                    Json(json!({
                        "ServerName": "Studio Jellyfin",
                        "Version": "10.10.3"
                    }))
                }),
            )
            .route(
                "/Users/{user_id}/Items",
                get(|Path(_user_id): Path<String>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>| async move {
                    let token = headers
                        .get("x-emby-token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    assert!(
                        token == "jf-pw-token-123" || token == "jf-qc-token-999",
                        "unexpected token: {token}"
                    );
                    let search_term = q.get("SearchTerm").map(|s| s.to_lowercase());
                    let mut items = vec![
                        json!({
                            "Id": "track-flac-1",
                            "Name": "So What",
                            "Album": "Kind of Blue",
                            "AlbumId": "album-kob",
                            "AlbumArtist": "Miles Davis",
                            "Artists": ["Miles Davis"],
                            "IndexNumber": 1,
                            "ParentIndexNumber": 1,
                            "ProductionYear": 1959,
                            "RunTimeTicks": 5_620_000_000_i64,
                            "Genres": ["Jazz"],
                            "MediaSources": [{
                                "Container": "flac",
                                "Size": 185_000_000_u64,
                                "Bitrate": 2_800_000,
                                "MediaStreams": [{
                                    "Type": "Audio",
                                    "Codec": "flac",
                                    "SampleRate": 96_000,
                                    "BitDepth": 24,
                                    "Channels": 2
                                }]
                            }]
                        }),
                        json!({
                            "Id": "track-mp3-2",
                            "Name": "Compressed Demo",
                            "Album": "Lossy Test",
                            "AlbumArtist": "Demo",
                            "Artists": ["Demo"],
                            "RunTimeTicks": 1_800_000_000_i64,
                            "MediaSources": [{
                                "Container": "mp3",
                                "MediaStreams": [{
                                    "Type": "Audio",
                                    "Codec": "mp3",
                                    "SampleRate": 44_100,
                                    "Channels": 2
                                }]
                            }]
                        }),
                    ];
                    if let Some(term) = search_term {
                        items.retain(|it| {
                            it["Name"]
                                .as_str()
                                .unwrap_or("")
                                .to_lowercase()
                                .contains(&term)
                        });
                    }
                    let total = items.len();
                    Json(json!({ "Items": items, "TotalRecordCount": total }))
                }),
            )
            .route(
                "/Audio/{item_id}/stream",
                get(move |Path(item_id): Path<String>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let flac = Arc::clone(&flac_for_route);
                    let flag = Arc::clone(&static_flag);
                    async move {
                        assert_eq!(item_id, "track-flac-1");
                        assert_eq!(
                            q.get("static").map(String::as_str),
                            Some("true"),
                            "Jellyfin stream MUST request static=true for bit-perfect unmodified file!"
                        );
                        assert!(headers.get("x-emby-token").is_some());
                        flag.store(true, Ordering::SeqCst);
                        (StatusCode::OK, (*flac).clone())
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let base_url = format!("http://{addr}");

        let (mgr, _dir) = test_manager().await;
        let pkg_bytes = jellyfin_rplugin().unwrap();
        let info = mgr.install_from_bytes(&pkg_bytes, true, false).await.unwrap();
        assert_eq!(info.id, "org.resonance.source.jellyfin");
        assert!(!info.affects_bit_perfect);
        assert!(info.enabled);
        assert!(mgr.is_strict_bit_perfect_mode());

        // Configure server_url + credentials
        let mut settings = serde_json::Map::new();
        settings.insert("server_url".into(), json!(base_url));
        settings.insert("username".into(), json!("audiophile"));
        settings.insert("password".into(), json!("supersecret"));
        settings.insert("lossless_only".into(), json!(true));
        mgr.update_settings(
            &info.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

        // Password sign-in via UI action
        let sign_in = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "sign_in".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(sign_in.ok, "sign_in failed: {}", sign_in.message);
        assert!(sign_in.message.contains("Audiophile"));

        // Quick Connect passwordless flow (Initiate -> Complete)
        let qc_start = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "quick_connect_start".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(qc_start.ok, "quick_connect_start failed: {}", qc_start.message);
        assert!(qc_start.message.contains("482913"));

        let qc_done = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "quick_connect_complete".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(qc_done.ok, "quick_connect_complete failed: {}", qc_done.message);
        assert!(qc_done.message.contains("QuickConnect User"));

        // Test source connectivity
        let test_res = mgr.test_source(&info.id).await.unwrap();
        assert!(test_res.ok);
        assert!(
            test_res.message.contains("Studio Jellyfin"),
            "unexpected test msg: {:?}",
            test_res
        );

        // Sync catalog (lossless_only=true must keep FLAC 24/96 and filter out MP3)
        let sync_res = mgr.sync_source(&info.id).await.unwrap();
        assert_eq!(sync_res.synced_tracks, 1, "expected only 1 lossless track");

        // Search source
        let found = mgr.search_source(&info.id, "So What", 10).await.unwrap();
        assert_eq!(found.tracks.len(), 1);
        assert_eq!(found.tracks[0].title, "So What");
        assert_eq!(found.tracks[0].sample_rate, 96_000);
        assert_eq!(found.tracks[0].bit_depth, 24);
        assert_eq!(found.tracks[0].codec, resonance_core::AudioCodec::Flac);

        // Stream track bytes directly from Jellyfin -> guaranteed bit-exact static=true
        let track = make_plugin_track(
            format!("plugin://{}/track-flac-1", info.id),
            resonance_core::AudioCodec::Flac,
        );
        let (streamed, _hint) = mgr.fetch_plugin_track_bytes(&track).await.unwrap();
        assert!(static_true_seen.load(Ordering::SeqCst));
        assert_eq!(streamed, *sample_flac_bytes);

        srv_handle.abort();
    }

    fn make_plugin_track(file_path: String, codec: resonance_core::AudioCodec) -> resonance_core::Track {
        resonance_core::Track {
            id: "test-track".into(),
            album_id: Some("a1".into()),
            album_title: Some("Test Album".into()),
            artist_id: Some("ar1".into()),
            artist_name: Some("Test Artist".into()),
            title: "Test Track".into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 240_000,
            composer: None,
            genre: None,
            year: Some(2024),
            codec,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
            file_path,
            file_size_bytes: 0,
            artwork_id: None,
            created_at: 0,
        }
    }

    #[tokio::test]
    async fn test_emby_plugin_auth_path_normalization_sync_and_static_stream() {
        use axum::{
            Json, Router,
            extract::{Path, Query},
            http::{HeaderMap, StatusCode},
            routing::{get, post},
        };
        use std::collections::HashMap;
        use std::sync::Arc;

        let sample_alac_bytes: Arc<Vec<u8>> = Arc::new(b"ftypM4A_BIT_EXACT_ALAC_PAYLOAD".to_vec());
        let alac_for_route = Arc::clone(&sample_alac_bytes);

        let app = Router::new()
            .route(
                "/emby/Users/AuthenticateByName",
                post(|Json(body): Json<serde_json::Value>| async move {
                    if body["Username"] == "listener" && body["Pw"] == "emby-pass" {
                        (
                            StatusCode::OK,
                            Json(json!({
                                "AccessToken": "emby-tok-777",
                                "User": { "Id": "emby-u1", "Name": "Listener" }
                            })),
                        )
                    } else {
                        (StatusCode::UNAUTHORIZED, Json(json!({})))
                    }
                }),
            )
            .route(
                "/emby/System/Info/Public",
                get(|| async {
                    Json(json!({
                        "ServerName": "Home Emby",
                        "Version": "4.8.10"
                    }))
                }),
            )
            .route(
                "/emby/Users/{user_id}/Items",
                get(|Path(_user_id): Path<String>, headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("x-emby-token").and_then(|v| v.to_str().ok()),
                        Some("emby-tok-777")
                    );
                    Json(json!({
                        "TotalRecordCount": 1,
                        "Items": [{
                            "Id": "emby-track-1",
                            "Name": "Blue in Green",
                            "Album": "Kind of Blue",
                            "AlbumArtist": "Miles Davis",
                            "Artists": ["Miles Davis"],
                            "IndexNumber": 3,
                            "ParentIndexNumber": 1,
                            "ProductionYear": 1959,
                            "RunTimeTicks": 3_370_000_000_i64,
                            "MediaSources": [{
                                "Container": "m4a",
                                "Size": 42_000_000_u64,
                                "MediaStreams": [{
                                    "Type": "Audio",
                                    "Codec": "alac",
                                    "SampleRate": 44_100,
                                    "BitDepth": 16,
                                    "Channels": 2
                                }]
                            }]
                        }]
                    }))
                }),
            )
            .route(
                "/emby/Audio/{item_id}/stream",
                get(move |Path(item_id): Path<String>, headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let bytes = Arc::clone(&alac_for_route);
                    async move {
                        assert_eq!(item_id, "emby-track-1");
                        assert_eq!(q.get("static").map(String::as_str), Some("true"));
                        assert_eq!(
                            headers.get("x-emby-token").and_then(|v| v.to_str().ok()),
                            Some("emby-tok-777")
                        );
                        (StatusCode::OK, (*bytes).clone())
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        // Intentionally omit `/emby` suffix to verify automatic Emby path normalization
        let base_url = format!("http://{addr}");

        let (mgr, _dir) = test_manager().await;
        let pkg_bytes = emby_rplugin().unwrap();
        let info = mgr.install_from_bytes(&pkg_bytes, true, false).await.unwrap();
        assert_eq!(info.id, "org.resonance.source.emby");
        assert!(!info.affects_bit_perfect);

        let mut settings = serde_json::Map::new();
        settings.insert("server_url".into(), json!(base_url));
        settings.insert("username".into(), json!("listener"));
        settings.insert("password".into(), json!("emby-pass"));
        mgr.update_settings(
            &info.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

        let sign_in = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "sign_in".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(sign_in.ok, "emby sign_in failed: {}", sign_in.message);

        let test_res = mgr.test_source(&info.id).await.unwrap();
        assert!(test_res.ok);
        assert!(
            test_res.message.contains("Home Emby"),
            "unexpected test msg: {:?}",
            test_res
        );

        let sync_res = mgr.sync_source(&info.id).await.unwrap();
        assert_eq!(sync_res.synced_tracks, 1);

        let track = make_plugin_track(
            format!("plugin://{}/emby-track-1", info.id),
            resonance_core::AudioCodec::Alac,
        );
        let (streamed, _hint) = mgr.fetch_plugin_track_bytes(&track).await.unwrap();
        assert_eq!(streamed, *sample_alac_bytes);

        srv_handle.abort();
    }

    #[tokio::test]
    async fn test_plex_plugin_pin_oauth_autodiscovery_sync_and_direct_part_stream() {
        use axum::{
            Json, Router,
            extract::{Path, Query},
            http::{HeaderMap, StatusCode},
            routing::{get, post},
        };
        use std::collections::HashMap;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let sample_flac_bytes: Arc<Vec<u8>> =
            Arc::new(b"fLaC_PLEX_DIRECT_BIT_EXACT_192KHZ_24BIT".to_vec());
        let direct_download_seen = Arc::new(AtomicBool::new(false));
        let flac_for_route = Arc::clone(&sample_flac_bytes);
        let dl_flag = Arc::clone(&direct_download_seen);

        // Mock Plex Media Server (PMS)
        let pms_app = Router::new()
            .route(
                "/",
                get(|headers: HeaderMap| async move {
                    assert_eq!(
                        headers.get("x-plex-token").and_then(|v| v.to_str().ok()),
                        Some("plex-server-tok-abc")
                    );
                    Json(json!({
                        "MediaContainer": {
                            "friendlyName": "Audiophile PMS",
                            "version": "1.41.4.9463"
                        }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    Json(json!({
                        "MediaContainer": {
                            "Directory": [
                                { "key": "1", "type": "movie", "title": "Movies" },
                                { "key": "7", "type": "artist", "title": "Hi-Res Music" }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/{sec}/all",
                get(|Path(sec): Path<String>| async move {
                    assert_eq!(sec, "7");
                    Json(json!({
                        "MediaContainer": {
                            "totalSize": 2,
                            "Metadata": [
                                {
                                    "ratingKey": "5001",
                                    "title": "Aja",
                                    "parentTitle": "Aja (1977)",
                                    "grandparentTitle": "Steely Dan",
                                    "index": 2,
                                    "parentIndex": 1,
                                    "parentYear": 1977,
                                    "duration": 479_000,
                                    "thumb": "/library/metadata/5000/thumb/123",
                                    "Media": [{
                                        "container": "flac",
                                        "audioCodec": "flac",
                                        "audioChannels": 2,
                                        "bitrate": 5200,
                                        "Part": [{
                                            "key": "/library/parts/9001/1700000000/file.flac",
                                            "size": 290_000_000_u64,
                                            "Stream": [{
                                                "streamType": 2,
                                                "codec": "flac",
                                                "samplingRate": 192_000,
                                                "bitDepth": 24,
                                                "channels": 2
                                            }]
                                        }]
                                    }]
                                },
                                {
                                    "ratingKey": "5002",
                                    "title": "Podcast Lossy",
                                    "parentTitle": "Shows",
                                    "grandparentTitle": "Host",
                                    "duration": 120_000,
                                    "Media": [{
                                        "container": "mp3",
                                        "audioCodec": "mp3",
                                        "Part": [{
                                            "key": "/library/parts/9002/1700000000/file.mp3",
                                            "Stream": [{
                                                "streamType": 2,
                                                "codec": "mp3",
                                                "samplingRate": 44_100,
                                                "channels": 2
                                            }]
                                        }]
                                    }]
                                }
                            ]
                        }
                    }))
                }),
            )
            .route(
                "/library/metadata/{rating_key}",
                get(|Path(rating_key): Path<String>| async move {
                    assert_eq!(rating_key, "5001");
                    Json(json!({
                        "MediaContainer": {
                            "Metadata": [{
                                "ratingKey": "5001",
                                "Media": [{
                                    "Part": [{
                                        "key": "/library/parts/9001/1700000000/file.flac"
                                    }]
                                }]
                            }]
                        }
                    }))
                }),
            )
            .route(
                "/library/parts/9001/1700000000/file.flac",
                get(move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let bytes = Arc::clone(&flac_for_route);
                    let flag = Arc::clone(&dl_flag);
                    async move {
                        assert_eq!(
                            q.get("download").map(String::as_str),
                            Some("1"),
                            "Plex stream MUST request direct Part.key with download=1 (no transcoding)!"
                        );
                        assert_eq!(
                            headers.get("x-plex-token").and_then(|v| v.to_str().ok()),
                            Some("plex-server-tok-abc")
                        );
                        flag.store(true, Ordering::SeqCst);
                        (StatusCode::OK, (*bytes).clone())
                    }
                }),
            );

        let pms_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pms_addr = pms_listener.local_addr().unwrap();
        let pms_url = format!("http://{pms_addr}");
        let pms_handle = tokio::spawn(async move {
            let _ = axum::serve(pms_listener, pms_app).await;
        });

        // Mock plex.tv PIN & Resources server
        let pms_url_for_res = pms_url.clone();
        let auth_app = Router::new()
            .route(
                "/api/v2/pins",
                post(|| async {
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "id": 987654,
                            "code": "WXYZ"
                        })),
                    )
                }),
            )
            .route(
                "/api/v2/pins/{pin_id}",
                get(|Path(pin_id): Path<u64>| async move {
                    assert_eq!(pin_id, 987654);
                    Json(json!({
                        "id": 987654,
                        "code": "WXYZ",
                        "authToken": "plex-account-tok-xyz"
                    }))
                }),
            )
            .route(
                "/api/v2/user",
                get(|| async { Json(json!({ "username": "vinyl_lover" })) }),
            )
            .route(
                "/api/v2/resources",
                get(move |headers: HeaderMap| {
                    let uri = pms_url_for_res.clone();
                    async move {
                        assert_eq!(
                            headers.get("x-plex-token").and_then(|v| v.to_str().ok()),
                            Some("plex-account-tok-xyz")
                        );
                        Json(json!([{
                            "name": "Audiophile PMS",
                            "provides": "server",
                            "accessToken": "plex-server-tok-abc",
                            "connections": [
                                { "uri": "https://remote.plex.direct:32400", "local": false, "relay": false },
                                { "uri": uri, "local": true, "relay": false }
                            ]
                        }]))
                    }
                }),
            );

        let auth_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth_addr = auth_listener.local_addr().unwrap();
        let auth_url = format!("http://{auth_addr}");
        let auth_handle = tokio::spawn(async move {
            let _ = axum::serve(auth_listener, auth_app).await;
        });

        let (mgr, _dir) = test_manager().await;
        let pkg_bytes = plex_rplugin().unwrap();
        let info = mgr.install_from_bytes(&pkg_bytes, true, false).await.unwrap();
        assert_eq!(info.id, "org.resonance.source.plex");
        assert!(!info.affects_bit_perfect);

        // Point plex_auth_base to our local mock plex.tv service (leave server_url empty to test auto-discovery)
        let mut settings = serde_json::Map::new();
        settings.insert("plex_auth_base".into(), json!(auth_url));
        settings.insert("lossless_only".into(), json!(true));
        mgr.update_settings(
            &info.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

        // Start Plex PIN sign-in -> returns code WXYZ + plex.tv/link
        let pin_start = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "plex_pin_start".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(pin_start.ok, "plex_pin_start failed: {}", pin_start.message);
        assert!(pin_start.message.contains("WXYZ"));
        assert!(pin_start.message.contains("plex.tv/link"));

        // Complete Plex PIN sign-in -> exchanges PIN, prefers local LAN PMS, auto-populates server_url
        let pin_done = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "plex_pin_complete".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(pin_done.ok, "plex_pin_complete failed: {}", pin_done.message);
        assert!(pin_done.message.contains("vinyl_lover"));
        assert_eq!(
            pin_done.updated_settings.get("server_url").and_then(|v| v.as_str()),
            Some(pms_url.as_str()),
            "expected local LAN Plex server URL to be auto-selected"
        );

        // Test connection to auto-discovered PMS
        let test_res = mgr.test_source(&info.id).await.unwrap();
        assert!(test_res.ok);
        assert!(
            test_res.message.contains("Audiophile PMS"),
            "unexpected test msg: {:?}",
            test_res
        );

        // Sync music library (auto-detects section 7, imports FLAC 24/192, skips MP3)
        let sync_res = mgr.sync_source(&info.id).await.unwrap();
        assert_eq!(sync_res.synced_tracks, 1, "expected only 1 lossless FLAC track");

        // Fetch raw direct file bytes via /library/parts/.../file.flac?download=1
        let track = make_plugin_track(
            format!("plugin://{}/5001", info.id),
            resonance_core::AudioCodec::Flac,
        );
        let (streamed, _hint) = mgr.fetch_plugin_track_bytes(&track).await.unwrap();
        assert!(direct_download_seen.load(Ordering::SeqCst));
        assert_eq!(streamed, *sample_flac_bytes);

        pms_handle.abort();
        auth_handle.abort();
    }

    #[tokio::test]
    async fn test_subsonic_plugin_navidrome_gonic_playlists_and_anti_transcoding() {
        use axum::{
            Json, Router,
            extract::Query,
            http::{HeaderMap, StatusCode, header},
            routing::get,
        };
        use resonance_core::{ImportRemotePlaylistRequest, ResonanceError};
        use std::collections::HashMap;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let sample_flac_bytes: Arc<Vec<u8>> = Arc::new(
            [b"fLaC".as_slice(), &[0x80, 0x00, 0x00, 0x22, 0x10, 0x00, 0xCA, 0xFE, 0xBA, 0xBE]]
                .concat(),
        );
        let format_raw_seen = Arc::new(AtomicBool::new(false));
        let flac_for_route = Arc::clone(&sample_flac_bytes);
        let raw_flag = Arc::clone(&format_raw_seen);

        // Mock Navidrome (OpenSubsonic API key) + anti-transcoding error modes
        let navidrome_app = Router::new()
            .route(
                "/rest/ping",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    assert_eq!(q.get("apiKey").map(String::as_str), Some("navi-secret-key"));
                    assert!(!q.contains_key("u"));
                    assert!(!q.contains_key("p"));
                    assert!(!q.contains_key("t"));
                    assert!(!q.contains_key("s"));
                    Json(json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "type": "navidrome",
                            "serverVersion": "0.55.0",
                            "openSubsonic": true
                        }
                    }))
                }),
            )
            .route(
                "/rest/getAlbumList2",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    assert_eq!(q.get("apiKey").map(String::as_str), Some("navi-secret-key"));
                    let offset: usize = q.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0);
                    let albums = if offset == 0 {
                        json!([{ "id": "alb-1", "name": "Kind of Blue", "artist": "Miles Davis" }])
                    } else {
                        json!([])
                    };
                    Json(json!({
                        "subsonic-response": {
                            "status": "ok",
                            "albumList2": { "album": albums }
                        }
                    }))
                }),
            )
            .route(
                "/rest/getAlbum",
                get({
                    let flac_len = sample_flac_bytes.len() as u64;
                    move |Query(q): Query<HashMap<String, String>>| async move {
                        assert_eq!(q.get("id").map(String::as_str), Some("alb-1"));
                        Json(json!({
                            "subsonic-response": {
                                "status": "ok",
                                "album": {
                                    "id": "alb-1",
                                    "name": "Kind of Blue",
                                    "artist": "Miles Davis",
                                    "year": 1959,
                                    "genre": "Jazz",
                                    "song": [
                                        {
                                            "id": "song-raw",
                                            "title": "So What",
                                            "artist": "Miles Davis",
                                            "album": "Kind of Blue",
                                            "track": 1,
                                            "discNumber": 1,
                                            "duration": 562,
                                            "suffix": "flac",
                                            "contentType": "audio/flac",
                                            "samplingRate": 96000,
                                            "bitDepth": 24,
                                            "channelCount": 2,
                                            "size": flac_len
                                        },
                                        {
                                            "id": "song-mp3",
                                            "title": "Lossy Preview",
                                            "artist": "Miles Davis",
                                            "album": "Kind of Blue",
                                            "track": 2,
                                            "duration": 180,
                                            "suffix": "mp3",
                                            "contentType": "audio/mpeg",
                                            "size": 1000
                                        }
                                    ]
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/rest/getPlaylists",
                get(|| async {
                    Json(json!({
                        "subsonic-response": {
                            "status": "ok",
                            "playlists": {
                                "playlist": [{
                                    "id": "pl-jazz",
                                    "name": "Late Night Jazz",
                                    "comment": "Hi-res favorites",
                                    "songCount": 1,
                                    "duration": 562
                                }]
                            }
                        }
                    }))
                }),
            )
            .route(
                "/rest/getPlaylist",
                get({
                    let flac_len = sample_flac_bytes.len() as u64;
                    move |Query(q): Query<HashMap<String, String>>| async move {
                        assert_eq!(q.get("id").map(String::as_str), Some("pl-jazz"));
                        Json(json!({
                            "subsonic-response": {
                                "status": "ok",
                                "playlist": {
                                    "id": "pl-jazz",
                                    "name": "Late Night Jazz",
                                    "comment": "Hi-res favorites",
                                    "entry": [{
                                        "id": "song-raw",
                                        "title": "So What",
                                        "artist": "Miles Davis",
                                        "album": "Kind of Blue",
                                        "duration": 562,
                                        "suffix": "flac",
                                        "contentType": "audio/flac",
                                        "samplingRate": 96000,
                                        "bitDepth": 24,
                                        "channelCount": 2,
                                        "size": flac_len
                                    }]
                                }
                            }
                        }))
                    }
                }),
            )
            .route(
                "/rest/stream",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let bytes = Arc::clone(&flac_for_route);
                    let flag = Arc::clone(&raw_flag);
                    async move {
                        assert_eq!(q.get("format").map(String::as_str), Some("raw"));
                        assert!(!q.contains_key("maxBitRate"));
                        flag.store(true, Ordering::SeqCst);
                        let mut hdrs = HeaderMap::new();
                        match q.get("id").map(String::as_str) {
                            Some("song-raw") => {
                                hdrs.insert(header::CONTENT_TYPE, "audio/flac".parse().unwrap());
                                hdrs.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
                                (StatusCode::OK, hdrs, (*bytes).clone())
                            }
                            Some("song-live-transcode") => {
                                hdrs.insert(header::CONTENT_TYPE, "audio/flac".parse().unwrap());
                                hdrs.insert(header::ACCEPT_RANGES, "none".parse().unwrap());
                                (StatusCode::OK, hdrs, (*bytes).clone())
                            }
                            Some("song-lossy-downgrade") => {
                                hdrs.insert(header::CONTENT_TYPE, "audio/mpeg".parse().unwrap());
                                hdrs.insert(header::ACCEPT_RANGES, "bytes".parse().unwrap());
                                (StatusCode::OK, hdrs, (*bytes).clone())
                            }
                            _ => {
                                hdrs.insert(header::CONTENT_TYPE, "audio/flac".parse().unwrap());
                                (StatusCode::OK, hdrs, b"short".to_vec())
                            }
                        }
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_url = format!("http://{addr}");
        let srv_handle = tokio::spawn(async move {
            let _ = axum::serve(listener, navidrome_app).await;
        });

        let (mgr, _tmp) = test_manager().await;
        let pkg_bytes = subsonic_rplugin().unwrap();
        let info = mgr.install_from_bytes(&pkg_bytes, true, false).await.unwrap();
        assert_eq!(info.id, "org.resonance.source.subsonic");

        let mut settings = serde_json::Map::new();
        settings.insert("server_url".into(), json!(server_url));
        settings.insert("auth_mode".into(), json!("api_key"));
        settings.insert("password".into(), json!("navi-secret-key"));
        settings.insert("lossless_only".into(), json!(true));
        mgr.update_settings(
            &info.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

        let action = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "verify_connection".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(action.ok, "verify_connection failed: {}", action.message);
        assert!(action.message.contains("navidrome"));
        assert!(action.message.contains("OpenSubsonic"));

        let test_res = mgr.test_source(&info.id).await.unwrap();
        assert!(test_res.ok);

        // Sync imports 24/96 FLAC with file_size_bytes and skips MP3
        let sync_res = mgr.sync_source(&info.id).await.unwrap();
        assert_eq!(sync_res.synced_tracks, 1, "errors: {:?}", sync_res.errors);

        // Playlists list & import
        let playlists = mgr.list_source_playlists(&info.id).await.unwrap();
        assert_eq!(playlists.len(), 1);
        assert_eq!(playlists[0].name, "Late Night Jazz");
        let import_rep = mgr
            .import_source_playlist(
                &info.id,
                &ImportRemotePlaylistRequest {
                    external_id: "pl-jazz".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(import_rep.imported_tracks, 1);

        // Fetch raw lossless track -> exact original bytes
        let mut raw_track = make_plugin_track(
            format!("plugin://{}/song-raw", info.id),
            resonance_core::AudioCodec::Flac,
        );
        raw_track.file_size_bytes = sample_flac_bytes.len() as u64;
        let (streamed, _) = mgr.fetch_plugin_track_bytes(&raw_track).await.unwrap();
        assert!(format_raw_seen.load(Ordering::SeqCst));
        assert_eq!(streamed, *sample_flac_bytes);

        // Anti-transcoding refusal: Accept-Ranges: none
        let mut live_tc = raw_track.clone();
        live_tc.file_path = format!("plugin://{}/song-live-transcode", info.id);
        let err = mgr.fetch_plugin_track_bytes(&live_tc).await.unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));

        // Anti-transcoding refusal: lossy MIME downgrade
        let mut lossy_tc = raw_track.clone();
        lossy_tc.file_path = format!("plugin://{}/song-lossy-downgrade", info.id);
        let err = mgr.fetch_plugin_track_bytes(&lossy_tc).await.unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));

        // Anti-transcoding refusal: byte-length mismatch
        let mut wrong_len = raw_track.clone();
        wrong_len.file_path = format!("plugin://{}/song-short", info.id);
        let err = mgr.fetch_plugin_track_bytes(&wrong_len).await.unwrap_err();
        assert!(matches!(err, ResonanceError::BitPerfectBlocked(_)));

        // Verify salted MD5 (token_salt) authentication mode (Gonic / classic Subsonic)
        let gonic_app = Router::new().route(
            "/rest/ping",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                assert_eq!(q.get("u").map(String::as_str), Some("audiophile"));
                assert!(!q.contains_key("apiKey"));
                let salt = q.get("s").cloned().unwrap_or_default();
                let token = q.get("t").cloned().unwrap_or_default();
                assert!(!salt.is_empty());
                assert_eq!(token.len(), 32);
                Json(json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.15.0",
                        "type": "gonic",
                        "serverVersion": "0.16.4"
                    }
                }))
            }),
        );
        let gonic_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gonic_url = format!("http://{}/rest", gonic_listener.local_addr().unwrap());
        let gonic_handle = tokio::spawn(async move {
            let _ = axum::serve(gonic_listener, gonic_app).await;
        });

        let mut gonic_settings = serde_json::Map::new();
        gonic_settings.insert("server_url".into(), json!(gonic_url));
        gonic_settings.insert("auth_mode".into(), json!("token_salt"));
        gonic_settings.insert("username".into(), json!("audiophile"));
        gonic_settings.insert("password".into(), json!("super-secret"));
        mgr.update_settings(
            &info.id,
            UpdatePluginSettingsRequest {
                settings: gonic_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
        let gonic_ping = mgr.test_source(&info.id).await.unwrap();
        assert!(gonic_ping.ok, "gonic ping failed: {}", gonic_ping.message);
        assert!(gonic_ping.message.contains("gonic"));

        srv_handle.abort();
        gonic_handle.abort();
    }

    #[tokio::test]
    async fn test_sonos_plugin_discovery_s2_ceiling_soap_playback_and_groups() {
        use axum::{
            Router,
            http::HeaderMap,
            routing::{get, post},
        };
        use resonance_core::{AudioCodec, BitPerfectPolicy, BitPerfectVerdict, PlaybackStatus, ResonanceError};
        use resonance_protocol::PlayableStream;
        use std::sync::{Arc, Mutex};

        let last_state = Arc::new(Mutex::new(("STOPPED".to_string(), 100u8, String::new())));
        let st_av = Arc::clone(&last_state);
        let st_rc = Arc::clone(&last_state);

        let app = Router::new()
            .route(
                "/xml/device_description.xml",
                get(|| async {
                    r#"<?xml version="1.0"?>
<root><device>
  <UDN>uuid:RINCON_SONOS_ERA300_TEST</UDN>
  <friendlyName>192.168.1.50 - Sonos Era 300</friendlyName>
  <roomName>Living Room</roomName>
  <manufacturer>Sonos, Inc.</manufacturer>
  <modelName>Sonos Era 300</modelName>
  <softwareVersion>79.1-53290</softwareVersion>
  <serviceList>
    <service>
      <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
      <controlURL>/MediaRenderer/AVTransport/Control</controlURL>
    </service>
    <service>
      <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
      <controlURL>/MediaRenderer/RenderingControl/Control</controlURL>
    </service>
    <service>
      <serviceType>urn:schemas-upnp-org:service:ZoneGroupTopology:1</serviceType>
      <controlURL>/ZoneGroupTopology/Control</controlURL>
    </service>
  </serviceList>
</device></root>"#
                }),
            )
            .route(
                "/MediaRenderer/AVTransport/Control",
                post(move |headers: HeaderMap, body: String| {
                    let st = Arc::clone(&st_av);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let mut g = st.lock().unwrap();
                        if action.contains("#SetAVTransportURI") {
                            g.2 = body;
                            "<s:Envelope><s:Body><u:SetAVTransportURIResponse/></s:Body></s:Envelope>".to_string()
                        } else if action.contains("#Play") {
                            g.0 = "PLAYING".into();
                            "<s:Envelope><s:Body><u:PlayResponse/></s:Body></s:Envelope>".to_string()
                        } else if action.contains("#Pause") {
                            g.0 = "PAUSED_PLAYBACK".into();
                            "<s:Envelope><s:Body><u:PauseResponse/></s:Body></s:Envelope>".to_string()
                        } else if action.contains("#Stop") {
                            g.0 = "STOPPED".into();
                            "<s:Envelope><s:Body><u:StopResponse/></s:Body></s:Envelope>".to_string()
                        } else if action.contains("#GetTransportInfo") {
                            format!(
                                "<s:Envelope><s:Body><u:GetTransportInfoResponse><CurrentTransportState>{}</CurrentTransportState></u:GetTransportInfoResponse></s:Body></s:Envelope>",
                                g.0
                            )
                        } else if action.contains("#GetPositionInfo") {
                            "<s:Envelope><s:Body><u:GetPositionInfoResponse><TrackDuration>00:04:00</TrackDuration><RelTime>00:00:42</RelTime></u:GetPositionInfoResponse></s:Body></s:Envelope>".to_string()
                        } else {
                            "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".to_string()
                        }
                    }
                }),
            )
            .route(
                "/MediaRenderer/RenderingControl/Control",
                post(move |headers: HeaderMap, body: String| {
                    let st = Arc::clone(&st_rc);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let mut g = st.lock().unwrap();
                        if action.contains("#SetVolume")
                            && let Some(s) = body.split("<DesiredVolume>").nth(1)
                            && let Some(v) = s.split("</DesiredVolume>").next()
                            && let Ok(n) = v.parse::<u8>()
                        {
                            g.1 = n;
                        }
                        if action.contains("#GetVolume") {
                            format!(
                                "<s:Envelope><s:Body><u:GetVolumeResponse><CurrentVolume>{}</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>",
                                g.1
                            )
                        } else if action.contains("#GetMute") {
                            "<s:Envelope><s:Body><u:GetMuteResponse><CurrentMute>0</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>".to_string()
                        } else {
                            "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".to_string()
                        }
                    }
                }),
            )
            .route(
                "/ZoneGroupTopology/Control",
                post(|| async {
                    "<s:Envelope><s:Body><u:GetZoneGroupStateResponse><ZoneGroupState>&lt;ZoneGroups&gt;&lt;ZoneGroup Coordinator=&quot;RINCON_1&quot;&gt;&lt;ZoneGroupMember ZoneName=&quot;Living Room&quot;/&gt;&lt;ZoneGroupMember ZoneName=&quot;Kitchen&quot;/&gt;&lt;/ZoneGroup&gt;&lt;/ZoneGroups&gt;</ZoneGroupState></u:GetZoneGroupStateResponse></s:Body></s:Envelope>"
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let (mgr, _dir) = test_manager().await;
        let info = mgr
            .install_from_bytes(&sonos_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        assert_eq!(info.id, "org.resonance.renderer.sonos");
        assert!(!info.affects_bit_perfect);

        let mut settings = serde_json::Map::new();
        settings.insert("manual_speakers".into(), json!(format!("127.0.0.1:{}", addr.port())));
        settings.insert("discovery_timeout_ms".into(), json!(400.0));
        mgr.update_settings(&info.id, UpdatePluginSettingsRequest { settings, priority: None })
            .await
            .unwrap();

        let target_addr = format!("127.0.0.1:{}", addr.port());
        let discovered = mgr.discover_renderer_devices(&info.id).await.unwrap();
        let (dev, renderer) = discovered
            .iter()
            .find(|(d, _)| d.address.contains(&target_addr))
            .expect("expected loopback mock Sonos speaker to be discovered");
        assert!(dev.name.contains("Living Room"));
        assert_eq!(dev.capabilities.max_sample_rate, Some(48_000));
        assert_eq!(dev.capabilities.max_bit_depth, Some(24));

        let policy = BitPerfectPolicy::default();

        // 96 kHz track must be refused on Sonos 48 kHz ceiling (no resampling)
        let mut t96 = make_plugin_track("t96.flac".into(), AudioCodec::Flac);
        t96.sample_rate = 96_000;
        t96.bit_depth = 24;
        let stream96 = PlayableStream {
            track: t96,
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t96.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t96/lossless.wav".into(),
            artwork_url: None,
        };
        assert!(matches!(
            renderer.load_and_play(&stream96, &policy).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // 24-bit / 48 kHz FLAC plays directly bit-perfect
        let mut t48 = make_plugin_track("t48.flac".into(), AudioCodec::Flac);
        t48.sample_rate = 48_000;
        t48.bit_depth = 24;
        let stream48 = PlayableStream {
            track: t48,
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t48.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t48/lossless.wav".into(),
            artwork_url: None,
        };
        let path = renderer.load_and_play(&stream48, &policy).await.unwrap();
        assert_eq!(path.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert!(last_state.lock().unwrap().2.contains("t48.flac"));

        renderer.set_volume(73).await.unwrap();
        let attenuated_sp = renderer
            .current_signal_path()
            .expect("live signal path present after set_volume");
        assert!(matches!(
            attenuated_sp.verdict,
            BitPerfectVerdict::NonBitPerfect { .. }
        ));
        assert!(!attenuated_sp.software_volume_bypassed);
        let snap = renderer.poll_state().await.unwrap();
        assert_eq!(snap.status, PlaybackStatus::Playing);
        assert_eq!(snap.hardware_volume, Some(73));
        assert_eq!(snap.position_ms, 42_000);

        renderer.set_volume(100).await.unwrap();
        let restored_sp = renderer.current_signal_path().unwrap();
        assert_eq!(restored_sp.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert!(restored_sp.software_volume_bypassed);

        renderer.pause().await.unwrap();
        assert_eq!(renderer.poll_state().await.unwrap().status, PlaybackStatus::Paused);

        // Verify Sonos advertises native hardware grouping domain and member ID
        assert_eq!(
            renderer.sync_group_domain(),
            Some(resonance_protocol::SyncGroupDomain::NativeEcosystem {
                domain_id: "org.resonance.renderer.sonos".into(),
                display_name: "Sonos".into(),
            })
        );
        assert_eq!(
            renderer.native_group_member_id().as_deref(),
            Some("uuid:RINCON_SONOS_ERA300_TEST")
        );
        assert!(dev.capabilities.protocol_info.iter().any(|p| p == "sonos-native-group"));
        assert!(dev.capabilities.protocol_info.iter().any(|p| p == "native-group-sync"));

        // Bonding as a follower sends AVTransport::SetAVTransportURI with x-rincon:<COORDINATOR>
        renderer
            .join_native_group("uuid:RINCON_COORDINATOR_9999")
            .await
            .unwrap();
        assert!(
            last_state
                .lock()
                .unwrap()
                .2
                .contains("<CurrentURI>x-rincon:RINCON_COORDINATOR_9999</CurrentURI>"),
            "join_native_group must send x-rincon:<RINCON>, got: {}",
            last_state.lock().unwrap().2
        );

        // Leaving a native group calls BecomeCoordinatorOfStandaloneGroup cleanly
        renderer.leave_native_group().await.unwrap();

        // ZoneGroupTopology UI action
        let groups = mgr
            .execute_plugin_ui_action(
                &info.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "list_groups".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(groups.ok, "list_groups failed: {}", groups.message);
        assert!(groups.message.contains("Living Room + Kitchen"));

        srv.abort();
    }

    #[tokio::test]
    async fn test_chromecast_plugin_tls_castv2_protobuf_lossless_playback_and_ceiling() {
        use base64::Engine as _;
        use resonance_core::{AudioCodec, BitPerfectPolicy, BitPerfectVerdict, PlaybackStatus, ResonanceError};
        use resonance_protocol::PlayableStream;
        use rustls::ServerConfig;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_rustls::TlsAcceptor;

        // Self-signed localhost test cert & PKCS8 key (test-only fixture)
        const TEST_CERT_DER_B64: &str = "MIIDCzCCAfOgAwIBAgIUFSqrzH0hu+/LCKhgQbsDs3DRNJowDQYJKoZIhvcNAQELBQAwFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIyNjE3MzMwOVoYDzIxMjYxMjAyMTczMzA5WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQC2lymCI8hYV4FRWuYn3sg+R4XzOzJJL4S1Ybf4acGp57rNRXjxj3KUoXDH6w/LasuYiHEUOHJPIs5IkkguRj458k5usclC4UHcMb1HmmN7ZUNZeaxQs9HmqWSGyccAqJk1XwA36/ymk8afrAansrv7zVCtyl83lObVoFt9zLa9L/MSbKZZ8x/2x73VDEvqx7s+Uo97ZxLSRwdkXTZqYLVQDw6qdYG4XAXk+wsFRlC6aIsou9Al5fvEYepZjH7XmzhmbWRX391N0t5NLlZ8GtMpHS00ZM0rg791YCXsIe/8MY/DzAKOF5KKiH78abJ4cUJ3b/7cLhncW1HNxqt0fyZlAgMBAAGjUzBRMB0GA1UdDgQWBBRuJe6xuZ7VnoAWXMTQ7APjyNcN6TAfBgNVHSMEGDAWgBRuJe6xuZ7VnoAWXMTQ7APjyNcN6TAPBgNVHRMBAf8EBTADAQH/MA0GCSqGSIb3DQEBCwUAA4IBAQCptdxe9txd9UX7WMUIGoWX1GvfELhEoaeR1HQkhsf8QV+X0j50R4eb3S6rDPEvZU8gAAv4HHt++8rB7R0kCkRnrfeMaeP2zq1bJUhhMiOnn4WnjKcpV5LfMg9n7v0Zw+Ef061n/uX7Lgt8HZbGtw2eVzQg/6dlMwfKC+75FBUR9FmebiOj2hMj2Z13/8JXzve+ZBC2q6ymz29IcgKc7KxYsvGOw6+rQRYFMvPwGLKTmlQv+kXCjcVDJjKD5QoVde3P5Y+IT6oHwmL5RqE4zOwrbX3gqFelRrzi5mw3vL4Ute/fCRfx0soHHsnYsIRehJXZhZRANDE/Wj5YF53QQZHV";
        const TEST_KEY_DER_B64: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC2lymCI8hYV4FRWuYn3sg+R4XzOzJJL4S1Ybf4acGp57rNRXjxj3KUoXDH6w/LasuYiHEUOHJPIs5IkkguRj458k5usclC4UHcMb1HmmN7ZUNZeaxQs9HmqWSGyccAqJk1XwA36/ymk8afrAansrv7zVCtyl83lObVoFt9zLa9L/MSbKZZ8x/2x73VDEvqx7s+Uo97ZxLSRwdkXTZqYLVQDw6qdYG4XAXk+wsFRlC6aIsou9Al5fvEYepZjH7XmzhmbWRX391N0t5NLlZ8GtMpHS00ZM0rg791YCXsIe/8MY/DzAKOF5KKiH78abJ4cUJ3b/7cLhncW1HNxqt0fyZlAgMBAAECggEAJwytE+gTMNGGFqAaGOzMZoVlYF+IoZ5IA4Kilb4IbQ3iJYR2GTNUjfT46cib2CU+5aBIjsqDp+kJtPuT9FGRfVMU8xeSs3r5Wt5IXMfn/rvpa3laIOhUO8B+f1Un+jwUiBWJNmyB3B4+nGduBO90xKVkW8asFncB5y4kYwMlEdCSaDcfpGgvZ19caIh5TGiQy9vyMSN+0xfH5W4+dvaXSCh328P2oMNNwtfT/bJzNe48r4f3cBG9T62M8e7RNFSCOi1GhGvRQaZbnrqr4NIbe38kKBffw0V6qHyse7gxXQ7waPf5NGXzaVUC6vH1EWyBTXq6X7RyYC/wBciI0XM4AQKBgQDwxqinjUim0+rF64rJ5s9fgCBGpEESUeRJgBPHvtEPzHOTjrnaIoV1OtK5V7TIC/+0Yt8Qcuq4etk4xld0xmaQ+YEa4ykLRyFbFEPi2RcLnArFyGibsVhmlW2V5ck4BlaU3YLfJHHKENDO3HjVMu8JFtTg+o7OcDNbw0QQNfiHDQKBgQDCIq2kSZm+/S/lEJOX2Bm5eGlCwbYTYGlDM/Scv6IW7NFAlWFPPkcafQ0EIliH8ZkCpjc3E9YyT8PJjEVY6fEHAtmSMSomh25ZDBatlQYvVtBdWoX8YPDv/6rfpv3i0sgH5+LQxpgykhyUEh3eYPNFLT6gUie7Q8j655PfvNhGuQKBgQDwwfTK9d970dOkbM6u7PjXScr8WCopI3HefQ9KYGe0IIBBQCpfEL3aZyNm6Wh/0F+0BFmAnShPp6eluc6hmfHdbV/HfvX/rPSRmkX3g5Qjq7ip5KeVZ1Q535lglhEK0GurF4RRlKOjpgTllFfO98tFj2r2PBSoIFF6pFpey1jj0QKBgFX1OOFXXWX9gSlxr4g6PRmsQR832kC2HaWN6a9GAqUX8ocgHVgTATSvTgYYlw6KYO+VXTlb5Smdu9kP7NyzqO8ryd47OqiYqrlu6tOs+nIXhGbxYAYhfk0l7SjeLegy4DLv77P1Wwp5O4Isi2EdmFl28RXXipQWLXU6+HTGjxSxAoGAfNVquuYlKtDN4EyVivxQxdiuz3vR/uR53lxjFYmvD3vOda1ZVT1gu7KFoQvAEqdMcRgjKvgnvS3ZUzByDHkDm+qy53m3c9KNWft7L/4Z6VS2+0919ILxYIX2LR8AF89seyu7gXYLIf1EJSnFQBkL9TJPgxB2VRGlf70PtVcP53o=";

        fn pb_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if v == 0 {
                    break;
                }
            }
        }
        fn pb_bytes(field: u64, data: &[u8], out: &mut Vec<u8>) {
            pb_varint((field << 3) | 2, out);
            pb_varint(data.len() as u64, out);
            out.extend_from_slice(data);
        }
        fn encode_cast_reply(ns: &str, body: &serde_json::Value) -> Vec<u8> {
            let mut p = Vec::new();
            pb_varint(1 << 3, &mut p);
            pb_varint(0, &mut p);
            pb_bytes(2, b"receiver-0", &mut p);
            pb_bytes(3, b"sender-resonance-0", &mut p);
            pb_bytes(4, ns.as_bytes(), &mut p);
            pb_varint(5 << 3, &mut p);
            pb_varint(0, &mut p);
            pb_bytes(6, body.to_string().as_bytes(), &mut p);
            let mut framed = Vec::with_capacity(4 + p.len());
            framed.extend_from_slice(&(p.len() as u32).to_be_bytes());
            framed.extend_from_slice(&p);
            framed
        }
        fn decode_cast_payload_json(mut input: &[u8]) -> (String, serde_json::Value) {
            let mut ns = String::new();
            let mut txt = String::new();
            while !input.is_empty() {
                let mut tag = 0u64;
                let mut sh = 0u32;
                loop {
                    let b = input[0];
                    input = &input[1..];
                    tag |= ((b & 0x7f) as u64) << sh;
                    if b & 0x80 == 0 {
                        break;
                    }
                    sh += 7;
                }
                let f = tag >> 3;
                let wt = tag & 7;
                if wt == 0 {
                    loop {
                        let b = input[0];
                        input = &input[1..];
                        if b & 0x80 == 0 {
                            break;
                        }
                    }
                } else if wt == 2 {
                    let mut len = 0u64;
                    let mut lsh = 0u32;
                    loop {
                        let b = input[0];
                        input = &input[1..];
                        len |= ((b & 0x7f) as u64) << lsh;
                        if b & 0x80 == 0 {
                            break;
                        }
                        lsh += 7;
                    }
                    let slice = &input[..len as usize];
                    input = &input[len as usize..];
                    if f == 4 {
                        ns = String::from_utf8_lossy(slice).into_owned();
                    } else if f == 6 {
                        txt = String::from_utf8_lossy(slice).into_owned();
                    }
                }
            }
            (ns, serde_json::from_str(&txt).unwrap_or_else(|_| json!({})))
        }

        let cert_der = base64::engine::general_purpose::STANDARD
            .decode(TEST_CERT_DER_B64)
            .unwrap();
        let key_der = base64::engine::general_purpose::STANDARD
            .decode(TEST_KEY_DER_B64)
            .unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let srv_cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(srv_cfg));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            let mut loaded_mime = String::new();
            let mut state = "IDLE".to_string();
            let mut pos_secs = 0.0_f64;
            let mut vol_lvl = 0.5_f64;
            let mut finished = false;
            while !finished {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    continue;
                };
                loop {
                    let mut hdr = [0u8; 4];
                    if tls.read_exact(&mut hdr).await.is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes(hdr) as usize;
                    let mut body = vec![0u8; len];
                    if tls.read_exact(&mut body).await.is_err() {
                        break;
                    }
                    let (ns, payload) = decode_cast_payload_json(&body);
                    let typ = payload["type"].as_str().unwrap_or("");
                    let req_id = payload["requestId"].as_u64().unwrap_or(0);
                    match (ns.as_str(), typ) {
                        ("urn:x-cast:com.google.cast.receiver", "GET_STATUS") => {
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.receiver",
                                &json!({
                                    "type": "RECEIVER_STATUS",
                                    "requestId": req_id,
                                    "status": {
                                        "volume": { "controlType": "master", "level": vol_lvl, "muted": false }
                                    }
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                        }
                        ("urn:x-cast:com.google.cast.receiver", "LAUNCH") => {
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.receiver",
                                &json!({
                                    "type": "RECEIVER_STATUS",
                                    "requestId": req_id,
                                    "status": {
                                        "volume": { "controlType": "master", "level": vol_lvl, "muted": false },
                                        "applications": [{
                                            "appId": "CC1AD845",
                                            "transportId": "cast-transport-42"
                                        }]
                                    }
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                        }
                        ("urn:x-cast:com.google.cast.media", "LOAD") => {
                            loaded_mime = payload["media"]["contentType"]
                                .as_str()
                                .unwrap_or("")
                                .to_string();
                            state = "PLAYING".into();
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.media",
                                &json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{
                                        "mediaSessionId": 77,
                                        "playerState": state,
                                        "currentTime": pos_secs
                                    }]
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                        }
                        ("urn:x-cast:com.google.cast.media", "PAUSE") => {
                            state = "PAUSED".into();
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.media",
                                &json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{ "mediaSessionId": 77, "playerState": state, "currentTime": pos_secs }]
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                        }
                        ("urn:x-cast:com.google.cast.media", "SEEK") => {
                            pos_secs = payload["currentTime"].as_f64().unwrap_or(0.0);
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.media",
                                &json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{ "mediaSessionId": 77, "playerState": state, "currentTime": pos_secs }]
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                        }
                        ("urn:x-cast:com.google.cast.receiver", "SET_VOLUME") => {
                            if let Some(l) = payload["volume"]["level"].as_f64() {
                                vol_lvl = l;
                            }
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.receiver",
                                &json!({
                                    "type": "RECEIVER_STATUS",
                                    "requestId": req_id,
                                    "status": { "volume": { "controlType": "master", "level": vol_lvl, "muted": false } }
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                        }
                        ("urn:x-cast:com.google.cast.media", "GET_STATUS") => {
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.media",
                                &json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{ "mediaSessionId": 77, "playerState": state, "currentTime": pos_secs }]
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                        }
                        ("urn:x-cast:com.google.cast.media", "STOP") => {
                            let reply = encode_cast_reply(
                                "urn:x-cast:com.google.cast.media",
                                &json!({
                                    "type": "MEDIA_STATUS",
                                    "requestId": req_id,
                                    "status": [{ "mediaSessionId": 77, "playerState": "IDLE" }]
                                }),
                            );
                            tls.write_all(&reply).await.unwrap();
                            finished = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            loaded_mime
        });

        let (mgr, _dir) = test_manager().await;
        let info = mgr
            .install_from_bytes(&chromecast_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        assert_eq!(info.id, "org.resonance.renderer.chromecast");
        assert!(!info.affects_bit_perfect);

        let mut settings = serde_json::Map::new();
        settings.insert("manual_devices".into(), json!(format!("127.0.0.1:{}", addr.port())));
        settings.insert("discovery_timeout_ms".into(), json!(400.0));
        mgr.update_settings(&info.id, UpdatePluginSettingsRequest { settings, priority: None })
            .await
            .unwrap();

        let target_addr = format!("127.0.0.1:{}", addr.port());
        let discovered = mgr.discover_renderer_devices(&info.id).await.unwrap();
        let (dev, renderer) = discovered
            .iter()
            .find(|(d, _)| d.address.contains(&target_addr))
            .expect("expected loopback mock Chromecast device to be discovered");
        assert_eq!(dev.capabilities.max_sample_rate, Some(96_000));
        assert_eq!(dev.capabilities.max_bit_depth, Some(24));

        let policy = BitPerfectPolicy::default();

        // 192 kHz FLAC must be blocked on 96 kHz Cast ceiling
        let mut t192 = make_plugin_track("t192.flac".into(), AudioCodec::Flac);
        t192.sample_rate = 192_000;
        let stream192 = PlayableStream {
            track: t192,
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t192.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t192/lossless.wav".into(),
            artwork_url: None,
        };
        assert!(matches!(
            renderer.load_and_play(&stream192, &policy).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // 24-bit/96 kHz FLAC streams losslessly over real TLS CastV2
        let mut t96 = make_plugin_track("t96.flac".into(), AudioCodec::Flac);
        t96.sample_rate = 96_000;
        t96.bit_depth = 24;
        let stream96 = PlayableStream {
            track: t96,
            raw_stream_url: "http://127.0.0.1:8765/stream/track/t96.flac".into(),
            lossless_wav_url: "http://127.0.0.1:8765/stream/track/t96/lossless.wav".into(),
            artwork_url: Some("http://127.0.0.1:8765/api/v1/artwork/a1".into()),
        };
        let path = renderer.load_and_play(&stream96, &policy).await.unwrap();
        assert_eq!(path.verdict, BitPerfectVerdict::VerifiedBitPerfect);

        renderer.pause().await.unwrap();
        renderer.seek(45_000).await.unwrap();
        renderer.set_volume(80).await.unwrap();
        let snap = renderer.poll_state().await.unwrap();
        assert_eq!(snap.status, PlaybackStatus::Paused);
        assert_eq!(snap.position_ms, 45_000);
        assert_eq!(snap.hardware_volume, Some(80));

        renderer.stop().await.unwrap();
        let loaded_mime = server_task.await.unwrap();
        assert_eq!(loaded_mime, "audio/flac");
    }

    #[tokio::test]
    async fn test_airplay_plugin_rtsp_rtp_alac_bit_exact_decode_and_hires_blocking() {
        use axum::{Router, routing::get};
        use resonance_core::{AudioCodec, BitPerfectPolicy, BitPerfectVerdict, ResonanceError};
        use resonance_protocol::PlayableStream;
        use std::sync::Arc;
        use symphonia::core::audio::SampleBuffer;
        use symphonia::core::codecs::{CODEC_TYPE_ALAC, CodecParameters, DecoderOptions};
        use symphonia::core::formats::Packet;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, UdpSocket};

        // Build a real 16-bit / 44.1 kHz stereo WAV track (704 frames = 2 full 352-frame RAOP packets)
        const RAOP_FRAMES: usize = 352;
        let mut original_pcm: Vec<i16> = Vec::with_capacity(RAOP_FRAMES * 4);
        for i in 0..(RAOP_FRAMES * 2) {
            let l = ((i as i32 * 313) % 30_000 - 15_000) as i16;
            let r = (-(i as i32 * 197) % 30_000 + 12_000) as i16;
            original_pcm.push(l);
            original_pcm.push(r);
        }
        let data_bytes = (original_pcm.len() * 2) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&44_100u32.to_le_bytes());
        wav.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for &s in &original_pcm {
            wav.extend_from_slice(&s.to_le_bytes());
        }
        let wav_arc = Arc::new(wav);
        let wav_route = Arc::clone(&wav_arc);

        // Serve WAV over local Axum HTTP
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_srv = tokio::spawn(async move {
            let app = Router::new().route(
                "/stream/track/cd16/lossless.wav",
                get(move || {
                    let b = Arc::clone(&wav_route);
                    async move { (*b).clone() }
                }),
            );
            let _ = axum::serve(http_listener, app).await;
        });

        // Start a mock AirPlay 1 (RAOP) RTSP 1.0 TCP + RTP UDP receiver
        let rtp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rtp_port = rtp_sock.local_addr().unwrap().port();
        let rtsp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rtsp_port = rtsp_listener.local_addr().unwrap().port();

        let rtsp_task = tokio::spawn(async move {
            let mut saw_alac_sdp = false;
            let mut saw_record = false;
            let mut finished = false;
            while !finished {
                let Ok((sock, _)) = rtsp_listener.accept().await else {
                    break;
                };
                let (r, mut w) = sock.into_split();
                let mut reader = BufReader::new(r);
                loop {
                    let mut req_line = String::new();
                    if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                        break;
                    }
                    let method = req_line.split_whitespace().next().unwrap_or("").to_string();
                    let mut cseq = "1".to_string();
                    let mut content_len = 0usize;
                    loop {
                        let mut h = String::new();
                        if reader.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" || h == "\n"
                        {
                            break;
                        }
                        if let Some((k, v)) = h.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("cseq") {
                                cseq = v.trim().to_string();
                            } else if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body).await;
                    }
                    let body_str = String::from_utf8_lossy(&body);
                    if method == "ANNOUNCE" && body_str.contains("AppleLossless") {
                        saw_alac_sdp = true;
                    }
                    if method == "RECORD" {
                        saw_record = true;
                    }
                    let resp = if method == "OPTIONS" {
                        format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, SET_PARAMETER\r\n\r\n"
                        )
                    } else if method == "SETUP" {
                        format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 123456\r\nTransport: RTP/AVP/UDP;unicast;mode=record;server_port={rtp_port}\r\n\r\n"
                        )
                    } else if method == "RECORD" {
                        format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nAudio-Latency: 99225\r\n\r\n"
                        )
                    } else {
                        format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n")
                    };
                    w.write_all(resp.as_bytes()).await.unwrap();
                    if method == "TEARDOWN" {
                        finished = true;
                        break;
                    }
                }
            }
            (saw_alac_sdp, saw_record)
        });

        let (mgr, _dir) = test_manager().await;
        let info = mgr
            .install_from_bytes(&airplay_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        assert_eq!(info.id, "org.resonance.renderer.airplay");
        assert!(!info.affects_bit_perfect);

        let mut settings = serde_json::Map::new();
        settings.insert("manual_devices".into(), json!(format!("127.0.0.1:{rtsp_port}")));
        settings.insert("discovery_timeout_ms".into(), json!(400.0));
        settings.insert("downsample_hires_to_cd".into(), json!(false));
        mgr.update_settings(&info.id, UpdatePluginSettingsRequest { settings, priority: None })
            .await
            .unwrap();

        let target_addr = format!("127.0.0.1:{rtsp_port}");
        let discovered = mgr.discover_renderer_devices(&info.id).await.unwrap();
        let (dev, renderer) = discovered
            .iter()
            .find(|(d, _)| d.address.contains(&target_addr))
            .expect("expected loopback mock AirPlay receiver to be discovered");
        assert_eq!(dev.capabilities.max_sample_rate, Some(44_100));
        assert_eq!(dev.capabilities.max_bit_depth, Some(16));

        let policy = BitPerfectPolicy::default();

        // 24-bit/96 kHz track must be blocked when downsample_hires_to_cd=false
        let mut hi_res = make_plugin_track("hi.flac".into(), AudioCodec::Flac);
        hi_res.sample_rate = 96_000;
        hi_res.bit_depth = 24;
        let hi_stream = PlayableStream {
            track: hi_res,
            raw_stream_url: format!("http://{http_addr}/stream/track/cd16/lossless.wav"),
            lossless_wav_url: format!("http://{http_addr}/stream/track/cd16/lossless.wav"),
            artwork_url: None,
        };
        assert!(matches!(
            renderer.load_and_play(&hi_stream, &policy).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // 16-bit/44.1 kHz WAV streams over RAOP RTP via plugins/airplay/plugin.wasm's ALAC encoder
        let mut cd16 = make_plugin_track("cd16.wav".into(), AudioCodec::Wav);
        cd16.sample_rate = 44_100;
        cd16.bit_depth = 16;
        cd16.duration_ms = 16;
        let wav_url = format!("http://{http_addr}/stream/track/cd16/lossless.wav");
        let cd_stream = PlayableStream {
            track: cd16,
            raw_stream_url: wav_url.clone(),
            lossless_wav_url: wav_url,
            artwork_url: None,
        };
        let path = renderer.load_and_play(&cd_stream, &policy).await.unwrap();
        assert_eq!(path.verdict, BitPerfectVerdict::VerifiedBitPerfect);
        assert_eq!(path.hardware_clock_rate_hz, 44_100);
        assert_eq!(
            renderer.output_latency_ms(),
            2_250,
            "99225 frames @ 44.1 kHz in RTSP RECORD Audio-Latency must propagate as 2250 ms"
        );

        // Capture both RTP UDP packets and decode the WASM-encoded ALAC payloads with Symphonia
        let mut magic_cookie = [0u8; 24];
        magic_cookie[0..4].copy_from_slice(&(RAOP_FRAMES as u32).to_be_bytes());
        magic_cookie[5] = 16; // bitDepth
        magic_cookie[6] = 40;
        magic_cookie[7] = 10;
        magic_cookie[8] = 14;
        magic_cookie[9] = 2; // stereo
        magic_cookie[10..12].copy_from_slice(&255u16.to_be_bytes());
        magic_cookie[20..24].copy_from_slice(&44_100u32.to_be_bytes());

        let mut codec_params = CodecParameters::new();
        codec_params
            .for_codec(CODEC_TYPE_ALAC)
            .with_sample_rate(44_100)
            .with_extra_data(magic_cookie.to_vec().into_boxed_slice());
        let mut alac_dec = symphonia::default::get_codecs()
            .make(&codec_params, &DecoderOptions::default())
            .expect("create Symphonia ALAC decoder");

        let mut reconstructed_pcm: Vec<i16> = Vec::new();
        let mut buf = [0u8; 4096];
        for _ in 0..2 {
            let (n, _) = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                rtp_sock.recv_from(&mut buf),
            )
            .await
            .expect("receive RAOP RTP ALAC packet")
            .unwrap();
            assert!(n > 12);
            assert_eq!(buf[0], 0x80);
            let alac_payload = &buf[12..n];
            let pkt = Packet::new_from_slice(0, 0, RAOP_FRAMES as u64, alac_payload);
            let decoded = alac_dec.decode(&pkt).expect("Symphonia decode WASM ALAC");
            let mut sbuf = SampleBuffer::<i16>::new(decoded.capacity() as u64, *decoded.spec());
            sbuf.copy_interleaved_ref(decoded);
            reconstructed_pcm.extend_from_slice(sbuf.samples());
        }

        assert_eq!(
            reconstructed_pcm, original_pcm,
            "WASM-encoded RAOP RTP ALAC packets MUST reconstruct original 16/44.1 PCM bit-for-bit!"
        );

        renderer.set_volume(60).await.unwrap();
        let airplay_atten = renderer.current_signal_path().unwrap();
        assert!(matches!(
            airplay_atten.verdict,
            BitPerfectVerdict::NonBitPerfect { .. }
        ));
        assert!(!airplay_atten.software_volume_bypassed);
        renderer.set_volume(100).await.unwrap();
        assert_eq!(
            renderer.current_signal_path().unwrap().verdict,
            BitPerfectVerdict::VerifiedBitPerfect
        );

        renderer.stop().await.unwrap();
        let (saw_alac_sdp, saw_record) = rtsp_task.await.unwrap();
        assert!(saw_alac_sdp, "ANNOUNCE must advertise AppleLossless SDP");
        assert!(saw_record, "RTSP session must execute RECORD");
        http_srv.abort();
    }

    #[tokio::test]
    async fn test_airplay_plugin_cd_quality_hires_downsampling_anti_aliasing_and_44_1khz_floor() {
        use axum::{Router, routing::get};
        use resonance_core::{
            AudioCodec, BitPerfectPolicy, BitPerfectVerdict, ResonanceError, SignalStageStatus,
        };
        use resonance_protocol::PlayableStream;
        use std::sync::Arc;
        use symphonia::core::audio::SampleBuffer;
        use symphonia::core::codecs::{CODEC_TYPE_ALAC, CodecParameters, DecoderOptions};
        use symphonia::core::formats::Packet;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::{TcpListener, UdpSocket};

        fn build_24bit_stereo_wav(sample_rate: u32, frames: usize, gen_fn: impl Fn(usize) -> (f64, f64)) -> Vec<u8> {
            let data_bytes = (frames * 2 * 3) as u32;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
            wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
            wav.extend_from_slice(&sample_rate.to_le_bytes());
            wav.extend_from_slice(&(sample_rate * 6).to_le_bytes());
            wav.extend_from_slice(&6u16.to_le_bytes());
            wav.extend_from_slice(&24u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            for i in 0..frames {
                let (l, r) = gen_fn(i);
                for ch in [l, r] {
                    let q = (ch.clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                    let le = q.to_le_bytes();
                    wav.extend_from_slice(&le[0..3]);
                }
            }
            wav
        }

        // Build a real 24-bit / 96 kHz WAV (~45 ms = 4320 frames -> ~1984 frames @ 44.1 kHz = 5+ RAOP packets):
        //    Left channel  = 1,000 Hz passband tone (amplitude 0.7) -> must pass cleanly
        //    Right channel = 30,000 Hz ultrasonic tone (> 22.05 kHz Nyquist) -> must be rejected (>60 dB)
        let wav_96k = Arc::new(build_24bit_stereo_wav(96_000, 4320, |i| {
            let t = (i as f64) / 96_000.0;
            let l = 0.7 * (2.0 * std::f64::consts::PI * 1_000.0 * t).sin();
            let r = 0.7 * (2.0 * std::f64::consts::PI * 30_000.0 * t).sin();
            (l, r)
        }));
        // Build a 24-bit / 44.1 kHz WAV (TPDF word-length reduction only, no rate change)
        let wav_24_44 = Arc::new(build_24bit_stereo_wav(44_100, 1056, |i| {
            let t = (i as f64) / 44_100.0;
            let s = 0.6 * (2.0 * std::f64::consts::PI * 1_000.0 * t).sin();
            (s, -s)
        }));
        // Build a 24-bit / 32 kHz WAV (sub-CD-quality -> must be rejected even if metadata lies)
        let wav_32k = Arc::new(build_24bit_stereo_wav(32_000, 1024, |i| {
            let t = (i as f64) / 32_000.0;
            let s = 0.5 * (2.0 * std::f64::consts::PI * 1_000.0 * t).sin();
            (s, s)
        }));

        let r96 = Arc::clone(&wav_96k);
        let r44 = Arc::clone(&wav_24_44);
        let r32 = Arc::clone(&wav_32k);
        let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http_listener.local_addr().unwrap();
        let http_srv = tokio::spawn(async move {
            let app = Router::new()
                .route(
                    "/stream/hires96.wav",
                    get(move || {
                        let b = Arc::clone(&r96);
                        async move { (*b).clone() }
                    }),
                )
                .route(
                    "/stream/hires24_44.wav",
                    get(move || {
                        let b = Arc::clone(&r44);
                        async move { (*b).clone() }
                    }),
                )
                .route(
                    "/stream/low32k.wav",
                    get(move || {
                        let b = Arc::clone(&r32);
                        async move { (*b).clone() }
                    }),
                );
            let _ = axum::serve(http_listener, app).await;
        });

        // Mock multi-session RAOP RTSP receiver
        let rtp_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rtp_port = rtp_sock.local_addr().unwrap().port();
        let rtsp_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rtsp_port = rtsp_listener.local_addr().unwrap().port();

        let rtsp_task = tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((sock, _)) = rtsp_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let (r, mut w) = sock.into_split();
                    let mut reader = BufReader::new(r);
                    loop {
                        let mut req_line = String::new();
                        if reader.read_line(&mut req_line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let method = req_line.split_whitespace().next().unwrap_or("").to_string();
                        let mut cseq = "1".to_string();
                        let mut content_len = 0usize;
                        loop {
                            let mut h = String::new();
                            if reader.read_line(&mut h).await.unwrap_or(0) == 0
                                || h == "\r\n"
                                || h == "\n"
                            {
                                break;
                            }
                            if let Some((k, v)) = h.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("cseq") {
                                    cseq = v.trim().to_string();
                                } else if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        let mut body = vec![0u8; content_len];
                        if content_len > 0 {
                            let _ = reader.read_exact(&mut body).await;
                        }
                        let resp = if method == "SETUP" {
                            format!(
                                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 654321\r\nTransport: RTP/AVP/UDP;unicast;mode=record;server_port={rtp_port}\r\n\r\n"
                            )
                        } else {
                            format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\r\n")
                        };
                        if w.write_all(resp.as_bytes()).await.is_err() {
                            break;
                        }
                        if method == "TEARDOWN" {
                            break;
                        }
                    }
                });
            }
        });

        let (mgr, _dir) = test_manager().await;
        let info = mgr
            .install_from_bytes(&airplay_rplugin().unwrap(), true, false)
            .await
            .unwrap();

        // Default setting has downsample_hires_to_cd = true
        let mut settings = serde_json::Map::new();
        settings.insert("manual_devices".into(), json!(format!("127.0.0.1:{rtsp_port}")));
        settings.insert("discovery_timeout_ms".into(), json!(400.0));
        mgr.update_settings(&info.id, UpdatePluginSettingsRequest { settings, priority: None })
            .await
            .unwrap();

        let target_addr = format!("127.0.0.1:{rtsp_port}");
        let discovered = mgr.discover_renderer_devices(&info.id).await.unwrap();
        let (dev, renderer) = discovered
            .iter()
            .find(|(d, _)| d.address.contains(&target_addr))
            .expect("expected loopback mock AirPlay receiver to be discovered");
        assert!(dev.capabilities.supports_sample_rate(96_000));
        assert!(dev.capabilities.supports_sample_rate(192_000));
        assert!(
            !dev.capabilities.supports_sample_rate(32_000),
            "AirPlay MUST NEVER advertise sub-44.1 kHz sample rates"
        );

        let policy = BitPerfectPolicy::default();

        // Strict 44.1 kHz floor: 32 kHz track must be rejected
        let mut low32 = make_plugin_track("low32.wav".into(), AudioCodec::Wav);
        low32.sample_rate = 32_000;
        low32.bit_depth = 16;
        let low32_stream = PlayableStream {
            track: low32,
            raw_stream_url: format!("http://{http_addr}/stream/low32k.wav"),
            lossless_wav_url: format!("http://{http_addr}/stream/low32k.wav"),
            artwork_url: None,
        };
        assert!(matches!(
            renderer.load_and_play(&low32_stream, &policy).await,
            Err(ResonanceError::BitPerfectBlocked(_))
        ));

        // Even if track metadata claims 96 kHz while the actual decoded WAV is 32 kHz,
        //    res_renderer_stream_init inside the WASM plugin must enforce the 44.1 kHz floor
        let mut spoofed_low = make_plugin_track("spoofed.wav".into(), AudioCodec::Wav);
        spoofed_low.sample_rate = 96_000;
        spoofed_low.bit_depth = 24;
        let spoofed_stream = PlayableStream {
            track: spoofed_low,
            raw_stream_url: format!("http://{http_addr}/stream/low32k.wav"),
            lossless_wav_url: format!("http://{http_addr}/stream/low32k.wav"),
            artwork_url: None,
        };
        let spoofed_res = renderer.load_and_play(&spoofed_stream, &policy).await;
        assert!(
            matches!(spoofed_res, Err(ResonanceError::BitPerfectBlocked(_))),
            "expected BitPerfectBlocked for spoofed 32 kHz WAV, got: {spoofed_res:?}"
        );

        // 24-bit / 96 kHz WAV downsamples inside AirPlay WASM plugin to lossless 16-bit / 44.1 kHz ALAC
        let mut hi96 = make_plugin_track("hires96.wav".into(), AudioCodec::Wav);
        hi96.sample_rate = 96_000;
        hi96.bit_depth = 24;
        hi96.duration_ms = 45;
        let hi96_url = format!("http://{http_addr}/stream/hires96.wav");
        let hi96_stream = PlayableStream {
            track: hi96,
            raw_stream_url: hi96_url.clone(),
            lossless_wav_url: hi96_url,
            artwork_url: None,
        };
        let path96 = renderer.load_and_play(&hi96_stream, &policy).await.unwrap();
        assert_eq!(
            renderer.output_latency_ms(),
            2_000,
            "missing RTSP Audio-Latency header must fall back to the 2000 ms RAOP default"
        );
        assert!(
            matches!(path96.verdict, BitPerfectVerdict::EnhancedByPlugins { .. }),
            "Downsampled hi-res track MUST honestly mark Signal Path as EnhancedByPlugins, got {:?}",
            path96.verdict
        );
        assert_eq!(path96.output_format.codec, AudioCodec::Alac);
        assert_eq!(path96.output_format.sample_rate, 44_100);
        assert_eq!(path96.output_format.bit_depth, 16);
        assert_eq!(path96.hardware_clock_rate_hz, 44_100);
        assert!(path96.is_downsampling());
        assert!(
            path96.summary().starts_with("DOWNSAMPLED"),
            "Downsampled SignalPath summary must clearly report DOWNSAMPLED, got: {}",
            path96.summary()
        );
        assert!(
            path96
                .stages
                .iter()
                .any(|s| s.status == SignalStageStatus::Enhanced && s.detail.contains("44.1 kHz")),
            "Signal Path must include an Enhanced stage describing conversion to 44.1 kHz"
        );

        // Decode 4 full 352-frame RAOP ALAC packets (1408 stereo frames @ 44.1 kHz) via Symphonia
        const RAOP_FRAMES: usize = 352;
        let mut magic_cookie = [0u8; 24];
        magic_cookie[0..4].copy_from_slice(&(RAOP_FRAMES as u32).to_be_bytes());
        magic_cookie[5] = 16;
        magic_cookie[6] = 40;
        magic_cookie[7] = 10;
        magic_cookie[8] = 14;
        magic_cookie[9] = 2;
        magic_cookie[10..12].copy_from_slice(&255u16.to_be_bytes());
        magic_cookie[20..24].copy_from_slice(&44_100u32.to_be_bytes());

        let mut codec_params = CodecParameters::new();
        codec_params
            .for_codec(CODEC_TYPE_ALAC)
            .with_sample_rate(44_100)
            .with_extra_data(magic_cookie.to_vec().into_boxed_slice());
        let mut alac_dec = symphonia::default::get_codecs()
            .make(&codec_params, &DecoderOptions::default())
            .expect("create Symphonia ALAC decoder");

        let mut decoded_lr: Vec<i16> = Vec::new();
        let mut buf = [0u8; 4096];
        for _ in 0..4 {
            let (n, _) = tokio::time::timeout(
                std::time::Duration::from_secs(3),
                rtp_sock.recv_from(&mut buf),
            )
            .await
            .expect("receive downsampled RAOP RTP ALAC packet")
            .unwrap();
            assert!(n > 12);
            let pkt = Packet::new_from_slice(0, 0, RAOP_FRAMES as u64, &buf[12..n]);
            let decoded = alac_dec.decode(&pkt).expect("Symphonia decode downsampled ALAC");
            let mut sbuf = SampleBuffer::<i16>::new(decoded.capacity() as u64, *decoded.spec());
            sbuf.copy_interleaved_ref(decoded);
            decoded_lr.extend_from_slice(sbuf.samples());
        }
        renderer.stop().await.unwrap();

        // Skip initial filter transient (~64 frames) and analyze steady-state frames [100..1300]
        let mut sum_l_sq = 0.0f64;
        let mut sum_r_sq = 0.0f64;
        let mut dot_ref = 0.0f64;
        let mut ref_sq = 0.0f64;
        let start = 100usize;
        let end = 1300usize;
        for f in start..end {
            let l = (decoded_lr[f * 2] as f64) / 32_768.0;
            let r = (decoded_lr[f * 2 + 1] as f64) / 32_768.0;
            let t = (f as f64) / 44_100.0;
            let expected_l = 0.7 * (2.0 * std::f64::consts::PI * 1_000.0 * t).sin();
            sum_l_sq += l * l;
            sum_r_sq += r * r;
            dot_ref += l * expected_l;
            ref_sq += expected_l * expected_l;
        }
        let n_frames = (end - start) as f64;
        let rms_l = (sum_l_sq / n_frames).sqrt();
        let rms_r = (sum_r_sq / n_frames).sqrt();
        let corr = dot_ref / (sum_l_sq.sqrt() * ref_sq.sqrt());
        assert!(
            (rms_l - 0.7 / std::f64::consts::SQRT_2).abs() < 0.02,
            "1 kHz passband tone RMS mismatch after 96->44.1 downsample: got {rms_l:.4}"
        );
        assert!(
            corr > 0.999,
            "1 kHz passband tone correlation after 96->44.1 downsample must be >0.999, got {corr:.6}"
        );
        assert!(
            rms_r < 0.001,
            "30 kHz ultrasonic tone MUST be rejected by anti-aliasing filter (>60 dB), got RMS {rms_r:.6}"
        );

        // 24-bit / 44.1 kHz WAV applies TPDF word-length reduction without rate change
        let mut hi24_44 = make_plugin_track("hires24_44.wav".into(), AudioCodec::Wav);
        hi24_44.sample_rate = 44_100;
        hi24_44.bit_depth = 24;
        hi24_44.duration_ms = 24;
        let hi44_url = format!("http://{http_addr}/stream/hires24_44.wav");
        let hi44_stream = PlayableStream {
            track: hi24_44,
            raw_stream_url: hi44_url.clone(),
            lossless_wav_url: hi44_url,
            artwork_url: None,
        };
        let path44 = renderer.load_and_play(&hi44_stream, &policy).await.unwrap();
        assert!(matches!(path44.verdict, BitPerfectVerdict::EnhancedByPlugins { .. }));
        assert_eq!(path44.output_format.sample_rate, 44_100);
        assert_eq!(path44.output_format.bit_depth, 16);
        assert!(
            path44
                .stages
                .iter()
                .any(|s| s.detail.contains("zero sample-rate change")),
            "24-bit/44.1 kHz conversion should report TPDF word-length reduction without resampling"
        );
        renderer.stop().await.unwrap();

        rtsp_task.abort();
        http_srv.abort();
    }

    #[tokio::test]
    async fn test_source_plugins_verify_https_certs_by_default_and_allow_self_signed_opt_in() {
        use base64::Engine as _;
        use resonance_core::{AudioCodec, PluginSettingKind, UpdatePluginSettingsRequest};
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        // Every official music_source plugin declares `verify_tls` defaulting to `true`.
        for build_fn in [subsonic_rplugin, jellyfin_rplugin, emby_rplugin, plex_rplugin] {
            let pkg = parse_rplugin_bytes(&build_fn().unwrap()).unwrap();
            let tls_setting = pkg
                .manifest
                .settings
                .iter()
                .find(|s| s.key == "verify_tls")
                .unwrap_or_else(|| {
                    panic!("plugin {} missing verify_tls setting", pkg.manifest.id)
                });
            assert_eq!(tls_setting.kind, PluginSettingKind::Boolean);
            assert_eq!(tls_setting.default, serde_json::json!(true));
        }

        // Start a local HTTPS server using a self-signed ECDSA P-256 certificate.
        const TEST_CERT_DER_B64: &str = "MIIBmjCCAUGgAwIBAgIUTKJ4bZaDL/XirKQGvvxLHJe5jf4wCgYIKoZIzj0EAwIwFDESMBAGA1UEAwwJMTI3LjAuMC4xMCAXDTI2MTIyNzIwNDAxM1oYDzIxMjYxMjAzMjA0MDEzWjAUMRIwEAYDVQQDDAkxMjcuMC4wLjEwWTATBgcqhkjOPQIBBggqhkjOPQMBBwNCAASQ9ALUMVlAoh65U/wv2wsPWY3Z4qwUXdz68dJ8ZtRl7PWPpgX/Z8XBvX2UjHS1uxzd/CD1MYz/Puar2LGHjF9vo28wbTAdBgNVHQ4EFgQUPPWfVUAzXKp5PuhCg8OYsslhjswwHwYDVR0jBBgwFoAUPPWfVUAzXKp5PuhCg8OYsslhjswwDwYDVR0TAQH/BAUwAwEB/zAaBgNVHREEEzARhwR/AAABgglsb2NhbGhvc3QwCgYIKoZIzj0EAwIDRwAwRAIgQbUgozfNKTfBCfm4JMfR9h6+sapeSu2mf3PGp2Cf7FkCIDg+H4TkT4BOBS1tGhV5Q+dKyE2NIwbYHlASKE5ObBH/";
        const TEST_KEY_PKCS8_DER_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg2e/AN35Np4axpWvBBegbdM5XUXBtGRBFPo/thl8HUvahRANCAASQ9ALUMVlAoh65U/wv2wsPWY3Z4qwUXdz68dJ8ZtRl7PWPpgX/Z8XBvX2UjHS1uxzd/CD1MYz/Puar2LGHjF9v";

        let cert_der = base64::engine::general_purpose::STANDARD
            .decode(TEST_CERT_DER_B64)
            .unwrap();
        let key_der = base64::engine::general_purpose::STANDARD
            .decode(TEST_KEY_PKCS8_DER_B64)
            .unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
            )
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

        let raw_payload = b"fLaC-self-signed-lossless-bytes".to_vec();
        let payload_for_srv = raw_payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let https_task = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let acc = acceptor.clone();
                let audio = payload_for_srv.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acc.accept(tcp).await else {
                        return;
                    };
                    let mut buf = [0u8; 4096];
                    let Ok(n) = tls.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    if req.contains("/rest/stream") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/flac\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            audio.len()
                        );
                        let _ = tls.write_all(hdr.as_bytes()).await;
                        let _ = tls.write_all(&audio).await;
                    } else {
                        let body = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","type":"navidrome","serverVersion":"0.53.0"}}"#;
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = tls.write_all(hdr.as_bytes()).await;
                    }
                    let _ = tls.shutdown().await;
                });
            }
        });

        let (mgr, _tmp) = test_manager().await;
        let sub_bytes = subsonic_rplugin().unwrap();
        let info = mgr
            .install_from_bytes(&sub_bytes, true, false)
            .await
            .unwrap();
        assert_eq!(info.settings.get("verify_tls"), Some(&serde_json::json!(true)));

        let mut settings = serde_json::Map::new();
        settings.insert("server_url".into(), serde_json::json!(format!("https://{addr}")));
        settings.insert("auth_mode".into(), serde_json::json!("token_salt"));
        settings.insert("username".into(), serde_json::json!("demo"));
        settings.insert("password".into(), serde_json::json!("secret"));
        mgr.update_settings(
            "org.resonance.source.subsonic",
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

        let track = make_plugin_track(
            "plugin://org.resonance.source.subsonic/song-1".into(),
            AudioCodec::Flac,
        );

        // Default: self-signed HTTPS certificate MUST be rejected with a helpful hint
        let test_strict = mgr.test_source("org.resonance.source.subsonic").await;
        match test_strict {
            Ok(res) => {
                assert!(
                    !res.ok,
                    "self-signed HTTPS must fail when verify_tls=true: {res:?}"
                );
                assert!(
                    res.message.contains("Verify HTTPS Certificates")
                        || res.message.to_ascii_lowercase().contains("certificate"),
                    "unexpected error message: {}",
                    res.message
                );
            }
            Err(err) => {
                let msg = err.to_string();
                assert!(
                    msg.contains("Verify HTTPS Certificates")
                        || msg.to_ascii_lowercase().contains("certificate"),
                    "unexpected error: {msg}"
                );
            }
        }
        let stream_strict = mgr.fetch_plugin_track_bytes(&track).await;
        assert!(stream_strict.is_err());
        assert!(
            stream_strict
                .unwrap_err()
                .to_string()
                .contains("Verify HTTPS Certificates")
        );

        // Opt-in: disabling Verify HTTPS Certificates allows the self-signed HTTPS server
        let mut insecure_patch = serde_json::Map::new();
        insecure_patch.insert("verify_tls".into(), serde_json::json!(false));
        mgr.update_settings(
            "org.resonance.source.subsonic",
            UpdatePluginSettingsRequest {
                settings: insecure_patch,
                priority: None,
            },
        )
        .await
        .unwrap();

        let test_ok = mgr
            .test_source("org.resonance.source.subsonic")
            .await
            .unwrap();
        assert!(test_ok.ok, "expected self-signed test to succeed: {test_ok:?}");

        let (fetched_bytes, _) = mgr.fetch_plugin_track_bytes(&track).await.unwrap();
        assert_eq!(fetched_bytes, raw_payload);

        // Re-enabling Verify HTTPS Certificates immediately rejects the self-signed server again
        let mut strict_again = serde_json::Map::new();
        strict_again.insert("verify_tls".into(), serde_json::json!(true));
        mgr.update_settings(
            "org.resonance.source.subsonic",
            UpdatePluginSettingsRequest {
                settings: strict_again,
                priority: None,
            },
        )
        .await
        .unwrap();
        assert!(mgr.fetch_plugin_track_bytes(&track).await.is_err());

        https_task.abort();
    }

    #[tokio::test]
    async fn test_software_volume_survives_bit_perfect_roundtrip_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("plugins.db");
        let plugins_dir = dir.path().join("plugins");
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: plugins_dir.clone(),
            strict_bit_perfect_mode: true,
            ..Default::default()
        };

        let db = Database::connect(&db_path).await.unwrap();
        let (tx, _) = broadcast::channel(64);
        let mgr = PluginManager::new(db.clone(), cfg.clone(), tx.clone())
            .await
            .unwrap();

        let sw_bytes = reference_plugins::software_volume_rplugin().unwrap();
        let sw = mgr
            .install_from_bytes(&sw_bytes, false, false)
            .await
            .unwrap();

        // Allow DSP on a local zone, then turn global Bit-Perfect Mode back on
        let zone_id = "alsa-hw:1,0";
        let st_allowed = mgr.set_zone_bit_perfect_mode(zone_id, false).await.unwrap();
        assert!(!st_allowed.bit_perfect_mode);
        assert!(st_allowed.signal_path_bit_perfect);

        mgr.set_bit_perfect_mode(true).await.unwrap();

        // Simulate a server restart while strict Bit-Perfect Mode is active
        let mgr2 = PluginManager::new(db.clone(), cfg.clone(), tx.clone())
            .await
            .unwrap();
        mgr2.enable_plugin(&sw.id, true).await.unwrap();

        let zone_pipe = mgr2.zone_pipeline(zone_id);
        assert_eq!(zone_pipe.software_volume(), Some(80));
        assert_eq!(zone_pipe.software_muted(), Some(false));
        let zst = mgr2.get_zone_dsp_status(zone_id).await.unwrap();
        assert!(!zst.bit_perfect_mode);
        assert!(!zst.signal_path_bit_perfect);

        // Simulate a legacy DB that had a stale bit_perfect_mode=1 row on an empty-chain zone
        // alongside strict_bit_perfect_mode=true
        mgr2.set_bit_perfect_mode(true).await.unwrap();
        db.set_zone_dsp_bit_perfect(zone_id, true).await.unwrap();

        let mgr3 = PluginManager::new(db.clone(), cfg, tx).await.unwrap();
        assert_eq!(mgr3.zone_pipeline(zone_id).software_volume(), None);

        mgr3.enable_plugin(&sw.id, true).await.unwrap();
        assert_eq!(mgr3.zone_pipeline(zone_id).software_volume(), Some(80));
        let zst3 = mgr3.get_zone_dsp_status(zone_id).await.unwrap();
        assert!(!zst3.bit_perfect_mode);
        assert!(!zst3.signal_path_bit_perfect);

        // Disabling Software Volume restores bit-perfect signal path without falsely locking zone
        mgr3.disable_plugin(&sw.id).await.unwrap();
        assert_eq!(mgr3.zone_pipeline(zone_id).software_volume(), None);
        let zst_idle = mgr3.get_zone_dsp_status(zone_id).await.unwrap();
        assert!(zst_idle.signal_path_bit_perfect);
        assert!(!zst_idle.bit_perfect_mode);
    }

    #[tokio::test]
    async fn test_subsonic_large_catalog_sync_stays_well_within_fuel_budget() {
        use axum::{Router, extract::Query, routing::get};
        use serde_json::Value;
        use std::collections::HashMap;

        const TOTAL_ALBUMS: usize = 20;
        const TRACKS_PER_ALBUM: usize = 16;

        let app = Router::new()
            .route(
                "/rest/ping",
                get(|| async {
                    axum::Json(json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "type": "navidrome",
                            "serverVersion": "0.55.0",
                            "openSubsonic": true
                        }
                    }))
                }),
            )
            .route(
                "/rest/getAlbumList2",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let offset = q.get("offset").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
                    let size = q.get("size").and_then(|s| s.parse::<usize>().ok()).unwrap_or(8);
                    let end = (offset + size).min(TOTAL_ALBUMS);
                    let albums: Vec<Value> = (offset..end)
                        .map(|i| {
                            json!({
                                "id": format!("alb-{i:03}"),
                                "name": format!("Reference Session Vol. {i:03}"),
                                "artist": format!("Ensemble {i:02}"),
                                "displayArtist": format!("Ensemble {i:02}"),
                                "genre": "Jazz",
                                "year": 2020 + (i % 6),
                                "songCount": TRACKS_PER_ALBUM,
                                "duration": TRACKS_PER_ALBUM * 240,
                                "coverArt": format!("al-cov-{i:03}")
                            })
                        })
                        .collect();
                    axum::Json(json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "albumList2": { "album": albums }
                        }
                    }))
                }),
            )
            .route(
                "/rest/getAlbum",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let alb_id = q.get("id").cloned().unwrap_or_default();
                    let songs: Vec<Value> = (0..TRACKS_PER_ALBUM)
                        .map(|t| {
                            json!({
                                "id": format!("{alb_id}-trk-{t:02}"),
                                "title": format!("Movement {t:02} (High-Resolution Master)"),
                                "album": format!("Album {alb_id}"),
                                "artist": "Chamber Ensemble",
                                "displayArtist": "Chamber Ensemble feat. Soloist",
                                "albumArtist": "Chamber Ensemble",
                                "track": t + 1,
                                "discNumber": 1,
                                "year": 2024,
                                "genre": "Classical",
                                "duration": 245,
                                "size": 52_428_800u64,
                                "suffix": "flac",
                                "contentType": "audio/flac",
                                "bitRate": 2822,
                                "samplingRate": 96000,
                                "bitDepth": 24,
                                "channelCount": 2,
                                "musicBrainzId": "00000000-1111-2222-3333-444444444444",
                                "replayGain": {
                                    "trackGain": -4.2,
                                    "albumGain": -3.8,
                                    "trackPeak": 0.98,
                                    "albumPeak": 0.99
                                },
                                "genres": [{ "name": "Classical" }, { "name": "Chamber" }],
                                "artists": [{ "id": "ar-1", "name": "Chamber Ensemble" }],
                                "albumArtists": [{ "id": "ar-1", "name": "Chamber Ensemble" }]
                            })
                        })
                        .collect();
                    axum::Json(json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "album": {
                                "id": alb_id,
                                "name": format!("Album {alb_id}"),
                                "artist": "Chamber Ensemble",
                                "genre": "Classical",
                                "year": 2024,
                                "song": songs
                            }
                        }
                    }))
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("plugins.db")).await.unwrap();
        let (tx, _) = broadcast::channel(64);
        // Even under a tight 100M RPC fuel cap (lower than the 500M default), syncing 20 rich
        // albums across multiple pages must succeed without exhausting WASM fuel.
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: dir.path().join("plugins"),
            strict_bit_perfect_mode: true,
            max_rpc_fuel_per_call: 100_000_000,
            ..Default::default()
        };
        let mgr = PluginManager::new(db, cfg, tx).await.unwrap();
        let pkg = subsonic_rplugin().unwrap();
        let info = mgr.install_from_bytes(&pkg, true, false).await.unwrap();

        let mut settings = serde_json::Map::new();
        settings.insert("server_url".into(), json!(format!("http://{addr}")));
        settings.insert("auth_mode".into(), json!("token_salt"));
        settings.insert("username".into(), json!("listener"));
        settings.insert("password".into(), json!("secret-pass"));
        settings.insert("lossless_only".into(), json!(true));
        mgr.update_settings(
            &info.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

        let test_res = mgr.test_source(&info.id).await.unwrap();
        assert!(test_res.ok, "test_source failed: {test_res:?}");

        let report = mgr.sync_source(&info.id).await.unwrap();
        assert!(
            report.errors.is_empty(),
            "unexpected sync errors: {:?}",
            report.errors
        );
        assert_eq!(report.synced_albums, TOTAL_ALBUMS);
        assert_eq!(report.synced_tracks, TOTAL_ALBUMS * TRACKS_PER_ALBUM);

        srv.abort();
    }

    #[tokio::test]
    async fn test_jellyfin_emby_plex_large_multipage_catalog_sync_within_fuel_budget() {
        use axum::{
            Router,
            extract::Query,
            routing::{get, post},
        };
        use serde_json::Value;
        use std::collections::HashMap;

        const TOTAL_TRACKS: usize = 250;

        let jf_emby_app = Router::new()
            .route(
                "/Users/AuthenticateByName",
                post(|| async {
                    axum::Json(json!({
                        "AccessToken": "jf-tok-large",
                        "User": { "Id": "u-large", "Name": "audiophile" }
                    }))
                }),
            )
            .route(
                "/emby/Users/AuthenticateByName",
                post(|| async {
                    axum::Json(json!({
                        "AccessToken": "emby-tok-large",
                        "User": { "Id": "u-large", "Name": "audiophile" }
                    }))
                }),
            )
            .route(
                "/System/Info",
                get(|| async {
                    axum::Json(json!({ "ServerName": "Jellyfin Large", "Version": "10.10.0" }))
                }),
            )
            .route(
                "/emby/System/Info",
                get(|| async {
                    axum::Json(json!({ "ServerName": "Emby Large", "Version": "4.8.10" }))
                }),
            )
            .route(
                "/Users/u-large/Items",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let start = q.get("StartIndex").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
                    let limit = q.get("Limit").and_then(|s| s.parse::<usize>().ok()).unwrap_or(100);
                    let end = (start + limit).min(TOTAL_TRACKS);
                    let items: Vec<Value> = (start..end)
                        .map(|i| {
                            json!({
                                "Id": format!("jf-trk-{i:04}"),
                                "Name": format!("Studio Master Track {i:04}"),
                                "Album": format!("Studio Album {:02}", i / 10),
                                "AlbumArtist": format!("Artist {:02}", i / 25),
                                "Artists": [format!("Artist {:02}", i / 25)],
                                "IndexNumber": (i % 10) + 1,
                                "ParentIndexNumber": 1,
                                "ProductionYear": 2023,
                                "Genres": ["Jazz", "Acoustic"],
                                "RunTimeTicks": 2_400_000_000u64,
                                "MediaSources": [{
                                    "Id": format!("src-{i:04}"),
                                    "Container": "flac",
                                    "Size": 48_000_000u64,
                                    "Bitrate": 2_822_000u64,
                                    "MediaStreams": [{
                                        "Type": "Audio",
                                        "Codec": "flac",
                                        "SampleRate": 96000,
                                        "BitDepth": 24,
                                        "Channels": 2,
                                        "ChannelLayout": "stereo",
                                        "Title": "FLAC 24-bit 96kHz Stereo"
                                    }]
                                }]
                            })
                        })
                        .collect();
                    axum::Json(json!({
                        "TotalRecordCount": TOTAL_TRACKS,
                        "Items": items
                    }))
                }),
            )
            .route(
                "/emby/Users/u-large/Items",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let start = q.get("StartIndex").and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
                    let limit = q.get("Limit").and_then(|s| s.parse::<usize>().ok()).unwrap_or(100);
                    let end = (start + limit).min(TOTAL_TRACKS);
                    let items: Vec<Value> = (start..end)
                        .map(|i| {
                            json!({
                                "Id": format!("emby-trk-{i:04}"),
                                "Name": format!("Emby Lossless Track {i:04}"),
                                "Album": format!("Emby Album {:02}", i / 10),
                                "AlbumArtist": format!("Emby Artist {:02}", i / 25),
                                "Artists": [format!("Emby Artist {:02}", i / 25)],
                                "IndexNumber": (i % 10) + 1,
                                "ParentIndexNumber": 1,
                                "ProductionYear": 2022,
                                "Genres": ["Classical"],
                                "RunTimeTicks": 2_100_000_000u64,
                                "MediaSources": [{
                                    "Id": format!("esrc-{i:04}"),
                                    "Container": "flac",
                                    "Size": 42_000_000u64,
                                    "MediaStreams": [{
                                        "Type": "Audio",
                                        "Codec": "flac",
                                        "SampleRate": 192000,
                                        "BitDepth": 24,
                                        "Channels": 2
                                    }]
                                }]
                            })
                        })
                        .collect();
                    axum::Json(json!({
                        "TotalRecordCount": TOTAL_TRACKS,
                        "Items": items
                    }))
                }),
            );

        let jf_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let jf_addr = jf_listener.local_addr().unwrap();
        let jf_srv = tokio::spawn(async move {
            let _ = axum::serve(jf_listener, jf_emby_app).await;
        });

        let plex_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let plex_addr = plex_listener.local_addr().unwrap();
        let plex_url = format!("http://{plex_addr}");
        let plex_url_for_res = plex_url.clone();
        let plex_app = Router::new()
            .route(
                "/api/v2/pins",
                post(|| async {
                    (
                        axum::http::StatusCode::CREATED,
                        axum::Json(json!({ "id": 112233, "code": "ABCD" })),
                    )
                }),
            )
            .route(
                "/api/v2/pins/{pin_id}",
                get(|| async {
                    axum::Json(json!({
                        "id": 112233,
                        "code": "ABCD",
                        "authToken": "plex-large-acct-token"
                    }))
                }),
            )
            .route(
                "/api/v2/user",
                get(|| async { axum::Json(json!({ "username": "large_lib_user" })) }),
            )
            .route(
                "/api/v2/resources",
                get(move || {
                    let uri = plex_url_for_res.clone();
                    async move {
                        axum::Json(json!([{
                            "name": "Plex Large",
                            "provides": "server",
                            "accessToken": "plex-large-server-token",
                            "connections": [{ "uri": uri, "local": true, "relay": false }]
                        }]))
                    }
                }),
            )
            .route(
                "/",
                get(|| async {
                    axum::Json(json!({
                        "MediaContainer": { "friendlyName": "Plex Large", "version": "1.41.0" }
                    }))
                }),
            )
            .route(
                "/library/sections",
                get(|| async {
                    axum::Json(json!({
                        "MediaContainer": {
                            "Directory": [{ "key": "7", "type": "artist", "title": "Lossless Music" }]
                        }
                    }))
                }),
            )
            .route(
                "/library/sections/7/all",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let start = q
                        .get("X-Plex-Container-Start")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(0);
                    let size = q
                        .get("X-Plex-Container-Size")
                        .and_then(|s| s.parse::<usize>().ok())
                        .unwrap_or(100);
                    let end = (start + size).min(TOTAL_TRACKS);
                    let metadata: Vec<Value> = (start..end)
                        .map(|i| {
                            json!({
                                "ratingKey": format!("plex-{i:04}"),
                                "title": format!("Plex Master Track {i:04}"),
                                "parentTitle": format!("Plex Album {:02}", i / 10),
                                "grandparentTitle": format!("Plex Artist {:02}", i / 25),
                                "index": (i % 10) + 1,
                                "parentIndex": 1,
                                "year": 2024,
                                "duration": 240_000u64,
                                "Media": [{
                                    "audioCodec": "flac",
                                    "audioChannels": 2,
                                    "bitrate": 2822,
                                    "Part": [{
                                        "key": format!("/library/parts/{i}/file.flac"),
                                        "size": 50_000_000u64,
                                        "container": "flac",
                                        "Stream": [{
                                            "streamType": 2,
                                            "codec": "flac",
                                            "samplingRate": 96000,
                                            "bitDepth": 24,
                                            "channels": 2
                                        }]
                                    }]
                                }]
                            })
                        })
                        .collect();
                    axum::Json(json!({
                        "MediaContainer": {
                            "totalSize": TOTAL_TRACKS,
                            "size": metadata.len(),
                            "Metadata": metadata
                        }
                    }))
                }),
            );

        let plex_srv = tokio::spawn(async move {
            let _ = axum::serve(plex_listener, plex_app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("plugins.db")).await.unwrap();
        let (tx, _) = broadcast::channel(64);
        // Tight 100M fuel cap (5x below default 500M) proves large catalogs stay well within headroom.
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: dir.path().join("plugins"),
            strict_bit_perfect_mode: true,
            max_rpc_fuel_per_call: 100_000_000,
            ..Default::default()
        };
        let mgr = PluginManager::new(db, cfg, tx).await.unwrap();

        // Jellyfin 250-track sync
        let jf = mgr
            .install_from_bytes(&jellyfin_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut jf_s = serde_json::Map::new();
        jf_s.insert("server_url".into(), json!(format!("http://{jf_addr}")));
        jf_s.insert("username".into(), json!("audiophile"));
        jf_s.insert("password".into(), json!("secret"));
        mgr.update_settings(&jf.id, UpdatePluginSettingsRequest { settings: jf_s, priority: None })
            .await
            .unwrap();
        let jf_rep = mgr.sync_source(&jf.id).await.unwrap();
        assert!(jf_rep.errors.is_empty(), "Jellyfin errors: {:?}", jf_rep.errors);
        assert_eq!(jf_rep.synced_tracks, TOTAL_TRACKS);

        // Emby 250-track sync
        let emby = mgr
            .install_from_bytes(&emby_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut emby_s = serde_json::Map::new();
        emby_s.insert("server_url".into(), json!(format!("http://{jf_addr}")));
        emby_s.insert("username".into(), json!("audiophile"));
        emby_s.insert("password".into(), json!("secret"));
        mgr.update_settings(&emby.id, UpdatePluginSettingsRequest { settings: emby_s, priority: None })
            .await
            .unwrap();
        let emby_rep = mgr.sync_source(&emby.id).await.unwrap();
        assert!(emby_rep.errors.is_empty(), "Emby errors: {:?}", emby_rep.errors);
        assert_eq!(emby_rep.synced_tracks, TOTAL_TRACKS);

        // Plex 250-track sync (via PIN sign-in + auto-discovery)
        let plex = mgr
            .install_from_bytes(&plex_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut plex_s = serde_json::Map::new();
        plex_s.insert("plex_auth_base".into(), json!(plex_url));
        mgr.update_settings(&plex.id, UpdatePluginSettingsRequest { settings: plex_s, priority: None })
            .await
            .unwrap();
        let pin_start = mgr
            .execute_plugin_ui_action(
                &plex.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "plex_pin_start".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(pin_start.ok, "plex_pin_start failed: {}", pin_start.message);
        let pin_done = mgr
            .execute_plugin_ui_action(
                &plex.id,
                resonance_core::PluginUiActionRequest {
                    action_id: "plex_pin_complete".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(pin_done.ok, "plex_pin_complete failed: {}", pin_done.message);
        let plex_rep = mgr.sync_source(&plex.id).await.unwrap();
        assert!(plex_rep.errors.is_empty(), "Plex errors: {:?}", plex_rep.errors);
        assert_eq!(plex_rep.synced_tracks, TOTAL_TRACKS);

        jf_srv.abort();
        plex_srv.abort();
    }

    #[tokio::test]
    async fn test_heavy_dsp_plugins_and_chained_oversized_packets_stay_within_fuel_and_memory() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("plugins.db")).await.unwrap();
        let (tx, _) = broadcast::channel(64);
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: dir.path().join("plugins"),
            strict_bit_perfect_mode: false,
            ..Default::default()
        };
        let mgr = PluginManager::new(db, cfg, tx).await.unwrap();

        let peq = mgr
            .install_from_bytes(&parametric_eq_rplugin().unwrap(), false, true)
            .await
            .unwrap();
        let conv = mgr
            .install_from_bytes(&convolution_rplugin().unwrap(), false, true)
            .await
            .unwrap();
        let up = mgr
            .install_from_bytes(&upsampler_rplugin().unwrap(), false, true)
            .await
            .unwrap();
        let swvol = mgr
            .install_from_bytes(&software_volume_rplugin().unwrap(), false, true)
            .await
            .unwrap();

        let zone = "zone-heavy-dsp";

        // Attach a heavy 4-stage chain: 2x Upsampler -> 10-Band Parametric EQ -> 8192-tap Convolution -> Software Volume
        let _ = mgr
            .add_zone_dsp_instance(
                zone,
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: up.id.clone(),
                    label: Some("2x Upsampler".into()),
                    enabled: true,
                    settings: serde_json::Map::new(),
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();

        let mut peq_settings = serde_json::Map::new();
        for b in 1..=10 {
            peq_settings.insert(format!("b{b}_enabled"), json!(true));
            peq_settings.insert(format!("b{b}_gain"), json!(if b % 2 == 0 { 3.5 } else { -2.5 }));
            peq_settings.insert(format!("b{b}_q"), json!(1.4));
        }
        let st_peq = mgr
            .add_zone_dsp_instance(
                zone,
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: peq.id.clone(),
                    label: Some("10-Band PEQ".into()),
                    enabled: true,
                    settings: peq_settings,
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();
        let peq_inst_id = st_peq.instances.last().unwrap().instance_id.clone();

        // Exercise interactive UI curve evaluation + auto_headroom on the 10-band EQ
        let eval = mgr
            .evaluate_zone_dsp_ui(
                zone,
                &peq_inst_id,
                resonance_core::PluginUiEvaluateRequest {
                    settings: None,
                    sample_rate: Some(192_000),
                },
            )
            .await
            .unwrap();
        assert!(!eval.plots.is_empty());
        let headroom = mgr
            .execute_zone_dsp_ui_action(
                zone,
                &peq_inst_id,
                resonance_core::PluginUiActionRequest {
                    action_id: "auto_headroom".into(),
                    input_text: None,
                },
            )
            .await
            .unwrap();
        assert!(headroom.ok);

        // Attach 8,192-tap stereo WAV IR to Convolution stage
        let st_conv = mgr
            .add_zone_dsp_instance(
                zone,
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: conv.id.clone(),
                    label: Some("Room Convolution".into()),
                    enabled: true,
                    settings: serde_json::Map::new(),
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();
        let conv_inst_id = st_conv.instances.last().unwrap().instance_id.clone();

        // Build a valid 8,192-tap stereo 16-bit PCM WAV impulse response (identity + decay tail)
        let taps = 8192usize;
        let data_bytes = (taps * 4) as u32;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&2u16.to_le_bytes()); // stereo
        wav.extend_from_slice(&96_000u32.to_le_bytes());
        wav.extend_from_slice(&(96_000u32 * 4).to_le_bytes());
        wav.extend_from_slice(&4u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..taps {
            let sample: i16 = if i == 0 {
                16_384
            } else if i == 64 {
                4_096
            } else {
                0
            };
            wav.extend_from_slice(&sample.to_le_bytes());
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        mgr.upload_zone_dsp_blob(
            zone,
            &conv_inst_id,
            "ir_file",
            resonance_core::UploadPluginBlobRequest {
                filename: "room_8192.wav".into(),
                data_base64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    &wav,
                ),
            },
        )
        .await
        .unwrap();

        let _ = mgr
            .add_zone_dsp_instance(
                zone,
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: swvol.id.clone(),
                    label: Some("Software Volume".into()),
                    enabled: true,
                    settings: serde_json::Map::new(),
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();

        let pipe = mgr.zone_pipeline(zone);
        pipe.prepare_stream(96_000, 2, 24).unwrap();
        assert_eq!(pipe.active_stages().len(), 4);

        // Feed an oversized 8,192-frame 96 kHz stereo packet -> 16,384 output frames at 192 kHz
        // Sub-block chunking (MAX_DSP_BLOCK_FRAMES=2048) ensures zero fuel traps or buffer overflows.
        let in_frames = 8192usize;
        let mut input = Vec::with_capacity(in_frames * 2);
        for i in 0..in_frames {
            let v = 0.25 * (2.0 * std::f64::consts::PI * 1000.0 * (i as f64) / 96_000.0).sin();
            input.push(v);
            input.push(v);
        }
        let mut output = Vec::new();
        let (out_ch, out_rate) = pipe
            .process_or_transform_f64(&input, 2, 96_000, &mut output)
            .unwrap();
        assert_eq!(out_ch, 2);
        assert_eq!(out_rate, 192_000);
        assert_eq!(output.len(), in_frames * 2 * 2);
        assert!(output.iter().all(|v| v.is_finite()));
        assert!(output.iter().any(|v| v.abs() > 1e-4));
        // All 4 stages must still be active (zero fault auto-disables).
        assert_eq!(pipe.active_stages().len(), 4);

        // Also stress 10-Band Parametric EQ alone with 8-channel 8,192-frame 384 kHz surround packet
        let zone_8ch = "zone-8ch-peq";
        let _ = mgr
            .add_zone_dsp_instance(
                zone_8ch,
                resonance_core::AddZoneDspInstanceRequest {
                    plugin_id: peq.id.clone(),
                    label: Some("8ch PEQ".into()),
                    enabled: true,
                    settings: serde_json::Map::new(),
                    allow_non_bit_perfect: true,
                },
            )
            .await
            .unwrap();
        let pipe_8ch = mgr.zone_pipeline(zone_8ch);
        pipe_8ch.prepare_stream(384_000, 8, 24).unwrap();
        let mut buf_8ch = vec![0.1_f64; 8192 * 8];
        pipe_8ch
            .process_interleaved_f64(&mut buf_8ch, 8, 384_000)
            .unwrap();
        assert_eq!(pipe_8ch.active_stages().len(), 1);
        assert!(buf_8ch.iter().all(|v| v.is_finite()));
    }

    #[tokio::test]
    async fn test_official_plugin_auto_upgrades_preserving_settings_and_fuel_trap_reports_budget() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("plugins.db")).await.unwrap();
        let (tx, _) = broadcast::channel(64);
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: dir.path().join("plugins"),
            strict_bit_perfect_mode: true,
            max_rpc_fuel_per_call: 500_000,
            ..Default::default()
        };
        let mgr = PluginManager::new(db.clone(), cfg.clone(), tx.clone())
            .await
            .unwrap();

        // Install official Subsonic plugin and save custom user settings + secret password
        let sub_pkg = subsonic_rplugin().unwrap();
        let installed = mgr.install_from_bytes(&sub_pkg, true, false).await.unwrap();
        let mut s = serde_json::Map::new();
        s.insert("server_url".into(), json!("https://music.example.test"));
        s.insert("username".into(), json!("alice"));
        s.insert("password".into(), json!("super-secret-pass"));
        mgr.update_settings(
            &installed.id,
            UpdatePluginSettingsRequest {
                settings: s,
                priority: Some(42),
            },
        )
        .await
        .unwrap();

        // Simulate an older persisted digest in SQLite so startup triggers automatic bundled upgrade
        let mut stale_manifest = parse_rplugin_bytes(&sub_pkg).unwrap().manifest;
        stale_manifest.version = "0.9.0".into();
        let pkg_path = dir
            .path()
            .join("plugins")
            .join(format!("{}.rplugin", installed.id));
        db.upsert_plugin(
            &stale_manifest,
            &pkg_path.to_string_lossy(),
            "stale-digest-0000",
            true,
            42,
        )
        .await
        .unwrap();

        let mgr2 = PluginManager::new(db.clone(), cfg.clone(), tx.clone())
            .await
            .unwrap();
        let refreshed = mgr2.get_plugin_info(&installed.id).unwrap();
        assert_eq!(refreshed.version, "1.0.0");
        assert!(refreshed.enabled);
        assert_eq!(refreshed.priority, 42);
        assert_eq!(
            refreshed.settings.get("server_url").and_then(|v| v.as_str()),
            Some("https://music.example.test")
        );
        assert_eq!(
            refreshed.settings.get("username").and_then(|v| v.as_str()),
            Some("alice")
        );
        assert!(refreshed.configured_secrets.contains(&"password".to_string()));

        // Verify a third-party plugin exhausting RPC fuel receives a clear diagnostic with budget
        let loop_wat = r#"
            (module
              (memory (export "memory") 1)
              (func (export "res_api_version") (result i32) i32.const 1)
              (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
              (func (export "res_source_call") (param i32 i32) (result i64)
                (loop $spin (br $spin))
                i64.const 0)
            )
        "#;
        let loop_manifest = r#"
id = "com.example.fuel-spinner"
name = "Fuel Spinner"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Exhausts RPC fuel to verify diagnostic message"
capabilities = ["music_source"]
affects_bit_perfect = false

[limits]
max_memory_mb = 8
max_fuel_per_call = 500000
"#;
        let loop_rplugin =
            build_rplugin_bytes(loop_manifest, &wat::parse_str(loop_wat).unwrap(), &[]).unwrap();
        let spinner = mgr2
            .install_from_bytes(&loop_rplugin, true, false)
            .await
            .unwrap();
        let err = mgr2.test_source(&spinner.id).await.unwrap_err().to_string();
        assert!(
            err.contains("fuel budget: 500000"),
            "expected actionable fuel budget diagnostic, got: {err}"
        );
    }

    #[tokio::test]
    async fn test_source_sync_incremental_full_resync_pruning_idempotency_and_cancellation() {
        use axum::{
            Router,
            extract::Query,
            routing::{get, post},
        };
        use resonance_core::{PluginSourceSyncMode, PluginSourceSyncState};
        use serde_json::Value;
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex};

        let catalog: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(
            (0..20)
                .map(|i| (format!("jf-{i:04}"), format!("Track {i:04}")))
                .collect(),
        ));
        let page_delay_ms = Arc::new(AtomicUsize::new(0));
        let page_fetches = Arc::new(AtomicUsize::new(0));

        let cat_route = Arc::clone(&catalog);
        let delay_route = Arc::clone(&page_delay_ms);
        let fetches_route = Arc::clone(&page_fetches);
        let app = Router::new()
            .route(
                "/Users/AuthenticateByName",
                post(|| async {
                    axum::Json(json!({
                        "AccessToken": "jf-sync-tok",
                        "User": { "Id": "user-1", "Name": "syncer" }
                    }))
                }),
            )
            .route(
                "/System/Info",
                get(|| async {
                    axum::Json(json!({ "ServerName": "SyncTest", "Version": "10.9.0" }))
                }),
            )
            .route(
                "/Users/user-1/Items",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let cat = Arc::clone(&cat_route);
                    let delay = Arc::clone(&delay_route);
                    let fetches = Arc::clone(&fetches_route);
                    async move {
                        fetches.fetch_add(1, Ordering::SeqCst);
                        let d = delay.load(Ordering::SeqCst);
                        if d > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(d as u64)).await;
                        }
                        let start = q
                            .get("StartIndex")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(0);
                        let limit = q
                            .get("Limit")
                            .and_then(|s| s.parse::<usize>().ok())
                            .unwrap_or(100)
                            .min(10); // Force multi-page pagination
                        let snapshot = cat.lock().unwrap().clone();
                        let total = snapshot.len();
                        let end = (start + limit).min(total);
                        let items: Vec<Value> = snapshot[start..end]
                            .iter()
                            .enumerate()
                            .map(|(offset, (id, title))| {
                                let idx = start + offset;
                                json!({
                                    "Id": id,
                                    "Name": title,
                                    "Album": "Sync Album",
                                    "AlbumArtist": "Sync Artist",
                                    "Artists": ["Sync Artist"],
                                    "IndexNumber": (idx as u32) + 1,
                                    "ParentIndexNumber": 1,
                                    "ProductionYear": 2024,
                                    "RunTimeTicks": 1_800_000_000u64,
                                    "MediaSources": [{
                                        "Container": "flac",
                                        "Size": 25_000_000u64,
                                        "MediaStreams": [{
                                            "Type": "Audio",
                                            "Codec": "flac",
                                            "SampleRate": 44100,
                                            "BitDepth": 16,
                                            "Channels": 2
                                        }]
                                    }]
                                })
                            })
                            .collect();
                        axum::Json(json!({
                            "TotalRecordCount": total,
                            "Items": items
                        }))
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("plugins.db")).await.unwrap();
        let (tx, _) = broadcast::channel(64);
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: dir.path().join("plugins"),
            strict_bit_perfect_mode: true,
            ..Default::default()
        };
        let mgr = PluginManager::new(db.clone(), cfg, tx).await.unwrap();
        let jf = mgr
            .install_from_bytes(&jellyfin_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut s = serde_json::Map::new();
        s.insert("server_url".into(), json!(format!("http://{addr}")));
        s.insert("username".into(), json!("syncer"));
        s.insert("password".into(), json!("secret"));
        mgr.update_settings(
            &jf.id,
            UpdatePluginSettingsRequest {
                settings: s,
                priority: None,
            },
        )
        .await
        .unwrap();

        let rep1 = mgr
            .sync_source_with_mode(&jf.id, PluginSourceSyncMode::Incremental)
            .await
            .unwrap();
        assert_eq!(rep1.mode, PluginSourceSyncMode::Incremental);
        assert_eq!(rep1.new_tracks, 20);
        assert_eq!(rep1.skipped_tracks, 0);
        assert_eq!(rep1.updated_tracks, 0);
        assert_eq!(rep1.removed_tracks, 0);
        assert!(!rep1.cancelled);

        {
            let mut c = catalog.lock().unwrap();
            for i in 20..25 {
                c.push((format!("jf-{i:04}"), format!("Track {i:04}")));
            }
        }
        let rep2 = mgr
            .sync_source_with_mode(&jf.id, PluginSourceSyncMode::Incremental)
            .await
            .unwrap();
        assert_eq!(rep2.new_tracks, 5);
        assert_eq!(rep2.skipped_tracks, 20);
        assert_eq!(rep2.updated_tracks, 0);
        assert_eq!(rep2.removed_tracks, 0);
        assert_eq!(db.list_plugin_track_paths(&jf.id).await.unwrap().len(), 25);

        {
            let mut c = catalog.lock().unwrap();
            c.truncate(22);
            c[0].1 = "Track 0000 (Remastered)".into();
        }
        let rep3 = mgr
            .sync_source_with_mode(&jf.id, PluginSourceSyncMode::Full)
            .await
            .unwrap();
        assert_eq!(rep3.mode, PluginSourceSyncMode::Full);
        assert_eq!(rep3.new_tracks, 0);
        assert_eq!(rep3.updated_tracks, 22);
        assert_eq!(rep3.skipped_tracks, 0);
        assert_eq!(rep3.removed_tracks, 3);
        assert_eq!(db.list_plugin_track_paths(&jf.id).await.unwrap().len(), 22);

        {
            let mut c = catalog.lock().unwrap();
            c.clear();
            for i in 0..80 {
                c.push((format!("jf-{i:04}"), format!("Track {i:04}")));
            }
        }
        page_delay_ms.store(120, Ordering::SeqCst);
        page_fetches.store(0, Ordering::SeqCst);

        let st_start = mgr
            .start_source_sync(&jf.id, PluginSourceSyncMode::Full)
            .unwrap();
        assert_eq!(st_start.state, PluginSourceSyncState::Running);
        assert_eq!(st_start.mode, PluginSourceSyncMode::Full);

        // Second start while running MUST be a no-op returning the same active job (preserving original Full mode!)
        let st_dup = mgr
            .start_source_sync(&jf.id, PluginSourceSyncMode::Incremental)
            .unwrap();
        assert_eq!(st_dup.state, PluginSourceSyncState::Running);
        assert_eq!(st_dup.mode, PluginSourceSyncMode::Full);
        assert_eq!(st_dup.started_at, st_start.started_at);

        // Wait briefly for at least 1 page to process, then verify live progress is visible on PluginInfo too
        tokio::time::sleep(std::time::Duration::from_millis(180)).await;
        let info_live = mgr.get_plugin_info(&jf.id).unwrap();
        let live_st = info_live.sync_status.expect("live sync_status present");
        assert!(live_st.state.is_active());

        // Stop the ongoing sync cleanly
        let st_stopping = mgr.stop_source_sync(&jf.id).unwrap();
        assert!(matches!(
            st_stopping.state,
            PluginSourceSyncState::Stopping | PluginSourceSyncState::Cancelled
        ));

        // Wait for cancellation to settle
        let mut final_st = mgr.get_source_sync_status(&jf.id).unwrap();
        for _ in 0..40 {
            if !final_st.state.is_active() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            final_st = mgr.get_source_sync_status(&jf.id).unwrap();
        }
        assert_eq!(final_st.state, PluginSourceSyncState::Cancelled);
        assert!(final_st.last_report.as_ref().unwrap().cancelled);
        // Cancelled Full Resync must NEVER prune existing database tracks
        assert_eq!(final_st.removed_tracks, 0);
        assert!(db.list_plugin_track_paths(&jf.id).await.unwrap().len() >= 22);
        // Cancelled early -> fetched fewer than all 8 pages
        assert!(page_fetches.load(Ordering::SeqCst) < 8);

        srv.abort();
    }

    #[tokio::test]
    async fn test_subsonic_box_set_early_yield_and_deduplicated_cover_art_caching() {
        use axum::{
            Json, Router,
            extract::Query,
            http::header,
            response::IntoResponse,
            routing::get,
        };
        use resonance_core::PluginSourceSyncMode;
        use std::collections::HashMap;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        // Valid minimal 1x1 PNG header + body (>= 12 bytes)
        const TEST_PNG: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE,
        ];

        let cover_hits = Arc::new(AtomicUsize::new(0));
        let cover_hits_c = Arc::clone(&cover_hits);

        // 12 albums total: Album 0 is a 140-track box set (forces early-yield > 100 tracks),
        // Albums 1..12 have 10 tracks each -> 250 tracks total across 12 distinct albums & artists.
        let app = Router::new()
            .route(
                "/rest/getAlbumList2",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let offset: usize = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let size: usize = q.get("size").and_then(|v| v.parse().ok()).unwrap_or(8);
                    let albums: Vec<serde_json::Value> = (offset..(offset + size).min(12))
                        .map(|i| {
                            serde_json::json!({
                                "id": format!("alb-{i:02}"),
                                "name": format!("Album {i:02}"),
                                "artist": format!("Artist {i:02}"),
                                "coverArt": format!("al-{i:02}"),
                                "year": 2020 + (i as i64 % 5),
                            })
                        })
                        .collect();
                    Json(serde_json::json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "albumList2": { "album": albums }
                        }
                    }))
                }),
            )
            .route(
                "/rest/getAlbum",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let id = q.get("id").cloned().unwrap_or_default();
                    let idx: usize = id
                        .strip_prefix("alb-")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    let track_count = if idx == 0 { 140 } else { 10 };
                    let songs: Vec<serde_json::Value> = (0..track_count)
                        .map(|t| {
                            serde_json::json!({
                                "id": format!("song-{idx:02}-{t:03}"),
                                "title": format!("Track {idx:02}-{t:03}"),
                                "artist": format!("Artist {idx:02}"),
                                "album": format!("Album {idx:02}"),
                                "track": t + 1,
                                "discNumber": 1,
                                "duration": 200,
                                "suffix": "flac",
                                "contentType": "audio/flac",
                                "samplingRate": 44100,
                                "bitDepth": 16,
                                "channelCount": 2,
                                "size": 15_000_000,
                                // Simulate Navidrome per-song coverArt ID distinct from album coverArt
                                "coverArt": format!("mf-{idx:02}-{t:03}"),
                            })
                        })
                        .collect();
                    Json(serde_json::json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "album": {
                                "id": id,
                                "name": format!("Album {idx:02}"),
                                "artist": format!("Artist {idx:02}"),
                                "coverArt": format!("al-{idx:02}"),
                                "year": 2022,
                                "song": songs
                            }
                        }
                    }))
                }),
            )
            .route(
                "/rest/getCoverArt",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&cover_hits_c);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        // Produce slightly unique PNG per album cover ID so blake3 hashes differ
                        let mut bytes = TEST_PNG.to_vec();
                        if let Some(cid) = q.get("id") {
                            bytes.extend_from_slice(cid.as_bytes());
                        }
                        ([(header::CONTENT_TYPE, "image/png")], bytes).into_response()
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::connect(&tmp.path().join("subsonic_art.db"))
            .await
            .unwrap();
        let art_dir = tmp.path().join("artwork_cache");
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: tmp.path().join("plugins"),
            strict_bit_perfect_mode: true,
            ..Default::default()
        };
        let (tx, _) = broadcast::channel(64);
        let mgr = PluginManager::new(db.clone(), cfg, tx)
            .await
            .unwrap()
            .with_artwork_cache_dir(art_dir.clone());

        let sub_bytes = reference_plugins::subsonic_rplugin().unwrap();
        let sub = mgr
            .install_from_bytes(&sub_bytes, true, false)
            .await
            .unwrap();
        let mut settings = serde_json::Map::new();
        settings.insert("server_url".into(), serde_json::json!(format!("http://{addr}")));
        settings.insert("username".into(), serde_json::json!("demo"));
        settings.insert("password".into(), serde_json::json!("secret"));
        mgr.update_settings(
            &sub.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

        let report = mgr
            .sync_source_with_mode(&sub.id, PluginSourceSyncMode::Incremental)
            .await
            .unwrap();
        assert_eq!(report.new_tracks, 250);
        assert_eq!(report.synced_albums, 12);
        assert_eq!(report.synced_artists, 12);
        assert!(report.errors.is_empty(), "unexpected errors: {:?}", report.errors);

        // Cover art MUST be deduplicated to once per album (12), NOT once per track (250)
        let hits_after_first = cover_hits.load(Ordering::SeqCst);
        assert_eq!(
            hits_after_first, 12,
            "expected exactly 12 deduplicated getCoverArt fetches, got {hits_after_first}"
        );

        let albums = db.list_albums(None).await.unwrap();
        assert_eq!(albums.len(), 12);
        for alb in &albums {
            let art_id = alb
                .artwork_id
                .as_deref()
                .expect("every synced Subsonic album must have cached artwork_id");
            let (mime, path) = db.get_artwork(art_id).await.unwrap().expect("artwork row exists");
            assert_eq!(mime, "image/png");
            let on_disk = std::fs::read(&path).unwrap();
            assert!(on_disk.starts_with(&[0x89, b'P', b'N', b'G']));
        }

        // Second incremental sync skips all 250 tracks and fetches 0 additional cover art images
        let report2 = mgr
            .sync_source_with_mode(&sub.id, PluginSourceSyncMode::Incremental)
            .await
            .unwrap();
        assert_eq!(report2.new_tracks, 0);
        assert_eq!(report2.skipped_tracks, 250);
        assert_eq!(cover_hits.load(Ordering::SeqCst), hits_after_first);

        srv.abort();
    }

    #[tokio::test]
    async fn test_jellyfin_emby_plex_scaling_deduplicated_artwork_and_pagination_hardening() {
        use axum::{
            Json, Router,
            extract::{Path, Query},
            http::header,
            response::IntoResponse,
            routing::get,
        };
        use resonance_core::PluginSourceSyncMode;
        use std::collections::HashMap;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        const PNG_BYTES: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
            0xDE,
        ];

        let jf_art_hits = Arc::new(AtomicUsize::new(0));
        let em_art_hits = Arc::new(AtomicUsize::new(0));
        let px_art_hits = Arc::new(AtomicUsize::new(0));
        let px_section_hits = Arc::new(AtomicUsize::new(0));

        let jf_art_c = Arc::clone(&jf_art_hits);
        let em_art_c = Arc::clone(&em_art_hits);
        let px_art_c = Arc::clone(&px_art_hits);
        let px_sec_c = Arc::clone(&px_section_hits);

        // Build 250 tracks across 25 albums (10 tracks each) for all 3 servers,
        // intentionally omitting TotalRecordCount/totalSize (=0) on Jellyfin & Plex to test fallback pagination,
        // and requiring auth query token on cover art endpoints!
        let app = Router::new()
            // --- Jellyfin (250 tracks, 25 albums, TotalRecordCount omitted, api_key required on images) ---
            .route(
                "/Users/u-jf/Items",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let start: usize = q.get("StartIndex").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let limit: usize = q.get("Limit").and_then(|v| v.parse().ok()).unwrap_or(100);
                    let items: Vec<serde_json::Value> = (start..(start + limit).min(250))
                        .map(|i| {
                            let alb = i / 10;
                            serde_json::json!({
                                "Id": format!("jf-tr-{i:03}"),
                                "Name": format!("JF Track {i:03}"),
                                "Artists": [format!("JF Artist {alb:02}")],
                                "Album": format!("JF Album {alb:02}"),
                                "AlbumId": format!("jf-alb-{alb:02}"),
                                "AlbumPrimaryImageTag": format!("tag-{alb:02}"),
                                "IndexNumber": (i % 10) + 1,
                                "ParentIndexNumber": 1,
                                "ProductionYear": 2023,
                                "RunTimeTicks": 2_000_000_000u64,
                                "Container": "flac",
                                "MediaSources": [{
                                    "Container": "flac",
                                    "Size": 24_000_000u64,
                                    "MediaStreams": [{
                                        "Type": "Audio",
                                        "Codec": "flac",
                                        "SampleRate": 96000,
                                        "BitDepth": 24,
                                        "Channels": 2
                                    }]
                                }]
                            })
                        })
                        .collect();
                    // Omit TotalRecordCount to exercise raw_count >= page_limit fallback
                    Json(serde_json::json!({ "Items": items }))
                }),
            )
            .route(
                "/Items/{id}/Images/Primary",
                get(move |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&jf_art_c);
                    async move {
                        if q.get("api_key").map(String::as_str) != Some("jf-tok-123") {
                            return (axum::http::StatusCode::UNAUTHORIZED, "missing api_key").into_response();
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        let mut bytes = PNG_BYTES.to_vec();
                        bytes.extend_from_slice(id.as_bytes());
                        ([(header::CONTENT_TYPE, "image/png")], bytes).into_response()
                    }
                }),
            )
            // --- Emby (250 tracks, 25 albums, api_key required on images) ---
            .route(
                "/emby/Users/u-em/Items",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let start: usize = q.get("StartIndex").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let limit: usize = q.get("Limit").and_then(|v| v.parse().ok()).unwrap_or(100);
                    let items: Vec<serde_json::Value> = (start..(start + limit).min(250))
                        .map(|i| {
                            let alb = i / 10;
                            serde_json::json!({
                                "Id": format!("em-tr-{i:03}"),
                                "Name": format!("Emby Track {i:03}"),
                                "Artists": [format!("Emby Artist {alb:02}")],
                                "Album": format!("Emby Album {alb:02}"),
                                "AlbumId": format!("em-alb-{alb:02}"),
                                "AlbumPrimaryImageTag": format!("emtag-{alb:02}"),
                                "IndexNumber": (i % 10) + 1,
                                "ParentIndexNumber": 1,
                                "ProductionYear": 2022,
                                "RunTimeTicks": 1_800_000_000u64,
                                "Container": "flac",
                                "MediaSources": [{
                                    "Container": "flac",
                                    "Size": 22_000_000u64,
                                    "MediaStreams": [{
                                        "Type": "Audio",
                                        "Codec": "flac",
                                        "SampleRate": 48000,
                                        "BitDepth": 24,
                                        "Channels": 2
                                    }]
                                }]
                            })
                        })
                        .collect();
                    Json(serde_json::json!({
                        "TotalRecordCount": 250,
                        "Items": items
                    }))
                }),
            )
            .route(
                "/emby/Items/{id}/Images/Primary",
                get(move |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&em_art_c);
                    async move {
                        if q.get("api_key").map(String::as_str) != Some("em-tok-456") {
                            return (axum::http::StatusCode::UNAUTHORIZED, "missing api_key").into_response();
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        let mut bytes = PNG_BYTES.to_vec();
                        bytes.extend_from_slice(id.as_bytes());
                        ([(header::CONTENT_TYPE, "image/png")], bytes).into_response()
                    }
                }),
            )
            // --- Plex (250 tracks, 25 albums, numeric ratingKey, distinct thumb vs shared parentThumb, cached /library/sections) ---
            .route(
                "/library/sections",
                get(move || {
                    let sec_hits = Arc::clone(&px_sec_c);
                    async move {
                        sec_hits.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({
                            "MediaContainer": {
                                "Directory": [{ "key": "7", "type": "artist", "title": "Music" }]
                            }
                        }))
                    }
                }),
            )
            .route(
                "/library/sections/7/all",
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let start: usize = q
                        .get("X-Plex-Container-Start")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                    let limit: usize = q
                        .get("X-Plex-Container-Size")
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(100);
                    let items: Vec<serde_json::Value> = (start..(start + limit).min(250))
                        .map(|i| {
                            let alb = i / 10;
                            serde_json::json!({
                                // Numeric ratingKey to test integer/string flexibility
                                "ratingKey": 10_000 + i,
                                "title": format!("Plex Track {i:03}"),
                                "grandparentTitle": format!("Plex Artist {alb:02}"),
                                "parentTitle": format!("Plex Album {alb:02}"),
                                "index": (i % 10) + 1,
                                "parentIndex": 1,
                                "parentYear": 2021,
                                "duration": 210_000,
                                // Distinct per-track thumb vs album-shared parentThumb
                                "thumb": format!("/library/metadata/track-{i:03}/thumb"),
                                "parentThumb": format!("/library/metadata/alb-{alb:02}/thumb"),
                                "Media": [{
                                    "audioCodec": "flac",
                                    "audioChannels": 2,
                                    "Part": [{
                                        "size": 26_000_000u64,
                                        "Stream": [{
                                            "streamType": 2,
                                            "codec": "flac",
                                            "samplingRate": 44100,
                                            "bitDepth": 16,
                                            "channels": 2
                                        }]
                                    }]
                                }]
                            })
                        })
                        .collect();
                    // Omit totalSize to exercise raw_count >= page_limit fallback
                    Json(serde_json::json!({
                        "MediaContainer": { "Metadata": items }
                    }))
                }),
            )
            .route(
                "/library/metadata/{id}/thumb",
                get(move |Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| {
                    let hits = Arc::clone(&px_art_c);
                    async move {
                        if q.get("X-Plex-Token").map(String::as_str) != Some("px-tok-789") {
                            return (axum::http::StatusCode::UNAUTHORIZED, "missing token").into_response();
                        }
                        hits.fetch_add(1, Ordering::SeqCst);
                        let mut bytes = PNG_BYTES.to_vec();
                        bytes.extend_from_slice(id.as_bytes());
                        ([(header::CONTENT_TYPE, "image/png")], bytes).into_response()
                    }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::connect(&tmp.path().join("all_sources.db"))
            .await
            .unwrap();
        let art_dir = tmp.path().join("artwork");
        let cfg = PluginsConfig {
            enabled: true,
            plugins_dir: tmp.path().join("plugins"),
            strict_bit_perfect_mode: true,
            ..Default::default()
        };
        let (tx, _) = broadcast::channel(64);
        let mgr = PluginManager::new(db.clone(), cfg, tx)
            .await
            .unwrap()
            .with_artwork_cache_dir(art_dir);

        let jf = mgr
            .install_from_bytes(&reference_plugins::jellyfin_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut jf_settings = serde_json::Map::new();
        jf_settings.insert("server_url".into(), serde_json::json!(format!("http://{addr}")));
        mgr.update_settings(
            &jf.id,
            UpdatePluginSettingsRequest {
                settings: jf_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
        db.plugin_kv_set(
            &jf.id,
            "jellyfin_session",
            &serde_json::to_vec(&serde_json::json!({
                "server_url": format!("http://{addr}"),
                "access_token": "jf-tok-123",
                "user_id": "u-jf",
                "username": "tester"
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let jf_rep = mgr
            .sync_source_with_mode(&jf.id, PluginSourceSyncMode::Incremental)
            .await
            .unwrap();
        assert_eq!(jf_rep.new_tracks, 250);
        assert_eq!(jf_rep.synced_albums, 25);
        assert_eq!(jf_art_hits.load(Ordering::SeqCst), 25);

        let em = mgr
            .install_from_bytes(&reference_plugins::emby_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut em_settings = serde_json::Map::new();
        em_settings.insert("server_url".into(), serde_json::json!(format!("http://{addr}")));
        mgr.update_settings(
            &em.id,
            UpdatePluginSettingsRequest {
                settings: em_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
        db.plugin_kv_set(
            &em.id,
            "emby_session",
            &serde_json::to_vec(&serde_json::json!({
                "api_base": format!("http://{addr}/emby"),
                "access_token": "em-tok-456",
                "user_id": "u-em",
                "username": "tester"
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let em_rep = mgr
            .sync_source_with_mode(&em.id, PluginSourceSyncMode::Incremental)
            .await
            .unwrap();
        assert_eq!(em_rep.new_tracks, 250);
        assert_eq!(em_rep.synced_albums, 25);
        assert_eq!(em_art_hits.load(Ordering::SeqCst), 25);

        let px = mgr
            .install_from_bytes(&reference_plugins::plex_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut px_settings = serde_json::Map::new();
        px_settings.insert("server_url".into(), serde_json::json!(format!("http://{addr}")));
        mgr.update_settings(
            &px.id,
            UpdatePluginSettingsRequest {
                settings: px_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
        db.plugin_kv_set(
            &px.id,
            "plex_session",
            &serde_json::to_vec(&serde_json::json!({
                "server_url": format!("http://{addr}"),
                "auth_token": "px-tok-789",
                "server_name": "Test Plex",
                "username": "tester"
            }))
            .unwrap(),
        )
        .await
        .unwrap();

        let px_rep = mgr
            .sync_source_with_mode(&px.id, PluginSourceSyncMode::Incremental)
            .await
            .unwrap();
        assert_eq!(px_rep.new_tracks, 250);
        assert_eq!(px_rep.synced_albums, 25);
        assert_eq!(
            px_art_hits.load(Ordering::SeqCst),
            25,
            "Plex must deduplicate artwork using album parentThumb (25 albums, not 250 tracks)"
        );
        assert_eq!(
            px_section_hits.load(Ordering::SeqCst),
            1,
            "Plex must cache /library/sections across multi-page catalog sync"
        );

        // Verify all 75 albums across Jellyfin + Emby + Plex have cached PNG artwork and file sizes
        let all_albums = db.list_albums(None).await.unwrap();
        assert_eq!(all_albums.len(), 75);
        for alb in &all_albums {
            let art_id = alb
                .artwork_id
                .as_deref()
                .expect("every Jellyfin/Emby/Plex album must have cached artwork_id");
            let (mime, path) = db.get_artwork(art_id).await.unwrap().unwrap();
            assert_eq!(mime, "image/png");
            assert!(std::fs::read(&path).unwrap().starts_with(&[0x89, b'P', b'N', b'G']));
        }
        let sample_tracks = db.list_tracks(10, 0).await.unwrap();
        assert!(sample_tracks.iter().all(|t| t.file_size_bytes >= 22_000_000));

        // Incremental re-sync on all 3 sources fetches 0 additional cover art images
        assert_eq!(
            mgr.sync_source_with_mode(&jf.id, PluginSourceSyncMode::Incremental)
                .await
                .unwrap()
                .skipped_tracks,
            250
        );
        assert_eq!(
            mgr.sync_source_with_mode(&em.id, PluginSourceSyncMode::Incremental)
                .await
                .unwrap()
                .skipped_tracks,
            250
        );
        assert_eq!(
            mgr.sync_source_with_mode(&px.id, PluginSourceSyncMode::Incremental)
                .await
                .unwrap()
                .skipped_tracks,
            250
        );
        assert_eq!(jf_art_hits.load(Ordering::SeqCst), 25);
        assert_eq!(em_art_hits.load(Ordering::SeqCst), 25);
        assert_eq!(px_art_hits.load(Ordering::SeqCst), 25);

        srv.abort();
    }

    #[tokio::test]
    async fn test_output_plugins_probe_fixed_output_vs_hardware_volume() {
        use axum::{
            Router,
            http::HeaderMap,
            routing::{get, post},
        };
        use base64::Engine as _;
        use rustls::ServerConfig;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
        use std::sync::Arc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;

        // Sonos: GetOutputFixed=1 (fixed) vs GetOutputFixed=0 (variable)
        let sonos_xml = |udn: &str, room: &str, rc_path: &str| {
            format!(
                r#"<?xml version="1.0"?>
<root><device>
  <UDN>{udn}</UDN>
  <roomName>{room}</roomName>
  <manufacturer>Sonos, Inc.</manufacturer>
  <modelName>Sonos Port</modelName>
  <softwareVersion>79.1-53290</softwareVersion>
  <serviceList>
    <service>
      <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
      <controlURL>/MediaRenderer/AVTransport/Control</controlURL>
    </service>
    <service>
      <serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType>
      <controlURL>{rc_path}</controlURL>
    </service>
  </serviceList>
</device></root>"#
            )
        };
        let xml_sonos_fixed = sonos_xml("uuid:RINCON_PORT_FIXED", "Hi-Fi Rack", "/rc-fixed");
        let xml_sonos_var = sonos_xml("uuid:RINCON_ERA_VAR", "Study", "/rc-var");
        let sonos_app = Router::new()
            .route("/fixed.xml", get(move || async move { xml_sonos_fixed.clone() }))
            .route("/var.xml", get(move || async move { xml_sonos_var.clone() }))
            .route(
                "/rc-fixed",
                post(|headers: HeaderMap| async move {
                    let act = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if act.contains("#GetOutputFixed") {
                        "<s:Envelope><s:Body><u:GetOutputFixedResponse><CurrentFixed>1</CurrentFixed></u:GetOutputFixedResponse></s:Body></s:Envelope>"
                    } else {
                        "<s:Envelope><s:Body><u:GetVolumeResponse><CurrentVolume>100</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>"
                    }
                }),
            )
            .route(
                "/rc-var",
                post(|headers: HeaderMap| async move {
                    let act = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if act.contains("#GetOutputFixed") {
                        "<s:Envelope><s:Body><u:GetOutputFixedResponse><CurrentFixed>0</CurrentFixed></u:GetOutputFixedResponse></s:Body></s:Envelope>"
                    } else {
                        "<s:Envelope><s:Body><u:GetVolumeResponse><CurrentVolume>42</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>"
                    }
                }),
            );
        let sonos_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sonos_addr = sonos_listener.local_addr().unwrap();
        let sonos_srv = tokio::spawn(async move {
            let _ = axum::serve(sonos_listener, sonos_app).await;
        });

        let (mgr, _dir) = test_manager().await;
        let sonos_info = mgr
            .install_from_bytes(&sonos_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut s_cfg = serde_json::Map::new();
        s_cfg.insert(
            "manual_speakers".into(),
            json!(format!(
                "http://{sonos_addr}/fixed.xml, http://{sonos_addr}/var.xml"
            )),
        );
        s_cfg.insert("discovery_timeout_ms".into(), json!(400.0));
        mgr.update_settings(&sonos_info.id, UpdatePluginSettingsRequest { settings: s_cfg, priority: None })
            .await
            .unwrap();
        let sonos_devs = mgr.discover_renderer_devices(&sonos_info.id).await.unwrap();
        let port_fixed = sonos_devs
            .iter()
            .find(|(d, _)| d.id.contains("RINCON_PORT_FIXED"))
            .expect("fixed Sonos Port discovered");
        assert!(!port_fixed.0.capabilities.supports_hardware_volume);
        assert!(
            port_fixed.1.set_volume(50).await.is_err(),
            "fixed line-out Sonos must reject volume changes"
        );
        let era_var = sonos_devs
            .iter()
            .find(|(d, _)| d.id.contains("RINCON_ERA_VAR"))
            .expect("variable Sonos discovered");
        assert!(era_var.0.capabilities.supports_hardware_volume);
        sonos_srv.abort();

        // Chromecast: controlType="fixed" vs controlType="master"
        const TEST_CERT_DER_B64: &str = "MIIDCzCCAfOgAwIBAgIUFSqrzH0hu+/LCKhgQbsDs3DRNJowDQYJKoZIhvcNAQELBQAwFDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTIyNjE3MzMwOVoYDzIxMjYxMjAyMTczMzA5WjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQC2lymCI8hYV4FRWuYn3sg+R4XzOzJJL4S1Ybf4acGp57rNRXjxj3KUoXDH6w/LasuYiHEUOHJPIs5IkkguRj458k5usclC4UHcMb1HmmN7ZUNZeaxQs9HmqWSGyccAqJk1XwA36/ymk8afrAansrv7zVCtyl83lObVoFt9zLa9L/MSbKZZ8x/2x73VDEvqx7s+Uo97ZxLSRwdkXTZqYLVQDw6qdYG4XAXk+wsFRlC6aIsou9Al5fvEYepZjH7XmzhmbWRX391N0t5NLlZ8GtMpHS00ZM0rg791YCXsIe/8MY/DzAKOF5KKiH78abJ4cUJ3b/7cLhncW1HNxqt0fyZlAgMBAAGjUzBRMB0GA1UdDgQWBBRuJe6xuZ7VnoAWXMTQ7APjyNcN6TAfBgNVHSMEGDAWgBRuJe6xuZ7VnoAWXMTQ7APjyNcN6TAPBgNVHRMBAf8EBTADAQH/MA0GCSqGSIb3DQEBCwUAA4IBAQCptdxe9txd9UX7WMUIGoWX1GvfELhEoaeR1HQkhsf8QV+X0j50R4eb3S6rDPEvZU8gAAv4HHt++8rB7R0kCkRnrfeMaeP2zq1bJUhhMiOnn4WnjKcpV5LfMg9n7v0Zw+Ef061n/uX7Lgt8HZbGtw2eVzQg/6dlMwfKC+75FBUR9FmebiOj2hMj2Z13/8JXzve+ZBC2q6ymz29IcgKc7KxYsvGOw6+rQRYFMvPwGLKTmlQv+kXCjcVDJjKD5QoVde3P5Y+IT6oHwmL5RqE4zOwrbX3gqFelRrzi5mw3vL4Ute/fCRfx0soHHsnYsIRehJXZhZRANDE/Wj5YF53QQZHV";
        const TEST_KEY_DER_B64: &str = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC2lymCI8hYV4FRWuYn3sg+R4XzOzJJL4S1Ybf4acGp57rNRXjxj3KUoXDH6w/LasuYiHEUOHJPIs5IkkguRj458k5usclC4UHcMb1HmmN7ZUNZeaxQs9HmqWSGyccAqJk1XwA36/ymk8afrAansrv7zVCtyl83lObVoFt9zLa9L/MSbKZZ8x/2x73VDEvqx7s+Uo97ZxLSRwdkXTZqYLVQDw6qdYG4XAXk+wsFRlC6aIsou9Al5fvEYepZjH7XmzhmbWRX391N0t5NLlZ8GtMpHS00ZM0rg791YCXsIe/8MY/DzAKOF5KKiH78abJ4cUJ3b/7cLhncW1HNxqt0fyZlAgMBAAECggEAJwytE+gTMNGGFqAaGOzMZoVlYF+IoZ5IA4Kilb4IbQ3iJYR2GTNUjfT46cib2CU+5aBIjsqDp+kJtPuT9FGRfVMU8xeSs3r5Wt5IXMfn/rvpa3laIOhUO8B+f1Un+jwUiBWJNmyB3B4+nGduBO90xKVkW8asFncB5y4kYwMlEdCSaDcfpGgvZ19caIh5TGiQy9vyMSN+0xfH5W4+dvaXSCh328P2oMNNwtfT/bJzNe48r4f3cBG9T62M8e7RNFSCOi1GhGvRQaZbnrqr4NIbe38kKBffw0V6qHyse7gxXQ7waPf5NGXzaVUC6vH1EWyBTXq6X7RyYC/wBciI0XM4AQKBgQDwxqinjUim0+rF64rJ5s9fgCBGpEESUeRJgBPHvtEPzHOTjrnaIoV1OtK5V7TIC/+0Yt8Qcuq4etk4xld0xmaQ+YEa4ykLRyFbFEPi2RcLnArFyGibsVhmlW2V5ck4BlaU3YLfJHHKENDO3HjVMu8JFtTg+o7OcDNbw0QQNfiHDQKBgQDCIq2kSZm+/S/lEJOX2Bm5eGlCwbYTYGlDM/Scv6IW7NFAlWFPPkcafQ0EIliH8ZkCpjc3E9YyT8PJjEVY6fEHAtmSMSomh25ZDBatlQYvVtBdWoX8YPDv/6rfpv3i0sgH5+LQxpgykhyUEh3eYPNFLT6gUie7Q8j655PfvNhGuQKBgQDwwfTK9d970dOkbM6u7PjXScr8WCopI3HefQ9KYGe0IIBBQCpfEL3aZyNm6Wh/0F+0BFmAnShPp6eluc6hmfHdbV/HfvX/rPSRmkX3g5Qjq7ip5KeVZ1Q535lglhEK0GurF4RRlKOjpgTllFfO98tFj2r2PBSoIFF6pFpey1jj0QKBgFX1OOFXXWX9gSlxr4g6PRmsQR832kC2HaWN6a9GAqUX8ocgHVgTATSvTgYYlw6KYO+VXTlb5Smdu9kP7NyzqO8ryd47OqiYqrlu6tOs+nIXhGbxYAYhfk0l7SjeLegy4DLv77P1Wwp5O4Isi2EdmFl28RXXipQWLXU6+HTGjxSxAoGAfNVquuYlKtDN4EyVivxQxdiuz3vR/uR53lxjFYmvD3vOda1ZVT1gu7KFoQvAEqdMcRgjKvgnvS3ZUzByDHkDm+qy53m3c9KNWft7L/4Z6VS2+0919ILxYIX2LR8AF89seyu7gXYLIf1EJSnFQBkL9TJPgxB2VRGlf70PtVcP53o=";

        fn cast_pb_varint(mut v: u64, out: &mut Vec<u8>) {
            loop {
                let mut b = (v & 0x7f) as u8;
                v >>= 7;
                if v != 0 {
                    b |= 0x80;
                }
                out.push(b);
                if v == 0 {
                    break;
                }
            }
        }
        fn cast_pb_bytes(field: u64, data: &[u8], out: &mut Vec<u8>) {
            cast_pb_varint((field << 3) | 2, out);
            cast_pb_varint(data.len() as u64, out);
            out.extend_from_slice(data);
        }
        fn make_cast_status_frame(control_type: &str) -> Vec<u8> {
            let body = json!({
                "type": "RECEIVER_STATUS",
                "requestId": 1,
                "status": {
                    "volume": { "controlType": control_type, "level": 1.0, "muted": false }
                }
            });
            let mut p = Vec::new();
            cast_pb_varint(1 << 3, &mut p);
            cast_pb_varint(0, &mut p);
            cast_pb_bytes(2, b"receiver-0", &mut p);
            cast_pb_bytes(3, b"sender-resonance-0", &mut p);
            cast_pb_bytes(4, b"urn:x-cast:com.google.cast.receiver", &mut p);
            cast_pb_varint(5 << 3, &mut p);
            cast_pb_varint(0, &mut p);
            cast_pb_bytes(6, body.to_string().as_bytes(), &mut p);
            let mut framed = Vec::with_capacity(4 + p.len());
            framed.extend_from_slice(&(p.len() as u32).to_be_bytes());
            framed.extend_from_slice(&p);
            framed
        }

        async fn spawn_mock_cast(control_type: &'static str) -> (u16, tokio::task::JoinHandle<()>) {
            let cert_der = base64::engine::general_purpose::STANDARD
                .decode(TEST_CERT_DER_B64)
                .unwrap();
            let key_der = base64::engine::general_purpose::STANDARD
                .decode(TEST_KEY_DER_B64)
                .unwrap();
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let srv_cfg = ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(cert_der)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
                )
                .unwrap();
            let acceptor = TlsAcceptor::from(Arc::new(srv_cfg));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let handle = tokio::spawn(async move {
                if let Ok((tcp, _)) = listener.accept().await
                    && let Ok(mut tls) = acceptor.accept(tcp).await
                {
                    let reply = make_cast_status_frame(control_type);
                    // Read CONNECT + GET_STATUS
                    for _ in 0..2 {
                        let mut hdr = [0u8; 4];
                        if tls.read_exact(&mut hdr).await.is_err() {
                            return;
                        }
                        let len = u32::from_be_bytes(hdr) as usize;
                        let mut body = vec![0u8; len];
                        if tls.read_exact(&mut body).await.is_err() {
                            return;
                        }
                    }
                    let _ = tls.write_all(&reply).await;
                }
            });
            (port, handle)
        }

        let (cast_fixed_port, h_cf) = spawn_mock_cast("fixed").await;
        let (cast_master_port, h_cm) = spawn_mock_cast("master").await;
        let cast_info = mgr
            .install_from_bytes(&chromecast_rplugin().unwrap(), true, false)
            .await
            .unwrap();
        let mut c_cfg = serde_json::Map::new();
        c_cfg.insert(
            "manual_devices".into(),
            json!(format!(
                "127.0.0.1:{cast_fixed_port}, 127.0.0.1:{cast_master_port}"
            )),
        );
        c_cfg.insert("discovery_timeout_ms".into(), json!(400.0));
        mgr.update_settings(&cast_info.id, UpdatePluginSettingsRequest { settings: c_cfg, priority: None })
            .await
            .unwrap();
        let cast_devs = mgr.discover_renderer_devices(&cast_info.id).await.unwrap();
        let cast_fixed = cast_devs
            .iter()
            .find(|(d, _)| d.address.ends_with(&format!(":{cast_fixed_port}")))
            .expect("fixed Cast discovered");
        assert!(!cast_fixed.0.capabilities.supports_hardware_volume);
        let cast_master = cast_devs
            .iter()
            .find(|(d, _)| d.address.ends_with(&format!(":{cast_master_port}")))
            .expect("master-volume Cast discovered");
        assert!(cast_master.0.capabilities.supports_hardware_volume);
        h_cf.abort();
        h_cm.abort();
    }

    #[tokio::test]
    async fn test_source_stream_byte_verification_blocks_silent_resampling_and_float() {
        use axum::{Router, http::header, routing::get};
        use resonance_core::{AudioCodec, ResonanceError};
        use tokio::net::TcpListener;

        fn build_wav(sample_rate: u32, bits: u16, audio_fmt: u16) -> Vec<u8> {
            let frames = 32usize;
            let bytes_per_sample = (bits / 8) as usize;
            let block_align = (2 * bytes_per_sample) as u16;
            let data_bytes = (frames * block_align as usize) as u32;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&audio_fmt.to_le_bytes());
            wav.extend_from_slice(&2u16.to_le_bytes());
            wav.extend_from_slice(&sample_rate.to_le_bytes());
            wav.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
            wav.extend_from_slice(&block_align.to_le_bytes());
            wav.extend_from_slice(&bits.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            wav.resize(44 + data_bytes as usize, 0);
            wav
        }

        let wav_96_24 = build_wav(96_000, 24, 1);
        let wav_44_24 = build_wav(44_100, 24, 1);
        let wav_96_16 = build_wav(96_000, 16, 1);
        let wav_96_f32 = build_wav(96_000, 32, 3);

        let r_ok = wav_96_24.clone();
        let r_rate = wav_44_24.clone();
        let r_bits = wav_96_16.clone();
        let r_f32 = wav_96_f32.clone();

        let app = Router::new()
            .route(
                "/ok.wav",
                get(move || {
                    let b = r_ok.clone();
                    async move { ([(header::CONTENT_TYPE, "audio/wav")], b) }
                }),
            )
            .route(
                "/resampled.wav",
                get(move || {
                    let b = r_rate.clone();
                    async move { ([(header::CONTENT_TYPE, "audio/wav")], b) }
                }),
            )
            .route(
                "/truncated.wav",
                get(move || {
                    let b = r_bits.clone();
                    async move { ([(header::CONTENT_TYPE, "audio/wav")], b) }
                }),
            )
            .route(
                "/float32.wav",
                get(move || {
                    let b = r_f32.clone();
                    async move { ([(header::CONTENT_TYPE, "audio/wav")], b) }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        // Build a minimal source plugin that resolves external_track_id directly to http://{addr}/{id}
        let manifest = r#"
id = "org.test.source.byteverify"
name = "Byte Verify Source"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Test source"
license = "MIT"
runtime = "wasm"
entry = "plugin.wasm"
capabilities = ["music_source"]
affects_bit_perfect = false

[permissions]
allow_lan = true
allowed_hosts = []
"#;
        let url_ok = format!("http://{addr}/ok.wav");
        let url_rate = format!("http://{addr}/resampled.wav");
        let url_bits = format!("http://{addr}/truncated.wav");
        let url_f32 = format!("http://{addr}/float32.wav");

        let (mgr, _dir) = test_manager().await;
        for (idx, (name, url, should_succeed)) in [
            ("ok", url_ok, true),
            ("resampled", url_rate, false),
            ("truncated", url_bits, false),
            ("float32", url_f32, false),
        ]
        .into_iter()
        .enumerate()
        {
            let m = manifest.replace(
                "org.test.source.byteverify",
                &format!("org.test.source.byteverify.{idx}"),
            );
            let resp_json = json!({ "stream_url": url }).to_string();
            let resp_len = resp_json.len();
            let escaped = resp_json.replace('\\', "\\\\").replace('"', "\\\"");
            let wat = format!(
                r#"
(module
  (memory (export "memory") 2)
  (data (i32.const 4096) "{escaped}")
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_source_call") (param i32 i32) (result i64)
    (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {resp_len}))
  )
)
"#
            );
            let pkg = build_rplugin_bytes(&m, &wat::parse_str(&wat).unwrap(), &[]).unwrap();
            let info = mgr.install_from_bytes(&pkg, true, false).await.unwrap();
            let mut trk = make_plugin_track(
                format!("plugin://{}/{name}", info.id),
                AudioCodec::Wav,
            );
            trk.sample_rate = 96_000;
            trk.bit_depth = 24;
            trk.file_size_bytes = 0; // force verification purely via probed stream bytes
            let res = mgr.fetch_plugin_track_bytes(&trk).await;
            if should_succeed {
                assert!(res.is_ok(), "expected {name} to pass verification, got: {res:?}");
            } else {
                assert!(
                    matches!(res, Err(ResonanceError::BitPerfectBlocked(_))),
                    "expected {name} to be blocked as BitPerfectBlocked, got: {res:?}"
                );
            }
        }
        srv.abort();
    }

    #[test]
    fn test_wikipedia_reference_plugin_wasm_gallery_disambiguation_rate_limit_and_ssrf() {
        use resonance_core::{PluginCapability, Result as CoreResult};
        use std::collections::BTreeMap;
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };

        let pkg_bytes = wikipedia_rplugin().expect("pack wikipedia reference plugin");
        let parsed = parse_rplugin_bytes(&pkg_bytes).expect("parse wikipedia .rplugin");
        assert_eq!(parsed.manifest.id, "org.resonance.metadata.wikipedia");
        assert_eq!(
            parsed.manifest.capabilities,
            vec![PluginCapability::MetadataProvider]
        );
        assert!(!parsed.manifest.affects_bit_perfect);
        assert!(!parsed.manifest.permissions.allow_lan);
        assert!(
            parsed
                .manifest
                .permissions
                .allowed_hosts
                .iter()
                .any(|h| h == "*.wikipedia.org")
        );
        assert!(
            parsed
                .manifest
                .permissions
                .allowed_hosts
                .iter()
                .any(|h| h == "upload.wikimedia.org")
        );

        // Verify SSRF and allowlist enforcement for the plugin's declared permissions.
        assert!(
            validate_outbound_url("http://127.0.0.1/w/api.php", &parsed.manifest.permissions)
                .is_err()
        );
        assert!(
            validate_outbound_url(
                "http://169.254.169.254/latest/meta-data",
                &parsed.manifest.permissions
            )
            .is_err()
        );
        assert!(
            validate_outbound_url(
                "https://evil.example.com/w/api.php",
                &parsed.manifest.permissions
            )
            .is_err()
        );
        assert!(
            validate_outbound_url(
                "https://en.wikipedia.org/w/api.php",
                &parsed.manifest.permissions
            )
            .is_ok()
        );
        assert!(
            validate_outbound_url(
                "https://upload.wikimedia.org/wikipedia/commons/thumb/a/ab/Photo.jpg/1200px-Photo.jpg",
                &parsed.manifest.permissions
            )
            .is_ok()
        );

        struct MockWikiHost {
            requests: Mutex<Vec<PluginHttpRequest>>,
            rate_limited: AtomicBool,
        }

        impl HostBridge for MockWikiHost {
            fn kv_get(&self, _plugin_id: &str, _key: &str) -> Option<Vec<u8>> {
                None
            }
            fn kv_set(&self, _plugin_id: &str, _key: &str, _value: &[u8]) -> CoreResult<()> {
                Ok(())
            }
            fn http_request(&self, req: &PluginHttpRequest) -> CoreResult<PluginHttpResponse> {
                self.requests.lock().unwrap().push(req.clone());

                if self.rate_limited.load(Ordering::SeqCst) {
                    let mut headers = BTreeMap::new();
                    headers.insert("retry-after".into(), "45".into());
                    return Ok(PluginHttpResponse {
                        status: 429,
                        headers,
                        body: "<html><body><h1>429 Too Many Requests</h1></body></html>".into(),
                        error: None,
                    });
                }

                let url = &req.url;
                let body = if url.contains("meta=siteinfo") {
                    json!({
                        "query": {
                            "general": {
                                "sitename": "Wikipedia"
                            }
                        }
                    })
                } else if url.contains("list=search") && url.contains("Queen") {
                    json!({
                        "query": {
                            "search": [
                                {
                                    "title": "Queen",
                                    "snippet": "A female monarch who rules a kingdom."
                                },
                                {
                                    "title": "Queen (disambiguation)",
                                    "snippet": "Queen may refer to multiple topics."
                                },
                                {
                                    "title": "Queen (band)",
                                    "snippet": "Queen are a British rock band formed in London in 1970."
                                }
                            ]
                        }
                    })
                } else if url.contains("list=search") && url.contains("Toxicity") {
                    json!({
                        "query": {
                            "search": [
                                {
                                    "title": "Toxicity",
                                    "snippet": "Toxicity is the degree to which a chemical substance can damage an organism."
                                },
                                {
                                    "title": "Toxicity (album)",
                                    "snippet": "Toxicity is the second studio album by Armenian-American heavy metal band System of a Down, released in 2001."
                                }
                            ]
                        }
                    })
                } else if url.contains("prop=extracts") && url.contains("Queen") {
                    json!({
                        "query": {
                            "pages": [{
                                "title": "Queen (band)",
                                "fullurl": "https://en.wikipedia.org/wiki/Queen_(band)",
                                "extract": "Queen are a British rock band formed in London in 1970 by Freddie Mercury, Brian May, and Roger Taylor.",
                                "pageimage": "Queen_live_1984.jpg",
                                "images": [
                                    { "title": "File:Commons-logo.svg" },
                                    { "title": "File:Flag_of_the_United_Kingdom.svg" },
                                    { "title": "File:Queen_live_1984.jpg" },
                                    { "title": "File:Freddie_Mercury_Wembley.jpg" },
                                    { "title": "File:Tiny_icon_badge.png" }
                                ]
                            }]
                        }
                    })
                } else if url.contains("prop=extracts") && url.contains("Toxicity") {
                    json!({
                        "query": {
                            "pages": [{
                                "title": "Toxicity (album)",
                                "fullurl": "https://en.wikipedia.org/wiki/Toxicity_(album)",
                                "extract": "Toxicity is the second studio album by System of a Down, released on September 4, 2001.",
                                "pageimage": "Toxicity_stage_photo.jpg",
                                "images": [
                                    { "title": "File:Toxicity_stage_photo.jpg" }
                                ]
                            }]
                        }
                    })
                } else if url.contains("prop=imageinfo") && url.contains("Queen_live_1984.jpg") {
                    json!({
                        "query": {
                            "pages": [
                                {
                                    "title": "File:Freddie Mercury Wembley.jpg",
                                    "imageinfo": [{
                                        "mime": "image/jpeg",
                                        "thumburl": "https://upload.wikimedia.org/wikipedia/commons/thumb/b/bb/Freddie.jpg/1200px-Freddie.jpg",
                                        "thumbwidth": 1200,
                                        "thumbheight": 800,
                                        "descriptionurl": "https://commons.wikimedia.org/wiki/File:Freddie_Mercury_Wembley.jpg",
                                        "extmetadata": {
                                            "ImageDescription": { "value": "<b>Live</b> at Wembley" },
                                            "Artist": { "value": "Concert Photographer" },
                                            "LicenseShortName": { "value": "CC BY-SA 4.0" }
                                        }
                                    }]
                                },
                                {
                                    "title": "File:Queen live 1984.jpg",
                                    "imageinfo": [{
                                        "mime": "image/jpeg",
                                        "thumburl": "https://upload.wikimedia.org/wikipedia/commons/thumb/a/aa/Queen_live_1984.jpg/1200px-Queen_live_1984.jpg",
                                        "thumbwidth": 1200,
                                        "thumbheight": 850,
                                        "descriptionurl": "https://commons.wikimedia.org/wiki/File:Queen_live_1984.jpg",
                                        "extmetadata": {
                                            "ImageDescription": { "value": "Queen performing in 1984" },
                                            "Artist": { "value": "Archive Photo" },
                                            "LicenseShortName": { "value": "CC BY 3.0" }
                                        }
                                    }]
                                }
                            ]
                        }
                    })
                } else if url.contains("prop=imageinfo") && url.contains("Toxicity_stage_photo.jpg")
                {
                    json!({
                        "query": {
                            "pages": [{
                                "title": "File:Toxicity stage photo.jpg",
                                "imageinfo": [{
                                    "mime": "image/jpeg",
                                    "thumburl": "https://upload.wikimedia.org/wikipedia/commons/thumb/c/cc/Toxicity_stage.jpg/1200px-Toxicity_stage.jpg",
                                    "thumbwidth": 1000,
                                    "thumbheight": 700,
                                    "descriptionurl": "https://commons.wikimedia.org/wiki/File:Toxicity_stage_photo.jpg",
                                    "extmetadata": {
                                        "ImageDescription": { "value": "System of a Down performing Toxicity" },
                                        "LicenseShortName": { "value": "CC BY-SA 4.0" }
                                    }
                                }]
                            }]
                        }
                    })
                } else {
                    json!({ "query": { "pages": [] } })
                };

                Ok(PluginHttpResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    body: body.to_string(),
                    error: None,
                })
            }
        }

        let limits = SandboxLimits::from_config_and_manifest(
            &resonance_core::PluginsConfig::default(),
            &parsed.manifest,
        );
        let compiled =
            CompiledWasmPlugin::compile_and_validate(&parsed.wasm_bytes, parsed.manifest, limits)
                .expect("compile wikipedia wasm plugin");

        let host = Arc::new(MockWikiHost {
            requests: Mutex::new(Vec::new()),
            rate_limited: AtomicBool::new(false),
        });

        let test_resp = compiled
            .invoke_rpc(
                "res_metadata_call",
                &json!({ "op": "test_connection", "settings": { "language": "en" } }),
                host.clone(),
            )
            .expect("test_connection rpc");
        assert_eq!(test_resp["ok"].as_bool(), Some(true));
        assert!(
            test_resp["message"]
                .as_str()
                .unwrap_or("")
                .contains("Connected to Wikipedia (en.wikipedia.org)")
        );
        {
            let reqs = host.requests.lock().unwrap();
            assert_eq!(reqs.len(), 1);
            assert!(
                reqs[0]
                    .headers
                    .get("User-Agent")
                    .map(|s| s.contains("Resonance-Wikipedia-Plugin"))
                    .unwrap_or(false)
            );
            assert!(reqs[0].headers.contains_key("Api-User-Agent"));
        }

        let ui_resp = compiled
            .invoke_rpc(
                "res_ui_action",
                &json!({ "action_id": "verify_connection", "settings": { "language": "en" } }),
                host.clone(),
            )
            .expect("verify_connection ui action");
        assert_eq!(ui_resp["ok"].as_bool(), Some(true));

        let req_count_before_lyrics = host.requests.lock().unwrap().len();
        let lyrics_resp = compiled
            .invoke_rpc(
                "res_metadata_call",
                &json!({
                    "op": "fetch_lyrics",
                    "track": { "id": "t1", "title": "Bohemian Rhapsody", "artist": "Queen" },
                    "settings": {}
                }),
                host.clone(),
            )
            .expect("fetch_lyrics rpc");
        assert_eq!(lyrics_resp["unsupported"].as_bool(), Some(true));
        assert_eq!(host.requests.lock().unwrap().len(), req_count_before_lyrics);

        let artist_resp = compiled
            .invoke_rpc(
                "res_metadata_call",
                &json!({
                    "op": "fetch_artist_info",
                    "artist": { "name": "Queen", "album_title": "A Night at the Opera" },
                    "settings": {
                        "language": "en",
                        "include_images": true,
                        "include_article": true,
                        "max_images": 4
                    }
                }),
                host.clone(),
            )
            .expect("fetch_artist_info rpc");
        assert_eq!(artist_resp["found"].as_bool(), Some(true));
        let sections = artist_resp["sections"].as_array().expect("artist sections");
        assert_eq!(sections.len(), 1);
        assert!(sections[0]["title"].as_str().unwrap().contains("Queen (band)"));
        assert!(sections[0]["body"].as_str().unwrap().contains("British rock band"));

        let images = artist_resp["images"].as_array().expect("artist images");
        assert_eq!(images.len(), 2);
        assert!(
            images[0]["url"]
                .as_str()
                .unwrap()
                .contains("Queen_live_1984.jpg"),
            "lead portrait must be ordered first"
        );
        assert_eq!(images[1]["caption"].as_str(), Some("Live at Wembley"));

        let album_resp = compiled
            .invoke_rpc(
                "res_metadata_call",
                &json!({
                    "op": "fetch_album_info",
                    "album": { "title": "Toxicity", "artist": "System of a Down", "year": 2001 },
                    "settings": { "language": "en", "include_images": true, "include_article": true }
                }),
                host.clone(),
            )
            .expect("fetch_album_info rpc");
        assert_eq!(album_resp["found"].as_bool(), Some(true));
        assert!(
            album_resp["sections"][0]["title"]
                .as_str()
                .unwrap()
                .contains("Toxicity (album)")
        );
        assert_eq!(album_resp["images"].as_array().unwrap().len(), 1);

        // Simulate HTTP 429 rate-limit with Retry-After header and raw HTML body.
        host.rate_limited.store(true, Ordering::SeqCst);
        let reqs_before_429 = host.requests.lock().unwrap().len();
        let rl_resp = compiled
            .invoke_rpc(
                "res_metadata_call",
                &json!({
                    "op": "fetch_artist_info",
                    "artist": { "name": "Tool" },
                    "settings": { "language": "en" }
                }),
                host.clone(),
            )
            .expect("rate-limited rpc");
        assert_eq!(rl_resp["found"].as_bool(), Some(false));
        assert_eq!(rl_resp["rate_limited"].as_bool(), Some(true));
        assert_eq!(rl_resp["retry_after_secs"].as_u64(), Some(45));
        let msg = rl_resp["message"].as_str().unwrap_or("");
        assert!(msg.contains("45s"), "unexpected rate-limit message: {msg}");
        assert!(!msg.contains("<html"), "raw HTML leaked into message: {msg}");
        assert_eq!(
            host.requests.lock().unwrap().len(),
            reqs_before_429 + 1,
            "plugin must stop immediately on 429 without retrying"
        );
    }

    #[tokio::test]
    async fn test_metadata_plugin_host_cooldown_skips_calls_without_negative_caching() {
        use axum::{Router, routing::get};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        use tokio::net::TcpListener;

        let hits = Arc::new(AtomicUsize::new(0));
        let hits_route = Arc::clone(&hits);
        let app = Router::new().route(
            "/ping",
            get(move || {
                let h = Arc::clone(&hits_route);
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    "ok"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let http_req_json = json!({
            "method": "GET",
            "url": format!("http://{addr}/ping"),
            "headers": {}
        })
        .to_string();
        let http_req_len = http_req_json.len();
        let http_req_escaped = http_req_json.replace('\\', "\\\\").replace('"', "\\\"");

        let resp_json = json!({
            "found": false,
            "rate_limited": true,
            "retry_after_secs": 30,
            "message": "Upstream throttled"
        })
        .to_string();
        let resp_len = resp_json.len();
        let resp_escaped = resp_json.replace('\\', "\\\\").replace('"', "\\\"");

        let wat = format!(
            r#"
(module
  (import "resonance" "http_request" (func $http_req (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  (data (i32.const 4096) "{http_req_escaped}")
  (data (i32.const 8192) "{resp_escaped}")
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_metadata_call") (param i32 i32) (result i64)
    (drop (call $http_req (i32.const 4096) (i32.const {http_req_len}) (i32.const 16384) (i32.const 4096)))
    (i64.or (i64.shl (i64.const 8192) (i64.const 32)) (i64.const {resp_len}))
  )
)
"#
        );
        let manifest = r#"
id = "org.test.metadata.ratelimit"
name = "Rate Limit Test Metadata"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Tests host cooldown backoff on metadata rate limits"
license = "MIT"
runtime = "wasm"
entry = "plugin.wasm"
capabilities = ["metadata_provider"]
affects_bit_perfect = false

[permissions]
allow_lan = true
allowed_hosts = []
"#;
        let pkg = build_rplugin_bytes(manifest, &wat::parse_str(&wat).unwrap(), &[]).unwrap();
        let (mgr, _dir) = test_manager().await;
        let info = mgr.install_from_bytes(&pkg, true, false).await.unwrap();

        let mut trk = make_plugin_track("file:///music/test.flac".into(), resonance_core::AudioCodec::Flac);
        trk.artist_name = Some("Rate Limited Band".into());
        trk.album_title = Some("Rate Limited Album".into());

        // First call invokes artist fetch (1 hit), receives rate_limited=true, and immediately skips album fetch.
        let _ = mgr
            .fetch_plugin_editorial_for_track(&trk, None, None, false)
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Subsequent calls during cooldown must not invoke the plugin (even with refresh=true).
        let _ = mgr
            .fetch_plugin_editorial_for_track(&trk, None, None, false)
            .await;
        let _ = mgr
            .fetch_plugin_editorial_for_track(&trk, None, None, true)
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Clearing plugin metadata cache also clears cooldown so the next call runs again.
        mgr.clear_plugin_metadata_cache(&info.id).await.unwrap();
        let _ = mgr
            .fetch_plugin_editorial_for_track(&trk, None, None, false)
            .await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        srv.abort();
    }

    #[tokio::test]
    async fn test_lastfm_reference_plugin_wasm_auth_now_playing_scrobble_queue_and_love() {
        use std::collections::{BTreeMap, HashMap};
        use std::sync::{Arc, Mutex};

        let pkg_bytes = lastfm_rplugin().expect("pack lastfm reference plugin");
        let parsed = parse_rplugin_bytes(&pkg_bytes).expect("parse lastfm .rplugin");
        assert_eq!(parsed.manifest.id, "org.resonance.observer.lastfm");
        assert_eq!(
            parsed.manifest.capabilities,
            vec![resonance_core::PluginCapability::PlaybackObserver]
        );
        assert!(!parsed.manifest.affects_bit_perfect);
        assert!(!parsed.manifest.permissions.allow_lan);
        assert!(parsed.manifest.permissions.kv_storage);

        assert!(
            validate_outbound_url(
                "https://ws.audioscrobbler.com/2.0/",
                &parsed.manifest.permissions
            )
            .is_ok()
        );
        assert!(
            validate_outbound_url("http://127.0.0.1/2.0/", &parsed.manifest.permissions).is_err()
        );
        assert!(
            validate_outbound_url(
                "http://169.254.169.254/latest/meta-data",
                &parsed.manifest.permissions
            )
            .is_err()
        );
        assert!(
            validate_outbound_url(
                "https://evil.example.com/2.0/",
                &parsed.manifest.permissions
            )
            .is_err()
        );

        // Installing & enabling while strict Bit-Perfect Mode is active must succeed without altering bit-perfect status.
        let (mgr, _dir) = test_manager().await;
        let info = mgr.install_from_bytes(&pkg_bytes, true, false).await.unwrap();
        assert!(info.enabled);
        assert!(!info.affects_bit_perfect);
        assert!(mgr.status().signal_path_bit_perfect);

        struct MockLastfmBridge {
            kv: Mutex<HashMap<String, Vec<u8>>>,
            requests: Mutex<Vec<PluginHttpRequest>>,
            fail_scrobble_once: Mutex<bool>,
        }
        impl HostBridge for MockLastfmBridge {
            fn kv_get(&self, _plugin_id: &str, key: &str) -> Option<Vec<u8>> {
                self.kv.lock().unwrap().get(key).cloned()
            }
            fn kv_set(&self, _plugin_id: &str, key: &str, value: &[u8]) -> resonance_core::Result<()> {
                self.kv
                    .lock()
                    .unwrap()
                    .insert(key.to_string(), value.to_vec());
                Ok(())
            }
            fn http_request(&self, req: &PluginHttpRequest) -> resonance_core::Result<PluginHttpResponse> {
                self.requests.lock().unwrap().push(req.clone());
                let body_str = req.body.as_deref().unwrap_or("");
                let combined = format!("{} {}", req.url, body_str);
                if combined.contains("auth.getToken") {
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r#"{"token":"tok_abc123"}"#.into(),
                        error: None,
                    });
                }
                if combined.contains("auth.getSession") {
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r#"{"session":{"name":"audiophile_user","key":"sk_secret999"}}"#.into(),
                        error: None,
                    });
                }
                if combined.contains("user.getInfo") {
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r#"{"user":{"name":"audiophile_user","playcount":"4210"}}"#.into(),
                        error: None,
                    });
                }
                if combined.contains("track.updateNowPlaying") {
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r##"{"nowplaying":{"track":{"#text":"Schism"}}}"##.into(),
                        error: None,
                    });
                }
                if combined.contains("track.scrobble") {
                    let mut fail = self.fail_scrobble_once.lock().unwrap();
                    if *fail {
                        *fail = false;
                        return Ok(PluginHttpResponse {
                            status: 503,
                            headers: BTreeMap::new(),
                            body: String::new(),
                            error: None,
                        });
                    }
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r#"{"scrobbles":{"@attr":{"accepted":2}}}"#.into(),
                        error: None,
                    });
                }
                if combined.contains("track.love") {
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r#"{}"#.into(),
                        error: None,
                    });
                }
                Ok(PluginHttpResponse {
                    status: 404,
                    headers: BTreeMap::new(),
                    body: String::new(),
                    error: None,
                })
            }
        }

        let limits = SandboxLimits::from_config_and_manifest(&PluginsConfig::default(), &parsed.manifest);
        let compiled = CompiledWasmPlugin::compile_and_validate(
            &parsed.wasm_bytes,
            parsed.manifest.clone(),
            limits,
        )
        .expect("compile lastfm wasm");
        let bridge = Arc::new(MockLastfmBridge {
            kv: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
            fail_scrobble_once: Mutex::new(true),
        });

        // Auth flow: get_auth_url -> complete_auth
        let r_auth = compiled
            .invoke_rpc(
                "res_ui_action",
                &json!({
                    "action_id": "get_auth_url",
                    "settings": { "api_key": "k1", "api_secret": "s1" }
                }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_auth["ok"], true);
        assert!(
            r_auth["message"]
                .as_str()
                .unwrap()
                .contains("https://www.last.fm/api/auth/?api_key=k1&token=tok_abc123")
        );

        let r_complete = compiled
            .invoke_rpc(
                "res_ui_action",
                &json!({
                    "action_id": "complete_auth",
                    "settings": { "api_key": "k1", "api_secret": "s1" }
                }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_complete["ok"], true);
        assert_eq!(r_complete["settings_patch"]["session_key"], "sk_secret999");
        assert_eq!(r_complete["settings_patch"]["username"], "audiophile_user");

        let authed_settings = json!({
            "api_key": "k1",
            "api_secret": "s1",
            "session_key": "sk_secret999",
            "username": "audiophile_user",
            "scrobble_threshold_pct": 50,
            "send_now_playing": true,
            "sync_loved_tracks": true
        });

        let r_test = compiled
            .invoke_rpc(
                "res_event_call",
                &json!({ "op": "test_connection", "settings": authed_settings }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_test["ok"], true);
        assert_eq!(r_test["account"], "audiophile_user");

        let r_np = compiled
            .invoke_rpc(
                "res_event_call",
                &json!({
                    "op": "now_playing",
                    "settings": authed_settings,
                    "track": { "artist": "Tool", "title": "Schism", "album": "Lateralus", "duration_ms": 407000 }
                }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_np["ok"], true);

        // Short tracks must not scrobble
        let r_short = compiled
            .invoke_rpc(
                "res_event_call",
                &json!({
                    "op": "scrobble",
                    "settings": authed_settings,
                    "started_at": 1700000000,
                    "listened_ms": 15000,
                    "track_duration_ms": 20000,
                    "completed": true,
                    "skipped_early": false,
                    "track": { "artist": "Tool", "title": "Interlude", "duration_ms": 20000 }
                }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_short["scrobbled"], false);

        // First valid scrobble hits simulated HTTP 503 -> queued in KV, flushed on second scrobble
        let r_q = compiled
            .invoke_rpc(
                "res_event_call",
                &json!({
                    "op": "scrobble",
                    "settings": authed_settings,
                    "started_at": 1700000100,
                    "listened_ms": 250000,
                    "track_duration_ms": 407000,
                    "completed": true,
                    "skipped_early": false,
                    "track": { "artist": "Tool", "title": "Schism", "album": "Lateralus", "duration_ms": 407000 }
                }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_q["ok"], false);
        assert_eq!(r_q["queued"], 1);

        let r_flush = compiled
            .invoke_rpc(
                "res_event_call",
                &json!({
                    "op": "scrobble",
                    "settings": authed_settings,
                    "started_at": 1700000600,
                    "listened_ms": 300000,
                    "track_duration_ms": 360000,
                    "completed": true,
                    "skipped_early": false,
                    "track": { "artist": "Tool", "title": "Parabola", "album": "Lateralus", "duration_ms": 360000 }
                }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_flush["ok"], true);
        assert_eq!(r_flush["submitted"], 2);

        // Love feedback dispatches track.love
        let r_love = compiled
            .invoke_rpc(
                "res_event_call",
                &json!({
                    "op": "feedback",
                    "action": "love",
                    "settings": authed_settings,
                    "track": { "artist": "Tool", "title": "Schism" }
                }),
                bridge.clone(),
            )
            .unwrap();
        assert_eq!(r_love["ok"], true);
        assert_eq!(r_love["loved"], true);

        let reqs = bridge.requests.lock().unwrap();
        assert!(reqs.iter().any(|r| r.body.as_deref().unwrap_or("").contains("api_sig=")));
        assert!(reqs.iter().any(|r| r.body.as_deref().unwrap_or("").contains("method=track.love")));
    }

    #[tokio::test]
    async fn test_mastodon_discover_reference_plugin_wasm_shelves_and_ssrf() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        let pkg_bytes = mastodon_discover_rplugin().expect("pack mastodon reference plugin");
        let parsed = parse_rplugin_bytes(&pkg_bytes).expect("parse mastodon .rplugin");
        assert_eq!(parsed.manifest.id, "org.resonance.discover.mastodon");
        assert_eq!(
            parsed.manifest.capabilities,
            vec![resonance_core::PluginCapability::DiscoverProvider]
        );
        assert!(!parsed.manifest.affects_bit_perfect);
        assert!(!parsed.manifest.permissions.allow_lan);

        // Federated server_url setting dynamically allowlists chosen public instance while preserving SSRF blocks.
        let mut custom_settings = serde_json::Map::new();
        custom_settings.insert("server_url".into(), json!("https://fosstodon.org"));
        let eff = crate::security::effective_permissions_with_settings(
            &parsed.manifest.permissions,
            &custom_settings,
        );
        assert!(validate_outbound_url("https://fosstodon.org/api/v1/instance", &eff).is_ok());
        assert!(validate_outbound_url("http://127.0.0.1/api/v1/instance", &eff).is_err());
        assert!(validate_outbound_url("http://169.254.169.254/latest/meta-data", &eff).is_err());
        assert!(validate_outbound_url("https://evil.example.com/api/v1/instance", &eff).is_err());

        let (mgr, _dir) = test_manager().await;
        let info = mgr.install_from_bytes(&pkg_bytes, true, false).await.unwrap();
        assert!(info.enabled);
        assert!(mgr.status().signal_path_bit_perfect);

        struct MockMastodonBridge {
            rate_limit: bool,
        }
        impl HostBridge for MockMastodonBridge {
            fn kv_get(&self, _plugin_id: &str, _key: &str) -> Option<Vec<u8>> {
                None
            }
            fn kv_set(&self, _plugin_id: &str, _key: &str, _value: &[u8]) -> resonance_core::Result<()> {
                Ok(())
            }
            fn http_request(&self, req: &PluginHttpRequest) -> resonance_core::Result<PluginHttpResponse> {
                if self.rate_limit {
                    let mut h = BTreeMap::new();
                    h.insert("retry-after".into(), "45".into());
                    return Ok(PluginHttpResponse {
                        status: 429,
                        headers: h,
                        body: String::new(),
                        error: None,
                    });
                }
                if req.url.ends_with("/api/v1/instance") {
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: r#"{"title":"Fosstodon","uri":"fosstodon.org"}"#.into(),
                        error: None,
                    });
                }
                if req.url.contains("/api/v1/timelines/tag/") {
                    return Ok(PluginHttpResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        body: json!([
                            {
                                "sensitive": false,
                                "url": "https://fosstodon.org/@listener/1",
                                "account": { "acct": "listener@fosstodon.org" },
                                "content": "<p>🎧 Now playing: Radiohead — Reckoner <a href=\"https://fosstodon.org/tags/NowPlaying\">#NowPlaying</a></p>"
                            },
                            {
                                "sensitive": false,
                                "url": "https://fosstodon.org/@vinyl/2",
                                "account": { "acct": "vinyl@fosstodon.org" },
                                "content": "<p>&quot;Teardrop&quot; by Massive Attack #MusicDiscovery</p>"
                            },
                            {
                                "sensitive": true,
                                "url": "https://fosstodon.org/@skip/3",
                                "account": { "acct": "skip@fosstodon.org" },
                                "content": "<p>Hidden Artist - Hidden Track #NowPlaying</p>"
                            }
                        ])
                        .to_string(),
                        error: None,
                    });
                }
                Ok(PluginHttpResponse {
                    status: 404,
                    headers: BTreeMap::new(),
                    body: String::new(),
                    error: None,
                })
            }
        }

        let limits = SandboxLimits::from_config_and_manifest(&PluginsConfig::default(), &parsed.manifest);
        let compiled = CompiledWasmPlugin::compile_and_validate(
            &parsed.wasm_bytes,
            parsed.manifest.clone(),
            limits,
        )
        .expect("compile mastodon wasm");

        let ok_bridge = Arc::new(MockMastodonBridge { rate_limit: false });
        let settings = json!({
            "server_url": "https://fosstodon.org",
            "hashtags": "NowPlaying",
            "max_items": 8
        });

        let r_test = compiled
            .invoke_rpc_with_permissions(
                parsed.manifest.id.clone(),
                "res_discover_call",
                &json!({ "op": "test_connection", "settings": settings }),
                ok_bridge.clone(),
                eff.clone(),
            )
            .unwrap();
        assert_eq!(r_test["ok"], true);
        assert!(r_test["message"].as_str().unwrap().contains("Fosstodon"));

        let r_shelves = compiled
            .invoke_rpc_with_permissions(
                parsed.manifest.id.clone(),
                "res_discover_call",
                &json!({
                    "op": "fetch_discover",
                    "settings": settings,
                    "context": { "lens": "hidden_gems", "top_artists": ["Massive Attack"] }
                }),
                ok_bridge,
                eff.clone(),
            )
            .unwrap();
        let shelves = r_shelves["shelves"].as_array().unwrap();
        assert_eq!(shelves.len(), 1);
        let items = shelves[0]["items"].as_array().unwrap();
        assert_eq!(items.len(), 2, "sensitive post must be filtered out");
        // Massive Attack matches top_artists so it is sorted first.
        assert_eq!(items[0]["artist"], "Massive Attack");
        assert_eq!(items[0]["title"], "Teardrop");
        assert_eq!(items[1]["artist"], "Radiohead");
        assert_eq!(items[1]["title"], "Reckoner");

        let rl_bridge = Arc::new(MockMastodonBridge { rate_limit: true });
        let r_rl = compiled
            .invoke_rpc_with_permissions(
                parsed.manifest.id.clone(),
                "res_discover_call",
                &json!({ "op": "fetch_discover", "settings": settings, "context": {} }),
                rl_bridge,
                eff,
            )
            .unwrap();
        assert_eq!(r_rl["rate_limited"], true);
        assert_eq!(r_rl["retry_after_secs"], 45);
    }

    #[tokio::test]
    async fn test_plugin_manager_discover_caching_sanitization_and_observer_dispatch() {
        let discover_resp = json!({
            "shelves": [{
                "title": "<b>Community Picks</b>",
                "subtitle": "From <script>alert(1)</script> feed",
                "items": [{
                    "artist": "Miles <i>Davis</i>",
                    "title": "So What",
                    "reason": "Great pressing <a href='x'>details</a>",
                    "author": "@jazz",
                    "source_url": "javascript:alert(1)"
                }]
            }]
        })
        .to_string();
        let discover_len = discover_resp.len();
        let discover_esc = discover_resp.replace('\\', "\\\\").replace('"', "\\\"");
        let discover_wat = format!(
            r#"
(module
  (memory (export "memory") 1)
  (data (i32.const 4096) "{discover_esc}")
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_discover_call") (param i32 i32) (result i64)
    (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {discover_len}))
  )
)
"#
        );
        let discover_manifest = r#"
id = "org.test.discover.sanitize"
name = "Sanitize Discover Test"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Tests host discover sanitization and caching"
license = "MIT"
runtime = "wasm"
entry = "plugin.wasm"
capabilities = ["discover_provider"]
affects_bit_perfect = false
"#;

        let observer_resp = r#"{"ok":true,"scrobbled":true}"#;
        let observer_len = observer_resp.len();
        let observer_esc = observer_resp.replace('"', "\\\"");
        let observer_wat = format!(
            r#"
(module
  (memory (export "memory") 1)
  (data (i32.const 4096) "{observer_esc}")
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_event_call") (param i32 i32) (result i64)
    (i64.or (i64.shl (i64.const 4096) (i64.const 32)) (i64.const {observer_len}))
  )
)
"#
        );
        let observer_manifest = r#"
id = "org.test.observer.echo"
name = "Echo Observer Test"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Tests host playback observer dispatch"
license = "MIT"
runtime = "wasm"
entry = "plugin.wasm"
capabilities = ["playback_observer"]
affects_bit_perfect = false
"#;

        let (mgr, _dir) = test_manager().await;
        let disc_pkg =
            build_rplugin_bytes(discover_manifest, &wat::parse_str(&discover_wat).unwrap(), &[])
                .unwrap();
        let obs_pkg =
            build_rplugin_bytes(observer_manifest, &wat::parse_str(&observer_wat).unwrap(), &[])
                .unwrap();
        mgr.install_from_bytes(&disc_pkg, true, false).await.unwrap();
        mgr.install_from_bytes(&obs_pkg, true, false).await.unwrap();

        let shelves = mgr
            .fetch_plugin_discover_shelves(json!({ "lens": "hidden_gems" }), "hidden_gems", false)
            .await;
        assert_eq!(shelves.len(), 1);
        assert_eq!(shelves[0].title, "Community Picks");
        assert!(!shelves[0].subtitle.as_deref().unwrap_or("").contains("<script>"));
        assert_eq!(shelves[0].items[0].artist, "Miles Davis");
        assert_eq!(
            shelves[0].items[0].source_url, None,
            "javascript: URLs must be stripped"
        );

        let dispatched = mgr
            .dispatch_playback_event_now(
                "scrobble",
                json!({ "track": { "artist": "Miles Davis", "title": "So What" } }),
            )
            .await;
        assert_eq!(dispatched.len(), 1);
        assert_eq!(dispatched[0].0, "org.test.observer.echo");
        assert_eq!(dispatched[0].1.as_ref().unwrap()["scrobbled"], true);
        assert!(mgr.status().signal_path_bit_perfect);
    }
}

