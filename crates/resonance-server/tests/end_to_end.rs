//! End-to-end integration tests for Resonance Core Server, Client SDK,
//! byte-exact HTTP streaming, bit-perfect lossless WAV unpacking, and
//! UPnP/OpenHome streamer control.

use axum::{Router, routing::{get, post}};
use resonance_client::ResonanceClient;
use resonance_core::{BitPerfectVerdict, FocusFilter, ResonanceConfig, ResonanceError};
use std::path::Path;

fn write_test_wav(path: &Path, sample_rate: u32, bits: u16, frames: usize) -> Vec<u8> {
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
    buf.extend_from_slice(&1u16.to_le_bytes());
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&byte_rate.to_le_bytes());
    buf.extend_from_slice(&block_align.to_le_bytes());
    buf.extend_from_slice(&bits.to_le_bytes());
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());

    // Deterministic non-zero audiophile waveform pattern across all bit positions
    for i in 0..(frames * channels as usize) {
        if bits == 16 {
            let s = ((i as i32 * 137 - 16000) as i16).to_le_bytes();
            buf.extend_from_slice(&s);
        } else if bits == 24 {
            let s: i32 = ((i as i32 * 4099) % 8_000_000) - 4_000_000;
            let b = s.to_le_bytes();
            buf.extend_from_slice(&b[0..3]);
        }
    }
    std::fs::write(path, &buf).unwrap();
    buf
}

#[tokio::test]
async fn test_full_server_client_bit_perfect_pipeline() {
    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();

    let wav_16_44 = write_test_wav(&music_dir.join("01_CD_Master.wav"), 44_100, 16, 441);
    let wav_24_192 = write_test_wav(&music_dir.join("02_HiRes_192k.wav"), 192_000, 24, 960);
    let _wav_24_384 = write_test_wav(&music_dir.join("03_Ultra_384k.wav"), 384_000, 24, 960);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0; // Ephemeral port
    cfg.server.database_path = tmp.path().join("resonance.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    // Add music folder & scan via REST API
    let report = client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();
    assert_eq!(report.scanned_files, 3);
    assert_eq!(report.added_tracks, 3);

    let stats = client.library_stats().await.unwrap();
    assert_eq!(stats.total_tracks, 3);
    assert_eq!(stats.lossless_tracks, 3);
    assert_eq!(stats.hi_res_tracks, 2);

    // Focus filter + FTS5 search
    let hires_albums = client
        .list_albums(Some(&FocusFilter {
            min_bit_depth: Some(24),
            ..Default::default()
        }))
        .await
        .unwrap();
    assert!(!hires_albums.is_empty());

    let tracks = client.list_tracks(100, 0).await.unwrap();
    let tr_44 = tracks.iter().find(|t| t.sample_rate == 44_100).unwrap();
    let tr_192 = tracks.iter().find(|t| t.sample_rate == 192_000).unwrap();
    let tr_384 = tracks.iter().find(|t| t.sample_rate == 384_000).unwrap();

    // Verify HTTP raw byte-exact streaming (full GET + Range 206)
    let http = reqwest::Client::new();
    let raw_bytes = http
        .get(format!("{}/stream/track/{}.wav", running.local_api_url, tr_44.id))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(
        raw_bytes.as_ref(),
        wav_16_44.as_slice(),
        "HTTP stream MUST deliver original file bytes unmodified"
    );

    let range_resp = http
        .get(format!("{}/stream/track/{}.wav", running.local_api_url, tr_192.id))
        .header("Range", "bytes=44-103")
        .send()
        .await
        .unwrap();
    assert_eq!(range_resp.status().as_u16(), 206);
    assert_eq!(range_resp.bytes().await.unwrap().as_ref(), &wav_24_192[44..=103]);

    // Verify bit-exact lossless WAV unpacker endpoint
    let unpacked_bytes = http
        .get(format!("{}/stream/track/{}/lossless.wav", running.local_api_url, tr_192.id))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(
        unpacked_bytes.as_ref(),
        wav_24_192.as_slice(),
        "lossless.wav unpack MUST be bit-for-bit identical"
    );

    // Spin up simulated Volumio/Eversolo OpenHome streamer (max 192 kHz / 24-bit)
    let mock_streamer = Router::new()
        .route(
            "/desc.xml",
            get(|| async {
                r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><device>
                  <UDN>uuid:volumio-mock-01</UDN>
                  <friendlyName>Volumio Primo HiFi</friendlyName>
                  <manufacturer>Volumio</manufacturer>
                  <modelName>Primo</modelName>
                  <serviceList>
                    <service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/cm</controlURL></service>
                    <service><serviceType>urn:av-openhome-org:service:Playlist:1</serviceType><controlURL>/pl</controlURL></service>
                  </serviceList>
                </device></root>"#
            }),
        )
        .route(
            "/cm",
            post(|| async {
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                  <u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                    <Sink>http-get:*:audio/flac:*,http-get:*:audio/wav:*</Sink>
                  </u:GetProtocolInfoResponse></s:Body></s:Envelope>"#
            }),
        )
        .route(
            "/pl",
            post(|| async {
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                  <u:InsertResponse xmlns:u="urn:av-openhome-org:service:Playlist:1"><NewId>1</NewId></u:InsertResponse>
                  </s:Body></s:Envelope>"#
            }),
        );

    let mock_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_addr = mock_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mock_listener, mock_streamer).await;
    });

    let dev = client
        .add_manual_device(&format!("http://{mock_addr}/desc.xml"))
        .await
        .unwrap();
    assert_eq!(dev.name, "Volumio Primo HiFi");

    // Playing 24/192 WAV -> Verified Bit-Perfect
    let path_192 = client
        .play_tracks(&dev.id, vec![tr_192.id.clone()], 0)
        .await
        .unwrap();
    assert_eq!(path_192.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    assert_eq!(path_192.hardware_clock_rate_hz, 192_000);

    // Playing 24/384 WAV on 192 kHz-max renderer -> must be blocked (zero resampling)
    let err_384 = client
        .play_tracks(&dev.id, vec![tr_384.id.clone()], 0)
        .await
        .unwrap_err();
    assert!(
        matches!(err_384, ResonanceError::BitPerfectBlocked(_)),
        "expected BitPerfectBlocked for 384 kHz on 192 kHz renderer, got: {err_384:?}"
    );

    running.shutdown();
}

#[tokio::test]
async fn test_nas_smb_and_nfs_shares_end_to_end_http_and_bit_perfect_streaming() {
    use resonance_core::{
        CreateNetworkShareRequest, NetworkShareProtocol, NfsSecurity, ShareMountStatus,
    };
    use resonance_library::{MockMountDriver, MockNasExport};
    use std::collections::HashMap;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let wav_smb_guest = write_test_wav(&tmp.path().join("tmp1.wav"), 96_000, 24, 480);
    let wav_smb_auth = write_test_wav(&tmp.path().join("tmp2.wav"), 192_000, 24, 480);
    let wav_nfs_guest = write_test_wav(&tmp.path().join("tmp3.wav"), 44_100, 16, 441);
    let wav_nfs_auth = write_test_wav(&tmp.path().join("tmp4.wav"), 176_400, 24, 441);

    let mock_driver = Arc::new(MockMountDriver::new());
    mock_driver.add_export(MockNasExport {
        protocol: NetworkShareProtocol::Smb,
        host: "10.0.0.20".into(),
        share_path: "guest_flac".into(),
        expected_smb_auth: None,
        require_nfs_kerberos: false,
        files: HashMap::from([("AlbumA/01_SmbGuest.wav".into(), wav_smb_guest.clone())]),
    });
    mock_driver.add_export(MockNasExport {
        protocol: NetworkShareProtocol::Smb,
        host: "10.0.0.20".into(),
        share_path: "auth_flac".into(),
        expected_smb_auth: Some(("hifi".into(), "secret-nas-pw".into(), Some("STUDIO".into()))),
        require_nfs_kerberos: false,
        files: HashMap::from([("AlbumB/02_SmbAuth.wav".into(), wav_smb_auth.clone())]),
    });
    mock_driver.add_export(MockNasExport {
        protocol: NetworkShareProtocol::Nfs,
        host: "10.0.0.30".into(),
        share_path: "/srv/nfs/public".into(),
        expected_smb_auth: None,
        require_nfs_kerberos: false,
        files: HashMap::from([("AlbumC/03_NfsGuest.wav".into(), wav_nfs_guest.clone())]),
    });
    mock_driver.add_export(MockNasExport {
        protocol: NetworkShareProtocol::Nfs,
        host: "10.0.0.30".into(),
        share_path: "/srv/nfs/secure".into(),
        expected_smb_auth: None,
        require_nfs_kerberos: true,
        files: HashMap::from([("AlbumD/04_NfsKrb5.wav".into(), wav_nfs_auth.clone())]),
    });

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("nas_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.server.mounts_dir = tmp.path().join("mounts");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server_with_mount_driver(cfg, mock_driver)
        .await
        .unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    // Add Guest SMB share over REST API
    let smb_guest_res = client
        .add_share(&CreateNetworkShareRequest {
            name: "Synology Guest".into(),
            protocol: NetworkShareProtocol::Smb,
            host: "10.0.0.20".into(),
            share_path: "guest_flac".into(),
            mount_point: None,
            authenticated: false,
            username: None,
            password: None,
            domain: None,
            read_only: true,
            protocol_version: Some("3.0".into()),
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        })
        .await
        .unwrap();
    assert_eq!(smb_guest_res.share.status, ShareMountStatus::Mounted);
    assert_eq!(smb_guest_res.scan_report.unwrap().added_tracks, 1);

    // Authenticated SMB with wrong password must fail over HTTP
    let bad_pw = client
        .add_share(&CreateNetworkShareRequest {
            name: "Synology Auth".into(),
            protocol: NetworkShareProtocol::Smb,
            host: "10.0.0.20".into(),
            share_path: "auth_flac".into(),
            mount_point: None,
            authenticated: true,
            username: Some("hifi".into()),
            password: Some("wrong-pw".into()),
            domain: Some("STUDIO".into()),
            read_only: true,
            protocol_version: Some("3.1.1".into()),
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        })
        .await;
    assert!(bad_pw.is_err());

    // Authenticated SMB with valid credentials succeeds
    let smb_auth_res = client
        .add_share(&CreateNetworkShareRequest {
            name: "Synology Auth".into(),
            protocol: NetworkShareProtocol::Smb,
            host: "10.0.0.20".into(),
            share_path: "auth_flac".into(),
            mount_point: None,
            authenticated: true,
            username: Some("hifi".into()),
            password: Some("secret-nas-pw".into()),
            domain: Some("STUDIO".into()),
            read_only: true,
            protocol_version: Some("3.1.1".into()),
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        })
        .await
        .unwrap();
    assert_eq!(smb_auth_res.share.status, ShareMountStatus::Mounted);
    assert!(smb_auth_res.share.authenticated);

    // Unauthenticated NFS share succeeds
    let nfs_guest_res = client
        .add_share(&CreateNetworkShareRequest {
            name: "TrueNAS Public NFS".into(),
            protocol: NetworkShareProtocol::Nfs,
            host: "10.0.0.30".into(),
            share_path: "/srv/nfs/public".into(),
            mount_point: None,
            authenticated: false,
            username: None,
            password: None,
            domain: None,
            read_only: true,
            protocol_version: Some("4.2".into()),
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        })
        .await
        .unwrap();
    assert_eq!(nfs_guest_res.share.status, ShareMountStatus::Mounted);

    // Authenticated NFS (Kerberos krb5i) succeeds
    let nfs_auth_res = client
        .add_share(&CreateNetworkShareRequest {
            name: "TrueNAS Kerberos NFS".into(),
            protocol: NetworkShareProtocol::Nfs,
            host: "10.0.0.30".into(),
            share_path: "/srv/nfs/secure".into(),
            mount_point: None,
            authenticated: true,
            username: None,
            password: None,
            domain: None,
            read_only: true,
            protocol_version: Some("4.2".into()),
            nfs_security: Some(NfsSecurity::Krb5i),
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        })
        .await
        .unwrap();
    assert_eq!(nfs_auth_res.share.status, ShareMountStatus::Mounted);

    // Verify GET /api/v1/shares never leaks passwords in raw HTTP JSON
    let raw_shares_json = reqwest::get(format!("{}/api/v1/shares", running.local_api_url))
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!raw_shares_json.contains("secret-nas-pw"));

    let shares = client.list_shares().await.unwrap();
    assert_eq!(shares.len(), 4);

    // Verify all 4 NAS lossless tracks are indexed AND stream byte-exact over HTTP
    let tracks = client.list_tracks(100, 0).await.unwrap();
    assert_eq!(tracks.len(), 4);
    let tr_smb_auth = tracks.iter().find(|t| t.sample_rate == 192_000).unwrap();
    let (streamed_bytes, _) = client.fetch_raw_track_bytes(tr_smb_auth).await.unwrap();
    assert_eq!(
        streamed_bytes, wav_smb_auth,
        "NAS track streamed over HTTP MUST be byte-for-byte identical to the NAS master file"
    );

    // Test diagnostics, unmount, remount, and removal lifecycle
    let diag = client.test_share(&smb_auth_res.share.id).await.unwrap();
    assert!(diag.reachable && diag.mounted);

    let unmounted = client.unmount_share(&nfs_guest_res.share.id).await.unwrap();
    assert_eq!(unmounted.status, ShareMountStatus::Unmounted);

    let remounted = client.mount_share(&nfs_guest_res.share.id).await.unwrap();
    assert_eq!(remounted.share.status, ShareMountStatus::Mounted);

    client.remove_share(&smb_guest_res.share.id).await.unwrap();
    assert_eq!(client.list_shares().await.unwrap().len(), 3);
    assert_eq!(client.library_stats().await.unwrap().total_tracks, 3);

    running.shutdown();
}

