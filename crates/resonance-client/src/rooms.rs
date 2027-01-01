//! Lightweight HTTP client for talking to the optional standalone `resonance-rooms`
//! companion daemon (`http://127.0.0.1:8767` by default) without pulling any P2P
//! networking dependencies into `resonance-server` or `resonance-gui`.

use reqwest::Client;
use resonance_core::{ResonanceError, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

fn default_rooms_api_version() -> u32 {
    resonance_core::ROOMS_API_VERSION
}

/// Health and P2P network status returned by `GET /api/v1/status` on `resonance-rooms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomsDaemonStatus {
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

/// Live connection status of a peer participating in a collaborative room.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomPeerStatus {
    pub peer_id: String,
    pub display_name: String,
    pub connection_kind: String,
    pub last_synced_at: i64,
}

/// Summary view of a joined collaborative room playlist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollaborativeRoomSummary {
    pub room_id: String,
    pub name: String,
    pub description: Option<String>,
    pub local_playlist_id: Option<String>,
    pub total_entries: usize,
    pub matched_entries: usize,
    pub unmatched_entries: usize,
    pub peer_count: usize,
    pub peers: Vec<RoomPeerStatus>,
    pub invite_uri: String,
    pub updated_at: i64,
}

/// Portable source-independent track metadata replicated across room peers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollaborativeRoomTrack {
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub track_number: Option<u32>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub musicbrainz_recording_id: Option<String>,
}

/// Ordered entry inside a collaborative room playlist paired with its local library match state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollaborativeRoomEntry {
    pub entry_id: String,
    pub position: usize,
    pub track: CollaborativeRoomTrack,
    pub added_by: String,
    pub added_at: i64,
    pub matched_track_id: Option<String>,
    pub matched_source: Option<String>,
    pub matched_format: Option<String>,
    pub match_confidence: String,
}

/// Detailed collaborative room view including summary metadata and ordered track entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollaborativeRoomDetail {
    pub summary: CollaborativeRoomSummary,
    pub entries: Vec<CollaborativeRoomEntry>,
}

/// Response returned by `POST /api/v1/rooms/{id}/sync`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CollaborativeRoomSyncResponse {
    pub synced_peers: usize,
    pub room: CollaborativeRoomDetail,
}

/// Async HTTP client for the standalone `resonance-rooms` companion daemon (`/api/v1/*`).
#[derive(Debug, Clone)]
pub struct RoomsCompanionClient {
    base_url: String,
    http: Client,
}

