//! VU meters and visualizers for the Now Playing view.
//!
//! Measurements come directly from passive read-only PCM analysis in `resonance-audio`,
//! either via the live local DAC tap or a position-synchronized server-side timeline
//! for remote network streamers.

use gpui_kit::component::{h_flex, v_flex};
use crate::ui_prelude::*;
use resonance_core::{ArtworkPalette, AudioMeterSnapshot};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;

use crate::theme::{
    ResonanceGuiTheme, blend_hex, contrast_ratio, parse_hex_color, relative_luminance,
};

/// Keep a custom stroke/filament color when it meets legible contrast against `bg_hex`
/// (>= 2.6:1); otherwise fall back to `fallback_hex` so switching from a light dial face
/// (such as Vintage Cream's dark ink) to a frameless dark-background meter never leaves
/// needles or scales invisible.
fn visible_meter_color(bg_hex: u32, chosen_hex: u32, fallback_hex: u32) -> u32 {
    if contrast_ratio(bg_hex, chosen_hex) >= 2.6 {
        chosen_hex
    } else {
        fallback_hex
    }
}

/// Selectable VU meter / visualizer styles available in the Now Playing Stage and Theme Studio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VuStyle {
    /// Luminous frameless dual-arc analog VU meters tinted by album art.
    #[default]
    AnalogNeedle,
    /// Sculpted horology-inspired dual-needle chronograph VU gauges with peak ghost needle.
    ClassicDomeVu,
    /// Warm vacuum-tube filament-lit VU arcs with counter-balanced ruby needles.
    WarmAmberVu,
    /// Nordic-minimalist floating twin arcs with decoupled beam pointers and live format readout.
    MinimalistArcVu,
    /// Bottom-lit frosted prism-glass stereo VU meters with dual RMS and Peak-Hold needles.
    DualNeedleGlass,
    /// High-density harmonic filaments with rising aurora embers and soft floor sheen.
    ParticleSpectrum,
    /// Intensity-scaled glowing harmonic orb matrix with gliding peak-trail dashes.
    DotMatrixSpectrum,
    /// Broadcast studio segmented LED ladders with floating peak-hold markers.
    StudioLed,
    /// 48-band mirrored ambient spectrum analyzer tinted by album art or custom colors.
    SpectrumBars,
    /// Dual-trace phosphor stereo oscilloscope with soft edge dissolution.
    Oscilloscope,
    /// Hidden for distraction-free listening.
    Off,
}

impl VuStyle {
    pub const ALL: [Self; 11] = [
        Self::AnalogNeedle,
        Self::ClassicDomeVu,
        Self::WarmAmberVu,
        Self::MinimalistArcVu,
        Self::DualNeedleGlass,
        Self::ParticleSpectrum,
        Self::DotMatrixSpectrum,
        Self::StudioLed,
        Self::SpectrumBars,
        Self::Oscilloscope,
        Self::Off,
    ];

    /// All visible visualizer styles in cycle order (excludes `Off`).
    pub const ACTIVE: [Self; 10] = [
        Self::AnalogNeedle,
        Self::ClassicDomeVu,
        Self::WarmAmberVu,
        Self::MinimalistArcVu,
        Self::DualNeedleGlass,
        Self::ParticleSpectrum,
        Self::DotMatrixSpectrum,
        Self::StudioLed,
        Self::SpectrumBars,
        Self::Oscilloscope,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::AnalogNeedle => "Luminous Arc",
            Self::ClassicDomeVu => "Chronograph VU",
            Self::WarmAmberVu => "Tube Glow",
            Self::MinimalistArcVu => "Horizon VU",
            Self::DualNeedleGlass => "Prism Glass",
            Self::ParticleSpectrum => "Aurora Filaments",
            Self::DotMatrixSpectrum => "Harmonic Matrix",
            Self::StudioLed => "Studio LED",
            Self::SpectrumBars => "Mirror Spectrum",
            Self::Oscilloscope => "Oscilloscope",
            Self::Off => "Off",
        }
    }

    /// True for VU styles that render a dial face/glass pane driven by [`crate::theme::AnalogFacePreset`].
    /// Frameless styles (`Horizon VU`, `Tube Glow`) and non-analog styles intentionally return `false`.
    pub fn supports_analog_face_presets(self) -> bool {
        matches!(
            self,
            Self::AnalogNeedle | Self::ClassicDomeVu | Self::DualNeedleGlass
        )
    }

    pub fn next_active(self) -> Self {
        let idx = Self::ACTIVE
            .iter()
            .position(|&s| s == self)
            .map(|i| (i + 1) % Self::ACTIVE.len())
            .unwrap_or(0);
        Self::ACTIVE[idx]
    }

    pub fn prev_active(self) -> Self {
        let idx = Self::ACTIVE
            .iter()
            .position(|&s| s == self)
            .map(|i| (i + Self::ACTIVE.len() - 1) % Self::ACTIVE.len())
            .unwrap_or(0);
        Self::ACTIVE[idx]
    }
}

/// Produce the displayable meter snapshot strictly from measured PCM data.
///
/// Never fabricates synthetic meter movement during playback: quiet passages and
/// digital silence stay accurately near the resting floor.
pub fn resolve_display_meters(
    raw: &AudioMeterSnapshot,
    is_playing: bool,
    _position_ms: u64,
    _anim_secs: f32,
) -> (AudioMeterSnapshot, bool) {
    if !is_playing {
        return (AudioMeterSnapshot::default(), false);
    }
    (raw.clone(), raw.live_hardware_tap)
}

/// Meter snapshot for Theme Studio styling preview: uses real live measurements
/// whenever audio is playing, and a gentle demo sweep only when idle.
pub fn preview_meters_for_studio(
    raw: &AudioMeterSnapshot,
    is_playing: bool,
    anim_secs: f32,
) -> (AudioMeterSnapshot, bool) {
    if is_playing {
        return (raw.clone(), raw.live_hardware_tap);
    }

    let t = anim_secs * 0.45;
    let norm_l = (0.46 + 0.24 * (t * 2.1).sin() + 0.12 * (t * 4.3).cos()).clamp(0.08, 0.88);
    let norm_r = (0.46 + 0.23 * (t * 2.1 + 0.4).sin() + 0.12 * (t * 4.5 + 0.8).cos()).clamp(0.08, 0.88);
    let left_rms_db = -36.0 + norm_l * 30.0;
    let right_rms_db = -36.0 + norm_r * 30.0;
    let left_peak_db = (left_rms_db + 3.8).min(-1.0);
    let right_peak_db = (right_rms_db + 3.6).min(-1.0);

    let mut spectrum_bands = Vec::with_capacity(24);
    for i in 0..24 {
        let f = i as f32 / 23.0;
        let tilt = 1.0 - f * 0.42;
        let wave = 0.48
            + 0.26 * (t * (2.0 + i as f32 * 0.35) + i as f32 * 0.7).sin()
            + 0.14 * (t * (4.6 + i as f32 * 0.18) + i as f32 * 1.2).cos();
        spectrum_bands.push((wave * tilt * (0.5 + 0.5 * norm_l)).clamp(0.04, 0.90));
    }

    let mut waveform_left = Vec::with_capacity(48);
    let mut waveform_right = Vec::with_capacity(48);
    for i in 0..48 {
        let p = (i as f32 / 48.0) * PI * 4.0;
        let env = (0.30 + 0.50 * norm_l) * (0.65 + 0.35 * ((i as f32 / 47.0) * PI).sin());
        let sl = (p + t * 5.0).sin() * 0.6 + (p * 2.0 - t * 3.0).sin() * 0.25;
        let sr = (p + t * 5.0 + 0.45).sin() * 0.6 + (p * 2.0 - t * 3.2 + 0.7).sin() * 0.25;
        waveform_left.push((sl * env).clamp(-0.90, 0.90));
        waveform_right.push((sr * env).clamp(-0.90, 0.90));
    }

    (
        AudioMeterSnapshot {
            left_rms_db,
            right_rms_db,
            left_peak_db,
            right_peak_db,
            left_peak_hold_db: (left_peak_db + 1.0).min(-0.4),
            right_peak_hold_db: (right_peak_db + 1.0).min(-0.4),
            spectrum_bands,
            waveform_left,
            waveform_right,
            live_hardware_tap: false,
        },
        false,
    )
}

fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

/// Extract `(ox, oy, w, h)` only when all four values are finite and meet minimum dimensions,
/// preventing `NaN`/`Inf` coordinates from ever reaching `lyon_path`'s finite assertions.
pub(crate) fn finite_canvas_bounds(
    bounds: Bounds<Pixels>,
    min_w: f32,
    min_h: f32,
) -> Option<(f32, f32, f32, f32)> {
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    if ox.is_finite() && oy.is_finite() && w.is_finite() && h.is_finite() && w >= min_w && h >= min_h {
        Some((ox, oy, w, h))
    } else {
        None
    }
}

/// Evaluate `sin(frac * PI)^exp` safely without ever producing `NaN` when `frac == 1.0`
/// (in `f32`, `sin(PI)` is slightly negative: `-8.74e-8`).
pub(crate) fn sine_window_pow(frac: f32, exp: f32) -> f32 {
    let f = finite_or(frac, 0.0).clamp(0.0, 1.0);
    let e = finite_or(exp, 1.0).max(0.0);
    (f * PI).sin().max(0.0).powf(e)
}

/// Convert dBFS (`-60..0`) into a normalized `0.0..1.0` meter deflection using calibrated VU scaling.
pub(crate) fn db_to_vu_norm(db: f32) -> f32 {
    if !db.is_finite() {
        return 0.0;
    }
    let clamped = db.clamp(-48.0, 0.0);
    let lin = ((clamped + 48.0) / 48.0).clamp(0.0, 1.0);
    lin.powf(1.85).clamp(0.0, 1.0)
}

fn hex_or(s: &str, fallback: u32) -> u32 {
    parse_hex_color(s).unwrap_or(fallback)
}

/// Parameters for a GPU-rendered loading spinner, using named fields so animation phase
/// and pixel diameter cannot be accidentally transposed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SpinnerSpec {
    pub phase_secs: f32,
    pub color_hex: u32,
    pub size_px: f32,
}

impl SpinnerSpec {
    pub const MIN_SIZE_PX: f32 = 8.0;
    pub const MAX_SIZE_PX: f32 = 64.0;

    pub fn clamped_size_px(&self) -> f32 {
        if self.size_px.is_finite() {
            self.size_px.clamp(Self::MIN_SIZE_PX, Self::MAX_SIZE_PX)
        } else {
            16.0
        }
    }
}

/// Smooth GPU-rendered rotating arc spin wheel (for loading lyrics, metadata enrichment, etc.).
pub fn render_spinner(spec: SpinnerSpec) -> AnyElement {
    let start_rad = finite_or(spec.phase_secs, 0.0).rem_euclid(86_400.0) * 5.2;
    let sweep_rad = PI * 1.45;
    let size_px = spec.clamped_size_px();
    let color_hex = spec.color_hex;

    div()
        .size(px(size_px))
        .flex_shrink_0()
        .child(
            canvas(
                move |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 4.0, 4.0) else {
                        return;
                    };
                    let cx = ox + w * 0.5;
                    let cy = oy + h * 0.5;
                    let radius = (w.min(h) * 0.5 - 2.0).max(3.0);

                    // Faint circular track ring
                    let mut track = PathBuilder::stroke(px(2.0));
                    let steps = 28;
                    for i in 0..=steps {
                        let a = (i as f32 / steps as f32) * PI * 2.0;
                        let p = point(px(cx + radius * a.cos()), px(cy + radius * a.sin()));
                        if i == 0 {
                            track.move_to(p);
                        } else {
                            track.line_to(p);
                        }
                    }
                    if let Ok(path) = track.build() {
                        window.paint_path(path, rgb(color_hex).opacity(0.18));
                    }

                    // Luminous rotating arc
                    let mut arc = PathBuilder::stroke(px(2.4));
                    let arc_steps = 20;
                    for i in 0..=arc_steps {
                        let a = start_rad + (i as f32 / arc_steps as f32) * sweep_rad;
                        let p = point(px(cx + radius * a.cos()), px(cy + radius * a.sin()));
                        if i == 0 {
                            arc.move_to(p);
                        } else {
                            arc.line_to(p);
                        }
                    }
                    if let Ok(path) = arc.build() {
                        window.paint_path(path, rgb(color_hex));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Render the selected VU meter / visualizer style inside a polished, fully themeable panel.
pub fn render_visualizer_panel(
    style: VuStyle,
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_live_pcm: bool,
    is_playing: bool,
) -> AnyElement {
    if style == VuStyle::Off {
        return div().into_any_element();
    }

    let has_measured_signal = meters.left_rms_db > -59.5
        || meters.right_rms_db > -59.5
        || meters.spectrum_bands.iter().any(|&v| v > 0.001);
    let source_badge = if !is_playing {
        "Standby"
    } else if is_live_pcm {
        "Live PCM"
    } else if has_measured_signal {
        "Synced PCM"
    } else {
        "Preview"
    };

    let body: AnyElement = match style {
        VuStyle::AnalogNeedle => render_analog_vu_pair(meters, palette, theme),
        VuStyle::ClassicDomeVu => {
            render_classic_dome_vu(meters, palette, theme, is_playing, 168.0)
        }
        VuStyle::WarmAmberVu => render_warm_amber_vu(meters, palette, theme, is_playing, 168.0),
        VuStyle::MinimalistArcVu => render_minimalist_arc_vu(
            meters,
            palette,
            theme,
            is_playing,
            168.0,
            Some("FLAC · 24-BIT · 96 KHZ"),
        ),
        VuStyle::DualNeedleGlass => {
            render_prism_glass_vu(meters, palette, theme, is_playing, 168.0)
        }
        VuStyle::ParticleSpectrum => {
            render_particle_spectrum(meters, palette, theme, is_playing, 168.0, 1.2)
        }
        VuStyle::DotMatrixSpectrum => {
            render_dot_matrix_spectrum(meters, palette, theme, is_playing, 168.0, 1.2)
        }
        VuStyle::StudioLed => render_studio_led_meters(meters, palette, theme),
        VuStyle::SpectrumBars => render_spectrum_analyzer(meters, palette, theme),
        VuStyle::Oscilloscope => render_oscilloscope(meters, palette, theme),
        VuStyle::Off => div().into_any_element(),
    };

    let vu = &theme.visualizers;
    let panel_bg = hex_or(&vu.panel_background, 0x0A0B10);
    let panel_opacity = vu.panel_opacity.clamp(0.15, 1.0);
    let accent_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        theme.accent_primary_hex()
    };

    v_flex()
        .w_full()
        .gap_2()
        .p_3()
        .rounded(theme.radius_lg())
        .bg(rgb(panel_bg).opacity(panel_opacity))
        .border_1()
        .border_color(rgb(accent_hex).opacity((theme.surfaces.border_opacity * 0.45).max(0.14)))
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .size(px(7.0))
                                .rounded_full()
                                .bg(if is_playing {
                                    if is_live_pcm {
                                        rgb(theme.success_hex())
                                    } else {
                                        rgb(accent_hex)
                                    }
                                } else {
                                    theme.text_muted()
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(theme.typography.small_font_size))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_primary())
                                .child(style.label()),
                        ),
                )
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(theme.typography.mono_font_size))
                        .text_color(theme.text_muted())
                        .child(source_badge),
                ),
        )
        .child(body)
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Classic Backlit Analog Needle VU Meters (Dual L + R)
// -----------------------------------------------------------------------------

fn render_analog_vu_pair(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    h_flex()
        .w_full()
        .gap_3()
        .child(render_single_analog_vu(
            "L",
            meters.left_rms_db,
            meters.left_peak_hold_db,
            palette,
            theme,
        ))
        .child(render_single_analog_vu(
            "R",
            meters.right_rms_db,
            meters.right_peak_hold_db,
            palette,
            theme,
        ))
        .into_any_element()
}

