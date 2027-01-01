//! Interactive Theme & Appearance Studio for Resonance GUI.
//!
//! All theme settings, presets, and exported/imported `.resonance-theme.json` files are stored
//! locally in `~/.config/resonance/`.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{IconName, Selectable as _, Sizable as _, h_flex, v_flex};
use crate::ui_prelude::*;
use std::path::PathBuf;

use crate::app::ResonanceApp;
use crate::theme::{
    AnalogFacePreset, CURATED_SWATCHES, ColorToken, GuiFontWeight, MONO_FONT_PRESETS,
    ResonanceGuiTheme, ThemeBaseMode, UI_FONT_PRESETS, UI_SCALE_PRESETS, WindowBackdropMode,
    format_hex_color, from_rgb_channels, parse_hex_color, rgb_channels,
};
use crate::visualizers::{VuStyle, preview_meters_for_studio, render_visualizer_panel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThemeStudioTab {
    Colors,
    Typography,
    Transparency,
    Visualizers,
}

impl ThemeStudioTab {
    pub const ALL: [Self; 4] = [
        Self::Colors,
        Self::Typography,
        Self::Transparency,
        Self::Visualizers,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Colors => "Component Colors",
            Self::Typography => "Typography & Fonts",
            Self::Transparency => "Window Style",
            Self::Visualizers => "VU Meters & Visualizers",
        }
    }
}

impl ResonanceApp {
    /// Apply `self.gui_theme` live to GPUI Kit + OS window backdrop and persist to `~/.config/resonance/theme.json`.
    pub(crate) fn apply_and_save_theme(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.gui_theme.sanitize();
        self.vu_style = self.gui_theme.visualizers.default_style;
        self.resolved_scale = self.gui_theme.apply_to_gpui(window, cx);
        if let Err(err) = self.gui_theme.save_active() {
            self.error_banner = Some(format!("Theme applied, but could not save locally: {err}"));
        }
        cx.notify();
    }

    /// Sync the Appearance input fields with the current `self.gui_theme` values.
    pub(crate) fn sync_theme_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.gui_theme.name.clone();
        let author = self.gui_theme.author.clone();
        let hex = self.selected_color_token.get_hex(&self.gui_theme).to_string();
        let ui_font = self.gui_theme.typography.ui_font_family.clone();
        let mono_font = self.gui_theme.typography.mono_font_family.clone();
        let lyrics_font = self.gui_theme.typography.lyrics_font_family.clone();

