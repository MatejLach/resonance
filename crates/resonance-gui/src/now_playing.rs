//! Immersive Now Playing stage for Resonance.
//!
//! Designed as a full-viewport, non-scrolling listening stage:
//! - Organic radial album-art ambient glow bleeding softly into a deep matte backdrop
//! - Floating `Cover | About | Lyrics` segmented pill at top
//! - `Cover` view: borderless hero cover art, typography, click-to-seek bar, circular
//!   transport, hardware volume bar, and a toggleable frameless visualizer blended
//!   directly into the stage background
//! - `Lyrics` view: split stage with compact deck on the left and clean, mouse-wheel
//!   scrollable synchronized lyrics (no visible scrollbar, soft top/bottom fade masks)
//! - `About` view: split stage with band biography, liner notes, release credits, tracklist,
//!   and discography (mouse-wheel scrollable, no visible scrollbar)

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use crate::ui_prelude::*;
use resonance_core::{
    ArtworkPalette, AudioMeterSnapshot, LyricsProviderInfo, NowPlayingMetadata, PlaybackStatus,
    Track, TrackLyrics,
};

use crate::app::{
    NavPage, NowPlayingTab, PlaybackStatusKind, ResonanceApp, SettingsTab, ZoneVolumeControlMode,
    truncate,
};
use crate::theme::{blend_hex, ensure_readable_foreground};
use crate::visualizers::{
    SpinnerSpec, VuStyle, paint_radial_bloom, render_immersive_visualizer, render_spinner,
    resolve_display_meters,
};

/// Vertical fraction of the lyrics viewport where the active line center is anchored (~1/3 down).
pub(crate) const LYRICS_ANCHOR_FRACTION: f32 = 0.34;
/// How long manual mouse/trackpad scrolling pauses auto-scroll while playing.
pub(crate) const LYRICS_MANUAL_SCROLL_HOLD: Duration = Duration::from_secs(6);
const LYRICS_SCROLL_SETTLE_EPS_PX: f32 = 0.75;
const LYRICS_SCROLL_SMOOTHING_RATE: f32 = 11.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LyricsScrollContext {
    pub track_id: String,
    pub source: String,
    pub line_count: usize,
    pub synced: bool,
}

/// Tracks synced-lyrics auto-scroll layout readiness, smooth easing, and manual scroll holds.
#[derive(Debug, Default)]
pub(crate) struct LyricsAutoScrollState {
    context: Option<LyricsScrollContext>,
    snap_pending: bool,
    animating: bool,
    last_active_line: Option<usize>,
    manual_hold_started_at: Option<Instant>,
    last_step_at: Option<Instant>,
    next_frame_scheduled: bool,
}

impl LyricsAutoScrollState {
    pub(crate) fn context(&self) -> Option<&LyricsScrollContext> {
        self.context.as_ref()
    }

    pub(crate) fn is_synced_context(&self) -> bool {
        self.context
            .as_ref()
            .is_some_and(|c| c.synced && c.line_count > 0)
    }

    pub(crate) fn is_manual_hold_active(&self) -> bool {
        self.manual_hold_started_at.is_some()
    }

    pub(crate) fn needs_animation_tick(&self) -> bool {
        self.snap_pending || self.animating
    }

    pub(crate) fn invalidate(&mut self) {
        self.context = None;
        self.snap_pending = true;
        self.animating = true;
        self.last_active_line = None;
        self.manual_hold_started_at = None;
        self.last_step_at = None;
    }

    pub(crate) fn on_leave_view(&mut self) {
        if self.context.is_some() {
            self.context = None;
            self.snap_pending = true;
            self.animating = false;
            self.last_active_line = None;
            self.manual_hold_started_at = None;
            self.last_step_at = None;
        }
    }

    /// Synchronize the laid-out lyrics identity during `render()`.
    /// Returns `true` when the scroll handle offset should be reset to the top for new content.
    pub(crate) fn prepare_for_render(&mut self, next: Option<LyricsScrollContext>) -> bool {
        if self.context != next {
            self.context = next;
            self.last_active_line = None;
            self.manual_hold_started_at = None;
            self.last_step_at = None;
            let has_synced = self.is_synced_context();
            self.snap_pending = has_synced;
            self.animating = has_synced;
            true
        } else {
            false
        }
    }

    pub(crate) fn note_manual_scroll(&mut self, now: Instant) {
        if !self.is_synced_context() {
            return;
        }
        self.manual_hold_started_at = Some(now);
        self.snap_pending = false;
        self.animating = false;
        self.last_step_at = None;
    }

    pub(crate) fn resume_follow(&mut self, snap: bool) {
        self.manual_hold_started_at = None;
        self.snap_pending = snap;
        self.animating = true;
        self.last_step_at = None;
    }

    /// Decide whether auto-scroll should step on this tick.
    /// Returns `Some(snap)` when an offset update should be computed, or `None` to hold position.
    pub(crate) fn evaluate_tick(
        &mut self,
        now: Instant,
        is_playing: bool,
        active_line: Option<usize>,
    ) -> Option<bool> {
        if let Some(started) = self.manual_hold_started_at {
            if is_playing && now.saturating_duration_since(started) >= LYRICS_MANUAL_SCROLL_HOLD {
                self.manual_hold_started_at = None;
                self.snap_pending = false;
                self.animating = true;
                self.last_step_at = None;
            } else {
                self.last_active_line = active_line;
                return None;
            }
        }

        if active_line != self.last_active_line {
            self.last_active_line = active_line;
            self.animating = true;
        }

        if self.snap_pending || self.animating {
            Some(self.snap_pending)
        } else {
            None
        }
    }

    pub(crate) fn take_step_dt_secs(&mut self, now: Instant) -> f32 {
        let dt = self
            .last_step_at
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(0.016);
        self.last_step_at = Some(now);
        dt
    }

    pub(crate) fn mark_step_result(&mut self, settled: bool) {
        self.snap_pending = false;
        self.animating = !settled;
        if settled {
            self.last_step_at = None;
        }
    }

    fn try_claim_next_frame(&mut self) -> bool {
        if self.needs_animation_tick() && !self.next_frame_scheduled {
            self.next_frame_scheduled = true;
            true
        } else {
            false
        }
    }

    fn clear_next_frame(&mut self) {
        self.next_frame_scheduled = false;
    }
}

/// Compute the GPUI scroll offset Y (in `[-max_scroll_y, 0.0]`) that places the center of the
/// active lyric line at [`LYRICS_ANCHOR_FRACTION`] down from the top of the lyrics viewport.
pub(crate) fn compute_lyrics_target_scroll_y(
    viewport_top: f32,
    viewport_height: f32,
    max_scroll_y: f32,
    item_top: f32,
    item_height: f32,
) -> f32 {
    if viewport_height <= 1.0
        || max_scroll_y <= 0.0
        || !viewport_top.is_finite()
        || !viewport_height.is_finite()
        || !max_scroll_y.is_finite()
        || !item_top.is_finite()
        || !item_height.is_finite()
    {
        return 0.0;
    }
    let item_mid = item_top + item_height.max(0.0) * 0.5;
    let desired_mid = viewport_top + viewport_height * LYRICS_ANCHOR_FRACTION;
    (desired_mid - item_mid).clamp(-max_scroll_y, 0.0)
}

/// Advance the scroll offset smoothly toward `target_y` (or snap immediately).
/// Returns `(next_y, settled)`.
pub(crate) fn step_lyrics_scroll_offset(
    current_y: f32,
    target_y: f32,
    dt_secs: f32,
    snap: bool,
) -> (f32, bool) {
    if !current_y.is_finite() || !target_y.is_finite() {
        return (0.0, true);
    }
    let delta = target_y - current_y;
    if snap || delta.abs() <= LYRICS_SCROLL_SETTLE_EPS_PX {
        return (target_y, true);
    }
    let dt = dt_secs.clamp(0.004, 0.25);
    let alpha = 1.0 - (-dt * LYRICS_SCROLL_SMOOTHING_RATE).exp();
    let next_y = current_y + delta * alpha;
    if (target_y - next_y).abs() <= LYRICS_SCROLL_SETTLE_EPS_PX {
        (target_y, true)
    } else {
        (next_y, false)
    }
}

impl ResonanceApp {
    fn current_lyrics_for_scroll(&self) -> Option<(LyricsScrollContext, &TrackLyrics)> {
        let track = self
            .active_zone()
            .and_then(|z| z.state.current_track.as_ref())?;
        let meta = self
            .now_playing_meta
            .as_ref()
            .filter(|m| m.track_id == track.id)?;
        let lyrics = meta.lyrics.as_ref().filter(|l| !l.lines.is_empty())?;
        let ctx = LyricsScrollContext {
            track_id: track.id.clone(),
            source: lyrics.source.clone(),
            line_count: lyrics.lines.len(),
            synced: lyrics.synced,
        };
        Some((ctx, lyrics))
    }

    pub(crate) fn invalidate_lyrics_auto_scroll(&mut self) {
        self.lyrics_auto_scroll.invalidate();
        self.lyrics_scroll_handle.set_offset(point(px(0.), px(0.)));
    }

    pub(crate) fn on_enter_lyrics_tab(&mut self) {
        self.lyrics_auto_scroll.invalidate();
    }

    pub(crate) fn on_lyrics_seek(&mut self) {
        if self.lyrics_auto_scroll.is_synced_context() {
            self.lyrics_auto_scroll.resume_follow(false);
        }
    }

    pub(crate) fn note_lyrics_manual_scroll(&mut self, cx: &mut Context<Self>) {
        if !self.lyrics_auto_scroll.is_synced_context() {
            return;
        }
        let was_held = self.lyrics_auto_scroll.is_manual_hold_active();
        self.lyrics_auto_scroll.note_manual_scroll(Instant::now());
        if !was_held {
            cx.notify();
        }
    }

    pub(crate) fn resume_lyrics_auto_scroll(&mut self, cx: &mut Context<Self>) {
        self.lyrics_auto_scroll.resume_follow(false);
        cx.notify();
    }

    /// Synchronize lyrics scroll state during `ResonanceApp::render()` and schedule a post-layout
    /// next-frame scroll step whenever a snap or smooth glide is in flight.
    pub(crate) fn prepare_lyrics_auto_scroll_for_render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.page != NavPage::NowPlaying || self.now_playing_tab != NowPlayingTab::Lyrics {
            self.lyrics_auto_scroll.on_leave_view();
            return;
        }
        let next_ctx = self.current_lyrics_for_scroll().map(|(ctx, _)| ctx);
        if self.lyrics_auto_scroll.prepare_for_render(next_ctx) {
            self.lyrics_scroll_handle.set_offset(point(px(0.), px(0.)));
        }
        if self.lyrics_auto_scroll.try_claim_next_frame() {
            cx.on_next_frame(window, |this, _window, cx| {
                this.lyrics_auto_scroll.clear_next_frame();
                this.step_lyrics_auto_scroll(cx);
            });
        }
    }

    /// Advance synced-lyrics auto-scroll toward the currently active line.
    pub(crate) fn step_lyrics_auto_scroll(&mut self, cx: &mut Context<Self>) {
        if self.page != NavPage::NowPlaying || self.now_playing_tab != NowPlayingTab::Lyrics {
            return;
        }
        let Some((ctx, lyrics)) = self.current_lyrics_for_scroll() else {
            return;
        };
        if !ctx.synced || ctx.line_count == 0 {
            return;
        }
        // Only read geometry once render() has committed this exact lyrics context.
        if self.lyrics_auto_scroll.context() != Some(&ctx) {
            return;
        }
        let expected_children = ctx.line_count + 1;
        if self.lyrics_scroll_handle.children_count() != expected_children {
            return;
        }
        let viewport = self.lyrics_scroll_handle.bounds();
        let viewport_top: f32 = viewport.top().into();
        let viewport_height: f32 = viewport.size.height.into();
        if viewport_height <= 1.0 {
            return;
        }
        let max_scroll_y: f32 = self.lyrics_scroll_handle.max_offset().y.into();
        let is_playing = self
            .active_zone()
            .is_some_and(|z| z.state.status == PlaybackStatus::Playing);
        let pos_ms = self.current_display_position_ms();
        let active_line = lyrics.active_line_index(pos_ms);

        let now = Instant::now();
        let was_held = self.lyrics_auto_scroll.is_manual_hold_active();
        let Some(snap) = self
            .lyrics_auto_scroll
            .evaluate_tick(now, is_playing, active_line)
        else {
            return;
        };
        let hold_just_expired = was_held && !self.lyrics_auto_scroll.is_manual_hold_active();

        let target_y = if let Some(idx) = active_line {
            let Some(item_bounds) = self.lyrics_scroll_handle.bounds_for_item(idx) else {
                return;
            };
            compute_lyrics_target_scroll_y(
                viewport_top,
                viewport_height,
                max_scroll_y,
                item_bounds.top().into(),
                item_bounds.size.height.into(),
            )
        } else {
            0.0
        };

        let dt_secs = self.lyrics_auto_scroll.take_step_dt_secs(now);
        let cur_offset = self.lyrics_scroll_handle.offset();
        let cur_y: f32 = cur_offset.y.into();
        let (next_y, settled) = step_lyrics_scroll_offset(cur_y, target_y, dt_secs, snap);
        self.lyrics_auto_scroll.mark_step_result(settled);

        if (next_y - cur_y).abs() > 0.05 || hold_just_expired {
            self.lyrics_scroll_handle
                .set_offset(point(cur_offset.x, px(next_y)));
            cx.notify();
        }
    }
}

