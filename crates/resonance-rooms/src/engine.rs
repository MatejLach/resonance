//! Core P2P engine for `resonance-rooms`:
//! - Manages the `iroh` QUIC endpoint (direct P2P hole punching + optional self-hosted relay)
//! - Runs authenticated, ChaCha20-Poly1305 encrypted, Ed25519-signed CRDT sync over `/resonance/rooms/1`
//! - Bridges room CRDT state bidirectionally with local `resonance-server` playlists via REST + WebSocket

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, PublicKey, RelayMode, RelayUrl, SecretKey};
use resonance_client::ResonanceClient;
use resonance_core::{
    AddPlaylistTracksRequest, CreatePlaylistRequest, PluginSourceSyncState, ServerEvent, Track,
    TrackEnrichmentRecord, UpdatePlaylistRequest,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::crdt::{
    PortableTrackDescriptor, RoomOp, RoomOpKind, RoomState, order_key_between,
};
use crate::crypto::{
    EncryptedFrame, ROOMS_ALPN, RoomInvite, RoomSecret, load_or_create_secret_key, random_nonce_24,
    sign_room_op, verify_signed_op,
};
use crate::matcher::{LibraryIndex, MatchConfidence};
use crate::store::{RoomStore, SignedRoomOp, StoredPeer, StoredRoom};

const MAX_WIRE_FRAME_BYTES: usize = 8 * 1024 * 1024;
/// Target unencrypted op payload budget per sync frame (leaves generous headroom for
/// `known_op_ids`, JSON escaping, and ChaCha20-Poly1305/base64 envelope overhead under 8 MiB).
const SYNC_FRAME_OP_BUDGET_BYTES: usize = 3 * 1024 * 1024;
const MAX_SYNC_ROUNDS_PER_SESSION: usize = 64;
const MAX_REQUESTED_OP_IDS_PER_ROUND: usize = 2_048;
const LIBRARY_INDEX_TTL: Duration = Duration::from_secs(30);

/// Configuration for running the standalone `resonance-rooms` companion daemon.
#[derive(Debug, Clone)]
pub struct RoomsConfig {
    pub resonance_server_url: String,
    /// Optional Bearer authentication token sent to `resonance-server` when `server.auth_token` is set.
    pub resonance_auth_token: Option<String>,
    /// Optional Bearer authentication token required on `resonance-rooms`'s own HTTP control API.
    pub api_auth_token: Option<String>,
    pub display_name: String,
    pub data_dir: PathBuf,
    /// Optional custom `iroh-relay` URL (e.g. `https://relay.example.com`).
    /// When `None` and `disable_relay == false`, uses iroh's default stateless relays.
    pub relay_url: Option<String>,
    /// Completely disable relay servers (direct IP/LAN QUIC only; ideal for LAN or offline tests).
    pub disable_relay: bool,
    /// Periodic background anti-entropy sync interval.
    pub sync_interval_secs: u64,
}

impl Default for RoomsConfig {
    fn default() -> Self {
        let data_dir = dirs::data_local_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("resonance-rooms");
        let display_name = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "Resonance User".into());
        Self {
            resonance_server_url: "http://127.0.0.1:8765".into(),
            resonance_auth_token: None,
            api_auth_token: None,
            display_name,
            data_dir,
            relay_url: None,
            disable_relay: false,
            sync_interval_secs: 15,
        }
    }
}

/// Live transport status observed for a room peer over `iroh`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerRuntimeStatus {
    pub peer_id: String,
    pub display_name: String,
    pub connection_kind: String,
    pub last_synced_at: i64,
}

/// Public room summary returned by the local HTTP control API.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomSummary {
    pub room_id: String,
    pub name: String,
    pub description: Option<String>,
    pub local_playlist_id: Option<String>,
    pub total_entries: usize,
    pub matched_entries: usize,
    pub unmatched_entries: usize,
    pub peer_count: usize,
    pub peers: Vec<PeerRuntimeStatus>,
    pub invite_uri: String,
    pub updated_at: i64,
}

/// Public track entry inside a Room detail view showing match status against the local library.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomEntryView {
    pub entry_id: String,
    pub position: usize,
    pub track: PortableTrackDescriptor,
    pub added_by: String,
    pub added_at: i64,
    pub matched_track_id: Option<String>,
    pub matched_source: Option<String>,
    pub matched_format: Option<String>,
    pub match_confidence: MatchConfidence,
}

/// Full Room detail including ordered entries, match status, peers, and invite URI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomDetail {
    pub summary: RoomSummary,
    pub entries: Vec<RoomEntryView>,
}

fn default_rooms_api_version() -> u32 {
    resonance_core::ROOMS_API_VERSION
}

