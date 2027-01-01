//! Lossless music library scanner, metadata/artwork extractor, live folder watcher,
//! and NAS (SMB/CIFS + NFS) mount manager.
//!
//! Supports FLAC, ALAC (M4A), WAV, AIFF, WavPack, DSD (DSF/DFF), MP3, AAC, Ogg Vorbis, and Opus.
//! Extracts embedded tags & cover art via `lofty`, with folder artwork fallback (`cover.jpg`,
//! `folder.jpg`, `front.png`, etc.) and `symphonia` technical stream verification so exact
//! native sample rate and bit depth are always known for guaranteed bit-perfect playback.

pub mod audio_features;
pub mod discover;
pub mod enrichment;
pub mod media_info;
pub mod nas;
pub mod playlists;

pub use audio_features::{
    AudioFeatureAnalyzer, RawAudioFeatures, analyze_mono_samples, extract_audio_features_from_file,
};
pub use discover::DiscoverEngine;
pub use enrichment::{MetadataEnricher, is_richer_date, is_richer_lyrics, is_richer_text};
pub use media_info::{
    extract_local_track_lyrics, extract_local_track_lyrics_and_notes, extract_local_track_notes,
    extract_palette_from_image_bytes,
};
pub use nas::{
    MockMountDriver, MockNasExport, MountCommandPlan, MountDriver, NasManager, SystemMountDriver,
};
pub use playlists::{
    ParsedM3u, ParsedM3uEntry, export_playlist_m3u8, import_m3u_playlist, parse_m3u,
    playlist_filename_slug,
};

use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::PictureType;
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use resonance_core::{AudioCodec, ResonanceError, Result, ScanReport, ServerEvent};
use resonance_db::{Database, UpsertTrackInput};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Instant, UNIX_EPOCH};
use symphonia::core::codecs::CODEC_TYPE_ALAC;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use tokio::sync::{RwLock, broadcast};
use tracing::{debug, info, warn};
use walkdir::WalkDir;

const COVER_STEM_PRIORITIES: &[&str] = &[
    "cover",
    "folder",
    "front",
    "album",
    "artwork",
    "albumart",
    "art",
    "jacket",
];

const SUPPORTED_IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "avif", "gif", "bmp"];

static ARTWORK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn is_blocked_provider_ip(ip: std::net::IpAddr) -> bool {
    let ip = match ip {
        std::net::IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(std::net::IpAddr::V4)
            .unwrap_or(std::net::IpAddr::V6(v6)),
        other => other,
    };
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.octets() == [100, 100, 100, 200]
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.segments() == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254]
        }
    }
}

pub(crate) fn validate_provider_base_url(raw: &str, field_name: &str) -> Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = url::Url::parse(trimmed).map_err(|e| {
        ResonanceError::InvalidArgument(format!("Invalid {field_name} URL: {e}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ResonanceError::InvalidArgument(format!(
            "{field_name} must use http:// or https://"
        )));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ResonanceError::InvalidArgument(format!(
            "{field_name} must not contain embedded credentials"
        )));
    }
    let host = parsed.host().ok_or_else(|| {
        ResonanceError::InvalidArgument(format!("{field_name} is missing a host"))
    })?;
    match host {
        url::Host::Ipv4(v4) => {
            if is_blocked_provider_ip(std::net::IpAddr::V4(v4)) {
                return Err(ResonanceError::InvalidArgument(format!(
                    "{field_name} points to a blocked metadata or link-local address"
                )));
            }
        }
        url::Host::Ipv6(v6) => {
            if is_blocked_provider_ip(std::net::IpAddr::V6(v6)) {
                return Err(ResonanceError::InvalidArgument(format!(
                    "{field_name} points to a blocked metadata or link-local address"
                )));
            }
        }
        url::Host::Domain(domain) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower == "metadata.google.internal"
                || lower == "metadata.goog"
                || lower.ends_with(".metadata.google.internal")
            {
                return Err(ResonanceError::InvalidArgument(format!(
                    "{field_name} points to a blocked metadata host"
                )));
            }
        }
    }
    Ok(trimmed.to_string())
}

pub(crate) fn provider_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many redirects");
        }
        let next = attempt.url();
        if !matches!(next.scheme(), "http" | "https") {
            return attempt.error("redirect to unsupported scheme");
        }
        let prev_host = attempt.previous().last().and_then(|u| u.host_str());
        let next_host = next.host_str();
        if prev_host != next_host {
            return attempt.error("cross-host redirect rejected");
        }
        match next.host() {
            Some(url::Host::Ipv4(v4))
                if is_blocked_provider_ip(std::net::IpAddr::V4(v4)) =>
            {
                attempt.error("redirect to blocked address rejected")
            }
            Some(url::Host::Ipv6(v6))
                if is_blocked_provider_ip(std::net::IpAddr::V6(v6)) =>
            {
                attempt.error("redirect to blocked address rejected")
            }
            _ => attempt.follow(),
        }
    })
}

pub(crate) const MAX_PROVIDER_JSON_BYTES: usize = 8 * 1024 * 1024;

pub(crate) async fn read_json_bounded<T: serde::de::DeserializeOwned>(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> std::result::Result<T, String> {
    if let Some(len) = resp.content_length()
        && len > max_bytes as u64
    {
        return Err(format!(
            "provider response exceeded {max_bytes} byte safety limit"
        ));
    }
    let cap = resp
        .content_length()
        .map(|l| usize::try_from(l).unwrap_or(max_bytes).min(max_bytes))
        .unwrap_or(0)
        .min(128 * 1024);
    let mut buf = Vec::with_capacity(cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("response body read failed: {e}"))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "provider response exceeded {max_bytes} byte safety limit"
            ));
        }
        buf.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&buf).map_err(|e| format!("JSON decode failed: {e}"))
}

#[derive(Clone)]
pub struct LibraryScanner {
    db: Database,
    artwork_cache_dir: PathBuf,
    events: broadcast::Sender<ServerEvent>,
    enricher: Option<MetadataEnricher>,
    discover: Option<DiscoverEngine>,
    scan_status: Arc<RwLock<resonance_core::LibraryScanStatus>>,
    cancel_flag: Arc<AtomicBool>,
    scan_lock: Arc<tokio::sync::Mutex<()>>,
}

