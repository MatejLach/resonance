//! Metadata-only track matching between portable room descriptors and a peer's
//! local Resonance library (Local, NAS, Subsonic, Plex, Jellyfin, Emby).
//!
//! No audio files are ever transmitted over P2P; each server resolves shared
//! playlist descriptors strictly against its own library.

use crate::crdt::PortableTrackDescriptor;
use resonance_core::{Track, TrackEnrichmentRecord};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchConfidence {
    ExactMusicBrainz,
    ExactIsrc,
    ArtistTitleAlbum,
    ArtistTitleDuration,
    ArtistTitle,
    Unmatched,
}

#[derive(Debug, Clone)]
pub struct TrackMatch {
    pub track: Track,
    pub confidence: MatchConfidence,
}

/// In-memory lookup index built from the local Resonance server's tracks.
#[derive(Debug, Default, Clone)]
pub struct LibraryIndex {
    tracks_by_id: HashMap<String, Track>,
    by_mbid: HashMap<String, String>,
    by_isrc: HashMap<String, String>,
    by_artist_title_album: HashMap<(String, String, String), Vec<String>>,
    by_artist_title: HashMap<(String, String), Vec<String>>,
    enrichment_by_id: HashMap<String, (Option<String>, Option<String>)>,
}

impl LibraryIndex {
    pub fn build(
        tracks: Vec<Track>,
        enrichments: HashMap<String, TrackEnrichmentRecord>,
    ) -> Self {
        let mut idx = Self::default();
        for track in tracks {
            let tid = track.id.clone();
            let norm_artist =
                normalize_text(track.artist_name.as_deref().unwrap_or(""));
            let norm_title = normalize_text(&track.title);
            let norm_album =
                normalize_text(track.album_title.as_deref().unwrap_or(""));

            if !norm_title.is_empty() {
                if !norm_album.is_empty() {
                    idx.by_artist_title_album
                        .entry((norm_artist.clone(), norm_title.clone(), norm_album))
                        .or_default()
                        .push(tid.clone());
                }
                idx.by_artist_title
                    .entry((norm_artist, norm_title))
                    .or_default()
                    .push(tid.clone());
            }

            if let Some(enr) = enrichments.get(&tid) {
                if let Some(ref mbid) = enr.musicbrainz_recording_id
                    && !mbid.trim().is_empty()
                {
                    idx.by_mbid
                        .entry(mbid.trim().to_ascii_lowercase())
                        .or_insert_with(|| tid.clone());
                }
                if let Some(ref isrc) = enr.isrc
                    && !isrc.trim().is_empty()
                {
                    idx.by_isrc
                        .entry(normalize_isrc(isrc))
                        .or_insert_with(|| tid.clone());
                }
                idx.enrichment_by_id.insert(
                    tid.clone(),
                    (enr.isrc.clone(), enr.musicbrainz_recording_id.clone()),
                );
            }

            idx.tracks_by_id.insert(tid, track);
        }
        idx
    }

    pub fn get_track(&self, id: &str) -> Option<&Track> {
        self.tracks_by_id.get(id)
    }

    /// Build a portable descriptor for a track in our local library so peers can match it.
    pub fn descriptor_for_track(&self, track: &Track) -> PortableTrackDescriptor {
        let (isrc, mbid) = self
            .enrichment_by_id
            .get(&track.id)
            .cloned()
            .unwrap_or((None, None));
        PortableTrackDescriptor {
            title: track.title.clone(),
            artist: track
                .artist_name
                .clone()
                .unwrap_or_else(|| "Unknown Artist".into()),
            album: track.album_title.clone(),
            duration_ms: track.duration_ms,
            track_number: track.track_number,
            year: track.year,
            isrc,
            musicbrainz_recording_id: mbid,
        }
    }