/// Overall daemon status exposed at `GET /api/v1/status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    #[serde(default = "default_rooms_api_version")]
    pub api_version: u32,
    pub peer_id: String,
    pub display_name: String,
    pub resonance_server_url: String,
    pub resonance_connected: bool,
    pub relay_mode: String,
    pub relay_url: Option<String>,
    pub direct_addrs: Vec<String>,
    pub room_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncRequestEnvelope {
    room_id: String,
    nonce_b64: String,
    mac_hex: String,
    payload: EncryptedFrame,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncRequestPayload {
    display_name: String,
    relay_url: Option<String>,
    direct_addrs: Vec<String>,
    known_op_ids: Vec<String>,
    push_ops: Vec<SignedRoomOp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncResponseEnvelope {
    nonce_b64: String,
    mac_hex: String,
    payload: EncryptedFrame,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SyncResponsePayload {
    display_name: String,
    relay_url: Option<String>,
    direct_addrs: Vec<String>,
    missing_ops: Vec<SignedRoomOp>,
    #[serde(default)]
    has_more: bool,
    #[serde(default)]
    requested_op_ids: Vec<String>,
}

struct RuntimeState {
    library_index: LibraryIndex,
    library_index_loaded_at: Option<Instant>,
    library_index_dirty: bool,
    peer_status: HashMap<(String, String), PeerRuntimeStatus>,
    /// Op IDs known to be held by `(room_id, peer_id)` so anti-entropy syncs push only deltas.
    peer_known_op_ids: HashMap<(String, String), HashSet<String>>,
    /// Tracks the last materialized track_id order per `local_playlist_id` to suppress echo loops.
    last_materialized_tracks: HashMap<String, Vec<String>>,
    /// Entry-ID mapping for the last materialized local playlist items (parallel to matched tracks).
    last_materialized_entries: HashMap<String, Vec<(String, String)>>,
    reconciling_playlists: HashSet<String>,
}

impl RuntimeState {
    fn new() -> Self {
        Self {
            library_index: LibraryIndex::default(),
            library_index_loaded_at: None,
            library_index_dirty: true,
            peer_status: HashMap::new(),
            peer_known_op_ids: HashMap::new(),
            last_materialized_tracks: HashMap::new(),
            last_materialized_entries: HashMap::new(),
            reconciling_playlists: HashSet::new(),
        }
    }
}

/// Shared handle to the running P2P Rooms engine.
#[derive(Clone)]
pub struct RoomsEngine {
    inner: Arc<RoomsEngineInner>,
}

struct RoomsEngineInner {
    config: RoomsConfig,
    secret_key: SecretKey,
    endpoint: Endpoint,
    store: RoomStore,
    resonance: ResonanceClient,
    runtime: RwLock<RuntimeState>,
    library_refresh_lock: Mutex<()>,
    reconcile_lock: Mutex<()>,
    room_mutation_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    bg_tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
    incoming_permits: Arc<tokio::sync::Semaphore>,
}

impl RoomsEngine {
    pub async fn start(mut config: RoomsConfig) -> Result<Self, String> {
        config.resonance_auth_token = config
            .resonance_auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        config.api_auth_token = config
            .api_auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        std::fs::create_dir_all(&config.data_dir)
            .map_err(|e| format!("create data dir '{}': {e}", config.data_dir.display()))?;

        let key_path = config.data_dir.join("identity.key");
        let secret_key = load_or_create_secret_key(&key_path)?;
        let db_path = config.data_dir.join("rooms.db");
        let store = RoomStore::connect(&db_path).await?;
        let resonance = ResonanceClient::with_auth_token(
            &config.resonance_server_url,
            config.resonance_auth_token.clone(),
        );

        let relay_mode = if config.disable_relay {
            RelayMode::Disabled
        } else if let Some(ref custom_url) = config.relay_url {
            let parsed: RelayUrl = custom_url
                .trim()
                .parse()
                .map_err(|e| format!("invalid relay_url '{custom_url}': {e}"))?;
            RelayMode::custom([parsed])
        } else {
            RelayMode::Default
        };

        let crypto_provider = pq_only_crypto_provider();
        let endpoint = if config.disable_relay {
            Endpoint::builder(presets::Minimal)
                .secret_key(secret_key.clone())
                .alpns(vec![ROOMS_ALPN.to_vec()])
                .crypto_provider(crypto_provider)
                .relay_mode(RelayMode::Disabled)
                .bind()
                .await
                .map_err(|e| format!("failed binding iroh endpoint: {e}"))?
        } else {
            Endpoint::builder(presets::N0)
                .secret_key(secret_key.clone())
                .alpns(vec![ROOMS_ALPN.to_vec()])
                .crypto_provider(crypto_provider)
                .relay_mode(relay_mode)
                .bind()
                .await
                .map_err(|e| format!("failed binding iroh endpoint: {e}"))?
        };

        let engine = Self {
            inner: Arc::new(RoomsEngineInner {
                config,
                secret_key,
                endpoint,
                store,
                resonance,
                runtime: RwLock::new(RuntimeState::new()),
                library_refresh_lock: Mutex::new(()),
                reconcile_lock: Mutex::new(()),
                room_mutation_locks: Mutex::new(HashMap::new()),
                bg_tasks: std::sync::Mutex::new(Vec::new()),
                incoming_permits: Arc::new(tokio::sync::Semaphore::new(64)),
            }),
        };

        // Warm library index best-effort (Resonance server might start right after us)
        let _ = engine.refresh_library_index().await;
        let accept_task = engine.spawn_accept_loop();
        let event_task = engine.spawn_resonance_event_bridge();
        let sync_task = engine.spawn_periodic_sync_loop();
        {
            let mut tasks = engine
                .inner
                .bg_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            tasks.push(accept_task);
            tasks.push(event_task);
            tasks.push(sync_task);
        }

        info!(
            peer_id = %engine.peer_id(),
            server = %engine.inner.config.resonance_server_url,
            "resonance-rooms iroh P2P engine started"
        );
        Ok(engine)
    }

    async fn room_mutation_lock(&self, room_id: &str) -> Arc<Mutex<()>> {
        let mut locks = self.inner.room_mutation_locks.lock().await;
        locks
            .entry(room_id.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    async fn prune_room_mutation_lock_if_unused(&self, room_id: &str) {
        let mut locks = self.inner.room_mutation_locks.lock().await;
        if locks.get(room_id).is_some_and(|l| Arc::strong_count(l) == 1) {
            locks.remove(room_id);
        }
    }

    pub fn peer_id(&self) -> String {
        self.inner.secret_key.public().to_string()
    }

    pub fn api_auth_token(&self) -> Option<&str> {
        self.inner.config.api_auth_token.as_deref()
    }

    pub fn endpoint_addr(&self) -> EndpointAddr {
        self.inner.endpoint.addr()
    }

    pub fn direct_addrs(&self) -> Vec<String> {
        let mut addrs: Vec<String> = self
            .inner
            .endpoint
            .addr()
            .ip_addrs()
            .filter(|a| !a.ip().is_unspecified())
            .map(|a| a.to_string())
            .collect();
        for sock in self.inner.endpoint.bound_sockets() {
            let normalized = if sock.ip().is_unspecified() {
                match sock {
                    SocketAddr::V4(v4) => SocketAddr::from(([127, 0, 0, 1], v4.port())),
                    SocketAddr::V6(v6) => SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], v6.port())),
                }
            } else {
                sock
            };
            let s = normalized.to_string();
            if !addrs.contains(&s) {
                addrs.push(s);
            }
        }
        addrs
    }

    pub fn active_relay_url(&self) -> Option<String> {
        self.inner
            .endpoint
            .addr()
            .relay_urls()
            .next()
            .map(|u| u.to_string())
            .or_else(|| self.inner.config.relay_url.clone())
    }

    pub async fn status(&self) -> DaemonStatus {
        let resonance_connected = self.inner.resonance.library_stats().await.is_ok();
        let room_count = self
            .inner
            .store
            .list_rooms()
            .await
            .map(|r| r.len())
            .unwrap_or(0);
        let relay_mode = if self.inner.config.disable_relay {
            "disabled".into()
        } else if self.inner.config.relay_url.is_some() {
            "custom".into()
        } else {
            "default".into()
        };
        DaemonStatus {
            version: env!("CARGO_PKG_VERSION").into(),
            api_version: resonance_core::ROOMS_API_VERSION,
            peer_id: self.peer_id(),
            display_name: self.inner.config.display_name.clone(),
            resonance_server_url: self.inner.config.resonance_server_url.clone(),
            resonance_connected,
            relay_mode,
            relay_url: self.active_relay_url(),
            direct_addrs: self.direct_addrs(),
            room_count,
        }
    }

    pub fn abort_background_tasks(&self) {
        let handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut guard = self
                .inner
                .bg_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in handles {
            h.abort();
        }
    }

    pub fn shutdown_nonblocking(&self) {
        self.abort_background_tasks();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let endpoint = self.inner.endpoint.clone();
            handle.spawn(async move {
                endpoint.close().await;
            });
        }
    }

    pub async fn shutdown(&self) {
        self.abort_background_tasks();
        self.inner.endpoint.close().await;
    }

    // -------------------------------------------------------------------------
    // Room Lifecycle (Create, Invite, Join, Leave, Edit, Sync)
    // -------------------------------------------------------------------------

    pub async fn create_room(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> Result<RoomDetail, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("room name cannot be empty".into());
        }
        let room_id = Uuid::new_v4().to_string();
        let secret = RoomSecret::generate();
        let now = Utc::now().timestamp();

        let stored = StoredRoom {
            room_id: room_id.clone(),
            name: trimmed.to_string(),
            description: description
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string),
            room_secret_b64: secret.to_base64(),
            local_playlist_id: None,
            relay_url: self.active_relay_url(),
            created_at: now,
            updated_at: now,
        };
        self.inner.store.upsert_room(&stored).await?;

        // Emit initial metadata + peer announcement ops
        let mut state = RoomState::new(&room_id, trimmed);
        let meta_op = self.make_signed_op(
            &room_id,
            &mut state,
            RoomOpKind::SetMetadata {
                name: Some(trimmed.to_string()),
                description: stored.description.clone(),
            },
        )?;
        self.inner.store.insert_op(&meta_op).await?;
        state.apply(&meta_op.op);

        let peer_op = self.make_signed_op(
            &room_id,
            &mut state,
            RoomOpKind::AnnouncePeer {
                peer_id: self.peer_id(),
                display_name: self.inner.config.display_name.clone(),
                relay_url: self.active_relay_url(),
                direct_addrs: self.direct_addrs(),
            },
        )?;
        self.inner.store.insert_op(&peer_op).await?;

        let _ = self.reconcile_local_playlist(&room_id).await;
        self.get_room_detail(&room_id).await
    }

    pub async fn join_room(&self, invite_uri: &str) -> Result<RoomDetail, String> {
        let invite = RoomInvite::decode_uri(invite_uri)?;
        let now = Utc::now().timestamp();

        let stored = StoredRoom {
            room_id: invite.room_id.clone(),
            name: invite.room_name.clone(),
            description: None,
            room_secret_b64: invite.room_secret_b64.clone(),
            local_playlist_id: None,
            relay_url: invite.relay_url.clone().or_else(|| self.active_relay_url()),
            created_at: now,
            updated_at: now,
        };
        self.inner.store.upsert_room(&stored).await?;

        // Register inviter peer in local room_peers
        if invite.peer_id != self.peer_id() {
            self.inner
                .store
                .upsert_peer(&StoredPeer {
                    room_id: invite.room_id.clone(),
                    peer_id: invite.peer_id.clone(),
                    display_name: invite.peer_name.clone(),
                    relay_url: invite.relay_url.clone(),
                    direct_addrs: invite.direct_addrs.clone(),
                    last_seen_at: now,
                })
                .await?;
        }

        // Emit our own peer announcement op so everyone in the room can mesh directly with us
        let mut state = self
            .inner
            .store
            .load_room_state(&invite.room_id)
            .await?
            .unwrap_or_else(|| RoomState::new(&invite.room_id, &invite.room_name));
        let announce = self.make_signed_op(
            &invite.room_id,
            &mut state,
            RoomOpKind::AnnouncePeer {
                peer_id: self.peer_id(),
                display_name: self.inner.config.display_name.clone(),
                relay_url: self.active_relay_url(),
                direct_addrs: self.direct_addrs(),
            },
        )?;
        self.inner.store.insert_op(&announce).await?;

        // Immediately sync directly P2P with the inviter (and any peers they know)
        let _ = self.sync_room_with_all_peers(&invite.room_id).await;
        let _ = self.ensure_library_index_fresh().await;
        let _ = self.reconcile_local_playlist(&invite.room_id).await;

        self.get_room_detail(&invite.room_id).await
    }

    pub async fn leave_room(&self, room_id: &str) -> Result<(), String> {
        let lock = self.room_mutation_lock(room_id).await;
        let res = {
            let _room_guard = lock.lock().await;
            let local_playlist_id = self
                .inner
                .store
                .get_room(room_id)
                .await?
                .and_then(|r| r.local_playlist_id);
            let deleted = self.inner.store.delete_room(room_id).await?;
            if !deleted {
                Err(format!("room '{room_id}' not found"))
            } else {
                let mut rt = self.inner.runtime.write().await;
                rt.peer_status.retain(|(rid, _), _| rid != room_id);
                rt.peer_known_op_ids.retain(|(rid, _), _| rid != room_id);
                if let Some(pid) = local_playlist_id {
                    rt.last_materialized_tracks.remove(&pid);
                    rt.last_materialized_entries.remove(&pid);
                    rt.reconciling_playlists.remove(&pid);
                }
                Ok(())
            }
        };
        drop(lock);
        self.prune_room_mutation_lock_if_unused(room_id).await;
        res
    }

    pub async fn list_rooms(&self) -> Result<Vec<RoomSummary>, String> {
        let rooms = self.inner.store.list_rooms().await?;
        let mut out = Vec::with_capacity(rooms.len());
        for room in rooms {
            if let Ok(detail) = self.get_room_detail(&room.room_id).await {
                out.push(detail.summary);
            }
        }
        Ok(out)
    }

    pub async fn get_room_detail(&self, room_id: &str) -> Result<RoomDetail, String> {
        let room = self
            .inner
            .store
            .get_room(room_id)
            .await?
            .ok_or_else(|| format!("room '{room_id}' not found"))?;
        let state = self
            .inner
            .store
            .load_room_state(room_id)
            .await?
            .ok_or_else(|| format!("room '{room_id}' not found"))?;
        let peers_stored = self.inner.store.list_peers(room_id).await?;

        let (entries, matched_count, peer_statuses) = {
            let rt = self.inner.runtime.read().await;
            let visible = state.visible_entries();
            let mut views = Vec::with_capacity(visible.len());
            let mut matched = 0usize;
            for (pos, entry) in visible.into_iter().enumerate() {
                let m = rt.library_index.match_descriptor(&entry.track);
                if m.is_some() {
                    matched += 1;
                }
                views.push(RoomEntryView {
                    entry_id: entry.entry_id.clone(),
                    position: pos,
                    track: entry.track.clone(),
                    added_by: entry.added_by.clone(),
                    added_at: entry.added_at,
                    matched_track_id: m.as_ref().map(|x| x.track.id.clone()),
                    matched_source: m.as_ref().map(|x| x.track.source_label()),
                    matched_format: m.as_ref().map(|x| x.track.format_badge()),
                    match_confidence: m
                        .as_ref()
                        .map(|x| x.confidence)
                        .unwrap_or(MatchConfidence::Unmatched),
                });
            }

            let mut pviews = Vec::new();
            for p in &peers_stored {
                if p.peer_id == self.peer_id() {
                    continue;
                }
                if let Some(live) = rt.peer_status.get(&(room_id.to_string(), p.peer_id.clone())) {
                    pviews.push(live.clone());
                } else {
                    pviews.push(PeerRuntimeStatus {
                        peer_id: p.peer_id.clone(),
                        display_name: p.display_name.clone(),
                        connection_kind: "offline".into(),
                        last_synced_at: p.last_seen_at,
                    });
                }
            }
            (views, matched, pviews)
        };

        let invite = RoomInvite {
            version: 1,
            room_id: room.room_id.clone(),
            room_name: state.name.clone(),
            room_secret_b64: room.room_secret_b64.clone(),
            peer_id: self.peer_id(),
            peer_name: self.inner.config.display_name.clone(),
            relay_url: self.active_relay_url(),
            direct_addrs: self.direct_addrs(),
        };
        let invite_uri = invite.encode_uri()?;

        let total_entries = entries.len();
        let summary = RoomSummary {
            room_id: room.room_id,
            name: state.name,
            description: state.description,
            local_playlist_id: room.local_playlist_id,
            total_entries,
            matched_entries: matched_count,
            unmatched_entries: total_entries.saturating_sub(matched_count),
            peer_count: peer_statuses.len(),
            peers: peer_statuses,
            invite_uri,
            updated_at: room.updated_at,
        };

        Ok(RoomDetail { summary, entries })
    }

    pub async fn add_local_track_to_room(
        &self,
        room_id: &str,
        track_id: &str,
    ) -> Result<RoomDetail, String> {
        let track = self
            .inner
            .resonance
            .get_track(track_id)
            .await
            .map_err(|e| format!("failed fetching track '{track_id}' from resonance-server: {e}"))?;
        let enrichment = self
            .inner
            .resonance
            .get_track_enrichment(track_id)
            .await
            .ok()
            .flatten();
        let descriptor = PortableTrackDescriptor {
            title: track.title.clone(),
            artist: track
                .artist_name
                .clone()
                .unwrap_or_else(|| "Unknown Artist".into()),
            album: track.album_title.clone(),
            duration_ms: track.duration_ms,
            track_number: track.track_number,
            year: track.year,
            isrc: enrichment.as_ref().and_then(|e| e.isrc.clone()),
            musicbrainz_recording_id: enrichment
                .as_ref()
                .and_then(|e| e.musicbrainz_recording_id.clone()),
        };
        self.add_descriptor_to_room(room_id, descriptor).await
    }

    pub async fn add_descriptor_to_room(
        &self,
        room_id: &str,
        descriptor: PortableTrackDescriptor,
    ) -> Result<RoomDetail, String> {
        let lock = self.room_mutation_lock(room_id).await;
        {
            let _room_guard = lock.lock().await;
            let mut state = self
                .inner
                .store
                .load_room_state(room_id)
                .await?
                .ok_or_else(|| format!("room '{room_id}' not found"))?;
            let order_key = state.next_append_order_key();
            let op = self.make_signed_op(
                room_id,
                &mut state,
                RoomOpKind::AddTrack {
                    entry_id: Uuid::new_v4().to_string(),
                    track: descriptor,
                    order_key,
                    added_by: self.inner.config.display_name.clone(),
                    added_at: Utc::now().timestamp(),
                },
            )?;
            self.inner.store.insert_op(&op).await?;
        }
        self.after_local_ops_persisted(room_id).await;
        self.get_room_detail(room_id).await
    }

    pub async fn remove_entry_from_room(
        &self,
        room_id: &str,
        entry_id: &str,
    ) -> Result<RoomDetail, String> {
        let lock = self.room_mutation_lock(room_id).await;
        {
            let _room_guard = lock.lock().await;
            let mut state = self
                .inner
                .store
                .load_room_state(room_id)
                .await?
                .ok_or_else(|| format!("room '{room_id}' not found"))?;
            let op = self.make_signed_op(
                room_id,
                &mut state,
                RoomOpKind::DeleteTrack {
                    entry_id: entry_id.to_string(),
                },
            )?;
            self.inner.store.insert_op(&op).await?;
        }
        self.after_local_ops_persisted(room_id).await;
        self.get_room_detail(room_id).await
    }

    pub async fn move_entry_in_room(
        &self,
        room_id: &str,
        entry_id: &str,
        target_index: usize,
    ) -> Result<RoomDetail, String> {
        let lock = self.room_mutation_lock(room_id).await;
        {
            let _room_guard = lock.lock().await;
            let mut state = self
                .inner
                .store
                .load_room_state(room_id)
                .await?
                .ok_or_else(|| format!("room '{room_id}' not found"))?;
            let without: Vec<String> = state
                .visible_entries()
                .into_iter()
                .filter(|e| e.entry_id != entry_id)
                .map(|e| e.order_key.clone())
                .collect();
            let clamped = target_index.min(without.len());
            let prev = clamped
                .checked_sub(1)
                .and_then(|i| without.get(i))
                .map(String::as_str);
            let next = without.get(clamped).map(String::as_str);
            let new_key = order_key_between(prev, next);

            let op = self.make_signed_op(
                room_id,
                &mut state,
                RoomOpKind::MoveTrack {
                    entry_id: entry_id.to_string(),
                    order_key: new_key,
                },
            )?;
            self.inner.store.insert_op(&op).await?;
        }
        self.after_local_ops_persisted(room_id).await;
        self.get_room_detail(room_id).await
    }

    pub async fn update_room_metadata(
        &self,
        room_id: &str,
        name: Option<String>,
        description: Option<String>,
    ) -> Result<RoomDetail, String> {
        let lock = self.room_mutation_lock(room_id).await;
        {
            let _room_guard = lock.lock().await;
            let mut state = self
                .inner
                .store
                .load_room_state(room_id)
                .await?
                .ok_or_else(|| format!("room '{room_id}' not found"))?;
            let op = self.make_signed_op(
                room_id,
                &mut state,
                RoomOpKind::SetMetadata { name, description },
            )?;
            self.inner.store.insert_op(&op).await?;
        }
        self.after_local_ops_persisted(room_id).await;
        self.get_room_detail(room_id).await
    }

    fn make_signed_op(
        &self,
        room_id: &str,
        state: &mut RoomState,
        kind: RoomOpKind,
    ) -> Result<SignedRoomOp, String> {
        let clock = state.next_clock(&self.peer_id());
        let op = RoomOp {
            op_id: Uuid::new_v4().to_string(),
            room_id: room_id.to_string(),
            clock,
            author_peer_id: self.peer_id(),
            kind,
        };
        sign_room_op(&self.inner.secret_key, op)
    }

    async fn after_local_ops_persisted(&self, room_id: &str) {
        let _ = self.ensure_library_index_fresh().await;
        let _ = self.reconcile_local_playlist(room_id).await;
        let _ = self.sync_room_with_all_peers(room_id).await;
    }

    // -------------------------------------------------------------------------
    // iroh P2P Accept Loop & Encrypted Authenticated Sync RPC
    // -------------------------------------------------------------------------

    fn spawn_accept_loop(&self) -> tokio::task::JoinHandle<()> {
        let engine = self.clone();
        tokio::spawn(async move {
            while let Some(incoming) = engine.inner.endpoint.accept().await {
                let Ok(permit) = Arc::clone(&engine.inner.incoming_permits).try_acquire_owned()
                else {
                    debug!("dropping incoming P2P room connection: concurrency cap reached");
                    continue;
                };
                let eng = engine.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    match tokio::time::timeout(Duration::from_secs(10), incoming).await {
                        Ok(Ok(conn)) => {
                            if let Err(e) = eng.handle_incoming_connection(conn).await {
                                debug!(error = %e, "incoming P2P room sync rejected/closed");
                            }
                        }
                        Ok(Err(e)) => {
                            debug!(error = %e, "incoming iroh connection handshake failed");
                        }
                        Err(_) => {
                            debug!("incoming iroh connection handshake timed out");
                        }
                    }
                });
            }
        })
    }

    async fn handle_incoming_connection(&self, conn: iroh::endpoint::Connection) -> Result<(), String> {
        let remote_peer_id = conn.remote_id().to_string();
        let conn_kind = classify_connection_kind(&conn);

        for round in 0..MAX_SYNC_ROUNDS_PER_SESSION {
            let accept_timeout = if round == 0 {
                Duration::from_secs(10)
            } else {
                Duration::from_secs(5)
            };
            let (mut send, mut recv) = match tokio::time::timeout(accept_timeout, conn.accept_bi()).await {
                Ok(Ok(streams)) => streams,
                Ok(Err(_)) | Err(_) if round > 0 => return Ok(()),
                Ok(Err(e)) => return Err(format!("accept_bi failed: {e}")),
                Err(_) => return Err("accept_bi timed out".to_string()),
            };

            let raw_req = tokio::time::timeout(Duration::from_secs(10), read_framed(&mut recv))
                .await
                .map_err(|_| "read sync request timed out".to_string())??;
            let env: SyncRequestEnvelope = serde_json::from_slice(&raw_req)
                .map_err(|e| format!("invalid sync request: {e}"))?;

            let Some(room) = self.inner.store.get_room(&env.room_id).await? else {
                return Err(format!("unknown room '{}'", env.room_id));
            };
            let secret = RoomSecret::from_base64(&room.room_secret_b64)?;

            let nonce = decode_nonce_24(&env.nonce_b64)?;
            let claimed_mac = decode_mac_32(&env.mac_hex)?;
            if !secret.verify_join_mac(&env.room_id, &remote_peer_id, &nonce, &claimed_mac) {
                return Err("room authentication MAC verification failed".into());
            }

            let plaintext = secret.decrypt(&env.room_id, &env.payload)?;
            let req: SyncRequestPayload = serde_json::from_slice(&plaintext)
                .map_err(|e| format!("invalid sync payload: {e}"))?;

            // Persist authenticated peer
            let now = Utc::now().timestamp();
            self.inner
                .store
                .upsert_peer(&StoredPeer {
                    room_id: env.room_id.clone(),
                    peer_id: remote_peer_id.clone(),
                    display_name: req.display_name.clone(),
                    relay_url: req.relay_url.clone(),
                    direct_addrs: req.direct_addrs.clone(),
                    last_seen_at: now,
                })
                .await?;
            self.record_peer_runtime(
                &env.room_id,
                &remote_peer_id,
                &req.display_name,
                conn_kind.clone(),
            )
            .await;

            let pushed_id_set: HashSet<String> =
                req.push_ops.iter().map(|s| s.op.op_id.clone()).collect();
            let newly_applied = self.ingest_remote_ops(&env.room_id, req.push_ops).await?;
            if newly_applied > 0 {
                let _ = self.ensure_library_index_fresh().await;
                let _ = self.reconcile_local_playlist(&env.room_id).await;
            }

            let mut peer_known_set: HashSet<String> =
                req.known_op_ids.into_iter().collect();
            peer_known_set.extend(pushed_id_set.iter().cloned());

            // Refresh our authoritative view of what this peer holds so subsequent outbound
            // syncs only push new delta ops (and detect if a peer was reset).
            {
                let mut rt = self.inner.runtime.write().await;
                rt.peer_known_op_ids.insert(
                    (env.room_id.clone(), remote_peer_id.clone()),
                    peer_known_set.clone(),
                );
            }

            // Build wire-budgeted anti-entropy delta of ops missing on initiator, plus any
            // op IDs the initiator claims to have that we do not yet hold locally.
            let all_local = self.inner.store.list_ops(&env.room_id).await?;
            let local_id_set: HashSet<&str> =
                all_local.iter().map(|s| s.op.op_id.as_str()).collect();
            let requested_op_ids: Vec<String> = peer_known_set
                .iter()
                .filter(|id| {
                    !local_id_set.contains(id.as_str()) && !pushed_id_set.contains(id.as_str())
                })
                .take(MAX_REQUESTED_OP_IDS_PER_ROUND)
                .cloned()
                .collect();
            let all_missing: Vec<SignedRoomOp> = all_local
                .into_iter()
                .filter(|s| !peer_known_set.contains(&s.op.op_id))
                .collect();
            let resp_budget = SYNC_FRAME_OP_BUDGET_BYTES
                .saturating_sub(requested_op_ids.len().saturating_mul(44))
                .max(256 * 1024);
            let (missing_ops, has_more) = take_ops_within_budget(all_missing, resp_budget);

            let resp_payload = SyncResponsePayload {
                display_name: self.inner.config.display_name.clone(),
                relay_url: self.active_relay_url(),
                direct_addrs: self.direct_addrs(),
                missing_ops,
                has_more,
                requested_op_ids,
            };
            let resp_plain =
                serde_json::to_vec(&resp_payload).map_err(|e| format!("encode response: {e}"))?;
            let resp_nonce = random_nonce_24();
            let resp_mac = secret.compute_join_mac(&env.room_id, &self.peer_id(), &resp_nonce);
            let resp_env = SyncResponseEnvelope {
                nonce_b64: URL_SAFE_NO_PAD.encode(resp_nonce),
                mac_hex: data_encoding::HEXLOWER.encode(&resp_mac),
                payload: secret.encrypt(&env.room_id, &resp_plain)?,
            };
            let resp_bytes = serde_json::to_vec(&resp_env)
                .map_err(|e| format!("encode response envelope: {e}"))?;
            write_framed(&mut send, &resp_bytes).await?;
            let _ = send.finish();
        }

        let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
        Ok(())
    }

    pub async fn sync_room_with_all_peers(&self, room_id: &str) -> Result<usize, String> {
        let Some(room) = self.inner.store.get_room(room_id).await? else {
            return Err(format!("room '{room_id}' not found"));
        };
        // Merge persisted peers with any peers learned via AnnouncePeer CRDT ops
        let mut peer_map: HashMap<String, StoredPeer> = HashMap::new();
        for p in self.inner.store.list_peers(room_id).await? {
            if p.peer_id != self.peer_id() {
                peer_map.insert(p.peer_id.clone(), p);
            }
        }
        if let Some(state) = self.inner.store.load_room_state(room_id).await? {
            let now = Utc::now().timestamp();
            for kp in state.known_peers.values() {
                if kp.peer_id == self.peer_id() {
                    continue;
                }
                peer_map.entry(kp.peer_id.clone()).or_insert_with(|| StoredPeer {
                    room_id: room_id.to_string(),
                    peer_id: kp.peer_id.clone(),
                    display_name: kp.display_name.clone(),
                    relay_url: kp.relay_url.clone(),
                    direct_addrs: kp.direct_addrs.clone(),
                    last_seen_at: now,
                });
            }
        }

        let sem = Arc::new(tokio::sync::Semaphore::new(4));
        let mut join_set = tokio::task::JoinSet::new();
        for peer in peer_map.into_values() {
            let engine = self.clone();
            let room_clone = room.clone();
            let sem_clone = Arc::clone(&sem);
            let room_id_owned = room_id.to_string();
            join_set.spawn(async move {
                let Ok(_permit) = sem_clone.acquire_owned().await else {
                    return false;
                };
                match engine.sync_room_with_peer(&room_clone, &peer).await {
                    Ok(_) => true,
                    Err(e) => {
                        debug!(room_id = %room_id_owned, peer_id = %peer.peer_id, error = %e, "peer unreachable during sync");
                        false
                    }
                }
            });
        }

        let mut synced_peers = 0usize;
        while let Some(res) = join_set.join_next().await {
            if matches!(res, Ok(true)) {
                synced_peers += 1;
            }
        }
        Ok(synced_peers)
    }

    async fn sync_room_with_peer(&self, room: &StoredRoom, peer: &StoredPeer) -> Result<usize, String> {
        let remote_key = PublicKey::from_str(&peer.peer_id)
            .map_err(|e| format!("invalid peer key '{}': {e}", peer.peer_id))?;
        let mut addr = EndpointAddr::new(remote_key);
        if !self.inner.config.disable_relay
            && let Some(ref ru) = peer.relay_url
            && let Ok(parsed) = ru.parse::<RelayUrl>()
        {
            addr = addr.with_relay_url(parsed);
        }
        for s in &peer.direct_addrs {
            if let Ok(sock) = s.parse::<SocketAddr>() {
                addr = addr.with_ip_addr(sock);
            }
        }

        let conn = tokio::time::timeout(
            Duration::from_secs(10),
            self.inner.endpoint.connect(addr, ROOMS_ALPN),
        )
        .await
        .map_err(|_| "P2P connect timed out".to_string())?
        .map_err(|e| format!("iroh connect failed: {e}"))?;

        let conn_kind = classify_connection_kind(&conn);
        let secret = RoomSecret::from_base64(&room.room_secret_b64)?;
        let all_local = self.inner.store.list_ops(&room.room_id).await?;
        let mut session_known_ids: Vec<String> =
            all_local.iter().map(|s| s.op.op_id.clone()).collect();
        let mut session_known_set: HashSet<String> =
            session_known_ids.iter().cloned().collect();

        let peer_known_snapshot: HashSet<String> = {
            let rt = self.inner.runtime.read().await;
            rt.peer_known_op_ids
                .get(&(room.room_id.clone(), peer.peer_id.clone()))
                .cloned()
                .unwrap_or_default()
        };

        let mut local_by_id: HashMap<String, SignedRoomOp> =
            HashMap::with_capacity(all_local.len());
        let mut outbound_queue: Vec<SignedRoomOp> = Vec::new();
        let mut queued_or_sent_ids: HashSet<String> = HashSet::new();
        for signed in all_local {
            if !peer_known_snapshot.contains(&signed.op.op_id) {
                queued_or_sent_ids.insert(signed.op.op_id.clone());
                outbound_queue.push(signed.clone());
            }
            local_by_id.insert(signed.op.op_id.clone(), signed);
        }

        let mut outbound_offset = 0usize;
        let mut total_applied = 0usize;

        for round in 0..MAX_SYNC_ROUNDS_PER_SESSION {
            let req_budget = SYNC_FRAME_OP_BUDGET_BYTES
                .saturating_sub(session_known_ids.len().saturating_mul(44))
                .max(256 * 1024);
            let (push_chunk, next_offset) =
                slice_ops_within_budget(&outbound_queue, outbound_offset, req_budget);
            let pushed_ids: Vec<String> =
                push_chunk.iter().map(|s| s.op.op_id.clone()).collect();

            let req_payload = SyncRequestPayload {
                display_name: self.inner.config.display_name.clone(),
                relay_url: self.active_relay_url(),
                direct_addrs: self.direct_addrs(),
                known_op_ids: session_known_ids.clone(),
                push_ops: push_chunk,
            };
            let req_plain =
                serde_json::to_vec(&req_payload).map_err(|e| format!("encode request: {e}"))?;
            let nonce = random_nonce_24();
            let mac = secret.compute_join_mac(&room.room_id, &self.peer_id(), &nonce);
            let req_env = SyncRequestEnvelope {
                room_id: room.room_id.clone(),
                nonce_b64: URL_SAFE_NO_PAD.encode(nonce),
                mac_hex: data_encoding::HEXLOWER.encode(&mac),
                payload: secret.encrypt(&room.room_id, &req_plain)?,
            };
            let req_bytes = serde_json::to_vec(&req_env)
                .map_err(|e| format!("encode request envelope: {e}"))?;

            let (mut send, mut recv) = match conn.open_bi().await {
                Ok(streams) => streams,
                Err(_) if round > 0 => break,
                Err(e) => return Err(format!("open_bi failed: {e}")),
            };
            write_framed(&mut send, &req_bytes).await?;
            let _ = send.finish();

            let raw_resp = tokio::time::timeout(Duration::from_secs(10), read_framed(&mut recv))
                .await
                .map_err(|_| "P2P sync response timed out".to_string())??;
            let resp_env: SyncResponseEnvelope = serde_json::from_slice(&raw_resp)
                .map_err(|e| format!("invalid sync response: {e}"))?;

            let resp_nonce = decode_nonce_24(&resp_env.nonce_b64)?;
            let resp_mac = decode_mac_32(&resp_env.mac_hex)?;
            if !secret.verify_join_mac(&room.room_id, &peer.peer_id, &resp_nonce, &resp_mac) {
                conn.close(0u32.into(), b"bad-mac");
                return Err("remote peer failed room MAC verification".into());
            }
            let resp_plain = secret.decrypt(&room.room_id, &resp_env.payload)?;
            let resp: SyncResponsePayload = serde_json::from_slice(&resp_plain)
                .map_err(|e| format!("invalid sync response payload: {e}"))?;

            outbound_offset = next_offset;

            if round == 0 {
                let now = Utc::now().timestamp();
                self.inner
                    .store
                    .upsert_peer(&StoredPeer {
                        room_id: room.room_id.clone(),
                        peer_id: peer.peer_id.clone(),
                        display_name: resp.display_name.clone(),
                        relay_url: resp.relay_url.or_else(|| peer.relay_url.clone()),
                        direct_addrs: if resp.direct_addrs.is_empty() {
                            peer.direct_addrs.clone()
                        } else {
                            resp.direct_addrs
                        },
                        last_seen_at: now,
                    })
                    .await?;
            }
            self.record_peer_runtime(
                &room.room_id,
                &peer.peer_id,
                &resp.display_name,
                conn_kind.clone(),
            )
            .await;

            let resp_op_ids: Vec<String> = resp
                .missing_ops
                .iter()
                .map(|s| s.op.op_id.clone())
                .collect();

            {
                let mut rt = self.inner.runtime.write().await;
                let entry = rt
                    .peer_known_op_ids
                    .entry((room.room_id.clone(), peer.peer_id.clone()))
                    .or_default();
                entry.extend(pushed_ids);
                entry.extend(resp_op_ids.iter().cloned());
                for missing_id in &resp.requested_op_ids {
                    entry.remove(missing_id);
                }
            }

            // If the peer explicitly requested local ops we previously thought it had
            // (e.g. after a peer store reset), queue them for the next round.
            for missing_id in resp.requested_op_ids {
                if queued_or_sent_ids.insert(missing_id.clone())
                    && let Some(op) = local_by_id.get(&missing_id)
                {
                    outbound_queue.push(op.clone());
                }
            }

            for id in resp_op_ids {
                if session_known_set.insert(id.clone()) {
                    session_known_ids.push(id);
                }
            }

            let applied = self
                .ingest_remote_ops(&room.room_id, resp.missing_ops)
                .await?;
            total_applied += applied;

            if !resp.has_more && outbound_offset >= outbound_queue.len() {
                break;
            }
        }

        conn.close(0u32.into(), b"sync-done");

        if total_applied > 0 {
            let _ = self.ensure_library_index_fresh().await;
            let _ = self.reconcile_local_playlist(&room.room_id).await;
        }
        Ok(total_applied)
    }

    async fn ingest_remote_ops(
        &self,
        room_id: &str,
        ops: Vec<SignedRoomOp>,
    ) -> Result<usize, String> {
        if ops.is_empty() {
            return Ok(0);
        }
        const MAX_LAMPORT_JUMP: u64 = 1_000_000;
        const MAX_DIRECT_ADDRS: usize = 16;

        let (mut existing_op_ids, mut max_lamport) = self
            .inner
            .store
            .list_op_ids_and_max_lamport(room_id)
            .await?;

        let mut applied = 0usize;
        let now = Utc::now().timestamp();
        for signed in ops {
            // Skip already-persisted ops before running Ed25519 signature verification.
            if existing_op_ids.contains(&signed.op.op_id) {
                continue;
            }
            if signed.op.room_id != room_id {
                warn!(room_id, op_room = %signed.op.room_id, "dropping cross-room op");
                continue;
            }
            if signed.op.clock.peer_id != signed.op.author_peer_id {
                warn!(
                    room_id,
                    op_id = %signed.op.op_id,
                    "dropping op with mismatched clock.peer_id and author_peer_id"
                );
                continue;
            }
            if signed.op.clock.lamport > max_lamport.saturating_add(MAX_LAMPORT_JUMP) {
                warn!(
                    room_id,
                    op_id = %signed.op.op_id,
                    lamport = signed.op.clock.lamport,
                    max_lamport,
                    "dropping op with excessive Lamport clock jump"
                );
                continue;
            }
            if let Err(e) = verify_signed_op(&signed) {
                warn!(room_id, op_id = %signed.op.op_id, error = %e, "dropping op with invalid Ed25519 signature");
                continue;
            }
            if let RoomOpKind::AddTrack { order_key, .. }
            | RoomOpKind::MoveTrack { order_key, .. } = &signed.op.kind
                && !crate::crdt::is_valid_order_key(order_key)
            {
                warn!(
                    room_id,
                    op_id = %signed.op.op_id,
                    "dropping op with invalid fractional order_key"
                );
                continue;
            }
            if let RoomOpKind::AnnouncePeer {
                ref peer_id,
                ref display_name,
                ref relay_url,
                ref direct_addrs,
            } = signed.op.kind
            {
                if peer_id != &signed.op.author_peer_id {
                    warn!(
                        room_id,
                        op_id = %signed.op.op_id,
                        "dropping spoofed AnnouncePeer targeting another peer_id"
                    );
                    continue;
                }
                if peer_id != &self.peer_id() {
                    let bounded_addrs: Vec<String> = direct_addrs
                        .iter()
                        .take(MAX_DIRECT_ADDRS)
                        .cloned()
                        .collect();
                    let _ = self
                        .inner
                        .store
                        .upsert_peer(&StoredPeer {
                            room_id: room_id.to_string(),
                            peer_id: peer_id.clone(),
                            display_name: display_name.clone(),
                            relay_url: relay_url.clone(),
                            direct_addrs: bounded_addrs,
                            last_seen_at: now,
                        })
                        .await;
                }
            }
            if self.inner.store.insert_op(&signed).await? {
                existing_op_ids.insert(signed.op.op_id.clone());
                max_lamport = max_lamport.max(signed.op.clock.lamport);
                applied += 1;
            }
        }
        Ok(applied)
    }

    async fn record_peer_runtime(
        &self,
        room_id: &str,
        peer_id: &str,
        display_name: &str,
        connection_kind: String,
    ) {
        let mut rt = self.inner.runtime.write().await;
        rt.peer_status.insert(
            (room_id.to_string(), peer_id.to_string()),
            PeerRuntimeStatus {
                peer_id: peer_id.to_string(),
                display_name: display_name.to_string(),
                connection_kind,
                last_synced_at: Utc::now().timestamp(),
            },
        );
    }

    // -------------------------------------------------------------------------
    // Local Resonance Server REST + WebSocket Bridge
    // -------------------------------------------------------------------------

    pub async fn refresh_library_index(&self) -> Result<usize, String> {
        let _refresh_guard = self.inner.library_refresh_lock.lock().await;
        self.refresh_library_index_locked().await
    }

    /// Ensure the local `LibraryIndex` is populated and fresher than `LIBRARY_INDEX_TTL`
    /// unless invalidated by a server scan/sync event. Coalesces concurrent refreshes.
    pub async fn ensure_library_index_fresh(&self) -> Result<(), String> {
        {
            let rt = self.inner.runtime.read().await;
            if !rt.library_index_dirty
                && rt
                    .library_index_loaded_at
                    .is_some_and(|loaded| loaded.elapsed() < LIBRARY_INDEX_TTL)
            {
                return Ok(());
            }
        }
        let _refresh_guard = self.inner.library_refresh_lock.lock().await;
        {
            let rt = self.inner.runtime.read().await;
            if !rt.library_index_dirty
                && rt
                    .library_index_loaded_at
                    .is_some_and(|loaded| loaded.elapsed() < LIBRARY_INDEX_TTL)
            {
                return Ok(());
            }
        }
        self.refresh_library_index_locked().await.map(|_| ())
    }

    async fn mark_library_index_dirty(&self) {
        let mut rt = self.inner.runtime.write().await;
        rt.library_index_dirty = true;
    }

    async fn refresh_library_index_locked(&self) -> Result<usize, String> {
        let mut all_tracks: Vec<Track> = Vec::new();
        let mut offset = 0i64;
        const PAGE: i64 = 500;
        loop {
            let page = self
                .inner
                .resonance
                .list_tracks(PAGE, offset)
                .await
                .map_err(|e| format!("fetch tracks from resonance-server: {e}"))?;
            let count = page.len() as i64;
            all_tracks.extend(page);
            if count < PAGE {
                break;
            }
            offset += count;
        }

        let mut enrichments: HashMap<String, TrackEnrichmentRecord> = HashMap::new();
        if all_tracks.len() <= 2_000 {
            let sem = Arc::new(tokio::sync::Semaphore::new(4));
            let mut join_set = tokio::task::JoinSet::new();
            for t in &all_tracks {
                let tid = t.id.clone();
                let client = self.inner.resonance.clone();
                let sem_clone = Arc::clone(&sem);
                join_set.spawn(async move {
                    let Ok(_permit) = sem_clone.acquire_owned().await else {
                        return None;
                    };
                    client.get_track_enrichment(&tid).await.ok().flatten().map(|e| (tid, e))
                });
            }
            while let Some(res) = join_set.join_next().await {
                if let Ok(Some((tid, enr))) = res {
                    enrichments.insert(tid, enr);
                }
            }
        }

        let count = all_tracks.len();
        let index = tokio::task::spawn_blocking(move || LibraryIndex::build(all_tracks, enrichments))
            .await
            .map_err(|e| format!("library index build failed: {e}"))?;
        let mut rt = self.inner.runtime.write().await;
        rt.library_index = index;
        rt.library_index_loaded_at = Some(Instant::now());
        rt.library_index_dirty = false;
        Ok(count)
    }

    /// Materialize a Room's CRDT state into a real server-side Resonance playlist
    /// containing every track matched against the local Resonance library in exact room order.
    pub async fn reconcile_local_playlist(&self, room_id: &str) -> Result<(), String> {
        let _reconcile_guard = self.inner.reconcile_lock.lock().await;
        let Some(room) = self.inner.store.get_room(room_id).await? else {
            return Ok(());
        };
        let Some(state) = self.inner.store.load_room_state(room_id).await? else {
            return Ok(());
        };

        let matched_pairs: Vec<(String, String)> = {
            let rt = self.inner.runtime.read().await;
            state
                .visible_entries()
                .into_iter()
                .filter_map(|entry| {
                    rt.library_index
                        .match_descriptor(&entry.track)
                        .map(|m| (entry.entry_id.clone(), m.track.id))
                })
                .collect()
        };
        let desired_track_ids: Vec<String> = matched_pairs.iter().map(|(_, tid)| tid.clone()).collect();

        let playlist_id = match room.local_playlist_id {
            Some(ref existing_id) if self.inner.resonance.get_playlist(existing_id).await.is_ok() => {
                existing_id.clone()
            }
            _ => {
                let room_short: String = room_id.chars().take(8).collect();
                let desc = state
                    .description
                    .clone()
                    .unwrap_or_else(|| format!("Collaborative Room ({room_short})"));
                let created = self
                    .inner
                    .resonance
                    .create_playlist(CreatePlaylistRequest {
                        name: state.name.clone(),
                        description: Some(desc),
                        track_ids: desired_track_ids.clone(),
                    })
                    .await
                    .map_err(|e| format!("create linked Resonance playlist: {e}"))?;
                self.inner
                    .store
                    .set_local_playlist_id(room_id, Some(&created.id))
                    .await?;
                let mut rt = self.inner.runtime.write().await;
                rt.last_materialized_tracks
                    .insert(created.id.clone(), desired_track_ids);
                rt.last_materialized_entries
                    .insert(created.id.clone(), matched_pairs);
                return Ok(());
            }
        };

        {
            let mut rt = self.inner.runtime.write().await;
            rt.reconciling_playlists.insert(playlist_id.clone());
        }

        let res = async {
            let detail = self
                .inner
                .resonance
                .get_playlist(&playlist_id)
                .await
                .map_err(|e| e.to_string())?;

            if detail.playlist.name != state.name {
                let _ = self
                    .inner
                    .resonance
                    .update_playlist(
                        &playlist_id,
                        UpdatePlaylistRequest {
                            name: Some(state.name.clone()),
                            description: state.description.clone(),
                        },
                    )
                    .await;
            }

            let current_track_ids: Vec<String> =
                detail.items.iter().map(|i| i.track.id.clone()).collect();
            if current_track_ids != desired_track_ids {
                // Diff-based reconciliation: delete only removed items, append only newly added
                // tracks, and send a single reorder request only when final ordering differs.
                let mut desired_quota: HashMap<&str, usize> =
                    HashMap::with_capacity(desired_track_ids.len());
                for tid in &desired_track_ids {
                    *desired_quota.entry(tid.as_str()).or_insert(0) += 1;
                }

                let mut to_remove: Vec<String> = Vec::new();
                let mut kept_counts: HashMap<String, usize> = HashMap::new();
                let mut current_items: Vec<(String, String)> =
                    Vec::with_capacity(detail.items.len());
                for item in &detail.items {
                    if let Some(rem) = desired_quota.get_mut(item.track.id.as_str())
                        && *rem > 0
                    {
                        *rem -= 1;
                        *kept_counts.entry(item.track.id.clone()).or_insert(0) += 1;
                        current_items.push((item.item_id.clone(), item.track.id.clone()));
                    } else {
                        to_remove.push(item.item_id.clone());
                    }
                }

                for item_id in &to_remove {
                    self.inner
                        .resonance
                        .remove_playlist_item(&playlist_id, item_id)
                        .await
                        .map_err(|e| format!("remove playlist item '{item_id}': {e}"))?;
                }

                let mut to_add: Vec<String> = Vec::new();
                for tid in &desired_track_ids {
                    if let Some(kept) = kept_counts.get_mut(tid.as_str())
                        && *kept > 0
                    {
                        *kept -= 1;
                    } else {
                        to_add.push(tid.clone());
                    }
                }

                if !to_add.is_empty() {
                    let updated = self
                        .inner
                        .resonance
                        .add_playlist_tracks(
                            &playlist_id,
                            AddPlaylistTracksRequest {
                                track_ids: to_add,
                                ..Default::default()
                            },
                        )
                        .await
                        .map_err(|e| format!("add playlist tracks: {e}"))?;
                    current_items = updated
                        .items
                        .into_iter()
                        .map(|i| (i.item_id, i.track.id))
                        .collect();
                }

                let order_matches = current_items.len() == desired_track_ids.len()
                    && current_items
                        .iter()
                        .zip(desired_track_ids.iter())
                        .all(|((_, cur_tid), want_tid)| cur_tid == want_tid);
                if !order_matches && !current_items.is_empty() {
                    let mut queues: HashMap<&str, VecDeque<&str>> =
                        HashMap::with_capacity(current_items.len());
                    for (iid, tid) in &current_items {
                        queues
                            .entry(tid.as_str())
                            .or_default()
                            .push_back(iid.as_str());
                    }
                    let mut ordered_item_ids: Vec<String> =
                        Vec::with_capacity(current_items.len());
                    for want_tid in &desired_track_ids {
                        if let Some(iid) = queues
                            .get_mut(want_tid.as_str())
                            .and_then(VecDeque::pop_front)
                        {
                            ordered_item_ids.push(iid.to_string());
                        }
                    }
                    if ordered_item_ids.len() == current_items.len() {
                        self.inner
                            .resonance
                            .reorder_playlist(&playlist_id, ordered_item_ids)
                            .await
                            .map_err(|e| format!("reorder playlist: {e}"))?;
                    }
                }
            }

            let mut rt = self.inner.runtime.write().await;
            rt.last_materialized_tracks
                .insert(playlist_id.clone(), desired_track_ids);
            rt.last_materialized_entries
                .insert(playlist_id.clone(), matched_pairs);
            Ok::<(), String>(())
        }
        .await;

        {
            let mut rt = self.inner.runtime.write().await;
            rt.reconciling_playlists.remove(&playlist_id);
        }
        res
    }

    /// Watch `resonance-server`'s WebSocket event stream so edits made to a room's linked
    /// playlist in Resonance GUI or CLI automatically propagate as signed P2P CRDT ops.
    fn spawn_resonance_event_bridge(&self) -> tokio::task::JoinHandle<()> {
        let engine = self.clone();
        tokio::spawn(async move {
            let mut rx = engine.inner.resonance.spawn_event_listener();
            while let Some(ev) = rx.recv().await {
                match ev {
                    ServerEvent::PlaylistUpdated { playlist } => {
                        if let Err(e) = engine.handle_local_playlist_updated(&playlist.id).await {
                            debug!(playlist_id = %playlist.id, error = %e, "local playlist sync check failed");
                        }
                    }
                    ServerEvent::LibraryScanCompleted { .. } => {
                        engine.mark_library_index_dirty().await;
                        if engine.refresh_library_index().await.is_ok()
                            && let Ok(rooms) = engine.inner.store.list_rooms().await
                        {
                            for r in rooms {
                                let _ = engine.reconcile_local_playlist(&r.room_id).await;
                            }
                        }
                    }
                    ServerEvent::PluginSourceSyncUpdated { status }
                        if status.state == PluginSourceSyncState::Completed =>
                    {
                        engine.mark_library_index_dirty().await;
                        if engine.refresh_library_index().await.is_ok()
                            && let Ok(rooms) = engine.inner.store.list_rooms().await
                        {
                            for r in rooms {
                                let _ = engine.reconcile_local_playlist(&r.room_id).await;
                            }
                        }
                    }
                    ServerEvent::EventsLagged { .. } => {
                        engine.mark_library_index_dirty().await;
                    }
                    _ => {}
                }
            }
        })
    }

    async fn handle_local_playlist_updated(&self, local_playlist_id: &str) -> Result<(), String> {
        let _reconcile_guard = self.inner.reconcile_lock.lock().await;
        {
            let rt = self.inner.runtime.read().await;
            if rt.reconciling_playlists.contains(local_playlist_id) {
                return Ok(());
            }
        }

        let rooms = self.inner.store.list_rooms().await?;
        let Some(room) = rooms
            .into_iter()
            .find(|r| r.local_playlist_id.as_deref() == Some(local_playlist_id))
        else {
            return Ok(());
        };

        let detail = self
            .inner
            .resonance
            .get_playlist(local_playlist_id)
            .await
            .map_err(|e| e.to_string())?;
        let new_track_ids: Vec<String> = detail.items.iter().map(|i| i.track.id.clone()).collect();

        let (prev_track_ids, prev_pairs) = {
            let rt = self.inner.runtime.read().await;
            (
                rt.last_materialized_tracks
                    .get(local_playlist_id)
                    .cloned()
                    .unwrap_or_default(),
                rt.last_materialized_entries
                    .get(local_playlist_id)
                    .cloned()
                    .unwrap_or_default(),
            )
        };

        let room_lock = self.room_mutation_lock(&room.room_id).await;
        let emitted_any = {
            let _room_guard = room_lock.lock().await;
            let mut state = self
                .inner
                .store
                .load_room_state(&room.room_id)
                .await?
                .ok_or_else(|| "room state missing".to_string())?;

            let mut emitted = Vec::new();
            if detail.playlist.name != state.name {
                let op = self.make_signed_op(
                    &room.room_id,
                    &mut state,
                    RoomOpKind::SetMetadata {
                        name: Some(detail.playlist.name.clone()),
                        description: detail.playlist.description.clone(),
                    },
                )?;
                state.apply(&op.op);
                emitted.push(op);
            }

            if new_track_ids != prev_track_ids {
                // Pair surviving local tracks with their previous entry_ids (preserving order & duplicates)
                let mut available_by_track: HashMap<String, Vec<String>> = HashMap::new();
                for (eid, tid) in &prev_pairs {
                    available_by_track
                        .entry(tid.clone())
                        .or_default()
                        .push(eid.clone());
                }

                let mut retained_entry_ids: HashSet<String> = HashSet::new();
                let mut desired_order: Vec<(Option<String>, Track)> =
                    Vec::with_capacity(detail.items.len());
                for item in &detail.items {
                    let reused = available_by_track.get_mut(&item.track.id).and_then(|q| {
                        if q.is_empty() {
                            None
                        } else {
                            Some(q.remove(0))
                        }
                    });
                    if let Some(ref eid) = reused {
                        retained_entry_ids.insert(eid.clone());
                    }
                    desired_order.push((reused, item.track.clone()));
                }

                // Emit DeleteTrack for any previously matched entry removed locally
                for (eid, _) in &prev_pairs {
                    if !retained_entry_ids.contains(eid) {
                        let op = self.make_signed_op(
                            &room.room_id,
                            &mut state,
                            RoomOpKind::DeleteTrack {
                                entry_id: eid.clone(),
                            },
                        )?;
                        state.apply(&op.op);
                        emitted.push(op);
                    }
                }

                // Emit AddTrack / MoveTrack to match the new local ordering cleanly
                let mut prev_key: Option<String> = None;
                let mut updated_pairs: Vec<(String, String)> = Vec::new();
                for (existing_eid, track) in desired_order {
                    match existing_eid {
                        Some(eid) => {
                            let current_key = state
                                .entries
                                .get(&eid)
                                .map(|e| e.order_key.clone())
                                .unwrap_or_default();
                            let needs_move = prev_key
                                .as_deref()
                                .is_some_and(|pk| current_key.as_str() <= pk);
                            let key = if needs_move {
                                let next_k = order_key_between(prev_key.as_deref(), None);
                                let op = self.make_signed_op(
                                    &room.room_id,
                                    &mut state,
                                    RoomOpKind::MoveTrack {
                                        entry_id: eid.clone(),
                                        order_key: next_k.clone(),
                                    },
                                )?;
                                state.apply(&op.op);
                                emitted.push(op);
                                next_k
                            } else {
                                current_key
                            };
                            prev_key = Some(key);
                            updated_pairs.push((eid, track.id));
                        }
                        None => {
                            let descriptor = {
                                let rt = self.inner.runtime.read().await;
                                rt.library_index.descriptor_for_track(&track)
                            };
                            let key = order_key_between(prev_key.as_deref(), None);
                            let new_eid = Uuid::new_v4().to_string();
                            let op = self.make_signed_op(
                                &room.room_id,
                                &mut state,
                                RoomOpKind::AddTrack {
                                    entry_id: new_eid.clone(),
                                    track: descriptor,
                                    order_key: key.clone(),
                                    added_by: self.inner.config.display_name.clone(),
                                    added_at: Utc::now().timestamp(),
                                },
                            )?;
                            state.apply(&op.op);
                            emitted.push(op);
                            prev_key = Some(key);
                            updated_pairs.push((new_eid, track.id));
                        }
                    }
                }

                let mut rt = self.inner.runtime.write().await;
                rt.last_materialized_tracks
                    .insert(local_playlist_id.to_string(), new_track_ids);
                rt.last_materialized_entries
                    .insert(local_playlist_id.to_string(), updated_pairs);
            }

            if !emitted.is_empty() {
                for op in &emitted {
                    self.inner.store.insert_op(op).await?;
                }
                true
            } else {
                false
            }
        };

        if emitted_any {
            drop(_reconcile_guard);
            let _ = self.sync_room_with_all_peers(&room.room_id).await;
        }
        Ok(())
    }

    fn spawn_periodic_sync_loop(&self) -> tokio::task::JoinHandle<()> {
        let engine = self.clone();
        let interval = Duration::from_secs(engine.inner.config.sync_interval_secs.max(5));
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if let Ok(rooms) = engine.inner.store.list_rooms().await {
                    for room in rooms {
                        let _ = engine.sync_room_with_all_peers(&room.room_id).await;
                    }
                }
            }
        })
    }
}