/// Build an `ArtworkPalette` directly from the user's active GUI theme so idle views
/// and theme previews always reflect the configured theme rather than hardcoded purple.
pub(crate) fn theme_derived_palette(theme: &crate::theme::ResonanceGuiTheme) -> ArtworkPalette {
    let accent = theme.accent_primary_hex();
    let secondary = theme.accent_secondary_hex();
    let main_bg = theme.hex(&theme.colors.main_background, 0x111214);
    let win_bg = theme.hex(&theme.colors.window_background, 0x0B0C12);
    let card_bg = theme.hex(&theme.colors.card_background, 0x171A24);
    ArtworkPalette {
        dominant_hex: blend_hex(card_bg, accent, 0.30),
        accent_hex: accent,
        secondary_hex: secondary,
        background_top_hex: blend_hex(main_bg, accent, 0.22),
        background_bottom_hex: win_bg,
        surface_hex: card_bg,
        glow_hex: blend_hex(accent, secondary, 0.30),
    }
}

/// Resolved Now Playing stage background, accent, and ambient glow colors derived from
/// the active theme and (when a track is playing) blended with its album-art palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResolvedStageColors {
    pub stage_base_hex: u32,
    pub stage_accent: u32,
    pub glow_primary: u32,
    pub glow_secondary: u32,
}

