//! Isolated metadata & media cache for `metadata_provider` plugins.
//!
//! Keeps untrusted third-party plugin lyrics, editorial text, and gallery images physically
//! separate from Resonance's core library database (`resonance.db`) and core `artwork_cache_dir`.
//! Every external image is validated against the plugin's `allowed_hosts` / SSRF firewall,
//! decoded through a dimension-bounded raster decoder (blocking SVGs and decompression bombs),
//! stripped of EXIF/embedded metadata, and freshly re-encoded before being written to disk.

use chrono::Utc;
use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::{ColorType, DynamicImage, GenericImageView, ImageEncoder, ImageFormat, ImageReader};
use resonance_core::{EditorialImage, EditorialSection, ResonanceError, Result};
use serde::{Deserialize, Serialize};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Row, SqlitePool};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::warn;
use url::Url;

pub const MAX_LYRICS_BYTES: usize = 64 * 1024;
pub const MAX_TEXT_SECTION_CHARS: usize = 4_096;
pub const MAX_TITLE_CHARS: usize = 120;
pub const MAX_SHORT_TEXT_CHARS: usize = 240;
pub const MAX_URL_CHARS: usize = 512;
pub const MAX_SECTIONS_PER_ENTITY: usize = 8;
pub const MAX_IMAGES_PER_ENTITY: usize = 8;
pub const MAX_SIMILAR_ARTISTS: usize = 16;

pub const MAX_PLUGIN_MEDIA_DOWNLOAD_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_IMAGE_DIMENSION: u32 = 4_096;
pub const MAX_IMAGE_PIXELS: u64 = 16_777_216;
pub const MAX_REENCODED_EDGE: u32 = 1_600;

pub const MAX_ENTRIES_PER_PLUGIN: i64 = 1_024;
pub const MAX_MEDIA_BYTES_PER_PLUGIN: i64 = 64 * 1024 * 1024;
pub const MAX_MEDIA_BYTES_TOTAL: i64 = 256 * 1024 * 1024;

pub const POSITIVE_CACHE_TTL_SECS: i64 = 7 * 86_400;
pub const NEGATIVE_CACHE_TTL_SECS: i64 = 24 * 3_600;

/// Sanitized, cached lyrics payload returned by a `metadata_provider` plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CachedPluginLyrics {
    pub found: bool,
    #[serde(default)]
    pub unsupported: bool,
    #[serde(default)]
    pub synced_lyrics: Option<String>,
    #[serde(default)]
    pub plain_lyrics: Option<String>,
    #[serde(default)]
    pub attribution: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
}

/// Sanitized, cached artist/album editorial payload returned by a `metadata_provider` plugin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CachedPluginEditorial {
    pub found: bool,
    #[serde(default)]
    pub bio: Option<String>,
    #[serde(default)]
    pub album_notes: Option<String>,
    #[serde(default)]
    pub record_label: Option<String>,
    #[serde(default)]
    pub catalog_number: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub similar_artists: Vec<String>,
    #[serde(default)]
    pub sections: Vec<EditorialSection>,
    #[serde(default)]
    pub images: Vec<EditorialImage>,
}

/// Isolated SQLite database + media file store dedicated exclusively to `metadata_provider` plugins.
#[derive(Clone)]
pub struct PluginMetadataCache {
    pool: SqlitePool,
    root_dir: PathBuf,
    images_dir: PathBuf,
}

