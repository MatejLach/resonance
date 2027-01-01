//! M3U / M3U8 playlist export and import with multi-source track resolution.
//!
//! Exports standard `#EXTM3U` playlists compatible with third-party players while
//! embedding optional `#RESONANCE-TRACK-ID:` comments so round-trip imports preserve
//! exact matches across local, NAS, Subsonic, and plugin-sourced tracks.

use resonance_core::{
    ImportM3uPlaylistRequest, PlaylistDetail, PlaylistImportReport, ResonanceError, Result,
};
use resonance_db::Database;

/// Parsed entry from an M3U or M3U8 playlist file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedM3uEntry {
    pub location: String,
    pub track_id_hint: Option<String>,
    pub artist_hint: Option<String>,
    pub title_hint: Option<String>,
}

/// Parsed structure of an M3U / M3U8 document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedM3u {
    pub playlist_name: Option<String>,
    pub entries: Vec<ParsedM3uEntry>,
}

/// Render a server-side Resonance playlist as an M3U8 document.
pub fn export_playlist_m3u8(detail: &PlaylistDetail) -> String {
    let mut out = String::new();
    out.push_str("#EXTM3U\n");
    out.push_str(&format!("#PLAYLIST:{}\n", sanitize_m3u_line(&detail.playlist.name)));

    for item in &detail.items {
        let secs = item.track.duration_ms / 1000;
        let display = match item.track.artist_name.as_deref().map(str::trim) {
            Some(artist) if !artist.is_empty() => format!("{artist} - {}", item.track.title),
            _ => item.track.title.clone(),
        };
        out.push_str(&format!("#EXTINF:{secs},{}\n", sanitize_m3u_line(&display)));
        out.push_str(&format!("#RESONANCE-TRACK-ID:{}\n", item.track.id));
        out.push_str(&item.track.file_path);
        out.push('\n');
    }

    out
}