#[tokio::test]
async fn test_subsonic_navidrome_gonic_and_anti_transcoding_end_to_end() {
    use axum::extract::Query;
    use axum::http::{HeaderValue, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use resonance_core::UpdatePluginSettingsRequest;
    use serde_json::{Map, Value};
    use std::collections::HashMap;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let wav_navidrome = write_test_wav(&tmp.path().join("nav_24_192.wav"), 192_000, 24, 960);
    let wav_gonic = write_test_wav(&tmp.path().join("gonic_16_44.wav"), 44_100, 16, 441);

    // -------------------------------------------------------------------------
    // Mock Navidrome Server (OpenSubsonic apiKeyAuthentication + format=raw)
    // -------------------------------------------------------------------------
    let nav_wav_arc = Arc::new(wav_navidrome.clone());
    let nav_expected_key = "nds_audiophile_navidrome_key_999";

    let nav_check_auth = move |q: &HashMap<String, String>| -> Result<(), axum::Json<serde_json::Value>> {
        // Navidrome forbids sending u/p/t/s alongside apiKey (error code 43)
        for forbidden in ["u", "p", "t", "s", "jwt"] {
            if q.contains_key(forbidden) {
                return Err(axum::Json(serde_json::json!({
                    "subsonic-response": {
                        "status": "failed",
                        "version": "1.16.1",
                        "type": "navidrome",
                        "serverVersion": "0.55.0",
                        "openSubsonic": true,
                        "error": { "code": 43, "message": "apiKey cannot be combined with other auth params" }
                    }
                })));
            }
        }
        if q.get("apiKey").map(String::as_str) != Some(nav_expected_key) {
            return Err(axum::Json(serde_json::json!({
                "subsonic-response": {
                    "status": "failed",
                    "version": "1.16.1",
                    "type": "navidrome",
                    "serverVersion": "0.55.0",
                    "openSubsonic": true,
                    "error": { "code": 44, "message": "Invalid API key" }
                }
            })));
        }
        assert_eq!(q.get("c").map(String::as_str), Some("resonance"));
        assert_eq!(q.get("v").map(String::as_str), Some("1.16.1"));
        Ok(())
    };

    let nav_wav_for_alb = Arc::clone(&nav_wav_arc);
    let nav_wav_for_stream = Arc::clone(&nav_wav_arc);

    let mock_navidrome = Router::new()
        .route(
            "/rest/ping",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                if let Err(err) = nav_check_auth(&q) {
                    return err;
                }
                axum::Json(serde_json::json!({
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
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                if let Err(err) = nav_check_auth(&q) {
                    return err;
                }
                let offset: usize = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                let albums = if offset == 0 {
                    serde_json::json!([{ "id": "al-nav-1", "name": "Bit-Perfect Sessions" }])
                } else {
                    serde_json::json!([])
                };
                axum::Json(serde_json::json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "type": "navidrome",
                        "serverVersion": "0.55.0",
                        "openSubsonic": true,
                        "albumList2": { "album": albums }
                    }
                }))
            }),
        )
        .route(
            "/rest/getAlbum",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let sz = nav_wav_for_alb.len();
                async move {
                    if let Err(err) = nav_check_auth(&q) {
                        return err;
                    }
                    axum::Json(serde_json::json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "type": "navidrome",
                            "serverVersion": "0.55.0",
                            "openSubsonic": true,
                            "album": {
                                "id": "al-nav-1",
                                "name": "Bit-Perfect Sessions",
                                "artist": "Navidrome Quartet",
                                "genre": "Jazz",
                                "year": 2025,
                                "song": [{
                                    "id": "sg-nav-192",
                                    "title": "Midnight Studio Master",
                                    "album": "Bit-Perfect Sessions",
                                    "artist": "Navidrome Quartet",
                                    "displayArtist": "Navidrome Quartet",
                                    "track": 1,
                                    "discNumber": 1,
                                    "year": 2025,
                                    "genre": "Jazz",
                                    "size": sz,
                                    "contentType": "audio/wav",
                                    "suffix": "wav",
                                    "duration": 240,
                                    "samplingRate": 192000,
                                    "bitDepth": 24,
                                    "channelCount": 2,
                                    "isDir": false,
                                    "isVideo": false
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
                let wav = Arc::clone(&nav_wav_for_stream);
                async move {
                    if let Err(err) = nav_check_auth(&q) {
                        return err.into_response();
                    }
                    assert_eq!(q.get("format").map(String::as_str), Some("raw"));
                    assert!(!q.contains_key("maxBitRate"));
                    let mut resp = Response::new(axum::body::Body::from((*wav).clone()));
                    let h = resp.headers_mut();
                    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
                    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                    h.insert(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&wav.len().to_string()).unwrap(),
                    );
                    resp
                }
            }),
        );

    let nav_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nav_addr = nav_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(nav_listener, mock_navidrome).await;
    });

    // -------------------------------------------------------------------------
    // Mock Gonic Server (standard Subsonic u + t + s MD5 token+salt auth)
    // -------------------------------------------------------------------------
    let gonic_wav_arc = Arc::new(wav_gonic.clone());
    let gonic_user = "matej";
    let gonic_pass = "gonic-hifi-secret";

    let gonic_check_auth = move |q: &HashMap<String, String>| -> Result<(), axum::Json<serde_json::Value>> {
        let u = q.get("u").map(String::as_str).unwrap_or("");
        let t = q.get("t").map(String::as_str).unwrap_or("");
        let s = q.get("s").map(String::as_str).unwrap_or("");
        if u != gonic_user || s.is_empty() || t.len() != 32 || q.contains_key("apiKey") {
            return Err(axum::Json(serde_json::json!({
                "subsonic-response": {
                    "status": "failed",
                    "version": "1.16.1",
                    "type": "gonic",
                    "serverVersion": "v0.16.4",
                    "openSubsonic": true,
                    "error": { "code": 40, "message": "invalid username or password" }
                }
            })));
        }
        Ok(())
    };

    let gonic_wav_for_alb = Arc::clone(&gonic_wav_arc);
    let gonic_wav_for_stream = Arc::clone(&gonic_wav_arc);

    let mock_gonic = Router::new()
        .route(
            "/rest/ping",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                if let Err(err) = gonic_check_auth(&q) {
                    return err;
                }
                axum::Json(serde_json::json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "type": "gonic",
                        "serverVersion": "v0.16.4",
                        "openSubsonic": true
                    }
                }))
            }),
        )
        .route(
            "/rest/getAlbumList2",
            get(move |Query(q): Query<HashMap<String, String>>| async move {
                if let Err(err) = gonic_check_auth(&q) {
                    return err;
                }
                let offset: usize = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                let albums = if offset == 0 {
                    serde_json::json!([{ "id": "al-gonic-7", "name": "Gonic Analog Masters" }])
                } else {
                    serde_json::json!([])
                };
                axum::Json(serde_json::json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "type": "gonic",
                        "serverVersion": "v0.16.4",
                        "openSubsonic": true,
                        "albumList2": { "album": albums }
                    }
                }))
            }),
        )
        .route(
            "/rest/getAlbum",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let sz = gonic_wav_for_alb.len();
                async move {
                    if let Err(err) = gonic_check_auth(&q) {
                        return err;
                    }
                    axum::Json(serde_json::json!({
                        "subsonic-response": {
                            "status": "ok",
                            "version": "1.16.1",
                            "type": "gonic",
                            "serverVersion": "v0.16.4",
                            "openSubsonic": true,
                            "album": {
                                "id": "al-gonic-7",
                                "name": "Gonic Analog Masters",
                                "artist": "Bratislava Ensemble",
                                "genre": "Classical",
                                "year": 2023,
                                "song": [{
                                    "id": "tr-gonic-1",
                                    "title": "Danube Prelude",
                                    "album": "Gonic Analog Masters",
                                    "artist": "Bratislava Ensemble",
                                    "track": 1,
                                    "year": 2023,
                                    "genre": "Classical",
                                    "size": sz,
                                    "contentType": "audio/wav",
                                    "suffix": "wav",
                                    "duration": 180,
                                    "isDir": false,
                                    "isVideo": false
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
                let wav = Arc::clone(&gonic_wav_for_stream);
                async move {
                    if let Err(err) = gonic_check_auth(&q) {
                        return err.into_response();
                    }
                    assert_eq!(q.get("format").map(String::as_str), Some("raw"));
                    assert!(!q.contains_key("maxBitRate"));
                    let mut resp = Response::new(axum::body::Body::from((*wav).clone()));
                    let h = resp.headers_mut();
                    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/wav"));
                    h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                    h.insert(
                        header::CONTENT_LENGTH,
                        HeaderValue::from_str(&wav.len().to_string()).unwrap(),
                    );
                    resp
                }
            }),
        );

    let gonic_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gonic_addr = gonic_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(gonic_listener, mock_gonic).await;
    });

    // -------------------------------------------------------------------------
    // Mock Rogue Server that ignores format=raw and silently transcodes
    // -------------------------------------------------------------------------
    let mock_rogue = Router::new()
        .route(
            "/rest/ping",
            get(|| async {
                axum::Json(serde_json::json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "type": "rogue-transcoder",
                        "serverVersion": "1.0.0"
                    }
                }))
            }),
        )
        .route(
            "/rest/getAlbumList2",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let offset: usize = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                let albums = if offset == 0 {
                    serde_json::json!([{ "id": "al-rogue", "name": "Transcoded Trap" }])
                } else {
                    serde_json::json!([])
                };
                axum::Json(serde_json::json!({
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
            get(|| async {
                axum::Json(serde_json::json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "album": {
                            "id": "al-rogue",
                            "name": "Transcoded Trap",
                            "artist": "Lossy Proxy",
                            "song": [
                                {
                                    "id": "rogue-live",
                                    "title": "Live Transcoded FLAC",
                                    "suffix": "flac",
                                    "contentType": "audio/flac",
                                    "size": 50000,
                                    "samplingRate": 96000,
                                    "bitDepth": 24,
                                    "channelCount": 2,
                                    "duration": 60
                                },
                                {
                                    "id": "rogue-opus",
                                    "title": "Opus Downgraded FLAC",
                                    "suffix": "flac",
                                    "contentType": "audio/flac",
                                    "size": 50000,
                                    "samplingRate": 96000,
                                    "bitDepth": 24,
                                    "channelCount": 2,
                                    "duration": 60
                                },
                                {
                                    "id": "rogue-cached-size",
                                    "title": "Cached Smaller Transcode",
                                    "suffix": "flac",
                                    "contentType": "audio/flac",
                                    "size": 50000,
                                    "samplingRate": 96000,
                                    "bitDepth": 24,
                                    "channelCount": 2,
                                    "duration": 60
                                }
                            ]
                        }
                    }
                }))
            }),
        )
        .route(
            "/rest/stream",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                match q.get("id").map(String::as_str) {
                    Some("rogue-live") => {
                        let mut resp = Response::new(axum::body::Body::from(vec![0u8; 50000]));
                        let h = resp.headers_mut();
                        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/flac"));
                        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
                        resp
                    }
                    Some("rogue-opus") => {
                        let mut resp = Response::new(axum::body::Body::from(vec![0u8; 50000]));
                        let h = resp.headers_mut();
                        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/opus"));
                        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                        resp
                    }
                    _ => {
                        let mut resp = Response::new(axum::body::Body::from(vec![0u8; 4096]));
                        let h = resp.headers_mut();
                        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/flac"));
                        h.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
                        h.insert(header::CONTENT_LENGTH, HeaderValue::from_static("4096"));
                        resp
                    }
                }
            }),
        );

    let rogue_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rogue_addr = rogue_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(rogue_listener, mock_rogue).await;
    });

    // -------------------------------------------------------------------------
    // Start Resonance Core Server & Verify Subsonic Reference Plugin End-to-End
    // -------------------------------------------------------------------------
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("subsonic_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);
    let http = reqwest::Client::new();

    let installed = client
        .install_reference_plugin("org.resonance.source.subsonic")
        .await
        .unwrap();
    client.enable_plugin(&installed.id, false).await.unwrap();

    // Invalid credentials fail test_plugin_source
    let mut bad_nav_settings = Map::new();
    bad_nav_settings.insert("server_url".into(), Value::String(format!("http://{nav_addr}")));
    bad_nav_settings.insert("auth_mode".into(), Value::String("api_key".into()));
    bad_nav_settings.insert("password".into(), Value::String("nds_wrong_key".into()));
    client
        .update_plugin_settings(
            &installed.id,
            UpdatePluginSettingsRequest {
                settings: bad_nav_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
    let bad_ping = client.test_plugin_source(&installed.id).await.unwrap();
    assert!(!bad_ping.ok, "invalid Navidrome API key must fail");

    // Navidrome (OpenSubsonic API key)
    let mut nav_settings = Map::new();
    nav_settings.insert("server_url".into(), Value::String(format!("http://{nav_addr}/rest")));
    nav_settings.insert("auth_mode".into(), Value::String("api_key".into()));
    nav_settings.insert("password".into(), Value::String(nav_expected_key.into()));
    client
        .update_plugin_settings(
            &installed.id,
            UpdatePluginSettingsRequest {
                settings: nav_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
    let nav_ping = client.test_plugin_source(&installed.id).await.unwrap();
    assert!(nav_ping.ok && nav_ping.message.contains("OpenSubsonic"));

    // Verify plugin API never leaks configured secrets
    let raw_plugins_json = http
        .get(format!("{}/api/v1/plugins", running.local_api_url))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!raw_plugins_json.contains(nav_expected_key));

    let nav_sync = client.sync_plugin_source(&installed.id).await.unwrap();
    assert_eq!(nav_sync.synced_tracks, 1);

    let search_nav = client.search("Midnight Studio").await.unwrap();
    assert_eq!(search_nav.tracks.len(), 1);
    let tr_nav = &search_nav.tracks[0];
    assert_eq!(tr_nav.sample_rate, 192_000);
    assert_eq!(tr_nav.bit_depth, 24);
    assert_eq!(tr_nav.source_label(), "Subsonic");

    let (streamed_nav, _) = client.fetch_raw_track_bytes(tr_nav).await.unwrap();
    assert_eq!(streamed_nav, wav_navidrome);

    let range_nav = http
        .get(format!("{}/stream/track/{}.wav", running.local_api_url, tr_nav.id))
        .header("Range", "bytes=44-127")
        .send()
        .await
        .unwrap();
    assert_eq!(range_nav.status().as_u16(), 206);
    assert_eq!(range_nav.bytes().await.unwrap().as_ref(), &wav_navidrome[44..=127]);

    let unpacked_nav = http
        .get(format!(
            "{}/stream/track/{}/lossless.wav",
            running.local_api_url, tr_nav.id
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(unpacked_nav.as_ref(), wav_navidrome.as_slice());

    // Gonic (Salted MD5 token_salt)
    let mut gonic_settings = Map::new();
    gonic_settings.insert("server_url".into(), Value::String(format!("http://{gonic_addr}")));
    gonic_settings.insert("auth_mode".into(), Value::String("token_salt".into()));
    gonic_settings.insert("username".into(), Value::String(gonic_user.into()));
    gonic_settings.insert("password".into(), Value::String(gonic_pass.into()));
    client
        .update_plugin_settings(
            &installed.id,
            UpdatePluginSettingsRequest {
                settings: gonic_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
    let gonic_ping = client.test_plugin_source(&installed.id).await.unwrap();
    assert!(gonic_ping.ok && gonic_ping.message.contains("gonic"));

    let gonic_sync = client.sync_plugin_source(&installed.id).await.unwrap();
    assert_eq!(gonic_sync.synced_tracks, 1);

    let search_gonic = client.search("Danube Prelude").await.unwrap();
    assert_eq!(search_gonic.tracks.len(), 1);
    let tr_gonic = &search_gonic.tracks[0];
    let (streamed_gonic, _) = client.fetch_raw_track_bytes(tr_gonic).await.unwrap();
    assert_eq!(streamed_gonic, wav_gonic);

    // Rogue Transcoding Server -> all 3 transcoded streams blocked with HTTP 422
    let mut rogue_settings = Map::new();
    rogue_settings.insert("server_url".into(), Value::String(format!("http://{rogue_addr}")));
    rogue_settings.insert("auth_mode".into(), Value::String("token_salt".into()));
    rogue_settings.insert("username".into(), Value::String("test".into()));
    rogue_settings.insert("password".into(), Value::String("test".into()));
    client
        .update_plugin_settings(
            &installed.id,
            UpdatePluginSettingsRequest {
                settings: rogue_settings,
                priority: None,
            },
        )
        .await
        .unwrap();
    let rogue_sync = client.sync_plugin_source(&installed.id).await.unwrap();
    assert_eq!(rogue_sync.synced_tracks, 3);

    let all_tracks = client.list_tracks(100, 0).await.unwrap();
    for rogue_title in [
        "Live Transcoded FLAC",
        "Opus Downgraded FLAC",
        "Cached Smaller Transcode",
    ] {
        let tr = all_tracks
            .iter()
            .find(|t| t.title == rogue_title)
            .expect("rogue track present");
        let resp = http
            .get(format!("{}/stream/track/{}.flac", running.local_api_url, tr.id))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::UNPROCESSABLE_ENTITY,
            "Resonance must refuse transcoded stream for '{rogue_title}' with HTTP 422 BitPerfectBlocked"
        );
    }

    running.shutdown();
}

#[tokio::test]
async fn test_synchronized_zone_group_millisecond_playback_and_bit_perfect_guards() {
    use axum::http::HeaderMap;
    use resonance_audio::rasp_sink::{VirtualAcousticLog, VirtualClockSink};
    use resonance_bridge::{
        BridgeConfig, BridgeOutputBackend, RaspVirtualBridgeOutput, start_bridge_with_backends,
    };
    use resonance_core::{
        AudioCodec, BitPerfectPcmFormat, CreateZoneGroupRequest, DeviceCapabilities,
        UpdatePluginSettingsRequest, ZoneKind,
    };
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    write_test_wav(&music_dir.join("01_Synced_192k.wav"), 192_000, 24, 96_000);
    write_test_wav(&music_dir.join("02_Synced_44k_16b.wav"), 44_100, 16, 22_050);
    write_test_wav(&music_dir.join("03_TooHigh_384k.wav"), 384_000, 24, 19_200);
    write_test_wav(&music_dir.join("04_Sonos_48k_24b.wav"), 48_000, 24, 24_000);

    // 1. Simulated non-syncable streamers: UPnP AV + OpenHome (must be rejected from grouping)
    let mock_upnp_a = Router::new()
        .route(
            "/desc.xml",
            get(|| async {
                r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><device>
                  <UDN>uuid:sync-volumio-a</UDN>
                  <friendlyName>Living Room Volumio</friendlyName>
                  <manufacturer>Volumio</manufacturer>
                  <modelName>Rivo</modelName>
                  <serviceList>
                    <service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/avt</controlURL></service>
                    <service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/cm</controlURL></service>
                  </serviceList>
                </device></root>"#
            }),
        )
        .route(
            "/cm",
            post(|| async {
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                  <u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                    <Sink>http-get:*:audio/flac:*,http-get:*:audio/wav:*</Sink>
                  </u:GetProtocolInfoResponse></s:Body></s:Envelope>"#
            }),
        )
        .route(
            "/avt",
            post(|| async {
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                  <u:Response xmlns:u="urn:schemas-upnp-org:service:AVTransport:1"><CurrentTransportState>STOPPED</CurrentTransportState></u:Response>
                  </s:Body></s:Envelope>"#
            }),
        );
    let l_a = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = l_a.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l_a, mock_upnp_a).await;
    });

    let mock_oh_b = Router::new()
        .route(
            "/desc.xml",
            get(|| async {
                r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><device>
                  <UDN>uuid:sync-eversolo-b</UDN>
                  <friendlyName>Studio Eversolo</friendlyName>
                  <manufacturer>Eversolo</manufacturer>
                  <modelName>DMP-A8</modelName>
                  <serviceList>
                    <service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/cm</controlURL></service>
                    <service><serviceType>urn:av-openhome-org:service:Playlist:1</serviceType><controlURL>/pl</controlURL></service>
                  </serviceList>
                </device></root>"#
            }),
        )
        .route(
            "/cm",
            post(|| async {
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                  <u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                    <Sink>http-get:*:audio/flac:*,http-get:*:audio/wav:*</Sink>
                  </u:GetProtocolInfoResponse></s:Body></s:Envelope>"#
            }),
        )
        .route(
            "/pl",
            post(|| async {
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                  <u:Response xmlns:u="urn:av-openhome-org:service:Playlist:1"><Value>Stopped</Value></u:Response>
                  </s:Body></s:Envelope>"#
            }),
        );
    let l_b = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = l_b.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(l_b, mock_oh_b).await;
    });

    // 2. Two real RASP Bridge outputs (both 24-bit / 192 kHz exclusive)
    let log_rasp_a = Arc::new(Mutex::new(VirtualAcousticLog::default()));
    let log_rasp_b = Arc::new(Mutex::new(VirtualAcousticLog::default()));
    let mk_rasp_out = |id: &str, name: &str, log: Arc<Mutex<VirtualAcousticLog>>| {
        let caps = DeviceCapabilities {
            supported_codecs: vec![AudioCodec::Flac, AudioCodec::Wav],
            native_sample_rates: vec![44_100, 48_000, 88_200, 96_000, 176_400, 192_000],
            native_bit_depths: vec![16, 24],
            max_sample_rate: Some(192_000),
            max_bit_depth: Some(24),
            supports_gapless: true,
            supports_seek: true,
            supports_hardware_volume: false,
            exclusive_hardware_path: true,
            protocol_info: vec!["alsa-exclusive".into(), "rasp".into()],
        };
        Arc::new(RaspVirtualBridgeOutput::with_capabilities(
            id,
            name,
            caps,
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
                    Arc::clone(&log),
                )?))
            }),
        )) as Arc<dyn BridgeOutputBackend>
    };
    let bridge = start_bridge_with_backends(
        BridgeConfig {
            bridge_id: "e2e-rasp-bridge".into(),
            name: "E2E RASP Bridge".into(),
            bind_address: "127.0.0.1".into(),
            port: 0,
            auth_token: None,
            enable_mdns: false,
            ..BridgeConfig::default()
        },
        vec![
            mk_rasp_out("dac-living", "Living Room DAC", Arc::clone(&log_rasp_a)),
            mk_rasp_out("dac-studio", "Studio DAC", Arc::clone(&log_rasp_b)),
        ],
    )
    .await
    .unwrap();

    // 3. Two mock Sonos speakers (S2 Era 300 24/48 + S1 Play:1 16/48)
    #[derive(Default)]
    struct SonosLog {
        uris: Vec<String>,
        plays: usize,
        left_group: usize,
        volumes: Vec<u8>,
    }
    let sonos_lr_log = Arc::new(Mutex::new(SonosLog::default()));
    let sonos_kt_log = Arc::new(Mutex::new(SonosLog::default()));
    let mk_sonos_router = |udn: &'static str,
                           room: &'static str,
                           model: &'static str,
                           sw_ver: &'static str,
                           log: Arc<Mutex<SonosLog>>| {
        let log_av = Arc::clone(&log);
        let log_rc = Arc::clone(&log);
        Router::new()
            .route(
                "/xml/device_description.xml",
                get(move || async move {
                    format!(
                        r#"<?xml version="1.0"?><root><device>
  <UDN>{udn}</UDN>
  <roomName>{room}</roomName>
  <manufacturer>Sonos, Inc.</manufacturer>
  <modelName>{model}</modelName>
  <softwareVersion>{sw_ver}</softwareVersion>
  <serviceList>
    <service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/av</controlURL></service>
    <service><serviceType>urn:schemas-upnp-org:service:RenderingControl:1</serviceType><controlURL>/rc</controlURL></service>
  </serviceList>
</device></root>"#
                    )
                }),
            )
            .route(
                "/av",
                post(move |headers: HeaderMap, body: String| {
                    let st = Arc::clone(&log_av);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let mut g = st.lock().unwrap();
                        if action.contains("#SetAVTransportURI") {
                            g.uris.push(body);
                        } else if action.contains("#Play") {
                            g.plays += 1;
                        } else if action.contains("#BecomeCoordinatorOfStandaloneGroup") {
                            g.left_group += 1;
                        } else if action.contains("#GetTransportInfo") {
                            let state = if g.plays > 0 { "PLAYING" } else { "STOPPED" };
                            return format!(
                                "<s:Envelope><s:Body><u:GetTransportInfoResponse><CurrentTransportState>{state}</CurrentTransportState></u:GetTransportInfoResponse></s:Body></s:Envelope>"
                            );
                        } else if action.contains("#GetPositionInfo") {
                            return "<s:Envelope><s:Body><u:GetPositionInfoResponse><TrackDuration>00:00:05</TrackDuration><RelTime>00:00:01</RelTime></u:GetPositionInfoResponse></s:Body></s:Envelope>".into();
                        }
                        "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".into()
                    }
                }),
            )
            .route(
                "/rc",
                post(move |headers: HeaderMap, body: String| {
                    let st = Arc::clone(&log_rc);
                    async move {
                        let action = headers
                            .get("soapaction")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let mut g = st.lock().unwrap();
                        if action.contains("#SetVolume")
                            && let Some(v) = body
                                .split("<DesiredVolume>")
                                .nth(1)
                                .and_then(|s| s.split("</DesiredVolume>").next())
                                .and_then(|s| s.parse::<u8>().ok())
                        {
                            g.volumes.push(v);
                        } else if action.contains("#GetVolume") {
                            let v = g.volumes.last().copied().unwrap_or(100);
                            return format!(
                                "<s:Envelope><s:Body><u:GetVolumeResponse><CurrentVolume>{v}</CurrentVolume></u:GetVolumeResponse></s:Body></s:Envelope>"
                            );
                        } else if action.contains("#GetMute") {
                            return "<s:Envelope><s:Body><u:GetMuteResponse><CurrentMute>0</CurrentMute></u:GetMuteResponse></s:Body></s:Envelope>".into();
                        }
                        "<s:Envelope><s:Body><u:Ok/></s:Body></s:Envelope>".into()
                    }
                }),
            )
    };
    let l_sonos_lr = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_sonos_lr = l_sonos_lr.local_addr().unwrap();
    let sonos_lr_router = mk_sonos_router(
        "uuid:RINCON_LR_E2E",
        "Living Room",
        "Sonos Era 300",
        "79.1-53290",
        Arc::clone(&sonos_lr_log),
    );
    tokio::spawn(async move {
        let _ = axum::serve(l_sonos_lr, sonos_lr_router).await;
    });
    let l_sonos_kt = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_sonos_kt = l_sonos_kt.local_addr().unwrap();
    let sonos_kt_router = mk_sonos_router(
        "uuid:RINCON_KT_E2E",
        "Kitchen",
        "Sonos Play:1",
        "56.0-11110",
        Arc::clone(&sonos_kt_log),
    );
    tokio::spawn(async move {
        let _ = axum::serve(l_sonos_kt, sonos_kt_router).await;
    });

    // Start Resonance Core Server
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("sync_group.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();
    let tracks = client.list_tracks(100, 0).await.unwrap();
    let tr_192 = tracks
        .iter()
        .find(|t| t.title.contains("01_Synced_192k"))
        .unwrap();
    let tr_44_16 = tracks
        .iter()
        .find(|t| t.title.contains("02_Synced_44k_16b"))
        .unwrap();
    let tr_384 = tracks
        .iter()
        .find(|t| t.title.contains("03_TooHigh_384k"))
        .unwrap();
    let tr_48_24 = tracks
        .iter()
        .find(|t| t.title.contains("04_Sonos_48k_24b"))
        .unwrap();

    // Register UPnP + OpenHome + RASP Bridge + Sonos speakers
    let upnp_dev = client
        .add_manual_device(&format!("http://{addr_a}/desc.xml"))
        .await
        .unwrap();
    let oh_dev = client
        .add_manual_device(&format!("http://{addr_b}/desc.xml"))
        .await
        .unwrap();
    client
        .add_manual_device(&format!("bridge://127.0.0.1:{}", bridge.bound_addr.port()))
        .await
        .unwrap();

    let sonos_plugin = client
        .install_reference_plugin("org.resonance.renderer.sonos")
        .await
        .unwrap();
    client.enable_plugin(&sonos_plugin.id, false).await.unwrap();
    let mut s_cfg = serde_json::Map::new();
    s_cfg.insert(
        "manual_speakers".into(),
        serde_json::json!(format!(
            "127.0.0.1:{}, 127.0.0.1:{}",
            addr_sonos_lr.port(),
            addr_sonos_kt.port()
        )),
    );
    s_cfg.insert("discovery_timeout_ms".into(), serde_json::json!(400.0));
    client
        .update_plugin_settings(
            &sonos_plugin.id,
            UpdatePluginSettingsRequest {
                settings: s_cfg,
                priority: None,
            },
        )
        .await
        .unwrap();
    client.discover_devices().await.unwrap();

    let zones = client.list_zones().await.unwrap();
    let rasp_a = zones
        .iter()
        .find(|z| z.id.ends_with("dac-living"))
        .expect("RASP Living Room DAC")
        .clone();
    let rasp_b = zones
        .iter()
        .find(|z| z.id.ends_with("dac-studio"))
        .expect("RASP Studio DAC")
        .clone();
    let sonos_lr = zones
        .iter()
        .find(|z| z.id.contains("RINCON_LR_E2E"))
        .expect("Sonos Era 300")
        .clone();
    let sonos_kt = zones
        .iter()
        .find(|z| z.id.contains("RINCON_KT_E2E"))
        .expect("Sonos Play:1")
        .clone();

    // A. Strict rejection of best-effort protocols and cross-protocol mixing (HTTP 400 InvalidArgument)
    for (label, ids) in [
        ("UPnP + OpenHome", vec![upnp_dev.id.clone(), oh_dev.id.clone()]),
        ("RASP + UPnP", vec![rasp_a.id.clone(), upnp_dev.id.clone()]),
        ("RASP + Sonos", vec![rasp_a.id.clone(), sonos_lr.id.clone()]),
        ("Sonos + OpenHome", vec![sonos_lr.id.clone(), oh_dev.id.clone()]),
    ] {
        let err = client
            .create_zone_group(&CreateZoneGroupRequest {
                name: format!("Invalid {label}"),
                member_zone_ids: ids,
                member_offsets_ms: Default::default(),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(err, ResonanceError::InvalidArgument(_)),
            "{label} must be rejected with InvalidArgument, got {err:?}"
        );
    }

    // B. RASP + RASP hardware-synchronized group
    let rasp_group = client
        .create_zone_group(&CreateZoneGroupRequest {
            name: "Living Room + Studio RASP".into(),
            member_zone_ids: vec![rasp_a.id.clone(), rasp_b.id.clone()],
            member_offsets_ms: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(rasp_group.kind, ZoneKind::GroupedRenderers);
    assert_eq!(rasp_group.capabilities.max_sample_rate, Some(192_000));
    assert_eq!(
        client.get_zone(&rasp_a.id).await.unwrap().member_of_group_id.as_deref(),
        Some(rasp_group.id.as_str())
    );

    // Atomic Bit-Perfect Guard: 384 kHz must be blocked before any PCM reaches either DAC
    let err_384 = client
        .play_tracks(&rasp_group.id, vec![tr_384.id.clone()], 0)
        .await
        .unwrap_err();
    assert!(matches!(err_384, ResonanceError::BitPerfectBlocked(_)));
    assert_eq!(log_rasp_a.lock().unwrap().total_frames_written, 0);
    assert_eq!(log_rasp_b.lock().unwrap().total_frames_written, 0);

    // Play 24/192 over RASP across both bridges — Master is bit-perfect, follower Micro-ASRC is
    // honestly disclosed in the Signal Path (never falsely claiming VerifiedBitPerfect).
    let sig_path = client
        .play_tracks(&rasp_group.id, vec![tr_192.id.clone()], 0)
        .await
        .unwrap();
    assert!(
        matches!(
            sig_path.verdict,
            BitPerfectVerdict::NonBitPerfect { ref reason } if reason.contains("Micro-ASRC")
        ),
        "RASP group must honestly disclose follower Micro-ASRC, got {:?}",
        sig_path.verdict
    );
    assert_eq!(sig_path.hardware_clock_rate_hz, 192_000);
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(
        log_rasp_a.lock().unwrap().total_frames_written > 0
            && log_rasp_b.lock().unwrap().total_frames_written > 0,
        "both RASP DACs must render synchronized PCM"
    );

    // Calibrate member B with +45 ms offset, pause, seek, resync while paused, verify SQLite persistence
    let updated_grp = client
        .set_group_member_sync_offset(&rasp_group.id, &rasp_b.id, 45)
        .await
        .unwrap();
    assert_eq!(
        updated_grp
            .group
            .as_ref()
            .unwrap()
            .members
            .iter()
            .find(|m| m.zone_id == rasp_b.id)
            .unwrap()
            .sync_offset_ms,
        45
    );
    client.pause(&rasp_group.id).await.unwrap();
    client.seek(&rasp_group.id, 100).await.unwrap();
    let resynced = client.resync_zone_group(&rasp_group.id).await.unwrap();
    assert_eq!(resynced.state.status, resonance_core::PlaybackStatus::Paused);

    let persisted = running.state.db.list_zone_groups().await.unwrap();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].0, rasp_group.id);
    assert!(persisted[0].2.iter().any(|(id, off)| id == &rasp_b.id && *off == 45));

    client.disband_zone_group(&rasp_group.id).await.unwrap();
    assert!(client.get_zone(&rasp_a.id).await.unwrap().member_of_group_id.is_none());
    assert!(running.state.db.list_zone_groups().await.unwrap().is_empty());

    // C. Sonos + Sonos native hardware-bonded group (S2 Era 300 + S1 Play:1)
    let sonos_group = client
        .create_zone_group(&CreateZoneGroupRequest {
            name: "Downstairs Sonos".into(),
            member_zone_ids: vec![sonos_lr.id.clone(), sonos_kt.id.clone()],
            member_offsets_ms: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(sonos_group.capabilities.max_sample_rate, Some(48_000));
    assert_eq!(sonos_group.capabilities.max_bit_depth, Some(16));

    // Manual ms offset must be rejected on Sonos native hardware group
    assert!(matches!(
        client
            .set_group_member_sync_offset(&sonos_group.id, &sonos_kt.id, 25)
            .await,
        Err(ResonanceError::InvalidArgument(_))
    ));

    // 24-bit/48 kHz must be blocked because Kitchen is Sonos S1 (16-bit max)
    assert!(matches!(
        client
            .play_tracks(&sonos_group.id, vec![tr_48_24.id.clone()], 0)
            .await,
        Err(ResonanceError::BitPerfectBlocked(_))
    ));

    // 16-bit/44.1 kHz bonds Kitchen via x-rincon:RINCON_LR_E2E and streams ONLY to Living Room
    let sonos_sp = client
        .play_tracks(&sonos_group.id, vec![tr_44_16.id.clone()], 0)
        .await
        .unwrap();
    assert_eq!(sonos_sp.verdict, BitPerfectVerdict::VerifiedBitPerfect);
    assert!(
        sonos_sp
            .stages
            .iter()
            .any(|s| s.name == "Sonos Native Hardware Group")
    );
    {
        let lr = sonos_lr_log.lock().unwrap();
        let kt = sonos_kt_log.lock().unwrap();
        assert_eq!(lr.plays, 1, "coordinator must play the stream");
        assert_eq!(kt.plays, 0, "hardware-bonded follower must not call Play independently");
        assert!(
            kt.uris
                .iter()
                .any(|u| u.contains("<CurrentURI>x-rincon:RINCON_LR_E2E</CurrentURI>")),
            "follower must bond to coordinator via x-rincon:<RINCON>, got {:?}",
            kt.uris
        );
    }

    // Volume fans out to both Sonos speakers and updates SignalPath honestly
    client.set_volume(&sonos_group.id, 70).await.unwrap();
    assert_eq!(sonos_lr_log.lock().unwrap().volumes.as_slice(), &[70]);
    assert_eq!(sonos_kt_log.lock().unwrap().volumes.as_slice(), &[70]);

    // Disband releases follower via BecomeCoordinatorOfStandaloneGroup
    client.disband_zone_group(&sonos_group.id).await.unwrap();
    assert!(
        sonos_kt_log.lock().unwrap().left_group >= 1,
        "disbanding a Sonos native group must call BecomeCoordinatorOfStandaloneGroup on followers"
    );

    bridge.shutdown();
    running.shutdown();
}

#[tokio::test]
async fn test_now_playing_stage_synced_lyrics_palette_editorial_and_meters() {
    let tmp = tempfile::tempdir().unwrap();

    // Local Album Folder with vibrant crimson/amber cover.png + WAV track + sidecar .lrc synced lyrics
    let album_dir = tmp.path().join("music/The Crimson Quartet/Amber Horizons");
    std::fs::create_dir_all(&album_dir).unwrap();

    let wav_path = album_dir.join("01 - Velvet Signal.wav");
    write_test_wav(&wav_path, 96_000, 24, 960);

    // Sidecar synchronized LRC file next to audio track
    let lrc_path = album_dir.join("01 - Velvet Signal.lrc");
    std::fs::write(
        &lrc_path,
        "[ar:The Crimson Quartet]\n[ti:Velvet Signal]\n[00:00.50]Warm tubes glow in midnight air\n[00:04.25]Bit-perfect notes suspend in space\n[00:09.00]Amber shadows paint the glass\n",
    )
    .unwrap();

    // Vibrant ruby-red PNG album cover (32x32)
    let mut cover_img = image::RgbImage::new(32, 32);
    for (x, _y, px) in cover_img.enumerate_pixels_mut() {
        *px = if x < 24 {
            image::Rgb([220, 24, 42]) // Dominant ruby red
        } else {
            image::Rgb([240, 175, 25]) // Secondary warm gold
        };
    }
    let cover_png_path = album_dir.join("cover.png");
    cover_img.save(&cover_png_path).unwrap();
    let cover_png_bytes = std::fs::read(&cover_png_path).unwrap();

    // Boot Resonance Core Server
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("now_playing_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![tmp.path().join("music")];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    // Scan local folder
    let scan = client.trigger_scan_wait().await.unwrap();
    assert_eq!(scan.added_tracks, 1);

    // Verify Local Track Now Playing Metadata: sidecar LRC synced lyrics + crimson cover palette
    let local_search = client.search("Velvet Signal").await.unwrap();
    assert_eq!(local_search.tracks.len(), 1);
    let local_track = &local_search.tracks[0];
    let local_art_id = local_track.artwork_id.as_ref().expect("folder cover.png must be cached");

    let local_np = client.get_now_playing_metadata(&local_track.id).await.unwrap();
    let lyr = local_np.lyrics.expect("sidecar .lrc lyrics must be loaded");
    assert!(lyr.synced);
    assert_eq!(lyr.source, "sidecar-lrc");
    assert_eq!(lyr.lines.len(), 3);
    assert_eq!(lyr.active_line_index(4_500), Some(1));
    assert_eq!(lyr.lines[1].text, "Bit-perfect notes suspend in space");

    // Verify dynamic album-art color palette matches ruby-red dominant channel (R > G and R > B)
    let dom = local_np.palette.dominant_hex;
    let r = (dom >> 16) & 0xff;
    let g = (dom >> 8) & 0xff;
    let b = dom & 0xff;
    assert!(
        r > g && r > b,
        "dominant color from ruby-red cover.png must be red-dominant, got #{dom:06x}"
    );
    assert_eq!(local_np.album_tracks.len(), 1);

    // Verify dedicated artwork palette endpoint & raw artwork fetch endpoint
    let direct_palette = client.get_artwork_palette(local_art_id).await.unwrap();
    assert_eq!(direct_palette, local_np.palette);
    let (art_mime, art_bytes) = client.fetch_artwork_bytes(local_art_id).await.unwrap();
    assert_eq!(art_mime, "image/png");
    assert_eq!(art_bytes, cover_png_bytes);

    // Verify /api/v1/zones/{id}/meters endpoint on a registered zone
    let mock_upnp = axum::Router::new()
        .route(
            "/desc.xml",
            axum::routing::get(|| async {
                r#"<?xml version="1.0"?><root xmlns="urn:schemas-upnp-org:device-1-0"><device>
                  <UDN>uuid:stage-meter-streamer</UDN>
                  <friendlyName>Stage Meter Streamer</friendlyName>
                  <manufacturer>Volumio</manufacturer>
                  <modelName>Primo</modelName>
                  <serviceList>
                    <service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/avt</controlURL></service>
                    <service><serviceType>urn:schemas-upnp-org:service:ConnectionManager:1</serviceType><controlURL>/cm</controlURL></service>
                  </serviceList>
                </device></root>"#
            }),
        )
        .route(
            "/cm",
            axum::routing::post(|| async {
                r#"<s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/"><s:Body>
                  <u:GetProtocolInfoResponse xmlns:u="urn:schemas-upnp-org:service:ConnectionManager:1">
                    <Sink>http-get:*:audio/flac:*,http-get:*:audio/wav:*</Sink>
                  </u:GetProtocolInfoResponse></s:Body></s:Envelope>"#
            }),
        );
    let upnp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upnp_addr = upnp_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(upnp_listener, mock_upnp).await;
    });

    let dev = client
        .add_manual_device(&format!("http://{upnp_addr}/desc.xml"))
        .await
        .unwrap();
    let meters = client.get_zone_meters(&dev.id).await.unwrap();
    assert_eq!(meters.spectrum_bands.len(), 24);
    assert_eq!(meters.waveform_left.len(), 48);
    assert_eq!(meters.waveform_right.len(), 48);

    running.shutdown();
}

#[tokio::test]
async fn test_server_side_lrclib_and_musicbrainz_enrichment_default_readonly_and_opt_in_disk_write() {
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::probe::Probe;
    use lofty::tag::{ItemKey, Tag};
    use resonance_core::EnrichLibraryRequest;
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = tempfile::tempdir().unwrap();
    let album_dir = tmp.path().join("music/Miles Davis/Kind of Blue");
    std::fs::create_dir_all(&album_dir).unwrap();

    // Create a local WAV track with minimal tags (Title, Artist, Album, Year=1959, NO lyrics, NO label, NO MBIDs)
    // plus a second WAV track on the SAME album with a user-curated Genre ("Curated Audiophile Jazz")
    // and existing synced lyrics that must not be clobbered
    let wav_path = album_dir.join("01 - So What.wav");
    let raw_wav = write_test_wav(&wav_path, 96_000, 24, 960);
    let original_pcm = raw_wav[44..].to_vec();
    {
        let mut tf = Probe::open(&wav_path).unwrap().read().unwrap();
        let mut tag = Tag::new(tf.primary_tag_type());
        tag.insert_text(ItemKey::TrackTitle, "So What".into());
        tag.insert_text(ItemKey::TrackArtist, "Miles Davis".into());
        tag.insert_text(ItemKey::AlbumTitle, "Kind of Blue".into());
        tag.insert_text(ItemKey::Year, "1959".into());
        tf.insert_tag(tag);
        tf.save_to_path(&wav_path, WriteOptions::default()).unwrap();
    }

    let wav_curated_path = album_dir.join("02 - Blue in Green.wav");
    write_test_wav(&wav_curated_path, 96_000, 24, 960);
    {
        let mut tf = Probe::open(&wav_curated_path).unwrap().read().unwrap();
        let mut tag = Tag::new(tf.primary_tag_type());
        tag.insert_text(ItemKey::TrackTitle, "Blue in Green".into());
        tag.insert_text(ItemKey::TrackArtist, "Miles Davis".into());
        tag.insert_text(ItemKey::AlbumTitle, "Kind of Blue".into());
        tag.insert_text(ItemKey::Genre, "Curated Audiophile Jazz".into());
        tag.insert_text(ItemKey::Lyrics, "[00:02.00]Existing synced line".into());
        tf.insert_tag(tag);
        tf.save_to_path(&wav_curated_path, WriteOptions::default()).unwrap();
    }

    // Snapshot exact bytes & BLAKE3 hashes before server import
    let before_bytes_1 = std::fs::read(&wav_path).unwrap();
    let before_hash_1 = blake3::hash(&before_bytes_1);
    let before_bytes_2 = std::fs::read(&wav_curated_path).unwrap();
    let before_hash_2 = blake3::hash(&before_bytes_2);

    // Hit counters to prove zero duplicate fetches for the same track, album, or artist
    let lrclib_hits = Arc::new(AtomicUsize::new(0));
    let mb_rec_search_hits = Arc::new(AtomicUsize::new(0));
    let mb_release_hits = Arc::new(AtomicUsize::new(0));
    let mb_artist_hits = Arc::new(AtomicUsize::new(0));

    // Mock LRCLIB server (https://lrclib.net compatible)
    let lrc_counter = Arc::clone(&lrclib_hits);
    let mock_lrclib = axum::Router::new().route(
        "/api/get",
        axum::routing::get(
            move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| {
                let c = Arc::clone(&lrc_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    let title = q.get("track_name").cloned().unwrap_or_default();
                    if title == "So What" {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "id": 1001,
                                "trackName": "So What",
                                "artistName": "Miles Davis",
                                "albumName": "Kind of Blue",
                                "duration": 1.0,
                                "instrumental": false,
                                "plainLyrics": "Instrumental modal jazz opening\nMuted trumpet enters softly",
                                "syncedLyrics": "[00:01.00]Instrumental modal jazz opening\n[00:06.50]Muted trumpet enters softly\n"
                            })),
                        )
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            axum::Json(serde_json::json!({
                                "id": 1002,
                                "trackName": title,
                                "plainLyrics": "Weaker unsynced lyrics",
                                "syncedLyrics": null
                            })),
                        )
                    }
                }
            },
        ),
    );
    let lrc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lrc_addr = lrc_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(lrc_listener, mock_lrclib).await;
    });

    // Mock MusicBrainz WS/2 server (https://musicbrainz.org compatible)
    let rec_counter = Arc::clone(&mb_rec_search_hits);
    let rel_counter = Arc::clone(&mb_release_hits);
    let art_counter = Arc::clone(&mb_artist_hits);
    let mock_mb = axum::Router::new()
        .route(
            "/ws/2/recording",
            axum::routing::get(move || {
                let c = Arc::clone(&rec_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "recordings": [{
                            "id": "mb-rec-so-what-1959",
                            "score": 100,
                            "first-release-date": "1959-08-17",
                            "isrcs": ["USSM15900123"],
                            "artist-credit": [{
                                "artist": { "id": "mb-art-miles-davis", "name": "Miles Davis" }
                            }],
                            "releases": [{
                                "id": "mb-rel-kind-of-blue",
                                "title": "Kind of Blue",
                                "date": "1959-08-17",
                                "country": "US",
                                "release-group": { "id": "mb-rg-kind-of-blue" }
                            }],
                            "tags": [{ "name": "modal jazz", "count": 42 }]
                        }]
                    }))
                }
            }),
        )
        .route(
            "/ws/2/release/mb-rel-kind-of-blue",
            axum::routing::get(move || {
                let c = Arc::clone(&rel_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "id": "mb-rel-kind-of-blue",
                        "date": "1959-08-17",
                        "country": "US",
                        "annotation": "Recorded at Columbia 30th Street Studio in New York City in 1959.",
                        "label-info": [{
                            "catalog-number": "CS 8163",
                            "label": { "name": "Columbia" }
                        }],
                        "release-group": {
                            "id": "mb-rg-kind-of-blue",
                            "tags": [{ "name": "modal jazz", "count": 50 }]
                        }
                    }))
                }
            }),
        )
        .route(
            "/ws/2/recording/mb-rec-so-what-1959",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "id": "mb-rec-so-what-1959",
                    "relations": [{
                        "type": "composer",
                        "artist": { "id": "mb-art-miles-davis", "name": "Miles Dewey Davis III" }
                    }]
                }))
            }),
        )
        .route(
            "/ws/2/artist/mb-art-miles-davis",
            axum::routing::get(move || {
                let c = Arc::clone(&art_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "id": "mb-art-miles-davis",
                        "name": "Miles Davis",
                        "type": "Person",
                        "disambiguation": "American jazz trumpeter and composer",
                        "annotation": "Pioneered cool jazz, hard bop, modal jazz, and jazz fusion.",
                        "begin-area": { "name": "Alton, Illinois" },
                        "life-span": { "begin": "1926-05-26", "end": "1991-09-28", "ended": true },
                        "tags": [{ "name": "jazz", "count": 100 }, { "name": "modal jazz", "count": 40 }]
                    }))
                }
            }),
        );
    let mb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mb_addr = mb_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mb_listener, mock_mb).await;
    });

    // Boot Resonance Core Server with DEFAULT `write_enriched_metadata_to_files = false`
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("enrichment_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![tmp.path().join("music")];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    assert!(
        !cfg.metadata.enable_lrclib_lyrics,
        "enable_lrclib_lyrics MUST default to false (opt-in)"
    );
    assert!(
        !cfg.metadata.enable_musicbrainz,
        "enable_musicbrainz MUST default to false (opt-in)"
    );
    assert!(
        !cfg.metadata.write_enriched_metadata_to_files,
        "write_enriched_metadata_to_files MUST default to false"
    );

    cfg.metadata.enable_lrclib_lyrics = true;
    cfg.metadata.enable_musicbrainz = true;
    cfg.metadata.lrclib_base_url = format!("http://{lrc_addr}");
    cfg.metadata.musicbrainz_base_url = format!("http://{mb_addr}");

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    // Verify REST API reports write_enriched_metadata_to_files == false by default
    let initial_meta_cfg = client.get_metadata_config().await.unwrap();
    assert!(!initial_meta_cfg.write_enriched_metadata_to_files);
    assert!(initial_meta_cfg.enrich_on_import);
    assert!(initial_meta_cfg.enable_lrclib_lyrics);
    assert!(initial_meta_cfg.enable_musicbrainz);

    let scan = client.trigger_scan_wait().await.unwrap();
    assert_eq!(scan.added_tracks, 2);

    assert_eq!(
        lrclib_hits.load(Ordering::SeqCst),
        1,
        "LRCLIB must only be called for tracks lacking synced lyrics"
    );
    assert_eq!(
        mb_release_hits.load(Ordering::SeqCst),
        1,
        "MusicBrainz album release lookup must be cached & deduplicated across sibling album tracks"
    );
    assert_eq!(
        mb_artist_hits.load(Ordering::SeqCst),
        1,
        "MusicBrainz artist lookup must be cached & deduplicated across all tracks by the same artist"
    );
    let rec_hits_after_import = mb_rec_search_hits.load(Ordering::SeqCst);
    assert_eq!(rec_hits_after_import, 2);

    let search = client.search("So What").await.unwrap();
    assert_eq!(search.tracks.len(), 1);
    let tr = &search.tracks[0];
    assert_eq!(tr.composer.as_deref(), Some("Miles Dewey Davis III"));
    assert_eq!(tr.genre.as_deref(), Some("Modal Jazz"));

    let np = client.get_now_playing_metadata(&tr.id).await.unwrap();
    let lyr = np.lyrics.expect("LRCLIB synced lyrics must be served from server DB");
    assert!(lyr.synced);
    assert_eq!(lyr.source, "lrclib");
    assert_eq!(lyr.lines.len(), 2);
    assert_eq!(lyr.active_line_index(7_000), Some(1));
    assert_eq!(lyr.lines[1].text, "Muted trumpet enters softly");

    assert_eq!(np.record_label.as_deref(), Some("Columbia"));
    assert_eq!(np.catalog_number.as_deref(), Some("CS 8163"));
    assert_eq!(np.release_date.as_deref(), Some("1959-08-17"));
    assert!(
        np.album_notes
            .as_deref()
            .unwrap_or_default()
            .contains("30th Street Studio")
    );
    let bio = np.artist_bio.expect("MusicBrainz artist bio must be populated");
    assert!(bio.contains("Alton, Illinois"));
    assert!(bio.contains("1926-05-26"));
    assert!(bio.contains("Pioneered cool jazz"));

    let rec = client.get_track_enrichment(&tr.id).await.unwrap().unwrap();
    assert_eq!(rec.lrclib_status.as_deref(), Some("found"));
    assert_eq!(rec.musicbrainz_status.as_deref(), Some("found"));
    assert_eq!(rec.musicbrainz_recording_id.as_deref(), Some("mb-rec-so-what-1959"));
    assert!(rec.disk_written_at.is_none());

    assert_eq!(
        blake3::hash(&std::fs::read(&wav_path).unwrap()),
        before_hash_1,
        "DEFAULT mode MUST NOT modify a single byte of audio files on disk"
    );
    assert_eq!(
        blake3::hash(&std::fs::read(&wav_curated_path).unwrap()),
        before_hash_2,
        "DEFAULT mode MUST NOT modify a single byte of audio files on disk"
    );

    let repeat_rep = client
        .enrich_library(&EnrichLibraryRequest {
            force: false,
            track_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(repeat_rep.tracks_processed, 0);
    assert_eq!(lrclib_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mb_rec_search_hits.load(Ordering::SeqCst), rec_hits_after_import);

    let mut opt_in_cfg = initial_meta_cfg.clone();
    opt_in_cfg.write_enriched_metadata_to_files = true;
    let saved_cfg = client.update_metadata_config(&opt_in_cfg).await.unwrap();
    assert!(saved_cfg.write_enriched_metadata_to_files);

    let report = client
        .enrich_library(&EnrichLibraryRequest {
            force: true,
            track_ids: Vec::new(),
        })
        .await
        .unwrap();
    assert_eq!(report.tracks_processed, 2);
    assert_eq!(report.files_written_on_disk, 2);
    assert!(
        report.cache_hits >= 2,
        "opt-in disk write must reuse server DB cache without re-fetching settled tracks"
    );

    assert_eq!(
        lrclib_hits.load(Ordering::SeqCst),
        1,
        "cached LRCLIB result should not be fetched again"
    );
    assert_eq!(
        mb_rec_search_hits.load(Ordering::SeqCst),
        rec_hits_after_import,
        "cached MusicBrainz result should not be fetched again"
    );
    assert_eq!(mb_release_hits.load(Ordering::SeqCst), 1);
    assert_eq!(mb_artist_hits.load(Ordering::SeqCst), 1);

    let tf1 = Probe::open(&wav_path).unwrap().read().unwrap();
    let tag1 = tf1.primary_tag().or_else(|| tf1.first_tag()).unwrap();
    assert!(
        tag1.get_string(&ItemKey::Lyrics)
            .unwrap_or_default()
            .contains("[00:06.50]Muted trumpet enters softly")
    );
    assert_eq!(tag1.get_string(&ItemKey::Label), Some("Columbia"));
    assert_eq!(tag1.get_string(&ItemKey::CatalogNumber), Some("CS 8163"));
    assert_eq!(tag1.get_string(&ItemKey::Composer), Some("Miles Dewey Davis III"));
    assert_eq!(tag1.get_string(&ItemKey::Genre), Some("Modal Jazz"));
    assert_eq!(tag1.get_string(&ItemKey::RecordingDate), Some("1959-08-17"));
    assert_eq!(
        tag1.get_string(&ItemKey::MusicBrainzRecordingId),
        Some("mb-rec-so-what-1959")
    );

    let disk_bytes_after = std::fs::read(&wav_path).unwrap();
    let data_pos = disk_bytes_after
        .windows(4)
        .position(|w| w == b"data")
        .expect("WAV data chunk must exist");
    assert_eq!(
        &disk_bytes_after[data_pos + 8..data_pos + 8 + original_pcm.len()],
        original_pcm.as_slice(),
        "Opt-in tag writing MUST NEVER alter PCM audio frames"
    );

    let tf2 = Probe::open(&wav_curated_path).unwrap().read().unwrap();
    let tag2 = tf2.primary_tag().or_else(|| tf2.first_tag()).unwrap();
    assert_eq!(
        tag2.get_string(&ItemKey::Genre),
        Some("Curated Audiophile Jazz"),
        "existing curated Genre must NOT be overwritten"
    );
    assert_eq!(
        tag2.get_string(&ItemKey::Lyrics),
        Some("[00:02.00]Existing synced line"),
        "existing synced lyrics on disk must NOT be downgraded or overwritten"
    );
    assert_eq!(tag2.get_string(&ItemKey::Label), Some("Columbia"));

    running.shutdown();
}

#[tokio::test]
async fn test_enrichment_graceful_rate_limit_fallback_and_no_raw_http_errors() {
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::probe::Probe;
    use lofty::tag::{ItemKey, Tag};
    use resonance_core::EnrichLibraryRequest;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("music/Rate Limited Quartet/Heavy Traffic");
    std::fs::create_dir_all(&dir).unwrap();

    for (idx, title) in ["Track One", "Track Two", "Track Three"].iter().enumerate() {
        let p = dir.join(format!("0{} - {title}.wav", idx + 1));
        write_test_wav(&p, 44_100, 16, 441);
        let mut tf = Probe::open(&p).unwrap().read().unwrap();
        let mut tag = Tag::new(tf.primary_tag_type());
        tag.insert_text(ItemKey::TrackTitle, (*title).into());
        tag.insert_text(ItemKey::TrackArtist, "Rate Limited Quartet".into());
        tag.insert_text(ItemKey::AlbumTitle, "Heavy Traffic".into());
        tf.insert_tag(tag);
        tf.save_to_path(&p, WriteOptions::default()).unwrap();
    }

    let mock_lrc = axum::Router::new().route(
        "/api/get",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({
                "id": 99,
                "syncedLyrics": "[00:01.00]Still got lyrics cleanly while MusicBrainz cooled down"
            }))
        }),
    );
    let lrc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lrc_addr = lrc_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(lrc_listener, mock_lrc).await;
    });

    let mb_hits = Arc::new(AtomicUsize::new(0));
    let mb_counter = Arc::clone(&mb_hits);
    let mock_mb_503 = axum::Router::new().route(
        "/ws/2/recording",
        axum::routing::get(move || {
            let c = Arc::clone(&mb_counter);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    [("retry-after", "15"), ("content-type", "text/html")],
                    "<html><body>503 Service Temporarily Unavailable — Your requests are exceeding the allowable rate limit!</body></html>",
                )
            }
        }),
    );
    let mb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mb_addr = mb_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mb_listener, mock_mb_503).await;
    });

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("ratelimit_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![tmp.path().join("music")];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;
    cfg.metadata.enable_lrclib_lyrics = true;
    cfg.metadata.enable_musicbrainz = true;
    cfg.metadata.lrclib_base_url = format!("http://{lrc_addr}");
    cfg.metadata.musicbrainz_base_url = format!("http://{mb_addr}");

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let scan = client.trigger_scan_wait().await.unwrap();
    assert_eq!(scan.added_tracks, 3);

    let report = client
        .enrich_library(&EnrichLibraryRequest {
            force: false,
            track_ids: Vec::new(),
        })
        .await
        .unwrap();

    assert_eq!(
        mb_hits.load(Ordering::SeqCst),
        1,
        "MusicBrainz circuit breaker must stop hammering after first 503 rate limit"
    );
    assert_eq!(report.lyrics_fetched, 3);
    assert_eq!(report.rate_limited_providers, vec!["MusicBrainz"]);
    assert!(report.errors.is_empty(), "rate limits should produce a friendly notice, not errors");

    let notice = report
        .friendly_notice
        .expect("rate limit must populate a friendly human-readable notice");
    assert!(notice.contains("MusicBrainz"));
    assert!(notice.contains("rate-limiting"));
    assert!(!notice.contains("<html>"));
    assert!(!notice.contains("503"));
    assert!(!notice.contains("Service Temporarily Unavailable"));

    // Live /api/v1/metadata/status exposes cooldown seconds & friendly notice for GUI spin wheel / banner
    let status = client.get_enrichment_status().await.unwrap();
    assert!(!status.in_progress);
    assert!(
        status.musicbrainz_rate_limited_secs.is_some(),
        "active MusicBrainz cooldown seconds must be reported to GUI"
    );
    assert!(status.lrclib_rate_limited_secs.is_none());
    let status_notice = status.notice.expect("status notice should explain cooldown");
    assert!(!status_notice.contains("<html>"));
    assert!(!status_notice.contains("503"));

    running.shutdown();
}

