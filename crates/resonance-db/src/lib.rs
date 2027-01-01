//! SQLite database repository and FTS5 instant search engine for Resonance.

use chrono::Utc;
use resonance_core::{
    Album, AlbumDetail, AlbumEnrichmentRecord, Artist, ArtistDetail, ArtistEnrichmentRecord,
    AudioCodec, CreateNetworkShareRequest, DiscoverConfig, DiscoverFeedbackAction, FocusFilter,
    LibraryStats, MAX_PLUGIN_BLOB_BYTES, MetadataConfig, NetworkShare, NetworkShareProtocol,
    NfsSecurity, Playlist, PlaylistDetail, PlaylistItem, PluginBlobInfo, PluginInfo,
    PluginManifest, PluginSettingKind, PluginStatus, PluginTrackUri, ResonanceError, Result,
    SearchResults, ShareMountStatus, Track, TrackAudioFeatures, TrackEnrichmentRecord,
    TrackListeningStats,
};
use serde_json::{Map, Value};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Row, SqlitePool};
use std::collections::HashMap;
use std::path::Path;
use std::str::FromStr;
use std::time::Duration;
use uuid::Uuid;

/// Internal database record pairing the safe public `NetworkShare` metadata with its
/// optional secret password (never serialized over REST/WebSocket).
#[derive(Debug, Clone)]
pub struct StoredNetworkShare {
    pub share: NetworkShare,
    pub password: Option<String>,
}

/// Internal database record for an installed sandboxed plugin including full (unredacted)
/// settings for host-internal execution. Convert via `to_public_info()` before exposing on API.
#[derive(Debug, Clone)]
pub struct StoredPlugin {
    pub manifest: PluginManifest,
    pub affects_bit_perfect: bool,
    pub enabled: bool,
    pub priority: i32,
    pub package_path: String,
    pub digest_blake3: String,
    pub installed_at: i64,
    pub fault_count: u32,
    pub last_error: Option<String>,
    pub raw_settings: Map<String, Value>,
}

impl StoredPlugin {
    /// Convert to public `PluginInfo`, strictly redacting all `secret` setting values.
    pub fn to_public_info(&self) -> PluginInfo {
        let mut public_settings = Map::new();
        let mut configured_secrets = Vec::new();
        let secret_keys: std::collections::HashSet<&str> = self
            .manifest
            .settings
            .iter()
            .filter(|s| s.kind == PluginSettingKind::Secret)
            .map(|s| s.key.as_str())
            .collect();

        for schema in &self.manifest.settings {
            if schema.kind == PluginSettingKind::Secret {
                let is_set = self
                    .raw_settings
                    .get(&schema.key)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty());
                if is_set {
                    configured_secrets.push(schema.key.clone());
                }
            } else if let Some(val) = self.raw_settings.get(&schema.key) {
                public_settings.insert(schema.key.clone(), val.clone());
            } else if !schema.default.is_null() {
                public_settings.insert(schema.key.clone(), schema.default.clone());
            }
        }
        // Include any extra non-secret keys persisted outside schema
        for (k, v) in &self.raw_settings {
            if !secret_keys.contains(k.as_str()) && !public_settings.contains_key(k) {
                public_settings.insert(k.clone(), v.clone());
            }
        }

        let status = if self.enabled {
            PluginStatus::Active
        } else if self.last_error.is_some() && self.fault_count > 0 {
            PluginStatus::Faulted
        } else {
            PluginStatus::Disabled
        };

        PluginInfo {
            id: self.manifest.id.clone(),
            name: self.manifest.name.clone(),
            version: self.manifest.version.clone(),
            api_version: self.manifest.api_version,
            author: self.manifest.author.clone(),
            description: self.manifest.description.clone(),
            license: self.manifest.license.clone(),
            homepage: self.manifest.homepage.clone(),
            runtime: self.manifest.runtime,
            capabilities: self.manifest.capabilities.clone(),
            affects_bit_perfect: self.affects_bit_perfect,
            permissions: self.manifest.permissions.clone(),
            settings_schema: self.manifest.settings.clone(),
            ui: self.manifest.ui.clone(),
            settings: public_settings,
            configured_secrets,
            enabled: self.enabled,
            status,
            priority: self.priority,
            digest_blake3: self.digest_blake3.clone(),
            installed_at: self.installed_at,
            fault_count: self.fault_count,
            last_error: self.last_error.clone(),
            sync_status: None,
        }
    }
}

/// Internal database record for one configured DSP filter instance inside a specific zone's chain.
#[derive(Debug, Clone)]
pub struct StoredZoneDspInstance {
    pub instance_id: String,
    pub zone_id: String,
    pub plugin_id: String,
    pub label: String,
    pub enabled: bool,
    pub position: usize,
    pub raw_settings: Map<String, Value>,
    pub fault_count: u32,
    pub last_error: Option<String>,
    pub created_at: i64,
}

/// Input record produced by the library scanner for inserting or updating a track.
#[derive(Debug, Clone)]
pub struct UpsertTrackInput {
    pub title: String,
    pub album_title: Option<String>,
    pub artist_name: Option<String>,
    pub album_artist_name: Option<String>,
    pub track_number: Option<u32>,
    pub disc_number: Option<u32>,
    pub duration_ms: u64,
    pub composer: Option<String>,
    pub genre: Option<String>,
    pub year: Option<i32>,
    pub label: Option<String>,
    pub catalog_number: Option<String>,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub bit_depth: u8,
    pub channels: u8,
    pub file_path: String,
    pub file_size_bytes: u64,
    pub file_modified_at: i64,
    pub content_hash: Option<String>,
    pub artwork_id: Option<String>,
}

/// Recorded playback event stored in `play_events` and aggregated into `track_stats`.
#[derive(Debug, Clone)]
pub struct PlayEventInput {
    pub track_id: String,
    pub zone_id: Option<String>,
    pub started_at: i64,
    pub ended_at: i64,
    pub listened_ms: u64,
    pub track_duration_ms: u64,
    pub completed: bool,
    pub skipped_early: bool,
    pub explicit_start: bool,
}

/// Local audio file needing pure-Rust acoustic feature extraction.
#[derive(Debug, Clone)]
pub struct TrackAnalysisTarget {
    pub track_id: String,
    pub title: String,
    pub file_path: String,
    pub file_modified_at: i64,
}

/// Cached ListenBrainz Labs artist similarity edge.
#[derive(Debug, Clone)]
pub struct StoredListenBrainzSimilarity {
    pub source_artist_mbid: String,
    pub similar_artist_mbid: String,
    pub similar_artist_name: Option<String>,
    pub score: f32,
    pub fetched_at: i64,
}

/// Compact metadata graph snapshot loaded in bulk by the Discover engine.
#[derive(Debug, Clone, Default)]
pub struct DiscoverEnrichmentSnapshot {
    pub track_labels: std::collections::HashMap<String, String>,
    pub track_composers: std::collections::HashMap<String, String>,
    pub track_genres: std::collections::HashMap<String, String>,
    pub track_years: std::collections::HashMap<String, i32>,
    pub album_labels: std::collections::HashMap<String, String>,
    pub album_countries: std::collections::HashMap<String, String>,
    pub album_genres: std::collections::HashMap<String, String>,
    pub artist_mbids: std::collections::HashMap<String, String>,
    pub artist_tags: std::collections::HashMap<String, Vec<String>>,
    pub artist_areas: std::collections::HashMap<String, String>,
}

