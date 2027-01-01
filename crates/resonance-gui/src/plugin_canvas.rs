//! GPU-accelerated interactive curve canvas & declarative Plugin UI renderer.
//!
//! Renders declarative `PluginUiSchema` layouts (`CurvePlot`, `ActionBar`, `Slider`, `Table`,
//! `Section`, `Row`, `Setting`, `Text`) natively in GPUI without ever running untrusted plugin
//! code outside Resonance's isolated WebAssembly sandbox.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use crate::ui_prelude::*;
use resonance_core::{
    PluginCurveHandleBinding, PluginNumberScale, PluginSettingKind, PluginSettingSchema,
    PluginUiActionStyle, PluginUiCurveData, PluginUiElement, PluginUiSchema, PluginUiTone,
};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::app::ResonanceApp;
use crate::plugins_ui::{PluginSettingEditTarget, plugin_setting_placeholder};
use crate::theme::parse_hex_color;

/// Identifies whether a declarative plugin UI belongs to a global plugin or a per-zone DSP instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum PluginUiTarget {
    GlobalPlugin {
        plugin_id: String,
    },
    ZoneDspInstance {
        zone_id: String,
        instance_id: String,
        plugin_id: String,
    },
}

impl PluginUiTarget {
    pub(crate) fn cache_key(&self) -> String {
        match self {
            Self::GlobalPlugin { plugin_id } => format!("global:{plugin_id}"),
            Self::ZoneDspInstance {
                zone_id,
                instance_id,
                ..
            } => format!("zone:{zone_id}:{instance_id}"),
        }
    }
}

/// Active interactive mouse-drag state on a `CurvePlot` canvas.
#[derive(Debug, Clone)]
pub(crate) struct ActiveCurveDrag {
    pub(crate) target: PluginUiTarget,
    pub(crate) plot_id: String,
    pub(crate) handle: PluginCurveHandleBinding,
    pub(crate) x_min: f64,
    pub(crate) x_max: f64,
    pub(crate) x_log: bool,
    pub(crate) y_min: f64,
    pub(crate) y_max: f64,
    pub(crate) last_x: f64,
    pub(crate) last_y: f64,
}

/// Normalized axis value `[0.0, 1.0]` -> domain value (linear or logarithmic).
pub(crate) fn safe_clamp_f64(val: f64, min: f64, max: f64) -> f64 {
    let v = if val.is_finite() { val } else { 0.0 };
    let lo = if min.is_nan() { f64::NEG_INFINITY } else { min };
    let hi = if max.is_nan() { f64::INFINITY } else { max };
    if lo > hi {
        v.clamp(hi, lo)
    } else {
        v.clamp(lo, hi)
    }
}

pub(crate) fn sanitize_stroke_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(0.5, 12.0)
    } else {
        2.0
    }
}