#[tokio::test]
async fn test_online_enrichment_is_opt_in_by_default_and_can_be_enabled_on_demand() {
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::tag::{Accessor, Tag, TagType};
    use resonance_core::EnrichLibraryRequest;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    let wav_path = music_dir.join("01_nightmare.wav");
    write_test_wav(&wav_path, 44_100, 16, 44_100);

    {
        let mut tf = lofty::probe::Probe::open(&wav_path).unwrap().read().unwrap();
        let mut tag = Tag::new(TagType::Id3v2);
        tag.set_title("Nightmare".into());
        tag.set_artist("Avenged Sevenfold".into());
        tag.set_album("Nightmare".into());
        tag.set_year(2010);
        tf.insert_tag(tag);
        tf.save_to_path(&wav_path, WriteOptions::default()).unwrap();
    }

    let lrc_hits = Arc::new(AtomicUsize::new(0));
    let lrc_counter = Arc::clone(&lrc_hits);
    let mock_lrc = axum::Router::new().route(
        "/api/get",
        axum::routing::get(move || {
            let c = Arc::clone(&lrc_counter);
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                axum::Json(serde_json::json!({
                    "id": 777,
                    "syncedLyrics": "[00:01.00]Nightmare\n[00:05.00]Now your nightmare comes to life"
                }))
            }
        }),
    );
    let lrc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lrc_addr = lrc_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(lrc_listener, mock_lrc).await;
    });

    let mb_hits = Arc::new(AtomicUsize::new(0));
    let mb_rec_counter = Arc::clone(&mb_hits);
    let mb_rel_counter = Arc::clone(&mb_hits);
    let mb_art_counter = Arc::clone(&mb_hits);
    let mock_mb = axum::Router::new()
        .route(
            "/ws/2/recording",
            axum::routing::get(move || {
                let c = Arc::clone(&mb_rec_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "recordings": [{
                            "id": "mb-rec-nightmare",
                            "title": "Nightmare",
                            "releases": [{
                                "id": "mb-rel-nightmare",
                                "title": "Nightmare",
                                "date": "2010-07-27",
                                "release-group": { "id": "mb-rg-nightmare" }
                            }],
                            "artist-credit": [{
                                "artist": {
                                    "id": "mb-art-a7x",
                                    "name": "Avenged Sevenfold"
                                }
                            }]
                        }]
                    }))
                }
            }),
        )
        .route(
            "/ws/2/release/{id}",
            axum::routing::get(move || {
                let c = Arc::clone(&mb_rel_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "id": "mb-rel-nightmare",
                        "title": "Nightmare",
                        "date": "2010-07-27",
                        "label-info": [{
                            "catalog-number": "524921-2",
                            "label": { "name": "Warner Bros. Records" }
                        }]
                    }))
                }
            }),
        )
        .route(
            "/ws/2/artist/{id}",
            axum::routing::get(move || {
                let c = Arc::clone(&mb_art_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({
                        "id": "mb-art-a7x",
                        "name": "Avenged Sevenfold",
                        "type": "Group",
                        "area": { "name": "United States" },
                        "begin-area": { "name": "Huntington Beach, California" },
                        "life-span": { "begin": "1999" },
                        "annotation": "American heavy metal band formed in Huntington Beach, California."
                    }))
                }
            }),
        );
    let mb_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mb_addr = mb_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(mb_listener, mock_mb).await;
    });

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("opt_in_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![music_dir];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.lrclib_base_url = format!("http://{lrc_addr}");
    cfg.metadata.musicbrainz_base_url = format!("http://{mb_addr}");

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let default_meta = client.get_metadata_config().await.unwrap();
    assert!(!default_meta.enable_lrclib_lyrics);
    assert!(!default_meta.enable_musicbrainz);

    let scan = client.trigger_scan_wait().await.unwrap();
    assert_eq!(scan.added_tracks, 1);

    let tracks = client.list_tracks(50, 0).await.unwrap();
    let track_id = tracks[0].id.clone();

    let np_before = client.get_now_playing_metadata(&track_id).await.unwrap();
    assert!(np_before.lyrics.is_none());
    assert!(np_before.artist_bio.is_none());

    let manual_while_off = client
        .enrich_library(&EnrichLibraryRequest {
            force: true,
            track_ids: vec![track_id.clone()],
        })
        .await
        .unwrap();
    assert_eq!(manual_while_off.tracks_processed, 0);
    assert_eq!(
        lrc_hits.load(Ordering::SeqCst),
        0,
        "LRCLIB must receive zero requests while opted out"
    );
    assert_eq!(
        mb_hits.load(Ordering::SeqCst),
        0,
        "MusicBrainz must receive zero requests while opted out"
    );

    // Mirrors one-click Enable LRCLIB Lyrics from the Lyrics screen
    let mut lrc_only = default_meta.clone();
    lrc_only.enable_lrclib_lyrics = true;
    let saved_lrc = client.update_metadata_config(&lrc_only).await.unwrap();
    assert!(saved_lrc.enable_lrclib_lyrics);
    assert!(!saved_lrc.enable_musicbrainz);

    let _ = client
        .enrich_library(&EnrichLibraryRequest {
            force: true,
            track_ids: vec![track_id.clone()],
        })
        .await
        .unwrap();
    let np_after_lrc = client.get_now_playing_metadata(&track_id).await.unwrap();
    assert!(
        np_after_lrc
            .lyrics
            .as_ref()
            .is_some_and(|l| l.synced && l.lines.len() == 2)
    );
    assert!(np_after_lrc.artist_bio.is_none());
    assert_eq!(
        mb_hits.load(Ordering::SeqCst),
        0,
        "enabling LRCLIB alone must not query MusicBrainz"
    );

    // Mirrors one-click Enable MusicBrainz from the About screen
    let mut with_mb = saved_lrc.clone();
    with_mb.enable_musicbrainz = true;
    let saved_mb = client.update_metadata_config(&with_mb).await.unwrap();
    assert!(saved_mb.enable_musicbrainz);

    let _ = client
        .enrich_library(&EnrichLibraryRequest {
            force: true,
            track_ids: vec![track_id.clone()],
        })
        .await
        .unwrap();
    let np_after_mb = client.get_now_playing_metadata(&track_id).await.unwrap();
    assert!(
        np_after_mb
            .artist_bio
            .as_deref()
            .unwrap_or_default()
            .contains("Huntington Beach")
    );
    assert_eq!(
        np_after_mb.record_label.as_deref(),
        Some("Warner Bros. Records")
    );
    assert!(mb_hits.load(Ordering::SeqCst) > 0);

    running.shutdown();
}