/// Asynchronous SQLite library repository.
#[derive(Debug, Clone)]
pub struct Database {
    pool: SqlitePool,
    /// Serializes concurrent write transactions cooperatively in Tokio so SQLite writers never
    /// stall each other in `busy_handler` sleep loops while WAL reads stay fully concurrent.
    write_lock: std::sync::Arc<tokio::sync::Mutex<()>>,
    /// Monotonic counter incremented whenever tracks, albums, artists, play stats, feedback,
    /// enrichment, or audio features change, allowing caches (e.g. Discover) to validate freshness
    /// in O(1) without extra SQL queries.
    library_version: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl Database {
    /// Open or create a SQLite database at `path` and run all migrations.
    pub async fn connect(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }

        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(10))
            .pragma("cache_size", "-65536")
            .pragma("temp_store", "MEMORY")
            .pragma("mmap_size", "268435456")
            .pragma("wal_autocheckpoint", "1000")
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(8)
            .connect_with(options)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let base = path.to_string_lossy();
            for candidate in [
                path.to_path_buf(),
                std::path::PathBuf::from(format!("{base}-wal")),
                std::path::PathBuf::from(format!("{base}-shm")),
            ] {
                if candidate.exists() {
                    let _ =
                        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600));
                }
            }
        }

        let db = Self {
            pool,
            write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            library_version: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        db.migrate().await?;
        Ok(db)
    }

    /// Create an in-memory SQLite database (useful for tests).
    pub async fn connect_in_memory() -> Result<Self> {
        let options = SqliteConnectOptions::from_str("sqlite::memory:")
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .foreign_keys(true);

        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let db = Self {
            pool,
            write_lock: std::sync::Arc::new(tokio::sync::Mutex::new(())),
            library_version: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        db.migrate().await?;
        Ok(db)
    }

    async fn migrate(&self) -> Result<()> {
        sqlx::migrate!("./migrations")
            .run(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(format!("migration failed: {e}")))?;
        Ok(())
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Monotonic counter incremented on library, telemetry, enrichment, and analysis writes.
    pub fn library_version(&self) -> u64 {
        self.library_version
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn bump_library_version(&self) {
        self.library_version
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    #[allow(clippy::too_many_arguments)]
    async fn insert_search_index_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        entity_type: &str,
        entity_id: &str,
        title: &str,
        artist: &str,
        album: &str,
        composer: &str,
        genre: &str,
    ) -> Result<()> {
        let res = sqlx::query(
            "INSERT INTO search_index (entity_type, entity_id, title, artist, album, composer, genre)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(entity_type)
        .bind(entity_id)
        .bind(title)
        .bind(artist)
        .bind(album)
        .bind(composer)
        .bind(genre)
        .execute(&mut **tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let fts_rowid = res.last_insert_rowid();
        sqlx::query(
            "INSERT OR REPLACE INTO search_index_map (entity_type, entity_id, fts_rowid)
             VALUES (?, ?, ?)",
        )
        .bind(entity_type)
        .bind(entity_id)
        .bind(fts_rowid)
        .execute(&mut **tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    async fn delete_search_index_batch_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        entity_type: &str,
        entity_ids: &[String],
    ) -> Result<()> {
        if entity_ids.is_empty() {
            return Ok(());
        }
        for chunk in entity_ids.chunks(450) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let select_sql = format!(
                "SELECT fts_rowid FROM search_index_map
                 WHERE entity_type = ? AND entity_id IN ({placeholders})"
            );
            let mut sq = sqlx::query(&select_sql).bind(entity_type);
            for id in chunk {
                sq = sq.bind(id);
            }
            let rows = sq
                .fetch_all(&mut **tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            let rowids: Vec<i64> = rows.into_iter().map(|r| r.get::<i64, _>(0)).collect();
            if !rowids.is_empty() {
                let r_placeholders = vec!["?"; rowids.len()].join(", ");
                let del_fts_sql =
                    format!("DELETE FROM search_index WHERE rowid IN ({r_placeholders})");
                let mut dq = sqlx::query(&del_fts_sql);
                for rid in &rowids {
                    dq = dq.bind(rid);
                }
                dq.execute(&mut **tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;

                let del_map_sql = format!(
                    "DELETE FROM search_index_map
                     WHERE entity_type = ? AND entity_id IN ({placeholders})"
                );
                let mut mq = sqlx::query(&del_map_sql).bind(entity_type);
                for id in chunk {
                    mq = mq.bind(id);
                }
                mq.execute(&mut **tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
            } else {
                // Fallback for any unmapped pre-existing rows (keeps correctness airtight).
                let fallback_sql = format!(
                    "DELETE FROM search_index WHERE entity_type = ? AND entity_id IN ({placeholders})"
                );
                let mut fq = sqlx::query(&fallback_sql).bind(entity_type);
                for id in chunk {
                    fq = fq.bind(id);
                }
                fq.execute(&mut **tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Music Folders
    // -------------------------------------------------------------------------

    pub async fn add_music_folder(&self, path: &str) -> Result<()> {
        let now = Utc::now().timestamp();
        sqlx::query("INSERT OR IGNORE INTO music_folders (path, added_at) VALUES (?, ?)")
            .bind(path)
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn remove_music_folder(&self, path: &str) -> Result<()> {
        sqlx::query("DELETE FROM music_folders WHERE path = ?")
            .bind(path)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn list_music_folders(&self) -> Result<Vec<String>> {
        let rows = sqlx::query("SELECT path FROM music_folders ORDER BY added_at ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows.into_iter().map(|r| r.get::<String, _>(0)).collect())
    }

    // -------------------------------------------------------------------------
    // Artwork
    // -------------------------------------------------------------------------

    pub async fn upsert_artwork(
        &self,
        id: &str,
        mime_type: &str,
        file_path: &str,
    ) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO artwork (id, mime_type, file_path, created_at) VALUES (?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET mime_type = excluded.mime_type, file_path = excluded.file_path",
        )
        .bind(id)
        .bind(mime_type)
        .bind(file_path)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn get_artwork(&self, id: &str) -> Result<Option<(String, String)>> {
        let row = sqlx::query("SELECT mime_type, file_path FROM artwork WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(|r| (r.get::<String, _>(0), r.get::<String, _>(1))))
    }

    // -------------------------------------------------------------------------
    // Track / Album / Artist Ingestion
    // -------------------------------------------------------------------------

    pub async fn get_file_mtime(&self, file_path: &str) -> Result<Option<(i64, u64)>> {
        let row = sqlx::query(
            "SELECT file_modified_at, file_size_bytes FROM tracks WHERE file_path = ?",
        )
        .bind(file_path)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(|r| (r.get::<i64, _>(0), r.get::<i64, _>(1) as u64)))
    }

    /// Return `(file_modified_at, file_size_bytes, artwork_id)` for an indexed file path.
    pub async fn get_file_scan_state(
        &self,
        file_path: &str,
    ) -> Result<Option<(i64, u64, Option<String>)>> {
        let row = sqlx::query(
            "SELECT file_modified_at, file_size_bytes, artwork_id FROM tracks WHERE file_path = ?",
        )
        .bind(file_path)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(|r| {
            (
                r.get::<i64, _>(0),
                r.get::<i64, _>(1) as u64,
                r.get::<Option<String>, _>(2),
            )
        }))
    }

    /// Insert or update a track and its associated artist/album/FTS records.
    /// Returns `(track_id, was_inserted)`.
    pub async fn upsert_track(&self, input: &UpsertTrackInput) -> Result<(String, bool)> {
        let mut results = self
            .upsert_tracks_batch(std::slice::from_ref(input))
            .await?;
        results
            .pop()
            .ok_or_else(|| ResonanceError::Database("empty upsert_tracks_batch outcome".into()))
    }

    /// Upsert a batch of tracks in a single SQLite transaction with artist/album memoization.
    pub async fn upsert_tracks_batch(
        &self,
        inputs: &[UpsertTrackInput],
    ) -> Result<Vec<(String, bool)>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let now = Utc::now().timestamp();
        let mut artist_cache: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        let mut album_cache: std::collections::HashMap<(String, String), (String, Option<String>)> =
            std::collections::HashMap::new();
        let mut results = Vec::with_capacity(inputs.len());
        let mut updated_track_ids: Vec<String> = Vec::new();
        let mut pending_search_rows: Vec<(String, &str, &str, &str, &str, &str)> =
            Vec::with_capacity(inputs.len());
        let mut search_row_index: std::collections::HashMap<String, usize> =
            std::collections::HashMap::with_capacity(inputs.len());

        for input in inputs {
            let artist_name = input
                .artist_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Unknown Artist");
            let album_artist_name = input
                .album_artist_name
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(artist_name);

            let artist_id = if let Some(id) = artist_cache.get(artist_name) {
                id.clone()
            } else {
                let id = if let Some(row) =
                    sqlx::query("SELECT id FROM artists WHERE name = ?")
                        .bind(artist_name)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(|e| ResonanceError::Database(e.to_string()))?
                {
                    row.get::<String, _>(0)
                } else {
                    let id = Uuid::new_v4().to_string();
                    sqlx::query(
                        "INSERT INTO artists (id, name, sort_name, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
                    )
                    .bind(&id)
                    .bind(artist_name)
                    .bind(artist_name)
                    .bind(now)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
                    Self::insert_search_index_tx(
                        &mut tx,
                        "artist",
                        &id,
                        "",
                        artist_name,
                        "",
                        "",
                        "",
                    )
                    .await?;
                    id
                };
                artist_cache.insert(artist_name.to_string(), id.clone());
                id
            };

            let album_artist_id = if album_artist_name == artist_name {
                artist_id.clone()
            } else if let Some(id) = artist_cache.get(album_artist_name) {
                id.clone()
            } else {
                let id = if let Some(row) =
                    sqlx::query("SELECT id FROM artists WHERE name = ?")
                        .bind(album_artist_name)
                        .fetch_optional(&mut *tx)
                        .await
                        .map_err(|e| ResonanceError::Database(e.to_string()))?
                {
                    row.get::<String, _>(0)
                } else {
                    let id = Uuid::new_v4().to_string();
                    sqlx::query(
                        "INSERT INTO artists (id, name, sort_name, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
                    )
                    .bind(&id)
                    .bind(album_artist_name)
                    .bind(album_artist_name)
                    .bind(now)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
                    Self::insert_search_index_tx(
                        &mut tx,
                        "artist",
                        &id,
                        "",
                        album_artist_name,
                        "",
                        "",
                        "",
                    )
                    .await?;
                    id
                };
                artist_cache.insert(album_artist_name.to_string(), id.clone());
                id
            };

            let album_title = input
                .album_title
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Unknown Album");
            let year_str = input.year.map(|y| y.to_string());
            let album_key = (album_title.to_string(), album_artist_id.clone());

            let input_artwork_id = input
                .artwork_id
                .as_deref()
                .filter(|s| !s.is_empty());

            let album_id = if let Some((id, cached_art)) = album_cache.get_mut(&album_key) {
                if cached_art.as_deref().is_none_or(str::is_empty) && input_artwork_id.is_some() {
                    sqlx::query("UPDATE albums SET artwork_id = ?, updated_at = ? WHERE id = ?")
                        .bind(input_artwork_id)
                        .bind(now)
                        .bind(&*id)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| ResonanceError::Database(e.to_string()))?;
                    *cached_art = input_artwork_id.map(str::to_string);
                }
                id.clone()
            } else {
                let existing_alb = sqlx::query(
                    "SELECT id, artwork_id FROM albums WHERE title = ? AND album_artist_id = ?",
                )
                .bind(album_title)
                .bind(&album_artist_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;

                let (id, eff_art) = if let Some(row) = existing_alb {
                    let id: String = row.get(0);
                    let mut existing_art: Option<String> = row.get(1);
                    if existing_art.as_deref().is_none_or(str::is_empty)
                        && input_artwork_id.is_some()
                    {
                        sqlx::query(
                            "UPDATE albums SET artwork_id = ?, updated_at = ? WHERE id = ?",
                        )
                        .bind(input_artwork_id)
                        .bind(now)
                        .bind(&id)
                        .execute(&mut *tx)
                        .await
                        .map_err(|e| ResonanceError::Database(e.to_string()))?;
                        existing_art = input_artwork_id.map(str::to_string);
                    }
                    (id, existing_art)
                } else {
                    let id = Uuid::new_v4().to_string();
                    sqlx::query(
                        "INSERT INTO albums (id, title, album_artist_id, release_date, genre, label, catalog_number, artwork_id, created_at, updated_at)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    )
                    .bind(&id)
                    .bind(album_title)
                    .bind(&album_artist_id)
                    .bind(year_str.as_deref())
                    .bind(input.genre.as_deref())
                    .bind(input.label.as_deref())
                    .bind(input.catalog_number.as_deref())
                    .bind(input_artwork_id)
                    .bind(now)
                    .bind(now)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
                    Self::insert_search_index_tx(
                        &mut tx,
                        "album",
                        &id,
                        "",
                        album_artist_name,
                        album_title,
                        "",
                        input.genre.as_deref().unwrap_or_default(),
                    )
                    .await?;
                    (id, input_artwork_id.map(str::to_string))
                };
                album_cache.insert(album_key, (id.clone(), eff_art));
                id
            };

            let existing = sqlx::query("SELECT id FROM tracks WHERE file_path = ?")
                .bind(&input.file_path)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;

            let (track_id, inserted) = if let Some(row) = existing {
                let id: String = row.get(0);
                sqlx::query(
                    "UPDATE tracks SET
                        album_id = ?, artist_id = ?, title = ?, track_number = ?, disc_number = ?,
                        duration_ms = ?, composer = ?, genre = ?, year = ?, codec = ?,
                        sample_rate = ?, bit_depth = ?, channels = ?, file_size_bytes = ?,
                        file_modified_at = ?, content_hash = ?, artwork_id = COALESCE(?, NULLIF(artwork_id, '')), updated_at = ?
                     WHERE id = ?",
                )
                .bind(&album_id)
                .bind(&artist_id)
                .bind(&input.title)
                .bind(input.track_number.map(|n| n as i64))
                .bind(input.disc_number.map(|n| n as i64))
                .bind(input.duration_ms as i64)
                .bind(&input.composer)
                .bind(&input.genre)
                .bind(input.year)
                .bind(input.codec.as_db_str())
                .bind(input.sample_rate as i64)
                .bind(input.bit_depth as i64)
                .bind(input.channels as i64)
                .bind(input.file_size_bytes as i64)
                .bind(input.file_modified_at)
                .bind(&input.content_hash)
                .bind(input_artwork_id)
                .bind(now)
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;

                updated_track_ids.push(id.clone());
                (id, false)
            } else {
                let id = Uuid::new_v4().to_string();
                sqlx::query(
                    "INSERT INTO tracks (
                        id, album_id, artist_id, title, track_number, disc_number,
                        duration_ms, composer, genre, year, codec, sample_rate, bit_depth,
                        channels, file_path, file_size_bytes, file_modified_at, content_hash,
                        artwork_id, created_at, updated_at
                     ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&id)
                .bind(&album_id)
                .bind(&artist_id)
                .bind(&input.title)
                .bind(input.track_number.map(|n| n as i64))
                .bind(input.disc_number.map(|n| n as i64))
                .bind(input.duration_ms as i64)
                .bind(&input.composer)
                .bind(&input.genre)
                .bind(input.year)
                .bind(input.codec.as_db_str())
                .bind(input.sample_rate as i64)
                .bind(input.bit_depth as i64)
                .bind(input.channels as i64)
                .bind(&input.file_path)
                .bind(input.file_size_bytes as i64)
                .bind(input.file_modified_at)
                .bind(&input.content_hash)
                .bind(input_artwork_id)
                .bind(now)
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;

                (id, true)
            };

            let row = (
                track_id.clone(),
                input.title.as_str(),
                artist_name,
                album_title,
                input.composer.as_deref().unwrap_or_default(),
                input.genre.as_deref().unwrap_or_default(),
            );
            if let Some(&idx) = search_row_index.get(&track_id) {
                pending_search_rows[idx] = row;
            } else {
                search_row_index.insert(track_id.clone(), pending_search_rows.len());
                pending_search_rows.push(row);
            }

            results.push((track_id, inserted));
        }

        if !updated_track_ids.is_empty() {
            updated_track_ids.sort();
            updated_track_ids.dedup();
            Self::delete_search_index_batch_tx(&mut tx, "track", &updated_track_ids).await?;
        }

        for (track_id, title, artist_name, album_title, composer, genre) in pending_search_rows {
            Self::insert_search_index_tx(
                &mut tx,
                "track",
                &track_id,
                title,
                artist_name,
                album_title,
                composer,
                genre,
            )
            .await?;
        }

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.bump_library_version();
        Ok(results)
    }

    /// Delete all indexed tracks located at or under `root_dir`, along with orphaned
    /// albums, artists, and `search_index` entries, in a single indexed transaction.
    pub async fn delete_tracks_under_prefix(&self, root_dir: &str) -> Result<usize> {
        self.delete_tracks_under_prefix_excluding(root_dir, &[])
            .await
    }

    /// Delete indexed tracks under `root_dir` while preserving tracks covered by any
    /// remaining configured folder (parent or nested child), then prune orphaned
    /// albums, artists, and `search_index` entries in the same transaction.
    pub async fn delete_tracks_under_prefix_excluding(
        &self,
        root_dir: &str,
        remaining_folders: &[String],
    ) -> Result<usize> {
        let trimmed = root_dir.trim();
        if trimmed.is_empty() {
            return Ok(0);
        }

        if remaining_folders
            .iter()
            .any(|rem| Self::path_is_same_or_under(trimmed, rem))
        {
            return Ok(0);
        }

        let mut excluded: Vec<String> = remaining_folders
            .iter()
            .filter(|rem| Self::path_is_same_or_under(rem, trimmed))
            .map(|rem| rem.trim().trim_end_matches(['/', '\\']).to_string())
            .filter(|b| !b.is_empty())
            .collect();
        excluded.sort();
        excluded.dedup();

        let base = trimmed.trim_end_matches(['/', '\\']);
        let mut sql = String::from("DELETE FROM tracks WHERE ");
        let mut binds: Vec<String> = Vec::new();

        if base.is_empty() {
            sql.push_str(
                "((file_path >= '/' AND file_path < '0') OR (file_path >= '\\' AND file_path < ']'))",
            );
        } else {
            sql.push_str(
                "(file_path = ? OR (file_path >= ? AND file_path < ?) OR (file_path >= ? AND file_path < ?))",
            );
            binds.push(base.to_string());
            binds.push(format!("{base}/"));
            binds.push(format!("{base}0"));
            binds.push(format!("{base}\\"));
            binds.push(format!("{base}]"));
        }

        for excl in &excluded {
            sql.push_str(
                " AND NOT (file_path = ? OR (file_path >= ? AND file_path < ?) OR (file_path >= ? AND file_path < ?))",
            );
            binds.push(excl.clone());
            binds.push(format!("{excl}/"));
            binds.push(format!("{excl}0"));
            binds.push(format!("{excl}\\"));
            binds.push(format!("{excl}]"));
        }

        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut query = sqlx::query(&sql);
        for b in &binds {
            query = query.bind(b);
        }
        let removed = query
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .rows_affected() as usize;

        if removed > 0 {
            Self::prune_orphaned_albums_artists_and_search_index_tx(&mut tx).await?;
        }

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if removed > 0 {
            self.bump_library_version();
        }
        Ok(removed)
    }

    fn path_is_same_or_under(path: &str, ancestor: &str) -> bool {
        let p_trimmed = path.trim();
        let a_trimmed = ancestor.trim();
        if p_trimmed.is_empty() || a_trimmed.is_empty() {
            return false;
        }
        let p = p_trimmed.trim_end_matches(['/', '\\']);
        let a = a_trimmed.trim_end_matches(['/', '\\']);
        if a.is_empty() {
            return p_trimmed.starts_with('/') || p_trimmed.starts_with('\\');
        }
        if p == a {
            return true;
        }
        p.strip_prefix(a)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'))
    }

    /// Remove local/NAS tracks whose files no longer exist on disk, and prune empty albums/artists.
    ///
    /// Remote `plugin://` tracks are preserved because they are managed by their music source plugins.
    pub async fn prune_missing_files(&self, existing_paths: &std::collections::HashSet<String>) -> Result<usize> {
        if existing_paths.is_empty() {
            let _write_guard = self.write_lock.lock().await;
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            let removed = sqlx::query(
                "DELETE FROM tracks WHERE NOT (file_path >= 'plugin://' AND file_path < 'plugin:/0')",
            )
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .rows_affected() as usize;
            if removed > 0 {
                Self::prune_orphaned_albums_artists_and_search_index_tx(&mut tx).await?;
            }
            tx.commit()
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            if removed > 0 {
                self.bump_library_version();
            }
            return Ok(removed);
        }

        let rows = sqlx::query(
            "SELECT id, file_path FROM tracks
             WHERE NOT (file_path >= 'plugin://' AND file_path < 'plugin:/0')",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let stale_ids: Vec<String> = rows
            .into_iter()
            .filter_map(|row| {
                let id: String = row.get(0);
                let path: String = row.get(1);
                if existing_paths.contains(&path) {
                    None
                } else {
                    Some(id)
                }
            })
            .collect();

        if stale_ids.is_empty() {
            return Ok(0);
        }

        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let removed = Self::delete_track_ids_tx(&mut tx, &stale_ids).await?;
        if removed > 0 {
            Self::prune_orphaned_albums_artists_and_search_index_tx(&mut tx).await?;
        }
        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if removed > 0 {
            self.bump_library_version();
        }
        Ok(removed)
    }

    async fn delete_track_ids_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        ids: &[String],
    ) -> Result<usize> {
        let mut removed = 0usize;
        for chunk in ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!("DELETE FROM tracks WHERE id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            removed += q
                .execute(&mut **tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?
                .rows_affected() as usize;
        }
        Ok(removed)
    }

    async fn prune_orphaned_albums_artists_and_search_index_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    ) -> Result<()> {
        sqlx::query(
            "DELETE FROM albums
             WHERE NOT EXISTS (SELECT 1 FROM tracks WHERE tracks.album_id = albums.id)",
        )
        .execute(&mut **tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        sqlx::query(
            "DELETE FROM artists
             WHERE NOT EXISTS (SELECT 1 FROM tracks WHERE tracks.artist_id = artists.id)
               AND NOT EXISTS (SELECT 1 FROM albums WHERE albums.album_artist_id = artists.id)",
        )
        .execute(&mut **tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let has_any_entities: i64 = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM tracks)
                 OR EXISTS(SELECT 1 FROM albums)
                 OR EXISTS(SELECT 1 FROM artists)",
        )
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        if has_any_entities == 0 {
            sqlx::query("DELETE FROM search_index")
                .execute(&mut **tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            sqlx::query("DELETE FROM search_index_map")
                .execute(&mut **tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
        } else {
            let orphan_rows = sqlx::query(
                "SELECT fts_rowid FROM search_index_map
                 WHERE (entity_type = 'track'  AND NOT EXISTS (SELECT 1 FROM tracks  WHERE tracks.id  = search_index_map.entity_id))
                    OR (entity_type = 'album'  AND NOT EXISTS (SELECT 1 FROM albums  WHERE albums.id  = search_index_map.entity_id))
                    OR (entity_type = 'artist' AND NOT EXISTS (SELECT 1 FROM artists WHERE artists.id = search_index_map.entity_id))",
            )
            .fetch_all(&mut **tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

            let orphan_rowids: Vec<i64> =
                orphan_rows.into_iter().map(|r| r.get::<i64, _>(0)).collect();
            for chunk in orphan_rowids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let del_fts =
                    format!("DELETE FROM search_index WHERE rowid IN ({placeholders})");
                let mut fq = sqlx::query(&del_fts);
                for rid in chunk {
                    fq = fq.bind(rid);
                }
                fq.execute(&mut **tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;

                let del_map =
                    format!("DELETE FROM search_index_map WHERE fts_rowid IN ({placeholders})");
                let mut mq = sqlx::query(&del_map);
                for rid in chunk {
                    mq = mq.bind(rid);
                }
                mq.execute(&mut **tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
        }
        Ok(())
    }

    /// Delete `artwork` rows no longer referenced by any track or album and remove their cached
    /// files when those files live strictly beneath `artwork_cache_dir`.
    pub async fn prune_orphaned_artwork_files(
        &self,
        artwork_cache_dir: &std::path::Path,
    ) -> Result<usize> {
        let orphan_paths: Vec<String> = {
            let _guard = self.write_lock.lock().await;
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;

            let rows = sqlx::query(
                "SELECT id, file_path FROM artwork
                 WHERE NOT EXISTS (SELECT 1 FROM tracks WHERE tracks.artwork_id = artwork.id)
                   AND NOT EXISTS (SELECT 1 FROM albums WHERE albums.artwork_id = artwork.id)",
            )
            .fetch_all(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

            if rows.is_empty() {
                tx.commit()
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
                return Ok(0);
            }

            let mut ids = Vec::with_capacity(rows.len());
            let mut paths = Vec::with_capacity(rows.len());
            for row in rows {
                ids.push(row.get::<String, _>(0));
                paths.push(row.get::<String, _>(1));
            }

            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!("DELETE FROM artwork WHERE id IN ({placeholders})");
                let mut q = sqlx::query(&sql);
                for id in chunk {
                    q = q.bind(id);
                }
                q.execute(&mut *tx)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }

            tx.commit()
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            paths
        };

        let removed_count = orphan_paths.len();
        let cache_dir = artwork_cache_dir.to_path_buf();
        let _ = tokio::task::spawn_blocking(move || {
            let Ok(canon_root) = std::fs::canonicalize(&cache_dir) else {
                return;
            };
            for raw_path in orphan_paths {
                let p = std::path::Path::new(&raw_path);
                if let Ok(canon_file) = std::fs::canonicalize(p)
                    && canon_file.starts_with(&canon_root)
                    && canon_file.is_file()
                {
                    let _ = std::fs::remove_file(canon_file);
                }
            }
        })
        .await;

        Ok(removed_count)
    }

    // -------------------------------------------------------------------------
    // Queries
    // -------------------------------------------------------------------------

    pub async fn library_stats(&self) -> Result<LibraryStats> {
        let row = sqlx::query(
            "SELECT
                (SELECT COUNT(*) FROM tracks) AS total_tracks,
                (SELECT COUNT(*) FROM albums) AS total_albums,
                (SELECT COUNT(*) FROM artists) AS total_artists,
                (SELECT COUNT(*) FROM tracks WHERE codec IN ('flac','alac','wav','aiff','dsd','wavpack')) AS lossless_tracks,
                (SELECT COUNT(*) FROM tracks WHERE codec IN ('flac','alac','wav','aiff','dsd','wavpack') AND (sample_rate > 48000 OR bit_depth > 16)) AS hi_res_tracks,
                (SELECT COALESCE(SUM(duration_ms), 0) FROM tracks) AS total_duration_ms",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let music_folders = self.list_music_folders().await?;

        Ok(LibraryStats {
            total_tracks: row.get(0),
            total_albums: row.get(1),
            total_artists: row.get(2),
            lossless_tracks: row.get(3),
            hi_res_tracks: row.get(4),
            total_duration_ms: row.get(5),
            music_folders,
        })
    }

    pub async fn list_albums(&self, filter: Option<&FocusFilter>) -> Result<Vec<Album>> {
        let rows = sqlx::query(
            "SELECT
                al.id,
                al.title,
                al.album_artist_id,
                ar.name AS album_artist_name,
                al.release_date,
                al.genre,
                al.label,
                al.catalog_number,
                COALESCE(NULLIF(al.artwork_id, ''), MAX(NULLIF(t.artwork_id, ''))) AS artwork_id,
                COUNT(t.id) AS track_count,
                COALESCE(SUM(t.duration_ms), 0) AS total_duration_ms,
                (SELECT t2.codec FROM tracks t2 WHERE t2.album_id = al.id ORDER BY t2.sample_rate DESC, t2.bit_depth DESC LIMIT 1) AS primary_codec,
                MAX(t.sample_rate) AS max_sample_rate,
                MAX(t.bit_depth) AS max_bit_depth,
                al.created_at
             FROM albums al
             LEFT JOIN artists ar ON al.album_artist_id = ar.id
             LEFT JOIN tracks t ON t.album_id = al.id
             GROUP BY al.id
             ORDER BY al.created_at DESC, al.title ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut albums: Vec<Album> = rows
            .into_iter()
            .map(|r| Album {
                id: r.get(0),
                title: r.get(1),
                album_artist_id: r.get(2),
                album_artist_name: r.get(3),
                release_date: r.get(4),
                genre: r.get(5),
                label: r.get(6),
                catalog_number: r.get(7),
                artwork_id: r.get(8),
                track_count: r.get(9),
                total_duration_ms: r.get(10),
                primary_codec: r
                    .get::<Option<String>, _>(11)
                    .map(|c| AudioCodec::from_db_str(&c)),
                max_sample_rate: r.get::<Option<i64>, _>(12).map(|v| v as u32),
                max_bit_depth: r.get::<Option<i64>, _>(13).map(|v| v as u8),
                created_at: r.get(14),
            })
            .collect();

        if let Some(f) = filter {
            let genre_lc = f.genre.as_deref().map(str::to_ascii_lowercase);
            let query_lc = f.query.as_deref().map(str::to_ascii_lowercase);
            albums.retain(|a| {
                if f.lossless_only && !a.primary_codec.is_some_and(|c| c.is_lossless()) {
                    return false;
                }
                if let Some(codec) = f.codec
                    && a.primary_codec != Some(codec)
                {
                    return false;
                }
                if let Some(min_rate) = f.min_sample_rate
                    && a.max_sample_rate.unwrap_or(0) < min_rate
                {
                    return false;
                }
                if let Some(min_bits) = f.min_bit_depth
                    && a.max_bit_depth.unwrap_or(0) < min_bits
                {
                    return false;
                }
                if let Some(ref gl) = genre_lc
                    && !a
                        .genre
                        .as_deref()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .contains(gl)
                {
                    return false;
                }
                if let Some(ref ql) = query_lc {
                    let matches = a.title.to_ascii_lowercase().contains(ql)
                        || a.album_artist_name
                            .as_deref()
                            .unwrap_or_default()
                            .to_ascii_lowercase()
                            .contains(ql);
                    if !matches {
                        return false;
                    }
                }
                true
            });
        }

        Ok(albums)
    }

    pub async fn list_albums_page(
        &self,
        filter: Option<&FocusFilter>,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Album>, u64)> {
        let clamped_limit = limit.clamp(1, 2000);
        let clamped_offset = offset.max(0);
        let is_unfiltered = filter.is_none_or(|f| {
            !f.lossless_only
                && f.codec.is_none()
                && f.min_sample_rate.is_none()
                && f.min_bit_depth.is_none()
                && f.genre.is_none()
                && f.query.is_none()
        });
        if is_unfiltered {
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM albums")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            let rows = sqlx::query(
                "WITH page_albums AS (
                    SELECT id, title, album_artist_id, release_date, genre, label, catalog_number, artwork_id, created_at
                    FROM albums
                    ORDER BY created_at DESC, title ASC
                    LIMIT ? OFFSET ?
                 )
                 SELECT
                    al.id,
                    al.title,
                    al.album_artist_id,
                    ar.name AS album_artist_name,
                    al.release_date,
                    al.genre,
                    al.label,
                    al.catalog_number,
                    COALESCE(NULLIF(al.artwork_id, ''), MAX(NULLIF(t.artwork_id, ''))) AS artwork_id,
                    COUNT(t.id) AS track_count,
                    COALESCE(SUM(t.duration_ms), 0) AS total_duration_ms,
                    (SELECT t2.codec FROM tracks t2 WHERE t2.album_id = al.id ORDER BY t2.sample_rate DESC, t2.bit_depth DESC LIMIT 1) AS primary_codec,
                    MAX(t.sample_rate) AS max_sample_rate,
                    MAX(t.bit_depth) AS max_bit_depth,
                    al.created_at
                 FROM page_albums al
                 LEFT JOIN artists ar ON al.album_artist_id = ar.id
                 LEFT JOIN tracks t ON t.album_id = al.id
                 GROUP BY al.id
                 ORDER BY al.created_at DESC, al.title ASC",
            )
            .bind(clamped_limit)
            .bind(clamped_offset)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            let page = rows.into_iter().map(Self::map_album_row).collect();
            return Ok((page, total.max(0) as u64));
        }

        let all = self.list_albums(filter).await?;
        let total = all.len() as u64;
        let start = (clamped_offset as usize).min(all.len());
        let page = all
            .into_iter()
            .skip(start)
            .take(clamped_limit as usize)
            .collect();
        Ok((page, total))
    }

    fn map_album_row(r: sqlx::sqlite::SqliteRow) -> Album {
        Album {
            id: r.get(0),
            title: r.get(1),
            album_artist_id: r.get(2),
            album_artist_name: r.get(3),
            release_date: r.get(4),
            genre: r.get(5),
            label: r.get(6),
            catalog_number: r.get(7),
            artwork_id: r.get(8),
            track_count: r.get(9),
            total_duration_ms: r.get(10),
            primary_codec: r
                .get::<Option<String>, _>(11)
                .map(|c| AudioCodec::from_db_str(&c)),
            max_sample_rate: r.get::<Option<i64>, _>(12).map(|v| v as u32),
            max_bit_depth: r.get::<Option<i64>, _>(13).map(|v| v as u8),
            created_at: r.get(14),
        }
    }

    /// Return distinct albums ordered by most-recently-played track timestamp descending.
    pub async fn list_recently_played_albums(&self, limit: i64) -> Result<Vec<Album>> {
        let clamped_limit = limit.clamp(1, 100);
        let rows = sqlx::query(
            "WITH recent_albums AS (
                SELECT t.album_id AS album_id, MAX(ts.last_played_at) AS last_played_at
                FROM track_stats ts
                INNER JOIN tracks t ON t.id = ts.track_id
                WHERE ts.last_played_at IS NOT NULL
                  AND t.album_id IS NOT NULL
                GROUP BY t.album_id
                ORDER BY last_played_at DESC
                LIMIT ?
             )
             SELECT
                al.id,
                al.title,
                al.album_artist_id,
                ar.name AS album_artist_name,
                al.release_date,
                al.genre,
                al.label,
                al.catalog_number,
                COALESCE(NULLIF(al.artwork_id, ''), MAX(NULLIF(t.artwork_id, ''))) AS artwork_id,
                COUNT(t.id) AS track_count,
                COALESCE(SUM(t.duration_ms), 0) AS total_duration_ms,
                (SELECT t2.codec FROM tracks t2 WHERE t2.album_id = al.id ORDER BY t2.sample_rate DESC, t2.bit_depth DESC LIMIT 1) AS primary_codec,
                MAX(t.sample_rate) AS max_sample_rate,
                MAX(t.bit_depth) AS max_bit_depth,
                al.created_at,
                ra.last_played_at
             FROM recent_albums ra
             INNER JOIN albums al ON al.id = ra.album_id
             LEFT JOIN artists ar ON al.album_artist_id = ar.id
             LEFT JOIN tracks t ON t.album_id = al.id
             GROUP BY al.id
             ORDER BY ra.last_played_at DESC, al.title ASC",
        )
        .bind(clamped_limit)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(rows.into_iter().map(Self::map_album_row).collect())
    }

    pub async fn get_album_detail(&self, album_id: &str) -> Result<AlbumDetail> {
        let album_fut = sqlx::query(
            "SELECT
                al.id,
                al.title,
                al.album_artist_id,
                ar.name AS album_artist_name,
                al.release_date,
                al.genre,
                al.label,
                al.catalog_number,
                COALESCE(NULLIF(al.artwork_id, ''), MAX(NULLIF(t.artwork_id, ''))) AS artwork_id,
                COUNT(t.id) AS track_count,
                COALESCE(SUM(t.duration_ms), 0) AS total_duration_ms,
                (SELECT t2.codec FROM tracks t2 WHERE t2.album_id = al.id ORDER BY t2.sample_rate DESC, t2.bit_depth DESC LIMIT 1) AS primary_codec,
                MAX(t.sample_rate) AS max_sample_rate,
                MAX(t.bit_depth) AS max_bit_depth,
                al.created_at
             FROM albums al
             LEFT JOIN artists ar ON al.album_artist_id = ar.id
             LEFT JOIN tracks t ON t.album_id = al.id
             WHERE al.id = ?
             GROUP BY al.id",
        )
        .bind(album_id)
        .fetch_optional(&self.pool);

        let tracks_fut = self.list_tracks_by_album(album_id);
        let (row_res, tracks_res) = tokio::join!(album_fut, tracks_fut);
        let row = row_res
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .ok_or_else(|| ResonanceError::AlbumNotFound(album_id.to_string()))?;
        let album = Self::map_album_row(row);
        let tracks = tracks_res?;
        Ok(AlbumDetail { album, tracks })
    }

    pub async fn list_artists(&self) -> Result<Vec<Artist>> {
        let rows = sqlx::query(
            "WITH album_counts AS (
                SELECT album_artist_id AS artist_id, COUNT(*) AS cnt
                FROM albums
                WHERE album_artist_id IS NOT NULL
                GROUP BY album_artist_id
             ),
             track_counts AS (
                SELECT artist_id, COUNT(*) AS cnt
                FROM tracks
                WHERE artist_id IS NOT NULL
                GROUP BY artist_id
             ),
             album_artwork AS (
                SELECT al.album_artist_id AS artist_id,
                       MIN(COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, ''))) AS artwork_id
                FROM albums al
                LEFT JOIN tracks t ON t.album_id = al.id AND NULLIF(al.artwork_id, '') IS NULL
                WHERE al.album_artist_id IS NOT NULL
                  AND COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, '')) IS NOT NULL
                GROUP BY al.album_artist_id
             ),
             track_artwork AS (
                SELECT t.artist_id,
                       MIN(COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, ''))) AS artwork_id
                FROM tracks t
                LEFT JOIN albums al ON al.id = t.album_id AND NULLIF(t.artwork_id, '') IS NULL
                WHERE t.artist_id IS NOT NULL
                  AND COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, '')) IS NOT NULL
                GROUP BY t.artist_id
             )
             SELECT
                ar.id,
                ar.name,
                ar.sort_name,
                ar.musicbrainz_id,
                COALESCE(aa.artwork_id, ta.artwork_id) AS artwork_id,
                COALESCE(ac.cnt, 0) AS album_count,
                COALESCE(tc.cnt, 0) AS track_count,
                ar.created_at
             FROM artists ar
             LEFT JOIN album_counts ac ON ac.artist_id = ar.id
             LEFT JOIN track_counts tc ON tc.artist_id = ar.id
             LEFT JOIN album_artwork aa ON aa.artist_id = ar.id
             LEFT JOIN track_artwork ta ON ta.artist_id = ar.id
             ORDER BY COALESCE(ar.sort_name, ar.name) ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(rows
            .into_iter()
            .map(|r| Artist {
                id: r.get(0),
                name: r.get(1),
                sort_name: r.get(2),
                musicbrainz_id: r.get(3),
                artwork_id: r.get(4),
                photo_media_id: None,
                album_count: r.get(5),
                track_count: r.get(6),
                created_at: r.get(7),
            })
            .collect())
    }

    pub async fn list_artists_page(&self, limit: i64, offset: i64) -> Result<(Vec<Artist>, u64)> {
        let clamped_limit = limit.clamp(1, 2000);
        let clamped_offset = offset.max(0);
        let total = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM artists")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let rows = sqlx::query(
            "WITH page_artists AS (
                SELECT id, name, sort_name, musicbrainz_id, created_at
                FROM artists
                ORDER BY COALESCE(sort_name, name) ASC
                LIMIT ? OFFSET ?
             ),
             album_counts AS (
                SELECT album_artist_id AS artist_id, COUNT(*) AS cnt
                FROM albums
                WHERE album_artist_id IN (SELECT id FROM page_artists)
                GROUP BY album_artist_id
             ),
             track_counts AS (
                SELECT artist_id, COUNT(*) AS cnt
                FROM tracks
                WHERE artist_id IN (SELECT id FROM page_artists)
                GROUP BY artist_id
             ),
             album_artwork AS (
                SELECT al.album_artist_id AS artist_id,
                       MIN(COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, ''))) AS artwork_id
                FROM albums al
                LEFT JOIN tracks t ON t.album_id = al.id AND NULLIF(al.artwork_id, '') IS NULL
                WHERE al.album_artist_id IN (SELECT id FROM page_artists)
                  AND COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, '')) IS NOT NULL
                GROUP BY al.album_artist_id
             ),
             track_artwork AS (
                SELECT t.artist_id,
                       MIN(COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, ''))) AS artwork_id
                FROM tracks t
                LEFT JOIN albums al ON al.id = t.album_id AND NULLIF(t.artwork_id, '') IS NULL
                WHERE t.artist_id IN (SELECT id FROM page_artists)
                  AND COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, '')) IS NOT NULL
                GROUP BY t.artist_id
             )
             SELECT
                ar.id,
                ar.name,
                ar.sort_name,
                ar.musicbrainz_id,
                COALESCE(aa.artwork_id, ta.artwork_id) AS artwork_id,
                COALESCE(ac.cnt, 0) AS album_count,
                COALESCE(tc.cnt, 0) AS track_count,
                ar.created_at
             FROM page_artists ar
             LEFT JOIN album_counts ac ON ac.artist_id = ar.id
             LEFT JOIN track_counts tc ON tc.artist_id = ar.id
             LEFT JOIN album_artwork aa ON aa.artist_id = ar.id
             LEFT JOIN track_artwork ta ON ta.artist_id = ar.id
             ORDER BY COALESCE(ar.sort_name, ar.name) ASC",
        )
        .bind(clamped_limit)
        .bind(clamped_offset)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let items = rows
            .into_iter()
            .map(|r| Artist {
                id: r.get(0),
                name: r.get(1),
                sort_name: r.get(2),
                musicbrainz_id: r.get(3),
                artwork_id: r.get(4),
                photo_media_id: None,
                album_count: r.get(5),
                track_count: r.get(6),
                created_at: r.get(7),
            })
            .collect();
        Ok((items, total.max(0) as u64))
    }

    pub async fn get_artist(&self, artist_id: &str) -> Result<Artist> {
        let row = sqlx::query(
            "SELECT
                ar.id,
                ar.name,
                ar.sort_name,
                ar.musicbrainz_id,
                COALESCE(
                    (SELECT MIN(COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, '')))
                     FROM albums al
                     LEFT JOIN tracks t ON t.album_id = al.id AND NULLIF(al.artwork_id, '') IS NULL
                     WHERE al.album_artist_id = ar.id
                       AND COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, '')) IS NOT NULL),
                    (SELECT MIN(COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, '')))
                     FROM tracks t
                     LEFT JOIN albums al ON al.id = t.album_id AND NULLIF(t.artwork_id, '') IS NULL
                     WHERE t.artist_id = ar.id
                       AND COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, '')) IS NOT NULL)
                ) AS artwork_id,
                (SELECT COUNT(*) FROM albums WHERE album_artist_id = ar.id) AS album_count,
                (SELECT COUNT(*) FROM tracks WHERE artist_id = ar.id) AS track_count,
                ar.created_at
             FROM artists ar
             WHERE ar.id = ?",
        )
        .bind(artist_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?
        .ok_or_else(|| ResonanceError::ArtistNotFound(artist_id.to_string()))?;

        Ok(Artist {
            id: row.get(0),
            name: row.get(1),
            sort_name: row.get(2),
            musicbrainz_id: row.get(3),
            artwork_id: row.get(4),
            photo_media_id: None,
            album_count: row.get(5),
            track_count: row.get(6),
            created_at: row.get(7),
        })
    }

    pub async fn get_artist_detail(&self, artist_id: &str) -> Result<ArtistDetail> {
        let artist_fut = self.get_artist(artist_id);

        let albums_fut = sqlx::query(
            "SELECT
                al.id,
                al.title,
                al.album_artist_id,
                ar.name AS album_artist_name,
                al.release_date,
                al.genre,
                al.label,
                al.catalog_number,
                COALESCE(NULLIF(al.artwork_id, ''), MAX(NULLIF(t.artwork_id, ''))) AS artwork_id,
                COUNT(t.id) AS track_count,
                COALESCE(SUM(t.duration_ms), 0) AS total_duration_ms,
                (SELECT t2.codec FROM tracks t2 WHERE t2.album_id = al.id ORDER BY t2.sample_rate DESC, t2.bit_depth DESC LIMIT 1) AS primary_codec,
                MAX(t.sample_rate) AS max_sample_rate,
                MAX(t.bit_depth) AS max_bit_depth,
                al.created_at
             FROM albums al
             LEFT JOIN artists ar ON al.album_artist_id = ar.id
             LEFT JOIN tracks t ON t.album_id = al.id
             WHERE al.album_artist_id = ?
             GROUP BY al.id
             ORDER BY al.created_at DESC, al.title ASC",
        )
        .bind(artist_id)
        .fetch_all(&self.pool);

        let (artist_res, albums_res) = tokio::join!(artist_fut, albums_fut);
        let artist = artist_res?;
        let albums = albums_res
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .into_iter()
            .map(Self::map_album_row)
            .collect();

        Ok(ArtistDetail { artist, albums })
    }

    /// Fetch multiple tracks by ID in chunked SQL queries, preserving the caller's requested order
    /// and skipping any unknown IDs.
    pub async fn get_tracks_by_ids(&self, ids: &[String]) -> Result<Vec<Track>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut by_id: std::collections::HashMap<String, Track> =
            std::collections::HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!("{} WHERE t.id IN ({placeholders})", Self::TRACK_SELECT);
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(id);
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for r in rows {
                let t = Self::map_track_row(r);
                by_id.insert(t.id.clone(), t);
            }
        }
        let mut ordered = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(t) = by_id.get(id) {
                ordered.push(t.clone());
            }
        }
        Ok(ordered)
    }

    /// Preload `(file_modified_at, file_size_bytes, artwork_id)` for all local tracks under
    /// `root_dir` in a single indexed range scan for incremental library scans.
    pub async fn list_file_scan_states_under_prefix(
        &self,
        root_dir: &str,
    ) -> Result<std::collections::HashMap<String, (i64, u64, Option<String>)>> {
        let trimmed = root_dir.trim().trim_end_matches(['/', '\\']);
        if trimmed.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let mut map = std::collections::HashMap::new();
        for sep in ['/', '\\'] {
            let low = format!("{trimmed}{sep}");
            let mut high_bytes = low.clone().into_bytes();
            if let Some(last) = high_bytes.last_mut() {
                *last = last.saturating_add(1);
            }
            let high = String::from_utf8(high_bytes).unwrap_or_else(|_| format!("{trimmed}~"));
            let rows = sqlx::query(
                "SELECT file_path, file_modified_at, file_size_bytes, artwork_id
                 FROM tracks
                 WHERE file_path >= ? AND file_path < ?",
            )
            .bind(&low)
            .bind(&high)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for r in rows {
                map.insert(
                    r.get::<String, _>(0),
                    (
                        r.get::<i64, _>(1),
                        r.get::<i64, _>(2) as u64,
                        r.get::<Option<String>, _>(3),
                    ),
                );
            }
        }
        Ok(map)
    }

    /// Preload all cached artwork IDs and file paths in one query.
    pub async fn list_all_artwork_paths(&self) -> Result<std::collections::HashMap<String, String>> {
        let rows = sqlx::query("SELECT id, file_path FROM artwork")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get::<String, _>(0), r.get::<String, _>(1)))
            .collect())
    }

    fn map_track_row(r: sqlx::sqlite::SqliteRow) -> Track {
        Track {
            id: r.get(0),
            album_id: r.get(1),
            album_title: r.get(2),
            artist_id: r.get(3),
            artist_name: r.get(4),
            title: r.get(5),
            track_number: r.get::<Option<i64>, _>(6).map(|v| v as u32),
            disc_number: r.get::<Option<i64>, _>(7).map(|v| v as u32),
            duration_ms: r.get::<i64, _>(8) as u64,
            composer: r.get(9),
            genre: r.get(10),
            year: r.get(11),
            codec: AudioCodec::from_db_str(&r.get::<String, _>(12)),
            sample_rate: r.get::<i64, _>(13) as u32,
            bit_depth: r.get::<i64, _>(14) as u8,
            channels: r.get::<i64, _>(15) as u8,
            file_path: r.get(16),
            file_size_bytes: r.get::<i64, _>(17) as u64,
            artwork_id: r.get(18),
            created_at: r.try_get::<i64, _>("track_created_at").unwrap_or(0),
        }
    }

    const TRACK_SELECT: &'static str = "
        SELECT
            t.id, t.album_id, al.title AS album_title,
            t.artist_id, ar.name AS artist_name,
            t.title, t.track_number, t.disc_number,
            t.duration_ms, t.composer, t.genre, t.year,
            t.codec, t.sample_rate, t.bit_depth, t.channels,
            t.file_path, t.file_size_bytes,
            COALESCE(
                NULLIF(t.artwork_id, ''),
                NULLIF(al.artwork_id, ''),
                (SELECT t_art.artwork_id
                 FROM tracks t_art
                 WHERE t_art.album_id = t.album_id
                   AND NULLIF(t_art.artwork_id, '') IS NOT NULL
                 LIMIT 1)
            ) AS artwork_id,
            t.created_at AS track_created_at
        FROM tracks t
        LEFT JOIN albums al ON t.album_id = al.id
        LEFT JOIN artists ar ON t.artist_id = ar.id
    ";

    pub async fn list_tracks(&self, limit: i64, offset: i64) -> Result<Vec<Track>> {
        let sql = format!(
            "{} ORDER BY al.title ASC, COALESCE(t.disc_number, 1) ASC, COALESCE(t.track_number, 0) ASC, t.title ASC LIMIT ? OFFSET ?",
            Self::TRACK_SELECT
        );
        let rows = sqlx::query(&sql)
            .bind(limit)
            .bind(offset)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(rows.into_iter().map(Self::map_track_row).collect())
    }

    pub async fn list_tracks_page(&self, limit: i64, offset: i64) -> Result<(Vec<Track>, u64)> {
        let clamped_limit = limit.clamp(1, 5000);
        let clamped_offset = offset.max(0);
        let total = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM tracks")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let sql = format!(
            "{} ORDER BY al.title ASC, COALESCE(t.disc_number, 1) ASC, COALESCE(t.track_number, 0) ASC, t.title ASC LIMIT ? OFFSET ?",
            Self::TRACK_SELECT
        );
        let rows = sqlx::query(&sql)
            .bind(clamped_limit)
            .bind(clamped_offset)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok((
            rows.into_iter().map(Self::map_track_row).collect(),
            total.max(0) as u64,
        ))
    }

    pub async fn list_tracks_by_album(&self, album_id: &str) -> Result<Vec<Track>> {
        let sql = format!(
            "{} WHERE t.album_id = ? ORDER BY COALESCE(t.disc_number, 1) ASC, COALESCE(t.track_number, 0) ASC, t.title ASC",
            Self::TRACK_SELECT
        );
        let rows = sqlx::query(&sql)
            .bind(album_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(rows.into_iter().map(Self::map_track_row).collect())
    }

    pub async fn get_track(&self, track_id: &str) -> Result<Track> {
        let sql = format!("{} WHERE t.id = ?", Self::TRACK_SELECT);
        let row = sqlx::query(&sql)
            .bind(track_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .ok_or_else(|| ResonanceError::TrackNotFound(track_id.to_string()))?;
        Ok(Self::map_track_row(row))
    }

    /// Fast full-text search using SQLite FTS5 per entity type with case-insensitive substring fallback.
    pub async fn search(&self, query: &str) -> Result<SearchResults> {
        const MAX_ARTISTS: usize = 30;
        const MAX_ALBUMS: usize = 40;
        const MAX_TRACKS: usize = 60;

        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(SearchResults {
                query: String::new(),
                ..Default::default()
            });
        }

        let q_lower = trimmed.to_lowercase();
        let like_pattern = escape_sql_like(trimmed);

        // Escape FTS5 token characters safely and append prefix wildcard
        let sanitized: Vec<String> = trimmed
            .split_whitespace()
            .map(|tok| {
                let clean: String = tok
                    .chars()
                    .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                if clean.is_empty() {
                    String::new()
                } else {
                    format!("\"{clean}\"*")
                }
            })
            .filter(|s| !s.is_empty())
            .collect();
        let fts_expr = (!sanitized.is_empty()).then(|| sanitized.join(" "));

        // Query each entity type independently so matching tracks cannot crowd out artists or albums.
        let mut artist_ids: Vec<String> = Vec::new();
        let mut artist_seen = std::collections::HashSet::new();
        if let Some(ref expr) = fts_expr {
            let rows = sqlx::query(
                "SELECT entity_id FROM search_index
                 WHERE entity_type = 'artist' AND search_index MATCH ?
                 ORDER BY bm25(search_index)
                 LIMIT ?",
            )
            .bind(expr)
            .bind(MAX_ARTISTS as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for row in rows {
                let id: String = row.get(0);
                if artist_seen.insert(id.clone()) {
                    artist_ids.push(id);
                }
            }
        }
        if artist_ids.is_empty() {
            let rows = sqlx::query(
                "SELECT id FROM artists
                 WHERE name LIKE ? ESCAPE '\\' COLLATE NOCASE
                    OR COALESCE(sort_name, '') LIKE ? ESCAPE '\\' COLLATE NOCASE
                 ORDER BY name ASC
                 LIMIT ?",
            )
            .bind(&like_pattern)
            .bind(&like_pattern)
            .bind(MAX_ARTISTS as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for row in rows {
                if artist_ids.len() >= MAX_ARTISTS {
                    break;
                }
                let id: String = row.get(0);
                if artist_seen.insert(id.clone()) {
                    artist_ids.push(id);
                }
            }
        }

        let mut album_ids: Vec<String> = Vec::new();
        let mut album_seen = std::collections::HashSet::new();
        if let Some(ref expr) = fts_expr {
            let rows = sqlx::query(
                "SELECT entity_id FROM search_index
                 WHERE entity_type = 'album' AND search_index MATCH ?
                 ORDER BY bm25(search_index)
                 LIMIT ?",
            )
            .bind(expr)
            .bind(MAX_ALBUMS as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for row in rows {
                let id: String = row.get(0);
                if album_seen.insert(id.clone()) {
                    album_ids.push(id);
                }
            }
        }
        if album_ids.is_empty() {
            let rows = sqlx::query(
                "SELECT al.id FROM albums al
                 LEFT JOIN artists ar ON al.album_artist_id = ar.id
                 WHERE al.title LIKE ? ESCAPE '\\' COLLATE NOCASE
                    OR COALESCE(ar.name, '') LIKE ? ESCAPE '\\' COLLATE NOCASE
                 ORDER BY al.title ASC
                 LIMIT ?",
            )
            .bind(&like_pattern)
            .bind(&like_pattern)
            .bind(MAX_ALBUMS as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for row in rows {
                if album_ids.len() >= MAX_ALBUMS {
                    break;
                }
                let id: String = row.get(0);
                if album_seen.insert(id.clone()) {
                    album_ids.push(id);
                }
            }
        }

        let mut track_ids: Vec<String> = Vec::new();
        let mut track_seen = std::collections::HashSet::new();
        if let Some(ref expr) = fts_expr {
            let rows = sqlx::query(
                "SELECT entity_id FROM search_index
                 WHERE entity_type = 'track' AND search_index MATCH ?
                 ORDER BY bm25(search_index)
                 LIMIT ?",
            )
            .bind(expr)
            .bind(MAX_TRACKS as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for row in rows {
                let id: String = row.get(0);
                if track_seen.insert(id.clone()) {
                    track_ids.push(id);
                }
            }
        }
        if track_ids.is_empty() {
            let rows = sqlx::query(
                "SELECT t.id FROM tracks t
                 LEFT JOIN artists ar ON t.artist_id = ar.id
                 LEFT JOIN albums al ON t.album_id = al.id
                 WHERE t.title LIKE ? ESCAPE '\\' COLLATE NOCASE
                    OR COALESCE(ar.name, '') LIKE ? ESCAPE '\\' COLLATE NOCASE
                    OR COALESCE(al.title, '') LIKE ? ESCAPE '\\' COLLATE NOCASE
                 ORDER BY t.title ASC
                 LIMIT ?",
            )
            .bind(&like_pattern)
            .bind(&like_pattern)
            .bind(&like_pattern)
            .bind(MAX_TRACKS as i64)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for row in rows {
                if track_ids.len() >= MAX_TRACKS {
                    break;
                }
                let id: String = row.get(0);
                if track_seen.insert(id.clone()) {
                    track_ids.push(id);
                }
            }
        }

        // Batch-fetch matching artists
        let mut artists = if artist_ids.is_empty() {
            Vec::new()
        } else {
            let placeholders = vec!["?"; artist_ids.len()].join(", ");
            let sql = format!(
                "SELECT
                    ar.id,
                    ar.name,
                    ar.sort_name,
                    ar.musicbrainz_id,
                    COALESCE(
                        (SELECT MIN(COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, '')))
                         FROM albums al
                         LEFT JOIN tracks t ON t.album_id = al.id AND NULLIF(al.artwork_id, '') IS NULL
                         WHERE al.album_artist_id = ar.id
                           AND COALESCE(NULLIF(al.artwork_id, ''), NULLIF(t.artwork_id, '')) IS NOT NULL),
                        (SELECT MIN(COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, '')))
                         FROM tracks t
                         LEFT JOIN albums al ON al.id = t.album_id AND NULLIF(t.artwork_id, '') IS NULL
                         WHERE t.artist_id = ar.id
                           AND COALESCE(NULLIF(t.artwork_id, ''), NULLIF(al.artwork_id, '')) IS NOT NULL)
                    ) AS artwork_id,
                    (SELECT COUNT(*) FROM albums al WHERE al.album_artist_id = ar.id) AS album_count,
                    (SELECT COUNT(*) FROM tracks t WHERE t.artist_id = ar.id) AS track_count,
                    ar.created_at
                 FROM artists ar
                 WHERE ar.id IN ({placeholders})"
            );
            let mut q = sqlx::query(&sql);
            for id in &artist_ids {
                q = q.bind(id);
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            rows.into_iter()
                .map(|r| Artist {
                    id: r.get(0),
                    name: r.get(1),
                    sort_name: r.get(2),
                    musicbrainz_id: r.get(3),
                    artwork_id: r.get(4),
                    photo_media_id: None,
                    album_count: r.get(5),
                    track_count: r.get(6),
                    created_at: r.get(7),
                })
                .collect()
        };
        artists.sort_by(|a, b| {
            search_match_rank(&a.name, &q_lower)
                .cmp(&search_match_rank(&b.name, &q_lower))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        // Batch-fetch matching albums (coalescing track artwork if album artwork_id is null)
        let mut albums = if album_ids.is_empty() {
            Vec::new()
        } else {
            let placeholders = vec!["?"; album_ids.len()].join(", ");
            let sql = format!(
                "SELECT
                    al.id,
                    al.title,
                    al.album_artist_id,
                    ar.name AS album_artist_name,
                    al.release_date,
                    al.genre,
                    al.label,
                    al.catalog_number,
                    COALESCE(
                        NULLIF(al.artwork_id, ''),
                        (SELECT t3.artwork_id FROM tracks t3 WHERE t3.album_id = al.id AND NULLIF(t3.artwork_id, '') IS NOT NULL LIMIT 1)
                    ) AS artwork_id,
                    COUNT(t.id) AS track_count,
                    COALESCE(SUM(t.duration_ms), 0) AS total_duration_ms,
                    (SELECT t2.codec FROM tracks t2 WHERE t2.album_id = al.id ORDER BY t2.sample_rate DESC, t2.bit_depth DESC LIMIT 1) AS primary_codec,
                    MAX(t.sample_rate) AS max_sample_rate,
                    MAX(t.bit_depth) AS max_bit_depth,
                    al.created_at
                 FROM albums al
                 LEFT JOIN artists ar ON al.album_artist_id = ar.id
                 LEFT JOIN tracks t ON t.album_id = al.id
                 WHERE al.id IN ({placeholders})
                 GROUP BY al.id"
            );
            let mut q = sqlx::query(&sql);
            for id in &album_ids {
                q = q.bind(id);
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            rows.into_iter()
                .map(|r| Album {
                    id: r.get(0),
                    title: r.get(1),
                    album_artist_id: r.get(2),
                    album_artist_name: r.get(3),
                    release_date: r.get(4),
                    genre: r.get(5),
                    label: r.get(6),
                    catalog_number: r.get(7),
                    artwork_id: r.get(8),
                    track_count: r.get(9),
                    total_duration_ms: r.get(10),
                    primary_codec: r
                        .get::<Option<String>, _>(11)
                        .map(|c| AudioCodec::from_db_str(&c)),
                    max_sample_rate: r.get::<Option<i64>, _>(12).map(|v| v as u32),
                    max_bit_depth: r.get::<Option<i64>, _>(13).map(|v| v as u8),
                    created_at: r.get(14),
                })
                .collect()
        };
        albums.sort_by(|a, b| {
            let rank = |al: &Album| {
                let title_rank = search_match_rank(&al.title, &q_lower);
                let artist_rank = al
                    .album_artist_name
                    .as_deref()
                    .map(|n| search_match_rank(n, &q_lower).saturating_add(1))
                    .unwrap_or(5);
                title_rank.min(artist_rank)
            };
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
        });

        // Batch-fetch matching tracks in one query (preserving title-match priority + FTS5 rank)
        let mut tracks = if track_ids.is_empty() {
            Vec::new()
        } else {
            let order_map: HashMap<&str, usize> = track_ids
                .iter()
                .enumerate()
                .map(|(idx, id)| (id.as_str(), idx))
                .collect();
            let placeholders = vec!["?"; track_ids.len()].join(", ");
            let sql = format!("{} WHERE t.id IN ({placeholders})", Self::TRACK_SELECT);
            let mut q = sqlx::query(&sql);
            for id in &track_ids {
                q = q.bind(id);
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            let mut fetched: Vec<Track> = rows.into_iter().map(Self::map_track_row).collect();
            fetched.sort_by(|a, b| {
                search_match_rank(&a.title, &q_lower)
                    .cmp(&search_match_rank(&b.title, &q_lower))
                    .then_with(|| {
                        let ia = order_map.get(a.id.as_str()).copied().unwrap_or(usize::MAX);
                        let ib = order_map.get(b.id.as_str()).copied().unwrap_or(usize::MAX);
                        ia.cmp(&ib)
                    })
                    .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            });
            fetched
        };
        tracks.truncate(MAX_TRACKS);

        Ok(SearchResults {
            query: trimmed.to_string(),
            artists,
            albums,
            tracks,
        })
    }

    // -------------------------------------------------------------------------
    // Network Attached Storage (SMB / NFS) Shares
    // -------------------------------------------------------------------------

    pub async fn insert_network_share(
        &self,
        id: &str,
        req: &CreateNetworkShareRequest,
        mount_point: &str,
    ) -> Result<StoredNetworkShare> {
        let now = Utc::now().timestamp();
        let nfs_sec = req.nfs_security.map(|s| s.as_mount_opt().to_string());

        sqlx::query(
            "INSERT INTO network_shares (
                id, name, protocol, host, share_path, mount_point,
                authenticated, username, password, domain, read_only,
                protocol_version, nfs_security, extra_options, auto_mount,
                created_at, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id)
        .bind(&req.name)
        .bind(req.protocol.as_db_str())
        .bind(&req.host)
        .bind(&req.share_path)
        .bind(mount_point)
        .bind(if req.authenticated { 1i64 } else { 0i64 })
        .bind(&req.username)
        .bind(&req.password)
        .bind(&req.domain)
        .bind(if req.read_only { 1i64 } else { 0i64 })
        .bind(&req.protocol_version)
        .bind(&nfs_sec)
        .bind(&req.extra_options)
        .bind(if req.auto_mount { 1i64 } else { 0i64 })
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(format!("failed to save network share: {e}")))?;

        self.get_network_share(id).await
    }

    fn map_network_share_row(r: sqlx::sqlite::SqliteRow) -> Result<StoredNetworkShare> {
        let proto_str: String = r.get(2);
        let protocol = NetworkShareProtocol::from_db_str(&proto_str)?;
        let nfs_sec_opt: Option<String> = r.get(12);
        let nfs_security = match nfs_sec_opt {
            Some(ref s) if !s.is_empty() => Some(NfsSecurity::from_str_opt(s)?),
            _ => None,
        };
        Ok(StoredNetworkShare {
            share: NetworkShare {
                id: r.get(0),
                name: r.get(1),
                protocol,
                host: r.get(3),
                share_path: r.get(4),
                mount_point: r.get(5),
                authenticated: r.get::<i64, _>(6) != 0,
                username: r.get(7),
                domain: r.get(9),
                read_only: r.get::<i64, _>(10) != 0,
                protocol_version: r.get(11),
                nfs_security,
                extra_options: r.get(13),
                auto_mount: r.get::<i64, _>(14) != 0,
                status: ShareMountStatus::Unmounted,
                created_at: r.get(15),
                updated_at: r.get(16),
            },
            password: r.get(8),
        })
    }

    const SHARE_SELECT: &'static str = "
        SELECT
            id, name, protocol, host, share_path, mount_point,
            authenticated, username, password, domain, read_only,
            protocol_version, nfs_security, extra_options, auto_mount,
            created_at, updated_at
        FROM network_shares
    ";

    pub async fn list_network_shares(&self) -> Result<Vec<StoredNetworkShare>> {
        let sql = format!("{} ORDER BY created_at ASC", Self::SHARE_SELECT);
        let rows = sqlx::query(&sql)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        rows.into_iter().map(Self::map_network_share_row).collect()
    }

    pub async fn get_network_share(&self, id: &str) -> Result<StoredNetworkShare> {
        let sql = format!("{} WHERE id = ?", Self::SHARE_SELECT);
        let row = sqlx::query(&sql)
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .ok_or_else(|| ResonanceError::NotFound(format!("network share not found: {id}")))?;
        Self::map_network_share_row(row)
    }

    pub async fn delete_network_share(&self, id: &str) -> Result<()> {
        let res = sqlx::query("DELETE FROM network_shares WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if res.rows_affected() == 0 {
            return Err(ResonanceError::NotFound(format!(
                "network share not found: {id}"
            )));
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Synchronized Zone Groups
    // -------------------------------------------------------------------------

    pub async fn save_zone_group(
        &self,
        id: &str,
        name: &str,
        members: &[(String, i32)],
    ) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        let now = Utc::now().timestamp();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(format!("failed starting zone group tx: {e}")))?;

        sqlx::query(
            "INSERT INTO zone_groups (id, name, created_at, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, updated_at = excluded.updated_at",
        )
        .bind(id)
        .bind(name)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(format!("failed saving zone group: {e}")))?;

        sqlx::query("DELETE FROM zone_group_members WHERE group_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        for (pos, (member_id, offset_ms)) in members.iter().enumerate() {
            sqlx::query(
                "INSERT INTO zone_group_members (group_id, member_zone_id, position, sync_offset_ms)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(id)
            .bind(member_id)
            .bind(pos as i64)
            .bind(*offset_ms as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(format!("failed committing zone group tx: {e}")))?;

        Ok(())
    }

    pub async fn update_zone_group_member_offset(
        &self,
        group_id: &str,
        member_zone_id: &str,
        offset_ms: i32,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        sqlx::query(
            "UPDATE zone_group_members SET sync_offset_ms = ?
             WHERE group_id = ? AND member_zone_id = ?",
        )
        .bind(offset_ms as i64)
        .bind(group_id)
        .bind(member_zone_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        sqlx::query("UPDATE zone_groups SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(group_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn list_zone_groups(&self) -> Result<Vec<(String, String, Vec<(String, i32)>)>> {
        let groups = sqlx::query("SELECT id, name FROM zone_groups ORDER BY created_at ASC")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut out = Vec::with_capacity(groups.len());
        for g in groups {
            let gid: String = g.get(0);
            let gname: String = g.get(1);
            let mrows = sqlx::query(
                "SELECT member_zone_id, sync_offset_ms FROM zone_group_members
                 WHERE group_id = ? ORDER BY position ASC",
            )
            .bind(&gid)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            let members = mrows
                .into_iter()
                .map(|r| (r.get::<String, _>(0), r.get::<i64, _>(1) as i32))
                .collect();
            out.push((gid, gname, members));
        }
        Ok(out)
    }

    pub async fn delete_zone_group(&self, id: &str) -> Result<()> {
        sqlx::query("DELETE FROM zone_groups WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Server-Side Metadata & Lyrics Enrichment (LRCLIB + MusicBrainz)
    // -------------------------------------------------------------------------

    pub async fn get_metadata_config_override(&self) -> Result<Option<MetadataConfig>> {
        let row = sqlx::query("SELECT value_json FROM server_settings WHERE key = 'metadata_config'")
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        match row {
            Some(r) => {
                let raw: String = r.get(0);
                let cfg = serde_json::from_str(&raw)
                    .map_err(|e| ResonanceError::Database(format!("invalid metadata_config JSON: {e}")))?;
                Ok(Some(cfg))
            }
            None => Ok(None),
        }
    }

    pub async fn save_metadata_config_override(&self, cfg: &MetadataConfig) -> Result<()> {
        let json = serde_json::to_string(cfg)
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO server_settings (key, value_json, updated_at)
             VALUES ('metadata_config', ?, ?)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        )
        .bind(json)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_track_enrichment(&self, rec: &TrackEnrichmentRecord) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        sqlx::query(
            "INSERT INTO track_enrichment (
                track_id, lyrics_text, lyrics_synced, lyrics_source,
                lrclib_status, musicbrainz_status,
                musicbrainz_recording_id, musicbrainz_release_id, musicbrainz_artist_id, isrc,
                enriched_composer, enriched_genre, enriched_year, enriched_release_date,
                enriched_label, enriched_catalog_number, enriched_at, disk_written_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(track_id) DO UPDATE SET
                lyrics_text = COALESCE(excluded.lyrics_text, track_enrichment.lyrics_text),
                lyrics_synced = CASE
                    WHEN excluded.lyrics_text IS NOT NULL THEN excluded.lyrics_synced
                    ELSE track_enrichment.lyrics_synced
                END,
                lyrics_source = COALESCE(excluded.lyrics_source, track_enrichment.lyrics_source),
                lrclib_status = COALESCE(excluded.lrclib_status, track_enrichment.lrclib_status),
                musicbrainz_status = COALESCE(excluded.musicbrainz_status, track_enrichment.musicbrainz_status),
                musicbrainz_recording_id = COALESCE(excluded.musicbrainz_recording_id, track_enrichment.musicbrainz_recording_id),
                musicbrainz_release_id = COALESCE(excluded.musicbrainz_release_id, track_enrichment.musicbrainz_release_id),
                musicbrainz_artist_id = COALESCE(excluded.musicbrainz_artist_id, track_enrichment.musicbrainz_artist_id),
                isrc = COALESCE(excluded.isrc, track_enrichment.isrc),
                enriched_composer = COALESCE(excluded.enriched_composer, track_enrichment.enriched_composer),
                enriched_genre = COALESCE(excluded.enriched_genre, track_enrichment.enriched_genre),
                enriched_year = COALESCE(excluded.enriched_year, track_enrichment.enriched_year),
                enriched_release_date = COALESCE(excluded.enriched_release_date, track_enrichment.enriched_release_date),
                enriched_label = COALESCE(excluded.enriched_label, track_enrichment.enriched_label),
                enriched_catalog_number = COALESCE(excluded.enriched_catalog_number, track_enrichment.enriched_catalog_number),
                enriched_at = excluded.enriched_at,
                disk_written_at = COALESCE(excluded.disk_written_at, track_enrichment.disk_written_at)",
        )
        .bind(&rec.track_id)
        .bind(&rec.lyrics_text)
        .bind(if rec.lyrics_synced { 1i64 } else { 0i64 })
        .bind(&rec.lyrics_source)
        .bind(&rec.lrclib_status)
        .bind(&rec.musicbrainz_status)
        .bind(&rec.musicbrainz_recording_id)
        .bind(&rec.musicbrainz_release_id)
        .bind(&rec.musicbrainz_artist_id)
        .bind(&rec.isrc)
        .bind(&rec.enriched_composer)
        .bind(&rec.enriched_genre)
        .bind(rec.enriched_year)
        .bind(&rec.enriched_release_date)
        .bind(&rec.enriched_label)
        .bind(&rec.enriched_catalog_number)
        .bind(rec.enriched_at)
        .bind(rec.disk_written_at)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn get_track_enrichment(
        &self,
        track_id: &str,
    ) -> Result<Option<TrackEnrichmentRecord>> {
        let row = sqlx::query(
            "SELECT track_id, lyrics_text, lyrics_synced, lyrics_source,
                    lrclib_status, musicbrainz_status,
                    musicbrainz_recording_id, musicbrainz_release_id, musicbrainz_artist_id, isrc,
                    enriched_composer, enriched_genre, enriched_year, enriched_release_date,
                    enriched_label, enriched_catalog_number, enriched_at, disk_written_at
             FROM track_enrichment WHERE track_id = ?",
        )
        .bind(track_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(row.map(|r| TrackEnrichmentRecord {
            track_id: r.get(0),
            lyrics_text: r.get(1),
            lyrics_synced: r.get::<i64, _>(2) != 0,
            lyrics_source: r.get(3),
            lrclib_status: r.get(4),
            musicbrainz_status: r.get(5),
            musicbrainz_recording_id: r.get(6),
            musicbrainz_release_id: r.get(7),
            musicbrainz_artist_id: r.get(8),
            isrc: r.get(9),
            enriched_composer: r.get(10),
            enriched_genre: r.get(11),
            enriched_year: r.get(12),
            enriched_release_date: r.get(13),
            enriched_label: r.get(14),
            enriched_catalog_number: r.get(15),
            enriched_at: r.get(16),
            disk_written_at: r.get(17),
        }))
    }

    /// Look up an already-cached `TrackEnrichmentRecord` from another track with the exact same
    /// `(title, artist_name, album_title)` (case-insensitive) so duplicate editions or re-imported
    /// copies reuse our server DB cache without hitting LRCLIB or MusicBrainz twice
    pub async fn find_cached_enrichment_by_signature(
        &self,
        title: &str,
        artist_name: Option<&str>,
        album_title: Option<&str>,
        exclude_track_id: &str,
    ) -> Result<Option<TrackEnrichmentRecord>> {
        let row = sqlx::query(
            "SELECT e.track_id, e.lyrics_text, e.lyrics_synced, e.lyrics_source,
                    e.lrclib_status, e.musicbrainz_status,
                    e.musicbrainz_recording_id, e.musicbrainz_release_id, e.musicbrainz_artist_id, e.isrc,
                    e.enriched_composer, e.enriched_genre, e.enriched_year, e.enriched_release_date,
                    e.enriched_label, e.enriched_catalog_number, e.enriched_at, e.disk_written_at
             FROM track_enrichment e
             JOIN tracks t ON t.id = e.track_id
             LEFT JOIN artists ar ON ar.id = t.artist_id
             LEFT JOIN albums al ON al.id = t.album_id
             WHERE t.id != ?
               AND LOWER(TRIM(t.title)) = LOWER(TRIM(?))
               AND LOWER(TRIM(COALESCE(ar.name, ''))) = LOWER(TRIM(?))
               AND LOWER(TRIM(COALESCE(al.title, ''))) = LOWER(TRIM(?))
               AND (e.lrclib_status IN ('found', 'not_found', 'local_synced')
                    OR e.musicbrainz_status IN ('found', 'not_found'))
             LIMIT 1",
        )
        .bind(exclude_track_id)
        .bind(title)
        .bind(artist_name.unwrap_or_default())
        .bind(album_title.unwrap_or_default())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(row.map(|r| TrackEnrichmentRecord {
            track_id: r.get(0),
            lyrics_text: r.get(1),
            lyrics_synced: r.get::<i64, _>(2) != 0,
            lyrics_source: r.get(3),
            lrclib_status: r.get(4),
            musicbrainz_status: r.get(5),
            musicbrainz_recording_id: r.get(6),
            musicbrainz_release_id: r.get(7),
            musicbrainz_artist_id: r.get(8),
            isrc: r.get(9),
            enriched_composer: r.get(10),
            enriched_genre: r.get(11),
            enriched_year: r.get(12),
            enriched_release_date: r.get(13),
            enriched_label: r.get(14),
            enriched_catalog_number: r.get(15),
            enriched_at: r.get(16),
            disk_written_at: r.get(17),
        }))
    }

    pub async fn upsert_album_enrichment(&self, rec: &AlbumEnrichmentRecord) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        sqlx::query(
            "INSERT INTO album_enrichment (
                album_id, musicbrainz_release_id, musicbrainz_release_group_id,
                album_notes, release_date, record_label, catalog_number, genre, country, enriched_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(album_id) DO UPDATE SET
                musicbrainz_release_id = COALESCE(excluded.musicbrainz_release_id, album_enrichment.musicbrainz_release_id),
                musicbrainz_release_group_id = COALESCE(excluded.musicbrainz_release_group_id, album_enrichment.musicbrainz_release_group_id),
                album_notes = COALESCE(excluded.album_notes, album_enrichment.album_notes),
                release_date = COALESCE(excluded.release_date, album_enrichment.release_date),
                record_label = COALESCE(excluded.record_label, album_enrichment.record_label),
                catalog_number = COALESCE(excluded.catalog_number, album_enrichment.catalog_number),
                genre = COALESCE(excluded.genre, album_enrichment.genre),
                country = COALESCE(excluded.country, album_enrichment.country),
                enriched_at = excluded.enriched_at",
        )
        .bind(&rec.album_id)
        .bind(&rec.musicbrainz_release_id)
        .bind(&rec.musicbrainz_release_group_id)
        .bind(&rec.album_notes)
        .bind(&rec.release_date)
        .bind(&rec.record_label)
        .bind(&rec.catalog_number)
        .bind(&rec.genre)
        .bind(&rec.country)
        .bind(rec.enriched_at)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn get_album_enrichment(
        &self,
        album_id: &str,
    ) -> Result<Option<AlbumEnrichmentRecord>> {
        let row = sqlx::query(
            "SELECT album_id, musicbrainz_release_id, musicbrainz_release_group_id,
                    album_notes, release_date, record_label, catalog_number, genre, country, enriched_at
             FROM album_enrichment WHERE album_id = ?",
        )
        .bind(album_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(row.map(|r| AlbumEnrichmentRecord {
            album_id: r.get(0),
            musicbrainz_release_id: r.get(1),
            musicbrainz_release_group_id: r.get(2),
            album_notes: r.get(3),
            release_date: r.get(4),
            record_label: r.get(5),
            catalog_number: r.get(6),
            genre: r.get(7),
            country: r.get(8),
            enriched_at: r.get(9),
        }))
    }

    pub async fn upsert_artist_enrichment(&self, rec: &ArtistEnrichmentRecord) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        let tags_json = serde_json::to_string(&rec.tags)
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        sqlx::query(
            "INSERT INTO artist_enrichment (
                artist_id, musicbrainz_artist_id, artist_bio, artist_type,
                area, life_span, disambiguation, tags_json, enriched_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT(artist_id) DO UPDATE SET
                musicbrainz_artist_id = COALESCE(excluded.musicbrainz_artist_id, artist_enrichment.musicbrainz_artist_id),
                artist_bio = COALESCE(excluded.artist_bio, artist_enrichment.artist_bio),
                artist_type = COALESCE(excluded.artist_type, artist_enrichment.artist_type),
                area = COALESCE(excluded.area, artist_enrichment.area),
                life_span = COALESCE(excluded.life_span, artist_enrichment.life_span),
                disambiguation = COALESCE(excluded.disambiguation, artist_enrichment.disambiguation),
                tags_json = COALESCE(excluded.tags_json, artist_enrichment.tags_json),
                enriched_at = excluded.enriched_at",
        )
        .bind(&rec.artist_id)
        .bind(&rec.musicbrainz_artist_id)
        .bind(&rec.artist_bio)
        .bind(&rec.artist_type)
        .bind(&rec.area)
        .bind(&rec.life_span)
        .bind(&rec.disambiguation)
        .bind(tags_json)
        .bind(rec.enriched_at)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn get_artist_enrichment(
        &self,
        artist_id: &str,
    ) -> Result<Option<ArtistEnrichmentRecord>> {
        let row = sqlx::query(
            "SELECT artist_id, musicbrainz_artist_id, artist_bio, artist_type,
                    area, life_span, disambiguation, tags_json, enriched_at
             FROM artist_enrichment WHERE artist_id = ?",
        )
        .bind(artist_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(row.map(|r| {
            let tags_raw: Option<String> = r.get(7);
            let tags = tags_raw
                .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                .unwrap_or_default();
            ArtistEnrichmentRecord {
                artist_id: r.get(0),
                musicbrainz_artist_id: r.get(1),
                artist_bio: r.get(2),
                artist_type: r.get(3),
                area: r.get(4),
                life_span: r.get(5),
                disambiguation: r.get(6),
                tags,
                enriched_at: r.get(8),
            }
        }))
    }

    /// Merge richer MusicBrainz metadata into the primary SQLite `tracks`, `albums`, and `artists`
    /// tables (strictly filling missing fields or upgrading date precision like `YYYY` -> `YYYY-MM-DD`)
    /// without touching any audio file on disk. Returns `true` if any DB column was enriched.
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_db_enrichment_if_richer(
        &self,
        track: &Track,
        composer: Option<&str>,
        genre: Option<&str>,
        year: Option<i32>,
        release_date: Option<&str>,
        label: Option<&str>,
        catalog_number: Option<&str>,
        mb_release_id: Option<&str>,
        mb_artist_id: Option<&str>,
    ) -> Result<bool> {
        let _write_guard = self.write_lock.lock().await;
        let now = Utc::now().timestamp();
        let mut changed = false;

        // Track-level DB enrichment (only fill missing fields)
        let new_composer = if track
            .composer
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            composer.filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        let new_genre = if track.genre.as_deref().is_none_or(|s| s.trim().is_empty()) {
            genre.filter(|s| !s.trim().is_empty())
        } else {
            None
        };
        let new_year = if track.year.is_none() { year } else { None };

        if new_composer.is_some() || new_genre.is_some() || new_year.is_some() {
            sqlx::query(
                "UPDATE tracks SET
                    composer = COALESCE(?, composer),
                    genre = COALESCE(?, genre),
                    year = COALESCE(?, year),
                    updated_at = ?
                 WHERE id = ?",
            )
            .bind(new_composer)
            .bind(new_genre)
            .bind(new_year)
            .bind(now)
            .bind(&track.id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

            // Refresh track FTS5 entry via O(log N) search_index_map so newly enriched
            // composer & genre are instantly searchable without full FTS5 table scans.
            let eff_composer = new_composer
                .or(track.composer.as_deref())
                .unwrap_or_default();
            let eff_genre = new_genre.or(track.genre.as_deref()).unwrap_or_default();
            let mut tx = self
                .pool
                .begin()
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            Self::delete_search_index_batch_tx(&mut tx, "track", std::slice::from_ref(&track.id))
                .await?;
            Self::insert_search_index_tx(
                &mut tx,
                "track",
                &track.id,
                &track.title,
                track.artist_name.as_deref().unwrap_or_default(),
                track.album_title.as_deref().unwrap_or_default(),
                eff_composer,
                eff_genre,
            )
            .await?;
            tx.commit()
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            self.bump_library_version();
            changed = true;
        }

        // Album-level DB enrichment (fill missing fields or upgrade date precision)
        if let Some(ref album_id) = track.album_id
            && let Ok(Some(al_row)) = sqlx::query(
                "SELECT release_date, genre, label, catalog_number FROM albums WHERE id = ?",
            )
            .bind(album_id)
            .fetch_optional(&self.pool)
            .await
        {
            let al_release_date: Option<String> = al_row.get(0);
            let al_genre: Option<String> = al_row.get(1);
            let al_label: Option<String> = al_row.get(2);
            let al_catalog_number: Option<String> = al_row.get(3);

            let richer_date = release_date.filter(|cand| {
                let c = cand.trim();
                if c.is_empty() {
                    return false;
                }
                match al_release_date.as_deref().map(str::trim) {
                    None | Some("") => true,
                    Some(existing) => c.len() > existing.len() && c.starts_with(existing),
                }
            });
            let new_al_genre = if al_genre.as_deref().is_none_or(|s| s.trim().is_empty()) {
                genre.filter(|s| !s.trim().is_empty())
            } else {
                None
            };
            let new_label = if al_label.as_deref().is_none_or(|s| s.trim().is_empty()) {
                label.filter(|s| !s.trim().is_empty())
            } else {
                None
            };
            let new_cat = if al_catalog_number
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                catalog_number.filter(|s| !s.trim().is_empty())
            } else {
                None
            };
            let new_mb_rel = mb_release_id.filter(|s| !s.trim().is_empty());

            if richer_date.is_some()
                || new_al_genre.is_some()
                || new_label.is_some()
                || new_cat.is_some()
                || new_mb_rel.is_some()
            {
                sqlx::query(
                    "UPDATE albums SET
                        release_date = COALESCE(?, release_date),
                        genre = COALESCE(?, genre),
                        label = COALESCE(?, label),
                        catalog_number = COALESCE(?, catalog_number),
                        musicbrainz_release_id = COALESCE(musicbrainz_release_id, ?),
                        updated_at = ?
                     WHERE id = ?",
                )
                .bind(richer_date)
                .bind(new_al_genre)
                .bind(new_label)
                .bind(new_cat)
                .bind(new_mb_rel)
                .bind(now)
                .bind(album_id)
                .execute(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
                changed = true;
            }
        }

        // Artist-level MusicBrainz ID enrichment
        if let Some(ref artist_id) = track.artist_id
            && let Some(mb_aid) = mb_artist_id.filter(|s| !s.trim().is_empty())
        {
            let res = sqlx::query(
                "UPDATE artists SET musicbrainz_id = ?, updated_at = ?
                 WHERE id = ? AND (musicbrainz_id IS NULL OR musicbrainz_id = '')",
            )
            .bind(mb_aid)
            .bind(now)
            .bind(artist_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            if res.rows_affected() > 0 {
                changed = true;
            }
        }

        Ok(changed)
    }

    /// Update stored file size & mtime after opt-in on-disk tag writing so subsequent incremental
    /// rescans recognize the file cleanly without unnecessary re-import churn.
    pub async fn update_track_file_stat(
        &self,
        track_id: &str,
        file_size_bytes: u64,
        file_modified_at: i64,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        sqlx::query(
            "UPDATE tracks SET file_size_bytes = ?, file_modified_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(file_size_bytes as i64)
        .bind(file_modified_at)
        .bind(now)
        .bind(track_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    /// List tracks that have not yet been fully settled in cache (missing enrichment row, or
    /// previously deferred by a temporary `rate_limited` / `unavailable` status), or all tracks
    /// when `force == true`.
    pub async fn list_tracks_for_enrichment(&self, force: bool, limit: i64) -> Result<Vec<Track>> {
        let query_str = if force {
            "SELECT t.id FROM tracks t ORDER BY t.created_at DESC LIMIT ?"
        } else {
            "SELECT t.id FROM tracks t
             LEFT JOIN track_enrichment e ON e.track_id = t.id
             WHERE e.track_id IS NULL
                OR e.lrclib_status IN ('rate_limited', 'unavailable')
                OR e.musicbrainz_status IN ('rate_limited', 'unavailable')
             ORDER BY t.created_at DESC LIMIT ?"
        };
        let rows = sqlx::query(query_str)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut tracks = Vec::with_capacity(rows.len());
        for r in rows {
            let tid: String = r.get(0);
            if let Ok(t) = self.get_track(&tid).await {
                tracks.push(t);
            }
        }
        Ok(tracks)
    }

    // -------------------------------------------------------------------------
    // Sandboxed Plugin Registry, Per-Plugin Settings & Isolated KV Storage
    // -------------------------------------------------------------------------

    pub async fn get_strict_bit_perfect_mode(&self) -> Result<Option<bool>> {
        let row = sqlx::query(
            "SELECT value_json FROM server_settings WHERE key = 'strict_bit_perfect_mode'",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        match row {
            Some(r) => {
                let raw: String = r.get(0);
                let val: bool = serde_json::from_str(&raw).map_err(|e| {
                    ResonanceError::Database(format!("invalid strict_bit_perfect_mode JSON: {e}"))
                })?;
                Ok(Some(val))
            }
            None => Ok(None),
        }
    }

    pub async fn save_strict_bit_perfect_mode(&self, enabled: bool) -> Result<()> {
        let json = serde_json::to_string(&enabled)
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO server_settings (key, value_json, updated_at)
             VALUES ('strict_bit_perfect_mode', ?, ?)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
        )
        .bind(json)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn upsert_plugin(
        &self,
        manifest: &PluginManifest,
        package_path: &str,
        digest_blake3: &str,
        enabled: bool,
        priority: i32,
    ) -> Result<StoredPlugin> {
        let manifest_json = serde_json::to_string(manifest)
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let affects_bp = if manifest.effective_affects_bit_perfect() {
            1i64
        } else {
            0i64
        };
        let now = Utc::now().timestamp();

        sqlx::query(
            "INSERT INTO plugins (
                id, manifest_json, affects_bit_perfect, enabled, priority,
                package_path, digest_blake3, installed_at, fault_count, last_error
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0, NULL)
             ON CONFLICT(id) DO UPDATE SET
                manifest_json = excluded.manifest_json,
                affects_bit_perfect = excluded.affects_bit_perfect,
                enabled = excluded.enabled,
                priority = excluded.priority,
                package_path = excluded.package_path,
                digest_blake3 = excluded.digest_blake3,
                installed_at = excluded.installed_at,
                fault_count = 0,
                last_error = NULL",
        )
        .bind(&manifest.id)
        .bind(manifest_json)
        .bind(affects_bp)
        .bind(if enabled { 1i64 } else { 0i64 })
        .bind(priority)
        .bind(package_path)
        .bind(digest_blake3)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        // Seed default values for any setting keys not yet present
        for s in &manifest.settings {
            if !s.default.is_null() && s.kind != PluginSettingKind::Secret {
                let val_json = serde_json::to_string(&s.default)
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
                sqlx::query(
                    "INSERT OR IGNORE INTO plugin_settings (plugin_id, key, value_json, is_secret)
                     VALUES (?, ?, ?, 0)",
                )
                .bind(&manifest.id)
                .bind(&s.key)
                .bind(val_json)
                .execute(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
        }

        self.get_plugin(&manifest.id).await
    }

    pub async fn get_plugin(&self, id: &str) -> Result<StoredPlugin> {
        let row = sqlx::query(
            "SELECT manifest_json, affects_bit_perfect, enabled, priority,
                    package_path, digest_blake3, installed_at, fault_count, last_error
             FROM plugins WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?
        .ok_or_else(|| ResonanceError::PluginNotFound(id.to_string()))?;

        self.row_to_stored_plugin(row).await
    }

    pub async fn list_plugins(&self) -> Result<Vec<StoredPlugin>> {
        let rows = sqlx::query(
            "SELECT manifest_json, affects_bit_perfect, enabled, priority,
                    package_path, digest_blake3, installed_at, fault_count, last_error
             FROM plugins ORDER BY priority ASC, id ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(self.row_to_stored_plugin(r).await?);
        }
        Ok(out)
    }

    async fn row_to_stored_plugin(&self, r: sqlx::sqlite::SqliteRow) -> Result<StoredPlugin> {
        let manifest_json: String = r.get(0);
        let manifest: PluginManifest = serde_json::from_str(&manifest_json)
            .map_err(|e| ResonanceError::Database(format!("corrupt plugin manifest JSON: {e}")))?;
        let affects_bp_db: i64 = r.get(1);
        let enabled_db: i64 = r.get(2);
        let priority: i32 = r.get(3);
        let package_path: String = r.get(4);
        let digest_blake3: String = r.get(5);
        let installed_at: i64 = r.get(6);
        let fault_count: i64 = r.get(7);
        let last_error: Option<String> = r.get(8);
        let raw_settings = self.get_plugin_settings(&manifest.id).await?;

        Ok(StoredPlugin {
            affects_bit_perfect: affects_bp_db != 0 || manifest.effective_affects_bit_perfect(),
            manifest,
            enabled: enabled_db != 0,
            priority,
            package_path,
            digest_blake3,
            installed_at,
            fault_count: fault_count.max(0) as u32,
            last_error,
            raw_settings,
        })
    }

    pub async fn get_plugin_settings(&self, plugin_id: &str) -> Result<Map<String, Value>> {
        let rows = sqlx::query("SELECT key, value_json FROM plugin_settings WHERE plugin_id = ?")
            .bind(plugin_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut map = Map::new();
        for r in rows {
            let key: String = r.get(0);
            let raw: String = r.get(1);
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                map.insert(key, val);
            }
        }
        Ok(map)
    }

    pub async fn save_plugin_settings(
        &self,
        plugin_id: &str,
        settings: &Map<String, Value>,
        secret_keys: &std::collections::HashSet<String>,
    ) -> Result<()> {
        for (k, v) in settings {
            let is_secret = if secret_keys.contains(k) { 1i64 } else { 0i64 };
            let val_json =
                serde_json::to_string(v).map_err(|e| ResonanceError::Database(e.to_string()))?;
            sqlx::query(
                "INSERT INTO plugin_settings (plugin_id, key, value_json, is_secret)
                 VALUES (?, ?, ?, ?)
                 ON CONFLICT(plugin_id, key) DO UPDATE SET
                    value_json = excluded.value_json,
                    is_secret = excluded.is_secret",
            )
            .bind(plugin_id)
            .bind(k)
            .bind(val_json)
            .bind(is_secret)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }
        Ok(())
    }

    pub async fn set_plugin_enabled(&self, plugin_id: &str, enabled: bool) -> Result<()> {
        let res = sqlx::query(
            "UPDATE plugins SET enabled = ?, last_error = CASE WHEN ? = 1 THEN NULL ELSE last_error END WHERE id = ?",
        )
        .bind(if enabled { 1i64 } else { 0i64 })
        .bind(if enabled { 1i64 } else { 0i64 })
        .bind(plugin_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if res.rows_affected() == 0 {
            return Err(ResonanceError::PluginNotFound(plugin_id.to_string()));
        }
        Ok(())
    }

    pub async fn set_plugin_priority(&self, plugin_id: &str, priority: i32) -> Result<()> {
        let res = sqlx::query("UPDATE plugins SET priority = ? WHERE id = ?")
            .bind(priority)
            .bind(plugin_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if res.rows_affected() == 0 {
            return Err(ResonanceError::PluginNotFound(plugin_id.to_string()));
        }
        Ok(())
    }

    pub async fn record_plugin_fault(
        &self,
        plugin_id: &str,
        error: &str,
        auto_disable: bool,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE plugins
             SET fault_count = fault_count + 1,
                 last_error = ?,
                 enabled = CASE WHEN ? = 1 THEN 0 ELSE enabled END
             WHERE id = ?",
        )
        .bind(error)
        .bind(if auto_disable { 1i64 } else { 0i64 })
        .bind(plugin_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn delete_plugin(&self, plugin_id: &str) -> Result<String> {
        let stored = self.get_plugin(plugin_id).await?;
        // Remove blobs attached to this plugin or any of its per-zone DSP instances
        let _ = sqlx::query(
            "DELETE FROM plugin_blobs
             WHERE scope_id = ?
                OR scope_id IN (SELECT instance_id FROM zone_dsp_instances WHERE plugin_id = ?)",
        )
        .bind(plugin_id)
        .bind(plugin_id)
        .execute(&self.pool)
        .await;
        sqlx::query("DELETE FROM plugins WHERE id = ?")
            .bind(plugin_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        // Also remove any synced tracks belonging exclusively to this plugin source
        let _ = self.delete_tracks_for_plugin(plugin_id).await;
        Ok(stored.package_path)
    }

    pub async fn delete_tracks_for_plugin(&self, plugin_id: &str) -> Result<u64> {
        let lo = format!("{}{plugin_id}/", PluginTrackUri::PREFIX);
        let hi = format!("{}{plugin_id}0", PluginTrackUri::PREFIX);
        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let removed = sqlx::query("DELETE FROM tracks WHERE file_path >= ? AND file_path < ?")
            .bind(&lo)
            .bind(&hi)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .rows_affected();
        if removed > 0 {
            Self::prune_orphaned_albums_artists_and_search_index_tx(&mut tx).await?;
        }
        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if removed > 0 {
            self.bump_library_version();
        }
        Ok(removed)
    }

    fn plugin_uri_bounds(plugin_id: &str) -> (String, String) {
        let low = format!("{}{plugin_id}/", PluginTrackUri::PREFIX);
        let high = format!("{}{plugin_id}0", PluginTrackUri::PREFIX);
        (low, high)
    }

    /// Return all `plugin://<plugin_id>/...` track URIs currently stored in SQLite.
    pub async fn list_plugin_track_paths(
        &self,
        plugin_id: &str,
    ) -> Result<std::collections::HashSet<String>> {
        let (low, high) = Self::plugin_uri_bounds(plugin_id);
        let rows = sqlx::query(
            "SELECT file_path FROM tracks WHERE file_path >= ? AND file_path < ?",
        )
        .bind(&low)
        .bind(&high)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows.into_iter().map(|r| r.get::<String, _>(0)).collect())
    }

    /// Return `plugin://<plugin_id>/...` track URIs whose track or album currently lacks artwork.
    pub async fn list_plugin_tracks_missing_artwork(
        &self,
        plugin_id: &str,
    ) -> Result<std::collections::HashSet<String>> {
        let (low, high) = Self::plugin_uri_bounds(plugin_id);
        let rows = sqlx::query(
            "SELECT t.file_path
             FROM tracks t
             LEFT JOIN albums al ON t.album_id = al.id
             WHERE t.file_path >= ? AND t.file_path < ?
               AND (t.artwork_id IS NULL OR al.artwork_id IS NULL)",
        )
        .bind(&low)
        .bind(&high)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows.into_iter().map(|r| r.get::<String, _>(0)).collect())
    }

    /// Backfill `artwork_id` on existing tracks and their albums inside a single transaction.
    pub async fn backfill_artwork_for_track_paths(
        &self,
        pairs: &[(String, String)],
    ) -> Result<usize> {
        if pairs.is_empty() {
            return Ok(0);
        }
        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let now = Utc::now().timestamp();
        let mut updated = 0usize;
        for (file_path, art_id) in pairs {
            let res = sqlx::query(
                "UPDATE tracks SET artwork_id = ?, updated_at = ?
                 WHERE file_path = ? AND artwork_id IS NULL",
            )
            .bind(art_id)
            .bind(now)
            .bind(file_path)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
            updated += res.rows_affected() as usize;

            sqlx::query(
                "UPDATE albums SET artwork_id = ?, updated_at = ?
                 WHERE id = (SELECT album_id FROM tracks WHERE file_path = ? LIMIT 1)
                   AND artwork_id IS NULL",
            )
            .bind(art_id)
            .bind(now)
            .bind(file_path)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(updated)
    }

    /// Remove stale `plugin://<plugin_id>/...` tracks that are no longer present in `keep_paths`.
    pub async fn delete_plugin_tracks_not_in(
        &self,
        plugin_id: &str,
        keep_paths: &std::collections::HashSet<String>,
    ) -> Result<usize> {
        if keep_paths.is_empty() {
            return Ok(self.delete_tracks_for_plugin(plugin_id).await? as usize);
        }
        let lo = format!("{}{plugin_id}/", PluginTrackUri::PREFIX);
        let hi = format!("{}{plugin_id}0", PluginTrackUri::PREFIX);
        let rows =
            sqlx::query("SELECT id, file_path FROM tracks WHERE file_path >= ? AND file_path < ?")
                .bind(&lo)
                .bind(&hi)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let stale: Vec<String> = rows
            .into_iter()
            .filter_map(|r| {
                let id: String = r.get(0);
                let path: String = r.get(1);
                (!keep_paths.contains(&path)).then_some(id)
            })
            .collect();
        if stale.is_empty() {
            return Ok(0);
        }
        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let removed = Self::delete_track_ids_tx(&mut tx, &stale).await?;
        if removed > 0 {
            Self::prune_orphaned_albums_artists_and_search_index_tx(&mut tx).await?;
        }
        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if removed > 0 {
            self.bump_library_version();
        }
        Ok(removed)
    }

    pub async fn plugin_kv_get(&self, plugin_id: &str, key: &str) -> Result<Option<Vec<u8>>> {
        let row = sqlx::query("SELECT value FROM plugin_kv WHERE plugin_id = ? AND key = ?")
            .bind(plugin_id)
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(|r| r.get::<Vec<u8>, _>(0)))
    }

    /// Store a value in the plugin's strictly namespaced KV table, enforcing a 64 KiB
    /// per-value limit and a 1 MiB total storage quota per plugin.
    pub async fn plugin_kv_set(&self, plugin_id: &str, key: &str, value: &[u8]) -> Result<()> {
        const MAX_VAL_BYTES: usize = 64 * 1024;
        const MAX_PLUGIN_KV_BYTES: i64 = 1024 * 1024;
        if key.is_empty() || key.len() > 256 {
            return Err(ResonanceError::Plugin("invalid KV key length".into()));
        }
        if value.len() > MAX_VAL_BYTES {
            return Err(ResonanceError::Plugin(
                "KV value exceeds 64 KiB limit".into(),
            ));
        }
        let _write_guard = self.write_lock.lock().await;
        let current_total: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(LENGTH(value)), 0) FROM plugin_kv WHERE plugin_id = ? AND key != ?",
        )
        .bind(plugin_id)
        .bind(key)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        if current_total + value.len() as i64 > MAX_PLUGIN_KV_BYTES {
            return Err(ResonanceError::Plugin(
                "plugin KV storage quota (1 MiB) exceeded".into(),
            ));
        }

        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO plugin_kv (plugin_id, key, value, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(plugin_id, key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(plugin_id)
        .bind(key)
        .bind(value)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Per-Zone DSP Chains & Binary Blobs
    // -------------------------------------------------------------------------

    pub async fn get_zone_dsp_bit_perfect(&self, zone_id: &str) -> Result<Option<bool>> {
        let row = sqlx::query("SELECT bit_perfect_mode FROM zone_dsp_configs WHERE zone_id = ?")
            .bind(zone_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(|r| r.get::<i64, _>(0) != 0))
    }

    pub async fn set_zone_dsp_bit_perfect(
        &self,
        zone_id: &str,
        bit_perfect_mode: bool,
    ) -> Result<()> {
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO zone_dsp_configs (zone_id, bit_perfect_mode, updated_at)
             VALUES (?, ?, ?)
             ON CONFLICT(zone_id) DO UPDATE SET
                bit_perfect_mode = excluded.bit_perfect_mode,
                updated_at = excluded.updated_at",
        )
        .bind(zone_id)
        .bind(if bit_perfect_mode { 1i64 } else { 0i64 })
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn set_all_zones_dsp_bit_perfect(&self, bit_perfect_mode: bool) -> Result<()> {
        let now = Utc::now().timestamp();
        sqlx::query("UPDATE zone_dsp_configs SET bit_perfect_mode = ?, updated_at = ?")
            .bind(if bit_perfect_mode { 1i64 } else { 0i64 })
            .bind(now)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn delete_zone_dsp_config(&self, zone_id: &str) -> Result<()> {
        let _guard = self.write_lock.lock().await;
        sqlx::query("DELETE FROM zone_dsp_configs WHERE zone_id = ?")
            .bind(zone_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    /// Delete a zone's DSP configuration, all of its filter instances, and all blobs scoped to
    /// those instances. Returns the removed instance IDs so callers can prune in-memory caches.
    pub async fn delete_zone_dsp_state(&self, zone_id: &str) -> Result<Vec<String>> {
        let _guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let instance_ids: Vec<String> = sqlx::query_scalar(
            "SELECT instance_id FROM zone_dsp_instances WHERE zone_id = ?",
        )
        .bind(zone_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        sqlx::query(
            "DELETE FROM plugin_blobs
             WHERE scope_id IN (SELECT instance_id FROM zone_dsp_instances WHERE zone_id = ?)",
        )
        .bind(zone_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        sqlx::query("DELETE FROM zone_dsp_instances WHERE zone_id = ?")
            .bind(zone_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        sqlx::query("DELETE FROM zone_dsp_configs WHERE zone_id = ?")
            .bind(zone_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(instance_ids)
    }

    pub async fn list_all_zone_dsp_configs(&self) -> Result<Vec<(String, bool)>> {
        let rows = sqlx::query("SELECT zone_id, bit_perfect_mode FROM zone_dsp_configs")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get::<String, _>(0), r.get::<i64, _>(1) != 0))
            .collect())
    }

    fn row_to_zone_dsp_instance(row: &sqlx::sqlite::SqliteRow) -> StoredZoneDspInstance {
        let settings_json: String = row.get("settings_json");
        let raw_settings: Map<String, Value> =
            serde_json::from_str(&settings_json).unwrap_or_default();
        StoredZoneDspInstance {
            instance_id: row.get("instance_id"),
            zone_id: row.get("zone_id"),
            plugin_id: row.get("plugin_id"),
            label: row.get("label"),
            enabled: row.get::<i64, _>("enabled") != 0,
            position: row.get::<i64, _>("position").max(0) as usize,
            raw_settings,
            fault_count: row.get::<i64, _>("fault_count").max(0) as u32,
            last_error: row.get("last_error"),
            created_at: row.get("created_at"),
        }
    }

    pub async fn list_zone_dsp_instances(&self, zone_id: &str) -> Result<Vec<StoredZoneDspInstance>> {
        let rows = sqlx::query(
            "SELECT instance_id, zone_id, plugin_id, label, enabled, position,
                    settings_json, fault_count, last_error, created_at
             FROM zone_dsp_instances
             WHERE zone_id = ?
             ORDER BY position ASC, created_at ASC",
        )
        .bind(zone_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows.iter().map(Self::row_to_zone_dsp_instance).collect())
    }

    pub async fn list_all_zone_dsp_instances(&self) -> Result<Vec<StoredZoneDspInstance>> {
        let rows = sqlx::query(
            "SELECT instance_id, zone_id, plugin_id, label, enabled, position,
                    settings_json, fault_count, last_error, created_at
             FROM zone_dsp_instances
             ORDER BY zone_id ASC, position ASC, created_at ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows.iter().map(Self::row_to_zone_dsp_instance).collect())
    }

    pub async fn get_zone_dsp_instance(&self, instance_id: &str) -> Result<StoredZoneDspInstance> {
        let row = sqlx::query(
            "SELECT instance_id, zone_id, plugin_id, label, enabled, position,
                    settings_json, fault_count, last_error, created_at
             FROM zone_dsp_instances
             WHERE instance_id = ?",
        )
        .bind(instance_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?
        .ok_or_else(|| {
            ResonanceError::NotFound(format!("zone DSP instance '{instance_id}' not found"))
        })?;
        Ok(Self::row_to_zone_dsp_instance(&row))
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn insert_zone_dsp_instance(
        &self,
        instance_id: &str,
        zone_id: &str,
        plugin_id: &str,
        label: &str,
        enabled: bool,
        position: usize,
        settings: &Map<String, Value>,
    ) -> Result<StoredZoneDspInstance> {
        let now = Utc::now().timestamp();
        let settings_json =
            serde_json::to_string(settings).map_err(|e| ResonanceError::Database(e.to_string()))?;
        sqlx::query(
            "INSERT INTO zone_dsp_instances
                (instance_id, zone_id, plugin_id, label, enabled, position, settings_json, fault_count, last_error, created_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, 0, NULL, ?)",
        )
        .bind(instance_id)
        .bind(zone_id)
        .bind(plugin_id)
        .bind(label)
        .bind(if enabled { 1i64 } else { 0i64 })
        .bind(position as i64)
        .bind(settings_json)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.get_zone_dsp_instance(instance_id).await
    }

    pub async fn update_zone_dsp_instance(
        &self,
        instance_id: &str,
        label: Option<&str>,
        enabled: Option<bool>,
        settings: Option<&Map<String, Value>>,
    ) -> Result<StoredZoneDspInstance> {
        let current = self.get_zone_dsp_instance(instance_id).await?;
        let next_label = label.unwrap_or(&current.label);
        let next_enabled = enabled.unwrap_or(current.enabled);
        let next_settings_json = match settings {
            Some(s) => {
                serde_json::to_string(s).map_err(|e| ResonanceError::Database(e.to_string()))?
            }
            None => serde_json::to_string(&current.raw_settings)
                .map_err(|e| ResonanceError::Database(e.to_string()))?,
        };
        let clear_error = enabled == Some(true);
        sqlx::query(
            "UPDATE zone_dsp_instances
             SET label = ?,
                 enabled = ?,
                 settings_json = ?,
                 last_error = CASE WHEN ? = 1 THEN NULL ELSE last_error END
             WHERE instance_id = ?",
        )
        .bind(next_label)
        .bind(if next_enabled { 1i64 } else { 0i64 })
        .bind(next_settings_json)
        .bind(if clear_error { 1i64 } else { 0i64 })
        .bind(instance_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.get_zone_dsp_instance(instance_id).await
    }

    pub async fn reorder_zone_dsp_instances(
        &self,
        zone_id: &str,
        ordered_ids: &[String],
    ) -> Result<()> {
        for (pos, instance_id) in ordered_ids.iter().enumerate() {
            sqlx::query(
                "UPDATE zone_dsp_instances SET position = ? WHERE instance_id = ? AND zone_id = ?",
            )
            .bind(pos as i64)
            .bind(instance_id)
            .bind(zone_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }
        Ok(())
    }

    pub async fn record_zone_dsp_instance_fault(
        &self,
        instance_id: &str,
        error: &str,
        auto_disable: bool,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE zone_dsp_instances
             SET fault_count = fault_count + 1,
                 last_error = ?,
                 enabled = CASE WHEN ? = 1 THEN 0 ELSE enabled END
             WHERE instance_id = ?",
        )
        .bind(error)
        .bind(if auto_disable { 1i64 } else { 0i64 })
        .bind(instance_id)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn delete_zone_dsp_instance(&self, instance_id: &str) -> Result<()> {
        let _ = sqlx::query("DELETE FROM plugin_blobs WHERE scope_id = ?")
            .bind(instance_id)
            .execute(&self.pool)
            .await;
        let res = sqlx::query("DELETE FROM zone_dsp_instances WHERE instance_id = ?")
            .bind(instance_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if res.rows_affected() == 0 {
            return Err(ResonanceError::NotFound(format!(
                "zone DSP instance '{instance_id}' not found"
            )));
        }
        Ok(())
    }

    pub async fn upsert_plugin_blob(
        &self,
        scope_id: &str,
        key: &str,
        filename: &str,
        data: &[u8],
    ) -> Result<PluginBlobInfo> {
        if key.is_empty() || key.len() > 256 {
            return Err(ResonanceError::InvalidArgument(
                "invalid blob setting key".into(),
            ));
        }
        if data.len() > MAX_PLUGIN_BLOB_BYTES {
            return Err(ResonanceError::InvalidArgument(format!(
                "uploaded file exceeds {} MiB limit",
                MAX_PLUGIN_BLOB_BYTES / (1024 * 1024)
            )));
        }
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO plugin_blobs (scope_id, key, filename, data, updated_at)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(scope_id, key) DO UPDATE SET
                filename = excluded.filename,
                data = excluded.data,
                updated_at = excluded.updated_at",
        )
        .bind(scope_id)
        .bind(key)
        .bind(filename)
        .bind(data)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(PluginBlobInfo {
            key: key.to_string(),
            filename: filename.to_string(),
            byte_len: data.len(),
            updated_at: now,
        })
    }

    pub async fn get_plugin_blob(
        &self,
        scope_id: &str,
        key: &str,
    ) -> Result<Option<(String, Vec<u8>)>> {
        let row = sqlx::query("SELECT filename, data FROM plugin_blobs WHERE scope_id = ? AND key = ?")
            .bind(scope_id)
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(|r| (r.get::<String, _>(0), r.get::<Vec<u8>, _>(1))))
    }

    pub async fn list_plugin_blobs(&self, scope_id: &str) -> Result<Vec<PluginBlobInfo>> {
        let rows = sqlx::query(
            "SELECT key, filename, LENGTH(data) AS byte_len, updated_at
             FROM plugin_blobs
             WHERE scope_id = ?
             ORDER BY key ASC",
        )
        .bind(scope_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| PluginBlobInfo {
                key: r.get("key"),
                filename: r.get("filename"),
                byte_len: r.get::<i64, _>("byte_len").max(0) as usize,
                updated_at: r.get("updated_at"),
            })
            .collect())
    }

    pub async fn delete_plugin_blob(&self, scope_id: &str, key: &str) -> Result<()> {
        sqlx::query("DELETE FROM plugin_blobs WHERE scope_id = ? AND key = ?")
            .bind(scope_id)
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Server-Side Mixed-Source Playlists
    // -------------------------------------------------------------------------

    const PLAYLIST_SUMMARY_SELECT: &'static str = "
        SELECT
            p.id,
            p.name,
            p.description,
            p.source,
            p.external_id,
            p.created_at,
            p.updated_at,
            COUNT(pt.id) AS track_count,
            COALESCE(SUM(t.duration_ms), 0) AS total_duration_ms,
            (
                SELECT COALESCE(
                    NULLIF(t2.artwork_id, ''),
                    NULLIF(al2.artwork_id, ''),
                    (SELECT t_art.artwork_id
                     FROM tracks t_art
                     WHERE t_art.album_id = t2.album_id
                       AND NULLIF(t_art.artwork_id, '') IS NOT NULL
                     LIMIT 1)
                )
                FROM playlist_tracks pt2
                JOIN tracks t2 ON pt2.track_id = t2.id
                LEFT JOIN albums al2 ON t2.album_id = al2.id
                WHERE pt2.playlist_id = p.id
                  AND COALESCE(
                      NULLIF(t2.artwork_id, ''),
                      NULLIF(al2.artwork_id, ''),
                      (SELECT t_art.artwork_id
                       FROM tracks t_art
                       WHERE t_art.album_id = t2.album_id
                         AND NULLIF(t_art.artwork_id, '') IS NOT NULL
                       LIMIT 1)
                  ) IS NOT NULL
                ORDER BY pt2.position ASC
                LIMIT 1
            ) AS artwork_id
        FROM playlists p
        LEFT JOIN playlist_tracks pt ON pt.playlist_id = p.id
        LEFT JOIN tracks t ON pt.track_id = t.id
    ";

    fn map_playlist_row(r: sqlx::sqlite::SqliteRow) -> Playlist {
        Playlist {
            id: r.get("id"),
            name: r.get("name"),
            description: r.get("description"),
            source: r.get("source"),
            external_id: r.get("external_id"),
            track_count: r.get::<i64, _>("track_count").max(0) as u32,
            total_duration_ms: r.get::<i64, _>("total_duration_ms").max(0) as u64,
            artwork_id: r.get("artwork_id"),
            created_at: r.get("created_at"),
            updated_at: r.get("updated_at"),
        }
    }

    pub async fn list_playlists(&self) -> Result<Vec<Playlist>> {
        let sql = format!(
            "{} GROUP BY p.id ORDER BY p.updated_at DESC, p.name COLLATE NOCASE ASC",
            Self::PLAYLIST_SUMMARY_SELECT
        );
        let rows = sqlx::query(&sql)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows.into_iter().map(Self::map_playlist_row).collect())
    }

    pub async fn list_playlists_page(
        &self,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<Playlist>, u64)> {
        let clamped_limit = limit.clamp(1, 2000);
        let clamped_offset = offset.max(0);
        let total = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM playlists")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let sql = format!(
            "{} GROUP BY p.id ORDER BY p.updated_at DESC, p.name COLLATE NOCASE ASC LIMIT ? OFFSET ?",
            Self::PLAYLIST_SUMMARY_SELECT
        );
        let rows = sqlx::query(&sql)
            .bind(clamped_limit)
            .bind(clamped_offset)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok((
            rows.into_iter().map(Self::map_playlist_row).collect(),
            total.max(0) as u64,
        ))
    }

    pub async fn get_playlist(&self, playlist_id: &str) -> Result<Playlist> {
        let sql = format!(
            "{} WHERE p.id = ? GROUP BY p.id",
            Self::PLAYLIST_SUMMARY_SELECT
        );
        let row = sqlx::query(&sql)
            .bind(playlist_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?
            .ok_or_else(|| ResonanceError::PlaylistNotFound(playlist_id.to_string()))?;
        Ok(Self::map_playlist_row(row))
    }

    pub async fn get_playlist_detail(&self, playlist_id: &str) -> Result<PlaylistDetail> {
        let playlist = self.get_playlist(playlist_id).await?;
        let rows = sqlx::query(
            "SELECT
                t.id, t.album_id, al.title AS album_title,
                t.artist_id, ar.name AS artist_name,
                t.title, t.track_number, t.disc_number,
                t.duration_ms, t.composer, t.genre, t.year,
                t.codec, t.sample_rate, t.bit_depth, t.channels,
                t.file_path, t.file_size_bytes,
                COALESCE(
                    NULLIF(t.artwork_id, ''),
                    NULLIF(al.artwork_id, ''),
                    (SELECT t_art.artwork_id
                     FROM tracks t_art
                     WHERE t_art.album_id = t.album_id
                       AND NULLIF(t_art.artwork_id, '') IS NOT NULL
                     LIMIT 1)
                ) AS artwork_id,
                t.created_at AS track_created_at,
                pt.id AS pt_item_id,
                pt.position AS pt_position,
                pt.added_at AS pt_added_at
             FROM playlist_tracks pt
             JOIN tracks t ON pt.track_id = t.id
             LEFT JOIN albums al ON t.album_id = al.id
             LEFT JOIN artists ar ON t.artist_id = ar.id
             WHERE pt.playlist_id = ?
             ORDER BY pt.position ASC, pt.added_at ASC",
        )
        .bind(playlist_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let items = rows
            .into_iter()
            .map(|r| {
                let item_id: String = r.get("pt_item_id");
                let position: i64 = r.get("pt_position");
                let added_at: i64 = r.get("pt_added_at");
                let track = Self::map_track_row(r);
                PlaylistItem {
                    item_id,
                    position: position.max(0) as u32,
                    added_at,
                    track,
                }
            })
            .collect();

        Ok(PlaylistDetail { playlist, items })
    }

    pub async fn create_playlist(
        &self,
        name: &str,
        description: Option<&str>,
        source: Option<&str>,
        external_id: Option<&str>,
        initial_track_ids: &[String],
    ) -> Result<Playlist> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(ResonanceError::InvalidArgument(
                "playlist name cannot be empty".into(),
            ));
        }
        let clean_desc = description
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);

        let id = Uuid::new_v4().to_string();
        let now = Utc::now().timestamp();
        sqlx::query(
            "INSERT INTO playlists (id, name, description, source, external_id, created_at, updated_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(trimmed)
        .bind(&clean_desc)
        .bind(source)
        .bind(external_id)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        if !initial_track_ids.is_empty() {
            self.add_tracks_to_playlist(&id, initial_track_ids, None)
                .await?;
        }
        self.get_playlist(&id).await
    }

    pub async fn update_playlist(
        &self,
        playlist_id: &str,
        name: Option<&str>,
        description: Option<&str>,
    ) -> Result<Playlist> {
        let existing = self.get_playlist(playlist_id).await?;
        let next_name = match name {
            Some(n) => {
                let t = n.trim();
                if t.is_empty() {
                    return Err(ResonanceError::InvalidArgument(
                        "playlist name cannot be empty".into(),
                    ));
                }
                t.to_string()
            }
            None => existing.name,
        };
        let next_desc = match description {
            Some(d) => {
                let t = d.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }
            None => existing.description,
        };
        let now = Utc::now().timestamp();
        sqlx::query("UPDATE playlists SET name = ?, description = ?, updated_at = ? WHERE id = ?")
            .bind(&next_name)
            .bind(&next_desc)
            .bind(now)
            .bind(playlist_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.get_playlist(playlist_id).await
    }

    pub async fn delete_playlist(&self, playlist_id: &str) -> Result<()> {
        let res = sqlx::query("DELETE FROM playlists WHERE id = ?")
            .bind(playlist_id)
            .execute(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if res.rows_affected() == 0 {
            return Err(ResonanceError::PlaylistNotFound(playlist_id.to_string()));
        }
        Ok(())
    }

    pub async fn add_tracks_to_playlist(
        &self,
        playlist_id: &str,
        track_ids: &[String],
        insert_position: Option<u32>,
    ) -> Result<PlaylistDetail> {
        let _write_guard = self.write_lock.lock().await;
        let _ = self.get_playlist(playlist_id).await?;
        if track_ids.is_empty() {
            drop(_write_guard);
            return self.get_playlist_detail(playlist_id).await;
        }

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        // Validate every track exists before mutating
        for tid in track_ids {
            let exists = sqlx::query("SELECT 1 FROM tracks WHERE id = ?")
                .bind(tid)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            if exists.is_none() {
                return Err(ResonanceError::TrackNotFound(tid.clone()));
            }
        }

        let current_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM playlist_tracks WHERE playlist_id = ?")
                .bind(playlist_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let start_pos = match insert_position {
            Some(p) => (p as i64).min(current_count),
            None => current_count,
        };

        if start_pos < current_count {
            sqlx::query(
                "UPDATE playlist_tracks
                 SET position = position + ?
                 WHERE playlist_id = ? AND position >= ?",
            )
            .bind(track_ids.len() as i64)
            .bind(playlist_id)
            .bind(start_pos)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }

        let now = Utc::now().timestamp();
        for (offset, tid) in track_ids.iter().enumerate() {
            let item_id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO playlist_tracks (id, playlist_id, track_id, position, added_at)
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&item_id)
            .bind(playlist_id)
            .bind(tid)
            .bind(start_pos + offset as i64)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }

        sqlx::query("UPDATE playlists SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(playlist_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        drop(_write_guard);

        self.get_playlist_detail(playlist_id).await
    }

    pub async fn remove_playlist_item(
        &self,
        playlist_id: &str,
        item_id: &str,
    ) -> Result<PlaylistDetail> {
        let _write_guard = self.write_lock.lock().await;
        let _ = self.get_playlist(playlist_id).await?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let removed = sqlx::query(
            "DELETE FROM playlist_tracks WHERE playlist_id = ? AND id = ?",
        )
        .bind(playlist_id)
        .bind(item_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        if removed.rows_affected() == 0 {
            return Err(ResonanceError::NotFound(format!(
                "playlist item '{item_id}' not found in playlist '{playlist_id}'"
            )));
        }

        let remaining_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM playlist_tracks WHERE playlist_id = ? ORDER BY position ASC, added_at ASC",
        )
        .bind(playlist_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        for (idx, rid) in remaining_ids.iter().enumerate() {
            sqlx::query("UPDATE playlist_tracks SET position = ? WHERE id = ?")
                .bind(idx as i64)
                .bind(rid)
                .execute(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }

        let now = Utc::now().timestamp();
        sqlx::query("UPDATE playlists SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(playlist_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        drop(_write_guard);

        self.get_playlist_detail(playlist_id).await
    }

    pub async fn reorder_playlist(
        &self,
        playlist_id: &str,
        ordered_item_ids: &[String],
    ) -> Result<PlaylistDetail> {
        let _write_guard = self.write_lock.lock().await;
        let _ = self.get_playlist(playlist_id).await?;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let existing_ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM playlist_tracks WHERE playlist_id = ? ORDER BY position ASC",
        )
        .bind(playlist_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let existing_set: std::collections::HashSet<&str> =
            existing_ids.iter().map(String::as_str).collect();
        let mut seen = std::collections::HashSet::new();
        let mut final_order = Vec::with_capacity(existing_ids.len());

        for id in ordered_item_ids {
            if existing_set.contains(id.as_str()) && seen.insert(id.as_str()) {
                final_order.push(id.clone());
            }
        }
        for id in &existing_ids {
            if seen.insert(id.as_str()) {
                final_order.push(id.clone());
            }
        }

        for (idx, item_id) in final_order.iter().enumerate() {
            sqlx::query("UPDATE playlist_tracks SET position = ? WHERE playlist_id = ? AND id = ?")
                .bind(idx as i64)
                .bind(playlist_id)
                .bind(item_id)
                .execute(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }

        let now = Utc::now().timestamp();
        sqlx::query("UPDATE playlists SET updated_at = ? WHERE id = ?")
            .bind(now)
            .bind(playlist_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        drop(_write_guard);

        self.get_playlist_detail(playlist_id).await
    }

    pub async fn find_track_by_file_path(&self, file_path: &str) -> Result<Option<Track>> {
        let sql = format!("{} WHERE t.file_path = ? LIMIT 1", Self::TRACK_SELECT);
        let row = sqlx::query(&sql)
            .bind(file_path)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(Self::map_track_row))
    }

    /// Return the subset of `ids` that currently exist in `tracks`, queried in indexed chunks.
    pub async fn find_existing_track_ids(
        &self,
        ids: &[String],
    ) -> Result<std::collections::HashSet<String>> {
        let mut out = std::collections::HashSet::new();
        if ids.is_empty() {
            return Ok(out);
        }
        let mut unique: Vec<&str> = ids.iter().map(String::as_str).collect();
        unique.sort_unstable();
        unique.dedup();
        for chunk in unique.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!("SELECT id FROM tracks WHERE id IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for id in chunk {
                q = q.bind(*id);
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for r in rows {
                out.insert(r.get::<String, _>(0));
            }
        }
        Ok(out)
    }

    /// Batch-resolve exact `file_path -> track_id` mappings in indexed chunks.
    pub async fn find_tracks_by_file_paths(
        &self,
        paths: &[String],
    ) -> Result<HashMap<String, String>> {
        let mut out = HashMap::new();
        if paths.is_empty() {
            return Ok(out);
        }
        let mut unique: Vec<&str> = paths.iter().map(String::as_str).collect();
        unique.sort_unstable();
        unique.dedup();
        for chunk in unique.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql =
                format!("SELECT file_path, id FROM tracks WHERE file_path IN ({placeholders})");
            let mut q = sqlx::query(&sql);
            for p in chunk {
                q = q.bind(*p);
            }
            let rows = q
                .fetch_all(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            for r in rows {
                out.insert(r.get::<String, _>(0), r.get::<String, _>(1));
            }
        }
        Ok(out)
    }

    /// Load lightweight `(track_id, file_path, title, artist_name)` tuples in a single pass
    /// for batch suffix and `#EXTINF` metadata matching during playlist import.
    pub async fn list_track_match_keys(
        &self,
    ) -> Result<Vec<(String, String, String, Option<String>)>> {
        let rows = sqlx::query(
            "SELECT t.id, t.file_path, t.title, ar.name
             FROM tracks t
             LEFT JOIN artists ar ON t.artist_id = ar.id
             ORDER BY t.file_path ASC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| {
                (
                    r.get::<String, _>(0),
                    r.get::<String, _>(1),
                    r.get::<String, _>(2),
                    r.get::<Option<String>, _>(3),
                )
            })
            .collect())
    }

    pub async fn find_track_by_path_suffix(&self, suffix: &str) -> Result<Option<Track>> {
        let trimmed = suffix.trim_start_matches('/');
        if trimmed.is_empty() {
            return Ok(None);
        }
        let pattern = format!("%/{trimmed}");
        let sql = format!(
            "{} WHERE t.file_path LIKE ? COLLATE NOCASE LIMIT 1",
            Self::TRACK_SELECT
        );
        let row = sqlx::query(&sql)
            .bind(&pattern)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(Self::map_track_row))
    }

    pub async fn find_track_by_artist_title(
        &self,
        artist: Option<&str>,
        title: &str,
    ) -> Result<Option<Track>> {
        let clean_title = title.trim();
        if clean_title.is_empty() {
            return Ok(None);
        }
        if let Some(ar) = artist.map(str::trim).filter(|s| !s.is_empty()) {
            let sql = format!(
                "{} WHERE LOWER(t.title) = LOWER(?) AND LOWER(COALESCE(ar.name, '')) = LOWER(?) LIMIT 1",
                Self::TRACK_SELECT
            );
            let row = sqlx::query(&sql)
                .bind(clean_title)
                .bind(ar)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            if let Some(r) = row {
                return Ok(Some(Self::map_track_row(r)));
            }
        }
        let sql = format!(
            "{} WHERE LOWER(t.title) = LOWER(?) LIMIT 1",
            Self::TRACK_SELECT
        );
        let row = sqlx::query(&sql)
            .bind(clean_title)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(Self::map_track_row))
    }

    // -------------------------------------------------------------------------
    // Discover Configuration, Local Telemetry, Audio Features & Similarity Cache
    // -------------------------------------------------------------------------

    pub async fn get_discover_config_override(&self) -> Result<Option<DiscoverConfig>> {
        let row = sqlx::query("SELECT value_json FROM server_settings WHERE key = 'discover_config'")
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let raw: String = row.get(0);
        let cfg: DiscoverConfig = serde_json::from_str(&raw)
            .map_err(|e| ResonanceError::Database(format!("invalid discover_config json: {e}")))?;
        Ok(Some(cfg))
    }

    pub async fn save_discover_config_override(&self, cfg: &DiscoverConfig) -> Result<()> {
        let now = Utc::now().timestamp();
        let raw = serde_json::to_string(cfg)
            .map_err(|e| ResonanceError::Database(format!("serialize discover_config: {e}")))?;
        sqlx::query(
            r#"
            INSERT INTO server_settings (key, value_json, updated_at)
            VALUES ('discover_config', ?, ?)
            ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(raw)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    /// Record that a track began playing so Recently Played updates immediately
    /// without altering completion/skip counts.
    pub async fn touch_track_last_played(&self, track_id: &str, played_at: i64) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM tracks WHERE id = ?")
            .bind(track_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(ResonanceError::TrackNotFound(track_id.to_string()));
        }

        let now = Utc::now().timestamp();
        let ts = if played_at > 0 { played_at } else { now };
        sqlx::query(
            r#"
            INSERT INTO track_stats (
                track_id, play_count, complete_count, skip_count, total_listened_ms,
                first_played_at, last_played_at, loved, dismissed, snoozed_until, updated_at
            )
            VALUES (?, 0, 0, 0, 0, ?, ?, 0, 0, NULL, ?)
            ON CONFLICT(track_id) DO UPDATE SET
                first_played_at = CASE
                    WHEN track_stats.first_played_at IS NULL THEN excluded.first_played_at
                    ELSE MIN(track_stats.first_played_at, excluded.first_played_at)
                END,
                last_played_at = CASE
                    WHEN track_stats.last_played_at IS NULL THEN excluded.last_played_at
                    ELSE MAX(track_stats.last_played_at, excluded.last_played_at)
                END,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(track_id)
        .bind(ts)
        .bind(ts)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    /// Record a finished or interrupted playback session and atomically update `track_stats`.
    pub async fn record_play_event(&self, event: &PlayEventInput) -> Result<TrackListeningStats> {
        let _write_guard = self.write_lock.lock().await;
        let event_id = Uuid::new_v4().to_string();
        let now = Utc::now().timestamp();
        let played_at = event.ended_at.max(event.started_at);
        let is_play = !event.skipped_early || event.completed;
        let play_inc: i64 = if is_play { 1 } else { 0 };
        let complete_inc: i64 = if event.completed { 1 } else { 0 };
        let skip_inc: i64 = if event.skipped_early { 1 } else { 0 };

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        sqlx::query(
            r#"
            INSERT INTO play_events (
                id, track_id, zone_id, started_at, ended_at,
                listened_ms, track_duration_ms, completed, skipped_early, explicit_start
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(&event_id)
        .bind(&event.track_id)
        .bind(&event.zone_id)
        .bind(event.started_at)
        .bind(event.ended_at)
        .bind(event.listened_ms as i64)
        .bind(event.track_duration_ms as i64)
        .bind(if event.completed { 1i64 } else { 0i64 })
        .bind(if event.skipped_early { 1i64 } else { 0i64 })
        .bind(if event.explicit_start { 1i64 } else { 0i64 })
        .execute(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let last_played_bind: Option<i64> = if is_play { Some(played_at) } else { None };
        let first_played_bind: Option<i64> = if is_play { Some(played_at) } else { None };

        sqlx::query(
            r#"
            INSERT INTO track_stats (
                track_id, play_count, complete_count, skip_count, total_listened_ms,
                first_played_at, last_played_at, loved, dismissed, snoozed_until, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, 0, 0, NULL, ?)
            ON CONFLICT(track_id) DO UPDATE SET
                play_count = track_stats.play_count + excluded.play_count,
                complete_count = track_stats.complete_count + excluded.complete_count,
                skip_count = track_stats.skip_count + excluded.skip_count,
                total_listened_ms = track_stats.total_listened_ms + excluded.total_listened_ms,
                first_played_at = CASE
                    WHEN track_stats.first_played_at IS NULL THEN excluded.first_played_at
                    WHEN excluded.first_played_at IS NULL THEN track_stats.first_played_at
                    ELSE MIN(track_stats.first_played_at, excluded.first_played_at)
                END,
                last_played_at = CASE
                    WHEN track_stats.last_played_at IS NULL THEN excluded.last_played_at
                    WHEN excluded.last_played_at IS NULL THEN track_stats.last_played_at
                    ELSE MAX(track_stats.last_played_at, excluded.last_played_at)
                END,
                updated_at = excluded.updated_at
            "#,
        )
        .bind(&event.track_id)
        .bind(play_inc)
        .bind(complete_inc)
        .bind(skip_inc)
        .bind(event.listened_ms as i64)
        .bind(first_played_bind)
        .bind(last_played_bind)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.bump_library_version();

        drop(_write_guard);
        self.get_track_stats(&event.track_id).await
    }

    /// Apply user discovery feedback (`Love`, `Dismiss`, `Snooze`, `Clear`) for a track.
    pub async fn set_track_discover_feedback(
        &self,
        track_id: &str,
        action: DiscoverFeedbackAction,
        snooze_days: Option<u32>,
    ) -> Result<TrackListeningStats> {
        let _write_guard = self.write_lock.lock().await;
        // Verify track exists so callers get clean TrackNotFound errors.
        let exists: Option<String> = sqlx::query_scalar("SELECT id FROM tracks WHERE id = ?")
            .bind(track_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        if exists.is_none() {
            return Err(ResonanceError::TrackNotFound(track_id.to_string()));
        }

        let now = Utc::now().timestamp();
        sqlx::query(
            r#"
            INSERT OR IGNORE INTO track_stats (
                track_id, play_count, complete_count, skip_count, total_listened_ms,
                first_played_at, last_played_at, loved, dismissed, snoozed_until, updated_at
            )
            VALUES (?, 0, 0, 0, 0, NULL, NULL, 0, 0, NULL, ?)
            "#,
        )
        .bind(track_id)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        match action {
            DiscoverFeedbackAction::Love => {
                sqlx::query(
                    "UPDATE track_stats SET loved = 1, dismissed = 0, snoozed_until = NULL, updated_at = ? WHERE track_id = ?",
                )
                .bind(now)
                .bind(track_id)
                .execute(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
            DiscoverFeedbackAction::Dismiss => {
                sqlx::query(
                    "UPDATE track_stats SET dismissed = 1, loved = 0, snoozed_until = NULL, updated_at = ? WHERE track_id = ?",
                )
                .bind(now)
                .bind(track_id)
                .execute(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
            DiscoverFeedbackAction::Snooze => {
                let days = snooze_days.unwrap_or(30).clamp(1, 365) as i64;
                let until = now + days * 86_400;
                sqlx::query(
                    "UPDATE track_stats SET snoozed_until = ?, updated_at = ? WHERE track_id = ?",
                )
                .bind(until)
                .bind(now)
                .bind(track_id)
                .execute(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
            DiscoverFeedbackAction::Clear => {
                sqlx::query(
                    "UPDATE track_stats SET loved = 0, dismissed = 0, snoozed_until = NULL, updated_at = ? WHERE track_id = ?",
                )
                .bind(now)
                .bind(track_id)
                .execute(&self.pool)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
        }

        self.bump_library_version();
        self.get_track_stats(track_id).await
    }

    pub async fn get_track_stats(&self, track_id: &str) -> Result<TrackListeningStats> {
        let row = sqlx::query(
            r#"
            SELECT track_id, play_count, complete_count, skip_count, total_listened_ms,
                   first_played_at, last_played_at, loved, dismissed, snoozed_until
            FROM track_stats
            WHERE track_id = ?
            "#,
        )
        .bind(track_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        match row {
            Some(r) => Ok(TrackListeningStats {
                track_id: r.get(0),
                play_count: r.get::<i64, _>(1).max(0) as u32,
                complete_count: r.get::<i64, _>(2).max(0) as u32,
                skip_count: r.get::<i64, _>(3).max(0) as u32,
                total_listened_ms: r.get::<i64, _>(4).max(0) as u64,
                first_played_at: r.get(5),
                last_played_at: r.get(6),
                loved: r.get::<i64, _>(7) != 0,
                dismissed: r.get::<i64, _>(8) != 0,
                snoozed_until: r.get(9),
            }),
            None => Ok(TrackListeningStats {
                track_id: track_id.to_string(),
                play_count: 0,
                complete_count: 0,
                skip_count: 0,
                total_listened_ms: 0,
                first_played_at: None,
                last_played_at: None,
                loved: false,
                dismissed: false,
                snoozed_until: None,
            }),
        }
    }

    pub async fn list_all_track_stats(
        &self,
    ) -> Result<std::collections::HashMap<String, TrackListeningStats>> {
        let rows = sqlx::query(
            r#"
            SELECT track_id, play_count, complete_count, skip_count, total_listened_ms,
                   first_played_at, last_played_at, loved, dismissed, snoozed_until
            FROM track_stats
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut map = std::collections::HashMap::with_capacity(rows.len());
        for r in rows {
            let track_id: String = r.get(0);
            map.insert(
                track_id.clone(),
                TrackListeningStats {
                    track_id,
                    play_count: r.get::<i64, _>(1).max(0) as u32,
                    complete_count: r.get::<i64, _>(2).max(0) as u32,
                    skip_count: r.get::<i64, _>(3).max(0) as u32,
                    total_listened_ms: r.get::<i64, _>(4).max(0) as u64,
                    first_played_at: r.get(5),
                    last_played_at: r.get(6),
                    loved: r.get::<i64, _>(7) != 0,
                    dismissed: r.get::<i64, _>(8) != 0,
                    snoozed_until: r.get(9),
                },
            );
        }
        Ok(map)
    }

    pub async fn upsert_track_audio_features(
        &self,
        features: &TrackAudioFeatures,
        file_mtime: i64,
    ) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        sqlx::query(
            r#"
            INSERT INTO track_audio_features (
                track_id, file_mtime, bpm, spectral_centroid_hz, spectral_rolloff_hz,
                zero_crossing_rate, rms_db, peak_db, dynamic_range_db, energy, warmth, analyzed_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(track_id) DO UPDATE SET
                file_mtime = excluded.file_mtime,
                bpm = excluded.bpm,
                spectral_centroid_hz = excluded.spectral_centroid_hz,
                spectral_rolloff_hz = excluded.spectral_rolloff_hz,
                zero_crossing_rate = excluded.zero_crossing_rate,
                rms_db = excluded.rms_db,
                peak_db = excluded.peak_db,
                dynamic_range_db = excluded.dynamic_range_db,
                energy = excluded.energy,
                warmth = excluded.warmth,
                analyzed_at = excluded.analyzed_at
            "#,
        )
        .bind(&features.track_id)
        .bind(file_mtime)
        .bind(features.bpm.map(f64::from))
        .bind(f64::from(features.spectral_centroid_hz))
        .bind(f64::from(features.spectral_rolloff_hz))
        .bind(f64::from(features.zero_crossing_rate))
        .bind(f64::from(features.rms_db))
        .bind(f64::from(features.peak_db))
        .bind(f64::from(features.dynamic_range_db))
        .bind(f64::from(features.energy))
        .bind(f64::from(features.warmth))
        .bind(features.analyzed_at)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.bump_library_version();
        Ok(())
    }

    pub async fn upsert_track_audio_features_batch(
        &self,
        items: &[(TrackAudioFeatures, i64)],
    ) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        for (features, file_mtime) in items {
            sqlx::query(
                r#"
                INSERT INTO track_audio_features (
                    track_id, file_mtime, bpm, spectral_centroid_hz, spectral_rolloff_hz,
                    zero_crossing_rate, rms_db, peak_db, dynamic_range_db, energy, warmth, analyzed_at
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(track_id) DO UPDATE SET
                    file_mtime = excluded.file_mtime,
                    bpm = excluded.bpm,
                    spectral_centroid_hz = excluded.spectral_centroid_hz,
                    spectral_rolloff_hz = excluded.spectral_rolloff_hz,
                    zero_crossing_rate = excluded.zero_crossing_rate,
                    rms_db = excluded.rms_db,
                    peak_db = excluded.peak_db,
                    dynamic_range_db = excluded.dynamic_range_db,
                    energy = excluded.energy,
                    warmth = excluded.warmth,
                    analyzed_at = excluded.analyzed_at
                "#,
            )
            .bind(&features.track_id)
            .bind(*file_mtime)
            .bind(features.bpm.map(f64::from))
            .bind(f64::from(features.spectral_centroid_hz))
            .bind(f64::from(features.spectral_rolloff_hz))
            .bind(f64::from(features.zero_crossing_rate))
            .bind(f64::from(features.rms_db))
            .bind(f64::from(features.peak_db))
            .bind(f64::from(features.dynamic_range_db))
            .bind(f64::from(features.energy))
            .bind(f64::from(features.warmth))
            .bind(features.analyzed_at)
            .execute(&mut *tx)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        }
        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.bump_library_version();
        Ok(())
    }

    pub async fn get_track_audio_features(
        &self,
        track_id: &str,
    ) -> Result<Option<TrackAudioFeatures>> {
        let row = sqlx::query(
            r#"
            SELECT track_id, bpm, spectral_centroid_hz, spectral_rolloff_hz, zero_crossing_rate,
                   rms_db, peak_db, dynamic_range_db, energy, warmth, analyzed_at
            FROM track_audio_features
            WHERE track_id = ?
            "#,
        )
        .bind(track_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(row.map(|r| TrackAudioFeatures {
            track_id: r.get(0),
            bpm: r.get::<Option<f64>, _>(1).map(|v| v as f32),
            spectral_centroid_hz: r.get::<f64, _>(2) as f32,
            spectral_rolloff_hz: r.get::<f64, _>(3) as f32,
            zero_crossing_rate: r.get::<f64, _>(4) as f32,
            rms_db: r.get::<f64, _>(5) as f32,
            peak_db: r.get::<f64, _>(6) as f32,
            dynamic_range_db: r.get::<f64, _>(7) as f32,
            energy: r.get::<f64, _>(8) as f32,
            warmth: r.get::<f64, _>(9) as f32,
            analyzed_at: r.get(10),
        }))
    }

    pub async fn list_all_track_audio_features(
        &self,
    ) -> Result<std::collections::HashMap<String, TrackAudioFeatures>> {
        let rows = sqlx::query(
            r#"
            SELECT track_id, bpm, spectral_centroid_hz, spectral_rolloff_hz, zero_crossing_rate,
                   rms_db, peak_db, dynamic_range_db, energy, warmth, analyzed_at
            FROM track_audio_features
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut map = std::collections::HashMap::with_capacity(rows.len());
        for r in rows {
            let track_id: String = r.get(0);
            map.insert(
                track_id.clone(),
                TrackAudioFeatures {
                    track_id,
                    bpm: r.get::<Option<f64>, _>(1).map(|v| v as f32),
                    spectral_centroid_hz: r.get::<f64, _>(2) as f32,
                    spectral_rolloff_hz: r.get::<f64, _>(3) as f32,
                    zero_crossing_rate: r.get::<f64, _>(4) as f32,
                    rms_db: r.get::<f64, _>(5) as f32,
                    peak_db: r.get::<f64, _>(6) as f32,
                    dynamic_range_db: r.get::<f64, _>(7) as f32,
                    energy: r.get::<f64, _>(8) as f32,
                    warmth: r.get::<f64, _>(9) as f32,
                    analyzed_at: r.get(10),
                },
            );
        }
        Ok(map)
    }

    pub async fn list_tracks_needing_audio_analysis(
        &self,
        force: bool,
        only_ids: Option<&[String]>,
    ) -> Result<Vec<TrackAnalysisTarget>> {
        if let Some(ids) = only_ids {
            if ids.is_empty() {
                return Ok(Vec::new());
            }
            let mut out = Vec::with_capacity(ids.len());
            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = if force {
                    format!(
                        "SELECT id, title, file_path, file_modified_at
                         FROM tracks
                         WHERE id IN ({placeholders})
                         ORDER BY created_at DESC"
                    )
                } else {
                    format!(
                        "SELECT t.id, t.title, t.file_path, t.file_modified_at
                         FROM tracks t
                         LEFT JOIN track_audio_features f ON f.track_id = t.id
                         WHERE t.id IN ({placeholders})
                           AND (f.track_id IS NULL OR f.file_mtime != t.file_modified_at)
                         ORDER BY t.created_at DESC"
                    )
                };
                let mut q = sqlx::query(&sql);
                for id in chunk {
                    q = q.bind(id);
                }
                let rows = q
                    .fetch_all(&self.pool)
                    .await
                    .map_err(|e| ResonanceError::Database(e.to_string()))?;
                for r in rows {
                    out.push(TrackAnalysisTarget {
                        track_id: r.get(0),
                        title: r.get(1),
                        file_path: r.get(2),
                        file_modified_at: r.get(3),
                    });
                }
            }
            return Ok(out);
        }

        let rows = if force {
            sqlx::query(
                r#"
                SELECT id, title, file_path, file_modified_at
                FROM tracks
                ORDER BY created_at DESC
                "#,
            )
            .fetch_all(&self.pool)
            .await
        } else {
            sqlx::query(
                r#"
                SELECT t.id, t.title, t.file_path, t.file_modified_at
                FROM tracks t
                LEFT JOIN track_audio_features f ON f.track_id = t.id
                WHERE f.track_id IS NULL OR f.file_mtime != t.file_modified_at
                ORDER BY t.created_at DESC
                "#,
            )
            .fetch_all(&self.pool)
            .await
        }
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            out.push(TrackAnalysisTarget {
                track_id: r.get(0),
                title: r.get(1),
                file_path: r.get(2),
                file_modified_at: r.get(3),
            });
        }
        Ok(out)
    }

    pub async fn count_analyzed_audio_tracks(&self) -> Result<(usize, usize)> {
        let analyzed: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM track_audio_features")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok((analyzed.max(0) as usize, total.max(0) as usize))
    }

    /// Load enriched metadata fields across tracks, albums, and artists in bulk for Discover scoring.
    pub async fn load_discover_enrichment_snapshot(&self) -> Result<DiscoverEnrichmentSnapshot> {
        let mut snap = DiscoverEnrichmentSnapshot::default();

        let track_rows = sqlx::query(
            r#"
            SELECT track_id, enriched_label, enriched_composer, enriched_genre, enriched_year
            FROM track_enrichment
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        for r in track_rows {
            let tid: String = r.get(0);
            if let Some(v) = r.get::<Option<String>, _>(1).filter(|s| !s.trim().is_empty()) {
                snap.track_labels.insert(tid.clone(), v);
            }
            if let Some(v) = r.get::<Option<String>, _>(2).filter(|s| !s.trim().is_empty()) {
                snap.track_composers.insert(tid.clone(), v);
            }
            if let Some(v) = r.get::<Option<String>, _>(3).filter(|s| !s.trim().is_empty()) {
                snap.track_genres.insert(tid.clone(), v);
            }
            if let Some(y) = r.get::<Option<i64>, _>(4) {
                snap.track_years.insert(tid, y as i32);
            }
        }

        let album_rows = sqlx::query(
            r#"
            SELECT a.id, COALESCE(ae.record_label, a.label), ae.country, COALESCE(ae.genre, a.genre)
            FROM albums a
            LEFT JOIN album_enrichment ae ON ae.album_id = a.id
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        for r in album_rows {
            let aid: String = r.get(0);
            if let Some(v) = r.get::<Option<String>, _>(1).filter(|s| !s.trim().is_empty()) {
                snap.album_labels.insert(aid.clone(), v);
            }
            if let Some(v) = r.get::<Option<String>, _>(2).filter(|s| !s.trim().is_empty()) {
                snap.album_countries.insert(aid.clone(), v);
            }
            if let Some(v) = r.get::<Option<String>, _>(3).filter(|s| !s.trim().is_empty()) {
                snap.album_genres.insert(aid, v);
            }
        }

        let artist_rows = sqlx::query(
            r#"
            SELECT ar.id,
                   COALESCE(ae.musicbrainz_artist_id, ar.musicbrainz_id),
                   ae.tags_json,
                   ae.area
            FROM artists ar
            LEFT JOIN artist_enrichment ae ON ae.artist_id = ar.id
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        for r in artist_rows {
            let arid: String = r.get(0);
            if let Some(mbid) = r.get::<Option<String>, _>(1).filter(|s| !s.trim().is_empty()) {
                snap.artist_mbids.insert(arid.clone(), mbid);
            }
            if let Some(tags_raw) = r.get::<Option<String>, _>(2)
                && let Ok(tags) = serde_json::from_str::<Vec<String>>(&tags_raw)
                && !tags.is_empty()
            {
                snap.artist_tags.insert(arid.clone(), tags);
            }
            if let Some(area) = r.get::<Option<String>, _>(3).filter(|s| !s.trim().is_empty()) {
                snap.artist_areas.insert(arid, area);
            }
        }

        Ok(snap)
    }

    pub async fn get_listenbrainz_fetch_state(
        &self,
        artist_mbid: &str,
    ) -> Result<Option<(String, i64)>> {
        let row = sqlx::query(
            "SELECT status, fetched_at FROM listenbrainz_artist_fetch_state WHERE artist_mbid = ?",
        )
        .bind(artist_mbid)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(row.map(|r| (r.get::<String, _>(0), r.get::<i64, _>(1))))
    }

    pub async fn save_listenbrainz_similar_artists(
        &self,
        source_artist_mbid: &str,
        status: &str,
        entries: &[(String, Option<String>, f32)],
    ) -> Result<()> {
        let _write_guard = self.write_lock.lock().await;
        let now = Utc::now().timestamp();
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        sqlx::query(
            r#"
            INSERT INTO listenbrainz_artist_fetch_state (artist_mbid, status, fetched_at)
            VALUES (?, ?, ?)
            ON CONFLICT(artist_mbid) DO UPDATE SET
                status = excluded.status,
                fetched_at = excluded.fetched_at
            "#,
        )
        .bind(source_artist_mbid)
        .bind(status)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        if status == "found" {
            sqlx::query("DELETE FROM listenbrainz_similar_artists WHERE source_artist_mbid = ?")
                .bind(source_artist_mbid)
                .execute(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;

            for (sim_mbid, sim_name, score) in entries {
                sqlx::query(
                    r#"
                    INSERT OR REPLACE INTO listenbrainz_similar_artists (
                        source_artist_mbid, similar_artist_mbid, similar_artist_name, score, fetched_at
                    )
                    VALUES (?, ?, ?, ?, ?)
                    "#,
                )
                .bind(source_artist_mbid)
                .bind(sim_mbid)
                .bind(sim_name)
                .bind(f64::from(*score))
                .bind(now)
                .execute(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(e.to_string()))?;
            }
        }

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(())
    }

    pub async fn list_all_listenbrainz_similar_artists(
        &self,
    ) -> Result<Vec<StoredListenBrainzSimilarity>> {
        let rows = sqlx::query(
            r#"
            SELECT source_artist_mbid, similar_artist_mbid, similar_artist_name, score, fetched_at
            FROM listenbrainz_similar_artists
            "#,
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;

        Ok(rows
            .into_iter()
            .map(|r| StoredListenBrainzSimilarity {
                source_artist_mbid: r.get(0),
                similar_artist_mbid: r.get(1),
                similar_artist_name: r.get(2),
                score: r.get::<f64, _>(3) as f32,
                fetched_at: r.get(4),
            })
            .collect())
    }

    pub async fn count_listenbrainz_cached_artists(&self) -> Result<usize> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM listenbrainz_artist_fetch_state WHERE status = 'found'",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(count.max(0) as usize)
    }

    /// Fetch all tracks in the library (unbounded, used by server-side Discover scoring).
    pub async fn list_all_tracks(&self) -> Result<Vec<Track>> {
        let sql = format!(
            "{} ORDER BY t.created_at DESC, t.id ASC",
            Self::TRACK_SELECT
        );
        let rows = sqlx::query(&sql)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows.into_iter().map(Self::map_track_row).collect())
    }

    /// Return each track's `created_at` timestamp (unix seconds) for library-age scoring.
    pub async fn list_track_added_timestamps(
        &self,
    ) -> Result<std::collections::HashMap<String, i64>> {
        let rows = sqlx::query("SELECT id, created_at FROM tracks")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        Ok(rows
            .into_iter()
            .map(|r| (r.get::<String, _>(0), r.get::<i64, _>(1)))
            .collect())
    }

    /// Atomically erase all persisted Resonance state across every table in SQLite.
    ///
    /// Returns `(cleared_tracks, cleared_playlists)`. Never touches any external audio files.
    pub async fn factory_reset(&self) -> Result<(usize, usize)> {
        let _write_guard = self.write_lock.lock().await;
        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;

        let cleared_tracks: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tracks")
            .fetch_one(&mut *tx)
            .await
            .unwrap_or(0);
        let cleared_playlists: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM playlists")
            .fetch_one(&mut *tx)
            .await
            .unwrap_or(0);

        // Delete child/dependent tables first so foreign key constraints always stay satisfied.
        const TABLES: &[&str] = &[
            "play_events",
            "track_stats",
            "track_audio_features",
            "listenbrainz_similar_artists",
            "listenbrainz_artist_fetch_state",
            "playlist_tracks",
            "playlists",
            "zone_dsp_instances",
            "zone_dsp_configs",
            "plugin_blobs",
            "plugin_kv",
            "plugin_settings",
            "plugins",
            "track_enrichment",
            "album_enrichment",
            "artist_enrichment",
            "server_settings",
            "zone_group_members",
            "zone_groups",
            "subsonic_sources",
            "network_shares",
            "saved_devices",
            "music_folders",
            "search_index_map",
            "search_index",
            "tracks",
            "albums",
            "artists",
            "artwork",
        ];

        for table in TABLES {
            let stmt = format!("DELETE FROM {table}");
            sqlx::query(&stmt)
                .execute(&mut *tx)
                .await
                .map_err(|e| ResonanceError::Database(format!("reset {table}: {e}")))?;
        }

        tx.commit()
            .await
            .map_err(|e| ResonanceError::Database(e.to_string()))?;
        self.bump_library_version();

        let _ = sqlx::query("PRAGMA wal_checkpoint(TRUNCATE)")
            .execute(&self.pool)
            .await;

        Ok((
            cleared_tracks.max(0) as usize,
            cleared_playlists.max(0) as usize,
        ))
    }
}

fn escape_sql_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('%');
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out.push('%');
    out
}

fn search_match_rank(candidate: &str, query_lower: &str) -> u8 {
    let cand = candidate.trim().to_lowercase();
    if cand == query_lower {
        0
    } else if cand.starts_with(query_lower) {
        1
    } else if cand
        .split(|c: char| !c.is_alphanumeric())
        .any(|word| word.starts_with(query_lower))
    {
        2
    } else if cand.contains(query_lower) {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_upsert_query_and_fts_search() {
        let db = Database::connect_in_memory().await.unwrap();

        let (id, inserted) = db
            .upsert_track(&UpsertTrackInput {
                title: "So What".into(),
                album_title: Some("Kind of Blue".into()),
                artist_name: Some("Miles Davis".into()),
                album_artist_name: Some("Miles Davis".into()),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 562_000,
                composer: Some("Miles Davis".into()),
                genre: Some("Jazz".into()),
                year: Some(1959),
                label: Some("Columbia".into()),
                catalog_number: Some("CS 8163".into()),
                codec: AudioCodec::Flac,
                sample_rate: 192_000,
                bit_depth: 24,
                channels: 2,
                file_path: "/music/kind_of_blue/01_so_what.flac".into(),
                file_size_bytes: 180_000_000,
                file_modified_at: 1_700_000_000,
                content_hash: Some("abc123".into()),
                artwork_id: None,
            })
            .await
            .unwrap();

        assert!(inserted);
        let track = db.get_track(&id).await.unwrap();
        assert_eq!(track.sample_rate, 192_000);
        assert_eq!(track.bit_depth, 24);
        assert_eq!(track.codec, AudioCodec::Flac);

        let stats = db.library_stats().await.unwrap();
        assert_eq!(stats.total_tracks, 1);
        assert_eq!(stats.lossless_tracks, 1);
        assert_eq!(stats.hi_res_tracks, 1);

        let search = db.search("Kind Blue").await.unwrap();
        assert_eq!(search.albums.len(), 1);
        assert_eq!(search.tracks.len(), 1);
    }

    #[tokio::test]
    async fn test_search_finds_artist_albums_and_tracks_even_with_many_tracks_and_substrings() {
        let db = Database::connect_in_memory().await.unwrap();

        let art_city = "art-city".to_string();
        db.upsert_artwork(&art_city, "image/jpeg", "/tmp/city.jpg")
            .await
            .unwrap();
        let art_nightmare = "art-nightmare".to_string();
        db.upsert_artwork(&art_nightmare, "image/jpeg", "/tmp/nightmare.jpg")
            .await
            .unwrap();

        // Insert 115 tracks (> old global LIMIT 100) for Avenged Sevenfold across 2 albums
        let mut batch = Vec::with_capacity(116);
        for i in 0..115 {
            let (album, art) = if i < 60 {
                ("City Of Evil", Some(art_city.clone()))
            } else {
                ("Nightmare", Some(art_nightmare.clone()))
            };
            batch.push(UpsertTrackInput {
                title: format!("Track {i:03}"),
                album_title: Some(album.into()),
                artist_name: Some("Avenged Sevenfold".into()),
                album_artist_name: Some("Avenged Sevenfold".into()),
                track_number: Some((i % 60 + 1) as u32),
                disc_number: Some(1),
                duration_ms: 240_000,
                composer: None,
                genre: Some("Metal".into()),
                year: Some(2005),
                label: None,
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: 44_100,
                bit_depth: 16,
                channels: 2,
                file_path: format!("/nas/avenged/{album}/track_{i:03}.flac"),
                file_size_bytes: 30_000_000,
                file_modified_at: 1_700_000_000,
                content_hash: None,
                artwork_id: if i == 0 || i == 60 { art } else { None },
            });
        }
        // Unrelated artist
        batch.push(UpsertTrackInput {
            title: "Other Song".into(),
            album_title: Some("Other Album".into()),
            artist_name: Some("Miles Davis".into()),
            album_artist_name: Some("Miles Davis".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 200_000,
            composer: None,
            genre: Some("Jazz".into()),
            year: Some(1959),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
            file_path: "/nas/miles/other.flac".into(),
            file_size_bytes: 40_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        });
        db.upsert_tracks_batch(&batch).await.unwrap();

        // Prefix query "avenged" must find artist Avenged Sevenfold, both albums with artwork, and tracks with coalesced album artwork
        let res = db.search("avenged").await.unwrap();
        assert_eq!(res.artists.len(), 1);
        assert_eq!(res.artists[0].name, "Avenged Sevenfold");
        assert_eq!(res.artists[0].album_count, 2);
        assert_eq!(res.artists[0].track_count, 115);
        assert_eq!(res.albums.len(), 2);
        assert!(res.albums.iter().all(|a| a.artwork_id.is_some()));
        assert_eq!(res.tracks.len(), 60);
        assert!(res.tracks.iter().all(|t| t.artwork_id.is_some()));

        // Mid-word substring query ("fold") also finds Avenged Sevenfold via LIKE fallback
        let sub = db.search("fold").await.unwrap();
        assert_eq!(sub.artists.len(), 1);
        assert_eq!(sub.artists[0].name, "Avenged Sevenfold");
    }

    #[tokio::test]
    async fn test_network_shares_crud_smb_and_nfs() {
        let db = Database::connect_in_memory().await.unwrap();

        let mut smb_auth = CreateNetworkShareRequest {
            name: "Synology FLAC".into(),
            protocol: NetworkShareProtocol::Smb,
            host: "192.168.1.20".into(),
            share_path: "music/lossless".into(),
            mount_point: None,
            authenticated: true,
            username: Some("audiophile".into()),
            password: Some("super-secret-pass".into()),
            domain: Some("HOME".into()),
            read_only: true,
            protocol_version: Some("3.1.1".into()),
            nfs_security: None,
            extra_options: None,
            auto_mount: true,
            mount_now: true,
        };
        smb_auth.validate().unwrap();
        let saved_smb = db
            .insert_network_share("share-smb-1", &smb_auth, "/var/lib/resonance/mounts/share-smb-1")
            .await
            .unwrap();
        assert_eq!(saved_smb.password.as_deref(), Some("super-secret-pass"));
        assert!(saved_smb.share.authenticated);
        assert_eq!(saved_smb.share.username.as_deref(), Some("audiophile"));

        // Verify public NetworkShare JSON never leaks password
        let json = serde_json::to_string(&saved_smb.share).unwrap();
        assert!(!json.contains("super-secret-pass"));

        let mut nfs_guest = CreateNetworkShareRequest {
            name: "TrueNAS NFS".into(),
            protocol: NetworkShareProtocol::Nfs,
            host: "192.168.1.30".into(),
            share_path: "/mnt/pool/music".into(),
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
        };
        nfs_guest.validate().unwrap();
        db.insert_network_share("share-nfs-1", &nfs_guest, "/var/lib/resonance/mounts/share-nfs-1")
            .await
            .unwrap();

        let all = db.list_network_shares().await.unwrap();
        assert_eq!(all.len(), 2);

        db.delete_network_share("share-smb-1").await.unwrap();
        assert_eq!(db.list_network_shares().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_local_pruning_preserves_plugin_tracks() {
        let db = Database::connect_in_memory().await.unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Local Track".into(),
            album_title: Some("Local Album".into()),
            artist_name: Some("Local Artist".into()),
            album_artist_name: Some("Local Artist".into()),
            track_number: Some(1),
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
            file_path: "/music/local.flac".into(),
            file_size_bytes: 50_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        })
        .await
        .unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Plugin Track".into(),
            album_title: Some("Remote Album".into()),
            artist_name: Some("Remote Artist".into()),
            album_artist_name: Some("Remote Artist".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 210_000,
            composer: None,
            genre: Some("Classical".into()),
            year: Some(2024),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 192_000,
            bit_depth: 24,
            channels: 2,
            file_path: PluginTrackUri::build("org.resonance.source.subsonic", "song-42"),
            file_size_bytes: 80_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        })
        .await
        .unwrap();

        // Local scan pruning with empty local set must remove the local track, not the plugin track
        let local_removed = db
            .prune_missing_files(&std::collections::HashSet::new())
            .await
            .unwrap();
        assert_eq!(local_removed, 1);
        assert_eq!(db.library_stats().await.unwrap().total_tracks, 1);
    }

    #[tokio::test]
    async fn test_discover_telemetry_audio_features_and_similarity_cache() {
        let db = Database::connect_in_memory().await.unwrap();
        let (track_id, _) = db
            .upsert_track(&UpsertTrackInput {
                title: "Blue in Green".into(),
                album_title: Some("Kind of Blue".into()),
                artist_name: Some("Miles Davis".into()),
                album_artist_name: Some("Miles Davis".into()),
                track_number: Some(3),
                disc_number: Some(1),
                duration_ms: 337_000,
                composer: Some("Miles Davis".into()),
                genre: Some("Jazz".into()),
                year: Some(1959),
                label: Some("Columbia".into()),
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: 96_000,
                bit_depth: 24,
                channels: 2,
                file_path: "/music/blue_in_green.flac".into(),
                file_size_bytes: 90_000_000,
                file_modified_at: 1_700_000_000,
                content_hash: None,
                artwork_id: None,
            })
            .await
            .unwrap();

        // Play event updates track_stats
        let stats = db
            .record_play_event(&PlayEventInput {
                track_id: track_id.clone(),
                zone_id: Some("local-dac".into()),
                started_at: 1_700_100_000,
                ended_at: 1_700_100_330,
                listened_ms: 330_000,
                track_duration_ms: 337_000,
                completed: true,
                skipped_early: false,
                explicit_start: true,
            })
            .await
            .unwrap();
        assert_eq!(stats.play_count, 1);
        assert_eq!(stats.complete_count, 1);
        assert_eq!(stats.skip_count, 0);
        assert_eq!(stats.last_played_at, Some(1_700_100_330));

        // Early skip increments skip_count without counting as a play
        let stats2 = db
            .record_play_event(&PlayEventInput {
                track_id: track_id.clone(),
                zone_id: Some("local-dac".into()),
                started_at: 1_700_200_000,
                ended_at: 1_700_200_010,
                listened_ms: 10_000,
                track_duration_ms: 337_000,
                completed: false,
                skipped_early: true,
                explicit_start: false,
            })
            .await
            .unwrap();
        assert_eq!(stats2.play_count, 1);
        assert_eq!(stats2.skip_count, 1);

        // Feedback transitions
        let loved = db
            .set_track_discover_feedback(&track_id, DiscoverFeedbackAction::Love, None)
            .await
            .unwrap();
        assert!(loved.loved && !loved.dismissed);

        let snoozed = db
            .set_track_discover_feedback(&track_id, DiscoverFeedbackAction::Snooze, Some(14))
            .await
            .unwrap();
        assert!(snoozed.snoozed_until.is_some());

        // Audio features persistence & cache invalidation check
        assert_eq!(
            db.list_tracks_needing_audio_analysis(false, None)
                .await
                .unwrap()
                .len(),
            1
        );
        let features = TrackAudioFeatures {
            track_id: track_id.clone(),
            bpm: Some(74.5),
            spectral_centroid_hz: 1240.0,
            spectral_rolloff_hz: 3100.0,
            zero_crossing_rate: 0.042,
            rms_db: -18.4,
            peak_db: -1.2,
            dynamic_range_db: 14.2,
            energy: 0.31,
            warmth: 0.78,
            analyzed_at: 1_700_300_000,
        };
        db.upsert_track_audio_features(&features, 1_700_000_000)
            .await
            .unwrap();
        assert_eq!(
            db.list_tracks_needing_audio_analysis(false, None)
                .await
                .unwrap()
                .len(),
            0
        );
        let fetched = db
            .get_track_audio_features(&track_id)
            .await
            .unwrap()
            .unwrap();
        assert!((fetched.dynamic_range_db - 14.2).abs() < 0.01);

        // ListenBrainz Labs cache persistence
        db.save_listenbrainz_similar_artists(
            "mbid-miles",
            "found",
            &[("mbid-bill-evans".into(), Some("Bill Evans".into()), 0.91)],
        )
        .await
        .unwrap();
        assert_eq!(db.count_listenbrainz_cached_artists().await.unwrap(), 1);
        assert_eq!(
            db.list_all_listenbrainz_similar_artists()
                .await
                .unwrap()
                .len(),
            1
        );

        // DiscoverConfig runtime override
        let mut dcfg = DiscoverConfig::default();
        assert!(!dcfg.enable_listenbrainz_similarity);
        assert!(dcfg.enable_audio_analysis);
        dcfg.enable_listenbrainz_similarity = true;
        db.save_discover_config_override(&dcfg).await.unwrap();
        assert_eq!(db.get_discover_config_override().await.unwrap(), Some(dcfg));
    }

    #[tokio::test]
    async fn test_large_library_batch_upsert_indexes_and_fts_search() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("scale.db"))
            .await
            .unwrap();

        // Insert 2,000 tracks across 200 albums and 50 artists using batched transactions
        let started = std::time::Instant::now();
        let mut batch = Vec::with_capacity(100);
        for a in 0..50usize {
            let artist_name = format!("Artist {a:03}");
            for al in 0..4usize {
                let album_title = format!("Album {a:03}-{al:02}");
                for tr in 0..10usize {
                    let global_idx = a * 40 + al * 10 + tr;
                    batch.push(UpsertTrackInput {
                        title: format!("Symphony Movement {global_idx:04}"),
                        album_title: Some(album_title.clone()),
                        artist_name: Some(artist_name.clone()),
                        album_artist_name: Some(artist_name.clone()),
                        track_number: Some((tr + 1) as u32),
                        disc_number: Some(1),
                        duration_ms: 210_000,
                        composer: None,
                        genre: Some("Classical".into()),
                        year: Some(2000 + (al as i32)),
                        label: Some("Scale Label".into()),
                        catalog_number: None,
                        codec: AudioCodec::Flac,
                        sample_rate: 96_000,
                        bit_depth: 24,
                        channels: 2,
                        file_path: format!("plugin://org.resonance.source.subsonic/tr-{global_idx:04}"),
                        file_size_bytes: 32_000_000,
                        file_modified_at: 1_700_000_000,
                        content_hash: None,
                        artwork_id: None,
                    });
                    if batch.len() == 100 {
                        let res = db.upsert_tracks_batch(&batch).await.unwrap();
                        assert_eq!(res.len(), 100);
                        assert!(res.iter().all(|(_, inserted)| *inserted));
                        batch.clear();
                    }
                }
            }
        }
        assert!(batch.is_empty());

        let albums = db.list_albums(None).await.unwrap();
        assert_eq!(albums.len(), 200);
        let artists = db.list_artists().await.unwrap();
        assert_eq!(artists.len(), 50);
        assert!(artists.iter().all(|ar| ar.album_count == 4 && ar.track_count == 40));

        // FTS5 search stays accurate across thousands of rows
        let found = db.search("037").await.unwrap();
        assert_eq!(found.artists.len(), 1);
        assert_eq!(found.albums.len(), 4);
        assert!(found.tracks.len() >= 40);
        let exact_track = db.search("1485").await.unwrap();
        assert_eq!(exact_track.tracks.len(), 1);
        assert_eq!(exact_track.tracks[0].title, "Symphony Movement 1485");

        // Verify artwork backfill upgrades previously-synced tracks & their albums
        let missing = db
            .list_plugin_tracks_missing_artwork("org.resonance.source.subsonic")
            .await
            .unwrap();
        assert_eq!(missing.len(), 2_000);

        db.upsert_artwork("art-hash-001", "image/png", "/tmp/art-hash-001.png")
            .await
            .unwrap();
        let updated = db
            .backfill_artwork_for_track_paths(&[(
                "plugin://org.resonance.source.subsonic/tr-0000".into(),
                "art-hash-001".into(),
            )])
            .await
            .unwrap();
        assert_eq!(updated, 1);

        let albums_after = db.list_albums(None).await.unwrap();
        let alb0 = albums_after
            .iter()
            .find(|a| a.title == "Album 000-00")
            .unwrap();
        assert_eq!(alb0.artwork_id.as_deref(), Some("art-hash-001"));
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "2,000-track batch ingest + index queries took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn test_concurrent_writers_and_readers_never_stall_or_hit_busy() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("concurrent.db"))
            .await
            .unwrap();

        let started = std::time::Instant::now();
        let mut tasks = tokio::task::JoinSet::new();

        // 4 concurrent writers inserting 125 tracks each (500 total) + artwork + KV writes
        for w in 0..4usize {
            let db_w = db.clone();
            tasks.spawn(async move {
                let mut batch = Vec::with_capacity(25);
                for i in 0..125usize {
                    let art_id = format!("art-w{w}-{:02}", i / 25);
                    if i % 25 == 0 {
                        db_w.upsert_artwork(&art_id, "image/png", "/tmp/a.png")
                            .await
                            .unwrap();
                    }
                    batch.push(UpsertTrackInput {
                        title: format!("Concurrent Track W{w}-{i:03}"),
                        album_title: Some(format!("Album W{w}-{:02}", i / 25)),
                        artist_name: Some(format!("Artist W{w}")),
                        album_artist_name: Some(format!("Artist W{w}")),
                        track_number: Some((i % 25 + 1) as u32),
                        disc_number: Some(1),
                        duration_ms: 180_000,
                        composer: None,
                        genre: Some("Electronic".into()),
                        year: Some(2024),
                        label: None,
                        catalog_number: None,
                        codec: AudioCodec::Flac,
                        sample_rate: 44_100,
                        bit_depth: 16,
                        channels: 2,
                        file_path: format!("plugin://org.resonance.test/w{w}-{i:03}"),
                        file_size_bytes: 18_000_000,
                        file_modified_at: 1_700_000_000,
                        content_hash: None,
                        artwork_id: Some(art_id),
                    });
                    if batch.len() == 25 {
                        db_w.upsert_tracks_batch(&batch).await.unwrap();
                        batch.clear();
                    }
                }
            });
        }

        // 4 concurrent readers querying albums, artists, and FTS5 while writers are active
        for _ in 0..4usize {
            let db_r = db.clone();
            tasks.spawn(async move {
                for _ in 0..10 {
                    let _ = db_r.list_albums(None).await.unwrap();
                    let _ = db_r.list_artists().await.unwrap();
                    let _ = db_r.search("Concurrent").await.unwrap();
                }
            });
        }

        while let Some(res) = tasks.join_next().await {
            res.unwrap();
        }

        let stats = db.library_stats().await.unwrap();
        assert_eq!(stats.total_tracks, 500);
        assert_eq!(stats.total_albums, 20);
        assert_eq!(stats.total_artists, 4);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "concurrent writer/reader test took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn test_recently_played_albums_ordering_dedup_and_touch_preserves_play_count() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("recent_played.db"))
            .await
            .unwrap();

        let make_track = |title: &str, album: &str, path: &str, num: u32| UpsertTrackInput {
            title: title.into(),
            album_title: Some(album.into()),
            artist_name: Some("Recent Artist".into()),
            album_artist_name: Some("Recent Artist".into()),
            track_number: Some(num),
            disc_number: Some(1),
            duration_ms: 200_000,
            composer: None,
            genre: Some("Jazz".into()),
            year: Some(2020),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: path.into(),
            file_size_bytes: 20_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        };

        let (track_a1, _) = db
            .upsert_track(&make_track("A1", "Album A", "/music/a1.flac", 1))
            .await
            .unwrap();
        let (track_a2, _) = db
            .upsert_track(&make_track("A2", "Album A", "/music/a2.flac", 2))
            .await
            .unwrap();
        let (track_b1, _) = db
            .upsert_track(&make_track("B1", "Album B", "/music/b1.flac", 1))
            .await
            .unwrap();
        let (_track_c1, _) = db
            .upsert_track(&make_track("C1", "Album C", "/music/c1.flac", 1))
            .await
            .unwrap();

        // No tracks played yet -> empty recently played list
        assert!(db.list_recently_played_albums(10).await.unwrap().is_empty());

        // Touching track_a1 puts Album A first without inflating play_count
        db.touch_track_last_played(&track_a1, 1_000).await.unwrap();
        let recent = db.list_recently_played_albums(10).await.unwrap();
        assert_eq!(recent.len(), 1);
        assert_eq!(recent[0].title, "Album A");
        let stats_a1 = db.get_track_stats(&track_a1).await.unwrap();
        assert_eq!(stats_a1.play_count, 0);
        assert_eq!(stats_a1.complete_count, 0);
        assert_eq!(stats_a1.skip_count, 0);
        assert_eq!(stats_a1.last_played_at, Some(1_000));

        // Playing Album B puts it ahead of Album A
        db.touch_track_last_played(&track_b1, 2_000).await.unwrap();
        let recent = db.list_recently_played_albums(10).await.unwrap();
        let titles: Vec<&str> = recent.iter().map(|a| a.title.as_str()).collect();
        assert_eq!(titles, vec!["Album B", "Album A"]);

        // Playing another track from Album A deduplicates Album A and bumps it to top
        db.touch_track_last_played(&track_a2, 3_000).await.unwrap();
        let recent = db.list_recently_played_albums(10).await.unwrap();
        let titles: Vec<&str> = recent.iter().map(|a| a.title.as_str()).collect();
        assert_eq!(titles, vec!["Album A", "Album B"]);

        // Limit parameter is respected
        let top_one = db.list_recently_played_albums(1).await.unwrap();
        assert_eq!(top_one.len(), 1);
        assert_eq!(top_one[0].title, "Album A");

        // Unknown track ID returns TrackNotFound
        let err = db
            .touch_track_last_played("nonexistent-track-id", 4_000)
            .await
            .unwrap_err();
        assert!(matches!(err, ResonanceError::TrackNotFound(_)));
    }

    #[tokio::test]
    async fn test_delete_tracks_under_prefix_boundaries_search_cleanup_and_bulk_speed() {
        let db = Database::connect_in_memory().await.unwrap();
        let make = |title: &str, artist: &str, album: &str, path: &str| UpsertTrackInput {
            title: title.into(),
            artist_name: Some(artist.into()),
            album_title: Some(album.into()),
            album_artist_name: Some(artist.into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 180_000,
            composer: None,
            genre: Some("Rock".into()),
            year: Some(2001),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: path.into(),
            file_size_bytes: 10_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        };

        // Boundary check: /mnt/share must not match /mnt/share2, /mnt/share-old, or plugin URIs
        let mut batch = vec![
            make("Alpha", "ShareOneBand", "ShareOneAlb", "/mnt/share/a.flac"),
            make("Beta", "ShareOneBand", "ShareOneAlb", "/mnt/share/sub/b.flac"),
            make("SiblingNum", "ShareTwoBand", "ShareTwoAlb", "/mnt/share2/c.flac"),
            make("SiblingDash", "ShareDashBand", "ShareDashAlb", "/mnt/share-old/d.flac"),
            make("WinMatch", "WinBand", "WinAlb", r"Z:\Music\e.flac"),
            make("WinSibling", "WinKeepBand", "WinKeepAlb", r"Z:\Music2\f.flac"),
            make("PluginSong", "PluginBand", "PluginAlb", "plugin://subsonic/t1"),
        ];
        // Add 1,000 tracks under /mnt/bulk_a and 1,000 under /mnt/bulk_b to verify non-quadratic deletion
        for i in 0..1_000 {
            batch.push(make(
                &format!("BulkA Track {i}"),
                &format!("BulkA Artist {}", i % 50),
                &format!("BulkA Album {}", i % 100),
                &format!("/mnt/bulk_a/dir/{i:04}.flac"),
            ));
            batch.push(make(
                &format!("BulkB Track {i}"),
                &format!("BulkB Artist {}", i % 50),
                &format!("BulkB Album {}", i % 100),
                &format!("/mnt/bulk_b/dir/{i:04}.flac"),
            ));
        }
        db.upsert_tracks_batch(&batch).await.unwrap();

        let removed_share = db.delete_tracks_under_prefix("/mnt/share/").await.unwrap();
        assert_eq!(removed_share, 2);
        assert!(db.search("ShareOneBand").await.unwrap().tracks.is_empty());
        assert!(db.search("ShareOneAlb").await.unwrap().albums.is_empty());
        assert_eq!(db.search("ShareTwoBand").await.unwrap().tracks.len(), 1);
        assert_eq!(db.search("ShareDashBand").await.unwrap().tracks.len(), 1);
        assert_eq!(db.search("PluginBand").await.unwrap().tracks.len(), 1);

        let removed_win = db.delete_tracks_under_prefix(r"Z:\Music\").await.unwrap();
        assert_eq!(removed_win, 1);
        assert!(db.search("WinBand").await.unwrap().tracks.is_empty());
        assert_eq!(db.search("WinKeepBand").await.unwrap().tracks.len(), 1);

        let start = std::time::Instant::now();
        let removed_bulk_a = db.delete_tracks_under_prefix("/mnt/bulk_a").await.unwrap();
        let elapsed = start.elapsed();
        assert_eq!(removed_bulk_a, 1_000);
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "bulk prefix deletion took too long: {elapsed:?}"
        );
        assert!(db.search("BulkA").await.unwrap().tracks.is_empty());
        assert!(!db.search("BulkB").await.unwrap().tracks.is_empty());

        // Deleting plugin tracks also prunes search_index and orphaned albums/artists
        assert_eq!(db.delete_tracks_for_plugin("subsonic").await.unwrap(), 1);
        assert!(db.search("PluginBand").await.unwrap().tracks.is_empty());
        assert!(db.search("PluginBand").await.unwrap().artists.is_empty());

        // Pruning all remaining local tracks empties the library and search_index cleanly
        let removed_rest = db
            .prune_missing_files(&std::collections::HashSet::new())
            .await
            .unwrap();
        assert_eq!(removed_rest, 1_003);
        let stats = db.library_stats().await.unwrap();
        assert_eq!(stats.total_tracks, 0);
        assert_eq!(stats.total_albums, 0);
        assert_eq!(stats.total_artists, 0);
        let fts_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(fts_count, 0);
    }

    #[tokio::test]
    async fn test_delete_tracks_under_prefix_excluding_parent_and_child_overlaps() {
        let db = Database::connect_in_memory().await.unwrap();
        let make = |title: &str, artist: &str, album: &str, path: &str| UpsertTrackInput {
            title: title.into(),
            artist_name: Some(artist.into()),
            album_title: Some(album.into()),
            album_artist_name: Some(artist.into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 180_000,
            composer: None,
            genre: Some("Jazz".into()),
            year: Some(2005),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: path.into(),
            file_size_bytes: 10_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        };

        db.upsert_tracks_batch(&[
            make("RootSong", "RootBand", "RootAlb", "/music/root.flac"),
            make("RockSong", "RockBand", "RockAlb", "/music/rock/a.flac"),
            make("JazzSong", "JazzBand", "JazzAlb", "/music/jazz/b.flac"),
            make("JazzTwoSong", "JazzTwoBand", "JazzTwoAlb", "/music/jazz2/c.flac"),
        ])
        .await
        .unwrap();

        // Removing a nested child when its parent folder remains must keep all tracks
        let removed_child = db
            .delete_tracks_under_prefix_excluding("/music/jazz", &["/music".into()])
            .await
            .unwrap();
        assert_eq!(removed_child, 0);
        assert_eq!(db.library_stats().await.unwrap().total_tracks, 4);

        // Removing the parent while /music/jazz remains deletes root, rock, and jazz2, keeping only /music/jazz
        let removed_parent = db
            .delete_tracks_under_prefix_excluding("/music", &["/music/jazz".into()])
            .await
            .unwrap();
        assert_eq!(removed_parent, 3);
        assert_eq!(db.library_stats().await.unwrap().total_tracks, 1);
        assert_eq!(db.search("JazzBand").await.unwrap().tracks.len(), 1);
        assert!(db.search("RockBand").await.unwrap().tracks.is_empty());
        assert!(db.search("JazzTwoBand").await.unwrap().tracks.is_empty());
        assert!(db.search("RootBand").await.unwrap().tracks.is_empty());
    }

    #[tokio::test]
    async fn test_prune_orphaned_artwork_and_zone_dsp_state() {
        let tmp = tempfile::tempdir().unwrap();
        let art_dir = tmp.path().join("art");
        let outside_dir = tmp.path().join("outside");
        std::fs::create_dir_all(&art_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let kept_file = art_dir.join("kept.jpg");
        let orphan_file = art_dir.join("orphan.jpg");
        let outside_file = outside_dir.join("do_not_delete.jpg");
        std::fs::write(&kept_file, b"kept").unwrap();
        std::fs::write(&orphan_file, b"orphan").unwrap();
        std::fs::write(&outside_file, b"outside").unwrap();

        let db = Database::connect_in_memory().await.unwrap();
        db.upsert_artwork("art-kept", "image/jpeg", &kept_file.to_string_lossy())
            .await
            .unwrap();
        db.upsert_artwork("art-orphan", "image/jpeg", &orphan_file.to_string_lossy())
            .await
            .unwrap();
        db.upsert_artwork("art-outside", "image/jpeg", &outside_file.to_string_lossy())
            .await
            .unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Song".into(),
            artist_name: Some("Band".into()),
            album_title: Some("Album".into()),
            album_artist_name: None,
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 120_000,
            composer: None,
            genre: None,
            year: None,
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/song.flac".into(),
            file_size_bytes: 1024,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-kept".into()),
        })
        .await
        .unwrap();

        let pruned = db.prune_orphaned_artwork_files(&art_dir).await.unwrap();
        assert_eq!(pruned, 2);
        assert!(kept_file.exists());
        assert!(!orphan_file.exists());
        assert!(outside_file.exists(), "must never delete files outside artwork_cache_dir");
        assert!(db.get_artwork("art-kept").await.unwrap().is_some());
        assert!(db.get_artwork("art-orphan").await.unwrap().is_none());

        db.set_zone_dsp_bit_perfect("group-1", false).await.unwrap();
        db.upsert_plugin_blob("inst-1", "ir", "room.wav", b"wav-bytes")
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO plugins (id, manifest_json, affects_bit_perfect, enabled, priority, package_path, digest_blake3, installed_at)
             VALUES ('eq', '{}', 1, 1, 100, '/tmp/eq.rplugin', 'deadbeef', 1)",
        )
        .execute(&db.pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO zone_dsp_instances (instance_id, zone_id, plugin_id, label, enabled, position, settings_json, fault_count, created_at)
             VALUES ('inst-1', 'group-1', 'eq', 'EQ', 1, 0, '{}', 0, 1)",
        )
        .execute(&db.pool)
        .await
        .unwrap();

        let removed_insts = db.delete_zone_dsp_state("group-1").await.unwrap();
        assert_eq!(removed_insts, vec!["inst-1".to_string()]);
        assert!(db.list_zone_dsp_instances("group-1").await.unwrap().is_empty());
        assert!(db.list_plugin_blobs("inst-1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_artist_artwork_populates_from_albums_and_track_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::connect(&tmp.path().join("artists_art.db"))
            .await
            .unwrap();

        db.upsert_artwork("art-a1", "image/jpeg", "/tmp/a1.jpg")
            .await
            .unwrap();
        db.upsert_artwork("art-a2", "image/jpeg", "/tmp/a2.jpg")
            .await
            .unwrap();
        db.upsert_artwork("art-comp", "image/jpeg", "/tmp/comp.jpg")
            .await
            .unwrap();

        // Artist with 2 albums having artwork
        db.upsert_track(&UpsertTrackInput {
            title: "Song 1".into(),
            artist_name: Some("Alcest".into()),
            album_artist_name: Some("Alcest".into()),
            album_title: Some("Kodama".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 200_000,
            composer: None,
            genre: None,
            year: Some(2016),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/alcest/kodama/01.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-a2".into()),
        })
        .await
        .unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Song 2".into(),
            artist_name: Some("Alcest".into()),
            album_artist_name: Some("Alcest".into()),
            album_title: Some("Écailles de Lune".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 220_000,
            composer: None,
            genre: None,
            year: Some(2010),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/alcest/ecailles/01.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-a1".into()),
        })
        .await
        .unwrap();

        // Artist with 0 albums (only appears as track artist on a compilation)
        db.upsert_track(&UpsertTrackInput {
            title: "Guest Track".into(),
            artist_name: Some("Alice in Chains".into()),
            album_artist_name: Some("Various Artists".into()),
            album_title: Some("Soundtrack".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 180_000,
            composer: None,
            genre: None,
            year: Some(1992),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/va/ost/01.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-comp".into()),
        })
        .await
        .unwrap();

        let (artists, total) = db.list_artists_page(50, 0).await.unwrap();
        assert_eq!(total, 3);
        let alcest = artists.iter().find(|a| a.name == "Alcest").unwrap();
        assert!(
            matches!(alcest.artwork_id.as_deref(), Some("art-a1") | Some("art-a2")),
            "expected an album cover from Alcest's albums, got {:?}",
            alcest.artwork_id
        );

        let aic = artists.iter().find(|a| a.name == "Alice in Chains").unwrap();
        assert_eq!(aic.album_count, 0);
        assert_eq!(aic.track_count, 1);
        assert_eq!(aic.artwork_id.as_deref(), Some("art-comp"));

        let detail = db.get_artist_detail(&alcest.id).await.unwrap();
        assert_eq!(detail.artist.artwork_id, alcest.artwork_id);

        let search = db.search("Alice").await.unwrap();
        let found = search
            .artists
            .iter()
            .find(|a| a.name == "Alice in Chains")
            .unwrap();
        assert_eq!(found.artwork_id.as_deref(), Some("art-comp"));
    }

    #[tokio::test]
    async fn test_artist_artwork_ignores_empty_strings_and_missing_album_covers() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::connect(&tmp.path().join("artists_art_edge.db"))
            .await
            .unwrap();

        for id in ["", "art-ghosts", "art-wolves-track", "art-2wolves"] {
            db.upsert_artwork(id, "image/jpeg", &format!("/tmp/{id}.jpg"))
                .await
                .unwrap();
        }

        // Artist 1: one album with empty artwork_id injected into DB, one with track-only art,
        // and one with normal album art.
        db.upsert_track(&UpsertTrackInput {
            title: "Track A".into(),
            artist_name: Some("10 Years".into()),
            album_artist_name: Some("10 Years".into()),
            album_title: Some("Empty Art Album".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 190_000,
            composer: None,
            genre: None,
            year: Some(2012),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/10years/empty/01.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: None,
        })
        .await
        .unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Track B".into(),
            artist_name: Some("10 Years".into()),
            album_artist_name: Some("10 Years".into()),
            album_title: Some("Feeding The Wolves".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 210_000,
            composer: None,
            genre: None,
            year: Some(2009),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/10years/wolves/01.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-wolves-track".into()),
        })
        .await
        .unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Track C".into(),
            artist_name: Some("10 Years".into()),
            album_artist_name: Some("10 Years".into()),
            album_title: Some("(how to live) AS GHOSTS".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 220_000,
            composer: None,
            genre: None,
            year: Some(2017),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/10years/ghosts/01.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-ghosts".into()),
        })
        .await
        .unwrap();

        // Simulate legacy/corrupt empty strings in SQLite columns.
        sqlx::query("UPDATE albums SET artwork_id = '' WHERE title = 'Empty Art Album'")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE tracks SET artwork_id = '' WHERE title = 'Track A'")
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE albums SET artwork_id = '' WHERE title = 'Feeding The Wolves'")
            .execute(&db.pool)
            .await
            .unwrap();

        // Artist 2: first track upserts empty string, second track provides valid artwork.
        db.upsert_track(&UpsertTrackInput {
            title: "Intro".into(),
            artist_name: Some("2 Wolves".into()),
            album_artist_name: Some("2 Wolves".into()),
            album_title: Some("Our Fault".into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 120_000,
            composer: None,
            genre: None,
            year: Some(2019),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/2wolves/our_fault/01.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some(String::new()),
        })
        .await
        .unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Main".into(),
            artist_name: Some("2 Wolves".into()),
            album_artist_name: Some("2 Wolves".into()),
            album_title: Some("Our Fault".into()),
            track_number: Some(2),
            disc_number: Some(1),
            duration_ms: 240_000,
            composer: None,
            genre: None,
            year: Some(2019),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/2wolves/our_fault/02.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-2wolves".into()),
        })
        .await
        .unwrap();

        let all_artists = db.list_artists().await.unwrap();
        let (paged_artists, _) = db.list_artists_page(50, 0).await.unwrap();

        for (label, list) in [("list_artists", &all_artists), ("list_artists_page", &paged_artists)]
        {
            let ten_years = list.iter().find(|a| a.name == "10 Years").unwrap();
            assert!(
                matches!(
                    ten_years.artwork_id.as_deref(),
                    Some("art-ghosts") | Some("art-wolves-track")
                ),
                "{label}: expected valid non-empty cover for 10 Years, got {:?}",
                ten_years.artwork_id
            );

            let two_wolves = list.iter().find(|a| a.name == "2 Wolves").unwrap();
            assert_eq!(
                two_wolves.artwork_id.as_deref(),
                Some("art-2wolves"),
                "{label}: expected 2 Wolves to pick up album art after empty-string track"
            );
        }

        let ten_years_id = &paged_artists.iter().find(|a| a.name == "10 Years").unwrap().id;
        let detail = db.get_artist_detail(ten_years_id).await.unwrap();
        assert!(matches!(
            detail.artist.artwork_id.as_deref(),
            Some("art-ghosts") | Some("art-wolves-track")
        ));
        let wolves_alb = detail
            .albums
            .iter()
            .find(|al| al.title == "Feeding The Wolves")
            .unwrap();
        assert_eq!(wolves_alb.artwork_id.as_deref(), Some("art-wolves-track"));

        let search = db.search("10 Years").await.unwrap();
        let found = search.artists.iter().find(|a| a.name == "10 Years").unwrap();
        assert!(matches!(
            found.artwork_id.as_deref(),
            Some("art-ghosts") | Some("art-wolves-track")
        ));
    }

    #[tokio::test]
    async fn test_track_and_playlist_artwork_fallback_recovers_album_and_sibling_covers() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::connect(&tmp.path().join("tracks_art_fallback.db"))
            .await
            .unwrap();

        for id in ["", "art-sibling"] {
            db.upsert_artwork(id, "image/jpeg", &format!("/tmp/{id}.jpg"))
                .await
                .unwrap();
        }

        // Track 1 has no artwork; Track 2 on the same album has artwork.
        let (t1_id, _) = db
            .upsert_track(&UpsertTrackInput {
                title: "All Those Words".into(),
                artist_name: Some("Brainstorm".into()),
                album_artist_name: Some("Brainstorm".into()),
                album_title: Some("Live Album".into()),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: 364_000,
                composer: None,
                genre: None,
                year: Some(2007),
                label: None,
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: 44_100,
                bit_depth: 16,
                channels: 2,
                file_path: "/music/brainstorm/live/01.flac".into(),
                file_size_bytes: 1000,
                file_modified_at: 1,
                content_hash: None,
                artwork_id: None,
            })
            .await
            .unwrap();

        db.upsert_track(&UpsertTrackInput {
            title: "Track Two".into(),
            artist_name: Some("Brainstorm".into()),
            album_artist_name: Some("Brainstorm".into()),
            album_title: Some("Live Album".into()),
            track_number: Some(2),
            disc_number: Some(1),
            duration_ms: 240_000,
            composer: None,
            genre: None,
            year: Some(2007),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 44_100,
            bit_depth: 16,
            channels: 2,
            file_path: "/music/brainstorm/live/02.flac".into(),
            file_size_bytes: 1000,
            file_modified_at: 1,
            content_hash: None,
            artwork_id: Some("art-sibling".into()),
        })
        .await
        .unwrap();

        // Simulate empty string on Track 1 and NULL on the album row itself.
        sqlx::query("UPDATE tracks SET artwork_id = '' WHERE id = ?")
            .bind(&t1_id)
            .execute(&db.pool)
            .await
            .unwrap();
        sqlx::query("UPDATE albums SET artwork_id = NULL WHERE title = 'Live Album'")
            .execute(&db.pool)
            .await
            .unwrap();

        let (tracks, _) = db.list_tracks_page(50, 0).await.unwrap();
        let listed = tracks.iter().find(|t| t.id == t1_id).unwrap();
        assert_eq!(listed.artwork_id.as_deref(), Some("art-sibling"));

        let fetched = db.get_track(&t1_id).await.unwrap();
        assert_eq!(fetched.artwork_id.as_deref(), Some("art-sibling"));

        let pl = db
            .create_playlist("Metal Mix", None, None, None, std::slice::from_ref(&t1_id))
            .await
            .unwrap();
        let pl_detail = db.get_playlist_detail(&pl.id).await.unwrap();
        assert_eq!(pl_detail.playlist.artwork_id.as_deref(), Some("art-sibling"));
        assert_eq!(
            pl_detail.items[0].track.artwork_id.as_deref(),
            Some("art-sibling")
        );
    }

    #[tokio::test]
    async fn test_concurrent_zone_group_and_playlist_writes_serialized() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("concurrent.db"))
            .await
            .unwrap();

        let mut track_ids = Vec::new();
        for i in 0..8usize {
            let (tid, _) = db
                .upsert_track(&UpsertTrackInput {
                    title: format!("Track {i}"),
                    artist_name: Some("Concurrency Trio".into()),
                    album_artist_name: Some("Concurrency Trio".into()),
                    album_title: Some("Stress Album".into()),
                    track_number: Some((i + 1) as u32),
                    disc_number: Some(1),
                    duration_ms: 180_000,
                    composer: None,
                    genre: None,
                    year: Some(2025),
                    label: None,
                    catalog_number: None,
                    codec: AudioCodec::Flac,
                    sample_rate: 44_100,
                    bit_depth: 16,
                    channels: 2,
                    file_path: format!("/music/conc/{i}.flac"),
                    file_size_bytes: 1000,
                    file_modified_at: 1,
                    content_hash: None,
                    artwork_id: None,
                })
                .await
                .unwrap();
            track_ids.push(tid);
        }

        let pl = db
            .create_playlist("Concurrent PL", None, None, None, &[])
            .await
            .unwrap();

        let mut handles = Vec::new();
        // 8 concurrent writers updating the same zone group atomically
        for round in 0..8i32 {
            let db_c = db.clone();
            handles.push(tokio::spawn(async move {
                let members = vec![
                    ("zone-1".to_string(), round * 10),
                    ("zone-2".to_string(), -round * 10),
                ];
                db_c.save_zone_group("grp-concurrent", &format!("Grp {round}"), &members)
                    .await
                    .unwrap();
            }));
        }
        // 8 concurrent playlist writers appending tracks
        for tid in track_ids {
            let db_c = db.clone();
            let pid = pl.id.clone();
            handles.push(tokio::spawn(async move {
                db_c.add_tracks_to_playlist(&pid, &[tid], None)
                    .await
                    .unwrap();
            }));
        }

        for h in handles {
            h.await.unwrap();
        }

        let groups = db.list_zone_groups().await.unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].2.len(), 2);

        let detail = db.get_playlist_detail(&pl.id).await.unwrap();
        assert_eq!(detail.items.len(), 8);
        for (idx, item) in detail.items.iter().enumerate() {
            assert_eq!(
                item.position as usize, idx,
                "playlist positions must stay strictly contiguous 0..N after concurrent adds"
            );
        }
    }

    #[tokio::test]
    async fn test_large_library_scale_fts_map_pagination_and_version_bumps() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::connect(&dir.path().join("scale_10k.db"))
            .await
            .unwrap();
        let v0 = db.library_version();

        // Insert 10,000 tracks across 100 artists and 500 albums in batched transactions.
        const TOTAL_TRACKS: usize = 10_000;
        const BATCH_SIZE: usize = 1_000;
        let mut all_ids = Vec::with_capacity(TOTAL_TRACKS);
        let mut all_paths = Vec::with_capacity(TOTAL_TRACKS);
        for batch_start in (0..TOTAL_TRACKS).step_by(BATCH_SIZE) {
            let mut batch = Vec::with_capacity(BATCH_SIZE);
            for i in batch_start..(batch_start + BATCH_SIZE) {
                let artist_idx = i % 100;
                let album_idx = i % 500;
                let root = if artist_idx < 10 { "/music/prune" } else { "/music/keep" };
                let path = format!("{root}/ar{artist_idx:03}/al{album_idx:03}/t{i:05}.flac");
                all_paths.push(path.clone());
                batch.push(UpsertTrackInput {
                    title: format!("Scale Track {i:05}"),
                    artist_name: Some(format!("Scale Artist {artist_idx:03}")),
                    album_artist_name: Some(format!("Scale Artist {artist_idx:03}")),
                    album_title: Some(format!("Scale Album {album_idx:03}")),
                    track_number: Some(((i / 500) + 1) as u32),
                    disc_number: Some(1),
                    duration_ms: 210_000,
                    composer: None,
                    genre: Some(if i % 2 == 0 { "Jazz".into() } else { "Classical".into() }),
                    year: Some(2000 + (album_idx % 25) as i32),
                    label: None,
                    catalog_number: None,
                    codec: AudioCodec::Flac,
                    sample_rate: 44_100,
                    bit_depth: 16,
                    channels: 2,
                    file_path: path,
                    file_size_bytes: 20_000_000,
                    file_modified_at: 100,
                    content_hash: None,
                    artwork_id: None,
                });
            }
            let res = db.upsert_tracks_batch(&batch).await.unwrap();
            assert_eq!(res.len(), BATCH_SIZE);
            all_ids.extend(res.into_iter().map(|(id, _)| id));
        }

        let v1 = db.library_version();
        assert!(v1 > v0, "library_version must advance after batch inserts");

        // Verify exact 1:1 parity between search_index and search_index_map across all entities.
        let fts_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let map_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index_map")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            fts_count, map_count,
            "search_index_map must mirror every search_index row (expected 10,000 tracks + 500 albums + 100 artists)"
        );
        assert_eq!(fts_count, 10_600);

        // Update 1,000 existing tracks in place and verify search_index_map replaces old FTS5 rows cleanly.
        let mut updates = Vec::with_capacity(1_000);
        for (i, file_path) in all_paths.iter().enumerate().take(1_000) {
            let artist_idx = i % 100;
            let album_idx = i % 500;
            updates.push(UpsertTrackInput {
                title: format!("Remastered Nebula {i:05}"),
                artist_name: Some(format!("Scale Artist {artist_idx:03}")),
                album_artist_name: Some(format!("Scale Artist {artist_idx:03}")),
                album_title: Some(format!("Scale Album {album_idx:03}")),
                track_number: Some(((i / 500) + 1) as u32),
                disc_number: Some(1),
                duration_ms: 210_000,
                composer: None,
                genre: Some("Jazz".into()),
                year: Some(2025),
                label: None,
                catalog_number: None,
                codec: AudioCodec::Flac,
                sample_rate: 96_000,
                bit_depth: 24,
                channels: 2,
                file_path: file_path.clone(),
                file_size_bytes: 30_000_000,
                file_modified_at: 200,
                content_hash: None,
                artwork_id: None,
            });
        }
        db.upsert_tracks_batch(&updates).await.unwrap();
        let fts_after_update: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let map_after_update: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index_map")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(fts_after_update, 10_600, "updates must not leak duplicate FTS5 rows");
        assert_eq!(map_after_update, 10_600);

        let search_remastered = db.search("Remastered Nebula 00042").await.unwrap();
        assert_eq!(search_remastered.tracks.len(), 1);
        assert_eq!(search_remastered.tracks[0].title, "Remastered Nebula 00042");

        // Verify pre-sliced unfiltered album & artist pagination returns accurate counts & totals.
        let (albums_page, total_albums) = db.list_albums_page(None, 25, 200).await.unwrap();
        assert_eq!(total_albums, 500);
        assert_eq!(albums_page.len(), 25);
        assert!(albums_page.iter().all(|a| a.track_count == 20));

        let (artists_page, total_artists) = db.list_artists_page(20, 50).await.unwrap();
        assert_eq!(total_artists, 100);
        assert_eq!(artists_page.len(), 20);
        assert!(artists_page.iter().all(|ar| ar.track_count == 100 && ar.album_count == 5));

        // Verify chunked batched lookups handle >1,000 inputs across SQLite bind limits.
        let existing_ids = db.find_existing_track_ids(&all_ids[..1_200]).await.unwrap();
        assert_eq!(existing_ids.len(), 1_200);
        let found_paths = db.find_tracks_by_file_paths(&all_paths[..1_200]).await.unwrap();
        assert_eq!(found_paths.len(), 1_200);
        let match_keys = db.list_track_match_keys().await.unwrap();
        assert_eq!(match_keys.len(), TOTAL_TRACKS);

        // Prune the 1,000 tracks under /music/prune (10 artists, 50 albums) and confirm FTS5 + map stay in sync.
        let v2 = db.library_version();
        let removed = db
            .delete_tracks_under_prefix_excluding("/music/prune", &["/music/keep".into()])
            .await
            .unwrap();
        assert_eq!(removed, 1_000);
        assert!(db.library_version() > v2);
        let fts_after_prune: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        let map_after_prune: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index_map")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(fts_after_prune, map_after_prune);
        assert_eq!(fts_after_prune, 9_000 + 450 + 90);

        // Factory reset clears both search_index and search_index_map and advances library_version.
        let v3 = db.library_version();
        db.factory_reset().await.unwrap();
        assert!(db.library_version() > v3);
        let map_after_reset: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM search_index_map")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(map_after_reset, 0);
    }
}
