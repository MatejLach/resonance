//! End-to-end integration tests for Resonance Discover, local playback telemetry,
//! pure-Rust local audio feature extraction, opt-in ListenBrainz similarity, and
//! saving Discover mixes as server-side playlists.

use resonance_client::ResonanceClient;
use resonance_core::{
    DiscoverFeedbackAction, DiscoverFeedbackRequest, DiscoverLens, ResonanceConfig,
    SaveDiscoverPlaylistRequest,
};
use resonance_db::PlayEventInput;
use resonance_server::start_server;
use std::f32::consts::PI;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn write_test_wav(path: &Path, bpm: f32, tone_hz: f32, dynamic: bool) {
    let sr = 22_050u32;
    let seconds = 6.0f32;
    let total = (sr as f32 * seconds) as usize;
    let beat_interval = ((sr as f32) * 60.0 / bpm) as usize;
    let data_bytes = (total * 2) as u32;

    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&sr.to_le_bytes());
    wav.extend_from_slice(&(sr * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());

    for i in 0..total {
        let t = i as f32 / sr as f32;
        let in_beat = i % beat_interval.max(1);
        let env = if dynamic {
            if in_beat < (sr as f32 * 0.06) as usize {
                (-((in_beat as f32) / (sr as f32 * 0.02))).exp()
            } else {
                0.04
            }
        } else if in_beat < (sr as f32 * 0.08) as usize {
            0.94
        } else {
            0.78
        };
        let sample = (env * (2.0 * PI * tone_hz * t).sin()).clamp(-1.0, 1.0);
        let s16 = (sample * 32767.0) as i16;
        wav.extend_from_slice(&s16.to_le_bytes());
    }
    std::fs::write(path, wav).unwrap();
}

#[tokio::test]
async fn test_discover_end_to_end_audio_analysis_feedback_and_save_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let music_dir = dir.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();

    write_test_wav(&music_dir.join("warm_jazz_118.wav"), 118.0, 240.0, true);
    write_test_wav(&music_dir.join("warm_ballad_116.wav"), 116.0, 280.0, true);
    write_test_wav(&music_dir.join("bright_electro_94.wav"), 94.0, 3400.0, false);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = dir.path().join("resonance.db");
    cfg.server.artwork_cache_dir = dir.path().join("artwork");
    cfg.server.mounts_dir = dir.path().join("mounts");
    cfg.plugins.plugins_dir = dir.path().join("plugins");
    cfg.plugins.enabled = false;
    cfg.library.folders = vec![];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.metadata.enrich_on_import = false;
    cfg.metadata.enable_lrclib_lyrics = false;
    cfg.metadata.enable_musicbrainz = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let dcfg = client.get_discover_config().await.unwrap();
    assert!(!dcfg.enable_listenbrainz_similarity);
    assert!(dcfg.enable_audio_analysis);
    assert_eq!(dcfg.forgotten_days_threshold, 60);

    let scan = client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();
    assert_eq!(scan.added_tracks, 3);

    let report = client.trigger_audio_analysis(false, None).await.unwrap();
    let status = client.get_audio_analysis_status().await.unwrap();
    assert_eq!(status.total_tracks, 3);
    assert_eq!(status.analyzed_tracks, 3);
    assert_eq!(status.pending_tracks, 0);
    assert!(report.analyzed_tracks + report.skipped_cached >= 3);

    let mut off_cfg = dcfg.clone();
    off_cfg.enable_audio_analysis = false;
    let saved_off = client.update_discover_config(&off_cfg).await.unwrap();
    assert!(!saved_off.enable_audio_analysis);
    let skipped_report = client.trigger_audio_analysis(false, None).await.unwrap();
    assert_eq!(skipped_report.analyzed_tracks, 0);

    let mut on_cfg = saved_off;
    on_cfg.enable_audio_analysis = true;
    client.update_discover_config(&on_cfg).await.unwrap();

    let tracks = client.list_tracks(50, 0).await.unwrap();
    let warm1 = tracks
        .iter()
        .find(|t| t.file_path.contains("warm_jazz_118"))
        .unwrap()
        .clone();
    let warm2 = tracks
        .iter()
        .find(|t| t.file_path.contains("warm_ballad_116"))
        .unwrap()
        .clone();
    let bright = tracks
        .iter()
        .find(|t| t.file_path.contains("bright_electro_94"))
        .unwrap()
        .clone();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    running
        .state
        .db
        .record_play_event(&PlayEventInput {
            track_id: warm1.id.clone(),
            zone_id: Some("test-dac".into()),
            started_at: now - 120 * 86_400,
            ended_at: now - 120 * 86_400 + 6,
            listened_ms: 6_000,
            track_duration_ms: 6_000,
            completed: true,
            skipped_early: false,
            explicit_start: true,
        })
        .await
        .unwrap();

    let sonic = client
        .get_discover(DiscoverLens::SonicNeighbors, Some(10), Some(1), Some(&warm1.id))
        .await
        .unwrap();
    assert_eq!(sonic.mix.tracks.len(), 2);
    assert_eq!(
        sonic.mix.tracks[0].track.id, warm2.id,
        "sonically similar warm 116 BPM dynamic track should outrank bright compressed 94 BPM track"
    );
    assert!(sonic.mix.tracks[0].bpm.is_some());
    assert!(sonic.mix.tracks[0].dynamic_range_db.is_some());

    let forgotten = client
        .get_discover(DiscoverLens::ForgottenFavorites, Some(10), Some(1), None)
        .await
        .unwrap();
    assert_eq!(forgotten.mix.tracks[0].track.id, warm1.id);

    let fb = client
        .submit_discover_feedback(&DiscoverFeedbackRequest {
            track_id: bright.id.clone(),
            action: DiscoverFeedbackAction::Dismiss,
            snooze_days: None,
        })
        .await
        .unwrap();
    assert!(fb.dismissed);

    let gems = client
        .get_discover(DiscoverLens::HiddenGems, Some(10), Some(1), None)
        .await
        .unwrap();
    assert!(
        !gems.mix.tracks.iter().any(|p| p.track.id == bright.id),
        "dismissed track must be excluded from Discover"
    );

    let track_ids: Vec<String> = gems.mix.tracks.iter().map(|p| p.track.id.clone()).collect();
    let saved_pl = client
        .save_discover_playlist(&SaveDiscoverPlaylistRequest {
            name: "Late Night Gems".into(),
            description: Some("Saved from Discover".into()),
            track_ids: track_ids.clone(),
        })
        .await
        .unwrap();
    assert_eq!(saved_pl.playlist.name, "Late Night Gems");
    assert_eq!(saved_pl.playlist.source.as_deref(), Some("discover"));
    assert_eq!(saved_pl.items.len(), track_ids.len());

    running.shutdown();
}
