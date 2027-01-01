//! End-to-end regression suite protecting Resonance's bit-perfect playback guarantees
//! across HTTP streaming, `resonance-bridge`, Synchronized Zone Groups, UPnP/OpenHome,
//! DSP plugins, capability intersections, and `SignalPath` invariants.

use axum::{Router, http::HeaderMap, routing::post};
use resonance_audio::rasp_sink::{VirtualAcousticLog, VirtualClockSink};
use resonance_bridge::{
    BridgeConfig, BridgeOutputBackend, RaspVirtualBridgeOutput, start_bridge_with_backends,
};
use resonance_client::ResonanceClient;
use resonance_core::{
    AudioCodec, AudioFormatSpec, BitPerfectPcmFormat, BitPerfectPolicy, BitPerfectVerdict,
    CreateZoneGroupRequest, DeviceCapabilities, DeviceStatus, DiscoveredDevice, DspTelemetry,
    PlaybackStatus, RendererKind, ResonanceConfig, ResonanceError, SignalPath, SignalPathStage,
    SignalStageStatus, Track,
};
use resonance_protocol::{PlayableStream, Renderer, decide_bit_perfect_stream};
use resonance_upnp::{OpenHomeRenderer, UpnpAvRenderer};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

fn write_int_wav(path: &Path, sample_rate: u32, bits: u16, frames: usize) -> Vec<u8> {
    let channels: u16 = 2;
    let bytes_per_sample = (bits / 8) as usize;
    let block_align = channels * (bits / 8);
    let byte_rate = sample_rate * block_align as u32;
    let data_size = (frames * channels as usize * bytes_per_sample) as u32;
    let mut buf = Vec::with_capacity(44 + data_size as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_size).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());

    for i in 0..(frames * channels as usize) {
        if bits == 16 {
            let s = ((i as i32 * 257 - 15_000) as i16).to_le_bytes();
            buf.extend_from_slice(&s);
        } else if bits == 24 {
            let s: i32 = ((i as i32 * 6_151) % 8_000_000) - 4_000_000;
            buf.extend_from_slice(&s.to_le_bytes()[0..3]);
        }
    }
    std::fs::write(path, &buf).unwrap();
    buf
}

fn write_float32_wav(path: &Path, sample_rate: u32, frames: usize) -> Vec<u8> {
    let channels: u16 = 2;
    let block_align: u16 = channels * 4;
    let data_size = (frames * block_align as usize) as u32;
    let mut buf = Vec::with_capacity(44 + data_size as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(36 + data_size).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&32u16.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());
    for i in 0..(frames * 2) {
        let v = ((i as f32) * 0.01).sin() * 0.5;
        buf.extend_from_slice(&v.to_le_bytes());
    }
    std::fs::write(path, &buf).unwrap();
    buf
}

fn write_ulaw_wav(path: &Path, sample_rate: u32, frames: usize) -> Vec<u8> {
    let channels: u16 = 2;
    let block_align: u16 = channels;
    let data_size = (frames * block_align as usize) as u32;
    let mut buf = Vec::with_capacity(46 + data_size as usize);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&(38 + data_size).to_le_bytes());
    buf.extend_from_slice(b"WAVEfmt ");
    buf.extend_from_slice(&18u32.to_le_bytes());
    buf.extend_from_slice(&7u16.to_le_bytes()); // WAVE_FORMAT_MULAW
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&(sample_rate * u32::from(block_align)).to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&8u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes()); // cbSize
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());
    buf.resize(46 + data_size as usize, 0x7F);
    std::fs::write(path, &buf).unwrap();
    buf
}

fn test_server_config(tmp: &Path) -> ResonanceConfig {
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "0.0.0.0".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.join("resonance.db");
    cfg.server.artwork_cache_dir = tmp.join("artwork");
    cfg.library.folders = vec![];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_slimproto = false;
    cfg.metadata.enrich_on_import = false;
    cfg.plugins.plugins_dir = tmp.join("plugins");
    cfg
}

