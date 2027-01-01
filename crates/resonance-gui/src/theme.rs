//! Client-side GUI Theme & Appearance Engine for Resonance.
//!
//! Allows users to customize every visual aspect of the desktop client without touching any
//! server-side configuration:
//! - Individual component colors (window, main canvas, sidebar, top bar, transport bar, cards,
//!   elevated chips, borders, accents, status/bit-perfect/hi-res badges)
//! - Text & synchronized lyrics colors (primary, secondary, muted, active/upcoming/past lyrics)
//! - Typography (UI font family, monospace font family, lyrics font family, individual font sizes,
//!   active lyric scale, font weights, italic lyrics, uppercase headers)
//! - Transparency & Glass surfaces (native OS Opaque / Transparent / Blurred window backdrop,
//!   per-surface opacity levels, album-art backdrop tint strength, border opacity, corner radius)
//! - VU Meters & Audio Visualizers (default style, album-art color sync toggle, and full custom
//!   colors & parameters for Analog Needle VU, Studio LED, 24-Band Spectrum, and Oscilloscope)
//! - Shareable `.resonance-theme.json` export & import, plus local saved theme library stored
//!   strictly client-side under `~/.config/resonance/`.

use gpui_kit::component::{Theme as GpuiTheme, ThemeMode};
use crate::ui_prelude::*;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::visualizers::VuStyle;

pub const THEME_SCHEMA_VERSION: u32 = 2;
pub const THEME_FILE_EXTENSION: &str = "resonance-theme.json";
/// Root `1rem` baseline in logical pixels (at 100% app scale).
/// Slightly above CSS's 16px so desktop controls and typography remain legible
/// by default on HiDPI laptop displays (e.g. 2800×1800 at 150%).
pub const BASE_REM_PX: f32 = 18.0;
pub const UI_SCALE_MIN: f32 = 0.75;
pub const UI_SCALE_MAX: f32 = 3.00;

/// Base polarity used when synchronizing GPUI Kit's built-in widget palette (`Dark` or `Light`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeBaseMode {
    #[default]
    Dark,
    Light,
}

impl ThemeBaseMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dark => "Dark",
            Self::Light => "Light",
        }
    }
}

/// Native OS window backdrop mode (Linux Wayland/KDE/Hyprland, macOS Vibrancy, Windows).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowBackdropMode {
    #[default]
    Opaque,
    Transparent,
    Blurred,
}

impl WindowBackdropMode {
    pub const ALL: [Self; 3] = [Self::Opaque, Self::Transparent, Self::Blurred];

    pub fn label(self) -> &'static str {
        match self {
            Self::Opaque => "Opaque",
            Self::Transparent => "Transparent",
            Self::Blurred => "Blurred Glass",
        }
    }

    pub fn to_gpui(self) -> WindowBackgroundAppearance {
        match self {
            Self::Opaque => WindowBackgroundAppearance::Opaque,
            Self::Transparent => WindowBackgroundAppearance::Transparent,
            Self::Blurred => WindowBackgroundAppearance::Blurred,
        }
    }
}

/// Reorderable left-sidebar navigation items (persisted locally in `~/.config/resonance/sidebar.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidebarItem {
    Home,
    NowPlaying,
    Artists,
    Albums,
    Tracks,
    Playlists,
    Queue,
    Settings,
}

impl SidebarItem {
    /// Default sidebar order: Now Playing, Home, Artists, Albums, Tracks, Playlists, Queue, Settings.
    pub const DEFAULT_ORDER: [Self; 8] = [
        Self::NowPlaying,
        Self::Home,
        Self::Artists,
        Self::Albums,
        Self::Tracks,
        Self::Playlists,
        Self::Queue,
        Self::Settings,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Home => "nav-home",
            Self::NowPlaying => "nav-now-playing",
            Self::Artists => "nav-artists",
            Self::Albums => "nav-albums",
            Self::Tracks => "nav-tracks",
            Self::Playlists => "nav-playlists",
            Self::Queue => "nav-queue",
            Self::Settings => "nav-settings",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Home => "Home",
            Self::NowPlaying => "Now Playing",
            Self::Artists => "Artists",
            Self::Albums => "Albums",
            Self::Tracks => "Tracks",
            Self::Playlists => "Playlists",
            Self::Queue => "Queue",
            Self::Settings => "Settings",
        }
    }
}

/// Ensure a saved sidebar order contains every item exactly once (deduplicating and appending
/// any newly added items in their default order).
pub fn normalize_sidebar_order(items: Vec<SidebarItem>) -> Vec<SidebarItem> {
    let mut out = Vec::with_capacity(SidebarItem::DEFAULT_ORDER.len());
    for item in items {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    for item in SidebarItem::DEFAULT_ORDER {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// Move `dragged` onto `target`'s slot inside `order` (drag upward inserts before `target`;
/// drag downward inserts after `target`). Returns `true` if order changed.
pub fn move_sidebar_item(
    order: &mut Vec<SidebarItem>,
    dragged: SidebarItem,
    target: SidebarItem,
) -> bool {
    if dragged == target {
        return false;
    }
    let Some(from_idx) = order.iter().position(|&x| x == dragged) else {
        return false;
    };
    let Some(to_idx) = order.iter().position(|&x| x == target) else {
        return false;
    };
    let item = order.remove(from_idx);
    order.insert(to_idx, item);
    true
}

/// Nudge `item` by `delta` (`-1` = up, `+1` = down). Returns `true` if order changed.
pub fn nudge_sidebar_item(order: &mut [SidebarItem], item: SidebarItem, delta: isize) -> bool {
    let Some(idx) = order.iter().position(|&x| x == item) else {
        return false;
    };
    let next = idx as isize + delta;
    if next < 0 || next as usize >= order.len() {
        return false;
    }
    order.swap(idx, next as usize);
    true
}

pub fn sidebar_order_path() -> PathBuf {
    ResonanceGuiTheme::config_dir().join("sidebar.json")
}

pub fn load_sidebar_order() -> Vec<SidebarItem> {
    load_sidebar_order_from(&sidebar_order_path())
}

pub fn load_sidebar_order_from(path: &Path) -> Vec<SidebarItem> {
    if let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(parsed) = serde_json::from_str::<Vec<SidebarItem>>(&raw)
    {
        return normalize_sidebar_order(parsed);
    }
    SidebarItem::DEFAULT_ORDER.to_vec()
}

pub fn save_sidebar_order(order: &[SidebarItem]) -> Result<(), String> {
    save_sidebar_order_to(&sidebar_order_path(), order)
}

pub fn save_sidebar_order_to(path: &Path, order: &[SidebarItem]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create config directory: {e}"))?;
    }
    let json = serde_json::to_string_pretty(order)
        .map_err(|e| format!("could not serialize sidebar order: {e}"))?;
    std::fs::write(path, json).map_err(|e| format!("could not write {}: {e}", path.display()))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ZonePreferences {
    #[serde(default)]
    pub fixed_output_zones: std::collections::HashSet<String>,
    #[serde(default)]
    pub hardware_volume_zones: std::collections::HashSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_selected_zone_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub last_selected_zone_by_server: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_remote_server_url: Option<String>,
}

impl ZonePreferences {
    pub fn preferred_zone_for_server(&self, normalized_server_url: &str) -> Option<String> {
        self.last_selected_zone_by_server
            .get(normalized_server_url)
            .cloned()
            .or_else(|| self.last_selected_zone_id.clone())
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ZonePrefsFile {
    #[serde(default)]
    fixed_output_zones: Vec<String>,
    #[serde(default)]
    hardware_volume_zones: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_selected_zone_id: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    last_selected_zone_by_server: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_remote_server_url: Option<String>,
}

pub fn zone_prefs_path() -> PathBuf {
    ResonanceGuiTheme::config_dir().join("zone_prefs.json")
}

pub fn load_zone_preferences() -> ZonePreferences {
    load_zone_preferences_from(&zone_prefs_path())
}

pub fn load_zone_preferences_from(path: &Path) -> ZonePreferences {
    if let Ok(raw) = std::fs::read_to_string(path)
        && let Ok(parsed) = serde_json::from_str::<ZonePrefsFile>(&raw)
    {
        let last_selected_zone_by_server = parsed
            .last_selected_zone_by_server
            .into_iter()
            .filter_map(|(k, v)| {
                let k = k.trim().to_string();
                let v = v.trim().to_string();
                (!k.is_empty() && !v.is_empty()).then_some((k, v))
            })
            .collect();
        return ZonePreferences {
            fixed_output_zones: parsed.fixed_output_zones.into_iter().collect(),
            hardware_volume_zones: parsed.hardware_volume_zones.into_iter().collect(),
            last_selected_zone_id: parsed
                .last_selected_zone_id
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            last_selected_zone_by_server,
            last_remote_server_url: parsed
                .last_remote_server_url
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
        };
    }
    ZonePreferences::default()
}

pub fn save_zone_preferences(prefs: &ZonePreferences) -> Result<(), String> {
    save_zone_preferences_to(&zone_prefs_path(), prefs)
}

pub fn save_zone_preferences_to(path: &Path, prefs: &ZonePreferences) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create config directory: {e}"))?;
    }
    let mut sorted_fixed: Vec<String> = prefs.fixed_output_zones.iter().cloned().collect();
    sorted_fixed.sort();
    let mut sorted_hw: Vec<String> = prefs.hardware_volume_zones.iter().cloned().collect();
    sorted_hw.sort();
    let cleaned_by_server: std::collections::BTreeMap<String, String> = prefs
        .last_selected_zone_by_server
        .iter()
        .filter_map(|(k, v)| {
            let k = k.trim();
            let v = v.trim();
            (!k.is_empty() && !v.is_empty()).then(|| (k.to_string(), v.to_string()))
        })
        .collect();
    let payload = ZonePrefsFile {
        fixed_output_zones: sorted_fixed,
        hardware_volume_zones: sorted_hw,
        last_selected_zone_id: prefs
            .last_selected_zone_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        last_selected_zone_by_server: cleaned_by_server,
        last_remote_server_url: prefs
            .last_remote_server_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
    };
    let json = serde_json::to_string_pretty(&payload)
        .map_err(|e| format!("could not serialize zone preferences: {e}"))?;
    std::fs::write(path, json).map_err(|e| format!("could not write {}: {e}", path.display()))
}

/// Serializable font weight preset mapped directly onto GPUI `FontWeight`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GuiFontWeight {
    Light,
    #[default]
    Normal,
    Medium,
    Semibold,
    Bold,
    ExtraBold,
}

impl GuiFontWeight {
    pub const ALL: [Self; 6] = [
        Self::Light,
        Self::Normal,
        Self::Medium,
        Self::Semibold,
        Self::Bold,
        Self::ExtraBold,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Light => "Light",
            Self::Normal => "Regular",
            Self::Medium => "Medium",
            Self::Semibold => "Semibold",
            Self::Bold => "Bold",
            Self::ExtraBold => "ExtraBold",
        }
    }

    pub fn to_gpui(self) -> FontWeight {
        match self {
            Self::Light => FontWeight::LIGHT,
            Self::Normal => FontWeight::NORMAL,
            Self::Medium => FontWeight::MEDIUM,
            Self::Semibold => FontWeight::SEMIBOLD,
            Self::Bold => FontWeight::BOLD,
            Self::ExtraBold => FontWeight::EXTRA_BOLD,
        }
    }
}

/// Complete, shareable client-side Resonance GUI theme definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ResonanceGuiTheme {
    pub schema_version: u32,
    pub name: String,
    pub author: String,
    pub description: String,
    pub base_mode: ThemeBaseMode,
    pub colors: GuiColors,
    pub typography: GuiTypography,
    pub surfaces: GuiSurfaces,
    pub visualizers: GuiVisualizerTheme,
}

impl Default for ResonanceGuiTheme {
    fn default() -> Self {
        Self::nordic_frosted_glass()
    }
}

/// Individual GUI component, text, badge, and lyrics colors (`#RRGGBB` hex strings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiColors {
    // Layout & Surfaces
    pub window_background: String,
    pub main_background: String,
    pub sidebar_background: String,
    pub top_bar_background: String,
    pub transport_bar_background: String,
    pub card_background: String,
    pub card_elevated_background: String,
    pub border_color: String,

    // Text & Synchronized Lyrics
    pub text_primary: String,
    pub text_secondary: String,
    pub text_muted: String,
    pub lyrics_active: String,
    pub lyrics_upcoming: String,
    pub lyrics_past: String,

    // Accents & Status Badges
    pub accent_primary: String,
    pub accent_secondary: String,
    pub button_text: String,
    pub badge_bit_perfect_bg: String,
    pub badge_bit_perfect_text: String,
    pub badge_hires_bg: String,
    pub badge_hires_text: String,
    pub status_success: String,
    pub status_warning: String,
    pub status_danger: String,
}

impl Default for GuiColors {
    fn default() -> Self {
        Self {
            window_background: "#0A0B0F".into(),
            main_background: "#0D0E13".into(),
            sidebar_background: "#111217".into(),
            top_bar_background: "#13151C".into(),
            transport_bar_background: "#0F1015".into(),
            card_background: "#161822".into(),
            card_elevated_background: "#1C1F2B".into(),
            border_color: "#262A38".into(),

            text_primary: "#F8FAFC".into(),
            text_secondary: "#CBD5E1".into(),
            text_muted: "#94A3B8".into(),
            lyrics_active: "#FFFFFF".into(),
            lyrics_upcoming: "#E2E8F0".into(),
            lyrics_past: "#94A3B8".into(),

            accent_primary: "#5558EB".into(),
            accent_secondary: "#10B981".into(),
            button_text: "#FFFFFF".into(),
            badge_bit_perfect_bg: "#064E3B".into(),
            badge_bit_perfect_text: "#6EE7B7".into(),
            badge_hires_bg: "#451A03".into(),
            badge_hires_text: "#FDE68A".into(),
            status_success: "#10B981".into(),
            status_warning: "#F59E0B".into(),
            status_danger: "#EF4444".into(),
        }
    }
}

/// Client-side font families, sizes, weights, and stylistic options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiTypography {
    pub ui_font_family: String,
    pub mono_font_family: String,
    /// Empty string means "inherit `ui_font_family`".
    pub lyrics_font_family: String,
    pub base_font_size: f32,
    pub heading_font_size: f32,
    pub small_font_size: f32,
    pub mono_font_size: f32,
    pub lyrics_font_size: f32,
    /// Multiplier applied to the currently active lyric line (`1.0..=1.6`).
    pub lyrics_active_scale: f32,
    pub ui_font_weight: GuiFontWeight,
    pub heading_font_weight: GuiFontWeight,
    pub lyrics_italic: bool,
    pub uppercase_section_labels: bool,
}

impl Default for GuiTypography {
    fn default() -> Self {
        Self {
            ui_font_family: ".SystemUIFont".into(),
            mono_font_family: "DejaVu Sans Mono".into(),
            lyrics_font_family: String::new(),
            base_font_size: 16.0,
            heading_font_size: 26.0,
            small_font_size: 14.0,
            mono_font_size: 14.0,
            lyrics_font_size: 22.0,
            lyrics_active_scale: 1.25,
            ui_font_weight: GuiFontWeight::Normal,
            heading_font_weight: GuiFontWeight::Bold,
            lyrics_italic: false,
            uppercase_section_labels: true,
        }
    }
}

/// Transparency, window backdrop, display scaling, glassmorphism, and corner radius controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSurfaces {
    /// Manual display scale override (`0.75..=3.00`, e.g. `1.5` for 150%).
    /// `None` automatically follows your desktop environment / OS scaling (KDE, GNOME, Wayland, macOS, Windows).
    pub ui_scale_override: Option<f32>,
    pub window_backdrop: WindowBackdropMode,
    /// Outer window background opacity (`0.15..=1.0`). Lower values reveal desktop blur/transparency.
    pub window_opacity: f32,
    pub sidebar_opacity: f32,
    pub top_bar_opacity: f32,
    pub transport_bar_opacity: f32,
    pub card_opacity: f32,
    pub now_playing_glass_opacity: f32,
    /// Strength (`0.0..=1.0`) of dynamic album-art cover tinting on Now Playing Stage & Transport bar.
    pub now_playing_album_tint_strength: f32,
    pub border_opacity: f32,
    pub corner_radius_px: f32,
}