        self.theme_name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.theme_author_input
            .update(cx, |s, cx| s.set_value(author, window, cx));
        self.theme_hex_input
            .update(cx, |s, cx| s.set_value(hex, window, cx));
        self.theme_ui_font_input
            .update(cx, |s, cx| s.set_value(ui_font, window, cx));
        self.theme_mono_font_input
            .update(cx, |s, cx| s.set_value(mono_font, window, cx));
        self.theme_lyrics_font_input
            .update(cx, |s, cx| s.set_value(lyrics_font, window, cx));
    }

    pub(crate) fn reload_saved_themes(&mut self) {
        self.saved_themes = ResonanceGuiTheme::list_library_themes(&ResonanceGuiTheme::themes_dir());
    }

    pub(crate) fn select_color_token(
        &mut self,
        token: ColorToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_color_token = token;
        let hex = token.get_hex(&self.gui_theme).to_string();
        self.theme_hex_input
            .update(cx, |s, cx| s.set_value(hex, window, cx));
        cx.notify();
    }

    pub(crate) fn set_selected_token_color(
        &mut self,
        hex_u32: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_color_token.set_hex(&mut self.gui_theme, hex_u32);
        let formatted = format_hex_color(hex_u32);
        self.theme_hex_input
            .update(cx, |s, cx| s.set_value(formatted, window, cx));
        self.apply_and_save_theme(Some(window), cx);
    }

    pub(crate) fn nudge_selected_rgb(
        &mut self,
        channel: usize,
        delta: i16,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cur = parse_hex_color(self.selected_color_token.get_hex(&self.gui_theme)).unwrap_or(0x6366F1);
        let (mut r, mut g, mut b) = rgb_channels(cur);
        match channel {
            0 => r = (r as i16 + delta).clamp(0, 255) as u8,
            1 => g = (g as i16 + delta).clamp(0, 255) as u8,
            _ => b = (b as i16 + delta).clamp(0, 255) as u8,
        }
        self.set_selected_token_color(from_rgb_channels(r, g, b), window, cx);
    }

    fn apply_theme_metadata_inputs(&mut self, cx: &mut Context<Self>) {
        let name = self.theme_name_input.read(cx).value().trim().to_string();
        let author = self.theme_author_input.read(cx).value().trim().to_string();
        if !name.is_empty() {
            self.gui_theme.name = name;
        }
        self.gui_theme.author = if author.is_empty() {
            "User".into()
        } else {
            author
        };
    }

    fn export_theme_via_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_theme_metadata_inputs(cx);
        let dir = ResonanceGuiTheme::themes_dir();
        let _ = std::fs::create_dir_all(&dir);
        let suggested = self.gui_theme.suggested_export_filename();
        let theme_snapshot = self.gui_theme.clone();
        let rx = cx.prompt_for_new_path(&dir, Some(&suggested));

        cx.spawn_in(window, async move |this, cx| {
            let picked = rx.await.ok().and_then(|r| r.ok()).flatten();
            let _ = this.update_in(cx, |app, window, cx| {
                if let Some(mut path) = picked {
                    if path.extension().is_none() {
                        path.set_extension("resonance-theme.json");
                    }
                    match theme_snapshot.export_to_file(&path) {
                        Ok(()) => {
                            let p_str = path.to_string_lossy().to_string();
                            app.theme_file_path_input
                                .update(cx, |s, cx| s.set_value(p_str.clone(), window, cx));
                            app.status_banner =
                                Some(format!("Exported theme file to {p_str}"));
                            app.error_banner = None;
                            app.reload_saved_themes();
                        }
                        Err(e) => {
                            app.error_banner = Some(format!("Theme export failed: {e}"));
                        }
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn import_theme_via_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Import Resonance Theme File (.resonance-theme.json)".into()),
        });

        cx.spawn_in(window, async move |this, cx| {
            let picked = rx
                .await
                .ok()
                .and_then(|r| r.ok())
                .flatten()
                .and_then(|mut list| list.pop());
            let _ = this.update_in(cx, |app, window, cx| {
                if let Some(path) = picked {
                    app.import_theme_from_path(&path, window, cx);
                }
            });
        })
        .detach();
    }

    fn import_theme_from_path(
        &mut self,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match ResonanceGuiTheme::import_from_file(path) {
            Ok(imported) => {
                let imported_name = imported.name.clone();
                let imported_author = imported.author.clone();
                self.gui_theme = imported;
                self.apply_and_save_theme(Some(window), cx);
                self.sync_theme_inputs(window, cx);
                let p_str = path.to_string_lossy().to_string();
                self.theme_file_path_input
                    .update(cx, |s, cx| s.set_value(p_str, window, cx));
                self.status_banner = Some(format!(
                    "Imported theme \"{imported_name}\" by {imported_author}"
                ));
                self.error_banner = None;
                cx.notify();
            }
            Err(e) => {
                self.error_banner = Some(format!("Could not import theme file: {e}"));
                cx.notify();
            }
        }
    }

    /// Render the Appearance tab inside Settings (display scale, presets, colors, fonts, glass & VU meters).
    pub(crate) fn render_appearance_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let is_auto_scale = theme.surfaces.ui_scale_override.is_none();
        let effective_pct = self.resolved_scale.effective_percent();
        let system_pct = self.resolved_scale.system_percent();

        let tab_body: AnyElement = match self.theme_studio_tab {
            ThemeStudioTab::Colors => self.render_ts_colors_tab(cx),
            ThemeStudioTab::Typography => self.render_ts_typography_tab(cx),
            ThemeStudioTab::Transparency => self.render_ts_transparency_tab(cx),
            ThemeStudioTab::Visualizers => self.render_ts_visualizers_tab(cx),
        };

        v_flex()
            .w_full()
            .min_w_0()
            .gap_5()
            // Top Header Actions: Appearance summary + Import/Export/Save/Reset
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .gap_4()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(rems(16.0))
                            .gap_1()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(format!("Appearance — {}", theme.name)),
                                    )
                                    .child(
                                        div()
                                            .px_2p5()
                                            .py_0p5()
                                            .rounded_full()
                                            .bg(rgb(accent).opacity(0.18))
                                            .border_1()
                                            .border_color(rgb(accent).opacity(0.45))
                                            .font_family(theme.mono_font())
                                            .text_size(theme.font_mono())
                                            .text_color(rgb(accent))
                                            .child(format!(
                                                "{} • {}",
                                                theme.base_mode.label(),
                                                theme.surfaces.window_backdrop.label()
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child(
                                        "Customize display scale, colors, fonts, glass transparency, and VU meters, or share themes.",
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                Button::new("ts-export-dialog")
                                    .small()
                                    .primary()
                                    .icon(IconName::File)
                                    .label("Export Theme…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.export_theme_via_dialog(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("ts-import-dialog")
                                    .small()
                                    .outline()
                                    .icon(IconName::FolderOpen)
                                    .label("Import Theme…")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.import_theme_via_dialog(window, cx);
                                    })),
                            )
                            .child(
                                Button::new("ts-save-library")
                                    .small()
                                    .outline()
                                    .label("Save to My Themes")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.apply_theme_metadata_inputs(cx);
                                        let dir = ResonanceGuiTheme::themes_dir();
                                        match this.gui_theme.save_to_library(&dir) {
                                            Ok(saved) => {
                                                this.apply_and_save_theme(Some(window), cx);
                                                this.reload_saved_themes();
                                                this.status_banner = Some(format!(
                                                    "Saved theme \"{}\" to {}",
                                                    this.gui_theme.name,
                                                    saved.display()
                                                ));
                                                this.error_banner = None;
                                            }
                                            Err(e) => {
                                                this.error_banner =
                                                    Some(format!("Could not save theme: {e}"));
                                            }
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("ts-reset-default")
                                    .small()
                                    .ghost()
                                    .icon(IconName::RotateCw)
                                    .label("Reset Default")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.gui_theme =
                                            ResonanceGuiTheme::nordic_frosted_glass();
                                        this.apply_and_save_theme(Some(window), cx);
                                        this.sync_theme_inputs(window, cx);
                                        this.status_banner = Some(
                                            "Reset theme to Nordic Frosted Glass default.".into(),
                                        );
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Display Scale Card (System Default + Override)
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .gap_2()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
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
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.text_muted())
                                    .child(theme.format_section_label("Display Scale")),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded_full()
                                    .bg(rgb(accent).opacity(0.18))
                                    .font_family(theme.mono_font())
                                    .text_size(theme.font_mono())
                                    .text_color(rgb(accent))
                                    .child(if is_auto_scale {
                                        format!("Auto ({effective_pct}%)")
                                    } else {
                                        format!("{effective_pct}% (System: {system_pct}%)")
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .text_color(theme.text_muted())
                            .child("Matches your desktop display scaling by default. Override anytime here or with Ctrl+/Ctrl− and Ctrl+0."),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("settings-scale-auto")
                                    .small()
                                    .outline()
                                    .selected(is_auto_scale)
                                    .label(format!("Auto ({system_pct}%)"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.set_ui_scale(None, window, cx);
                                    })),
                            )
                            .children(UI_SCALE_PRESETS.into_iter().map(|preset| {
                                let pct = (preset * 100.0).round() as u32;
                                let active = theme
                                    .surfaces
                                    .ui_scale_override
                                    .is_some_and(|v| (v - preset).abs() < 0.02);
                                Button::new(SharedString::from(format!("settings-scale-{pct}")))
                                    .small()
                                    .outline()
                                    .selected(active)
                                    .label(format!("{pct}%"))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_ui_scale(Some(preset), window, cx);
                                    }))
                            }))
                            .child(
                                Button::new("settings-scale-minus")
                                    .small()
                                    .ghost()
                                    .label("−10%")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.nudge_ui_scale(-0.10, window, cx);
                                    })),
                            )
                            .child(
                                Button::new("settings-scale-plus")
                                    .small()
                                    .ghost()
                                    .label("+10%")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.nudge_ui_scale(0.10, window, cx);
                                    })),
                            ),
                    ),
            )
            // Built-In Presets + Theme Identity + Shareable File Import/Export Card
            .child(self.render_ts_presets_and_io_card(cx))
            // Sub-Tab Switcher
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_2()
                    .p_1p5()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .children(ThemeStudioTab::ALL.into_iter().map(|tab| {
                        let active = self.theme_studio_tab == tab;
                        Button::new(SharedString::from(format!("ts-tab-{tab:?}")))
                            .small()
                            .ghost()
                            .selected(active)
                            .label(tab.label())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.theme_studio_tab = tab;
                                if tab == ThemeStudioTab::Visualizers {
                                    let tok = default_vu_color_token(this.vu_style);
                                    this.select_color_token(tok, window, cx);
                                } else if tab == ThemeStudioTab::Colors {
                                    this.select_color_token(ColorToken::AccentPrimary, window, cx);
                                }
                                cx.notify();
                            }))
                    })),
            )
            // Active Sub-Tab Editor Content
            .child(tab_body)
            .into_any_element()
    }

    fn render_ts_presets_and_io_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let presets = ResonanceGuiTheme::builtin_presets();

        v_flex()
            .w_full()
            .min_w_0()
            .p_4()
            .gap_4()
            .rounded(theme.radius_lg())
            .bg(theme.card_bg())
            .border_1()
            .border_color(theme.border())
            // Row 1: Built-In Preset Cards
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text_muted())
                            .child(theme.format_section_label("Built-In Theme Presets")),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .gap_2()
                            .children(presets.into_iter().enumerate().map(|(i, preset)| {
                                let is_cur = preset.name == theme.name;
                                let p_bg = preset.hex(&preset.colors.main_background, 0x0D0E13);
                                let p_acc = preset.accent_primary_hex();
                                let p_sec = preset.accent_secondary_hex();
                                let p_name = preset.name.clone();
                                let preset_for_click = preset.clone();

                                h_flex()
                                    .id(SharedString::from(format!("ts-preset-{i}")))
                                    .gap_2()
                                    .px_3()
                                    .py_2()
                                    .rounded(theme.radius())
                                    .cursor_pointer()
                                    .bg(if is_cur {
                                        rgb(theme.accent_primary_hex()).opacity(0.18)
                                    } else {
                                        theme.card_elevated_bg()
                                    })
                                    .border_1()
                                    .border_color(if is_cur {
                                        rgb(theme.accent_primary_hex())
                                    } else {
                                        theme.border()
                                    })
                                    .items_center()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        let preserved_scale =
                                            this.gui_theme.surfaces.ui_scale_override;
                                        this.gui_theme = preset_for_click.clone();
                                        this.gui_theme.surfaces.ui_scale_override = preserved_scale;
                                        this.apply_and_save_theme(Some(window), cx);
                                        this.sync_theme_inputs(window, cx);
                                        this.status_banner = Some(format!(
                                            "Applied preset theme \"{}\"",
                                            this.gui_theme.name
                                        ));
                                        cx.notify();
                                    }))
                                    .child(
                                        h_flex()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .size(px(12.0))
                                                    .rounded_full()
                                                    .bg(rgb(p_bg))
                                                    .border_1()
                                                    .border_color(rgb(0xFFFFFF).opacity(0.25)),
                                            )
                                            .child(
                                                div()
                                                    .size(px(12.0))
                                                    .rounded_full()
                                                    .bg(rgb(p_acc)),
                                            )
                                            .child(
                                                div()
                                                    .size(px(12.0))
                                                    .rounded_full()
                                                    .bg(rgb(p_sec)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .font_weight(if is_cur {
                                                FontWeight::BOLD
                                            } else {
                                                FontWeight::MEDIUM
                                            })
                                            .text_color(theme.text_primary())
                                            .child(p_name),
                                    )
                            })),
                    ),
            )
            // Row 2: Theme Identity (Name / Author / Base Mode) + Direct File Import/Export Path
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_3()
                    .items_end()
                    .child(
                        v_flex()
                            .w(rems(13.0))
                            .gap_1()
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child("Theme Name"),
                            )
                            .child(Input::new(&self.theme_name_input)),
                    )
                    .child(
                        v_flex()
                            .w(rems(10.5))
                            .gap_1()
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child("Author"),
                            )
                            .child(Input::new(&self.theme_author_input)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child("Appearance Mode"),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .child(
                                        Button::new("ts-mode-dark")
                                            .small()
                                            .outline()
                                            .selected(theme.base_mode == ThemeBaseMode::Dark)
                                            .label(ThemeBaseMode::Dark.label())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.switch_base_mode(ThemeBaseMode::Dark);
                                                this.sync_theme_inputs(window, cx);
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("ts-mode-light")
                                            .small()
                                            .outline()
                                            .selected(theme.base_mode == ThemeBaseMode::Light)
                                            .label(ThemeBaseMode::Light.label())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme
                                                    .switch_base_mode(ThemeBaseMode::Light);
                                                this.sync_theme_inputs(window, cx);
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(rems(16.0))
                            .gap_1()
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child("Theme File Path (.resonance-theme.json)"),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .child(Input::new(&self.theme_file_path_input)),
                                    )
                                    .child(
                                        Button::new("ts-import-path")
                                            .small()
                                            .outline()
                                            .label("Import")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let raw = this
                                                    .theme_file_path_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                if raw.is_empty() {
                                                    this.error_banner = Some(
                                                        "Enter a theme file path or click 'Import Theme…'."
                                                            .into(),
                                                    );
                                                    cx.notify();
                                                    return;
                                                }
                                                this.import_theme_from_path(
                                                    &PathBuf::from(raw),
                                                    window,
                                                    cx,
                                                );
                                            })),
                                    )
                                    .child(
                                        Button::new("ts-export-path")
                                            .small()
                                            .outline()
                                            .label("Export")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.apply_theme_metadata_inputs(cx);
                                                let raw = this
                                                    .theme_file_path_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                let target = if raw.is_empty() {
                                                    ResonanceGuiTheme::themes_dir().join(
                                                        this.gui_theme.suggested_export_filename(),
                                                    )
                                                } else {
                                                    PathBuf::from(raw)
                                                };
                                                match this.gui_theme.export_to_file(&target) {
                                                    Ok(()) => {
                                                        this.status_banner = Some(format!(
                                                            "Exported theme to {}",
                                                            target.display()
                                                        ));
                                                        this.error_banner = None;
                                                        this.reload_saved_themes();
                                                    }
                                                    Err(e) => {
                                                        this.error_banner = Some(format!(
                                                            "Theme export failed: {e}"
                                                        ));
                                                    }
                                                }
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    ),
            )
            // Row 3: Saved User Themes Library (if any saved locally)
            .children((!self.saved_themes.is_empty()).then(|| {
                v_flex()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(theme.typography.small_font_size))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text_muted())
                            .child(theme.format_section_label(&format!(
                                "My Saved Themes ({})",
                                ResonanceGuiTheme::themes_dir().display()
                            ))),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .children(self.saved_themes.iter().enumerate().map(|(i, entry)| {
                                let load_path = entry.path.clone();
                                let del_path = entry.path.clone();
                                h_flex()
                                    .gap_2()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(theme.radius())
                                    .bg(theme.card_elevated_bg())
                                    .border_1()
                                    .border_color(theme.border())
                                    .items_center()
                                    .child(
                                        h_flex()
                                            .id(SharedString::from(format!("ts-saved-load-{i}")))
                                            .gap_1p5()
                                            .items_center()
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.import_theme_from_path(&load_path, window, cx);
                                            }))
                                            .child(
                                                div()
                                                    .size(px(10.0))
                                                    .rounded_full()
                                                    .bg(rgb(entry.bg_hex))
                                                    .border_1()
                                                    .border_color(rgb(entry.accent_hex)),
                                            )
                                            .child(
                                                div()
                                                    .size(px(10.0))
                                                    .rounded_full()
                                                    .bg(rgb(entry.accent_hex)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(theme.typography.small_font_size))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.text_primary())
                                                    .child(format!(
                                                        "{} ({})",
                                                        entry.name, entry.author
                                                    )),
                                            ),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "ts-saved-del-{i}"
                                        )))
                                        .xsmall()
                                        .ghost()
                                        .label("✕")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let _ = std::fs::remove_file(&del_path);
                                            this.reload_saved_themes();
                                            cx.notify();
                                        })),
                                    )
                            })),
                    )
            }))
            .into_any_element()
    }

    /// Reusable live Color Editor Bar for the currently selected `ColorToken`.
    fn render_active_color_inspector(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let token = self.selected_color_token;
        let hex_str = token.get_hex(theme).to_string();
        let hex_u32 = parse_hex_color(&hex_str).unwrap_or(0x6366F1);
        let (r, g, b) = rgb_channels(hex_u32);

        let rgb_row = |label: &'static str, ch: usize, val: u8, bar_hex: u32| {
            let pct = val as f32 / 255.0;
            h_flex()
                .w_full()
                .gap_2()
                .items_center()
                .child(
                    div()
                        .w(px(18.0))
                        .font_family(theme.mono_font())
                        .text_size(px(theme.typography.mono_font_size))
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(bar_hex))
                        .child(label),
                )
                .child(
                    div()
                        .flex_1()
                        .h(px(8.0))
                        .rounded_full()
                        .bg(theme.card_bg())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(pct))
                                .rounded_full()
                                .bg(rgb(bar_hex)),
                        ),
                )
                .child(
                    div()
                        .w(px(32.0))
                        .font_family(theme.mono_font())
                        .text_size(px(theme.typography.mono_font_size))
                        .text_color(theme.text_secondary())
                        .child(format!("{val:3}")),
                )
                .child(
                    Button::new(SharedString::from(format!("rgb-{ch}-m16")))
                        .xsmall()
                        .ghost()
                        .label("-16")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.nudge_selected_rgb(ch, -16, window, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("rgb-{ch}-m4")))
                        .xsmall()
                        .ghost()
                        .label("-4")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.nudge_selected_rgb(ch, -4, window, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("rgb-{ch}-p4")))
                        .xsmall()
                        .ghost()
                        .label("+4")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.nudge_selected_rgb(ch, 4, window, cx);
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("rgb-{ch}-p16")))
                        .xsmall()
                        .ghost()
                        .label("+16")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.nudge_selected_rgb(ch, 16, window, cx);
                        })),
                )
        };

        v_flex()
            .w_full()
            .p_4()
            .gap_3()
            .rounded(theme.radius_lg())
            .bg(theme.card_elevated_bg())
            .border_1()
            .border_color(rgb(theme.accent_primary_hex()).opacity(0.50))
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .flex_wrap()
                    .gap_3()
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child(
                                div()
                                    .size(px(40.0))
                                    .rounded(theme.radius())
                                    .bg(rgb(hex_u32))
                                    .border_2()
                                    .border_color(theme.text_primary()),
                            )
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(theme.typography.base_font_size))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.text_primary())
                                            .child(format!("Editing: {}", token.label())),
                                    )
                                    .child(
                                        div()
                                            .font_family(theme.mono_font())
                                            .text_size(px(theme.typography.mono_font_size))
                                            .text_color(theme.text_muted())
                                            .child(format!("{hex_str}  •  RGB({r}, {g}, {b})")),
                                    ),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().w(px(130.0)).child(Input::new(&self.theme_hex_input)))
                            .child(
                                Button::new("ts-apply-hex")
                                    .small()
                                    .primary()
                                    .label("Apply Hex")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let val =
                                            this.theme_hex_input.read(cx).value().to_string();
                                        match parse_hex_color(&val) {
                                            Ok(parsed) => {
                                                this.error_banner = None;
                                                this.set_selected_token_color(parsed, window, cx);
                                            }
                                            Err(e) => {
                                                this.error_banner = Some(e);
                                                cx.notify();
                                            }
                                        }
                                    })),
                            ),
                    ),
            )
            // Fine-grained RGB channel steppers
            .child(
                v_flex()
                    .gap_1p5()
                    .child(rgb_row("R", 0, r, 0xEF4444))
                    .child(rgb_row("G", 1, g, 0x10B981))
                    .child(rgb_row("B", 2, b, 0x3B82F6)),
            )
            // Curated audiophile quick swatch strip
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(theme.typography.small_font_size))
                            .text_color(theme.text_muted())
                            .mr_1()
                            .child("Swatches:"),
                    )
                    .children(CURATED_SWATCHES.into_iter().enumerate().map(|(i, sw)| {
                        let selected = sw == hex_u32;
                        div()
                            .id(SharedString::from(format!("ts-swatch-{i}")))
                            .size(px(22.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .bg(rgb(sw))
                            .border_2()
                            .border_color(if selected {
                                rgb(0xFFFFFF)
                            } else {
                                rgb(0xFFFFFF).opacity(0.18)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_selected_token_color(sw, window, cx);
                            }))
                    })),
            )
            .into_any_element()
    }

    fn render_token_grid(
        &self,
        title: &str,
        tokens: &[ColorToken],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        v_flex()
            .w_full()
            .p_4()
            .gap_3()
            .rounded(theme.radius_lg())
            .bg(theme.card_bg())
            .border_1()
            .border_color(theme.border())
            .child(
                div()
                    .text_size(px(theme.typography.small_font_size))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.text_muted())
                    .child(theme.format_section_label(title)),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .children(tokens.iter().copied().map(|tok| {
                        let is_sel = self.selected_color_token == tok;
                        let hex_s = tok.get_hex(theme).to_string();
                        let hex_u = parse_hex_color(&hex_s).unwrap_or(0x6366F1);

                        h_flex()
                            .id(SharedString::from(format!("tok-btn-{tok:?}")))
                            .w(px(210.0))
                            .gap_2p5()
                            .px_3()
                            .py_2()
                            .rounded(theme.radius())
                            .cursor_pointer()
                            .items_center()
                            .bg(if is_sel {
                                rgb(theme.accent_primary_hex()).opacity(0.20)
                            } else {
                                theme.card_elevated_bg()
                            })
                            .border_1()
                            .border_color(if is_sel {
                                rgb(theme.accent_primary_hex())
                            } else {
                                theme.border()
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select_color_token(tok, window, cx);
                            }))
                            .child(
                                div()
                                    .size(px(22.0))
                                    .rounded(px(5.0))
                                    .flex_shrink_0()
                                    .bg(rgb(hex_u))
                                    .border_1()
                                    .border_color(rgb(0xFFFFFF).opacity(0.25)),
                            )
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .text_size(px(theme.typography.small_font_size))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(tok.label()),
                                    )
                                    .child(
                                        div()
                                            .font_family(theme.mono_font())
                                            .text_size(px(theme.typography.mono_font_size - 1.0))
                                            .text_color(theme.text_muted())
                                            .child(hex_s),
                                    ),
                            )
                    })),
            )
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Sub-Tab 1: Component, Text & Badge Colors
    // -------------------------------------------------------------------------

    fn render_ts_colors_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        v_flex()
            .w_full()
            .gap_4()
            .child(self.render_active_color_inspector(cx))
            .child(self.render_token_grid("Layout & Backgrounds", &ColorToken::LAYOUT_TOKENS, cx))
            .child(self.render_token_grid("Text & Synchronized Lyrics", &ColorToken::TEXT_TOKENS, cx))
            .child(self.render_token_grid("Accents, Buttons & Status Badges", &ColorToken::ACCENT_TOKENS, cx))
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Sub-Tab 2: Typography, Font Families, Sizes & Styles
    // -------------------------------------------------------------------------

    fn render_ts_typography_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let typo = &theme.typography;

        let size_stepper = |id_prefix: &'static str,
                            label: &'static str,
                            value_text: String,
                            on_dec: Box<dyn Fn(&mut ResonanceApp)>,
                            on_inc: Box<dyn Fn(&mut ResonanceApp)>| {
            h_flex()
                .w(px(300.0))
                .justify_between()
                .items_center()
                .px_3()
                .py_2()
                .rounded(theme.radius())
                .bg(theme.card_elevated_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    div()
                        .text_size(px(theme.typography.small_font_size))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_primary())
                        .child(label),
                )
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-dec")))
                                .xsmall()
                                .outline()
                                .label("−")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    on_dec(this);
                                    this.apply_and_save_theme(Some(window), cx);
                                })),
                        )
                        .child(
                            div()
                                .w(px(54.0))
                                .text_center()
                                .font_family(theme.mono_font())
                                .text_size(px(theme.typography.mono_font_size))
                                .text_color(theme.text_primary())
                                .child(value_text),
                        )
                        .child(
                            Button::new(SharedString::from(format!("{id_prefix}-inc")))
                                .xsmall()
                                .outline()
                                .label("+")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    on_inc(this);
                                    this.apply_and_save_theme(Some(window), cx);
                                })),
                        ),
                )
        };

        v_flex()
            .w_full()
            .gap_4()
            // Font Families Card
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_4()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(theme.typography.small_font_size))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text_muted())
                            .child(theme.format_section_label("Font Families")),
                    )
                    // UI Font Family
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(150.0))
                                            .text_size(px(theme.typography.small_font_size))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child("Primary UI Font"),
                                    )
                                    .child(
                                        div()
                                            .w(px(240.0))
                                            .child(Input::new(&self.theme_ui_font_input)),
                                    )
                                    .child(
                                        Button::new("ts-apply-ui-font")
                                            .small()
                                            .primary()
                                            .label("Apply")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.typography.ui_font_family = this
                                                    .theme_ui_font_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(UI_FONT_PRESETS.into_iter().enumerate().map(
                                        |(i, fam)| {
                                            let active = typo.ui_font_family == fam;
                                            Button::new(SharedString::from(format!("ui-fam-{i}")))
                                                .xsmall()
                                                .outline()
                                                .selected(active)
                                                .label(if fam == ".SystemUIFont" {
                                                    "System Default"
                                                } else {
                                                    fam
                                                })
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.gui_theme.typography.ui_font_family =
                                                        fam.to_string();
                                                    this.theme_ui_font_input.update(
                                                        cx,
                                                        |s, cx| {
                                                            s.set_value(
                                                                fam.to_string(),
                                                                window,
                                                                cx,
                                                            )
                                                        },
                                                    );
                                                    this.apply_and_save_theme(Some(window), cx);
                                                }))
                                        },
                                    )),
                            ),
                    )
                    // Monospace Font Family
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(150.0))
                                            .text_size(px(theme.typography.small_font_size))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child("Monospace / Technical"),
                                    )
                                    .child(
                                        div()
                                            .w(px(240.0))
                                            .child(Input::new(&self.theme_mono_font_input)),
                                    )
                                    .child(
                                        Button::new("ts-apply-mono-font")
                                            .small()
                                            .primary()
                                            .label("Apply")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.typography.mono_font_family = this
                                                    .theme_mono_font_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(MONO_FONT_PRESETS.into_iter().enumerate().map(
                                        |(i, fam)| {
                                            let active = typo.mono_font_family == fam;
                                            Button::new(SharedString::from(format!("mono-fam-{i}")))
                                                .xsmall()
                                                .outline()
                                                .selected(active)
                                                .label(fam)
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.gui_theme.typography.mono_font_family =
                                                        fam.to_string();
                                                    this.theme_mono_font_input.update(
                                                        cx,
                                                        |s, cx| {
                                                            s.set_value(
                                                                fam.to_string(),
                                                                window,
                                                                cx,
                                                            )
                                                        },
                                                    );
                                                    this.apply_and_save_theme(Some(window), cx);
                                                }))
                                        },
                                    )),
                            ),
                    )
                    // Lyrics Font Family
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(150.0))
                                            .text_size(px(theme.typography.small_font_size))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child("Lyrics Font Family"),
                                    )
                                    .child(
                                        div()
                                            .w(px(240.0))
                                            .child(Input::new(&self.theme_lyrics_font_input)),
                                    )
                                    .child(
                                        Button::new("ts-apply-lyrics-font")
                                            .small()
                                            .primary()
                                            .label("Apply")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.typography.lyrics_font_family = this
                                                    .theme_lyrics_font_input
                                                    .read(cx)
                                                    .value()
                                                    .trim()
                                                    .to_string();
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(
                                        ["", "Georgia", "Noto Serif", "Inter", "DejaVu Sans", "JetBrains Mono"]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(i, fam)| {
                                                let active = typo.lyrics_font_family == fam;
                                                Button::new(SharedString::from(format!(
                                                    "lyr-fam-{i}"
                                                )))
                                                .xsmall()
                                                .outline()
                                                .selected(active)
                                                .label(if fam.is_empty() {
                                                    "Match UI Font"
                                                } else {
                                                    fam
                                                })
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.gui_theme
                                                            .typography
                                                            .lyrics_font_family = fam.to_string();
                                                        this.theme_lyrics_font_input.update(
                                                            cx,
                                                            |s, cx| {
                                                                s.set_value(
                                                                    fam.to_string(),
                                                                    window,
                                                                    cx,
                                                                )
                                                            },
                                                        );
                                                        this.apply_and_save_theme(Some(window), cx);
                                                    },
                                                ))
                                            }),
                                    ),
                            ),
                    ),
            )
            // Font Sizes, Weights & Styles Card
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_4()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(theme.typography.small_font_size))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text_muted())
                            .child(theme.format_section_label("Font Sizes, Weights & Styles")),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2p5()
                            .child(size_stepper(
                                "fs-base",
                                "Base UI Font Size",
                                format!("{:.0} px", typo.base_font_size),
                                Box::new(|app| app.gui_theme.typography.base_font_size -= 1.0),
                                Box::new(|app| app.gui_theme.typography.base_font_size += 1.0),
                            ))
                            .child(size_stepper(
                                "fs-heading",
                                "Heading Font Size",
                                format!("{:.0} px", typo.heading_font_size),
                                Box::new(|app| app.gui_theme.typography.heading_font_size -= 1.0),
                                Box::new(|app| app.gui_theme.typography.heading_font_size += 1.0),
                            ))
                            .child(size_stepper(
                                "fs-small",
                                "Small / Label Size",
                                format!("{:.0} px", typo.small_font_size),
                                Box::new(|app| app.gui_theme.typography.small_font_size -= 1.0),
                                Box::new(|app| app.gui_theme.typography.small_font_size += 1.0),
                            ))
                            .child(size_stepper(
                                "fs-mono",
                                "Monospace / Spec Size",
                                format!("{:.0} px", typo.mono_font_size),
                                Box::new(|app| app.gui_theme.typography.mono_font_size -= 1.0),
                                Box::new(|app| app.gui_theme.typography.mono_font_size += 1.0),
                            ))
                            .child(size_stepper(
                                "fs-lyrics",
                                "Lyrics Base Size",
                                format!("{:.0} px", typo.lyrics_font_size),
                                Box::new(|app| app.gui_theme.typography.lyrics_font_size -= 1.0),
                                Box::new(|app| app.gui_theme.typography.lyrics_font_size += 1.0),
                            ))
                            .child(size_stepper(
                                "fs-lscale",
                                "Active Lyric Emphasis",
                                format!("{:.2}×", typo.lyrics_active_scale),
                                Box::new(|app| app.gui_theme.typography.lyrics_active_scale -= 0.05),
                                Box::new(|app| app.gui_theme.typography.lyrics_active_scale += 0.05),
                            )),
                    )
                    // Weights & Style Toggles
                    .child(
                        v_flex()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(140.0))
                                            .text_size(px(theme.typography.small_font_size))
                                            .text_color(theme.text_muted())
                                            .child("UI Font Weight:"),
                                    )
                                    .children(GuiFontWeight::ALL.into_iter().map(|w| {
                                        Button::new(SharedString::from(format!("ui-wt-{w:?}")))
                                            .xsmall()
                                            .outline()
                                            .selected(typo.ui_font_weight == w)
                                            .label(w.label())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.gui_theme.typography.ui_font_weight = w;
                                                this.apply_and_save_theme(Some(window), cx);
                                            }))
                                    })),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .w(px(140.0))
                                            .text_size(px(theme.typography.small_font_size))
                                            .text_color(theme.text_muted())
                                            .child("Heading Weight:"),
                                    )
                                    .children(
                                        [
                                            GuiFontWeight::Medium,
                                            GuiFontWeight::Semibold,
                                            GuiFontWeight::Bold,
                                            GuiFontWeight::ExtraBold,
                                        ]
                                        .into_iter()
                                        .map(|w| {
                                            Button::new(SharedString::from(format!("hd-wt-{w:?}")))
                                                .xsmall()
                                                .outline()
                                                .selected(typo.heading_font_weight == w)
                                                .label(w.label())
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.gui_theme.typography.heading_font_weight =
                                                        w;
                                                    this.apply_and_save_theme(Some(window), cx);
                                                }))
                                        }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .pt_1()
                                    .child(
                                        Button::new("ts-toggle-lyrics-italic")
                                            .small()
                                            .outline()
                                            .selected(typo.lyrics_italic)
                                            .label(if typo.lyrics_italic {
                                                "Italic Lyrics: ON"
                                            } else {
                                                "Italic Lyrics: OFF"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.typography.lyrics_italic =
                                                    !this.gui_theme.typography.lyrics_italic;
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("ts-toggle-uppercase")
                                            .small()
                                            .outline()
                                            .selected(typo.uppercase_section_labels)
                                            .label(if typo.uppercase_section_labels {
                                                "Uppercase Section Headers: ON"
                                            } else {
                                                "Uppercase Section Headers: OFF"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.typography.uppercase_section_labels =
                                                    !this
                                                        .gui_theme
                                                        .typography
                                                        .uppercase_section_labels;
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            // Live Typography & Lyrics Sample Preview
            .child({
                let mut active_lyric = div()
                    .font_family(theme.lyrics_font())
                    .text_size(px(typo.lyrics_font_size * typo.lyrics_active_scale))
                    .font_weight(FontWeight::BOLD)
                    .text_color(rgb(theme.hex(&theme.colors.lyrics_active, 0xFFFFFF)));
                if typo.lyrics_italic {
                    active_lyric = active_lyric.italic();
                }

                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_elevated_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(px(typo.small_font_size))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme.accent_primary_hex()))
                            .child(theme.format_section_label("Live Typography Preview")),
                    )
                    .child(
                        div()
                            .text_size(px(typo.heading_font_size))
                            .font_weight(typo.heading_font_weight.to_gpui())
                            .text_color(theme.text_primary())
                            .child("Kind of Blue — Miles Davis (1959)"),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font())
                            .text_size(px(typo.mono_font_size))
                            .text_color(rgb(theme.hex(&theme.colors.badge_bit_perfect_text, 0x6EE7B7)))
                            .child("FLAC 24-bit / 192 kHz  •  00:04:12"),
                    )
                    .child(active_lyric.child("Sample active lyric line"))
            })
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Sub-Tab 3: Transparency, Native Window Glass & Corner Radius
    // -------------------------------------------------------------------------

    fn render_ts_transparency_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let surf = &theme.surfaces;

        let pct_row = |id: &'static str,
                       label: &'static str,
                       desc: &'static str,
                       val: f32,
                       on_delta: fn(&mut ResonanceApp, f32)| {
            let pct = (val.clamp(0.0, 1.0) * 100.0).round() as u32;

            v_flex()
                .w_full()
                .min_w_0()
                .p_3()
                .gap_2()
                .rounded(theme.radius())
                .bg(theme.card_elevated_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_wrap()
                        .justify_between()
                        .items_center()
                        .gap_3()
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w(rems(14.0))
                                .child(
                                    div()
                                        .text_size(theme.font_base())
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text_primary())
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_size(theme.font_small())
                                        .text_color(theme.text_muted())
                                        .child(desc),
                                ),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .gap_1()
                                .items_center()
                                .child(
                                    Button::new(SharedString::from(format!("{id}-m10")))
                                        .small()
                                        .outline()
                                        .label("-10%")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            on_delta(this, -0.10);
                                            this.apply_and_save_theme(Some(window), cx);
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("{id}-m5")))
                                        .small()
                                        .outline()
                                        .label("-5%")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            on_delta(this, -0.05);
                                            this.apply_and_save_theme(Some(window), cx);
                                        })),
                                )
                                .child(
                                    div()
                                        .w(rems(3.25))
                                        .text_center()
                                        .font_family(theme.mono_font())
                                        .text_size(theme.font_mono())
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(theme.accent_primary_hex()))
                                        .child(format!("{pct}%")),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("{id}-p5")))
                                        .small()
                                        .outline()
                                        .label("+5%")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            on_delta(this, 0.05);
                                            this.apply_and_save_theme(Some(window), cx);
                                        })),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("{id}-p10")))
                                        .small()
                                        .outline()
                                        .label("+10%")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            on_delta(this, 0.10);
                                            this.apply_and_save_theme(Some(window), cx);
                                        })),
                                ),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .h(px(6.0))
                        .rounded_full()
                        .bg(theme.card_bg())
                        .overflow_hidden()
                        .child(
                            div()
                                .h_full()
                                .w(relative(val.clamp(0.0, 1.0)))
                                .rounded_full()
                                .bg(rgb(theme.accent_primary_hex())),
                        ),
                )
        };

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            // Native OS Window Backdrop Card
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text_muted())
                            .child(theme.format_section_label("Window Backdrop & Corners")),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_4()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .children(WindowBackdropMode::ALL.into_iter().map(|mode| {
                                        Button::new(SharedString::from(format!("wb-{mode:?}")))
                                            .small()
                                            .outline()
                                            .selected(surf.window_backdrop == mode)
                                            .label(mode.label())
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.gui_theme.set_window_backdrop(mode);
                                                this.apply_and_save_theme(Some(window), cx);
                                            }))
                                    })),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child("Corner Radius:"),
                                    )
                                    .child(
                                        Button::new("rad-m2")
                                            .xsmall()
                                            .outline()
                                            .label("-2px")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.surfaces.corner_radius_px -= 2.0;
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .w(rems(3.25))
                                            .text_center()
                                            .font_family(theme.mono_font())
                                            .text_size(theme.font_mono())
                                            .text_color(theme.text_primary())
                                            .child(format!("{:.0} px", surf.corner_radius_px)),
                                    )
                                    .child(
                                        Button::new("rad-p2")
                                            .xsmall()
                                            .outline()
                                            .label("+2px")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.surfaces.corner_radius_px += 2.0;
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .text_color(theme.text_muted())
                            .child("Choose a window style or fine-tune opacity below."),
                    ),
            )
            // Per-Surface Opacity Sliders
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_2p5()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(pct_row(
                        "op-win",
                        "Window Opacity",
                        "Main window translucency over desktop background",
                        surf.window_opacity,
                        |a, d| a.gui_theme.surfaces.window_opacity += d,
                    ))
                    .child(pct_row(
                        "op-side",
                        "Sidebar Opacity",
                        "Left navigation panel opacity",
                        surf.sidebar_opacity,
                        |a, d| a.gui_theme.surfaces.sidebar_opacity += d,
                    ))
                    .child(pct_row(
                        "op-top",
                        "Top Bar Opacity",
                        "Search and filter bar opacity",
                        surf.top_bar_opacity,
                        |a, d| a.gui_theme.surfaces.top_bar_opacity += d,
                    ))
                    .child(pct_row(
                        "op-tp",
                        "Transport Bar Opacity",
                        "Bottom playback bar opacity",
                        surf.transport_bar_opacity,
                        |a, d| a.gui_theme.surfaces.transport_bar_opacity += d,
                    ))
                    .child(pct_row(
                        "op-card",
                        "Cards & Panels Opacity",
                        "Album tiles, settings cards, and dialogs",
                        surf.card_opacity,
                        |a, d| a.gui_theme.surfaces.card_opacity += d,
                    ))
                    .child(pct_row(
                        "op-np",
                        "Now Playing Overlay Opacity",
                        "Lyrics and track info panels over the Now Playing backdrop",
                        surf.now_playing_glass_opacity,
                        |a, d| a.gui_theme.surfaces.now_playing_glass_opacity += d,
                    ))
                    .child(pct_row(
                        "op-tint",
                        "Album-Art Backdrop Tint",
                        "Blends the Now Playing background toward the current cover art",
                        surf.now_playing_album_tint_strength,
                        |a, d| a.gui_theme.surfaces.now_playing_album_tint_strength += d,
                    ))
                    .child(pct_row(
                        "op-border",
                        "Border Opacity",
                        "Panel border and divider visibility",
                        surf.border_opacity,
                        |a, d| a.gui_theme.surfaces.border_opacity += d,
                    )),
            )
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Sub-Tab 4: VU Meters & Audio Visualizers Customization (With Live Preview)
    // -------------------------------------------------------------------------

    fn render_ts_visualizers_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let vu = &theme.visualizers;
        let palette = self.active_palette();
        let preview_style = if self.vu_style == VuStyle::Off {
            VuStyle::AnalogNeedle
        } else {
            self.vu_style
        };
        let is_actually_playing = self
            .active_zone()
            .is_some_and(|z| z.state.status == resonance_core::PlaybackStatus::Playing);
        let (preview_meters, is_live_pcm) = preview_meters_for_studio(
            &self.live_meters,
            is_actually_playing,
            self.anim_secs,
        );

        let style_tokens = vu_style_color_tokens(preview_style);

        let style_controls_row: Option<AnyElement> = match self.vu_style {
            style if style.supports_analog_face_presets() => Some(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(theme.typography.small_font_size))
                            .text_color(theme.text_muted())
                            .child("Analog Dial Face Presets:"),
                    )
                    .children(AnalogFacePreset::ALL.into_iter().map(|fp| {
                        let active = fp.matches(vu);
                        let btn = Button::new(SharedString::from(format!("an-face-{fp:?}")))
                            .xsmall()
                            .label(fp.label());
                        let btn = if active { btn.primary() } else { btn.outline() };
                        btn.selected(active).on_click(cx.listener(
                            move |this, _, window, cx| {
                                fp.apply(&mut this.gui_theme.visualizers);
                                this.gui_theme.visualizers.follow_album_palette = false;
                                this.apply_and_save_theme(Some(window), cx);
                                this.sync_theme_inputs(window, cx);
                            },
                        ))
                    }))
                    .into_any_element(),
            ),
            VuStyle::StudioLed => Some(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_size(px(theme.typography.small_font_size))
                            .text_color(theme.text_muted())
                            .child("LED Segments:"),
                    )
                    .children([16usize, 24, 28, 36, 48].into_iter().map(|cnt| {
                        let active = vu.led_segment_count == cnt;
                        let btn = Button::new(SharedString::from(format!("led-cnt-{cnt}")))
                            .xsmall()
                            .label(format!("{cnt}"));
                        let btn = if active { btn.primary() } else { btn.outline() };
                        btn.selected(active)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.gui_theme.visualizers.led_segment_count = cnt;
                                this.apply_and_save_theme(Some(window), cx);
                            }))
                    }))
                    .child(
                        Button::new("led-dim-dec")
                            .xsmall()
                            .outline()
                            .label("Unlit Dim −")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.led_unlit_opacity -= 0.04;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .child(
                        Button::new("led-dim-inc")
                            .xsmall()
                            .outline()
                            .label("Unlit Dim +")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.led_unlit_opacity += 0.04;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .into_any_element(),
            ),
            VuStyle::SpectrumBars | VuStyle::ParticleSpectrum | VuStyle::DotMatrixSpectrum => Some(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("sp-refl")
                            .xsmall()
                            .outline()
                            .selected(vu.spectrum_show_reflection)
                            .label(if vu.spectrum_show_reflection {
                                "Floor Reflection: ON"
                            } else {
                                "Floor Reflection: OFF"
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.spectrum_show_reflection =
                                    !this.gui_theme.visualizers.spectrum_show_reflection;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .child(
                        Button::new("sp-gap-dec")
                            .xsmall()
                            .outline()
                            .label("Bar Gap −")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.spectrum_bar_gap_px -= 0.5;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font())
                            .text_size(px(theme.typography.mono_font_size))
                            .text_color(theme.text_muted())
                            .child(format!("{:.1}px", vu.spectrum_bar_gap_px)),
                    )
                    .child(
                        Button::new("sp-gap-inc")
                            .xsmall()
                            .outline()
                            .label("Bar Gap +")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.spectrum_bar_gap_px += 0.5;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .into_any_element(),
            ),
            VuStyle::Oscilloscope => Some(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("sc-thick-dec")
                            .xsmall()
                            .outline()
                            .label("Trace Width −")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.scope_trace_thickness -= 0.3;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font())
                            .text_size(px(theme.typography.mono_font_size))
                            .text_color(theme.text_muted())
                            .child(format!("{:.1}px", vu.scope_trace_thickness)),
                    )
                    .child(
                        Button::new("sc-thick-inc")
                            .xsmall()
                            .outline()
                            .label("Trace Width +")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.scope_trace_thickness += 0.3;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .child(
                        Button::new("sc-glow-dec")
                            .xsmall()
                            .outline()
                            .label("Phosphor Glow −")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.scope_glow_opacity -= 0.08;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .child(
                        Button::new("sc-glow-inc")
                            .xsmall()
                            .outline()
                            .label("Phosphor Glow +")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.gui_theme.visualizers.scope_glow_opacity += 0.08;
                                this.apply_and_save_theme(Some(window), cx);
                            })),
                    )
                    .into_any_element(),
            ),
            // Frameless VU styles (Horizon VU, Tube Glow) and Off intentionally have no dial-face presets.
            _ => None,
        };

        v_flex()
            .w_full()
            .gap_4()
            // Live Animated VU Meter / Visualizer Preview Card
            .child(
                v_flex()
                    .w_full()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .items_center()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(VuStyle::ALL.into_iter().map(|st| {
                                        let active = self.vu_style == st;
                                        let btn = Button::new(SharedString::from(format!(
                                            "ts-vu-st-{st:?}"
                                        )))
                                        .small()
                                        .label(st.label());
                                        let btn = if active { btn.primary() } else { btn.outline() };
                                        btn.selected(active).on_click(cx.listener(
                                            move |this, _, window, cx| {
                                                this.vu_style = st;
                                                if st != VuStyle::Off {
                                                    this.last_vu_style = st;
                                                }
                                                this.gui_theme.visualizers.default_style = st;
                                                let first_tok = default_vu_color_token(st);
                                                this.select_color_token(first_tok, window, cx);
                                                this.apply_and_save_theme(Some(window), cx);
                                            },
                                        ))
                                    })),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Button::new("ts-vu-follow-album")
                                            .small()
                                            .outline()
                                            .selected(vu.follow_album_palette)
                                            .label(if vu.follow_album_palette {
                                                "Album-Art Color Sync: ON"
                                            } else {
                                                "Album-Art Color Sync: OFF (Custom Colors)"
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.visualizers.follow_album_palette =
                                                    !this
                                                        .gui_theme
                                                        .visualizers
                                                        .follow_album_palette;
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("ts-vu-op-dec")
                                            .xsmall()
                                            .outline()
                                            .label("Panel −")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.visualizers.panel_opacity -= 0.08;
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    )
                                    .child(
                                        div()
                                            .font_family(theme.mono_font())
                                            .text_size(px(theme.typography.mono_font_size))
                                            .text_color(theme.text_muted())
                                            .child(format!(
                                                "{:.0}%",
                                                vu.panel_opacity * 100.0
                                            )),
                                    )
                                    .child(
                                        Button::new("ts-vu-op-inc")
                                            .xsmall()
                                            .outline()
                                            .label("Panel +")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.gui_theme.visualizers.panel_opacity += 0.08;
                                                this.apply_and_save_theme(Some(window), cx);
                                            })),
                                    ),
                            ),
                    )
                    .child(render_visualizer_panel(
                        preview_style,
                        &preview_meters,
                        &palette,
                        theme,
                        is_live_pcm,
                        true,
                    ))
                    .children(style_controls_row),
            )
            // Visualizer Color Tokens + Active Color Inspector
            .child(self.render_token_grid(
                &format!("{} Colors", preview_style.label()),
                style_tokens,
                cx,
            ))
            .child(self.render_active_color_inspector(cx))
            .into_any_element()
    }
}