#[tokio::test]
async fn test_http_lossless_wav_preserves_bit_exact_pcm_and_rejects_float_and_ulaw() {
    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();

    let wav_16 = write_int_wav(&music_dir.join("01_int16.wav"), 44_100, 16, 256);
    let wav_24 = write_int_wav(&music_dir.join("02_int24.wav"), 96_000, 24, 256);
    let _wav_f32 = write_float32_wav(&music_dir.join("03_float32.wav"), 48_000, 256);
    let _wav_ulaw = write_ulaw_wav(&music_dir.join("04_ulaw.wav"), 44_100, 256);

    let running = resonance_server::start_server(test_server_config(tmp.path()))
        .await
        .unwrap();
    let client = ResonanceClient::new(&running.local_api_url);
    client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();

    let tracks = client.list_tracks(100, 0).await.unwrap();
    let tr_16 = tracks
        .iter()
        .find(|t| t.file_path.ends_with("01_int16.wav"))
        .unwrap();
    let tr_24 = tracks
        .iter()
        .find(|t| t.file_path.ends_with("02_int24.wav"))
        .unwrap();
    let tr_f32 = tracks
        .iter()
        .find(|t| t.file_path.ends_with("03_float32.wav"))
        .unwrap();
    let tr_ulaw = tracks
        .iter()
        .find(|t| t.file_path.ends_with("04_ulaw.wav"))
        .unwrap();

    let http = reqwest::Client::new();

    // 16-bit and 24-bit integer WAVs unpack bit-for-bit identically over /lossless.wav
    let unpacked_16 = http
        .get(format!(
            "{}/stream/track/{}/lossless.wav",
            running.local_api_url, tr_16.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(unpacked_16.status(), reqwest::StatusCode::OK);
    let body_16 = unpacked_16.bytes().await.unwrap();
    assert_eq!(&body_16[44..], &wav_16[44..]);

    let unpacked_24 = http
        .get(format!(
            "{}/stream/track/{}/lossless.wav",
            running.local_api_url, tr_24.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(unpacked_24.status(), reqwest::StatusCode::OK);
    let body_24 = unpacked_24.bytes().await.unwrap();
    assert_eq!(&body_24[44..], &wav_24[44..]);

    // `?start_ms=1` on a 96 kHz 24-bit stereo WAV seeks to frame 96 (576 bytes) bit-identically.
    let seeked_24 = http
        .get(format!(
            "{}/stream/track/{}/lossless.wav?start_ms=1",
            running.local_api_url, tr_24.id
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(seeked_24.status(), reqwest::StatusCode::OK);
    let expected_pcm = &wav_24[44 + 96 * 6..];
    assert_eq!(
        seeked_24
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok()),
        Some(44 + expected_pcm.len())
    );
    let seeked_body = seeked_24.bytes().await.unwrap();
    assert_eq!(&seeked_body[44..], expected_pcm);

    // 32-bit IEEE float and u-law WAVs must be strictly refused on /lossless.wav
    for (label, tr) in [("float32", tr_f32), ("ulaw", tr_ulaw)] {
        let resp = http
            .get(format!(
                "{}/stream/track/{}/lossless.wav",
                running.local_api_url, tr.id
            ))
            .send()
            .await
            .unwrap();
        assert!(
            !resp.status().is_success(),
            "/lossless.wav must reject non-bit-exact integer source '{label}', got HTTP {}",
            resp.status()
        );
    }

    running.shutdown();
}

#[tokio::test]
async fn test_resonance_bridge_zone_bit_perfect_blocking_and_dsp_downgrade_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();

    let wav_96 = write_int_wav(&music_dir.join("01_96k.wav"), 96_000, 24, 512);
    let expected_pcm_96 = &wav_96[44..];
    let _wav_192 = write_int_wav(&music_dir.join("02_192k.wav"), 192_000, 24, 512);

    // Start a real RASP resonance-bridge capped at 96 kHz with bit-exact PCM capture.
    let log = Arc::new(Mutex::new(VirtualAcousticLog::default()));
    let log_for_sink = Arc::clone(&log);
    let dac = Arc::new(RaspVirtualBridgeOutput::new(
        "dac-96",
        "Bridge DAC 96k",
        96_000,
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
                Arc::clone(&log_for_sink),
            )?))
        }),
    ));
    let bridge = start_bridge_with_backends(
        BridgeConfig {
            bridge_id: "bridge-e2e".into(),
            name: "Listening Room Bridge".into(),
            bind_address: "127.0.0.1".into(),
            port: 0,
            auth_token: None,
            enable_mdns: false,
            ..BridgeConfig::default()
        },
        vec![dac as Arc<dyn BridgeOutputBackend>],
    )
    .await
    .unwrap();

    let running = resonance_server::start_server(test_server_config(tmp.path()))
        .await
        .unwrap();
    let client = ResonanceClient::new(&running.local_api_url);
    client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();

    let tracks = client.list_tracks(100, 0).await.unwrap();
    let tr_96 = tracks.iter().find(|t| t.sample_rate == 96_000).unwrap();
    let tr_192 = tracks.iter().find(|t| t.sample_rate == 192_000).unwrap();

    // Register the bridge manually via server API
    let added = client
        .add_manual_device(&format!("bridge://127.0.0.1:{}", bridge.bound_addr.port()))
        .await
        .unwrap();
    let zone_id = added.id.clone();

    let wait_for_pcm = |min_bytes: usize| {
        let log_ref = Arc::clone(&log);
        async move {
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(3_000);
            loop {
                {
                    let g = log_ref.lock().unwrap();
                    if g.captured_audio_pcm.len() >= min_bytes {
                        return g.captured_audio_pcm.clone();
                    }
                }
                if std::time::Instant::now() >= deadline {
                    return log_ref.lock().unwrap().captured_audio_pcm.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        }
    };

    // 24/96 plays bit-perfectly over RASP with exact unmodified 24-bit integer PCM reaching the DAC
    let sp_96 = client.play_tracks(&zone_id, vec![tr_96.id.clone()], 0).await.unwrap();
    assert_eq!(sp_96.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    let captured_bp = wait_for_pcm(expected_pcm_96.len()).await;
    assert!(
        captured_bp.len() >= expected_pcm_96.len(),
        "expected at least {} PCM bytes at remote RASP DAC, got {}",
        expected_pcm_96.len(),
        captured_bp.len()
    );
    assert_eq!(&captured_bp[..expected_pcm_96.len()], expected_pcm_96);

    // Volume & mute are strictly refused on fixed bridge output
    assert!(matches!(
        client.set_volume(&zone_id, 50).await,
        Err(ResonanceError::BitPerfectBlocked(_))
    ));
    assert!(matches!(
        client.set_mute(&zone_id, true).await,
        Err(ResonanceError::BitPerfectBlocked(_))
    ));

    // 24/192 is blocked on 96 kHz bridge AND zone state records BlockedIncompatible (no stale BitPerfect)
    let err_192 = client
        .play_tracks(&zone_id, vec![tr_192.id.clone()], 0)
        .await
        .unwrap_err();
    assert!(matches!(err_192, ResonanceError::BitPerfectBlocked(_)));
    let zones = client.list_zones().await.unwrap();
    let z = zones.iter().find(|z| z.id == zone_id).unwrap();
    assert_eq!(z.state.status, PlaybackStatus::Error);
    assert!(matches!(
        z.state.signal_path.as_ref().map(|p| &p.verdict),
        Some(BitPerfectVerdict::BlockedIncompatible { .. })
    ));

    // Enabling Software Volume DSP processes PCM server-side over RASP and honestly marks EnhancedByPlugins
    let sw_bytes = resonance_plugins::reference_plugins::software_volume_rplugin().unwrap();
    let installed = client
        .install_plugin_bytes(Some("software-volume.rplugin".into()), &sw_bytes, false)
        .await
        .unwrap();
    let enabled = client.enable_plugin(&installed.id, true).await.unwrap();
    assert!(enabled.enabled);

    let sp_dsp = client
        .play_tracks(&zone_id, vec![tr_96.id.clone()], 0)
        .await
        .unwrap();
    assert!(
        matches!(sp_dsp.verdict, BitPerfectVerdict::EnhancedByPlugins { .. }),
        "bridge playback with active DSP must report EnhancedByPlugins, got {:?}",
        sp_dsp.verdict
    );
    assert!(!sp_dsp.software_volume_bypassed);
    let captured_dsp = wait_for_pcm(expected_pcm_96.len()).await;
    assert!(
        captured_dsp.len() >= expected_pcm_96.len()
            && &captured_dsp[..expected_pcm_96.len()] != expected_pcm_96,
        "server-side Software Volume DSP must alter PCM bytes sent over RASP"
    );

    // Restoring Bit-Perfect Mode returns bridge playback to exact unmodified VerifiedBitPerfect PCM
    client.set_bit_perfect_mode(true).await.unwrap();
    let sp_restored = client
        .play_tracks(&zone_id, vec![tr_96.id.clone()], 0)
        .await
        .unwrap();
    assert_eq!(sp_restored.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    assert!(sp_restored.software_volume_bypassed);
    let captured_restored = wait_for_pcm(expected_pcm_96.len()).await;
    assert!(captured_restored.len() >= expected_pcm_96.len());
    assert_eq!(&captured_restored[..expected_pcm_96.len()], expected_pcm_96);

    bridge.shutdown();
    running.shutdown();
}

#[tokio::test]
async fn test_synchronized_zone_group_with_bridge_enforces_intersection_and_honest_verdicts() {
    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();

    let _wav_48 = write_int_wav(&music_dir.join("01_48k.wav"), 48_000, 24, 512);
    let _wav_192 = write_int_wav(&music_dir.join("02_192k.wav"), 192_000, 24, 512);

    // Bridge output 1: exclusive 192 kHz DAC; Bridge output 2: non-exclusive 96 kHz DAC
    let log_hi = Arc::new(Mutex::new(VirtualAcousticLog::default()));
    let log_sh = Arc::new(Mutex::new(VirtualAcousticLog::default()));
    let dac_hi = Arc::new(RaspVirtualBridgeOutput::new(
        "dac-hi",
        "Main 192k DAC",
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
                Arc::clone(&log_hi),
            )?))
        }),
    ));
    let dac_shared_96 = Arc::new(RaspVirtualBridgeOutput::with_capabilities(
        "dac-shared-96",
        "Kitchen Shared 96k",
        DeviceCapabilities {
            supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
            native_sample_rates: vec![44_100, 48_000, 96_000],
            native_bit_depths: vec![16, 24],
            max_sample_rate: Some(96_000),
            max_bit_depth: Some(24),
            supports_gapless: true,
            supports_seek: true,
            supports_hardware_volume: false,
            exclusive_hardware_path: false,
            protocol_info: vec!["shared".into(), "rasp".into()],
        },
        Arc::new(move |spec, _| {
            Ok(Box::new(VirtualClockSink::new(
                spec.clone(),
                &[
                    BitPerfectPcmFormat::S16Le,
                    BitPerfectPcmFormat::S24_3Le,
                    BitPerfectPcmFormat::S32Le,
                ],
                0.0,
                20,
                false,
                Arc::clone(&log_sh),
            )?))
        }),
    ));
    let bridge = start_bridge_with_backends(
        BridgeConfig {
            bridge_id: "bridge-group".into(),
            name: "Multiroom Bridge".into(),
            bind_address: "127.0.0.1".into(),
            port: 0,
            auth_token: None,
            enable_mdns: false,
            ..BridgeConfig::default()
        },
        vec![
            dac_hi as Arc<dyn BridgeOutputBackend>,
            dac_shared_96 as Arc<dyn BridgeOutputBackend>,
        ],
    )
    .await
    .unwrap();

    let running = resonance_server::start_server(test_server_config(tmp.path()))
        .await
        .unwrap();
    let client = ResonanceClient::new(&running.local_api_url);
    client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();
    client
        .add_manual_device(&format!("bridge://127.0.0.1:{}", bridge.bound_addr.port()))
        .await
        .unwrap();

    let zones = client.list_zones().await.unwrap();
    let z_hi = zones.iter().find(|z| z.id.ends_with("dac-hi")).unwrap();
    let z_sh = zones
        .iter()
        .find(|z| z.id.ends_with("dac-shared-96"))
        .unwrap();

    let group = client
        .create_zone_group(&CreateZoneGroupRequest {
            name: "Whole House".into(),
            member_zone_ids: vec![z_hi.id.clone(), z_sh.id.clone()],
            member_offsets_ms: HashMap::new(),
        })
        .await
        .unwrap();

    let tracks = client.list_tracks(100, 0).await.unwrap();
    let tr_48 = tracks.iter().find(|t| t.sample_rate == 48_000).unwrap();
    let tr_192 = tracks.iter().find(|t| t.sample_rate == 192_000).unwrap();

    // 192 kHz must be blocked by the 96 kHz member ceiling
    assert!(matches!(
        client
            .play_tracks(&group.id, vec![tr_192.id.clone()], 0)
            .await,
        Err(ResonanceError::BitPerfectBlocked(_))
    ));

    // 48 kHz plays on both members, but group verdict MUST downgrade to NonBitPerfect because one member is non-exclusive
    let sp_group = client
        .play_tracks(&group.id, vec![tr_48.id.clone()], 0)
        .await
        .unwrap();
    assert!(
        matches!(sp_group.verdict, BitPerfectVerdict::NonBitPerfect { .. }),
        "group containing a non-exclusive member must not claim VerifiedBitPerfect, got {:?}",
        sp_group.verdict
    );
    assert!(!sp_group.exclusive_mode);

    bridge.shutdown();
    running.shutdown();
}