pub(crate) fn sanitize_opacity(opacity: f32) -> f32 {
    if opacity.is_finite() {
        opacity.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

pub(crate) fn canvas_intersects_viewport(
    ox: f32,
    oy: f32,
    bw: f32,
    bh: f32,
    vp_w: f32,
    vp_h: f32,
) -> bool {
    if !vp_w.is_finite() || !vp_h.is_finite() || vp_w <= 0.0 || vp_h <= 0.0 {
        return true;
    }
    ox + bw >= 0.0 && ox <= vp_w && oy + bh >= 0.0 && oy <= vp_h
}

pub(crate) fn norm_to_axis(norm: f64, min: f64, max: f64, is_log: bool) -> f64 {
    if !min.is_finite() || !max.is_finite() {
        return 0.0;
    }
    let t = if norm.is_finite() {
        norm.clamp(0.0, 1.0)
    } else {
        0.5
    };
    if is_log && min > 0.0 && max > min {
        min * (max / min).powf(t)
    } else {
        min + t * (max - min)
    }
}

/// Domain value -> normalized axis `[0.0, 1.0]` (linear or logarithmic).
pub(crate) fn axis_to_norm(val: f64, min: f64, max: f64, is_log: bool) -> f64 {
    if !val.is_finite() || !min.is_finite() || !max.is_finite() || max <= min {
        return 0.5;
    }
    let clamped = val.clamp(min, max);
    if is_log && min > 0.0 && max > min {
        ((clamped / min).ln() / (max / min).ln()).clamp(0.0, 1.0)
    } else {
        ((clamped - min) / (max - min)).clamp(0.0, 1.0)
    }
}

fn round_for_schema(val: f64, schema: Option<&PluginSettingSchema>) -> f64 {
    let min = schema.and_then(|s| s.min).unwrap_or(f64::NEG_INFINITY);
    let max = schema.and_then(|s| s.max).unwrap_or(f64::INFINITY);
    let step = schema.and_then(|s| s.step).unwrap_or(0.1);
    let clamped = safe_clamp_f64(val, min, max);
    if !step.is_finite() || step <= 0.0 {
        clamped
    } else if step >= 1.0 {
        clamped.round()
    } else if step >= 0.09 {
        (clamped * 10.0).round() / 10.0
    } else {
        (clamped * 100.0).round() / 100.0
    }
}

fn format_axis_val(val: f64, unit: &str, is_log: bool) -> String {
    if unit == "Hz" && val >= 1000.0 {
        let khz = val / 1000.0;
        if (khz - khz.round()).abs() < 0.05 {
            format!("{:.0} kHz", khz)
        } else {
            format!("{:.1} kHz", khz)
        }
    } else if is_log && val >= 100.0 {
        format!("{:.0}{}", val, if unit.is_empty() { String::new() } else { format!(" {unit}") })
    } else if (val - val.round()).abs() < 0.01 && unit == "Hz" {
        format!("{:.0} Hz", val)
    } else {
        format!(
            "{:.1}{}",
            val,
            if unit.is_empty() {
                String::new()
            } else {
                format!(" {unit}")
            }
        )
    }
}

fn format_setting_number(val: f64, schema: &PluginSettingSchema) -> String {
    let unit = schema.unit.as_deref().unwrap_or("");
    let step = schema.step.unwrap_or(0.1);
    if unit == "Hz" {
        if val >= 1000.0 {
            format!("{:.2}k", val / 1000.0)
        } else {
            format!("{:.0}", val)
        }
    } else if unit == "dB" {
        if val > 0.04 {
            format!("+{:.1} dB", val)
        } else {
            format!("{:.1} dB", val)
        }
    } else if step >= 1.0 && val.fract().abs() < 1e-6 {
        format!(
            "{:.0}{}",
            val,
            if unit.is_empty() {
                String::new()
            } else {
                format!(" {unit}")
            }
        )
    } else {
        format!(
            "{:.2}{}",
            val,
            if unit.is_empty() {
                String::new()
            } else {
                format!(" {unit}")
            }
        )
    }
}

fn step_setting_number(cur: f64, dir: f64, schema: &PluginSettingSchema) -> f64 {
    let min = schema.min.unwrap_or(f64::NEG_INFINITY);
    let next = match schema.scale {
        PluginNumberScale::Logarithmic if cur > 0.0 && min > 0.0 => {
            let factor = if schema.unit.as_deref() == Some("Hz") {
                1.122_462 // ~1/6 octave per click
            } else {
                1.15
            };
            if dir > 0.0 {
                cur * factor
            } else {
                cur / factor
            }
        }
        _ => cur + dir * schema.step.unwrap_or(1.0),
    };
    round_for_schema(next, Some(schema))
}

impl ResonanceApp {
    /// Render a plugin's declarative `[ui]` layout for either a global plugin or a
    /// per-zone DSP filter instance.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_plugin_declarative_ui(
        &self,
        target: PluginUiTarget,
        ui: &PluginUiSchema,
        schemas: &[PluginSettingSchema],
        settings: &Map<String, Value>,
        configured_secrets: &[String],
        accent: u32,
        success: u32,
        danger: u32,
        amber: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let schema_map: HashMap<&str, &PluginSettingSchema> =
            schemas.iter().map(|s| (s.key.as_str(), s)).collect();

        // Merge any live unsaved curve-drag override so handle & table readouts reflect 60fps drag
        let mut effective_settings = settings.clone();
        if let Some(drag) = &self.active_curve_drag
            && drag.target == target
        {
            effective_settings.insert(drag.handle.x_key.clone(), Value::from(drag.last_x));
            effective_settings.insert(drag.handle.y_key.clone(), Value::from(drag.last_y));
        }

        v_flex()
            .w_full()
            .min_w_0()
            .gap_3()
            .children(ui.elements.iter().enumerate().map(|(idx, el)| {
                self.render_plugin_ui_element(
                    &target,
                    idx,
                    el,
                    &schema_map,
                    &effective_settings,
                    configured_secrets,
                    accent,
                    success,
                    danger,
                    amber,
                    cx,
                )
            }))
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_plugin_ui_element(
        &self,
        target: &PluginUiTarget,
        idx: usize,
        element: &PluginUiElement,
        schema_map: &HashMap<&str, &PluginSettingSchema>,
        settings: &Map<String, Value>,
        configured_secrets: &[String],
        accent: u32,
        success: u32,
        danger: u32,
        amber: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let cache_key = target.cache_key();

        match element {
            PluginUiElement::CurvePlot {
                id,
                label,
                x_min,
                x_max,
                x_unit,
                x_log,
                y_min,
                y_max,
                y_unit,
                height_px,
                show_zero_line,
                handles,
            } => self.render_interactive_curve_plot(
                target,
                id,
                label,
                *x_min,
                *x_max,
                x_unit,
                *x_log,
                *y_min,
                *y_max,
                y_unit,
                height_px.unwrap_or(220),
                *show_zero_line,
                handles,
                schema_map,
                settings,
                accent,
                success,
                amber,
                cx,
            ),
            PluginUiElement::ActionBar { actions } => {
                let active_input_act = self
                    .active_plugin_ui_action_input
                    .as_ref()
                    .filter(|(ck, _)| ck == &cache_key)
                    .map(|(_, aid)| aid.clone());
                let busy_action_id = self.busy_plugin_ui_actions.get(&cache_key).cloned();

                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .gap_2()
                            .children(actions.iter().map(|act| {
                                let tgt = target.clone();
                                let aid = act.id.clone();
                                let needs_input = act.accepts_text_input;
                                let placeholder = act.input_placeholder.clone().unwrap_or_default();
                                let ck = cache_key.clone();
                                let is_this_busy =
                                    busy_action_id.as_deref() == Some(act.id.as_str());
                                let any_busy = busy_action_id.is_some();
                                let label = if is_this_busy {
                                    format!("{}…", act.label)
                                } else {
                                    act.label.clone()
                                };
                                let btn_id =
                                    SharedString::from(format!("pui-act-{cache_key}-{}", act.id));
                                let btn = match act.style {
                                    PluginUiActionStyle::Primary => {
                                        Button::new(btn_id).label(label).primary().small()
                                    }
                                    PluginUiActionStyle::Secondary => {
                                        Button::new(btn_id).label(label).outline().small()
                                    }
                                    PluginUiActionStyle::Danger => {
                                        Button::new(btn_id).label(label).outline().small()
                                    }
                                };
                                btn.loading(is_this_busy)
                                    .disabled(any_busy && !is_this_busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if this.busy_plugin_ui_actions.contains_key(&ck) {
                                            return;
                                        }
                                        if needs_input {
                                            this.active_plugin_ui_action_input =
                                                Some((ck.clone(), aid.clone()));
                                            this.plugin_ui_action_input.update(cx, |inp, cx| {
                                                if !placeholder.is_empty() {
                                                    inp.set_value(String::new(), window, cx);
                                                }
                                            });
                                            cx.notify();
                                        } else {
                                            this.execute_declarative_ui_action(
                                                tgt.clone(),
                                                aid.clone(),
                                                None,
                                                cx,
                                            );
                                        }
                                    }))
                            })),
                    )
                    .when_some(active_input_act, |col, aid| {
                        let act_meta = actions.iter().find(|a| a.id == aid);
                        let hint = act_meta
                            .and_then(|a| a.input_placeholder.clone())
                            .unwrap_or_else(|| "Paste preset text here...".to_string());
                        let tgt = target.clone();
                        let aid_apply = aid.clone();
                        col.child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .p_2p5()
                                .gap_2()
                                .rounded(theme.radius())
                                .bg(theme.card_bg())
                                .border_1()
                                .border_color(rgb(accent).opacity(0.45))
                                .child(
                                    div()
                                        .text_size(theme.font_small())
                                        .text_color(theme.text_muted())
                                        .child(hint),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .flex_wrap()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(rems(16.0))
                                                .child(Input::new(&self.plugin_ui_action_input).small()),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "pui-act-apply-{cache_key}-{aid}"
                                            )))
                                            .label("Apply")
                                            .primary()
                                            .small()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let text = this
                                                    .plugin_ui_action_input
                                                    .read(cx)
                                                    .value()
                                                    .to_string();
                                                this.active_plugin_ui_action_input = None;
                                                this.execute_declarative_ui_action(
                                                    tgt.clone(),
                                                    aid_apply.clone(),
                                                    Some(text),
                                                    cx,
                                                );
                                            })),
                                        )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "pui-act-cancel-{cache_key}-{aid}"
                                        )))
                                        .label("Cancel")
                                        .ghost()
                                        .small()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.active_plugin_ui_action_input = None;
                                            cx.notify();
                                        })),
                                    ),
                            ),
                        )
                    })
                    .when_some(
                        self.plugin_ui_action_feedback.get(&cache_key).cloned(),
                        |col, (ok, msg)| {
                            let ck_dismiss = cache_key.clone();
                            let tone_color = if ok { success } else { danger };
                            col.child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .justify_between()
                                    .items_start()
                                    .gap_2()
                                    .p_2p5()
                                    .rounded(theme.radius())
                                    .bg(rgb(tone_color).opacity(0.12))
                                    .border_1()
                                    .border_color(rgb(tone_color).opacity(0.45))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_primary())
                                            .child(msg),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "pui-fb-dismiss-{cache_key}-{idx}"
                                        )))
                                        .label("Dismiss")
                                        .ghost()
                                        .small()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.plugin_ui_action_feedback.remove(&ck_dismiss);
                                            cx.notify();
                                        })),
                                    ),
                            )
                        },
                    )
                    .into_any_element()
            }
            PluginUiElement::Slider { setting_key } => {
                if let Some(schema) = schema_map.get(setting_key.as_str()) {
                    self.render_declarative_slider(target, schema, settings, accent, cx)
                } else {
                    div().into_any_element()
                }
            }
            PluginUiElement::Table {
                title,
                columns,
                rows,
            } => self.render_declarative_table(
                target,
                title.as_deref(),
                columns,
                rows,
                schema_map,
                settings,
                accent,
                cx,
            ),
            PluginUiElement::Section {
                title,
                description,
                elements,
                ..
            } => v_flex()
                .w_full()
                .min_w_0()
                .p_3()
                .gap_2p5()
                .rounded(theme.radius())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    div()
                        .text_size(theme.font_small())
                        .font_weight(FontWeight::BOLD)
                        .text_color(theme.text_primary())
                        .child(title.clone()),
                )
                .when_some(description.clone(), |col, desc| {
                    col.child(
                        div()
                            .text_size(theme.font_small())
                            .text_color(theme.text_muted())
                            .child(desc),
                    )
                })
                .children(elements.iter().enumerate().map(|(cidx, child)| {
                    self.render_plugin_ui_element(
                        target,
                        idx * 100 + cidx,
                        child,
                        schema_map,
                        settings,
                        configured_secrets,
                        accent,
                        success,
                        danger,
                        amber,
                        cx,
                    )
                }))
                .into_any_element(),
            PluginUiElement::Row { setting_keys } => h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .gap_2()
                .children(setting_keys.iter().filter_map(|k| {
                    let schema = schema_map.get(k.as_str())?;
                    Some(self.render_compact_cell_control(target, schema, settings, accent, cx))
                }))
                .into_any_element(),
            PluginUiElement::Setting { setting_key } => {
                if let Some(schema) = schema_map.get(setting_key.as_str()) {
                    if schema.kind == PluginSettingKind::Number {
                        self.render_declarative_slider(target, schema, settings, accent, cx)
                    } else {
                        self.render_declarative_setting_row(
                            target,
                            schema,
                            settings,
                            configured_secrets,
                            accent,
                            cx,
                        )
                    }
                } else {
                    div().into_any_element()
                }
            }
            PluginUiElement::Text { content, tone } => {
                let color = match tone {
                    PluginUiTone::Muted => theme.text_muted(),
                    PluginUiTone::Info => rgb(accent),
                    PluginUiTone::Warning => rgb(amber),
                };
                div()
                    .text_size(theme.font_small())
                    .text_color(color)
                    .child(content.clone())
                    .into_any_element()
            }
        }
    }

    /// Interactive GPU-rendered XY curve plot (with log-frequency grid, smooth curves, translucent
    /// area fill, draggable handles, and scroll-wheel Q adjustment).
    #[allow(clippy::too_many_arguments)]
    fn render_interactive_curve_plot(
        &self,
        target: &PluginUiTarget,
        plot_id: &str,
        label: &str,
        x_min: f64,
        x_max: f64,
        x_unit: &str,
        x_log: bool,
        y_min: f64,
        y_max: f64,
        y_unit: &str,
        height_px: u32,
        show_zero_line: bool,
        handles: &[PluginCurveHandleBinding],
        schema_map: &HashMap<&str, &PluginSettingSchema>,
        settings: &Map<String, Value>,
        accent: u32,
        success: u32,
        amber: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let cache_key = target.cache_key();
        let evaluated_plot: Option<PluginUiCurveData> = self
            .plugin_ui_curves
            .get(&cache_key)
            .and_then(|plots| plots.iter().find(|p| p.plot_id == plot_id))
            .cloned();

        // Build live handle coordinates directly from effective settings so dragging moves handles at 60fps
        let live_handles: Vec<(PluginCurveHandleBinding, f64, f64, Option<f64>, bool)> = handles
            .iter()
            .map(|h| {
                let x = settings
                    .get(&h.x_key)
                    .and_then(Value::as_f64)
                    .or_else(|| {
                        schema_map
                            .get(h.x_key.as_str())
                            .and_then(|s| s.default.as_f64())
                    })
                    .unwrap_or((x_min + x_max) * 0.5);
                let y = settings
                    .get(&h.y_key)
                    .and_then(Value::as_f64)
                    .or_else(|| {
                        schema_map
                            .get(h.y_key.as_str())
                            .and_then(|s| s.default.as_f64())
                    })
                    .unwrap_or(0.0);
                let z = h.z_key.as_ref().and_then(|zk| {
                    settings.get(zk).and_then(Value::as_f64).or_else(|| {
                        schema_map
                            .get(zk.as_str())
                            .and_then(|s| s.default.as_f64())
                    })
                });
                let enabled = h
                    .enabled_key
                    .as_ref()
                    .and_then(|ek| settings.get(ek).and_then(Value::as_bool))
                    .unwrap_or(true);
                (h.clone(), x, y, z, enabled)
            })
            .collect();

        let selected_handle_id = self
            .selected_curve_handle
            .get(&cache_key)
            .cloned()
            .or_else(|| {
                self.active_curve_drag
                    .as_ref()
                    .filter(|d| d.target == *target && d.plot_id == plot_id)
                    .map(|d| d.handle.id.clone())
            });

        let selected_summary = selected_handle_id.as_deref().and_then(|sid| {
            live_handles.iter().find(|(h, _, _, _, _)| h.id == sid).map(
                |(h, x, y, z, enabled)| {
                    let q_str = z.map(|qv| format!(" · Q {qv:.2}")).unwrap_or_default();
                    let en_str = if *enabled { "" } else { " (Bypassed)" };
                    format!(
                        "Band {}: {} · {}{q_str}{en_str} — drag to move, scroll wheel for Q",
                        h.label,
                        format_axis_val(*x, x_unit, x_log),
                        format_axis_val(*y, y_unit, false)
                    )
                },
            )
        });

        type PlotRectSlot = Arc<Mutex<Option<(f32, f32, f32, f32)>>>;
        let plot_rect: PlotRectSlot = Arc::new(Mutex::new(None));
        let rect_paint = Arc::clone(&plot_rect);
        let rect_down = Arc::clone(&plot_rect);
        let rect_move = Arc::clone(&plot_rect);
        let rect_wheel = Arc::clone(&plot_rect);

        let curves_for_paint = evaluated_plot
            .as_ref()
            .map(|p| p.curves.clone())
            .unwrap_or_default();
        let handles_for_paint = live_handles.clone();
        let selected_for_paint = selected_handle_id.clone();

        let handles_for_down = live_handles.clone();
        let target_down = target.clone();
        let plot_id_down = plot_id.to_string();
        let ck_down = cache_key.clone();

        let target_move = target.clone();
        let plot_id_move = plot_id.to_string();
        let target_up = target.clone();
        let target_up_out = target.clone();
        let target_wheel = target.clone();
        let handles_for_wheel = live_handles.clone();
        let ck_wheel = cache_key.clone();

        let z_schemas: HashMap<String, (f64, f64, bool)> = handles
            .iter()
            .filter_map(|h| {
                let zk = h.z_key.as_ref()?;
                let sc = schema_map.get(zk.as_str())?;
                Some((
                    zk.clone(),
                    (
                        sc.min.unwrap_or(0.2),
                        sc.max.unwrap_or(12.0),
                        sc.scale == PluginNumberScale::Logarithmic,
                    ),
                ))
            })
            .collect();

        let badges = evaluated_plot
            .as_ref()
            .map(|p| p.summary_badges.clone())
            .unwrap_or_default();

        let h_px = (height_px.clamp(140, 360)) as f32;
        let bg_hex = 0x0B0F1A_u32;

        let target_refresh = target.clone();

        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(label.to_string()),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .children(badges.into_iter().map(|b| {
                                let is_hot = b.contains("Peak: +") && !b.contains("Peak: +0.00");
                                let col = if is_hot { amber } else { success };
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme.radius())
                                    .bg(rgb(col).opacity(0.14))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(col))
                                    .child(b)
                            }))
                            .when(evaluated_plot.is_none(), |row| {
                                let t_eval = target_refresh.clone();
                                row.child(
                                    Button::new(SharedString::from(format!(
                                        "pui-eval-{cache_key}-{plot_id}"
                                    )))
                                    .label("Load Curve")
                                    .outline()
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.evaluate_declarative_ui(t_eval.clone(), None, cx);
                                    })),
                                )
                            }),
                    ),
            )
            // Interactive GPU Canvas Container
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(h_px))
                    .rounded(theme.radius())
                    .bg(rgb(bg_hex))
                    .border_1()
                    .border_color(theme.border())
                    .overflow_hidden()
                    .cursor_crosshair()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            let Ok(guard) = rect_down.lock() else {
                                return;
                            };
                            let Some((rx, ry, rw, rh)) = *guard else {
                                return;
                            };
                            if rw <= 1.0 || rh <= 1.0 {
                                return;
                            }
                            let mx = f32::from(event.position.x);
                            let my = f32::from(event.position.y);

                            // Hit-test nearest handle (prefer within 22px, otherwise nearest X)
                            let mut best: Option<(usize, f32)> = None;
                            for (i, (_, hx, hy, _, _)) in handles_for_down.iter().enumerate() {
                                let px_x =
                                    rx + (axis_to_norm(*hx, x_min, x_max, x_log) as f32) * rw;
                                let px_y = ry
                                    + (1.0 - axis_to_norm(*hy, y_min, y_max, false) as f32) * rh;
                                let dist = ((mx - px_x).powi(2) + (my - px_y).powi(2)).sqrt();
                                if best.is_none_or(|(_, d)| dist < d) {
                                    best = Some((i, dist));
                                }
                            }
                            if let Some((idx, _)) = best {
                                let (binding, _, _, _, _) = &handles_for_down[idx];
                                let nx = ((mx - rx) / rw).clamp(0.0, 1.0) as f64;
                                let ny = (1.0 - (my - ry) / rh).clamp(0.0, 1.0) as f64;
                                let new_x = norm_to_axis(nx, x_min, x_max, x_log).round();
                                let new_y =
                                    (norm_to_axis(ny, y_min, y_max, false) * 10.0).round() / 10.0;
                                this.selected_curve_handle
                                    .insert(ck_down.clone(), binding.id.clone());
                                this.active_curve_drag = Some(ActiveCurveDrag {
                                    target: target_down.clone(),
                                    plot_id: plot_id_down.clone(),
                                    handle: binding.clone(),
                                    x_min,
                                    x_max,
                                    x_log,
                                    y_min,
                                    y_max,
                                    last_x: new_x,
                                    last_y: new_y,
                                });
                                let mut preview = Map::new();
                                preview.insert(binding.x_key.clone(), Value::from(new_x));
                                preview.insert(binding.y_key.clone(), Value::from(new_y));
                                this.evaluate_declarative_ui(
                                    target_down.clone(),
                                    Some(preview),
                                    cx,
                                );
                                cx.notify();
                            }
                        }),
                    )
                    .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                        let Some(drag) = this.active_curve_drag.as_mut() else {
                            return;
                        };
                        if drag.target != target_move || drag.plot_id != plot_id_move {
                            return;
                        }
                        if event.pressed_button != Some(MouseButton::Left) {
                            return;
                        }
                        let Ok(guard) = rect_move.lock() else {
                            return;
                        };
                        let Some((rx, ry, rw, rh)) = *guard else {
                            return;
                        };
                        if rw <= 1.0 || rh <= 1.0 {
                            return;
                        }
                        let mx = f32::from(event.position.x);
                        let my = f32::from(event.position.y);
                        let nx = ((mx - rx) / rw).clamp(0.0, 1.0) as f64;
                        let ny = (1.0 - (my - ry) / rh).clamp(0.0, 1.0) as f64;
                        let new_x = norm_to_axis(nx, drag.x_min, drag.x_max, drag.x_log).round();
                        let new_y =
                            (norm_to_axis(ny, drag.y_min, drag.y_max, false) * 10.0).round() / 10.0;
                        if (new_x - drag.last_x).abs() >= 1.0
                            || (new_y - drag.last_y).abs() >= 0.1
                        {
                            drag.last_x = new_x;
                            drag.last_y = new_y;
                            let xk = drag.handle.x_key.clone();
                            let yk = drag.handle.y_key.clone();
                            let tgt = drag.target.clone();
                            let now = std::time::Instant::now();
                            let should_eval = this
                                .last_curve_eval_at
                                .is_none_or(|t| now.duration_since(t).as_millis() >= 66);
                            if should_eval {
                                this.last_curve_eval_at = Some(now);
                                let mut preview = Map::new();
                                preview.insert(xk, Value::from(new_x));
                                preview.insert(yk, Value::from(new_y));
                                this.evaluate_declarative_ui(tgt, Some(preview), cx);
                            }
                            cx.notify();
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.commit_active_curve_drag(&target_up, cx);
                        }),
                    )
                    .on_mouse_up_out(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.commit_active_curve_drag(&target_up_out, cx);
                        }),
                    )
                    .on_scroll(cx.listener(move |this, event: &ScrollEvent, _, cx| {
                        let Ok(guard) = rect_wheel.lock() else {
                            return;
                        };
                        let Some((rx, ry, rw, rh)) = *guard else {
                            return;
                        };
                        let mx = f32::from(event.position.x);
                        let my = f32::from(event.position.y);
                        let delta_y = match event.delta {
                            ScrollDelta::Lines(p) => p.y,
                            ScrollDelta::Pixels(p) => f32::from(p.y) / 24.0,
                        };
                        if !delta_y.is_finite() || delta_y.abs() < 1e-4 {
                            return;
                        }
                        // Only adjust Q when the cursor is directly over a band handle so
                        // scrolling the DSP page fast never hijacks scroll or floods updates.
                        let chosen = handles_for_wheel
                            .iter()
                            .map(|h| {
                                let hx =
                                    rx + (axis_to_norm(h.1, x_min, x_max, x_log) as f32) * rw;
                                let hy = ry
                                    + (1.0 - axis_to_norm(h.2, y_min, y_max, false) as f32) * rh;
                                let dist = ((mx - hx).powi(2) + (my - hy).powi(2)).sqrt();
                                (h, dist)
                            })
                            .min_by(|a, b| {
                                a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal)
                            });
                        let Some(((binding, _, _, cur_z, _), dist)) = chosen else {
                            return;
                        };
                        if dist > 24.0 {
                            return;
                        }
                        cx.stop_propagation();

                        let now = std::time::Instant::now();
                        if this
                            .last_curve_wheel_at
                            .is_some_and(|t| now.duration_since(t).as_millis() < 90)
                        {
                            return;
                        }
                        this.last_curve_wheel_at = Some(now);

                        if let Some(ref z_key) = binding.z_key {
                            let (zmin, zmax, zlog) =
                                z_schemas.get(z_key).copied().unwrap_or((0.2, 12.0, true));
                            let cur = cur_z.unwrap_or(1.41);
                            let next = if zlog {
                                if delta_y > 0.0 { cur * 1.12 } else { cur / 1.12 }
                            } else {
                                cur + if delta_y > 0.0 { 0.1 } else { -0.1 }
                            };
                            let clamped =
                                (safe_clamp_f64(next, zmin, zmax) * 100.0).round() / 100.0;
                            this.selected_curve_handle
                                .insert(ck_wheel.clone(), binding.id.clone());
                            let mut patch = Map::new();
                            patch.insert(z_key.clone(), Value::from(clamped));
                            this.commit_declarative_settings_patch(target_wheel.clone(), patch, cx);
                        }
                    }))
                    // GPU Vector Canvas
                    .child(
                        canvas(
                            move |_bounds, _window, _cx| (),
                            move |bounds, _, window, _cx| {
                                let Some((ox, oy, bw, bh)) =
                                    crate::visualizers::finite_canvas_bounds(bounds, 48.0, 36.0)
                                else {
                                    return;
                                };
                                let vp = window.viewport_size();
                                if !canvas_intersects_viewport(
                                    ox,
                                    oy,
                                    bw,
                                    bh,
                                    f32::from(vp.width),
                                    f32::from(vp.height),
                                ) {
                                    return;
                                }
                                let pad_l = 36.0_f32;
                                let pad_r = 12.0_f32;
                                let pad_t = 12.0_f32;
                                let pad_b = 22.0_f32;
                                let rx = ox + pad_l;
                                let ry = oy + pad_t;
                                let rw = (bw - pad_l - pad_r).max(16.0);
                                let rh = (bh - pad_t - pad_b).max(16.0);
                                if let Ok(mut g) = rect_paint.lock() {
                                    *g = Some((rx, ry, rw, rh));
                                }

                                // Vertical frequency grid lines (lightweight quads, no path tessellation)
                                let v_ticks: &[f64] = if x_log {
                                    &[20.0, 50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0, 20000.0]
                                } else {
                                    &[0.0, 0.25, 0.5, 0.75, 1.0]
                                };
                                for &tick in v_ticks {
                                    let t = if x_log {
                                        axis_to_norm(tick, x_min, x_max, true) as f32
                                    } else {
                                        tick as f32
                                    };
                                    let gx = rx + t * rw;
                                    let major = x_log
                                        && matches!(tick as u32, 100 | 1000 | 10000);
                                    let line_bounds = Bounds {
                                        origin: point(px(gx - 0.5), px(ry)),
                                        size: size(px(1.0), px(rh)),
                                    };
                                    window.paint_quad(fill(
                                        line_bounds,
                                        rgb(0x94A3B8).opacity(if major { 0.22 } else { 0.10 }),
                                    ));
                                }

                                // Horizontal dB grid lines (lightweight quads)
                                let h_ticks = [-18.0, -12.0, -6.0, 0.0, 6.0, 12.0, 18.0];
                                for tick in h_ticks {
                                    if tick < y_min || tick > y_max {
                                        continue;
                                    }
                                    let ty = 1.0 - axis_to_norm(tick, y_min, y_max, false) as f32;
                                    let gy = ry + ty * rh;
                                    let is_zero = show_zero_line && tick.abs() < 0.01;
                                    let thickness = if is_zero { 1.4_f32 } else { 1.0_f32 };
                                    let line_bounds = Bounds {
                                        origin: point(px(rx), px(gy - thickness * 0.5)),
                                        size: size(px(rw), px(thickness)),
                                    };
                                    window.paint_quad(fill(
                                        line_bounds,
                                        if is_zero {
                                            rgb(0xE2E8F0).opacity(0.38)
                                        } else {
                                            rgb(0x94A3B8).opacity(0.11)
                                        },
                                    ));
                                }

                                let zero_y = ry
                                    + (1.0 - axis_to_norm(0.0, y_min, y_max, false) as f32) * rh;

                                // Draw evaluated curves (filled area + smooth anti-aliased stroke)
                                for curve in &curves_for_paint {
                                    if curve.points.len() < 2 {
                                        continue;
                                    }
                                    let col_hex = parse_hex_color(&curve.color).unwrap_or(accent);
                                    let fill_opacity = sanitize_opacity(curve.fill_opacity);
                                    let stroke_width = sanitize_stroke_width(curve.stroke_width);

                                    if fill_opacity > 0.005 {
                                        let mut fill_pb = PathBuilder::fill();
                                        let first = curve.points[0];
                                        let fx = rx
                                            + (axis_to_norm(first[0], x_min, x_max, x_log) as f32)
                                                * rw;
                                        fill_pb.move_to(point(px(fx), px(zero_y)));
                                        let mut prev_pt: Option<(f32, f32)> = None;
                                        for (idx, pt) in curve.points.iter().enumerate() {
                                            let px_x = rx
                                                + (axis_to_norm(pt[0], x_min, x_max, x_log) as f32)
                                                    * rw;
                                            let px_y = ry
                                                + (1.0
                                                    - axis_to_norm(pt[1], y_min, y_max, false)
                                                        as f32)
                                                    * rh;
                                            let is_last = idx + 1 == curve.points.len();
                                            if let Some((lx, ly)) = prev_pt
                                                && !is_last
                                                && (px_x - lx).abs() < 0.25
                                                && (px_y - ly).abs() < 0.25
                                            {
                                                continue;
                                            }
                                            fill_pb.line_to(point(px(px_x), px(px_y)));
                                            prev_pt = Some((px_x, px_y));
                                        }
                                        let last = curve.points[curve.points.len() - 1];
                                        let lx = rx
                                            + (axis_to_norm(last[0], x_min, x_max, x_log) as f32)
                                                * rw;
                                        fill_pb.line_to(point(px(lx), px(zero_y)));
                                        fill_pb.close();
                                        if let Ok(path) = fill_pb.build() {
                                            window.paint_path(
                                                path,
                                                rgb(col_hex).opacity(fill_opacity),
                                            );
                                        }
                                    }

                                    let mut stroke_pb = PathBuilder::stroke(px(stroke_width));
                                    let mut prev_pt: Option<(f32, f32)> = None;
                                    let mut emitted_segments = 0usize;
                                    for (idx, pt) in curve.points.iter().enumerate() {
                                        let px_x = rx
                                            + (axis_to_norm(pt[0], x_min, x_max, x_log) as f32)
                                                * rw;
                                        let px_y = ry
                                            + (1.0
                                                - axis_to_norm(pt[1], y_min, y_max, false) as f32)
                                                * rh;
                                        if let Some((lx, ly)) = prev_pt {
                                            let is_last = idx + 1 == curve.points.len();
                                            if !is_last
                                                && (px_x - lx).abs() < 0.25
                                                && (px_y - ly).abs() < 0.25
                                            {
                                                continue;
                                            }
                                            stroke_pb.line_to(point(px(px_x), px(px_y)));
                                            emitted_segments += 1;
                                        } else {
                                            stroke_pb.move_to(point(px(px_x), px(px_y)));
                                        }
                                        prev_pt = Some((px_x, px_y));
                                    }
                                    if emitted_segments > 0
                                        && let Ok(path) = stroke_pb.build()
                                    {
                                        let alpha = if curve.dashed { 0.55 } else { 0.96 };
                                        window.paint_path(path, rgb(col_hex).opacity(alpha));
                                    }
                                }

                                // Draw color-coded draggable control handles
                                for (binding, hx, hy, _, enabled) in &handles_for_paint {
                                    let px_x =
                                        rx + (axis_to_norm(*hx, x_min, x_max, x_log) as f32) * rw;
                                    let px_y = ry
                                        + (1.0 - axis_to_norm(*hy, y_min, y_max, false) as f32)
                                            * rh;
                                    let col_hex =
                                        parse_hex_color(&binding.color).unwrap_or(accent);
                                    let is_sel = selected_for_paint.as_deref()
                                        == Some(binding.id.as_str());
                                    let r = if is_sel { 8.0_f32 } else { 6.0_f32 };
                                    let alpha = if *enabled { 1.0 } else { 0.35 };

                                    // Outer halo ring when selected
                                    if is_sel {
                                        let halo = Bounds {
                                            origin: point(px(px_x - r - 3.0), px(px_y - r - 3.0)),
                                            size: size(px((r + 3.0) * 2.0), px((r + 3.0) * 2.0)),
                                        };
                                        window.paint_quad(
                                            fill(halo, rgb(col_hex).opacity(0.28))
                                                .corner_radii(Corners::all(px(r + 3.0))),
                                        );
                                    }

                                    // Handle disc
                                    let disc = Bounds {
                                        origin: point(px(px_x - r), px(px_y - r)),
                                        size: size(px(r * 2.0), px(r * 2.0)),
                                    };
                                    window.paint_quad(
                                        fill(disc, rgb(col_hex).opacity(alpha))
                                            .corner_radii(Corners::all(px(r))),
                                    );

                                    // Inner center dot
                                    let inner = Bounds {
                                        origin: point(px(px_x - 2.2), px(px_y - 2.2)),
                                        size: size(px(4.4), px(4.4)),
                                    };
                                    window.paint_quad(
                                        fill(inner, rgb(0xFFFFFF).opacity(alpha * 0.92))
                                            .corner_radii(Corners::all(px(2.2))),
                                    );
                                }
                            },
                        )
                        .size_full(),
                    )
                    // Axis labels overlay (Y axis left + X axis bottom)
                    .child(
                        div()
                            .absolute()
                            .left(px(4.0))
                            .top(px(8.0))
                            .text_xs()
                            .text_color(rgb(0x94A3B8))
                            .child(format!("+{:.0}", y_max)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(8.0))
                            .top(px(h_px * 0.5 - 10.0))
                            .text_xs()
                            .text_color(rgb(0xCBD5E1))
                            .child("0 dB"),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(4.0))
                            .bottom(px(20.0))
                            .text_xs()
                            .text_color(rgb(0x94A3B8))
                            .child(format!("{:.0}", y_min)),
                    )
                    .child(
                        h_flex()
                            .absolute()
                            .left(px(36.0))
                            .right(px(12.0))
                            .bottom(px(3.0))
                            .justify_between()
                            .child(div().text_xs().text_color(rgb(0x94A3B8)).child("20 Hz"))
                            .child(div().text_xs().text_color(rgb(0x94A3B8)).child("100 Hz"))
                            .child(div().text_xs().text_color(rgb(0x94A3B8)).child("1 kHz"))
                            .child(div().text_xs().text_color(rgb(0x94A3B8)).child("10 kHz"))
                            .child(div().text_xs().text_color(rgb(0x94A3B8)).child("20 kHz")),
                    ),
            )
            // Interactive hint / selected handle status bar
            .child(
                div()
                    .text_xs()
                    .text_color(if selected_summary.is_some() {
                        rgb(accent)
                    } else {
                        theme.text_muted()
                    })
                    .child(selected_summary.unwrap_or_else(|| {
                        "Click and drag any numbered point on the graph to adjust frequency and gain; scroll wheel adjusts Q.".to_string()
                    })),
            )
            .into_any_element()
    }

    /// Continuous linear/logarithmic slider with click-to-seek visual bar + fine `-`/`+` buttons.
    fn render_declarative_slider(
        &self,
        target: &PluginUiTarget,
        schema: &PluginSettingSchema,
        settings: &Map<String, Value>,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let min = schema.min.unwrap_or(0.0);
        let max = schema.max.unwrap_or(100.0);
        let is_log = schema.scale == PluginNumberScale::Logarithmic;
        let cur = settings
            .get(&schema.key)
            .and_then(Value::as_f64)
            .or_else(|| schema.default.as_f64())
            .unwrap_or(min);
        let norm = axis_to_norm(cur, min, max, is_log) as f32;
        let dec = step_setting_number(cur, -1.0, schema);
        let inc = step_setting_number(cur, 1.0, schema);
        let formatted = format_setting_number(cur, schema);

        let track_rect: Arc<Mutex<Option<(f32, f32)>>> = Arc::new(Mutex::new(None));
        let rect_paint = Arc::clone(&track_rect);
        let rect_click = Arc::clone(&track_rect);

        let tgt_dec = target.clone();
        let tgt_inc = target.clone();
        let tgt_click = target.clone();
        let key_dec = schema.key.clone();
        let key_inc = schema.key.clone();
        let key_click = schema.key.clone();
        let schema_click = schema.clone();
        let ck = target.cache_key();

        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .items_center()
            .gap_3()
            .p_2p5()
            .rounded(theme.radius())
            .bg(theme.card_bg())
            .border_1()
            .border_color(theme.border())
            .child(
                v_flex()
                    .min_w(rems(9.5))
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(schema.label.clone()),
                    )
                    .when_some(schema.description.clone(), |col, desc| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(theme.text_muted())
                                .child(desc),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(rems(10.0))
                    .h(px(22.0))
                    .cursor_pointer()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            let Ok(g) = rect_click.lock() else {
                                return;
                            };
                            let Some((rx, rw)) = *g else {
                                return;
                            };
                            if rw <= 1.0 {
                                return;
                            }
                            let t = ((f32::from(event.position.x) - rx) / rw).clamp(0.0, 1.0) as f64;
                            let val = round_for_schema(
                                norm_to_axis(t, min, max, is_log),
                                Some(&schema_click),
                            );
                            let mut patch = Map::new();
                            patch.insert(key_click.clone(), Value::from(val));
                            this.commit_declarative_settings_patch(tgt_click.clone(), patch, cx);
                        }),
                    )
                    .child(
                        canvas(
                            move |_b, _w, _cx| (),
                            move |bounds, _, window, _cx| {
                                let rx = f32::from(bounds.origin.x) + 6.0;
                                let rw = (f32::from(bounds.size.width) - 12.0).max(8.0);
                                let cy = f32::from(bounds.origin.y)
                                    + f32::from(bounds.size.height) * 0.5;
                                if let Ok(mut g) = rect_paint.lock() {
                                    *g = Some((rx, rw));
                                }

                                // Track background
                                let track = Bounds {
                                    origin: point(px(rx), px(cy - 3.0)),
                                    size: size(px(rw), px(6.0)),
                                };
                                window.paint_quad(
                                    fill(track, rgb(0x64748B).opacity(0.28))
                                        .corner_radii(Corners::all(px(3.0))),
                                );

                                // Active fill
                                let fill_w = (norm * rw).max(2.0);
                                let filled = Bounds {
                                    origin: point(px(rx), px(cy - 3.0)),
                                    size: size(px(fill_w), px(6.0)),
                                };
                                window.paint_quad(
                                    fill(filled, rgb(accent).opacity(0.85))
                                        .corner_radii(Corners::all(px(3.0))),
                                );

                                // Thumb knob
                                let tx = rx + norm * rw;
                                let knob = Bounds {
                                    origin: point(px(tx - 6.0), px(cy - 6.0)),
                                    size: size(px(12.0), px(12.0)),
                                };
                                window.paint_quad(
                                    fill(knob, rgb(0xFFFFFF))
                                        .corner_radii(Corners::all(px(6.0))),
                                );
                            },
                        )
                        .size_full(),
                    ),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(SharedString::from(format!("psl-dec-{ck}-{}", schema.key)))
                            .label("-")
                            .outline()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut patch = Map::new();
                                patch.insert(key_dec.clone(), Value::from(dec));
                                this.commit_declarative_settings_patch(tgt_dec.clone(), patch, cx);
                            })),
                    )
                    .child(
                        div()
                            .min_w(rems(4.8))
                            .text_center()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(formatted),
                    )
                    .child(
                        Button::new(SharedString::from(format!("psl-inc-{ck}-{}", schema.key)))
                            .label("+")
                            .outline()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut patch = Map::new();
                                patch.insert(key_inc.clone(), Value::from(inc));
                                this.commit_declarative_settings_patch(tgt_inc.clone(), patch, cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Compact multi-column tabular editor (ideal for 10-band Parametric EQ).
    #[allow(clippy::too_many_arguments)]
    fn render_declarative_table(
        &self,
        target: &PluginUiTarget,
        title: Option<&str>,
        columns: &[resonance_core::PluginUiTableColumn],
        rows: &[resonance_core::PluginUiTableRow],
        schema_map: &HashMap<&str, &PluginSettingSchema>,
        settings: &Map<String, Value>,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        v_flex()
            .w_full()
            .min_w_0()
            .gap_1p5()
            .p_2p5()
            .rounded(theme.radius())
            .bg(theme.card_bg())
            .border_1()
            .border_color(theme.border())
            .when_some(title, |col, t| {
                col.child(
                    div()
                        .text_size(theme.font_small())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_primary())
                        .child(t.to_string()),
                )
            })
            // Header row
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .pb_1()
                    .border_b_1()
                    .border_color(theme.border())
                    .children(columns.iter().enumerate().map(|(cidx, col)| {
                        let min_w = if cidx == 0 {
                            rems(2.5)
                        } else if cidx == 1 {
                            rems(3.0)
                        } else {
                            rems(6.5)
                        };
                        div()
                            .when(cidx >= 2, |d| d.flex_1())
                            .min_w(min_w)
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted())
                            .child(col.label.clone())
                    })),
            )
            // Data rows
            .children(rows.iter().map(|row| {
                let dot_hex = row
                    .color
                    .as_deref()
                    .and_then(|c| parse_hex_color(c).ok())
                    .unwrap_or(accent);
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.border())
                    .child(
                        h_flex()
                            .min_w(rems(2.5))
                            .items_center()
                            .gap_1p5()
                            .child(
                                div()
                                    .size(px(10.0))
                                    .rounded_full()
                                    .bg(rgb(dot_hex))
                                    .flex_shrink_0(),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.text_primary())
                                    .child(row.label.clone()),
                            ),
                    )
                    .children(row.setting_keys.iter().enumerate().map(|(cidx, key)| {
                        if let Some(schema) = schema_map.get(key.as_str()) {
                            let cell = self.render_compact_cell_control(
                                target, schema, settings, accent, cx,
                            );
                            div()
                                .when(cidx >= 1, |d| d.flex_1())
                                .min_w(if cidx == 0 { rems(3.0) } else { rems(6.5) })
                                .child(cell)
                                .into_any_element()
                        } else {
                            div().min_w(rems(3.0)).into_any_element()
                        }
                    }))
            }))
            .into_any_element()
    }

    /// Compact single-cell control for declarative `Table` & `Row` widgets.
    fn render_compact_cell_control(
        &self,
        target: &PluginUiTarget,
        schema: &PluginSettingSchema,
        settings: &Map<String, Value>,
        _accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let ck = target.cache_key();
        let current_val = settings
            .get(&schema.key)
            .cloned()
            .unwrap_or_else(|| schema.default.clone());

        match schema.kind {
            PluginSettingKind::Boolean => {
                let checked = current_val.as_bool().unwrap_or(false);
                let tgt = target.clone();
                let key = schema.key.clone();
                let id = SharedString::from(format!("pcell-{ck}-{}", schema.key));
                (if checked {
                    Button::new(id).label("On").primary().small()
                } else {
                    Button::new(id).label("Off").outline().small()
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut patch = Map::new();
                    patch.insert(key.clone(), Value::Bool(!checked));
                    this.commit_declarative_settings_patch(tgt.clone(), patch, cx);
                }))
                .into_any_element()
            }
            PluginSettingKind::Select => {
                let cur_str = current_val.as_str().unwrap_or_default();
                let cur_idx = schema
                    .options
                    .iter()
                    .position(|o| o.value == cur_str)
                    .unwrap_or(0);
                let cur_label = schema
                    .options
                    .get(cur_idx)
                    .map(|o| o.label.clone())
                    .unwrap_or_else(|| cur_str.to_string());
                let next_val = if schema.options.is_empty() {
                    cur_str.to_string()
                } else {
                    schema.options[(cur_idx + 1) % schema.options.len()]
                        .value
                        .clone()
                };
                let tgt = target.clone();
                let key = schema.key.clone();
                Button::new(SharedString::from(format!("pcell-sel-{ck}-{}", schema.key)))
                    .label(cur_label)
                    .outline()
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let mut patch = Map::new();
                        patch.insert(key.clone(), Value::String(next_val.clone()));
                        this.commit_declarative_settings_patch(tgt.clone(), patch, cx);
                    }))
                    .into_any_element()
            }
            PluginSettingKind::Number => {
                let cur = current_val.as_f64().unwrap_or(0.0);
                let dec = step_setting_number(cur, -1.0, schema);
                let inc = step_setting_number(cur, 1.0, schema);
                let formatted = format_setting_number(cur, schema);
                let tgt1 = target.clone();
                let tgt2 = target.clone();
                let k1 = schema.key.clone();
                let k2 = schema.key.clone();

                h_flex()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new(SharedString::from(format!("pcell-dec-{ck}-{}", schema.key)))
                            .label("-")
                            .outline()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut patch = Map::new();
                                patch.insert(k1.clone(), Value::from(dec));
                                this.commit_declarative_settings_patch(tgt1.clone(), patch, cx);
                            })),
                    )
                    .child(
                        div()
                            .min_w(rems(3.8))
                            .text_center()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(formatted),
                    )
                    .child(
                        Button::new(SharedString::from(format!("pcell-inc-{ck}-{}", schema.key)))
                            .label("+")
                            .outline()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let mut patch = Map::new();
                                patch.insert(k2.clone(), Value::from(inc));
                                this.commit_declarative_settings_patch(tgt2.clone(), patch, cx);
                            })),
                    )
                    .into_any_element()
            }
            _ => div()
                .text_xs()
                .text_color(theme.text_muted())
                .child(current_val.as_str().unwrap_or("—").to_string())
                .into_any_element(),
        }
    }

    // -------------------------------------------------------------------------
    // Async Declarative UI Evaluation, Drag Commit & Action Execution
    // -------------------------------------------------------------------------

    pub(crate) fn commit_active_curve_drag(
        &mut self,
        target: &PluginUiTarget,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.active_curve_drag.take() else {
            return;
        };
        if drag.target != *target {
            self.active_curve_drag = Some(drag);
            return;
        }
        let mut patch = Map::new();
        patch.insert(drag.handle.x_key, Value::from(drag.last_x));
        patch.insert(drag.handle.y_key, Value::from(drag.last_y));
        self.commit_declarative_settings_patch(drag.target, patch, cx);
    }

    pub(crate) fn commit_declarative_settings_patch(
        &mut self,
        target: PluginUiTarget,
        patch: Map<String, Value>,
        cx: &mut Context<Self>,
    ) {
        enum PatchOutcome {
            GlobalPlugin(Box<resonance_core::PluginInfo>),
            ZoneDsp(resonance_core::ZoneDspChainStatus),
        }

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let tgt_after = target.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                match target {
                    PluginUiTarget::GlobalPlugin { plugin_id } => client
                        .update_plugin_settings(
                            &plugin_id,
                            resonance_core::UpdatePluginSettingsRequest {
                                settings: patch,
                                priority: None,
                            },
                        )
                        .await
                        .map(|info| PatchOutcome::GlobalPlugin(Box::new(info))),
                    PluginUiTarget::ZoneDspInstance {
                        zone_id,
                        instance_id,
                        ..
                    } => client
                        .update_zone_dsp_instance(
                            &zone_id,
                            &instance_id,
                            resonance_core::UpdateZoneDspInstanceRequest {
                                label: None,
                                enabled: None,
                                settings: Some(patch),
                                allow_non_bit_perfect: true,
                            },
                        )
                        .await
                        .map(PatchOutcome::ZoneDsp),
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(PatchOutcome::ZoneDsp(zs)) => {
                    let zid = zs.zone_id.clone();
                    app.snapshot.zone_dsp_status = Some(zs);
                    app.evaluate_declarative_ui(tgt_after, None, cx);
                    app.reapply_client_local_dsp(Some(zid), 280, cx);
                    cx.notify();
                }
                Ok(PatchOutcome::GlobalPlugin(updated)) => {
                    let is_dsp = updated
                        .capabilities
                        .contains(&resonance_core::PluginCapability::AudioDsp);
                    if let Some(slot) = app
                        .snapshot
                        .plugin_status
                        .plugins
                        .iter_mut()
                        .find(|p| p.id == updated.id)
                    {
                        *slot = *updated;
                    }
                    app.evaluate_declarative_ui(tgt_after, None, cx);
                    if is_dsp {
                        app.reapply_client_local_dsp(None, 280, cx);
                    }
                    cx.notify();
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn evaluate_declarative_ui(
        &mut self,
        target: PluginUiTarget,
        preview_settings: Option<Map<String, Value>>,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let cache_key = target.cache_key();
        let seq = {
            let entry = self
                .plugin_ui_eval_seq
                .entry(cache_key.clone())
                .or_insert(0);
            *entry = entry.wrapping_add(1);
            *entry
        };
        let epoch = self.view_epoch;
        let req_server_url = self.server_url.clone();
        let req = resonance_core::PluginUiEvaluateRequest {
            settings: preview_settings,
            sample_rate: Some(48_000),
        };
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                match target {
                    PluginUiTarget::GlobalPlugin { plugin_id } => {
                        client.evaluate_plugin_ui(&plugin_id, req).await
                    }
                    PluginUiTarget::ZoneDspInstance {
                        zone_id,
                        instance_id,
                        ..
                    } => {
                        client
                            .evaluate_zone_dsp_ui(&zone_id, &instance_id, req)
                            .await
                    }
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                if app.view_epoch != epoch
                    || app.server_url != req_server_url
                    || app.plugin_ui_eval_seq.get(&cache_key).copied() != Some(seq)
                {
                    return;
                }
                if let Ok(resp) = res {
                    app.plugin_ui_curves.insert(cache_key, resp.plots);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Full-width declarative setting row for non-numeric settings (boolean, select, string, secret, file).
    #[allow(clippy::too_many_arguments)]
    fn render_declarative_setting_row(
        &self,
        target: &PluginUiTarget,
        schema: &PluginSettingSchema,
        settings: &Map<String, Value>,
        configured_secrets: &[String],
        accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let ck = target.cache_key();
        let key = schema.key.clone();
        let current_val = settings
            .get(&schema.key)
            .cloned()
            .unwrap_or_else(|| schema.default.clone());

        let control: AnyElement = match schema.kind {
            PluginSettingKind::Boolean => {
                let checked = current_val.as_bool().unwrap_or(false);
                let tgt = target.clone();
                let k = key.clone();
                if checked {
                    Button::new(SharedString::from(format!("pds-{ck}-{key}")))
                        .label("On")
                        .primary()
                        .small()
                } else {
                    Button::new(SharedString::from(format!("pds-{ck}-{key}")))
                        .label("Off")
                        .outline()
                        .small()
                }
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut patch = Map::new();
                    patch.insert(k.clone(), Value::Bool(!checked));
                    this.commit_declarative_settings_patch(tgt.clone(), patch, cx);
                }))
                .into_any_element()
            }
            PluginSettingKind::Select => {
                let cur_str = current_val.as_str().unwrap_or_default().to_string();
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .children(schema.options.iter().map(|opt| {
                        let active = opt.value == cur_str;
                        let tgt = target.clone();
                        let k = key.clone();
                        let v = opt.value.clone();
                        let btn_id = SharedString::from(format!("pds-{ck}-{k}-{v}"));
                        if active {
                            Button::new(btn_id).label(opt.label.clone()).primary().small()
                        } else {
                            Button::new(btn_id).label(opt.label.clone()).outline().small()
                        }
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let mut patch = Map::new();
                            patch.insert(k.clone(), Value::String(v.clone()));
                            this.commit_declarative_settings_patch(tgt.clone(), patch, cx);
                        }))
                    }))
                    .into_any_element()
            }
            PluginSettingKind::String | PluginSettingKind::Secret => {
                let is_secret = schema.kind == PluginSettingKind::Secret;
                let display = if is_secret {
                    if configured_secrets.contains(&schema.key) {
                        "Configured (protected)".to_string()
                    } else {
                        "Not set".to_string()
                    }
                } else {
                    let s = current_val.as_str().unwrap_or_default();
                    if s.is_empty() {
                        "Not set".to_string()
                    } else {
                        s.to_string()
                    }
                };
                let edit_target = PluginSettingEditTarget::DeclarativeString {
                    target: target.clone(),
                    key: key.clone(),
                };
                let is_editing = self.editing_plugin_setting.as_ref() == Some(&edit_target);
                if is_editing {
                    let input_el = if is_secret {
                        Input::new(&self.plugin_setting_value_input)
                            .small()
                            .mask_toggle()
                    } else {
                        Input::new(&self.plugin_setting_value_input).small()
                    };
                    h_flex()
                        .flex_wrap()
                        .gap_1p5()
                        .items_center()
                        .child(div().w(rems(16.0)).child(input_el))
                        .child(
                            Button::new(SharedString::from(format!("pds-save-{ck}-{key}")))
                                .label("Save")
                                .primary()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.commit_active_plugin_setting_edit(window, cx);
                                })),
                        )
                        .child(
                            Button::new(SharedString::from(format!("pds-cancel-{ck}-{key}")))
                                .label("Cancel")
                                .ghost()
                                .small()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_active_plugin_setting_edit(window, cx);
                                })),
                        )
                        .into_any_element()
                } else {
                    let prefill = if is_secret {
                        String::new()
                    } else {
                        current_val.as_str().unwrap_or_default().to_string()
                    };
                    let placeholder = plugin_setting_placeholder(schema);
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(if display == "Not set" {
                                    theme.text_muted()
                                } else {
                                    rgb(accent)
                                })
                                .child(display),
                        )
                        .child(
                            Button::new(SharedString::from(format!("pds-edit-{ck}-{key}")))
                                .label("Edit")
                                .outline()
                                .small()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.begin_plugin_setting_edit(
                                        edit_target.clone(),
                                        prefill.clone(),
                                        placeholder.clone(),
                                        is_secret,
                                        window,
                                        cx,
                                    );
                                })),
                        )
                        .into_any_element()
                }
            }
            PluginSettingKind::File => {
                let s = current_val.as_str().unwrap_or_default();
                let label = if s.is_empty() {
                    "No file selected".to_string()
                } else {
                    s.to_string()
                };
                div()
                    .text_size(theme.font_small())
                    .text_color(theme.text_muted())
                    .child(label)
                    .into_any_element()
            }
            PluginSettingKind::Number => {
                return self.render_declarative_slider(target, schema, settings, accent, cx);
            }
        };

        h_flex()
            .w_full()
            .min_w_0()
            .flex_wrap()
            .justify_between()
            .items_center()
            .gap_3()
            .p_2p5()
            .rounded(theme.radius())
            .bg(theme.card_elevated_bg())
            .border_1()
            .border_color(theme.border())
            .child(
                v_flex()
                    .flex_1()
                    .min_w(rems(10.0))
                    .gap_0p5()
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(schema.label.clone()),
                    )
                    .when_some(schema.description.clone(), |col, desc| {
                        col.child(
                            div()
                                .text_xs()
                                .text_color(theme.text_muted())
                                .child(desc),
                        )
                    }),
            )
            .child(control)
            .into_any_element()
    }

    pub(crate) fn execute_declarative_ui_action(
        &mut self,
        target: PluginUiTarget,
        action_id: String,
        input_text: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let cache_key = target.cache_key();
        if self.busy_plugin_ui_actions.contains_key(&cache_key) {
            return;
        }
        self.busy_plugin_ui_actions
            .insert(cache_key.clone(), action_id.clone());
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let tgt_after = target.clone();
        let req = resonance_core::PluginUiActionRequest {
            action_id,
            input_text,
        };
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                match target {
                    PluginUiTarget::GlobalPlugin { plugin_id } => {
                        client.execute_plugin_ui_action(&plugin_id, req).await
                    }
                    PluginUiTarget::ZoneDspInstance {
                        zone_id,
                        instance_id,
                        ..
                    } => {
                        client
                            .execute_zone_dsp_ui_action(&zone_id, &instance_id, req)
                            .await
                    }
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.busy_plugin_ui_actions.remove(&cache_key);
                match res {
                    Ok(resp) => {
                        let clean_msg = crate::app::format_user_error_message(&resp.message);
                        app.plugin_ui_action_feedback
                            .insert(cache_key, (resp.ok, clean_msg.clone()));
                        if resp.ok {
                            app.status_banner = Some(clean_msg);
                        } else {
                            app.error_banner = Some(clean_msg);
                        }
                        let reapply_target = if resp.ok {
                            match &tgt_after {
                                PluginUiTarget::ZoneDspInstance { zone_id, .. } => {
                                    Some(Some(zone_id.clone()))
                                }
                                PluginUiTarget::GlobalPlugin { plugin_id } => app
                                    .snapshot
                                    .plugin_status
                                    .plugins
                                    .iter()
                                    .any(|p| {
                                        p.id == *plugin_id
                                            && p.capabilities.contains(
                                                &resonance_core::PluginCapability::AudioDsp,
                                            )
                                    })
                                    .then_some(None),
                            }
                        } else {
                            None
                        };
                        app.evaluate_declarative_ui(tgt_after, None, cx);
                        if let Some(target_zone) = reapply_target {
                            app.reapply_client_local_dsp(target_zone, 280, cx);
                        }
                        app.refresh_all(cx);
                    }
                    Err(e) => {
                        let msg = crate::app::format_user_error_message(&e.to_string());
                        app.plugin_ui_action_feedback
                            .insert(cache_key, (false, msg.clone()));
                        app.error_banner = Some(msg);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_log_and_linear_axis_roundtrip() {
        for freq in [20.0_f64, 100.0, 1000.0, 6324.5, 20_000.0] {
            let t = axis_to_norm(freq, 20.0, 20_000.0, true);
            let back = norm_to_axis(t, 20.0, 20_000.0, true);
            assert!((back - freq).abs() < 1e-6, "{freq} -> {t} -> {back}");
        }
        // Geometric midpoint of 20..20000 is sqrt(400_000) ~= 632.455 Hz
        let mid = norm_to_axis(0.5, 20.0, 20_000.0, true);
        assert!((mid - 632.4555).abs() < 0.01);

        // Linear dB axis
        assert!((axis_to_norm(0.0, -20.0, 20.0, false) - 0.5).abs() < 1e-9);
        assert!((norm_to_axis(0.75, -20.0, 20.0, false) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn fuzz_plugin_canvas_math_handles_nan_and_inverted_bounds() {
        let vals = [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            -1000.0,
            -1.0,
            0.0,
            0.5,
            1.0,
            1000.0,
        ];
        let bounds = [
            (f64::NAN, 10.0),
            (0.0, f64::NAN),
            (f64::NAN, f64::NAN),
            (20.0, -20.0),
            (10.0, 10.0),
            (f64::NEG_INFINITY, f64::INFINITY),
            (20.0, 20_000.0),
        ];
        for &v in &vals {
            for &(lo, hi) in &bounds {
                let c = safe_clamp_f64(v, lo, hi);
                assert!(c.is_finite() || c.is_infinite());
                for is_log in [false, true] {
                    let n = axis_to_norm(v, lo, hi, is_log);
                    assert!(n.is_finite() && (0.0..=1.0).contains(&n));
                    let a = norm_to_axis(v, lo, hi, is_log);
                    assert!(a.is_finite());
                }
            }
        }
    }

    #[test]
    fn test_sanitize_stroke_opacity_and_viewport_culling() {
        assert_eq!(sanitize_stroke_width(f32::NAN), 2.0);
        assert_eq!(sanitize_stroke_width(f32::INFINITY), 2.0);
        assert_eq!(sanitize_stroke_width(-5.0), 0.5);
        assert_eq!(sanitize_stroke_width(0.0), 0.5);
        assert_eq!(sanitize_stroke_width(2.6), 2.6);
        assert_eq!(sanitize_stroke_width(99.0), 12.0);

        assert_eq!(sanitize_opacity(f32::NAN), 0.0);
        assert_eq!(sanitize_opacity(-0.5), 0.0);
        assert_eq!(sanitize_opacity(0.16), 0.16);
        assert_eq!(sanitize_opacity(2.0), 1.0);

        // Inside viewport
        assert!(canvas_intersects_viewport(100.0, 200.0, 600.0, 260.0, 1440.0, 900.0));
        // Partially scrolled above top edge
        assert!(canvas_intersects_viewport(100.0, -200.0, 600.0, 260.0, 1440.0, 900.0));
        // Completely scrolled above top edge
        assert!(!canvas_intersects_viewport(100.0, -300.0, 600.0, 260.0, 1440.0, 900.0));
        // Completely scrolled below bottom edge
        assert!(!canvas_intersects_viewport(100.0, 950.0, 600.0, 260.0, 1440.0, 900.0));
    }
}