fn vu_style_color_tokens(style: VuStyle) -> &'static [ColorToken] {
    match style {
        VuStyle::AnalogNeedle
        | VuStyle::ClassicDomeVu
        | VuStyle::DualNeedleGlass
        | VuStyle::Off => &ColorToken::VU_ANALOG_TOKENS,
        VuStyle::MinimalistArcVu => &ColorToken::VU_HORIZON_TOKENS,
        VuStyle::WarmAmberVu => &ColorToken::VU_TUBE_GLOW_TOKENS,
        VuStyle::StudioLed => &ColorToken::VU_LED_TOKENS,
        VuStyle::SpectrumBars | VuStyle::ParticleSpectrum | VuStyle::DotMatrixSpectrum => {
            &ColorToken::VU_SPECTRUM_TOKENS
        }
        VuStyle::Oscilloscope => &ColorToken::VU_SCOPE_TOKENS,
    }
}

fn default_vu_color_token(style: VuStyle) -> ColorToken {
    match style {
        VuStyle::AnalogNeedle
        | VuStyle::ClassicDomeVu
        | VuStyle::DualNeedleGlass
        | VuStyle::Off => ColorToken::AnalogFaceTop,
        VuStyle::MinimalistArcVu => ColorToken::AnalogPeakMarker,
        VuStyle::WarmAmberVu => ColorToken::AnalogFaceTop,
        VuStyle::StudioLed => ColorToken::LedLow,
        VuStyle::SpectrumBars | VuStyle::ParticleSpectrum | VuStyle::DotMatrixSpectrum => {
            ColorToken::SpectrumMid
        }
        VuStyle::Oscilloscope => ColorToken::ScopeLeft,
    }
}