impl PluginMetadataCache {
    /// Open (or create) the isolated metadata cache database and image directory under `root_dir`.
    pub async fn open(root_dir: PathBuf) -> Result<Self> {
        let images_dir = root_dir.join("images");
        tokio::fs::create_dir_all(&images_dir).await?;
        let db_path = root_dir.join("metadata_cache.db");

        let opts = SqliteConnectOptions::new()
            .filename(&db_path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(5));

        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await
            .map_err(|e| {
                ResonanceError::Plugin(format!("failed opening plugin metadata cache DB: {e}"))
            })?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS plugin_metadata_entries (
                plugin_id    TEXT NOT NULL,
                entity_kind  TEXT NOT NULL,
                entity_key   TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                found        INTEGER NOT NULL DEFAULT 0,
                fetched_at   INTEGER NOT NULL,
                expires_at   INTEGER NOT NULL,
                PRIMARY KEY (plugin_id, entity_kind, entity_key)
            )
            "#,
        )
        .execute(&pool)
        .await
        .map_err(|e| ResonanceError::Plugin(format!("metadata cache schema error: {e}")))?;

        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_pme_plugin_fetched
            ON plugin_metadata_entries(plugin_id, fetched_at)
            "#,
        )
        .execute(&pool)
        .await
        .map_err(|e| ResonanceError::Plugin(format!("metadata cache index error: {e}")))?;

        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS plugin_media_assets (
                media_id         TEXT PRIMARY KEY,
                plugin_id        TEXT NOT NULL,
                mime_type        TEXT NOT NULL,
                file_path        TEXT NOT NULL,
                byte_size        INTEGER NOT NULL,
                width            INTEGER NOT NULL,
                height           INTEGER NOT NULL,
                created_at       INTEGER NOT NULL,
                last_accessed_at INTEGER NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await
        .map_err(|e| ResonanceError::Plugin(format!("plugin media cache schema error: {e}")))?;

        sqlx::query(
            r#"
            CREATE INDEX IF NOT EXISTS idx_pma_plugin_accessed
            ON plugin_media_assets(plugin_id, last_accessed_at)
            "#,
        )
        .execute(&pool)
        .await
        .map_err(|e| ResonanceError::Plugin(format!("plugin media cache index error: {e}")))?;

        Ok(Self {
            pool,
            root_dir,
            images_dir,
        })
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    pub fn images_dir(&self) -> &Path {
        &self.images_dir
    }

    /// Look up a fresh (unexpired) cached entry for `(plugin_id, entity_kind, entity_key)`.
    pub async fn get_entry<T: for<'de> Deserialize<'de>>(
        &self,
        plugin_id: &str,
        entity_kind: &str,
        entity_key: &str,
    ) -> Option<T> {
        let now = Utc::now().timestamp();
        let row = sqlx::query(
            "SELECT payload_json FROM plugin_metadata_entries
             WHERE plugin_id = ? AND entity_kind = ? AND entity_key = ? AND expires_at > ?",
        )
        .bind(plugin_id)
        .bind(entity_kind)
        .bind(entity_key)
        .bind(now)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten()?;

        let raw: String = row.try_get("payload_json").ok()?;
        serde_json::from_str(&raw).ok()
    }

    /// Batch-lookup cached artist photo `media_id`s across enabled metadata provider plugins.
    /// Respects `plugin_ids` priority order when multiple providers have cached photos.
    pub async fn get_cached_artist_photo_media_ids(
        &self,
        plugin_ids: &[String],
        artist_ids: &[String],
    ) -> std::collections::HashMap<String, String> {
        let mut out = std::collections::HashMap::new();
        if plugin_ids.is_empty() || artist_ids.is_empty() {
            return out;
        }
        let now = Utc::now().timestamp();
        let pid_placeholders = vec!["?"; plugin_ids.len()].join(", ");

        for chunk in artist_ids.chunks(200) {
            let aid_placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT plugin_id, entity_key, payload_json
                 FROM plugin_metadata_entries
                 WHERE entity_kind = 'artist'
                   AND found = 1
                   AND expires_at > ?
                   AND plugin_id IN ({pid_placeholders})
                   AND entity_key IN ({aid_placeholders})"
            );
            let mut q = sqlx::query(&sql).bind(now);
            for pid in plugin_ids {
                q = q.bind(pid);
            }
            for aid in chunk {
                q = q.bind(aid);
            }
            let Ok(rows) = q.fetch_all(&self.pool).await else {
                continue;
            };

            let mut best_rank: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for row in rows {
                let Ok(pid) = row.try_get::<String, _>("plugin_id") else {
                    continue;
                };
                let Ok(aid) = row.try_get::<String, _>("entity_key") else {
                    continue;
                };
                let rank = plugin_ids
                    .iter()
                    .position(|p| p == &pid)
                    .unwrap_or(usize::MAX);
                if best_rank.get(&aid).is_some_and(|&prev| prev <= rank) {
                    continue;
                }
                let Ok(raw) = row.try_get::<String, _>("payload_json") else {
                    continue;
                };
                let Ok(ed) = serde_json::from_str::<CachedPluginEditorial>(&raw) else {
                    continue;
                };
                if let Some(img) = ed.images.first()
                    && !img.media_id.is_empty()
                {
                    best_rank.insert(aid.clone(), rank);
                    out.insert(aid, img.media_id.clone());
                }
            }
        }

        out
    }

    /// Store a sanitized entry with default positive/negative TTL and enforce the per-plugin cap.
    pub async fn put_entry<T: Serialize>(
        &self,
        plugin_id: &str,
        entity_kind: &str,
        entity_key: &str,
        found: bool,
        payload: &T,
    ) -> Result<()> {
        let ttl = if found {
            POSITIVE_CACHE_TTL_SECS
        } else {
            NEGATIVE_CACHE_TTL_SECS
        };
        self.put_entry_with_ttl(plugin_id, entity_kind, entity_key, found, ttl, payload)
            .await
    }

    /// Store a sanitized entry with an explicit TTL (in seconds) and enforce the per-plugin cap.
    pub async fn put_entry_with_ttl<T: Serialize>(
        &self,
        plugin_id: &str,
        entity_kind: &str,
        entity_key: &str,
        found: bool,
        ttl_secs: i64,
        payload: &T,
    ) -> Result<()> {
        let json = serde_json::to_string(payload)
            .map_err(|e| ResonanceError::Plugin(format!("failed serializing metadata cache: {e}")))?;
        let now = Utc::now().timestamp();
        let expires_at = now.saturating_add(ttl_secs.max(60));

        sqlx::query(
            r#"
            INSERT INTO plugin_metadata_entries
                (plugin_id, entity_kind, entity_key, payload_json, found, fetched_at, expires_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(plugin_id, entity_kind, entity_key) DO UPDATE SET
                payload_json = excluded.payload_json,
                found        = excluded.found,
                fetched_at   = excluded.fetched_at,
                expires_at   = excluded.expires_at
            "#,
        )
        .bind(plugin_id)
        .bind(entity_kind)
        .bind(entity_key)
        .bind(&json)
        .bind(if found { 1i64 } else { 0i64 })
        .bind(now)
        .bind(expires_at)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Plugin(format!("failed writing metadata cache entry: {e}")))?;

        let _ = self.enforce_entry_quota(plugin_id).await;
        Ok(())
    }

    async fn enforce_entry_quota(&self, plugin_id: &str) -> Result<()> {
        let now = Utc::now().timestamp();
        let _ = sqlx::query("DELETE FROM plugin_metadata_entries WHERE expires_at <= ?")
            .bind(now)
            .execute(&self.pool)
            .await;

        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM plugin_metadata_entries WHERE plugin_id = ?",
        )
        .bind(plugin_id)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);

        if count > MAX_ENTRIES_PER_PLUGIN {
            let excess = count - MAX_ENTRIES_PER_PLUGIN;
            let _ = sqlx::query(
                r#"
                DELETE FROM plugin_metadata_entries
                WHERE rowid IN (
                    SELECT rowid FROM plugin_metadata_entries
                    WHERE plugin_id = ?
                    ORDER BY fetched_at ASC
                    LIMIT ?
                )
                "#,
            )
            .bind(plugin_id)
            .bind(excess)
            .execute(&self.pool)
            .await;
        }
        Ok(())
    }

    /// Store already re-encoded, sanitized raster image bytes under the plugin's isolated media directory.
    pub async fn store_sanitized_media(
        &self,
        plugin_id: &str,
        mime: &'static str,
        reencoded_bytes: &[u8],
        width: u32,
        height: u32,
    ) -> Result<String> {
        let ext = match mime {
            "image/jpeg" => "jpg",
            "image/png" => "png",
            other => {
                return Err(ResonanceError::Plugin(format!(
                    "unsupported sanitized media MIME '{other}'"
                )));
            }
        };

        let mut hasher = blake3::Hasher::new();
        hasher.update(plugin_id.as_bytes());
        hasher.update(&[0]);
        hasher.update(reencoded_bytes);
        let media_id = hasher.finalize().to_hex()[..24].to_string();

        let plugin_dir_name = sanitize_plugin_dir_name(plugin_id);
        let plugin_media_dir = self.images_dir.join(&plugin_dir_name);
        tokio::fs::create_dir_all(&plugin_media_dir).await?;
        let file_path = plugin_media_dir.join(format!("{media_id}.{ext}"));

        if !file_path.exists() {
            static TMP_FILE_SEQ: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(1);
            let seq = TMP_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let tmp_path = plugin_media_dir
                .join(format!(".{media_id}.{}.{seq}.tmp", std::process::id()));
            tokio::fs::write(&tmp_path, reencoded_bytes).await?;
            if let Err(e) = tokio::fs::rename(&tmp_path, &file_path).await {
                let _ = tokio::fs::remove_file(&tmp_path).await;
                return Err(e.into());
            }
        }

        let now = Utc::now().timestamp();
        let file_path_str = file_path.to_string_lossy().to_string();
        sqlx::query(
            r#"
            INSERT INTO plugin_media_assets
                (media_id, plugin_id, mime_type, file_path, byte_size, width, height, created_at, last_accessed_at)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(media_id) DO UPDATE SET
                last_accessed_at = excluded.last_accessed_at
            "#,
        )
        .bind(&media_id)
        .bind(plugin_id)
        .bind(mime)
        .bind(&file_path_str)
        .bind(reencoded_bytes.len() as i64)
        .bind(width as i64)
        .bind(height as i64)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| ResonanceError::Plugin(format!("failed indexing plugin media asset: {e}")))?;

        let _ = self.enforce_media_quotas(plugin_id).await;
        Ok(media_id)
    }

    /// Read a cached, sanitized raster media asset by `media_id`.
    pub async fn get_media(&self, media_id: &str) -> Result<Option<(String, Vec<u8>)>> {
        if !is_valid_media_id(media_id) {
            return Ok(None);
        }
        let row = sqlx::query(
            "SELECT mime_type, file_path FROM plugin_media_assets WHERE media_id = ?",
        )
        .bind(media_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| ResonanceError::Plugin(format!("plugin media lookup failed: {e}")))?;

        let Some(row) = row else {
            return Ok(None);
        };
        let mime: String = row.try_get("mime_type").unwrap_or_else(|_| "image/jpeg".into());
        let file_path_str: String = row.try_get("file_path").unwrap_or_default();
        let file_path = PathBuf::from(&file_path_str);

        // Only serve files strictly beneath our isolated images directory.
        let Ok(canon_root) = tokio::fs::canonicalize(&self.images_dir).await else {
            return Ok(None);
        };
        let Ok(canon_file) = tokio::fs::canonicalize(&file_path).await else {
            return Ok(None);
        };
        if !canon_file.starts_with(&canon_root) {
            warn!(media_id, "blocked plugin media path outside isolated cache directory");
            return Ok(None);
        }

        let bytes = match tokio::fs::read(&canon_file).await {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        let now = Utc::now().timestamp();
        let _ = sqlx::query("UPDATE plugin_media_assets SET last_accessed_at = ? WHERE media_id = ?")
            .bind(now)
            .bind(media_id)
            .execute(&self.pool)
            .await;

        Ok(Some((mime, bytes)))
    }

    async fn enforce_media_quotas(&self, plugin_id: &str) -> Result<()> {
        let plugin_bytes: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(byte_size), 0) FROM plugin_media_assets WHERE plugin_id = ?",
        )
        .bind(plugin_id)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);

        if plugin_bytes > MAX_MEDIA_BYTES_PER_PLUGIN {
            let mut excess = plugin_bytes - MAX_MEDIA_BYTES_PER_PLUGIN;
            let victims = sqlx::query(
                "SELECT media_id, file_path, byte_size FROM plugin_media_assets
                 WHERE plugin_id = ? ORDER BY last_accessed_at ASC LIMIT 64",
            )
            .bind(plugin_id)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();

            for row in victims {
                if excess <= 0 {
                    break;
                }
                let mid: String = row.try_get("media_id").unwrap_or_default();
                let path: String = row.try_get("file_path").unwrap_or_default();
                let sz: i64 = row.try_get("byte_size").unwrap_or(0);
                let _ = sqlx::query("DELETE FROM plugin_media_assets WHERE media_id = ?")
                    .bind(&mid)
                    .execute(&self.pool)
                    .await;
                self.remove_media_file_if_inside(&path).await;
                excess -= sz.max(1);
            }
        }

        let total_bytes: i64 =
            sqlx::query_scalar("SELECT COALESCE(SUM(byte_size), 0) FROM plugin_media_assets")
                .fetch_one(&self.pool)
                .await
                .unwrap_or(0);

        if total_bytes > MAX_MEDIA_BYTES_TOTAL {
            let mut excess = total_bytes - MAX_MEDIA_BYTES_TOTAL;
            let victims = sqlx::query(
                "SELECT media_id, file_path, byte_size FROM plugin_media_assets
                 ORDER BY last_accessed_at ASC LIMIT 128",
            )
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();

            for row in victims {
                if excess <= 0 {
                    break;
                }
                let mid: String = row.try_get("media_id").unwrap_or_default();
                let path: String = row.try_get("file_path").unwrap_or_default();
                let sz: i64 = row.try_get("byte_size").unwrap_or(0);
                let _ = sqlx::query("DELETE FROM plugin_media_assets WHERE media_id = ?")
                    .bind(&mid)
                    .execute(&self.pool)
                    .await;
                self.remove_media_file_if_inside(&path).await;
                excess -= sz.max(1);
            }
        }
        Ok(())
    }

    async fn remove_media_file_if_inside(&self, raw_path: &str) {
        if raw_path.is_empty() {
            return;
        }
        if let (Ok(canon_root), Ok(canon_file)) = (
            tokio::fs::canonicalize(&self.images_dir).await,
            tokio::fs::canonicalize(raw_path).await,
        ) && canon_file.starts_with(&canon_root)
        {
            let _ = tokio::fs::remove_file(&canon_file).await;
        }
    }

    /// Delete every cached metadata entry and cached image belonging to `plugin_id`.
    pub async fn purge_plugin(&self, plugin_id: &str) -> Result<()> {
        let paths = sqlx::query("SELECT file_path FROM plugin_media_assets WHERE plugin_id = ?")
            .bind(plugin_id)
            .fetch_all(&self.pool)
            .await
            .unwrap_or_default();

        let _ = sqlx::query("DELETE FROM plugin_metadata_entries WHERE plugin_id = ?")
            .bind(plugin_id)
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("DELETE FROM plugin_media_assets WHERE plugin_id = ?")
            .bind(plugin_id)
            .execute(&self.pool)
            .await;

        for row in paths {
            if let Ok(path) = row.try_get::<String, _>("file_path") {
                self.remove_media_file_if_inside(&path).await;
            }
        }

        let plugin_dir = self.images_dir.join(sanitize_plugin_dir_name(plugin_id));
        if plugin_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&plugin_dir).await;
        }
        Ok(())
    }

    /// Clear every entry and image across all plugins (used on factory reset).
    pub async fn clear_all(&self) -> Result<()> {
        let _ = sqlx::query("DELETE FROM plugin_metadata_entries")
            .execute(&self.pool)
            .await;
        let _ = sqlx::query("DELETE FROM plugin_media_assets")
            .execute(&self.pool)
            .await;
        if self.images_dir.exists() {
            let _ = tokio::fs::remove_dir_all(&self.images_dir).await;
            let _ = tokio::fs::create_dir_all(&self.images_dir).await;
        }
        Ok(())
    }
}