#[test]
fn test_signal_path_invariant_matrix_never_leaks_false_bit_perfect() {
    let base_fmt = AudioFormatSpec {
        codec: AudioCodec::Flac,
        sample_rate: 96_000,
        bit_depth: 24,
        channels: 2,
    };
    let clean_path = |verdict: BitPerfectVerdict| SignalPath {
        verdict,
        source_format: base_fmt.clone(),
        output_format: base_fmt.clone(),
        exclusive_mode: true,
        software_volume_bypassed: true,
        hardware_clock_rate_hz: 96_000,
        stages: vec![
            SignalPathStage {
                name: "Source".into(),
                detail: "24-bit / 96 kHz FLAC".into(),
                status: SignalStageStatus::BitPerfect,
            },
            SignalPathStage {
                name: "DAC".into(),
                detail: "Hardware Exclusive".into(),
                status: SignalStageStatus::HardwareExclusive,
            },
        ],
        dsp_telemetry: None,
    };

    for initial_verdict in [
        BitPerfectVerdict::VerifiedBitPerfect,
        BitPerfectVerdict::VerifiedBitPerfectUnpacked,
    ] {
        // Control: clean path stays bit-perfect
        let mut ok = clean_path(initial_verdict.clone());
        ok.enforce_bit_perfect_invariants();
        assert!(ok.verdict.is_bit_perfect());

        // Every lossy or unknown codec must downgrade
        for lossy in [
            AudioCodec::Mp3,
            AudioCodec::Aac,
            AudioCodec::OggVorbis,
            AudioCodec::Opus,
            AudioCodec::Unknown,
        ] {
            let mut p = clean_path(initial_verdict.clone());
            p.source_format.codec = lossy;
            p.output_format.codec = lossy;
            p.enforce_bit_perfect_invariants();
            assert!(
                !p.verdict.is_bit_perfect(),
                "codec {lossy:?} leaked VerifiedBitPerfect"
            );
        }

        // Zero metadata fields
        let mut p_sr0 = clean_path(initial_verdict.clone());
        p_sr0.source_format.sample_rate = 0;
        p_sr0.enforce_bit_perfect_invariants();
        assert!(!p_sr0.verdict.is_bit_perfect());

        let mut p_bd0 = clean_path(initial_verdict.clone());
        p_bd0.source_format.bit_depth = 0;
        p_bd0.enforce_bit_perfect_invariants();
        assert!(!p_bd0.verdict.is_bit_perfect());

        let mut p_ch0 = clean_path(initial_verdict.clone());
        p_ch0.source_format.channels = 0;
        p_ch0.enforce_bit_perfect_invariants();
        assert!(!p_ch0.verdict.is_bit_perfect());

        // Rate / clock / channel mismatch / bit-depth narrowing
        let mut p_rate = clean_path(initial_verdict.clone());
        p_rate.output_format.sample_rate = 48_000;
        p_rate.enforce_bit_perfect_invariants();
        assert!(!p_rate.verdict.is_bit_perfect());

        let mut p_clk = clean_path(initial_verdict.clone());
        p_clk.hardware_clock_rate_hz = 48_000;
        p_clk.enforce_bit_perfect_invariants();
        assert!(!p_clk.verdict.is_bit_perfect());

        let mut p_ch = clean_path(initial_verdict.clone());
        p_ch.output_format.channels = 1;
        p_ch.enforce_bit_perfect_invariants();
        assert!(!p_ch.verdict.is_bit_perfect());

        let mut p_narrow = clean_path(initial_verdict.clone());
        p_narrow.output_format.bit_depth = 16;
        p_narrow.enforce_bit_perfect_invariants();
        assert!(!p_narrow.verdict.is_bit_perfect());

        // Non-exclusive / software volume / DSP telemetry / non-bit-perfect stage
        let mut p_excl = clean_path(initial_verdict.clone());
        p_excl.exclusive_mode = false;
        p_excl.enforce_bit_perfect_invariants();
        assert!(!p_excl.verdict.is_bit_perfect());

        let mut p_vol = clean_path(initial_verdict.clone());
        p_vol.software_volume_bypassed = false;
        p_vol.enforce_bit_perfect_invariants();
        assert!(!p_vol.verdict.is_bit_perfect());

        let mut p_dsp = clean_path(initial_verdict.clone());
        p_dsp.dsp_telemetry = Some(DspTelemetry {
            processing_speed_x: 50.0,
            clipped_samples: 0,
            peak_dbfs: -6.0,
        });
        p_dsp.enforce_bit_perfect_invariants();
        assert!(!p_dsp.verdict.is_bit_perfect());

        for bad_stage in [
            SignalStageStatus::Enhanced,
            SignalStageStatus::NonBitPerfect,
            SignalStageStatus::Blocked,
        ] {
            let mut p_st = clean_path(initial_verdict.clone());
            p_st.stages.push(SignalPathStage {
                name: "Bad Stage".into(),
                detail: "Alters signal".into(),
                status: bad_stage,
            });
            p_st.enforce_bit_perfect_invariants();
            assert!(
                !p_st.verdict.is_bit_perfect(),
                "stage status {bad_stage:?} leaked VerifiedBitPerfect"
            );
        }
    }
}

