use serde::{Deserialize, Serialize};

use crate::library::Track;

/// Summary metadata for a server-side Resonance playlist.
///
/// Playlists can freely mix tracks from any library source (local folders,
/// NAS shares, and music source plugins).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub source: Option<String>,
    pub external_id: Option<String>,
    pub track_count: u32,
    pub total_duration_ms: u64,
    pub artwork_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Playlist {
    pub fn format_duration(&self) -> String {
        let total_secs = self.total_duration_ms / 1000;
        let hours = total_secs / 3600;
        let mins = (total_secs % 3600) / 60;
        let secs = total_secs % 60;
        if hours > 0 {
            format!("{hours}h {mins:02}m")
        } else {
            format!("{mins}:{secs:02}")
        }
    }
}

/// A single ordered track entry inside a playlist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistItem {
    pub item_id: String,
    pub position: u32,
    pub added_at: i64,
    pub track: Track,
}

/// Full playlist metadata together with its ordered track entries.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistDetail {
    pub playlist: Playlist,
    pub items: Vec<PlaylistItem>,
}

/// Request payload for creating a new server-side playlist.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreatePlaylistRequest {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub track_ids: Vec<String>,
}

/// Request payload for renaming or updating a playlist's description.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdatePlaylistRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Request payload for adding tracks, an album, or a zone's current queue to a playlist.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddPlaylistTracksRequest {
    #[serde(default)]
    pub track_ids: Vec<String>,
    #[serde(default)]
    pub album_id: Option<String>,
    #[serde(default)]
    pub from_zone_id: Option<String>,
    #[serde(default)]
    pub position: Option<u32>,
}

/// Request payload for reordering all entries in a playlist.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReorderPlaylistRequest {
    pub item_ids: Vec<String>,
}

/// Request payload for importing an M3U or M3U8 playlist into Resonance.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportM3uPlaylistRequest {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub content: String,
    #[serde(default)]
    pub playlist_id: Option<String>,
}

/// Summary of a playlist available on a music source plugin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemotePlaylistSummary {
    pub external_id: String,
    pub name: String,
    pub description: Option<String>,
    pub track_count: u32,
    pub duration_ms: Option<u64>,
}

/// Request payload for importing a playlist from a music source plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ImportRemotePlaylistRequest {
    pub external_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub playlist_id: Option<String>,
}

/// Outcome report returned after importing an M3U/M3U8 or remote-source playlist.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaylistImportReport {
    pub playlist: Playlist,
    pub imported_tracks: usize,
    pub skipped_entries: usize,
    pub unmatched_entries: Vec<String>,
}
