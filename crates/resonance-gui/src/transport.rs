//! Unified playback transport controller and shared UI widgets.
//!
//! Both the bottom transport bar and the full-screen Now Playing stage share this module
//! so transport commands, optimistic state transitions, poll-staleness guards, seek bar
//! interaction, and circular transport buttons behave identically everywhere.

use crate::app::{
    ActiveSeekDrag, NavPage, ResonanceApp, compute_seek_target_ms, fmt_ms,
    is_superseded_track_load, spawn_on_tokio,
};
use crate::local_output::is_client_local_zone;
use crate::theme::{blend_hex, ensure_readable_foreground};
use crate::ui_prelude::*;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use resonance_core::{
    PREVIOUS_TRACK_RESTART_THRESHOLD_MS, PlaybackStatus, PreviousTrackAction, QueueItem,
    RepeatMode, Zone, resolve_next_queue_index, resolve_previous_track_action,
};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Backend command derived from toggling Play / Pause on a zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlayPauseBackendCmd {
    Pause,
    ResumeOrStart,
}

/// Visual layout preset for the shared circular transport deck.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportDeckStyle {
    /// Full-size Now Playing stage deck with left Queue shortcut button.
    Hero,
    /// Compact bottom transport bar deck without the Queue shortcut button.
    CompactBar,
}

/// Visual layout preset for the shared click-and-drag seek bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SeekBarStyle {
    /// Now Playing stage rail with elapsed / duration timestamps underneath.
    NowPlayingStage,
    /// Full-width accent-gradient rail flush along the top edge of the bottom transport bar.
    TransportBarEdge,
}

/// Returns `true` only when a background live-state poll is safe to apply to zone/queue state.
///
/// Discards polls while any transport command is still in flight or if a newer command bumped
/// `transport_epoch` after the poll began, preventing track titles and playback icons from
/// flashing back to stale server state during slow network renderer transitions.
pub(crate) fn should_apply_live_zone_poll(
    current_epoch: u64,
    poll_epoch: u64,
    in_flight_ops: usize,
) -> bool {
    in_flight_ops == 0 && current_epoch == poll_epoch
}

/// Whether the Play/Pause transport button should display the Pause icon (`Playing` or `Buffering`).
///
/// Treating `Buffering` as active avoids flickering the Pause icon back to Play during track switches.
pub(crate) fn is_transport_actively_playing(status: PlaybackStatus) -> bool {
    matches!(status, PlaybackStatus::Playing | PlaybackStatus::Buffering)
}

/// Advance repeat mode through `Off -> Queue -> Track -> Off`.
pub(crate) fn next_repeat_mode(mode: RepeatMode) -> RepeatMode {
    match mode {
        RepeatMode::Off => RepeatMode::Queue,
        RepeatMode::Queue => RepeatMode::Track,
        RepeatMode::Track => RepeatMode::Off,
    }
}

/// Apply optimistic Play/Pause state to `zone` and return the backend action to execute.
pub(crate) fn apply_optimistic_play_pause(
    zone: &mut Zone,
    active_queue_len: usize,
    live_pos_ms: u64,
) -> Option<PlayPauseBackendCmd> {
    match zone.state.status {
        PlaybackStatus::Playing | PlaybackStatus::Buffering => {
            zone.state.status = PlaybackStatus::Paused;
            zone.state.position_ms = live_pos_ms;
            Some(PlayPauseBackendCmd::Pause)
        }
        PlaybackStatus::Paused => {
            zone.state.status = PlaybackStatus::Playing;
            Some(PlayPauseBackendCmd::ResumeOrStart)
        }
        PlaybackStatus::Stopped | PlaybackStatus::Error
            if zone.queue_len > 0 || active_queue_len > 0 =>
        {
            zone.state.status = PlaybackStatus::Buffering;
            zone.state.position_ms = 0;
            Some(PlayPauseBackendCmd::ResumeOrStart)
        }
        _ => None,
    }
}

/// Apply optimistic Next Track state to `zone` using the canonical manual-skip rules.
pub(crate) fn apply_optimistic_next(zone: &mut Zone, queue: &[QueueItem]) {
    let q_len = if queue.is_empty() {
        zone.queue_len
    } else {
        queue.len()
    };
    let cur = zone.state.current_queue_index.unwrap_or(0);
    if zone.state.autoplay
        && zone.state.repeat_mode == RepeatMode::Off
        && q_len > 0
        && cur + 1 >= q_len
    {
        // Backend will append fresh Autoplay picks and advance to index `q_len` rather than
        // wrapping back to track 0; stay in Buffering without flashing queue[0].
        zone.state.status = PlaybackStatus::Buffering;
        zone.state.position_ms = 0;
        zone.state.signal_path = None;
        return;
    }
    if let Some(idx) = resolve_next_queue_index(cur, q_len, zone.state.repeat_mode, true) {
        zone.state.status = PlaybackStatus::Buffering;
        zone.state.current_queue_index = Some(idx);
        zone.state.position_ms = 0;
        zone.state.signal_path = None;
        if let Some(item) = queue.get(idx) {
            zone.state.current_track = Some(item.track.clone());
            zone.state.duration_ms = item.track.duration_ms;
        }
    } else if q_len == 0 {
        zone.state.status = PlaybackStatus::Stopped;
        zone.state.position_ms = 0;
        zone.state.signal_path = None;
    }
}

/// Apply optimistic Previous Track state to `zone` using the canonical 3-second restart rule.
pub(crate) fn apply_optimistic_previous(
    zone: &mut Zone,
    queue: &[QueueItem],
    live_pos_ms: u64,
    force_previous: bool,
) -> PreviousTrackAction {
    let q_len = if queue.is_empty() {
        zone.queue_len
    } else {
        queue.len()
    };
    let cur = zone.state.current_queue_index.unwrap_or(0);
    let action = resolve_previous_track_action(
        cur,
        q_len,
        zone.state.repeat_mode,
        live_pos_ms,
        zone.state.status,
        force_previous,
    );
    match action {
        PreviousTrackAction::None => {}
        PreviousTrackAction::RestartCurrent(idx) => {
            zone.state.current_queue_index = Some(idx);
            zone.state.position_ms = 0;
            if matches!(
                zone.state.status,
                PlaybackStatus::Stopped | PlaybackStatus::Error
            ) {
                zone.state.status = PlaybackStatus::Buffering;
                zone.state.signal_path = None;
                if let Some(item) = queue.get(idx) {
                    zone.state.current_track = Some(item.track.clone());
                    zone.state.duration_ms = item.track.duration_ms;
                }
            }
        }
        PreviousTrackAction::GoToIndex(idx) => {
            zone.state.status = PlaybackStatus::Buffering;
            zone.state.current_queue_index = Some(idx);
            zone.state.position_ms = 0;
            zone.state.signal_path = None;
            if let Some(item) = queue.get(idx) {
                zone.state.current_track = Some(item.track.clone());
                zone.state.duration_ms = item.track.duration_ms;
            }
        }
    }
    action
}