fn render_single_analog_vu(
    channel_label: &'static str,
    rms_db: f32,
    peak_hold_db: f32,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let vu = &theme.visualizers;
    let needle_norm = db_to_vu_norm(rms_db);
    let peak_norm = db_to_vu_norm(peak_hold_db);
    let is_hot = peak_hold_db > -2.5;

    let bezel_hex = hex_or(&vu.analog_bezel_color, 0x1B1C22);
    let face_top_hex = hex_or(&vu.analog_face_top, 0xFFF1CC);
    let face_bottom_hex = hex_or(&vu.analog_face_bottom, 0xF2C97D);
    let scale_hex = hex_or(&vu.analog_scale_color, 0x2A241B);
    let overload_hex = hex_or(&vu.analog_overload_color, 0xC81E1E);
    let needle_hex = hex_or(&vu.analog_needle_color, 0x181512);
    let peak_marker_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.analog_peak_marker_color, 0x6366F1)
    };
    let glass_tint_alpha = if vu.follow_album_palette { 0.10 } else { 0.0 };
    let glow_hex = palette.glow_hex;

    let db_text = if rms_db <= -59.5 {
        "-∞ dB".to_string()
    } else {
        format!("{:+.1} dB", rms_db)
    };

    v_flex()
        .flex_1()
        .gap_1()
        .p_2()
        .rounded(theme.radius())
        .bg(linear_gradient(
            180.0,
            linear_color_stop(rgb(bezel_hex), 0.0),
            linear_color_stop(rgb(bezel_hex).opacity(0.75), 1.0),
        ))
        .border_1()
        .border_color(theme.border())
        .child(
            // Illuminated meter face
            div()
                .relative()
                .w_full()
                .h(px(112.0))
                .rounded(theme.radius_sm())
                .overflow_hidden()
                .border_1()
                .border_color(rgb(0x090A0D))
                .bg(linear_gradient(
                    180.0,
                    linear_color_stop(rgb(face_top_hex), 0.0),
                    linear_color_stop(rgb(face_bottom_hex), 1.0),
                ))
                .child(
                    // Optional subtle album-art ambient tint across the glass
                    div()
                        .absolute()
                        .inset_0()
                        .bg(rgb(glow_hex).opacity(glass_tint_alpha)),
                )
                .child(
                    // Custom 60fps GPU canvas for graduated arc, ticks, red zone, shadow & glowing needle
                    canvas(
                        move |_bounds, _window, _cx| (),
                        move |bounds, _, window, _cx| {
                            let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 40.0, 30.0) else {
                                return;
                            };

                            let cx = ox + w * 0.5;
                            let cy = oy + h * 1.16;
                            let radius = (w * 0.45).min(h * 0.94);

                            let start_deg = -136.0_f32;
                            let end_deg = -44.0_f32;
                            let zero_deg = start_deg + (end_deg - start_deg) * 0.74;

                            // Scale arc (-20 to 0 VU)
                            let mut main_arc = PathBuilder::stroke(px(2.0));
                            let steps = 28;
                            for i in 0..=steps {
                                let frac = i as f32 / steps as f32;
                                let deg = start_deg + (zero_deg - start_deg) * frac;
                                let rad = deg.to_radians();
                                let p = point(
                                    px(cx + radius * rad.cos()),
                                    px(cy + radius * rad.sin()),
                                );
                                if i == 0 {
                                    main_arc.move_to(p);
                                } else {
                                    main_arc.line_to(p);
                                }
                            }
                            if let Ok(path) = main_arc.build() {
                                window.paint_path(path, rgb(scale_hex));
                            }

                            // Overload arc (0 to +3 VU)
                            let mut red_arc = PathBuilder::stroke(px(3.5));
                            let red_steps = 12;
                            for i in 0..=red_steps {
                                let frac = i as f32 / red_steps as f32;
                                let deg = zero_deg + (end_deg - zero_deg) * frac;
                                let rad = deg.to_radians();
                                let p = point(
                                    px(cx + radius * rad.cos()),
                                    px(cy + radius * rad.sin()),
                                );
                                if i == 0 {
                                    red_arc.move_to(p);
                                } else {
                                    red_arc.line_to(p);
                                }
                            }
                            if let Ok(path) = red_arc.build() {
                                window.paint_path(path, rgb(overload_hex));
                            }

                            // Graduated tick marks along the scale
                            let tick_positions: [(f32, bool, bool); 11] = [
                                (0.00, true, false),
                                (0.14, false, false),
                                (0.28, true, false),
                                (0.42, false, false),
                                (0.54, true, false),
                                (0.64, false, false),
                                (0.74, true, true),  // 0 dB
                                (0.81, false, true),
                                (0.88, true, true),  // +1
                                (0.94, false, true),
                                (1.00, true, true),  // +3
                            ];
                            for (frac, major, is_red) in tick_positions {
                                let deg = start_deg + (end_deg - start_deg) * frac;
                                let rad = deg.to_radians();
                                let inner_r = radius - if major { 9.0 } else { 5.0 };
                                let outer_r = radius + if major { 3.0 } else { 1.0 };
                                let mut tick =
                                    PathBuilder::stroke(px(if major { 1.8 } else { 1.1 }));
                                tick.move_to(point(
                                    px(cx + inner_r * rad.cos()),
                                    px(cy + inner_r * rad.sin()),
                                ));
                                tick.line_to(point(
                                    px(cx + outer_r * rad.cos()),
                                    px(cy + outer_r * rad.sin()),
                                ));
                                if let Ok(path) = tick.build() {
                                    let col = if is_red {
                                        rgb(overload_hex)
                                    } else {
                                        rgb(scale_hex)
                                    };
                                    window.paint_path(path, col);
                                }
                            }

                            // Floating peak-hold marker tick on outer rim
                            if peak_norm > 0.04 {
                                let p_deg = start_deg + (end_deg - start_deg) * peak_norm;
                                let p_rad = p_deg.to_radians();
                                let mut pk = PathBuilder::stroke(px(2.6));
                                pk.move_to(point(
                                    px(cx + (radius - 4.0) * p_rad.cos()),
                                    px(cy + (radius - 4.0) * p_rad.sin()),
                                ));
                                pk.line_to(point(
                                    px(cx + (radius + 6.0) * p_rad.cos()),
                                    px(cy + (radius + 6.0) * p_rad.sin()),
                                ));
                                if let Ok(path) = pk.build() {
                                    let col = if peak_norm > 0.74 {
                                        rgb(overload_hex)
                                    } else {
                                        rgb(peak_marker_hex)
                                    };
                                    window.paint_path(path, col);
                                }
                            }

                            // Soft needle drop-shadow
                            let needle_deg = start_deg + (end_deg - start_deg) * needle_norm;
                            let needle_rad = needle_deg.to_radians();
                            let tip_r = radius + 2.0;
                            let base_r = radius * 0.22;

                            let mut shadow = PathBuilder::stroke(px(3.0));
                            shadow.move_to(point(
                                px(cx + 2.0 + base_r * needle_rad.cos()),
                                px(cy + 2.0 + base_r * needle_rad.sin()),
                            ));
                            shadow.line_to(point(
                                px(cx + 2.0 + tip_r * needle_rad.cos()),
                                px(cy + 2.0 + tip_r * needle_rad.sin()),
                            ));
                            if let Ok(path) = shadow.build() {
                                window.paint_path(path, rgb(0x000000).opacity(0.22));
                            }

                            // Crisp physical meter needle
                            let mut needle = PathBuilder::stroke(px(2.1));
                            needle.move_to(point(
                                px(cx + base_r * needle_rad.cos()),
                                px(cy + base_r * needle_rad.sin()),
                            ));
                            needle.line_to(point(
                                px(cx + tip_r * needle_rad.cos()),
                                px(cy + tip_r * needle_rad.sin()),
                            ));
                            if let Ok(path) = needle.build() {
                                let needle_col = if needle_norm > 0.76 {
                                    rgb(overload_hex)
                                } else {
                                    rgb(needle_hex)
                                };
                                window.paint_path(path, needle_col);
                            }

                            // Bottom semi-circular pivot cap
                            let cap_bounds = Bounds {
                                origin: point(px(cx - 14.0), px(oy + h - 10.0)),
                                size: size(px(28.0), px(14.0)),
                            };
                            window.paint_quad(fill(cap_bounds, rgb(bezel_hex)));
                        },
                    )
                    .size_full(),
                )
                // Scale markings overlay
                .child(
                    h_flex()
                        .absolute()
                        .top(px(6.0))
                        .left(px(10.0))
                        .right(px(10.0))
                        .justify_between()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(scale_hex))
                                .child("-20"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(scale_hex))
                                .child("-7"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(scale_hex))
                                .child("0"),
                        )
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(overload_hex))
                                .child("+3"),
                        ),
                )
                // Vintage "VU" emblem centered inside dial
                .child(
                    div()
                        .absolute()
                        .bottom(px(16.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(scale_hex).opacity(0.85))
                                .child(format!("VU  {channel_label}")),
                        ),
                )
                // Peak overload LED in bottom-right bezel corner
                .child(
                    div()
                        .absolute()
                        .bottom(px(8.0))
                        .right(px(8.0))
                        .size(px(8.0))
                        .rounded_full()
                        .bg(if is_hot {
                            rgb(overload_hex)
                        } else {
                            rgb(overload_hex).opacity(0.28)
                        }),
                ),
        )
        .child(
            h_flex()
                .justify_between()
                .px_1()
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(theme.typography.mono_font_size))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_muted())
                        .child(format!("CH {channel_label}")),
                )
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(theme.typography.mono_font_size))
                        .text_color(theme.text_secondary())
                        .child(db_text),
                ),
        )
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Broadcast Studio Segmented LED Bar Meters (Dual L + R with Peak Hold)
// -----------------------------------------------------------------------------

fn render_studio_led_meters(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let vu = &theme.visualizers;
    let segments = vu.led_segment_count.clamp(12, 48);
    let led_bg = hex_or(&vu.led_background, 0x07080C);
    let low_hex = if vu.follow_album_palette {
        palette.secondary_hex
    } else {
        hex_or(&vu.led_low_color, 0x10B981)
    };
    let mid_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.led_mid_color, 0x84CC16)
    };
    let warm_hex = hex_or(&vu.led_warm_color, 0xF59E0B);
    let peak_hex = hex_or(&vu.led_peak_color, 0xEF4444);
    let peak_hold_hex = hex_or(&vu.led_peak_hold_color, 0xFEF2F2);
    let unlit_opacity = vu.led_unlit_opacity.clamp(0.04, 0.45);

    let render_channel = |label: &'static str, rms_db: f32, peak_db: f32, peak_hold_db: f32| {
        let rms_lit = (db_to_vu_norm(rms_db) * segments as f32).round() as usize;
        let peak_idx = ((db_to_vu_norm(peak_hold_db) * (segments - 1) as f32).round() as usize)
            .min(segments - 1);
        let has_peak = peak_hold_db > -55.0;
        let peak_str = if peak_db <= -59.5 {
            "-∞".to_string()
        } else {
            format!("{:+.1}", peak_db)
        };

        h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .child(
                div()
                    .w(px(22.0))
                    .font_family(theme.mono_font())
                    .text_size(px(theme.typography.mono_font_size))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.text_secondary())
                    .child(label),
            )
            .child(
                h_flex()
                    .flex_1()
                    .gap(px(2.5))
                    .h(px(22.0))
                    .items_center()
                    .children((0..segments).map(|i| {
                        let frac = i as f32 / (segments - 1) as f32;
                        let lit_color = if frac < 0.58 {
                            rgb(low_hex)
                        } else if frac < 0.76 {
                            rgb(mid_hex)
                        } else if frac < 0.89 {
                            rgb(warm_hex)
                        } else {
                            rgb(peak_hex)
                        };
                        let is_peak_cap = has_peak && i == peak_idx;
                        let is_lit = i < rms_lit;

                        div()
                            .flex_1()
                            .h(px(18.0))
                            .rounded(px(2.0))
                            .bg(if is_peak_cap {
                                rgb(peak_hold_hex)
                            } else if is_lit {
                                lit_color
                            } else {
                                lit_color.opacity(unlit_opacity)
                            })
                    })),
            )
            .child(
                div()
                    .w(px(52.0))
                    .font_family(theme.mono_font())
                    .text_size(px(theme.typography.mono_font_size))
                    .text_color(theme.text_muted())
                    .child(format!("{peak_str} dB")),
            )
    };

    v_flex()
        .w_full()
        .gap_2()
        .py_2()
        .px_2()
        .rounded(theme.radius())
        .bg(rgb(led_bg))
        .border_1()
        .border_color(theme.border())
        .child(render_channel(
            "L",
            meters.left_rms_db,
            meters.left_peak_db,
            meters.left_peak_hold_db,
        ))
        .child(render_channel(
            "R",
            meters.right_rms_db,
            meters.right_peak_db,
            meters.right_peak_hold_db,
        ))
        .child(
            // Calibrated dBFS ruler
            h_flex()
                .pl(px(28.0))
                .pr(px(56.0))
                .justify_between()
                .children(["-42", "-30", "-18", "-12", "-6", "-3", "0 dB"].into_iter().map(|m| {
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(theme.typography.mono_font_size))
                        .text_color(if m == "0 dB" {
                            rgb(peak_hex)
                        } else {
                            theme.text_muted()
                        })
                        .child(m)
                })),
        )
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Hi-Res 24-Band Logarithmic Frequency Spectrum Analyzer
// -----------------------------------------------------------------------------

fn render_spectrum_analyzer(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let bands: Vec<f32> = if meters.spectrum_bands.len() >= 24 {
        meters.spectrum_bands[..24].to_vec()
    } else {
        let mut b = meters.spectrum_bands.clone();
        b.resize(24, 0.0);
        b
    };

    let vu = &theme.visualizers;
    let bg_hex = hex_or(&vu.spectrum_background, 0x090B12);
    let bass = if vu.follow_album_palette {
        palette.secondary_hex
    } else {
        hex_or(&vu.spectrum_bass_color, 0x10B981)
    };
    let mid = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.spectrum_mid_color, 0x6366F1)
    };
    let treble = if vu.follow_album_palette {
        palette.glow_hex
    } else {
        hex_or(&vu.spectrum_treble_color, 0x38BDF8)
    };
    let peak_cap = hex_or(&vu.spectrum_peak_cap_color, 0xFFFFFF);
    let gap = vu.spectrum_bar_gap_px.clamp(1.0, 6.0);
    let show_reflection = vu.spectrum_show_reflection;

    v_flex()
        .w_full()
        .gap_1()
        .p_2()
        .rounded(theme.radius())
        .bg(linear_gradient(
            180.0,
            linear_color_stop(rgb(bg_hex), 0.0),
            linear_color_stop(rgb(bg_hex).opacity(0.85), 1.0),
        ))
        .border_1()
        .border_color(rgb(mid).opacity(0.28))
        .child(
            div()
                .w_full()
                .h(px(116.0))
                .child(
                    canvas(
                        move |_bounds, _window, _cx| (),
                        move |bounds, _, window, _cx| {
                            let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 1.0, 1.0)
                            else {
                                return;
                            };
                            let horizon_y = if show_reflection {
                                oy + h * 0.80
                            } else {
                                oy + h * 0.94
                            };
                            let max_bar_h = if show_reflection {
                                h * 0.74
                            } else {
                                h * 0.88
                            };

                            // Subtle horizontal dB reference lines
                            for row in 1..=3 {
                                let y = horizon_y - max_bar_h * (row as f32 / 3.0);
                                let line_bounds = Bounds {
                                    origin: point(px(ox), px(y)),
                                    size: size(px(w), px(1.0)),
                                };
                                window.paint_quad(fill(line_bounds, rgb(0xFFFFFF).opacity(0.06)));
                            }

                            // Horizon line
                            window.paint_quad(fill(
                                Bounds {
                                    origin: point(px(ox), px(horizon_y)),
                                    size: size(px(w), px(1.0)),
                                },
                                rgb(mid).opacity(0.28),
                            ));

                            let count = bands.len();
                            let bar_w =
                                ((w - gap * (count as f32 - 1.0)) / count as f32).max(2.5);

                            for (i, &val) in bands.iter().enumerate() {
                                let mag = val.clamp(0.02, 1.0);
                                let bar_h = (mag * max_bar_h).max(3.0);
                                let x = ox + i as f32 * (bar_w + gap);
                                let top_y = horizon_y - bar_h;

                                let t = i as f32 / (count as f32 - 1.0);
                                let col = if t < 0.45 {
                                    rgb(bass)
                                } else if t < 0.80 {
                                    rgb(mid)
                                } else {
                                    rgb(treble)
                                };

                                // Main column body
                                window.paint_quad(fill(
                                    Bounds {
                                        origin: point(px(x), px(top_y)),
                                        size: size(px(bar_w), px(bar_h)),
                                    },
                                    col.opacity(0.88),
                                ));

                                // Luminous peak cap floating above column
                                window.paint_quad(fill(
                                    Bounds {
                                        origin: point(px(x), px((top_y - 3.5).max(oy))),
                                        size: size(px(bar_w), px(2.5)),
                                    },
                                    rgb(peak_cap).opacity(0.90),
                                ));

                                // Optional mirrored reflection below the horizon
                                if show_reflection {
                                    let refl_h =
                                        (bar_h * 0.24).min(h - (horizon_y - oy) - 1.0).max(1.0);
                                    window.paint_quad(fill(
                                        Bounds {
                                            origin: point(px(x), px(horizon_y + 1.5)),
                                            size: size(px(bar_w), px(refl_h)),
                                        },
                                        col.opacity(0.22),
                                    ));
                                }
                            }
                        },
                    )
                    .size_full(),
                ),
        )
        .child(
            h_flex()
                .justify_between()
                .px_1()
                .children(["32Hz", "125Hz", "500Hz", "2kHz", "8kHz", "18kHz"].into_iter().map(
                    |hz| {
                        div()
                            .font_family(theme.mono_font())
                            .text_size(px(theme.typography.mono_font_size))
                            .text_color(theme.text_muted())
                            .child(hz)
                    },
                )),
        )
        .into_any_element()
}