impl Default for GuiSurfaces {
    fn default() -> Self {
        Self {
            ui_scale_override: None,
            window_backdrop: WindowBackdropMode::Opaque,
            window_opacity: 1.0,
            sidebar_opacity: 0.96,
            top_bar_opacity: 0.94,
            transport_bar_opacity: 0.96,
            card_opacity: 0.92,
            now_playing_glass_opacity: 0.64,
            now_playing_album_tint_strength: 0.85,
            border_opacity: 0.90,
            corner_radius_px: 10.0,
        }
    }
}

/// Customization settings for all 4 GPU VU meter and visualizer styles.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiVisualizerTheme {
    pub default_style: VuStyle,
    /// When true, Spectrum/Oscilloscope and Analog VU glass tint dynamically adapt to the playing album cover art.
    /// When false, strictly uses the custom colors below.
    pub follow_album_palette: bool,
    pub panel_background: String,
    pub panel_opacity: f32,

    // Analog Needle VU
    pub analog_bezel_color: String,
    pub analog_face_top: String,
    pub analog_face_bottom: String,
    pub analog_scale_color: String,
    pub analog_overload_color: String,
    pub analog_needle_color: String,
    pub analog_peak_marker_color: String,

    // Studio Segmented LED
    pub led_background: String,
    pub led_low_color: String,
    pub led_mid_color: String,
    pub led_warm_color: String,
    pub led_peak_color: String,
    pub led_peak_hold_color: String,
    pub led_segment_count: usize,
    pub led_unlit_opacity: f32,

    // 24-Band Spectrum Analyzer
    pub spectrum_background: String,
    pub spectrum_bass_color: String,
    pub spectrum_mid_color: String,
    pub spectrum_treble_color: String,
    pub spectrum_peak_cap_color: String,
    pub spectrum_bar_gap_px: f32,
    pub spectrum_show_reflection: bool,

    // Dual-Trace Phosphor Oscilloscope
    pub scope_background: String,
    pub scope_grid_color: String,
    pub scope_left_color: String,
    pub scope_right_color: String,
    pub scope_trace_thickness: f32,
    pub scope_glow_opacity: f32,
}

impl Default for GuiVisualizerTheme {
    fn default() -> Self {
        Self {
            default_style: VuStyle::AnalogNeedle,
            follow_album_palette: true,
            panel_background: "#0A0B10".into(),
            panel_opacity: 0.76,

            analog_bezel_color: "#1B1C22".into(),
            analog_face_top: "#FFF1CC".into(),
            analog_face_bottom: "#F2C97D".into(),
            analog_scale_color: "#2A241B".into(),
            analog_overload_color: "#C81E1E".into(),
            analog_needle_color: "#181512".into(),
            analog_peak_marker_color: "#6366F1".into(),

            led_background: "#07080C".into(),
            led_low_color: "#10B981".into(),
            led_mid_color: "#84CC16".into(),
            led_warm_color: "#F59E0B".into(),
            led_peak_color: "#EF4444".into(),
            led_peak_hold_color: "#FEF2F2".into(),
            led_segment_count: 28,
            led_unlit_opacity: 0.14,

            spectrum_background: "#090B12".into(),
            spectrum_bass_color: "#10B981".into(),
            spectrum_mid_color: "#6366F1".into(),
            spectrum_treble_color: "#38BDF8".into(),
            spectrum_peak_cap_color: "#FFFFFF".into(),
            spectrum_bar_gap_px: 3.0,
            spectrum_show_reflection: true,

            scope_background: "#060C10".into(),
            scope_grid_color: "#FFFFFF".into(),
            scope_left_color: "#6366F1".into(),
            scope_right_color: "#10B981".into(),
            scope_trace_thickness: 2.2,
            scope_glow_opacity: 0.30,
        }
    }
}

/// Quick presets for the backlit Analog VU dial face.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalogFacePreset {
    VintageCream,
    McIntoshBlue,
    DarkObsidian,
    EmeraldGlass,
    WarmAmberTube,
}

impl AnalogFacePreset {
    pub const ALL: [Self; 5] = [
        Self::VintageCream,
        Self::McIntoshBlue,
        Self::DarkObsidian,
        Self::EmeraldGlass,
        Self::WarmAmberTube,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::VintageCream => "Vintage Cream",
            Self::McIntoshBlue => "Blue Glass",
            Self::DarkObsidian => "Obsidian Dark",
            Self::EmeraldGlass => "Emerald Studio",
            Self::WarmAmberTube => "Warm Tube",
        }
    }

    pub fn apply(self, v: &mut GuiVisualizerTheme) {
        match self {
            Self::VintageCream => {
                v.analog_bezel_color = "#1B1C22".into();
                v.analog_face_top = "#FFF1CC".into();
                v.analog_face_bottom = "#F2C97D".into();
                v.analog_scale_color = "#2A241B".into();
                v.analog_overload_color = "#C81E1E".into();
                v.analog_needle_color = "#181512".into();
                v.analog_peak_marker_color = "#6366F1".into();
            }
            Self::McIntoshBlue => {
                v.analog_bezel_color = "#0C0E14".into();
                v.analog_face_top = "#0A3A8A".into();
                v.analog_face_bottom = "#041A47".into();
                v.analog_scale_color = "#DCEEFF".into();
                v.analog_overload_color = "#FF4D6D".into();
                v.analog_needle_color = "#F8FAFC".into();
                v.analog_peak_marker_color = "#38BDF8".into();
            }
            Self::DarkObsidian => {
                v.analog_bezel_color = "#12131A".into();
                v.analog_face_top = "#1E2230".into();
                v.analog_face_bottom = "#10121A".into();
                v.analog_scale_color = "#CBD5E1".into();
                v.analog_overload_color = "#EF4444".into();
                v.analog_needle_color = "#F59E0B".into();
                v.analog_peak_marker_color = "#818CF8".into();
            }
            Self::EmeraldGlass => {
                v.analog_bezel_color = "#0D1512".into();
                v.analog_face_top = "#064E3B".into();
                v.analog_face_bottom = "#022C22".into();
                v.analog_scale_color = "#D1FAE5".into();
                v.analog_overload_color = "#F87171".into();
                v.analog_needle_color = "#ECFDF5".into();
                v.analog_peak_marker_color = "#34D399".into();
            }
            Self::WarmAmberTube => {
                v.analog_bezel_color = "#1C140E".into();
                v.analog_face_top = "#92400E".into();
                v.analog_face_bottom = "#451A03".into();
                v.analog_scale_color = "#FEF3C7".into();
                v.analog_overload_color = "#FB7185".into();
                v.analog_needle_color = "#FFFBEB".into();
                v.analog_peak_marker_color = "#FBBF24".into();
            }
        }
    }

    /// True when `v` uses custom colors (not album-art sync) matching this dial-face preset.
    pub fn matches(self, v: &GuiVisualizerTheme) -> bool {
        if v.follow_album_palette {
            return false;
        }
        let mut probe = v.clone();
        self.apply(&mut probe);
        v.analog_bezel_color.eq_ignore_ascii_case(&probe.analog_bezel_color)
            && v.analog_face_top.eq_ignore_ascii_case(&probe.analog_face_top)
            && v.analog_face_bottom
                .eq_ignore_ascii_case(&probe.analog_face_bottom)
            && v.analog_scale_color
                .eq_ignore_ascii_case(&probe.analog_scale_color)
            && v.analog_overload_color
                .eq_ignore_ascii_case(&probe.analog_overload_color)
            && v.analog_needle_color
                .eq_ignore_ascii_case(&probe.analog_needle_color)
            && v.analog_peak_marker_color
                .eq_ignore_ascii_case(&probe.analog_peak_marker_color)
    }
}

/// Identifies any individual customizable color token in [`ResonanceGuiTheme`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorToken {
    // Layout & Surfaces
    WindowBackground,
    MainBackground,
    SidebarBackground,
    TopBarBackground,
    TransportBarBackground,
    CardBackground,
    CardElevatedBackground,
    BorderColor,
    // Text & Lyrics
    TextPrimary,
    TextSecondary,
    TextMuted,
    LyricsActive,
    LyricsUpcoming,
    LyricsPast,
    // Accents & Status
    AccentPrimary,
    AccentSecondary,
    ButtonText,
    BadgeBitPerfectBg,
    BadgeBitPerfectText,
    BadgeHiResBg,
    BadgeHiResText,
    StatusSuccess,
    StatusWarning,
    StatusDanger,
    // VU & Visualizers
    VuPanelBackground,
    AnalogBezel,
    AnalogFaceTop,
    AnalogFaceBottom,
    AnalogScale,
    AnalogOverload,
    AnalogNeedle,
    AnalogPeakMarker,
    LedBackground,
    LedLow,
    LedMid,
    LedWarm,
    LedPeak,
    LedPeakHold,
    SpectrumBackground,
    SpectrumBass,
    SpectrumMid,
    SpectrumTreble,
    SpectrumPeakCap,
    ScopeBackground,
    ScopeGrid,
    ScopeLeft,
    ScopeRight,
}

impl ColorToken {
    pub const LAYOUT_TOKENS: [Self; 8] = [
        Self::WindowBackground,
        Self::MainBackground,
        Self::SidebarBackground,
        Self::TopBarBackground,
        Self::TransportBarBackground,
        Self::CardBackground,
        Self::CardElevatedBackground,
        Self::BorderColor,
    ];

    pub const TEXT_TOKENS: [Self; 6] = [
        Self::TextPrimary,
        Self::TextSecondary,
        Self::TextMuted,
        Self::LyricsActive,
        Self::LyricsUpcoming,
        Self::LyricsPast,
    ];

    pub const ACCENT_TOKENS: [Self; 10] = [
        Self::AccentPrimary,
        Self::AccentSecondary,
        Self::ButtonText,
        Self::BadgeBitPerfectBg,
        Self::BadgeBitPerfectText,
        Self::BadgeHiResBg,
        Self::BadgeHiResText,
        Self::StatusSuccess,
        Self::StatusWarning,
        Self::StatusDanger,
    ];

    pub const VU_ANALOG_TOKENS: [Self; 8] = [
        Self::VuPanelBackground,
        Self::AnalogBezel,
        Self::AnalogFaceTop,
        Self::AnalogFaceBottom,
        Self::AnalogScale,
        Self::AnalogOverload,
        Self::AnalogNeedle,
        Self::AnalogPeakMarker,
    ];

    pub const VU_HORIZON_TOKENS: [Self; 5] = [
        Self::VuPanelBackground,
        Self::AnalogScale,
        Self::AnalogOverload,
        Self::AnalogNeedle,
        Self::AnalogPeakMarker,
    ];

    pub const VU_TUBE_GLOW_TOKENS: [Self; 5] = [
        Self::VuPanelBackground,
        Self::AnalogFaceTop,
        Self::AnalogOverload,
        Self::AnalogNeedle,
        Self::AnalogPeakMarker,
    ];

    pub const VU_LED_TOKENS: [Self; 6] = [
        Self::LedBackground,
        Self::LedLow,
        Self::LedMid,
        Self::LedWarm,
        Self::LedPeak,
        Self::LedPeakHold,
    ];

    pub const VU_SPECTRUM_TOKENS: [Self; 5] = [
        Self::SpectrumBackground,
        Self::SpectrumBass,
        Self::SpectrumMid,
        Self::SpectrumTreble,
        Self::SpectrumPeakCap,
    ];