    /// Resolve a portable descriptor against the local Resonance library, preferring
    /// exact cryptographic/catalog identifiers first, then normalized metadata + duration,
    /// and choosing the highest-quality lossless local copy on ties.
    pub fn match_descriptor(&self, desc: &PortableTrackDescriptor) -> Option<TrackMatch> {
        if let Some(ref mbid) = desc.musicbrainz_recording_id
            && !mbid.trim().is_empty()
            && let Some(tid) = self.by_mbid.get(&mbid.trim().to_ascii_lowercase())
            && let Some(track) = self.tracks_by_id.get(tid)
        {
            return Some(TrackMatch {
                track: track.clone(),
                confidence: MatchConfidence::ExactMusicBrainz,
            });
        }

        if let Some(ref isrc) = desc.isrc
            && !isrc.trim().is_empty()
            && let Some(tid) = self.by_isrc.get(&normalize_isrc(isrc))
            && let Some(track) = self.tracks_by_id.get(tid)
        {
            return Some(TrackMatch {
                track: track.clone(),
                confidence: MatchConfidence::ExactIsrc,
            });
        }

        let norm_artist = normalize_text(&desc.artist);
        let norm_title = normalize_text(&desc.title);
        if norm_title.is_empty() {
            return None;
        }

        if let Some(ref album) = desc.album {
            let norm_album = normalize_text(album);
            if !norm_album.is_empty()
                && let Some(cands) =
                    self.by_artist_title_album
                        .get(&(norm_artist.clone(), norm_title.clone(), norm_album))
                && let Some(best) = self.pick_best_candidate(cands, desc.duration_ms)
            {
                return Some(TrackMatch {
                    track: best,
                    confidence: MatchConfidence::ArtistTitleAlbum,
                });
            }
        }

        if let Some(cands) = self.by_artist_title.get(&(norm_artist, norm_title)) {
            if desc.duration_ms > 0 {
                let within_5s: Vec<String> = cands
                    .iter()
                    .filter(|tid| {
                        self.tracks_by_id.get(*tid).is_some_and(|t| {
                            t.duration_ms.abs_diff(desc.duration_ms) <= 5_000
                        })
                    })
                    .cloned()
                    .collect();
                if let Some(best) = self.pick_best_candidate(&within_5s, desc.duration_ms) {
                    return Some(TrackMatch {
                        track: best,
                        confidence: MatchConfidence::ArtistTitleDuration,
                    });
                }
            }
            if let Some(best) = self.pick_best_candidate(cands, desc.duration_ms) {
                return Some(TrackMatch {
                    track: best,
                    confidence: MatchConfidence::ArtistTitle,
                });
            }
        }

        None
    }

    fn pick_best_candidate(&self, ids: &[String], target_duration_ms: u64) -> Option<Track> {
        ids.iter()
            .filter_map(|id| self.tracks_by_id.get(id))
            .max_by_key(|t| {
                let lossless_rank = if t.codec.is_lossless() { 1u8 } else { 0u8 };
                let dur_bonus = if target_duration_ms > 0
                    && t.duration_ms.abs_diff(target_duration_ms) <= 3_000
                {
                    1u8
                } else {
                    0u8
                };
                (
                    dur_bonus,
                    lossless_rank,
                    t.bit_depth,
                    t.sample_rate,
                )
            })
            .cloned()
    }
}