impl LibraryScanner {
    pub fn new(
        db: Database,
        artwork_cache_dir: PathBuf,
        events: broadcast::Sender<ServerEvent>,
    ) -> Self {
        Self {
            db,
            artwork_cache_dir,
            events,
            enricher: None,
            discover: None,
            scan_status: Arc::new(RwLock::new(resonance_core::LibraryScanStatus::default())),
            cancel_flag: Arc::new(AtomicBool::new(false)),
            scan_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Return the current live library/NAS scan progress snapshot.
    pub async fn scan_status(&self) -> resonance_core::LibraryScanStatus {
        self.scan_status.read().await.clone()
    }

    /// Mark a background library scan as starting immediately before spawning the scan task
    /// so status queries observe `scanning = true` without a startup race window.
    pub async fn mark_scan_queued(&self, target_label: String) {
        self.cancel_flag.store(false, Ordering::SeqCst);
        let mut st = self.scan_status.write().await;
        if !st.scanning {
            st.scanning = true;
            st.phase = "starting".to_string();
            st.target_label = Some(target_label);
            st.scanned_files = 0;
            st.added_tracks = 0;
            st.updated_tracks = 0;
            st.skipped_unchanged = 0;
            st.error_count = 0;
            st.current_path = None;
        }
    }

    /// Request cooperative cancellation of any active local or NAS library scan.
    pub async fn stop_scan(&self) -> resonance_core::LibraryScanStatus {
        self.cancel_flag.store(true, Ordering::SeqCst);
        let mut st = self.scan_status.write().await;
        if st.scanning {
            st.phase = "stopping".to_string();
        }
        st.clone()
    }

    /// Set a human-readable target label (e.g., NAS share name) before scanning starts.
    pub async fn set_target_label(&self, target_label: String) {
        let mut st = self.scan_status.write().await;
        st.target_label = Some(target_label);
    }

    /// Mark an active NAS share mount before scanning begins so clients see immediate progress.
    pub async fn set_mounting_status(&self, target_label: String) {
        self.cancel_flag.store(false, Ordering::SeqCst);
        let mut st = self.scan_status.write().await;
        st.scanning = true;
        st.phase = "mounting".to_string();
        st.target_label = Some(target_label);
        st.scanned_files = 0;
        st.added_tracks = 0;
        st.updated_tracks = 0;
        st.skipped_unchanged = 0;
        st.error_count = 0;
        st.current_path = None;
    }

    /// Clear a mounting status when mount failed or completed without triggering a scan.
    pub async fn clear_mounting_status(&self, failed: bool) {
        let mut st = self.scan_status.write().await;
        if st.phase == "mounting" {
            st.scanning = false;
            st.phase = if failed { "error" } else { "idle" }.to_string();
            st.current_path = None;
        }
    }

    /// Attach a server-side `MetadataEnricher` so newly imported tracks automatically
    /// pull missing lyrics (LRCLIB) and richer metadata (MusicBrainz) on import.
    pub fn with_enricher(mut self, enricher: MetadataEnricher) -> Self {
        self.enricher = Some(enricher);
        self
    }

    /// Attach a `DiscoverEngine` so newly imported local tracks run lightweight local
    /// acoustic feature extraction in the background when enabled.
    pub fn with_discover(mut self, discover: DiscoverEngine) -> Self {
        self.discover = Some(discover);
        self
    }

    pub fn artwork_cache_dir(&self) -> &Path {
        &self.artwork_cache_dir
    }

    /// Scan all configured music folders recursively, updating SQLite and pruning deleted files.
    pub async fn scan_folders(&self, folders: &[PathBuf]) -> Result<ScanReport> {
        self.scan_folders_with_options(folders, false, true).await
    }

    /// Scan folders with explicit control over full re-parsing (`full_rescan`) and missing-file
    /// pruning (`prune_missing`, disabled when scanning a single share or when canceled mid-way).
    pub async fn scan_folders_with_options(
        &self,
        folders: &[PathBuf],
        full_rescan: bool,
        prune_missing: bool,
    ) -> Result<ScanReport> {
        let _scan_guard = self.scan_lock.lock().await;
        let start = Instant::now();
        self.cancel_flag.store(false, Ordering::SeqCst);
        std::fs::create_dir_all(&self.artwork_cache_dir)?;

        let folder_strings: Vec<String> = folders
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();

        {
            let mut st = self.scan_status.write().await;
            let keep_label = (matches!(st.phase.as_str(), "mounting" | "starting") || !st.scanning)
                && st.target_label.is_some();
            st.scanning = true;
            st.phase = "scanning".to_string();
            if !keep_label {
                st.target_label = match folder_strings.as_slice() {
                    [] => None,
                    [single] => Some(single.clone()),
                    many => Some(format!("{} folders", many.len())),
                };
            }
            st.scanned_files = 0;
            st.added_tracks = 0;
            st.updated_tracks = 0;
            st.skipped_unchanged = 0;
            st.error_count = 0;
            st.current_path = None;
        }

        let _ = self.events.send(ServerEvent::LibraryScanStarted {
            folders: folder_strings.clone(),
        });

        let mut report = ScanReport::default();

        let mut seen_paths = HashSet::new();
        let mut imported_track_ids: Vec<String> = Vec::new();
        let mut cancelled = false;
        let folder_cover_cache: FolderCoverCache = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let mut verified_artwork_ids: HashSet<String> = HashSet::new();
        let mut artwork_backfill: Vec<(String, String)> = Vec::new();
        let artwork_paths = Arc::new(self.db.list_all_artwork_paths().await.unwrap_or_default());

        enum WalkedEntry {
            MetadataError {
                path_str: String,
                message: String,
            },
            SkippedUnchanged {
                path_str: String,
            },
            ArtworkBackfill {
                path_str: String,
                art_id: String,
                mime: String,
                art_path: String,
            },
            NeedsParse {
                path: PathBuf,
                path_str: String,
                size_bytes: u64,
                mtime: i64,
            },
        }

        'folders: for folder in folders {
            if self.cancel_flag.load(Ordering::Relaxed) {
                cancelled = true;
                break 'folders;
            }
            let folder_check = folder.clone();
            let folder_exists = tokio::task::spawn_blocking(move || folder_check.exists())
                .await
                .unwrap_or(false);
            if !folder_exists {
                let msg = format!("music folder does not exist: {}", folder.display());
                warn!("{msg}");
                report.record_error(msg);
                continue;
            }

            let folder_str = folder.to_string_lossy().to_string();
            let _ = self.db.add_music_folder(&folder_str).await;

            let scan_states = if !full_rescan {
                self.db
                    .list_file_scan_states_under_prefix(&folder_str)
                    .await
                    .unwrap_or_default()
            } else {
                HashMap::new()
            };

            let worker_limit = (std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                / 2)
                .clamp(2, 4);
            const BATCH_SIZE: usize = 64;
            let mut parse_tasks: tokio::task::JoinSet<(PathBuf, Result<ParsedAudioFile>)> =
                tokio::task::JoinSet::new();
            let mut pending_batch: Vec<UpsertTrackInput> = Vec::with_capacity(BATCH_SIZE);

            let (walk_tx, mut walk_rx) = tokio::sync::mpsc::channel::<WalkedEntry>(128);
            let walk_folder = folder.clone();
            let walk_cancel = Arc::clone(&self.cancel_flag);
            let walk_art_dir = self.artwork_cache_dir.clone();
            let walk_cover_cache = Arc::clone(&folder_cover_cache);
            let walk_art_paths = Arc::clone(&artwork_paths);

            let walker = tokio::task::spawn_blocking(move || {
                let mut verified_on_disk: HashSet<String> = HashSet::new();
                for entry in WalkDir::new(&walk_folder)
                    .follow_links(true)
                    .into_iter()
                    .flatten()
                {
                    if walk_cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    let path = entry.path();
                    if AudioCodec::from_extension(path) == AudioCodec::Unknown {
                        continue;
                    }
                    let path_str = path.to_string_lossy().to_string();

                    let metadata = match std::fs::metadata(path) {
                        Ok(m) => m,
                        Err(e) => {
                            if walk_tx
                                .blocking_send(WalkedEntry::MetadataError {
                                    path_str,
                                    message: format!("{}: metadata error: {e}", path.display()),
                                })
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }
                    };
                    let size_bytes = metadata.len();
                    let mtime = metadata
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);

                    if !full_rescan
                        && let Some((db_mtime, db_size, existing_art_id)) =
                            scan_states.get(&path_str)
                        && *db_mtime == mtime
                        && *db_size == size_bytes
                    {
                        match existing_art_id {
                            Some(art_id) => {
                                let art_ok = if verified_on_disk.contains(art_id) {
                                    true
                                } else if walk_art_paths
                                    .get(art_id)
                                    .is_some_and(|p| Path::new(p).is_file())
                                {
                                    verified_on_disk.insert(art_id.clone());
                                    true
                                } else {
                                    false
                                };
                                if art_ok {
                                    if walk_tx
                                        .blocking_send(WalkedEntry::SkippedUnchanged { path_str })
                                        .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                            }
                            None => {
                                if let Some(parent) = path.parent()
                                    && let Some((art_id, mime, art_path)) = find_folder_artwork(
                                        parent,
                                        &walk_art_dir,
                                        Some(&walk_cover_cache),
                                    )
                                {
                                    if walk_tx
                                        .blocking_send(WalkedEntry::ArtworkBackfill {
                                            path_str,
                                            art_id,
                                            mime,
                                            art_path,
                                        })
                                        .is_err()
                                    {
                                        break;
                                    }
                                    continue;
                                }
                                if walk_tx
                                    .blocking_send(WalkedEntry::SkippedUnchanged { path_str })
                                    .is_err()
                                {
                                    break;
                                }
                                continue;
                            }
                        }
                    }

                    if walk_tx
                        .blocking_send(WalkedEntry::NeedsParse {
                            path: path.to_path_buf(),
                            path_str,
                            size_bytes,
                            mtime,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            });

            while let Some(item) = walk_rx.recv().await {
                if self.cancel_flag.load(Ordering::Relaxed) {
                    cancelled = true;
                    parse_tasks.abort_all();
                    break;
                }

                let path_str = match &item {
                    WalkedEntry::MetadataError { path_str, .. }
                    | WalkedEntry::SkippedUnchanged { path_str }
                    | WalkedEntry::ArtworkBackfill { path_str, .. }
                    | WalkedEntry::NeedsParse { path_str, .. } => path_str.clone(),
                };
                seen_paths.insert(path_str.clone());
                report.scanned_files += 1;

                if report.scanned_files == 1 || report.scanned_files % 5 == 0 {
                    let mut st = self.scan_status.write().await;
                    st.scanned_files = report.scanned_files;
                    st.added_tracks = report.added_tracks;
                    st.updated_tracks = report.updated_tracks;
                    st.skipped_unchanged = report.skipped_unchanged;
                    st.error_count = report.total_errors();
                    st.current_path = Some(path_str.clone());
                }

                if report.scanned_files == 1 || report.scanned_files % 25 == 0 {
                    let _ = self.events.send(ServerEvent::LibraryScanProgress {
                        scanned_files: report.scanned_files,
                        current_path: path_str.clone(),
                    });
                }

                match item {
                    WalkedEntry::MetadataError { message, .. } => {
                        report.record_error(message);
                    }
                    WalkedEntry::SkippedUnchanged { .. } => {
                        report.skipped_unchanged += 1;
                    }
                    WalkedEntry::ArtworkBackfill {
                        path_str,
                        art_id,
                        mime,
                        art_path,
                    } => {
                        if !verified_artwork_ids.contains(&art_id) {
                            if let Err(e) =
                                self.db.upsert_artwork(&art_id, &mime, &art_path).await
                            {
                                report.record_error(format!(
                                    "{path_str}: artwork cache failed: {e}"
                                ));
                            } else {
                                verified_artwork_ids.insert(art_id.clone());
                            }
                        }
                        artwork_backfill.push((path_str, art_id));
                        if artwork_backfill.len() >= 256 {
                            let batch = std::mem::take(&mut artwork_backfill);
                            let _ = self.db.backfill_artwork_for_track_paths(&batch).await;
                        }
                        report.updated_tracks += 1;
                    }
                    WalkedEntry::NeedsParse {
                        path,
                        size_bytes,
                        mtime,
                        ..
                    } => {
                        let art_dir = self.artwork_cache_dir.clone();
                        let cover_cache = Arc::clone(&folder_cover_cache);
                        parse_tasks.spawn_blocking(move || {
                            let res = parse_audio_file_sync(
                                &path,
                                &art_dir,
                                size_bytes,
                                mtime,
                                Some(&cover_cache),
                            );
                            (path, res)
                        });

                        if parse_tasks.len() >= worker_limit
                            && let Some(joined) = parse_tasks.join_next().await
                        {
                            self.collect_parsed_scan_task(
                                joined,
                                &mut pending_batch,
                                &mut report,
                                &mut imported_track_ids,
                                &mut verified_artwork_ids,
                                BATCH_SIZE,
                            )
                            .await;
                        }
                    }
                }
            }
            drop(walk_rx);
            let _ = walker.await;

            if !cancelled {
                while let Some(joined) = parse_tasks.join_next().await {
                    if self.cancel_flag.load(Ordering::Relaxed) {
                        cancelled = true;
                        parse_tasks.abort_all();
                        break;
                    }
                    self.collect_parsed_scan_task(
                        joined,
                        &mut pending_batch,
                        &mut report,
                        &mut imported_track_ids,
                        &mut verified_artwork_ids,
                        BATCH_SIZE,
                    )
                    .await;
                }
            }
            if !pending_batch.is_empty() {
                self.flush_scan_batch(&mut pending_batch, &mut report, &mut imported_track_ids)
                    .await;
            }
            if !artwork_backfill.is_empty() {
                let batch = std::mem::take(&mut artwork_backfill);
                let _ = self.db.backfill_artwork_for_track_paths(&batch).await;
            }
            if cancelled {
                break 'folders;
            }
        }

        if !cancelled && prune_missing && !folders.is_empty() {
            {
                let mut st = self.scan_status.write().await;
                st.phase = "pruning".to_string();
                st.scanned_files = report.scanned_files;
                st.added_tracks = report.added_tracks;
                st.updated_tracks = report.updated_tracks;
                st.skipped_unchanged = report.skipped_unchanged;
                st.error_count = report.total_errors();
                st.current_path = None;
            }
            report.removed_tracks = self.db.prune_missing_files(&seen_paths).await?;
            if report.removed_tracks > 0 {
                let _ = self
                    .db
                    .prune_orphaned_artwork_files(&self.artwork_cache_dir)
                    .await;
            }
        }

        // Server-side on-import enrichment (LRCLIB lyrics + MusicBrainz metadata).
        // Stored strictly in SQLite by default; never touches files on disk unless opted-in.
        if !imported_track_ids.is_empty()
            && let Some(ref enricher) = self.enricher
        {
            let cfg = enricher.get_config().await;
            if cfg.enrich_on_import && (cfg.enable_lrclib_lyrics || cfg.enable_musicbrainz) {
                if imported_track_ids.len() <= 10 {
                    let _ = enricher.enrich_track_ids(&imported_track_ids, false).await;
                } else {
                    let enricher_bg = enricher.clone();
                    let ids_bg = imported_track_ids.clone();
                    tokio::spawn(async move {
                        if let Err(e) = enricher_bg.enrich_track_ids(&ids_bg, false).await {
                            warn!(error = %e, "background on-import metadata enrichment failed");
                        }
                    });
                }
            }
        }

        // Pure-Rust local acoustic feature extraction (BPM, brightness, warmth, dynamic range)
        // runs strictly locally in the background when enabled.
        if !imported_track_ids.is_empty()
            && let Some(ref discover) = self.discover
        {
            let dcfg = discover.get_config().await;
            if dcfg.enable_audio_analysis && dcfg.analyze_on_import {
                let discover_bg = discover.clone();
                let ids_bg = imported_track_ids;
                tokio::spawn(async move {
                    if let Err(e) = discover_bg
                        .trigger_audio_analysis(Some(&ids_bg), false)
                        .await
                    {
                        warn!(error = %e, "background local audio feature extraction failed");
                    }
                });
            }
        }

        report.duration_ms = start.elapsed().as_millis() as u64;

        {
            let mut st = self.scan_status.write().await;
            st.scanning = false;
            st.phase = if cancelled { "cancelled" } else { "completed" }.to_string();
            st.scanned_files = report.scanned_files;
            st.added_tracks = report.added_tracks;
            st.updated_tracks = report.updated_tracks;
            st.skipped_unchanged = report.skipped_unchanged;
            st.error_count = report.total_errors();
            st.current_path = None;
            st.last_report = Some(report.clone());
        }

        info!(
            scanned = report.scanned_files,
            added = report.added_tracks,
            updated = report.updated_tracks,
            removed = report.removed_tracks,
            skipped = report.skipped_unchanged,
            cancelled,
            duration_ms = report.duration_ms,
            "library scan finished"
        );

        let _ = self.events.send(ServerEvent::LibraryScanCompleted {
            report: report.clone(),
        });

        Ok(report)
    }

    async fn collect_parsed_scan_task(
        &self,
        joined: std::result::Result<(PathBuf, Result<ParsedAudioFile>), tokio::task::JoinError>,
        pending_batch: &mut Vec<UpsertTrackInput>,
        report: &mut ScanReport,
        imported_track_ids: &mut Vec<String>,
        verified_artwork_ids: &mut HashSet<String>,
        batch_size: usize,
    ) {
        match joined {
            Ok((path, Ok(parsed))) => {
                if let Some((art_id, mime, art_path)) = parsed.artwork_record
                    && !verified_artwork_ids.contains(&art_id)
                {
                    if let Err(e) = self.db.upsert_artwork(&art_id, &mime, &art_path).await {
                        report.record_error(format!(
                            "{}: artwork cache failed: {e}",
                            path.display()
                        ));
                    } else {
                        verified_artwork_ids.insert(art_id);
                    }
                }
                pending_batch.push(parsed.input);
                if pending_batch.len() >= batch_size {
                    self.flush_scan_batch(pending_batch, report, imported_track_ids)
                        .await;
                }
            }
            Ok((path, Err(e))) => {
                debug!(path = %path.display(), error = %e, "failed to parse audio file");
                report.record_error(format!("{}: {e}", path.display()));
            }
            Err(e) => {
                report.record_error(format!("scanner worker panicked: {e}"));
            }
        }
    }

    async fn flush_scan_batch(
        &self,
        pending_batch: &mut Vec<UpsertTrackInput>,
        report: &mut ScanReport,
        imported_track_ids: &mut Vec<String>,
    ) {
        let batch = std::mem::take(pending_batch);
        match self.db.upsert_tracks_batch(&batch).await {
            Ok(rows) => {
                for (track_id, inserted) in rows {
                    if inserted {
                        report.added_tracks += 1;
                    } else {
                        report.updated_tracks += 1;
                    }
                    imported_track_ids.push(track_id);
                }
            }
            Err(_) => {
                // Fall back per-track on batch error so one bad row cannot discard the batch.
                for input in &batch {
                    match self.db.upsert_track(input).await {
                        Ok((track_id, true)) => {
                            report.added_tracks += 1;
                            imported_track_ids.push(track_id);
                        }
                        Ok((track_id, false)) => {
                            report.updated_tracks += 1;
                            imported_track_ids.push(track_id);
                        }
                        Err(e) => report
                            .record_error(format!("{}: db upsert failed: {e}", input.file_path)),
                    }
                }
            }
        }
        let mut st = self.scan_status.write().await;
        st.scanned_files = report.scanned_files;
        st.added_tracks = report.added_tracks;
        st.updated_tracks = report.updated_tracks;
        st.skipped_unchanged = report.skipped_unchanged;
        st.error_count = report.total_errors();
    }

    /// Spawn a background filesystem watcher that triggers incremental rescans when local files
    /// change. Watches are registered on a blocking worker thread so startup never stalls on
    /// large directory trees.
    pub fn spawn_folder_watcher(
        &self,
        folders: Vec<PathBuf>,
        mounts_root: PathBuf,
    ) -> Result<FolderWatcher> {
        let scanner = self.clone();
        let notify = Arc::new(tokio::sync::Notify::new());
        let notify_cb = Arc::clone(&notify);

        let watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res
                && (ev.kind.is_create() || ev.kind.is_modify() || ev.kind.is_remove())
            {
                notify_cb.notify_one();
            }
        })
        .map_err(|e| ResonanceError::Io(std::io::Error::other(e.to_string())))?;

        let handle = Arc::new(std::sync::Mutex::new(Some(watcher)));
        let handle_bg = Arc::clone(&handle);
        tokio::task::spawn_blocking(move || {
            for folder in &folders {
                if !folder.exists() {
                    continue;
                }
                let Ok(mut guard) = handle_bg.lock() else {
                    break;
                };
                let Some(w) = guard.as_mut() else {
                    break;
                };
                if let Err(e) = w.watch(folder, RecursiveMode::Recursive) {
                    warn!(folder = %folder.display(), error = %e, "could not watch music folder");
                } else {
                    info!(folder = %folder.display(), "watching music folder for changes");
                }
            }
        });

        let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = shutdown_rx.changed() => {
                        if res.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = notify.notified() => {
                        // Debounce filesystem bursts (e.g. copying an entire album) by 2 seconds
                        tokio::select! {
                            res = shutdown_rx.changed() => {
                                if res.is_err() || *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            _ = tokio::time::sleep(std::time::Duration::from_secs(2)) => {}
                        }
                        let nas_mounts: HashSet<PathBuf> = scanner
                            .db
                            .list_network_shares()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|s| PathBuf::from(s.share.mount_point))
                            .collect();
                        let current_local_folders: Vec<PathBuf> = scanner
                            .db
                            .list_music_folders()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(PathBuf::from)
                            .filter(|p| !nas_mounts.contains(p) && !p.starts_with(&mounts_root))
                            .collect();
                        if !current_local_folders.is_empty() {
                            let _ = scanner.scan_folders(&current_local_folders).await;
                        }
                    }
                }
            }
        });