/// Clamp `position_ms` to the zone's track duration (when known) and apply optimistically.
pub(crate) fn apply_optimistic_seek(zone: &mut Zone, position_ms: u64) -> u64 {
    let dur = zone.state.duration_ms;
    let clamped = if dur > 0 {
        position_ms.min(dur)
    } else {
        position_ms
    };
    zone.state.position_ms = clamped;
    clamped
}

/// Compute horizontal slider knob center safely, even on very narrow or non-finite tracks.
pub(crate) fn compute_slider_knob_x(ox: f32, w: f32, frac: f32, thumb_r: f32) -> f32 {
    let f = if frac.is_finite() {
        frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let fill_w = (w * f).max(0.0);
    let min_cx = ox + thumb_r;
    let max_cx = ox + w - thumb_r;
    if max_cx <= min_cx {
        ox + w * 0.5
    } else {
        (ox + fill_w).clamp(min_cx, max_cx)
    }
}

/// Paint a horizontal progress or volume rail with accented fill and circular thumb knob.
pub(crate) fn paint_sleek_slider_bar(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    frac: f32,
    accent_hex: u32,
    is_light: bool,
    is_dragging: bool,
) {
    let w: f32 = bounds.size.width.into();
    let h: f32 = bounds.size.height.into();
    let ox: f32 = bounds.origin.x.into();
    let oy: f32 = bounds.origin.y.into();
    if !w.is_finite()
        || !h.is_finite()
        || !ox.is_finite()
        || !oy.is_finite()
        || w < 8.0
        || h < 6.0
    {
        return;
    }

    let frac = if frac.is_finite() {
        frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let track_h = if is_dragging { 5.5_f32 } else { 4.5_f32 };
    let track_y = oy + (h - track_h) * 0.5;
    let thumb_r = if is_dragging { 7.5_f32 } else { 6.5_f32 };
    let fill_w = (w * frac).max(0.0);

    let bg_bounds = Bounds {
        origin: point(px(ox), px(track_y)),
        size: size(px(w), px(track_h)),
    };
    let rail_color = if is_light {
        rgb(0x000000).opacity(0.16)
    } else {
        rgb(0xFFFFFF).opacity(0.18)
    };
    window.paint_quad(fill(bg_bounds, rail_color).corner_radii(Corners::all(px(track_h * 0.5))));

    if fill_w > 0.5 {
        let fg_bounds = Bounds {
            origin: point(px(ox), px(track_y)),
            size: size(px(fill_w), px(track_h)),
        };
        window.paint_quad(
            fill(fg_bounds, rgb(accent_hex)).corner_radii(Corners::all(px(track_h * 0.5))),
        );
    }

    let knob_cx = compute_slider_knob_x(ox, w, frac, thumb_r);
    let knob_cy = oy + h * 0.5;
    if is_dragging {
        let halo_r = thumb_r + 4.5;
        let halo_bounds = Bounds {
            origin: point(px(knob_cx - halo_r), px(knob_cy - halo_r)),
            size: size(px(halo_r * 2.0), px(halo_r * 2.0)),
        };
        window.paint_quad(
            fill(halo_bounds, rgb(accent_hex).opacity(0.32))
                .corner_radii(Corners::all(px(halo_r))),
        );
    }
    let shadow_r = thumb_r + 2.0;
    let shadow_bounds = Bounds {
        origin: point(px(knob_cx - shadow_r), px(knob_cy - shadow_r)),
        size: size(px(shadow_r * 2.0), px(shadow_r * 2.0)),
    };
    window.paint_quad(
        fill(shadow_bounds, rgb(0x000000).opacity(0.32))
            .corner_radii(Corners::all(px(shadow_r))),
    );

    let knob_bounds = Bounds {
        origin: point(px(knob_cx - thumb_r), px(knob_cy - thumb_r)),
        size: size(px(thumb_r * 2.0), px(thumb_r * 2.0)),
    };
    window.paint_quad(fill(knob_bounds, rgb(0xFFFFFF)).corner_radii(Corners::all(px(thumb_r))));
}

struct EdgeSeekBarSpec {
    frac: f32,
    accent_hex: u32,
    secondary_hex: u32,
    is_light: bool,
    is_dragging: bool,
    show_thumb: bool,
}

/// Paint the full-width top-edge seek rail on the bottom transport bar.
fn paint_edge_seek_bar(window: &mut Window, bounds: Bounds<Pixels>, spec: EdgeSeekBarSpec) {
    let ox: f32 = bounds.origin.x.into();
    let oy: f32 = bounds.origin.y.into();
    let w: f32 = bounds.size.width.into();
    let h: f32 = bounds.size.height.into();
    if !w.is_finite()
        || !h.is_finite()
        || !ox.is_finite()
        || !oy.is_finite()
        || w < 8.0
        || h < 4.0
    {
        return;
    }

    let track_h = if spec.is_dragging { 5.5_f32 } else { 4.0_f32 };
    let track_y = oy + (h - track_h) * 0.5;
    let safe_progress = if spec.frac.is_finite() {
        spec.frac.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let fill_w = (w * safe_progress).max(0.0);
    let rail_color = if spec.is_light {
        rgb(0x000000).opacity(0.14)
    } else {
        rgb(0xFFFFFF).opacity(0.14)
    };

    window.paint_quad(fill(
        Bounds {
            origin: point(px(ox), px(track_y)),
            size: size(px(w), px(track_h)),
        },
        rail_color,
    ));

    if fill_w > 0.5 {
        window.paint_quad(
            fill(
                Bounds {
                    origin: point(px(ox), px(track_y)),
                    size: size(px(fill_w), px(track_h)),
                },
                linear_gradient(
                    90.0,
                    linear_color_stop(rgb(spec.accent_hex), 0.0),
                    linear_color_stop(rgb(spec.secondary_hex), 1.0),
                ),
            )
            .corner_radii(Corners::all(px(track_h * 0.5))),
        );
    }

    if spec.show_thumb {
        let thumb_r = if spec.is_dragging { 6.0_f32 } else { 4.5_f32 };
        let knob_cx = compute_slider_knob_x(ox, w, safe_progress, thumb_r);
        let knob_cy = oy + h * 0.5;
        if spec.is_dragging {
            let halo_r = thumb_r + 3.5;
            window.paint_quad(
                fill(
                    Bounds {
                        origin: point(px(knob_cx - halo_r), px(knob_cy - halo_r)),
                        size: size(px(halo_r * 2.0), px(halo_r * 2.0)),
                    },
                    rgb(spec.accent_hex).opacity(0.32),
                )
                .corner_radii(Corners::all(px(halo_r))),
            );
        }
        let shadow_r = thumb_r + 1.5;
        window.paint_quad(
            fill(
                Bounds {
                    origin: point(px(knob_cx - shadow_r), px(knob_cy - shadow_r)),
                    size: size(px(shadow_r * 2.0), px(shadow_r * 2.0)),
                },
                rgb(0x000000).opacity(0.32),
            )
            .corner_radii(Corners::all(px(shadow_r))),
        );
        window.paint_quad(
            fill(
                Bounds {
                    origin: point(px(knob_cx - thumb_r), px(knob_cy - thumb_r)),
                    size: size(px(thumb_r * 2.0), px(thumb_r * 2.0)),
                },
                rgb(0xFFFFFF),
            )
            .corner_radii(Corners::all(px(thumb_r))),
        );
    }
}

/// Multi-layered radial glow shadow for circular transport controls.
pub(crate) fn transport_glow_shadows(color_hex: u32, intensity: f32) -> Vec<BoxShadow> {
    let k = intensity.clamp(0.0, 1.0);
    let glow: Hsla = rgb(color_hex).into();
    vec![
        BoxShadow {
            color: Hsla {
                h: 0.0,
                s: 0.0,
                l: 0.0,
                a: 0.24 * k,
            },
            blur_radius: px(8.0),
            spread_radius: px(0.0),
            offset: point(px(0.0), px(2.0)),
            inset: false,
        },
        BoxShadow {
            color: glow.opacity(0.62 * k),
            blur_radius: px(9.0),
            spread_radius: px(1.2),
            offset: point(px(0.0), px(0.0)),
            inset: false,
        },
        BoxShadow {
            color: glow.opacity(0.38 * k),
            blur_radius: px(20.0),
            spread_radius: px(2.5),
            offset: point(px(0.0), px(0.0)),
            inset: false,
        },
    ]
}

/// Geometric Play triangle or Pause bars inside a circular transport button.
pub(crate) fn render_play_pause_icon(
    is_playing: bool,
    color_hex: u32,
    icon_size: impl Into<Length> + Clone,
) -> AnyElement {
    div()
        .size(icon_size)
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
                    if is_playing {
                        let bar_w = (w * 0.19).max(2.4);
                        let bar_h = h * 0.68;
                        let top = oy + (h - bar_h) * 0.5;
                        let left_x = ox + w * 0.24;
                        let right_x = ox + w * 0.76 - bar_w;
                        let rad = bar_w * 0.35;
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(left_x), px(top)),
                                    size: size(px(bar_w), px(bar_h)),
                                },
                                rgb(color_hex),
                            )
                            .corner_radii(Corners::all(px(rad))),
                        );
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(right_x), px(top)),
                                    size: size(px(bar_w), px(bar_h)),
                                },
                                rgb(color_hex),
                            )
                            .corner_radii(Corners::all(px(rad))),
                        );
                    } else {
                        let mut tri = PathBuilder::fill();
                        tri.move_to(point(px(ox + w * 0.28), px(oy + h * 0.14)));
                        tri.line_to(point(px(ox + w * 0.86), px(oy + h * 0.50)));
                        tri.line_to(point(px(ox + w * 0.28), px(oy + h * 0.86)));
                        tri.close();
                        if let Ok(path) = tri.build() {
                            window.paint_path(path, rgb(color_hex));
                        }
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Filled rounded-square Stop icon.
pub(crate) fn render_stop_icon(color_hex: u32, icon_size: impl Into<Length> + Clone) -> AnyElement {
    div()
        .size(icon_size)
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
                    let side = w.min(h) * 0.62;
                    let left = ox + (w - side) * 0.5;
                    let top = oy + (h - side) * 0.5;
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(px(left), px(top)),
                                size: size(px(side), px(side)),
                            },
                            rgb(color_hex),
                        )
                        .corner_radii(Corners::all(px((side * 0.18).max(2.0)))),
                    );
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Filled vector Previous (`|◀`) or Next (`▶|`) icon.
pub(crate) fn render_skip_icon(
    is_next: bool,
    color_hex: u32,
    icon_size: impl Into<Length> + Clone,
) -> AnyElement {
    div()
        .size(icon_size)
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
                    let bar_w = (w * 0.13).max(2.0);
                    let bar_h = h * 0.66;
                    let top = oy + (h - bar_h) * 0.5;
                    let bar_r = bar_w * 0.45;

                    let mut tri = PathBuilder::fill();
                    if is_next {
                        tri.move_to(point(px(ox + w * 0.18), px(top)));
                        tri.line_to(point(px(ox + w * 0.72), px(oy + h * 0.5)));
                        tri.line_to(point(px(ox + w * 0.18), px(top + bar_h)));
                        tri.close();
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(ox + w * 0.74), px(top)),
                                    size: size(px(bar_w), px(bar_h)),
                                },
                                rgb(color_hex),
                            )
                            .corner_radii(Corners::all(px(bar_r))),
                        );
                    } else {
                        tri.move_to(point(px(ox + w * 0.82), px(top)));
                        tri.line_to(point(px(ox + w * 0.28), px(oy + h * 0.5)));
                        tri.line_to(point(px(ox + w * 0.82), px(top + bar_h)));
                        tri.close();
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(ox + w * 0.13), px(top)),
                                    size: size(px(bar_w), px(bar_h)),
                                },
                                rgb(color_hex),
                            )
                            .corner_radii(Corners::all(px(bar_r))),
                        );
                    }
                    if let Ok(path) = tri.build() {
                        window.paint_path(path, rgb(color_hex));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Vector Repeat loop icon.
pub(crate) fn render_repeat_icon(color_hex: u32, icon_size: impl Into<Length> + Clone) -> AnyElement {
    div()
        .size(icon_size)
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
                    let stroke = (w.min(h) * 0.095).max(1.5);

                    let mut top = PathBuilder::stroke(px(stroke));
                    top.move_to(point(px(ox + w * 0.16), px(oy + h * 0.46)));
                    top.line_to(point(px(ox + w * 0.16), px(oy + h * 0.26)));
                    top.line_to(point(px(ox + w * 0.80), px(oy + h * 0.26)));
                    if let Ok(p) = top.build() {
                        window.paint_path(p, rgb(color_hex));
                    }
                    let mut top_head = PathBuilder::stroke(px(stroke));
                    top_head.move_to(point(px(ox + w * 0.66), px(oy + h * 0.12)));
                    top_head.line_to(point(px(ox + w * 0.82), px(oy + h * 0.26)));
                    top_head.line_to(point(px(ox + w * 0.66), px(oy + h * 0.40)));
                    if let Ok(p) = top_head.build() {
                        window.paint_path(p, rgb(color_hex));
                    }

                    let mut bot = PathBuilder::stroke(px(stroke));
                    bot.move_to(point(px(ox + w * 0.84), px(oy + h * 0.54)));
                    bot.line_to(point(px(ox + w * 0.84), px(oy + h * 0.74)));
                    bot.line_to(point(px(ox + w * 0.20), px(oy + h * 0.74)));
                    if let Ok(p) = bot.build() {
                        window.paint_path(p, rgb(color_hex));
                    }
                    let mut bot_head = PathBuilder::stroke(px(stroke));
                    bot_head.move_to(point(px(ox + w * 0.34), px(oy + h * 0.60)));
                    bot_head.line_to(point(px(ox + w * 0.18), px(oy + h * 0.74)));
                    bot_head.line_to(point(px(ox + w * 0.34), px(oy + h * 0.88)));
                    if let Ok(p) = bot_head.build() {
                        window.paint_path(p, rgb(color_hex));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Vector Autoplay infinity (`∞`) icon.
pub(crate) fn render_autoplay_icon(
    color_hex: u32,
    icon_size: impl Into<Length> + Clone,
) -> AnyElement {
    div()
        .size(icon_size)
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
                    let stroke = (w.min(h) * 0.095).max(1.5);
                    let cx = ox + w * 0.5;
                    let cy = oy + h * 0.5;
                    let rx = w * 0.37;
                    let ry = h * 0.24;

                    let mut path = PathBuilder::stroke(px(stroke));
                    let steps = 48usize;
                    for i in 0..=steps {
                        let t = (i as f32 / steps as f32) * std::f32::consts::TAU;
                        let x = cx + rx * t.cos();
                        let y = cy + ry * (2.0 * t).sin();
                        if i == 0 {
                            path.move_to(point(px(x), px(y)));
                        } else {
                            path.line_to(point(px(x), px(y)));
                        }
                    }
                    if let Ok(built) = path.build() {
                        window.paint_path(built, rgb(color_hex));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Vector Queue list icon.
pub(crate) fn render_queue_icon(color_hex: u32) -> AnyElement {
    div()
        .size(px(18.0))
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) =
                        crate::visualizers::finite_canvas_bounds(bounds, 1.0, 1.0)
                    else {
                        return;
                    };
                    let rows = [0.24_f32, 0.50, 0.76];
                    for (idx, r) in rows.iter().enumerate() {
                        let line_w = if idx == 2 { w * 0.50 } else { w * 0.76 };
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(ox + w * 0.12), px(oy + h * r - 0.9)),
                                    size: size(px(line_w), px(1.8)),
                                },
                                rgb(color_hex),
                            )
                            .corner_radii(Corners::all(px(0.9))),
                        );
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Advance `(epoch, in_flight)` when a transport mutation begins.
pub(crate) fn record_transport_op_begin(epoch: &mut u64, in_flight: &mut usize) -> u64 {
    *epoch = epoch.wrapping_add(1);
    *in_flight = in_flight.saturating_add(1);
    *epoch
}

/// Advance `(epoch, in_flight)` when a transport mutation finishes.
///
/// When the last in-flight mutation settles (`in_flight == 0`), this also bumps `epoch`
/// so any periodic timer poll that began *while* the mutation was in flight (and may have
/// fetched pre-transition state from the server) is discarded instead of flashing the old track.
pub(crate) fn record_transport_op_finish(epoch: &mut u64, in_flight: &mut usize) -> bool {
    *in_flight = in_flight.saturating_sub(1);
    if *in_flight == 0 {
        *epoch = epoch.wrapping_add(1);
        true
    } else {
        false
    }
}

impl ResonanceApp {
    /// Start an in-flight transport mutation, bumping the epoch and suppressing stale live polls.
    pub(crate) fn begin_transport_op(&mut self) -> u64 {
        record_transport_op_begin(&mut self.transport_epoch, &mut self.in_flight_transport_ops)
    }

    /// Complete an in-flight transport mutation and reconcile live state once all mutations settle.
    pub(crate) fn finish_transport_op(&mut self, is_local: bool, cx: &mut Context<Self>) {
        if record_transport_op_finish(&mut self.transport_epoch, &mut self.in_flight_transport_ops) {
            if is_local {
                self.sync_local_zones_fast(cx);
            }
            self.refresh_live_state(cx);
        }
    }

    /// Seek playback on the active zone (supports both client-local DACs and server zones).
    pub(crate) fn seek_active_zone(&mut self, position_ms: u64, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let _op_epoch = self.begin_transport_op();
        self.last_previous_restart_at = None;
        let clamped_ms = if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            apply_optimistic_seek(z, position_ms)
        } else {
            position_ms
        };
        self.synced_position_ms = clamped_ms;
        self.last_zone_sync_at = Instant::now();
        self.on_lyrics_seek();
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    local.seek(&zone_id, clamped_ms).await
                } else {
                    client.seek(&zone_id, clamped_ms).await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(Err(e)) = res
                    && !is_superseded_track_load(&e)
                {
                    app.error_banner = Some(e.to_string());
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    /// Toggle Play / Pause on the active zone (also allowing Pause while a track is Buffering).
    pub(crate) fn toggle_play_pause(&mut self, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let live_pos = self.current_display_position_ms();
        let active_queue_len = self.snapshot.active_queue.len();
        let cmd = {
            let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) else {
                return;
            };
            apply_optimistic_play_pause(z, active_queue_len, live_pos)
        };
        let Some(cmd) = cmd else {
            return;
        };

        let _op_epoch = self.begin_transport_op();
        match cmd {
            PlayPauseBackendCmd::Pause => {
                self.synced_position_ms = live_pos;
                self.last_zone_sync_at = Instant::now();
            }
            PlayPauseBackendCmd::ResumeOrStart => {
                let pos = self
                    .active_zone()
                    .map(|z| z.state.position_ms)
                    .unwrap_or(0);
                if pos == 0 {
                    self.active_seek_drag = None;
                    self.error_banner = None;
                }
                self.synced_position_ms = pos;
                self.last_zone_sync_at = Instant::now();
            }
        }
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    match cmd {
                        PlayPauseBackendCmd::Pause => local.pause(&zone_id).await,
                        PlayPauseBackendCmd::ResumeOrStart => {
                            local.resume_or_start(&zone_id, &client).await
                        }
                    }
                } else {
                    match cmd {
                        PlayPauseBackendCmd::Pause => client.pause(&zone_id).await,
                        PlayPauseBackendCmd::ResumeOrStart => client.resume(&zone_id).await,
                    }
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(Err(e)) = res
                    && !is_superseded_track_load(&e)
                {
                    app.error_banner = Some(e.to_string());
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    /// Execute a Stop, Next, Previous, or Clear Queue transport action on the active zone.
    pub(crate) fn transport_action(&mut self, action: &'static str, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let live_pos = self.current_display_position_ms();
        let force_previous = self.last_previous_restart_at.is_some_and(|t| {
            t.elapsed().as_millis() < PREVIOUS_TRACK_RESTART_THRESHOLD_MS as u128
        });

        let _op_epoch = self.begin_transport_op();
        if matches!(action, "next" | "prev" | "stop" | "clear_queue") {
            self.active_seek_drag = None;
            self.synced_position_ms = 0;
            self.last_zone_sync_at = Instant::now();
            self.error_banner = None;
        }

        let mut track_changed = false;
        let queue_snapshot = self.snapshot.active_queue.clone();
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            match action {
                "stop" => {
                    self.last_previous_restart_at = None;
                    z.state.status = PlaybackStatus::Stopped;
                    z.state.position_ms = 0;
                    z.state.signal_path = None;
                }
                "clear_queue" => {
                    self.last_previous_restart_at = None;
                    z.state.status = PlaybackStatus::Stopped;
                    z.state.position_ms = 0;
                    z.state.current_track = None;
                    z.state.current_queue_index = None;
                    z.state.signal_path = None;
                    z.queue_len = 0;
                    self.snapshot.active_queue.clear();
                    self.snapshot_queue_gen = self.snapshot_queue_gen.wrapping_add(1);
                    track_changed = true;
                }
                "next" => {
                    self.last_previous_restart_at = None;
                    apply_optimistic_next(z, &queue_snapshot);
                    track_changed = true;
                }
                "prev" => {
                    let prev_action =
                        apply_optimistic_previous(z, &queue_snapshot, live_pos, force_previous);
                    match prev_action {
                        PreviousTrackAction::RestartCurrent(_) => {
                            self.last_previous_restart_at = Some(Instant::now());
                        }
                        PreviousTrackAction::GoToIndex(_) => {
                            self.last_previous_restart_at = None;
                            track_changed = true;
                        }
                        PreviousTrackAction::None => {
                            self.last_previous_restart_at = None;
                        }
                    }
                }
                _ => {}
            }
        }
        if track_changed {
            self.sync_now_playing_context(cx);
        }
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    match action {
                        "stop" => local.stop(&zone_id).await,
                        "next" => local.next_track(&zone_id, &client).await,
                        "prev" => local.previous_track(&zone_id, &client).await,
                        "clear_queue" => local.clear_queue(&zone_id).await,
                        _ => Ok(()),
                    }
                } else {
                    match action {
                        "stop" => client.stop(&zone_id).await,
                        "next" => client.next_track(&zone_id).await,
                        "prev" => client.previous_track(&zone_id).await,
                        "clear_queue" => client.clear_queue(&zone_id).await,
                        _ => Ok(()),
                    }
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(Err(e)) = res
                    && !is_superseded_track_load(&e)
                {
                    app.error_banner = Some(e.to_string());
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    /// Cycle repeat mode (`Off -> Queue -> Track -> Off`) with immediate optimistic feedback.
    pub(crate) fn cycle_repeat(&mut self, cx: &mut Context<Self>) {
        let Some(zone) = self.active_zone().cloned() else {
            return;
        };
        let is_local = is_client_local_zone(&zone.id);
        let next_mode = next_repeat_mode(zone.state.repeat_mode);
        let _op_epoch = self.begin_transport_op();
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone.id) {
            z.state.repeat_mode = next_mode;
        }
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    local.set_repeat(&zone.id, next_mode).await
                } else {
                    client.set_repeat(&zone.id, next_mode).await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(Err(e)) = res {
                    app.error_banner = Some(e.to_string());
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    /// Toggle Autoplay (keep playing blended acoustic + Discover picks after queue finishes)
    /// with immediate optimistic feedback.
    pub(crate) fn toggle_autoplay(&mut self, cx: &mut Context<Self>) {
        let Some(zone) = self.active_zone().cloned() else {
            return;
        };
        let is_local = is_client_local_zone(&zone.id);
        let next_enabled = !zone.state.autoplay;
        let _op_epoch = self.begin_transport_op();
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone.id) {
            z.state.autoplay = next_enabled;
        }
        self.status_banner = Some(if next_enabled {
            "Autoplay enabled — keeps playing blended acoustic & Discover picks after your queue finishes".into()
        } else {
            "Autoplay disabled".into()
        });
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                if is_local {
                    local.set_autoplay(&zone.id, next_enabled).await
                } else {
                    client.set_autoplay(&zone.id, next_enabled).await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(Err(e)) = res {
                    app.error_banner = Some(e.to_string());
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    /// Shared click-and-drag seek bar used by both the Now Playing stage and the bottom bar.
    pub(crate) fn render_shared_seek_bar(
        &self,
        style: SeekBarStyle,
        pos_ms: u64,
        dur_ms: u64,
        accent_hex: u32,
        secondary_hex: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let text_muted_hex = theme.hex(&theme.colors.text_muted, 0x94A3B8);
        let progress = if dur_ms > 0 {
            (pos_ms as f32 / dur_ms as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let is_dragging = self.active_seek_drag.is_some();
        let bounds_slot: Arc<Mutex<Option<(f32, f32)>>> = Arc::new(Mutex::new(None));
        let bounds_for_paint = Arc::clone(&bounds_slot);
        let bounds_for_click = Arc::clone(&bounds_slot);

        let (id, height_px) = match style {
            SeekBarStyle::NowPlayingStage => ("np-seek-bar", px(22.0)),
            SeekBarStyle::TransportBarEdge => ("tp-seek-bar", px(14.0)),
        };

        let interactive_rail = div()
            .id(id)
            .w_full()
            .h(height_px)
            .when(dur_ms > 0, |el| el.cursor_pointer())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                    if dur_ms == 0 {
                        return;
                    }
                    if let Ok(guard) = bounds_for_click.lock()
                        && let Some((ox, w)) = *guard
                        && let Some(target_ms) =
                            compute_seek_target_ms(ev.position.x.into(), ox, w, dur_ms)
                    {
                        this.active_seek_drag = Some(ActiveSeekDrag {
                            origin_x: ox,
                            width: w,
                            duration_ms: dur_ms,
                            preview_ms: target_ms,
                        });
                        cx.notify();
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
                    move |bounds, _, window, _cx| match style {
                        SeekBarStyle::NowPlayingStage => paint_sleek_slider_bar(
                            window,
                            bounds,
                            progress,
                            accent_hex,
                            is_light,
                            is_dragging,
                        ),
                        SeekBarStyle::TransportBarEdge => paint_edge_seek_bar(
                            window,
                            bounds,
                            EdgeSeekBarSpec {
                                frac: progress,
                                accent_hex,
                                secondary_hex,
                                is_light,
                                is_dragging,
                                show_thumb: dur_ms > 0,
                            },
                        ),
                    },
                )
                .size_full(),
            );

        match style {
            SeekBarStyle::TransportBarEdge => interactive_rail.into_any_element(),
            SeekBarStyle::NowPlayingStage => v_flex()
                .w_full()
                .gap_1p5()
                .child(interactive_rail)
                .child(
                    h_flex()
                        .w_full()
                        .justify_between()
                        .child(
                            div()
                                .font_family(theme.mono_font())
                                .text_size(px(11.5))
                                .text_color(rgb(text_muted_hex))
                                .child(fmt_ms(pos_ms)),
                        )
                        .child(
                            div()
                                .font_family(theme.mono_font())
                                .text_size(px(11.5))
                                .text_color(rgb(text_muted_hex))
                                .child(fmt_ms(dur_ms)),
                        ),
                )
                .into_any_element(),
        }
    }

    /// Shared circular transport control deck rendered on both the Now Playing screen and the bottom bar.
    pub(crate) fn render_transport_deck(
        &self,
        style: TransportDeckStyle,
        accent_hex: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        struct DeckMetrics {
            id_prev: &'static str,
            id_play: &'static str,
            id_stop: &'static str,
            id_next: &'static str,
            id_repeat: &'static str,
            id_autoplay: &'static str,
            skip_btn_sz: Length,
            skip_icon_sz: Length,
            play_btn_sz: Length,
            play_icon_sz: Length,
            stop_btn_sz: Length,
            stop_icon_sz: Length,
            repeat_btn_sz: Length,
            repeat_icon_sz: Length,
        }

        let theme = &self.gui_theme;
        let is_light = theme.base_mode == crate::theme::ThemeBaseMode::Light;
        let elevated_hex = theme.hex(&theme.colors.card_elevated_background, 0x1E293B);
        let text_primary_hex = theme.hex(&theme.colors.text_primary, 0xF8FAFC);
        let text_secondary_hex = theme.hex(&theme.colors.text_secondary, 0xCBD5E1);
        let hover_tint = if is_light { 0x000000 } else { 0xFFFFFF };

        let zone = self.active_zone();
        let is_actively_playing =
            zone.is_some_and(|z| is_transport_actively_playing(z.state.status));
        let repeat_mode = zone.map(|z| z.state.repeat_mode).unwrap_or(RepeatMode::Off);
        let repeat_active = repeat_mode != RepeatMode::Off;
        let repeat_fg = if repeat_active {
            accent_hex
        } else {
            text_secondary_hex
        };
        let autoplay_active = zone.is_some_and(|z| z.state.autoplay);
        let autoplay_fg = if autoplay_active {
            accent_hex
        } else {
            text_secondary_hex
        };

        let is_hero = style == TransportDeckStyle::Hero;
        let play_grad_end = blend_hex(
            accent_hex,
            theme.accent_secondary_hex(),
            if is_hero { 0.38 } else { 0.45 },
        );
        let play_hover_start = blend_hex(accent_hex, 0xFFFFFF, 0.14);
        let play_hover_end = blend_hex(play_grad_end, 0xFFFFFF, 0.10);
        let play_fg = ensure_readable_foreground(accent_hex, 0xFFFFFF);

        let stop_glow = blend_hex(theme.accent_secondary_hex(), theme.danger_hex(), 0.28);
        let stop_surface = blend_hex(elevated_hex, stop_glow, 0.18);
        let stop_hover_surface = blend_hex(elevated_hex, stop_glow, 0.36);
        let stop_fg = ensure_readable_foreground(stop_surface, text_primary_hex);

        let skip_surface = blend_hex(elevated_hex, accent_hex, if is_hero { 0.08 } else { 0.07 });
        let skip_hover_surface = blend_hex(elevated_hex, accent_hex, 0.26);
        let skip_fg = ensure_readable_foreground(skip_surface, text_primary_hex);

        let m = if is_hero {
            DeckMetrics {
                id_prev: "np-btn-prev",
                id_play: "np-btn-play-pause",
                id_stop: "np-btn-stop",
                id_next: "np-btn-next",
                id_repeat: "np-btn-repeat",
                id_autoplay: "np-btn-autoplay",
                skip_btn_sz: px(42.0).into(),
                skip_icon_sz: px(18.0).into(),
                play_btn_sz: px(64.0).into(),
                play_icon_sz: px(24.0).into(),
                stop_btn_sz: px(52.0).into(),
                stop_icon_sz: px(18.0).into(),
                repeat_btn_sz: px(38.0).into(),
                repeat_icon_sz: px(18.0).into(),
            }
        } else {
            DeckMetrics {
                id_prev: "tp-prev",
                id_play: "tp-play-pause",
                id_stop: "tp-stop",
                id_next: "tp-next",
                id_repeat: "tp-repeat",
                id_autoplay: "tp-autoplay",
                skip_btn_sz: rems(2.35).into(),
                skip_icon_sz: rems(1.0).into(),
                play_btn_sz: rems(3.15).into(),
                play_icon_sz: rems(1.35).into(),
                stop_btn_sz: rems(2.70).into(),
                stop_icon_sz: rems(1.05).into(),
                repeat_btn_sz: rems(2.15).into(),
                repeat_icon_sz: rems(0.95).into(),
            }
        };

        let mut row = h_flex().items_center();
        row = if is_hero {
            row.w_full().justify_center().gap_4()
        } else {
            row.gap_2p5()
        };

        if is_hero {
            row = row.child(
                div()
                    .id("np-btn-queue")
                    .size(px(38.0))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(move |s| {
                        s.bg(rgb(hover_tint).opacity(0.09))
                            .shadow(transport_glow_shadows(accent_hex, 0.32))
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.page = NavPage::Queue;
                        cx.notify();
                    }))
                    .child(render_queue_icon(text_secondary_hex)),
            );
        }

        row.child(
            div()
                .id(m.id_prev)
                .size(m.skip_btn_sz)
                .rounded_full()
                .bg(rgb(skip_surface).opacity(0.85))
                .border_1()
                .border_color(theme.border())
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(rgb(skip_hover_surface))
                        .border_color(rgb(accent_hex).opacity(0.62))
                        .shadow(transport_glow_shadows(accent_hex, 0.45))
                })
                .active(move |s| s.bg(rgb(blend_hex(skip_hover_surface, accent_hex, 0.22))))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.transport_action("prev", cx);
                }))
                .child(render_skip_icon(false, skip_fg, m.skip_icon_sz)),
        )
        .child(
            div()
                .id(m.id_play)
                .size(m.play_btn_sz)
                .rounded_full()
                .bg(linear_gradient(
                    135.0,
                    linear_color_stop(rgb(accent_hex), 0.0),
                    linear_color_stop(rgb(play_grad_end), 1.0),
                ))
                .border_1()
                .border_color(rgb(0xFFFFFF).opacity(0.24))
                .shadow(transport_glow_shadows(
                    accent_hex,
                    if is_hero { 0.42 } else { 0.36 },
                ))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(linear_gradient(
                        135.0,
                        linear_color_stop(rgb(play_hover_start), 0.0),
                        linear_color_stop(rgb(play_hover_end), 1.0),
                    ))
                    .border_color(rgb(0xFFFFFF).opacity(0.46))
                    .shadow(transport_glow_shadows(accent_hex, 1.0))
                })
                .active(move |s| {
                    s.bg(rgb(blend_hex(accent_hex, 0x000000, 0.10)))
                        .shadow(transport_glow_shadows(accent_hex, 0.65))
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_play_pause(cx);
                }))
                .child(render_play_pause_icon(
                    is_actively_playing,
                    play_fg,
                    m.play_icon_sz,
                )),
        )
        .child(
            div()
                .id(m.id_stop)
                .size(m.stop_btn_sz)
                .rounded_full()
                .bg(rgb(stop_surface).opacity(if is_hero { 0.90 } else { 0.92 }))
                .border_1()
                .border_color(rgb(stop_glow).opacity(0.42))
                .shadow(transport_glow_shadows(
                    stop_glow,
                    if is_hero { 0.22 } else { 0.20 },
                ))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(rgb(stop_hover_surface))
                        .border_color(rgb(stop_glow).opacity(0.86))
                        .shadow(transport_glow_shadows(stop_glow, 0.95))
                })
                .active(move |s| {
                    s.bg(rgb(blend_hex(stop_hover_surface, 0x000000, 0.12)))
                        .shadow(transport_glow_shadows(stop_glow, 0.60))
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.transport_action("stop", cx);
                }))
                .child(render_stop_icon(stop_fg, m.stop_icon_sz)),
        )
        .child(
            div()
                .id(m.id_next)
                .size(m.skip_btn_sz)
                .rounded_full()
                .bg(rgb(skip_surface).opacity(0.85))
                .border_1()
                .border_color(theme.border())
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| {
                    s.bg(rgb(skip_hover_surface))
                        .border_color(rgb(accent_hex).opacity(0.62))
                        .shadow(transport_glow_shadows(accent_hex, 0.45))
                })
                .active(move |s| s.bg(rgb(blend_hex(skip_hover_surface, accent_hex, 0.22))))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.transport_action("next", cx);
                }))
                .child(render_skip_icon(true, skip_fg, m.skip_icon_sz)),
        )
        .child(
            div()
                .id(m.id_repeat)
                .size(m.repeat_btn_sz)
                .rounded_full()
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .bg(if repeat_active {
                    rgb(accent_hex).opacity(0.18)
                } else if is_hero {
                    rgb(0x000000).opacity(0.0)
                } else {
                    rgb(skip_surface).opacity(0.55)
                })
                .when(!is_hero, |el| {
                    el.border_1().border_color(if repeat_active {
                        rgb(accent_hex).opacity(0.60)
                    } else {
                        theme.border()
                    })
                })
                .hover(move |s| {
                    if is_hero {
                        s.bg(rgb(hover_tint).opacity(0.09))
                            .shadow(transport_glow_shadows(accent_hex, 0.35))
                    } else {
                        s.bg(rgb(skip_hover_surface))
                            .border_color(rgb(accent_hex).opacity(0.65))
                            .shadow(transport_glow_shadows(accent_hex, 0.40))
                    }
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.cycle_repeat(cx);
                }))
                .child(render_repeat_icon(repeat_fg, m.repeat_icon_sz))
                .children((repeat_mode == RepeatMode::Track).then(|| {
                    div()
                        .absolute()
                        .bottom(px(if is_hero { 3.0 } else { 2.0 }))
                        .right(px(if is_hero { 5.0 } else { 4.0 }))
                        .text_size(px(9.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(accent_hex))
                        .child("1")
                })),
        )
        .child(
            div()
                .id(m.id_autoplay)
                .size(m.repeat_btn_sz)
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .bg(if autoplay_active {
                    rgb(accent_hex).opacity(0.18)
                } else if is_hero {
                    rgb(0x000000).opacity(0.0)
                } else {
                    rgb(skip_surface).opacity(0.55)
                })
                .when(!is_hero, |el| {
                    el.border_1().border_color(if autoplay_active {
                        rgb(accent_hex).opacity(0.60)
                    } else {
                        theme.border()
                    })
                })
                .hover(move |s| {
                    if is_hero {
                        s.bg(rgb(hover_tint).opacity(0.09))
                            .shadow(transport_glow_shadows(accent_hex, 0.35))
                    } else {
                        s.bg(rgb(skip_hover_surface))
                            .border_color(rgb(accent_hex).opacity(0.65))
                            .shadow(transport_glow_shadows(accent_hex, 0.40))
                    }
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_autoplay(cx);
                }))
                .child(render_autoplay_icon(autoplay_fg, m.repeat_icon_sz)),
        )
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::{
        AudioCodec, BitPerfectPolicy, DeviceCapabilities, PlaybackState, QueueOwnership,
        RendererKind, Track, ZoneKind,
    };

    fn make_queue_item(id: &str, title: &str, dur_ms: u64) -> QueueItem {
        QueueItem {
            id: format!("q-{id}"),
            added_at: 0,
            auto_queued: false,
            auto_reason: None,
            track: Track {
                id: id.into(),
                album_id: Some("alb-1".into()),
                album_title: Some("Album".into()),
                artist_id: Some("art-1".into()),
                artist_name: Some("Artist".into()),
                title: title.into(),
                track_number: Some(1),
                disc_number: Some(1),
                duration_ms: dur_ms,
                composer: None,
                genre: None,
                year: Some(2025),
                codec: AudioCodec::Flac,
                sample_rate: 44_100,
                bit_depth: 16,
                channels: 2,
                file_path: format!("/music/{id}.flac"),
                file_size_bytes: 1_000_000,
                artwork_id: None,
                created_at: 0,
            },
        }
    }

    fn make_zone(queue: &[QueueItem], idx: usize, status: PlaybackStatus, pos_ms: u64) -> Zone {
        Zone {
            id: "zone-1".into(),
            name: "Living Room".into(),
            kind: ZoneKind::SingleRenderer,
            device_id: "dev-1".into(),
            renderer_kind: RendererKind::OpenHome,
            queue_ownership: QueueOwnership::ServerOwned,
            bit_perfect_policy: BitPerfectPolicy::default(),
            capabilities: DeviceCapabilities::default(),
            state: PlaybackState {
                status,
                current_track: queue.get(idx).map(|q| q.track.clone()),
                current_queue_index: queue.get(idx).map(|_| idx),
                position_ms: pos_ms,
                duration_ms: queue.get(idx).map(|q| q.track.duration_ms).unwrap_or(0),
                hardware_volume: None,
                muted: false,
                repeat_mode: RepeatMode::Off,
                shuffle: false,
                autoplay: false,
                signal_path: None,
                last_error: None,
            },
            queue_len: queue.len(),
            group: None,
            member_of_group_id: None,
        }
    }

    #[test]
    fn poll_guard_blocks_overwrites_during_in_flight_transport_ops() {
        // Matching epoch with zero in-flight ops is safe to apply.
        assert!(should_apply_live_zone_poll(12, 12, 0));
        // Even if a poll started at the latest epoch, an in-flight RPC must block it from
        // overwriting optimistic track state with pre-transition server snapshots.
        assert!(!should_apply_live_zone_poll(12, 12, 1));
        assert!(!should_apply_live_zone_poll(12, 12, 2));
        // Stale epoch is always discarded.
        assert!(!should_apply_live_zone_poll(13, 12, 0));

        // Regression: periodic timer poll starts while Next/Previous RPC is still in flight
        // and arrives *after* the RPC finishes. Bumping epoch on settle rejects that stale poll
        // so the UI never flashes next -> current -> next (or prev -> current -> prev).
        let mut epoch = 10u64;
        let mut in_flight = 0usize;
        let pre_click_poll_epoch = epoch;

        let op1_epoch = record_transport_op_begin(&mut epoch, &mut in_flight);
        assert_eq!((op1_epoch, in_flight), (11, 1));
        let mid_flight_timer_poll_epoch = epoch;

        // Second rapid Next click overlaps the first.
        let op2_epoch = record_transport_op_begin(&mut epoch, &mut in_flight);
        assert_eq!((op2_epoch, in_flight), (12, 2));
        let second_mid_flight_poll_epoch = epoch;

        // First op settles while second is still running: must not trigger refresh yet.
        assert!(!record_transport_op_finish(&mut epoch, &mut in_flight));
        assert_eq!(in_flight, 1);
        assert!(!should_apply_live_zone_poll(
            epoch,
            second_mid_flight_poll_epoch,
            in_flight
        ));

        // Last op settles: in_flight drops to 0 and epoch bumps so every pre-settle poll is stale.
        assert!(record_transport_op_finish(&mut epoch, &mut in_flight));
        assert_eq!((epoch, in_flight), (13, 0));
        assert!(!should_apply_live_zone_poll(
            epoch,
            pre_click_poll_epoch,
            in_flight
        ));
        assert!(!should_apply_live_zone_poll(
            epoch,
            mid_flight_timer_poll_epoch,
            in_flight
        ));
        assert!(!should_apply_live_zone_poll(
            epoch,
            second_mid_flight_poll_epoch,
            in_flight
        ));

        // Only a poll started *after* settlement matches the settled epoch and is applied.
        let post_settle_poll_epoch = epoch;
        assert!(should_apply_live_zone_poll(
            epoch,
            post_settle_poll_epoch,
            in_flight
        ));
    }

    #[test]
    fn buffering_keeps_play_pause_icon_active_and_allows_pause() {
        assert!(is_transport_actively_playing(PlaybackStatus::Playing));
        assert!(is_transport_actively_playing(PlaybackStatus::Buffering));
        assert!(!is_transport_actively_playing(PlaybackStatus::Paused));
        assert!(!is_transport_actively_playing(PlaybackStatus::Stopped));

        let queue = vec![make_queue_item("t1", "Song 1", 180_000)];
        let mut zone = make_zone(&queue, 0, PlaybackStatus::Buffering, 0);
        let cmd = apply_optimistic_play_pause(&mut zone, queue.len(), 0);
        assert_eq!(cmd, Some(PlayPauseBackendCmd::Pause));
        assert_eq!(zone.state.status, PlaybackStatus::Paused);

        let resume = apply_optimistic_play_pause(&mut zone, queue.len(), 0);
        assert_eq!(resume, Some(PlayPauseBackendCmd::ResumeOrStart));
        assert_eq!(zone.state.status, PlaybackStatus::Playing);
    }

    #[test]
    fn optimistic_previous_restarts_past_3s_and_double_press_goes_back() {
        let queue = vec![
            make_queue_item("t1", "Song 1", 180_000),
            make_queue_item("t2", "Song 2", 200_000),
            make_queue_item("t3", "Song 3", 210_000),
        ];
        let mut zone = make_zone(&queue, 2, PlaybackStatus::Playing, 14_000);

        // First press at 14s restarts Song 3 in place without changing track title or status.
        let act1 = apply_optimistic_previous(&mut zone, &queue, 14_000, false);
        assert_eq!(act1, PreviousTrackAction::RestartCurrent(2));
        assert_eq!(zone.state.status, PlaybackStatus::Playing);
        assert_eq!(zone.state.current_queue_index, Some(2));
        assert_eq!(
            zone.state.current_track.as_ref().map(|t| t.id.as_str()),
            Some("t3")
        );
        assert_eq!(zone.state.position_ms, 0);

        // Immediate second press jumps straight to Song 2.
        let act2 = apply_optimistic_previous(&mut zone, &queue, 400, true);
        assert_eq!(act2, PreviousTrackAction::GoToIndex(1));
        assert_eq!(zone.state.status, PlaybackStatus::Buffering);
        assert_eq!(zone.state.current_queue_index, Some(1));
        assert_eq!(
            zone.state.current_track.as_ref().map(|t| t.id.as_str()),
            Some("t2")
        );
        assert_eq!(zone.state.position_ms, 0);

        // Within first 3 seconds, single press jumps straight to Song 1.
        zone.state.status = PlaybackStatus::Playing;
        let act3 = apply_optimistic_previous(&mut zone, &queue, 2_500, false);
        assert_eq!(act3, PreviousTrackAction::GoToIndex(0));
        assert_eq!(zone.state.current_queue_index, Some(0));
        assert_eq!(
            zone.state.current_track.as_ref().map(|t| t.id.as_str()),
            Some("t1")
        );
    }

    #[test]
    fn optimistic_next_wraps_last_album_track_to_first() {
        let queue = vec![
            make_queue_item("t1", "Song 1", 180_000),
            make_queue_item("t2", "Song 2", 200_000),
        ];
        let mut zone = make_zone(&queue, 1, PlaybackStatus::Playing, 45_000);
        zone.state.repeat_mode = RepeatMode::Off;

        apply_optimistic_next(&mut zone, &queue);
        assert_eq!(zone.state.status, PlaybackStatus::Buffering);
        assert_eq!(zone.state.current_queue_index, Some(0));
        assert_eq!(
            zone.state.current_track.as_ref().map(|t| t.id.as_str()),
            Some("t1")
        );
        assert_eq!(zone.state.position_ms, 0);
    }

    #[test]
    fn optimistic_seek_clamps_to_duration_and_repeat_cycles() {
        let queue = vec![make_queue_item("t1", "Song 1", 90_000)];
        let mut zone = make_zone(&queue, 0, PlaybackStatus::Playing, 10_000);
        assert_eq!(apply_optimistic_seek(&mut zone, 500_000), 90_000);
        assert_eq!(zone.state.position_ms, 90_000);
        assert_eq!(next_repeat_mode(RepeatMode::Off), RepeatMode::Queue);
        assert_eq!(next_repeat_mode(RepeatMode::Queue), RepeatMode::Track);
        assert_eq!(next_repeat_mode(RepeatMode::Track), RepeatMode::Off);
    }

    #[test]
    fn slider_knob_x_stays_finite_and_in_bounds() {
        for w in [0.0_f32, 4.0, 12.0, 120.0, 480.0] {
            for frac in [-1.0_f32, 0.0, 0.5, 1.0, 2.0, f32::NAN, f32::INFINITY] {
                let x = compute_slider_knob_x(10.0, w, frac, 6.5);
                assert!(x.is_finite());
                assert!(x >= 10.0 && x <= 10.0 + w);
            }
        }
    }

    #[test]
    fn optimistic_next_with_autoplay_at_end_waits_without_flashing_first_track() {
        let queue = vec![
            make_queue_item("t1", "Song 1", 180_000),
            make_queue_item("t2", "Song 2", 200_000),
        ];
        let mut zone = make_zone(&queue, 1, PlaybackStatus::Playing, 45_000);
        zone.state.repeat_mode = RepeatMode::Off;
        zone.state.autoplay = true;

        apply_optimistic_next(&mut zone, &queue);
        assert_eq!(zone.state.status, PlaybackStatus::Buffering);
        // Must NOT flash track 0 ("t1") while waiting for backend Autoplay recommendations.
        assert_eq!(zone.state.current_queue_index, Some(1));
        assert_eq!(
            zone.state.current_track.as_ref().map(|t| t.id.as_str()),
            Some("t2")
        );
        assert_eq!(zone.state.position_ms, 0);
    }
}