pub(crate) fn resolve_stage_colors(
    theme: &crate::theme::ResonanceGuiTheme,
    palette: &ArtworkPalette,
    has_track: bool,
) -> ResolvedStageColors {
    let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
    let tint = if has_track {
        theme.surfaces.now_playing_album_tint_strength.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let main_bg = theme.hex(&theme.colors.main_background, 0x111214);
    let theme_accent = theme.accent_primary_hex();
    let theme_secondary = theme.accent_secondary_hex();

    let stage_base_hex = if has_track {
        if is_light {
            blend_hex(main_bg, palette.dominant_hex, tint * 0.08)
        } else {
            blend_hex(main_bg, palette.background_bottom_hex, tint * 0.32)
        }
    } else {
        main_bg
    };

    let stage_accent = blend_hex(theme_accent, palette.accent_hex, tint * 0.65);
    let glow_primary = blend_hex(theme_accent, palette.glow_hex, tint * 0.80);
    let glow_secondary = blend_hex(theme_secondary, palette.dominant_hex, tint * 0.80);

    ResolvedStageColors {
        stage_base_hex,
        stage_accent,
        glow_primary,
        glow_secondary,
    }
}

impl ResonanceApp {
    /// Active dynamic color palette extracted from the currently playing album cover art
    /// (falling back to the user's configured theme palette when idle).
    pub(crate) fn active_palette(&self) -> ArtworkPalette {
        let has_track = self
            .active_zone()
            .and_then(|z| z.state.current_track.as_ref())
            .is_some();
        if has_track && let Some(ref meta) = self.now_playing_meta {
            return meta.palette.clone();
        }
        if let Some(track) = self.active_zone().and_then(|z| z.state.current_track.as_ref()) {
            return ArtworkPalette::from_seed(crate::library_views::track_palette_seed(track));
        }
        theme_derived_palette(&self.gui_theme)
    }

    /// Render the locked-viewport immersive Now Playing stage.
    pub(crate) fn render_now_playing_page(
        &self,
        viewport_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zone = self.active_zone();
        let track = zone.and_then(|z| z.state.current_track.as_ref());
        let has_track = track.is_some();
        let palette = self.active_palette();
        let theme = &self.gui_theme;
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let tint = if has_track {
            theme.surfaces.now_playing_album_tint_strength.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let win_alpha = theme.surfaces.window_opacity.clamp(0.15, 1.0);

        let stage_colors = resolve_stage_colors(theme, &palette, has_track);
        let stage_base_hex = stage_colors.stage_base_hex;
        let stage_accent = stage_colors.stage_accent;
        let glow_primary = stage_colors.glow_primary;
        let glow_secondary = stage_colors.glow_secondary;

        let is_playing = zone.is_some_and(|z| z.state.status == PlaybackStatus::Playing);
        let pos_ms = self.current_display_position_ms();
        let dur_ms = zone
            .map(|z| z.state.duration_ms)
            .filter(|&d| d > 0)
            .or_else(|| track.map(|t| t.duration_ms))
            .unwrap_or(0);

        let (display_meters, _is_live_pcm) =
            resolve_display_meters(&self.live_meters, is_playing, pos_ms, self.anim_secs);

        let show_vis_controls =
            track.is_none() || self.now_playing_tab == NowPlayingTab::Cover;

        // Ambient glow center aligns naturally behind the album artwork on each layout
        let (glow_cx_frac, glow_cy_frac, glow_rx_frac, glow_ry_frac) = match self.now_playing_tab {
            NowPlayingTab::Cover => (0.24_f32, 0.34_f32, 0.44_f32, 0.56_f32),
            NowPlayingTab::About | NowPlayingTab::Lyrics => (0.20_f32, 0.24_f32, 0.38_f32, 0.46_f32),
        };
        let glow_strength = if is_light {
            (0.14 + tint * 0.14).clamp(0.10, 0.28)
        } else {
            (0.30 + tint * 0.36).clamp(0.22, 0.68)
        };

        let stage_body: AnyElement = if let Some(track) = track {
            let meta = self
                .now_playing_meta
                .as_ref()
                .filter(|m| m.track_id == track.id);

            match self.now_playing_tab {
                NowPlayingTab::Cover => self.render_cover_stage(
                    track,
                    &palette,
                    stage_accent,
                    pos_ms,
                    dur_ms,
                    is_playing,
                    &display_meters,
                    viewport_h,
                    cx,
                ),
                NowPlayingTab::Lyrics => self.render_lyrics_stage(
                    track,
                    meta,
                    &palette,
                    stage_accent,
                    pos_ms,
                    dur_ms,
                    is_playing,
                    viewport_h,
                    cx,
                ),
                NowPlayingTab::About => self.render_about_stage(
                    track,
                    meta,
                    &palette,
                    stage_accent,
                    pos_ms,
                    dur_ms,
                    is_playing,
                    viewport_h,
                    cx,
                ),
            }
        } else {
            self.render_np_empty_stage(&palette, stage_accent, &display_meters, viewport_h, cx)
        };

        div()
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .relative()
            .bg(rgb(stage_base_hex).opacity(win_alpha))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .child(
                        canvas(
                            |_bounds, _window, _cx| (),
                            move |bounds, _, window, _cx| {
                                let w: f32 = bounds.size.width.into();
                                let h: f32 = bounds.size.height.into();
                                let ox: f32 = bounds.origin.x.into();
                                let oy: f32 = bounds.origin.y.into();
                                if w < 40.0 || h < 40.0 {
                                    return;
                                }
                                paint_radial_bloom(
                                    window,
                                    ox + w * glow_cx_frac,
                                    oy + h * glow_cy_frac,
                                    w * glow_rx_frac,
                                    h * glow_ry_frac,
                                    glow_primary,
                                    glow_strength,
                                    24,
                                );
                                paint_radial_bloom(
                                    window,
                                    ox + w * 0.08,
                                    oy + h * 0.06,
                                    w * 0.34,
                                    h * 0.42,
                                    glow_secondary,
                                    glow_strength * 0.65,
                                    16,
                                );
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(
                v_flex()
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .overflow_hidden()
                    .relative()
                    .child(self.render_top_stage_bar(stage_accent, show_vis_controls, cx))
                    .child(stage_body),
            )
            .into_any_element()
    }

    /// Floating centered `Cover | About | Lyrics` pill + subtle visualizer toggle on Cover view.
    fn render_top_stage_bar(
        &self,
        stage_accent: u32,
        show_vis_controls: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let pill_bg_hex = theme.hex(&theme.colors.card_background, 0x161922);
        let text_primary_hex = theme.hex(&theme.colors.text_primary, 0xF8FAFC);
        let text_secondary_hex = theme.hex(&theme.colors.text_secondary, 0xCBD5E1);
        let text_muted_hex = theme.hex(&theme.colors.text_muted, 0x94A3B8);
        let hover_tint = if is_light { 0x000000 } else { 0xFFFFFF };
        let active_tab_bg = blend_hex(pill_bg_hex, stage_accent, if is_light { 0.18 } else { 0.24 });
        let active_tab_fg = ensure_readable_foreground(
            active_tab_bg,
            if is_light {
                stage_accent
            } else {
                blend_hex(stage_accent, 0xFFFFFF, 0.30)
            },
        );

        let tab_pill = |id: &'static str, label: &'static str, tab: NowPlayingTab| {
            let active = self.now_playing_tab == tab;
            div()
                .id(id)
                .px_4()
                .py_1p5()
                .rounded_full()
                .cursor_pointer()
                .bg(if active {
                    rgb(stage_accent).opacity(if is_light { 0.16 } else { 0.22 })
                } else {
                    rgb(0x000000).opacity(0.0)
                })
                .hover(move |s| {
                    s.bg(if active {
                        rgb(stage_accent).opacity(if is_light { 0.22 } else { 0.28 })
                    } else {
                        rgb(hover_tint).opacity(0.08)
                    })
                })
                .text_size(px(13.0))
                .font_weight(if active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active {
                    rgb(active_tab_fg)
                } else {
                    rgb(text_secondary_hex)
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.now_playing_tab = tab;
                    if tab == NowPlayingTab::Lyrics {
                        this.on_enter_lyrics_tab();
                    }
                    cx.notify();
                }))
                .child(label)
        };

        let vis_on = self.vu_style != VuStyle::Off;

        let search_control: AnyElement = if self.now_playing_search_open {
            h_flex()
                .id("np-search-box")
                .absolute()
                .left_8()
                .top_3()
                .h(px(36.0))
                .w(px(260.0))
                .px_2p5()
                .gap_1p5()
                .items_center()
                .rounded_full()
                .bg(rgb(pill_bg_hex).opacity(if is_light { 0.94 } else { 0.90 }))
                .border_1()
                .border_color(rgb(stage_accent).opacity(if is_light { 0.55 } else { 0.60 }))
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.now_playing_search_open = false;
                        cx.notify();
                    }
                }))
                .child(
                    Icon::new(IconName::Search)
                        .xsmall()
                        .flex_shrink_0()
                        .text_color(rgb(active_tab_fg)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(
                            Input::new(&self.search_input)
                                .small()
                                .appearance(false)
                                .bordered(false)
                                .focus_bordered(false),
                        ),
                )
                .child(
                    div()
                        .id("np-search-close")
                        .size(px(22.0))
                        .flex_shrink_0()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(hover_tint).opacity(0.10)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.now_playing_search_open = false;
                            cx.notify();
                        }))
                        .child(
                            Icon::new(IconName::Close)
                                .xsmall()
                                .text_color(rgb(text_muted_hex)),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .id("np-search-toggle")
                .absolute()
                .left_8()
                .top_3()
                .size(px(36.0))
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .bg(rgb(pill_bg_hex).opacity(0.82))
                .border_1()
                .border_color(theme.border())
                .hover(move |s| {
                    s.bg(rgb(pill_bg_hex).opacity(0.94))
                        .border_color(rgb(stage_accent).opacity(0.45))
                })
                .on_click(cx.listener(|this, _, window, cx| {
                    this.now_playing_search_open = true;
                    let fh = this.search_input.read(cx).focus_handle(cx);
                    window.focus(&fh, cx);
                    cx.notify();
                }))
                .child(
                    Icon::new(IconName::Search)
                        .small()
                        .text_color(rgb(text_secondary_hex)),
                )
                .into_any_element()
        };

        div()
            .w_full()
            .h(px(58.0))
            .flex_shrink_0()
            .px_8()
            .pt_3()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            // Subtle top-left search icon (expands into a themed search box on click)
            .child(search_control)
            // Centered segmented Cover | About | Lyrics pill
            .child(
                h_flex()
                    .p_1()
                    .gap_1()
                    .rounded_full()
                    .bg(rgb(pill_bg_hex).opacity(0.84))
                    .border_1()
                    .border_color(theme.border())
                    .items_center()
                    .child(tab_pill("np-tab-cover", "Cover", NowPlayingTab::Cover))
                    .child(tab_pill("np-tab-about", "About", NowPlayingTab::About))
                    .child(tab_pill("np-tab-lyrics", "Lyrics", NowPlayingTab::Lyrics)),
            )
            // Subtle top-right visualizer toggle & 9-variant switcher (only when lyrics are not displayed)
            .children(show_vis_controls.then(|| {
                let current_label = self.vu_style.label();
                h_flex()
                    .absolute()
                    .right_8()
                    .top_3()
                    .h(px(36.0))
                    .items_center()
                    .gap_1()
                    .p_1()
                    .rounded_full()
                    .bg(rgb(pill_bg_hex).opacity(0.82))
                    .border_1()
                    .border_color(theme.border())
                    // Power / On-Off toggle dot
                    .child(
                        h_flex()
                            .id("np-vis-toggle")
                            .px_2p5()
                            .py_1()
                            .gap_1p5()
                            .rounded_full()
                            .cursor_pointer()
                            .items_center()
                            .bg(if vis_on {
                                rgb(stage_accent).opacity(0.20)
                            } else {
                                rgb(hover_tint).opacity(0.05)
                            })
                            .hover(|s| s.bg(rgb(stage_accent).opacity(0.28)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_visualizer(cx);
                            }))
                            .child(div().size(px(6.5)).rounded_full().bg(if vis_on {
                                rgb(stage_accent)
                            } else {
                                rgb(text_muted_hex).opacity(0.55)
                            }))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if vis_on {
                                        rgb(text_primary_hex)
                                    } else {
                                        rgb(text_muted_hex)
                                    })
                                    .child(if vis_on { "VU" } else { "Visualizer Off" }),
                            ),
                    )
                    // Prev / Active Style Name / Next controls when enabled
                    .children(vis_on.then(|| {
                        let prev_st = self.vu_style.prev_active();
                        let next_st = self.vu_style.next_active();
                        h_flex()
                            .items_center()
                            .gap_0p5()
                            .child(
                                div()
                                    .id("np-vis-prev")
                                    .size(px(24.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(hover_tint).opacity(0.10)))
                                    .text_size(px(13.0))
                                    .text_color(rgb(text_secondary_hex))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_visualizer_style(prev_st, cx);
                                    }))
                                    .child("‹"),
                            )
                            .child(
                                div()
                                    .id("np-vis-current")
                                    .w(px(128.0))
                                    .flex_shrink_0()
                                    .px_2()
                                    .py_1()
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .whitespace_nowrap()
                                    .overflow_hidden()
                                    .text_ellipsis()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(hover_tint).opacity(0.09)))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(text_primary_hex))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_visualizer_style(next_st, cx);
                                    }))
                                    .child(current_label),
                            )
                            .child(
                                div()
                                    .id("np-vis-next")
                                    .size(px(24.0))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(rgb(hover_tint).opacity(0.10)))
                                    .text_size(px(13.0))
                                    .text_color(rgb(text_secondary_hex))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.set_visualizer_style(next_st, cx);
                                    }))
                                    .child("›"),
                            )
                    }))
            }))
            .into_any_element()
    }

    /// Cover tab: artwork, metadata, seek bar, transport, optional volume bar, and visualizer.
    #[allow(clippy::too_many_arguments)]
    fn render_cover_stage(
        &self,
        track: &Track,
        palette: &ArtworkPalette,
        stage_accent: u32,
        pos_ms: u64,
        dur_ms: u64,
        is_playing: bool,
        display_meters: &AudioMeterSnapshot,
        viewport_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let vis_requested = self.vu_style != VuStyle::Off;
        let layout = compute_cover_layout(viewport_h, vis_requested);

        let (vol_mode, current_vol, is_muted) = self.active_stage_volume_state();

        v_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .px_12()
            .pb_6()
            .pt_2()
            .items_center()
            .justify_center()
            .gap(if layout.show_visualizer {
                px(24.0)
            } else {
                px(0.0)
            })
            // Upper hero row: borderless album cover on left + controls column on right
            .child(
                h_flex()
                    .w_full()
                    .max_w(px(1100.0))
                    .items_center()
                    .justify_center()
                    .gap_12()
                    .flex_shrink_0()
                    .child(self.render_borderless_artwork(track, palette, px(layout.art_size_px)))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .max_w(px(540.0))
                            .gap_5()
                            .child(self.render_track_header_block(track, stage_accent, true, cx))
                            .child(self.render_shared_seek_bar(
                                crate::transport::SeekBarStyle::NowPlayingStage,
                                pos_ms,
                                dur_ms,
                                stage_accent,
                                self.gui_theme.accent_secondary_hex(),
                                cx,
                            ))
                            .child(self.render_transport_deck(
                                crate::transport::TransportDeckStyle::Hero,
                                stage_accent,
                                cx,
                            ))
                            .when(should_show_stage_volume_row(vol_mode), |el| {
                                el.child(self.render_stage_volume_row(
                                    vol_mode,
                                    current_vol,
                                    is_muted,
                                    stage_accent,
                                    cx,
                                ))
                            }),
                    ),
            )
            // Lower frameless visualizer band (only shown on Cover tab when enabled & room allows)
            .children(layout.show_visualizer.then(|| {
                let khz = track.sample_rate as f32 / 1000.0;
                let khz_s = if (khz - khz.round()).abs() < 0.05 {
                    format!("{:.0}", khz.round())
                } else {
                    format!("{khz:.1}")
                };
                let caption = if track.bit_depth > 0 {
                    format!("{:?} · {}-BIT · {} KHZ", track.codec, track.bit_depth, khz_s)
                        .to_uppercase()
                } else {
                    format!("{:?} · {} KHZ", track.codec, khz_s).to_uppercase()
                };
                div()
                    .w_full()
                    .max_w(px(1100.0))
                    .flex_shrink_0()
                    .child(render_immersive_visualizer(
                        self.vu_style,
                        display_meters,
                        palette,
                        &self.gui_theme,
                        is_playing,
                        layout.visualizer_height_px,
                        self.anim_secs,
                        Some(&caption),
                    ))
            }))
            .into_any_element()
    }

    /// Lyrics tab: compact left deck and scrollable synchronized lyrics.
    #[allow(clippy::too_many_arguments)]
    fn render_lyrics_stage(
        &self,
        track: &Track,
        meta: Option<&NowPlayingMetadata>,
        palette: &ArtworkPalette,
        stage_accent: u32,
        pos_ms: u64,
        dur_ms: u64,
        is_playing: bool,
        viewport_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let lyrics_opt = meta.and_then(|m| m.lyrics.as_ref());
        let has_synced_lyrics = lyrics_opt.is_some_and(|l| l.synced && !l.lines.is_empty());
        let show_follow_pill = has_synced_lyrics && self.lyrics_auto_scroll.is_manual_hold_active();

        let lyrics_scroll_area: AnyElement = if self.now_playing_fetching && lyrics_opt.is_none() {
            div()
                .id("np-lyrics-scroll")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.lyrics_scroll_handle)
                .pt_6()
                .pb_12()
                .pr_4()
                .child(
                    v_flex()
                        .size_full()
                        .justify_center()
                        .items_center()
                        .gap_3()
                        .child(render_spinner(SpinnerSpec {
                            phase_secs: self.anim_secs,
                            color_hex: stage_accent,
                            size_px: 28.0,
                        }))
                        .child(
                            div()
                                .text_size(px(14.0))
                                .text_color(theme.text_secondary())
                                .child("Loading synchronized lyrics…"),
                        ),
                )
                .into_any_element()
        } else if let Some(lyrics) = lyrics_opt
            && !lyrics.lines.is_empty()
        {
            let line_elements = self.render_clean_lyric_lines(lyrics, pos_ms, stage_accent, cx);
            // Trailing spacer lets the final lines of synced songs scroll up to the reading anchor.
            let bottom_spacer = lyrics.synced.then(|| {
                div()
                    .w_full()
                    .h(px((viewport_h * 0.35).clamp(80.0, 260.0)))
                    .flex_shrink_0()
                    .into_any_element()
            });
            v_flex()
                .id("np-lyrics-scroll")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.lyrics_scroll_handle)
                .on_scroll(cx.listener(|this, ev: &ScrollEvent, _, cx| {
                    let dy: f32 = ev.delta.pixel_delta(px(20.0)).y.into();
                    if dy.abs() > 0.01 {
                        this.note_lyrics_manual_scroll(cx);
                    }
                }))
                .pt_6()
                .pb_12()
                .pr_4()
                .gap_5()
                .children(line_elements)
                .children(bottom_spacer)
                .into_any_element()
        } else {
            let empty_state =
                resolve_lyrics_empty_state(self.snapshot.metadata_config.enable_lrclib_lyrics);
            let empty_inner: AnyElement = match empty_state {
                LyricsEmptyState::LrclibOptIn => v_flex()
                    .size_full()
                    .justify_center()
                    .items_start()
                    .gap_3()
                    .px_4()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child("No local lyrics for this track"),
                    )
                    .child(
                        div()
                            .max_w(px(460.0))
                            .text_size(px(13.5))
                            .text_color(theme.text_muted())
                            .child(
                                "Online lyrics lookup via LRCLIB is off by default. Enable it to fetch time-synchronized lyrics automatically (you can turn it off anytime in Settings).",
                            ),
                    )
                    .child(
                        div().pt_1().child(
                            Button::new("np-lyrics-enable-lrclib")
                                .primary()
                                .label("Enable LRCLIB Lyrics")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.enable_metadata_provider_and_refresh(true, false, cx);
                                })),
                        ),
                    )
                    .into_any_element(),
                LyricsEmptyState::NotFound => v_flex()
                    .size_full()
                    .justify_center()
                    .items_start()
                    .gap_3()
                    .px_4()
                    .child(
                        div()
                            .text_size(px(20.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child("No lyrics available for this track"),
                    )
                    .child(
                        div()
                            .max_w(px(460.0))
                            .text_size(px(13.5))
                            .text_color(theme.text_muted())
                            .child(
                                "No lyrics were found in local .lrc sidecar files, embedded tags, or LRCLIB.",
                            ),
                    )
                    .child(
                        div().pt_1().child(
                            Button::new("np-lyrics-retry")
                                .outline()
                                .label("Search LRCLIB Again")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.retry_active_track_lyrics(cx);
                                })),
                        ),
                    )
                    .into_any_element(),
            };
            div()
                .id("np-lyrics-scroll")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.lyrics_scroll_handle)
                .pt_6()
                .pb_12()
                .pr_4()
                .child(empty_inner)
                .into_any_element()
        };

        let lyrics_providers = meta
            .map(|m| m.lyrics_providers.as_slice())
            .unwrap_or(&[]);
        let active_provider_id = self
            .selected_lyrics_provider
            .as_deref()
            .or_else(|| lyrics_opt.map(|l| l.source.as_str()));
        let show_provider_bar = should_show_lyrics_provider_bar(lyrics_providers);

        h_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .px_12()
            .pb_6()
            .pt_1()
            .gap_12()
            .child(self.render_compact_left_deck(
                track,
                palette,
                stage_accent,
                pos_ms,
                dur_ms,
                is_playing,
                viewport_h,
                cx,
            ))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .min_h_0()
                    .gap_2()
                    .children(show_provider_bar.then(|| {
                        let selectable: Vec<_> = lyrics_providers
                            .iter()
                            .filter(|p| p.enabled && (p.has_lyrics || p.kind == "plugin"))
                            .cloned()
                            .collect();
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .pt_2()
                            .px_4()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_muted())
                                    .child("SOURCE"),
                            )
                            .children(selectable.into_iter().map(|prov| {
                                let is_active = active_provider_id == Some(prov.id.as_str());
                                let pid = prov.id.clone();
                                let label = if prov.synced {
                                    format!("{} · Synced", prov.name)
                                } else if !prov.has_lyrics {
                                    format!("{} (no match)", prov.name)
                                } else {
                                    prov.name.clone()
                                };
                                div()
                                    .id(SharedString::from(format!("np-lyrics-prov-{}", prov.id)))
                                    .px_2p5()
                                    .py_1()
                                    .rounded_full()
                                    .cursor_pointer()
                                    .border_1()
                                    .border_color(if is_active {
                                        rgb(stage_accent)
                                    } else {
                                        theme.border()
                                    })
                                    .bg(if is_active {
                                        rgb(stage_accent).opacity(0.22)
                                    } else {
                                        theme.card_bg().opacity(0.60)
                                    })
                                    .text_size(px(11.5))
                                    .font_weight(if is_active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if is_active {
                                        theme.text_primary()
                                    } else {
                                        theme.text_secondary()
                                    })
                                    .child(label)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_lyrics_provider(pid.clone(), cx);
                                    }))
                            }))
                    }))
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .w_full()
                            .min_h_0()
                            .overflow_hidden()
                            .child(lyrics_scroll_area)
                            .when(show_follow_pill, |el| {
                                el.child(
                                    div()
                                        .id("np-lyrics-follow-btn")
                                        .absolute()
                                        .right_4()
                                        .bottom_4()
                                        .px_3()
                                        .py_1p5()
                                        .rounded_full()
                                        .cursor_pointer()
                                        .bg(theme.card_elevated_bg().opacity(0.92))
                                        .border_1()
                                        .border_color(rgb(stage_accent).opacity(0.65))
                                        .hover(move |s| s.bg(rgb(stage_accent).opacity(0.28)))
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text_primary())
                                        .child("Follow lyrics")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.resume_lyrics_auto_scroll(cx);
                                        })),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    /// About tab: compact left deck and artist/album info.
    #[allow(clippy::too_many_arguments)]
    fn render_about_stage(
        &self,
        track: &Track,
        meta: Option<&NowPlayingMetadata>,
        palette: &ArtworkPalette,
        stage_accent: u32,
        pos_ms: u64,
        dur_ms: u64,
        is_playing: bool,
        viewport_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        h_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .px_12()
            .pb_6()
            .pt_1()
            .gap_12()
            .child(self.render_compact_left_deck(
                track,
                palette,
                stage_accent,
                pos_ms,
                dur_ms,
                is_playing,
                viewport_h,
                cx,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .min_h_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .id("np-about-scroll")
                            .size_full()
                            .overflow_y_scroll()
                            .pt_6()
                            .pb_12()
                            .pr_4()
                            .child(self.render_borderless_about_content(
                                track,
                                meta,
                                palette,
                                stage_accent,
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    /// Left deck shared by `Lyrics` and `About` tabs (centered cover art + metadata + seek + transport).
    #[allow(clippy::too_many_arguments)]
    fn render_compact_left_deck(
        &self,
        track: &Track,
        palette: &ArtworkPalette,
        stage_accent: u32,
        pos_ms: u64,
        dur_ms: u64,
        _is_playing: bool,
        viewport_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let art_px = compute_compact_cover_size(viewport_h);
        let (vol_mode, current_vol, is_muted) = self.active_stage_volume_state();
        v_flex()
            .w(px(430.0))
            .flex_shrink_0()
            .h_full()
            .min_h_0()
            .justify_center()
            .gap_5()
            .child(
                div()
                    .w_full()
                    .flex()
                    .justify_center()
                    .child(self.render_borderless_artwork(track, palette, px(art_px))),
            )
            .child(self.render_track_header_block(track, stage_accent, false, cx))
            .child(self.render_shared_seek_bar(
                crate::transport::SeekBarStyle::NowPlayingStage,
                pos_ms,
                dur_ms,
                stage_accent,
                self.gui_theme.accent_secondary_hex(),
                cx,
            ))
            .child(self.render_transport_deck(
                crate::transport::TransportDeckStyle::Hero,
                stage_accent,
                cx,
            ))
            .when(should_show_stage_volume_row(vol_mode), |el| {
                el.child(self.render_stage_volume_row(
                    vol_mode,
                    current_vol,
                    is_muted,
                    stage_accent,
                    cx,
                ))
            })
            .into_any_element()
    }

    /// Borderless rounded album cover with soft drop shadow.
    fn render_borderless_artwork(
        &self,
        track: &Track,
        palette: &ArtworkPalette,
        art_size: Pixels,
    ) -> AnyElement {
        let album_art = self.cached_album_art_map();
        let cached_art = crate::library_views::resolve_track_artwork_id(track, &album_art)
            .and_then(|id| self.artwork_cache.get(id))
            .cloned();

        div()
            .size(art_size)
            .flex_shrink_0()
            .rounded_xl()
            .overflow_hidden()
            .shadow_xl()
            .border_1()
            .border_color(rgb(0xFFFFFF).opacity(0.08))
            .bg(linear_gradient(
                135.0,
                linear_color_stop(rgb(palette.dominant_hex), 0.0),
                linear_color_stop(rgb(palette.surface_hex), 1.0),
            ))
            .flex()
            .items_center()
            .justify_center()
            .child(if let Some(image) = cached_art {
                img(image)
                    .size_full()
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .size_full()
                    .p_8()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        img(crate::branding::icon_image(false))
                            .size_full()
                            .object_fit(ObjectFit::Contain),
                    )
                    .into_any_element()
            })
            .into_any_element()
    }

    /// Clean borderless Track Title, Artist, Album, Format/Signal-Path pill, and Zone icon badge.
    fn render_track_header_block(
        &self,
        track: &Track,
        stage_accent: u32,
        hero_scale: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let zone = self.active_zone();
        let artist_name = track
            .artist_name
            .clone()
            .unwrap_or_else(|| "Unknown Artist".to_string());
        let album_title = track
            .album_title
            .clone()
            .unwrap_or_else(|| "Unknown Album".to_string());
        let artist_id = track.artist_id.clone();
        let album_id = track.album_id.clone();

        // Technical spec label matching "24 bit / 48 kHz  FLAC"
        let khz = track.sample_rate as f32 / 1000.0;
        let khz_str = if (khz - khz.round()).abs() < 0.05 {
            format!("{:.0} kHz", khz.round())
        } else {
            format!("{khz:.1} kHz")
        };
        let depth_str = if track.bit_depth > 0 {
            format!("{} bit / {khz_str}", track.bit_depth)
        } else {
            khz_str.clone()
        };
        let codec_short = format!("{:?}", track.codec).to_uppercase();

        let (pb_status, _) = self.active_playback_status();
        let (verdict_glyph, verdict_col) = match pb_status {
            PlaybackStatusKind::BitPerfect { .. } => ("★", stage_accent),
            PlaybackStatusKind::Downsampling { .. } | PlaybackStatusKind::Enhanced { .. } => {
                ("◆", 0xF59E0B)
            }
            PlaybackStatusKind::Blocked => ("✕", 0xEF4444),
            PlaybackStatusKind::NonBitPerfect | PlaybackStatusKind::Idle => ("○", 0x94A3B8),
        };

        let zone_name = zone
            .map(|z| truncate(&z.name, 22))
            .unwrap_or_else(|| "Output".to_string());

        let theme = &self.gui_theme;
        let text_primary_hex = theme.hex(&theme.colors.text_primary, 0xFFFFFF);
        let text_secondary_hex = theme.hex(&theme.colors.text_secondary, 0xE2E8F0);
        let text_muted_hex = theme.hex(&theme.colors.text_muted, 0x94A3B8);
        let elevated_hex = theme.hex(&theme.colors.card_elevated_background, 0x1E293B);

        let title_px = if hero_scale { 32.0 } else { 27.0 };
        let artist_px = if hero_scale { 17.5 } else { 15.5 };
        let album_px = if hero_scale { 14.5 } else { 13.5 };

        v_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            // Title
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_size(px(title_px))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(text_primary_hex))
                    .line_height(relative(1.15))
                    .child(truncate(&track.title, 44)),
            )
            // Artist + Album
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_0p5()
                    .child({
                        let base = div()
                            .id("np-artist-link")
                            .text_size(px(artist_px))
                            .font_weight(FontWeight::NORMAL)
                            .text_color(rgb(text_secondary_hex))
                            .child(truncate(&artist_name, 38));
                        if let Some(aid) = artist_id {
                            base.cursor_pointer()
                                .hover(move |s| s.text_color(rgb(text_primary_hex)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_artist(aid.clone(), cx);
                                }))
                                .into_any_element()
                        } else {
                            base.into_any_element()
                        }
                    })
                    .child({
                        let base = div()
                            .id("np-album-link")
                            .text_size(px(album_px))
                            .text_color(rgb(text_muted_hex))
                            .child(truncate(&album_title, 42));
                        if let Some(alid) = album_id {
                            base.cursor_pointer()
                                .hover(move |s| s.text_color(rgb(text_secondary_hex)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_album(alid.clone(), cx);
                                }))
                                .into_any_element()
                        } else {
                            base.into_any_element()
                        }
                    }),
            )
            // Format & Signal Path pill row
            .child(
                h_flex()
                    .mt_1()
                    .items_center()
                    .gap_2p5()
                    .child(
                        h_flex()
                            .id("np-signal-path-pill")
                            .px_3()
                            .py_1()
                            .gap_2()
                            .rounded_full()
                            .cursor_pointer()
                            .bg(if self.show_signal_path {
                                rgb(stage_accent).opacity(0.18)
                            } else {
                                rgb(elevated_hex).opacity(0.75)
                            })
                            .border_1()
                            .border_color(if self.show_signal_path {
                                rgb(stage_accent).opacity(0.55)
                            } else {
                                theme.border()
                            })
                            .hover(move |s| s.border_color(rgb(stage_accent).opacity(0.55)))
                            .items_center()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_signal_path = !this.show_signal_path;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(text_secondary_hex))
                                    .child(depth_str),
                            )
                            .child(
                                div()
                                    .font_family(theme.mono_font())
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(text_muted_hex))
                                    .child(codec_short),
                            )
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(rgb(verdict_col))
                                    .child(verdict_glyph),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(text_muted_hex))
                            .child(zone_name),
                    ),
            )
            .into_any_element()
    }

    fn active_stage_volume_state(&self) -> (ZoneVolumeControlMode, Option<u8>, bool) {
        let zone = self.active_zone();
        let vol_mode = zone
            .map(|z| self.zone_volume_control_mode(z))
            .unwrap_or(ZoneVolumeControlMode::Fixed);
        let current_vol = self
            .volume_slider_dragging
            .or_else(|| zone.and_then(|z| z.state.hardware_volume));
        let is_muted = zone.is_some_and(|z| z.state.muted);
        (vol_mode, current_vol, is_muted)
    }

    /// Interactive volume control bar shown on Now Playing when volume control is active.
    fn render_stage_volume_row(
        &self,
        vol_mode: ZoneVolumeControlMode,
        volume: Option<u8>,
        muted: bool,
        stage_accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let text_secondary_hex = theme.hex(&theme.colors.text_secondary, 0xCBD5E1);
        let text_muted_hex = theme.hex(&theme.colors.text_muted, 0x94A3B8);
        let hover_tint = if is_light { 0x000000 } else { 0xFFFFFF };

        let frac = if muted {
            0.0
        } else {
            volume
                .map(|v| (v as f32 / 100.0).clamp(0.0, 1.0))
                .unwrap_or(0.0)
        };
        let bounds_slot: Arc<Mutex<Option<(f32, f32)>>> = Arc::new(Mutex::new(None));
        let bounds_for_paint = Arc::clone(&bounds_slot);
        let bounds_for_click = Arc::clone(&bounds_slot);
        let speaker_color = if muted {
            theme.warning_hex()
        } else {
            text_secondary_hex
        };
        let mode_tag = match vol_mode {
            ZoneVolumeControlMode::HardwareDevice => "HW",
            ZoneVolumeControlMode::SoftwarePlugin => "SW",
            ZoneVolumeControlMode::Fixed => "",
        };
        let readout = format_stage_volume_readout(volume, muted);
        let icon_level = volume.unwrap_or(50);

        h_flex()
            .w_full()
            .pt_1()
            .items_center()
            .gap_3()
            .child(
                div()
                    .id("np-vol-mute")
                    .size(px(28.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(hover_tint).opacity(0.08)))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_active_zone_mute(cx);
                    }))
                    .child(render_volume_speaker_icon(speaker_color, muted, icon_level)),
            )
            .child(
                div()
                    .id("np-vol-minus")
                    .size(px(26.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(hover_tint).opacity(0.08)))
                    .text_size(px(16.0))
                    .text_color(rgb(text_secondary_hex))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.nudge_active_zone_volume(-5, cx);
                    }))
                    .child("−"),
            )
            .child(
                div()
                    .id("np-vol-bar")
                    .flex_1()
                    .h(px(22.0))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            if let Ok(guard) = bounds_for_click.lock()
                                && let Some((ox, w)) = *guard
                                && w > 1.0
                            {
                                let click_x: f32 = ev.position.x.into();
                                let f = ((click_x - ox) / w).clamp(0.0, 1.0);
                                let next_vol = (f * 100.0).round() as u8;
                                this.set_active_zone_volume(next_vol, cx);
                            }
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                let ox: f32 = bounds.origin.x.into();
                                let w: f32 = bounds.size.width.into();
                                if let Ok(mut guard) = bounds_for_paint.lock() {
                                    *guard = Some((ox, w));
                                }
                            },
                            move |bounds, _, window, _cx| {
                                crate::transport::paint_sleek_slider_bar(
                                    window,
                                    bounds,
                                    frac,
                                    stage_accent,
                                    is_light,
                                    false,
                                );
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .id("np-vol-plus")
                    .size(px(26.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| s.bg(rgb(hover_tint).opacity(0.08)))
                    .text_size(px(16.0))
                    .text_color(rgb(text_secondary_hex))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.nudge_active_zone_volume(5, cx);
                    }))
                    .child("+"),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        div()
                            .w(px(38.0))
                            .text_right()
                            .font_family(theme.mono_font())
                            .text_size(px(12.0))
                            .text_color(rgb(speaker_color))
                            .child(readout),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font())
                            .text_size(px(10.0))
                            .text_color(rgb(if vol_mode == crate::app::ZoneVolumeControlMode::SoftwarePlugin {
                                theme.warning_hex()
                            } else {
                                text_muted_hex
                            }))
                            .child(mode_tag),
                    ),
            )
            .into_any_element()
    }

    /// Clean, borderless full-song lyric line items mounted directly inside `np-lyrics-scroll`
    /// so `ScrollHandle::bounds_for_item(idx)` tracks each line 1-to-1.
    fn render_clean_lyric_lines(
        &self,
        lyrics: &TrackLyrics,
        pos_ms: u64,
        stage_accent: u32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = &self.gui_theme;
        let lyrics_font = theme.lyrics_font();
        let base_sz = theme.typography.lyrics_font_size.clamp(16.0, 34.0).max(20.0);
        let active_sz = (base_sz * 1.12).min(40.0);
        let is_italic = theme.typography.lyrics_italic;
        let active_col = rgb(theme.hex(&theme.colors.lyrics_active, 0xFFFFFF));
        let upcoming_col = rgb(theme.hex(&theme.colors.lyrics_upcoming, 0xCBD5E1));
        let past_col = rgb(theme.hex(&theme.colors.lyrics_past, 0x94A3B8));

        let active_idx = lyrics.active_line_index(pos_ms);

        lyrics
            .lines
            .iter()
            .enumerate()
            .map(|(idx, line)| {
                let is_active = active_idx == Some(idx);
                let is_past = active_idx.is_some_and(|a| idx < a);
                let trimmed = line.text.trim();
                let is_blank = trimmed.is_empty();
                let seek_target = line.time_ms;

                if is_blank {
                    return div().w_full().h(px(16.0)).flex_shrink_0().into_any_element();
                }

                let mut text_el = div()
                    .font_family(lyrics_font.clone())
                    .text_size(px(if is_active { active_sz } else { base_sz }))
                    .font_weight(if is_active {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    })
                    .line_height(relative(1.38))
                    .text_color(if is_active {
                        active_col
                    } else if is_past {
                        past_col.opacity(0.42)
                    } else {
                        upcoming_col.opacity(0.68)
                    });
                if is_italic {
                    text_el = text_el.italic();
                }

                let row = h_flex()
                    .id(SharedString::from(format!("np-lyric-line-{idx}")))
                    .w_full()
                    .flex_shrink_0()
                    .items_baseline()
                    .justify_between()
                    .gap_4()
                    .py_0p5()
                    .rounded_md()
                    .child(div().flex_1().min_w_0().child(text_el.child(trimmed.to_string())));

                if let Some(ms) = seek_target {
                    row.cursor_pointer()
                        .hover(move |s| {
                            s.text_color(if is_active {
                                rgb(0xFFFFFF)
                            } else {
                                rgb(blend_hex(stage_accent, 0xFFFFFF, 0.55))
                            })
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.seek_active_zone(ms, cx);
                        }))
                        .into_any_element()
                } else {
                    row.into_any_element()
                }
            })
            .collect()
    }

    /// Clean borderless editorial dossier for the `About` tab (scrollable with invisible scrollbar).
    fn render_borderless_about_content(
        &self,
        track: &Track,
        meta: Option<&NowPlayingMetadata>,
        palette: &ArtworkPalette,
        stage_accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let artist_name = track
            .artist_name
            .clone()
            .unwrap_or_else(|| "Unknown Artist".to_string());
        let album_title = track
            .album_title
            .clone()
            .unwrap_or_else(|| "Unknown Album".to_string());

        let artist_bio = meta.and_then(|m| m.artist_bio.clone());
        let album_notes = meta.and_then(|m| m.album_notes.clone());
        let similar_artists = meta
            .map(|m| m.similar_artists.clone())
            .unwrap_or_default();
        let album_tracks = meta.map(|m| m.album_tracks.clone()).unwrap_or_default();
        let other_albums = meta
            .map(|m| m.other_albums_by_artist.clone())
            .unwrap_or_default();

        let release_date = meta
            .and_then(|m| m.release_date.clone())
            .or_else(|| track.year.map(|y| y.to_string()))
            .unwrap_or_else(|| "—".to_string());
        let record_label = meta
            .and_then(|m| m.record_label.clone())
            .unwrap_or_else(|| "—".to_string());
        let catalog_no = meta
            .and_then(|m| m.catalog_number.clone())
            .unwrap_or_else(|| "—".to_string());
        let genre = track.genre.clone().unwrap_or_else(|| "—".to_string());
        let composer = track.composer.clone().unwrap_or_else(|| "—".to_string());
        let file_mb = track.file_size_bytes as f64 / (1024.0 * 1024.0);

        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let text_primary_hex = theme.hex(&theme.colors.text_primary, 0xFFFFFF);
        let text_secondary_hex = theme.hex(&theme.colors.text_secondary, 0xCBD5E1);
        let text_muted_hex = theme.hex(&theme.colors.text_muted, 0x94A3B8);
        let card_bg_hex = theme.hex(&theme.colors.card_background, 0x181B24);
        let hover_tint = if is_light { 0x000000 } else { 0xFFFFFF };
        let _ = palette.dominant_hex;

        let credit_cell = |label: &'static str, value: String| {
            v_flex()
                .min_w(px(136.0))
                .gap_0p5()
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(text_muted_hex))
                        .child(label),
                )
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(text_primary_hex))
                        .child(truncate(&value, 28)),
                )
        };

        let musicbrainz_enabled = self.snapshot.metadata_config.enable_musicbrainz;
        let mb_prompt = resolve_about_musicbrainz_prompt(musicbrainz_enabled, artist_bio.is_some());
        let about_loading = self.now_playing_fetching && artist_bio.is_none();

        v_flex()
            .w_full()
            .gap_7()
            // About the Artist / Band
            .child(
                v_flex()
                    .gap_2p5()
                    .child(
                        div()
                            .text_size(px(22.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(text_primary_hex))
                            .child(format!("About {artist_name}")),
                    )
                    .child(
                        div()
                            .text_size(px(15.0))
                            .line_height(relative(1.6))
                            .text_color(rgb(text_secondary_hex))
                            .child(artist_bio.unwrap_or_else(|| {
                                if musicbrainz_enabled {
                                    format!(
                                        "{artist_name} — featured on \"{album_title}\". No MusicBrainz biography is cached for this artist yet."
                                    )
                                } else {
                                    format!("{artist_name} — featured on \"{album_title}\".")
                                }
                            })),
                    )
                    .children(about_loading.then(|| {
                        h_flex()
                            .items_center()
                            .gap_2p5()
                            .pt_1()
                            .child(render_spinner(SpinnerSpec {
                                phase_secs: self.anim_secs,
                                color_hex: stage_accent,
                                size_px: 16.0,
                            }))
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(rgb(text_muted_hex))
                                    .child("Fetching artist and release details from MusicBrainz…"),
                            )
                    }))
                    .children((!about_loading && mb_prompt == AboutMusicBrainzPrompt::OptIn).then(
                        || {
                            h_flex()
                                .w_full()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .mt_1()
                                .p_3p5()
                                .rounded_lg()
                                .bg(rgb(card_bg_hex).opacity(0.75))
                                .border_1()
                                .border_color(theme.border())
                                .child(
                                    v_flex()
                                        .flex_1()
                                        .min_w(px(220.0))
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_size(px(13.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(text_primary_hex))
                                                .child("MusicBrainz enrichment is off"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(rgb(text_muted_hex))
                                                .child(
                                                    "Enable MusicBrainz to load artist biographies, liner notes, labels, and release credits (can be turned off anytime in Settings).",
                                                ),
                                        ),
                                )
                                .child(
                                    Button::new("np-about-enable-musicbrainz")
                                        .primary()
                                        .small()
                                        .label("Enable MusicBrainz")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.enable_metadata_provider_and_refresh(
                                                false, true, cx,
                                            );
                                        })),
                                )
                        },
                    ))
                    .children(
                        (!about_loading && mb_prompt == AboutMusicBrainzPrompt::FetchRetry).then(
                            || {
                                div().pt_1().child(
                                    Button::new("np-about-fetch-musicbrainz")
                                        .outline()
                                        .small()
                                        .label("Fetch from MusicBrainz")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.retry_active_track_lyrics(cx);
                                        })),
                                )
                            },
                        ),
                    )
                    .children((!similar_artists.is_empty()).then(|| {
                        h_flex().flex_wrap().gap_2().pt_1().children(
                            similar_artists.into_iter().map(|sim| {
                                div()
                                    .px_3()
                                    .py_1()
                                    .rounded_full()
                                    .bg(rgb(card_bg_hex).opacity(0.75))
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_size(px(12.0))
                                    .text_color(rgb(text_secondary_hex))
                                    .child(sim)
                            }),
                        )
                    })),
            )
            // Album Liner Notes
            .children(album_notes.map(|notes| {
                v_flex()
                    .gap_2()
                    .pl_4()
                    .border_l_2()
                    .border_color(rgb(stage_accent).opacity(0.60))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(stage_accent))
                            .child(format!("LINER NOTES · {}", album_title.to_uppercase())),
                    )
                    .child(
                        div()
                            .text_size(px(14.5))
                            .line_height(relative(1.58))
                            .text_color(rgb(text_secondary_hex))
                            .child(notes),
                    )
            }))
            // Plugin-Supplied Artist & Release Image Gallery
            .children(
                meta.filter(|m| !m.artist_gallery.is_empty())
                    .map(|m| {
                        let gallery = m.artist_gallery.clone();
                        let selected = self
                            .selected_gallery_media_id
                            .as_deref()
                            .and_then(|sel| gallery.iter().find(|g| g.media_id == sel))
                            .cloned();
                        v_flex()
                            .w_full()
                            .gap_3()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.border())
                            .child(
                                h_flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(text_muted_hex))
                                            .child(format!("GALLERY · {} PHOTOS", gallery.len())),
                                    ),
                            )
                            .children(selected.map(|feat| {
                                let feat_img = self.plugin_media_image(&feat.media_id);
                                let mut credit_parts = vec![feat.provider_name.clone()];
                                if let Some(ref attr) = feat.attribution {
                                    credit_parts.push(attr.clone());
                                }
                                if let Some(ref lic) = feat.license {
                                    credit_parts.push(lic.clone());
                                }
                                v_flex()
                                    .w_full()
                                    .max_w(px(620.0))
                                    .gap_2()
                                    .p_3()
                                    .rounded_lg()
                                    .bg(rgb(card_bg_hex).opacity(0.82))
                                    .border_1()
                                    .border_color(theme.border())
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(280.0))
                                            .rounded_md()
                                            .overflow_hidden()
                                            .bg(rgb(0x0B0C10).opacity(0.55))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(if let Some(im) = feat_img {
                                                img(im)
                                                    .size_full()
                                                    .object_fit(ObjectFit::Contain)
                                                    .into_any_element()
                                            } else {
                                                div()
                                                    .text_size(px(12.5))
                                                    .text_color(rgb(text_muted_hex))
                                                    .child("Loading photo…")
                                                    .into_any_element()
                                            }),
                                    )
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .items_start()
                                            .justify_between()
                                            .gap_3()
                                            .child(
                                                v_flex()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .gap_0p5()
                                                    .children(feat.caption.map(|cap| {
                                                        div()
                                                            .text_size(px(13.0))
                                                            .text_color(rgb(text_primary_hex))
                                                            .child(cap)
                                                    }))
                                                    .child(
                                                        div()
                                                            .text_size(px(11.5))
                                                            .text_color(rgb(text_muted_hex))
                                                            .child(credit_parts.join(" · ")),
                                                    ),
                                            )
                                            .child(
                                                Button::new("np-gallery-close")
                                                    .outline()
                                                    .small()
                                                    .label("Close")
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.selected_gallery_media_id = None;
                                                        cx.notify();
                                                    })),
                                            ),
                                    )
                            }))
                            .child(
                                h_flex().w_full().flex_wrap().gap_3().children(
                                    gallery.into_iter().enumerate().map(|(idx, item)| {
                                        let is_selected = self
                                            .selected_gallery_media_id
                                            .as_deref()
                                            == Some(item.media_id.as_str());
                                        let thumb = self.plugin_media_image(&item.media_id);
                                        let mid = item.media_id.clone();
                                        let caption_line = item
                                            .caption
                                            .clone()
                                            .unwrap_or_else(|| item.provider_name.clone());
                                        v_flex()
                                            .id(SharedString::from(format!(
                                                "np-gallery-thumb-{idx}"
                                            )))
                                            .w(px(136.0))
                                            .gap_1p5()
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.selected_gallery_media_id =
                                                    toggle_gallery_selection(
                                                        this.selected_gallery_media_id.as_deref(),
                                                        &mid,
                                                    );
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .w(px(136.0))
                                                    .h(px(96.0))
                                                    .rounded_md()
                                                    .overflow_hidden()
                                                    .bg(rgb(card_bg_hex).opacity(0.80))
                                                    .border_1()
                                                    .border_color(if is_selected {
                                                        rgb(stage_accent)
                                                    } else {
                                                        theme.border()
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(if let Some(im) = thumb {
                                                        img(im)
                                                            .size_full()
                                                            .object_fit(ObjectFit::Cover)
                                                            .into_any_element()
                                                    } else {
                                                        div()
                                                            .text_size(px(11.0))
                                                            .text_color(rgb(text_muted_hex))
                                                            .child("Photo")
                                                            .into_any_element()
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(text_muted_hex))
                                                    .child(truncate(&caption_line, 24)),
                                            )
                                    }),
                                ),
                            )
                    }),
            )
            // Plugin-Supplied Editorial Sections (e.g. Wikipedia biography, history, notes)
            .children(
                meta.map(|m| m.editorial_sections.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .map(|section| {
                        let source_badge = match section.attribution {
                            Some(ref attr) if !attr.eq_ignore_ascii_case(&section.provider_name) => {
                                format!("{} · {}", section.provider_name, attr)
                            }
                            _ => section.provider_name.clone(),
                        };
                        v_flex()
                            .w_full()
                            .gap_2()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.border())
                            .child(
                                h_flex()
                                    .w_full()
                                    .flex_wrap()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(text_primary_hex))
                                            .child(section.title),
                                    )
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(rgb(card_bg_hex).opacity(0.75))
                                            .border_1()
                                            .border_color(theme.border())
                                            .text_size(px(11.0))
                                            .text_color(rgb(text_muted_hex))
                                            .child(source_badge),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(14.5))
                                    .line_height(relative(1.6))
                                    .text_color(rgb(text_secondary_hex))
                                    .child(section.body),
                            )
                    }),
            )
            // Release & Audio Technical Details
            .child(
                v_flex()
                    .gap_3()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(text_muted_hex))
                            .child("RELEASE & AUDIO DETAILS"),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_x_6()
                            .gap_y_3()
                            .child(credit_cell("Release Date", release_date))
                            .child(credit_cell("Genre", genre))
                            .child(credit_cell("Record Label", record_label))
                            .child(credit_cell("Catalog #", catalog_no))
                            .child(credit_cell("Composer", composer))
                            .child(credit_cell(
                                "File & Format",
                                format!(
                                    "{} · {:.1} MB · {} ch",
                                    track.format_badge(),
                                    file_mb,
                                    track.channels
                                ),
                            )),
                    ),
            )
            // Album Tracklist
            .children((!album_tracks.is_empty()).then(|| {
                let current_track_id = track.id.clone();
                v_flex()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(text_muted_hex))
                            .child(format!("TRACKLIST · {} TRACKS", album_tracks.len())),
                    )
                    .children(album_tracks.into_iter().enumerate().map(|(i, t)| {
                        let is_cur = t.id == current_track_id;
                        let tid = t.id.clone();
                        let num = t
                            .track_number
                            .map(|n| format!("{n:02}"))
                            .unwrap_or_else(|| format!("{:02}", i + 1));

                        h_flex()
                            .id(SharedString::from(format!("np-about-tr-{}", t.id)))
                            .w_full()
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .justify_between()
                            .items_center()
                            .cursor_pointer()
                            .bg(if is_cur {
                                rgb(stage_accent).opacity(0.16)
                            } else {
                                rgb(0x000000).opacity(0.0)
                            })
                            .hover(move |s| {
                                s.bg(if is_cur {
                                    rgb(stage_accent).opacity(0.22)
                                } else {
                                    rgb(hover_tint).opacity(0.06)
                                })
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.play_track_now(tid.clone(), cx);
                            }))
                            .child(
                                h_flex()
                                    .gap_3()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(22.0))
                                            .font_family(theme.mono_font())
                                            .text_size(px(12.0))
                                            .text_color(if is_cur {
                                                rgb(stage_accent)
                                            } else {
                                                rgb(text_muted_hex)
                                            })
                                            .child(if is_cur { "▶".to_string() } else { num }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(14.0))
                                            .font_weight(if is_cur {
                                                FontWeight::SEMIBOLD
                                            } else {
                                                FontWeight::NORMAL
                                            })
                                            .text_color(if is_cur {
                                                rgb(text_primary_hex)
                                            } else {
                                                rgb(text_secondary_hex)
                                            })
                                            .child(truncate(&t.title, 44)),
                                    ),
                            )
                            .child(
                                div()
                                    .font_family(theme.mono_font())
                                    .text_size(px(12.0))
                                    .text_color(rgb(text_muted_hex))
                                    .child(t.format_duration()),
                            )
                    }))
            }))
            // More Albums by this Artist
            .children((!other_albums.is_empty()).then(|| {
                v_flex()
                    .gap_2p5()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(text_muted_hex))
                            .child(format!("MORE BY {}", artist_name.to_uppercase())),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_3()
                            .children(other_albums.into_iter().take(6).map(|al| {
                                let aid = al.id.clone();
                                h_flex()
                                    .id(SharedString::from(format!("np-about-al-{}", al.id)))
                                    .gap_3()
                                    .p_2()
                                    .w(px(216.0))
                                    .rounded_lg()
                                    .bg(rgb(card_bg_hex).opacity(0.65))
                                    .border_1()
                                    .border_color(theme.border())
                                    .hover(move |s| s.bg(rgb(hover_tint).opacity(0.08)))
                                    .items_center()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_album(aid.clone(), cx);
                                    }))
                                    .child(
                                        div()
                                            .size(px(44.0))
                                            .flex_shrink_0()
                                            .rounded_md()
                                            .overflow_hidden()
                                            .child(self.render_cover_art_box(
                                                al.artwork_id.as_deref(),
                                                &al.title,
                                                palette.accent_hex,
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
                                                    .text_size(px(13.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(text_primary_hex))
                                                    .child(truncate(&al.title, 18)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.5))
                                                    .text_color(rgb(text_muted_hex))
                                                    .child(
                                                        al.release_date
                                                            .clone()
                                                            .unwrap_or_else(|| al.format_badge()),
                                                    ),
                                            ),
                                    )
                            })),
                    )
            }))
            .into_any_element()
    }

    /// Locked-viewport empty stage when nothing is playing yet.
    fn render_np_empty_stage(
        &self,
        palette: &ArtworkPalette,
        _stage_accent: u32,
        display_meters: &AudioMeterSnapshot,
        viewport_h: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let layout = compute_cover_layout(viewport_h, self.vu_style != VuStyle::Off);

        v_flex()
            .w_full()
            .flex_1()
            .min_h_0()
            .px_12()
            .pb_8()
            .items_center()
            .justify_center()
            .gap_6()
            .child(
                img(crate::branding::icon_image(is_light))
                    .size(px(148.0))
                    .object_fit(ObjectFit::Contain),
            )
            .child(
                v_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(26.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text_primary())
                            .child("Nothing Playing"),
                    )
                    .child(
                        div()
                            .max_w(px(460.0))
                            .text_size(px(14.0))
                            .text_color(theme.text_secondary())
                            .child("Select an album or track to start playing."),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Button::new("np-empty-albums")
                            .primary()
                            .label("Browse Albums")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = NavPage::Albums;
                                this.preload_active_page_artwork(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("np-empty-devices")
                            .outline()
                            .label("Select Output Device")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = NavPage::Settings;
                                this.settings_tab = SettingsTab::DevicesZones;
                                cx.notify();
                            })),
                    ),
            )
            .children(layout.show_visualizer.then(|| {
                div()
                    .w_full()
                    .max_w(px(960.0))
                    .mt_2()
                    .child(render_immersive_visualizer(
                        self.vu_style,
                        display_meters,
                        palette,
                        &self.gui_theme,
                        false,
                        layout.visualizer_height_px,
                        self.anim_secs,
                        None,
                    ))
            }))
            .into_any_element()
    }
}