        Ok(FolderWatcher {
            watcher: handle,
            shutdown_tx,
            task: Arc::new(std::sync::Mutex::new(Some(task))),
        })
    }
}

/// Dynamic handle for the local music folder filesystem watcher.
#[derive(Clone)]
pub struct FolderWatcher {
    watcher: Arc<std::sync::Mutex<Option<RecommendedWatcher>>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    task: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl FolderWatcher {
    pub fn watch_folder(&self, folder: PathBuf) {
        let handle = Arc::clone(&self.watcher);
        tokio::task::spawn_blocking(move || {
            if !folder.exists() {
                return;
            }
            if let Ok(mut guard) = handle.lock()
                && let Some(w) = guard.as_mut()
            {
                if let Err(e) = w.watch(&folder, RecursiveMode::Recursive) {
                    warn!(folder = %folder.display(), error = %e, "could not watch music folder");
                } else {
                    info!(folder = %folder.display(), "watching music folder for changes");
                }
            }
        });
    }

    pub fn unwatch_folder(&self, folder: PathBuf) {
        let handle = Arc::clone(&self.watcher);
        tokio::task::spawn_blocking(move || {
            if let Ok(mut guard) = handle.lock()
                && let Some(w) = guard.as_mut()
            {
                let _ = w.unwatch(&folder);
            }
        });
    }

    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        if let Ok(mut guard) = self.task.lock()
            && let Some(task) = guard.take()
        {
            task.abort();
        }
        if let Ok(mut guard) = self.watcher.lock() {
            guard.take();
        }
    }
}