#[tokio::test]
async fn test_source_sync_apis_websocket_progress_stop_modes_and_artwork_end_to_end() {
    use axum::{Json, extract::Query, http::header, response::IntoResponse};
    use resonance_core::{
        PluginSourceSyncMode, PluginSourceSyncState, ServerEvent, UpdatePluginSettingsRequest,
    };
    use std::collections::HashMap;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };
    use std::time::Duration;

    const COVER_PNG: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A,
        0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R',
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
        0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
        0xDE,
    ];

    let album_count = Arc::new(Mutex::new(16usize));
    let page_delay_ms = Arc::new(AtomicU64::new(0));

    let ac1 = Arc::clone(&album_count);
    let pd1 = Arc::clone(&page_delay_ms);
    let mock_subsonic = Router::new()
        .route(
            "/rest/getAlbumList2",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let ac = Arc::clone(&ac1);
                let pd = Arc::clone(&pd1);
                async move {
                    let delay = pd.load(Ordering::SeqCst);
                    if delay > 0 {
                        tokio::time::sleep(Duration::from_millis(delay)).await;
                    }
                    let offset: usize = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
                    let size: usize = q.get("size").and_then(|v| v.parse().ok()).unwrap_or(8);
                    let total = *ac.lock().unwrap();
                    let albums: Vec<serde_json::Value> = (offset..(offset + size).min(total))
                        .map(|i| {
                            serde_json::json!({
                                "id": format!("e2e-alb-{i:02}"),
                                "name": format!("E2E Album {i:02}"),
                                "artist": format!("E2E Artist {i:02}"),
                                "coverArt": format!("e2e-art-{i:02}"),
                                "year": 2024,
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
                }
            }),
        )
        .route(
            "/rest/getAlbum",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let id = q.get("id").cloned().unwrap_or_default();
                let idx: usize = id
                    .strip_prefix("e2e-alb-")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let songs: Vec<serde_json::Value> = (0..2)
                    .map(|t| {
                        serde_json::json!({
                            "id": format!("e2e-song-{idx:02}-{t}"),
                            "title": format!("Song {idx:02}-{t}"),
                            "artist": format!("E2E Artist {idx:02}"),
                            "album": format!("E2E Album {idx:02}"),
                            "track": t + 1,
                            "discNumber": 1,
                            "duration": 180,
                            "suffix": "flac",
                            "contentType": "audio/flac",
                            "samplingRate": 44100,
                            "bitDepth": 16,
                            "channelCount": 2,
                            "size": 12_000_000,
                        })
                    })
                    .collect();
                Json(serde_json::json!({
                    "subsonic-response": {
                        "status": "ok",
                        "version": "1.16.1",
                        "album": {
                            "id": id,
                            "name": format!("E2E Album {idx:02}"),
                            "artist": format!("E2E Artist {idx:02}"),
                            "coverArt": format!("e2e-art-{idx:02}"),
                            "year": 2024,
                            "song": songs
                        }
                    }
                }))
            }),
        )
        .route(
            "/rest/getCoverArt",
            get(|| async move { ([(header::CONTENT_TYPE, "image/png")], COVER_PNG).into_response() }),
        );

    let sub_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sub_addr = sub_listener.local_addr().unwrap();
    let sub_task = tokio::spawn(async move {
        let _ = axum::serve(sub_listener, mock_subsonic).await;
    });

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("sync_api_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    // Subscribe to WebSocket /api/v1/events to verify live PluginSourceSyncUpdated events
    let mut ws_rx = client.spawn_event_listener();
    tokio::time::sleep(Duration::from_millis(120)).await;

    // Install and configure official Subsonic plugin over REST API
    let installed = client
        .install_reference_plugin("org.resonance.source.subsonic")
        .await
        .unwrap();
    client.enable_plugin(&installed.id, false).await.unwrap();
    let mut settings = serde_json::Map::new();
    settings.insert("server_url".into(), serde_json::json!(format!("http://{sub_addr}")));
    settings.insert("username".into(), serde_json::json!("demo"));
    settings.insert("password".into(), serde_json::json!("secret"));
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

    page_delay_ms.store(160, Ordering::SeqCst);
    *album_count.lock().unwrap() = 32;
    let st_start = client
        .start_plugin_source_sync(&installed.id, PluginSourceSyncMode::Full)
        .await
        .unwrap();
    assert_eq!(st_start.state, PluginSourceSyncState::Running);
    assert_eq!(st_start.mode, PluginSourceSyncMode::Full);

    let st_dup = client
        .start_plugin_source_sync(&installed.id, PluginSourceSyncMode::Incremental)
        .await
        .unwrap();
    assert_eq!(st_dup.state, PluginSourceSyncState::Running);
    assert_eq!(st_dup.mode, PluginSourceSyncMode::Full);
    assert_eq!(st_dup.started_at, st_start.started_at);

    let st_poll = client
        .get_plugin_source_sync_status(&installed.id)
        .await
        .unwrap();
    assert!(st_poll.state.is_active());

    let st_stop = client.stop_plugin_source_sync(&installed.id).await.unwrap();
    assert!(matches!(
        st_stop.state,
        PluginSourceSyncState::Stopping | PluginSourceSyncState::Cancelled
    ));

    let mut settled = client
        .get_plugin_source_sync_status(&installed.id)
        .await
        .unwrap();
    for _ in 0..150 {
        if !settled.state.is_active() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        settled = client
            .get_plugin_source_sync_status(&installed.id)
            .await
            .unwrap();
    }
    assert_eq!(settled.state, PluginSourceSyncState::Cancelled);

    let mut saw_running_ws = false;
    let mut saw_cancelled_ws = false;
    while let Ok(ev) = ws_rx.try_recv() {
        if let ServerEvent::PluginSourceSyncUpdated { status } = ev
            && status.plugin_id == installed.id
        {
            if status.state == PluginSourceSyncState::Running {
                saw_running_ws = true;
            }
            if status.state == PluginSourceSyncState::Cancelled {
                saw_cancelled_ws = true;
            }
        }
    }
    assert!(saw_running_ws, "expected Running PluginSourceSyncUpdated WS event");
    assert!(saw_cancelled_ws, "expected Cancelled PluginSourceSyncUpdated WS event");

    page_delay_ms.store(0, Ordering::SeqCst);
    *album_count.lock().unwrap() = 10;
    let full_rep = client
        .sync_plugin_source_with_mode(&installed.id, PluginSourceSyncMode::Full)
        .await
        .unwrap();
    assert_eq!(full_rep.mode, PluginSourceSyncMode::Full);
    assert_eq!(full_rep.synced_tracks, 20);
    assert!(!full_rep.cancelled);

    let albums = client.list_albums(None).await.unwrap();
    assert_eq!(albums.len(), 10);
    let first_art_id = albums[0]
        .artwork_id
        .as_deref()
        .expect("synced album must expose cached artwork_id over REST");
    let (mime, art_bytes) = client.fetch_artwork_bytes(first_art_id).await.unwrap();
    assert_eq!(mime, "image/png");
    assert_eq!(art_bytes, COVER_PNG);

    *album_count.lock().unwrap() = 12;
    let inc_rep = client
        .sync_plugin_source_with_mode(&installed.id, PluginSourceSyncMode::Incremental)
        .await
        .unwrap();
    assert_eq!(inc_rep.new_tracks, 4);
    assert_eq!(inc_rep.skipped_tracks, 20);
    assert_eq!(inc_rep.removed_tracks, 0);

    *album_count.lock().unwrap() = 8;
    let prune_rep = client
        .sync_plugin_source_with_mode(&installed.id, PluginSourceSyncMode::Full)
        .await
        .unwrap();
    assert_eq!(prune_rep.updated_tracks, 16);
    assert_eq!(prune_rep.removed_tracks, 8);
    assert_eq!(client.list_albums(None).await.unwrap().len(), 8);

    sub_task.abort();
    running.shutdown();
}