/// Build a `rustls` crypto provider that strictly requires the post-quantum hybrid
/// `X25519MLKEM768` key exchange group on every TLS/QUIC connection (peers, relays,
/// and DNS/Pkarr), rejecting any classical-only fallback such as plain `X25519`.
fn pq_only_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    // `rustls::crypto::ring::default_provider()` is deprecated solely because `ring`
    // lacks built-in PQ key exchange; we explicitly replace `kx_groups` with
    // `noq`'s pure-Rust `X25519MLKEM768` hybrid group so no classical fallback exists.
    #[allow(deprecated)]
    let base = rustls::crypto::ring::default_provider();
    Arc::new(rustls::crypto::CryptoProvider {
        kx_groups: vec![noq::crypto::rustls::X25519MLKEM768],
        ..base
    })
}

fn classify_connection_kind(conn: &iroh::endpoint::Connection) -> String {
    let mut saw_relay = false;
    for path in &conn.paths() {
        if path.is_selected() {
            if path.is_ip() {
                return "direct_p2p".into();
            }
            if path.is_relay() {
                saw_relay = true;
            }
        }
    }
    if saw_relay {
        "relayed_encrypted".into()
    } else {
        "direct_p2p".into()
    }
}

async fn write_framed(send: &mut iroh::endpoint::SendStream, payload: &[u8]) -> Result<(), String> {
    if payload.len() > MAX_WIRE_FRAME_BYTES {
        return Err("wire frame exceeds maximum allowed size".into());
    }
    let len = (payload.len() as u32).to_be_bytes();
    send.write_all(&len)
        .await
        .map_err(|e| format!("write frame length: {e}"))?;
    send.write_all(payload)
        .await
        .map_err(|e| format!("write frame body: {e}"))?;
    Ok(())
}

