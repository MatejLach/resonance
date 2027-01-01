//! End-to-end integration tests for `resonance-rooms`:
//! - Real `iroh` QUIC P2P connections between independent Resonance servers
//! - Cross-library metadata track matching (Local FLAC <-> Plex Remaster <-> Subsonic)
//! - Bidirectional sync with real `resonance-server` playlists over REST + WebSocket
//! - Security isolation: wrong ALPN rejected at TLS handshake; wrong room secret rejected at MAC check
//! - 3-peer mesh convergence with concurrent edits

use resonance_client::{ResonanceClient, RoomsCompanionClient};
use resonance_core::{AddPlaylistTracksRequest, AudioCodec, ResonanceConfig};
use resonance_db::UpsertTrackInput;
use resonance_rooms::{
    MatchConfidence, PortableTrackDescriptor, ROOMS_ALPN, RoomsConfig, RoomSecret,
    start_rooms_daemon,
};
use resonance_server::{RunningServer, start_server};
use serde_json::json;
use std::time::Duration;

async fn boot_resonance_server() -> (tempfile::TempDir, RunningServer) {
    boot_resonance_server_with_auth(None).await
}

async fn boot_resonance_server_with_auth(
    auth_token: Option<&str>,
) -> (tempfile::TempDir, RunningServer) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.auth_token = auth_token.map(ToString::to_string);
    cfg.server.database_path = tmp.path().join("resonance.db");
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

fn track_input(
    title: &str,
    artist: &str,
    album: &str,
    duration_ms: u64,
    path: &str,
) -> UpsertTrackInput {
    UpsertTrackInput {
        title: title.into(),
        album_title: Some(album.into()),
        artist_name: Some(artist.into()),
        album_artist_name: Some(artist.into()),
        track_number: Some(1),
        disc_number: Some(1),
        duration_ms,
        composer: None,
        genre: Some("Jazz".into()),
        year: Some(1959),
        label: None,
        catalog_number: None,
        codec: AudioCodec::Flac,
        sample_rate: 96_000,
        bit_depth: 24,
        channels: 2,
        file_path: path.into(),
        file_size_bytes: 50_000_000,
        file_modified_at: 1_700_000_000,
        content_hash: None,
        artwork_id: None,
    }
}