    pub const VU_SCOPE_TOKENS: [Self; 4] = [
        Self::ScopeBackground,
        Self::ScopeGrid,
        Self::ScopeLeft,
        Self::ScopeRight,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::WindowBackground => "Window Canvas",
            Self::MainBackground => "Main Background",
            Self::SidebarBackground => "Sidebar",
            Self::TopBarBackground => "Top Bar",
            Self::TransportBarBackground => "Transport Bar",
            Self::CardBackground => "Cards & Panels",
            Self::CardElevatedBackground => "Elevated / Chips",
            Self::BorderColor => "Borders & Dividers",
            Self::TextPrimary => "Primary Text",
            Self::TextSecondary => "Secondary Text",
            Self::TextMuted => "Muted Text",
            Self::LyricsActive => "Active Lyric Line",
            Self::LyricsUpcoming => "Upcoming Lyrics",
            Self::LyricsPast => "Past Lyrics",
            Self::AccentPrimary => "Primary Accent",
            Self::AccentSecondary => "Secondary Accent",
            Self::ButtonText => "Primary Button Text",
            Self::BadgeBitPerfectBg => "Bit-Perfect Badge BG",
            Self::BadgeBitPerfectText => "Bit-Perfect Badge Text",
            Self::BadgeHiResBg => "Hi-Res Badge BG",
            Self::BadgeHiResText => "Hi-Res Badge Text",
            Self::StatusSuccess => "Status: Success",
            Self::StatusWarning => "Status: Warning",
            Self::StatusDanger => "Status: Danger",
            Self::VuPanelBackground => "Meter Panel BG",
            Self::AnalogBezel => "Analog Bezel",
            Self::AnalogFaceTop => "Dial Top Backlight",
            Self::AnalogFaceBottom => "Dial Bottom Backlight",
            Self::AnalogScale => "Dial Scale & Ticks",
            Self::AnalogOverload => "Overload (+3 dB)",
            Self::AnalogNeedle => "VU Needle",
            Self::AnalogPeakMarker => "Peak Marker",
            Self::LedBackground => "LED Chassis BG",
            Self::LedLow => "LED Low Range",
            Self::LedMid => "LED Mid Range",
            Self::LedWarm => "LED Warm Range",
            Self::LedPeak => "LED Clip Range",
            Self::LedPeakHold => "LED Peak Cap",
            Self::SpectrumBackground => "Spectrum BG",
            Self::SpectrumBass => "Spectrum Bass",
            Self::SpectrumMid => "Spectrum Midrange",
            Self::SpectrumTreble => "Spectrum Treble",
            Self::SpectrumPeakCap => "Spectrum Peak Caps",
            Self::ScopeBackground => "Scope CRT BG",
            Self::ScopeGrid => "Scope Graticule",
            Self::ScopeLeft => "Scope Left Trace",
            Self::ScopeRight => "Scope Right Trace",
        }
    }

    pub fn get_hex(self, theme: &ResonanceGuiTheme) -> &str {
        match self {
            Self::WindowBackground => &theme.colors.window_background,
            Self::MainBackground => &theme.colors.main_background,
            Self::SidebarBackground => &theme.colors.sidebar_background,
            Self::TopBarBackground => &theme.colors.top_bar_background,
            Self::TransportBarBackground => &theme.colors.transport_bar_background,
            Self::CardBackground => &theme.colors.card_background,
            Self::CardElevatedBackground => &theme.colors.card_elevated_background,
            Self::BorderColor => &theme.colors.border_color,
            Self::TextPrimary => &theme.colors.text_primary,
            Self::TextSecondary => &theme.colors.text_secondary,
            Self::TextMuted => &theme.colors.text_muted,
            Self::LyricsActive => &theme.colors.lyrics_active,
            Self::LyricsUpcoming => &theme.colors.lyrics_upcoming,
            Self::LyricsPast => &theme.colors.lyrics_past,
            Self::AccentPrimary => &theme.colors.accent_primary,
            Self::AccentSecondary => &theme.colors.accent_secondary,
            Self::ButtonText => &theme.colors.button_text,
            Self::BadgeBitPerfectBg => &theme.colors.badge_bit_perfect_bg,
            Self::BadgeBitPerfectText => &theme.colors.badge_bit_perfect_text,
            Self::BadgeHiResBg => &theme.colors.badge_hires_bg,
            Self::BadgeHiResText => &theme.colors.badge_hires_text,
            Self::StatusSuccess => &theme.colors.status_success,
            Self::StatusWarning => &theme.colors.status_warning,
            Self::StatusDanger => &theme.colors.status_danger,
            Self::VuPanelBackground => &theme.visualizers.panel_background,
            Self::AnalogBezel => &theme.visualizers.analog_bezel_color,
            Self::AnalogFaceTop => &theme.visualizers.analog_face_top,
            Self::AnalogFaceBottom => &theme.visualizers.analog_face_bottom,
            Self::AnalogScale => &theme.visualizers.analog_scale_color,
            Self::AnalogOverload => &theme.visualizers.analog_overload_color,
            Self::AnalogNeedle => &theme.visualizers.analog_needle_color,
            Self::AnalogPeakMarker => &theme.visualizers.analog_peak_marker_color,
            Self::LedBackground => &theme.visualizers.led_background,
            Self::LedLow => &theme.visualizers.led_low_color,
            Self::LedMid => &theme.visualizers.led_mid_color,
            Self::LedWarm => &theme.visualizers.led_warm_color,
            Self::LedPeak => &theme.visualizers.led_peak_color,
            Self::LedPeakHold => &theme.visualizers.led_peak_hold_color,
            Self::SpectrumBackground => &theme.visualizers.spectrum_background,
            Self::SpectrumBass => &theme.visualizers.spectrum_bass_color,
            Self::SpectrumMid => &theme.visualizers.spectrum_mid_color,
            Self::SpectrumTreble => &theme.visualizers.spectrum_treble_color,
            Self::SpectrumPeakCap => &theme.visualizers.spectrum_peak_cap_color,
            Self::ScopeBackground => &theme.visualizers.scope_background,
            Self::ScopeGrid => &theme.visualizers.scope_grid_color,
            Self::ScopeLeft => &theme.visualizers.scope_left_color,
            Self::ScopeRight => &theme.visualizers.scope_right_color,
        }
    }

    pub fn set_hex(self, theme: &mut ResonanceGuiTheme, hex_u32: u32) {
        let formatted = format_hex_color(hex_u32);
        match self {
            Self::WindowBackground => theme.colors.window_background = formatted,
            Self::MainBackground => theme.colors.main_background = formatted,
            Self::SidebarBackground => theme.colors.sidebar_background = formatted,
            Self::TopBarBackground => theme.colors.top_bar_background = formatted,
            Self::TransportBarBackground => theme.colors.transport_bar_background = formatted,
            Self::CardBackground => theme.colors.card_background = formatted,
            Self::CardElevatedBackground => theme.colors.card_elevated_background = formatted,
            Self::BorderColor => theme.colors.border_color = formatted,
            Self::TextPrimary => theme.colors.text_primary = formatted,
            Self::TextSecondary => theme.colors.text_secondary = formatted,
            Self::TextMuted => theme.colors.text_muted = formatted,
            Self::LyricsActive => theme.colors.lyrics_active = formatted,
            Self::LyricsUpcoming => theme.colors.lyrics_upcoming = formatted,
            Self::LyricsPast => theme.colors.lyrics_past = formatted,
            Self::AccentPrimary => theme.colors.accent_primary = formatted,
            Self::AccentSecondary => theme.colors.accent_secondary = formatted,
            Self::ButtonText => theme.colors.button_text = formatted,
            Self::BadgeBitPerfectBg => theme.colors.badge_bit_perfect_bg = formatted,
            Self::BadgeBitPerfectText => theme.colors.badge_bit_perfect_text = formatted,
            Self::BadgeHiResBg => theme.colors.badge_hires_bg = formatted,
            Self::BadgeHiResText => theme.colors.badge_hires_text = formatted,
            Self::StatusSuccess => theme.colors.status_success = formatted,
            Self::StatusWarning => theme.colors.status_warning = formatted,
            Self::StatusDanger => theme.colors.status_danger = formatted,
            Self::VuPanelBackground => theme.visualizers.panel_background = formatted,
            Self::AnalogBezel => theme.visualizers.analog_bezel_color = formatted,
            Self::AnalogFaceTop => theme.visualizers.analog_face_top = formatted,
            Self::AnalogFaceBottom => theme.visualizers.analog_face_bottom = formatted,
            Self::AnalogScale => theme.visualizers.analog_scale_color = formatted,
            Self::AnalogOverload => theme.visualizers.analog_overload_color = formatted,
            Self::AnalogNeedle => theme.visualizers.analog_needle_color = formatted,
            Self::AnalogPeakMarker => theme.visualizers.analog_peak_marker_color = formatted,
            Self::LedBackground => theme.visualizers.led_background = formatted,
            Self::LedLow => theme.visualizers.led_low_color = formatted,
            Self::LedMid => theme.visualizers.led_mid_color = formatted,
            Self::LedWarm => theme.visualizers.led_warm_color = formatted,
            Self::LedPeak => theme.visualizers.led_peak_color = formatted,
            Self::LedPeakHold => theme.visualizers.led_peak_hold_color = formatted,
            Self::SpectrumBackground => theme.visualizers.spectrum_background = formatted,
            Self::SpectrumBass => theme.visualizers.spectrum_bass_color = formatted,
            Self::SpectrumMid => theme.visualizers.spectrum_mid_color = formatted,
            Self::SpectrumTreble => theme.visualizers.spectrum_treble_color = formatted,
            Self::SpectrumPeakCap => theme.visualizers.spectrum_peak_cap_color = formatted,
            Self::ScopeBackground => theme.visualizers.scope_background = formatted,
            Self::ScopeGrid => theme.visualizers.scope_grid_color = formatted,
            Self::ScopeLeft => theme.visualizers.scope_left_color = formatted,
            Self::ScopeRight => theme.visualizers.scope_right_color = formatted,
        }
    }
}

/// Metadata summary for a user-saved `.resonance-theme.json` file on disk.
#[derive(Debug, Clone)]
pub struct SavedThemeEntry {
    pub path: PathBuf,
    pub name: String,
    pub author: String,
    pub accent_hex: u32,
    pub bg_hex: u32,
}

impl ResonanceGuiTheme {
    // -------------------------------------------------------------------------
    // Built-In Crafted Audiophile Presets
    // -------------------------------------------------------------------------

    pub fn builtin_presets() -> Vec<Self> {
        vec![
            Self::nordic_frosted_glass(),
            Self::obsidian_studio(),
            Self::mcintosh_blue(),
            Self::warm_tube_amp(),
            Self::cyberpunk_neon(),
            Self::daylight_hifi_paper(),
        ]
    }

    /// Obsidian Studio: dark charcoal surfaces with indigo accents.
    pub fn obsidian_studio() -> Self {
        Self {
            schema_version: THEME_SCHEMA_VERSION,
            name: "Obsidian Studio".into(),
            author: "Resonance".into(),
            description: "Dark charcoal surfaces with indigo accents and warm VU dials.".into(),
            base_mode: ThemeBaseMode::Dark,
            colors: GuiColors::default(),
            typography: GuiTypography::default(),
            surfaces: GuiSurfaces::default(),
            visualizers: GuiVisualizerTheme::default(),
        }
    }

    /// Sapphire Glass Hi-Fi: dark faceplate with blue meters and silver text.
    pub fn mcintosh_blue() -> Self {
        let mut t = Self::obsidian_studio();
        t.name = "Sapphire Glass Hi-Fi".into();
        t.description = "Black faceplate with blue VU meters and silver accents.".into();
        t.colors.window_background = "#05070B".into();
        t.colors.main_background = "#080B12".into();
        t.colors.sidebar_background = "#0B0F18".into();
        t.colors.top_bar_background = "#0D121D".into();
        t.colors.transport_bar_background = "#070A10".into();
        t.colors.card_background = "#101624".into();
        t.colors.card_elevated_background = "#172034".into();
        t.colors.border_color = "#1F355E".into();
        t.colors.accent_primary = "#2563EB".into();
        t.colors.accent_secondary = "#38BDF8".into();
        t.colors.badge_bit_perfect_bg = "#082F49".into();
        t.colors.badge_bit_perfect_text = "#7DD3FC".into();
        t.surfaces.corner_radius_px = 6.0;
        t.surfaces.now_playing_album_tint_strength = 0.55;
        t.visualizers.follow_album_palette = false;
        AnalogFacePreset::McIntoshBlue.apply(&mut t.visualizers);
        t.visualizers.spectrum_bass_color = "#1D4ED8".into();
        t.visualizers.spectrum_mid_color = "#38BDF8".into();
        t.visualizers.spectrum_treble_color = "#BAE6FD".into();
        t.visualizers.scope_left_color = "#38BDF8".into();
        t.visualizers.scope_right_color = "#60A5FA".into();
        t.visualizers.led_low_color = "#0284C7".into();
        t.visualizers.led_mid_color = "#38BDF8".into();
        t
    }

    /// Warm Tube Amp: dark brown surfaces with amber accents and serif lyrics.
    pub fn warm_tube_amp() -> Self {
        let mut t = Self::obsidian_studio();
        t.name = "Warm Tube Amp".into();
        t.description = "Dark walnut tones with amber accents and serif lyrics.".into();
        t.colors.window_background = "#0E0A07".into();
        t.colors.main_background = "#140F0B".into();
        t.colors.sidebar_background = "#19120D".into();
        t.colors.top_bar_background = "#1C140E".into();
        t.colors.transport_bar_background = "#120D09".into();
        t.colors.card_background = "#211811".into();
        t.colors.card_elevated_background = "#2C2017".into();
        t.colors.border_color = "#423022".into();
        t.colors.text_primary = "#FFFBEB".into();
        t.colors.text_secondary = "#E7D5BE".into();
        t.colors.text_muted = "#B09679".into();
        t.colors.lyrics_active = "#FEF3C7".into();
        t.colors.lyrics_upcoming = "#E7D5BE".into();
        t.colors.lyrics_past = "#9C8166".into();
        t.colors.accent_primary = "#D97706".into();
        t.colors.accent_secondary = "#F59E0B".into();
        t.colors.badge_bit_perfect_bg = "#451A03".into();
        t.colors.badge_bit_perfect_text = "#FCD34D".into();
        t.typography.lyrics_font_family = "Georgia".into();
        t.typography.lyrics_italic = true;
        t.surfaces.corner_radius_px = 12.0;
        t.visualizers.follow_album_palette = false;
        AnalogFacePreset::WarmAmberTube.apply(&mut t.visualizers);
        t.visualizers.spectrum_bass_color = "#B45309".into();
        t.visualizers.spectrum_mid_color = "#F59E0B".into();
        t.visualizers.spectrum_treble_color = "#FDE68A".into();
        t.visualizers.scope_left_color = "#F59E0B".into();
        t.visualizers.scope_right_color = "#FB923C".into();
        t.visualizers.led_low_color = "#D97706".into();
        t.visualizers.led_mid_color = "#F59E0B".into();
        t.visualizers.led_warm_color = "#F97316".into();
        t
    }

    /// Nordic Frosted Glass: translucent blurred slate surfaces.
    pub fn nordic_frosted_glass() -> Self {
        let mut t = Self::obsidian_studio();
        t.name = "Nordic Frosted Glass".into();
        t.description = "Translucent slate surfaces with cool blue accents.".into();
        t.colors.window_background = "#0E131B".into();
        t.colors.main_background = "#121824".into();
        t.colors.sidebar_background = "#151D2B".into();
        t.colors.top_bar_background = "#161F2E".into();
        t.colors.transport_bar_background = "#101622".into();
        t.colors.card_background = "#1B2536".into();
        t.colors.card_elevated_background = "#233046".into();
        t.colors.border_color = "#3B4D6B".into();
        t.colors.text_primary = "#F1F5F9".into();
        t.colors.text_secondary = "#CBD5E1".into();
        t.colors.text_muted = "#8FA3BF".into();
        t.colors.accent_primary = "#38BDF8".into();
        t.colors.accent_secondary = "#818CF8".into();
        t.surfaces.window_backdrop = WindowBackdropMode::Blurred;
        t.surfaces.window_opacity = 0.78;
        t.surfaces.sidebar_opacity = 0.72;
        t.surfaces.top_bar_opacity = 0.74;
        t.surfaces.transport_bar_opacity = 0.80;
        t.surfaces.card_opacity = 0.68;
        t.surfaces.now_playing_glass_opacity = 0.52;
        t.surfaces.border_opacity = 0.55;
        t.surfaces.corner_radius_px = 14.0;
        t.visualizers.default_style = VuStyle::SpectrumBars;
        t.visualizers.panel_opacity = 0.58;
        t.visualizers.spectrum_bass_color = "#38BDF8".into();
        t.visualizers.spectrum_mid_color = "#818CF8".into();
        t.visualizers.spectrum_treble_color = "#E0F2FE".into();
        t
    }

    /// Cyberpunk Neon: high-contrast dark theme with cyan and magenta meters.
    pub fn cyberpunk_neon() -> Self {
        let mut t = Self::obsidian_studio();
        t.name = "Cyberpunk Neon".into();
        t.description = "High-contrast dark surfaces with magenta and cyan accents.".into();
        t.colors.window_background = "#06040C".into();
        t.colors.main_background = "#090612".into();
        t.colors.sidebar_background = "#0D0919".into();
        t.colors.top_bar_background = "#100B20".into();
        t.colors.transport_bar_background = "#0A0614".into();
        t.colors.card_background = "#140E26".into();
        t.colors.card_elevated_background = "#1E1538".into();
        t.colors.border_color = "#4C1D95".into();
        t.colors.text_primary = "#FAF5FF".into();
        t.colors.text_secondary = "#E9D5FF".into();
        t.colors.text_muted = "#A78BFA".into();
        t.colors.lyrics_active = "#22D3EE".into();
        t.colors.accent_primary = "#EC4899".into();
        t.colors.accent_secondary = "#22D3EE".into();
        t.colors.badge_bit_perfect_bg = "#164E63".into();
        t.colors.badge_bit_perfect_text = "#67E8F9".into();
        t.colors.badge_hires_bg = "#701A75".into();
        t.colors.badge_hires_text = "#F5D0FE".into();
        t.surfaces.corner_radius_px = 4.0;
        t.visualizers.default_style = VuStyle::Oscilloscope;
        t.visualizers.follow_album_palette = false;
        t.visualizers.scope_background = "#07040F".into();
        t.visualizers.scope_left_color = "#EC4899".into();
        t.visualizers.scope_right_color = "#22D3EE".into();
        t.visualizers.scope_trace_thickness = 2.6;
        t.visualizers.scope_glow_opacity = 0.48;
        t.visualizers.spectrum_bass_color = "#EC4899".into();
        t.visualizers.spectrum_mid_color = "#A855F7".into();
        t.visualizers.spectrum_treble_color = "#22D3EE".into();
        t.visualizers.led_low_color = "#22D3EE".into();
        t.visualizers.led_mid_color = "#A855F7".into();
        t.visualizers.led_warm_color = "#EC4899".into();
        t.visualizers.led_peak_color = "#F43F5E".into();
        t
    }

    /// Daylight Hi-Fi Paper: warm light theme with dark charcoal text.
    pub fn daylight_hifi_paper() -> Self {
        let mut t = Self::obsidian_studio();
        t.name = "Daylight Hi-Fi Paper".into();
        t.description = "Warm off-white light theme with dark charcoal text.".into();
        t.base_mode = ThemeBaseMode::Light;
        t.colors.window_background = "#F3F1EC".into();
        t.colors.main_background = "#F8F6F2".into();
        t.colors.sidebar_background = "#ECE8E0".into();
        t.colors.top_bar_background = "#F1EEE8".into();
        t.colors.transport_bar_background = "#E6E1D7".into();
        t.colors.card_background = "#FFFFFF".into();
        t.colors.card_elevated_background = "#F3EFE7".into();
        t.colors.border_color = "#D6CFC2".into();
        t.colors.text_primary = "#1C1917".into();
        t.colors.text_secondary = "#44403C".into();
        t.colors.text_muted = "#78716C".into();
        t.colors.lyrics_active = "#0F172A".into();
        t.colors.lyrics_upcoming = "#44403C".into();
        t.colors.lyrics_past = "#A8A29E".into();
        t.colors.accent_primary = "#0F766E".into();
        t.colors.accent_secondary = "#B45309".into();
        t.colors.button_text = "#FFFFFF".into();
        t.colors.badge_bit_perfect_bg = "#CCFBF1".into();
        t.colors.badge_bit_perfect_text = "#0F766E".into();
        t.colors.badge_hires_bg = "#FEF3C7".into();
        t.colors.badge_hires_text = "#92400E".into();
        t.surfaces.now_playing_album_tint_strength = 0.25;
        t.surfaces.now_playing_glass_opacity = 0.86;
        t.surfaces.corner_radius_px = 10.0;
        t.visualizers.panel_background = "#E8E3D9".into();
        t.visualizers.panel_opacity = 0.92;
        t.visualizers.follow_album_palette = false;
        AnalogFacePreset::VintageCream.apply(&mut t.visualizers);
        t
    }