fn normalize_isrc(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Normalize track/artist/album names for cross-library matching by removing
/// common edition/remaster parentheticals and punctuation.
pub fn normalize_text(input: &str) -> String {
    let mut cleaned = String::with_capacity(input.len());
    let mut depth_paren = 0usize;
    let mut depth_bracket = 0usize;
    let mut buf = String::new();

    for ch in input.chars() {
        match ch {
            '(' => {
                if depth_paren == 0 && depth_bracket == 0 {
                    buf.clear();
                }
                depth_paren += 1;
            }
            ')' if depth_paren > 0 => {
                depth_paren -= 1;
                if depth_paren == 0 && depth_bracket == 0 && !is_edition_tag(&buf) {
                    cleaned.push(' ');
                    cleaned.push_str(&buf);
                    cleaned.push(' ');
                }
            }
            '[' => {
                if depth_paren == 0 && depth_bracket == 0 {
                    buf.clear();
                }
                depth_bracket += 1;
            }
            ']' if depth_bracket > 0 => {
                depth_bracket -= 1;
                if depth_paren == 0 && depth_bracket == 0 && !is_edition_tag(&buf) {
                    cleaned.push(' ');
                    cleaned.push_str(&buf);
                    cleaned.push(' ');
                }
            }
            _ => {
                if depth_paren > 0 || depth_bracket > 0 {
                    buf.push(ch);
                } else {
                    cleaned.push(ch);
                }
            }
        }
    }

    let mut out = String::with_capacity(cleaned.len());
    let mut last_space = true;
    for ch in cleaned.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

fn is_edition_tag(inner: &str) -> bool {
    let lower = inner.to_ascii_lowercase();
    const KEYWORDS: &[&str] = &[
        "remaster",
        "deluxe",
        "bonus",
        "edition",
        "version",
        "flac",
        "24-bit",
        "24bit",
        "hi-res",
        "mono",
        "stereo",
        "explicit",
        "clean",
        "feat.",
        "feat ",
        "ft.",
    ];
    KEYWORDS.iter().any(|kw| lower.contains(kw))
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::AudioCodec;

    fn mk_track(id: &str, title: &str, artist: &str, album: &str, dur: u64, rate: u32, bits: u8) -> Track {
        Track {
            id: id.into(),
            album_id: Some("al-1".into()),
            album_title: Some(album.into()),
            artist_id: Some("ar-1".into()),
            artist_name: Some(artist.into()),
            title: title.into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms: dur,
            composer: None,
            genre: None,
            year: Some(1959),
            codec: AudioCodec::Flac,
            sample_rate: rate,
            bit_depth: bits,
            channels: 2,
            file_path: format!("/music/{id}.flac"),
            file_size_bytes: 10_000_000,
            artwork_id: None,
            created_at: 0,
        }
    }

    #[test]
    fn test_cross_edition_and_hires_preference_matching() {
        let idx = LibraryIndex::build(
            vec![
                mk_track("cd", "So What (2011 Remaster)", "Miles Davis", "Kind of Blue", 562_000, 44_100, 16),
                mk_track("hires", "So What", "Miles Davis", "Kind of Blue (Legacy Edition)", 562_500, 192_000, 24),
            ],
            HashMap::new(),
        );

        let desc = PortableTrackDescriptor {
            title: "So What".into(),
            artist: "Miles Davis".into(),
            album: Some("Kind of Blue".into()),
            duration_ms: 562_000,
            track_number: Some(1),
            year: Some(1959),
            isrc: None,
            musicbrainz_recording_id: None,
        };

        let m = idx.match_descriptor(&desc).expect("should match");
        assert_eq!(m.track.id, "hires");
        assert_eq!(m.confidence, MatchConfidence::ArtistTitleAlbum);
    }

    #[test]
    fn test_exact_isrc_and_musicbrainz_matching() {
        let t = mk_track("t1", "Different Localized Title", "Artist X", "Album Y", 200_000, 96_000, 24);
        let mut enr = HashMap::new();
        enr.insert(
            "t1".into(),
            TrackEnrichmentRecord {
                track_id: "t1".into(),
                lyrics_text: None,
                lyrics_synced: false,
                lyrics_source: None,
                lrclib_status: None,
                musicbrainz_status: Some("matched".into()),
                musicbrainz_recording_id: Some("mb-rec-12345".into()),
                musicbrainz_release_id: None,
                musicbrainz_artist_id: None,
                isrc: Some("US-SM1-59-00101".into()),
                enriched_composer: None,
                enriched_genre: None,
                enriched_year: None,
                enriched_release_date: None,
                enriched_label: None,
                enriched_catalog_number: None,
                enriched_at: 0,
                disk_written_at: None,
            },
        );
        let idx = LibraryIndex::build(vec![t], enr);

        let by_mb = idx
            .match_descriptor(&PortableTrackDescriptor {
                title: "Unrelated Name".into(),
                artist: "Other".into(),
                album: None,
                duration_ms: 0,
                track_number: None,
                year: None,
                isrc: None,
                musicbrainz_recording_id: Some("MB-REC-12345".into()),
            })
            .unwrap();
        assert_eq!(by_mb.confidence, MatchConfidence::ExactMusicBrainz);

        let by_isrc = idx
            .match_descriptor(&PortableTrackDescriptor {
                title: "Unrelated Name".into(),
                artist: "Other".into(),
                album: None,
                duration_ms: 0,
                track_number: None,
                year: None,
                isrc: Some("USSM15900101".into()),
                musicbrainz_recording_id: None,
            })
            .unwrap();
        assert_eq!(by_isrc.confidence, MatchConfidence::ExactIsrc);
    }
}