#[cfg(test)]
mod tests {
    use super::{default_vu_color_token, vu_style_color_tokens};
    use crate::theme::ColorToken;
    use crate::visualizers::VuStyle;

    #[test]
    fn vu_style_color_tokens_exclude_unused_dial_face_tokens_on_frameless_styles() {
        for style in VuStyle::ALL {
            let tokens = vu_style_color_tokens(style);
            let default_tok = default_vu_color_token(style);
            assert!(
                tokens.contains(&default_tok),
                "default token {default_tok:?} must belong to {style:?}'s token set"
            );
        }

        let horizon_tokens = vu_style_color_tokens(VuStyle::MinimalistArcVu);
        assert!(!horizon_tokens.contains(&ColorToken::AnalogBezel));
        assert!(!horizon_tokens.contains(&ColorToken::AnalogFaceTop));
        assert!(!horizon_tokens.contains(&ColorToken::AnalogFaceBottom));
        assert!(horizon_tokens.contains(&ColorToken::AnalogNeedle));
        assert!(horizon_tokens.contains(&ColorToken::AnalogScale));

        let tube_tokens = vu_style_color_tokens(VuStyle::WarmAmberVu);
        assert!(!tube_tokens.contains(&ColorToken::AnalogBezel));
        assert!(!tube_tokens.contains(&ColorToken::AnalogFaceBottom));
        assert!(tube_tokens.contains(&ColorToken::AnalogFaceTop));
        assert!(tube_tokens.contains(&ColorToken::AnalogNeedle));
    }
}