    /// Convert the active theme between a genuine Light palette and a genuine Dark palette,
    /// preserving the theme's signature hue tint, fonts, display scale, corner radius,
    /// and visualizer style.
    ///
    /// When returning a built-in preset to its native polarity, restores its hand-crafted
    /// surface/text/badge palette cleanly without cumulative drift.
    pub fn switch_base_mode(&mut self, target: ThemeBaseMode) {
        if self.base_mode == target {
            return;
        }
        self.base_mode = target;

        // If this theme matches a built-in preset whose native mode equals `target`,
        // restore its exact hand-crafted colors & panel surface so Dark <-> Light <-> Dark
        // round-trips cleanly without drift (while preserving user fonts/scale/VU style).
        if let Some(native) = Self::builtin_presets()
            .into_iter()
            .find(|p| p.name.eq_ignore_ascii_case(&self.name) && p.base_mode == target)
        {
            self.colors = native.colors;
            self.visualizers.panel_background = native.visualizers.panel_background;
            self.surfaces.now_playing_glass_opacity = native.surfaces.now_playing_glass_opacity;
            return;
        }

        // Extract the theme's signature tint hue & saturation from its main/card surface,
        // falling back to the primary accent hue if the current surface is neutral grey.
        let card_hex = self.hex(&self.colors.card_background, 0x161822);
        let accent_hex = self.accent_primary_hex();
        let (card_h, card_s, _) = rgb_to_hsl(card_hex);
        let (accent_h, accent_s, accent_l) = rgb_to_hsl(accent_hex);
        let (sec_h, sec_s, sec_l) = rgb_to_hsl(self.accent_secondary_hex());
        let (bp_h, _, _) = rgb_to_hsl(self.hex(&self.colors.badge_bit_perfect_text, 0x10B981));
        let (hr_h, _, _) = rgb_to_hsl(self.hex(&self.colors.badge_hires_text, 0xF59E0B));

        let (hue, base_sat) = if card_s >= 0.06 {
            (card_h, card_s)
        } else {
            (accent_h, (accent_s * 0.22).clamp(0.05, 0.22))
        };

        match target {
            ThemeBaseMode::Light => {
                let s_canvas = (base_sat * 0.42).clamp(0.04, 0.24);
                let s_border = (base_sat * 0.48).clamp(0.08, 0.28);
                let s_ink = (base_sat * 0.30).clamp(0.04, 0.20);

                self.colors.window_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.93));
                self.colors.main_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.96));
                self.colors.sidebar_background =
                    format_hex_color(hsl_to_rgb(hue, (s_canvas * 1.1).min(0.28), 0.91));
                self.colors.top_bar_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.94));
                self.colors.transport_bar_background =
                    format_hex_color(hsl_to_rgb(hue, (s_canvas * 1.15).min(0.28), 0.89));
                self.colors.card_background =
                    format_hex_color(hsl_to_rgb(hue, s_canvas * 0.35, 0.99));
                self.colors.card_elevated_background =
                    format_hex_color(hsl_to_rgb(hue, (s_canvas * 1.05).min(0.26), 0.92));
                self.colors.border_color = format_hex_color(hsl_to_rgb(hue, s_border, 0.78));

                self.colors.text_primary = format_hex_color(hsl_to_rgb(hue, s_ink, 0.11));
                self.colors.text_secondary = format_hex_color(hsl_to_rgb(hue, s_ink, 0.27));
                self.colors.text_muted = format_hex_color(hsl_to_rgb(hue, s_ink * 0.85, 0.43));
                self.colors.lyrics_active = format_hex_color(hsl_to_rgb(hue, s_ink, 0.08));
                self.colors.lyrics_upcoming = format_hex_color(hsl_to_rgb(hue, s_ink, 0.28));
                self.colors.lyrics_past = format_hex_color(hsl_to_rgb(hue, s_ink * 0.75, 0.54));

                // Deepen overly bright pastel accents slightly so active borders & labels
                // stay crisp on light surfaces.
                if accent_l > 0.50 {
                    let deepened = hsl_to_rgb(accent_h, accent_s.clamp(0.45, 0.92), 0.42);
                    self.colors.accent_primary = format_hex_color(deepened);
                }
                if sec_l > 0.52 {
                    let deepened = hsl_to_rgb(sec_h, sec_s.clamp(0.42, 0.90), 0.40);
                    self.colors.accent_secondary = format_hex_color(deepened);
                }
                self.colors.button_text = format_hex_color(ensure_readable_foreground(
                    self.accent_primary_hex(),
                    0xFFFFFF,
                ));

                self.colors.badge_bit_perfect_bg =
                    format_hex_color(hsl_to_rgb(bp_h, 0.58, 0.89));
                self.colors.badge_bit_perfect_text =
                    format_hex_color(hsl_to_rgb(bp_h, 0.75, 0.24));
                self.colors.badge_hires_bg = format_hex_color(hsl_to_rgb(hr_h, 0.78, 0.90));
                self.colors.badge_hires_text = format_hex_color(hsl_to_rgb(hr_h, 0.80, 0.26));

                self.visualizers.panel_background =
                    format_hex_color(hsl_to_rgb(hue, s_canvas, 0.89));
                self.surfaces.now_playing_glass_opacity =
                    self.surfaces.now_playing_glass_opacity.max(0.80);
            }
            ThemeBaseMode::Dark => {
                let s_canvas = (base_sat * 1.25).clamp(0.10, 0.34);
                let s_border = (base_sat * 1.35).clamp(0.14, 0.38);
                let s_ink = (base_sat * 0.25).clamp(0.04, 0.20);

                self.colors.window_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.05));
                self.colors.main_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.07));
                self.colors.sidebar_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.09));
                self.colors.top_bar_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.10));
                self.colors.transport_bar_background =
                    format_hex_color(hsl_to_rgb(hue, s_canvas, 0.06));
                self.colors.card_background = format_hex_color(hsl_to_rgb(hue, s_canvas, 0.12));
                self.colors.card_elevated_background =
                    format_hex_color(hsl_to_rgb(hue, s_canvas, 0.16));
                self.colors.border_color = format_hex_color(hsl_to_rgb(hue, s_border, 0.26));

                self.colors.text_primary = format_hex_color(hsl_to_rgb(hue, s_ink, 0.96));
                self.colors.text_secondary = format_hex_color(hsl_to_rgb(hue, s_ink, 0.81));
                self.colors.text_muted = format_hex_color(hsl_to_rgb(hue, s_ink * 0.9, 0.62));
                self.colors.lyrics_active = format_hex_color(hsl_to_rgb(hue, s_ink, 0.98));
                self.colors.lyrics_upcoming = format_hex_color(hsl_to_rgb(hue, s_ink, 0.83));
                self.colors.lyrics_past = format_hex_color(hsl_to_rgb(hue, s_ink * 0.8, 0.56));

                // Lift overly dark accents slightly so they glow cleanly on dark surfaces.
                if accent_l < 0.44 {
                    let lifted = hsl_to_rgb(accent_h, accent_s.clamp(0.50, 0.92), 0.52);
                    self.colors.accent_primary = format_hex_color(lifted);
                }
                if sec_l < 0.46 {
                    let lifted = hsl_to_rgb(sec_h, sec_s.clamp(0.50, 0.92), 0.58);
                    self.colors.accent_secondary = format_hex_color(lifted);
                }
                self.colors.button_text = format_hex_color(ensure_readable_foreground(
                    self.accent_primary_hex(),
                    0xFFFFFF,
                ));

                self.colors.badge_bit_perfect_bg =
                    format_hex_color(hsl_to_rgb(bp_h, 0.72, 0.16));
                self.colors.badge_bit_perfect_text =
                    format_hex_color(hsl_to_rgb(bp_h, 0.75, 0.72));
                self.colors.badge_hires_bg = format_hex_color(hsl_to_rgb(hr_h, 0.74, 0.17));
                self.colors.badge_hires_text = format_hex_color(hsl_to_rgb(hr_h, 0.88, 0.76));

                self.visualizers.panel_background =
                    format_hex_color(hsl_to_rgb(hue, s_canvas, 0.08));
            }
        }
    }

    /// Switch the window backdrop mode (`Opaque`, `Transparent`, or `Blurred Glass`) and
    /// immediately apply sensible default surface opacity slider values for that mode so the
    /// change is visible in one click while remaining fully customizable via the sliders below.
    pub fn set_window_backdrop(&mut self, mode: WindowBackdropMode) {
        self.surfaces.window_backdrop = mode;
        let is_light = self.base_mode == ThemeBaseMode::Light;
        match mode {
            WindowBackdropMode::Opaque => {
                self.surfaces.window_opacity = 1.00;
                self.surfaces.sidebar_opacity = 1.00;
                self.surfaces.top_bar_opacity = 1.00;
                self.surfaces.transport_bar_opacity = 1.00;
                self.surfaces.card_opacity = 1.00;
                self.surfaces.now_playing_glass_opacity = if is_light { 0.86 } else { 0.72 };
                self.surfaces.border_opacity = 1.00;
            }
            WindowBackdropMode::Transparent => {
                self.surfaces.window_opacity = 0.62;
                self.surfaces.sidebar_opacity = 0.56;
                self.surfaces.top_bar_opacity = 0.60;
                self.surfaces.transport_bar_opacity = 0.72;
                self.surfaces.card_opacity = 0.54;
                self.surfaces.now_playing_glass_opacity = if is_light { 0.72 } else { 0.50 };
                self.surfaces.border_opacity = 0.70;
            }
            WindowBackdropMode::Blurred => {
                self.surfaces.window_opacity = 0.72;
                self.surfaces.sidebar_opacity = 0.65;
                self.surfaces.top_bar_opacity = 0.68;
                self.surfaces.transport_bar_opacity = 0.78;
                self.surfaces.card_opacity = 0.62;
                self.surfaces.now_playing_glass_opacity = if is_light { 0.78 } else { 0.56 };
                self.surfaces.border_opacity = 0.60;
            }
        }
    }

    /// Effective OS window backdrop passed to GPUI. If the user starts from `Opaque` and
    /// manually dials any outer surface opacity below 100%, automatically enable OS window
    /// translucency so the slider adjustment takes visible effect.
    pub fn effective_window_backdrop(&self) -> WindowBackgroundAppearance {
        if self.surfaces.window_backdrop == WindowBackdropMode::Opaque
            && (self.surfaces.window_opacity < 0.995
                || self.surfaces.sidebar_opacity < 0.995
                || self.surfaces.transport_bar_opacity < 0.995)
        {
            WindowBackgroundAppearance::Transparent
        } else {
            self.surfaces.window_backdrop.to_gpui()
        }
    }

    /// True when the window should render as a translucent/blurred desktop surface without
    /// stacking redundant opaque canvas layers underneath the sidebar, main area, and transport bar.
    pub fn is_translucent(&self) -> bool {
        self.effective_window_backdrop() != WindowBackgroundAppearance::Opaque
    }

    // -------------------------------------------------------------------------
    // Resolved Color, Typography & Surface Accessors
    // -------------------------------------------------------------------------

    pub fn hex(&self, s: &str, fallback: u32) -> u32 {
        parse_hex_color(s).unwrap_or(fallback)
    }

    pub fn window_bg(&self) -> Rgba {
        rgb(self.hex(&self.colors.window_background, 0x0A0B0F))
            .opacity(self.surfaces.window_opacity.clamp(0.15, 1.0))
    }

    pub fn main_bg(&self) -> Rgba {
        rgb(self.hex(&self.colors.main_background, 0x0D0E13))
            .opacity(self.surfaces.window_opacity.clamp(0.15, 1.0))
    }

    pub fn sidebar_bg(&self) -> Rgba {
        rgb(self.hex(&self.colors.sidebar_background, 0x111217))
            .opacity(self.surfaces.sidebar_opacity.clamp(0.15, 1.0))
    }

    pub fn top_bar_bg(&self) -> Rgba {
        rgb(self.hex(&self.colors.top_bar_background, 0x13151C))
            .opacity(self.surfaces.top_bar_opacity.clamp(0.15, 1.0))
    }

    pub fn transport_bg_hex(&self) -> u32 {
        self.hex(&self.colors.transport_bar_background, 0x0F1015)
    }

    pub fn card_bg(&self) -> Rgba {
        rgb(self.hex(&self.colors.card_background, 0x161822))
            .opacity(self.surfaces.card_opacity.clamp(0.15, 1.0))
    }

    pub fn card_elevated_bg(&self) -> Rgba {
        rgb(self.hex(&self.colors.card_elevated_background, 0x1C1F2B))
            .opacity(self.surfaces.card_opacity.clamp(0.15, 1.0))
    }

    pub fn border(&self) -> Rgba {
        rgb(self.hex(&self.colors.border_color, 0x262A38))
            .opacity(self.surfaces.border_opacity.clamp(0.05, 1.0))
    }

    pub fn text_primary(&self) -> Rgba {
        rgb(self.hex(&self.colors.text_primary, 0xF8FAFC))
    }

    pub fn text_secondary(&self) -> Rgba {
        rgb(self.hex(&self.colors.text_secondary, 0xCBD5E1))
    }

    pub fn text_muted(&self) -> Rgba {
        rgb(self.hex(&self.colors.text_muted, 0x94A3B8))
    }

    pub fn accent_primary_hex(&self) -> u32 {
        self.hex(&self.colors.accent_primary, 0x6366F1)
    }

    pub fn accent_secondary_hex(&self) -> u32 {
        self.hex(&self.colors.accent_secondary, 0x10B981)
    }

    pub fn success_hex(&self) -> u32 {
        self.hex(&self.colors.status_success, 0x10B981)
    }

    pub fn warning_hex(&self) -> u32 {
        self.hex(&self.colors.status_warning, 0xF59E0B)
    }

    pub fn danger_hex(&self) -> u32 {
        self.hex(&self.colors.status_danger, 0xEF4444)
    }

    pub fn radius(&self) -> Pixels {
        px(self.surfaces.corner_radius_px.clamp(0.0, 22.0))
    }

    pub fn radius_lg(&self) -> Pixels {
        px((self.surfaces.corner_radius_px + 4.0).clamp(0.0, 26.0))
    }

    pub fn radius_sm(&self) -> Pixels {
        px((self.surfaces.corner_radius_px * 0.6).clamp(0.0, 14.0))
    }

    pub fn ui_font(&self) -> SharedString {
        let f = self.typography.ui_font_family.trim();
        if f.is_empty() || f == SYSTEM_UI_FONT_SENTINEL {
            RESOLVED_SYSTEM_UI_FONT
                .get()
                .cloned()
                .unwrap_or_else(|| SharedString::new_static(SYSTEM_UI_FONT_SENTINEL))
        } else {
            f.to_string().into()
        }
    }

    pub fn mono_font(&self) -> SharedString {
        let f = self.typography.mono_font_family.trim();
        if f.is_empty() {
            "DejaVu Sans Mono".into()
        } else {
            f.to_string().into()
        }
    }

    pub fn lyrics_font(&self) -> SharedString {
        let f = self.typography.lyrics_font_family.trim();
        if f.is_empty() || f == SYSTEM_UI_FONT_SENTINEL {
            self.ui_font()
        } else {
            f.to_string().into()
        }
    }

    pub fn format_section_label(&self, text: &str) -> String {
        if self.typography.uppercase_section_labels {
            text.to_uppercase()
        } else {
            text.to_string()
        }
    }

    /// Typography sizes expressed in `rem` so `window.set_rem_size(px(BASE_REM_PX * rem_scale))`
    /// uniformly scales every font, button, input, and layout spacing together.
    pub fn font_base(&self) -> Rems {
        rems(self.typography.base_font_size.clamp(10.0, 26.0) / 16.0)
    }

    pub fn font_heading(&self) -> Rems {
        rems(self.typography.heading_font_size.clamp(14.0, 40.0) / 16.0)
    }

    pub fn font_small(&self) -> Rems {
        rems(self.typography.small_font_size.clamp(10.0, 20.0) / 16.0)
    }

    pub fn font_mono(&self) -> Rems {
        rems(self.typography.mono_font_size.clamp(10.0, 22.0) / 16.0)
    }

    /// Resolve effective display scaling from either the user's manual override or the OS/DE scale.
    pub fn resolve_scale(&self, gpui_window_scale: f32, portal_text_scale: f32) -> UiScaleResolution {
        resolve_ui_scale(
            self.surfaces.ui_scale_override,
            gpui_window_scale,
            portal_text_scale,
            detect_system_de_scale(),
        )
    }

    /// Synchronize this theme into GPUI Kit's global `Theme` (both `colors` and `tokens`),
    /// apply native OS window backdrop (`Opaque`, `Transparent`, or `Blurred`), and apply
    /// automatic system/DE or user-overridden UI scaling via `window.set_rem_size`.
    pub fn apply_to_gpui(&self, window: Option<&mut Window>, cx: &mut App) -> UiScaleResolution {
        let mode = match self.base_mode {
            ThemeBaseMode::Dark => ThemeMode::Dark,
            ThemeBaseMode::Light => ThemeMode::Light,
        };
        GpuiTheme::change(mode, None, cx);
        let _ = resolve_system_ui_font(cx);

        let win_scale = window.as_deref().map(|w| w.scale_factor()).unwrap_or(1.0);
        let portal_text_scale = cx.text_scale_factor();
        let scale = self.resolve_scale(win_scale, portal_text_scale);

        let bg_hex = self.hex(&self.colors.window_background, 0x0A0B0F);
        let card_hex = self.hex(&self.colors.card_background, 0x161822);
        let elevated_hex = self.hex(&self.colors.card_elevated_background, 0x1C1F2B);
        let fg_hex = self.hex(&self.colors.text_primary, 0xF8FAFC);
        let primary_hex = self.accent_primary_hex();
        let preferred_btn_fg = self.hex(&self.colors.button_text, 0xFFFFFF);
        let danger_hex = self.danger_hex();
        let success_hex = self.success_hex();
        let warning_hex = self.warning_hex();

        // Derive every interactive button/tab/list background from the active theme's
        // actual surface + accent colors so switching Dark/Light polarity or customizing
        // colors never leaks clashing default tokens (e.g. light-grey pill + white text).
        // Keeping derived hover/active pills readable against `fg_hex` guarantees that
        // Ghost buttons remain crisp in both normal (transparent over canvas) and selected states.
        let canvas_fg_hex = ensure_readable_foreground(card_hex, fg_hex);
        let hover_bg_hex = ensure_surface_contrast(
            blend_hex(elevated_hex, primary_hex, 0.18),
            bg_hex,
            canvas_fg_hex,
        );
        let active_bg_hex = ensure_surface_contrast(
            blend_hex(elevated_hex, primary_hex, 0.30),
            bg_hex,
            canvas_fg_hex,
        );
        let primary_hover_hex = blend_hex(primary_hex, fg_hex, 0.10);
        let primary_active_hex = blend_hex(primary_hex, bg_hex, 0.14);
        let info_hex = self.accent_secondary_hex();

        // Enforce WCAG AA (>= 4.5:1) contrast on every button foreground automatically.
        let primary_fg_hex = ensure_readable_foreground(primary_hex, preferred_btn_fg);
        let secondary_fg_hex = ensure_readable_foreground(active_bg_hex, canvas_fg_hex);
        let button_fg_hex = ensure_readable_foreground(elevated_hex, canvas_fg_hex);
        let accent_fg_hex = ensure_readable_foreground(hover_bg_hex, canvas_fg_hex);
        let danger_fg_hex = ensure_readable_foreground(danger_hex, 0xFFFFFF);
        let success_fg_hex = ensure_readable_foreground(success_hex, 0xFFFFFF);
        let warning_fg_hex = ensure_readable_foreground(warning_hex, 0x0B0D14);
        let info_fg_hex = ensure_readable_foreground(info_hex, 0xFFFFFF);

        let bg: Hsla = self.window_bg().into();
        let fg: Hsla = self.text_primary().into();
        let muted_fg: Hsla = self.text_muted().into();
        let border: Hsla = self.border().into();
        let primary: Hsla = rgb(primary_hex).into();
        let primary_hover: Hsla = rgb(primary_hover_hex).into();
        let primary_active: Hsla = rgb(primary_active_hex).into();
        let primary_fg: Hsla = rgb(primary_fg_hex).into();
        let secondary: Hsla = rgb(elevated_hex).into();
        let secondary_hover: Hsla = rgb(hover_bg_hex).into();
        let secondary_active: Hsla = rgb(active_bg_hex).into();
        let secondary_fg: Hsla = rgb(secondary_fg_hex).into();
        let button_fg: Hsla = rgb(button_fg_hex).into();
        let accent_bg: Hsla = rgb(hover_bg_hex).into();
        let accent_fg: Hsla = rgb(accent_fg_hex).into();
        let sidebar: Hsla = self.sidebar_bg().into();
        let input_bg: Hsla = self.card_elevated_bg().into();
        let popover_bg: Hsla = rgb(card_hex).into();
        let danger: Hsla = rgb(danger_hex).into();
        let danger_hover: Hsla = rgb(blend_hex(danger_hex, fg_hex, 0.10)).into();
        let danger_active: Hsla = rgb(blend_hex(danger_hex, bg_hex, 0.14)).into();
        let danger_fg: Hsla = rgb(danger_fg_hex).into();
        let success: Hsla = rgb(success_hex).into();
        let success_hover: Hsla = rgb(blend_hex(success_hex, fg_hex, 0.10)).into();
        let success_active: Hsla = rgb(blend_hex(success_hex, bg_hex, 0.14)).into();
        let success_fg: Hsla = rgb(success_fg_hex).into();
        let warning: Hsla = rgb(warning_hex).into();
        let warning_hover: Hsla = rgb(blend_hex(warning_hex, fg_hex, 0.10)).into();
        let warning_active: Hsla = rgb(blend_hex(warning_hex, bg_hex, 0.14)).into();
        let warning_fg: Hsla = rgb(warning_fg_hex).into();
        let info: Hsla = rgb(info_hex).into();
        let info_hover: Hsla = rgb(blend_hex(info_hex, fg_hex, 0.10)).into();
        let info_active: Hsla = rgb(blend_hex(info_hex, bg_hex, 0.14)).into();
        let info_fg: Hsla = rgb(info_fg_hex).into();

        let root_rem_px = BASE_REM_PX * scale.rem_scale;

        {
            let gpui_theme = GpuiTheme::global_mut(cx);
            gpui_theme.mode = mode;
            gpui_theme.font_family = self.ui_font();
            gpui_theme.mono_font_family = self.mono_font();
            // `Root::prepare()` sets `rem_size` from `cx.theme().font_size` every frame,
            // so keep `font_size` aligned with the root `1rem` unit to avoid double-scaling `rems(...)`.
            gpui_theme.font_size = px(root_rem_px);
            gpui_theme.mono_font_size =
                px((self.typography.mono_font_size.clamp(9.0, 22.0) / 16.0) * root_rem_px);
            gpui_theme.radius = px(self.surfaces.corner_radius_px.clamp(0.0, 22.0) * scale.rem_scale);
            gpui_theme.radius_lg =
                px((self.surfaces.corner_radius_px + 4.0).clamp(0.0, 26.0) * scale.rem_scale);

            gpui_theme.colors.background = bg;
            gpui_theme.colors.foreground = fg;
            gpui_theme.colors.muted = secondary;
            gpui_theme.colors.muted_foreground = muted_fg;
            gpui_theme.colors.border = border;
            gpui_theme.colors.input = border;
            gpui_theme.colors.ring = primary;

            gpui_theme.colors.primary = primary;
            gpui_theme.colors.primary_foreground = primary_fg;
            gpui_theme.colors.primary_hover = primary_hover;
            gpui_theme.colors.primary_active = primary_active;
            gpui_theme.colors.button_primary = primary;
            gpui_theme.colors.button_primary_foreground = primary_fg;
            gpui_theme.colors.button_primary_hover = primary_hover;
            gpui_theme.colors.button_primary_active = primary_active;

            gpui_theme.colors.secondary = secondary;
            gpui_theme.colors.secondary_foreground = secondary_fg;
            gpui_theme.colors.secondary_hover = secondary_hover;
            gpui_theme.colors.secondary_active = secondary_active;
            gpui_theme.colors.button_secondary = secondary;
            gpui_theme.colors.button_secondary_foreground = secondary_fg;
            gpui_theme.colors.button_secondary_hover = secondary_hover;
            gpui_theme.colors.button_secondary_active = secondary_active;

            gpui_theme.colors.button = secondary;
            gpui_theme.colors.button_foreground = button_fg;
            gpui_theme.colors.button_hover = secondary_hover;
            gpui_theme.colors.button_active = secondary_active;

            gpui_theme.colors.accent = accent_bg;
            gpui_theme.colors.accent_foreground = accent_fg;

            gpui_theme.colors.link = primary;
            gpui_theme.colors.link_hover = primary_hover;
            gpui_theme.colors.link_active = primary_active;

            gpui_theme.colors.tab = popover_bg;
            gpui_theme.colors.tab_bar = popover_bg;
            gpui_theme.colors.tab_bar_segmented = secondary;
            gpui_theme.colors.tab_foreground = muted_fg;
            gpui_theme.colors.tab_active = secondary_active;
            gpui_theme.colors.tab_active_foreground = secondary_fg;

            gpui_theme.colors.sidebar = sidebar;
            gpui_theme.colors.sidebar_foreground = fg;
            gpui_theme.colors.sidebar_border = border;
            gpui_theme.colors.group_box = input_bg;
            gpui_theme.colors.group_box_foreground = fg;
            gpui_theme.colors.popover = popover_bg;
            gpui_theme.colors.popover_foreground = fg;
            gpui_theme.colors.list = popover_bg;
            gpui_theme.colors.list_even = secondary;
            gpui_theme.colors.list_hover = secondary_hover;
            gpui_theme.colors.list_active = secondary_active;
            gpui_theme.colors.list_active_border = primary;
            gpui_theme.colors.selection = rgb(primary_hex).opacity(0.30).into();
            gpui_theme.colors.slider_bar = primary;
            gpui_theme.colors.slider_thumb = primary_fg;

            gpui_theme.colors.danger = danger;
            gpui_theme.colors.danger_hover = danger_hover;
            gpui_theme.colors.danger_active = danger_active;
            gpui_theme.colors.danger_foreground = danger_fg;
            gpui_theme.colors.button_danger = danger;
            gpui_theme.colors.button_danger_hover = danger_hover;
            gpui_theme.colors.button_danger_active = danger_active;
            gpui_theme.colors.button_danger_foreground = danger_fg;

            gpui_theme.colors.success = success;
            gpui_theme.colors.success_hover = success_hover;
            gpui_theme.colors.success_active = success_active;
            gpui_theme.colors.success_foreground = success_fg;
            gpui_theme.colors.button_success = success;
            gpui_theme.colors.button_success_hover = success_hover;
            gpui_theme.colors.button_success_active = success_active;
            gpui_theme.colors.button_success_foreground = success_fg;

            gpui_theme.colors.warning = warning;
            gpui_theme.colors.warning_hover = warning_hover;
            gpui_theme.colors.warning_active = warning_active;
            gpui_theme.colors.warning_foreground = warning_fg;
            gpui_theme.colors.button_warning = warning;
            gpui_theme.colors.button_warning_hover = warning_hover;
            gpui_theme.colors.button_warning_active = warning_active;
            gpui_theme.colors.button_warning_foreground = warning_fg;

            gpui_theme.colors.info = info;
            gpui_theme.colors.info_hover = info_hover;
            gpui_theme.colors.info_active = info_active;
            gpui_theme.colors.info_foreground = info_fg;
            gpui_theme.colors.button_info = info;
            gpui_theme.colors.button_info_hover = info_hover;
            gpui_theme.colors.button_info_active = info_active;
            gpui_theme.colors.button_info_foreground = info_fg;

            // Rebuild `ThemeTokens` from `ThemeColor` so component button states use the updated palette.
            gpui_theme.tokens = gpui_theme.colors.into();
            // Keep `Root`'s background transparent when translucent so it does not double-tint surfaces.
            if self.is_translucent() {
                gpui_theme.tokens.background = Hsla::from(rgb(bg_hex).opacity(0.0)).into();
            }
        }

        if let Some(win) = window {
            win.set_rem_size(px(root_rem_px));
            win.set_background_appearance(self.effective_window_backdrop());
            win.refresh();
        }

        scale
    }

    // -------------------------------------------------------------------------
    // Local Persistence & Shareable Export / Import
    // -------------------------------------------------------------------------

    /// Clamp numeric values and normalize hex strings after deserialization or editing.
    pub fn sanitize(&mut self) {
        if self.schema_version == 0 {
            self.schema_version = THEME_SCHEMA_VERSION;
        } else if self.schema_version == 1 {
            // Upgrade untouched v1 tiny typography defaults (14/22/12/12 or 15/24/13/13)
            // to the comfortable v2 defaults without overriding custom user font sizes.
            let t = &mut self.typography;
            let was_old_default = (t.base_font_size == 14.0
                && t.small_font_size == 12.0
                && t.mono_font_size == 12.0)
                || (t.base_font_size == 15.0
                    && t.small_font_size == 13.0
                    && t.mono_font_size == 13.0);
            if was_old_default {
                let d = GuiTypography::default();
                t.base_font_size = d.base_font_size;
                t.heading_font_size = d.heading_font_size;
                t.small_font_size = d.small_font_size;
                t.mono_font_size = d.mono_font_size;
                t.lyrics_font_size = d.lyrics_font_size;
            }
            self.schema_version = THEME_SCHEMA_VERSION;
        }
        if self.name.trim().is_empty() {
            self.name = "Custom Theme".into();
        }
        self.typography.base_font_size = self.typography.base_font_size.clamp(10.0, 26.0);
        self.typography.heading_font_size = self.typography.heading_font_size.clamp(14.0, 40.0);
        self.typography.small_font_size = self.typography.small_font_size.clamp(10.0, 20.0);
        self.typography.mono_font_size = self.typography.mono_font_size.clamp(10.0, 22.0);
        self.typography.lyrics_font_size = self.typography.lyrics_font_size.clamp(12.0, 40.0);
        self.typography.lyrics_active_scale = self.typography.lyrics_active_scale.clamp(1.0, 1.65);

        if let Some(ref mut s) = self.surfaces.ui_scale_override {
            if !s.is_finite() {
                self.surfaces.ui_scale_override = None;
            } else {
                *s = s.clamp(UI_SCALE_MIN, UI_SCALE_MAX);
            }
        }
        self.surfaces.window_opacity = self.surfaces.window_opacity.clamp(0.15, 1.0);
        self.surfaces.sidebar_opacity = self.surfaces.sidebar_opacity.clamp(0.15, 1.0);
        self.surfaces.top_bar_opacity = self.surfaces.top_bar_opacity.clamp(0.15, 1.0);
        self.surfaces.transport_bar_opacity = self.surfaces.transport_bar_opacity.clamp(0.15, 1.0);
        self.surfaces.card_opacity = self.surfaces.card_opacity.clamp(0.15, 1.0);
        self.surfaces.now_playing_glass_opacity =
            self.surfaces.now_playing_glass_opacity.clamp(0.15, 1.0);
        self.surfaces.now_playing_album_tint_strength =
            self.surfaces.now_playing_album_tint_strength.clamp(0.0, 1.0);
        self.surfaces.border_opacity = self.surfaces.border_opacity.clamp(0.05, 1.0);
        self.surfaces.corner_radius_px = self.surfaces.corner_radius_px.clamp(0.0, 22.0);

        self.visualizers.panel_opacity = self.visualizers.panel_opacity.clamp(0.15, 1.0);
        self.visualizers.led_segment_count = self.visualizers.led_segment_count.clamp(12, 48);
        self.visualizers.led_unlit_opacity = self.visualizers.led_unlit_opacity.clamp(0.04, 0.45);
        self.visualizers.spectrum_bar_gap_px = self.visualizers.spectrum_bar_gap_px.clamp(1.0, 6.0);
        self.visualizers.scope_trace_thickness =
            self.visualizers.scope_trace_thickness.clamp(1.0, 5.0);
        self.visualizers.scope_glow_opacity = self.visualizers.scope_glow_opacity.clamp(0.0, 0.75);
    }

    pub fn config_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("resonance")
    }

    pub fn active_theme_path() -> PathBuf {
        Self::config_dir().join("theme.json")
    }

    pub fn themes_dir() -> PathBuf {
        Self::config_dir().join("themes")
    }

    pub fn load_active() -> Self {
        let path = Self::active_theme_path();
        if path.exists()
            && let Ok(loaded) = Self::import_from_file(&path)
        {
            return loaded;
        }
        Self::nordic_frosted_glass()
    }

    pub fn save_active(&self) -> Result<(), String> {
        let path = Self::active_theme_path();
        self.export_to_file(&path)
    }

    pub fn to_pretty_json(&self) -> Result<String, String> {
        serde_json::to_string_pretty(self).map_err(|e| format!("failed to serialize theme: {e}"))
    }

    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let mut parsed: Self = serde_json::from_str(raw)
            .map_err(|e| format!("invalid Resonance theme file: {e}"))?;
        if parsed.schema_version > THEME_SCHEMA_VERSION + 10 {
            return Err(format!(
                "unsupported theme schema version {}",
                parsed.schema_version
            ));
        }
        parsed.sanitize();
        Ok(parsed)
    }

    pub fn export_to_file(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("could not create directory {}: {e}", parent.display()))?;
        }
        let json = self.to_pretty_json()?;
        std::fs::write(path, json)
            .map_err(|e| format!("could not write theme file {}: {e}", path.display()))
    }

    pub fn import_from_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("could not read theme file {}: {e}", path.display()))?;
        Self::from_json_str(&raw)
    }

    /// Save a copy of this theme into the client's local themes folder (`~/.config/resonance/themes/`).
    pub fn save_to_library(&self, dir: &Path) -> Result<PathBuf, String> {
        let slug = slugify_theme_filename(&self.name);
        let target = dir.join(format!("{slug}.{THEME_FILE_EXTENSION}"));
        self.export_to_file(&target)?;
        Ok(target)
    }

    /// List all shareable `.json` / `.resonance-theme.json` theme files inside `dir`.
    pub fn list_library_themes(dir: &Path) -> Vec<SavedThemeEntry> {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_json = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            if !is_json {
                continue;
            }
            if let Ok(theme) = Self::import_from_file(&path) {
                out.push(SavedThemeEntry {
                    path,
                    name: theme.name.clone(),
                    author: theme.author.clone(),
                    accent_hex: theme.accent_primary_hex(),
                    bg_hex: theme.hex(&theme.colors.main_background, 0x0D0E13),
                });
            }
        }
        out.sort_by_key(|a| a.name.to_lowercase());
        out
    }

    pub fn suggested_export_filename(&self) -> String {
        format!("{}.{THEME_FILE_EXTENSION}", slugify_theme_filename(&self.name))
    }
}