#[tokio::test]
async fn test_two_resonance_servers_p2p_room_sync_cross_source_matching_and_bidirectional_playlist() {
    let (_tmp_a, srv_a) = boot_resonance_server().await;
    let (_tmp_b, srv_b) = boot_resonance_server().await;

    // Alice's library: local FLAC files
    let (a_sowhat, _) = srv_a
        .state
        .db
        .upsert_track(&track_input(
            "So What",
            "Miles Davis",
            "Kind of Blue",
            562_000,
            "/music/Miles Davis/Kind of Blue/01 So What.flac",
        ))
        .await
        .unwrap();
    let (a_rare, _) = srv_a
        .state
        .db
        .upsert_track(&track_input(
            "Alice Private Vinyl Rip",
            "Local Trio",
            "Basement Tape",
            240_000,
            "/music/Local Trio/01 Alice Private Vinyl Rip.flac",
        ))
        .await
        .unwrap();
    let (_a_takefive, _) = srv_a
        .state
        .db
        .upsert_track(&track_input(
            "Take Five",
            "Dave Brubeck",
            "Time Out",
            324_000,
            "/music/Dave Brubeck/03 Take Five.flac",
        ))
        .await
        .unwrap();

    // Bob's library: different editions & sources (Plex remaster + Subsonic)
    let (b_sowhat_plex, _) = srv_b
        .state
        .db
        .upsert_track(&track_input(
            "So What (2011 Remaster)",
            "Miles Davis",
            "Kind of Blue (Legacy Edition)",
            562_400,
            "plugin://org.resonance.source.plex/9001",
        ))
        .await
        .unwrap();
    let (b_takefive_sub, _) = srv_b
        .state
        .db
        .upsert_track(&track_input(
            "Take Five",
            "Dave Brubeck",
            "Time Out",
            324_000,
            "plugin://org.resonance.source.subsonic/song-55",
        ))
        .await
        .unwrap();

    let rooms_dir_a = tempfile::tempdir().unwrap();
    let rooms_dir_b = tempfile::tempdir().unwrap();

    let daemon_a = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv_a.local_api_url.clone(),
            display_name: "Alice".into(),
            data_dir: rooms_dir_a.path().to_path_buf(),
            relay_url: None,
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let daemon_b = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv_b.local_api_url.clone(),
            display_name: "Bob".into(),
            data_dir: rooms_dir_b.path().to_path_buf(),
            relay_url: None,
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Alice creates a collaborative room and adds 2 tracks
    let created = daemon_a
        .engine
        .create_room("Friday Jazz Club", Some("Shared favorites"))
        .await
        .unwrap();
    let room_id = created.summary.room_id.clone();
    daemon_a
        .engine
        .add_local_track_to_room(&room_id, &a_sowhat)
        .await
        .unwrap();
    let after_alice_adds = daemon_a
        .engine
        .add_local_track_to_room(&room_id, &a_rare)
        .await
        .unwrap();
    assert_eq!(after_alice_adds.summary.total_entries, 2);
    assert_eq!(after_alice_adds.summary.matched_entries, 2);

    // Bob joins via Alice's invite URI over real iroh direct P2P QUIC!
    let bob_joined = daemon_b
        .engine
        .join_room(&after_alice_adds.summary.invite_uri)
        .await
        .unwrap();
    assert_eq!(bob_joined.summary.name, "Friday Jazz Club");
    assert_eq!(bob_joined.summary.total_entries, 2);
    assert_eq!(bob_joined.summary.matched_entries, 1);
    assert_eq!(bob_joined.summary.unmatched_entries, 1);
    assert_eq!(
        bob_joined.entries[0].matched_track_id.as_deref(),
        Some(b_sowhat_plex.as_str())
    );
    assert_eq!(bob_joined.entries[0].matched_source.as_deref(), Some("Plex"));
    assert_eq!(
        bob_joined.entries[1].match_confidence,
        MatchConfidence::Unmatched
    );
    assert!(
        bob_joined
            .summary
            .peers
            .iter()
            .any(|p| p.display_name == "Alice" && p.connection_kind == "direct_p2p"),
        "expected direct_p2p connection to Alice, got: {:?}",
        bob_joined.summary.peers
    );

    // Verify Bob's Resonance server has the linked playlist materialized with Bob's Plex track
    let client_b = ResonanceClient::new(&srv_b.local_api_url);
    let bob_pl_id = bob_joined
        .summary
        .local_playlist_id
        .clone()
        .expect("linked Resonance playlist created on Bob's server");
    let bob_pl = client_b.get_playlist(&bob_pl_id).await.unwrap();
    assert_eq!(bob_pl.items.len(), 1);
    assert_eq!(bob_pl.items[0].track.id, b_sowhat_plex);

    // Bob edits his linked Resonance playlist directly on Resonance Server B (adds Subsonic track)!
    // Give the WebSocket listener a brief moment to connect before mutating.
    tokio::time::sleep(Duration::from_millis(150)).await;
    client_b
        .add_playlist_tracks(
            &bob_pl_id,
            AddPlaylistTracksRequest {
                track_ids: vec![b_takefive_sub],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Wait for WebSocket -> CRDT op -> iroh P2P push -> Alice's Resonance playlist update
    let mut alice_synced = false;
    for _ in 0..30 {
        let a_detail = daemon_a.engine.get_room_detail(&room_id).await.unwrap();
        if a_detail.entries.len() == 3
            && a_detail.entries.iter().any(|e| e.track.title == "Take Five")
        {
            alice_synced = true;
            assert_eq!(a_detail.summary.matched_entries, 3);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        alice_synced,
        "Bob's Resonance playlist edit should propagate P2P to Alice automatically"
    );

    // Alice deletes her private rip & moves "Take Five" to position 0
    let a_detail = daemon_a.engine.get_room_detail(&room_id).await.unwrap();
    let rare_entry_id = a_detail
        .entries
        .iter()
        .find(|e| e.track.title == "Alice Private Vinyl Rip")
        .unwrap()
        .entry_id
        .clone();
    let takefive_entry_id = a_detail
        .entries
        .iter()
        .find(|e| e.track.title == "Take Five")
        .unwrap()
        .entry_id
        .clone();

    daemon_a
        .engine
        .remove_entry_from_room(&room_id, &rare_entry_id)
        .await
        .unwrap();
    daemon_a
        .engine
        .move_entry_in_room(&room_id, &takefive_entry_id, 0)
        .await
        .unwrap();

    // Bob should immediately see the exact new order: ["Take Five", "So What"]
    let bob_final = daemon_b.engine.get_room_detail(&room_id).await.unwrap();
    let bob_titles: Vec<&str> = bob_final
        .entries
        .iter()
        .map(|e| e.track.title.as_str())
        .collect();
    assert_eq!(bob_titles, vec!["Take Five", "So What"]);
    assert_eq!(bob_final.summary.matched_entries, 2);

    // And Bob's Resonance server playlist matches exact order!
    let bob_pl_final = client_b.get_playlist(&bob_pl_id).await.unwrap();
    assert_eq!(bob_pl_final.items.len(), 2);
    assert_eq!(bob_pl_final.items[0].track.title, "Take Five");
    assert_eq!(bob_pl_final.items[1].track.title, "So What (2011 Remaster)");

    daemon_a.shutdown().await;
    daemon_b.shutdown().await;
    srv_a.shutdown();
    srv_b.shutdown();
}

#[tokio::test]
async fn test_security_wrong_alpn_and_wrong_room_secret_are_strictly_rejected() {
    let (_tmp_a, srv_a) = boot_resonance_server().await;
    let rooms_dir_a = tempfile::tempdir().unwrap();

    let daemon_a = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv_a.local_api_url.clone(),
            display_name: "Alice".into(),
            data_dir: rooms_dir_a.path().to_path_buf(),
            relay_url: None,
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let room = daemon_a
        .engine
        .create_room("Private Family Room", None)
        .await
        .unwrap();
    let room_id = room.summary.room_id.clone();

    // Build an intruder iroh endpoint
    let intruder = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await
        .unwrap();

    let wrong_alpn = intruder
        .connect(daemon_a.engine.endpoint_addr(), b"/other-app/v1")
        .await;
    assert!(
        wrong_alpn.is_err(),
        "non-Resonance ALPN must be rejected at QUIC TLS handshake"
    );

    let conn = intruder
        .connect(daemon_a.engine.endpoint_addr(), ROOMS_ALPN)
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let wrong_secret = RoomSecret::generate();
    let fake_frame = wrong_secret.encrypt(&room_id, b"{}").unwrap();
    let forged = serde_json::to_vec(&json!({
        "room_id": room_id,
        "nonce_b64": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        "mac_hex": "00".repeat(32),
        "payload": fake_frame,
    }))
    .unwrap();
    let len = (forged.len() as u32).to_be_bytes();
    send.write_all(&len).await.unwrap();
    send.write_all(&forged).await.unwrap();
    let _ = send.finish();

    let mut resp_buf = [0u8; 4];
    let read_res = recv.read_exact(&mut resp_buf).await;
    assert!(
        read_res.is_err(),
        "intruder without valid room secret MAC must not receive any room data"
    );

    // Also verify a classical-only peer (no X25519MLKEM768) is rejected at the TLS handshake
    #[allow(deprecated)]
    let classical_only_provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let classical_peer = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .crypto_provider(classical_only_provider)
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let classical_conn = tokio::time::timeout(
        Duration::from_secs(5),
        classical_peer.connect(daemon_a.engine.endpoint_addr(), ROOMS_ALPN),
    )
    .await
    .expect("classical-only peer rejection should not time out");
    assert!(
        classical_conn.is_err(),
        "classical-only (non-X25519MLKEM768) peer must be rejected at QUIC TLS handshake"
    );
    classical_peer.close().await;

    // Verify Alice's room was completely unaffected
    let still_clean = daemon_a.engine.get_room_detail(&room_id).await.unwrap();
    assert_eq!(still_clean.summary.total_entries, 0);
    assert_eq!(still_clean.summary.peer_count, 0);

    intruder.close().await;
    daemon_a.shutdown().await;
    srv_a.shutdown();
}

#[tokio::test]
async fn test_three_peer_mesh_concurrent_edits_converge_deterministically() {
    let (_tmp_a, srv_a) = boot_resonance_server().await;
    let (_tmp_b, srv_b) = boot_resonance_server().await;
    let (_tmp_c, srv_c) = boot_resonance_server().await;

    let d_a = tempfile::tempdir().unwrap();
    let d_b = tempfile::tempdir().unwrap();
    let d_c = tempfile::tempdir().unwrap();

    let alice = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv_a.local_api_url.clone(),
            display_name: "Alice".into(),
            data_dir: d_a.path().to_path_buf(),
            relay_url: None,
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let bob = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv_b.local_api_url.clone(),
            display_name: "Bob".into(),
            data_dir: d_b.path().to_path_buf(),
            relay_url: None,
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let carol = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv_c.local_api_url.clone(),
            display_name: "Carol".into(),
            data_dir: d_c.path().to_path_buf(),
            relay_url: None,
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let room = alice.engine.create_room("World Tour", None).await.unwrap();
    let room_id = room.summary.room_id.clone();

    bob.engine.join_room(&room.summary.invite_uri).await.unwrap();
    carol.engine.join_room(&room.summary.invite_uri).await.unwrap();

    // All three add tracks independently
    let mk = |title: &str| PortableTrackDescriptor {
        title: title.into(),
        artist: "Various".into(),
        album: None,
        duration_ms: 200_000,
        track_number: None,
        year: None,
        isrc: None,
        musicbrainz_recording_id: None,
    };
    alice.engine.add_descriptor_to_room(&room_id, mk("Track A")).await.unwrap();
    bob.engine.add_descriptor_to_room(&room_id, mk("Track B")).await.unwrap();
    carol.engine.add_descriptor_to_room(&room_id, mk("Track C")).await.unwrap();

    // Trigger anti-entropy sync across the 3-peer mesh
    alice.engine.sync_room_with_all_peers(&room_id).await.unwrap();
    bob.engine.sync_room_with_all_peers(&room_id).await.unwrap();
    carol.engine.sync_room_with_all_peers(&room_id).await.unwrap();

    let titles = |d: resonance_rooms::RoomDetail| -> Vec<String> {
        d.entries.into_iter().map(|e| e.track.title).collect()
    };
    let ta = titles(alice.engine.get_room_detail(&room_id).await.unwrap());
    let tb = titles(bob.engine.get_room_detail(&room_id).await.unwrap());
    let tc = titles(carol.engine.get_room_detail(&room_id).await.unwrap());

    assert_eq!(ta.len(), 3);
    assert_eq!(ta, tb);
    assert_eq!(tb, tc);

    alice.shutdown().await;
    bob.shutdown().await;
    carol.shutdown().await;
    srv_a.shutdown();
    srv_b.shutdown();
    srv_c.shutdown();
}

#[tokio::test]
async fn test_rooms_bearer_auth_for_server_and_control_api() {
    let server_token = "srv-secret-token-42";
    let rooms_api_token = "rooms-control-token-99";

    let (_tmp_srv, srv) = boot_resonance_server_with_auth(Some(server_token)).await;
    let (track_id, _) = srv
        .state
        .db
        .upsert_track(&track_input(
            "Blue in Green",
            "Miles Davis",
            "Kind of Blue",
            337_000,
            "/music/Miles Davis/Kind of Blue/03 Blue in Green.flac",
        ))
        .await
        .unwrap();

    // Daemon with wrong server token reports disconnected against the auth-protected server
    let bad_dir = tempfile::tempdir().unwrap();
    let bad_daemon = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv.local_api_url.clone(),
            resonance_auth_token: Some("wrong-server-token".into()),
            api_auth_token: None,
            display_name: "BadAuth".into(),
            data_dir: bad_dir.path().to_path_buf(),
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let bad_status = bad_daemon.engine.status().await;
    assert!(
        !bad_status.resonance_connected,
        "wrong server token must report resonance_connected=false"
    );
    bad_daemon.shutdown().await;

    // Daemon with valid server token and protected HTTP control API
    let good_dir = tempfile::tempdir().unwrap();
    let daemon = start_rooms_daemon(
        "127.0.0.1",
        0,
        RoomsConfig {
            resonance_server_url: srv.local_api_url.clone(),
            resonance_auth_token: Some(server_token.into()),
            api_auth_token: Some(rooms_api_token.into()),
            display_name: "Alice".into(),
            data_dir: good_dir.path().to_path_buf(),
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Unauthenticated and wrong-token calls to resonance-rooms HTTP control API are rejected (401)
    let raw_http = reqwest::Client::new();
    let no_auth_resp = raw_http
        .get(format!("{}/api/v1/status", daemon.api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(no_auth_resp.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(
        no_auth_resp
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok()),
        Some("Bearer")
    );
    let err_json: serde_json::Value = no_auth_resp.json().await.unwrap();
    assert_eq!(err_json["code"], "unauthorized");

    let wrong_client =
        RoomsCompanionClient::with_auth_token(&daemon.api_url, Some("wrong-rooms-token".into()));
    assert!(wrong_client.status().await.is_err());

    // Valid RoomsCompanionClient authenticates to resonance-rooms, which authenticates to resonance-server
    let rooms_client =
        RoomsCompanionClient::with_auth_token(&daemon.api_url, Some(rooms_api_token.into()));
    let status = rooms_client.status().await.unwrap();
    assert!(
        status.resonance_connected,
        "valid server token must connect to auth-protected resonance-server"
    );

    let created = rooms_client
        .create_room("Protected Session", Some("Token-authenticated"))
        .await
        .unwrap();
    let playlist_id = created
        .summary
        .local_playlist_id
        .clone()
        .expect("room must materialize a linked playlist on the authenticated server");

    // Adding a track on the authenticated resonance-server propagates via authenticated WebSocket events
    tokio::time::sleep(Duration::from_millis(150)).await;
    let srv_client =
        ResonanceClient::with_auth_token(&srv.local_api_url, Some(server_token.into()));
    srv_client
        .add_playlist_tracks(
            &playlist_id,
            AddPlaylistTracksRequest {
                track_ids: vec![track_id.clone()],
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let mut synced_entry_found = false;
    for _ in 0..30 {
        let detail = rooms_client.get_room(&created.summary.room_id).await.unwrap();
        if detail.entries.iter().any(|e| e.track.title == "Blue in Green") {
            synced_entry_found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        synced_entry_found,
        "authenticated WebSocket event bridge should ingest tracks added to linked playlist"
    );

    // Exercise RoomsCompanionClient update_room, add_track_descriptor, move_track, and remove_track
    let updated = rooms_client
        .update_room(
            &created.summary.room_id,
            Some("Protected Jazz Session"),
            Some("Updated description"),
        )
        .await
        .unwrap();
    assert_eq!(updated.summary.name, "Protected Jazz Session");

    let with_desc = rooms_client
        .add_track_descriptor(
            &created.summary.room_id,
            &resonance_client::CollaborativeRoomTrack {
                title: "Flamenco Sketches".into(),
                artist: "Miles Davis".into(),
                album: Some("Kind of Blue".into()),
                duration_ms: 566_000,
                isrc: None,
                musicbrainz_recording_id: None,
                track_number: Some(5),
                year: Some(1959),
            },
        )
        .await
        .unwrap();
    assert_eq!(with_desc.entries.len(), 2);
    let second_entry_id = with_desc
        .entries
        .iter()
        .find(|e| e.track.title == "Flamenco Sketches")
        .unwrap()
        .entry_id
        .clone();
    let moved = rooms_client
        .move_track(&created.summary.room_id, &second_entry_id, 0)
        .await
        .unwrap();
    assert_eq!(moved.entries[0].track.title, "Flamenco Sketches");

    let removed = rooms_client
        .remove_track(&created.summary.room_id, &second_entry_id)
        .await
        .unwrap();
    assert_eq!(removed.entries.len(), 1);

    // Missing room returns standardized ErrorResponse { code, error }
    let missing_resp = raw_http
        .get(format!("{}/api/v1/rooms/no-such-room", daemon.api_url))
        .bearer_auth(rooms_api_token)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), reqwest::StatusCode::NOT_FOUND);
    let missing_json: serde_json::Value = missing_resp.json().await.unwrap();
    assert_eq!(missing_json["code"], "not_found");
    assert!(missing_json["error"].as_str().is_some_and(|s| !s.is_empty()));

    // Non-UTF-8 Origin is rejected with 403 forbidden_origin
    let bad_origin_resp = raw_http
        .get(format!("{}/api/v1/status", daemon.api_url))
        .bearer_auth(rooms_api_token)
        .header(
            reqwest::header::ORIGIN,
            reqwest::header::HeaderValue::from_bytes(b"http://127.0.0.1/\xff").unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(bad_origin_resp.status(), reqwest::StatusCode::FORBIDDEN);
    let bad_origin_json: serde_json::Value = bad_origin_resp.json().await.unwrap();
    assert_eq!(bad_origin_json["code"], "forbidden_origin");

    daemon.shutdown().await;
    srv.shutdown();
}