/// Responsive layout metrics for the non-scrolling Cover stage.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CoverStageLayout {
    art_size_px: f32,
    show_visualizer: bool,
    visualizer_height_px: f32,
}

/// Compute hero artwork and visualizer dimensions so the Cover stage fits inside
/// the viewport without clipping or requiring an outer scrollbar.
fn compute_cover_layout(viewport_h: f32, visualizer_enabled: bool) -> CoverStageLayout {
    // Viewport below 560px cannot comfortably fit hero cover + transport + big visualizer
    // simultaneously without crowding, so automatically hide the visualizer until space allows.
    let show_visualizer = visualizer_enabled && viewport_h >= 560.0;
    if show_visualizer {
        let usable = (viewport_h - 116.0).max(400.0);
        let art_size_px = (usable * 0.48).clamp(240.0, 340.0);
        let visualizer_height_px = (usable - art_size_px - 32.0).clamp(140.0, 215.0);
        CoverStageLayout {
            art_size_px,
            show_visualizer: true,
            visualizer_height_px,
        }
    } else {
        let usable = (viewport_h - 96.0).max(260.0);
        let art_size_px = (usable * 0.66).clamp(220.0, 416.0);
        CoverStageLayout {
            art_size_px,
            show_visualizer: false,
            visualizer_height_px: 0.0,
        }
    }
}