#[tokio::test]
async fn test_now_playing_fetches_lrclib_on_demand_with_search_fallback_and_caches() {
    use axum::extract::Query;
    use lofty::config::WriteOptions;
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::probe::Probe;
    use lofty::tag::{ItemKey, Tag};
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("music/Avenged Sevenfold/Nightmare");
    std::fs::create_dir_all(&dir).unwrap();

    let wav_path = dir.join("01 - Nightmare.wav");
    write_test_wav(&wav_path, 44_100, 16, 44_100);
    let mut tf = Probe::open(&wav_path).unwrap().read().unwrap();
    let mut tag = Tag::new(tf.primary_tag_type());
    tag.insert_text(ItemKey::TrackTitle, "01 - Nightmare (Explicit)".into());
    tag.insert_text(ItemKey::TrackArtist, "Avenged Sevenfold".into());
    tag.insert_text(ItemKey::AlbumTitle, "Nightmare (Deluxe Edition)".into());
    tf.insert_tag(tag);
    tf.save_to_path(&wav_path, WriteOptions::default()).unwrap();

    let search_hits = Arc::new(AtomicUsize::new(0));
    let search_counter = Arc::clone(&search_hits);
    let mock_lrc = axum::Router::new()
        .route(
            "/api/get",
            axum::routing::get(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    axum::Json(serde_json::json!({
                        "statusCode": 400,
                        "name": "ValidationError",
                        "message": "track mismatch"
                    })),
                )
            }),
        )
        .route(
            "/api/search",
            axum::routing::get(move |Query(params): Query<HashMap<String, String>>| {
                let c = Arc::clone(&search_counter);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    let track_q = params.get("track_name").map(String::as_str).unwrap_or("");
                    if track_q == "Nightmare" {
                        axum::Json(serde_json::json!([
                            {
                                "id": 777,
                                "trackName": "Nightmare",
                                "artistName": "Avenged Sevenfold",
                                "albumName": "Nightmare",
                                "duration": 1.0,
                                "instrumental": null,
                                "syncedLyrics": "[00:00.20]Nightmare\n[00:00.70]Now your nightmare comes to life",
                                "plainLyrics": "Nightmare\nNow your nightmare comes to life"
                            }
                        ]))
                    } else {
                        axum::Json(serde_json::json!([]))
                    }
                }
            }),
        );
    let lrc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let lrc_addr = lrc_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(lrc_listener, mock_lrc).await;
    });

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("on_demand_lrc.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.folders = vec![tmp.path().join("music")];
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;
    cfg.metadata.enable_lrclib_lyrics = true;
    cfg.metadata.enable_musicbrainz = false;
    cfg.metadata.lrclib_base_url = format!("http://{lrc_addr}");

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let scan = client.trigger_scan_wait().await.unwrap();
    assert_eq!(scan.added_tracks, 1);
    let tracks = client.list_tracks(50, 0).await.unwrap();
    assert_eq!(tracks.len(), 1);
    let tr = &tracks[0];

    assert!(client.get_track_enrichment(&tr.id).await.unwrap().is_none());

    let np1 = client.get_now_playing_metadata(&tr.id).await.unwrap();
    let lyr = np1
        .lyrics
        .expect("on-demand LRCLIB lookup must return synced lyrics on first play");
    assert!(lyr.synced);
    assert_eq!(lyr.source, "lrclib");
    assert_eq!(lyr.lines.len(), 2);
    assert_eq!(lyr.lines[1].text, "Now your nightmare comes to life");

    let hits_after_first = search_hits.load(Ordering::SeqCst);
    assert!(hits_after_first >= 2, "expected raw + cleaned search fallback");

    let np2 = client.get_now_playing_metadata(&tr.id).await.unwrap();
    assert!(np2.lyrics.is_some());
    assert_eq!(
        search_hits.load(Ordering::SeqCst),
        hits_after_first,
        "second Now Playing fetch must hit SQLite cache"
    );

    running.shutdown();
}