impl RoomsCompanionClient {
    /// Create an unauthenticated client targeting `base_url` (e.g. `http://127.0.0.1:8767`).
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::with_auth_token(base_url, None)
    }

    /// Create a client configured with an optional Bearer token, returning an error if the
    /// token contains invalid HTTP header characters.
    pub fn try_with_auth_token(
        base_url: impl Into<String>,
        auth_token: Option<String>,
    ) -> Result<Self> {
        let auth_token = auth_token
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(ref token) = auth_token {
            let val = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| {
                    ResonanceError::InvalidArgument(
                        "auth token contains invalid HTTP header characters".into(),
                    )
                })?;
            headers.insert(reqwest::header::AUTHORIZATION, val);
        }
        let http = Client::builder()
            .default_headers(headers)
            .connect_timeout(std::time::Duration::from_millis(600))
            .timeout(std::time::Duration::from_secs(12))
            .build()
            .map_err(|e| ResonanceError::Network(format!("failed building HTTP client: {e}")))?;
        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
        })
    }

    /// Create a client with an optional Bearer token. Logs a warning if `auth_token` contains
    /// invalid HTTP header characters; use [`Self::try_with_auth_token`] to handle validation errors.
    pub fn with_auth_token(base_url: impl Into<String>, auth_token: Option<String>) -> Self {
        let base_url = base_url.into().trim_end_matches('/').to_string();
        match Self::try_with_auth_token(base_url.clone(), auth_token) {
            Ok(client) => client,
            Err(err) => {
                tracing::warn!(error = %err, "failed applying RoomsCompanionClient auth token");
                let http = Client::builder()
                    .connect_timeout(std::time::Duration::from_millis(600))
                    .timeout(std::time::Duration::from_secs(12))
                    .build()
                    .unwrap_or_else(|_| Client::new());
                Self { base_url, http }
            }
        }
    }

    /// Fetch running daemon version, peer ID, relay mode, and Resonance server connectivity.
    pub async fn status(&self) -> Result<RoomsDaemonStatus> {
        let resp = self
            .http
            .get(format!("{}/api/v1/status", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// List all joined collaborative rooms.
    pub async fn list_rooms(&self) -> Result<Vec<CollaborativeRoomSummary>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/rooms", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Create a new collaborative room and return its full detail including shareable invite URI.
    pub async fn create_room(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> Result<CollaborativeRoomDetail> {
        let resp = self
            .http
            .post(format!("{}/api/v1/rooms", self.base_url))
            .json(&json!({ "name": name, "description": description }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Join an existing collaborative room using a `resonance-room://v1/...` invite URI.
    pub async fn join_room(&self, invite_uri: &str) -> Result<CollaborativeRoomDetail> {
        let resp = self
            .http
            .post(format!("{}/api/v1/rooms/join", self.base_url))
            .json(&json!({ "invite_uri": invite_uri }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Fetch full details and ordered entries for a collaborative room.
    pub async fn get_room(&self, room_id: &str) -> Result<CollaborativeRoomDetail> {
        let rid = crate::encode_path_segment(room_id);
        let resp = self
            .http
            .get(format!("{}/api/v1/rooms/{rid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Update a collaborative room's name and/or description.
    pub async fn update_room(
        &self,
        room_id: &str,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<CollaborativeRoomDetail> {
        let rid = crate::encode_path_segment(room_id);
        let resp = self
            .http
            .put(format!("{}/api/v1/rooms/{rid}", self.base_url))
            .json(&json!({ "name": name, "description": description }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Add a track from the local Resonance library by its track ID to a collaborative room.
    pub async fn add_track_by_id(
        &self,
        room_id: &str,
        track_id: &str,
    ) -> Result<CollaborativeRoomDetail> {
        let rid = crate::encode_path_segment(room_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/rooms/{rid}/tracks", self.base_url))
            .json(&json!({ "track_id": track_id }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Add a portable track metadata descriptor directly to a collaborative room.
    pub async fn add_track_descriptor(
        &self,
        room_id: &str,
        track: &CollaborativeRoomTrack,
    ) -> Result<CollaborativeRoomDetail> {
        let rid = crate::encode_path_segment(room_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/rooms/{rid}/tracks", self.base_url))
            .json(&json!({ "track": track }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Remove a track entry from a collaborative room.
    pub async fn remove_track(
        &self,
        room_id: &str,
        entry_id: &str,
    ) -> Result<CollaborativeRoomDetail> {
        let rid = crate::encode_path_segment(room_id);
        let eid = crate::encode_path_segment(entry_id);
        let resp = self
            .http
            .delete(format!("{}/api/v1/rooms/{rid}/tracks/{eid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Move a track entry to a 0-based target index within a collaborative room.
    pub async fn move_track(
        &self,
        room_id: &str,
        entry_id: &str,
        position: usize,
    ) -> Result<CollaborativeRoomDetail> {
        let rid = crate::encode_path_segment(room_id);
        let eid = crate::encode_path_segment(entry_id);
        let resp = self
            .http
            .post(format!(
                "{}/api/v1/rooms/{rid}/tracks/{eid}/move",
                self.base_url
            ))
            .json(&json!({ "position": position }))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Trigger an immediate P2P anti-entropy sync and local library reconciliation for a room.
    pub async fn sync_room(&self, room_id: &str) -> Result<CollaborativeRoomSyncResponse> {
        let rid = crate::encode_path_segment(room_id);
        let resp = self
            .http
            .post(format!("{}/api/v1/rooms/{rid}/sync", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        Self::parse(resp).await
    }

    /// Leave a collaborative room and stop syncing its playlist.
    pub async fn leave_room(&self, room_id: &str) -> Result<()> {
        let rid = crate::encode_path_segment(room_id);
        let resp = self
            .http
            .delete(format!("{}/api/v1/rooms/{rid}", self.base_url))
            .send()
            .await
            .map_err(|e| ResonanceError::Network(e.to_string()))?;
        if !resp.status().is_success() {
            return Err(Self::error_from_response(resp).await);
        }
        Ok(())
    }

    async fn error_from_response(resp: reqwest::Response) -> ResonanceError {
        let status = resp.status();
        let text = crate::read_response_text_bounded(resp, crate::MAX_ERROR_BODY_BYTES)
            .await
            .unwrap_or_default();
        if let Ok(err) = serde_json::from_str::<resonance_core::ErrorResponse>(text.trim()) {
            let msg = resonance_core::sanitize_user_error(&err.error);
            return match err.code.as_str() {
                "not_found" => ResonanceError::NotFound(msg),
                "invalid_argument" => ResonanceError::InvalidArgument(msg),
                _ => ResonanceError::Network(msg),
            };
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(text.trim())
            && let Some(msg) = v.get("error").and_then(|e| e.as_str())
        {
            let clean = resonance_core::sanitize_user_error(msg);
            return match status.as_u16() {
                404 => ResonanceError::NotFound(clean),
                400 => ResonanceError::InvalidArgument(clean),
                _ => ResonanceError::Network(clean),
            };
        }
        let clean = if text.trim().is_empty() {
            format!(
                "Request failed ({} {})",
                status.as_u16(),
                status.canonical_reason().unwrap_or("Error")
            )
        } else {
            resonance_core::sanitize_user_error(&text)
        };
        match status.as_u16() {
            404 => ResonanceError::NotFound(clean),
            400 => ResonanceError::InvalidArgument(clean),
            _ => ResonanceError::Network(clean),
        }
    }

    async fn parse<T: serde::de::DeserializeOwned>(resp: reqwest::Response) -> Result<T> {
        if !resp.status().is_success() {
            return Err(Self::error_from_response(resp).await);
        }
        let body = crate::read_response_bytes_bounded(resp, crate::MAX_API_JSON_BYTES).await?;
        serde_json::from_slice::<T>(&body)
            .map_err(|e| ResonanceError::Network(format!("JSON decode error: {e}")))
    }
}