#[tokio::test]
async fn test_upnp_and_openhome_live_volume_and_mute_downgrade_signal_path() {
    let vol_state = Arc::new(Mutex::new((100u8, false)));
    let st_rc = Arc::clone(&vol_state);
    let st_oh = Arc::clone(&vol_state);

    let app = Router::new()
        .route(
            "/av",
            post(|| async {
                "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".to_string()
            }),
        )
        .route(
            "/rc",
            post(move |headers: HeaderMap, body: String| {
                let st = Arc::clone(&st_rc);
                async move {
                    let act = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let mut g = st.lock().unwrap();
                    if act.contains("#SetVolume")
                        && let Some(s) = body.split("<DesiredVolume>").nth(1)
                        && let Some(v) = s.split("</DesiredVolume>").next()
                        && let Ok(n) = v.parse::<u8>()
                    {
                        g.0 = n;
                    } else if act.contains("#SetMute") {
                        g.1 = body.contains("<DesiredMute>1</DesiredMute>");
                    }
                    if act.contains("#GetVolume") {
                        format!("<s:Envelope><s:Body><u:GetVolumeResponse><CurrentVolume>{}</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>", g.0)
                    } else if act.contains("#GetMute") {
                        format!("<s:Envelope><s:Body><u:GetMuteResponse><CurrentMute>{}</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>", if g.1 { 1 } else { 0 })
                    } else {
                        "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".to_string()
                    }
                }
            }),
        )
        .route(
            "/oh-pl",
            post(|headers: HeaderMap| async move {
                let act = headers
                    .get("soapaction")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if act.contains("#Insert") {
                    "<s:Envelope><s:Body><u:InsertResponse><NewId>1</NewId></u:InsertResponse></s:Body></s:Envelope>".to_string()
                } else if act.contains("#TransportState") {
                    "<s:Envelope><s:Body><u:TransportStateResponse><Value>Playing</Value></u:TransportStateResponse></s:Body></s:Envelope>".to_string()
                } else {
                    "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".to_string()
                }
            }),
        )
        .route(
            "/oh-vol",
            post(move |headers: HeaderMap, body: String| {
                let st = Arc::clone(&st_oh);
                async move {
                    let act = headers
                        .get("soapaction")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let mut g = st.lock().unwrap();
                    if act.contains("#SetVolume")
                        && let Some(s) = body.split("<Value>").nth(1)
                        && let Some(v) = s.split("</Value>").next()
                        && let Ok(n) = v.parse::<u8>()
                    {
                        g.0 = n;
                    } else if act.contains("#SetMute") {
                        g.1 = body.contains("<Value>1</Value>");
                    }
                    if act.contains("#Characteristics") {
                        "<s:Envelope><s:Body><u:CharacteristicsResponse><VolumeMax>100</VolumeMax></u:CharacteristicsResponse></s:Body></s:Envelope>".to_string()
                    } else if act.contains("#Volume") {
                        format!("<s:Envelope><s:Body><u:VolumeResponse><Value>{}</Value></u:VolumeResponse></s:Body></s:Envelope>", g.0)
                    } else if act.contains("#Mute") {
                        format!("<s:Envelope><s:Body><u:MuteResponse><Value>{}</Value></u:MuteResponse></s:Body></s:Envelope>", if g.1 { 1 } else { 0 })
                    } else {
                        "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".to_string()
                    }
                }
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let caps = DeviceCapabilities {
        supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
        native_sample_rates: vec![44_100, 48_000, 96_000],
        native_bit_depths: vec![16, 24],
        max_sample_rate: Some(96_000),
        max_bit_depth: Some(24),
        supports_gapless: true,
        supports_seek: true,
        supports_hardware_volume: true,
        exclusive_hardware_path: true,
        protocol_info: vec![],
    };
    let track = Track {
        id: "t-upnp".into(),
        album_id: None,
        album_title: Some("Album".into()),
        artist_id: None,
        artist_name: Some("Artist".into()),
        title: "Track".into(),
        track_number: Some(1),
        disc_number: Some(1),
        duration_ms: 120_000,
        composer: None,
        genre: None,
        year: Some(2025),
        codec: AudioCodec::Flac,
        sample_rate: 96_000,
        bit_depth: 24,
        channels: 2,
        file_path: "/music/t.flac".into(),
        file_size_bytes: 1024,
        artwork_id: None,
        created_at: 0,
    };
    let stream = PlayableStream {
        track,
        raw_stream_url: "http://127.0.0.1:8765/stream/track/t-upnp.flac".into(),
        lossless_wav_url: "http://127.0.0.1:8765/stream/track/t-upnp/lossless.wav".into(),
        artwork_url: None,
    };
    let policy = BitPerfectPolicy::default();

    // UPnP AV Renderer: unity -> VerifiedBitPerfect, attenuated/muted -> NonBitPerfect, restored -> VerifiedBitPerfect
    let upnp_dev = DiscoveredDevice {
        id: "upnp:test".into(),
        name: "Test UPnP".into(),
        manufacturer: None,
        model: None,
        address: format!("http://{addr}"),
        renderer_kind: RendererKind::UpnpAv,
        status: DeviceStatus::Online,
        capabilities: caps.clone(),
        discovery_method: "test".into(),
        control_url: Some(format!("http://{addr}/av")),
        rendering_control_url: Some(format!("http://{addr}/rc")),
        connection_manager_url: None,
        openhome_playlist_url: None,
        openhome_volume_url: None,
        openhome_time_url: None,
        last_error: None,
    };
    let upnp = UpnpAvRenderer::from_device(upnp_dev).unwrap();
    let sp = upnp.load_and_play(&stream, &policy).await.unwrap();
    assert_eq!(sp.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    upnp.set_volume(65).await.unwrap();
    assert!(matches!(
        upnp.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::NonBitPerfect { .. }
    ));
    upnp.set_volume(100).await.unwrap();
    assert_eq!(
        upnp.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::VerifiedBitPerfect
    );
    upnp.set_mute(true).await.unwrap();
    assert!(matches!(
        upnp.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::NonBitPerfect { .. }
    ));
    upnp.set_mute(false).await.unwrap();
    assert_eq!(
        upnp.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::VerifiedBitPerfect
    );

    // OpenHome Renderer: unity -> VerifiedBitPerfect, attenuated/muted -> NonBitPerfect, restored -> VerifiedBitPerfect
    let oh_dev = DiscoveredDevice {
        id: "oh:test".into(),
        name: "Test OpenHome".into(),
        manufacturer: None,
        model: None,
        address: format!("http://{addr}"),
        renderer_kind: RendererKind::OpenHome,
        status: DeviceStatus::Online,
        capabilities: caps,
        discovery_method: "test".into(),
        control_url: None,
        rendering_control_url: None,
        connection_manager_url: None,
        openhome_playlist_url: Some(format!("http://{addr}/oh-pl")),
        openhome_volume_url: Some(format!("http://{addr}/oh-vol")),
        openhome_time_url: None,
        last_error: None,
    };
    let oh = OpenHomeRenderer::from_device(oh_dev).unwrap();
    let sp_oh = oh.load_and_play(&stream, &policy).await.unwrap();
    assert_eq!(sp_oh.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    oh.set_volume(60).await.unwrap();
    assert!(matches!(
        oh.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::NonBitPerfect { .. }
    ));
    oh.set_volume(100).await.unwrap();
    assert_eq!(
        oh.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::VerifiedBitPerfect
    );
    oh.set_mute(true).await.unwrap();
    assert!(matches!(
        oh.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::NonBitPerfect { .. }
    ));
    oh.set_mute(false).await.unwrap();
    assert_eq!(
        oh.current_signal_path().unwrap().verdict,
        BitPerfectVerdict::VerifiedBitPerfect
    );

    srv.abort();
}

#[test]
fn test_capabilities_intersection_and_protocol_decision_edge_cases() {
    let a = DeviceCapabilities {
        supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
        native_sample_rates: vec![44_100, 88_200],
        native_bit_depths: vec![16],
        max_sample_rate: Some(88_200),
        max_bit_depth: Some(16),
        exclusive_hardware_path: true,
        ..DeviceCapabilities::default()
    };
    let b = DeviceCapabilities {
        supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
        native_sample_rates: vec![48_000, 96_000],
        native_bit_depths: vec![24],
        max_sample_rate: Some(96_000),
        max_bit_depth: Some(24),
        exclusive_hardware_path: true,
        ..DeviceCapabilities::default()
    };
    let inter = DeviceCapabilities::intersect(&[a, b]);
    assert!(!inter.supports_sample_rate(44_100));
    assert!(!inter.supports_sample_rate(48_000));
    assert!(inter.supports_bit_depth(16));
    assert!(!inter.supports_bit_depth(24));

    // DSD cannot be silently unpacked via /lossless.wav
    let wav_only = DeviceCapabilities {
        supported_codecs: vec![AudioCodec::Wav],
        native_sample_rates: vec![2_822_400],
        native_bit_depths: vec![1],
        max_sample_rate: Some(2_822_400),
        max_bit_depth: Some(1),
        exclusive_hardware_path: true,
        ..DeviceCapabilities::default()
    };
    let dsd_track = Track {
        id: "t-dsd".into(),
        album_id: None,
        album_title: None,
        artist_id: None,
        artist_name: None,
        title: "DSD64".into(),
        track_number: Some(1),
        disc_number: Some(1),
        duration_ms: 60_000,
        composer: None,
        genre: None,
        year: None,
        codec: AudioCodec::Dsd,
        sample_rate: 2_822_400,
        bit_depth: 1,
        channels: 2,
        file_path: "/music/test.dsf".into(),
        file_size_bytes: 1024,
        artwork_id: None,
        created_at: 0,
    };
    let dsd_stream = PlayableStream {
        track: dsd_track,
        raw_stream_url: "http://127.0.0.1:8765/stream/track/t-dsd.dsf".into(),
        lossless_wav_url: "http://127.0.0.1:8765/stream/track/t-dsd/lossless.wav".into(),
        artwork_url: None,
    };
    assert!(matches!(
        decide_bit_perfect_stream(
            &dsd_stream,
            &wav_only,
            &BitPerfectPolicy::default(),
            "WAV DAC",
            "UPnP"
        ),
        Err(ResonanceError::BitPerfectBlocked(_))
    ));
}
