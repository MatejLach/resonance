//! Display modes (List, Grid, Cover Stage) and sorting controls for Artists, Albums,
//! Tracks, Playlists, and Queue.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use resonance_core::{Album, Artist, ArtworkPalette, Playlist, QueueItem, Track};
use serde::{Deserialize, Serialize};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;

use crate::app::{ResonanceApp, fmt_ms, spawn_on_tokio, truncate};
use crate::local_output::is_client_local_zone;
use crate::playlists_ui::{PlaylistPickerTarget, format_playlist_origin, source_badge_color};
use crate::theme::ResonanceGuiTheme;
use crate::ui_prelude::*;

// -----------------------------------------------------------------------------
// View Mode, Sort Fields & Persistent Preferences
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CollectionViewMode {
    List,
    Grid,
    CoverStage,
}

impl CollectionViewMode {
    pub(crate) const ALL: [Self; 3] = [Self::List, Self::Grid, Self::CoverStage];

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::List => "List",
            Self::Grid => "Grid",
            Self::CoverStage => "Covers",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SortDirection {
    Asc,
    Desc,
}

impl SortDirection {
    pub(crate) fn flip(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }

    pub(crate) fn badge(self) -> &'static str {
        match self {
            Self::Asc => "↑ Asc",
            Self::Desc => "↓ Desc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LibrarySection {
    Artists,
    Albums,
    Tracks,
    Playlists,
    Queue,
}

impl LibrarySection {
    pub(crate) fn id_prefix(self) -> &'static str {
        match self {
            Self::Artists => "artists",
            Self::Albums => "albums",
            Self::Tracks => "tracks",
            Self::Playlists => "playlists",
            Self::Queue => "queue",
        }
    }
}

pub(crate) trait SortFieldOption: Copy + PartialEq + Eq + 'static {
    fn all() -> &'static [Self];
    fn label(self) -> &'static str;
    fn is_random(self) -> bool;
    fn default_direction(self) -> SortDirection;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AlbumSortField {
    Title,
    Artist,
    DateAdded,
    DateReleased,
    TrackCount,
    Duration,
    Resolution,
    Random,
}

impl SortFieldOption for AlbumSortField {
    fn all() -> &'static [Self] {
        &[
            Self::Title,
            Self::Artist,
            Self::DateAdded,
            Self::DateReleased,
            Self::TrackCount,
            Self::Duration,
            Self::Resolution,
            Self::Random,
        ]
    }

    fn label(self) -> &'static str {
        match self {
            Self::Title => "Name",
            Self::Artist => "Artist",
            Self::DateAdded => "Date Added",
            Self::DateReleased => "Date Released",
            Self::TrackCount => "Tracks",
            Self::Duration => "Duration",
            Self::Resolution => "Quality",
            Self::Random => "Random",
        }
    }

    fn is_random(self) -> bool {
        matches!(self, Self::Random)
    }

    fn default_direction(self) -> SortDirection {
        match self {
            Self::Title | Self::Artist => SortDirection::Asc,
            Self::DateAdded
            | Self::DateReleased
            | Self::TrackCount
            | Self::Duration
            | Self::Resolution
            | Self::Random => SortDirection::Desc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ArtistSortField {
    Name,
    DateAdded,
    DateReleased,
    AlbumCount,
    TrackCount,
    Random,
}

impl SortFieldOption for ArtistSortField {
    fn all() -> &'static [Self] {
        &[
            Self::Name,
            Self::DateAdded,
            Self::DateReleased,
            Self::AlbumCount,
            Self::TrackCount,
            Self::Random,
        ]
    }

    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::DateAdded => "Date Added",
            Self::DateReleased => "Date Released",
            Self::AlbumCount => "Albums",
            Self::TrackCount => "Tracks",
            Self::Random => "Random",
        }
    }

    fn is_random(self) -> bool {
        matches!(self, Self::Random)
    }

    fn default_direction(self) -> SortDirection {
        match self {
            Self::Name => SortDirection::Asc,
            Self::DateAdded
            | Self::DateReleased
            | Self::AlbumCount
            | Self::TrackCount
            | Self::Random => SortDirection::Desc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TrackSortField {
    Title,
    Artist,
    Album,
    DateAdded,
    DateReleased,
    Duration,
    Resolution,
    Random,
}

impl SortFieldOption for TrackSortField {
    fn all() -> &'static [Self] {
        &[
            Self::Title,
            Self::Artist,
            Self::Album,
            Self::DateAdded,
            Self::DateReleased,
            Self::Duration,
            Self::Resolution,
            Self::Random,
        ]
    }

    fn label(self) -> &'static str {
        match self {
            Self::Title => "Name",
            Self::Artist => "Artist",
            Self::Album => "Album",
            Self::DateAdded => "Date Added",
            Self::DateReleased => "Date Released",
            Self::Duration => "Duration",
            Self::Resolution => "Quality",
            Self::Random => "Random",
        }
    }

    fn is_random(self) -> bool {
        matches!(self, Self::Random)
    }

    fn default_direction(self) -> SortDirection {
        match self {
            Self::Title | Self::Artist | Self::Album => SortDirection::Asc,
            Self::DateAdded
            | Self::DateReleased
            | Self::Duration
            | Self::Resolution
            | Self::Random => SortDirection::Desc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlaylistSortField {
    Name,
    DateUpdated,
    DateAdded,
    TrackCount,
    Duration,
    Random,
}

impl SortFieldOption for PlaylistSortField {
    fn all() -> &'static [Self] {
        &[
            Self::Name,
            Self::DateUpdated,
            Self::DateAdded,
            Self::TrackCount,
            Self::Duration,
            Self::Random,
        ]
    }

    fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::DateUpdated => "Recently Updated",
            Self::DateAdded => "Date Created",
            Self::TrackCount => "Tracks",
            Self::Duration => "Duration",
            Self::Random => "Random",
        }
    }

    fn is_random(self) -> bool {
        matches!(self, Self::Random)
    }

    fn default_direction(self) -> SortDirection {
        match self {
            Self::Name => SortDirection::Asc,
            Self::DateUpdated
            | Self::DateAdded
            | Self::TrackCount
            | Self::Duration
            | Self::Random => SortDirection::Desc,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QueueSortField {
    QueueOrder,
    Title,
    Artist,
    Album,
    DateAdded,
    DateReleased,
    Duration,
    Random,
}

impl SortFieldOption for QueueSortField {
    fn all() -> &'static [Self] {
        &[
            Self::QueueOrder,
            Self::Title,
            Self::Artist,
            Self::Album,
            Self::DateAdded,
            Self::DateReleased,
            Self::Duration,
            Self::Random,
        ]
    }

    fn label(self) -> &'static str {
        match self {
            Self::QueueOrder => "Queue Order",
            Self::Title => "Name",
            Self::Artist => "Artist",
            Self::Album => "Album",
            Self::DateAdded => "Date Added",
            Self::DateReleased => "Date Released",
            Self::Duration => "Duration",
            Self::Random => "Random",
        }
    }

    fn is_random(self) -> bool {
        matches!(self, Self::Random)
    }

    fn default_direction(self) -> SortDirection {
        match self {
            Self::QueueOrder | Self::Title | Self::Artist | Self::Album => SortDirection::Asc,
            Self::DateAdded | Self::DateReleased | Self::Duration | Self::Random => {
                SortDirection::Desc
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SectionViewState<S> {
    pub(crate) view_mode: CollectionViewMode,
    pub(crate) sort_field: S,
    pub(crate) sort_dir: SortDirection,
    #[serde(default = "default_random_seed")]
    pub(crate) random_seed: u64,
    #[serde(skip)]
    pub(crate) cover_index: usize,
    #[serde(skip)]
    pub(crate) cover_expanded: bool,
}

fn default_random_seed() -> u64 {
    0x51A7_9E37_79B9_7F4A
}

pub(crate) fn fresh_random_seed(prev: u64) -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let mut x = prev
        .wrapping_add(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(nanos);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    let out = x ^ (x >> 31);
    if out == prev {
        out.wrapping_add(1)
    } else {
        out
    }
}

impl<S: SortFieldOption> SectionViewState<S> {
    pub(crate) fn new(
        view_mode: CollectionViewMode,
        sort_field: S,
        sort_dir: SortDirection,
    ) -> Self {
        Self {
            view_mode,
            sort_field,
            sort_dir,
            random_seed: default_random_seed(),
            cover_index: 0,
            cover_expanded: false,
        }
    }

    pub(crate) fn select_sort(&mut self, field: S) {
        if self.sort_field == field {
            if field.is_random() {
                self.random_seed = fresh_random_seed(self.random_seed);
            } else {
                self.sort_dir = self.sort_dir.flip();
            }
        } else {
            self.sort_field = field;
            self.sort_dir = field.default_direction();
            if field.is_random() {
                self.random_seed = fresh_random_seed(self.random_seed);
            }
        }
        self.cover_index = 0;
    }

    pub(crate) fn flip_or_reshuffle(&mut self) {
        if self.sort_field.is_random() {
            self.random_seed = fresh_random_seed(self.random_seed);
            self.cover_index = 0;
        } else {
            self.sort_dir = self.sort_dir.flip();
        }
    }

    pub(crate) fn clamp_cover(&self, len: usize) -> usize {
        if len == 0 {
            0
        } else {
            self.cover_index.min(len - 1)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LibraryViewPreferences {
    pub(crate) artists: SectionViewState<ArtistSortField>,
    pub(crate) albums: SectionViewState<AlbumSortField>,
    pub(crate) tracks: SectionViewState<TrackSortField>,
    pub(crate) playlists: SectionViewState<PlaylistSortField>,
    pub(crate) queue: SectionViewState<QueueSortField>,
}

impl Default for LibraryViewPreferences {
    fn default() -> Self {
        Self {
            artists: SectionViewState::new(
                CollectionViewMode::List,
                ArtistSortField::Name,
                SortDirection::Asc,
            ),
            albums: SectionViewState::new(
                CollectionViewMode::Grid,
                AlbumSortField::Title,
                SortDirection::Asc,
            ),
            tracks: SectionViewState::new(
                CollectionViewMode::List,
                TrackSortField::Title,
                SortDirection::Asc,
            ),
            playlists: SectionViewState::new(
                CollectionViewMode::List,
                PlaylistSortField::DateUpdated,
                SortDirection::Desc,
            ),
            queue: SectionViewState::new(
                CollectionViewMode::List,
                QueueSortField::QueueOrder,
                SortDirection::Asc,
            ),
        }
    }
}

impl LibraryViewPreferences {
    pub(crate) fn path() -> PathBuf {
        ResonanceGuiTheme::config_dir().join("views.json")
    }

    pub(crate) fn load() -> Self {
        Self::load_from(&Self::path())
    }

    pub(crate) fn load_from(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        self.save_to(&Self::path())
    }

    pub(crate) fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("could not serialize view preferences: {e}"))?;
        std::fs::write(path, json)
            .map_err(|e| format!("could not write {}: {e}", path.display()))
    }
}

// -----------------------------------------------------------------------------
// Deterministic Sorting Helpers
// -----------------------------------------------------------------------------

pub(crate) fn stable_random_key(seed: u64, id: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ seed;
    for b in id.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

/// Parse an ISO-like release date (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, etc.) into a sortable tuple.
pub(crate) fn parse_release_sort_key(raw: Option<&str>) -> Option<(i32, u32, u32)> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let mut parts = s.split(['-', '/', '.']).filter(|p| !p.is_empty());
    let year: i32 = parts.next()?.get(0..4)?.parse().ok()?;
    let month: u32 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0)
        .min(12);
    let day: u32 = parts
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(0)
        .min(31);
    Some((year, month, day))
}

pub(crate) fn format_release_year(raw: Option<&str>) -> Option<String> {
    parse_release_sort_key(raw).map(|(y, _, _)| y.to_string())
}

fn apply_dir(ord: Ordering, dir: SortDirection) -> Ordering {
    match dir {
        SortDirection::Asc => ord,
        SortDirection::Desc => ord.reverse(),
    }
}

fn cmp_str_ci(a: &str, b: &str) -> Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
        .then_with(|| a.cmp(b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PageWindow {
    pub(crate) page_index: usize,
    pub(crate) page_size: usize,
    pub(crate) total_items: usize,
    pub(crate) total_pages: usize,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageSlot {
    Page(usize),
    Ellipsis,
}

pub(crate) fn compute_page_window(
    page_index: usize,
    page_size: usize,
    total_items: usize,
) -> PageWindow {
    let size = page_size.max(1);
    let total_pages = total_items.div_ceil(size).max(1);
    let clamped_page = page_index.min(total_pages - 1);
    let start = clamped_page.saturating_mul(size).min(total_items);
    let end = start.saturating_add(size).min(total_items);
    PageWindow {
        page_index: clamped_page,
        page_size: size,
        total_items,
        total_pages,
        start,
        end,
    }
}

pub(crate) fn pagination_button_slots(current_page: usize, total_pages: usize) -> Vec<PageSlot> {
    if total_pages <= 1 {
        return vec![PageSlot::Page(0)];
    }
    if total_pages <= 7 {
        return (0..total_pages).map(PageSlot::Page).collect();
    }
    let last = total_pages - 1;
    let cur = current_page.min(last);
    let mut slots = vec![PageSlot::Page(0)];
    let window_start = cur.saturating_sub(1).max(1);
    let window_end = (cur + 1).min(last - 1);

    if window_start > 1 {
        slots.push(PageSlot::Ellipsis);
    }
    for p in window_start..=window_end {
        slots.push(PageSlot::Page(p));
    }
    if window_end + 1 < last {
        slots.push(PageSlot::Ellipsis);
    }
    slots.push(PageSlot::Page(last));
    slots
}

pub(crate) fn page_size_options(mode: CollectionViewMode) -> &'static [usize] {
    match mode {
        CollectionViewMode::Grid => &[24, 48, 96],
        CollectionViewMode::List | CollectionViewMode::CoverStage => &[50, 100, 200],
    }
}

pub(crate) fn default_page_size(mode: CollectionViewMode) -> usize {
    match mode {
        CollectionViewMode::Grid => 48,
        CollectionViewMode::List | CollectionViewMode::CoverStage => 50,
    }
}

pub(crate) fn build_album_art_map(albums: &[Album]) -> HashMap<String, String> {
    let mut map = HashMap::with_capacity(albums.len());
    for al in albums {
        if let Some(art) = al.artwork_id.as_deref().filter(|s| !s.is_empty()) {
            map.insert(al.id.clone(), art.to_string());
        }
    }
    map
}

pub(crate) fn resolve_track_artwork_id<'a>(
    track: &'a Track,
    album_art: &'a HashMap<String, String>,
) -> Option<&'a str> {
    track
        .artwork_id
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            track
                .album_id
                .as_deref()
                .and_then(|al_id| album_art.get(al_id).map(String::as_str))
                .filter(|s| !s.is_empty())
        })
}

pub(crate) fn track_palette_seed(track: &Track) -> &str {
    track
        .album_title
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| track.artist_name.as_deref().filter(|s| !s.is_empty()))
        .unwrap_or(&track.title)
}

pub(crate) fn build_genre_counts(albums: &[Album]) -> Vec<(String, usize)> {
    let mut counts: HashMap<String, (String, usize)> = HashMap::new();
    for al in albums {
        if let Some(ref raw) = al.genre {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            counts
                .entry(key)
                .and_modify(|(_, c)| *c += 1)
                .or_insert_with(|| (trimmed.to_string(), 1));
        }
    }
    let mut genres: Vec<(String, usize)> = counts.into_values().collect();
    genres.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_str_ci(&a.0, &b.0)));
    genres
}

type SortedIndexCache<F> = Option<(u64, F, SortDirection, u64, Arc<Vec<usize>>)>;
type GenreCountsCache = Option<(u64, Arc<Vec<(String, usize)>>)>;