// -----------------------------------------------------------------------------
// Dual-Trace Phosphor Stereo Oscilloscope
// -----------------------------------------------------------------------------

fn render_oscilloscope(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let left = meters.waveform_left.clone();
    let right = meters.waveform_right.clone();

    let vu = &theme.visualizers;
    let bg_hex = hex_or(&vu.scope_background, 0x060C10);
    let grid_hex = hex_or(&vu.scope_grid_color, 0xFFFFFF);
    let left_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.scope_left_color, 0x6366F1)
    };
    let right_hex = if vu.follow_album_palette {
        palette.secondary_hex
    } else {
        hex_or(&vu.scope_right_color, 0x10B981)
    };
    let core_w = vu.scope_trace_thickness.clamp(1.0, 5.0);
    let glow_w = core_w * 2.8;
    let glow_opacity = vu.scope_glow_opacity.clamp(0.0, 0.75);

    v_flex()
        .w_full()
        .gap_1()
        .p_2()
        .rounded(theme.radius())
        .bg(linear_gradient(
            180.0,
            linear_color_stop(rgb(bg_hex), 0.0),
            linear_color_stop(rgb(bg_hex).opacity(0.85), 1.0),
        ))
        .border_1()
        .border_color(rgb(right_hex).opacity(0.32))
        .child(
            div()
                .w_full()
                .h(px(116.0))
                .child(
                    canvas(
                        move |_bounds, _window, _cx| (),
                        move |bounds, _, window, _cx| {
                            let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 40.0, 20.0) else {
                                return;
                            };
                            let mid_y = oy + h * 0.5;
                            let amp = h * 0.42;

                            // Calibrated CRT graticule grid
                            for frac in [0.25_f32, 0.5, 0.75] {
                                window.paint_quad(fill(
                                    Bounds {
                                        origin: point(px(ox), px(oy + h * frac)),
                                        size: size(px(w), px(1.0)),
                                    },
                                    rgb(grid_hex).opacity(if (frac - 0.5).abs() < 0.01 {
                                        0.16
                                    } else {
                                        0.06
                                    }),
                                ));
                            }
                            for col in 1..8 {
                                let x = ox + w * (col as f32 / 8.0);
                                window.paint_quad(fill(
                                    Bounds {
                                        origin: point(px(x), px(oy)),
                                        size: size(px(1.0), px(h)),
                                    },
                                    rgb(grid_hex).opacity(0.05),
                                ));
                            }

                            let draw_trace =
                                |samples: &[f32], color: Hsla, window: &mut Window| {
                                    if samples.len() < 2 {
                                        return;
                                    }
                                    let n = samples.len() - 1;
                                    let mut glow_path = PathBuilder::stroke(px(glow_w));
                                    let mut core_path = PathBuilder::stroke(px(core_w));
                                    for (i, &s) in samples.iter().enumerate() {
                                        let x = ox + (i as f32 / n as f32) * w;
                                        let y = mid_y - finite_or(s, 0.0).clamp(-1.0, 1.0) * amp;
                                        let pt = point(px(x), px(y));
                                        if i == 0 {
                                            glow_path.move_to(pt);
                                            core_path.move_to(pt);
                                        } else {
                                            glow_path.line_to(pt);
                                            core_path.line_to(pt);
                                        }
                                    }
                                    if glow_opacity > 0.01
                                        && let Ok(p) = glow_path.build()
                                    {
                                        window.paint_path(p, color.opacity(glow_opacity));
                                    }
                                    if let Ok(p) = core_path.build() {
                                        window.paint_path(p, color);
                                    }
                                };

                            draw_trace(&right, rgb(right_hex).into(), window);
                            draw_trace(&left, rgb(left_hex).into(), window);
                        },
                    )
                    .size_full(),
                ),
        )
        .child(
            h_flex()
                .justify_between()
                .px_1()
                .child(
                    h_flex()
                        .gap_3()
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(div().size(px(7.0)).rounded_full().bg(rgb(left_hex)))
                                .child(
                                    div()
                                        .font_family(theme.mono_font())
                                        .text_size(px(theme.typography.mono_font_size))
                                        .text_color(theme.text_secondary())
                                        .child("Left Ch"),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(div().size(px(7.0)).rounded_full().bg(rgb(right_hex)))
                                .child(
                                    div()
                                        .font_family(theme.mono_font())
                                        .text_size(px(theme.typography.mono_font_size))
                                        .text_color(theme.text_secondary())
                                        .child("Right Ch"),
                                ),
                        ),
                )
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(theme.typography.mono_font_size))
                        .text_color(theme.text_muted())
                        .child("Stereo Time-Domain PCM"),
                ),
        )
        .into_any_element()
}

/// Render a frameless VU meter or visualizer over the Now Playing backdrop.
#[allow(clippy::too_many_arguments)]
pub fn render_immersive_visualizer(
    style: VuStyle,
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
    anim_secs: f32,
    format_caption: Option<&str>,
) -> AnyElement {
    if style == VuStyle::Off {
        return div().into_any_element();
    }

    let h = height_px.clamp(120.0, 240.0);
    match style {
        VuStyle::AnalogNeedle => render_immersive_analog_vu(meters, palette, theme, is_playing, h),
        VuStyle::ClassicDomeVu => render_classic_dome_vu(meters, palette, theme, is_playing, h),
        VuStyle::WarmAmberVu => render_warm_amber_vu(meters, palette, theme, is_playing, h),
        VuStyle::MinimalistArcVu => {
            render_minimalist_arc_vu(meters, palette, theme, is_playing, h, format_caption)
        }
        VuStyle::DualNeedleGlass => render_prism_glass_vu(meters, palette, theme, is_playing, h),
        VuStyle::ParticleSpectrum => {
            render_particle_spectrum(meters, palette, theme, is_playing, h, anim_secs)
        }
        VuStyle::DotMatrixSpectrum => {
            render_dot_matrix_spectrum(meters, palette, theme, is_playing, h, anim_secs)
        }
        VuStyle::StudioLed => render_immersive_studio_led(meters, palette, theme, is_playing, h),
        VuStyle::SpectrumBars => render_immersive_spectrum(meters, palette, theme, is_playing, h),
        VuStyle::Oscilloscope => render_immersive_oscilloscope(meters, palette, theme, is_playing, h),
        VuStyle::Off => div().into_any_element(),
    }
}

/// Paint a smooth soft radial bloom using concentric translucent rounded quads.
#[allow(clippy::too_many_arguments)]
pub(crate) fn paint_radial_bloom(
    window: &mut Window,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    color_hex: u32,
    peak_opacity: f32,
    steps: usize,
) {
    if !cx.is_finite()
        || !cy.is_finite()
        || !rx.is_finite()
        || !ry.is_finite()
        || !peak_opacity.is_finite()
        || rx <= 1.0
        || ry <= 1.0
        || peak_opacity <= 0.001
        || steps == 0
    {
        return;
    }
    let layer_alpha = (peak_opacity / steps as f32).clamp(0.002, 0.25);
    for i in 0..steps {
        let frac = 1.0 - (i as f32 / steps as f32);
        let cur_rx = rx * frac.max(0.08);
        let cur_ry = ry * frac.max(0.08);
        // Slightly stronger weight toward the inner core for a natural Gaussian falloff
        let alpha = layer_alpha * (0.45 + 1.15 * (1.0 - frac));
        let bounds = Bounds {
            origin: point(px(cx - cur_rx), px(cy - cur_ry)),
            size: size(px(cur_rx * 2.0), px(cur_ry * 2.0)),
        };
        let corner = cur_rx.min(cur_ry);
        window.paint_quad(
            fill(bounds, rgb(color_hex).opacity(alpha)).corner_radii(Corners::all(px(corner))),
        );
    }
}

/// Style 1 (Immersive): Large, frameless luminous stereo VU arcs melted directly into the stage.
fn render_immersive_analog_vu(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let panel_bg = hex_or(&vu.panel_background, 0x0A0B10);
    let accent_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.analog_peak_marker_color, theme.accent_primary_hex())
    };
    let glow_hex = if vu.follow_album_palette {
        blend_hex(palette.glow_hex, palette.accent_hex, 0.45)
    } else {
        hex_or(&vu.analog_face_top, 0xF59E0B)
    };
    let overload_hex = hex_or(&vu.analog_overload_color, 0xEF4444);
    let needle_hex = if vu.follow_album_palette {
        blend_hex(0xFFFFFF, palette.accent_hex, 0.16)
    } else {
        visible_meter_color(
            panel_bg,
            hex_or(&vu.analog_needle_color, 0xF8FAFC),
            0xF8FAFC,
        )
    };
    let scale_hex = if vu.follow_album_palette {
        blend_hex(0xE2E8F0, palette.accent_hex, 0.18)
    } else {
        visible_meter_color(
            panel_bg,
            hex_or(&vu.analog_scale_color, 0xE2E8F0),
            0xE2E8F0,
        )
    };

    h_flex()
        .w_full()
        .items_center()
        .justify_center()
        .gap_10()
        .child(render_immersive_vu_arc(
            "LEFT",
            meters.left_rms_db,
            meters.left_peak_db,
            accent_hex,
            glow_hex,
            scale_hex,
            needle_hex,
            overload_hex,
            is_playing,
            height_px,
            theme,
        ))
        .child(render_immersive_vu_arc(
            "RIGHT",
            meters.right_rms_db,
            meters.right_peak_db,
            accent_hex,
            glow_hex,
            scale_hex,
            needle_hex,
            overload_hex,
            is_playing,
            height_px,
            theme,
        ))
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_immersive_vu_arc(
    channel: &'static str,
    rms_db: f32,
    peak_db: f32,
    accent_hex: u32,
    glow_hex: u32,
    scale_hex: u32,
    needle_hex: u32,
    overload_hex: u32,
    is_playing: bool,
    height_px: f32,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let needle_norm = if is_playing {
        db_to_vu_norm(rms_db)
    } else {
        0.0
    };
    let peak_norm = if is_playing {
        db_to_vu_norm(peak_db)
    } else {
        0.0
    };
    let hot = is_playing && peak_db > -1.5;
    let db_text = if !is_playing || rms_db <= -89.0 {
        "-∞ dB".to_string()
    } else {
        format!("{rms_db:+.1} dB")
    };

    div()
        .flex_1()
        .h(px(height_px))
        .relative()
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 60.0, 50.0) else {
                        return;
                    };

                    let cx = ox + w * 0.5;
                    let cy = oy + h * 1.16;
                    let radius = (w * 0.44).min(h * 0.96);
                    let start_deg: f32 = -134.0;
                    let end_deg: f32 = -46.0;
                    let zero_deg: f32 = start_deg + (end_deg - start_deg) * 0.74;

                    // Soft ambient bloom behind the arc that dissolves smoothly into the stage
                    let bloom_strength = if is_playing {
                        0.15 + needle_norm * 0.14
                    } else {
                        0.08
                    };
                    paint_radial_bloom(
                        window,
                        cx,
                        oy + h * 0.62,
                        w * 0.44,
                        h * 0.58,
                        if hot { overload_hex } else { glow_hex },
                        bloom_strength,
                        14,
                    );

                    // Subtle background arc track
                    let mut bg_arc = PathBuilder::stroke(px(4.5));
                    let total_steps = 40;
                    for i in 0..=total_steps {
                        let frac = i as f32 / total_steps as f32;
                        let deg = start_deg + (end_deg - start_deg) * frac;
                        let rad = deg.to_radians();
                        let p = point(px(cx + radius * rad.cos()), px(cy + radius * rad.sin()));
                        if i == 0 {
                            bg_arc.move_to(p);
                        } else {
                            bg_arc.line_to(p);
                        }
                    }
                    if let Ok(path) = bg_arc.build() {
                        window.paint_path(path, rgb(0xFFFFFF).opacity(0.08));
                    }

                    // Active illuminated sweep along the arc up to needle position
                    if needle_norm > 0.015 {
                        let sweep_steps = 28;
                        let mut glow_arc = PathBuilder::stroke(px(7.0));
                        let mut active_arc = PathBuilder::stroke(px(2.6));
                        for i in 0..=sweep_steps {
                            let frac = (i as f32 / sweep_steps as f32) * needle_norm;
                            let deg = start_deg + (end_deg - start_deg) * frac;
                            let rad = deg.to_radians();
                            let p = point(
                                px(cx + radius * rad.cos()),
                                px(cy + radius * rad.sin()),
                            );
                            if i == 0 {
                                glow_arc.move_to(p);
                                active_arc.move_to(p);
                            } else {
                                glow_arc.line_to(p);
                                active_arc.line_to(p);
                            }
                        }
                        let arc_col = if needle_norm > 0.76 {
                            overload_hex
                        } else {
                            accent_hex
                        };
                        if let Ok(path) = glow_arc.build() {
                            window.paint_path(path, rgb(arc_col).opacity(0.22));
                        }
                        if let Ok(path) = active_arc.build() {
                            window.paint_path(path, rgb(arc_col).opacity(0.88));
                        }
                    }

                    // Overload red zone rim (0 to +3 VU)
                    let mut red_arc = PathBuilder::stroke(px(2.4));
                    let red_steps = 12;
                    for i in 0..=red_steps {
                        let frac = i as f32 / red_steps as f32;
                        let deg = zero_deg + (end_deg - zero_deg) * frac;
                        let rad = deg.to_radians();
                        let p = point(
                            px(cx + (radius + 4.0) * rad.cos()),
                            px(cy + (radius + 4.0) * rad.sin()),
                        );
                        if i == 0 {
                            red_arc.move_to(p);
                        } else {
                            red_arc.line_to(p);
                        }
                    }
                    if let Ok(path) = red_arc.build() {
                        window.paint_path(path, rgb(overload_hex).opacity(0.75));
                    }

                    // Delicate luminous scale ticks
                    let ticks: [(f32, bool, bool); 15] = [
                        (0.00, true, false),
                        (0.08, false, false),
                        (0.16, true, false),
                        (0.24, false, false),
                        (0.32, true, false),
                        (0.40, false, false),
                        (0.48, true, false),
                        (0.56, false, false),
                        (0.64, true, false),
                        (0.74, true, true), // 0 dB
                        (0.80, false, true),
                        (0.85, true, true), // +1
                        (0.90, false, true),
                        (0.95, false, true),
                        (1.00, true, true), // +3
                    ];
                    for (frac, major, is_red) in ticks {
                        let deg = start_deg + (end_deg - start_deg) * frac;
                        let rad = deg.to_radians();
                        let inner_r = radius - if major { 11.0 } else { 6.0 };
                        let outer_r = radius + if major { 3.0 } else { 1.0 };
                        let mut tick = PathBuilder::stroke(px(if major { 1.6 } else { 1.0 }));
                        tick.move_to(point(
                            px(cx + inner_r * rad.cos()),
                            px(cy + inner_r * rad.sin()),
                        ));
                        tick.line_to(point(
                            px(cx + outer_r * rad.cos()),
                            px(cy + outer_r * rad.sin()),
                        ));
                        if let Ok(path) = tick.build() {
                            let col = if is_red {
                                rgb(overload_hex).opacity(if major { 0.85 } else { 0.45 })
                            } else {
                                rgb(scale_hex).opacity(if major { 0.62 } else { 0.28 })
                            };
                            window.paint_path(path, col);
                        }
                    }

                    // Floating peak-hold pip
                    if peak_norm > 0.04 {
                        let p_deg = start_deg + (end_deg - start_deg) * peak_norm;
                        let p_rad = p_deg.to_radians();
                        let mut pk = PathBuilder::stroke(px(2.8));
                        pk.move_to(point(
                            px(cx + (radius - 6.0) * p_rad.cos()),
                            px(cy + (radius - 6.0) * p_rad.sin()),
                        ));
                        pk.line_to(point(
                            px(cx + (radius + 9.0) * p_rad.cos()),
                            px(cy + (radius + 9.0) * p_rad.sin()),
                        ));
                        if let Ok(path) = pk.build() {
                            let col = if peak_norm > 0.74 {
                                rgb(overload_hex)
                            } else {
                                rgb(0xFFFFFF).opacity(0.88)
                            };
                            window.paint_path(path, col);
                        }
                    }

                    // Luminous needle with soft ambient halo + razor-sharp bright core
                    let needle_deg = start_deg + (end_deg - start_deg) * needle_norm;
                    let needle_rad = needle_deg.to_radians();
                    let base_r = radius * 0.30;
                    let tip_r = radius + 6.0;
                    let p0 = point(
                        px(cx + base_r * needle_rad.cos()),
                        px(cy + base_r * needle_rad.sin()),
                    );
                    let p1 = point(
                        px(cx + tip_r * needle_rad.cos()),
                        px(cy + tip_r * needle_rad.sin()),
                    );
                    let needle_col = if needle_norm > 0.76 {
                        overload_hex
                    } else {
                        needle_hex
                    };

                    let mut halo = PathBuilder::stroke(px(7.0));
                    halo.move_to(p0);
                    halo.line_to(p1);
                    if let Ok(path) = halo.build() {
                        window.paint_path(path, rgb(accent_hex).opacity(0.28));
                    }

                    let mut core = PathBuilder::stroke(px(2.2));
                    core.move_to(p0);
                    core.line_to(p1);
                    if let Ok(path) = core.build() {
                        window.paint_path(path, rgb(needle_col).opacity(0.95));
                    }

                    // Subtle glowing pivot dot along the bottom edge
                    let pivot_r = 4.5;
                    let pivot_bounds = Bounds {
                        origin: point(px(cx - pivot_r), px(oy + h - 22.0 - pivot_r)),
                        size: size(px(pivot_r * 2.0), px(pivot_r * 2.0)),
                    };
                    window.paint_quad(
                        fill(pivot_bounds, rgb(accent_hex).opacity(0.55))
                            .corner_radii(Corners::all(px(pivot_r))),
                    );
                },
            )
            .size_full(),
        )
        // Delicate floating scale labels
        .child(
            h_flex()
                .absolute()
                .top(px(4.0))
                .left(px(22.0))
                .right(px(22.0))
                .justify_between()
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.5))
                        .text_color(rgb(scale_hex).opacity(0.55))
                        .child("-20"),
                )
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.5))
                        .text_color(rgb(scale_hex).opacity(0.55))
                        .child("-7"),
                )
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(scale_hex).opacity(0.80))
                        .child("0 dB"),
                )
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(overload_hex).opacity(0.85))
                        .child("+3"),
                ),
        )
        // Clean floating channel & dB readout at bottom
        .child(
            h_flex()
                .absolute()
                .bottom(px(2.0))
                .left_0()
                .right_0()
                .justify_center()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0xFFFFFF).opacity(0.45))
                        .child(channel),
                )
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(11.0))
                        .text_color(if hot {
                            rgb(overload_hex)
                        } else {
                            rgb(scale_hex).opacity(0.75)
                        })
                        .child(db_text),
                ),
        )
        .into_any_element()
}