/// Parse an M3U or M3U8 playlist text into entries with optional metadata hints.
pub fn parse_m3u(content: &str) -> ParsedM3u {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut parsed = ParsedM3u::default();
    let mut pending_track_id: Option<String> = None;
    let mut pending_artist: Option<String> = None;
    let mut pending_title: Option<String> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(rest) = line.strip_prefix("#PLAYLIST:") {
            let name = rest.trim();
            if !name.is_empty() && parsed.playlist_name.is_none() {
                parsed.playlist_name = Some(name.to_string());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#RESONANCE-TRACK-ID:") {
            let id = rest.trim();
            if !id.is_empty() {
                pending_track_id = Some(id.to_string());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            if let Some((_, display)) = rest.split_once(',') {
                let display = display.trim();
                if let Some((artist, title)) = display.split_once(" - ") {
                    let a = artist.trim();
                    let t = title.trim();
                    pending_artist = (!a.is_empty()).then(|| a.to_string());
                    pending_title = (!t.is_empty()).then(|| t.to_string());
                } else if !display.is_empty() {
                    pending_artist = None;
                    pending_title = Some(display.to_string());
                }
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        parsed.entries.push(ParsedM3uEntry {
            location: line.to_string(),
            track_id_hint: pending_track_id.take(),
            artist_hint: pending_artist.take(),
            title_hint: pending_title.take(),
        });
    }

    parsed
}

/// Import an M3U/M3U8 playlist into the Resonance SQLite database, matching entries
/// against local, NAS, Subsonic, and plugin tracks in the server library.
pub async fn import_m3u_playlist(
    db: &Database,
    req: &ImportM3uPlaylistRequest,
) -> Result<PlaylistImportReport> {
    if req.content.trim().is_empty() {
        return Err(ResonanceError::InvalidArgument(
            "M3U playlist content cannot be empty".into(),
        ));
    }

    let parsed = parse_m3u(&req.content);
    if parsed.entries.is_empty() {
        return Err(ResonanceError::InvalidArgument(
            "M3U playlist contains no track entries".into(),
        ));
    }

    let resolved = resolve_m3u_entries_batched(db, &parsed.entries).await?;
    let mut matched_track_ids = Vec::with_capacity(parsed.entries.len());
    let mut unmatched_entries = Vec::new();

    for (entry, maybe_id) in parsed.entries.iter().zip(resolved) {
        if let Some(track_id) = maybe_id {
            matched_track_ids.push(track_id);
        } else {
            unmatched_entries.push(entry.location.clone());
        }
    }

    let playlist = if let Some(existing_id) = req
        .playlist_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !matched_track_ids.is_empty() {
            db.add_tracks_to_playlist(existing_id, &matched_track_ids, None)
                .await?
                .playlist
        } else {
            db.get_playlist(existing_id).await?
        }
    } else {
        let name = req
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(parsed.playlist_name.as_deref())
            .unwrap_or("Imported Playlist");

        db.create_playlist(
            name,
            req.description.as_deref(),
            Some("m3u"),
            None,
            &matched_track_ids,
        )
        .await?
    };

    Ok(PlaylistImportReport {
        playlist,
        imported_tracks: matched_track_ids.len(),
        skipped_entries: unmatched_entries.len(),
        unmatched_entries,
    })
}

async fn resolve_m3u_entries_batched(
    db: &Database,
    entries: &[ParsedM3uEntry],
) -> Result<Vec<Option<String>>> {
    use std::collections::{HashMap, HashSet};

    let mut out: Vec<Option<String>> = vec![None; entries.len()];
    if entries.is_empty() {
        return Ok(out);
    }

    // Pass 1: batch exact track_id hints and exact/normalized file_path matches via indexed IN queries.
    let mut hint_ids: Vec<String> = Vec::new();
    let mut exact_paths: Vec<String> = Vec::new();
    let mut normalized_locations: Vec<String> = Vec::with_capacity(entries.len());

    for entry in entries {
        if let Some(ref hint) = entry.track_id_hint {
            hint_ids.push(hint.clone());
        }
        exact_paths.push(entry.location.clone());
        let norm = normalize_m3u_location(&entry.location);
        if norm != entry.location {
            exact_paths.push(norm.clone());
        }
        normalized_locations.push(norm);
    }

    let existing_ids: HashSet<String> = if hint_ids.is_empty() {
        HashSet::new()
    } else {
        db.find_existing_track_ids(&hint_ids).await?
    };
    let path_map: HashMap<String, String> = db.find_tracks_by_file_paths(&exact_paths).await?;

    let mut unresolved_indices: Vec<usize> = Vec::new();
    for (idx, entry) in entries.iter().enumerate() {
        if let Some(ref hint) = entry.track_id_hint
            && existing_ids.contains(hint)
        {
            out[idx] = Some(hint.clone());
            continue;
        }
        if let Some(id) = path_map.get(&entry.location) {
            out[idx] = Some(id.clone());
            continue;
        }
        let norm = &normalized_locations[idx];
        if norm != &entry.location
            && let Some(id) = path_map.get(norm)
        {
            out[idx] = Some(id.clone());
            continue;
        }
        unresolved_indices.push(idx);
    }

    if unresolved_indices.is_empty() {
        return Ok(out);
    }

    // Pass 2: load lightweight (id, file_path, title, artist_name) keys once for O(1) suffix & tag fallback.
    let match_keys = db.list_track_match_keys().await?;
    let mut by_filename: HashMap<String, Vec<(String, String)>> = HashMap::new();
    let mut by_artist_title: HashMap<(String, String), String> = HashMap::new();
    let mut by_title: HashMap<String, String> = HashMap::new();

    for (id, file_path, title, artist_name) in match_keys {
        let norm_lower = file_path.replace('\\', "/").to_ascii_lowercase();
        if let Some(fname) = norm_lower.rsplit('/').next().filter(|s| !s.is_empty()) {
            by_filename
                .entry(fname.to_string())
                .or_default()
                .push((norm_lower, id.clone()));
        }
        let title_lower = title.trim().to_ascii_lowercase();
        if !title_lower.is_empty() {
            by_title.entry(title_lower.clone()).or_insert_with(|| id.clone());
            if let Some(artist) = artist_name {
                let artist_lower = artist.trim().to_ascii_lowercase();
                if !artist_lower.is_empty() {
                    by_artist_title
                        .entry((artist_lower, title_lower))
                        .or_insert_with(|| id.clone());
                }
            }
        }
    }

    let match_suffix = |suffix: &str| -> Option<String> {
        let clean = suffix.trim().replace('\\', "/").to_ascii_lowercase();
        let fname = clean.rsplit('/').next()?;
        let candidates = by_filename.get(fname)?;
        let slash_suffix = format!("/{clean}");
        candidates
            .iter()
            .find(|(path_lower, _)| {
                path_lower == &clean || path_lower.ends_with(&slash_suffix)
            })
            .map(|(_, id)| id.clone())
    };

    for idx in unresolved_indices {
        let entry = &entries[idx];
        let normalized = &normalized_locations[idx];
        if !normalized.contains("://") {
            let rel = normalized.trim_start_matches("./").trim_start_matches('/');
            if !rel.is_empty()
                && let Some(id) = match_suffix(rel)
            {
                out[idx] = Some(id);
                continue;
            }
            let segments: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
            if segments.len() >= 2 {
                let tail2 = format!(
                    "{}/{}",
                    segments[segments.len() - 2],
                    segments[segments.len() - 1]
                );
                if let Some(id) = match_suffix(&tail2) {
                    out[idx] = Some(id);
                    continue;
                }
            }
            if let Some(file_name) = segments.last()
                && let Some(id) = match_suffix(file_name)
            {
                out[idx] = Some(id);
                continue;
            }
        }

        if let Some(ref title) = entry.title_hint {
            let title_lower = title.trim().to_ascii_lowercase();
            if let Some(artist) = entry
                .artist_hint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let artist_lower = artist.to_ascii_lowercase();
                if let Some(id) = by_artist_title.get(&(artist_lower, title_lower.clone())) {
                    out[idx] = Some(id.clone());
                    continue;
                }
            }
            if let Some(id) = by_title.get(&title_lower) {
                out[idx] = Some(id.clone());
            }
        }
    }

    Ok(out)
}

fn normalize_m3u_location(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let stripped = rest.strip_prefix("localhost").unwrap_or(rest);
        return percent_decode_utf8(stripped).replace('\\', "/");
    }
    if trimmed.contains("://") {
        return trimmed.to_string();
    }
    trimmed.replace('\\', "/")
}