/// Decide whether Symphonia probing is needed after `lofty` has already read tags and properties.
///
/// Skipping redundant Symphonia probes avoids 1 MiB header scans on FLAC files with large
/// embedded cover art and eliminates probe-limit errors on formats Symphonia does not demux
/// (such as DSD `.dsf`/`.dff` and WavPack `.wv`).
pub fn should_probe_with_symphonia(
    codec: AudioCodec,
    ext: Option<&str>,
    sample_rate: u32,
    bit_depth: u8,
    channels: u8,
    duration_ms: u64,
) -> bool {
    if matches!(
        codec,
        AudioCodec::Dsd | AudioCodec::WavPack | AudioCodec::Unknown
    ) {
        return false;
    }
    if ext.is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "m4a" | "mp4" | "m4b")) {
        return true;
    }
    let missing_core = sample_rate == 0 || channels == 0 || duration_ms == 0;
    let missing_lossless_depth = codec.is_lossless() && bit_depth == 0;
    missing_core || missing_lossless_depth
}

struct ParsedAudioFile {
    input: UpsertTrackInput,
    artwork_record: Option<(String, String, String)>,
}

type FolderCoverCache = Arc<std::sync::Mutex<HashMap<PathBuf, Option<(String, String, String)>>>>;

fn parse_audio_file_sync(
    path: &Path,
    artwork_dir: &Path,
    file_size_bytes: u64,
    file_modified_at: i64,
    folder_cover_cache: Option<&FolderCoverCache>,
) -> Result<ParsedAudioFile> {
    let mut codec = AudioCodec::from_extension(path);
    let fallback_title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled")
        .to_string();

    let mut title = fallback_title;
    let mut album_title: Option<String> = None;
    let mut artist_name: Option<String> = None;
    let mut album_artist_name: Option<String> = None;
    let mut track_number: Option<u32> = None;
    let mut disc_number: Option<u32> = None;
    let mut composer: Option<String> = None;
    let mut genre: Option<String> = None;
    let mut year: Option<i32> = None;
    let mut label: Option<String> = None;
    let mut catalog_number: Option<String> = None;
    let mut duration_ms: u64 = 0;
    let mut sample_rate: u32 = 0;
    let mut bit_depth: u8 = 0;
    let mut channels: u8 = 0;
    let mut artwork_record: Option<(String, String, String)> = None;

    // Parse tags & properties with lofty
    if let Ok(probe) = Probe::open(path)
        && let Ok(tagged) = probe.read()
    {
        let props = tagged.properties();
        duration_ms = props.duration().as_millis() as u64;
        if let Some(sr) = props.sample_rate() {
            sample_rate = sr;
        }
        if let Some(bd) = props.bit_depth() {
            bit_depth = bd;
        }
        if let Some(ch) = props.channels() {
            channels = ch;
        }

        if let Some(tag) = tagged.primary_tag().or_else(|| tagged.first_tag()) {
            if let Some(t) = tag.title()
                && !t.trim().is_empty()
            {
                title = t.to_string();
            }
            album_title = tag.album().map(|s| s.to_string());
            artist_name = tag.artist().map(|s| s.to_string());
            album_artist_name = tag.get_string(&ItemKey::AlbumArtist).map(|s| s.to_string());
            track_number = tag.track();
            disc_number = tag.disk();
            composer = tag.get_string(&ItemKey::Composer).map(|s| s.to_string());
            genre = tag.genre().map(|s| s.to_string());
            year = tag.year().map(|y| y as i32);
            label = tag.get_string(&ItemKey::Label).map(|s| s.to_string());
            catalog_number = tag.get_string(&ItemKey::CatalogNumber).map(|s| s.to_string());
        }

        // Extract valid embedded artwork across all tags, preferring CoverFront.
        // Corrupt/URL-link pictures (e.g. ID3v2 MIME "-->") are ignored so folder cover.jpg fallback runs.
        let mut best_embedded: Option<(&[u8], bool)> = None;
        for tag in tagged
            .primary_tag()
            .into_iter()
            .chain(tagged.tags().iter())
        {
            for pic in tag.pictures() {
                let data = pic.data();
                if detect_image_mime(data).is_none() {
                    continue;
                }
                let is_front = pic.pic_type() == PictureType::CoverFront;
                if is_front {
                    best_embedded = Some((data, true));
                    break;
                }
                if best_embedded.is_none() {
                    best_embedded = Some((data, false));
                }
            }
            if best_embedded.is_some_and(|(_, is_front)| is_front) {
                break;
            }
        }
        if let Some((data, _)) = best_embedded
            && let Ok(rec) = persist_artwork(artwork_dir, data)
        {
            artwork_record = Some(rec);
        }
    }

    // Only invoke Symphonia when needed (ALAC vs AAC in .m4a, or missing properties from lofty).
    let ext = path.extension().and_then(|e| e.to_str());
    if should_probe_with_symphonia(codec, ext, sample_rate, bit_depth, channels, duration_ms)
        && let Ok(file) = File::open(path)
    {
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = ext {
            hint.with_extension(ext);
        }
        if let Ok(probed) = symphonia::default::get_probe().format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        ) && let Some(track) = probed.format.default_track()
        {
            let params = &track.codec_params;
            if params.codec == CODEC_TYPE_ALAC {
                codec = AudioCodec::Alac;
            } else if codec == AudioCodec::Alac
                && params.codec == symphonia::core::codecs::CODEC_TYPE_AAC
            {
                codec = AudioCodec::Aac;
            }
            if sample_rate == 0
                && let Some(sr) = params.sample_rate
            {
                sample_rate = sr;
            }
            if bit_depth == 0
                && let Some(bd) = params.bits_per_sample
            {
                bit_depth = bd as u8;
            }
            if channels == 0
                && let Some(ch) = params.channels
            {
                channels = ch.count() as u8;
            }
            if duration_ms == 0
                && let (Some(n_frames), Some(sr)) = (params.n_frames, params.sample_rate)
                && sr > 0
            {
                duration_ms = n_frames.saturating_mul(1000) / sr as u64;
            }
        }
    }

    // Fallback to folder artwork (case-insensitive cover.jpg/Cover.JPG/folder.png/etc.,
    // including parent album folder for multi-disc CD1/Disc 1 layouts), cached per directory.
    if artwork_record.is_none()
        && let Some(parent) = path.parent()
    {
        artwork_record = find_folder_artwork(parent, artwork_dir, folder_cover_cache);
    }

    // Reasonable defaults only if container omitted fields
    if sample_rate == 0 {
        sample_rate = 44_100;
    }
    if bit_depth == 0 {
        bit_depth = 16;
    }
    if channels == 0 {
        channels = 2;
    }

    // Fast lightweight fingerprint for change tracking (first 64 KiB + file size)
    let content_hash = fast_file_hash(path, file_size_bytes).ok();
    let artwork_id = artwork_record.as_ref().map(|(id, _, _)| id.clone());

    Ok(ParsedAudioFile {
        input: UpsertTrackInput {
            title,
            album_title,
            artist_name,
            album_artist_name,
            track_number,
            disc_number,
            duration_ms,
            composer,
            genre,
            year,
            label,
            catalog_number,
            codec,
            sample_rate,
            bit_depth,
            channels,
            file_path: path.to_string_lossy().to_string(),
            file_size_bytes,
            file_modified_at,
            content_hash,
            artwork_id,
        },
        artwork_record,
    })
}