/// Convert a human theme name into a clean, cross-platform filename slug.
pub fn slugify_theme_filename(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "custom-theme".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Parse `#RRGGBB` or `RRGGBB` (and shorthand `#RGB`) into `0xRRGGBB`.
pub fn parse_hex_color(input: &str) -> Result<u32, String> {
    let cleaned = input.trim().trim_start_matches('#');
    if cleaned.len() == 6 && cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        u32::from_str_radix(cleaned, 16)
            .map_err(|_| format!("invalid hex color '{input}'"))
    } else if cleaned.len() == 3 && cleaned.chars().all(|c| c.is_ascii_hexdigit()) {
        let chars: Vec<char> = cleaned.chars().collect();
        let expanded = format!(
            "{0}{0}{1}{1}{2}{2}",
            chars[0], chars[1], chars[2]
        );
        u32::from_str_radix(&expanded, 16)
            .map_err(|_| format!("invalid hex color '{input}'"))
    } else {
        Err(format!("expected #RRGGBB hex color, got '{input}'"))
    }
}

pub fn format_hex_color(hex: u32) -> String {
    format!("#{:06X}", hex & 0x00FF_FFFF)
}

pub fn rgb_channels(hex: u32) -> (u8, u8, u8) {
    (
        ((hex >> 16) & 0xFF) as u8,
        ((hex >> 8) & 0xFF) as u8,
        (hex & 0xFF) as u8,
    )
}