/// Style 2 (Immersive): Edge-to-edge frameless stereo LED ribbons dissolving smoothly into the stage.
fn render_immersive_studio_led(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let low_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.led_low_color, 0x10B981)
    };
    let mid_hex = if vu.follow_album_palette {
        blend_hex(palette.secondary_hex, palette.glow_hex, 0.4)
    } else {
        hex_or(&vu.led_mid_color, 0x38BDF8)
    };
    let warm_hex = hex_or(&vu.led_warm_color, 0xF59E0B);
    let hot_hex = hex_or(&vu.led_peak_color, 0xEF4444);

    let channel_row = |label: &'static str, rms_db: f32, peak_db: f32| {
        let rms_norm = if is_playing {
            ((rms_db + 54.0) / 54.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let peak_norm = if is_playing {
            ((peak_db + 54.0) / 54.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let db_str = if !is_playing || rms_db <= -89.0 {
            "-∞".to_string()
        } else {
            format!("{rms_db:+.1}")
        };

        h_flex()
            .w_full()
            .items_center()
            .gap_4()
            .child(
                div()
                    .w(px(22.0))
                    .font_family(theme.mono_font())
                    .text_size(px(12.0))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(0xFFFFFF).opacity(0.50))
                    .child(label),
            )
            .child(
                div()
                    .flex_1()
                    .h(px(34.0))
                    .child(
                        canvas(
                            |_bounds, _window, _cx| (),
                            move |bounds, _, window, _cx| {
                                let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 40.0, 8.0)
                                else {
                                    return;
                                };

                                let segments: usize = 44;
                                let gap = 4.0;
                                let seg_w = ((w - gap * (segments as f32 - 1.0)) / segments as f32)
                                    .max(2.0);
                                let bar_h = (h * 0.56).max(10.0);
                                let bar_y = oy + (h - bar_h) * 0.5;
                                let lit_count = (rms_norm * segments as f32).round() as usize;
                                let peak_idx = if peak_norm > 0.02 {
                                    Some(
                                        ((peak_norm * segments as f32).round() as usize)
                                            .clamp(1, segments)
                                            - 1,
                                    )
                                } else {
                                    None
                                };

                                // Subtle horizontal ambient glow behind lit portion
                                if lit_count > 0 {
                                    let active_w = (lit_count as f32) * (seg_w + gap);
                                    paint_radial_bloom(
                                        window,
                                        ox + active_w * 0.55,
                                        oy + h * 0.5,
                                        (active_w * 0.60).max(40.0),
                                        h * 0.95,
                                        if rms_norm > 0.86 { hot_hex } else { low_hex },
                                        0.16,
                                        8,
                                    );
                                }

                                for i in 0..segments {
                                    let frac = i as f32 / (segments - 1) as f32;
                                    let seg_col = if frac < 0.55 {
                                        blend_hex(low_hex, mid_hex, frac / 0.55)
                                    } else if frac < 0.82 {
                                        blend_hex(mid_hex, warm_hex, (frac - 0.55) / 0.27)
                                    } else {
                                        blend_hex(warm_hex, hot_hex, (frac - 0.82) / 0.18)
                                    };
                                    let x = ox + i as f32 * (seg_w + gap);
                                    let is_lit = i < lit_count;
                                    let is_peak = peak_idx == Some(i);

                                    let seg_bounds = Bounds {
                                        origin: point(px(x), px(bar_y)),
                                        size: size(px(seg_w), px(bar_h)),
                                    };
                                    if is_peak {
                                        window.paint_quad(
                                            fill(seg_bounds, rgb(0xFFFFFF).opacity(0.92))
                                                .corner_radii(Corners::all(px(3.0))),
                                        );
                                    } else if is_lit {
                                        window.paint_quad(
                                            fill(seg_bounds, rgb(seg_col).opacity(0.92))
                                                .corner_radii(Corners::all(px(3.0))),
                                        );
                                    } else {
                                        window.paint_quad(
                                            fill(seg_bounds, rgb(0xFFFFFF).opacity(0.055))
                                                .corner_radii(Corners::all(px(3.0))),
                                        );
                                    }
                                }
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(
                div()
                    .w(px(54.0))
                    .flex()
                    .justify_end()
                    .font_family(theme.mono_font())
                    .text_size(px(11.5))
                    .text_color(if peak_db > -1.5 && is_playing {
                        rgb(hot_hex)
                    } else {
                        rgb(0xFFFFFF).opacity(0.55)
                    })
                    .child(format!("{db_str} dB")),
            )
    };

    v_flex()
        .w_full()
        .h(px(height_px))
        .justify_center()
        .gap_3()
        .child(channel_row("L", meters.left_rms_db, meters.left_peak_db))
        .child(channel_row("R", meters.right_rms_db, meters.right_peak_db))
        .child(
            h_flex()
                .w_full()
                .pl(px(38.0))
                .pr(px(70.0))
                .justify_between()
                .children(["-48", "-36", "-24", "-12", "-6", "-3", "0 dB"].into_iter().map(
                    |mark| {
                        div()
                            .font_family(theme.mono_font())
                            .text_size(px(10.0))
                            .text_color(rgb(0xFFFFFF).opacity(0.32))
                            .child(mark)
                    },
                )),
        )
        .into_any_element()
}

/// Style 3 (Immersive): Widescreen, frameless 48-band ambient spectrum with mirrored reflection.
fn render_immersive_spectrum(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let primary_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.spectrum_bass_color, 0x10B981)
    };
    let secondary_hex = if vu.follow_album_palette {
        palette.secondary_hex
    } else {
        hex_or(&vu.spectrum_treble_color, 0x38BDF8)
    };
    let glow_hex = if vu.follow_album_palette {
        palette.glow_hex
    } else {
        hex_or(&vu.spectrum_mid_color, primary_hex)
    };
    let peak_hex = hex_or(&vu.spectrum_peak_cap_color, 0xF8FAFC);

    let raw_bands = if is_playing && !meters.spectrum_bands.is_empty() {
        meters.spectrum_bands.clone()
    } else {
        vec![0.0; 24]
    };

    div()
        .w_full()
        .h(px(height_px))
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 60.0, 40.0) else {
                        return;
                    };

                    let out_bars: usize = 48;
                    let gap = 5.0;
                    let bar_w =
                        ((w - gap * (out_bars as f32 - 1.0)) / out_bars as f32).max(3.0);
                    let horizon_y = oy + h * 0.74;
                    let max_up = h * 0.68;
                    let max_refl = h * 0.22;

                    // Soft ambient energy glow beneath the horizon
                    let avg_energy: f32 =
                        raw_bands.iter().copied().sum::<f32>() / raw_bands.len().max(1) as f32;
                    paint_radial_bloom(
                        window,
                        ox + w * 0.5,
                        horizon_y,
                        w * 0.44,
                        h * 0.45,
                        glow_hex,
                        0.10 + avg_energy * 0.16,
                        12,
                    );

                    // Delicate horizon line fading to transparent at left & right edges
                    let horizon_segs = 32;
                    let seg_span = w / horizon_segs as f32;
                    for s in 0..horizon_segs {
                        let t = (s as f32 + 0.5) / horizon_segs as f32;
                        let edge_fade = sine_window_pow(t, 1.4);
                        let hb = Bounds {
                            origin: point(px(ox + s as f32 * seg_span), px(horizon_y)),
                            size: size(px(seg_span + 0.5), px(1.0)),
                        };
                        window.paint_quad(fill(hb, rgb(0xFFFFFF).opacity(0.11 * edge_fade)));
                    }

                    let src_len = raw_bands.len().max(1);
                    for i in 0..out_bars {
                        let frac = i as f32 / (out_bars - 1) as f32;
                        // Smoothly interpolate from 24 source bands to 48 widescreen bars
                        let src_pos = frac * (src_len.saturating_sub(1)) as f32;
                        let idx0 = (src_pos.floor() as usize).min(src_len - 1);
                        let idx1 = (idx0 + 1).min(src_len - 1);
                        let lerp_t = src_pos - idx0 as f32;
                        let b0 = finite_or(raw_bands.get(idx0).copied().unwrap_or(0.0), 0.0);
                        let b1 = finite_or(raw_bands.get(idx1).copied().unwrap_or(0.0), 0.0);
                        let val = (b0 * (1.0 - lerp_t) + b1 * lerp_t).clamp(0.0, 1.0);

                        // Gentle edge taper so the spectrum melts into the sides
                        let edge_alpha = 0.45 + 0.55 * sine_window_pow(frac, 0.45);
                        let col_hex = blend_hex(primary_hex, secondary_hex, frac);
                        let x = ox + i as f32 * (bar_w + gap);
                        let bar_h = (val * max_up).max(3.0);
                        let top_y = horizon_y - bar_h;
                        let radius = (bar_w * 0.42).min(4.0);

                        // Soft wider ambient halo behind each bar
                        if val > 0.10 {
                            let halo_bounds = Bounds {
                                origin: point(px(x - 2.0), px(top_y - 2.0)),
                                size: size(px(bar_w + 4.0), px(bar_h + 2.0)),
                            };
                            window.paint_quad(
                                fill(halo_bounds, rgb(col_hex).opacity(0.15 * edge_alpha))
                                    .corner_radii(Corners::all(px(radius + 2.0))),
                            );
                        }

                        // Main luminous rising bar
                        let bar_bounds = Bounds {
                            origin: point(px(x), px(top_y)),
                            size: size(px(bar_w), px(bar_h)),
                        };
                        window.paint_quad(
                            fill(bar_bounds, rgb(col_hex).opacity(0.86 * edge_alpha))
                                .corner_radii(Corners::all(px(radius))),
                        );

                        // Floating peak cap
                        if val > 0.08 {
                            let cap_bounds = Bounds {
                                origin: point(px(x), px((top_y - 4.5).max(oy))),
                                size: size(px(bar_w), px(2.5)),
                            };
                            window.paint_quad(
                                fill(cap_bounds, rgb(peak_hex).opacity(0.85 * edge_alpha))
                                    .corner_radii(Corners::all(px(1.5))),
                            );
                        }

                        // Soft downward mirror reflection fading into the dark stage
                        let refl_h = (val * max_refl).max(2.0);
                        let refl_bounds = Bounds {
                            origin: point(px(x), px(horizon_y + 2.0)),
                            size: size(px(bar_w), px(refl_h)),
                        };
                        window.paint_quad(
                            fill(refl_bounds, rgb(col_hex).opacity(0.16 * edge_alpha))
                                .corner_radii(Corners::all(px(radius))),
                        );
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Style 4 (Immersive): Frameless widescreen dual-trace glowing phosphor oscilloscope.
fn render_immersive_oscilloscope(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let left_hex = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.scope_left_color, 0x10B981)
    };
    let right_hex = if vu.follow_album_palette {
        palette.secondary_hex
    } else {
        hex_or(&vu.scope_right_color, 0x38BDF8)
    };
    let glow_hex = if vu.follow_album_palette {
        palette.glow_hex
    } else {
        left_hex
    };
    let left_wave = if is_playing && meters.waveform_left.len() >= 2 {
        meters.waveform_left.clone()
    } else {
        vec![0.0; 64]
    };
    let right_wave = if is_playing && meters.waveform_right.len() >= 2 {
        meters.waveform_right.clone()
    } else {
        vec![0.0; 64]
    };

    div()
        .w_full()
        .h(px(height_px))
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 60.0, 40.0) else {
                        return;
                    };

                    let mid_y = oy + h * 0.5;
                    let amp = h * 0.43;

                    // Soft atmospheric center bloom
                    paint_radial_bloom(
                        window,
                        ox + w * 0.5,
                        mid_y,
                        w * 0.42,
                        h * 0.46,
                        glow_hex,
                        if is_playing { 0.14 } else { 0.06 },
                        12,
                    );

                    // Subtle center zero-line fading smoothly at both ends
                    let segs = 32;
                    let seg_w = w / segs as f32;
                    for s in 0..segs {
                        let t = (s as f32 + 0.5) / segs as f32;
                        let fade = sine_window_pow(t, 1.5);
                        let line_bounds = Bounds {
                            origin: point(px(ox + s as f32 * seg_w), px(mid_y)),
                            size: size(px(seg_w + 0.5), px(1.0)),
                        };
                        window.paint_quad(fill(line_bounds, rgb(0xFFFFFF).opacity(0.09 * fade)));
                    }

                    let draw_layered_trace = |samples: &[f32], col_hex: u32, window: &mut Window| {
                        if samples.len() < 2 {
                            return;
                        }
                        let n = samples.len() - 1;
                        let mut mist = PathBuilder::stroke(px(12.0));
                        let mut glow = PathBuilder::stroke(px(5.0));
                        let mut core = PathBuilder::stroke(px(2.1));

                        for (i, &s) in samples.iter().enumerate() {
                            let frac = i as f32 / n as f32;
                            // Smooth cosine windowing at the extreme left/right 10% so traces melt into edges
                            let window_env = if frac < 0.10 {
                                (frac / 0.10 * (PI * 0.5)).sin()
                            } else if frac > 0.90 {
                                ((1.0 - frac) / 0.10 * (PI * 0.5)).sin()
                            } else {
                                1.0
                            };
                            let x = ox + frac * w;
                            let y = mid_y - (finite_or(s, 0.0).clamp(-1.0, 1.0) * window_env) * amp;
                            let pt = point(px(x), px(y));
                            if i == 0 {
                                mist.move_to(pt);
                                glow.move_to(pt);
                                core.move_to(pt);
                            } else {
                                mist.line_to(pt);
                                glow.line_to(pt);
                                core.line_to(pt);
                            }
                        }

                        if let Ok(p) = mist.build() {
                            window.paint_path(p, rgb(col_hex).opacity(0.11));
                        }
                        if let Ok(p) = glow.build() {
                            window.paint_path(p, rgb(col_hex).opacity(0.32));
                        }
                        if let Ok(p) = core.build() {
                            window.paint_path(p, rgb(col_hex).opacity(0.94));
                        }
                    };

                    draw_layered_trace(&right_wave, right_hex, window);
                    draw_layered_trace(&left_wave, left_hex, window);
                },
            )
            .size_full(),
        )
        .into_any_element()
}