fn percent_decode_utf8(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h1), Some(h2)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h1 << 4) | h2);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn sanitize_m3u_line(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

/// Produce a safe ASCII filename stem for `Content-Disposition` downloads.
pub fn playlist_filename_slug(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let collapsed = slug
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if collapsed.is_empty() {
        "playlist".to_string()
    } else {
        collapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::AudioCodec;
    use resonance_db::UpsertTrackInput;

    fn sample_track(title: &str, artist: &str, file_path: &str) -> UpsertTrackInput {
        UpsertTrackInput {
            title: title.into(),
            album_title: Some("Mixed Album".into()),
            artist_name: Some(artist.into()),
            album_artist_name: Some(artist.into()),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: 245_000,
            composer: None,
            genre: Some("Jazz".into()),
            year: Some(1959),
            label: None,
            catalog_number: None,
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
            file_path: file_path.into(),
            file_size_bytes: 50_000_000,
            file_modified_at: 1_700_000_000,
            content_hash: None,
            artwork_id: None,
        }
    }

    #[tokio::test]
    async fn test_m3u8_roundtrip_and_mixed_source_import() {
        let db = Database::connect_in_memory().await.unwrap();
        let (local_id, _) = db
            .upsert_track(&sample_track(
                "So What",
                "Miles Davis",
                "/music/Miles Davis/Kind of Blue/01 So What.flac",
            ))
            .await
            .unwrap();
        let (sub_id, _) = db
            .upsert_track(&sample_track(
                "Blue in Green",
                "Miles Davis",
                "plugin://org.resonance.source.subsonic/song-42",
            ))
            .await
            .unwrap();
        let (plex_id, _) = db
            .upsert_track(&sample_track(
                "Take Five",
                "Dave Brubeck",
                "plugin://org.resonance.source.plex/5001",
            ))
            .await
            .unwrap();

        let pl = db
            .create_playlist(
                "Late Night Mix",
                Some("Local + Subsonic + Plex"),
                None,
                None,
                &[local_id.clone(), sub_id.clone(), plex_id.clone()],
            )
            .await
            .unwrap();
        let detail = db.get_playlist_detail(&pl.id).await.unwrap();
        let m3u = export_playlist_m3u8(&detail);

        assert!(m3u.starts_with("#EXTM3U\n#PLAYLIST:Late Night Mix\n"));
        assert!(m3u.contains("plugin://org.resonance.source.subsonic/song-42"));
        assert!(m3u.contains("plugin://org.resonance.source.plex/5001"));

        // Re-import exported M3U8 into a brand new playlist
        let report = import_m3u_playlist(
            &db,
            &ImportM3uPlaylistRequest {
                name: None,
                description: None,
                content: m3u,
                playlist_id: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.playlist.name, "Late Night Mix");
        assert_eq!(report.imported_tracks, 3);
        assert_eq!(report.skipped_entries, 0);

        // Import third-party M3U using relative path, file:// URI, #EXTINF fallback, and an unknown track
        let third_party_m3u = "\
#EXTM3U
#PLAYLIST:External Mix
#EXTINF:245,Miles Davis - So What
Kind of Blue\\01 So What.flac
#EXTINF:245,Dave Brubeck - Take Five
/some/other/machine/unknown_filename.flac
#EXTINF:180,Missing Artist - Missing Track
/nonexistent/missing.flac
";
        let report2 = import_m3u_playlist(
            &db,
            &ImportM3uPlaylistRequest {
                name: None,
                description: None,
                content: third_party_m3u.into(),
                playlist_id: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(report2.playlist.name, "External Mix");
        assert_eq!(report2.imported_tracks, 2);
        assert_eq!(report2.skipped_entries, 1);
        assert_eq!(report2.unmatched_entries, vec!["/nonexistent/missing.flac"]);
    }

    #[tokio::test]
    async fn test_batched_m3u_import_handles_large_playlist_across_all_resolution_paths() {
        let db = Database::connect_in_memory().await.unwrap();
        let mut batch = Vec::with_capacity(650);
        for i in 0..650usize {
            batch.push(sample_track(
                &format!("Song {i:04}"),
                &format!("Artist {:03}", i % 50),
                &format!("/library/disc{:02}/track_{i:04}.flac", i % 10),
            ));
        }
        let inserted = db.upsert_tracks_batch(&batch).await.unwrap();
        let ids: Vec<String> = inserted.into_iter().map(|(id, _)| id).collect();

        // Build an M3U mixing track-ID hints, exact paths, Windows relative suffixes, #EXTINF fallbacks, and misses.
        let mut m3u = String::from("#EXTM3U\n#PLAYLIST:Big Batched Mix\n");
        // 1) 250 exact track_id hints (testing chunked ID lookup)
        for (i, id) in ids.iter().enumerate().take(250) {
            m3u.push_str(&format!(
                "#EXTINF:245,Artist {:03} - Song {i:04}\n#RESONANCE-TRACK-ID:{id}\n/moved/elsewhere/t{i}.flac\n",
                i % 50,
            ));
        }
        // 2) 250 exact file paths (testing chunked exact path lookup)
        for i in 250..500usize {
            m3u.push_str(&format!(
                "/library/disc{:02}/track_{i:04}.flac\n",
                i % 10
            ));
        }
        // 3) 50 relative Windows backslash suffix paths (testing filename-bucket suffix matcher)
        for i in 500..550usize {
            m3u.push_str(&format!(
                "disc{:02}\\track_{i:04}.flac\n",
                i % 10
            ));
        }
        // 4) 50 #EXTINF artist - title fallbacks with unrelated paths
        for i in 550..600usize {
            m3u.push_str(&format!(
                "#EXTINF:245,Artist {:03} - Song {i:04}\n/unknown/renamed_{i}.flac\n",
                i % 50
            ));
        }
        // 5) 2 unmatched entries
        m3u.push_str("/missing/nope_1.flac\n/missing/nope_2.flac\n");

        let report = import_m3u_playlist(
            &db,
            &ImportM3uPlaylistRequest {
                name: None,
                description: Some("Scale check".into()),
                content: m3u,
                playlist_id: None,
            },
        )
        .await
        .unwrap();

        assert_eq!(report.imported_tracks, 600);
        assert_eq!(report.skipped_entries, 2);
        assert_eq!(report.unmatched_entries.len(), 2);

        let detail = db.get_playlist_detail(&report.playlist.id).await.unwrap();
        assert_eq!(detail.items.len(), 600);
        for (pos, item) in detail.items.iter().enumerate() {
            assert_eq!(
                item.track.id, ids[pos],
                "batched M3U resolution must preserve exact input order at index {pos}"
            );
        }
    }
}