#[derive(Default)]
pub(crate) struct LibrarySortCache {
    albums: SortedIndexCache<AlbumSortField>,
    album_art: Option<(u64, Arc<HashMap<String, String>>)>,
    genres: GenreCountsCache,
    artist_meta: Option<(u64, Arc<HashMap<String, ArtistSummaryMeta>>)>,
    artists: SortedIndexCache<ArtistSortField>,
    tracks: SortedIndexCache<TrackSortField>,
    playlists: SortedIndexCache<PlaylistSortField>,
    queue: SortedIndexCache<QueueSortField>,
}

fn cmp_opt_ord<T: Ord>(a: Option<T>, b: Option<T>, dir: SortDirection) -> Ordering {
    match (a, b) {
        (Some(x), Some(y)) => apply_dir(x.cmp(&y), dir),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

pub(crate) fn sort_album_indices(
    albums: &[Album],
    state: &SectionViewState<AlbumSortField>,
) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..albums.len()).collect();
    let dir = state.sort_dir;
    let seed = state.random_seed;
    indices.sort_by(|&ai, &bi| {
        let a = &albums[ai];
        let b = &albums[bi];
        let primary = match state.sort_field {
            AlbumSortField::Title => apply_dir(cmp_str_ci(&a.title, &b.title), dir),
            AlbumSortField::Artist => apply_dir(
                cmp_str_ci(
                    a.album_artist_name.as_deref().unwrap_or(""),
                    b.album_artist_name.as_deref().unwrap_or(""),
                ),
                dir,
            ),
            AlbumSortField::DateAdded => apply_dir(a.created_at.cmp(&b.created_at), dir),
            AlbumSortField::DateReleased => cmp_opt_ord(
                parse_release_sort_key(a.release_date.as_deref()),
                parse_release_sort_key(b.release_date.as_deref()),
                dir,
            ),
            AlbumSortField::TrackCount => apply_dir(a.track_count.cmp(&b.track_count), dir),
            AlbumSortField::Duration => {
                apply_dir(a.total_duration_ms.cmp(&b.total_duration_ms), dir)
            }
            AlbumSortField::Resolution => {
                let qa = (
                    a.max_sample_rate.unwrap_or(0),
                    a.max_bit_depth.unwrap_or(0),
                );
                let qb = (
                    b.max_sample_rate.unwrap_or(0),
                    b.max_bit_depth.unwrap_or(0),
                );
                apply_dir(qa.cmp(&qb), dir)
            }
            AlbumSortField::Random => {
                stable_random_key(seed, &a.id).cmp(&stable_random_key(seed, &b.id))
            }
        };
        primary
            .then_with(|| cmp_str_ci(&a.title, &b.title))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ArtistSummaryMeta {
    pub(crate) artwork_id: Option<String>,
    pub(crate) latest_release: Option<(i32, u32, u32)>,
    pub(crate) latest_created_at: i64,
}

pub(crate) fn build_artist_meta_map(albums: &[Album]) -> HashMap<String, ArtistSummaryMeta> {
    let mut map: HashMap<String, ArtistSummaryMeta> = HashMap::new();
    for al in albums {
        let Some(ref aid) = al.album_artist_id else {
            continue;
        };
        let entry = map.entry(aid.clone()).or_default();
        if entry.artwork_id.is_none()
            && let Some(art) = al.artwork_id.as_deref().filter(|s| !s.is_empty())
        {
            entry.artwork_id = Some(art.to_string());
        }
        if let Some(rel) = parse_release_sort_key(al.release_date.as_deref()) {
            entry.latest_release = Some(match entry.latest_release {
                Some(prev) => prev.max(rel),
                None => rel,
            });
        }
        if al.created_at > entry.latest_created_at {
            entry.latest_created_at = al.created_at;
        }
    }
    map
}

pub(crate) fn sort_artist_indices(
    artists: &[Artist],
    artist_meta: &HashMap<String, ArtistSummaryMeta>,
    state: &SectionViewState<ArtistSortField>,
) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..artists.len()).collect();
    let dir = state.sort_dir;
    let seed = state.random_seed;
    indices.sort_by(|&ai, &bi| {
        let a = &artists[ai];
        let b = &artists[bi];
        let ma = artist_meta.get(&a.id);
        let mb = artist_meta.get(&b.id);
        let a_name = a.sort_name.as_deref().unwrap_or(&a.name);
        let b_name = b.sort_name.as_deref().unwrap_or(&b.name);
        let primary = match state.sort_field {
            ArtistSortField::Name => apply_dir(cmp_str_ci(a_name, b_name), dir),
            ArtistSortField::DateAdded => {
                let da = a
                    .created_at
                    .max(ma.map(|m| m.latest_created_at).unwrap_or(0));
                let db = b
                    .created_at
                    .max(mb.map(|m| m.latest_created_at).unwrap_or(0));
                apply_dir(da.cmp(&db), dir)
            }
            ArtistSortField::DateReleased => cmp_opt_ord(
                ma.and_then(|m| m.latest_release),
                mb.and_then(|m| m.latest_release),
                dir,
            ),
            ArtistSortField::AlbumCount => apply_dir(a.album_count.cmp(&b.album_count), dir),
            ArtistSortField::TrackCount => apply_dir(a.track_count.cmp(&b.track_count), dir),
            ArtistSortField::Random => {
                stable_random_key(seed, &a.id).cmp(&stable_random_key(seed, &b.id))
            }
        };
        primary
            .then_with(|| cmp_str_ci(a_name, b_name))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

pub(crate) fn sort_track_indices(
    tracks: &[Track],
    state: &SectionViewState<TrackSortField>,
) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..tracks.len()).collect();
    let dir = state.sort_dir;
    let seed = state.random_seed;
    indices.sort_by(|&ai, &bi| {
        let a = &tracks[ai];
        let b = &tracks[bi];
        let primary = match state.sort_field {
            TrackSortField::Title => apply_dir(cmp_str_ci(&a.title, &b.title), dir),
            TrackSortField::Artist => apply_dir(
                cmp_str_ci(
                    a.artist_name.as_deref().unwrap_or(""),
                    b.artist_name.as_deref().unwrap_or(""),
                ),
                dir,
            )
            .then_with(|| {
                cmp_str_ci(
                    a.album_title.as_deref().unwrap_or(""),
                    b.album_title.as_deref().unwrap_or(""),
                )
            })
            .then_with(|| a.disc_number.unwrap_or(1).cmp(&b.disc_number.unwrap_or(1)))
            .then_with(|| a.track_number.unwrap_or(0).cmp(&b.track_number.unwrap_or(0))),
            TrackSortField::Album => apply_dir(
                cmp_str_ci(
                    a.album_title.as_deref().unwrap_or(""),
                    b.album_title.as_deref().unwrap_or(""),
                ),
                dir,
            )
            .then_with(|| a.disc_number.unwrap_or(1).cmp(&b.disc_number.unwrap_or(1)))
            .then_with(|| a.track_number.unwrap_or(0).cmp(&b.track_number.unwrap_or(0))),
            TrackSortField::DateAdded => apply_dir(a.created_at.cmp(&b.created_at), dir),
            TrackSortField::DateReleased => cmp_opt_ord(a.year, b.year, dir),
            TrackSortField::Duration => apply_dir(a.duration_ms.cmp(&b.duration_ms), dir),
            TrackSortField::Resolution => apply_dir(
                (a.sample_rate, a.bit_depth).cmp(&(b.sample_rate, b.bit_depth)),
                dir,
            ),
            TrackSortField::Random => {
                stable_random_key(seed, &a.id).cmp(&stable_random_key(seed, &b.id))
            }
        };
        primary
            .then_with(|| cmp_str_ci(&a.title, &b.title))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

pub(crate) fn sort_playlist_indices(
    playlists: &[Playlist],
    state: &SectionViewState<PlaylistSortField>,
) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..playlists.len()).collect();
    let dir = state.sort_dir;
    let seed = state.random_seed;
    indices.sort_by(|&ai, &bi| {
        let a = &playlists[ai];
        let b = &playlists[bi];
        let primary = match state.sort_field {
            PlaylistSortField::Name => apply_dir(cmp_str_ci(&a.name, &b.name), dir),
            PlaylistSortField::DateUpdated => apply_dir(a.updated_at.cmp(&b.updated_at), dir),
            PlaylistSortField::DateAdded => apply_dir(a.created_at.cmp(&b.created_at), dir),
            PlaylistSortField::TrackCount => apply_dir(a.track_count.cmp(&b.track_count), dir),
            PlaylistSortField::Duration => {
                apply_dir(a.total_duration_ms.cmp(&b.total_duration_ms), dir)
            }
            PlaylistSortField::Random => {
                stable_random_key(seed, &a.id).cmp(&stable_random_key(seed, &b.id))
            }
        };
        primary
            .then_with(|| cmp_str_ci(&a.name, &b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
    indices
}

pub(crate) fn sort_queue_indices(
    queue: &[QueueItem],
    state: &SectionViewState<QueueSortField>,
) -> Vec<usize> {
    let mut indices: Vec<usize> = (0..queue.len()).collect();
    let dir = state.sort_dir;
    let seed = state.random_seed;
    indices.sort_by(|&ai, &bi| {
        let a = &queue[ai];
        let b = &queue[bi];
        let primary = match state.sort_field {
            QueueSortField::QueueOrder => apply_dir(ai.cmp(&bi), dir),
            QueueSortField::Title => apply_dir(cmp_str_ci(&a.track.title, &b.track.title), dir),
            QueueSortField::Artist => apply_dir(
                cmp_str_ci(
                    a.track.artist_name.as_deref().unwrap_or(""),
                    b.track.artist_name.as_deref().unwrap_or(""),
                ),
                dir,
            ),
            QueueSortField::Album => apply_dir(
                cmp_str_ci(
                    a.track.album_title.as_deref().unwrap_or(""),
                    b.track.album_title.as_deref().unwrap_or(""),
                ),
                dir,
            ),
            QueueSortField::DateAdded => apply_dir(a.added_at.cmp(&b.added_at), dir),
            QueueSortField::DateReleased => cmp_opt_ord(a.track.year, b.track.year, dir),
            QueueSortField::Duration => {
                apply_dir(a.track.duration_ms.cmp(&b.track.duration_ms), dir)
            }
            QueueSortField::Random => {
                stable_random_key(seed, &a.id).cmp(&stable_random_key(seed, &b.id))
            }
        };
        primary.then_with(|| ai.cmp(&bi))
    });
    indices
}

// -----------------------------------------------------------------------------
// Cover Stage Model
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum CoverStageAction {
    Album {
        album_id: String,
        title: String,
    },
    Artist {
        artist_id: String,
    },
    Track {
        track_id: String,
        title: String,
    },
    Playlist {
        playlist_id: String,
    },
    QueueItem {
        original_index: usize,
        zone_id: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct CoverStageItem {
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) subtitle: String,
    pub(crate) meta_line: String,
    pub(crate) badge: Option<String>,
    pub(crate) badge_highlight: bool,
    pub(crate) artwork_id: Option<String>,
    pub(crate) is_playing: bool,
    pub(crate) action: CoverStageAction,
}

// -----------------------------------------------------------------------------
// ResonanceApp View & Sorting Controller + Renderers
// -----------------------------------------------------------------------------

impl ResonanceApp {
    pub(crate) fn persist_view_prefs(&self) {
        let _ = self.view_prefs.save();
    }

    pub(crate) fn set_section_view_mode(
        &mut self,
        section: LibrarySection,
        mode: CollectionViewMode,
        cx: &mut Context<Self>,
    ) {
        match section {
            LibrarySection::Artists => self.view_prefs.artists.view_mode = mode,
            LibrarySection::Albums => self.view_prefs.albums.view_mode = mode,
            LibrarySection::Tracks => self.view_prefs.tracks.view_mode = mode,
            LibrarySection::Playlists => self.view_prefs.playlists.view_mode = mode,
            LibrarySection::Queue => self.view_prefs.queue.view_mode = mode,
        }
        self.section_page_sizes.remove(&section);
        self.reset_section_page(section);
        self.persist_view_prefs();
        self.preload_section_artwork(section, cx);
        cx.notify();
    }

    pub(crate) fn set_section_cover_index(
        &mut self,
        section: LibrarySection,
        idx: usize,
        cx: &mut Context<Self>,
    ) {
        match section {
            LibrarySection::Artists => self.view_prefs.artists.cover_index = idx,
            LibrarySection::Albums => self.view_prefs.albums.cover_index = idx,
            LibrarySection::Tracks => self.view_prefs.tracks.cover_index = idx,
            LibrarySection::Playlists => self.view_prefs.playlists.cover_index = idx,
            LibrarySection::Queue => self.view_prefs.queue.cover_index = idx,
        }
        self.preload_section_artwork(section, cx);
        cx.notify();
    }

    pub(crate) fn step_active_cover_stage(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let Some((section, len, cur)) = (match self.page {
            crate::app::NavPage::Artists
                if self.view_prefs.artists.view_mode == CollectionViewMode::CoverStage =>
            {
                Some((
                    LibrarySection::Artists,
                    self.snapshot.artists.len(),
                    self.view_prefs.artists.cover_index,
                ))
            }
            crate::app::NavPage::Albums
                if self.view_prefs.albums.view_mode == CollectionViewMode::CoverStage =>
            {
                Some((
                    LibrarySection::Albums,
                    self.snapshot.albums.len(),
                    self.view_prefs.albums.cover_index,
                ))
            }
            crate::app::NavPage::Tracks
                if self.view_prefs.tracks.view_mode == CollectionViewMode::CoverStage =>
            {
                Some((
                    LibrarySection::Tracks,
                    self.snapshot.tracks.len(),
                    self.view_prefs.tracks.cover_index,
                ))
            }
            crate::app::NavPage::Playlists
                if self.view_prefs.playlists.view_mode == CollectionViewMode::CoverStage =>
            {
                Some((
                    LibrarySection::Playlists,
                    self.snapshot.playlists.len(),
                    self.view_prefs.playlists.cover_index,
                ))
            }
            crate::app::NavPage::Queue
                if self.view_prefs.queue.view_mode == CollectionViewMode::CoverStage =>
            {
                Some((
                    LibrarySection::Queue,
                    self.snapshot.active_queue.len(),
                    self.view_prefs.queue.cover_index,
                ))
            }
            _ => None,
        }) else {
            return false;
        };

        if len == 0 {
            return false;
        }
        let next = (cur as isize + delta).clamp(0, (len - 1) as isize) as usize;
        if next != cur {
            self.set_section_cover_index(section, next, cx);
        }
        true
    }

    pub(crate) fn toggle_section_cover_expanded(
        &mut self,
        section: LibrarySection,
        cx: &mut Context<Self>,
    ) {
        match section {
            LibrarySection::Artists => {
                self.view_prefs.artists.cover_expanded = !self.view_prefs.artists.cover_expanded;
            }
            LibrarySection::Albums => {
                self.view_prefs.albums.cover_expanded = !self.view_prefs.albums.cover_expanded;
            }
            LibrarySection::Tracks => {
                self.view_prefs.tracks.cover_expanded = !self.view_prefs.tracks.cover_expanded;
            }
            LibrarySection::Playlists => {
                self.view_prefs.playlists.cover_expanded =
                    !self.view_prefs.playlists.cover_expanded;
            }
            LibrarySection::Queue => {
                self.view_prefs.queue.cover_expanded = !self.view_prefs.queue.cover_expanded;
            }
        }
        cx.notify();
    }

    pub(crate) fn section_view_mode(&self, section: LibrarySection) -> CollectionViewMode {
        match section {
            LibrarySection::Artists => self.view_prefs.artists.view_mode,
            LibrarySection::Albums => self.view_prefs.albums.view_mode,
            LibrarySection::Tracks => self.view_prefs.tracks.view_mode,
            LibrarySection::Playlists => self.view_prefs.playlists.view_mode,
            LibrarySection::Queue => self.view_prefs.queue.view_mode,
        }
    }

    pub(crate) fn section_page_size(&self, section: LibrarySection) -> usize {
        let mode = self.section_view_mode(section);
        let opts = page_size_options(mode);
        let configured = self
            .section_page_sizes
            .get(&section)
            .copied()
            .unwrap_or_else(|| default_page_size(mode));
        if opts.contains(&configured) {
            configured
        } else {
            default_page_size(mode)
        }
    }

    pub(crate) fn section_page_index(&self, section: LibrarySection) -> usize {
        self.section_pages.get(&section).copied().unwrap_or(0)
    }

    pub(crate) fn section_total_items(&self, section: LibrarySection, loaded_len: usize) -> usize {
        let server_total = match section {
            LibrarySection::Albums => self.snapshot.albums_total as usize,
            LibrarySection::Artists => self.snapshot.artists_total as usize,
            LibrarySection::Tracks => {
                (self.snapshot.tracks_total as usize).max(self.snapshot.stats.total_tracks.max(0) as usize)
            }
            LibrarySection::Playlists => self.snapshot.playlists_total as usize,
            LibrarySection::Queue => loaded_len,
        };
        server_total.max(loaded_len)
    }

    pub(crate) fn section_page_window(
        &self,
        section: LibrarySection,
        loaded_len: usize,
    ) -> PageWindow {
        let total_items = self.section_total_items(section, loaded_len);
        compute_page_window(
            self.section_page_index(section),
            self.section_page_size(section),
            total_items,
        )
    }

    pub(crate) fn reset_section_page(&mut self, section: LibrarySection) {
        self.section_pages.insert(section, 0);
        self.scroll_main_to_top();
    }

    pub(crate) fn set_section_page(
        &mut self,
        section: LibrarySection,
        page_index: usize,
        cx: &mut Context<Self>,
    ) {
        let loaded_len = match section {
            LibrarySection::Albums => self.snapshot.albums.len(),
            LibrarySection::Artists => self.snapshot.artists.len(),
            LibrarySection::Tracks => self.snapshot.tracks.len(),
            LibrarySection::Playlists => self.snapshot.playlists.len(),
            LibrarySection::Queue => self.snapshot.active_queue.len(),
        };
        let total = self.section_total_items(section, loaded_len);
        let page_size = self.section_page_size(section);
        let win = compute_page_window(page_index, page_size, total);
        self.section_pages.insert(section, win.page_index);
        self.scroll_main_to_top();

        if win.end > loaded_len && section != LibrarySection::Queue {
            self.ensure_section_loaded_through(section, win.end, cx);
        }

        self.preload_section_artwork(section, cx);
        cx.notify();
    }

    pub(crate) fn set_section_page_size(
        &mut self,
        section: LibrarySection,
        page_size: usize,
        cx: &mut Context<Self>,
    ) {
        let old_size = self.section_page_size(section);
        let old_page = self.section_page_index(section);
        let first_item = old_page.saturating_mul(old_size);
        let new_size = page_size.max(1);
        let new_page = first_item / new_size;
        self.section_page_sizes.insert(section, new_size);
        self.set_section_page(section, new_page, cx);
    }

    pub(crate) fn preload_active_page_artwork(&mut self, cx: &mut Context<Self>) {
        let section = match self.page {
            crate::app::NavPage::Artists => Some(LibrarySection::Artists),
            crate::app::NavPage::Albums => Some(LibrarySection::Albums),
            crate::app::NavPage::Tracks => Some(LibrarySection::Tracks),
            crate::app::NavPage::Playlists => Some(LibrarySection::Playlists),
            crate::app::NavPage::Queue => Some(LibrarySection::Queue),
            _ => None,
        };
        if let Some(sec) = section {
            self.preload_section_artwork(sec, cx);
        } else {
            self.preload_non_section_page_artwork(cx);
        }
    }

    pub(crate) fn render_pagination_bar(
        &self,
        section: LibrarySection,
        window: PageWindow,
        loaded_len: usize,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let mode = self.section_view_mode(section);
        let options = page_size_options(mode);
        let min_option = options.first().copied().unwrap_or(24);
        if window.total_items <= min_option && window.total_pages <= 1 {
            return None;
        }

        let theme = &self.gui_theme;
        let prefix = section.id_prefix();
        let is_loading = self.loading_more_sections.contains(&section);
        let range_label = if window.total_items == 0 {
            "0 items".to_string()
        } else if is_loading && window.start >= loaded_len {
            format!(
                "Loading page {} of {}…",
                window.page_index + 1,
                window.total_pages
            )
        } else {
            format!(
                "Showing {}–{} of {}",
                window.start + 1,
                window.end,
                window.total_items
            )
        };

        let slots = pagination_button_slots(window.page_index, window.total_pages);
        let cur = window.page_index;
        let last = window.total_pages.saturating_sub(1);

        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .mt_3()
                .px_4()
                .py_2p5()
                .gap_3()
                .rounded(theme.radius_lg())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.text_muted())
                        .child(range_label),
                )
                .when(window.total_pages > 1, |bar| {
                    bar.child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("{prefix}-pg-first")))
                                    .xsmall()
                                    .ghost()
                                    .disabled(cur == 0)
                                    .label("«")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_section_page(section, 0, cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("{prefix}-pg-prev")))
                                    .xsmall()
                                    .outline()
                                    .disabled(cur == 0)
                                    .label("Prev")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_section_page(section, cur.saturating_sub(1), cx);
                                    })),
                            )
                            .children(slots.into_iter().enumerate().map(|(si, slot)| match slot {
                                PageSlot::Ellipsis => div()
                                    .px_1()
                                    .text_xs()
                                    .text_color(theme.text_muted())
                                    .child("…")
                                    .into_any_element(),
                                PageSlot::Page(p) => Button::new(SharedString::from(format!(
                                    "{prefix}-pg-num-{p}-{si}"
                                )))
                                .xsmall()
                                .ghost()
                                .selected(p == cur)
                                .label(format!("{}", p + 1))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_section_page(section, p, cx);
                                }))
                                .into_any_element(),
                            }))
                            .child(
                                Button::new(SharedString::from(format!("{prefix}-pg-next")))
                                    .xsmall()
                                    .outline()
                                    .disabled(cur >= last)
                                    .label("Next")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_section_page(section, (cur + 1).min(last), cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("{prefix}-pg-last")))
                                    .xsmall()
                                    .ghost()
                                    .disabled(cur >= last)
                                    .label("»")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_section_page(section, last, cx);
                                    })),
                            ),
                    )
                })
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.text_muted())
                                .mr_1()
                                .child("Per page:"),
                        )
                        .children(options.iter().copied().map(|opt| {
                            Button::new(SharedString::from(format!("{prefix}-ps-{opt}")))
                                .xsmall()
                                .ghost()
                                .selected(window.page_size == opt)
                                .label(format!("{opt}"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_section_page_size(section, opt, cx);
                                }))
                        })),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn render_inline_pager<F>(
        &self,
        id_prefix: &'static str,
        window: PageWindow,
        on_select: F,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement>
    where
        F: Fn(&mut Self, usize, &mut Context<Self>) + Clone + 'static,
    {
        if window.total_pages <= 1 {
            return None;
        }
        let theme = &self.gui_theme;
        let cur = window.page_index;
        let last = window.total_pages.saturating_sub(1);
        let on_prev = on_select.clone();
        let on_next = on_select.clone();
        let slots = pagination_button_slots(cur, window.total_pages);

        Some(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .mt_1()
                .px_3()
                .py_1p5()
                .gap_2()
                .rounded(theme.radius())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .justify_between()
                .items_center()
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.text_muted())
                        .child(format!(
                            "{}–{} of {} (Page {} / {})",
                            window.start + 1,
                            window.end,
                            window.total_items,
                            cur + 1,
                            window.total_pages
                        )),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-prev")))
                                .xsmall()
                                .outline()
                                .disabled(cur == 0)
                                .label("Prev")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    on_prev(this, cur.saturating_sub(1), cx);
                                })),
                        )
                        .children(slots.into_iter().enumerate().map(|(si, slot)| {
                            let on_p = on_select.clone();
                            match slot {
                                PageSlot::Ellipsis => div()
                                    .px_1()
                                    .text_xs()
                                    .text_color(theme.text_muted())
                                    .child("…")
                                    .into_any_element(),
                                PageSlot::Page(p) => Button::new(SharedString::from(format!(
                                    "{id_prefix}-p-{p}-{si}"
                                )))
                                .xsmall()
                                .ghost()
                                .selected(p == cur)
                                .label(format!("{}", p + 1))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    on_p(this, p, cx);
                                }))
                                .into_any_element(),
                            }
                        }))
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-next")))
                                .xsmall()
                                .outline()
                                .disabled(cur >= last)
                                .label("Next")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    on_next(this, (cur + 1).min(last), cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(crate) fn cached_album_art_map(&self) -> Arc<HashMap<String, String>> {
        let ver = self.snapshot_library_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, ref map)) = cache.album_art
            && g == ver
        {
            return Arc::clone(map);
        }
        let map = Arc::new(build_album_art_map(&self.snapshot.albums));
        cache.album_art = Some((ver, Arc::clone(&map)));
        map
    }

    pub(crate) fn cached_genres(&self) -> Arc<Vec<(String, usize)>> {
        let ver = self.snapshot_library_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, ref genres)) = cache.genres
            && g == ver
        {
            return Arc::clone(genres);
        }
        let genres = Arc::new(build_genre_counts(&self.snapshot.albums));
        cache.genres = Some((ver, Arc::clone(&genres)));
        genres
    }

    pub(crate) fn cached_album_order(&self) -> Arc<Vec<usize>> {
        let state = &self.view_prefs.albums;
        let ver = self.snapshot_library_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, f, d, s, ref order)) = cache.albums
            && g == ver
            && f == state.sort_field
            && d == state.sort_dir
            && s == state.random_seed
        {
            return Arc::clone(order);
        }
        let order = Arc::new(sort_album_indices(&self.snapshot.albums, state));
        cache.albums = Some((ver, state.sort_field, state.sort_dir, state.random_seed, Arc::clone(&order)));
        order
    }

    pub(crate) fn cached_artist_meta(&self) -> Arc<HashMap<String, ArtistSummaryMeta>> {
        let ver = self.snapshot_library_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, ref meta)) = cache.artist_meta
            && g == ver
        {
            return Arc::clone(meta);
        }
        let meta = Arc::new(build_artist_meta_map(&self.snapshot.albums));
        cache.artist_meta = Some((ver, Arc::clone(&meta)));
        meta
    }

    pub(crate) fn cached_artist_order(&self) -> (Arc<HashMap<String, ArtistSummaryMeta>>, Arc<Vec<usize>>) {
        let meta = self.cached_artist_meta();
        let state = &self.view_prefs.artists;
        let ver = self.snapshot_library_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, f, d, s, ref order)) = cache.artists
            && g == ver
            && f == state.sort_field
            && d == state.sort_dir
            && s == state.random_seed
        {
            return (meta, Arc::clone(order));
        }
        let order = Arc::new(sort_artist_indices(&self.snapshot.artists, &meta, state));
        cache.artists = Some((ver, state.sort_field, state.sort_dir, state.random_seed, Arc::clone(&order)));
        (meta, order)
    }

    pub(crate) fn cached_track_order(&self) -> Arc<Vec<usize>> {
        let state = &self.view_prefs.tracks;
        let ver = self.snapshot_library_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, f, d, s, ref order)) = cache.tracks
            && g == ver
            && f == state.sort_field
            && d == state.sort_dir
            && s == state.random_seed
        {
            return Arc::clone(order);
        }
        let order = Arc::new(sort_track_indices(&self.snapshot.tracks, state));
        cache.tracks = Some((ver, state.sort_field, state.sort_dir, state.random_seed, Arc::clone(&order)));
        order
    }

    pub(crate) fn cached_playlist_order(&self) -> Arc<Vec<usize>> {
        let state = &self.view_prefs.playlists;
        let ver = self.snapshot_library_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, f, d, s, ref order)) = cache.playlists
            && g == ver
            && f == state.sort_field
            && d == state.sort_dir
            && s == state.random_seed
        {
            return Arc::clone(order);
        }
        let order = Arc::new(sort_playlist_indices(&self.snapshot.playlists, state));
        cache.playlists = Some((ver, state.sort_field, state.sort_dir, state.random_seed, Arc::clone(&order)));
        order
    }

    pub(crate) fn cached_queue_order(&self) -> Arc<Vec<usize>> {
        let state = &self.view_prefs.queue;
        let ver = self.snapshot_queue_gen;
        let mut cache = self.sort_cache.borrow_mut();
        if let Some((g, f, d, s, ref order)) = cache.queue
            && g == ver
            && f == state.sort_field
            && d == state.sort_dir
            && s == state.random_seed
        {
            return Arc::clone(order);
        }
        let order = Arc::new(sort_queue_indices(&self.snapshot.active_queue, state));
        cache.queue = Some((ver, state.sort_field, state.sort_dir, state.random_seed, Arc::clone(&order)));
        order
    }

    pub(crate) fn preload_section_artwork(
        &mut self,
        section: LibrarySection,
        cx: &mut Context<Self>,
    ) {
        const MAX_NEW_PRELOAD_PER_CALL: usize = 200;
        let mut art_ids: Vec<String> = Vec::new();
        match section {
            LibrarySection::Albums => {
                let order = self.cached_album_order();
                let (start, end) = match self.view_prefs.albums.view_mode {
                    CollectionViewMode::CoverStage => {
                        let focus = self.view_prefs.albums.clamp_cover(order.len());
                        (focus.saturating_sub(8), (focus + 16).min(order.len()))
                    }
                    CollectionViewMode::List | CollectionViewMode::Grid => {
                        let win = self.section_page_window(LibrarySection::Albums, order.len());
                        (win.start.min(order.len()), win.end.min(order.len()))
                    }
                };
                for &i in &order[start..end] {
                    if let Some(ref aid) = self.snapshot.albums[i].artwork_id {
                        art_ids.push(aid.clone());
                    }
                }
            }
            LibrarySection::Artists => {
                let (meta, order) = self.cached_artist_order();
                let (start, end) = match self.view_prefs.artists.view_mode {
                    CollectionViewMode::CoverStage => {
                        let focus = self.view_prefs.artists.clamp_cover(order.len());
                        (focus.saturating_sub(8), (focus + 16).min(order.len()))
                    }
                    CollectionViewMode::List | CollectionViewMode::Grid => {
                        let win = self.section_page_window(LibrarySection::Artists, order.len());
                        (win.start.min(order.len()), win.end.min(order.len()))
                    }
                };
                let visible_artists: Vec<(resonance_core::Artist, Option<String>)> = order
                    [start..end]
                    .iter()
                    .map(|&i| {
                        let ar = self.snapshot.artists[i].clone();
                        let fb = meta.get(&ar.id).and_then(|m| m.artwork_id.clone());
                        (ar, fb)
                    })
                    .collect();
                for (artist, fallback_art) in visible_artists {
                    self.ensure_artist_photo_loaded(&artist, fallback_art.as_deref(), cx);
                }
            }
            LibrarySection::Tracks => {
                let order = self.cached_track_order();
                let album_art = self.cached_album_art_map();
                let (start, end) = match self.view_prefs.tracks.view_mode {
                    CollectionViewMode::CoverStage => {
                        let focus = self.view_prefs.tracks.clamp_cover(order.len());
                        (focus.saturating_sub(8), (focus + 16).min(order.len()))
                    }
                    CollectionViewMode::List | CollectionViewMode::Grid => {
                        let win = self.section_page_window(LibrarySection::Tracks, order.len());
                        (win.start.min(order.len()), win.end.min(order.len()))
                    }
                };
                for &i in &order[start..end] {
                    let tr = &self.snapshot.tracks[i];
                    if let Some(aid) = resolve_track_artwork_id(tr, &album_art) {
                        art_ids.push(aid.to_string());
                    }
                }
            }
            LibrarySection::Playlists => {
                let order = self.cached_playlist_order();
                let (start, end) = match self.view_prefs.playlists.view_mode {
                    CollectionViewMode::CoverStage => {
                        let focus = self.view_prefs.playlists.clamp_cover(order.len());
                        (focus.saturating_sub(8), (focus + 16).min(order.len()))
                    }
                    CollectionViewMode::List | CollectionViewMode::Grid => {
                        let win = self.section_page_window(LibrarySection::Playlists, order.len());
                        (win.start.min(order.len()), win.end.min(order.len()))
                    }
                };
                for &i in &order[start..end] {
                    if let Some(aid) = self.snapshot.playlists[i]
                        .artwork_id
                        .as_deref()
                        .filter(|s| !s.is_empty())
                    {
                        art_ids.push(aid.to_string());
                    }
                }
            }
            LibrarySection::Queue => {
                let order = self.cached_queue_order();
                let album_art = self.cached_album_art_map();
                let (start, end) = match self.view_prefs.queue.view_mode {
                    CollectionViewMode::CoverStage => {
                        let focus = self.view_prefs.queue.clamp_cover(order.len());
                        (focus.saturating_sub(8), (focus + 16).min(order.len()))
                    }
                    CollectionViewMode::List | CollectionViewMode::Grid => {
                        let win = self.section_page_window(LibrarySection::Queue, order.len());
                        (win.start.min(order.len()), win.end.min(order.len()))
                    }
                };
                for &i in &order[start..end] {
                    if let Some(aid) =
                        resolve_track_artwork_id(&self.snapshot.active_queue[i].track, &album_art)
                    {
                        art_ids.push(aid.to_string());
                    }
                }
            }
        }
        let mut started = 0usize;
        for aid in art_ids {
            if self.artwork_cache.contains_key(&aid) {
                self.touch_cached_artwork(&aid);
                continue;
            }
            if self.artwork_loading.contains(&aid) {
                continue;
            }
            self.ensure_artwork_loaded(&aid, cx);
            started += 1;
            if started >= MAX_NEW_PRELOAD_PER_CALL {
                break;
            }
        }
    }

    pub(crate) fn jump_queue_index(
        &mut self,
        zone_id: Option<String>,
        original_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(zid) = zone_id else {
            return;
        };
        let is_local = is_client_local_zone(&zid);
        let _op_epoch = self.begin_transport_op();
        self.last_previous_restart_at = None;
        self.active_seek_drag = None;
        self.synced_position_ms = 0;
        self.last_zone_sync_at = std::time::Instant::now();
        self.error_banner = None;
        let preview_track = self
            .snapshot
            .active_queue
            .get(original_index)
            .map(|q| q.track.clone());
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zid) {
            z.state.status = resonance_core::PlaybackStatus::Buffering;
            z.state.current_queue_index = Some(original_index);
            z.state.position_ms = 0;
            z.state.signal_path = None;
            if let Some(track) = preview_track {
                z.state.duration_ms = track.duration_ms;
                z.state.current_track = Some(track);
            }
        }
        self.sync_now_playing_context(cx);
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    local.start_queue_index(&zid, original_index, &client).await
                } else {
                    client.jump_queue(&zid, original_index).await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(Err(e)) = res
                    && !crate::app::is_superseded_track_load(&e)
                {
                    app.error_banner = Some(e.to_string());
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // Shared View Switcher & Sort Bar
    // -------------------------------------------------------------------------

    pub(crate) fn render_view_and_sort_bar<S: SortFieldOption>(
        &self,
        section: LibrarySection,
        state: &SectionViewState<S>,
        on_select_sort: impl Fn(&mut Self, S, &mut Context<Self>) + Copy + 'static,
        on_flip_or_reshuffle: impl Fn(&mut Self, &mut Context<Self>) + Copy + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let prefix = section.id_prefix();

        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .justify_between()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .rounded(theme.radius_lg())
            .bg(theme.card_bg())
            .border_1()
            .border_color(theme.border())
            // Sort field chips + direction / reshuffle button
            .child(
                h_flex()
                    .flex_1()
                    .min_w(rems(16.0))
                    .flex_wrap()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted())
                            .mr_1()
                            .child("Sort:"),
                    )
                    .children(S::all().iter().copied().enumerate().map(|(i, field)| {
                        let active = state.sort_field == field;
                        let label = if active && !field.is_random() {
                            let arrow = match state.sort_dir {
                                SortDirection::Asc => "↑",
                                SortDirection::Desc => "↓",
                            };
                            format!("{} {arrow}", field.label())
                        } else {
                            field.label().to_string()
                        };
                        div()
                            .id(SharedString::from(format!("{prefix}-sort-{i}")))
                            .px_2p5()
                            .py_1()
                            .rounded(theme.radius())
                            .cursor_pointer()
                            .text_xs()
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .bg(if active {
                                rgb(accent).opacity(0.20)
                            } else {
                                rgb(0x000000).opacity(0.0)
                            })
                            .border_1()
                            .border_color(if active {
                                rgb(accent).opacity(0.55)
                            } else {
                                theme.border()
                            })
                            .text_color(if active {
                                theme.text_primary()
                            } else {
                                theme.text_secondary()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                on_select_sort(this, field, cx);
                                this.preload_section_artwork(section, cx);
                            }))
                            .child(label)
                    }))
                    .child(
                        Button::new(SharedString::from(format!("{prefix}-sort-dir")))
                            .xsmall()
                            .outline()
                            .label(if state.sort_field.is_random() {
                                "Reshuffle"
                            } else {
                                state.sort_dir.badge()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                on_flip_or_reshuffle(this, cx);
                                this.preload_section_artwork(section, cx);
                            })),
                    ),
            )
            // View mode segmented switcher (List | Grid | Covers)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .p_1()
                    .rounded(theme.radius())
                    .bg(theme.card_elevated_bg())
                    .border_1()
                    .border_color(theme.border())
                    .children(CollectionViewMode::ALL.into_iter().map(|mode| {
                        let active = state.view_mode == mode;
                        div()
                            .id(SharedString::from(format!("{prefix}-view-{mode:?}")))
                            .px_2p5()
                            .py_1()
                            .rounded(theme.radius())
                            .cursor_pointer()
                            .text_xs()
                            .font_weight(if active {
                                FontWeight::SEMIBOLD
                            } else {
                                FontWeight::MEDIUM
                            })
                            .bg(if active {
                                rgb(accent).opacity(0.24)
                            } else {
                                rgb(0x000000).opacity(0.0)
                            })
                            .border_1()
                            .border_color(if active {
                                rgb(accent).opacity(0.6)
                            } else {
                                rgb(0x000000).opacity(0.0)
                            })
                            .text_color(if active {
                                theme.text_primary()
                            } else {
                                theme.text_secondary()
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_section_view_mode(section, mode, cx);
                            }))
                            .child(mode.label())
                    })),
            )
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Shared Artwork Thumbnail Tile
    // -------------------------------------------------------------------------

    pub(crate) fn render_cover_art_box(
        &self,
        artwork_id: Option<&str>,
        fallback_label: &str,
        accent_tint: u32,
        rounded_full: bool,
    ) -> AnyElement {
        let cached = artwork_id.and_then(|id| self.artwork_cache.get(id)).cloned();

        let base = div()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x161926))
            .flex()
            .items_center()
            .justify_center();

        let base = if rounded_full {
            base.rounded_full()
        } else {
            base
        };

        if let Some(image) = cached {
            base.child(img(image).size_full().object_fit(ObjectFit::Cover))
                .into_any_element()
        } else if rounded_full {
            let initial = fallback_label
                .chars()
                .find(|c| !c.is_whitespace())
                .unwrap_or('♪')
                .to_uppercase()
                .to_string();
            base.bg(rgb(accent_tint).opacity(0.18))
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(accent_tint))
                        .child(initial),
                )
                .into_any_element()
        } else {
            let palette = ArtworkPalette::from_seed(fallback_label);
            base.bg(linear_gradient(
                135.0,
                linear_color_stop(rgb(palette.dominant_hex), 0.0),
                linear_color_stop(rgb(palette.surface_hex), 1.0),
            ))
            .child(
                img(crate::branding::icon_image(false))
                    .size(relative(0.62))
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element()
        }
    }
}