fn is_avif_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || &bytes[4..8] != b"ftyp" {
        return false;
    }
    let major = &bytes[8..12];
    if major == b"avif" || major == b"avis" {
        return true;
    }
    let box_size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let end = box_size.min(bytes.len()).min(128);
    if end >= 20 {
        for brand in bytes[16..end].as_chunks::<4>().0 {
            if brand == b"avif" || brand == b"avis" {
                return true;
            }
        }
    }
    false
}

/// Detect the actual image MIME type from magic bytes.
/// Returns `None` for empty, corrupt, AppleDouble (`._*`), or non-image payloads.
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes[..3] == [0xFF, 0xD8, 0xFF] {
        return Some("image/jpeg");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if is_avif_bytes(bytes) {
        return Some("image/avif");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 2 && &bytes[..2] == b"BM" {
        return Some("image/bmp");
    }
    None
}

/// Decode an AVIF image to JPEG (opaque) or PNG (alpha) so GPUI and network renderers can display it.
pub fn transcode_avif_to_jpeg_or_png(bytes: &[u8]) -> std::io::Result<(Vec<u8>, &'static str)> {
    let config = zenavif::DecoderConfig::new()
        .prefer_8bit(true)
        .threads(2)
        .frame_size_limit(8192 * 8192);
    let buf = zenavif::decode_with(bytes, &config, &zenavif::Unstoppable)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;

    let w = buf.width();
    let h = buf.height();
    let layout = buf.format().layout();
    let channels = layout.channels();
    let bpp = layout.bytes_per_pixel();
    let has_alpha = buf.format().has_alpha();

    let mut samples8 = Vec::with_capacity(w as usize * h as usize * channels);
    if bpp == channels {
        for row in buf.rows() {
            samples8.extend_from_slice(&row[..w as usize * channels]);
        }
    } else if bpp == channels * 2 {
        for row in buf.rows() {
            for pair in row[..w as usize * bpp].as_chunks::<2>().0 {
                let v = u16::from_ne_bytes(*pair);
                samples8.push(((u32::from(v) + 128) / 257) as u8);
            }
        }
    } else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unsupported AVIF pixel layout: {channels}ch, {bpp}bpp"),
        ));
    }

    let mut out = Vec::new();
    match channels {
        4 if has_alpha => {
            let rgba = image::RgbaImage::from_raw(w, h, samples8).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid RGBA8 dimensions")
            })?;
            image::DynamicImage::ImageRgba8(rgba)
                .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .map_err(|e| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                })?;
            Ok((out, "image/png"))
        }
        4 => {
            let mut rgb_bytes = Vec::with_capacity(w as usize * h as usize * 3);
            for px in samples8.as_chunks::<4>().0 {
                rgb_bytes.extend_from_slice(&px[..3]);
            }
            let rgb = image::RgbImage::from_raw(w, h, rgb_bytes).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid RGB8 dimensions")
            })?;
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
            enc.encode_image(&rgb).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
            })?;
            Ok((out, "image/jpeg"))
        }
        3 => {
            let rgb = image::RgbImage::from_raw(w, h, samples8).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid RGB8 dimensions")
            })?;
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
            enc.encode_image(&rgb).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
            })?;
            Ok((out, "image/jpeg"))
        }
        2 => {
            let mut rgba_bytes = Vec::with_capacity(w as usize * h as usize * 4);
            for px in samples8.as_chunks::<2>().0 {
                rgba_bytes.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            let rgba = image::RgbaImage::from_raw(w, h, rgba_bytes).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid RGBA8 dimensions")
            })?;
            image::DynamicImage::ImageRgba8(rgba)
                .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .map_err(|e| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
                })?;
            Ok((out, "image/png"))
        }
        1 => {
            let mut rgb_bytes = Vec::with_capacity(w as usize * h as usize * 3);
            for &g in &samples8 {
                rgb_bytes.extend_from_slice(&[g, g, g]);
            }
            let rgb = image::RgbImage::from_raw(w, h, rgb_bytes).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid RGB8 dimensions")
            })?;
            let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 90);
            enc.encode_image(&rgb).map_err(|e| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string())
            })?;
            Ok((out, "image/jpeg"))
        }
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("unsupported AVIF channel count: {channels}"),
        )),
    }
}

fn image_ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        _ => "jpg",
    }
}