/// Compute compact left-column cover art size for the Lyrics and About split stages so the
/// left deck never clips vertically on short viewports.
fn compute_compact_cover_size(viewport_h: f32) -> f32 {
    (viewport_h * 0.28).clamp(152.0, 240.0)
}

/// Show Now Playing volume controls only when device volume or a software volume plugin is active.
fn should_show_stage_volume_row(vol_mode: ZoneVolumeControlMode) -> bool {
    vol_mode != ZoneVolumeControlMode::Fixed
}

/// Format the Now Playing volume readout, matching the bottom transport bar.
fn format_stage_volume_readout(volume: Option<u8>, muted: bool) -> String {
    if muted {
        "MUTE".to_string()
    } else if let Some(v) = volume {
        format!("{v}%")
    } else {
        "--".to_string()
    }
}

/// Vector Speaker / Volume icon with mute slash and volume-level waves.
pub(crate) fn render_volume_speaker_icon(color_hex: u32, muted: bool, volume: u8) -> AnyElement {
    div()
        .size(px(18.0))
        .flex_shrink_0()
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) =
                        crate::visualizers::finite_canvas_bounds(bounds, 1.0, 1.0)
                    else {
                        return;
                    };

                    let mut cone = PathBuilder::stroke(px(1.6));
                    cone.move_to(point(px(ox + w * 0.14), px(oy + h * 0.38)));
                    cone.line_to(point(px(ox + w * 0.34), px(oy + h * 0.38)));
                    cone.line_to(point(px(ox + w * 0.56), px(oy + h * 0.18)));
                    cone.line_to(point(px(ox + w * 0.56), px(oy + h * 0.82)));
                    cone.line_to(point(px(ox + w * 0.34), px(oy + h * 0.62)));
                    cone.line_to(point(px(ox + w * 0.14), px(oy + h * 0.62)));
                    cone.line_to(point(px(ox + w * 0.14), px(oy + h * 0.38)));
                    if let Ok(p) = cone.build() {
                        window.paint_path(p, rgb(color_hex));
                    }

                    if muted || volume == 0 {
                        let mut slash1 = PathBuilder::stroke(px(1.6));
                        slash1.move_to(point(px(ox + w * 0.68), px(oy + h * 0.34)));
                        slash1.line_to(point(px(ox + w * 0.92), px(oy + h * 0.66)));
                        if let Ok(p) = slash1.build() {
                            window.paint_path(p, rgb(color_hex));
                        }
                        let mut slash2 = PathBuilder::stroke(px(1.6));
                        slash2.move_to(point(px(ox + w * 0.92), px(oy + h * 0.34)));
                        slash2.line_to(point(px(ox + w * 0.68), px(oy + h * 0.66)));
                        if let Ok(p) = slash2.build() {
                            window.paint_path(p, rgb(color_hex));
                        }
                    } else {
                        let mut wave1 = PathBuilder::stroke(px(1.5));
                        wave1.move_to(point(px(ox + w * 0.70), px(oy + h * 0.36)));
                        wave1.line_to(point(px(ox + w * 0.74), px(oy + h * 0.50)));
                        wave1.line_to(point(px(ox + w * 0.70), px(oy + h * 0.64)));
                        if let Ok(p) = wave1.build() {
                            window.paint_path(p, rgb(color_hex));
                        }

                        if volume > 45 {
                            let mut wave2 = PathBuilder::stroke(px(1.5));
                            wave2.move_to(point(px(ox + w * 0.83), px(oy + h * 0.24)));
                            wave2.line_to(point(px(ox + w * 0.90), px(oy + h * 0.50)));
                            wave2.line_to(point(px(ox + w * 0.83), px(oy + h * 0.76)));
                            if let Ok(p) = wave2.build() {
                                window.paint_path(p, rgb(color_hex).opacity(0.8));
                            }
                        }
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LyricsEmptyState {
    LrclibOptIn,
    NotFound,
}

fn resolve_lyrics_empty_state(lrclib_enabled: bool) -> LyricsEmptyState {
    if lrclib_enabled {
        LyricsEmptyState::NotFound
    } else {
        LyricsEmptyState::LrclibOptIn
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AboutMusicBrainzPrompt {
    OptIn,
    FetchRetry,
    None,
}

fn resolve_about_musicbrainz_prompt(
    musicbrainz_enabled: bool,
    has_artist_bio: bool,
) -> AboutMusicBrainzPrompt {
    if !musicbrainz_enabled {
        AboutMusicBrainzPrompt::OptIn
    } else if !has_artist_bio {
        AboutMusicBrainzPrompt::FetchRetry
    } else {
        AboutMusicBrainzPrompt::None
    }
}

fn should_show_lyrics_provider_bar(providers: &[LyricsProviderInfo]) -> bool {
    let selectable_count = providers
        .iter()
        .filter(|p| p.enabled && (p.has_lyrics || p.kind == "plugin"))
        .count();
    let has_plugin = providers.iter().any(|p| p.enabled && p.kind == "plugin");
    selectable_count > 1 || (has_plugin && selectable_count >= 1)
}

fn toggle_gallery_selection(current: Option<&str>, clicked_media_id: &str) -> Option<String> {
    if current == Some(clicked_media_id) {
        None
    } else {
        Some(clicked_media_id.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AboutMusicBrainzPrompt, LyricsEmptyState, compute_compact_cover_size, compute_cover_layout,
        format_stage_volume_readout, resolve_about_musicbrainz_prompt, resolve_lyrics_empty_state,
        resolve_stage_colors, should_show_lyrics_provider_bar, should_show_stage_volume_row,
        theme_derived_palette, toggle_gallery_selection,
    };
    use crate::app::{ZoneVolumeControlMode, resolve_zone_volume_control_mode};
    use crate::theme::ResonanceGuiTheme;
    use resonance_core::{ArtworkPalette, LyricsProviderInfo};

    #[test]
    fn lyrics_provider_bar_appears_when_multiple_providers_or_plugin_installed() {
        let lrclib_only_off = vec![LyricsProviderInfo {
            id: "lrclib".into(),
            name: "LRCLIB".into(),
            kind: "builtin".into(),
            enabled: false,
            has_lyrics: false,
            synced: false,
        }];
        assert!(!should_show_lyrics_provider_bar(&lrclib_only_off));

        let local_and_lrclib = vec![
            LyricsProviderInfo {
                id: "embedded-tag".into(),
                name: "Embedded Tag".into(),
                kind: "local".into(),
                enabled: true,
                has_lyrics: true,
                synced: false,
            },
            LyricsProviderInfo {
                id: "lrclib".into(),
                name: "LRCLIB".into(),
                kind: "builtin".into(),
                enabled: true,
                has_lyrics: true,
                synced: true,
            },
        ];
        assert!(should_show_lyrics_provider_bar(&local_and_lrclib));

        let plugin_only = vec![LyricsProviderInfo {
            id: "org.example.genius".into(),
            name: "Genius".into(),
            kind: "plugin".into(),
            enabled: true,
            has_lyrics: true,
            synced: false,
        }];
        assert!(should_show_lyrics_provider_bar(&plugin_only));
    }

    #[test]
    fn gallery_selection_toggles_open_switches_and_collapses() {
        assert_eq!(
            toggle_gallery_selection(None, "abc123"),
            Some("abc123".into())
        );
        assert_eq!(
            toggle_gallery_selection(Some("abc123"), "def456"),
            Some("def456".into())
        );
        assert_eq!(toggle_gallery_selection(Some("abc123"), "abc123"), None);
    }

    #[test]
    fn lyrics_empty_state_offers_opt_in_when_lrclib_disabled() {
        assert_eq!(
            resolve_lyrics_empty_state(false),
            LyricsEmptyState::LrclibOptIn
        );
        assert_eq!(
            resolve_lyrics_empty_state(true),
            LyricsEmptyState::NotFound
        );
    }

    #[test]
    fn about_screen_prompt_offers_musicbrainz_opt_in_when_disabled() {
        assert_eq!(
            resolve_about_musicbrainz_prompt(false, false),
            AboutMusicBrainzPrompt::OptIn
        );
        assert_eq!(
            resolve_about_musicbrainz_prompt(false, true),
            AboutMusicBrainzPrompt::OptIn
        );
        assert_eq!(
            resolve_about_musicbrainz_prompt(true, false),
            AboutMusicBrainzPrompt::FetchRetry
        );
        assert_eq!(
            resolve_about_musicbrainz_prompt(true, true),
            AboutMusicBrainzPrompt::None
        );
    }

    #[test]
    fn stage_volume_row_hidden_for_fixed_and_shown_for_hardware_or_software_volume() {
        assert!(!should_show_stage_volume_row(ZoneVolumeControlMode::Fixed));
        assert!(should_show_stage_volume_row(
            ZoneVolumeControlMode::HardwareDevice
        ));
        assert!(should_show_stage_volume_row(
            ZoneVolumeControlMode::SoftwarePlugin
        ));

        // OpenHome/UPnP/SlimProto/AirPlay (fixed by default): hidden until Device Volume or SW plugin enabled.
        let fixed_default = resolve_zone_volume_control_mode(true, true, false, false, false);
        assert!(!should_show_stage_volume_row(fixed_default));

        let opted_in = resolve_zone_volume_control_mode(true, true, false, true, false);
        assert!(should_show_stage_volume_row(opted_in));

        let sw_plugin = resolve_zone_volume_control_mode(false, true, false, false, true);
        assert!(should_show_stage_volume_row(sw_plugin));

        // Reliable variable-volume renderer (e.g. MPD/Sonos/Cast): shown unless locked to Fixed Output.
        let variable = resolve_zone_volume_control_mode(true, false, false, false, false);
        assert!(should_show_stage_volume_row(variable));

        let locked_fixed = resolve_zone_volume_control_mode(true, false, true, false, false);
        assert!(!should_show_stage_volume_row(locked_fixed));
    }

    #[test]
    fn stage_volume_readout_matches_transport_bar_formatting() {
        assert_eq!(format_stage_volume_readout(None, false), "--");
        assert_eq!(format_stage_volume_readout(Some(64), false), "64%");
        assert_eq!(format_stage_volume_readout(Some(64), true), "MUTE");
        assert_eq!(format_stage_volume_readout(None, true), "MUTE");
    }

    #[test]
    fn cover_layout_shows_visualizer_when_enabled_and_room_allows() {
        let layout = compute_cover_layout(900.0, true);
        assert!(layout.show_visualizer);
        assert!(layout.visualizer_height_px >= 140.0 && layout.visualizer_height_px <= 215.0);
        assert!(layout.art_size_px >= 240.0 && layout.art_size_px <= 340.0);
        // Combined hero artwork + visualizer + top bar + gaps must stay strictly within viewport
        assert!(layout.art_size_px + layout.visualizer_height_px + 116.0 <= 900.0);
    }

    #[test]
    fn cover_layout_auto_hides_visualizer_on_short_viewport_to_prevent_scroll() {
        let layout = compute_cover_layout(480.0, true);
        assert!(!layout.show_visualizer);
        assert_eq!(layout.visualizer_height_px, 0.0);
        assert!(layout.art_size_px >= 220.0 && layout.art_size_px <= 416.0);
    }

    #[test]
    fn cover_layout_expands_artwork_when_visualizer_toggled_off() {
        let with_vis = compute_cover_layout(900.0, true);
        let without_vis = compute_cover_layout(900.0, false);
        assert!(!without_vis.show_visualizer);
        assert!(without_vis.art_size_px > with_vis.art_size_px);
    }

    #[test]
    fn compact_cover_scales_smoothly_for_lyrics_and_about_tabs() {
        assert_eq!(compute_compact_cover_size(450.0), 152.0);
        assert_eq!(compute_compact_cover_size(1200.0), 240.0);
        let mid = compute_compact_cover_size(750.0);
        assert!(mid > 152.0 && mid < 240.0);
    }

    #[test]
    fn stage_colors_follow_active_theme_when_idle_and_blend_with_album_when_playing() {
        let warm = ResonanceGuiTheme::warm_tube_amp();
        let warm_pal = theme_derived_palette(&warm);
        assert_eq!(warm_pal.accent_hex, warm.accent_primary_hex());
        assert_eq!(warm_pal.secondary_hex, warm.accent_secondary_hex());
        assert_ne!(warm_pal.accent_hex, ArtworkPalette::default_obsidian().accent_hex);

        let idle_warm = resolve_stage_colors(&warm, &warm_pal, false);
        assert_eq!(idle_warm.stage_base_hex, warm.hex(&warm.colors.main_background, 0));
        assert_eq!(idle_warm.stage_accent, warm.accent_primary_hex());
        assert_eq!(idle_warm.glow_primary, warm.accent_primary_hex());

        let light = ResonanceGuiTheme::daylight_hifi_paper();
        let light_pal = theme_derived_palette(&light);
        let idle_light = resolve_stage_colors(&light, &light_pal, false);
        assert_eq!(idle_light.stage_base_hex, light.hex(&light.colors.main_background, 0));
        assert_eq!(idle_light.stage_accent, light.accent_primary_hex());

        let mut no_tint = warm.clone();
        no_tint.surfaces.now_playing_album_tint_strength = 0.0;
        let album_pal = ArtworkPalette::default_obsidian();
        let playing_no_tint = resolve_stage_colors(&no_tint, &album_pal, true);
        assert_eq!(playing_no_tint.stage_accent, no_tint.accent_primary_hex());
        assert_eq!(playing_no_tint.glow_primary, no_tint.accent_primary_hex());

        let playing_tinted = resolve_stage_colors(&warm, &album_pal, true);
        assert_ne!(playing_tinted.stage_accent, warm.accent_primary_hex());
        assert_ne!(playing_tinted.stage_accent, album_pal.accent_hex);
    }

    #[test]
    fn fuzz_slider_knob_x_never_panics_on_narrow_or_non_finite_tracks() {
        let widths = [-10.0_f32, 0.0, 4.0, 8.0, 8.5, 10.0, 12.9, 13.0, 14.9, 15.0, 100.0, 2000.0];
        let fracs = [-5.0_f32, 0.0, 0.25, 0.5, 1.0, 5.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY];
        let radii = [0.0_f32, 4.5, 6.0, 6.5, 7.5, 20.0];
        for &w in &widths {
            for &frac in &fracs {
                for &r in &radii {
                    let x = crate::transport::compute_slider_knob_x(10.0, w, frac, r);
                    assert!(x.is_finite(), "non-finite knob_x for w={w} frac={frac} r={r}");
                }
            }
        }
    }

    #[test]
    fn lyrics_auto_scroll_target_anchors_active_line_and_clamps_bounds() {
        use super::{LYRICS_ANCHOR_FRACTION, compute_lyrics_target_scroll_y};

        let vp_top = 120.0;
        let vp_h = 500.0;
        let max_scroll = 1400.0;
        let desired_mid = vp_top + vp_h * LYRICS_ANCHOR_FRACTION; // 290.0

        // Line near top stays at scroll offset 0.0 (no positive overscroll)
        assert_eq!(
            compute_lyrics_target_scroll_y(vp_top, vp_h, max_scroll, 144.0, 36.0),
            0.0
        );

        // Line past the visible viewport scrolls to center itself at desired_mid
        let off = compute_lyrics_target_scroll_y(vp_top, vp_h, max_scroll, 920.0, 40.0);
        let painted_mid = (920.0 + 20.0) + off;
        assert!((painted_mid - desired_mid).abs() < 1e-3);
        assert!(off < 0.0 && off >= -max_scroll);

        // Tall wrapped multi-line lyric centers accurately using its measured height
        let wrapped_off = compute_lyrics_target_scroll_y(vp_top, vp_h, max_scroll, 1100.0, 96.0);
        let wrapped_painted_mid = (1100.0 + 48.0) + wrapped_off;
        assert!((wrapped_painted_mid - desired_mid).abs() < 1e-3);

        // Line near bottom clamps cleanly to -max_scroll
        assert_eq!(
            compute_lyrics_target_scroll_y(vp_top, vp_h, max_scroll, 2400.0, 36.0),
            -max_scroll
        );

        // Degenerate / non-scrollable / non-finite inputs safely yield 0.0
        assert_eq!(compute_lyrics_target_scroll_y(vp_top, 0.0, max_scroll, 500.0, 36.0), 0.0);
        assert_eq!(compute_lyrics_target_scroll_y(vp_top, vp_h, 0.0, 500.0, 36.0), 0.0);
        assert_eq!(compute_lyrics_target_scroll_y(f32::NAN, vp_h, max_scroll, 500.0, 36.0), 0.0);
    }

    #[test]
    fn lyrics_auto_scroll_easing_snaps_or_converges_smoothly() {
        use super::step_lyrics_scroll_offset;

        // Snap mode jumps directly in a single step
        let (snapped, settled) = step_lyrics_scroll_offset(0.0, -640.0, 0.016, true);
        assert_eq!(snapped, -640.0);
        assert!(settled);

        // Smooth glide moves monotonically toward target and settles quickly
        let mut cur = 0.0_f32;
        let target = -480.0_f32;
        let mut did_settle = false;
        for _ in 0..80 {
            let (next, s) = step_lyrics_scroll_offset(cur, target, 0.016, false);
            assert!(next <= cur, "scroll must move monotonically toward target");
            assert!(next >= target, "scroll must never overshoot target");
            cur = next;
            if s {
                did_settle = true;
                break;
            }
        }
        assert!(did_settle, "smooth glide must converge within 80 frames");
        assert_eq!(cur, target);
    }

    #[test]
    fn lyrics_auto_scroll_state_handles_manual_hold_pause_seek_and_context_changes() {
        use super::{LYRICS_MANUAL_SCROLL_HOLD, LyricsAutoScrollState, LyricsScrollContext};
        use std::time::{Duration, Instant};

        let mut st = LyricsAutoScrollState::default();
        let synced_ctx = LyricsScrollContext {
            track_id: "track-1".into(),
            source: "lrclib".into(),
            line_count: 42,
            synced: true,
        };

        // Entering Lyrics view with synced lyrics requests an immediate post-layout snap
        assert!(st.prepare_for_render(Some(synced_ctx.clone())));
        assert!(!st.prepare_for_render(Some(synced_ctx.clone())));
        assert!(st.needs_animation_tick());

        let t0 = Instant::now();
        assert_eq!(st.evaluate_tick(t0, true, Some(10)), Some(true));
        st.mark_step_result(true);
        assert!(!st.needs_animation_tick());
        // Same active line stays idle
        assert_eq!(st.evaluate_tick(t0 + Duration::from_millis(60), true, Some(10)), None);

        // Next lyric line triggers smooth glide (snap = false)
        assert_eq!(
            st.evaluate_tick(t0 + Duration::from_millis(120), true, Some(11)),
            Some(false)
        );
        st.mark_step_result(true);

        // Manual scroll pauses auto-scroll during hold window
        let t_scroll = t0 + Duration::from_secs(1);
        st.note_manual_scroll(t_scroll);
        assert!(st.is_manual_hold_active());
        assert_eq!(st.evaluate_tick(t_scroll + Duration::from_secs(2), true, Some(12)), None);

        // While paused, manual hold never yanks the user back even after hold duration elapses
        assert_eq!(
            st.evaluate_tick(t_scroll + LYRICS_MANUAL_SCROLL_HOLD + Duration::from_secs(5), false, Some(12)),
            None
        );
        assert!(st.is_manual_hold_active());

        // While playing, hold expires cleanly after LYRICS_MANUAL_SCROLL_HOLD and glides back
        assert_eq!(
            st.evaluate_tick(t_scroll + LYRICS_MANUAL_SCROLL_HOLD, true, Some(12)),
            Some(false)
        );
        assert!(!st.is_manual_hold_active());
        st.mark_step_result(true);

        // Explicit resume (e.g. clicking Follow lyrics or seeking) immediately clears manual hold
        let t_scroll2 = t_scroll + Duration::from_secs(10);
        st.note_manual_scroll(t_scroll2);
        assert!(st.is_manual_hold_active());
        st.resume_follow(false);
        assert!(!st.is_manual_hold_active());
        assert_eq!(
            st.evaluate_tick(t_scroll2 + Duration::from_millis(16), false, Some(15)),
            Some(false)
        );
        st.mark_step_result(true);

        // Leaving the Lyrics view and returning resets context and requests a fresh snap
        st.on_leave_view();
        assert!(st.context().is_none());
        assert!(st.prepare_for_render(Some(synced_ctx)));
        assert_eq!(st.evaluate_tick(t_scroll2 + Duration::from_secs(1), false, Some(25)), Some(true));

        // Unsynced lyrics never activate auto-scroll or manual hold
        let unsynced_ctx = LyricsScrollContext {
            track_id: "track-2".into(),
            source: "embedded-tag".into(),
            line_count: 30,
            synced: false,
        };
        assert!(st.prepare_for_render(Some(unsynced_ctx)));
        assert!(!st.needs_animation_tick());
        st.note_manual_scroll(Instant::now());
        assert!(!st.is_manual_hold_active());
    }
}