/// Strictly validate a plugin media ID (`16..=64` lowercase hex characters).
pub fn is_valid_media_id(id: &str) -> bool {
    (16..=64).contains(&id.len()) && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sanitize_plugin_dir_name(plugin_id: &str) -> String {
    let cleaned: String = plugin_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.contains("..") {
        blake3::hash(plugin_id.as_bytes()).to_hex()[..16].to_string()
    } else {
        cleaned
    }
}

/// Strip HTML tags, control characters, and excessive whitespace from untrusted plugin text.
pub fn sanitize_plain_text(raw: &str, max_chars: usize) -> String {
    let mut no_tags = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                no_tags.push(' ');
            }
            _ if in_tag => {}
            '\r' => {}
            '\n' | '\t' => no_tags.push(ch),
            c if c.is_control() => {}
            c => no_tags.push(c),
        }
    }

    let decoded = no_tags
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");

    let mut normalized = String::with_capacity(decoded.len().min(max_chars));
    let mut consecutive_newlines = 0usize;
    for line in decoded.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !normalized.is_empty() && consecutive_newlines < 1 {
                normalized.push('\n');
                consecutive_newlines += 1;
            }
            continue;
        }
        if !normalized.is_empty() {
            normalized.push('\n');
        }
        consecutive_newlines = 0;
        let mut prev_space = false;
        for ch in trimmed.chars() {
            if ch.is_whitespace() {
                if !prev_space {
                    normalized.push(' ');
                    prev_space = true;
                }
            } else {
                normalized.push(ch);
                prev_space = false;
            }
        }
    }

    let trimmed = normalized.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        while out.ends_with(char::is_whitespace) {
            out.pop();
        }
        out.push('…');
        out
    }
}