fn is_disc_subfolder(dir: &Path) -> bool {
    let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.trim().to_ascii_lowercase();
    if lower == "bonus" || lower == "bonus disc" || lower == "dvd" {
        return true;
    }
    for prefix in ["cd", "disc", "disk", "lp", "side"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            let trimmed = rest.trim_start_matches([' ', '-', '_', '.']);
            if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
                return true;
            }
        }
    }
    false
}

fn cover_candidate_rank(file_name: &str) -> Option<(u8, usize, String)> {
    if file_name.starts_with('.') {
        return None;
    }
    let path = Path::new(file_name);
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if !SUPPORTED_IMAGE_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let lower_name = file_name.to_ascii_lowercase();

    if let Some(idx) = COVER_STEM_PRIORITIES.iter().position(|p| *p == stem) {
        return Some((0, idx, lower_name));
    }
    if stem.contains("cover") || stem.contains("front") {
        return Some((1, 0, lower_name));
    }
    const SECONDARY_SCAN_HINTS: &[&str] = &[
        "back", "inlay", "tray", "matrix", "booklet", "disc", "disk", "cd",
    ];
    if !SECONDARY_SCAN_HINTS.iter().any(|h| stem.contains(h)) {
        return Some((2, 0, lower_name));
    }
    Some((3, 0, lower_name))
}

const MAX_FOLDER_COVER_BYTES: usize = 32 * 1024 * 1024;

fn read_file_bounded(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let meta = std::fs::metadata(path).ok()?;
    if meta.len() > max_bytes as u64 {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::with_capacity((meta.len() as usize).min(256 * 1024));
    let mut limited = file.take(max_bytes as u64 + 1);
    limited.read_to_end(&mut buf).ok()?;
    if buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

fn scan_dir_for_cover(dir: &Path, artwork_dir: &Path) -> Option<(String, String, String)> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut candidates: Vec<((u8, usize, String), PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str()
            && let Some(rank) = cover_candidate_rank(name)
        {
            candidates.push((rank, p));
        }
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0));

    for (_, art_path) in candidates {
        if let Some(bytes) = read_file_bounded(&art_path, MAX_FOLDER_COVER_BYTES)
            && let Ok(rec) = persist_artwork(artwork_dir, &bytes)
        {
            return Some(rec);
        }
    }
    None
}

fn find_folder_artwork(
    dir: &Path,
    artwork_dir: &Path,
    folder_cover_cache: Option<&FolderCoverCache>,
) -> Option<(String, String, String)> {
    if let Some(hit) =
        folder_cover_cache.and_then(|c| c.lock().ok().and_then(|m| m.get(dir).cloned()))
    {
        return hit;
    }

    let mut found = scan_dir_for_cover(dir, artwork_dir);
    if found.is_none()
        && is_disc_subfolder(dir)
        && let Some(parent_album_dir) = dir.parent()
    {
        found = find_folder_artwork(parent_album_dir, artwork_dir, folder_cover_cache);
    }

    if let Some(cache) = folder_cover_cache
        && let Ok(mut map) = cache.lock()
    {
        map.insert(dir.to_path_buf(), found.clone());
    }
    found
}

fn persist_artwork(
    artwork_dir: &Path,
    bytes: &[u8],
) -> std::io::Result<(String, String, String)> {
    let Some(detected_mime) = detect_image_mime(bytes) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unrecognized image format",
        ));
    };
    let transcoded;
    let (final_bytes, mime) = if detected_mime == "image/avif" {
        let (buf, out_mime) = transcode_avif_to_jpeg_or_png(bytes)?;
        transcoded = buf;
        (transcoded.as_slice(), out_mime)
    } else {
        (bytes, detected_mime)
    };
    let hash = blake3::hash(final_bytes).to_hex().to_string();
    let id = hash[..24].to_string();
    let ext = image_ext_for_mime(mime);
    let file_path = artwork_dir.join(format!("{id}.{ext}"));

    let already_valid = std::fs::metadata(&file_path)
        .map(|m| m.is_file() && m.len() == final_bytes.len() as u64)
        .unwrap_or(false);
    if !already_valid {
        let seq = ARTWORK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = artwork_dir.join(format!(".{id}.{}.{seq}.tmp", std::process::id()));
        if let Err(e) = std::fs::write(&tmp_path, final_bytes) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp_path, &file_path) {
            let _ = std::fs::remove_file(&tmp_path);
            let exists_now = std::fs::metadata(&file_path)
                .map(|m| m.is_file() && m.len() == final_bytes.len() as u64)
                .unwrap_or(false);
            if !exists_now {
                return Err(e);
            }
        }
    }
    Ok((id, mime.to_string(), file_path.to_string_lossy().to_string()))
}

