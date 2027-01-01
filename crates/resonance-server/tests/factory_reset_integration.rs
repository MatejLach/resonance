//! End-to-end integration tests for Resonance Factory Reset (`POST /api/v1/system/factory-reset`).
//!
//! Verifies explicit confirmation enforcement, full wipe of server state, playlists, plugins,
//! settings, and cached artwork, and guarantees that external user music folders and files
//! are never modified or deleted.

use resonance_client::ResonanceClient;
use resonance_core::{
    CreatePlaylistRequest, DiscoverConfig, FactoryResetRequest, MetadataConfig, ResonanceConfig,
};
use resonance_server::start_server;
use std::path::Path;

fn write_test_wav_16bit(path: &Path, sample_rate: u32, frames: usize, amp: i16) -> Vec<u8> {
    let mut pcm = Vec::with_capacity(frames * 4);
    for _ in 0..frames {
        pcm.extend_from_slice(&amp.to_le_bytes());
        pcm.extend_from_slice(&(-amp).to_le_bytes());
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
    std::fs::write(path, &out).unwrap();
    out
}

#[tokio::test]
async fn test_factory_reset_requires_confirmation_wipes_all_server_state_and_protects_music_files()
{
    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("external_user_music");
    std::fs::create_dir_all(&music_dir).unwrap();

    let track1_path = music_dir.join("01_prelude.wav");
    let track2_path = music_dir.join("02_nocturne.wav");
    let track1_bytes = write_test_wav_16bit(&track1_path, 44_100, 1024, 12_000);
    let track2_bytes = write_test_wav_16bit(&track2_path, 48_000, 1024, 9_500);

    let artwork_dir = tmp.path().join("artwork");
    let plugins_dir = tmp.path().join("plugins");

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("resonance.db");
    cfg.server.artwork_cache_dir = artwork_dir.clone();
    cfg.server.mounts_dir = tmp.path().join("mounts");
    cfg.plugins.plugins_dir = plugins_dir.clone();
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
    let http = reqwest::Client::new();

    // Populate library, playlist, plugin, settings overrides, and cached artwork
    let scan = client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();
    assert_eq!(scan.added_tracks, 2);

    let tracks = client.list_tracks(10, 0).await.unwrap();
    assert_eq!(tracks.len(), 2);

    let playlist = client
        .create_playlist(CreatePlaylistRequest {
            name: "Evening Session".into(),
            description: Some("Lossless favorites".into()),
            track_ids: tracks.iter().map(|t| t.id.clone()).collect(),
        })
        .await
        .unwrap();
    assert_eq!(playlist.track_count, 2);

    let sw = client
        .install_reference_plugin("org.resonance.dsp.software-volume")
        .await
        .unwrap();
    client.enable_plugin(&sw.id, true).await.unwrap();
    let plugin_status_before = client.list_plugins().await.unwrap();
    assert!(!plugin_status_before.strict_bit_perfect_mode);
    assert_eq!(plugin_status_before.plugins.len(), 1);

    let custom_meta = MetadataConfig {
        enrich_on_import: true,
        enable_lrclib_lyrics: false,
        enable_musicbrainz: false,
        write_enriched_metadata_to_files: true,
        ..MetadataConfig::default()
    };
    client.update_metadata_config(&custom_meta).await.unwrap();

    let custom_discover = DiscoverConfig {
        enable_listenbrainz_similarity: true,
        enable_audio_analysis: false,
        analyze_on_import: false,
        forgotten_days_threshold: 14,
        ..DiscoverConfig::default()
    };
    client
        .update_discover_config(&custom_discover)
        .await
        .unwrap();

    std::fs::create_dir_all(&artwork_dir).unwrap();
    let cached_art = artwork_dir.join("cover_abc123.jpg");
    std::fs::write(&cached_art, b"fake-jpeg-bytes").unwrap();
    assert!(cached_art.exists());

    // Unconfirmed request (confirm: false) must be rejected with 400 and leave everything intact
    let unconfirmed = http
        .post(format!("{}/api/v1/system/factory-reset", running.local_api_url))
        .json(&FactoryResetRequest { confirm: false })
        .send()
        .await
        .unwrap();
    assert_eq!(unconfirmed.status(), reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(client.list_tracks(10, 0).await.unwrap().len(), 2);
    assert_eq!(client.list_playlists().await.unwrap().len(), 1);
    assert_eq!(client.list_plugins().await.unwrap().plugins.len(), 1);
    assert!(cached_art.exists());

    // Confirmed factory reset clears all Resonance-managed state
    let report = client.factory_reset().await.unwrap();
    assert_eq!(report.cleared_tracks, 2);
    assert_eq!(report.cleared_playlists, 1);
    assert_eq!(report.uninstalled_plugins, 1);
    assert!(report.removed_artwork_files >= 1);

    // Library, playlists, folders, and plugins are completely empty
    assert!(client.list_tracks(10, 0).await.unwrap().is_empty());
    assert!(client.list_albums(None).await.unwrap().is_empty());
    assert!(client.list_playlists().await.unwrap().is_empty());
    assert!(client.list_folders().await.unwrap().is_empty());

    let plugin_status_after = client.list_plugins().await.unwrap();
    assert!(plugin_status_after.plugins.is_empty());
    assert!(plugin_status_after.strict_bit_perfect_mode);
    assert!(plugin_status_after.signal_path_bit_perfect);

    // Cached artwork and plugin archives are gone (only the emptied live metadata_cache DB dir may remain)
    assert!(!cached_art.exists());
    if plugins_dir.exists() {
        let remaining_plugins: Vec<_> = std::fs::read_dir(&plugins_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "metadata_cache")
            .collect();
        assert!(
            remaining_plugins.is_empty(),
            "expected all plugin archives removed, found {:?}",
            remaining_plugins
                .iter()
                .map(|e| e.file_name())
                .collect::<Vec<_>>()
        );
        let meta_images = plugins_dir.join("metadata_cache").join("images");
        if meta_images.exists() {
            let remaining_images: Vec<_> = std::fs::read_dir(&meta_images)
                .unwrap()
                .filter_map(|e| e.ok())
                .collect();
            assert!(remaining_images.is_empty());
        }
    }

    // Settings are restored to defaults
    let meta_after = client.get_metadata_config().await.unwrap();
    assert!(!meta_after.write_enriched_metadata_to_files);
    assert_eq!(meta_after.enrich_on_import, MetadataConfig::default().enrich_on_import);

    let discover_after = client.get_discover_config().await.unwrap();
    assert!(!discover_after.enable_listenbrainz_similarity);
    assert!(discover_after.enable_audio_analysis);
    assert_eq!(
        discover_after.forgotten_days_threshold,
        DiscoverConfig::default().forgotten_days_threshold
    );

    // User music files on disk are completely untouched and byte-for-byte identical
    assert!(music_dir.exists());
    assert_eq!(std::fs::read(&track1_path).unwrap(), track1_bytes);
    assert_eq!(std::fs::read(&track2_path).unwrap(), track2_bytes);

    running.shutdown();
}
