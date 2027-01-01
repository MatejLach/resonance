//! End-to-end integration tests for server-side mixed-source playlists, M3U8 export/import,
//! Subsonic playlist import, and official music_source WASM plugin playlist import
//! (Jellyfin & Plex).

use axum::Router;
use axum::extract::Query;
use axum::routing::{get, post};
use resonance_client::ResonanceClient;
use resonance_core::{
    AddPlaylistTracksRequest, AudioCodec, CreatePlaylistRequest, ImportM3uPlaylistRequest,
    ImportRemotePlaylistRequest, ResonanceConfig, ServerEvent, UpdatePlaylistRequest,
    UpdatePluginSettingsRequest,
};
use resonance_db::UpsertTrackInput;
use resonance_server::{RunningServer, start_server};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::time::Duration;

async fn boot_test_server() -> (tempfile::TempDir, RunningServer) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("playlists_test.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = Vec::new();
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;

    let running = start_server(cfg).await.unwrap();
    (tmp, running)
}

fn make_track_input(title: &str, artist: &str, album: &str, path: &str) -> UpsertTrackInput {
    UpsertTrackInput {
        title: title.into(),
        album_title: Some(album.into()),
        artist_name: Some(artist.into()),
        album_artist_name: Some(artist.into()),
        track_number: Some(1),
        disc_number: Some(1),
        duration_ms: 210_000,
        composer: None,
        genre: Some("Jazz".into()),
        year: Some(1960),
        label: None,
        catalog_number: None,
        codec: AudioCodec::Flac,
        sample_rate: 96_000,
        bit_depth: 24,
        channels: 2,
        file_path: path.into(),
        file_size_bytes: 40_000_000,
        file_modified_at: 1_700_000_000,
        content_hash: None,
        artwork_id: None,
    }
}