async fn read_framed(recv: &mut iroh::endpoint::RecvStream) -> Result<Vec<u8>, String> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf)
        .await
        .map_err(|e| format!("read frame length: {e}"))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_WIRE_FRAME_BYTES {
        return Err(format!("invalid frame length {len}"));
    }
    let mut buf = Vec::with_capacity(len.min(64 * 1024));
    let mut chunk = [0u8; 16 * 1024];
    while buf.len() < len {
        let want = (len - buf.len()).min(chunk.len());
        match recv
            .read(&mut chunk[..want])
            .await
            .map_err(|e| format!("read frame body: {e}"))?
        {
            Some(0) | None => return Err("unexpected EOF while reading frame body".into()),
            Some(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    Ok(buf)
}

fn decode_nonce_24(b64: &str) -> Result<[u8; 24], String> {
    let raw = URL_SAFE_NO_PAD
        .decode(b64.trim())
        .map_err(|e| format!("invalid nonce base64: {e}"))?;
    raw.try_into()
        .map_err(|_| "invalid nonce length (expected 24 bytes)".to_string())
}

fn decode_mac_32(hex_str: &str) -> Result<[u8; 32], String> {
    let raw = data_encoding::HEXLOWER_PERMISSIVE
        .decode(hex_str.trim().as_bytes())
        .map_err(|e| format!("invalid mac hex: {e}"))?;
    raw.try_into()
        .map_err(|_| "invalid mac length (expected 32 bytes)".to_string())
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn estimate_signed_op_wire_bytes(op: &SignedRoomOp) -> usize {
    let mut counter = CountingWriter(0);
    if serde_json::to_writer(&mut counter, op).is_ok() {
        counter.0.saturating_add(2)
    } else {
        512
    }
}

fn slice_ops_within_budget(
    ops: &[SignedRoomOp],
    start_idx: usize,
    max_bytes: usize,
) -> (Vec<SignedRoomOp>, usize) {
    if start_idx >= ops.len() {
        return (Vec::new(), ops.len());
    }
    let mut out = Vec::new();
    let mut used = 0usize;
    let mut idx = start_idx;
    while idx < ops.len() {
        let est = estimate_signed_op_wire_bytes(&ops[idx]);
        if !out.is_empty() && used.saturating_add(est) > max_bytes {
            break;
        }
        used = used.saturating_add(est);
        out.push(ops[idx].clone());
        idx += 1;
    }
    (out, idx)
}

fn take_ops_within_budget(ops: Vec<SignedRoomOp>, max_bytes: usize) -> (Vec<SignedRoomOp>, bool) {
    if ops.is_empty() {
        return (Vec::new(), false);
    }
    let total = ops.len();
    let mut out = Vec::new();
    let mut used = 0usize;
    for op in ops {
        let est = estimate_signed_op_wire_bytes(&op);
        if !out.is_empty() && used.saturating_add(est) > max_bytes {
            return (out, true);
        }
        used = used.saturating_add(est);
        out.push(op);
    }
    let has_more = out.len() < total;
    (out, has_more)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pq_only_crypto_provider_offers_only_x25519mlkem768() {
        let provider = pq_only_crypto_provider();
        assert_eq!(provider.kx_groups.len(), 1);
        assert_eq!(
            provider.kx_groups[0].name(),
            rustls::NamedGroup::X25519MLKEM768
        );
    }

    #[tokio::test]
    async fn test_ingest_remote_ops_rejects_invalid_order_keys_bad_sigs_and_spoofed_peers() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = RoomsEngine::start(RoomsConfig {
            resonance_server_url: "http://127.0.0.1:1".into(),
            display_name: "Host".into(),
            data_dir: tmp.path().to_path_buf(),
            disable_relay: true,
            sync_interval_secs: 60,
            ..Default::default()
        })
        .await
        .unwrap();

        let secret = RoomSecret::generate();
        let room_id = "room-sec-test";
        let now = Utc::now().timestamp();
        engine
            .inner
            .store
            .upsert_room(&StoredRoom {
                room_id: room_id.into(),
                name: "Sec Test".into(),
                description: None,
                room_secret_b64: secret.to_base64(),
                local_playlist_id: None,
                relay_url: None,
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();

        let author = SecretKey::generate();
        let author_id = author.public().to_string();
        let victim_id = SecretKey::generate().public().to_string();

        let mk_track = || PortableTrackDescriptor {
            title: "Track".into(),
            artist: "Artist".into(),
            album: None,
            duration_ms: 180_000,
            track_number: Some(1),
            year: Some(2020),
            isrc: None,
            musicbrainz_recording_id: None,
        };

        let make_signed = |op_id: &str, lamport: u64, kind: RoomOpKind| {
            sign_room_op(
                &author,
                RoomOp {
                    op_id: op_id.into(),
                    room_id: room_id.into(),
                    clock: crate::crdt::OpClock {
                        lamport,
                        peer_id: author_id.clone(),
                    },
                    author_peer_id: author_id.clone(),
                    kind,
                },
            )
            .unwrap()
        };

        // Invalid order keys ("a0", "", 300-char string)
        let bad_trailing_zero = make_signed(
            "op-bad-zero",
            1,
            RoomOpKind::AddTrack {
                entry_id: "e-bad1".into(),
                track: mk_track(),
                order_key: "a0".into(),
                added_by: "Mallory".into(),
                added_at: now,
            },
        );
        let bad_empty_key = make_signed(
            "op-bad-empty",
            2,
            RoomOpKind::AddTrack {
                entry_id: "e-bad2".into(),
                track: mk_track(),
                order_key: "".into(),
                added_by: "Mallory".into(),
                added_at: now,
            },
        );
        let bad_long_key = make_signed(
            "op-bad-long",
            3,
            RoomOpKind::MoveTrack {
                entry_id: "e-bad3".into(),
                order_key: "a".repeat(300),
            },
        );

        // Tampered Ed25519 signature
        let mut bad_sig = make_signed(
            "op-bad-sig",
            4,
            RoomOpKind::AddTrack {
                entry_id: "e-sig".into(),
                track: mk_track(),
                order_key: "V".into(),
                added_by: "Mallory".into(),
                added_at: now,
            },
        );
        bad_sig.signature_hex = "00".repeat(64);

        // Spoofed AnnouncePeer (peer_id != author_peer_id)
        let spoofed_announce = make_signed(
            "op-spoof-peer",
            5,
            RoomOpKind::AnnouncePeer {
                peer_id: victim_id,
                display_name: "Impostor".into(),
                relay_url: None,
                direct_addrs: vec!["10.0.0.1:1234".into()],
            },
        );

        // Excessive Lamport jump
        let huge_lamport = make_signed(
            "op-huge-lamport",
            50_000_000,
            RoomOpKind::AddTrack {
                entry_id: "e-jump".into(),
                track: mk_track(),
                order_key: "W".into(),
                added_by: "Mallory".into(),
                added_at: now,
            },
        );

        // One valid op to confirm legitimate ops still apply
        let good_op = make_signed(
            "op-valid",
            6,
            RoomOpKind::AddTrack {
                entry_id: "e-good".into(),
                track: mk_track(),
                order_key: "V".into(),
                added_by: "Alice".into(),
                added_at: now,
            },
        );

        let applied = engine
            .ingest_remote_ops(
                room_id,
                vec![
                    bad_trailing_zero,
                    bad_empty_key,
                    bad_long_key,
                    bad_sig,
                    spoofed_announce,
                    huge_lamport,
                    good_op,
                ],
            )
            .await
            .unwrap();
        assert_eq!(applied, 1, "only the single valid op must be accepted");

        let state = engine.inner.store.load_room_state(room_id).await.unwrap().unwrap();
        assert_eq!(state.visible_entries().len(), 1);
        assert_eq!(state.visible_entries()[0].entry_id, "e-good");
        assert!(engine.inner.store.list_peers(room_id).await.unwrap().is_empty());

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn test_concurrent_local_room_mutations_keep_monotonic_lamport_clocks() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = RoomsConfig {
            data_dir: dir.path().to_path_buf(),
            resonance_server_url: "http://127.0.0.1:1".into(),
            resonance_auth_token: None,
            api_auth_token: None,
            display_name: "Alice".into(),
            relay_url: None,
            disable_relay: true,
            sync_interval_secs: 3600,
        };
        let engine = RoomsEngine::start(cfg).await.unwrap();
        let created = engine
            .create_room("Concurrent Room", Some("Lamport stress"))
            .await
            .unwrap();
        let room_id = created.summary.room_id.clone();

        let mut tasks = Vec::new();
        for i in 0..16u32 {
            let eng = engine.clone();
            let rid = room_id.clone();
            tasks.push(tokio::spawn(async move {
                eng.add_descriptor_to_room(
                    &rid,
                    PortableTrackDescriptor {
                        title: format!("Track {i}"),
                        artist: "Artist".into(),
                        album: Some("Album".into()),
                        duration_ms: 180_000,
                        track_number: Some(i + 1),
                        year: Some(2025),
                        isrc: None,
                        musicbrainz_recording_id: None,
                    },
                )
                .await
            }));
        }
        for t in tasks {
            t.await.unwrap().unwrap();
        }

        let ops = engine.inner.store.list_ops(&room_id).await.unwrap();
        let mut my_lamports: Vec<u64> = ops
            .iter()
            .filter(|o| o.op.author_peer_id == engine.peer_id())
            .map(|o| o.op.clock.lamport)
            .collect();
        let total = my_lamports.len();
        my_lamports.sort_unstable();
        my_lamports.dedup();
        assert_eq!(
            my_lamports.len(),
            total,
            "concurrent local room mutations must never emit duplicate Lamport timestamps"
        );
        let state = engine
            .inner
            .store
            .load_room_state(&room_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.visible_entries().len(), 16);

        engine.shutdown().await;
    }

    #[tokio::test]
    async fn test_ingest_remote_ops_skips_duplicate_op_id_without_reverify() {
        let dir = tempfile::tempdir().unwrap();
        let engine = RoomsEngine::start(RoomsConfig {
            resonance_server_url: "http://127.0.0.1:1".into(),
            display_name: "Verifier".into(),
            data_dir: dir.path().to_path_buf(),
            disable_relay: true,
            sync_interval_secs: 3600,
            ..Default::default()
        })
        .await
        .unwrap();

        let room = engine.create_room("Dedup Room", None).await.unwrap();
        let room_id = room.summary.room_id;

        let author = SecretKey::generate();
        let author_id = author.public().to_string();
        let valid_op = sign_room_op(
            &author,
            RoomOp {
                op_id: "op-dedup-1".into(),
                room_id: room_id.clone(),
                clock: crate::crdt::OpClock {
                    lamport: 10,
                    peer_id: author_id.clone(),
                },
                author_peer_id: author_id,
                kind: RoomOpKind::AddTrack {
                    entry_id: "e-dedup".into(),
                    track: PortableTrackDescriptor {
                        title: "Dedup Track".into(),
                        artist: "Artist".into(),
                        album: None,
                        duration_ms: 120_000,
                        track_number: Some(1),
                        year: Some(2024),
                        isrc: None,
                        musicbrainz_recording_id: None,
                    },
                    order_key: "V".into(),
                    added_by: "Peer".into(),
                    added_at: Utc::now().timestamp(),
                },
            },
        )
        .unwrap();

        assert_eq!(
            engine
                .ingest_remote_ops(&room_id, vec![valid_op.clone()])
                .await
                .unwrap(),
            1
        );

        // Corrupt the signature while keeping the same op_id; fast-path skip must ignore it
        // cleanly without re-verifying or throwing errors, and returning 0 applied.
        let mut tampered_dup = valid_op;
        tampered_dup.signature_hex = "ff".repeat(64);
        assert_eq!(
            engine
                .ingest_remote_ops(&room_id, vec![tampered_dup])
                .await
                .unwrap(),
            0
        );

        engine.shutdown().await;
    }

    #[test]
    fn test_wire_budget_chunking_splits_large_op_batches_cleanly() {
        let author = SecretKey::generate();
        let author_id = author.public().to_string();
        let mut ops = Vec::new();
        for i in 0..25u64 {
            ops.push(
                sign_room_op(
                    &author,
                    RoomOp {
                        op_id: format!("op-{i:03}"),
                        room_id: "room-chunk".into(),
                        clock: crate::crdt::OpClock {
                            lamport: i + 1,
                            peer_id: author_id.clone(),
                        },
                        author_peer_id: author_id.clone(),
                        kind: RoomOpKind::AddTrack {
                            entry_id: format!("entry-{i:03}"),
                            track: PortableTrackDescriptor {
                                title: format!("Chunked Track {i} {}", "x".repeat(120)),
                                artist: "Artist".into(),
                                album: Some("Album".into()),
                                duration_ms: 180_000,
                                track_number: Some(i as u32 + 1),
                                year: Some(2025),
                                isrc: None,
                                musicbrainz_recording_id: None,
                            },
                            order_key: format!("V{}", (b'a' + (i % 25) as u8) as char),
                            added_by: "Alice".into(),
                            added_at: 1000,
                        },
                    },
                )
                .unwrap(),
            );
        }

        // Small budget must split ops into multiple chunks while guaranteeing forward progress.
        let mut offset = 0usize;
        let mut reassembled = Vec::new();
        let mut chunks = 0usize;
        while offset < ops.len() {
            let (chunk, next) = slice_ops_within_budget(&ops, offset, 2_000);
            assert!(!chunk.is_empty(), "must always make forward progress");
            assert!(next > offset);
            reassembled.extend(chunk.into_iter().map(|s| s.op.op_id));
            offset = next;
            chunks += 1;
        }
        assert!(chunks >= 3, "expected >=3 chunks under 2KB budget, got {chunks}");
        let expected: Vec<String> = ops.iter().map(|s| s.op.op_id.clone()).collect();
        assert_eq!(reassembled, expected);

        // Responder budget helper signals `has_more = true` when truncated, `false` when complete.
        let (first_batch, has_more) = take_ops_within_budget(ops.clone(), 2_000);
        assert!(has_more);
        assert!(!first_batch.is_empty() && first_batch.len() < ops.len());
        let (all_batch, has_more_all) = take_ops_within_budget(ops.clone(), 1024 * 1024);
        assert!(!has_more_all);
        assert_eq!(all_batch.len(), ops.len());
    }

    #[tokio::test]
    async fn test_p2p_delta_sync_and_peer_reset_recovery() {
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let alice = RoomsEngine::start(RoomsConfig {
            resonance_server_url: "http://127.0.0.1:1".into(),
            display_name: "Alice".into(),
            data_dir: dir_a.path().to_path_buf(),
            disable_relay: true,
            sync_interval_secs: 3600,
            ..Default::default()
        })
        .await
        .unwrap();
        let bob = RoomsEngine::start(RoomsConfig {
            resonance_server_url: "http://127.0.0.1:1".into(),
            display_name: "Bob".into(),
            data_dir: dir_b.path().to_path_buf(),
            disable_relay: true,
            sync_interval_secs: 3600,
            ..Default::default()
        })
        .await
        .unwrap();

        let created = alice.create_room("Delta Sync Room", None).await.unwrap();
        let room_id = created.summary.room_id.clone();
        for i in 0..10u32 {
            alice
                .add_descriptor_to_room(
                    &room_id,
                    PortableTrackDescriptor {
                        title: format!("Initial Track {i}"),
                        artist: "Artist".into(),
                        album: None,
                        duration_ms: 180_000,
                        track_number: Some(i + 1),
                        year: Some(2024),
                        isrc: None,
                        musicbrainz_recording_id: None,
                    },
                )
                .await
                .unwrap();
        }

        let invite = alice.get_room_detail(&room_id).await.unwrap().summary.invite_uri;
        let bob_joined = bob.join_room(&invite).await.unwrap();
        assert_eq!(bob_joined.entries.len(), 10);

        // Alice now tracks Bob's known op IDs; adding 1 more track pushes only the delta.
        alice
            .add_descriptor_to_room(
                &room_id,
                PortableTrackDescriptor {
                    title: "Delta Track 11".into(),
                    artist: "Artist".into(),
                    album: None,
                    duration_ms: 200_000,
                    track_number: Some(11),
                    year: Some(2025),
                    isrc: None,
                    musicbrainz_recording_id: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(bob.get_room_detail(&room_id).await.unwrap().entries.len(), 11);

        // Simulate Bob losing a room op (or stale peer_known_op_ids on Alice): clear Bob's room
        // and rejoin without initiating from Bob, then let Alice initiate sync. Bob's
        // `requested_op_ids` must automatically cause Alice to resend the missing ops.
        let bob_room = bob.inner.store.get_room(&room_id).await.unwrap().unwrap();
        bob.leave_room(&room_id).await.unwrap();
        bob.inner.store.upsert_room(&bob_room).await.unwrap();
        assert!(bob.inner.store.list_ops(&room_id).await.unwrap().is_empty());

        let synced = alice.sync_room_with_all_peers(&room_id).await.unwrap();
        assert_eq!(synced, 1);
        assert_eq!(
            bob.get_room_detail(&room_id).await.unwrap().entries.len(),
            11,
            "peer missing ops must automatically recover via requested_op_ids even when initiator cached peer_known_op_ids"
        );

        alice.shutdown().await;
        bob.shutdown().await;
    }
}