#[tokio::test]
async fn test_cached_avif_cover_transcodes_on_serve_e2e() {
    const TINY_AVIF: &[u8] = &[
        0x00, 0x00, 0x00, 0x20, 0x66, 0x74, 0x79, 0x70, 0x61, 0x76, 0x69, 0x66, 0x00, 0x00, 0x00,
        0x00, 0x61, 0x76, 0x69, 0x66, 0x6D, 0x69, 0x66, 0x31, 0x6D, 0x69, 0x61, 0x66, 0x4D, 0x41,
        0x31, 0x41, 0x00, 0x00, 0x00, 0xEB, 0x6D, 0x65, 0x74, 0x61, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x21, 0x68, 0x64, 0x6C, 0x72, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x70, 0x69, 0x63, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x0E, 0x70, 0x69, 0x74, 0x6D, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x00, 0x1E, 0x69, 0x6C, 0x6F, 0x63, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00,
        0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x13, 0x00, 0x00, 0x00,
        0x4A, 0x00, 0x00, 0x00, 0x28, 0x69, 0x69, 0x6E, 0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01,
        0x00, 0x00, 0x00, 0x1A, 0x69, 0x6E, 0x66, 0x65, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
        0x00, 0x61, 0x76, 0x30, 0x31, 0x43, 0x6F, 0x6C, 0x6F, 0x72, 0x00, 0x00, 0x00, 0x00, 0x6A,
        0x69, 0x70, 0x72, 0x70, 0x00, 0x00, 0x00, 0x4B, 0x69, 0x70, 0x63, 0x6F, 0x00, 0x00, 0x00,
        0x14, 0x69, 0x73, 0x70, 0x65, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00,
        0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x70, 0x69, 0x78, 0x69, 0x00, 0x00, 0x00, 0x00, 0x03,
        0x08, 0x08, 0x08, 0x00, 0x00, 0x00, 0x0C, 0x61, 0x76, 0x31, 0x43, 0x81, 0x20, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x13, 0x63, 0x6F, 0x6C, 0x72, 0x6E, 0x63, 0x6C, 0x78, 0x00, 0x01, 0x00,
        0x02, 0x00, 0x06, 0x80, 0x00, 0x00, 0x00, 0x17, 0x69, 0x70, 0x6D, 0x61, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x04, 0x01, 0x02, 0x83, 0x04, 0x00, 0x00, 0x00,
        0x52, 0x6D, 0x64, 0x61, 0x74, 0x12, 0x00, 0x0A, 0x08, 0x38, 0x0C, 0xFF, 0xDA, 0x40, 0x40,
        0x81, 0xA4, 0x32, 0x3C, 0x17, 0x82, 0x63, 0x04, 0xC2, 0x49, 0x24, 0x93, 0x20, 0x80, 0x00,
        0xC9, 0x63, 0xF0, 0x19, 0x92, 0x4F, 0xEF, 0x7A, 0x8B, 0x93, 0x00, 0x3F, 0x8B, 0x43, 0xF3,
        0x10, 0x3B, 0xB1, 0xD2, 0x70, 0x66, 0x37, 0xD3, 0xE0, 0x2E, 0x9F, 0x49, 0x14, 0x2F, 0xED,
        0x39, 0x9C, 0xAF, 0xC7, 0xC4, 0x7F, 0xC8, 0x6F, 0x83, 0xDD, 0xC1, 0x64, 0x99, 0x79, 0xA0,
        0xA1, 0xC5, 0xD5, 0x58,
    ];

    let tmp = tempfile::tempdir().unwrap();
    let art_dir = tmp.path().join("artwork");
    std::fs::create_dir_all(&art_dir).unwrap();

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("avif_e2e.db");
    cfg.server.artwork_cache_dir = art_dir.clone();
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();

    // Seed a pre-existing cached AVIF file stored with a .jpg path, matching legacy cache entries.
    let legacy_path = art_dir.join("legacy_avif.jpg");
    std::fs::write(&legacy_path, TINY_AVIF).unwrap();
    running
        .state
        .db
        .upsert_artwork(
            "legacy_avif",
            "image/jpeg",
            &legacy_path.to_string_lossy(),
        )
        .await
        .unwrap();

    let client = ResonanceClient::new(&running.local_api_url);
    let (mime, bytes) = client.fetch_artwork_bytes("legacy_avif").await.unwrap();
    assert_eq!(mime, "image/jpeg");
    assert_eq!(resonance_library::detect_image_mime(&bytes), Some("image/jpeg"));
    let img = image::load_from_memory(&bytes).unwrap();
    assert_eq!((img.width(), img.height()), (16, 16));

    // Cached file on disk must now be JPEG so future requests skip transcoding.
    let persisted = std::fs::read(&legacy_path).unwrap();
    assert_eq!(
        resonance_library::detect_image_mime(&persisted),
        Some("image/jpeg")
    );

    running.shutdown();
}