#[derive(Clone, Copy)]
struct ChronographColors {
    bezel_hex: u32,
    face_hex: u32,
    backlight_hex: u32,
    ring_hex: u32,
    accent_hex: u32,
    needle_hex: u32,
    peak_hex: u32,
    hot_hex: u32,
    custom_face: bool,
}

/// Style 5 (Chronograph VU): Original Resonance horology-inspired twin recessed domes with
/// album-art hairline rings, concentric headroom scales, tapered RMS needle + Peak-Hold
/// ghost needle, and a micro digital dB aperture above the jewel pivot.
fn render_classic_dome_vu(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let hot_hex = hex_or(&vu.analog_overload_color, 0xF43F5E);
    let colors = if vu.follow_album_palette {
        let accent_hex = palette.accent_hex;
        let ring_hex = blend_hex(0xC8BFA8, accent_hex, 0.25);
        ChronographColors {
            bezel_hex: ring_hex,
            face_hex: blend_hex(0x1B1C20, palette.surface_hex, 0.28),
            backlight_hex: accent_hex,
            ring_hex,
            accent_hex,
            needle_hex: 0xF8FAFC,
            peak_hex: hot_hex,
            hot_hex,
            custom_face: false,
        }
    } else {
        let face_top = hex_or(&vu.analog_face_top, 0x1E2028);
        let face_bottom = hex_or(&vu.analog_face_bottom, face_top);
        let accent_hex = hex_or(&vu.analog_peak_marker_color, theme.accent_primary_hex());
        ChronographColors {
            bezel_hex: hex_or(&vu.analog_bezel_color, 0x1B1C22),
            face_hex: blend_hex(face_top, face_bottom, 0.35),
            backlight_hex: face_top,
            ring_hex: hex_or(&vu.analog_scale_color, 0xC8BFA8),
            accent_hex,
            needle_hex: hex_or(&vu.analog_needle_color, 0xF8FAFC),
            peak_hex: accent_hex,
            hot_hex,
            custom_face: true,
        }
    };

    h_flex()
        .w_full()
        .items_center()
        .justify_center()
        .gap_10()
        .child(render_chronograph_single(
            "L",
            meters.left_rms_db,
            meters.left_peak_db,
            colors,
            is_playing,
            height_px,
            theme,
        ))
        .child(render_chronograph_single(
            "R",
            meters.right_rms_db,
            meters.right_peak_db,
            colors,
            is_playing,
            height_px,
            theme,
        ))
        .into_any_element()
}

fn render_chronograph_single(
    ch: &'static str,
    rms_db: f32,
    peak_db: f32,
    colors: ChronographColors,
    is_playing: bool,
    height_px: f32,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let ChronographColors {
        bezel_hex,
        face_hex,
        backlight_hex,
        ring_hex,
        accent_hex,
        needle_hex,
        peak_hex,
        hot_hex,
        custom_face,
    } = colors;
    let rms_norm = if is_playing {
        db_to_vu_norm(rms_db)
    } else {
        0.0
    };
    let peak_norm = if is_playing {
        db_to_vu_norm(peak_db)
    } else {
        0.0
    };
    let db_readout = if !is_playing || rms_db <= -89.0 {
        "—.— dB".to_string()
    } else {
        format!("{rms_db:+.1} dB")
    };

    div()
        .flex_1()
        .max_w(px(450.0))
        .h(px(height_px))
        .relative()
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 100.0, 70.0) else {
                        return;
                    };

                    let cx = ox + w * 0.5;
                    let bot_y = oy + h - 4.0;
                    let dome_rx = (w * 0.46).min(h * 1.24);
                    let dome_ry = (h - 10.0).min(dome_rx * 0.84);
                    let arch_base_y = bot_y - 14.0;

                    // Soft external stage halo behind each chronograph
                    paint_radial_bloom(
                        window,
                        cx,
                        oy + h * 0.52,
                        dome_rx * 1.12,
                        dome_ry * 0.96,
                        backlight_hex,
                        if is_playing { 0.14 } else { 0.06 },
                        12,
                    );

                    // Sculpted chamfered dome silhouette
                    let build_arch = |inset: f32| {
                        let rx = (dome_rx - inset).max(10.0);
                        let ry = (dome_ry - inset).max(10.0);
                        let by = bot_y - inset;
                        let chamfer = (18.0 - inset * 0.4).clamp(5.0, 18.0);
                        let mut pb = PathBuilder::fill();
                        let steps = 44;
                        for i in 0..=steps {
                            let theta = PI * (1.0 - i as f32 / steps as f32);
                            let px_x = cx + rx * theta.cos();
                            let px_y = (arch_base_y - (ry - 14.0) * theta.sin()).min(by - chamfer);
                            let pt = point(px(px_x), px(px_y));
                            if i == 0 {
                                pb.move_to(pt);
                            } else {
                                pb.line_to(pt);
                            }
                        }
                        pb.line_to(point(px(cx + rx), px(by - chamfer)));
                        pb.line_to(point(px(cx + rx - chamfer), px(by)));
                        pb.line_to(point(px(cx - rx + chamfer), px(by)));
                        pb.line_to(point(px(cx - rx), px(by - chamfer)));
                        pb.close();
                        pb.build().ok()
                    };

                    // Outer bezel rim
                    if let Some(p) = build_arch(0.0) {
                        window.paint_path(
                            p,
                            rgb(bezel_hex).opacity(if custom_face { 0.94 } else { 0.42 }),
                        );
                    }
                    // Recessed dial face
                    if let Some(p) = build_arch(if custom_face { 3.0 } else { 1.8 }) {
                        window.paint_path(
                            p,
                            rgb(face_hex).opacity(if custom_face { 0.95 } else { 0.88 }),
                        );
                    }
                    if custom_face {
                        paint_radial_bloom(
                            window,
                            cx,
                            oy + h * 0.36,
                            dome_rx * 0.72,
                            dome_ry * 0.56,
                            backlight_hex,
                            0.22,
                            8,
                        );
                    }

                    // Delicate inner luminous accent ring along the arch
                    let mut accent_rim = PathBuilder::stroke(px(1.2));
                    for i in 0..=40 {
                        let theta = PI * (1.0 - i as f32 / 40.0);
                        let pt = point(
                            px(cx + (dome_rx - 5.5) * theta.cos()),
                            px(arch_base_y - (dome_ry - 19.5) * theta.sin()),
                        );
                        if i == 0 {
                            accent_rim.move_to(pt);
                        } else {
                            accent_rim.line_to(pt);
                        }
                    }
                    if let Ok(p) = accent_rim.build() {
                        window.paint_path(p, rgb(accent_hex).opacity(0.36));
                    }

                    // Concentric dual horology scales
                    let pivot_y = bot_y + dome_ry * 0.24;
                    let outer_r = dome_ry * 0.86;
                    let inner_r = outer_r - 13.0;
                    let start_deg: f32 = -132.0;
                    let end_deg: f32 = -48.0;
                    let zero_deg = start_deg + (end_deg - start_deg) * 0.74;

                    // Subtle inner reference arc
                    let mut inner_arc = PathBuilder::stroke(px(0.9));
                    for i in 0..=32 {
                        let deg = start_deg + (end_deg - start_deg) * (i as f32 / 32.0);
                        let rad = deg.to_radians();
                        let pt = point(
                            px(cx + inner_r * rad.cos()),
                            px(pivot_y + inner_r * rad.sin()),
                        );
                        if i == 0 {
                            inner_arc.move_to(pt);
                        } else {
                            inner_arc.line_to(pt);
                        }
                    }
                    if let Ok(p) = inner_arc.build() {
                        window.paint_path(
                            p,
                            if custom_face {
                                rgb(ring_hex).opacity(0.24)
                            } else {
                                rgb(0xFFFFFF).opacity(0.14)
                            },
                        );
                    }

                    // Primary outer scale arc (-24 to 0) + overload headroom zone (0 to +3)
                    let mut main_arc = PathBuilder::stroke(px(1.5));
                    for i in 0..=28 {
                        let deg = start_deg + (zero_deg - start_deg) * (i as f32 / 28.0);
                        let rad = deg.to_radians();
                        let pt = point(
                            px(cx + outer_r * rad.cos()),
                            px(pivot_y + outer_r * rad.sin()),
                        );
                        if i == 0 {
                            main_arc.move_to(pt);
                        } else {
                            main_arc.line_to(pt);
                        }
                    }
                    if let Ok(p) = main_arc.build() {
                        window.paint_path(p, rgb(ring_hex).opacity(0.78));
                    }

                    let mut hot_arc = PathBuilder::stroke(px(3.2));
                    for i in 0..=12 {
                        let deg = zero_deg + (end_deg - zero_deg) * (i as f32 / 12.0);
                        let rad = deg.to_radians();
                        let pt = point(
                            px(cx + outer_r * rad.cos()),
                            px(pivot_y + outer_r * rad.sin()),
                        );
                        if i == 0 {
                            hot_arc.move_to(pt);
                        } else {
                            hot_arc.line_to(pt);
                        }
                    }
                    if let Ok(p) = hot_arc.build() {
                        window.paint_path(p, rgb(hot_hex).opacity(0.88));
                    }

                    // Precision graduated ticks bridging inner & outer arcs
                    let tick_count = 24;
                    for i in 0..=tick_count {
                        let frac = i as f32 / tick_count as f32;
                        let deg = start_deg + (end_deg - start_deg) * frac;
                        let rad = deg.to_radians();
                        let major = i % 4 == 0 || i == 18;
                        let is_hot = frac >= 0.74;
                        let r0 = if major { inner_r } else { outer_r - 6.0 };
                        let r1 = outer_r + if major { 6.0 } else { 2.0 };
                        let mut tk = PathBuilder::stroke(px(if major { 1.5 } else { 0.9 }));
                        tk.move_to(point(px(cx + r0 * rad.cos()), px(pivot_y + r0 * rad.sin())));
                        tk.line_to(point(px(cx + r1 * rad.cos()), px(pivot_y + r1 * rad.sin())));
                        if let Ok(p) = tk.build() {
                            let col = if is_hot {
                                rgb(hot_hex).opacity(if major { 0.92 } else { 0.55 })
                            } else {
                                rgb(ring_hex).opacity(if major { 0.82 } else { 0.42 })
                            };
                            window.paint_path(p, col);
                        }
                    }

                    // Ghost Peak-Hold needle (signature Resonance chronograph feature)
                    let base_r = (pivot_y - (bot_y - 12.0)).max(inner_r * 0.35);
                    let tip_r = outer_r + 10.0;
                    if peak_norm > rms_norm + 0.015 {
                        let p_deg = start_deg + (end_deg - start_deg) * peak_norm;
                        let p_rad = p_deg.to_radians();
                        let mut ghost = PathBuilder::stroke(px(1.4));
                        ghost.move_to(point(
                            px(cx + base_r * p_rad.cos()),
                            px(pivot_y + base_r * p_rad.sin()),
                        ));
                        ghost.line_to(point(
                            px(cx + (tip_r + 2.0) * p_rad.cos()),
                            px(pivot_y + (tip_r + 2.0) * p_rad.sin()),
                        ));
                        if let Ok(p) = ghost.build() {
                            window.paint_path(
                                p,
                                rgb(if peak_norm > 0.74 { hot_hex } else { peak_hex }).opacity(0.72),
                            );
                        }
                    }

                    // Tapered primary RMS needle
                    let n_deg = start_deg + (end_deg - start_deg) * rms_norm;
                    let n_rad = n_deg.to_radians();
                    let p0 = point(
                        px(cx + base_r * n_rad.cos()),
                        px(pivot_y + base_r * n_rad.sin()),
                    );
                    let p1 = point(
                        px(cx + tip_r * n_rad.cos()),
                        px(pivot_y + tip_r * n_rad.sin()),
                    );
                    let mut halo = PathBuilder::stroke(px(5.0));
                    halo.move_to(p0);
                    halo.line_to(p1);
                    if let Ok(p) = halo.build() {
                        window.paint_path(p, rgb(accent_hex).opacity(0.24));
                    }
                    let mut needle = PathBuilder::stroke(px(2.0));
                    needle.move_to(p0);
                    needle.line_to(p1);
                    if let Ok(p) = needle.build() {
                        window.paint_path(
                            p,
                            if rms_norm > 0.76 {
                                rgb(hot_hex)
                            } else {
                                rgb(needle_hex)
                            },
                        );
                    }

                    // Brushed horology jewel pivot cap along bottom edge
                    let cap_r = 9.0;
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(px(cx - cap_r), px(bot_y - cap_r - 2.0)),
                                size: size(px(cap_r * 2.0), px(cap_r + 2.0)),
                            },
                            rgb(ring_hex).opacity(0.55),
                        )
                        .corner_radii(Corners::all(px(cap_r))),
                    );
                    let jewel_r = 4.2;
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(px(cx - jewel_r), px(bot_y - jewel_r - 3.5)),
                                size: size(px(jewel_r * 2.0), px(jewel_r * 2.0)),
                            },
                            rgb(accent_hex),
                        )
                        .corner_radii(Corners::all(px(jewel_r))),
                    );
                },
            )
            .size_full(),
        )
        // Minimalist horology scale numerals
        .child(
            h_flex()
                .absolute()
                .top(px(height_px * 0.14))
                .left(px(52.0))
                .right(px(52.0))
                .justify_between()
                .children(["-24", "-12", "-6", "-3", "0", "+3"].into_iter().map(|lbl| {
                    let is_hot = lbl == "+3";
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(9.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if is_hot {
                            rgb(hot_hex).opacity(0.92)
                        } else {
                            rgb(ring_hex).opacity(0.84)
                        })
                        .child(lbl)
                })),
        )
        // Micro horology wordmark + live digital dB aperture
        .child(
            v_flex()
                .absolute()
                .bottom(px(height_px * 0.22))
                .left_0()
                .right_0()
                .items_center()
                .gap_0p5()
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(8.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(ring_hex).opacity(0.65))
                        .child(format!("RESONANCE  ·  {ch}")),
                )
                .child(
                    div()
                        .px_2()
                        .py(px(1.0))
                        .rounded_sm()
                        .bg(rgb(0x000000).opacity(0.50))
                        .border_1()
                        .border_color(rgb(ring_hex).opacity(0.24))
                        .font_family(theme.mono_font())
                        .text_size(px(9.5))
                        .text_color(rgb(0xF1F5F9).opacity(0.92))
                        .child(db_readout),
                ),
        )
        .into_any_element()
}

#[derive(Clone, Copy)]
struct TubeGlowColors {
    filament_hex: u32,
    ruby_hex: u32,
    needle_hex: u32,
    peak_hex: u32,
}

/// Style 6 (Tube Glow): Original Resonance frameless filament-lit vacuum-tube stereo VU meters
/// where discrete glowing filament segments heat up behind a counter-balanced ruby needle.
fn render_warm_amber_vu(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let panel_bg = hex_or(&vu.panel_background, 0x0A0B10);
    let ruby_hex = hex_or(&vu.analog_overload_color, 0xFB7185);
    let colors = if vu.follow_album_palette {
        TubeGlowColors {
            filament_hex: blend_hex(0xF59E0B, palette.glow_hex, 0.20),
            ruby_hex,
            needle_hex: ruby_hex,
            peak_hex: 0xFEF3C7,
        }
    } else {
        TubeGlowColors {
            filament_hex: visible_meter_color(
                panel_bg,
                hex_or(&vu.analog_face_top, 0xF59E0B),
                0xF59E0B,
            ),
            ruby_hex,
            needle_hex: visible_meter_color(
                panel_bg,
                hex_or(&vu.analog_needle_color, ruby_hex),
                ruby_hex,
            ),
            peak_hex: visible_meter_color(
                panel_bg,
                hex_or(&vu.analog_peak_marker_color, 0xFEF3C7),
                0xFEF3C7,
            ),
        }
    };

    h_flex()
        .w_full()
        .items_center()
        .justify_center()
        .gap_10()
        .child(render_tube_glow_single(
            "CH-L",
            meters.left_rms_db,
            meters.left_peak_db,
            colors,
            is_playing,
            height_px,
            theme,
        ))
        .child(render_tube_glow_single(
            "CH-R",
            meters.right_rms_db,
            meters.right_peak_db,
            colors,
            is_playing,
            height_px,
            theme,
        ))
        .into_any_element()
}