pub fn from_rgb_channels(r: u8, g: u8, b: u8) -> u32 {
    ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

/// Linearly blend two `0xRRGGBB` colors (`t = 0.0` returns `a`, `t = 1.0` returns `b`).
pub fn blend_hex(a: u32, b: u32, t: f32) -> u32 {
    let f = t.clamp(0.0, 1.0);
    let (ar, ag, ab) = rgb_channels(a);
    let (br, bg, bb) = rgb_channels(b);
    let r = (ar as f32 + (br as f32 - ar as f32) * f).round().clamp(0.0, 255.0) as u8;
    let g = (ag as f32 + (bg as f32 - ag as f32) * f).round().clamp(0.0, 255.0) as u8;
    let bl = (ab as f32 + (bb as f32 - ab as f32) * f).round().clamp(0.0, 255.0) as u8;
    from_rgb_channels(r, g, bl)
}

/// Convert an sRGB `0xRRGGBB` color to `(hue_deg [0..360), saturation [0..1], lightness [0..1])`.
pub fn rgb_to_hsl(hex: u32) -> (f32, f32, f32) {
    let (r, g, b) = rgb_channels(hex);
    let rf = r as f32 / 255.0;
    let gf = g as f32 / 255.0;
    let bf = b as f32 / 255.0;
    let max = rf.max(gf).max(bf);
    let min = rf.min(gf).min(bf);
    let l = (max + min) * 0.5;
    let d = max - min;
    if d < 1e-6 {
        return (0.0, 0.0, l);
    }
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let mut h = if (max - rf).abs() < 1e-6 {
        (gf - bf) / d + if gf < bf { 6.0 } else { 0.0 }
    } else if (max - gf).abs() < 1e-6 {
        (bf - rf) / d + 2.0
    } else {
        (rf - gf) / d + 4.0
    };
    h *= 60.0;
    (h.rem_euclid(360.0), s.clamp(0.0, 1.0), l.clamp(0.0, 1.0))
}

/// Convert `(hue_deg, saturation [0..1], lightness [0..1])` back to `0xRRGGBB`.
pub fn hsl_to_rgb(hue_deg: f32, saturation: f32, lightness: f32) -> u32 {
    let h = hue_deg.rem_euclid(360.0) / 360.0;
    let s = saturation.clamp(0.0, 1.0);
    let l = lightness.clamp(0.0, 1.0);
    if s < 1e-6 {
        let v = (l * 255.0).round().clamp(0.0, 255.0) as u8;
        return from_rgb_channels(v, v, v);
    }
    fn hue_to_channel(p: f32, q: f32, mut t: f32) -> f32 {
        if t < 0.0 {
            t += 1.0;
        }
        if t > 1.0 {
            t -= 1.0;
        }
        if t < 1.0 / 6.0 {
            return p + (q - p) * 6.0 * t;
        }
        if t < 0.5 {
            return q;
        }
        if t < 2.0 / 3.0 {
            return p + (q - p) * (2.0 / 3.0 - t) * 6.0;
        }
        p
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    let r = (hue_to_channel(p, q, h + 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    let g = (hue_to_channel(p, q, h) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    let b = (hue_to_channel(p, q, h - 1.0 / 3.0) * 255.0)
        .round()
        .clamp(0.0, 255.0) as u8;
    from_rgb_channels(r, g, b)
}

/// WCAG 2.1 relative luminance (`0.0` = pure black, `1.0` = pure white).
pub fn relative_luminance(hex: u32) -> f32 {
    fn channel(c: u8) -> f32 {
        let s = c as f32 / 255.0;
        if s <= 0.03928 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    let (r, g, b) = rgb_channels(hex);
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// WCAG 2.1 contrast ratio between two sRGB colors (`1.0` to `21.0`).
pub fn contrast_ratio(a: u32, b: u32) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

/// Guarantee legible button/chip text: keep `preferred_fg` when it meets WCAG AA (>= 4.5:1)
/// against `bg_hex`; otherwise automatically pick dark ink (`#0B0D14`) or crisp white (`#FFFFFF`),
/// whichever gives stronger contrast.
pub fn ensure_readable_foreground(bg_hex: u32, preferred_fg: u32) -> u32 {
    if contrast_ratio(bg_hex, preferred_fg) >= 4.5 {
        return preferred_fg;
    }
    let dark_ink = 0x0B0D14;
    let pure_white = 0xFFFFFF;
    if contrast_ratio(bg_hex, dark_ink) >= contrast_ratio(bg_hex, pure_white) {
        dark_ink
    } else {
        pure_white
    }
}

/// Pull a derived interactive surface (`hover`/`selected` pill) back toward `anchor_bg_hex`
/// if blending with a bright or contrasting accent reduced its contrast against `fg_hex`
/// below WCAG AA (`4.5:1`). This ensures transparent `Ghost` buttons and their `selected`
/// / `active` pills stay equally legible with the same foreground color.
pub fn ensure_surface_contrast(candidate_bg_hex: u32, anchor_bg_hex: u32, fg_hex: u32) -> u32 {
    if contrast_ratio(candidate_bg_hex, fg_hex) >= 4.5 {
        return candidate_bg_hex;
    }
    let mut best = candidate_bg_hex;
    for step in 1..=10 {
        let t = step as f32 * 0.1;
        let mixed = blend_hex(candidate_bg_hex, anchor_bg_hex, t);
        if contrast_ratio(mixed, fg_hex) >= 4.5 {
            return mixed;
        }
        best = mixed;
    }
    best
}

/// Curated audiophile color swatches offered in the Theme Studio color editor.
pub const CURATED_SWATCHES: [u32; 24] = [
    0x090A0F, 0x111217, 0x181B24, 0x262A38, 0xF8FAFC, 0xCBD5E1,
    0x6366F1, 0x818CF8, 0x2563EB, 0x38BDF8, 0x22D3EE, 0x0F766E,
    0x10B981, 0x84CC16, 0xF59E0B, 0xD97706, 0xFB923C, 0xEF4444,
    0xEC4899, 0xA855F7, 0xFFF1CC, 0xF2C97D, 0x0A3A8A, 0xF8F6F2,
];

/// Popular cross-platform UI font family presets selectable with one click.
pub const UI_FONT_PRESETS: [&str; 10] = [
    ".SystemUIFont",
    "Inter",
    "Noto Sans",
    "DejaVu Sans",
    "Liberation Sans",
    "Cantarell",
    "Ubuntu",
    "Georgia",
    "Noto Serif",
    "JetBrains Mono",
];

/// Popular monospace font family presets for technical badges, timestamps, and dB meters.
pub const MONO_FONT_PRESETS: [&str; 6] = [
    "DejaVu Sans Mono",
    "JetBrains Mono",
    "Fira Code",
    "Noto Sans Mono",
    "Liberation Mono",
    "Consolas",
];

/// Quick display scale presets offered in Settings and Theme Studio.
pub const UI_SCALE_PRESETS: [f32; 7] = [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5];

/// Resolved display scale state combining OS/compositor scaling, desktop environment scaling,
/// and any manual override chosen by the user.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiScaleResolution {
    /// Multiplier applied to `window.set_rem_size(px(BASE_REM_PX * rem_scale))`.
    pub rem_scale: f32,
    /// Total effective on-screen UI scale (`gpui_window_scale * rem_scale`), e.g. `1.5` = `150%`.
    pub effective_total_scale: f32,
    /// Detected automatic system/DE total scale before any manual override.
    pub system_total_scale: f32,
    /// `true` when following the system / desktop environment automatically.
    pub is_auto: bool,
}

impl Default for UiScaleResolution {
    fn default() -> Self {
        Self {
            rem_scale: 1.0,
            effective_total_scale: 1.0,
            system_total_scale: 1.0,
            is_auto: true,
        }
    }
}

impl UiScaleResolution {
    pub fn percent(self) -> u32 {
        (self.effective_total_scale * 100.0).round().clamp(50.0, 400.0) as u32
    }

    pub fn effective_percent(self) -> u32 {
        self.percent()
    }

    pub fn system_percent(self) -> u32 {
        (self.system_total_scale * 100.0).round().clamp(50.0, 400.0) as u32
    }

    pub fn display_label(self) -> String {
        if self.is_auto {
            format!("Auto ({}%)", self.percent())
        } else {
            format!("{}%", self.percent())
        }
    }
}

/// Detect the user's desktop environment display scale factor on Linux (KDE Plasma 5/6, GNOME, Qt, GTK).
/// Returns `None` if no explicit desktop scaling factor is configured.
pub fn detect_system_de_scale() -> Option<f32> {
    // Standard Linux toolkit environment variables
    if let Ok(val) = std::env::var("QT_SCALE_FACTOR")
        && let Some(s) = parse_valid_scale(&val)
    {
        return Some(s);
    }
    if let Ok(val) = std::env::var("GDK_SCALE")
        && let Some(gdk_s) = parse_valid_scale(&val)
    {
        let dpi_s = std::env::var("GDK_DPI_SCALE")
            .ok()
            .and_then(|v| parse_valid_scale(&v))
            .unwrap_or(1.0);
        return Some((gdk_s * dpi_s).clamp(UI_SCALE_MIN, UI_SCALE_MAX));
    }
    if let Ok(val) = std::env::var("ELM_SCALE")
        && let Some(s) = parse_valid_scale(&val)
    {
        return Some(s);
    }

    // KDE Plasma 6 / 5 and GNOME configuration files
    if let Some(cfg_dir) = dirs::config_dir() {
        // KDE Plasma 6 Wayland per-output scale (`~/.config/kwinoutputconfig.json`)
        if let Ok(raw) = std::fs::read_to_string(cfg_dir.join("kwinoutputconfig.json"))
            && let Some(s) = parse_kwin_output_config_scale(&raw)
        {
            return Some(s);
        }
        // GNOME Mutter display config (`~/.config/monitors.xml`)
        if let Ok(raw) = std::fs::read_to_string(cfg_dir.join("monitors.xml"))
            && let Some(s) = parse_gnome_monitors_xml_scale(&raw)
        {
            return Some(s);
        }
        if let Ok(raw) = std::fs::read_to_string(cfg_dir.join("kwinrc"))
            && let Some(s) = parse_ini_key_f32(&raw, "Xwayland", "Scale")
                .and_then(valid_scale_f32)
        {
            return Some(s);
        }
        if let Ok(raw) = std::fs::read_to_string(cfg_dir.join("kdeglobals"))
            && let Some(s) = parse_ini_key_f32(&raw, "KScreen", "ScaleFactor")
                .and_then(valid_scale_f32)
        {
            return Some(s);
        }
        if let Ok(raw) = std::fs::read_to_string(cfg_dir.join("kcmfonts"))
            && let Some(dpi) = parse_ini_key_f32(&raw, "General", "forceFontDPI")
            && (72.0..=384.0).contains(&dpi)
        {
            return valid_scale_f32(dpi / 96.0);
        }
    }

    None
}

/// Extract the primary (or highest active) display scale factor from KDE Plasma 6's
/// `~/.config/kwinoutputconfig.json`.
pub fn parse_kwin_output_config_scale(contents: &str) -> Option<f32> {
    let root: serde_json::Value = serde_json::from_str(contents).ok()?;
    let entries = root.as_array()?;
    let mut best: Option<f32> = None;

    for section in entries {
        let name = section.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name != "outputs" && name != "setups" {
            continue;
        }
        if let Some(items) = section.get("data").and_then(|v| v.as_array()) {
            for item in items {
                // In `"outputs"`, each item directly has `"scale"`;
                // in `"setups"`, each item has `"outputs": [{"scale": ...}]`.
                if let Some(scale) = item
                    .get("scale")
                    .and_then(|v| v.as_f64())
                    .and_then(|s| valid_scale_f32(s as f32))
                {
                    let enabled = item.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                    if enabled {
                        best = Some(best.map_or(scale, |cur| cur.max(scale)));
                    }
                }
                if let Some(sub_outputs) = item.get("outputs").and_then(|v| v.as_array()) {
                    for out in sub_outputs {
                        let enabled = out.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                        if enabled
                            && let Some(scale) = out
                                .get("scale")
                                .and_then(|v| v.as_f64())
                                .and_then(|s| valid_scale_f32(s as f32))
                        {
                            best = Some(best.map_or(scale, |cur| cur.max(scale)));
                        }
                    }
                }
            }
        }
    }

    best
}

/// Extract the primary/active display `<scale>...</scale>` factor from GNOME's `~/.config/monitors.xml`.
pub fn parse_gnome_monitors_xml_scale(contents: &str) -> Option<f32> {
    let mut best: Option<f32> = None;
    let mut rest = contents;
    while let Some(start) = rest.find("<scale>") {
        let after = &rest[start + "<scale>".len()..];
        let Some(end) = after.find("</scale>") else {
            break;
        };
        if let Some(scale) = parse_valid_scale(&after[..end]) {
            best = Some(best.map_or(scale, |cur| cur.max(scale)));
        }
        rest = &after[end + "</scale>".len()..];
    }
    best
}

fn parse_valid_scale(raw: &str) -> Option<f32> {
    raw.trim().parse::<f32>().ok().and_then(valid_scale_f32)
}

fn valid_scale_f32(val: f32) -> Option<f32> {
    if val.is_finite() && (UI_SCALE_MIN..=UI_SCALE_MAX).contains(&val) {
        Some(val)
    } else {
        None
    }
}

fn parse_ini_key_str<'a>(
    contents: &'a str,
    target_section: &str,
    target_key: &str,
) -> Option<&'a str> {
    let mut in_section = false;
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(name) = trimmed
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
        {
            in_section = name.trim().eq_ignore_ascii_case(target_section);
            continue;
        }
        if in_section
            && let Some((k, v)) = trimmed.split_once('=')
            && k.trim().eq_ignore_ascii_case(target_key)
        {
            return Some(v.trim());
        }
    }
    None
}

/// Extract a numeric INI value under `[section]` -> `key=value` (used for KDE config files).
pub fn parse_ini_key_f32(contents: &str, target_section: &str, target_key: &str) -> Option<f32> {
    parse_ini_key_str(contents, target_section, target_key)?
        .parse::<f32>()
        .ok()
}

const SYSTEM_UI_FONT_SENTINEL: &str = ".SystemUIFont";
static RESOLVED_SYSTEM_UI_FONT: std::sync::OnceLock<SharedString> = std::sync::OnceLock::new();

const LINUX_UI_FONT_FALLBACKS: &[&str] = &[
    "Inter",
    "Adwaita Sans",
    "Cantarell",
    "Noto Sans",
    "IBM Plex Sans",
    "Ubuntu",
    "Roboto",
    "Source Sans 3",
    "Source Sans Pro",
    "Liberation Sans",
    "DejaVu Sans",
    "FreeSans",
];

/// Extract the configured UI font family from KDE Plasma's `~/.config/kdeglobals`
/// (`[General] font=Noto Sans,10,-1,5,400,...`).
pub fn parse_kde_font_family(contents: &str) -> Option<String> {
    let raw = parse_ini_key_str(contents, "General", "font")?;
    let family = raw.split(',').next()?.trim();
    if family.is_empty() {
        None
    } else {
        Some(family.to_string())
    }
}

/// Extract the configured UI font family from GTK's `settings.ini`
/// (`[Settings] gtk-font-name=Cantarell 11` or `Noto Sans Regular 10`).
pub fn parse_gtk_font_family(contents: &str) -> Option<String> {
    let raw = parse_ini_key_str(contents, "Settings", "gtk-font-name")?;
    let mut tokens: Vec<&str> = raw.split_whitespace().collect();
    // Strip trailing point size (e.g. "11" or "10.5")
    if let Some(last) = tokens.last()
        && last.trim_end_matches("px").parse::<f32>().is_ok()
    {
        tokens.pop();
    }
    // Strip trailing Pango style/weight descriptors so only the family name remains.
    const STYLE_TOKENS: &[&str] = &[
        "regular",
        "normal",
        "medium",
        "semibold",
        "semi-bold",
        "demibold",
        "bold",
        "light",
        "extralight",
        "thin",
        "black",
        "heavy",
        "italic",
        "oblique",
        "condensed",
        "expanded",
        "book",
    ];
    while let Some(last) = tokens.last() {
        if tokens.len() > 1 && STYLE_TOKENS.iter().any(|s| last.eq_ignore_ascii_case(s)) {
            tokens.pop();
        } else {
            break;
        }
    }
    let family = tokens.join(" ");
    if family.is_empty() {
        None
    } else {
        Some(family)
    }
}

fn match_installed_font<'a>(candidate: &str, installed: &'a [String]) -> Option<&'a str> {
    let candidate = candidate.trim();
    if candidate.is_empty() {
        return None;
    }
    installed
        .iter()
        .find(|f| f.as_str() == candidate)
        .or_else(|| installed.iter().find(|f| f.eq_ignore_ascii_case(candidate)))
        .map(String::as_str)
}

/// Select the best installed UI font family from GPUI's font list, preferring OS/DE-configured
/// candidates first, then common sans-serif UI fonts, then the first non-monospace/non-symbol font.
pub fn select_system_ui_font_from_installed(
    preferred_candidates: &[String],
    installed: &[String],
) -> Option<String> {
    for raw in preferred_candidates {
        for part in raw.split(',') {
            if let Some(matched) = match_installed_font(part, installed) {
                return Some(matched.to_string());
            }
        }
    }
    for fallback in LINUX_UI_FONT_FALLBACKS {
        if let Some(matched) = match_installed_font(fallback, installed) {
            return Some(matched.to_string());
        }
    }
    installed
        .iter()
        .find(|name| {
            let lower = name.to_ascii_lowercase();
            !lower.contains("mono")
                && !lower.contains("emoji")
                && !lower.contains("symbol")
                && !lower.contains("dingbat")
                && !lower.contains("math")
        })
        .or_else(|| installed.first())
        .cloned()
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn detect_linux_system_ui_font_candidates() -> Vec<String> {
    let mut candidates = Vec::new();
    if let Some(cfg_dir) = dirs::config_dir() {
        if let Ok(raw) = std::fs::read_to_string(cfg_dir.join("kdeglobals"))
            && let Some(fam) = parse_kde_font_family(&raw)
        {
            candidates.push(fam);
        }
        for gtk_sub in ["gtk-4.0/settings.ini", "gtk-3.0/settings.ini"] {
            if let Ok(raw) = std::fs::read_to_string(cfg_dir.join(gtk_sub))
                && let Some(fam) = parse_gtk_font_family(&raw)
            {
                candidates.push(fam);
            }
        }
    }
    if let Ok(out) = std::process::Command::new("fc-match")
        .args(["-f", "%{family}\n", "sans-serif"])
        .output()
        && out.status.success()
        && let Ok(text) = String::from_utf8(out.stdout)
    {
        for line in text.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                candidates.push(trimmed.to_string());
            }
        }
    }
    candidates
}