#[tokio::test]
async fn test_remove_local_folder_prunes_tracks_and_respects_overlapping_folders_e2e() {
    let tmp = tempfile::tempdir().unwrap();
    let root_dir = tmp.path().join("music");
    let jazz_dir = root_dir.join("jazz");
    let rock_dir = root_dir.join("rock");
    std::fs::create_dir_all(&jazz_dir).unwrap();
    std::fs::create_dir_all(&rock_dir).unwrap();

    write_test_wav(&jazz_dir.join("01_jazz_keep.wav"), 44_100, 16, 4_410);
    write_test_wav(&rock_dir.join("02_rock_drop.wav"), 44_100, 16, 4_410);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("local_rm_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("art");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let root_str = root_dir.to_string_lossy().to_string();
    let jazz_str = jazz_dir.to_string_lossy().to_string();

    client.add_folder_wait(&root_str).await.unwrap();
    client.add_folder_wait(&jazz_str).await.unwrap();
    assert_eq!(client.list_tracks(100, 0).await.unwrap().len(), 2);

    // Removing the parent folder immediately prunes /music/rock while keeping /music/jazz
    let remaining = client.remove_folder(&root_str).await.unwrap();
    assert_eq!(remaining, vec![jazz_str.clone()]);
    let tracks_after_parent = client.list_tracks(100, 0).await.unwrap();
    assert_eq!(tracks_after_parent.len(), 1);
    assert!(tracks_after_parent[0].file_path.ends_with("01_jazz_keep.wav"));

    // Removing the last remaining folder immediately empties the library
    let remaining = client.remove_folder(&jazz_str).await.unwrap();
    assert!(remaining.is_empty());
    assert!(client.list_tracks(100, 0).await.unwrap().is_empty());

    running.shutdown();
}

#[tokio::test]
async fn test_api_security_auth_origin_and_stream_passthrough() {
    let tmp = tempfile::tempdir().unwrap();
    let music_dir = tmp.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    write_test_wav(&music_dir.join("01_sec.wav"), 44_100, 16, 4_410);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.auth_token = Some("top-secret-token-123".into());
    cfg.server.database_path = tmp.path().join("sec_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("art");
    cfg.plugins.plugins_dir = tmp.path().join("plugins");
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.metadata.enrich_on_import = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let http = reqwest::Client::new();

    // Health remains accessible without auth token
    let health = http
        .get(format!("{}/api/v1/health", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), reqwest::StatusCode::OK);

    // Unauthenticated API calls are rejected with 401
    let unauth = http
        .get(format!("{}/api/v1/stats", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Wrong bearer token is rejected with 401
    let wrong = http
        .get(format!("{}/api/v1/stats", running.local_api_url))
        .bearer_auth("wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Cross-origin browser request is blocked with 403 even with valid token
    let cross_origin = http
        .get(format!("{}/api/v1/stats", running.local_api_url))
        .bearer_auth("top-secret-token-123")
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // Non-UTF-8 Origin header is rejected with 403 forbidden_origin
    let non_utf8_origin = http
        .get(format!("{}/api/v1/stats", running.local_api_url))
        .bearer_auth("top-secret-token-123")
        .header(
            reqwest::header::ORIGIN,
            reqwest::header::HeaderValue::from_bytes(b"http://127.0.0.1/\xff").unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(non_utf8_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // Cross-port Origin against a non-loopback Host and loopback Origin against a LAN Host are both blocked
    let cross_port_lan = http
        .get(format!("{}/api/v1/stats", running.local_api_url))
        .bearer_auth("top-secret-token-123")
        .header("Host", "resonance.lan:8765")
        .header("Origin", "http://resonance.lan:9999")
        .send()
        .await
        .unwrap();
    assert_eq!(cross_port_lan.status(), reqwest::StatusCode::FORBIDDEN);

    let loopback_origin_to_lan_host = http
        .get(format!("{}/api/v1/stats", running.local_api_url))
        .bearer_auth("top-secret-token-123")
        .header("Host", "192.168.1.50:8765")
        .header("Origin", "http://localhost:3000")
        .send()
        .await
        .unwrap();
    assert_eq!(
        loopback_origin_to_lan_host.status(),
        reqwest::StatusCode::FORBIDDEN
    );

    // Portless IPv6 Host [::1] must not match a cross-port Origin on a non-default port
    let ipv6_cross_port = http
        .get(format!("{}/api/v1/stats", running.local_api_url))
        .bearer_auth("top-secret-token-123")
        .header("Host", "[::1]")
        .header("Origin", "http://192.168.1.50:8765")
        .send()
        .await
        .unwrap();
    assert_eq!(ipv6_cross_port.status(), reqwest::StatusCode::FORBIDDEN);

    // WebSocket /api/v1/events enforces bearer auth (401), allows Bearer header or ?token=, and rejects cross-origin (403)
    {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let ws_base = running.local_api_url.replacen("http://", "ws://", 1);

        let no_token_err = tokio_tungstenite::connect_async(format!("{ws_base}/api/v1/events"))
            .await
            .expect_err("WS without token must be rejected");
        assert!(
            no_token_err.to_string().contains("401"),
            "expected HTTP 401 for unauthenticated WS, got: {no_token_err}"
        );

        let wrong_token_err =
            tokio_tungstenite::connect_async(format!("{ws_base}/api/v1/events?token=wrong"))
                .await
                .expect_err("WS with wrong query token must be rejected");
        assert!(
            wrong_token_err.to_string().contains("401"),
            "expected HTTP 401 for wrong WS token, got: {wrong_token_err}"
        );

        let mut evil_ws_req = format!("{ws_base}/api/v1/events?token=top-secret-token-123")
            .into_client_request()
            .unwrap();
        evil_ws_req
            .headers_mut()
            .insert("Origin", "https://evil.example".parse().unwrap());
        let evil_ws_err = tokio_tungstenite::connect_async(evil_ws_req)
            .await
            .expect_err("cross-origin WS must be rejected");
        assert!(
            evil_ws_err.to_string().contains("403"),
            "expected HTTP 403 for cross-origin WS, got: {evil_ws_err}"
        );

        let (mut ws_query, ws_query_resp) = tokio_tungstenite::connect_async(format!(
            "{ws_base}/api/v1/events?token=top-secret-token-123"
        ))
        .await
        .expect("WS with ?token= must upgrade");
        assert_eq!(ws_query_resp.status(), reqwest::StatusCode::SWITCHING_PROTOCOLS);
        let _ = ws_query.close(None).await;

        let mut hdr_ws_req = format!("{ws_base}/api/v1/events")
            .into_client_request()
            .unwrap();
        hdr_ws_req.headers_mut().insert(
            "Authorization",
            "Bearer top-secret-token-123".parse().unwrap(),
        );
        let (mut ws_hdr, ws_hdr_resp) = tokio_tungstenite::connect_async(hdr_ws_req)
            .await
            .expect("WS with Authorization: Bearer must upgrade");
        assert_eq!(ws_hdr_resp.status(), reqwest::StatusCode::SWITCHING_PROTOCOLS);
        let _ = ws_hdr.close(None).await;
    }

    // Authenticated ResonanceClient succeeds and can scan & stream
    let authed = ResonanceClient::with_auth_token(
        &running.local_api_url,
        Some("top-secret-token-123".into()),
    );
    authed
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();
    let tracks = authed.list_tracks(10, 0).await.unwrap();
    assert_eq!(tracks.len(), 1);

    // /stream/* stays accessible without auth token so LAN renderers can pull audio
    let stream_resp = http
        .get(authed.raw_stream_url(&tracks[0]))
        .send()
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), reqwest::StatusCode::OK);
    let full_bytes = stream_resp.bytes().await.unwrap();
    assert!(full_bytes.len() > 100);

    // Suffix byte range (bytes=-100) returns exact trailing 100 bytes with valid Content-Range
    let suffix_resp = http
        .get(authed.raw_stream_url(&tracks[0]))
        .header("Range", "bytes=-100")
        .send()
        .await
        .unwrap();
    assert_eq!(suffix_resp.status(), reqwest::StatusCode::PARTIAL_CONTENT);
    let expected_range = format!(
        "bytes {}-{}/{}",
        full_bytes.len() - 100,
        full_bytes.len() - 1,
        full_bytes.len()
    );
    assert_eq!(
        suffix_resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(expected_range.as_str())
    );
    let suffix_bytes = suffix_resp.bytes().await.unwrap();
    assert_eq!(suffix_bytes.as_ref(), &full_bytes[full_bytes.len() - 100..]);

    // Unsatisfiable Range headers return 416 Range Not Satisfiable with Content-Range: bytes */<total>
    for bad_range in ["bytes=9999999-", "bytes=50-10"] {
        let r416 = http
            .get(authed.raw_stream_url(&tracks[0]))
            .header("Range", bad_range)
            .send()
            .await
            .unwrap();
        assert_eq!(
            r416.status(),
            reqwest::StatusCode::RANGE_NOT_SATISFIABLE,
            "expected 416 for Range: {bad_range}"
        );
        assert_eq!(
            r416.headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok()),
            Some(format!("bytes */{}", full_bytes.len()).as_str())
        );
    }

    // Artwork endpoint sets X-Content-Type-Options: nosniff and enforces the raster image MIME allowlist
    let png_path = tmp.path().join("art").join("test-cover.png");
    std::fs::create_dir_all(png_path.parent().unwrap()).unwrap();
    std::fs::write(&png_path, b"\x89PNG\r\n\x1a\n").unwrap();
    running
        .state
        .db
        .upsert_artwork(
            "art-nosniff-png",
            "text/html",
            &png_path.to_string_lossy(),
        )
        .await
        .unwrap();
    let art_png_resp = http
        .get(format!("{}/api/v1/artwork/art-nosniff-png", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(art_png_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        art_png_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        art_png_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );

    // /api/v1/artwork/{id}/palette must enforce Bearer auth and CORS (unlike raw /artwork/{id})
    let pal_unauth = http
        .get(format!(
            "{}/api/v1/artwork/art-nosniff-png/palette",
            running.local_api_url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(pal_unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
    let pal_evil = http
        .get(format!(
            "{}/api/v1/artwork/art-nosniff-png/palette",
            running.local_api_url
        ))
        .bearer_auth("top-secret-token-123")
        .header("Origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(pal_evil.status(), reqwest::StatusCode::FORBIDDEN);

    let html_path = tmp.path().join("art").join("test-html.bin");
    std::fs::write(&html_path, b"<html><script>alert(1)</script></html>").unwrap();
    running
        .state
        .db
        .upsert_artwork(
            "art-nosniff-html",
            "text/html",
            &html_path.to_string_lossy(),
        )
        .await
        .unwrap();
    let art_html_resp = http
        .get(format!("{}/api/v1/artwork/art-nosniff-html", running.local_api_url))
        .send()
        .await
        .unwrap();
    assert_eq!(art_html_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        art_html_resp
            .headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        art_html_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );

    // Non-.rplugin file_path install is rejected
    let bad_install = authed.install_plugin_path("/etc/passwd", false).await;
    assert!(bad_install.is_err());

    // Metadata provider metadata-IP SSRF URL is rejected
    let mut bad_meta = authed.get_metadata_config().await.unwrap();
    bad_meta.lrclib_base_url = "http://169.254.169.254/latest".into();
    assert!(authed.update_metadata_config(&bad_meta).await.is_err());

    running.shutdown();
}

#[tokio::test]
async fn test_websocket_events_lag_notification_and_ping_pong_keepalive() {
    use futures_util::{SinkExt, StreamExt};
    use resonance_core::ServerEvent;
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message as WsMsg;

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("ws_keepalive.db");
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

    let running = resonance_server::start_server(cfg).await.unwrap();
    {
        let mut ka = running.state.ws_keepalive.write().await;
        ka.ping_interval = Duration::from_millis(60);
        ka.pong_timeout = Duration::from_millis(180);
    }

    let ws_url = format!(
        "{}/api/v1/events",
        running.local_api_url.replacen("http://", "ws://", 1)
    );

    // Client-initiated Ping -> matching Pong, server-initiated Ping -> keepalive, and lag notification
    let (ws_stream, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    // Verify client-initiated Ping echoes exact payload as Pong
    ws_tx
        .send(WsMsg::Ping(b"client-hello".to_vec().into()))
        .await
        .unwrap();
    let mut got_client_pong = false;
    let mut got_server_ping = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && (!got_client_pong || !got_server_ping) {
        let frame = tokio::time::timeout(Duration::from_millis(500), ws_rx.next())
            .await
            .expect("timed out waiting for WS Ping/Pong")
            .expect("WS stream closed unexpectedly")
            .unwrap();
        match frame {
            WsMsg::Pong(payload) if payload.as_ref() == b"client-hello" => {
                got_client_pong = true;
            }
            WsMsg::Ping(payload) => {
                assert_eq!(payload.as_ref(), b"resonance-ping");
                got_server_ping = true;
                ws_tx.send(WsMsg::Pong(payload)).await.unwrap();
            }
            _ => {}
        }
    }
    assert!(got_client_pong, "server must answer client Ping with matching Pong");
    assert!(got_server_ping, "server must emit periodic keepalive Ping frames");

    // Synchronously overflow the 512-slot broadcast buffer while this subscriber is already registered
    for i in 0..1024u64 {
        let _ = running.state.events.send(ServerEvent::DeviceLost {
            device_id: format!("burst-dev-{i}"),
        });
    }

    let mut lagged_skipped: Option<u64> = None;
    let lag_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < lag_deadline {
        let frame = tokio::time::timeout(Duration::from_millis(500), ws_rx.next())
            .await
            .expect("timed out waiting for events_lagged")
            .expect("WS closed before events_lagged")
            .unwrap();
        match frame {
            WsMsg::Ping(payload) => {
                ws_tx.send(WsMsg::Pong(payload)).await.unwrap();
            }
            WsMsg::Text(txt) => {
                if let Ok(ServerEvent::EventsLagged { skipped }) =
                    serde_json::from_str::<ServerEvent>(&txt)
                {
                    lagged_skipped = Some(skipped);
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(
        lagged_skipped.is_some_and(|n| n >= 500),
        "slow WS client must receive events_lagged with skipped count, got {lagged_skipped:?}"
    );
    drop(ws_tx);
    drop(ws_rx);

    // Unresponsive raw TCP WebSocket client (simulating a dropped/frozen peer that never
    // sends Pong frames) is disconnected by the server after pong_timeout.
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let mut raw = tokio::net::TcpStream::connect(running.bound_addr)
            .await
            .unwrap();
        let req = format!(
            "GET /api/v1/events HTTP/1.1\r\n\
             Host: {}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n",
            running.bound_addr
        );
        raw.write_all(req.as_bytes()).await.unwrap();

        let mut buf = Vec::new();
        let mut tmp_buf = [0u8; 512];
        let mut closed_by_server = false;
        let dead_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < dead_deadline {
            match tokio::time::timeout(Duration::from_millis(400), raw.read(&mut tmp_buf)).await {
                Ok(Ok(0)) => {
                    closed_by_server = true;
                    break;
                }
                Ok(Ok(n)) => {
                    buf.extend_from_slice(&tmp_buf[..n]);
                }
                Ok(Err(_)) => {
                    closed_by_server = true;
                    break;
                }
                Err(_) => break,
            }
        }
        assert!(
            buf.windows(b"101 Switching Protocols".len())
                .any(|w| w == b"101 Switching Protocols"),
            "raw WebSocket handshake must succeed"
        );
        assert!(
            buf.windows(b"resonance-ping".len())
                .any(|w| w == b"resonance-ping"),
            "unresponsive raw peer should have received server Ping frame"
        );
        assert!(
            closed_by_server,
            "server must close unresponsive WS connection after pong_timeout"
        );
    }

    // Official ResonanceClient::spawn_event_listener replies to Pings and survives > pong_timeout
    let client = ResonanceClient::new(&running.local_api_url);
    let mut sdk_rx = client.spawn_event_listener();
    // Wait past multiple ping_interval + pong_timeout cycles
    tokio::time::sleep(Duration::from_millis(320)).await;
    let _ = running.state.events.send(ServerEvent::DeviceLost {
        device_id: "alive-after-keepalive".into(),
    });
    let mut saw_live = false;
    let sdk_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < sdk_deadline {
        if let Ok(Some(ServerEvent::DeviceLost { device_id })) =
            tokio::time::timeout(Duration::from_millis(400), sdk_rx.recv()).await
            && device_id == "alive-after-keepalive"
        {
            saw_live = true;
            break;
        }
    }
    assert!(
        saw_live,
        "ResonanceClient event listener must answer server Pings and remain alive"
    );

    running.shutdown();
}

#[tokio::test]
async fn test_paginated_collection_endpoints_and_error_codes_end_to_end() {
    use resonance_core::{
        AudioCodec, BitPerfectPolicy, CreatePlaylistRequest, DeviceCapabilities, DeviceStatus,
        DiscoveredDevice, FocusFilter, PaginatedResponse, PlaybackStatus, RendererKind,
        ResonanceError, SignalPath, ZoneKind,
    };
    use resonance_protocol::{PlayableStream, Renderer, RendererTransportSnapshot};
    use std::collections::HashSet;
    use std::sync::Arc;

    struct StubRenderer {
        id: String,
        name: String,
    }

    #[async_trait::async_trait]
    impl Renderer for StubRenderer {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            &self.name
        }
        fn kind(&self) -> RendererKind {
            RendererKind::ResonanceBridge
        }
        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities::default()
        }
        async fn load_and_play(
            &self,
            _stream: &PlayableStream,
            _policy: &BitPerfectPolicy,
        ) -> resonance_core::Result<SignalPath> {
            Err(ResonanceError::BitPerfectBlocked(
                "stub renderer rejects playback".into(),
            ))
        }
        async fn pause(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn resume(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn stop(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn seek(&self, _position_ms: u64) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn set_volume(&self, _volume: u8) -> resonance_core::Result<()> {
            Err(ResonanceError::BitPerfectBlocked("fixed output".into()))
        }
        async fn set_mute(&self, _muted: bool) -> resonance_core::Result<()> {
            Err(ResonanceError::BitPerfectBlocked("fixed output".into()))
        }
        async fn poll_state(&self) -> resonance_core::Result<RendererTransportSnapshot> {
            Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Stopped,
                position_ms: 0,
                duration_ms: 0,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            })
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("pagination_e2e.db");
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

    let running = resonance_server::start_server(cfg).await.unwrap();
    let http = reqwest::Client::new();
    let client = ResonanceClient::new(&running.local_api_url);

    // Seed 5 artists, 5 albums (3 Jazz 24-bit/96k, 2 Rock 16-bit/44.1k), and 7 tracks
    let mut track_ids = Vec::new();
    for i in 0..5usize {
        let is_jazz = i < 3;
        let (tid, _) = running
            .state
            .db
            .upsert_track(&resonance_db::UpsertTrackInput {
                title: format!("Track {i:02}"),
                album_title: Some(format!("Album {i:02}")),
                artist_name: Some(format!("Artist {i:02}")),
                album_artist_name: Some(format!("Artist {i:02}")),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 200_000,
                composer: None,
                genre: Some(if is_jazz { "Jazz" } else { "Rock" }.into()),
                year: Some(2020 + i as i32),
                label: None,
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: if is_jazz { 96_000 } else { 44_100 },
                bit_depth: if is_jazz { 24 } else { 16 },
                channels: 2,
                file_path: format!("/music/alb_{i:02}_tr1.flac"),
                file_size_bytes: 10_000_000,
                file_modified_at: 1_700_000_000 + i as i64,
                content_hash: None,
                artwork_id: None,
            })
            .await
            .unwrap();
        track_ids.push(tid);
    }
    for extra in 0..2usize {
        let (tid, _) = running
            .state
            .db
            .upsert_track(&resonance_db::UpsertTrackInput {
                title: format!("Bonus Track {extra:02}"),
                album_title: Some("Album 00".into()),
                artist_name: Some("Artist 00".into()),
                album_artist_name: Some("Artist 00".into()),
                track_number: Some(2 + extra as u32),
                disc_number: Some(1),
                duration_ms: 180_000,
                composer: None,
                genre: Some("Jazz".into()),
                year: Some(2020),
                label: None,
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: 96_000,
                bit_depth: 24,
                channels: 2,
                file_path: format!("/music/alb_00_bonus_{extra:02}.flac"),
                file_size_bytes: 9_000_000,
                file_modified_at: 1_700_000_100 + extra as i64,
                content_hash: None,
                artwork_id: None,
            })
            .await
            .unwrap();
        track_ids.push(tid);
    }

    // Seed 4 playlists
    for (i, track_id) in track_ids.iter().enumerate().take(4) {
        client
            .create_playlist(CreatePlaylistRequest {
                name: format!("Playlist {i:02}"),
                description: None,
                track_ids: vec![track_id.clone()],
            })
            .await
            .unwrap();
    }

    // Register 3 mock devices / zones
    for i in 0..3usize {
        let id = format!("stub:dac-{i:02}");
        let name = format!("Stub DAC {i:02}");
        let dev = DiscoveredDevice {
            id: id.clone(),
            name: name.clone(),
            manufacturer: Some("Resonance Test".into()),
            model: Some("RefDAC".into()),
            renderer_kind: RendererKind::ResonanceBridge,
            address: "127.0.0.1".into(),
            capabilities: DeviceCapabilities::default(),
            status: DeviceStatus::Online,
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
            .register_custom_device_and_zone(
                dev,
                Arc::new(StubRenderer { id, name }),
                ZoneKind::SingleRenderer,
            )
            .await;
    }

    // Helper to walk every page of a paginated endpoint via raw HTTP and verify X-Total-Count,
    // envelope invariants, and non-overlapping complete ID coverage.
    async fn verify_raw_pagination(
        http: &reqwest::Client,
        base_url: &str,
        path: &str,
        extra_query: &str,
        page_size: i64,
        expected_total: u64,
    ) {
        let mut collected = HashSet::new();
        let mut offset = 0i64;
        loop {
            let sep = if extra_query.is_empty() { "" } else { "&" };
            let url = format!("{base_url}{path}?limit={page_size}&offset={offset}{sep}{extra_query}");
            let resp = http.get(&url).send().await.unwrap();
            assert_eq!(resp.status(), reqwest::StatusCode::OK, "GET {url} failed");
            assert_eq!(
                resp.headers()
                    .get("x-total-count")
                    .and_then(|v| v.to_str().ok()),
                Some(expected_total.to_string().as_str()),
                "GET {url} X-Total-Count header mismatch"
            );
            let page: PaginatedResponse<serde_json::Value> = resp.json().await.unwrap();
            assert_eq!(page.total, expected_total);
            assert_eq!(page.limit, page_size);
            assert_eq!(page.offset, offset);
            for item in &page.items {
                let id = item["id"].as_str().unwrap().to_string();
                assert!(
                    collected.insert(id.clone()),
                    "duplicate id `{id}` across pages on {path}"
                );
            }
            if !page.has_more {
                break;
            }
            offset += page_size;
        }
        assert_eq!(
            collected.len() as u64,
            expected_total,
            "incomplete pagination sweep on {path}"
        );

        // Past-end offset yields empty items + has_more=false + unchanged total
        let sep = if extra_query.is_empty() { "" } else { "&" };
        let beyond: PaginatedResponse<serde_json::Value> = http
            .get(format!("{base_url}{path}?limit={page_size}&offset=500{sep}{extra_query}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(beyond.items.is_empty());
        assert_eq!(beyond.total, expected_total);
        assert!(!beyond.has_more);
    }

    // Walk all 6 paginated endpoints + Focus/Genre filtered albums
    verify_raw_pagination(&http, &running.local_api_url, "/api/v1/albums", "", 2, 5).await;
    verify_raw_pagination(
        &http,
        &running.local_api_url,
        "/api/v1/albums",
        "genre=Jazz&min_bit_depth=24",
        2,
        3,
    )
    .await;
    verify_raw_pagination(&http, &running.local_api_url, "/api/v1/artists", "", 2, 5).await;
    verify_raw_pagination(&http, &running.local_api_url, "/api/v1/tracks", "", 3, 7).await;
    verify_raw_pagination(&http, &running.local_api_url, "/api/v1/playlists", "", 2, 4).await;
    verify_raw_pagination(&http, &running.local_api_url, "/api/v1/zones", "", 2, 3).await;
    verify_raw_pagination(&http, &running.local_api_url, "/api/v1/devices", "", 2, 3).await;

    // Boundary clamping: limit=0 clamps to 1, negative offset clamps to 0
    let clamped: PaginatedResponse<serde_json::Value> = http
        .get(format!("{}/api/v1/tracks?limit=0&offset=-10", running.local_api_url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clamped.limit, 1);
    assert_eq!(clamped.offset, 0);
    assert_eq!(clamped.items.len(), 1);
    assert_eq!(clamped.total, 7);
    assert!(clamped.has_more);

    // Verify ResonanceClient::list_*_page SDK methods match
    let jazz_filter = FocusFilter {
        genre: Some("Jazz".into()),
        ..Default::default()
    };
    let alb_p1 = client.list_albums_page(Some(&jazz_filter), 2, 0).await.unwrap();
    assert_eq!((alb_p1.items.len(), alb_p1.total, alb_p1.has_more), (2, 3, true));
    let alb_p2 = client.list_albums_page(Some(&jazz_filter), 2, 2).await.unwrap();
    assert_eq!((alb_p2.items.len(), alb_p2.total, alb_p2.has_more), (1, 3, false));

    let ar_p1 = client.list_artists_page(3, 0).await.unwrap();
    assert_eq!((ar_p1.items.len(), ar_p1.total, ar_p1.has_more), (3, 5, true));
    let tr_p2 = client.list_tracks_page(4, 4).await.unwrap();
    assert_eq!((tr_p2.items.len(), tr_p2.total, tr_p2.has_more), (3, 7, false));
    let pl_p1 = client.list_playlists_page(2, 0).await.unwrap();
    assert_eq!((pl_p1.items.len(), pl_p1.total, pl_p1.has_more), (2, 4, true));
    let z_p1 = client.list_zones_page(2, 0).await.unwrap();
    assert_eq!((z_p1.items.len(), z_p1.total, z_p1.has_more), (2, 3, true));
    let d_p2 = client.list_devices_page(2, 2).await.unwrap();
    assert_eq!((d_p2.items.len(), d_p2.total, d_p2.has_more), (1, 3, false));

    // Verify machine-readable ErrorResponse { code, error } & ResonanceClient typed error decoding
    let err_cases = [
        ("/api/v1/tracks/missing-id", 404u16, "track_not_found"),
        ("/api/v1/albums/missing-id", 404u16, "album_not_found"),
        ("/api/v1/artists/missing-id", 404u16, "artist_not_found"),
        ("/api/v1/playlists/missing-id", 404u16, "playlist_not_found"),
    ];
    for (path, expected_status, expected_code) in err_cases {
        let resp = http
            .get(format!("{}{path}", running.local_api_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), expected_status);
        let body: resonance_core::ErrorResponse = resp.json().await.unwrap();
        assert_eq!(body.code, expected_code);
        assert!(!body.error.is_empty());
    }

    assert!(matches!(
        client.get_album("missing-id").await,
        Err(ResonanceError::AlbumNotFound(_))
    ));
    assert!(matches!(
        client.get_artist("missing-id").await,
        Err(ResonanceError::ArtistNotFound(_))
    ));
    assert!(matches!(
        client.get_playlist("missing-id").await,
        Err(ResonanceError::PlaylistNotFound(_))
    ));

    // 422 bit_perfect_blocked on fixed-volume stub zone
    let vol_resp = http
        .post(format!("{}/api/v1/zones/stub:dac-00/volume", running.local_api_url))
        .json(&serde_json::json!({ "volume": 50 }))
        .send()
        .await
        .unwrap();
    assert_eq!(vol_resp.status(), reqwest::StatusCode::UNPROCESSABLE_ENTITY);
    let vol_err: resonance_core::ErrorResponse = vol_resp.json().await.unwrap();
    assert_eq!(vol_err.code, "bit_perfect_blocked");
    assert!(matches!(
        client.set_volume("stub:dac-00", 50).await,
        Err(ResonanceError::BitPerfectBlocked(_))
    ));

    running.shutdown();
}

#[tokio::test]
async fn test_add_folder_background_and_health_lan_api_flag_e2e() {
    let dir = tempfile::tempdir().unwrap();
    let music_dir = dir.path().join("music");
    std::fs::create_dir_all(&music_dir).unwrap();
    write_test_wav(&music_dir.join("01_Track_A.wav"), 44_100, 16, 4096);
    write_test_wav(&music_dir.join("02_Track_B.wav"), 96_000, 24, 4096);

    // Default config: LAN API disabled
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = dir.path().join("bg1.db");
    cfg.server.artwork_cache_dir = dir.path().join("art1");
    cfg.server.mounts_dir = dir.path().join("mounts1");
    cfg.plugins.plugins_dir = dir.path().join("plugins1");
    cfg.library.folders.clear();
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;
    cfg.metadata.enrich_on_import = false;
    cfg.discover.enable_audio_analysis = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let client = ResonanceClient::new(&running.local_api_url);

    let health = client.health().await.unwrap();
    assert_eq!(health["status"].as_str(), Some("ok"));
    assert_eq!(health["lan_api_enabled"].as_bool(), Some(false));

    // Default add_folder runs in the background and returns immediately.
    let _ = client
        .add_folder(&music_dir.to_string_lossy())
        .await
        .unwrap();

    let folders = client.list_folders().await.unwrap();
    assert_eq!(folders, vec![music_dir.to_string_lossy().to_string()]);

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut final_status = client.get_scan_status().await.unwrap();
    while final_status.scanning || final_status.last_report.is_none() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "background scan did not finish in time: {final_status:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        final_status = client.get_scan_status().await.unwrap();
    }
    let last = final_status.last_report.expect("completed scan report");
    assert_eq!(last.scanned_files, 2);
    assert_eq!(last.added_tracks, 2);

    // Default trigger_scan also runs in the background and indexes newly added files.
    write_test_wav(&music_dir.join("03_Track_C.wav"), 48_000, 24, 4096);
    let _ = client.trigger_scan().await.unwrap();
    let deadline2 = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        let st = client.get_scan_status().await.unwrap();
        if !st.scanning
            && st
                .last_report
                .as_ref()
                .is_some_and(|r| r.scanned_files == 3)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline2,
            "background trigger_scan did not finish in time: {st:?}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    let stats = client.library_stats().await.unwrap();
    assert_eq!(stats.total_tracks, 3);
    running.shutdown();

    // Verify health reports lan_api_enabled = true when configured.
    let mut cfg_lan = ResonanceConfig::default();
    cfg_lan.server.bind_address = "127.0.0.1".into();
    cfg_lan.server.port = 0;
    cfg_lan.server.enable_lan_api = true;
    cfg_lan.server.database_path = dir.path().join("bg2.db");
    cfg_lan.server.artwork_cache_dir = dir.path().join("art2");
    cfg_lan.server.mounts_dir = dir.path().join("mounts2");
    cfg_lan.plugins.plugins_dir = dir.path().join("plugins2");
    cfg_lan.library.folders.clear();
    cfg_lan.library.watch_folders = false;
    cfg_lan.library.scan_on_startup = false;
    cfg_lan.protocols.enable_local_audio = false;
    cfg_lan.protocols.enable_upnp = false;
    cfg_lan.protocols.enable_openhome = false;
    cfg_lan.protocols.enable_slimproto = false;
    cfg_lan.protocols.enable_mpd = false;
    cfg_lan.protocols.enable_resonance_bridge = false;
    cfg_lan.metadata.enrich_on_import = false;
    cfg_lan.discover.enable_audio_analysis = false;

    let running_lan = resonance_server::start_server(cfg_lan).await.unwrap();
    let client_lan = ResonanceClient::new(&running_lan.local_api_url);
    let health_lan = client_lan.health().await.unwrap();
    assert_eq!(health_lan["lan_api_enabled"].as_bool(), Some(true));
    running_lan.shutdown();
}

#[tokio::test]
async fn test_http_transport_previous_restart_next_wrap_and_seek_e2e() {
    use resonance_core::{
        AudioFormatSpec, BitPerfectPolicy, BitPerfectVerdict, DeviceCapabilities, DeviceStatus,
        DiscoveredDevice, PlaybackStatus, RendererKind, SignalPath, ZoneKind,
    };
    use resonance_protocol::{PlayableStream, Renderer, RendererTransportSnapshot};
    use std::sync::{Arc, Mutex};

    struct TransportE2eRenderer {
        id: String,
        loads: Mutex<Vec<String>>,
        seeks: Mutex<Vec<u64>>,
    }

    #[async_trait::async_trait]
    impl Renderer for TransportE2eRenderer {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            "E2E OpenHome Streamer"
        }
        fn kind(&self) -> RendererKind {
            RendererKind::OpenHome
        }
        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities::default()
        }
        async fn load_and_play(
            &self,
            stream: &PlayableStream,
            _policy: &BitPerfectPolicy,
        ) -> resonance_core::Result<SignalPath> {
            self.loads.lock().unwrap().push(stream.track.id.clone());
            let spec = AudioFormatSpec {
                codec: stream.track.codec,
                sample_rate: stream.track.sample_rate,
                bit_depth: stream.track.bit_depth,
                channels: stream.track.channels,
            };
            Ok(SignalPath {
                verdict: BitPerfectVerdict::VerifiedBitPerfect,
                source_format: spec.clone(),
                output_format: spec,
                exclusive_mode: false,
                software_volume_bypassed: true,
                hardware_clock_rate_hz: stream.track.sample_rate,
                stages: Vec::new(),
                dsp_telemetry: None,
            })
        }
        async fn pause(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn resume(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn stop(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn seek(&self, position_ms: u64) -> resonance_core::Result<()> {
            self.seeks.lock().unwrap().push(position_ms);
            Ok(())
        }
        async fn set_volume(&self, _volume: u8) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn set_mute(&self, _muted: bool) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn poll_state(&self) -> resonance_core::Result<RendererTransportSnapshot> {
            Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 6_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            })
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let music_dir = dir.path().join("album");
    std::fs::create_dir_all(&music_dir).unwrap();
    // 6-second 44.1 kHz / 16-bit WAV tracks so seeking past the 3s restart threshold is valid.
    write_test_wav(&music_dir.join("01_First.wav"), 44_100, 16, 44_100 * 6);
    write_test_wav(&music_dir.join("02_Second.wav"), 44_100, 16, 44_100 * 6);
    write_test_wav(&music_dir.join("03_Third.wav"), 44_100, 16, 44_100 * 6);

    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = dir.path().join("transport_e2e.db");
    cfg.server.artwork_cache_dir = dir.path().join("art");
    cfg.server.mounts_dir = dir.path().join("mounts");
    cfg.plugins.plugins_dir = dir.path().join("plugins");
    cfg.library.folders.clear();
    cfg.library.watch_folders = false;
    cfg.library.scan_on_startup = false;
    cfg.protocols.enable_local_audio = false;
    cfg.protocols.enable_upnp = false;
    cfg.protocols.enable_openhome = false;
    cfg.protocols.enable_slimproto = false;
    cfg.protocols.enable_mpd = false;
    cfg.protocols.enable_resonance_bridge = false;
    cfg.metadata.enrich_on_import = false;
    cfg.discover.enable_audio_analysis = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let zone_id = "e2e-openhome-transport";
    let renderer = Arc::new(TransportE2eRenderer {
        id: zone_id.into(),
        loads: Mutex::new(Vec::new()),
        seeks: Mutex::new(Vec::new()),
    });
    let dev = DiscoveredDevice {
        id: zone_id.into(),
        name: "E2E OpenHome Streamer".into(),
        manufacturer: Some("Test".into()),
        model: Some("Mock".into()),
        address: "127.0.0.1".into(),
        renderer_kind: RendererKind::OpenHome,
        status: DeviceStatus::Online,
        capabilities: DeviceCapabilities::default(),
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
        .register_custom_device_and_zone(dev, renderer.clone(), ZoneKind::SingleRenderer)
        .await;

    let client = ResonanceClient::new(&running.local_api_url);
    client
        .add_folder_wait(&music_dir.to_string_lossy())
        .await
        .unwrap();
    let mut tracks = client.list_tracks(100, 0).await.unwrap();
    tracks.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    assert_eq!(tracks.len(), 3);
    let ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();

    // Start on track 2 (index 1).
    client.play_tracks(zone_id, ids.clone(), 1).await.unwrap();

    // Seek past 3s -> first Previous restarts track 2 in place via seek(0).
    client.seek(zone_id, 4_500).await.unwrap();
    client.previous_track(zone_id).await.unwrap();
    let zones = client.list_zones().await.unwrap();
    let z = zones.iter().find(|z| z.id == zone_id).unwrap();
    assert_eq!(z.state.current_queue_index, Some(1));
    assert_eq!(
        z.state.current_track.as_ref().map(|t| t.id.as_str()),
        Some(ids[1].as_str())
    );
    assert_eq!(renderer.seeks.lock().unwrap().as_slice(), &[4_500, 0]);

    // Immediate second Previous jumps to track 1 (index 0).
    client.previous_track(zone_id).await.unwrap();
    let zones = client.list_zones().await.unwrap();
    let z = zones.iter().find(|z| z.id == zone_id).unwrap();
    assert_eq!(z.state.current_queue_index, Some(0));
    assert_eq!(
        z.state.current_track.as_ref().map(|t| t.id.as_str()),
        Some(ids[0].as_str())
    );

    // Next -> index 1 -> index 2 -> wraps back to index 0 on the final song of the album.
    client.next_track(zone_id).await.unwrap();
    client.next_track(zone_id).await.unwrap();
    let z_last = client
        .list_zones()
        .await
        .unwrap()
        .into_iter()
        .find(|z| z.id == zone_id)
        .unwrap();
    assert_eq!(z_last.state.current_queue_index, Some(2));

    client.next_track(zone_id).await.unwrap();
    let z_wrapped = client
        .list_zones()
        .await
        .unwrap()
        .into_iter()
        .find(|z| z.id == zone_id)
        .unwrap();
    assert_eq!(z_wrapped.state.current_queue_index, Some(0));
    assert_eq!(
        z_wrapped.state.current_track.as_ref().map(|t| t.id.as_str()),
        Some(ids[0].as_str())
    );

    // Pause, Resume, clamped Seek, and Stop preserve clean state.
    client.pause(zone_id).await.unwrap();
    let z_paused = client
        .list_zones()
        .await
        .unwrap()
        .into_iter()
        .find(|z| z.id == zone_id)
        .unwrap();
    assert_eq!(z_paused.state.status, PlaybackStatus::Paused);

    client.resume(zone_id).await.unwrap();
    let z_resumed = client
        .list_zones()
        .await
        .unwrap()
        .into_iter()
        .find(|z| z.id == zone_id)
        .unwrap();
    assert_eq!(z_resumed.state.status, PlaybackStatus::Playing);

    client.seek(zone_id, 99_999).await.unwrap();
    let z_seeked = client
        .list_zones()
        .await
        .unwrap()
        .into_iter()
        .find(|z| z.id == zone_id)
        .unwrap();
    assert_eq!(z_seeked.state.position_ms, z_seeked.state.duration_ms);

    client.stop(zone_id).await.unwrap();
    let z_stopped = client
        .list_zones()
        .await
        .unwrap()
        .into_iter()
        .find(|z| z.id == zone_id)
        .unwrap();
    assert_eq!(z_stopped.state.status, PlaybackStatus::Stopped);

    running.shutdown();
}

#[tokio::test]
async fn test_e2e_autoplay_queue_continuation_unique_artists_and_reset() {
    use async_trait::async_trait;
    use resonance_core::{
        AudioCodec, AudioFormatSpec, AutoplayRecommendationsRequest, BitPerfectPolicy,
        BitPerfectVerdict, DeviceCapabilities, DeviceStatus, DiscoveredDevice, PlaybackStatus,
        RendererKind, SignalPath, TrackAudioFeatures, ZoneKind, canonical_artist_key,
    };
    use resonance_db::{PlayEventInput, UpsertTrackInput};
    use resonance_protocol::{PlayableStream, Renderer, RendererTransportSnapshot};
    use std::collections::HashSet;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct AutoplayE2eRenderer {
        id: String,
    }

    #[async_trait]
    impl Renderer for AutoplayE2eRenderer {
        fn id(&self) -> &str {
            &self.id
        }
        fn name(&self) -> &str {
            "E2E Autoplay Zone"
        }
        fn kind(&self) -> RendererKind {
            RendererKind::OpenHome
        }
        fn capabilities(&self) -> DeviceCapabilities {
            DeviceCapabilities::default()
        }
        async fn load_and_play(
            &self,
            stream: &PlayableStream,
            _policy: &BitPerfectPolicy,
        ) -> resonance_core::Result<SignalPath> {
            let spec = AudioFormatSpec {
                codec: stream.track.codec,
                sample_rate: stream.track.sample_rate,
                bit_depth: stream.track.bit_depth,
                channels: stream.track.channels,
            };
            Ok(SignalPath {
                verdict: BitPerfectVerdict::VerifiedBitPerfect,
                source_format: spec.clone(),
                output_format: spec,
                exclusive_mode: false,
                software_volume_bypassed: true,
                hardware_clock_rate_hz: stream.track.sample_rate,
                stages: Vec::new(),
                dsp_telemetry: None,
            })
        }
        async fn pause(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn resume(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn stop(&self) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn seek(&self, _position_ms: u64) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn set_volume(&self, _volume: u8) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn set_mute(&self, _muted: bool) -> resonance_core::Result<()> {
            Ok(())
        }
        async fn poll_state(&self) -> resonance_core::Result<RendererTransportSnapshot> {
            Ok(RendererTransportSnapshot {
                status: PlaybackStatus::Playing,
                position_ms: 0,
                duration_ms: 210_000,
                hardware_volume: None,
                muted: false,
                track_finished: false,
                gapless_advanced: false,
                clock_sample: None,
                position_unavailable: false,
            })
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = ResonanceConfig::default();
    cfg.server.bind_address = "127.0.0.1".into();
    cfg.server.port = 0;
    cfg.server.database_path = tmp.path().join("autoplay_e2e.db");
    cfg.server.artwork_cache_dir = tmp.path().join("artwork");
    cfg.server.mounts_dir = tmp.path().join("mounts");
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
    cfg.metadata.enrich_on_import = false;
    cfg.discover.enable_audio_analysis = false;

    let running = resonance_server::start_server(cfg).await.unwrap();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let days_ago = |d: i64| now - d * 86_400;

    let db = &running.state.db;
    let insert_track = |title: String,
                        album: String,
                        artist: String,
                        genre: String,
                        path: String| async move {
        let (id, _) = db
            .upsert_track(&UpsertTrackInput {
                title,
                album_title: Some(album),
                artist_name: Some(artist.clone()),
                album_artist_name: Some(artist),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 210_000,
                composer: None,
                genre: Some(genre),
                year: Some(2005),
                label: Some("Resonance Records".into()),
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: 44_100,
                bit_depth: 16,
                channels: 2,
                file_path: path,
                file_size_bytes: 25_000_000,
                file_modified_at: 1_700_000_000,
                content_hash: None,
                artwork_id: None,
            })
            .await
            .unwrap();
        id
    };

    // Seed user queue tracks (warm acoustic jazz)
    let seed1 = insert_track(
        "User Song 1".into(),
        "User Album".into(),
        "Seed Band".into(),
        "Jazz".into(),
        "/music/e2e_seed_1.flac".into(),
    )
    .await;
    let seed2 = insert_track(
        "User Song 2".into(),
        "User Album".into(),
        "Seed Band".into(),
        "Jazz".into(),
        "/music/e2e_seed_2.flac".into(),
    )
    .await;
    for sid in [&seed1, &seed2] {
        db.upsert_track_audio_features(
            &TrackAudioFeatures {
                track_id: sid.clone(),
                bpm: Some(92.0),
                spectral_centroid_hz: 720.0,
                spectral_rolloff_hz: 1900.0,
                zero_crossing_rate: 0.04,
                rms_db: -18.0,
                peak_db: -2.0,
                dynamic_range_db: 14.0,
                energy: 0.28,
                warmth: 0.79,
                analyzed_at: now,
            },
            1_700_000_000,
        )
        .await
        .unwrap();
    }

    // 6 acoustically similar artists (2 tracks each) + 6 dormant Discover artists (2 tracks each)
    let mut acoustic_artists = HashSet::new();
    for a in 0..6 {
        let artist = format!("Acoustic Ensemble {a}");
        acoustic_artists.insert(artist.clone());
        for t in 0..2 {
            let tid = insert_track(
                format!("Warm {a}-{t}"),
                format!("Warm Album {a}"),
                artist.clone(),
                "Jazz".into(),
                format!("/music/e2e_ac_{a}_{t}.flac"),
            )
            .await;
            db.upsert_track_audio_features(
                &TrackAudioFeatures {
                    track_id: tid,
                    bpm: Some(90.0 + a as f32),
                    spectral_centroid_hz: 740.0 + (a * 10) as f32,
                    spectral_rolloff_hz: 1920.0,
                    zero_crossing_rate: 0.042,
                    rms_db: -17.5,
                    peak_db: -2.0,
                    dynamic_range_db: 14.2,
                    energy: 0.30,
                    warmth: 0.77,
                    analyzed_at: now,
                },
                1_700_000_000,
            )
            .await
            .unwrap();
        }
    }

    let mut discover_artists = HashSet::new();
    for d in 0..6 {
        let artist = format!("Forgotten Outfit {d}");
        discover_artists.insert(artist.clone());
        for t in 0..2 {
            let tid = insert_track(
                format!("Dormant {d}-{t}"),
                format!("Dusty Record {d}"),
                artist.clone(),
                "Rock".into(),
                format!("/music/e2e_disc_{d}_{t}.flac"),
            )
            .await;
            db.upsert_track_audio_features(
                &TrackAudioFeatures {
                    track_id: tid.clone(),
                    bpm: Some(152.0 + d as f32),
                    spectral_centroid_hz: 4100.0,
                    spectral_rolloff_hz: 8200.0,
                    zero_crossing_rate: 0.21,
                    rms_db: -8.0,
                    peak_db: -0.3,
                    dynamic_range_db: 6.5,
                    energy: 0.90,
                    warmth: 0.18,
                    analyzed_at: now,
                },
                1_700_000_000,
            )
            .await
            .unwrap();
            if t == 0 {
                db.record_play_event(&PlayEventInput {
                    track_id: tid,
                    zone_id: Some("old-zone".into()),
                    started_at: days_ago(150),
                    ended_at: days_ago(150) + 210,
                    listened_ms: 210_000,
                    track_duration_ms: 210_000,
                    completed: true,
                    skipped_early: false,
                    explicit_start: true,
                })
                .await
                .unwrap();
            }
        }
    }

    // Register a mock zone
    let zone_id = "e2e-autoplay-zone";
    let renderer = Arc::new(AutoplayE2eRenderer { id: zone_id.into() });
    let dev = DiscoveredDevice {
        id: zone_id.into(),
        name: "E2E Autoplay Zone".into(),
        manufacturer: Some("Test".into()),
        model: Some("Mock".into()),
        address: "127.0.0.1".into(),
        renderer_kind: RendererKind::OpenHome,
        status: DeviceStatus::Online,
        capabilities: DeviceCapabilities::default(),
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
        .register_custom_device_and_zone(dev, renderer, ZoneKind::SingleRenderer)
        .await;

    let client = ResonanceClient::new(&running.local_api_url);

    // Toggle Autoplay ON via REST API
    assert!(!client.get_zone(zone_id).await.unwrap().state.autoplay);
    client.set_autoplay(zone_id, true).await.unwrap();
    assert!(client.get_zone(zone_id).await.unwrap().state.autoplay);

    // Play user's 2-track queue: stays untouched while advancing through user tracks
    client
        .play_tracks(zone_id, vec![seed1.clone(), seed2.clone()], 0)
        .await
        .unwrap();
    client.next_track(zone_id).await.unwrap();
    let q_user = client.get_queue(zone_id).await.unwrap();
    assert_eq!(q_user.len(), 2);
    assert!(q_user.iter().all(|q| !q.auto_queued));

    // Finishing the user's queue appends a 5-track Autoplay batch with unique artists
    client.next_track(zone_id).await.unwrap();
    let q_batch1 = client.get_queue(zone_id).await.unwrap();
    assert_eq!(q_batch1.len(), 7);
    assert_eq!(
        client.get_zone(zone_id).await.unwrap().state.current_queue_index,
        Some(2)
    );

    let mut auto_artists = HashSet::new();
    let mut auto_tracks = HashSet::new();
    let mut saw_acoustic = false;
    let mut saw_discover = false;
    for item in &q_batch1[2..] {
        assert!(item.auto_queued);
        assert!(item.auto_reason.is_some());
        let artist = item.track.artist_name.as_deref().unwrap_or("");
        assert_ne!(artist, "Seed Band");
        if acoustic_artists.contains(artist) {
            saw_acoustic = true;
        }
        if discover_artists.contains(artist) {
            saw_discover = true;
        }
        assert!(auto_tracks.insert(item.track.id.clone()));
        assert!(auto_artists.insert(canonical_artist_key(&item.track).unwrap()));
    }
    assert!(
        saw_acoustic && saw_discover,
        "E2E autoplay batch must blend acoustic neighbors and Discover feed picks"
    );

    // Advancing past the end of Batch 1 appends Batch 2 with zero artist repeats across all 10 tracks
    client.jump_queue(zone_id, 6).await.unwrap();
    client.next_track(zone_id).await.unwrap();
    let q_batch2 = client.get_queue(zone_id).await.unwrap();
    assert_eq!(q_batch2.len(), 12);
    for item in &q_batch2[7..] {
        assert!(item.auto_queued);
        assert!(auto_tracks.insert(item.track.id.clone()));
        assert!(
            auto_artists.insert(canonical_artist_key(&item.track).unwrap()),
            "duplicate artist queued across autoplay batches before queue reset"
        );
    }
    assert_eq!(auto_artists.len(), 10);

    // Clearing the queue and re-queuing a fresh track resets Autoplay until the new queue finishes
    client.clear_queue(zone_id).await.unwrap();
    assert!(client.get_queue(zone_id).await.unwrap().is_empty());
    let fresh_track = insert_track(
        "Fresh Restart".into(),
        "Fresh LP".into(),
        "Restart Artist".into(),
        "Rock".into(),
        "/music/e2e_fresh_restart.flac".into(),
    )
    .await;
    client
        .enqueue_tracks(zone_id, vec![fresh_track.clone()], false)
        .await
        .unwrap();
    client.jump_queue(zone_id, 0).await.unwrap();
    assert_eq!(client.get_queue(zone_id).await.unwrap().len(), 1);
    client.next_track(zone_id).await.unwrap();
    let q_refreshed = client.get_queue(zone_id).await.unwrap();
    assert_eq!(q_refreshed.len(), 6);
    assert!(!q_refreshed[0].auto_queued);
    assert!(q_refreshed[1..].iter().all(|q| q.auto_queued));
    let refreshed_artists: HashSet<String> = q_refreshed[1..]
        .iter()
        .filter_map(|q| canonical_artist_key(&q.track))
        .collect();
    assert_eq!(refreshed_artists.len(), 5);

    // Direct REST endpoint /api/v1/discover/autoplay-recommendations works for remote client DACs
    let api_recs = client
        .recommend_autoplay(&AutoplayRecommendationsRequest {
            seed_track_ids: vec![seed1, seed2],
            excluded_track_ids: Vec::new(),
            excluded_artist_keys: Vec::new(),
            seed_artist_keys: vec!["name:seed band".into()],
            count: 6,
            seed: Some(1337),
        })
        .await
        .unwrap();
    assert_eq!(api_recs.tracks.len(), 6);
    let rec_artists: HashSet<String> = api_recs
        .tracks
        .iter()
        .filter_map(|p| canonical_artist_key(&p.track))
        .collect();
    assert_eq!(rec_artists.len(), 6);

    running.shutdown();
}