fn render_tube_glow_single(
    ch_label: &'static str,
    rms_db: f32,
    peak_db: f32,
    colors: TubeGlowColors,
    is_playing: bool,
    height_px: f32,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let TubeGlowColors {
        filament_hex,
        ruby_hex,
        needle_hex,
        peak_hex,
    } = colors;
    let rms_norm = if is_playing {
        db_to_vu_norm(rms_db)
    } else {
        0.0
    };
    let peak_norm = if is_playing {
        db_to_vu_norm(peak_db)
    } else {
        0.0
    };

    div()
        .flex_1()
        .h(px(height_px))
        .relative()
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 80.0, 60.0) else {
                        return;
                    };

                    let cx = ox + w * 0.5;
                    let pivot_y = oy + h * 1.24;
                    let radius = (w * 0.48).min(h * 1.02);
                    let start_deg: f32 = -124.0;
                    let end_deg: f32 = -56.0;

                    // Soft warm vacuum-tube radial aura dissolving invisibly into the stage
                    paint_radial_bloom(
                        window,
                        cx,
                        oy + h * 0.56,
                        w * 0.48,
                        h * 0.62,
                        filament_hex,
                        if is_playing {
                            0.18 + rms_norm * 0.14
                        } else {
                            0.10
                        },
                        15,
                    );

                    // Signature Resonance segmented filament arc: segments brighten like heated wire
                    let segs = 28;
                    let deg_span = end_deg - start_deg;
                    let seg_deg = deg_span / segs as f32;
                    for i in 0..segs {
                        let seg_frac = (i as f32 + 0.5) / segs as f32;
                        let a0 = (start_deg + i as f32 * seg_deg + 0.35).to_radians();
                        let a1 = (start_deg + (i + 1) as f32 * seg_deg - 0.35).to_radians();
                        let lit = is_playing && seg_frac <= rms_norm;
                        let is_hot = seg_frac >= 0.74;
                        let seg_col = if is_hot { ruby_hex } else { filament_hex };

                        let mut seg = PathBuilder::stroke(px(if lit { 3.6 } else { 2.0 }));
                        seg.move_to(point(
                            px(cx + radius * a0.cos()),
                            px(pivot_y + radius * a0.sin()),
                        ));
                        seg.line_to(point(
                            px(cx + radius * a1.cos()),
                            px(pivot_y + radius * a1.sin()),
                        ));
                        if let Ok(p) = seg.build() {
                            window.paint_path(
                                p,
                                rgb(seg_col).opacity(if lit { 0.92 } else { 0.20 }),
                            );
                        }

                        // Soft warm halo around lit filament segments
                        if lit {
                            let mut glow = PathBuilder::stroke(px(8.5));
                            glow.move_to(point(
                                px(cx + radius * a0.cos()),
                                px(pivot_y + radius * a0.sin()),
                            ));
                            glow.line_to(point(
                                px(cx + radius * a1.cos()),
                                px(pivot_y + radius * a1.sin()),
                            ));
                            if let Ok(p) = glow.build() {
                                window.paint_path(p, rgb(seg_col).opacity(0.18));
                            }
                        }
                    }

                    // Delicate radial hairline calibration ticks
                    for i in 0..=12 {
                        let frac = i as f32 / 12.0;
                        let deg = start_deg + deg_span * frac;
                        let rad = deg.to_radians();
                        let major = i % 2 == 0;
                        let r0 = radius + 6.0;
                        let r1 = radius + if major { 15.0 } else { 10.0 };
                        let mut tk = PathBuilder::stroke(px(if major { 1.3 } else { 0.9 }));
                        tk.move_to(point(px(cx + r0 * rad.cos()), px(pivot_y + r0 * rad.sin())));
                        tk.line_to(point(px(cx + r1 * rad.cos()), px(pivot_y + r1 * rad.sin())));
                        if let Ok(p) = tk.build() {
                            let col = if frac >= 0.74 { ruby_hex } else { filament_hex };
                            window.paint_path(
                                p,
                                rgb(col).opacity(if major { 0.78 } else { 0.40 }),
                            );
                        }
                    }

                    // Subtle peak pip floating outside the filament ring
                    if peak_norm > 0.04 {
                        let p_rad = (start_deg + deg_span * peak_norm).to_radians();
                        let px_x = cx + (radius + 18.0) * p_rad.cos();
                        let px_y = pivot_y + (radius + 18.0) * p_rad.sin();
                        let pr = 2.6;
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(px_x - pr), px(px_y - pr)),
                                    size: size(px(pr * 2.0), px(pr * 2.0)),
                                },
                                rgb(if peak_norm > 0.74 {
                                    ruby_hex
                                } else {
                                    peak_hex
                                }),
                            )
                            .corner_radii(Corners::all(px(pr))),
                        );
                    }

                    // Counter-balanced luminous needle
                    let n_rad = (start_deg + deg_span * rms_norm).to_radians();
                    let base_r = (pivot_y - (oy + h - 14.0)).max(radius * 0.36);
                    let tip_r = radius + 16.0;
                    let p0 = point(
                        px(cx + base_r * n_rad.cos()),
                        px(pivot_y + base_r * n_rad.sin()),
                    );
                    let p1 = point(
                        px(cx + tip_r * n_rad.cos()),
                        px(pivot_y + tip_r * n_rad.sin()),
                    );

                    let active_needle = if rms_norm > 0.74 { ruby_hex } else { needle_hex };
                    let mut halo = PathBuilder::stroke(px(6.5));
                    halo.move_to(p0);
                    halo.line_to(p1);
                    if let Ok(p) = halo.build() {
                        window.paint_path(p, rgb(active_needle).opacity(0.28));
                    }
                    let mut core = PathBuilder::stroke(px(2.0));
                    core.move_to(p0);
                    core.line_to(p1);
                    if let Ok(p) = core.build() {
                        window.paint_path(p, rgb(blend_hex(active_needle, 0xFFF7ED, 0.35)));
                    }

                    // Glowing filament ring pivot anchor (frameless — no heavy metal cap)
                    let pr = 5.0;
                    let anchor_y = oy + h - 14.0;
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(px(cx - pr - 3.0), px(anchor_y - pr - 3.0)),
                                size: size(px((pr + 3.0) * 2.0), px((pr + 3.0) * 2.0)),
                            },
                            rgb(filament_hex).opacity(0.22),
                        )
                        .corner_radii(Corners::all(px(pr + 3.0))),
                    );
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(px(cx - pr), px(anchor_y - pr)),
                                size: size(px(pr * 2.0), px(pr * 2.0)),
                            },
                            rgb(filament_hex).opacity(0.85),
                        )
                        .corner_radii(Corners::all(px(pr))),
                    );
                },
            )
            .size_full(),
        )
        .child(
            h_flex()
                .absolute()
                .top(px(height_px * 0.08))
                .left(px(30.0))
                .right(px(30.0))
                .justify_between()
                .children(["-24", "-12", "-6", "-3", "0", "+3"].into_iter().map(|lbl| {
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.0))
                        .text_color(if lbl == "+3" {
                            rgb(ruby_hex).opacity(0.88)
                        } else {
                            rgb(filament_hex).opacity(0.76)
                        })
                        .child(lbl)
                })),
        )
        .child(
            div()
                .absolute()
                .bottom(px(height_px * 0.22))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(filament_hex).opacity(0.65))
                        .child(ch_label),
                ),
        )
        .into_any_element()
}

#[derive(Clone, Copy)]
struct HorizonVuColors {
    accent_hex: u32,
    scale_hex: u32,
    needle_hex: u32,
    peak_hex: u32,
    hot_hex: u32,
}

/// Style 7 (Horizon VU): Original Resonance Nordic-minimal floating twin arcs with a trailing
/// translucent sweep ribbon, decoupled outer pointer beam, and centered signal readout.
fn render_minimalist_arc_vu(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
    format_caption: Option<&str>,
) -> AnyElement {
    let dial_h = (height_px - 24.0).max(96.0);
    let vu = &theme.visualizers;
    let panel_bg = hex_or(&vu.panel_background, 0x0A0B10);
    let is_light_panel = relative_luminance(panel_bg) > 0.45;
    let default_scale = if is_light_panel { 0x334155 } else { 0xE2E8F0 };
    let default_needle = if is_light_panel { 0x0F172A } else { 0xFFFFFF };
    let colors = if vu.follow_album_palette {
        HorizonVuColors {
            accent_hex: blend_hex(0xF8FAFC, palette.accent_hex, 0.30),
            scale_hex: default_scale,
            needle_hex: default_needle,
            peak_hex: default_needle,
            hot_hex: 0xFB923C,
        }
    } else {
        let accent_hex = visible_meter_color(
            panel_bg,
            hex_or(&vu.analog_peak_marker_color, theme.accent_primary_hex()),
            theme.accent_primary_hex(),
        );
        HorizonVuColors {
            accent_hex,
            scale_hex: visible_meter_color(
                panel_bg,
                hex_or(&vu.analog_scale_color, default_scale),
                default_scale,
            ),
            needle_hex: visible_meter_color(
                panel_bg,
                hex_or(&vu.analog_needle_color, default_needle),
                default_needle,
            ),
            peak_hex: accent_hex,
            hot_hex: hex_or(&vu.analog_overload_color, 0xFB923C),
        }
    };
    let caption = format_caption
        .map(|s| s.to_string())
        .unwrap_or_else(|| "LIVE".to_string());

    v_flex()
        .w_full()
        .h(px(height_px))
        .items_center()
        .justify_between()
        .child(
            h_flex()
                .w_full()
                .max_w(px(780.0))
                .flex_1()
                .items_center()
                .justify_center()
                .gap_12()
                .child(render_horizon_arc_single(
                    "L",
                    meters.left_rms_db,
                    meters.left_peak_db,
                    colors,
                    is_playing,
                    dial_h,
                    theme,
                ))
                .child(render_horizon_arc_single(
                    "R",
                    meters.right_rms_db,
                    meters.right_peak_db,
                    colors,
                    is_playing,
                    dial_h,
                    theme,
                )),
        )
        .child(
            div()
                .font_family(theme.mono_font())
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(colors.scale_hex).opacity(0.72))
                .child(caption),
        )
        .into_any_element()
}

fn render_horizon_arc_single(
    ch: &'static str,
    rms_db: f32,
    peak_db: f32,
    colors: HorizonVuColors,
    is_playing: bool,
    dial_h: f32,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let HorizonVuColors {
        accent_hex,
        scale_hex,
        needle_hex,
        peak_hex,
        hot_hex,
    } = colors;
    let rms_norm = if is_playing {
        db_to_vu_norm(rms_db)
    } else {
        0.0
    };
    let peak_norm = if is_playing {
        db_to_vu_norm(peak_db)
    } else {
        0.0
    };

    div()
        .flex_1()
        .h(px(dial_h))
        .relative()
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 70.0, 50.0) else {
                        return;
                    };

                    let cx = ox + w * 0.5;
                    let pivot_y = oy + h - 8.0;
                    let radius = (w * 0.43).min(h * 0.78);
                    let start_deg: f32 = -148.0;
                    let end_deg: f32 = -32.0;
                    let deg_span = end_deg - start_deg;

                    // Hairline rail
                    let mut rail = PathBuilder::stroke(px(1.2));
                    for i in 0..=40 {
                        let deg = start_deg + deg_span * (i as f32 / 40.0);
                        let rad = deg.to_radians();
                        let pt = point(
                            px(cx + radius * rad.cos()),
                            px(pivot_y + radius * rad.sin()),
                        );
                        if i == 0 {
                            rail.move_to(pt);
                        } else {
                            rail.line_to(pt);
                        }
                    }
                    if let Ok(p) = rail.build() {
                        window.paint_path(p, rgb(scale_hex).opacity(0.24));
                    }

                    // Translucent trailing energy ribbon sweeping cleanly behind the needle
                    if rms_norm > 0.01 {
                        let mut ribbon = PathBuilder::stroke(px(5.0));
                        let steps = 28;
                        for i in 0..=steps {
                            let frac = (i as f32 / steps as f32) * rms_norm;
                            let rad = (start_deg + deg_span * frac).to_radians();
                            let pt = point(
                                px(cx + (radius - 3.5) * rad.cos()),
                                px(pivot_y + (radius - 3.5) * rad.sin()),
                            );
                            if i == 0 {
                                ribbon.move_to(pt);
                            } else {
                                ribbon.line_to(pt);
                            }
                        }
                        if let Ok(p) = ribbon.build() {
                            let ribbon_col = if rms_norm > 0.76 { hot_hex } else { accent_hex };
                            window.paint_path(p, rgb(ribbon_col).opacity(0.36));
                        }
                    }

                    // Architectural minimal outer ticks (-30, -18, -12, -6, 0, +3)
                    let tick_fracs = [0.00_f32, 0.22, 0.42, 0.58, 0.74, 0.87, 1.00];
                    for frac in tick_fracs {
                        let rad = (start_deg + deg_span * frac).to_radians();
                        let is_hot = frac > 0.75;
                        let mut tk = PathBuilder::stroke(px(1.4));
                        tk.move_to(point(
                            px(cx + (radius + 2.0) * rad.cos()),
                            px(pivot_y + (radius + 2.0) * rad.sin()),
                        ));
                        tk.line_to(point(
                            px(cx + (radius + 8.0) * rad.cos()),
                            px(pivot_y + (radius + 8.0) * rad.sin()),
                        ));
                        if let Ok(p) = tk.build() {
                            window.paint_path(
                                p,
                                if is_hot {
                                    rgb(hot_hex).opacity(0.90)
                                } else {
                                    rgb(scale_hex).opacity(0.68)
                                },
                            );
                        }
                    }

                    // Peak hold micro-dot on the rail
                    if peak_norm > 0.03 {
                        let p_rad = (start_deg + deg_span * peak_norm).to_radians();
                        let pr = 2.4;
                        let px_x = cx + (radius + 11.0) * p_rad.cos();
                        let px_y = pivot_y + (radius + 11.0) * p_rad.sin();
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(px_x - pr), px(px_y - pr)),
                                    size: size(px(pr * 2.0), px(pr * 2.0)),
                                },
                                rgb(if peak_norm > 0.74 { hot_hex } else { peak_hex }),
                            )
                            .corner_radii(Corners::all(px(pr))),
                        );
                    }

                    // Signature decoupled pointer: delicate inner hairline + crisp bright outer beam
                    let n_rad = (start_deg + deg_span * rms_norm).to_radians();
                    let mut stem = PathBuilder::stroke(px(1.0));
                    stem.move_to(point(
                        px(cx + (radius * 0.28) * n_rad.cos()),
                        px(pivot_y + (radius * 0.28) * n_rad.sin()),
                    ));
                    stem.line_to(point(
                        px(cx + (radius - 14.0) * n_rad.cos()),
                        px(pivot_y + (radius - 14.0) * n_rad.sin()),
                    ));
                    if let Ok(p) = stem.build() {
                        window.paint_path(p, rgb(needle_hex).opacity(0.32));
                    }

                    let mut beam = PathBuilder::stroke(px(2.8));
                    beam.move_to(point(
                        px(cx + (radius - 16.0) * n_rad.cos()),
                        px(pivot_y + (radius - 16.0) * n_rad.sin()),
                    ));
                    beam.line_to(point(
                        px(cx + (radius + 8.0) * n_rad.cos()),
                        px(pivot_y + (radius + 8.0) * n_rad.sin()),
                    ));
                    if let Ok(p) = beam.build() {
                        window.paint_path(
                            p,
                            if rms_norm > 0.76 {
                                rgb(hot_hex)
                            } else {
                                rgb(needle_hex)
                            },
                        );
                    }
                },
            )
            .size_full(),
        )
        .child(
            h_flex()
                .absolute()
                .top(px(2.0))
                .left(px(14.0))
                .right(px(14.0))
                .justify_between()
                .children(["-30", "-18", "-12", "-6", "0", "+3"].into_iter().map(|lbl| {
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(9.5))
                        .text_color(if lbl == "+3" {
                            rgb(hot_hex)
                        } else {
                            rgb(scale_hex).opacity(0.68)
                        })
                        .child(lbl)
                })),
        )
        .child(
            div()
                .absolute()
                .bottom(px(8.0))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(scale_hex).opacity(0.52))
                        .child(ch),
                ),
        )
        .into_any_element()
}

