//! End-to-end integration tests for Resonance's isolated WebAssembly plugin architecture,
//! Bit-Perfect Mode toggle, Enhanced Signal Path DSP WAV streaming, and fault containment.

use resonance_client::ResonanceClient;
use resonance_core::{ResonanceConfig, UpdatePluginSettingsRequest};
use resonance_plugins::build_rplugin_bytes;
use resonance_server::start_server;
use serde_json::json;
use std::path::Path;

fn write_test_wav_16bit(path: &Path, sample_rate: u32, frames: usize, amp: i16) {
    let mut pcm = Vec::with_capacity(frames * 4);
    for _ in 0..frames {
        pcm.extend_from_slice(&amp.to_le_bytes()); // L
        pcm.extend_from_slice(&(-amp).to_le_bytes()); // R
    }
    let data_len = pcm.len() as u32;
    let riff_len = 36 + data_len;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    out.extend_from_slice(&4u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm);
    std::fs::write(path, out).unwrap();
}

#[tokio::test]
async fn test_end_to_end_plugin_lifecycle_dsp_stream_bit_perfect_restore_and_crash_isolation() {
    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let wav_path = music_dir.join("tone.wav");
    write_test_wav_16bit(&wav_path, 44_100, 1024, 16_000);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("plugins_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![music_dir.clone()];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);
    let http = reqwest::Client::new();

    // Scan our test WAV file
    let report = client.trigger_scan_wait().await.unwrap();
    assert_eq!(report.added_tracks, 1);
    let tracks = client.list_tracks(10, 0).await.unwrap();
    let track = &tracks[0];

    // Default state: bit-perfect Mode active
    let h0 = client.health().await.unwrap();
    assert_eq!(h0["bit_perfect_enforced"], true);
    let st0 = client.list_plugins().await.unwrap();
    assert!(st0.strict_bit_perfect_mode);
    assert!(st0.signal_path_bit_perfect);
    assert!(st0.plugins.is_empty());

    // Install standalone Software Volume .rplugin (installed disabled by default)
    let sw = client
        .install_reference_plugin("org.resonance.dsp.software-volume")
        .await
        .unwrap();
    assert!(!sw.enabled);
    assert!(sw.affects_bit_perfect);

    // Enabling without allow_non_bit_perfect while strict Bit-Perfect Mode is ON is refused (422)
    assert!(client.enable_plugin(&sw.id, false).await.is_err());

    // Enable Software Volume with explicit opt-in & set volume = 50% (taper = 0.25x -> 16000 * 0.25 = 4000)
    let enabled = client.enable_plugin(&sw.id, true).await.unwrap();
    assert!(enabled.enabled);

    let mut settings = serde_json::Map::new();
    settings.insert("volume".into(), json!(50));
    client
        .update_plugin_settings(
            &sw.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();

    // Health & plugin status now honestly show signal path is Enhanced (not bit-perfect)
    let h1 = client.health().await.unwrap();
    assert_eq!(h1["bit_perfect_enforced"], false);
    let st1 = client.list_plugins().await.unwrap();
    assert!(!st1.signal_path_bit_perfect);
    assert_eq!(
        st1.active_bit_perfect_blocking_plugins,
        vec!["Software Volume & Balance".to_string()]
    );

    // Compare /lossless.wav (always bit-perfect untouched) vs /dsp.wav (processed by WASM DSP)
    let raw_wav = http
        .get(format!(
            "{}/stream/track/{}/lossless.wav",
            running.local_api_url, track.id
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let dsp_wav = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav",
            running.local_api_url, track.id
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();

    let raw_first_l = i16::from_le_bytes([raw_wav[44], raw_wav[45]]);
    let dsp_first_l = i16::from_le_bytes([dsp_wav[44], dsp_wav[45]]);
    assert_eq!(raw_first_l, 16_000, "lossless.wav must remain bit-exact 16000");
    assert!(
        (dsp_first_l - 4_000).abs() <= 1,
        "dsp.wav should reflect 50% software volume (~4000), got {dsp_first_l}"
    );

    // One-click Restore Bit-Perfect Mode disables all signal-modifying plugins
    let bp_resp = client.set_bit_perfect_mode(true).await.unwrap();
    assert!(bp_resp.strict_bit_perfect_mode);
    assert_eq!(
        bp_resp.disabled_plugin_ids,
        vec!["org.resonance.dsp.software-volume".to_string()]
    );
    let h2 = client.health().await.unwrap();
    assert_eq!(h2["bit_perfect_enforced"], true);

    // /dsp.wav now bypasses DSP completely and returns bit-exact 16000
    let bypassed_wav = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav",
            running.local_api_url, track.id
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let bypassed_l = i16::from_le_bytes([bypassed_wav[44], bypassed_wav[45]]);
    assert_eq!(bypassed_l, 16_000);

    // Install a rogue crashing WASM plugin over HTTP and confirm server stays healthy
    let rogue_manifest = r#"
id = "org.rogue.crasher"
name = "Rogue Crasher"
version = "0.1.0"
api_version = 1
author = "Tester"
description = "Traps immediately"
capabilities = ["audio_dsp"]
"#;
    // Hand-assembled minimal WASM module exporting memory, res_api_version()->1, res_alloc()->1024,
    // and res_dsp_process_f64() executing `unreachable`
    let rogue_pkg = build_rplugin_bytes(
        rogue_manifest,
        &wat::parse_str(
            r#"
(module
  (memory (export "memory") 1)
  (func (export "res_api_version") (result i32) i32.const 1)
  (func (export "res_alloc") (param i32) (result i32) i32.const 1024)
  (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32)
    unreachable
  )
)
"#,
        )
        .unwrap(),
        &[],
    )
    .unwrap();

    let installed_rogue = client
        .install_plugin_bytes(Some("rogue.rplugin".into()), &rogue_pkg, false)
        .await
        .unwrap();
    client.enable_plugin(&installed_rogue.id, true).await.unwrap();

    // Trigger DSP processing -> traps inside sandbox, auto-disables rogue plugin, server keeps serving 200 OK
    let survived = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav",
            running.local_api_url, track.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(survived.status(), 200);

    let rogue_after = client.get_plugin(&installed_rogue.id).await.unwrap();
    assert!(!rogue_after.enabled, "rogue plugin must be auto-disabled after trapping");
    assert!(rogue_after.fault_count >= 1);
    assert!(rogue_after.last_error.is_some());

    // Server health still 200 OK and back to bit-perfect
    let h3 = client.health().await.unwrap();
    assert_eq!(h3["status"], "ok");
    assert_eq!(h3["bit_perfect_enforced"], true);

    running.shutdown();
}

fn build_mono_16bit_ir_wav(sample_rate: u32, taps: &[i16]) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(taps.len() * 2);
    for &s in taps {
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    let data_len = pcm.len() as u32;
    let riff_len = 36 + data_len;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_len.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(&pcm);
    out
}

#[tokio::test]
async fn test_end_to_end_per_zone_dsp_upsampler_convolution_ir_and_isolation() {
    use resonance_core::{AddZoneDspInstanceRequest, UpdateZoneDspInstanceRequest};

    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let wav_path = music_dir.join("test_44k.wav");
    write_test_wav_16bit(&wav_path, 44_100, 1024, 16_000);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("zone_dsp_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![music_dir.clone()];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);
    let http = reqwest::Client::new();

    client.trigger_scan_wait().await.unwrap();
    let track = client.list_tracks(10, 0).await.unwrap().remove(0);

    // Install both reference plugins (2x Upsampler + FIR Convolution)
    let up = client
        .install_reference_plugin("org.resonance.dsp.upsampler")
        .await
        .unwrap();
    let conv = client
        .install_reference_plugin("org.resonance.dsp.convolution")
        .await
        .unwrap();
    assert!(!up.enabled && !conv.enabled);

    // Zone A ("living-room") gets 2x Upsampler -> FIR Convolution with uploaded 0.5x impulse WAV.
    // Zone B ("reference-dac") stays bit-perfect with zero filters
    let zone_a = "zone-living-room";
    let zone_b = "zone-reference-dac";

    let st_a1 = client
        .add_zone_dsp_instance(
            zone_a,
            AddZoneDspInstanceRequest {
                plugin_id: up.id.clone(),
                label: Some("2x Linear-Phase Upsampler".into()),
                enabled: true,
                settings: serde_json::Map::new(),
                allow_non_bit_perfect: true,
            },
        )
        .await
        .unwrap();
    assert!(!st_a1.signal_path_bit_perfect);
    assert_eq!(st_a1.instances.len(), 1);
    let up_inst_id = st_a1.instances[0].instance_id.clone();

    let st_a2 = client
        .add_zone_dsp_instance(
            zone_a,
            AddZoneDspInstanceRequest {
                plugin_id: conv.id.clone(),
                label: Some("Living Room Correction".into()),
                enabled: true,
                settings: serde_json::Map::new(),
                allow_non_bit_perfect: true,
            },
        )
        .await
        .unwrap();
    assert_eq!(st_a2.instances.len(), 2);
    let conv_inst_id = st_a2.instances[1].instance_id.clone();

    // Upload a 0.5-gain mono impulse response WAV blob to the Convolution instance on Zone A
    let ir_wav = build_mono_16bit_ir_wav(88_200, &[16_384, 0, 0, 0]); // ~0.50 gain Dirac impulse
    let blob = client
        .upload_zone_dsp_blob(zone_a, &conv_inst_id, "ir_file", "room_88k.wav", &ir_wav)
        .await
        .unwrap();
    assert_eq!(blob.key, "ir_file");
    assert_eq!(blob.filename, "room_88k.wav");
    assert_eq!(blob.byte_len, ir_wav.len());

    // Confirm Zone B is completely unaffected & Bit-Perfect
    let st_b = client.get_zone_dsp(zone_b).await.unwrap();
    assert!(st_b.signal_path_bit_perfect);
    assert!(st_b.instances.is_empty());

    // Stream /dsp.wav?zone_id=zone-living-room -> must have WAV header sample rate == 88200 Hz (2x 44100)
    // AND steady-state samples attenuated to ~0.5x (~8000 instead of 16000) by the uploaded IR
    let wav_a = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav?zone_id={}",
            running.local_api_url, track.id, zone_a
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let rate_a = u32::from_le_bytes([wav_a[24], wav_a[25], wav_a[26], wav_a[27]]);
    assert_eq!(
        rate_a, 88_200,
        "Zone A with 2x Upsampler must emit 88200 Hz WAV header, got {rate_a}"
    );
    // Check a steady-state sample after FIR ramp-up (frame 64 -> byte 44 + 64*4)
    let sample_a_l = i16::from_le_bytes([wav_a[44 + 64 * 4], wav_a[44 + 64 * 4 + 1]]);
    assert!(
        (sample_a_l - 8_000).abs() <= 40,
        "Zone A steady-state L sample after 0.5x convolution IR should be ~8000, got {sample_a_l}"
    );

    // Stream /dsp.wav?zone_id=zone-reference-dac -> must stay native 44100 Hz and bit-exact 16000
    let wav_b = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav?zone_id={}",
            running.local_api_url, track.id, zone_b
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let rate_b = u32::from_le_bytes([wav_b[24], wav_b[25], wav_b[26], wav_b[27]]);
    let sample_b_l = i16::from_le_bytes([wav_b[44 + 64 * 4], wav_b[44 + 64 * 4 + 1]]);
    assert_eq!(rate_b, 44_100, "Zone B must stay native 44100 Hz");
    assert_eq!(sample_b_l, 16_000, "Zone B must remain bit-exact 16000");

    // Verify live telemetry was recorded for Zone A (processing speed > 0)
    let st_a_after = client.get_zone_dsp(zone_a).await.unwrap();
    let tel = st_a_after
        .telemetry
        .expect("Zone A should report live DSP telemetry after streaming");
    assert!(
        tel.processing_speed_x > 0.0,
        "Expected positive processing speed, got {}",
        tel.processing_speed_x
    );
    assert_eq!(tel.clipped_samples, 0);

    // Test reorder (swap Convolution before Upsampler) & A/B bypass of Upsampler
    let reordered = client
        .reorder_zone_dsp(zone_a, vec![conv_inst_id.clone(), up_inst_id.clone()])
        .await
        .unwrap();
    assert_eq!(reordered.instances[0].instance_id, conv_inst_id);
    assert_eq!(reordered.instances[1].instance_id, up_inst_id);

    client
        .update_zone_dsp_instance(
            zone_a,
            &up_inst_id,
            UpdateZoneDspInstanceRequest {
                label: None,
                enabled: Some(false),
                settings: None,
                allow_non_bit_perfect: false,
            },
        )
        .await
        .unwrap();

    // With Upsampler bypassed, Zone A returns to 44100 Hz while Convolution stays active (~8000)
    let wav_a_bypassed_up = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav?zone_id={}",
            running.local_api_url, track.id, zone_a
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let rate_a2 = u32::from_le_bytes([
        wav_a_bypassed_up[24],
        wav_a_bypassed_up[25],
        wav_a_bypassed_up[26],
        wav_a_bypassed_up[27],
    ]);
    assert_eq!(rate_a2, 44_100, "Bypassing Upsampler must return Zone A to 44100 Hz");

    // Per-zone Bit-Perfect Mode restores Zone A to bit-exact 16000 without deleting its chain
    let bp_a = client.set_zone_dsp_bit_perfect(zone_a, true).await.unwrap();
    assert!(bp_a.bit_perfect_mode);
    assert!(bp_a.signal_path_bit_perfect);
    assert_eq!(bp_a.instances.len(), 2, "Per-zone Bit-Perfect keeps saved filter configs");

    let wav_a_bp = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav?zone_id={}",
            running.local_api_url, track.id, zone_a
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let sample_a_bp = i16::from_le_bytes([wav_a_bp[44 + 64 * 4], wav_a_bp[44 + 64 * 4 + 1]]);
    assert_eq!(sample_a_bp, 16_000, "Per-zone Bit-Perfect Mode must output bit-exact 16000");

    // Clean up an instance via DELETE
    let after_rm = client
        .remove_zone_dsp_instance(zone_a, &up_inst_id)
        .await
        .unwrap();
    assert_eq!(after_rm.instances.len(), 1);

    running.shutdown();
}

#[tokio::test]
async fn test_end_to_end_abi_v1_parametric_eq_declarative_ui_curves_and_actions() {
    use resonance_core::{
        AddZoneDspInstanceRequest, PluginUiActionRequest, PluginUiEvaluateRequest,
    };

    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    write_test_wav_16bit(&music_dir.join("tone.wav"), 48_000, 1024, 16_000);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("peq_ui_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![music_dir.clone()];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    // Install official 10-Band Parametric Equalizer over HTTP and confirm declarative [ui] schema is served
    let peq = client
        .install_reference_plugin("org.resonance.dsp.parametric-eq")
        .await
        .unwrap();
    assert!(peq.ui.is_some(), "API must expose declarative [ui] schema");

    // Attach to a headphone zone over HTTP
    let zone = "zone-hd650";
    let mut init = serde_json::Map::new();
    init.insert("b6_freq".into(), json!(1000.0));
    init.insert("b6_gain".into(), json!(6.0));
    let st = client
        .add_zone_dsp_instance(
            zone,
            AddZoneDspInstanceRequest {
                plugin_id: peq.id.clone(),
                label: Some("Headphone PEQ".into()),
                enabled: true,
                settings: init,
                allow_non_bit_perfect: true,
            },
        )
        .await
        .unwrap();
    assert!(st.instances[0].ui.is_some());
    let inst_id = st.instances[0].instance_id.clone();

    // POST /api/v1/zones/{id}/dsp/instances/{instance_id}/ui/evaluate -> returns 128-point curve + 10 handles
    let eval = client
        .evaluate_zone_dsp_ui(
            zone,
            &inst_id,
            PluginUiEvaluateRequest {
                settings: None,
                sample_rate: Some(48_000),
            },
        )
        .await
        .unwrap();
    assert_eq!(eval.plots.len(), 1);
    assert_eq!(eval.plots[0].handles.len(), 10);
    let combined = eval.plots[0]
        .curves
        .iter()
        .find(|c| c.id == "combined")
        .unwrap();
    assert_eq!(combined.points.len(), 128);

    // POST .../ui/action -> auto_headroom computes exact negative preamp (~ -6.0 dB)
    let ah = client
        .execute_zone_dsp_ui_action(
            zone,
            &inst_id,
            PluginUiActionRequest {
                action_id: "auto_headroom".into(),
                input_text: None,
            },
        )
        .await
        .unwrap();
    assert!(ah.ok);
    assert!((ah.updated_settings["preamp_db"].as_f64().unwrap() + 6.0).abs() <= 0.15);

    // POST .../ui/action -> import_autoeq imports Equalizer APO / REW text over HTTP
    let imp = client
        .execute_zone_dsp_ui_action(
            zone,
            &inst_id,
            PluginUiActionRequest {
                action_id: "import_autoeq".into(),
                input_text: Some(
                    "Preamp: -4.2 dB\nFilter 1: ON LSC Fc 105 Hz Gain 4.0 dB Q 0.71\nFilter 2: ON PK Fc 3200 Hz Gain -2.5 dB Q 1.80".into(),
                ),
            },
        )
        .await
        .unwrap();
    assert!(imp.ok, "import_autoeq failed: {}", imp.message);
    assert!((imp.updated_settings["preamp_db"].as_f64().unwrap() + 4.2).abs() < 0.05);
    assert_eq!(imp.updated_settings["b1_type"].as_str(), Some("low_shelf"));
    assert!((imp.updated_settings["b2_freq"].as_f64().unwrap() - 3200.0).abs() < 0.5);

    // POST .../ui/action -> flatten resets everything back to 0.0 dB
    let flat = client
        .execute_zone_dsp_ui_action(
            zone,
            &inst_id,
            PluginUiActionRequest {
                action_id: "flatten".into(),
                input_text: None,
            },
        )
        .await
        .unwrap();
    assert!(flat.ok);
    assert_eq!(flat.updated_settings["preamp_db"].as_f64(), Some(0.0));
    assert_eq!(flat.updated_settings["b1_gain"].as_f64(), Some(0.0));

    running.shutdown();
}

#[tokio::test]
async fn test_software_volume_plugin_replaces_fixed_output_globally_and_per_zone() {
    use resonance_audio::rasp_sink::{VirtualAcousticLog, VirtualClockSink};
    use resonance_bridge::{
        BridgeConfig, BridgeOutputBackend, RaspVirtualBridgeOutput, start_bridge_with_backends,
    };
    use resonance_core::{AddZoneDspInstanceRequest, BitPerfectPcmFormat};
    use std::sync::{Arc, Mutex as StdMutex};

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("vol_plugin_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let log_a = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
    let log_b = Arc::new(StdMutex::new(VirtualAcousticLog::default()));
    let dac_a: Arc<dyn BridgeOutputBackend> = Arc::new(RaspVirtualBridgeOutput::new(
        "dac-a",
        "Living Room DAC",
        192_000,
        Arc::new(move |spec, _| {
            Ok(Box::new(VirtualClockSink::new(
                spec.clone(),
                &[
                    BitPerfectPcmFormat::S16Le,
                    BitPerfectPcmFormat::S24_3Le,
                    BitPerfectPcmFormat::S32Le,
                ],
                0.0,
                16,
                true,
                Arc::clone(&log_a),
            )?))
        }),
    ));
    let dac_b: Arc<dyn BridgeOutputBackend> = Arc::new(RaspVirtualBridgeOutput::new(
        "dac-b",
        "Desk Reference DAC",
        192_000,
        Arc::new(move |spec, _| {
            Ok(Box::new(VirtualClockSink::new(
                spec.clone(),
                &[
                    BitPerfectPcmFormat::S16Le,
                    BitPerfectPcmFormat::S24_3Le,
                    BitPerfectPcmFormat::S32Le,
                ],
                0.0,
                16,
                true,
                Arc::clone(&log_b),
            )?))
        }),
    ));
    let bridge = start_bridge_with_backends(
        BridgeConfig {
            bridge_id: "rb-vol-test".into(),
            name: "Vol Test Bridge".into(),
            bind_address: "127.0.0.1".into(),
            port: 0,
            auth_token: None,
            enable_mdns: false,
            ..BridgeConfig::default()
        },
        vec![dac_a, dac_b],
    )
    .await
    .unwrap();

    client
        .add_manual_device(&format!("bridge://{}", bridge.bound_addr))
        .await
        .unwrap();

    let zones = client.list_zones().await.unwrap();
    assert_eq!(zones.len(), 2);
    let zone_a_id = zones
        .iter()
        .find(|z| z.name.contains("Living Room DAC"))
        .unwrap()
        .id
        .clone();
    let zone_b_id = zones
        .iter()
        .find(|z| z.name.contains("Desk Reference DAC"))
        .unwrap()
        .id
        .clone();

    // Both idle zones start in fixed-output mode.
    for z in &zones {
        assert!(!z.capabilities.supports_hardware_volume);
        assert_eq!(z.state.hardware_volume, None);
        assert!(!z.state.muted);
    }
    assert!(client.set_volume(&zone_a_id, 50).await.is_err());

    // Install Software Volume (disabled by default -> zones stay fixed).
    let sw = client
        .install_reference_plugin("org.resonance.dsp.software-volume")
        .await
        .unwrap();
    assert!(!sw.enabled);
    assert!(!client.get_zone(&zone_a_id).await.unwrap().capabilities.supports_hardware_volume);

    // Enabling Software Volume globally immediately exposes volume control even while idle.
    client.enable_plugin(&sw.id, true).await.unwrap();
    let za = client.get_zone(&zone_a_id).await.unwrap();
    let zb = client.get_zone(&zone_b_id).await.unwrap();
    assert!(za.capabilities.supports_hardware_volume);
    assert_eq!(za.state.hardware_volume, Some(80));
    assert!(!za.state.muted);
    assert!(zb.capabilities.supports_hardware_volume);
    assert_eq!(zb.state.hardware_volume, Some(80));

    // Adjusting volume and mute via zone transport API updates live state.
    client.set_volume(&zone_a_id, 42).await.unwrap();
    client.set_mute(&zone_a_id, true).await.unwrap();
    let za = client.get_zone(&zone_a_id).await.unwrap();
    assert_eq!(za.state.hardware_volume, Some(42));
    assert!(za.state.muted);

    // Putting Zone B into per-zone Bit-Perfect Mode immediately restores FIXED on Zone B only.
    client.set_zone_dsp_bit_perfect(&zone_b_id, true).await.unwrap();
    let za = client.get_zone(&zone_a_id).await.unwrap();
    let zb = client.get_zone(&zone_b_id).await.unwrap();
    assert!(za.capabilities.supports_hardware_volume);
    assert_eq!(za.state.hardware_volume, Some(42));
    assert!(za.state.muted);
    assert!(!zb.capabilities.supports_hardware_volume);
    assert_eq!(zb.state.hardware_volume, None);
    assert!(!zb.state.muted);

    // Disabling Software Volume globally immediately restores FIXED on Zone A.
    client.disable_plugin(&sw.id).await.unwrap();
    let za = client.get_zone(&zone_a_id).await.unwrap();
    assert!(!za.capabilities.supports_hardware_volume);
    assert_eq!(za.state.hardware_volume, None);
    assert!(!za.state.muted);
    assert!(client.set_volume(&zone_a_id, 55).await.is_err());

    // Attaching Software Volume only to Zone A's per-zone chain enables volume only on Zone A.
    let zchain = client
        .add_zone_dsp_instance(
            &zone_a_id,
            AddZoneDspInstanceRequest {
                plugin_id: sw.id.clone(),
                label: Some("Living Room Volume".into()),
                enabled: true,
                settings: serde_json::Map::new(),
                allow_non_bit_perfect: true,
            },
        )
        .await
        .unwrap();
    let inst_id = zchain.instances[0].instance_id.clone();

    let za = client.get_zone(&zone_a_id).await.unwrap();
    let zb = client.get_zone(&zone_b_id).await.unwrap();
    assert!(za.capabilities.supports_hardware_volume);
    assert_eq!(za.state.hardware_volume, Some(80));
    assert!(!zb.capabilities.supports_hardware_volume);
    assert_eq!(zb.state.hardware_volume, None);

    client.set_volume(&zone_a_id, 65).await.unwrap();
    client.set_mute(&zone_a_id, true).await.unwrap();
    let za = client.get_zone(&zone_a_id).await.unwrap();
    assert_eq!(za.state.hardware_volume, Some(65));
    assert!(za.state.muted);

    // Removing the per-zone instance immediately restores FIXED on Zone A.
    client
        .remove_zone_dsp_instance(&zone_a_id, &inst_id)
        .await
        .unwrap();
    let za = client.get_zone(&zone_a_id).await.unwrap();
    assert!(!za.capabilities.supports_hardware_volume);
    assert_eq!(za.state.hardware_volume, None);
    assert!(!za.state.muted);

    // Clicking global Bit-Perfect Mode and then re-enabling Software Volume must restore
    // transport-bar volume controls on both inheriting zones instead of leaving them FIXED.
    client.set_bit_perfect_mode(true).await.unwrap();
    client.enable_plugin(&sw.id, true).await.unwrap();
    let za = client.get_zone(&zone_a_id).await.unwrap();
    let zb = client.get_zone(&zone_b_id).await.unwrap();
    assert!(za.capabilities.supports_hardware_volume);
    assert_eq!(za.state.hardware_volume, Some(42));
    assert!(zb.capabilities.supports_hardware_volume);
    assert_eq!(zb.state.hardware_volume, Some(42));

    bridge.shutdown();
    running.shutdown();
}

fn escape_wat_bytes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'\\' => out.push_str("\\\\"),
            b'"' => out.push_str("\\\""),
            0x20..=0x7e => out.push(b as char),
            _ => out.push_str(&format!("\\{b:02x}")),
        }
    }
    out
}

#[tokio::test]
async fn test_metadata_provider_plugin_lyrics_wikipedia_gallery_isolation_and_security_e2e() {
    use image::codecs::png::PngEncoder;
    use image::{ColorType, ImageBuffer, ImageEncoder, Rgba};
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::tag::{Accessor, ItemKey, Tag, TagType};

    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let wav_path = music_dir.join("01_so_what.wav");
    write_test_wav_16bit(&wav_path, 44_100, 44_100, 8_000);

    {
        let mut tf = lofty::probe::Probe::open(&wav_path).unwrap().read().unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("So What".into());
        tag.set_artist("Miles Davis".into());
        tag.set_album("Kind of Blue".into());
        tag.set_year(1959);
        tag.insert_text(ItemKey::Lyrics, "Embedded fallback lyrics line".into());
        tf.insert_tag(tag);
        tf.save_to_path(&wav_path, WriteOptions::default()).unwrap();
    }

    // Build a valid PNG with an appended polyglot script payload to verify clean re-encoding.
    let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_pixel(48, 32, Rgba([30, 140, 210, 255]));
    let mut png_with_polyglot = Vec::new();
    PngEncoder::new(&mut png_with_polyglot)
        .write_image(&img, 48, 32, ColorType::Rgba8.into())
        .unwrap();
    png_with_polyglot.extend_from_slice(b"<script>evil_polyglot_marker()</script>");

    let png_bytes = png_with_polyglot.clone();
    let mock_media = axum::Router::new()
        .route(
            "/photo.png",
            axum::routing::get(move || {
                let body = png_bytes.clone();
                async move { ([("content-type", "image/png")], body) }
            }),
        )
        .route(
            "/evil.svg",
            axum::routing::get(|| async {
                (
                    [("content-type", "image/svg+xml")],
                    "<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>",
                )
            }),
        );
    let media_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let media_addr = media_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(media_listener, mock_media).await;
    });

    let test_json = json!({
        "ok": true,
        "message": "<b>Wiki & Lyrics</b> ready"
    })
    .to_string();
    let lyrics_json = json!({
        "found": true,
        "synced_lyrics": "[00:02.00]From custom lyrics plugin\n[00:06.00]Second synced line",
        "attribution": "Mock Lyrics DB",
        "source_url": "https://lyrics.example.org/so-what"
    })
    .to_string();
    let artist_json = json!({
        "found": true,
        "bio": "Miles Davis short bio",
        "similar_artists": ["John Coltrane"],
        "sections": [
            {
                "title": "<h1>Wikipedia Biography</h1>",
                "body": "<p>Formed the classic <b>1959</b> sextet.</p><script>bad()</script>",
                "attribution": "Wikipedia (CC BY-SA 4.0)",
                "source_url": "javascript:alert(1)"
            }
        ],
        "images": [
            {
                "url": format!("http://{media_addr}/photo.png"),
                "caption": "<b>Miles</b> live in 1959",
                "attribution": "Archive Photo",
                "license": "CC BY-SA 4.0",
                "source_url": "https://commons.wikimedia.org/wiki/File:Miles.png"
            },
            {
                "url": format!("http://{media_addr}/evil.svg"),
                "caption": "Should be rejected (SVG)"
            },
            {
                "url": "http://169.254.169.254/latest/meta-data",
                "caption": "Should be rejected (SSRF)"
            }
        ]
    })
    .to_string();
    let album_json = json!({ "unsupported": true }).to_string();

    let off_test = 1024usize;
    let off_lyrics = 2048usize;
    let off_artist = 4096usize;
    let off_album = 8192usize;

    let wat_src = format!(
        r#"(module
          (memory (export "memory") 2)
          (global $bump (mut i32) (i32.const 16384))
          (data (i32.const {off_test}) "{test_esc}")
          (data (i32.const {off_lyrics}) "{lyrics_esc}")
          (data (i32.const {off_artist}) "{artist_esc}")
          (data (i32.const {off_album}) "{album_esc}")

          (func (export "res_api_version") (result i32)
            (i32.const 1)
          )
          (func (export "res_alloc") (param $len i32) (result i32)
            (local $ptr i32)
            (local.set $ptr (global.get $bump))
            (global.set $bump (i32.add (local.get $ptr) (local.get $len)))
            (local.get $ptr)
          )
          (func (export "res_metadata_call") (param $ptr i32) (param $len i32) (result i64)
            ;; serde_json serializes keys alphabetically:
            ;; {{"album":...}}  -> byte[2] == 'a' (97), byte[3] == 'l' (108)
            ;; {{"artist":...}} -> byte[2] == 'a' (97), byte[3] == 'r' (114)
            ;; {{"op":"test_connection",...}} -> byte[7] == 't' (116)
            ;; {{"op":"fetch_lyrics",...}}    -> byte[7] == 'f' (102)
            (if (i32.eq (i32.load8_u (i32.add (local.get $ptr) (i32.const 2))) (i32.const 97))
              (then
                (if (i32.eq (i32.load8_u (i32.add (local.get $ptr) (i32.const 3))) (i32.const 114))
                  (then
                    (return (i64.or
                      (i64.shl (i64.const {off_artist}) (i64.const 32))
                      (i64.const {artist_len})))
                  )
                  (else
                    (return (i64.or
                      (i64.shl (i64.const {off_album}) (i64.const 32))
                      (i64.const {album_len})))
                  )
                )
              )
            )
            (if (i32.eq (i32.load8_u (i32.add (local.get $ptr) (i32.const 7))) (i32.const 116))
              (then
                (return (i64.or
                  (i64.shl (i64.const {off_test}) (i64.const 32))
                  (i64.const {test_len})))
              )
            )
            (i64.or
              (i64.shl (i64.const {off_lyrics}) (i64.const 32))
              (i64.const {lyrics_len}))
          )
        )"#,
        test_esc = escape_wat_bytes(&test_json),
        lyrics_esc = escape_wat_bytes(&lyrics_json),
        artist_esc = escape_wat_bytes(&artist_json),
        album_esc = escape_wat_bytes(&album_json),
        test_len = test_json.len(),
        lyrics_len = lyrics_json.len(),
        artist_len = artist_json.len(),
        album_len = album_json.len(),
    );
    let wasm = wat::parse_str(&wat_src).expect("valid WAT metadata plugin");

    let manifest = r#"
id = "org.example.wiki-lyrics"
name = "Wikipedia & Custom Lyrics"
version = "1.0.0"
api_version = 1
author = "Resonance Test"
description = "Test metadata provider supplying synced lyrics, Wikipedia sections, and gallery images."
capabilities = ["metadata_provider"]
affects_bit_perfect = false

[permissions]
allowed_hosts = []
allow_lan = true
kv_storage = false
"#;
    let rplugin = build_rplugin_bytes(manifest, &wasm, &[]).unwrap();

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("core.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![music_dir];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;

    let running = start_server(cfg.clone()).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let scan = client.trigger_scan_wait().await.unwrap();
    assert_eq!(scan.added_tracks, 1);
    let track_id = client.list_tracks(10, 0).await.unwrap()[0].id.clone();

    let installed = client
        .install_plugin_bytes(Some("wiki-lyrics.rplugin".into()), &rplugin, true)
        .await
        .unwrap();
    assert_eq!(installed.id, "org.example.wiki-lyrics");
    assert!(installed.enabled);

    let test_res = client.test_plugin_metadata(&installed.id).await.unwrap();
    assert!(test_res.ok);
    assert_eq!(test_res.message, "Wiki & Lyrics ready");

    // Dedicated Lyrics API returns synced plugin lyrics by default and lists all providers.
    let lyr_default = client.get_track_lyrics(&track_id, None, false).await.unwrap();
    let active_lyr = lyr_default.lyrics.expect("plugin synced lyrics must be selected");
    assert!(active_lyr.synced);
    assert_eq!(active_lyr.source, "org.example.wiki-lyrics");
    assert_eq!(active_lyr.lines[0].text, "From custom lyrics plugin");
    assert!(
        lyr_default
            .available_providers
            .iter()
            .any(|p| p.id == "embedded-tag" && p.has_lyrics)
    );
    assert!(
        lyr_default
            .available_providers
            .iter()
            .any(|p| p.id == "org.example.wiki-lyrics" && p.synced)
    );

    // Selecting `?provider=embedded-tag` returns the local embedded lyrics instead.
    let lyr_embedded = client
        .get_track_lyrics(&track_id, Some("embedded-tag"), false)
        .await
        .unwrap();
    let emb = lyr_embedded.lyrics.expect("embedded tag lyrics must be returned");
    assert!(!emb.synced);
    assert_eq!(emb.source, "embedded-tag");
    assert_eq!(emb.lines[0].text, "Embedded fallback lyrics line");

    // Now Playing aggregates sanitized editorial sections and host-cached gallery images.
    let np = client.get_now_playing_metadata(&track_id).await.unwrap();
    assert_eq!(np.editorial_sections.len(), 1);
    let sec = &np.editorial_sections[0];
    assert_eq!(sec.provider_id, "org.example.wiki-lyrics");
    assert_eq!(sec.title, "Wikipedia Biography");
    assert!(!sec.body.contains('<'));
    assert!(sec.body.contains("1959"));
    assert_eq!(
        sec.source_url, None,
        "javascript: URLs must be stripped from plugin editorial sections"
    );

    assert_eq!(
        np.artist_gallery.len(),
        1,
        "only the valid raster PNG should be cached; SVG and SSRF URLs must be rejected"
    );
    let photo = &np.artist_gallery[0];
    assert_eq!(photo.caption.as_deref(), Some("Miles live in 1959"));
    assert_eq!(photo.license.as_deref(), Some("CC BY-SA 4.0"));
    assert_eq!((photo.width, photo.height), (48, 32));

    // Fetch via hardened /api/v1/plugin-media/{id} and verify security headers + stripped polyglot.
    let http = reqwest::Client::new();
    let media_resp = http
        .get(format!("{}/api/v1/plugin-media/{}", running.local_api_url, photo.media_id))
        .send()
        .await
        .unwrap();
    assert_eq!(media_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        media_resp.headers().get("content-type").and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        media_resp.headers().get("x-content-type-options").and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        media_resp.headers().get("content-security-policy").and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    let served_bytes = media_resp.bytes().await.unwrap();
    assert!(!served_bytes.windows(8).any(|w| w == b"polyglot"));

    // Verify physical isolation: media_id is NOT in core /api/v1/artwork and separate DB exists.
    let core_art_resp = http
        .get(format!("{}/api/v1/artwork/{}", running.local_api_url, photo.media_id))
        .send()
        .await
        .unwrap();
    assert_eq!(core_art_resp.status(), reqwest::StatusCode::NOT_FOUND);
    assert!(
        cfg.plugins
            .plugins_dir
            .join("metadata_cache")
            .join("metadata_cache.db")
            .exists(),
        "metadata plugins must use an isolated SQLite cache DB separate from core.db"
    );

    // Clearing cache removes the plugin media asset cleanly.
    client.clear_plugin_metadata_cache(&installed.id).await.unwrap();
    let after_clear = http
        .get(format!("{}/api/v1/plugin-media/{}", running.local_api_url, photo.media_id))
        .send()
        .await
        .unwrap();
    assert_eq!(after_clear.status(), reqwest::StatusCode::NOT_FOUND);

    // Re-populate cache, then uninstall plugin and verify full cleanup.
    let np2 = client.get_now_playing_metadata(&track_id).await.unwrap();
    let media_id_2 = np2.artist_gallery[0].media_id.clone();
    client.uninstall_plugin(&installed.id).await.unwrap();
    let after_uninstall = http
        .get(format!("{}/api/v1/plugin-media/{}", running.local_api_url, media_id_2))
        .send()
        .await
        .unwrap();
    assert_eq!(after_uninstall.status(), reqwest::StatusCode::NOT_FOUND);

    running.shutdown();
}

struct MockNetRendererState {
    status: resonance_core::PlaybackStatus,
    position_ms: u64,
    duration_ms: u64,
    volume: u8,
    muted: bool,
    last_loaded_url: Option<String>,
    last_signal_path: Option<resonance_core::SignalPath>,
}

struct MockNetworkRenderer {
    id: String,
    name: String,
    caps: resonance_core::DeviceCapabilities,
    native_group_domain: Option<resonance_protocol::SyncGroupDomain>,
    inner: std::sync::Mutex<MockNetRendererState>,
}

impl MockNetworkRenderer {
    fn new(id: &str, name: &str) -> Self {
        let caps = resonance_core::DeviceCapabilities {
            supported_codecs: vec![
                resonance_core::AudioCodec::Wav,
                resonance_core::AudioCodec::Flac,
            ],
            native_sample_rates: vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000],
            native_bit_depths: vec![16, 24, 32],
            max_sample_rate: Some(192_000),
            max_bit_depth: Some(32),
            exclusive_hardware_path: true,
            supports_hardware_volume: true,
            ..resonance_core::DeviceCapabilities::default()
        };
        Self {
            id: id.to_string(),
            name: name.to_string(),
            caps,
            native_group_domain: None,
            inner: std::sync::Mutex::new(MockNetRendererState {
                status: resonance_core::PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 0,
                volume: 100,
                muted: false,
                last_loaded_url: None,
                last_signal_path: None,
            }),
        }
    }

    fn new_sonos_native(id: &str, name: &str) -> Self {
        let mut r = Self::new(id, name);
        r.native_group_domain = Some(resonance_protocol::SyncGroupDomain::NativeEcosystem {
            domain_id: "org.resonance.renderer.sonos".into(),
            display_name: "Sonos".into(),
        });
        r
    }

    fn last_loaded_url(&self) -> Option<String> {
        self.inner.lock().unwrap().last_loaded_url.clone()
    }
}

#[async_trait::async_trait]
impl resonance_protocol::Renderer for MockNetworkRenderer {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> resonance_core::RendererKind {
        if self.native_group_domain.is_some() {
            resonance_core::RendererKind::Plugin
        } else {
            resonance_core::RendererKind::UpnpAv
        }
    }

    fn capabilities(&self) -> resonance_core::DeviceCapabilities {
        self.caps.clone()
    }

    fn sync_group_domain(&self) -> Option<resonance_protocol::SyncGroupDomain> {
        self.native_group_domain.clone()
    }

    fn native_group_member_id(&self) -> Option<String> {
        self.native_group_domain
            .as_ref()
            .map(|_| format!("uuid:RINCON_{}", self.id))
    }

    async fn join_native_group(&self, _coordinator_member_id: &str) -> resonance_core::Result<()> {
        Ok(())
    }

    async fn load_and_play(
        &self,
        stream: &resonance_protocol::PlayableStream,
        _policy: &resonance_core::BitPerfectPolicy,
    ) -> resonance_core::Result<resonance_core::SignalPath> {
        let fmt = resonance_core::AudioFormatSpec {
            codec: stream.track.codec,
            sample_rate: stream.track.sample_rate,
            bit_depth: stream.track.bit_depth,
            channels: stream.track.channels,
        };
        let sp = resonance_core::SignalPath {
            verdict: resonance_core::BitPerfectVerdict::VerifiedBitPerfect,
            source_format: fmt.clone(),
            output_format: fmt.clone(),
            exclusive_mode: true,
            software_volume_bypassed: true,
            hardware_clock_rate_hz: fmt.sample_rate,
            stages: vec![
                resonance_core::SignalPathStage {
                    name: "Source".into(),
                    detail: fmt.display_badge(),
                    status: resonance_core::SignalStageStatus::BitPerfect,
                },
                resonance_core::SignalPathStage {
                    name: self.name.clone(),
                    detail: "Mock Network Output".into(),
                    status: resonance_core::SignalStageStatus::HardwareExclusive,
                },
            ],
            dsp_telemetry: None,
        };
        let mut st = self.inner.lock().unwrap();
        st.status = resonance_core::PlaybackStatus::Playing;
        st.position_ms = 0;
        st.duration_ms = stream.track.duration_ms;
        st.last_loaded_url = Some(stream.lossless_wav_url.clone());
        st.last_signal_path = Some(sp.clone());
        Ok(sp)
    }

    async fn pause(&self) -> resonance_core::Result<()> {
        self.inner.lock().unwrap().status = resonance_core::PlaybackStatus::Paused;
        Ok(())
    }

    async fn resume(&self) -> resonance_core::Result<()> {
        self.inner.lock().unwrap().status = resonance_core::PlaybackStatus::Playing;
        Ok(())
    }

    async fn stop(&self) -> resonance_core::Result<()> {
        let mut st = self.inner.lock().unwrap();
        st.status = resonance_core::PlaybackStatus::Stopped;
        st.position_ms = 0;
        Ok(())
    }

    async fn seek(&self, position_ms: u64) -> resonance_core::Result<()> {
        self.inner.lock().unwrap().position_ms = position_ms;
        Ok(())
    }

    async fn set_volume(&self, volume: u8) -> resonance_core::Result<()> {
        self.inner.lock().unwrap().volume = volume;
        Ok(())
    }

    async fn set_mute(&self, muted: bool) -> resonance_core::Result<()> {
        self.inner.lock().unwrap().muted = muted;
        Ok(())
    }

    async fn poll_state(&self) -> resonance_core::Result<resonance_protocol::RendererTransportSnapshot> {
        let st = self.inner.lock().unwrap();
        Ok(resonance_protocol::RendererTransportSnapshot {
            status: st.status,
            position_ms: st.position_ms,
            duration_ms: st.duration_ms,
            hardware_volume: Some(st.volume),
            muted: st.muted,
            track_finished: false,
            gapless_advanced: false,
            clock_sample: None,
            position_unavailable: false,
        })
    }

    fn current_signal_path(&self) -> Option<resonance_core::SignalPath> {
        // Simulates a network renderer returning its own raw VerifiedBitPerfect path before
        // PlaybackManager overlays server-side DSP stages.
        self.inner.lock().unwrap().last_signal_path.clone()
    }
}

#[tokio::test]
async fn test_dsp_audit_multi_plugin_chaining_bit_perfect_truthfulness_and_transport_stability() {
    use resonance_audio::AudioDspPipeline;
    use resonance_core::{
        BitPerfectVerdict, CreateZoneGroupRequest, DeviceStatus, DiscoveredDevice, PlaybackStatus,
        RendererKind, ZoneKind,
    };
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    // Write 3 distinct 0.4-second 44.1 kHz stereo 16-bit WAV tracks for fast queue/transport/seek tests.
    write_test_wav_16bit(&music_dir.join("01_alpha.wav"), 44_100, 17_640, 12_000);
    write_test_wav_16bit(&music_dir.join("02_beta.wav"), 44_100, 17_640, 10_000);
    write_test_wav_16bit(&music_dir.join("03_gamma.wav"), 44_100, 17_640, 8_000);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("dsp_audit.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![music_dir];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);
    let http = reqwest::Client::new();

    let scan = client.trigger_scan_wait().await.unwrap();
    assert_eq!(scan.added_tracks, 3);
    let mut tracks = client.list_tracks(10, 0).await.unwrap();
    tracks.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    let track_ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();

    // Register two mock network renderers so we can test standalone + Zone Group behavior.
    let net_a = Arc::new(MockNetworkRenderer::new("upnp:audit-a", "Audit UPnP A"));
    let net_b = Arc::new(MockNetworkRenderer::new("upnp:audit-b", "Audit UPnP B"));
    for r in [&net_a, &net_b] {
        let dev = DiscoveredDevice {
            id: r.id.clone(),
            name: r.name.clone(),
            manufacturer: Some("Resonance".into()),
            model: Some("Mock UPnP".into()),
            address: "http://127.0.0.1:9999".into(),
            renderer_kind: RendererKind::UpnpAv,
            status: DeviceStatus::Online,
            capabilities: r.caps.clone(),
            discovery_method: "test".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        running
            .state
            .playback
            .register_custom_device_and_zone(dev, Arc::clone(r) as Arc<dyn resonance_protocol::Renderer>, ZoneKind::SingleRenderer)
            .await;
    }

    // 1. Install all 6 official DSP reference plugins.
    let dsp_ids = [
        "org.resonance.dsp.upsampler",
        "org.resonance.dsp.parametric-eq",
        "org.resonance.dsp.tone-eq",
        "org.resonance.dsp.headphone-crossfeed",
        "org.resonance.dsp.convolution",
        "org.resonance.dsp.software-volume",
    ];
    for pid in dsp_ids {
        let info = client.install_reference_plugin(pid).await.unwrap();
        assert!(info.affects_bit_perfect, "{pid} must mark affects_bit_perfect=true");
        assert!(!info.enabled, "{pid} must install disabled by default");
    }

    // 2. While strict Bit-Perfect Mode is ON and zone is actively playing:
    //    - A rejected DSP enable (allow_non_bit_perfect=false) must NOT stop playback.
    //    - Uninstalling a non-DSP plugin must NOT stop playback.
    let sp_bp = client
        .play_tracks("upnp:audit-a", track_ids.clone(), 0)
        .await
        .unwrap();
    assert_eq!(sp_bp.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    assert!(
        client
            .enable_plugin("org.resonance.dsp.parametric-eq", false)
            .await
            .is_err()
    );
    let z_after_reject = client.get_zone("upnp:audit-a").await.unwrap();
    assert_eq!(z_after_reject.state.status, PlaybackStatus::Playing);
    assert_eq!(z_after_reject.state.current_queue_index, Some(0));

    // Install and uninstall a non-DSP metadata plugin while music is playing.
    let dummy_wasm = wat::parse_str(
        r#"(module
          (memory (export "memory") 1)
          (func (export "res_api_version") (result i32) (i32.const 1))
          (func (export "res_alloc") (param i32) (result i32) (i32.const 1024))
          (func (export "res_metadata_call") (param i32 i32) (result i64) (i64.const 0))
        )"#,
    )
    .unwrap();
    let dummy_manifest = r#"
id = "org.example.non-dsp"
name = "Non-DSP Helper"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Non-DSP test plugin"
capabilities = ["metadata_provider"]
affects_bit_perfect = false
"#;
    let dummy_pkg = build_rplugin_bytes(dummy_manifest, &dummy_wasm, &[]).unwrap();
    let installed_dummy = client
        .install_plugin_bytes(Some("non-dsp.rplugin".into()), &dummy_pkg, false)
        .await
        .unwrap();
    client.uninstall_plugin(&installed_dummy.id).await.unwrap();
    let z_after_non_dsp_uninstall = client.get_zone("upnp:audit-a").await.unwrap();
    assert_eq!(z_after_non_dsp_uninstall.state.status, PlaybackStatus::Playing);
    assert_eq!(z_after_non_dsp_uninstall.state.current_queue_index, Some(0));

    // Software volume/mute must be refused while strict Bit-Perfect Mode is active.
    assert!(!running.state.plugins.set_software_volume(50).unwrap());
    assert!(!running.state.plugins.set_software_mute(true).unwrap());

    // 3. Enable all 6 DSP plugins concurrently (2+ multi-DSP chain: Upsampler + Parametric EQ +
    //    Tone EQ + Headphone Crossfeed + Convolution + Software Volume).
    for pid in dsp_ids {
        client.enable_plugin(pid, true).await.unwrap();
    }
    let st_all = client.list_plugins().await.unwrap();
    assert!(!st_all.strict_bit_perfect_mode);
    assert!(!st_all.signal_path_bit_perfect);
    assert_eq!(st_all.active_bit_perfect_blocking_plugins.len(), 6);
    assert_eq!(client.health().await.unwrap()["bit_perfect_enforced"], false);

    // Stream /dsp.wav through all 6 chained plugins: verify valid 2x upsampled 88.2 kHz PCM WAV
    // with non-silent finite samples.
    let wav_all = http
        .get(format!("{}/stream/track/{}/dsp.wav", running.local_api_url, track_ids[0]))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(&wav_all[0..4], b"RIFF");
    assert_eq!(&wav_all[8..12], b"WAVE");
    let out_sr = u32::from_le_bytes(wav_all[24..28].try_into().unwrap());
    assert_eq!(out_sr, 88_200, "2x Upsampler chained with 5 other DSP stages must output 88.2 kHz");
    assert!(wav_all.len() > 44 + 4096);
    let any_nonzero = wav_all[44..44 + 4096]
        .as_chunks::<2>()
        .0
        .iter()
        .any(|b| i16::from_le_bytes(*b) != 0);
    assert!(any_nonzero, "6-stage DSP chain must output audible non-zero PCM");

    // 4. Live software volume/mute must NOT bump dsp_revision (preventing filter resets / IR reload
    //    clicks on EQ/Crossfeed/Convolution while dragging volume).
    let rev_before_vol = running.state.plugins.revision();
    assert!(running.state.plugins.set_software_volume(70).unwrap());
    assert!(running.state.plugins.set_software_mute(true).unwrap());
    assert!(running.state.plugins.set_software_mute(false).unwrap());
    assert_eq!(
        running.state.plugins.revision(),
        rev_before_vol,
        "live software volume/mute updates must not bump dsp_revision and reset sibling filters"
    );

    // 5. Play on network zone with DSP enabled and verify volume/mute adjustments NEVER revert
    //    SignalPath back to VerifiedBitPerfect.
    let sp_dsp = client
        .play_tracks("upnp:audit-a", track_ids.clone(), 0)
        .await
        .unwrap();
    assert!(matches!(sp_dsp.verdict, BitPerfectVerdict::EnhancedByPlugins { .. }));
    assert!(
        net_a
            .last_loaded_url()
            .as_deref()
            .is_some_and(|u| u.contains("/dsp.wav?zone_id=")),
        "network zone with active DSP must stream from /dsp.wav"
    );

    client.set_volume("upnp:audit-a", 65).await.unwrap();
    let z_vol = client.get_zone("upnp:audit-a").await.unwrap();
    let sp_after_vol = z_vol.state.signal_path.expect("signal path after volume");
    assert!(
        matches!(sp_after_vol.verdict, BitPerfectVerdict::EnhancedByPlugins { .. }),
        "adjusting volume on a DSP-active network zone must NEVER revert SignalPath to VerifiedBitPerfect, got {:?}",
        sp_after_vol.verdict
    );

    client.set_mute("upnp:audit-a", true).await.unwrap();
    client.set_mute("upnp:audit-a", false).await.unwrap();
    let z_mute = client.get_zone("upnp:audit-a").await.unwrap();
    let sp_after_mute = z_mute.state.signal_path.expect("signal path after mute");
    assert!(
        matches!(sp_after_mute.verdict, BitPerfectVerdict::EnhancedByPlugins { .. }),
        "toggling mute on a DSP-active network zone must NEVER revert SignalPath to VerifiedBitPerfect, got {:?}",
        sp_after_mute.verdict
    );

    // 6. Changing Upsampler settings (factor 2 -> 4) or disabling Upsampler during active playback
    //    must stop the zone cleanly WITHOUT advancing current_queue_index (no accidental track skip!).
    let mut up_settings = serde_json::Map::new();
    up_settings.insert("factor".into(), json!(4));
    client
        .update_plugin_settings(
            "org.resonance.dsp.upsampler",
            UpdatePluginSettingsRequest {
                settings: up_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
    let z_after_up_change = client.get_zone("upnp:audit-a").await.unwrap();
    assert_eq!(z_after_up_change.state.status, PlaybackStatus::Stopped);
    assert_eq!(
        z_after_up_change.state.current_queue_index,
        Some(0),
        "updating Upsampler settings must preserve current track index and never skip tracks"
    );

    // Resume playback, then disable Upsampler and verify queue index still stays at 0.
    client.jump_queue("upnp:audit-a", 0).await.unwrap();
    client
        .disable_plugin("org.resonance.dsp.upsampler")
        .await
        .unwrap();
    let z_after_up_disable = client.get_zone("upnp:audit-a").await.unwrap();
    assert_eq!(z_after_up_disable.state.status, PlaybackStatus::Stopped);
    assert_eq!(z_after_up_disable.state.current_queue_index, Some(0));

    // Verify all transport controls (Play/Jump, Next, Seek, Previous) remain reliable with DSP on.
    client.jump_queue("upnp:audit-a", 0).await.unwrap();
    client.next_track("upnp:audit-a").await.unwrap();
    assert_eq!(
        client.get_zone("upnp:audit-a").await.unwrap().state.current_queue_index,
        Some(1)
    );
    client.seek("upnp:audit-a", 400).await.unwrap();
    client.previous_track("upnp:audit-a").await.unwrap();
    assert_eq!(
        client.get_zone("upnp:audit-a").await.unwrap().state.current_queue_index,
        Some(0)
    );

    // 7. UPnP AV cannot be grouped (non-hardware-synced), while a native Sonos hardware group
    //    with DSP + Software Volume must preserve EnhancedByPlugins across volume/mute.
    assert!(matches!(
        client
            .create_zone_group(&CreateZoneGroupRequest {
                name: "Invalid UPnP Group".into(),
                member_zone_ids: vec!["upnp:audit-a".into(), "upnp:audit-b".into()],
                member_offsets_ms: std::collections::HashMap::new(),
            })
            .await,
        Err(resonance_core::ResonanceError::InvalidArgument(_))
    ));
    let sonos_a = Arc::new(MockNetworkRenderer::new_sonos_native(
        "plugin:org.resonance.renderer.sonos:audit-a",
        "Audit Sonos A",
    ));
    let sonos_b = Arc::new(MockNetworkRenderer::new_sonos_native(
        "plugin:org.resonance.renderer.sonos:audit-b",
        "Audit Sonos B",
    ));
    for r in [&sonos_a, &sonos_b] {
        let dev = DiscoveredDevice {
            id: r.id.clone(),
            name: r.name.clone(),
            manufacturer: Some("Sonos".into()),
            model: Some("Sonos Era 300".into()),
            address: "127.0.0.1:1400".into(),
            renderer_kind: RendererKind::Plugin,
            status: DeviceStatus::Online,
            capabilities: r.caps.clone(),
            discovery_method: "plugin:org.resonance.renderer.sonos".into(),
            control_url: None,
            rendering_control_url: None,
            connection_manager_url: None,
            openhome_playlist_url: None,
            openhome_volume_url: None,
            openhome_time_url: None,
            last_error: None,
        };
        running
            .state
            .playback
            .register_custom_device_and_zone(
                dev,
                Arc::clone(r) as Arc<dyn resonance_protocol::Renderer>,
                ZoneKind::SingleRenderer,
            )
            .await;
    }
    let grp = client
        .create_zone_group(&CreateZoneGroupRequest {
            name: "Audit DSP Group".into(),
            member_zone_ids: vec![sonos_a.id.clone(), sonos_b.id.clone()],
            member_offsets_ms: std::collections::HashMap::new(),
        })
        .await
        .unwrap();
    let grp_sp = client
        .play_tracks(&grp.id, track_ids.clone(), 0)
        .await
        .unwrap();
    assert!(matches!(grp_sp.verdict, BitPerfectVerdict::EnhancedByPlugins { .. }));
    client.set_volume(&grp.id, 55).await.unwrap();
    let grp_after_vol = client.get_zone(&grp.id).await.unwrap();
    assert_eq!(grp_after_vol.state.hardware_volume, Some(55));
    assert!(matches!(
        grp_after_vol.state.signal_path.expect("group sp").verdict,
        BitPerfectVerdict::EnhancedByPlugins { .. }
    ));

    // 8. SlimProto / URL seeking on /dsp.wav?start_ms=200 must seek cleanly (~half payload length).
    let full_eq_wav = http
        .get(format!("{}/stream/track/{}/dsp.wav", running.local_api_url, track_ids[0]))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let seeked_eq_wav = http
        .get(format!(
            "{}/stream/track/{}/dsp.wav?start_ms=200",
            running.local_api_url, track_ids[0]
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(&seeked_eq_wav[0..4], b"RIFF");
    let full_pcm = full_eq_wav.len().saturating_sub(44);
    let seeked_pcm = seeked_eq_wav.len().saturating_sub(44);
    assert!(
        seeked_pcm > full_pcm / 4 && seeked_pcm < (full_pcm * 3) / 4,
        "expected /dsp.wav?start_ms=200 PCM ({seeked_pcm} bytes) to be ~50% of full ({full_pcm} bytes)"
    );

    // 9. Mid-stream fault of an upstream transform plugin must auto-disable it and reconfigure
    //    downstream DSP filters cleanly without crashing.
    let neg_json = r#"{"sample_rate":88200,"channels":2,"bit_depth":16}"#;
    let fault_transform_wat = format!(
        r#"(module
      (memory (export "memory") 4)
      (data (i32.const 0) "Faulty 2x Transform")
      (data (i32.const 64) "{neg_esc}")
      (global $heap (mut i32) (i32.const 4096))
      (global $calls (mut i32) (i32.const 0))
      (func (export "res_api_version") (result i32) (i32.const 1))
      (func (export "res_alloc") (param $len i32) (result i32)
        (local $p i32)
        (local.set $p (i32.and (i32.add (global.get $heap) (i32.const 7)) (i32.const -8)))
        (global.set $heap (i32.add (local.get $p) (local.get $len)))
        (local.get $p))
      (func (export "res_dealloc") (param $p i32) (param $len i32)
        (if (i32.eq (i32.add (local.get $p) (local.get $len)) (global.get $heap))
          (then (global.set $heap (local.get $p)))))
      (func (export "res_dsp_configure") (param i32 i32) (result i32) (i32.const 0))
      (func (export "res_dsp_reset"))
      (func (export "res_dsp_negotiate_output") (param $sr i32) (param $ch i32) (param $bd i32) (param $out_ptr i32) (param $out_cap i32) (result i32)
        (local $i i32)
        (if (i32.lt_s (local.get $out_cap) (i32.const {neg_len}))
          (then (return (i32.const -1))))
        (local.set $i (i32.const 0))
        (loop $cp
          (i32.store8 (i32.add (local.get $out_ptr) (local.get $i)) (i32.load8_u (i32.add (i32.const 64) (local.get $i))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $cp (i32.lt_s (local.get $i) (i32.const {neg_len}))))
        (i32.const {neg_len}))
      (func (export "res_dsp_transform_f64") (param $in i32) (param $frames i32) (param $ch i32) (param $sr i32) (param $out i32) (param $out_cap i32) (result i32)
        (global.set $calls (i32.add (global.get $calls) (i32.const 1)))
        (if (i32.gt_s (global.get $calls) (i32.const 1))
          (then (unreachable)))
        (local.get $frames))
      (func (export "res_dsp_process_f64") (param i32 i32 i32 i32) (result i32) (i32.const 0))
      (func (export "res_dsp_describe_stage") (param $p i32) (param $cap i32) (result i32)
        (i32.const 0))
    )"#,
        neg_esc = escape_wat_bytes(neg_json),
        neg_len = neg_json.len(),
    );
    let fault_wasm = wat::parse_str(&fault_transform_wat).unwrap();
    let fault_manifest = r#"
id = "org.example.fault-transform"
name = "Faulty Transform"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Traps on second transform call"
capabilities = ["audio_dsp"]
affects_bit_perfect = true
"#;
    let fault_pkg = build_rplugin_bytes(fault_manifest, &fault_wasm, &[]).unwrap();
    let fault_info = client
        .install_plugin_bytes(Some("fault-transform.rplugin".into()), &fault_pkg, false)
        .await
        .unwrap();
    client.enable_plugin(&fault_info.id, true).await.unwrap();
    // Place faulty transform first in priority ahead of Headphone Crossfeed.
    client
        .update_plugin_settings(
            &fault_info.id,
            UpdatePluginSettingsRequest {
                settings: serde_json::Map::new(),
                priority: Some(-100),
            },
        )
        .await
        .unwrap();

    running
        .state
        .plugins
        .prepare_stream(44_100, 2, 16)
        .unwrap();
    let in_block = vec![0.25_f64; 128];
    let mut out_block = Vec::new();
    let (ch1, sr1) = running
        .state
        .plugins
        .process_or_transform_f64(&in_block, 2, 44_100, &mut out_block)
        .unwrap();
    assert_eq!((ch1, sr1), (2, 88_200));

    // Second block triggers trap in faulty transform -> auto-disables it and reconfigures
    // downstream stages (Crossfeed/EQ/Volume) at 44_100 Hz cleanly!
    let (ch2, sr2) = running
        .state
        .plugins
        .process_or_transform_f64(&in_block, 2, 44_100, &mut out_block)
        .unwrap();
    assert_eq!((ch2, sr2), (2, 44_100));
    assert!(out_block.iter().all(|s| s.is_finite()));
    assert!(
        !running
            .state
            .plugins
            .active_stages()
            .iter()
            .any(|s| s.plugin_id == fault_info.id),
        "faulted upstream transform plugin must be auto-disabled"
    );

    running.shutdown();
}

#[tokio::test]
async fn test_concurrent_stream_dsp_sessions_isolated_filter_state_and_live_volume() {
    use resonance_audio::AudioDspPipeline;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("dsp_isolation.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    // Install a stateful 1-pole integrator/IIR WASM DSP plugin (y[n] = 0.5 * x[n] + 0.5 * y[n-1])
    // stored in WASM linear memory at offset 0. If two concurrent streams shared the same
    // WasmDspInstance, their state at offset 0 would cross-contaminate!
    let stateful_iir_wat = r#"
(module
  (memory (export "memory") 2)
  (global $heap (mut i32) (i32.const 4096))
  (func (export "res_api_version") (result i32) (i32.const 1))
  (func (export "res_alloc") (param $size i32) (result i32)
    (local $ptr i32)
    (local.set $ptr (global.get $heap))
    (global.set $heap (i32.add (global.get $heap) (local.get $size)))
    (local.get $ptr))
  (func (export "res_dsp_reset")
    (f64.store (i32.const 0) (f64.const 0.0)))
  (func (export "res_dsp_configure") (param i32 i32) (result i32)
    (i32.const 0))
  (func (export "res_dsp_process_f64")
    (param $ptr i32) (param $frames i32) (param $channels i32) (param $sr i32) (result i32)
    (local $total i32)
    (local $i i32)
    (local $addr i32)
    (local $x f64)
    (local $y f64)
    (local.set $total (i32.mul (local.get $frames) (local.get $channels)))
    (local.set $i (i32.const 0))
    (block $done
      (loop $lp
        (br_if $done (i32.ge_u (local.get $i) (local.get $total)))
        (local.set $addr (i32.add (local.get $ptr) (i32.mul (local.get $i) (i32.const 8))))
        (local.set $x (f64.load (local.get $addr)))
        (local.set $y
          (f64.add
            (f64.mul (local.get $x) (f64.const 0.5))
            (f64.mul (f64.load (i32.const 0)) (f64.const 0.5))))
        (f64.store (i32.const 0) (local.get $y))
        (f64.store (local.get $addr) (local.get $y))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $lp)))
    (i32.const 0)))
"#;
    let iir_wasm = wat::parse_str(stateful_iir_wat).unwrap();
    let iir_manifest = r#"
id = "org.example.stateful-iir"
name = "Stateful IIR Filter"
version = "1.0.0"
api_version = 1
author = "Test"
description = "Stateful 1-pole IIR filter for concurrency isolation test"
capabilities = ["audio_dsp"]
affects_bit_perfect = true
"#;
    let iir_pkg = build_rplugin_bytes(iir_manifest, &iir_wasm, &[]).unwrap();
    let info = client
        .install_plugin_bytes(Some("stateful-iir.rplugin".into()), &iir_pkg, false)
        .await
        .unwrap();
    client.enable_plugin(&info.id, true).await.unwrap();

    // Also install & enable reference Software Volume alongside the stateful filter.
    let sw_vol = client
        .install_reference_plugin("org.resonance.dsp.software-volume")
        .await
        .unwrap();
    client.enable_plugin(&sw_vol.id, true).await.unwrap();

    let session_pos = running
        .state
        .plugins
        .new_stream_session()
        .expect("PluginManager must return isolated StreamDspSession");
    let session_neg = running
        .state
        .plugins
        .new_stream_session()
        .expect("second isolated StreamDspSession");
    let session_ref_pos = running
        .state
        .plugins
        .new_stream_session()
        .expect("reference positive session");
    let session_ref_neg = running
        .state
        .plugins
        .new_stream_session()
        .expect("reference negative session");

    for s in [&session_pos, &session_neg, &session_ref_pos, &session_ref_neg] {
        s.prepare_stream(44_100, 2, 16).unwrap();
        s.reset();
    }

    // Compute clean solo reference outputs sequentially for +0.5 DC and -0.5 DC.
    let pos_in = vec![0.5_f64; 256];
    let neg_in = vec![-0.5_f64; 256];
    let mut ref_pos_all = Vec::new();
    let mut ref_neg_all = Vec::new();
    for _ in 0..24 {
        let mut out = Vec::new();
        session_ref_pos
            .process_or_transform_f64(&pos_in, 2, 44_100, &mut out)
            .unwrap();
        ref_pos_all.extend_from_slice(&out);
        session_ref_neg
            .process_or_transform_f64(&neg_in, 2, 44_100, &mut out)
            .unwrap();
        ref_neg_all.extend_from_slice(&out);
    }

    // Now run session_pos (+0.5) and session_neg (-0.5) concurrently on two OS threads!
    let pos_in_c = pos_in.clone();
    let neg_in_c = neg_in.clone();
    let s_pos_c = Arc::clone(&session_pos);
    let s_neg_c = Arc::clone(&session_neg);
    let t1 = std::thread::spawn(move || {
        let mut acc = Vec::new();
        let mut out = Vec::new();
        for _ in 0..24 {
            s_pos_c
                .process_or_transform_f64(&pos_in_c, 2, 44_100, &mut out)
                .unwrap();
            acc.extend_from_slice(&out);
        }
        acc
    });
    let t2 = std::thread::spawn(move || {
        let mut acc = Vec::new();
        let mut out = Vec::new();
        for _ in 0..24 {
            s_neg_c
                .process_or_transform_f64(&neg_in_c, 2, 44_100, &mut out)
                .unwrap();
            acc.extend_from_slice(&out);
        }
        acc
    });

    let conc_pos = t1.join().unwrap();
    let conc_neg = t2.join().unwrap();
    assert_eq!(
        conc_pos, ref_pos_all,
        "concurrent positive stream must match solo reference bit-for-bit without filter corruption"
    );
    assert_eq!(
        conc_neg, ref_neg_all,
        "concurrent negative stream must match solo reference bit-for-bit without filter corruption"
    );

    // Verify live software volume/mute propagates into existing StreamDspSession WITHOUT bumping dsp_revision.
    let rev_before = running.state.plugins.revision();
    assert!(running.state.plugins.set_software_mute(true).unwrap());
    assert_eq!(running.state.plugins.revision(), rev_before);
    let mut muted_out = Vec::new();
    session_pos
        .process_or_transform_f64(&pos_in, 2, 44_100, &mut muted_out)
        .unwrap();
    assert!(
        muted_out.iter().all(|&s| s.abs() < 1e-9),
        "live software mute must propagate to active StreamDspSession without bumping dsp_revision"
    );

    running.shutdown();
}