#[tokio::test]
async fn test_mixed_source_playlist_crud_multi_client_sync_and_m3u8_roundtrip() {
    let (_tmp, running) = boot_test_server().await;
    let db = running.state.db.clone();

    let (local_id, _) = db
        .upsert_track(&make_track_input(
            "So What",
            "Miles Davis",
            "Kind of Blue",
            "/srv/music/Miles Davis/Kind of Blue/01 So What.flac",
        ))
        .await
        .unwrap();
    let (subsonic_id, _) = db
        .upsert_track(&make_track_input(
            "Blue in Green",
            "Miles Davis",
            "Kind of Blue",
            "plugin://org.resonance.source.subsonic/song-77",
        ))
        .await
        .unwrap();
    let (plex_id, _) = db
        .upsert_track(&make_track_input(
            "Take Five",
            "Dave Brubeck",
            "Time Out",
            "plugin://org.resonance.source.plex/5001",
        ))
        .await
        .unwrap();

    // Two completely independent clients connected to the same Resonance Core server
    let client_a = ResonanceClient::new(&running.local_api_url);
    let client_b = ResonanceClient::new(&running.local_api_url);
    let mut ws_rx = client_b.spawn_event_listener();
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Client A creates a server-side playlist mixing Local + Subsonic + Plex tracks
    let created = client_a
        .create_playlist(CreatePlaylistRequest {
            name: "Mixed Audiophile Night".into(),
            description: Some("Local, Subsonic, and Plex together".into()),
            track_ids: vec![local_id.clone(), subsonic_id.clone(), plex_id.clone()],
        })
        .await
        .unwrap();
    assert_eq!(created.track_count, 3);
    assert_eq!(created.total_duration_ms, 630_000);

    // Client B receives the real-time WebSocket PlaylistCreated event
    let created_ev = tokio::time::timeout(Duration::from_secs(3), ws_rx.recv())
        .await
        .expect("timed out waiting for PlaylistCreated")
        .expect("ws stream closed");
    assert!(matches!(created_ev, ServerEvent::PlaylistCreated { .. }));

    // Client B sees the exact same playlist and mixed sources
    let list_b = client_b.list_playlists().await.unwrap();
    assert_eq!(list_b.len(), 1);
    assert_eq!(list_b[0].id, created.id);

    let detail_b = client_b.get_playlist(&created.id).await.unwrap();
    assert_eq!(detail_b.items.len(), 3);
    assert_eq!(detail_b.items[0].track.source_label(), "Local");
    assert_eq!(detail_b.items[1].track.source_label(), "Subsonic");
    assert_eq!(detail_b.items[2].track.source_label(), "Plex");

    // Reorder: move Plex track to the front
    let reordered = client_a
        .reorder_playlist(
            &created.id,
            vec![
                detail_b.items[2].item_id.clone(),
                detail_b.items[0].item_id.clone(),
                detail_b.items[1].item_id.clone(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(reordered.items[0].track.title, "Take Five");
    assert_eq!(reordered.items[1].track.title, "So What");
    assert_eq!(reordered.items[2].track.title, "Blue in Green");

    // Export as M3U8 and verify round-trip re-import
    let m3u8 = client_b.export_playlist_m3u8(&created.id).await.unwrap();
    assert!(m3u8.starts_with("#EXTM3U\n#PLAYLIST:Mixed Audiophile Night\n"));
    assert!(m3u8.contains("plugin://org.resonance.source.plex/5001"));
    assert!(m3u8.contains("plugin://org.resonance.source.subsonic/song-77"));

    let imported = client_a
        .import_m3u_playlist(ImportM3uPlaylistRequest {
            name: Some("Roundtrip Copy".into()),
            description: None,
            content: m3u8,
            playlist_id: None,
        })
        .await
        .unwrap();
    assert_eq!(imported.imported_tracks, 3);
    assert_eq!(imported.skipped_entries, 0);
    assert_eq!(imported.playlist.source.as_deref(), Some("m3u"));

    // Rename, remove middle item, and delete copy
    let renamed = client_a
        .update_playlist(
            &created.id,
            UpdatePlaylistRequest {
                name: Some("Late Night Sessions".into()),
                description: Some("Curated mix".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.name, "Late Night Sessions");

    let after_rem = client_a
        .remove_playlist_item(&created.id, &reordered.items[1].item_id)
        .await
        .unwrap();
    assert_eq!(after_rem.items.len(), 2);

    client_b.delete_playlist(&imported.playlist.id).await.unwrap();
    assert_eq!(client_a.list_playlists().await.unwrap().len(), 1);

    running.shutdown();
}

#[tokio::test]
async fn test_subsonic_playlist_listing_and_import_then_mix_with_local() {
    // Boot mock Subsonic / OpenSubsonic server
    let mock_router = Router::new()
        .route(
            "/rest/ping",
            get(|| async {
                axum::Json(json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "type": "navidrome",
                        "serverVersion": "0.53.0",
                        "openSubsonic": true
                    }
                }))
            }),
        )
        .route(
            "/rest/getPlaylists",
            get(|| async {
                axum::Json(json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "playlists": {
                            "playlist": [
                                {
                                    "id": "sub-pl-1",
                                    "name": "Navidrome Hi-Res Favorites",
                                    "comment": "Lossless studio masters",
                                    "songCount": 2,
                                    "duration": 420
                                }
                            ]
                        }
                    }
                }))
            }),
        )
        .route(
            "/rest/getPlaylist",
            get(|Query(params): Query<HashMap<String, String>>| async move {
                let id = params.get("id").cloned().unwrap_or_default();
                axum::Json(json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "playlist": {
                            "id": id,
                            "name": "Navidrome Hi-Res Favorites",
                            "comment": "Lossless studio masters",
                            "entry": [
                                {
                                    "id": "s-101",
                                    "title": "Freddie Freeloader",
                                    "album": "Kind of Blue",
                                    "artist": "Miles Davis",
                                    "track": 2,
                                    "duration": 210,
                                    "suffix": "flac",
                                    "contentType": "audio/flac",
                                    "samplingRate": 96000,
                                    "bitDepth": 24,
                                    "channelCount": 2,
                                    "size": 45000000
                                },
                                {
                                    "id": "s-102",
                                    "title": "All Blues",
                                    "album": "Kind of Blue",
                                    "artist": "Miles Davis",
                                    "track": 4,
                                    "duration": 210,
                                    "suffix": "flac",
                                    "contentType": "audio/flac",
                                    "samplingRate": 96000,
                                    "bitDepth": 24,
                                    "channelCount": 2,
                                    "size": 46000000
                                }
                            ]
                        }
                    }
                }))
            }),
        );

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let (_tmp, running) = boot_test_server().await;
    let client = ResonanceClient::new(&running.local_api_url);

    let installed = client
        .install_reference_plugin("org.resonance.source.subsonic")
        .await
        .unwrap();

    let mut settings = Map::new();
    settings.insert("server_url".into(), Value::String(format!("http://{mock_addr}")));
    settings.insert("auth_mode".into(), Value::String("token_salt".into()));
    settings.insert("username".into(), Value::String("alice".into()));
    settings.insert("password".into(), Value::String("secret123".into()));
    settings.insert("lossless_only".into(), Value::Bool(true));
    client
        .update_plugin_settings(
            &installed.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();
    client
        .enable_plugin(&installed.id, false)
        .await
        .unwrap();

    let remote_lists = client
        .list_plugin_source_playlists(&installed.id)
        .await
        .unwrap();
    assert_eq!(remote_lists.len(), 1);
    assert_eq!(remote_lists[0].external_id, "sub-pl-1");
    assert_eq!(remote_lists[0].name, "Navidrome Hi-Res Favorites");

    // Import playlist directly from Subsonic plugin (even before running a full library sync)
    let report = client
        .import_plugin_source_playlist(
            &installed.id,
            ImportRemotePlaylistRequest {
                external_id: "sub-pl-1".into(),
                name: None,
                playlist_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(report.imported_tracks, 2);
    assert_eq!(report.playlist.name, "Navidrome Hi-Res Favorites");

    // Now mix a local track into the imported Subsonic playlist
    let (local_id, _) = running
        .state
        .db
        .upsert_track(&make_track_input(
            "Local Encore",
            "Bill Evans",
            "Waltz for Debby",
            "/srv/music/Bill Evans/01 Local Encore.flac",
        ))
        .await
        .unwrap();

    let mixed = client
        .add_playlist_tracks(
            &report.playlist.id,
            AddPlaylistTracksRequest {
                track_ids: vec![local_id],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(mixed.items.len(), 3);
    assert_eq!(mixed.items[0].track.source_label(), "Subsonic");
    assert_eq!(mixed.items[1].track.source_label(), "Subsonic");
    assert_eq!(mixed.items[2].track.source_label(), "Local");

    running.shutdown();
}

#[tokio::test]
async fn test_jellyfin_official_wasm_plugin_playlist_listing_and_import() {
    let mock_router = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|| async {
                axum::Json(json!({
                    "AccessToken": "jf-tok-1",
                    "User": { "Id": "user-1", "Name": "alice" }
                }))
            }),
        )
        .route(
            "/Users/user-1/Items",
            get(|| async {
                axum::Json(json!({
                    "Items": [
                        {
                            "Id": "jf-pl-9",
                            "Name": "Jellyfin Jazz Classics",
                            "MediaType": "Audio",
                            "Overview": "Imported from Jellyfin",
                            "ChildCount": 1,
                            "RunTimeTicks": 2_400_000_000u64
                        }
                    ],
                    "TotalRecordCount": 1
                }))
            }),
        )
        .route(
            "/Users/user-1/Items/jf-pl-9",
            get(|| async {
                axum::Json(json!({
                    "Id": "jf-pl-9",
                    "Name": "Jellyfin Jazz Classics",
                    "Overview": "Imported from Jellyfin"
                }))
            }),
        )
        .route(
            "/Playlists/jf-pl-9/Items",
            get(|| async {
                axum::Json(json!({
                    "Items": [
                        {
                            "Id": "jf-trk-1",
                            "Name": "Autumn Leaves",
                            "Artists": ["Cannonball Adderley"],
                            "Album": "Somethin' Else",
                            "IndexNumber": 1,
                            "ParentIndexNumber": 1,
                            "RunTimeTicks": 2_400_000_000u64,
                            "ProductionYear": 1958,
                            "Genres": ["Jazz"],
                            "MediaSources": [{
                                "Container": "flac",
                                "MediaStreams": [{
                                    "Type": "Audio",
                                    "Codec": "flac",
                                    "SampleRate": 96000,
                                    "BitDepth": 24,
                                    "Channels": 2
                                }]
                            }]
                        }
                    ]
                }))
            }),
        );

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_router).await;
    });

    let (_tmp, running) = boot_test_server().await;
    let client = ResonanceClient::new(&running.local_api_url);

    let installed = client
        .install_reference_plugin("org.resonance.source.jellyfin")
        .await
        .unwrap();

    let mut settings = Map::new();
    settings.insert("server_url".into(), Value::String(format!("http://{mock_addr}")));
    settings.insert("username".into(), Value::String("alice".into()));
    settings.insert("password".into(), Value::String("pass123".into()));
    settings.insert("lossless_only".into(), Value::Bool(true));

    client
        .update_plugin_settings(
            &installed.id,
            UpdatePluginSettingsRequest {
                settings,
                priority: None,
            },
        )
        .await
        .unwrap();
    client.enable_plugin(&installed.id, false).await.unwrap();

    let remote_playlists = client
        .list_plugin_source_playlists(&installed.id)
        .await
        .unwrap();
    assert_eq!(remote_playlists.len(), 1);
    assert_eq!(remote_playlists[0].external_id, "jf-pl-9");
    assert_eq!(remote_playlists[0].name, "Jellyfin Jazz Classics");

    let report = client
        .import_plugin_source_playlist(
            &installed.id,
            ImportRemotePlaylistRequest {
                external_id: "jf-pl-9".into(),
                name: None,
                playlist_id: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(report.imported_tracks, 1);
    assert_eq!(report.playlist.name, "Jellyfin Jazz Classics");
    assert_eq!(
        report.playlist.source.as_deref(),
        Some("plugin:org.resonance.source.jellyfin")
    );

    let detail = client.get_playlist(&report.playlist.id).await.unwrap();
    assert_eq!(detail.items.len(), 1);
    assert_eq!(detail.items[0].track.title, "Autumn Leaves");
    assert_eq!(detail.items[0].track.source_label(), "Jellyfin");

    running.shutdown();
}