fn fast_file_hash(path: &Path, file_size_bytes: u64) -> std::io::Result<String> {
    use std::io::Read;
    let mut f = File::open(path)?;
    let mut buf = vec![0u8; 65_536];
    let n = f.read(&mut buf)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(&file_size_bytes.to_le_bytes());
    hasher.update(&buf[..n]);
    Ok(hasher.finalize().to_hex()[..32].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a minimal valid 24-bit / 96 kHz stereo PCM WAV file for scanner verification.
    fn write_test_wav_24_96(path: &Path) {
        let sample_rate: u32 = 96_000;
        let channels: u16 = 2;
        let bits_per_sample: u16 = 24;
        let frames: u32 = 960; // 10 ms
        let block_align = channels * (bits_per_sample / 8);
        let byte_rate = sample_rate * block_align as u32;
        let data_size = frames * block_align as u32;
        let riff_size = 36 + data_size;

        let mut buf = Vec::with_capacity((44 + data_size) as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&riff_size.to_le_bytes());
        buf.extend_from_slice(b"WAVE");
        buf.extend_from_slice(b"fmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
        buf.extend_from_slice(&channels.to_le_bytes());
        buf.extend_from_slice(&sample_rate.to_le_bytes());
        buf.extend_from_slice(&byte_rate.to_le_bytes());
        buf.extend_from_slice(&block_align.to_le_bytes());
        buf.extend_from_slice(&bits_per_sample.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_size.to_le_bytes());
        buf.resize(44 + data_size as usize, 0);
        std::fs::write(path, buf).unwrap();
    }

    #[tokio::test]
    async fn test_scanner_indexes_hi_res_wav() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path().join("music");
        let art_dir = tmp.path().join("art");
        std::fs::create_dir_all(&music_dir).unwrap();
        write_test_wav_24_96(&music_dir.join("01_Test_HiRes.wav"));

        let db = Database::connect_in_memory().await.unwrap();
        let (tx, _rx) = broadcast::channel(32);
        let scanner = LibraryScanner::new(db.clone(), art_dir, tx);

        let report = scanner.scan_folders(&[music_dir]).await.unwrap();
        assert_eq!(report.scanned_files, 1);
        assert_eq!(report.added_tracks, 1);

        let tracks = db.list_tracks(10, 0).await.unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].codec, AudioCodec::Wav);
        assert_eq!(tracks[0].sample_rate, 96_000);
        assert_eq!(tracks[0].bit_depth, 24);
        assert_eq!(tracks[0].channels, 2);
    }

    #[test]
    fn test_should_probe_with_symphonia_skips_complete_flac_and_dsd_probes_m4a() {
        // FLAC with complete properties from lofty does not need a second 1 MiB Symphonia probe
        assert!(!should_probe_with_symphonia(
            AudioCodec::Flac,
            Some("flac"),
            96_000,
            24,
            2,
            240_000
        ));
        // FLAC missing bit depth or sample rate falls back to Symphonia
        assert!(should_probe_with_symphonia(
            AudioCodec::Flac,
            Some("flac"),
            96_000,
            0,
            2,
            240_000
        ));
        assert!(should_probe_with_symphonia(
            AudioCodec::Flac,
            Some("flac"),
            0,
            24,
            2,
            240_000
        ));
        // MP3 with complete lofty properties (bit_depth 0 is normal for lossy) skips Symphonia
        assert!(!should_probe_with_symphonia(
            AudioCodec::Mp3,
            Some("mp3"),
            44_100,
            0,
            2,
            180_000
        ));
        // MP4/M4A containers always probe so ALAC vs AAC is classified accurately
        assert!(should_probe_with_symphonia(
            AudioCodec::Alac,
            Some("m4a"),
            44_100,
            16,
            2,
            180_000
        ));
        // Unsupported Symphonia formats (DSD, WavPack) never trigger probe limit spam
        assert!(!should_probe_with_symphonia(
            AudioCodec::Dsd,
            Some("dsf"),
            0,
            0,
            0,
            0
        ));
        assert!(!should_probe_with_symphonia(
            AudioCodec::WavPack,
            Some("wv"),
            0,
            0,
            0,
            0
        ));
    }

    #[tokio::test]
    async fn test_scan_full_rescan_and_cancellation_without_pruning() {
        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path().join("music");
        let art_dir = tmp.path().join("art");
        std::fs::create_dir_all(&music_dir).unwrap();
        write_test_wav_24_96(&music_dir.join("01_First.wav"));
        write_test_wav_24_96(&music_dir.join("02_Second.wav"));

        let db = Database::connect_in_memory().await.unwrap();
        let (tx, _rx) = broadcast::channel(32);
        let scanner = LibraryScanner::new(db.clone(), art_dir, tx);

        // Initial incremental scan adds both tracks
        let r1 = scanner
            .scan_folders(std::slice::from_ref(&music_dir))
            .await
            .unwrap();
        assert_eq!(r1.added_tracks, 2);
        assert_eq!(r1.skipped_unchanged, 0);

        // Second incremental scan skips both unchanged files
        let r2 = scanner
            .scan_folders(std::slice::from_ref(&music_dir))
            .await
            .unwrap();
        assert_eq!(r2.skipped_unchanged, 2);
        assert_eq!(r2.updated_tracks, 0);

        // Full rescan re-indexes unchanged files instead of skipping them
        let r3 = scanner
            .scan_folders_with_options(std::slice::from_ref(&music_dir), true, true)
            .await
            .unwrap();
        assert_eq!(r3.skipped_unchanged, 0);
        assert_eq!(r3.updated_tracks, 2);

        // Requesting stop when idle leaves status clean and non-scanning
        let stopped_idle = scanner.stop_scan().await;
        assert!(!stopped_idle.scanning);

        // Scanning a subset with prune_missing = false keeps existing tracks from other folders
        let other_dir = tmp.path().join("other");
        std::fs::create_dir_all(&other_dir).unwrap();
        write_test_wav_24_96(&other_dir.join("03_Other.wav"));
        let r4 = scanner
            .scan_folders_with_options(&[other_dir], false, false)
            .await
            .unwrap();
        assert_eq!(r4.added_tracks, 1);
        assert_eq!(r4.removed_tracks, 0);
        assert_eq!(db.list_tracks(10, 0).await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn test_folder_artwork_case_insensitive_png_in_jpg_multidisc_and_incremental_backfill() {
        use lofty::config::WriteOptions;
        use lofty::tag::{ItemKey, Tag};

        const VALID_PNG: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R',
        ];
        const VALID_JPEG: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F'];

        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path().join("music");
        let art_dir = tmp.path().join("art");

        let alb1_dir = music_dir.join("System of a Down/Toxicity");
        std::fs::create_dir_all(&alb1_dir).unwrap();
        let tr1_path = alb1_dir.join("01_Prison_Song.wav");
        write_test_wav_24_96(&tr1_path);
        let mut tf1 = Probe::open(&tr1_path).unwrap().read().unwrap();
        let mut tag1 = Tag::new(tf1.primary_tag_type());
        tag1.insert_text(ItemKey::TrackTitle, "Prison Song".into());
        tag1.insert_text(ItemKey::TrackArtist, "System of a Down".into());
        tag1.insert_text(ItemKey::AlbumTitle, "Toxicity".into());
        tf1.insert_tag(tag1);
        tf1.save_to_path(&tr1_path, WriteOptions::default()).unwrap();
        std::fs::write(alb1_dir.join("._cover.jpg"), b"\x00\x05\x16\x07Mac OS X").unwrap();
        std::fs::write(alb1_dir.join("Cover.JPG"), VALID_PNG).unwrap();

        let alb2_root = music_dir.join("System of a Down/Mezmerize");
        let alb2_cd1 = alb2_root.join("CD1");
        std::fs::create_dir_all(&alb2_cd1).unwrap();
        let tr2_path = alb2_cd1.join("01_BYOB.wav");
        write_test_wav_24_96(&tr2_path);
        let mut tf2 = Probe::open(&tr2_path).unwrap().read().unwrap();
        let mut tag2 = Tag::new(tf2.primary_tag_type());
        tag2.insert_text(ItemKey::TrackTitle, "B.Y.O.B.".into());
        tag2.insert_text(ItemKey::TrackArtist, "System of a Down".into());
        tag2.insert_text(ItemKey::AlbumTitle, "Mezmerize".into());
        tf2.insert_tag(tag2);
        tf2.save_to_path(&tr2_path, WriteOptions::default()).unwrap();
        std::fs::write(alb2_root.join("cover.jpg"), VALID_JPEG).unwrap();

        let alb3_dir = music_dir.join("System of a Down/Hypnotize");
        std::fs::create_dir_all(&alb3_dir).unwrap();
        let tr3_path = alb3_dir.join("01_Attack.wav");
        write_test_wav_24_96(&tr3_path);
        let mut tf3 = Probe::open(&tr3_path).unwrap().read().unwrap();
        let mut tag3 = Tag::new(tf3.primary_tag_type());
        tag3.insert_text(ItemKey::TrackTitle, "Attack".into());
        tag3.insert_text(ItemKey::TrackArtist, "System of a Down".into());
        tag3.insert_text(ItemKey::AlbumTitle, "Hypnotize".into());
        tf3.insert_tag(tag3);
        tf3.save_to_path(&tr3_path, WriteOptions::default()).unwrap();

        let db = Database::connect_in_memory().await.unwrap();
        let (tx, _rx) = broadcast::channel(32);
        let scanner = LibraryScanner::new(db.clone(), art_dir.clone(), tx);

        let r1 = scanner
            .scan_folders(std::slice::from_ref(&music_dir))
            .await
            .unwrap();
        assert_eq!(r1.added_tracks, 3);

        let albums = db.list_albums(None).await.unwrap();
        let tox = albums.iter().find(|a| a.title == "Toxicity").unwrap();
        let tox_art = tox
            .artwork_id
            .as_deref()
            .expect("Cover.JPG must be found case-insensitively");
        let (tox_mime, tox_cached_path) = db.get_artwork(tox_art).await.unwrap().unwrap();
        assert_eq!(
            tox_mime, "image/png",
            "PNG bytes in Cover.JPG must be sniffed as image/png"
        );
        assert!(Path::new(&tox_cached_path).is_file());

        let mez = albums.iter().find(|a| a.title == "Mezmerize").unwrap();
        let mez_art = mez
            .artwork_id
            .as_deref()
            .expect("CD1 track must inherit parent folder cover.jpg");
        let (mez_mime, _) = db.get_artwork(mez_art).await.unwrap().unwrap();
        assert_eq!(mez_mime, "image/jpeg");

        let hyp_before = albums.iter().find(|a| a.title == "Hypnotize").unwrap();
        assert!(hyp_before.artwork_id.is_none());

        std::fs::write(alb3_dir.join("cover.jpg"), VALID_JPEG).unwrap();
        std::fs::remove_file(&tox_cached_path).unwrap();

        let r2 = scanner
            .scan_folders(std::slice::from_ref(&music_dir))
            .await
            .unwrap();
        assert!(r2.updated_tracks >= 2);

        let albums_after = db.list_albums(None).await.unwrap();
        let hyp_after = albums_after.iter().find(|a| a.title == "Hypnotize").unwrap();
        assert!(
            hyp_after.artwork_id.is_some(),
            "incremental scan must backfill newly added cover.jpg onto unchanged tracks and album"
        );
        assert!(
            Path::new(&tox_cached_path).is_file(),
            "incremental scan must self-heal missing cached artwork files on disk"
        );
    }

    #[tokio::test]
    async fn test_avif_cover_detection_transcoding_and_folder_scan() {
        use lofty::config::WriteOptions;
        use lofty::tag::{ItemKey, Tag};

        // Valid 16x16 AVIF image (ISO BMFF ftypavif)
        const TINY_AVIF: &[u8] = &[
            0x00, 0x00, 0x00, 0x20, 0x66, 0x74, 0x79, 0x70, 0x61, 0x76, 0x69, 0x66, 0x00, 0x00,
            0x00, 0x00, 0x61, 0x76, 0x69, 0x66, 0x6D, 0x69, 0x66, 0x31, 0x6D, 0x69, 0x61, 0x66,
            0x4D, 0x41, 0x31, 0x41, 0x00, 0x00, 0x00, 0xEB, 0x6D, 0x65, 0x74, 0x61, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x21, 0x68, 0x64, 0x6C, 0x72, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x70, 0x69, 0x63, 0x74, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0E, 0x70, 0x69, 0x74,
            0x6D, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1E, 0x69, 0x6C, 0x6F,
            0x63, 0x00, 0x00, 0x00, 0x00, 0x44, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x01, 0x13, 0x00, 0x00, 0x00, 0x4A, 0x00, 0x00, 0x00, 0x28, 0x69,
            0x69, 0x6E, 0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x1A, 0x69,
            0x6E, 0x66, 0x65, 0x02, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x61, 0x76, 0x30,
            0x31, 0x43, 0x6F, 0x6C, 0x6F, 0x72, 0x00, 0x00, 0x00, 0x00, 0x6A, 0x69, 0x70, 0x72,
            0x70, 0x00, 0x00, 0x00, 0x4B, 0x69, 0x70, 0x63, 0x6F, 0x00, 0x00, 0x00, 0x14, 0x69,
            0x73, 0x70, 0x65, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00,
            0x10, 0x00, 0x00, 0x00, 0x10, 0x70, 0x69, 0x78, 0x69, 0x00, 0x00, 0x00, 0x00, 0x03,
            0x08, 0x08, 0x08, 0x00, 0x00, 0x00, 0x0C, 0x61, 0x76, 0x31, 0x43, 0x81, 0x20, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x13, 0x63, 0x6F, 0x6C, 0x72, 0x6E, 0x63, 0x6C, 0x78, 0x00,
            0x01, 0x00, 0x02, 0x00, 0x06, 0x80, 0x00, 0x00, 0x00, 0x17, 0x69, 0x70, 0x6D, 0x61,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x04, 0x01, 0x02, 0x83,
            0x04, 0x00, 0x00, 0x00, 0x52, 0x6D, 0x64, 0x61, 0x74, 0x12, 0x00, 0x0A, 0x08, 0x38,
            0x0C, 0xFF, 0xDA, 0x40, 0x40, 0x81, 0xA4, 0x32, 0x3C, 0x17, 0x82, 0x63, 0x04, 0xC2,
            0x49, 0x24, 0x93, 0x20, 0x80, 0x00, 0xC9, 0x63, 0xF0, 0x19, 0x92, 0x4F, 0xEF, 0x7A,
            0x8B, 0x93, 0x00, 0x3F, 0x8B, 0x43, 0xF3, 0x10, 0x3B, 0xB1, 0xD2, 0x70, 0x66, 0x37,
            0xD3, 0xE0, 0x2E, 0x9F, 0x49, 0x14, 0x2F, 0xED, 0x39, 0x9C, 0xAF, 0xC7, 0xC4, 0x7F,
            0xC8, 0x6F, 0x83, 0xDD, 0xC1, 0x64, 0x99, 0x79, 0xA0, 0xA1, 0xC5, 0xD5, 0x58,
        ];

        assert_eq!(detect_image_mime(TINY_AVIF), Some("image/avif"));
        let (jpg_bytes, mime) = transcode_avif_to_jpeg_or_png(TINY_AVIF).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(detect_image_mime(&jpg_bytes), Some("image/jpeg"));
        let decoded = image::load_from_memory(&jpg_bytes).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (16, 16));
        assert!(extract_palette_from_image_bytes(TINY_AVIF).is_some());

        let tmp = tempfile::tempdir().unwrap();
        let music_dir = tmp.path().join("music");
        let art_dir = tmp.path().join("art");

        // AVIF bytes saved as cover.jpg
        let alb1_dir = music_dir.join("System of a Down/Toxicity");
        std::fs::create_dir_all(&alb1_dir).unwrap();
        let tr1_path = alb1_dir.join("12_Toxicity.wav");
        write_test_wav_24_96(&tr1_path);
        let mut tf1 = Probe::open(&tr1_path).unwrap().read().unwrap();
        let mut tag1 = Tag::new(tf1.primary_tag_type());
        tag1.insert_text(ItemKey::TrackTitle, "Toxicity".into());
        tag1.insert_text(ItemKey::TrackArtist, "System of a Down".into());
        tag1.insert_text(ItemKey::AlbumTitle, "Toxicity".into());
        tf1.insert_tag(tag1);
        tf1.save_to_path(&tr1_path, WriteOptions::default()).unwrap();
        std::fs::write(alb1_dir.join("cover.jpg"), TINY_AVIF).unwrap();

        // Native .avif filename
        let alb2_dir = music_dir.join("System of a Down/Mezmerize");
        std::fs::create_dir_all(&alb2_dir).unwrap();
        let tr2_path = alb2_dir.join("01_BYOB.wav");
        write_test_wav_24_96(&tr2_path);
        let mut tf2 = Probe::open(&tr2_path).unwrap().read().unwrap();
        let mut tag2 = Tag::new(tf2.primary_tag_type());
        tag2.insert_text(ItemKey::TrackTitle, "B.Y.O.B.".into());
        tag2.insert_text(ItemKey::TrackArtist, "System of a Down".into());
        tag2.insert_text(ItemKey::AlbumTitle, "Mezmerize".into());
        tf2.insert_tag(tag2);
        tf2.save_to_path(&tr2_path, WriteOptions::default()).unwrap();
        std::fs::write(alb2_dir.join("cover.avif"), TINY_AVIF).unwrap();

        let db = Database::connect_in_memory().await.unwrap();
        let (tx, _rx) = broadcast::channel(32);
        let scanner = LibraryScanner::new(db.clone(), art_dir, tx);

        let report = scanner.scan_folders(&[music_dir]).await.unwrap();
        assert_eq!(report.added_tracks, 2);

        let albums = db.list_albums(None).await.unwrap();
        for title in ["Toxicity", "Mezmerize"] {
            let alb = albums.iter().find(|a| a.title == title).unwrap();
            let art_id = alb
                .artwork_id
                .as_deref()
                .expect("AVIF cover must be indexed and transcoded");
            let (stored_mime, stored_path) = db.get_artwork(art_id).await.unwrap().unwrap();
            assert_eq!(stored_mime, "image/jpeg");
            let cached = std::fs::read(&stored_path).unwrap();
            assert_eq!(detect_image_mime(&cached), Some("image/jpeg"));
            let img = image::load_from_memory(&cached).unwrap();
            assert_eq!((img.width(), img.height()), (16, 16));
        }
    }

    #[test]
    fn test_validate_provider_base_url_blocks_metadata_and_bad_schemes() {
        assert!(validate_provider_base_url("https://lrclib.net/", "lrclib").is_ok());
        assert!(validate_provider_base_url("http://127.0.0.1:8080", "lrclib").is_ok());
        assert!(validate_provider_base_url("http://169.254.169.254/latest", "lrclib").is_err());
        assert!(validate_provider_base_url("http://[::ffff:169.254.169.254]/", "lrclib").is_err());
        assert!(validate_provider_base_url("http://metadata.google.internal/", "lrclib").is_err());
        assert!(validate_provider_base_url("file:///etc/passwd", "lrclib").is_err());
        assert!(validate_provider_base_url("https://user:pass@lrclib.net", "lrclib").is_err());
    }

    #[test]
    fn test_scan_report_caps_errors_and_read_file_bounded_rejects_oversized() {
        let mut report = ScanReport::default();
        for i in 0..(resonance_core::MAX_SCAN_REPORT_ERRORS + 42) {
            report.record_error(format!("err-{i}"));
        }
        assert_eq!(report.errors.len(), resonance_core::MAX_SCAN_REPORT_ERRORS);
        assert_eq!(report.suppressed_errors, 42);
        assert_eq!(
            report.total_errors(),
            resonance_core::MAX_SCAN_REPORT_ERRORS + 42
        );

        let tmp = tempfile::tempdir().unwrap();
        let small = tmp.path().join("small.bin");
        let large = tmp.path().join("large.bin");
        std::fs::write(&small, vec![1u8; 64]).unwrap();
        std::fs::write(&large, vec![2u8; 256]).unwrap();
        assert_eq!(read_file_bounded(&small, 128).unwrap().len(), 64);
        assert!(read_file_bounded(&large, 128).is_none());
    }
}