#[derive(Clone, Copy)]
struct PrismGlassColors {
    bezel_hex: u32,
    face_top: u32,
    face_bottom: u32,
    scale_hex: u32,
    needle_hex: u32,
    under_bar: u32,
    peak_red: u32,
    custom_face: bool,
    is_light_face: bool,
}

/// Style 8 (Prism Glass): Original Resonance bottom-lit translucent frosted prism-glass stereo VU
/// meters that radiate upward from a glowing under-bar, melt softly into the stage, and drive
/// independent RMS + Peak-Hold needles.
fn render_prism_glass_vu(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let peak_red = hex_or(&vu.analog_overload_color, 0xF43F5E);
    let colors = if vu.follow_album_palette {
        let glass_tint = blend_hex(0x22D3EE, palette.accent_hex, 0.45);
        PrismGlassColors {
            bezel_hex: 0xFFFFFF,
            face_top: glass_tint,
            face_bottom: glass_tint,
            scale_hex: 0xE0F2FE,
            needle_hex: 0xF8FAFC,
            under_bar: blend_hex(0x38BDF8, palette.secondary_hex, 0.40),
            peak_red,
            custom_face: false,
            is_light_face: false,
        }
    } else {
        let face_top = hex_or(&vu.analog_face_top, 0x22D3EE);
        let face_bottom = hex_or(&vu.analog_face_bottom, face_top);
        PrismGlassColors {
            bezel_hex: hex_or(&vu.analog_bezel_color, 0x1B1C22),
            face_top,
            face_bottom,
            scale_hex: hex_or(&vu.analog_scale_color, 0xE0F2FE),
            needle_hex: hex_or(&vu.analog_needle_color, 0xF8FAFC),
            under_bar: hex_or(&vu.analog_peak_marker_color, theme.accent_primary_hex()),
            peak_red,
            custom_face: true,
            is_light_face: relative_luminance(face_top) > 0.45,
        }
    };

    h_flex()
        .w_full()
        .items_center()
        .justify_center()
        .gap_8()
        .child(render_prism_glass_single(
            "LEFT",
            meters.left_rms_db,
            meters.left_peak_db,
            colors,
            is_playing,
            height_px,
            theme,
        ))
        .child(render_prism_glass_single(
            "RIGHT",
            meters.right_rms_db,
            meters.right_peak_db,
            colors,
            is_playing,
            height_px,
            theme,
        ))
        .into_any_element()
}

fn render_prism_glass_single(
    ch: &'static str,
    rms_db: f32,
    peak_db: f32,
    colors: PrismGlassColors,
    is_playing: bool,
    height_px: f32,
    theme: &ResonanceGuiTheme,
) -> AnyElement {
    let PrismGlassColors {
        bezel_hex,
        face_top,
        face_bottom,
        scale_hex,
        needle_hex,
        under_bar,
        peak_red,
        custom_face,
        is_light_face,
    } = colors;
    let rms_norm = if is_playing {
        db_to_vu_norm(rms_db)
    } else {
        0.0
    };
    let peak_norm = if is_playing {
        db_to_vu_norm(peak_db)
    } else {
        0.0
    };
    let hot = is_playing && peak_db > -1.2;

    div()
        .flex_1()
        .max_w(px(460.0))
        .h(px(height_px))
        .relative()
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 100.0, 68.0) else {
                        return;
                    };

                    let pane_h = h - 14.0;
                    let pane_bounds = Bounds {
                        origin: point(px(ox + 4.0), px(oy + 2.0)),
                        size: size(px(w - 8.0), px(pane_h)),
                    };

                    // Bottom-lit frosted prism glass (higher opacity on light enamel presets for ink legibility)
                    let (bot_alpha, top_alpha) = if !custom_face {
                        (0.28, 0.05)
                    } else if is_light_face {
                        (0.90, 0.80)
                    } else {
                        (0.76, 0.44)
                    };
                    let mut pane_quad = fill(
                        pane_bounds,
                        linear_gradient(
                            0.0,
                            linear_color_stop(rgb(face_bottom).opacity(bot_alpha), 0.0),
                            linear_color_stop(rgb(face_top).opacity(top_alpha), 1.0),
                        ),
                    )
                    .corner_radii(Corners::all(px(14.0)));
                    if custom_face {
                        pane_quad = pane_quad
                            .border_widths(Edges::all(px(1.2)))
                            .border_color(rgb(bezel_hex).opacity(0.65));
                    }
                    window.paint_quad(pane_quad);

                    // Soft internal backlight bloom centered near the bottom edge
                    paint_radial_bloom(
                        window,
                        ox + w * 0.5,
                        oy + pane_h * 0.85,
                        w * 0.44,
                        pane_h * 0.65,
                        face_top,
                        if is_playing { 0.24 } else { 0.12 },
                        12,
                    );

                    // Delicate top glass reflection hairline
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(px(ox + 22.0), px(oy + 3.0)),
                                size: size(px((w - 44.0).max(10.0)), px(1.0)),
                            },
                            rgb(0xFFFFFF).opacity(if is_light_face { 0.40 } else { 0.18 }),
                        )
                        .corner_radii(Corners::all(px(0.5))),
                    );

                    // Scale arc
                    let cx = ox + w * 0.5;
                    let pivot_y = oy + pane_h + 14.0;
                    let radius = (w * 0.40).min(pane_h * 0.86);
                    let start_deg: f32 = -134.0;
                    let end_deg: f32 = -46.0;
                    let deg_span = end_deg - start_deg;
                    let zero_deg = start_deg + deg_span * 0.72;

                    // Main crisp glass-etched arc (-20 to 0)
                    let mut arc = PathBuilder::stroke(px(1.6));
                    for i in 0..=30 {
                        let rad = (start_deg + (zero_deg - start_deg) * (i as f32 / 30.0))
                            .to_radians();
                        let pt = point(
                            px(cx + radius * rad.cos()),
                            px(pivot_y + radius * rad.sin()),
                        );
                        if i == 0 {
                            arc.move_to(pt);
                        } else {
                            arc.line_to(pt);
                        }
                    }
                    if let Ok(p) = arc.build() {
                        window.paint_path(p, rgb(scale_hex).opacity(0.76));
                    }

                    // Translucent overload band (0 to +3 dB)
                    let mut red_band = PathBuilder::stroke(px(6.5));
                    for i in 0..=14 {
                        let rad = (zero_deg + (end_deg - zero_deg) * (i as f32 / 14.0))
                            .to_radians();
                        let pt = point(
                            px(cx + (radius + 2.0) * rad.cos()),
                            px(pivot_y + (radius + 2.0) * rad.sin()),
                        );
                        if i == 0 {
                            red_band.move_to(pt);
                        } else {
                            red_band.line_to(pt);
                        }
                    }
                    if let Ok(p) = red_band.build() {
                        window.paint_path(p, rgb(peak_red).opacity(0.84));
                    }

                    // Graduated ticks
                    for i in 0..=16 {
                        let frac = i as f32 / 16.0;
                        let rad = (start_deg + deg_span * frac).to_radians();
                        let major = i % 2 == 0;
                        let is_red = frac >= 0.72;
                        let r0 = radius - 2.0;
                        let r1 = radius + if major { 11.0 } else { 6.0 };
                        let mut tk = PathBuilder::stroke(px(if major { 1.4 } else { 0.9 }));
                        tk.move_to(point(px(cx + r0 * rad.cos()), px(pivot_y + r0 * rad.sin())));
                        tk.line_to(point(px(cx + r1 * rad.cos()), px(pivot_y + r1 * rad.sin())));
                        if let Ok(p) = tk.build() {
                            window.paint_path(
                                p,
                                if is_red {
                                    rgb(peak_red).opacity(0.92)
                                } else {
                                    rgb(scale_hex).opacity(if major { 0.82 } else { 0.45 })
                                },
                            );
                        }
                    }

                    // Dual independent needles:
                    // Peak-Hold needle (moves independently for transient peaks)
                    let base_r = (pivot_y - (oy + pane_h - 8.0)).max(radius * 0.25);
                    let tip_r = radius + 14.0;
                    if is_playing && peak_norm > 0.02 {
                        let p_rad = (start_deg + deg_span * peak_norm).to_radians();
                        let mut p_needle = PathBuilder::stroke(px(1.5));
                        p_needle.move_to(point(
                            px(cx + base_r * p_rad.cos()),
                            px(pivot_y + base_r * p_rad.sin()),
                        ));
                        p_needle.line_to(point(
                            px(cx + (tip_r + 2.0) * p_rad.cos()),
                            px(pivot_y + (tip_r + 2.0) * p_rad.sin()),
                        ));
                        if let Ok(p) = p_needle.build() {
                            window.paint_path(p, rgb(peak_red).opacity(0.88));
                        }
                    }

                    // Primary RMS needle with soft prism halo
                    let n_rad = (start_deg + deg_span * rms_norm).to_radians();
                    let p0 = point(
                        px(cx + base_r * n_rad.cos()),
                        px(pivot_y + base_r * n_rad.sin()),
                    );
                    let p1 = point(
                        px(cx + tip_r * n_rad.cos()),
                        px(pivot_y + tip_r * n_rad.sin()),
                    );
                    let mut halo = PathBuilder::stroke(px(5.5));
                    halo.move_to(p0);
                    halo.line_to(p1);
                    if let Ok(p) = halo.build() {
                        window.paint_path(p, rgb(under_bar).opacity(0.28));
                    }
                    let mut needle = PathBuilder::stroke(px(2.1));
                    needle.move_to(p0);
                    needle.line_to(p1);
                    if let Ok(p) = needle.build() {
                        window.paint_path(p, rgb(needle_hex));
                    }

                    // Signature glowing under-bar illuminating the prism from beneath
                    let bar_w = (w * 0.26).clamp(48.0, 110.0);
                    let bar_y = oy + h - 6.0;
                    paint_radial_bloom(
                        window,
                        cx,
                        bar_y,
                        bar_w * 0.85,
                        10.0,
                        if hot { peak_red } else { under_bar },
                        0.45,
                        8,
                    );
                    let bar_core = if custom_face {
                        blend_hex(under_bar, 0xFFFFFF, 0.40)
                    } else {
                        0xE0F2FE
                    };
                    window.paint_quad(
                        fill(
                            Bounds {
                                origin: point(px(cx - bar_w * 0.5), px(bar_y - 1.8)),
                                size: size(px(bar_w), px(3.6)),
                            },
                            rgb(if hot { peak_red } else { bar_core }).opacity(0.92),
                        )
                        .corner_radii(Corners::all(px(1.8))),
                    );
                },
            )
            .size_full(),
        )
        .child(
            h_flex()
                .absolute()
                .top(px(height_px * 0.14))
                .left(px(40.0))
                .right(px(40.0))
                .justify_between()
                .children(["-20", "-10", "-5", "-2", "0", "+3"].into_iter().map(|lbl| {
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(9.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if lbl == "+3" {
                            rgb(peak_red)
                        } else {
                            rgb(scale_hex).opacity(0.80)
                        })
                        .child(lbl)
                })),
        )
        .child(
            h_flex()
                .absolute()
                .bottom(px(24.0))
                .left_0()
                .right_0()
                .justify_center()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(9.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(scale_hex).opacity(0.72))
                        .child(ch),
                )
                .child(div().size(px(5.0)).rounded_full().bg(if hot {
                    rgb(peak_red)
                } else {
                    rgb(under_bar).opacity(0.75)
                })),
        )
        .into_any_element()
}