// -------------------------------------------------------------------------
// Cover Stage Showcase (3D-style angled side covers + reflection + scrubber)
// -------------------------------------------------------------------------

/// Compute the visible slice `[start, end)` needed by Cover Stage around `focus_idx`.
/// Guarantees O(1) per-frame item construction (at most 15 items) even for 100k-item collections.
pub(crate) fn cover_stage_visible_range(
    total_len: usize,
    focus_idx: usize,
    expanded: bool,
) -> std::ops::Range<usize> {
    if total_len == 0 {
        return 0..0;
    }
    let focus = focus_idx.min(total_len - 1);
    if expanded {
        let start = focus.saturating_sub(3);
        let end = (focus + 4).min(total_len);
        start..end
    } else {
        let start = focus.saturating_sub(6);
        let end = (start + 15).min(total_len);
        start..end
    }
}

impl ResonanceApp {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_collection_cover_stage(
        &self,
        section: LibrarySection,
        total_len: usize,
        window_start: usize,
        window_items: &[CoverStageItem],
        focus_idx: usize,
        expanded: bool,
        empty_message: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let prefix = section.id_prefix();

        let item_at = |global_idx: usize| -> Option<&CoverStageItem> {
            global_idx
                .checked_sub(window_start)
                .and_then(|rel| window_items.get(rel))
        };

        let len = total_len;
        let focus = if len == 0 { 0 } else { focus_idx.min(len - 1) };
        let Some(active) = (len > 0).then(|| item_at(focus)).flatten() else {
            return div()
                .w_full()
                .p_8()
                .rounded(theme.radius_lg())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.text_muted())
                        .child(empty_message.to_string()),
                )
                .into_any_element();
        };

        let hero_size = if expanded { 19.0_f32 } else { 14.0_f32 };
        let stage_height = if expanded { 25.0_f32 } else { 18.0_f32 };

        // Side covers: up to 3 sleeves on each side with progressive perspective compression
        let left_offsets: [isize; 3] = [-3, -2, -1];
        let right_offsets: [isize; 3] = [1, 2, 3];

        let render_side_cover = |offset: isize, cx: &mut Context<Self>| -> Option<AnyElement> {
            let target = focus as isize + offset;
            if target < 0 || target >= len as isize {
                return None;
            }
            let target_idx = target as usize;
            let item = item_at(target_idx)?;
            let dist = offset.unsigned_abs();
            let (h_rems, w_rems, shade_alpha, overlap_rems) = match (expanded, dist) {
                (true, 1) => (15.0_f32, 10.4_f32, 0.24_f32, -2.0_f32),
                (true, 2) => (12.2_f32, 7.2_f32, 0.44_f32, -1.8_f32),
                (true, _) => (9.8_f32, 4.8_f32, 0.64_f32, -1.5_f32),
                (false, 1) => (11.2_f32, 7.8_f32, 0.24_f32, -1.5_f32),
                (false, 2) => (9.0_f32, 5.4_f32, 0.44_f32, -1.4_f32),
                (false, _) => (7.2_f32, 3.6_f32, 0.64_f32, -1.2_f32),
            };

            let mut card = div()
                .id(SharedString::from(format!("{prefix}-cover-side-{offset}")))
                .relative()
                .w(rems(w_rems))
                .h(rems(h_rems))
                .flex_shrink_0()
                .rounded_md()
                .overflow_hidden()
                .border_1()
                .border_color(rgb(0xFFFFFF).opacity(0.14))
                .shadow_md()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_section_cover_index(section, target_idx, cx);
                }))
                .child(self.render_cover_art_box(
                    item.artwork_id.as_deref(),
                    &item.title,
                    accent,
                    false,
                ))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(rgb(0x000000).opacity(shade_alpha)),
                );

            if offset < 0 {
                card = card.mr(rems(overlap_rems));
            } else {
                card = card.ml(rems(overlap_rems));
            }
            Some(card.into_any_element())
        };

        let left_cards: Vec<AnyElement> = left_offsets
            .into_iter()
            .filter_map(|off| render_side_cover(off, cx))
            .collect();
        let right_cards: Vec<AnyElement> = right_offsets
            .into_iter()
            .filter_map(|off| render_side_cover(off, cx))
            .collect();

        // Hero cover click action
        let hero_action = active.action.clone();
        let hero_art_id = active.artwork_id.clone();
        let hero_title = active.title.clone();

        // Scrubber bar geometry (clickable proportional buckets up to 36 segments)
        let bucket_count = len.clamp(1, 36);
        let active_bucket = if len <= 1 {
            0
        } else {
            ((focus * (bucket_count - 1)) + (len - 1) / 2) / (len - 1)
        };

        let action_buttons = self.render_collection_cover_stage_actions(prefix, &active.action, cx);

        // Build main reflective stage
        let stage = v_flex()
            .w_full()
            .min_w_0()
            .rounded(theme.radius_lg())
            .overflow_hidden()
            .bg(rgb(0x090A10).opacity(0.92))
            .border_1()
            .border_color(theme.border())
            // Upper stage: fanned covers with hero centerpiece
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(rems(stage_height))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .px_4()
                    // Subtle accent halo behind hero sleeve
                    .child(
                        div()
                            .absolute()
                            .w(rems(hero_size + 7.0))
                            .h(rems(hero_size + 4.0))
                            .rounded_full()
                            .bg(rgb(accent).opacity(0.11)),
                    )
                    // Horizontal cover fan row
                    .child(
                        h_flex()
                            .items_center()
                            .justify_center()
                            .children(left_cards)
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "{prefix}-cover-hero-{focus}-{}",
                                        active.id
                                    )))
                                    .relative()
                                    .w(rems(hero_size))
                                    .h(rems(hero_size))
                                    .flex_shrink_0()
                                    .rounded_lg()
                                    .overflow_hidden()
                                    .border_2()
                                    .border_color(if active.is_playing {
                                        rgb(accent)
                                    } else {
                                        rgb(0xFFFFFF).opacity(0.32)
                                    })
                                    .shadow_lg()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.trigger_cover_primary_action(&hero_action, cx);
                                    }))
                                    .child(self.render_cover_art_box(
                                        hero_art_id.as_deref(),
                                        &hero_title,
                                        accent,
                                        false,
                                    ))
                                    .when_some(active.badge.clone(), |el, badge| {
                                        let hi = active.badge_highlight;
                                        el.child(
                                            div()
                                                .absolute()
                                                .bottom(px(8.0))
                                                .right(px(8.0))
                                                .px_2()
                                                .py_0p5()
                                                .rounded_sm()
                                                .bg(if hi {
                                                    rgb(0x451a03).opacity(0.92)
                                                } else {
                                                    rgb(0x090a10).opacity(0.84)
                                                })
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if hi {
                                                    rgb(0xfbbf24)
                                                } else {
                                                    rgb(0xe2e8f0)
                                                })
                                                .child(badge),
                                        )
                                    }),
                            )
                            .children(right_cards),
                    ),
            )
            // Reflective floor & centered caption + actions
            .child(
                div()
                    .relative()
                    .w_full()
                    .px_6()
                    .pt_3()
                    .pb_4()
                    .bg(rgb(0x050609).opacity(0.96))
                    .border_t_1()
                    .border_color(rgb(0xFFFFFF).opacity(0.08))
                    // Subtle reflective sheen beneath hero cover
                    .child(
                        div()
                            .w(rems(hero_size))
                            .h(px(3.0))
                            .mx_auto()
                            .mb_3()
                            .rounded_full()
                            .bg(rgb(accent).opacity(0.28)),
                    )
                    .child(
                        v_flex()
                            .w_full()
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(0xF8FAFC))
                                    .child(truncate(&active.title, 64)),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(rgb(0xCBD5E1))
                                    .child(truncate(&active.subtitle, 72)),
                            )
                            .when(!active.meta_line.is_empty(), |col| {
                                col.child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0x94A3B8))
                                        .child(active.meta_line.clone()),
                                )
                            })
                            .child(
                                h_flex()
                                    .mt_2()
                                    .flex_wrap()
                                    .justify_center()
                                    .items_center()
                                    .gap_2()
                                    .children(action_buttons),
                            ),
                    )
                    // Scrubber track bar + prev/next + expand toggle (bottom-right)
                    .child(
                        h_flex()
                            .w_full()
                            .mt_4()
                            .items_center()
                            .gap_3()
                            .child(
                                Button::new(SharedString::from(format!("{prefix}-cover-prev")))
                                    .xsmall()
                                    .outline()
                                    .disabled(focus == 0)
                                    .label("◀")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if focus > 0 {
                                            this.set_section_cover_index(section, focus - 1, cx);
                                        }
                                    })),
                            )
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w(rems(10.0))
                                    .h(px(18.0))
                                    .px_1()
                                    .rounded_full()
                                    .bg(rgb(0x161926))
                                    .border_1()
                                    .border_color(rgb(0xFFFFFF).opacity(0.14))
                                    .items_center()
                                    .gap_0p5()
                                    .children((0..bucket_count).map(|b| {
                                        let is_thumb = b == active_bucket;
                                        let target_idx = if bucket_count <= 1 {
                                            0
                                        } else {
                                            (b * (len - 1)) / (bucket_count - 1)
                                        };
                                        div()
                                            .id(SharedString::from(format!(
                                                "{prefix}-cover-scrub-{b}"
                                            )))
                                            .flex_1()
                                            .h(if is_thumb { px(10.0) } else { px(6.0) })
                                            .rounded_full()
                                            .cursor_pointer()
                                            .bg(if is_thumb {
                                                rgb(accent)
                                            } else {
                                                rgb(0xFFFFFF).opacity(0.08)
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_section_cover_index(
                                                    section, target_idx, cx,
                                                );
                                            }))
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("{prefix}-cover-next")))
                                    .xsmall()
                                    .outline()
                                    .disabled(focus + 1 >= len)
                                    .label("▶")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if focus + 1 < len {
                                            this.set_section_cover_index(section, focus + 1, cx);
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_family(theme.mono_font())
                                    .text_color(rgb(0x94A3B8))
                                    .child(format!("{} / {}", focus + 1, len)),
                            )
                            .child(
                                Button::new(SharedString::from(format!("{prefix}-cover-expand")))
                                    .xsmall()
                                    .outline()
                                    .tooltip(if expanded {
                                        "Compact cover stage"
                                    } else {
                                        "Expand cover stage"
                                    })
                                    .label(if expanded { "⤡" } else { "⤢" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_section_cover_expanded(section, cx);
                                    })),
                            ),
                    ),
            );

        // When not expanded, also render a compact synchronized index strip below the stage
        if expanded {
            stage.into_any_element()
        } else {
            let strip_start = focus.saturating_sub(6);
            let strip_end = (strip_start + 15).min(len);
            v_flex()
                .w_full()
                .min_w_0()
                .gap_3()
                .child(stage)
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .gap_1()
                        .children((strip_start..strip_end).filter_map(|i| {
                            let item = item_at(i)?;
                            let is_sel = i == focus;
                            let act = item.action.clone();
                            Some(
                                h_flex()
                                    .id(SharedString::from(format!("{prefix}-cover-row-{i}")))
                                    .w_full()
                                    .min_w_0()
                                    .px_3()
                                    .py_2()
                                    .gap_3()
                                    .rounded(theme.radius())
                                    .cursor_pointer()
                                    .bg(if is_sel {
                                        rgb(accent).opacity(0.16)
                                    } else {
                                        theme.card_bg()
                                    })
                                    .border_1()
                                    .border_color(if is_sel {
                                        rgb(accent).opacity(0.6)
                                    } else {
                                        theme.border()
                                    })
                                    .justify_between()
                                    .items_center()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_section_cover_index(section, i, cx);
                                    }))
                                    .child(
                                        h_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_3()
                                            .items_center()
                                            .child(
                                                div()
                                                    .w(rems(2.0))
                                                    .text_xs()
                                                    .font_family(theme.mono_font())
                                                    .text_color(if is_sel {
                                                        rgb(accent)
                                                    } else {
                                                        theme.text_muted()
                                                    })
                                                    .child(format!("{:02}", i + 1)),
                                            )
                                            .child(
                                                div()
                                                    .size(rems(2.25))
                                                    .flex_shrink_0()
                                                    .rounded_sm()
                                                    .overflow_hidden()
                                                    .child(self.render_cover_art_box(
                                                        item.artwork_id.as_deref(),
                                                        &item.title,
                                                        accent,
                                                        false,
                                                    )),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(if is_sel {
                                                                FontWeight::SEMIBOLD
                                                            } else {
                                                                FontWeight::MEDIUM
                                                            })
                                                            .text_color(theme.text_primary())
                                                            .child(truncate(&item.title, 48)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(theme.text_muted())
                                                            .child(truncate(&item.subtitle, 56)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_shrink_0()
                                            .items_center()
                                            .gap_2()
                                            .when_some(item.badge.clone(), |r, b| {
                                                r.child(
                                                    div()
                                                        .px_2()
                                                        .py_0p5()
                                                        .rounded_sm()
                                                        .bg(theme.card_elevated_bg())
                                                        .text_xs()
                                                        .text_color(theme.text_secondary())
                                                        .child(b),
                                                )
                                            })
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "{prefix}-cover-row-go-{i}"
                                                )))
                                                .xsmall()
                                                .primary()
                                                .label(match act {
                                                    CoverStageAction::Artist { .. } => "Open",
                                                    _ => "Play",
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.trigger_cover_primary_action(&act, cx);
                                                })),
                                            ),
                                    ),
                            )
                        })),
                )
                .into_any_element()
        }
    }

    fn trigger_cover_primary_action(
        &mut self,
        action: &CoverStageAction,
        cx: &mut Context<Self>,
    ) {
        match action {
            CoverStageAction::Album { album_id, .. } => {
                self.play_album_now(album_id.clone(), 0, cx);
            }
            CoverStageAction::Artist { artist_id } => {
                self.open_artist(artist_id.clone(), cx);
            }
            CoverStageAction::Track { track_id, .. } => {
                self.play_track_now(track_id.clone(), cx);
            }
            CoverStageAction::Playlist { playlist_id } => {
                self.play_playlist_now(playlist_id.clone(), 0, false, cx);
            }
            CoverStageAction::QueueItem {
                original_index,
                zone_id,
            } => {
                self.jump_queue_index(zone_id.clone(), *original_index, cx);
            }
        }
    }

    fn render_collection_cover_stage_actions(
        &self,
        prefix: &str,
        action: &CoverStageAction,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        match action {
            CoverStageAction::Album { album_id, title } => {
                let play_id = album_id.clone();
                let open_id = album_id.clone();
                let pl_id = album_id.clone();
                let pl_title = title.clone();
                vec![
                    Button::new(SharedString::from(format!("{prefix}-stage-play")))
                        .small()
                        .primary()
                        .label("Play Album")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.play_album_now(play_id.clone(), 0, cx);
                        }))
                        .into_any_element(),
                    Button::new(SharedString::from(format!("{prefix}-stage-open")))
                        .small()
                        .outline()
                        .label("View Tracks")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_album(open_id.clone(), cx);
                        }))
                        .into_any_element(),
                    Button::new(SharedString::from(format!("{prefix}-stage-pl")))
                        .small()
                        .outline()
                        .label("+ Playlist")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.playlist_picker_target = Some(PlaylistPickerTarget::Album {
                                album_id: pl_id.clone(),
                                label: format!("Album: {pl_title}"),
                            });
                            cx.notify();
                        }))
                        .into_any_element(),
                ]
            }
            CoverStageAction::Artist { artist_id } => {
                let open_id = artist_id.clone();
                vec![
                    Button::new(SharedString::from(format!("{prefix}-stage-artist")))
                        .small()
                        .primary()
                        .label("View Albums")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_artist(open_id.clone(), cx);
                        }))
                        .into_any_element(),
                ]
            }
            CoverStageAction::Track { track_id, title } => {
                let t_play = track_id.clone();
                let t_next = track_id.clone();
                let t_q = track_id.clone();
                let t_pl = track_id.clone();
                let t_title = title.clone();
                vec![
                    Button::new(SharedString::from(format!("{prefix}-stage-tr-play")))
                        .small()
                        .primary()
                        .label("Play Track")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.play_track_now(t_play.clone(), cx);
                        }))
                        .into_any_element(),
                    Button::new(SharedString::from(format!("{prefix}-stage-tr-next")))
                        .small()
                        .outline()
                        .label("Play Next")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.enqueue_track(t_next.clone(), true, cx);
                        }))
                        .into_any_element(),
                    Button::new(SharedString::from(format!("{prefix}-stage-tr-q")))
                        .small()
                        .outline()
                        .label("+ Queue")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.enqueue_track(t_q.clone(), false, cx);
                        }))
                        .into_any_element(),
                    Button::new(SharedString::from(format!("{prefix}-stage-tr-pl")))
                        .small()
                        .outline()
                        .label("+ Playlist")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.playlist_picker_target = Some(PlaylistPickerTarget::Track {
                                track_id: t_pl.clone(),
                                label: t_title.clone(),
                            });
                            cx.notify();
                        }))
                        .into_any_element(),
                ]
            }
            CoverStageAction::Playlist { playlist_id } => {
                let p_play = playlist_id.clone();
                let p_shuf = playlist_id.clone();
                let p_open = playlist_id.clone();
                vec![
                    Button::new(SharedString::from(format!("{prefix}-stage-pl-play")))
                        .small()
                        .primary()
                        .label("Play")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.play_playlist_now(p_play.clone(), 0, false, cx);
                        }))
                        .into_any_element(),
                    Button::new(SharedString::from(format!("{prefix}-stage-pl-shuf")))
                        .small()
                        .outline()
                        .label("Shuffle")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.play_playlist_now(p_shuf.clone(), 0, true, cx);
                        }))
                        .into_any_element(),
                    Button::new(SharedString::from(format!("{prefix}-stage-pl-open")))
                        .small()
                        .outline()
                        .label("Open")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_playlist(p_open.clone(), cx);
                        }))
                        .into_any_element(),
                ]
            }
            CoverStageAction::QueueItem {
                original_index,
                zone_id,
            } => {
                let orig = *original_index;
                let zid = zone_id.clone();
                vec![
                    Button::new(SharedString::from(format!("{prefix}-stage-q-play")))
                        .small()
                        .primary()
                        .label("Jump & Play")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.jump_queue_index(zid.clone(), orig, cx);
                        }))
                        .into_any_element(),
                ]
            }
        }
    }

    // -------------------------------------------------------------------------
    // Section Renderers: Albums, Artists, Tracks, Playlists, Queue
    // -------------------------------------------------------------------------

    pub(crate) fn render_albums_collection(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.view_prefs.albums;
        let order = self.cached_album_order();
        let loaded = order.len();
        let win = self.section_page_window(LibrarySection::Albums, loaded);
        let slice_start = win.start.min(loaded);
        let slice_end = win.end.min(loaded);
        let sorted: Vec<Album> = order[slice_start..slice_end]
            .iter()
            .map(|&i| self.snapshot.albums[i].clone())
            .collect();

        match state.view_mode {
            CollectionViewMode::Grid => {
                let footer = self.render_pagination_bar(LibrarySection::Albums, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(self.render_album_cards(&sorted, cx))
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }
            CollectionViewMode::List => {
                let footer = self.render_pagination_bar(LibrarySection::Albums, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(self.render_album_list_rows(&sorted, cx))
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }
            CollectionViewMode::CoverStage => {
                let total_len = order.len();
                let focus = state.clamp_cover(total_len);
                let vis = cover_stage_visible_range(total_len, focus, state.cover_expanded);
                let items: Vec<CoverStageItem> = order[vis.clone()]
                    .iter()
                    .map(|&i| &self.snapshot.albums[i])
                    .map(|al| {
                        let badge = al.format_badge();
                        let is_hires = al.max_bit_depth.unwrap_or(16) > 16
                            || al.max_sample_rate.unwrap_or(44_100) > 48_000;
                        let year = format_release_year(al.release_date.as_deref());
                        let artist = al
                            .album_artist_name
                            .as_deref()
                            .unwrap_or("Unknown Artist");
                        let subtitle = match year {
                            Some(y) => format!("{artist} · {y}"),
                            None => artist.to_string(),
                        };
                        let dur = fmt_ms(al.total_duration_ms.max(0) as u64);
                        let tr_word = if al.track_count == 1 { "track" } else { "tracks" };
                        CoverStageItem {
                            id: al.id.clone(),
                            title: al.title.clone(),
                            subtitle,
                            meta_line: format!("{} {tr_word} · {}", al.track_count, dur),
                            badge: (!badge.is_empty()).then_some(badge),
                            badge_highlight: is_hires,
                            artwork_id: al.artwork_id.clone(),
                            is_playing: false,
                            action: CoverStageAction::Album {
                                album_id: al.id.clone(),
                                title: al.title.clone(),
                            },
                        }
                    })
                    .collect();
                self.render_collection_cover_stage(
                    LibrarySection::Albums,
                    total_len,
                    vis.start,
                    &items,
                    focus,
                    state.cover_expanded,
                    "No albums in your library yet. Add a music folder or source in Settings.",
                    cx,
                )
            }
        }
    }

    fn render_album_list_rows(&self, albums: &[Album], cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let hover_bg = theme.card_elevated_bg();

        if albums.is_empty() {
            return self.render_album_cards(albums, cx).into_any_element();
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .children(albums.iter().map(|album| {
                let play_id = album.id.clone();
                let open_id = album.id.clone();
                let pl_id = album.id.clone();
                let pl_title = album.title.clone();
                let badge = album.format_badge();
                let is_hires = album.max_bit_depth.unwrap_or(16) > 16
                    || album.max_sample_rate.unwrap_or(44_100) > 48_000;
                let year = format_release_year(album.release_date.as_deref());
                let dur = fmt_ms(album.total_duration_ms.max(0) as u64);
                let artist = album
                    .album_artist_name
                    .as_deref()
                    .unwrap_or("Unknown Artist");
                let tr_word = if album.track_count == 1 { "track" } else { "tracks" };
                let sub = match year {
                    Some(y) => format!("{artist} · {y} · {} {tr_word} · {dur}", album.track_count),
                    None => format!("{artist} · {} {tr_word} · {dur}", album.track_count),
                };

                h_flex()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .gap_3()
                    .rounded(theme.radius())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .hover(move |s| s.border_color(rgb(accent).opacity(0.55)).bg(hover_bg))
                    .justify_between()
                    .items_center()
                    .child(
                        h_flex()
                            .id(SharedString::from(format!("al-list-open-{}", album.id)))
                            .flex_1()
                            .min_w_0()
                            .gap_3()
                            .items_center()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_album(open_id.clone(), cx);
                            }))
                            .child(
                                div()
                                    .size(rems(3.0))
                                    .flex_shrink_0()
                                    .rounded_md()
                                    .overflow_hidden()
                                    .child(self.render_cover_art_box(
                                        album.artwork_id.as_deref(),
                                        &album.title,
                                        accent,
                                        false,
                                    )),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(album.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child(sub),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap_2()
                            .when(!badge.is_empty(), |r| {
                                r.child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_sm()
                                        .bg(if is_hires {
                                            rgb(0x451a03).opacity(0.92)
                                        } else {
                                            rgb(0x23193b)
                                        })
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(if is_hires {
                                            rgb(0xfbbf24)
                                        } else {
                                            rgb(0xd8b4fe)
                                        })
                                        .child(badge),
                                )
                            })
                            .child(
                                Button::new(SharedString::from(format!("al-list-play-{}", album.id)))
                                    .xsmall()
                                    .primary()
                                    .label("Play")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_album_now(play_id.clone(), 0, cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("al-list-pl-{}", album.id)))
                                    .xsmall()
                                    .ghost()
                                    .label("+Playlist")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.playlist_picker_target =
                                            Some(PlaylistPickerTarget::Album {
                                                album_id: pl_id.clone(),
                                                label: format!("Album: {pl_title}"),
                                            });
                                        cx.notify();
                                    })),
                            ),
                    )
            }))
            .into_any_element()
    }

    pub(crate) fn render_artists_collection(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let hover_bg = theme.card_elevated_bg();
        let state = &self.view_prefs.artists;
        let (meta, order) = self.cached_artist_order();
        let loaded = order.len();
        let win = self.section_page_window(LibrarySection::Artists, loaded);
        let slice_start = win.start.min(loaded);
        let slice_end = win.end.min(loaded);

        if order.is_empty() {
            return div()
                .w_full()
                .p_6()
                .rounded(theme.radius_lg())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.text_muted())
                        .child("No artists indexed yet. Add a music folder or source in Settings."),
                )
                .into_any_element();
        }

        match state.view_mode {
            CollectionViewMode::List => {
                let visible = &order[slice_start..slice_end];
                let footer = self.render_pagination_bar(LibrarySection::Artists, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .children(visible.iter().map(|&idx| {
                        let artist = &self.snapshot.artists[idx];
                        let aid = artist.id.clone();
                        let am = meta.get(&artist.id);
                        let year_note = am
                            .and_then(|m| {
                                m.latest_release.map(|(y, _, _)| format!(" · Latest: {y}"))
                            })
                            .unwrap_or_default();
                        let alb_word = if artist.album_count == 1 {
                            "album"
                        } else {
                            "albums"
                        };
                        let tr_word = if artist.track_count == 1 {
                            "track"
                        } else {
                            "tracks"
                        };
                        h_flex()
                            .id(SharedString::from(format!("open-ar-row-{}", artist.id)))
                            .w_full()
                            .min_w_0()
                            .p_3()
                            .gap_3()
                            .rounded(theme.radius())
                            .bg(theme.card_bg())
                            .border_1()
                            .border_color(theme.border())
                            .cursor_pointer()
                            .hover(move |s| {
                                s.border_color(rgb(accent).opacity(0.6)).bg(hover_bg)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_artist(aid.clone(), cx);
                            }))
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_3()
                                    .items_center()
                                    .child(
                                        div()
                                            .size(rems(2.75))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .overflow_hidden()
                                            .child({
                                                let art_key = self.resolved_artist_artwork_key(
                                                    artist,
                                                    am.and_then(|m| m.artwork_id.as_deref()),
                                                );
                                                self.render_cover_art_box(
                                                    art_key.as_deref(),
                                                    &artist.name,
                                                    accent,
                                                    true,
                                                )
                                            }),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_primary())
                                                    .child(artist.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.text_muted())
                                                    .child(format!(
                                                        "{} {alb_word} · {} {tr_word}{}",
                                                        artist.album_count,
                                                        artist.track_count,
                                                        year_note
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.text_muted())
                                    .px_1()
                                    .child("›"),
                            )
                    }))
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }

            CollectionViewMode::Grid => {
                let visible = &order[slice_start..slice_end];
                let footer = self.render_pagination_bar(LibrarySection::Artists, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child({
                        let grid = self.responsive_grid(11.5);
                        let avatar_px = (grid.art_side_px * 0.80).clamp(96.0, 200.0);
                        div()
                            .w_full()
                            .min_w_0()
                            .grid()
                            .grid_cols(grid.cols)
                            .gap_4()
                            .children(visible.iter().map(|&idx| {
                                let artist = &self.snapshot.artists[idx];
                                let aid = artist.id.clone();
                                let am = meta.get(&artist.id);
                                let art_key = self.resolved_artist_artwork_key(
                                    artist,
                                    am.and_then(|m| m.artwork_id.as_deref()),
                                );
                                let alb_word = if artist.album_count == 1 {
                                    "album"
                                } else {
                                    "albums"
                                };
                                let tr_word = if artist.track_count == 1 {
                                    "track"
                                } else {
                                    "tracks"
                                };
                                div()
                                    .id(SharedString::from(format!("open-ar-grid-{}", artist.id)))
                                    .w_full()
                                    .min_w_0()
                                    .p_3()
                                    .rounded(theme.radius_lg())
                                    .bg(theme.card_bg())
                                    .border_1()
                                    .border_color(theme.border())
                                    .cursor_pointer()
                                    .hover(move |s| {
                                        s.border_color(rgb(accent).opacity(0.65)).bg(hover_bg)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_artist(aid.clone(), cx);
                                    }))
                                    .child(
                                        v_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .size(px(avatar_px))
                                                    .rounded_full()
                                                    .overflow_hidden()
                                                    .border_1()
                                                    .border_color(theme.border())
                                                    .child(self.render_cover_art_box(
                                                        art_key.as_deref(),
                                                        &artist.name,
                                                        accent,
                                                        true,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_primary())
                                                    .child(truncate(&artist.name, 22)),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.text_muted())
                                                    .child(format!(
                                                        "{} {alb_word} · {} {tr_word}",
                                                        artist.album_count, artist.track_count
                                                    )),
                                            ),
                                    )
                            }))
                    })
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }

            CollectionViewMode::CoverStage => {
                let total_len = order.len();
                let focus = state.clamp_cover(total_len);
                let vis = cover_stage_visible_range(total_len, focus, state.cover_expanded);
                let items: Vec<CoverStageItem> = order[vis.clone()]
                    .iter()
                    .map(|&idx| {
                        let artist = &self.snapshot.artists[idx];
                        let am = meta.get(&artist.id);
                        let art_key = self.resolved_artist_artwork_key(
                            artist,
                            am.and_then(|m| m.artwork_id.as_deref()),
                        );
                        let latest = am
                            .and_then(|m| m.latest_release.map(|(y, _, _)| format!("Latest release: {y}")))
                            .unwrap_or_default();
                        CoverStageItem {
                            id: artist.id.clone(),
                            title: artist.name.clone(),
                            subtitle: format!(
                                "{} album(s) · {} track(s)",
                                artist.album_count, artist.track_count
                            ),
                            meta_line: latest,
                            badge: Some(format!("{} albums", artist.album_count)),
                            badge_highlight: false,
                            artwork_id: art_key,
                            is_playing: false,
                            action: CoverStageAction::Artist {
                                artist_id: artist.id.clone(),
                            },
                        }
                    })
                    .collect();
                self.render_collection_cover_stage(
                    LibrarySection::Artists,
                    total_len,
                    vis.start,
                    &items,
                    focus,
                    state.cover_expanded,
                    "No artists indexed yet.",
                    cx,
                )
            }
        }
    }

    pub(crate) fn render_tracks_collection(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let hover_bg = theme.card_elevated_bg();
        let state = &self.view_prefs.tracks;
        let order = self.cached_track_order();
        let loaded = order.len();
        let win = self.section_page_window(LibrarySection::Tracks, loaded);
        let slice_start = win.start.min(loaded);
        let slice_end = win.end.min(loaded);
        let visible_sorted: Vec<Track> = order[slice_start..slice_end]
            .iter()
            .map(|&i| self.snapshot.tracks[i].clone())
            .collect();

        if win.total_items == 0 {
            return div()
                .w_full()
                .p_6()
                .rounded(theme.radius_lg())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.text_muted())
                        .child("No tracks indexed yet. Add a music folder or source in Settings."),
                )
                .into_any_element();
        }

        match state.view_mode {
            CollectionViewMode::List => {
                let footer = self.render_pagination_bar(LibrarySection::Tracks, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(self.render_track_rows(&visible_sorted, None, cx))
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }
            CollectionViewMode::Grid => {
                let grid = self.responsive_grid(11.5);
                let album_art = self.cached_album_art_map();
                let footer = self.render_pagination_bar(LibrarySection::Tracks, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .grid()
                            .grid_cols(grid.cols)
                            .gap_4()
                            .children(visible_sorted.iter().enumerate().map(|(idx, track)| {
                                let tid_card = track.id.clone();
                                let tid_play = track.id.clone();
                                let tid_q = track.id.clone();
                                let tid_pl = track.id.clone();
                                let title_pl = track.title.clone();
                                let is_hires = track.bit_depth > 16 || track.sample_rate > 48_000;
                                let art_id = resolve_track_artwork_id(track, &album_art);

                                div()
                                    .w_full()
                                    .min_w_0()
                                    .p_3()
                                    .rounded(theme.radius_lg())
                                    .bg(theme.card_bg())
                                    .border_1()
                                    .border_color(theme.border())
                                    .hover(move |s| {
                                        s.border_color(rgb(accent).opacity(0.65)).bg(hover_bg)
                                    })
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .id(SharedString::from(format!(
                                                        "tr-grid-open-{}-{idx}",
                                                        track.id
                                                    )))
                                                    .gap_2()
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.play_track_now(tid_card.clone(), cx);
                                                    }))
                                                    .child(
                                                        div()
                                                            .relative()
                                                            .w_full()
                                                            .h(px(grid.art_side_px))
                                                            .rounded_md()
                                                            .overflow_hidden()
                                                            .child(self.render_cover_art_box(
                                                                art_id,
                                                                track_palette_seed(track),
                                                                accent,
                                                                false,
                                                            ))
                                                            .child(
                                                                div()
                                                                    .absolute()
                                                                    .bottom(px(6.0))
                                                                    .right(px(6.0))
                                                                    .px_1p5()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(if is_hires {
                                                                        rgb(0x451a03).opacity(0.92)
                                                                    } else {
                                                                        rgb(0x0f1018).opacity(0.84)
                                                                    })
                                                                    .text_xs()
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(if is_hires {
                                                                        rgb(0xfbbf24)
                                                                    } else {
                                                                        rgb(0xd8b4fe)
                                                                    })
                                                                    .child(track.format_duration()),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(theme.text_primary())
                                                            .child(truncate(&track.title, 22)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(theme.text_muted())
                                                            .child(truncate(
                                                                track
                                                                    .artist_name
                                                                    .as_deref()
                                                                    .unwrap_or("Unknown Artist"),
                                                                24,
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .gap_1p5()
                                                    .mt_1()
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "tr-grid-play-{}-{idx}",
                                                            track.id
                                                        )))
                                                        .xsmall()
                                                        .primary()
                                                        .label("Play")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.play_track_now(
                                                                    tid_play.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "tr-grid-q-{}-{idx}",
                                                            track.id
                                                        )))
                                                        .xsmall()
                                                        .ghost()
                                                        .label("+Q")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.enqueue_track(
                                                                    tid_q.clone(),
                                                                    false,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "tr-grid-pl-{}-{idx}",
                                                            track.id
                                                        )))
                                                        .xsmall()
                                                        .ghost()
                                                        .label("+PL")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.playlist_picker_target = Some(
                                                                    PlaylistPickerTarget::Track {
                                                                        track_id: tid_pl.clone(),
                                                                        label: title_pl.clone(),
                                                                    },
                                                                );
                                                                cx.notify();
                                                            },
                                                        )),
                                                    ),
                                            ),
                                    )
                            })),
                    )
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }

            CollectionViewMode::CoverStage => {
                let album_art = self.cached_album_art_map();
                let total_len = order.len();
                let focus = state.clamp_cover(total_len);
                let vis = cover_stage_visible_range(total_len, focus, state.cover_expanded);
                let items: Vec<CoverStageItem> = order[vis.clone()]
                    .iter()
                    .map(|&i| &self.snapshot.tracks[i])
                    .map(|tr| {
                        let artist = tr.artist_name.as_deref().unwrap_or("Unknown Artist");
                        let album = tr.album_title.as_deref().unwrap_or("Unknown Album");
                        let year = tr.year.map(|y| format!(" · {y}")).unwrap_or_default();
                        let is_hires = tr.bit_depth > 16 || tr.sample_rate > 48_000;
                        CoverStageItem {
                            id: tr.id.clone(),
                            title: tr.title.clone(),
                            subtitle: format!("{artist} — {album}{year}"),
                            meta_line: format!("{} · {}", tr.format_badge(), tr.format_duration()),
                            badge: Some(tr.format_badge()),
                            badge_highlight: is_hires,
                            artwork_id: resolve_track_artwork_id(tr, &album_art)
                                .map(str::to_string),
                            is_playing: false,
                            action: CoverStageAction::Track {
                                track_id: tr.id.clone(),
                                title: tr.title.clone(),
                            },
                        }
                    })
                    .collect();
                self.render_collection_cover_stage(
                    LibrarySection::Tracks,
                    total_len,
                    vis.start,
                    &items,
                    focus,
                    state.cover_expanded,
                    "No tracks indexed yet.",
                    cx,
                )
            }
        }
    }

    pub(crate) fn render_playlists_collection(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let hover_bg = theme.card_elevated_bg();
        let state = &self.view_prefs.playlists;
        let order = self.cached_playlist_order();
        let loaded = order.len();
        let win = self.section_page_window(LibrarySection::Playlists, loaded);
        let slice_start = win.start.min(loaded);
        let slice_end = win.end.min(loaded);

        if order.is_empty() {
            return div()
                .w_full()
                .p_5()
                .rounded(theme.radius_lg())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    div()
                        .text_size(theme.font_base())
                        .text_color(theme.text_muted())
                        .child("No playlists yet. Create one above, add tracks from your library, or import an M3U8 playlist below."),
                )
                .into_any_element();
        }

        match state.view_mode {
            CollectionViewMode::List => {
                let visible = &order[slice_start..slice_end];
                let footer =
                    self.render_pagination_bar(LibrarySection::Playlists, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .children(visible.iter().map(|&idx| {
                        let pl = &self.snapshot.playlists[idx];
                        let pid_open = pl.id.clone();
                        let pid_play = pl.id.clone();
                        let pid_shuffle = pl.id.clone();
                        let pid_del = pl.id.clone();
                        let origin = format_playlist_origin(pl.source.as_deref());
                        let tr_word = if pl.track_count == 1 { "track" } else { "tracks" };
                        let meta_line = if let Some(ref desc) = pl.description {
                            format!("{} • {} {tr_word} • {}", desc, pl.track_count, pl.format_duration())
                        } else {
                            format!("{} {tr_word} • {}", pl.track_count, pl.format_duration())
                        };

                        div()
                            .w_full()
                            .min_w_0()
                            .px_4()
                            .py_3()
                            .rounded(theme.radius_lg())
                            .bg(theme.card_bg())
                            .border_1()
                            .border_color(theme.border())
                            .hover(move |s| {
                                s.border_color(rgb(accent).opacity(0.55)).bg(hover_bg)
                            })
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .justify_between()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        h_flex()
                                            .id(SharedString::from(format!("pl-open-{}", pl.id)))
                                            .flex_1()
                                            .min_w(rems(14.0))
                                            .items_center()
                                            .gap_3()
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.open_playlist(pid_open.clone(), cx);
                                            }))
                                            .child(
                                                div()
                                                    .size(rems(2.75))
                                                    .flex_shrink_0()
                                                    .rounded_md()
                                                    .overflow_hidden()
                                                    .child(self.render_cover_art_box(
                                                        pl.artwork_id.as_deref(),
                                                        &pl.name,
                                                        accent,
                                                        false,
                                                    )),
                                            )
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_1()
                                                    .child(
                                                        h_flex()
                                                            .flex_wrap()
                                                            .items_center()
                                                            .gap_2()
                                                            .child(
                                                                div()
                                                                    .text_size(theme.font_base())
                                                                    .font_weight(
                                                                        FontWeight::SEMIBOLD,
                                                                    )
                                                                    .text_color(
                                                                        theme.text_primary(),
                                                                    )
                                                                    .child(pl.name.clone()),
                                                            )
                                                            .when_some(origin, |row, tag| {
                                                                let col_hex =
                                                                    source_badge_color(&tag);
                                                                row.child(
                                                                    div()
                                                                        .px_2()
                                                                        .py_0p5()
                                                                        .rounded(theme.radius())
                                                                        .bg(rgb(col_hex)
                                                                            .opacity(0.16))
                                                                        .text_size(
                                                                            theme.font_small(),
                                                                        )
                                                                        .text_color(rgb(col_hex))
                                                                        .child(tag),
                                                                )
                                                            }),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(theme.font_small())
                                                            .text_color(theme.text_muted())
                                                            .child(meta_line),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        h_flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "pl-play-{}",
                                                    pl.id
                                                )))
                                                .small()
                                                .primary()
                                                .label("Play")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.play_playlist_now(
                                                        pid_play.clone(),
                                                        0,
                                                        false,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "pl-shuffle-{}",
                                                    pl.id
                                                )))
                                                .small()
                                                .outline()
                                                .label("Shuffle")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.play_playlist_now(
                                                        pid_shuffle.clone(),
                                                        0,
                                                        true,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "pl-del-{}",
                                                    pl.id
                                                )))
                                                .small()
                                                .danger()
                                                .ghost()
                                                .label("Delete")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.delete_playlist_by_id(
                                                        pid_del.clone(),
                                                        cx,
                                                    );
                                                })),
                                            ),
                                    ),
                            )
                    }))
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }

            CollectionViewMode::Grid => {
                let visible = &order[slice_start..slice_end];
                let footer =
                    self.render_pagination_bar(LibrarySection::Playlists, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child({
                        let grid = self.responsive_grid(12.5);
                        div()
                            .w_full()
                            .min_w_0()
                            .grid()
                            .grid_cols(grid.cols)
                            .gap_4()
                            .children(visible.iter().map(|&idx| {
                                let pl = &self.snapshot.playlists[idx];
                                let pid_open = pl.id.clone();
                                let pid_play = pl.id.clone();
                                let pid_shuffle = pl.id.clone();
                                let pid_del = pl.id.clone();
                                let origin = format_playlist_origin(pl.source.as_deref());
                                let tr_word = if pl.track_count == 1 { "track" } else { "tracks" };

                                div()
                                    .w_full()
                                    .min_w_0()
                                    .p_3()
                                    .rounded(theme.radius_lg())
                                    .bg(theme.card_bg())
                                    .border_1()
                                    .border_color(theme.border())
                                    .hover(move |s| {
                                        s.border_color(rgb(accent).opacity(0.65)).bg(hover_bg)
                                    })
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                v_flex()
                                                    .id(SharedString::from(format!(
                                                        "pl-g-open-{}",
                                                        pl.id
                                                    )))
                                                    .gap_2()
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.open_playlist(
                                                                pid_open.clone(),
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(
                                                        div()
                                                            .relative()
                                                            .w_full()
                                                            .h(px(grid.art_side_px))
                                                            .rounded_md()
                                                            .overflow_hidden()
                                                            .child(self.render_cover_art_box(
                                                                pl.artwork_id.as_deref(),
                                                                &pl.name,
                                                                accent,
                                                                false,
                                                            ))
                                                            .when_some(origin, |el, tag| {
                                                                let col_hex =
                                                                    source_badge_color(&tag);
                                                                el.child(
                                                                    div()
                                                                        .absolute()
                                                                        .top(px(6.0))
                                                                        .left(px(6.0))
                                                                        .px_2()
                                                                        .py_0p5()
                                                                        .rounded_sm()
                                                                        .bg(rgb(0x090a10)
                                                                            .opacity(0.85))
                                                                        .text_xs()
                                                                        .text_color(rgb(col_hex))
                                                                        .child(tag),
                                                                )
                                                            })
                                                            .child(
                                                                div()
                                                                    .absolute()
                                                                    .bottom(px(6.0))
                                                                    .right(px(6.0))
                                                                    .px_2()
                                                                    .py_0p5()
                                                                    .rounded_sm()
                                                                    .bg(rgb(0x090a10).opacity(0.84))
                                                                    .text_xs()
                                                                    .text_color(rgb(0xe2e8f0))
                                                                    .child(format!(
                                                                        "{} {tr_word}",
                                                                        pl.track_count
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(theme.text_primary())
                                                            .child(truncate(&pl.name, 22)),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(theme.text_muted())
                                                            .child(truncate(
                                                                pl.description
                                                                    .as_deref()
                                                                    .unwrap_or(
                                                                        &pl.format_duration(),
                                                                    ),
                                                                26,
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                h_flex()
                                                    .flex_wrap()
                                                    .gap_1p5()
                                                    .mt_1()
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "pl-g-play-{}",
                                                            pl.id
                                                        )))
                                                        .xsmall()
                                                        .primary()
                                                        .label("Play")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.play_playlist_now(
                                                                    pid_play.clone(),
                                                                    0,
                                                                    false,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "pl-g-shuf-{}",
                                                            pl.id
                                                        )))
                                                        .xsmall()
                                                        .ghost()
                                                        .label("Shuffle")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.play_playlist_now(
                                                                    pid_shuffle.clone(),
                                                                    0,
                                                                    true,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                    .child(
                                                        Button::new(SharedString::from(format!(
                                                            "pl-g-del-{}",
                                                            pl.id
                                                        )))
                                                        .xsmall()
                                                        .danger()
                                                        .ghost()
                                                        .label("×")
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.delete_playlist_by_id(
                                                                    pid_del.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    ),
                                            ),
                                    )
                            }))
                    })
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }

            CollectionViewMode::CoverStage => {
                let total_len = order.len();
                let focus = state.clamp_cover(total_len);
                let vis = cover_stage_visible_range(total_len, focus, state.cover_expanded);
                let items: Vec<CoverStageItem> = order[vis.clone()]
                    .iter()
                    .map(|&idx| {
                        let pl = &self.snapshot.playlists[idx];
                        let origin = format_playlist_origin(pl.source.as_deref());
                        CoverStageItem {
                            id: pl.id.clone(),
                            title: pl.name.clone(),
                            subtitle: pl
                                .description
                                .clone()
                                .unwrap_or_else(|| format!("{} tracks", pl.track_count)),
                            meta_line: format!("{} tracks · {}", pl.track_count, pl.format_duration()),
                            badge: origin.or_else(|| Some(format!("{} tracks", pl.track_count))),
                            badge_highlight: false,
                            artwork_id: pl.artwork_id.clone(),
                            is_playing: false,
                            action: CoverStageAction::Playlist {
                                playlist_id: pl.id.clone(),
                            },
                        }
                    })
                    .collect();
                self.render_collection_cover_stage(
                    LibrarySection::Playlists,
                    total_len,
                    vis.start,
                    &items,
                    focus,
                    state.cover_expanded,
                    "No playlists yet.",
                    cx,
                )
            }
        }
    }

    pub(crate) fn render_queue_collection(
        &self,
        current_idx: Option<usize>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let state = &self.view_prefs.queue;
        let order = self.cached_queue_order();
        let loaded = order.len();
        let win = self.section_page_window(LibrarySection::Queue, loaded);
        let visible = &order[win.start.min(loaded)..win.end.min(loaded)];
        let zone_id = self.active_zone_id();

        if order.is_empty() {
            return div()
                .w_full()
                .p_6()
                .rounded(theme.radius_lg())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.text_muted())
                        .child("The active zone queue is empty. Play an album, track, or playlist to populate it."),
                )
                .into_any_element();
        }

        let album_art = self.cached_album_art_map();
        match state.view_mode {
            CollectionViewMode::List => {
                let footer = self.render_pagination_bar(LibrarySection::Queue, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .children(visible.iter().map(|&orig_idx| {
                        let item = &self.snapshot.active_queue[orig_idx];
                        let is_current = current_idx == Some(orig_idx);
                        let zid = zone_id.clone();

                        h_flex()
                            .w_full()
                            .min_w_0()
                            .px_3()
                            .py_2()
                            .gap_3()
                            .rounded(theme.radius())
                            .bg(if is_current {
                                rgb(accent).opacity(0.16)
                            } else {
                                theme.card_bg()
                            })
                            .border_1()
                            .border_color(if is_current {
                                rgb(accent)
                            } else {
                                theme.border()
                            })
                            .justify_between()
                            .items_center()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_3()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(rems(1.75))
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(if is_current {
                                                rgb(accent)
                                            } else {
                                                theme.text_muted()
                                            })
                                            .child(if is_current {
                                                "▶".to_string()
                                            } else {
                                                format!("{}", orig_idx + 1)
                                            }),
                                    )
                                    .child(
                                        div()
                                            .size(rems(2.5))
                                            .flex_shrink_0()
                                            .rounded_sm()
                                            .overflow_hidden()
                                            .child(self.render_cover_art_box(
                                                resolve_track_artwork_id(&item.track, &album_art),
                                                track_palette_seed(&item.track),
                                                accent,
                                                false,
                                            )),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .min_w_0()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(theme.text_primary())
                                                            .child(item.track.title.clone()),
                                                    )
                                                    .when(item.auto_queued, |row| {
                                                        row.child(
                                                            div()
                                                                .px_1p5()
                                                                .py(px(1.0))
                                                                .rounded_sm()
                                                                .bg(rgb(accent).opacity(0.16))
                                                                .border_1()
                                                                .border_color(
                                                                    rgb(accent).opacity(0.45),
                                                                )
                                                                .text_size(px(10.0))
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(rgb(accent))
                                                                .child("∞ Autoplay"),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.text_muted())
                                                    .child({
                                                        let base = format!(
                                                            "{} • {} • {}",
                                                            item.track
                                                                .artist_name
                                                                .as_deref()
                                                                .unwrap_or("Unknown"),
                                                            item.track.format_badge(),
                                                            item.track.format_duration()
                                                        );
                                                        match item.auto_reason.as_deref() {
                                                            Some(r) if item.auto_queued => {
                                                                format!("{base} • {r}")
                                                            }
                                                            _ => base,
                                                        }
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                Button::new(SharedString::from(format!("q-jump-{orig_idx}")))
                                    .xsmall()
                                    .ghost()
                                    .label("Play")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.jump_queue_index(zid.clone(), orig_idx, cx);
                                    })),
                            )
                    }))
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }

            CollectionViewMode::Grid => {
                let grid = self.responsive_grid(11.5);
                let footer = self.render_pagination_bar(LibrarySection::Queue, win, loaded, cx);
                v_flex()
                    .w_full()
                    .min_w_0()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .grid()
                            .grid_cols(grid.cols)
                            .gap_4()
                            .children(visible.iter().map(|&orig_idx| {
                                let item = &self.snapshot.active_queue[orig_idx];
                                let is_current = current_idx == Some(orig_idx);
                                let zid = zone_id.clone();

                                div()
                                    .w_full()
                                    .min_w_0()
                                    .p_3()
                                    .rounded(theme.radius_lg())
                                    .bg(if is_current {
                                        rgb(accent).opacity(0.16)
                                    } else {
                                        theme.card_bg()
                                    })
                                    .border_1()
                                    .border_color(if is_current {
                                        rgb(accent)
                                    } else {
                                        theme.border()
                                    })
                                    .child(
                                        v_flex()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .relative()
                                                    .w_full()
                                                    .h(px(grid.art_side_px))
                                                    .rounded_md()
                                                    .overflow_hidden()
                                                    .child(self.render_cover_art_box(
                                                        resolve_track_artwork_id(
                                                            &item.track,
                                                            &album_art,
                                                        ),
                                                        track_palette_seed(&item.track),
                                                        accent,
                                                        false,
                                                    ))
                                                    .child(
                                                        div()
                                                            .absolute()
                                                            .top(px(6.0))
                                                            .left(px(6.0))
                                                            .px_2()
                                                            .py_0p5()
                                                            .rounded_sm()
                                                            .bg(if is_current {
                                                                rgb(accent).opacity(0.92)
                                                            } else {
                                                                rgb(0x090a10).opacity(0.84)
                                                            })
                                                            .text_xs()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(rgb(0xFFFFFF))
                                                            .child(if is_current {
                                                                "▶ Playing".to_string()
                                                            } else {
                                                                format!("#{}", orig_idx + 1)
                                                            }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_primary())
                                                    .child(truncate(&item.track.title, 22)),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.text_muted())
                                                    .child(truncate(
                                                        item.track
                                                            .artist_name
                                                            .as_deref()
                                                            .unwrap_or("Unknown"),
                                                        24,
                                                    )),
                                            )
                                            .child(
                                                Button::new(SharedString::from(format!(
                                                    "q-grid-jump-{orig_idx}"
                                                )))
                                                .xsmall()
                                                .primary()
                                                .label(if is_current { "Playing" } else { "Play" })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.jump_queue_index(zid.clone(), orig_idx, cx);
                                                })),
                                            ),
                                    )
                            })),
                    )
                    .when_some(footer, |col, f| col.child(f))
                    .into_any_element()
            }

            CollectionViewMode::CoverStage => {
                let total_len = order.len();
                let focus = state.clamp_cover(total_len);
                let vis = cover_stage_visible_range(total_len, focus, state.cover_expanded);
                let items: Vec<CoverStageItem> = order[vis.clone()]
                    .iter()
                    .map(|&orig_idx| {
                        let item = &self.snapshot.active_queue[orig_idx];
                        let is_current = current_idx == Some(orig_idx);
                        let artist = item
                            .track
                            .artist_name
                            .as_deref()
                            .unwrap_or("Unknown Artist");
                        let album = item
                            .track
                            .album_title
                            .as_deref()
                            .unwrap_or("Unknown Album");
                        CoverStageItem {
                            id: item.id.clone(),
                            title: item.track.title.clone(),
                            subtitle: format!("{artist} — {album}"),
                            meta_line: format!(
                                "Queue #{} · {} · {}",
                                orig_idx + 1,
                                item.track.format_badge(),
                                item.track.format_duration()
                            ),
                            badge: Some(if is_current {
                                "▶ Playing".to_string()
                            } else {
                                format!("#{}", orig_idx + 1)
                            }),
                            badge_highlight: is_current,
                            artwork_id: resolve_track_artwork_id(&item.track, &album_art)
                                .map(str::to_string),
                            is_playing: is_current,
                            action: CoverStageAction::QueueItem {
                                original_index: orig_idx,
                                zone_id: zone_id.clone(),
                            },
                        }
                    })
                    .collect();
                self.render_collection_cover_stage(
                    LibrarySection::Queue,
                    total_len,
                    vis.start,
                    &items,
                    focus,
                    state.cover_expanded,
                    "The active zone queue is empty.",
                    cx,
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::AudioCodec;

    #[allow(clippy::too_many_arguments)]
    fn mk_album(
        id: &str,
        title: &str,
        artist_id: &str,
        artist_name: &str,
        release_date: Option<&str>,
        created_at: i64,
        tracks: i64,
        sample_rate: u32,
    ) -> Album {
        Album {
            id: id.into(),
            title: title.into(),
            album_artist_id: Some(artist_id.into()),
            album_artist_name: Some(artist_name.into()),
            release_date: release_date.map(|s| s.into()),
            genre: None,
            label: None,
            catalog_number: None,
            artwork_id: Some(format!("art-{id}")),
            track_count: tracks,
            total_duration_ms: tracks * 200_000,
            primary_codec: Some(AudioCodec::Flac),
            max_sample_rate: Some(sample_rate),
            max_bit_depth: Some(24),
            created_at,
        }
    }

    fn mk_track(
        id: &str,
        title: &str,
        artist: &str,
        album: &str,
        year: Option<i32>,
        duration_ms: u64,
        created_at: i64,
    ) -> Track {
        Track {
            id: id.into(),
            album_id: Some("al".into()),
            album_title: Some(album.into()),
            artist_id: Some("ar".into()),
            artist_name: Some(artist.into()),
            title: title.into(),
            track_number: Some(1),
            disc_number: Some(1),
            duration_ms,
            composer: None,
            genre: None,
            year,
            codec: AudioCodec::Flac,
            sample_rate: 96_000,
            bit_depth: 24,
            channels: 2,
            file_path: format!("/music/{id}.flac"),
            file_size_bytes: 10_000_000,
            artwork_id: None,
            created_at,
        }
    }

    #[test]
    fn test_release_date_parsing_and_missing_dates_last() {
        assert_eq!(parse_release_sort_key(Some("1959-08-17")), Some((1959, 8, 17)));
        assert_eq!(parse_release_sort_key(Some("1973")), Some((1973, 0, 0)));
        assert_eq!(parse_release_sort_key(Some("")), None);
        assert_eq!(parse_release_sort_key(None), None);

        let albums = vec![
            mk_album("a1", "Undated", "ar1", "A", None, 10, 5, 44_100),
            mk_album("a2", "Classic", "ar1", "A", Some("1959-08-17"), 20, 5, 96_000),
            mk_album("a3", "Modern", "ar1", "A", Some("2024-03-01"), 30, 8, 192_000),
        ];

        // Descending release date: 2024, 1959, then Undated last
        let st_desc = SectionViewState::new(
            CollectionViewMode::Grid,
            AlbumSortField::DateReleased,
            SortDirection::Desc,
        );
        let ids_desc: Vec<&str> = sort_album_indices(&albums, &st_desc)
            .into_iter()
            .map(|i| albums[i].id.as_str())
            .collect();
        assert_eq!(ids_desc, vec!["a3", "a2", "a1"]);

        // Ascending release date: 1959, 2024, still Undated last
        let st_asc = SectionViewState::new(
            CollectionViewMode::Grid,
            AlbumSortField::DateReleased,
            SortDirection::Asc,
        );
        let ids_asc: Vec<&str> = sort_album_indices(&albums, &st_asc)
            .into_iter()
            .map(|i| albums[i].id.as_str())
            .collect();
        assert_eq!(ids_asc, vec!["a2", "a3", "a1"]);
    }

    #[test]
    fn test_album_artist_track_playlist_and_queue_sorting_and_random_reshuffle() {
        let albums = vec![
            mk_album("a1", "Zebra", "ar2", "Zed", Some("2001"), 100, 12, 44_100),
            mk_album("a2", "Alpha", "ar1", "Amy", Some("2022"), 300, 6, 192_000),
            mk_album("a3", "Middle", "ar1", "Amy", Some("2015"), 200, 9, 96_000),
        ];

        // Albums by DateAdded Desc -> a2 (300), a3 (200), a1 (100)
        let mut st = SectionViewState::new(
            CollectionViewMode::CoverStage,
            AlbumSortField::DateAdded,
            SortDirection::Desc,
        );
        assert_eq!(sort_album_indices(&albums, &st), vec![1, 2, 0]);

        // Clicking same sort flips direction to Asc -> a1, a3, a2
        st.select_sort(AlbumSortField::DateAdded);
        assert_eq!(st.sort_dir, SortDirection::Asc);
        assert_eq!(sort_album_indices(&albums, &st), vec![0, 2, 1]);

        // Artists sorted by latest album release date
        let artists = vec![
            Artist {
                id: "ar1".into(),
                name: "Amy".into(),
                sort_name: None,
                musicbrainz_id: None,
                artwork_id: None,
                photo_media_id: None,
                album_count: 2,
                track_count: 15,
                created_at: 50,
            },
            Artist {
                id: "ar2".into(),
                name: "Zed".into(),
                sort_name: None,
                musicbrainz_id: None,
                artwork_id: None,
                photo_media_id: None,
                album_count: 1,
                track_count: 12,
                created_at: 200,
            },
        ];
        let meta = build_artist_meta_map(&albums);
        let ar_st = SectionViewState::new(
            CollectionViewMode::Grid,
            ArtistSortField::DateReleased,
            SortDirection::Desc,
        );
        assert_eq!(sort_artist_indices(&artists, &meta, &ar_st), vec![0, 1]);

        // Tracks sorted by duration & random determinism
        let tracks = vec![
            mk_track("t1", "Short", "B", "Alb", Some(1999), 120_000, 10),
            mk_track("t2", "Long", "A", "Alb", Some(2020), 420_000, 30),
            mk_track("t3", "Mid", "C", "Alb", Some(2010), 240_000, 20),
        ];
        let tr_dur = SectionViewState::new(
            CollectionViewMode::List,
            TrackSortField::Duration,
            SortDirection::Desc,
        );
        assert_eq!(sort_track_indices(&tracks, &tr_dur), vec![1, 2, 0]);

        let mut tr_rand = SectionViewState::new(
            CollectionViewMode::List,
            TrackSortField::Random,
            SortDirection::Desc,
        );
        let first_pass = sort_track_indices(&tracks, &tr_rand);
        assert_eq!(sort_track_indices(&tracks, &tr_rand), first_pass);
        let old_seed = tr_rand.random_seed;
        tr_rand.flip_or_reshuffle();
        assert_ne!(tr_rand.random_seed, old_seed);

        // Playlists sorted by track count
        let playlists = vec![
            Playlist {
                id: "p1".into(),
                name: "Small".into(),
                description: None,
                source: None,
                external_id: None,
                track_count: 3,
                total_duration_ms: 600_000,
                artwork_id: None,
                created_at: 100,
                updated_at: 100,
            },
            Playlist {
                id: "p2".into(),
                name: "Big".into(),
                description: None,
                source: None,
                external_id: None,
                track_count: 25,
                total_duration_ms: 5_000_000,
                artwork_id: None,
                created_at: 200,
                updated_at: 300,
            },
        ];
        let pl_st = SectionViewState::new(
            CollectionViewMode::Grid,
            PlaylistSortField::TrackCount,
            SortDirection::Desc,
        );
        assert_eq!(sort_playlist_indices(&playlists, &pl_st), vec![1, 0]);

        // Queue preserves original indices when sorted by title
        let queue = vec![
            QueueItem {
                id: "q0".into(),
                track: tracks[0].clone(),
                added_at: 100,
                auto_queued: false,
                auto_reason: None,
            },
            QueueItem {
                id: "q1".into(),
                track: tracks[1].clone(),
                added_at: 200,
                auto_queued: false,
                auto_reason: None,
            },
            QueueItem {
                id: "q2".into(),
                track: tracks[2].clone(),
                added_at: 150,
                auto_queued: false,
                auto_reason: None,
            },
        ];
        let q_st = SectionViewState::new(
            CollectionViewMode::CoverStage,
            QueueSortField::Title,
            SortDirection::Asc,
        );
        // "Long" (1), "Mid" (2), "Short" (0)
        assert_eq!(sort_queue_indices(&queue, &q_st), vec![1, 2, 0]);
    }

    #[test]
    fn test_view_preferences_persist_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("views.json");
        let mut prefs = LibraryViewPreferences::default();
        prefs.albums.view_mode = CollectionViewMode::CoverStage;
        prefs.albums.sort_field = AlbumSortField::DateReleased;
        prefs.albums.sort_dir = SortDirection::Desc;
        prefs.artists.view_mode = CollectionViewMode::Grid;
        prefs.tracks.sort_field = TrackSortField::DateAdded;
        prefs.playlists.view_mode = CollectionViewMode::Grid;
        prefs.queue.view_mode = CollectionViewMode::CoverStage;

        prefs.save_to(&path).unwrap();
        let loaded = LibraryViewPreferences::load_from(&path);
        assert_eq!(loaded.albums.view_mode, CollectionViewMode::CoverStage);
        assert_eq!(loaded.albums.sort_field, AlbumSortField::DateReleased);
        assert_eq!(loaded.albums.sort_dir, SortDirection::Desc);
        assert_eq!(loaded.artists.view_mode, CollectionViewMode::Grid);
        assert_eq!(loaded.tracks.sort_field, TrackSortField::DateAdded);
        assert_eq!(loaded.playlists.view_mode, CollectionViewMode::Grid);
        assert_eq!(loaded.queue.view_mode, CollectionViewMode::CoverStage);
    }

    #[test]
    fn test_cmp_str_ci_matches_ascii_lowercase_ordering() {
        let samples = ["", "a", "A", "ab", "Ab", "aB", "AB", "Alpha", "alpha", "beta", "Éclair", "éclair", "01 Track"];
        for a in samples {
            for b in samples {
                let expected = a
                    .to_ascii_lowercase()
                    .cmp(&b.to_ascii_lowercase())
                    .then_with(|| a.cmp(b));
                assert_eq!(cmp_str_ci(a, b), expected, "mismatch for ({a:?}, {b:?})");
            }
        }
    }

    #[test]
    fn test_compute_page_window_bounds_and_clamping() {
        let empty = compute_page_window(3, 48, 0);
        assert_eq!(empty.page_index, 0);
        assert_eq!(empty.total_pages, 1);
        assert_eq!((empty.start, empty.end), (0, 0));

        let p0 = compute_page_window(0, 50, 125);
        assert_eq!(p0.total_pages, 3);
        assert_eq!((p0.start, p0.end), (0, 50));

        let p2 = compute_page_window(2, 50, 125);
        assert_eq!(p2.page_index, 2);
        assert_eq!((p2.start, p2.end), (100, 125));

        let clamped = compute_page_window(99, 50, 125);
        assert_eq!(clamped.page_index, 2);
        assert_eq!((clamped.start, clamped.end), (100, 125));

        let zero_size = compute_page_window(0, 0, 10);
        assert_eq!(zero_size.page_size, 1);
        assert_eq!(zero_size.total_pages, 10);
    }

    #[test]
    fn test_pagination_button_slots_compact_with_ellipsis() {
        assert_eq!(
            pagination_button_slots(0, 5),
            vec![
                PageSlot::Page(0),
                PageSlot::Page(1),
                PageSlot::Page(2),
                PageSlot::Page(3),
                PageSlot::Page(4),
            ]
        );
        assert_eq!(
            pagination_button_slots(0, 20),
            vec![
                PageSlot::Page(0),
                PageSlot::Page(1),
                PageSlot::Ellipsis,
                PageSlot::Page(19),
            ]
        );
        assert_eq!(
            pagination_button_slots(10, 20),
            vec![
                PageSlot::Page(0),
                PageSlot::Ellipsis,
                PageSlot::Page(9),
                PageSlot::Page(10),
                PageSlot::Page(11),
                PageSlot::Ellipsis,
                PageSlot::Page(19),
            ]
        );
        assert_eq!(
            pagination_button_slots(19, 20),
            vec![
                PageSlot::Page(0),
                PageSlot::Ellipsis,
                PageSlot::Page(18),
                PageSlot::Page(19),
            ]
        );
    }

    #[test]
    fn test_build_genre_counts_merges_case_insensitively() {
        let mut a1 = mk_album("a1", "Alpha", "ar1", "Artist", Some("2020"), 100, 10, 44_100);
        a1.genre = Some("Jazz".into());
        let mut a2 = mk_album("a2", "Beta", "ar1", "Artist", Some("2021"), 200, 10, 44_100);
        a2.genre = Some(" jazz ".into());
        let mut a3 = mk_album("a3", "Gamma", "ar1", "Artist", Some("2022"), 300, 10, 44_100);
        a3.genre = Some("Electronic".into());
        let mut a4 = mk_album("a4", "Delta", "ar1", "Artist", Some("2023"), 400, 10, 44_100);
        a4.genre = Some("   ".into());

        let counts = build_genre_counts(&[a1, a2, a3, a4]);
        assert_eq!(counts.len(), 2);
        assert_eq!(counts[0].0, "Jazz");
        assert_eq!(counts[0].1, 2);
        assert_eq!(counts[1].0, "Electronic");
        assert_eq!(counts[1].1, 1);
    }

    #[test]
    fn test_resolve_track_artwork_id_falls_back_to_album_art_and_ignores_empty_strings() {
        let mut alb_with_art =
            mk_album("al-1", "Live Album", "ar-1", "Brainstorm", Some("2007"), 100, 10, 44_100);
        alb_with_art.artwork_id = Some("art-album".into());
        let mut alb_empty_art =
            mk_album("al-2", "No Art", "ar-1", "Brainstorm", Some("2008"), 101, 10, 44_100);
        alb_empty_art.artwork_id = Some(String::new());
        let album_art = build_album_art_map(&[alb_with_art, alb_empty_art]);

        let mut tr = mk_track(
            "t1",
            "All Those Words",
            "Brainstorm",
            "Live Album",
            Some(2007),
            364_000,
            100,
        );
        tr.album_id = Some("al-1".into());
        tr.artwork_id = None;
        assert_eq!(resolve_track_artwork_id(&tr, &album_art), Some("art-album"));

        // Empty track artwork_id falls back cleanly to album art.
        tr.artwork_id = Some(String::new());
        assert_eq!(resolve_track_artwork_id(&tr, &album_art), Some("art-album"));

        // Explicit non-empty track artwork_id wins over album art.
        tr.artwork_id = Some("art-track".into());
        assert_eq!(resolve_track_artwork_id(&tr, &album_art), Some("art-track"));

        // Neither track nor album having valid artwork yields None.
        tr.album_id = Some("al-2".into());
        tr.artwork_id = Some(String::new());
        assert_eq!(resolve_track_artwork_id(&tr, &album_art), None);

        // Fallback gradient seed matches Now Playing: album title -> artist name -> track title.
        assert_eq!(track_palette_seed(&tr), "Live Album");
        tr.album_title = Some(String::new());
        assert_eq!(track_palette_seed(&tr), "Brainstorm");
        tr.artist_name = None;
        assert_eq!(track_palette_seed(&tr), "All Those Words");
    }

    #[test]
    fn test_cover_stage_visible_range_stays_o1_for_100k_items() {
        assert_eq!(cover_stage_visible_range(0, 0, false), 0..0);
        assert_eq!(cover_stage_visible_range(0, 5, true), 0..0);

        for &expanded in &[false, true] {
            let max_items = if expanded { 7 } else { 15 };
            for &focus in &[0usize, 1, 3, 6, 50_000, 99_996, 99_999, 250_000] {
                let range = cover_stage_visible_range(100_000, focus, expanded);
                let clamped_focus = focus.min(99_999);
                assert!(
                    range.len() <= max_items,
                    "visible range len {} exceeded O(1) bound {max_items} (expanded={expanded}, focus={focus})",
                    range.len()
                );
                assert!(range.contains(&clamped_focus));
                let want_left = clamped_focus.saturating_sub(3);
                let want_right = (clamped_focus + 3).min(99_999);
                assert!(
                    range.contains(&want_left) && range.contains(&want_right),
                    "visible range {range:?} must cover focus ±3 side covers ({want_left}..={want_right})"
                );
            }
        }
    }
}