fn resolve_system_ui_font(cx: &App) -> SharedString {
    RESOLVED_SYSTEM_UI_FONT
        .get_or_init(|| {
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            {
                let _ = cx;
                SharedString::new_static(SYSTEM_UI_FONT_SENTINEL)
            }
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            {
                let installed = cx.text_system().all_font_names();
                let preferred = detect_linux_system_ui_font_candidates();
                if let Some(resolved) = select_system_ui_font_from_installed(&preferred, &installed)
                {
                    tracing::debug!(
                        font = %resolved,
                        "resolved .SystemUIFont to installed system font"
                    );
                    SharedString::from(resolved)
                } else {
                    SharedString::new_static(SYSTEM_UI_FONT_SENTINEL)
                }
            }
        })
        .clone()
}

/// Resolve the exact `rem_scale` to pass to `window.set_rem_size(px(BASE_REM_PX * rem_scale))`
/// without ever double-scaling when Wayland/macOS/Windows already scales the window buffer.
pub fn resolve_ui_scale(
    override_scale: Option<f32>,
    gpui_window_scale: f32,
    portal_text_scale: f32,
    detected_de_scale: Option<f32>,
) -> UiScaleResolution {
    let win_s = if gpui_window_scale.is_finite() && gpui_window_scale >= 0.5 {
        gpui_window_scale.clamp(0.5, 4.0)
    } else {
        1.0
    };
    let text_s = if portal_text_scale.is_finite() && portal_text_scale >= 0.5 {
        portal_text_scale.clamp(0.5, 3.0)
    } else {
        1.0
    };

    // Automatic (System / DE) scaling:
    // - If the OS/Wayland compositor already scales the window buffer (`win_s > 1.05`),
    //   honor any desktop text scaling factor (`text_s`) without double-scaling `win_s`.
    // - If the window buffer is unscaled (`win_s <= 1.05`, e.g., X11/XWayland or unscaled Wayland),
    //   apply the detected KDE/GNOME/toolkit scale factor so 150%+ DE scaling works by default.
    let auto_rem_scale = if win_s <= 1.05 {
        detected_de_scale
            .unwrap_or(1.0)
            .max(text_s)
            .clamp(UI_SCALE_MIN, UI_SCALE_MAX)
    } else {
        text_s.clamp(UI_SCALE_MIN, 2.5)
    };
    let system_total_scale = win_s * auto_rem_scale;

    if let Some(target_total) = override_scale.and_then(|v| {
        if v.is_finite() {
            Some(v.clamp(UI_SCALE_MIN, UI_SCALE_MAX))
        } else {
            None
        }
    }) {
        let rem_scale = (target_total / win_s).clamp(0.5, 3.0);
        return UiScaleResolution {
            rem_scale,
            effective_total_scale: win_s * rem_scale,
            system_total_scale,
            is_auto: false,
        };
    }

    UiScaleResolution {
        rem_scale: auto_rem_scale,
        effective_total_scale: system_total_scale,
        system_total_scale,
        is_auto: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_all_builtin_presets_roundtrip_export_and_import() {
        let dir = tempfile::tempdir().unwrap();

        for mut preset in ResonanceGuiTheme::builtin_presets() {
            preset.author = "Audiophile Tester".into();
            let saved_path = preset.save_to_library(dir.path()).unwrap();
            assert!(
                saved_path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .ends_with(THEME_FILE_EXTENSION)
            );

            let imported = ResonanceGuiTheme::import_from_file(&saved_path).unwrap();
            assert_eq!(imported.name, preset.name);
            assert_eq!(imported.author, "Audiophile Tester");
            assert_eq!(imported.base_mode, preset.base_mode);
            assert_eq!(imported.colors, preset.colors);
            assert_eq!(imported.typography, preset.typography);
            assert_eq!(imported.surfaces, preset.surfaces);
            assert_eq!(imported.visualizers, preset.visualizers);
        }

        let listed = ResonanceGuiTheme::list_library_themes(dir.path());
        assert_eq!(listed.len(), ResonanceGuiTheme::builtin_presets().len());
    }

    #[test]
    fn test_partial_shared_theme_json_fills_defaults_and_sanitizes_bounds() {
        let partial_json = r##"{
            "name": "Minimal Shared Look",
            "author": "Community Member",
            "colors": {
                "accent_primary": "#FF5500",
                "lyrics_active": "#00FFCC"
            },
            "typography": {
                "base_font_size": 99.0,
                "lyrics_italic": true
            },
            "surfaces": {
                "window_backdrop": "blurred",
                "window_opacity": 0.01,
                "corner_radius_px": 18.0
            },
            "visualizers": {
                "default_style": "oscilloscope",
                "led_segment_count": 200,
                "scope_left_color": "#FF00AA"
            }
        }"##;

        let parsed = ResonanceGuiTheme::from_json_str(partial_json).unwrap();
        assert_eq!(parsed.name, "Minimal Shared Look");
        assert_eq!(parsed.colors.accent_primary, "#FF5500");
        assert_eq!(parsed.colors.lyrics_active, "#00FFCC");
        // Unspecified fields cleanly inherit defaults
        assert_eq!(
            parsed.colors.main_background,
            GuiColors::default().main_background
        );
        // Out-of-range numeric values are safely clamped
        assert_eq!(parsed.typography.base_font_size, 26.0);
        assert!(parsed.typography.lyrics_italic);
        assert_eq!(parsed.surfaces.window_backdrop, WindowBackdropMode::Blurred);
        assert_eq!(parsed.surfaces.window_opacity, 0.15);
        assert_eq!(parsed.surfaces.corner_radius_px, 18.0);
        assert_eq!(parsed.visualizers.default_style, VuStyle::Oscilloscope);
        assert_eq!(parsed.visualizers.led_segment_count, 48);
        assert_eq!(parsed.visualizers.scope_left_color, "#FF00AA");
    }

    #[test]
    fn test_hex_parsing_blending_and_color_token_mutations() {
        assert_eq!(parse_hex_color("#6366f1").unwrap(), 0x6366F1);
        assert_eq!(parse_hex_color("10B981").unwrap(), 0x10B981);
        assert_eq!(parse_hex_color("#f0a").unwrap(), 0xFF00AA);
        assert!(parse_hex_color("not-a-color").is_err());
        assert!(parse_hex_color("#12345").is_err());

        assert_eq!(format_hex_color(0x0A3A8A), "#0A3A8A");
        assert_eq!(blend_hex(0x000000, 0xFFFFFF, 0.5), 0x808080);

        let mut theme = ResonanceGuiTheme::obsidian_studio();
        ColorToken::AnalogNeedle.set_hex(&mut theme, 0x22D3EE);
        assert_eq!(ColorToken::AnalogNeedle.get_hex(&theme), "#22D3EE");
        ColorToken::SidebarBackground.set_hex(&mut theme, 0x1A2B3C);
        assert_eq!(ColorToken::SidebarBackground.get_hex(&theme), "#1A2B3C");
        assert_eq!(
            slugify_theme_filename("  My Cozy Tube Amp v2! "),
            "my-cozy-tube-amp-v2"
        );
    }

    #[test]
    fn test_system_de_scaling_and_manual_override_resolution() {
        // KDE Plasma 5 & 6 and GNOME config parsing
        let kwinrc = "[Desktops]\nNumber=2\n\n[Xwayland]\nScale=1.5\n";
        assert_eq!(parse_ini_key_f32(kwinrc, "Xwayland", "Scale"), Some(1.5));
        let kcmfonts = "[General]\nforceFontDPI=144\n";
        assert_eq!(parse_ini_key_f32(kcmfonts, "General", "forceFontDPI"), Some(144.0));

        let kwin_v6 = r#"[
            {
                "name": "outputs",
                "data": [
                    { "connectorName": "eDP-1", "scale": 1.75, "enabled": true }
                ]
            }
        ]"#;
        assert_eq!(parse_kwin_output_config_scale(kwin_v6), Some(1.75));

        let gnome_xml = "<monitors><configuration><logicalmonitor><scale>1.5</scale></logicalmonitor></configuration></monitors>";
        assert_eq!(parse_gnome_monitors_xml_scale(gnome_xml), Some(1.5));

        // X11 / unscaled compositor + KDE 150% DE -> automatically scales rem to 1.5x (150%)
        let auto_x11 = resolve_ui_scale(None, 1.0, 1.0, Some(1.5));
        assert!(auto_x11.is_auto);
        assert!((auto_x11.rem_scale - 1.5).abs() < 0.001);
        assert_eq!(auto_x11.percent(), 150);
        assert_eq!(auto_x11.display_label(), "Auto (150%)");

        // Wayland compositor already scaling buffer to 1.5x -> does not double-scale
        let auto_wayland = resolve_ui_scale(None, 1.5, 1.0, Some(1.5));
        assert!(auto_wayland.is_auto);
        assert!((auto_wayland.rem_scale - 1.0).abs() < 0.001);
        assert_eq!(auto_wayland.percent(), 150);

        // Manual override up to 250% / 300% on a 1.5x Wayland window -> exact total
        let manual_250 = resolve_ui_scale(Some(2.50), 1.5, 1.0, Some(1.5));
        assert!(!manual_250.is_auto);
        assert_eq!(manual_250.percent(), 250);
        assert_eq!(manual_250.display_label(), "250%");

        // Legacy v1 saved theme with old tiny defaults upgrades cleanly to comfortable v2 typography
        let v1_json = r##"{
            "schema_version": 1,
            "name": "Obsidian Studio",
            "typography": {
                "base_font_size": 14.0,
                "heading_font_size": 22.0,
                "small_font_size": 12.0,
                "mono_font_size": 12.0,
                "lyrics_font_size": 18.0
            }
        }"##;
        let upgraded = ResonanceGuiTheme::from_json_str(v1_json).unwrap();
        assert_eq!(upgraded.schema_version, THEME_SCHEMA_VERSION);
        assert_eq!(upgraded.typography.base_font_size, 16.0);
        assert_eq!(upgraded.typography.small_font_size, 14.0);
    }

    #[test]
    fn test_wcag_button_contrast_across_all_presets_and_polarities() {
        // Adversarial low-contrast combinations are automatically corrected to >= 4.5:1
        let on_light_grey = ensure_readable_foreground(0xE5E7EB, 0xFFFFFF);
        assert!(contrast_ratio(0xE5E7EB, on_light_grey) >= 10.0);

        let on_bright_yellow = ensure_readable_foreground(0xFACC15, 0xFFFFFF);
        assert!(contrast_ratio(0xFACC15, on_bright_yellow) >= 10.0);

        let on_dark_navy = ensure_readable_foreground(0x1E293B, 0x0B0D14);
        assert!(contrast_ratio(0x1E293B, on_dark_navy) >= 10.0);

        // Adversarial bright-white accent on dark theme still keeps Ghost selected pill >= 4.5:1
        let dark_pill = ensure_surface_contrast(blend_hex(0x262938, 0xFFFFFF, 0.55), 0x0A0B0F, 0xF8FAFC);
        assert!(contrast_ratio(dark_pill, 0xF8FAFC) >= 4.5);

        // Every built-in preset's derived selected/hover/primary button surfaces maintain >= 4.5:1
        for preset in ResonanceGuiTheme::builtin_presets() {
            let bg = preset.hex(&preset.colors.window_background, 0x0A0B0F);
            let card = preset.hex(&preset.colors.card_background, 0x161822);
            let elevated = preset.hex(&preset.colors.card_elevated_background, 0x1C1F2B);
            let fg = preset.hex(&preset.colors.text_primary, 0xF8FAFC);
            let primary = preset.accent_primary_hex();
            let pref_btn_fg = preset.hex(&preset.colors.button_text, 0xFFFFFF);

            let canvas_fg = ensure_readable_foreground(card, fg);
            let hover_bg =
                ensure_surface_contrast(blend_hex(elevated, primary, 0.18), bg, canvas_fg);
            let active_bg =
                ensure_surface_contrast(blend_hex(elevated, primary, 0.30), bg, canvas_fg);

            let primary_fg = ensure_readable_foreground(primary, pref_btn_fg);
            let active_fg = ensure_readable_foreground(active_bg, canvas_fg);
            let hover_fg = ensure_readable_foreground(hover_bg, canvas_fg);

            assert!(
                contrast_ratio(primary, primary_fg) >= 4.5,
                "preset {} primary button contrast too low",
                preset.name
            );
            assert!(
                contrast_ratio(active_bg, active_fg) >= 4.5,
                "preset {} selected ghost button contrast too low",
                preset.name
            );
            assert!(
                contrast_ratio(card, active_fg) >= 4.5,
                "preset {} normal ghost button over card contrast too low",
                preset.name
            );
            assert!(
                contrast_ratio(hover_bg, hover_fg) >= 4.5,
                "preset {} hover button contrast too low",
                preset.name
            );
        }
    }

    #[test]
    fn test_switch_base_mode_produces_genuine_light_and_dark_palettes() {
        for preset in ResonanceGuiTheme::builtin_presets() {
            let orig_mode = preset.base_mode;
            let orig_main = preset.colors.main_background.clone();
            let orig_card = preset.colors.card_background.clone();

            let mut toggled = preset.clone();
            let opposite = match orig_mode {
                ThemeBaseMode::Dark => ThemeBaseMode::Light,
                ThemeBaseMode::Light => ThemeBaseMode::Dark,
            };
            toggled.switch_base_mode(opposite);
            assert_eq!(toggled.base_mode, opposite);

            let main_hex = toggled.hex(&toggled.colors.main_background, 0x000000);
            let card_hex = toggled.hex(&toggled.colors.card_background, 0x000000);
            let fg_hex = toggled.hex(&toggled.colors.text_primary, 0xFFFFFF);
            let muted_hex = toggled.hex(&toggled.colors.text_muted, 0x888888);

            match opposite {
                ThemeBaseMode::Light => {
                    assert!(
                        relative_luminance(main_hex) >= 0.78,
                        "{} Light main_bg too dark: {}",
                        preset.name,
                        toggled.colors.main_background
                    );
                    assert!(
                        relative_luminance(card_hex) >= 0.88,
                        "{} Light card_bg too dark: {}",
                        preset.name,
                        toggled.colors.card_background
                    );
                    assert!(
                        relative_luminance(fg_hex) <= 0.05,
                        "{} Light text_primary too bright: {}",
                        preset.name,
                        toggled.colors.text_primary
                    );
                }
                ThemeBaseMode::Dark => {
                    assert!(
                        relative_luminance(main_hex) <= 0.04,
                        "{} Dark main_bg too bright: {}",
                        preset.name,
                        toggled.colors.main_background
                    );
                    assert!(
                        relative_luminance(fg_hex) >= 0.80,
                        "{} Dark text_primary too dim: {}",
                        preset.name,
                        toggled.colors.text_primary
                    );
                }
            }

            assert!(
                contrast_ratio(card_hex, fg_hex) >= 10.0,
                "{} toggled text contrast too low",
                preset.name
            );
            assert!(
                contrast_ratio(card_hex, muted_hex) >= 4.5,
                "{} toggled muted text contrast too low",
                preset.name
            );

            // Toggling back to original polarity restores exact built-in preset colors
            toggled.switch_base_mode(orig_mode);
            assert_eq!(toggled.colors.main_background, orig_main);
            assert_eq!(toggled.colors.card_background, orig_card);
        }

        // Custom user theme (non-preset name) also converts cleanly both ways
        let mut custom = ResonanceGuiTheme::nordic_frosted_glass();
        custom.name = "My Custom Fjord".into();
        custom.switch_base_mode(ThemeBaseMode::Light);
        assert!(relative_luminance(custom.hex(&custom.colors.main_background, 0)) >= 0.78);
        assert!(
            contrast_ratio(
                custom.hex(&custom.colors.card_background, 0),
                custom.hex(&custom.colors.text_primary, 0)
            ) >= 10.0
        );
        custom.switch_base_mode(ThemeBaseMode::Dark);
        assert!(relative_luminance(custom.hex(&custom.colors.main_background, 0)) <= 0.04);
        assert!(
            contrast_ratio(
                custom.hex(&custom.colors.card_background, 0),
                custom.hex(&custom.colors.text_primary, 0)
            ) >= 10.0
        );
    }

    #[test]
    fn test_window_backdrop_presets_apply_distinct_opacity_defaults() {
        let mut theme = ResonanceGuiTheme::obsidian_studio();

        theme.set_window_backdrop(WindowBackdropMode::Transparent);
        assert_eq!(theme.surfaces.window_backdrop, WindowBackdropMode::Transparent);
        assert!(theme.is_translucent());
        assert!(theme.surfaces.window_opacity < 0.70);
        assert!(theme.surfaces.sidebar_opacity < 0.65);
        assert!(theme.surfaces.card_opacity < 0.65);

        theme.set_window_backdrop(WindowBackdropMode::Blurred);
        assert_eq!(theme.surfaces.window_backdrop, WindowBackdropMode::Blurred);
        assert!(theme.is_translucent());
        assert_eq!(
            theme.effective_window_backdrop(),
            WindowBackgroundAppearance::Blurred
        );
        assert!(theme.surfaces.window_opacity > 0.65 && theme.surfaces.window_opacity < 0.85);

        theme.set_window_backdrop(WindowBackdropMode::Opaque);
        assert_eq!(theme.surfaces.window_backdrop, WindowBackdropMode::Opaque);
        assert!(!theme.is_translucent());
        assert_eq!(theme.surfaces.window_opacity, 1.0);
        assert_eq!(theme.surfaces.sidebar_opacity, 1.0);
        assert_eq!(theme.surfaces.card_opacity, 1.0);

        // Dialing a surface opacity slider below 100% from Opaque automatically enables translucency
        theme.surfaces.window_opacity = 0.85;
        assert!(theme.is_translucent());
        assert_eq!(
            theme.effective_window_backdrop(),
            WindowBackgroundAppearance::Transparent
        );
    }

    #[test]
    fn test_sidebar_order_defaults_reordering_and_persistence() {
        // Default order: Now Playing, Home, Artists, Albums, Tracks, Playlists, Queue, Settings
        assert_eq!(
            SidebarItem::DEFAULT_ORDER,
            [
                SidebarItem::NowPlaying,
                SidebarItem::Home,
                SidebarItem::Artists,
                SidebarItem::Albums,
                SidebarItem::Tracks,
                SidebarItem::Playlists,
                SidebarItem::Queue,
                SidebarItem::Settings,
            ]
        );
        assert_eq!(SidebarItem::NowPlaying.label(), "Now Playing");
        assert_eq!(SidebarItem::Playlists.label(), "Playlists");

        // Drag downward (NowPlaying -> Albums slot) and upward (Settings -> Home slot)
        let mut order = SidebarItem::DEFAULT_ORDER.to_vec();
        assert!(!move_sidebar_item(
            &mut order,
            SidebarItem::NowPlaying,
            SidebarItem::NowPlaying
        ));
        assert!(move_sidebar_item(
            &mut order,
            SidebarItem::NowPlaying,
            SidebarItem::Albums
        ));
        assert_eq!(
            order,
            vec![
                SidebarItem::Home,
                SidebarItem::Artists,
                SidebarItem::Albums,
                SidebarItem::NowPlaying,
                SidebarItem::Tracks,
                SidebarItem::Playlists,
                SidebarItem::Queue,
                SidebarItem::Settings,
            ]
        );
        assert!(move_sidebar_item(
            &mut order,
            SidebarItem::Settings,
            SidebarItem::Home
        ));
        assert_eq!(order[0], SidebarItem::Settings);
        assert_eq!(order[1], SidebarItem::Home);

        // Nudge up & down with bounds clamping
        assert!(!nudge_sidebar_item(&mut order, SidebarItem::Settings, -1));
        assert!(nudge_sidebar_item(&mut order, SidebarItem::Settings, 1));
        assert_eq!(order[0], SidebarItem::Home);
        assert_eq!(order[1], SidebarItem::Settings);
        let last = *order.last().unwrap();
        assert!(!nudge_sidebar_item(&mut order, last, 1));

        // Normalization deduplicates and appends missing entries in default order
        let normalized = normalize_sidebar_order(vec![
            SidebarItem::Queue,
            SidebarItem::Queue,
            SidebarItem::Artists,
        ]);
        assert_eq!(
            normalized,
            vec![
                SidebarItem::Queue,
                SidebarItem::Artists,
                SidebarItem::NowPlaying,
                SidebarItem::Home,
                SidebarItem::Albums,
                SidebarItem::Tracks,
                SidebarItem::Playlists,
                SidebarItem::Settings,
            ]
        );

        // File round-trip persistence
        let tmp = std::env::temp_dir().join(format!(
            "resonance_sidebar_order_test_{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(
            load_sidebar_order_from(&tmp),
            SidebarItem::DEFAULT_ORDER.to_vec()
        );
        save_sidebar_order_to(&tmp, &order).expect("save sidebar order");
        assert_eq!(load_sidebar_order_from(&tmp), order);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_system_ui_font_resolution_and_de_font_parsers() {
        let kde_ini = "[General]\nfont=Noto Sans,10,-1,5,400,0,0,0,0,0,0,0,0,0,0,1\n";
        assert_eq!(parse_kde_font_family(kde_ini).as_deref(), Some("Noto Sans"));

        let gtk_ini = "[Settings]\ngtk-font-name=Cantarell 11\n";
        assert_eq!(parse_gtk_font_family(gtk_ini).as_deref(), Some("Cantarell"));

        let gtk_styled = "[Settings]\ngtk-font-name=Adwaita Sans Regular 10.5\n";
        assert_eq!(
            parse_gtk_font_family(gtk_styled).as_deref(),
            Some("Adwaita Sans")
        );

        let installed: Vec<String> = vec![
            "DejaVu Sans Mono".into(),
            "Noto Color Emoji".into(),
            "DejaVu Sans".into(),
            "Noto Sans".into(),
        ];
        // Prefers DE/fontconfig candidate (case-insensitive, preserving exact installed name)
        assert_eq!(
            select_system_ui_font_from_installed(&["noto sans".into()], &installed).as_deref(),
            Some("Noto Sans")
        );
        // Handles comma-separated fc-match output
        assert_eq!(
            select_system_ui_font_from_installed(
                &["Missing Font,DejaVu Sans".into()],
                &installed
            )
            .as_deref(),
            Some("DejaVu Sans")
        );
        // Falls back to curated UI sans-serif list when preferred isn't installed
        assert_eq!(
            select_system_ui_font_from_installed(&["NonExistent".into()], &installed).as_deref(),
            Some("Noto Sans")
        );
        // Skips monospace and emoji families when no curated sans-serif font is present
        let exotic: Vec<String> = vec![
            "JetBrains Mono".into(),
            "Noto Color Emoji".into(),
            "Custom UI Serif".into(),
        ];
        assert_eq!(
            select_system_ui_font_from_installed(&[], &exotic).as_deref(),
            Some("Custom UI Serif")
        );
        assert_eq!(select_system_ui_font_from_installed(&[], &[]), None);
    }

    #[test]
    fn test_analog_face_preset_matching() {
        for preset in AnalogFacePreset::ALL {
            let mut vu = GuiVisualizerTheme::default();
            preset.apply(&mut vu);
            vu.follow_album_palette = false;
            for candidate in AnalogFacePreset::ALL {
                assert_eq!(
                    candidate.matches(&vu),
                    candidate == preset,
                    "preset {preset:?} should match only itself, not {candidate:?}"
                );
            }

            // Album-art color sync overrides custom dial presets, so none should show as active.
            vu.follow_album_palette = true;
            assert!(!preset.matches(&vu));

            // Diverging any analog token clears the exact preset match.
            vu.follow_album_palette = false;
            vu.analog_needle_color = "#123456".into();
            assert!(!preset.matches(&vu));
        }
    }
}