/// Sanitize plugin lyrics text while preserving LRC timestamps and line breaks.
pub fn sanitize_lyrics_text(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(MAX_LYRICS_BYTES));
    for ch in raw.chars() {
        match ch {
            '\r' => {}
            '\n' | '\t' => out.push(ch),
            c if c.is_control() => {}
            c => out.push(c),
        }
        if out.len() >= MAX_LYRICS_BYTES {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Validate an optional attribution URL (`http://` or `https://` only, no credentials).
pub fn sanitize_external_url(raw: Option<&str>) -> Option<String> {
    let s = raw?.trim();
    if s.is_empty() || s.len() > MAX_URL_CHARS {
        return None;
    }
    let parsed = Url::parse(s).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "169.254.169.254" || host == "metadata.google.internal" {
        return None;
    }
    Some(parsed.to_string())
}

/// Decode, validate dimensions, strip all EXIF/embedded metadata, optionally downscale,
/// and freshly re-encode an untrusted raster image payload into clean JPEG or PNG bytes.
///
/// Rejects SVGs, HTML/XML payloads, unknown formats, and images exceeding `4096×4096` / `16 MP`.
pub fn sanitize_and_reencode_raster_image(
    raw_bytes: &[u8],
) -> Result<(Vec<u8>, &'static str, u32, u32)> {
    if raw_bytes.is_empty() || raw_bytes.len() > MAX_PLUGIN_MEDIA_DOWNLOAD_BYTES {
        return Err(ResonanceError::Plugin(
            "image payload empty or exceeds size limit".into(),
        ));
    }

    // Explicitly block SVG / XML / HTML text payloads before handing bytes to any image decoder.
    let prefix_len = raw_bytes.len().min(512);
    let prefix = String::from_utf8_lossy(&raw_bytes[..prefix_len])
        .trim_start()
        .to_ascii_lowercase();
    if prefix.starts_with("<svg")
        || prefix.starts_with("<?xml")
        || prefix.starts_with("<!doctype")
        || prefix.starts_with("<html")
    {
        return Err(ResonanceError::Plugin(
            "rejected non-raster SVG/XML/HTML payload".into(),
        ));
    }

    let reader = ImageReader::new(Cursor::new(raw_bytes))
        .with_guessed_format()
        .map_err(|e| ResonanceError::Plugin(format!("could not sniff image format: {e}")))?;

    let format = reader
        .format()
        .ok_or_else(|| ResonanceError::Plugin("unrecognized raster image format".into()))?;
    if !matches!(
        format,
        ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP | ImageFormat::Gif
    ) {
        return Err(ResonanceError::Plugin(format!(
            "unsupported plugin media image format: {format:?}"
        )));
    }

    let (w, h) = reader
        .into_dimensions()
        .map_err(|e| ResonanceError::Plugin(format!("invalid image header dimensions: {e}")))?;
    if w == 0
        || h == 0
        || w > MAX_IMAGE_DIMENSION
        || h > MAX_IMAGE_DIMENSION
        || (w as u64).saturating_mul(h as u64) > MAX_IMAGE_PIXELS
    {
        return Err(ResonanceError::Plugin(format!(
            "rejected image with dimensions {w}x{h} (limit {MAX_IMAGE_DIMENSION}x{MAX_IMAGE_DIMENSION})"
        )));
    }

    let decoded = ImageReader::with_format(Cursor::new(raw_bytes), format)
        .decode()
        .map_err(|e| ResonanceError::Plugin(format!("image decode failed: {e}")))?;

    let resized: DynamicImage = if w > MAX_REENCODED_EDGE || h > MAX_REENCODED_EDGE {
        decoded.thumbnail(MAX_REENCODED_EDGE, MAX_REENCODED_EDGE)
    } else {
        decoded
    };
    let (out_w, out_h) = resized.dimensions();

    let has_transparency = match resized {
        DynamicImage::ImageRgba8(_)
        | DynamicImage::ImageRgba16(_)
        | DynamicImage::ImageRgba32F(_)
        | DynamicImage::ImageLumaA8(_)
        | DynamicImage::ImageLumaA16(_) => resized.to_rgba8().pixels().any(|p| p.0[3] < 255),
        _ => false,
    };

    let mut out = Vec::new();
    if has_transparency {
        let rgba = resized.to_rgba8();
        let encoder = PngEncoder::new(&mut out);
        encoder
            .write_image(&rgba, out_w, out_h, ColorType::Rgba8.into())
            .map_err(|e| ResonanceError::Plugin(format!("PNG re-encode failed: {e}")))?;
        Ok((out, "image/png", out_w, out_h))
    } else {
        let rgb = resized.to_rgb8();
        let mut encoder = JpegEncoder::new_with_quality(&mut out, 85);
        encoder
            .encode(&rgb, out_w, out_h, ColorType::Rgb8.into())
            .map_err(|e| ResonanceError::Plugin(format!("JPEG re-encode failed: {e}")))?;
        Ok((out, "image/jpeg", out_w, out_h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};

    #[test]
    fn sanitize_plain_text_strips_html_tags_and_control_chars() {
        let dirty = "<h1>Band</h1><script>alert(1)</script>Formed in\x00 <b>1999</b> &amp; active.";
        let clean = sanitize_plain_text(dirty, 200);
        assert!(!clean.contains('<'));
        assert!(!clean.contains('>'));
        assert!(!clean.contains('\x00'));
        assert!(clean.contains("Band"));
        assert!(clean.contains("1999 & active."));
    }

    #[test]
    fn sanitize_external_url_rejects_dangerous_schemes_and_credentials() {
        assert_eq!(
            sanitize_external_url(Some("https://en.wikipedia.org/wiki/Miles_Davis")),
            Some("https://en.wikipedia.org/wiki/Miles_Davis".into())
        );
        assert_eq!(sanitize_external_url(Some("javascript:alert(1)")), None);
        assert_eq!(sanitize_external_url(Some("data:text/html,hi")), None);
        assert_eq!(sanitize_external_url(Some("file:///etc/passwd")), None);
        assert_eq!(
            sanitize_external_url(Some("https://user:pass@example.com/a")),
            None
        );
        assert_eq!(
            sanitize_external_url(Some("http://169.254.169.254/latest/meta-data")),
            None
        );
    }

    #[test]
    fn image_sanitizer_rejects_svg_and_reencodes_valid_png_stripping_trailing_payload() {
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>";
        assert!(sanitize_and_reencode_raster_image(svg).is_err());

        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(32, 24, Rgba([40, 120, 220, 255]));
        let mut png_with_polyglot = Vec::new();
        PngEncoder::new(&mut png_with_polyglot)
            .write_image(&img, 32, 24, ColorType::Rgba8.into())
            .unwrap();
        png_with_polyglot.extend_from_slice(b"<script>evil_polyglot_payload()</script>");

        let (reencoded, mime, w, h) =
            sanitize_and_reencode_raster_image(&png_with_polyglot).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!((w, h), (32, 24));
        assert!(!reencoded.windows(8).any(|w| w == b"polyglot"));
    }

    #[tokio::test]
    async fn isolated_metadata_cache_stores_and_purges_per_plugin_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = PluginMetadataCache::open(tmp.path().join("meta_cache"))
            .await
            .unwrap();

        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(16, 16, Rgba([10, 200, 100, 128]));
        let mut raw_png = Vec::new();
        PngEncoder::new(&mut raw_png)
            .write_image(&img, 16, 16, ColorType::Rgba8.into())
            .unwrap();
        let (clean, mime, w, h) = sanitize_and_reencode_raster_image(&raw_png).unwrap();
        assert_eq!(mime, "image/png");

        let mid = cache
            .store_sanitized_media("org.example.wiki", mime, &clean, w, h)
            .await
            .unwrap();
        assert!(is_valid_media_id(&mid));
        assert!(cache.get_media(&mid).await.unwrap().is_some());
        assert!(cache.get_media("../etc/passwd").await.unwrap().is_none());

        cache
            .put_entry(
                "org.example.wiki",
                "lyrics",
                "trk-1",
                true,
                &CachedPluginLyrics {
                    found: true,
                    synced_lyrics: Some("[00:01.00]Hello".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let hit: Option<CachedPluginLyrics> = cache
            .get_entry("org.example.wiki", "lyrics", "trk-1")
            .await;
        assert!(hit.unwrap().found);

        cache.purge_plugin("org.example.wiki").await.unwrap();
        assert!(cache.get_media(&mid).await.unwrap().is_none());
        let after: Option<CachedPluginLyrics> = cache
            .get_entry("org.example.wiki", "lyrics", "trk-1")
            .await;
        assert!(after.is_none());
    }

    #[tokio::test]
    async fn test_get_cached_artist_photo_media_ids_respects_priority() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = PluginMetadataCache::open(tmp.path().join("meta_cache"))
            .await
            .unwrap();

        let make_ed = |pid: &str, mid: &str| CachedPluginEditorial {
            found: true,
            images: vec![resonance_core::EditorialImage {
                provider_id: pid.into(),
                provider_name: pid.into(),
                media_id: mid.into(),
                caption: None,
                attribution: None,
                license: None,
                source_url: None,
                width: 400,
                height: 400,
            }],
            ..Default::default()
        };

        cache
            .put_entry("p.first", "artist", "ar-1", true, &make_ed("p.first", "m-first"))
            .await
            .unwrap();
        cache
            .put_entry("p.second", "artist", "ar-1", true, &make_ed("p.second", "m-second"))
            .await
            .unwrap();
        cache
            .put_entry("p.second", "artist", "ar-2", true, &make_ed("p.second", "m-ar2"))
            .await
            .unwrap();
        cache
            .put_entry("p.first", "artist", "ar-miss", false, &CachedPluginEditorial::default())
            .await
            .unwrap();

        let ids = vec!["ar-1".into(), "ar-2".into(), "ar-miss".into()];
        let map = cache
            .get_cached_artist_photo_media_ids(&["p.first".into(), "p.second".into()], &ids)
            .await;
        assert_eq!(map.get("ar-1").map(String::as_str), Some("m-first"));
        assert_eq!(map.get("ar-2").map(String::as_str), Some("m-ar2"));
        assert!(!map.contains_key("ar-miss"));

        // Reversing enabled plugin priority changes the winner for ar-1
        let rev = cache
            .get_cached_artist_photo_media_ids(&["p.second".into(), "p.first".into()], &ids)
            .await;
        assert_eq!(rev.get("ar-1").map(String::as_str), Some("m-second"));

        // Disabling p.first excludes its entries
        let only_second = cache
            .get_cached_artist_photo_media_ids(&["p.second".into()], &ids)
            .await;
        assert_eq!(only_second.get("ar-1").map(String::as_str), Some("m-second"));
    }

    #[tokio::test]
    async fn test_concurrent_same_media_id_store_has_no_tmp_rename_race() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = PluginMetadataCache::open(tmp.path().join("concurrent_cache"))
            .await
            .unwrap();
        let img = image::RgbImage::from_pixel(4, 4, image::Rgb([10, 20, 30]));
        let mut png_bytes = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .unwrap();
        let bytes = std::sync::Arc::new(png_bytes);

        let mut join_set = tokio::task::JoinSet::new();
        for _ in 0..16 {
            let c = cache.clone();
            let b = std::sync::Arc::clone(&bytes);
            join_set.spawn(async move {
                c.store_sanitized_media("org.example.concurrent", "image/png", &b, 4, 4)
                    .await
            });
        }
        let mut ids = std::collections::HashSet::new();
        while let Some(res) = join_set.join_next().await {
            let media_id = res.unwrap().expect("concurrent store must not fail");
            ids.insert(media_id);
        }
        assert_eq!(ids.len(), 1);
        let id = ids.into_iter().next().unwrap();
        let (mime, stored) = cache.get_media(&id).await.unwrap().unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(stored, *bytes);
    }
}