/// Style 9 (Aurora Filaments): Original Resonance 64-filament 3-stop album-art aurora spectrum
/// with rising glowing embers, gossamer peak-crest threads, and soft downward floor sheen.
fn render_particle_spectrum(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
    anim_secs: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let c_low = if vu.follow_album_palette {
        blend_hex(palette.dominant_hex, palette.accent_hex, 0.65)
    } else {
        hex_or(&vu.spectrum_bass_color, 0x14B8A6)
    };
    let c_mid = if vu.follow_album_palette {
        palette.accent_hex
    } else {
        hex_or(&vu.spectrum_mid_color, 0x38BDF8)
    };
    let c_high = if vu.follow_album_palette {
        palette.secondary_hex
    } else {
        hex_or(&vu.spectrum_treble_color, 0xA7F3D0)
    };
    let raw_bands = if is_playing && !meters.spectrum_bands.is_empty() {
        meters.spectrum_bands.clone()
    } else {
        vec![0.0; 24]
    };

    div()
        .w_full()
        .h(px(height_px))
        .child(
            canvas(
                |_bounds, _window, _cx| (),
                move |bounds, _, window, _cx| {
                    let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 60.0, 40.0) else {
                        return;
                    };

                    let out_bars: usize = 64;
                    let gap = 5.0;
                    let bar_w =
                        ((w - gap * (out_bars as f32 - 1.0)) / out_bars as f32).clamp(2.2, 5.5);
                    let total_w = out_bars as f32 * bar_w + (out_bars - 1) as f32 * gap;
                    let start_x = ox + (w - total_w) * 0.5;
                    let horizon_y = oy + h * 0.84;
                    let max_bar_h = h * 0.72;
                    let refl_max = h * 0.14;

                    let avg_energy: f32 =
                        raw_bands.iter().copied().sum::<f32>() / raw_bands.len().max(1) as f32;
                    paint_radial_bloom(
                        window,
                        ox + w * 0.45,
                        oy + h * 0.42,
                        w * 0.48,
                        h * 0.55,
                        c_mid,
                        0.10 + avg_energy * 0.16,
                        14,
                    );

                    // Collect crest points to weave a delicate gossamer aurora ridge above the filaments
                    let mut crest_path = PathBuilder::stroke(px(1.1));
                    let src_len = raw_bands.len().max(1);

                    for i in 0..out_bars {
                        let frac = i as f32 / (out_bars - 1) as f32;
                        let src_pos = frac * (src_len.saturating_sub(1)) as f32;
                        let idx0 = (src_pos.floor() as usize).min(src_len - 1);
                        let idx1 = (idx0 + 1).min(src_len - 1);
                        let lerp_t = src_pos - idx0 as f32;
                        let b0 = finite_or(raw_bands.get(idx0).copied().unwrap_or(0.0), 0.0);
                        let b1 = finite_or(raw_bands.get(idx1).copied().unwrap_or(0.0), 0.0);
                        let base_val = b0 * (1.0 - lerp_t) + b1 * lerp_t;
                        let val = base_val.clamp(0.0, 1.0);

                        let x = start_x + i as f32 * (bar_w + gap);
                        let bar_h = (val * max_bar_h).max(2.5);
                        let top_y = horizon_y - bar_h;
                        let edge_fade = 0.42 + 0.58 * sine_window_pow(frac, 0.42);
                        let col = if frac < 0.5 {
                            blend_hex(c_low, c_mid, frac * 2.0)
                        } else {
                            blend_hex(c_mid, c_high, (frac - 0.5) * 2.0)
                        };

                        let crest_pt = point(px(x + bar_w * 0.5), px(top_y - 5.0));
                        if i == 0 {
                            crest_path.move_to(crest_pt);
                        } else {
                            crest_path.line_to(crest_pt);
                        }

                        // Slender luminous filament
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(x), px(top_y)),
                                    size: size(px(bar_w), px(bar_h)),
                                },
                                linear_gradient(
                                    0.0,
                                    linear_color_stop(rgb(col).opacity(0.86 * edge_fade), 0.0),
                                    linear_color_stop(
                                        rgb(blend_hex(col, 0xFFFFFF, 0.72))
                                            .opacity(0.95 * edge_fade),
                                        1.0,
                                    ),
                                ),
                            )
                            .corner_radii(Corners::all(px(bar_w * 0.5))),
                        );

                        // Subtle downward glass-floor sheen
                        let rh = (val * refl_max).max(1.5);
                        window.paint_quad(
                            fill(
                                Bounds {
                                    origin: point(px(x), px(horizon_y + 2.0)),
                                    size: size(px(bar_w), px(rh)),
                                },
                                rgb(col).opacity(0.14 * edge_fade),
                            )
                            .corner_radii(Corners::all(px(bar_w * 0.5))),
                        );

                        if is_playing && val > 0.09 {
                            let safe_t = finite_or(anim_secs, 0.0).rem_euclid(86_400.0);
                            for p_idx in 0..2 {
                                let seed = (i as f32 * 14.37 + p_idx as f32 * 63.91).sin()
                                    * 31847.123;
                                let hash = seed - seed.floor();
                                let life =
                                    (safe_t * (0.48 + hash * 0.65) + hash * 5.0).rem_euclid(1.0);
                                let dy = life * (22.0 + val * 34.0);
                                let dx = ((safe_t * 1.8 + hash * std::f32::consts::TAU).sin()) * 7.5;
                                let px_x = x + bar_w * 0.5 + dx;
                                let px_y = (top_y - 4.0 - dy).max(oy + 2.0);
                                let alpha = ((1.0 - life).max(0.0).powf(1.4)
                                    * val
                                    * 0.85
                                    * edge_fade)
                                    .clamp(0.0, 0.90);
                                let pr = (1.0 + (1.0 - life) * 1.5).max(0.8);
                                window.paint_quad(
                                    fill(
                                        Bounds {
                                            origin: point(px(px_x - pr), px(px_y - pr)),
                                            size: size(px(pr * 2.0), px(pr * 2.0)),
                                        },
                                        rgb(blend_hex(col, 0xFFFFFF, 0.65)).opacity(alpha),
                                    )
                                    .corner_radii(Corners::all(px(pr))),
                                );
                            }
                        }
                    }

                    // Faint gossamer ridge connecting filament peaks
                    if is_playing && let Ok(p) = crest_path.build() {
                        window.paint_path(p, rgb(0xFFFFFF).opacity(0.14));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Style 10 (Harmonic Matrix): Original Resonance 32-column intensity-scaled glowing orb matrix
/// where quiet cells remain delicate pinpoint stars, active peaks blossom into luminous haloed
/// orbs, and horizontal translucent dashes glide cleanly above each peak.
fn render_dot_matrix_spectrum(
    meters: &AudioMeterSnapshot,
    palette: &ArtworkPalette,
    theme: &ResonanceGuiTheme,
    is_playing: bool,
    height_px: f32,
    _anim_secs: f32,
) -> AnyElement {
    let vu = &theme.visualizers;
    let bass_hex = if vu.follow_album_palette {
        blend_hex(palette.accent_hex, 0xA855F7, 0.35)
    } else {
        hex_or(&vu.spectrum_bass_color, 0xA855F7)
    };
    let mid_hex = if vu.follow_album_palette {
        palette.secondary_hex
    } else {
        hex_or(&vu.spectrum_mid_color, 0x38BDF8)
    };
    let treble_hex = if vu.follow_album_palette {
        blend_hex(palette.glow_hex, 0x5EEAD4, 0.40)
    } else {
        hex_or(&vu.spectrum_treble_color, 0x5EEAD4)
    };
    let peak_hex = hex_or(&vu.spectrum_peak_cap_color, 0xF8FAFC);

    let raw_bands = if is_playing && !meters.spectrum_bands.is_empty() {
        meters.spectrum_bands.clone()
    } else {
        vec![0.0; 24]
    };

    let octave_labels = [
        "32 Hz", "64", "125", "250", "500", "1 kHz", "2k", "4k", "8k", "16 kHz",
    ];

    v_flex()
        .w_full()
        .h(px(height_px))
        .gap_1()
        .child(
            div()
                .w_full()
                .flex_1()
                .min_h_0()
                .child(
                    canvas(
                        |_bounds, _window, _cx| (),
                        move |bounds, _, window, _cx| {
                            let Some((ox, oy, w, h)) = finite_canvas_bounds(bounds, 80.0, 40.0) else {
                                return;
                            };

                            let cols: usize = 32;
                            let rows: usize = 11;
                            let col_step = w / cols as f32;
                            let row_step = h / rows as f32;
                            let max_orb_r = (col_step.min(row_step) * 0.38).clamp(3.0, 6.4);
                            let star_r = 1.0_f32;
                            let src_len = raw_bands.len().max(1);

                            paint_radial_bloom(
                                window,
                                ox + w * 0.5,
                                oy + h * 0.68,
                                w * 0.45,
                                h * 0.52,
                                mid_hex,
                                if is_playing { 0.14 } else { 0.04 },
                                12,
                            );

                            for c in 0..cols {
                                let frac = c as f32 / (cols - 1) as f32;
                                let src_pos = frac * (src_len.saturating_sub(1)) as f32;
                                let idx0 = (src_pos.floor() as usize).min(src_len - 1);
                                let idx1 = (idx0 + 1).min(src_len - 1);
                                let lerp_t = src_pos - idx0 as f32;
                                let b0 = finite_or(raw_bands.get(idx0).copied().unwrap_or(0.0), 0.0);
                                let b1 = finite_or(raw_bands.get(idx1).copied().unwrap_or(0.0), 0.0);
                                let val = (b0 * (1.0 - lerp_t) + b1 * lerp_t).clamp(0.0, 1.0);

                                let lit_rows = if is_playing {
                                    (val * (rows - 1) as f32).round() as usize
                                } else {
                                    0
                                };
                                let peak_row = if is_playing && lit_rows > 0 {
                                    Some(lit_rows.min(rows - 1))
                                } else {
                                    None
                                };

                                let col_hex = if frac < 0.5 {
                                    blend_hex(bass_hex, mid_hex, frac * 2.0)
                                } else {
                                    blend_hex(mid_hex, treble_hex, (frac - 0.5) * 2.0)
                                };
                                let edge_fade = 0.48 + 0.52 * sine_window_pow(frac, 0.35);
                                let cx = ox + (c as f32 + 0.5) * col_step;

                                for r in 0..rows {
                                    let cy = oy + h - (r as f32 + 0.5) * row_step;

                                    if peak_row == Some(r) {
                                        // Horizontal gliding peak-trail dash
                                        let dash_w = (max_orb_r * 2.2).min(col_step * 0.72);
                                        let dash_h = 2.4;
                                        window.paint_quad(
                                            fill(
                                                Bounds {
                                                    origin: point(
                                                        px(cx - dash_w * 0.5),
                                                        px(cy - dash_h * 0.5),
                                                    ),
                                                    size: size(px(dash_w), px(dash_h)),
                                                },
                                                rgb(peak_hex).opacity(0.92 * edge_fade),
                                            )
                                            .corner_radii(Corners::all(px(1.2))),
                                        );
                                    } else if r < lit_rows {
                                        // Radius blossoms proportionally toward the live crest
                                        let crest_proximity =
                                            (r as f32 + 1.0) / lit_rows.max(1) as f32;
                                        let orb_r = max_orb_r * (0.64 + 0.36 * crest_proximity);
                                        let orb_col = blend_hex(
                                            col_hex,
                                            0xFFFFFF,
                                            0.28 * (1.0 - crest_proximity),
                                        );

                                        // Soft outer glow halo on upper peak orbs
                                        if crest_proximity > 0.72 {
                                            let hr = orb_r + 3.0;
                                            window.paint_quad(
                                                fill(
                                                    Bounds {
                                                        origin: point(px(cx - hr), px(cy - hr)),
                                                        size: size(px(hr * 2.0), px(hr * 2.0)),
                                                    },
                                                    rgb(col_hex).opacity(0.20 * edge_fade),
                                                )
                                                .corner_radii(Corners::all(px(hr))),
                                            );
                                        }

                                        window.paint_quad(
                                            fill(
                                                Bounds {
                                                    origin: point(px(cx - orb_r), px(cy - orb_r)),
                                                    size: size(px(orb_r * 2.0), px(orb_r * 2.0)),
                                                },
                                                rgb(orb_col).opacity(0.92 * edge_fade),
                                            )
                                            .corner_radii(Corners::all(px(orb_r))),
                                        );
                                    } else {
                                        // Delicate pinpoint star in quiet matrix cells
                                        window.paint_quad(
                                            fill(
                                                Bounds {
                                                    origin: point(px(cx - star_r), px(cy - star_r)),
                                                    size: size(px(star_r * 2.0), px(star_r * 2.0)),
                                                },
                                                rgb(0xFFFFFF).opacity(0.08 * edge_fade),
                                            )
                                            .corner_radii(Corners::all(px(star_r))),
                                        );
                                    }
                                }
                            }
                        },
                    )
                    .size_full(),
                ),
        )
        .child(
            h_flex()
                .w_full()
                .px_2()
                .justify_between()
                .children(octave_labels.into_iter().map(|lbl| {
                    div()
                        .font_family(theme.mono_font())
                        .text_size(px(9.5))
                        .text_color(rgb(0x94A3B8).opacity(0.62))
                        .child(lbl)
                })),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::VuStyle;

    #[test]
    fn vu_style_active_cycle_covers_all_visible_variants_and_wraps() {
        let mut cur = VuStyle::ACTIVE[0];
        let mut seen = Vec::new();
        for _ in 0..VuStyle::ACTIVE.len() {
            assert_ne!(cur, VuStyle::Off);
            seen.push(cur);
            cur = cur.next_active();
        }
        assert_eq!(seen.as_slice(), &VuStyle::ACTIVE);
        assert_eq!(cur, VuStyle::ACTIVE[0]);
        assert_eq!(cur.prev_active(), *VuStyle::ACTIVE.last().unwrap());
    }

    #[test]
    fn vu_style_serde_roundtrip_all_variants() {
        for style in VuStyle::ALL {
            let json = serde_json::to_string(&style).expect("serialize VuStyle");
            let parsed: VuStyle = serde_json::from_str(&json).expect("deserialize VuStyle");
            assert_eq!(parsed, style);
            assert!(!style.label().is_empty());
        }
    }

    #[test]
    fn spinner_spec_clamps_size_and_stays_independent_of_phase() {
        let normal = super::SpinnerSpec {
            phase_secs: 233.0,
            color_hex: 0x38BDF8,
            size_px: 14.0,
        };
        assert_eq!(normal.clamped_size_px(), 14.0);

        let oversized = super::SpinnerSpec {
            phase_secs: 10_000.0,
            color_hex: 0x38BDF8,
            size_px: 233.0,
        };
        assert_eq!(oversized.clamped_size_px(), super::SpinnerSpec::MAX_SIZE_PX);

        let tiny = super::SpinnerSpec {
            phase_secs: 0.0,
            color_hex: 0x38BDF8,
            size_px: 0.5,
        };
        assert_eq!(tiny.clamped_size_px(), super::SpinnerSpec::MIN_SIZE_PX);

        let nan = super::SpinnerSpec {
            phase_secs: 1.0,
            color_hex: 0x38BDF8,
            size_px: f32::NAN,
        };
        assert_eq!(nan.clamped_size_px(), 16.0);
    }

    #[test]
    fn resolve_display_meters_never_fabricates_signal_on_silence() {
        let silent = resonance_core::AudioMeterSnapshot::default();
        let (meters, is_hw) = super::resolve_display_meters(&silent, true, 12_345, 4.2);
        assert!(!is_hw);
        assert!(meters.left_rms_db <= -59.9);
        assert!(meters.right_rms_db <= -59.9);
        assert!(meters.spectrum_bands.iter().all(|&b| b == 0.0));

        // Passing measured network-timeline meters preserves them verbatim while playing
        let quiet_measured = resonance_core::AudioMeterSnapshot {
            left_rms_db: -38.5,
            right_rms_db: -39.0,
            live_hardware_tap: false,
            ..Default::default()
        };
        let (live, is_hw_live) =
            super::resolve_display_meters(&quiet_measured, true, 15_000, 9.0);
        assert!(!is_hw_live);
        assert!((live.left_rms_db - (-38.5)).abs() < 1e-4);

        // Stopping/pausing drops immediately to resting floor
        let (stopped, _) = super::resolve_display_meters(&quiet_measured, false, 15_000, 9.0);
        assert!(stopped.left_rms_db <= -59.9);
    }

    #[test]
    fn db_to_vu_norm_keeps_quiet_passages_low_and_loud_passages_high() {
        assert_eq!(super::db_to_vu_norm(-60.0), 0.0);
        assert_eq!(super::db_to_vu_norm(-48.0), 0.0);
        assert!(super::db_to_vu_norm(-40.0) < 0.05);
        assert!(super::db_to_vu_norm(-32.0) < 0.16);
        assert!(super::db_to_vu_norm(-6.0) > 0.75);
        assert_eq!(super::db_to_vu_norm(0.0), 1.0);
    }

    #[test]
    fn fuzz_visualizer_math_and_sine_window_never_emit_nan() {
        for &db in &[
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -1_000.0,
            -48.0,
            -24.0,
            0.0,
            24.0,
        ] {
            let v = super::db_to_vu_norm(db);
            assert!(v.is_finite() && (0.0..=1.0).contains(&v), "db={db} -> {v}");
        }

        // Specifically exercises frac == 1.0 where sin(f32::PI) is slightly negative (-8.74e-8)
        for &exp in &[0.35_f32, 0.42, 0.45, 1.4, 1.5, 0.0, -2.0, f32::NAN] {
            for step in 0..=64 {
                let frac = step as f32 / 64.0;
                let w = super::sine_window_pow(frac, exp);
                assert!(
                    w.is_finite() && (0.0..=1.0).contains(&w),
                    "frac={frac} exp={exp} -> {w}"
                );
            }
            for &bad in &[f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, 2.0] {
                let w = super::sine_window_pow(bad, exp);
                assert!(w.is_finite() && (0.0..=1.0).contains(&w));
            }
        }

        // lyon_path asserts p.x.is_finite() in release builds; verify finite_canvas_bounds
        // blocks every NaN/Inf/undersized rect before any PathBuilder call.
        for &ox in &[0.0_f32, 10.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            for &w in &[0.0_f32, 10.0, 100.0, f32::NAN, f32::INFINITY, -20.0] {
                let b = super::Bounds {
                    origin: super::point(super::px(ox), super::px(0.0)),
                    size: super::size(super::px(w), super::px(80.0)),
                };
                if let Some((x, y, bw, bh)) = super::finite_canvas_bounds(b, 40.0, 40.0) {
                    let mut pb = super::PathBuilder::stroke(super::px(2.0));
                    pb.move_to(super::point(super::px(x), super::px(y)));
                    pb.line_to(super::point(super::px(x + bw), super::px(y + bh)));
                    let _ = pb.build();
                } else {
                    assert!(!ox.is_finite() || !w.is_finite() || w < 40.0);
                }
            }
        }

        // Verify long-running studio preview animation stays finite
        let silent = resonance_core::AudioMeterSnapshot::default();
        for hours in [0_u32, 1, 24, 168, 1000] {
            let t = ((hours as f32) * 3600.0).rem_euclid(86_400.0);
            let (m, _) = super::preview_meters_for_studio(&silent, false, t);
            assert!(m.left_rms_db.is_finite() && m.right_rms_db.is_finite());
            assert!(m.spectrum_bands.iter().all(|v| v.is_finite()));
            assert!(m.waveform_left.iter().all(|v| v.is_finite()));
            assert!(m.waveform_right.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn analog_face_presets_only_enabled_for_styles_with_dial_faces() {
        for style in VuStyle::ALL {
            let expected = matches!(
                style,
                VuStyle::AnalogNeedle | VuStyle::ClassicDomeVu | VuStyle::DualNeedleGlass
            );
            assert_eq!(
                style.supports_analog_face_presets(),
                expected,
                "unexpected analog dial face preset support for {style:?}"
            );
        }
        // Frameless styles like Horizon VU and Tube Glow must never advertise dial face presets.
        assert!(!VuStyle::MinimalistArcVu.supports_analog_face_presets());
        assert!(!VuStyle::WarmAmberVu.supports_analog_face_presets());
        assert!(!VuStyle::Off.supports_analog_face_presets());
    }

    #[test]
    fn visible_meter_color_rescues_low_contrast_defaults_and_preserves_legible_custom_colors() {
        let dark_panel = 0x0A0B10;
        let light_panel = 0xE8E3D9;
        // Leftover Vintage Cream dark ink (#181512) must fall back on dark panels so needles stay visible.
        assert_eq!(
            super::visible_meter_color(dark_panel, 0x181512, 0xFFFFFF),
            0xFFFFFF
        );
        // Intentional custom colors on dark panels are preserved verbatim.
        assert_eq!(
            super::visible_meter_color(dark_panel, 0x38BDF8, 0xFFFFFF),
            0x38BDF8
        );
        assert_eq!(
            super::visible_meter_color(dark_panel, 0xF59E0B, 0xFFFFFF),
            0xF59E0B
        );
        // Dark ink on a light paper panel has high contrast and is preserved verbatim.
        assert_eq!(
            super::visible_meter_color(light_panel, 0x181512, 0x0F172A),
            0x181512
        );
    }
}
