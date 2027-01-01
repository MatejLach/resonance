//! Isolated Plugin Manager & Bit-Perfect Mode UI (`Settings → Plugins`).
//!
//! Renders:
//! - Global Bit-Perfect Mode banner with one-click restoration (disabling all signal-modifying plugins)
//! - Single-file `.rplugin` package installer (works in both All-in-One and Remote GUI modes)
//! - Optional standalone official reference audio plugins (Software Volume, Crossfeed, Tone EQ)
//! - Installed plugin cards with sandbox permission badges, fault alerts, source/renderer actions,
//!   and automatic schema-driven controls for any third-party plugin's settings.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{Disableable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use crate::ui_prelude::*;
use resonance_core::{
    AddZoneDspInstanceRequest, PluginCapability, PluginInfo, PluginSettingKind,
    PluginSettingSchema, PluginSourceSyncMode, PluginSourceSyncState, PluginSourceSyncStatus,
    PluginStatus, PluginUiElement, PluginUiSchema, UpdatePluginSettingsRequest,
    UpdateZoneDspInstanceRequest, ZoneDspInstanceInfo,
};
use serde_json::{Map, Value};

use crate::app::ResonanceApp;
use crate::plugin_canvas::PluginUiTarget;
use crate::visualizers::{SpinnerSpec, render_spinner};

/// Active inline text/secret/file editor target for global or declarative plugin settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PluginSettingEditTarget {
    GlobalString {
        plugin_id: String,
        key: String,
    },
    GlobalFile {
        plugin_id: String,
        key: String,
    },
    DeclarativeString {
        target: PluginUiTarget,
        key: String,
    },
}

/// Active inline text/secret/file editor target for per-zone DSP settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ZoneDspSettingEditTarget {
    String {
        zone_id: String,
        instance_id: String,
        key: String,
    },
    File {
        zone_id: String,
        instance_id: String,
        key: String,
    },
}

/// Extract the first `http://...` or `https://...` example URL from a setting description, if any.
fn extract_example_url(description: Option<&str>) -> Option<String> {
    let desc = description?;
    for token in desc.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | '.' | ';' | '"' | '\''));
        if cleaned.starts_with("http://") || cleaned.starts_with("https://") {
            return Some(cleaned.to_string());
        }
    }
    None
}

/// Build a context-appropriate placeholder for a plugin setting input field.
pub(crate) fn plugin_setting_placeholder(schema: &PluginSettingSchema) -> String {
    let key_lc = schema.key.to_ascii_lowercase();
    let label_lc = schema.label.to_ascii_lowercase();
    let desc_lc = schema
        .description
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();

    match schema.kind {
        PluginSettingKind::File => {
            if key_lc.contains("ir")
                || key_lc.contains("wav")
                || label_lc.contains("impulse")
                || desc_lc.contains(".wav")
            {
                "/path/to/filter.wav".to_string()
            } else {
                "/path/to/file".to_string()
            }
        }
        PluginSettingKind::Secret => {
            if label_lc.contains("api key") && label_lc.contains("password") {
                "Enter password or API key...".to_string()
            } else if label_lc.contains("api key") {
                "Enter API key...".to_string()
            } else if label_lc.contains("token") {
                "Enter token...".to_string()
            } else {
                "Enter password...".to_string()
            }
        }
        PluginSettingKind::String => {
            if key_lc.contains("url") || key_lc.contains("base") || label_lc.contains("url") {
                return extract_example_url(schema.description.as_deref())
                    .unwrap_or_else(|| "https://example.com".to_string());
            }
            let clean_label = schema
                .label
                .split('(')
                .next()
                .unwrap_or(&schema.label)
                .trim();
            if clean_label.is_empty() {
                "Enter value...".to_string()
            } else {
                let first_lower = clean_label
                    .split_whitespace()
                    .map(|w| {
                        if matches!(w, "ID" | "URL" | "API" | "IP" | "LAN" | "NAS" | "DNS") {
                            w.to_string()
                        } else {
                            w.to_ascii_lowercase()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("Enter {first_lower}...")
            }
        }
        PluginSettingKind::Number | PluginSettingKind::Boolean | PluginSettingKind::Select => {
            "Enter value...".to_string()
        }
    }
}

fn elements_have_connection_verify_action(elements: &[PluginUiElement]) -> bool {
    elements.iter().any(|el| match el {
        PluginUiElement::ActionBar { actions } => actions.iter().any(|act| {
            let id = act.id.to_ascii_lowercase();
            let label = act.label.to_ascii_lowercase();
            matches!(id.as_str(), "verify_connection" | "test_connection")
                || label.contains("verify connection")
                || label.contains("test connection")
        }),
        PluginUiElement::Section { elements, .. } => {
            elements_have_connection_verify_action(elements)
        }
        _ => false,
    })
}

/// Returns `true` when a plugin's declarative UI already exposes a Verify/Test Connection action,
/// so the card header does not show a duplicate `Test` button next to sync actions.
pub(crate) fn plugin_ui_has_connection_verify_action(ui: Option<&PluginUiSchema>) -> bool {
    ui.is_some_and(|schema| elements_have_connection_verify_action(&schema.elements))
}

fn format_elapsed_short(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1}s", (ms as f64) / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

/// Format live progress details shown inside a `music_source` plugin card while syncing.
pub(crate) fn format_sync_progress_summary(st: &PluginSourceSyncStatus) -> String {
    let mut parts = Vec::new();
    if st.pages_fetched > 0 {
        parts.push(format!("Page {}", st.pages_fetched));
    }
    parts.push(format!("{} scanned", st.tracks_scanned));
    parts.push(format!("{} new", st.new_tracks));
    match st.mode {
        PluginSourceSyncMode::Incremental => {
            if st.skipped_tracks > 0 {
                parts.push(format!("{} unchanged", st.skipped_tracks));
            }
        }
        PluginSourceSyncMode::Full => {
            if st.updated_tracks > 0 {
                parts.push(format!("{} updated", st.updated_tracks));
            }
        }
    }
    parts.push(format_elapsed_short(st.elapsed_ms));
    parts.join(" · ")
}

/// Format a concise completion/stop summary banner for a finished source plugin sync.
pub(crate) fn format_sync_outcome_banner(st: &PluginSourceSyncStatus) -> String {
    let elapsed = format_elapsed_short(st.elapsed_ms);
    match st.state {
        PluginSourceSyncState::Cancelled => {
            format!(
                "Stopped sync for '{}' ({} new, {} scanned, {})",
                st.plugin_name, st.new_tracks, st.tracks_scanned, elapsed
            )
        }
        PluginSourceSyncState::Completed => match st.mode {
            PluginSourceSyncMode::Incremental => format!(
                "Updated '{}': {} new, {} unchanged ({})",
                st.plugin_name, st.new_tracks, st.skipped_tracks, elapsed
            ),
            PluginSourceSyncMode::Full => {
                if st.removed_tracks > 0 {
                    format!(
                        "Full sync of '{}': {} new, {} updated, {} removed ({})",
                        st.plugin_name,
                        st.new_tracks,
                        st.updated_tracks,
                        st.removed_tracks,
                        elapsed
                    )
                } else {
                    format!(
                        "Full sync of '{}': {} new, {} updated ({})",
                        st.plugin_name, st.new_tracks, st.updated_tracks, elapsed
                    )
                }
            }
        },
        PluginSourceSyncState::Failed => format!(
            "{} sync failed: {}",
            st.plugin_name,
            crate::app::format_user_error_message(
                st.last_error.as_deref().unwrap_or("unknown error")
            )
        ),
        _ => format!("Sync update for '{}'", st.plugin_name),
    }
}

#[inline]
fn styled_btn(btn: Button, _theme: &crate::theme::ResonanceGuiTheme) -> Button {
    btn
}

const OFFICIAL_MUSIC_SOURCE_PLUGINS: &[(&str, &str, &str)] = &[
    (
        "org.resonance.source.subsonic",
        "Subsonic / OpenSubsonic",
        "Stream raw lossless music from Navidrome, Gonic, and Subsonic servers",
    ),
    (
        "org.resonance.source.jellyfin",
        "Jellyfin",
        "Stream music from a Jellyfin server via password or Quick Connect",
    ),
    (
        "org.resonance.source.emby",
        "Emby",
        "Stream music from an Emby server with your account",
    ),
    (
        "org.resonance.source.plex",
        "Plex Media Server",
        "Stream music from Plex via plex.tv PIN sign-in",
    ),
];

const OFFICIAL_RENDERER_PROTOCOL_PLUGINS: &[(&str, &str, &str)] = &[
    (
        "org.resonance.renderer.sonos",
        "Sonos",
        "Sonos speakers up to 24-bit/48 kHz (S2) or 16-bit/48 kHz (S1)",
    ),
    (
        "org.resonance.renderer.chromecast",
        "Google Cast / Chromecast",
        "Google Cast receivers up to 24-bit/96 kHz",
    ),
    (
        "org.resonance.renderer.airplay",
        "AirPlay",
        "AirPlay 1 (16-bit/44.1 kHz ALAC) with optional CD downsampling",
    ),
];

const OFFICIAL_METADATA_PROVIDER_PLUGINS: &[(&str, &str, &str)] = &[(
    "org.resonance.metadata.wikipedia",
    "Wikipedia",
    "Artist and album photo galleries and summaries from Wikipedia & Wikimedia Commons",
)];

const OFFICIAL_DISCOVER_PROVIDER_PLUGINS: &[(&str, &str, &str)] = &[(
    "org.resonance.discover.mastodon",
    "Mastodon Music Discovery",
    "Surfaces #NowPlaying and #MusicDiscovery recommendations from any Mastodon instance",
)];

const OFFICIAL_PLAYBACK_OBSERVER_PLUGINS: &[(&str, &str, &str)] = &[(
    "org.resonance.observer.lastfm",
    "Last.fm Scrobbler",
    "Scrobbles plays, updates Now Playing, and syncs loved tracks with offline retry queuing",
)];

const OFFICIAL_DSP_PLUGINS: &[(&str, &str, &str)] = &[
    (
        "org.resonance.dsp.parametric-eq",
        "10-Band Parametric EQ",
        "Interactive response curve, headroom preamp, and AutoEQ/REW import",
    ),
    (
        "org.resonance.dsp.software-volume",
        "Software Volume & Balance",
        "Volume, mute, and left/right balance",
    ),
    (
        "org.resonance.dsp.headphone-crossfeed",
        "Headphone Crossfeed",
        "Simulates stereo speaker imaging on headphones",
    ),
    (
        "org.resonance.dsp.tone-eq",
        "2-Band Tone EQ",
        "Bass and treble shelving with preamp",
    ),
    (
        "org.resonance.dsp.upsampler",
        "2x Linear-Phase Upsampler",
        "Integer 2x sample-rate upsampling",
    ),
    (
        "org.resonance.dsp.convolution",
        "FIR Convolution",
        "Room and headphone correction from .wav impulse files",
    ),
];

impl ResonanceApp {
    pub(crate) fn render_settings_plugins_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let success = theme.success_hex();
        let danger = theme.danger_hex();
        let amber = 0xF59E0Bu32;

        let status = &self.snapshot.plugin_status;
        let is_bit_perfect = status.signal_path_bit_perfect;
        let strict_mode = status.strict_bit_perfect_mode;
        let installed_ids: std::collections::HashSet<&str> =
            status.plugins.iter().map(|p| p.id.as_str()).collect();

        let available_sources: Vec<(&'static str, &'static str, &'static str)> =
            OFFICIAL_MUSIC_SOURCE_PLUGINS
                .iter()
                .copied()
                .filter(|(id, _, _)| !installed_ids.contains(*id))
                .collect();

        let available_renderers: Vec<(&'static str, &'static str, &'static str)> =
            OFFICIAL_RENDERER_PROTOCOL_PLUGINS
                .iter()
                .copied()
                .filter(|(id, _, _)| !installed_ids.contains(*id))
                .collect();

        let available_metadata: Vec<(&'static str, &'static str, &'static str)> =
            OFFICIAL_METADATA_PROVIDER_PLUGINS
                .iter()
                .copied()
                .filter(|(id, _, _)| !installed_ids.contains(*id))
                .collect();

        let available_discover: Vec<(&'static str, &'static str, &'static str)> =
            OFFICIAL_DISCOVER_PROVIDER_PLUGINS
                .iter()
                .copied()
                .filter(|(id, _, _)| !installed_ids.contains(*id))
                .collect();

        let available_observers: Vec<(&'static str, &'static str, &'static str)> =
            OFFICIAL_PLAYBACK_OBSERVER_PLUGINS
                .iter()
                .copied()
                .filter(|(id, _, _)| !installed_ids.contains(*id))
                .collect();

        let available_dsp: Vec<(&'static str, &'static str, &'static str)> = OFFICIAL_DSP_PLUGINS
            .iter()
            .copied()
            .filter(|(id, _, _)| !installed_ids.contains(*id))
            .collect();

        let plugin_cards: Vec<AnyElement> = status
            .plugins
            .iter()
            .map(|plugin| self.render_plugin_card(plugin, accent, success, danger, amber, cx))
            .collect();

        v_flex()
            .w_full()
            .min_w_0()
            .gap_5()
            // Bit-Perfect Mode Status & One-Click Restoration Banner
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .rounded(theme.radius_lg())
                    .bg(if is_bit_perfect {
                        rgb(success).opacity(0.10)
                    } else {
                        rgb(amber).opacity(0.14)
                    })
                    .border_1()
                    .border_color(if is_bit_perfect {
                        rgb(success).opacity(0.45)
                    } else {
                        rgb(amber).opacity(0.65)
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
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        div()
                                            .text_size(theme.font_base())
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(if is_bit_perfect {
                                                rgb(success)
                                            } else {
                                                rgb(amber)
                                            })
                                            .child(if is_bit_perfect {
                                                "★ Bit-Perfect Mode"
                                            } else {
                                                "◆ Signal Processing Active"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_secondary())
                                            .child(if is_bit_perfect {
                                                if strict_mode {
                                                    "Audio processing plugins are off.".to_string()
                                                } else {
                                                    "No audio processing plugins are enabled.".to_string()
                                                }
                                            } else {
                                                format!(
                                                    "Modified by: {}.",
                                                    status.active_bit_perfect_blocking_plugins.join(", ")
                                                )
                                            }),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .when(!is_bit_perfect || !strict_mode, |row| {
                                        row.child(
                                            styled_btn(
                                                Button::new("restore-bit-perfect-mode-btn")
                                                    .label("Enable Bit-Perfect Mode")
                                                    .primary()
                                                    .small(),
                                                theme,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.set_bit_perfect_mode(true, cx);
                                            })),
                                        )
                                    })
                                    .when(is_bit_perfect && strict_mode, |row| {
                                        row.child(
                                            div()
                                                .px_3()
                                                .py_1()
                                                .rounded(theme.radius())
                                                .bg(rgb(success).opacity(0.18))
                                                .text_size(theme.font_small())
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(success))
                                                .child("Active"),
                                        )
                                    }),
                            ),
                    ),
            )
            .child(self.render_zone_dsp_chain_builder(accent, success, danger, amber, cx))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        v_flex()
                            .w_full()
                            .min_w_0()
                            .gap_3()
                            .child(
                                div()
                                    .text_size(theme.font_base())
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.text_primary())
                                    .child("Install Plugin (.rplugin)"),
                            )
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child("Load a .rplugin file from disk or install a built-in plugin below."),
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
                                            .child(Input::new(&self.plugin_package_path_input).small()),
                                    )
                                    .child(
                                        styled_btn(
                                            Button::new("install-plugin-file-btn")
                                                .label("Install .rplugin")
                                                .primary()
                                                .small(),
                                            theme,
                                        )
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.install_plugin_from_input(cx);
                                        })),
                                    ),
                            )
                            .when(!available_sources.is_empty(), |col| {
                                col.child(self.render_plugin_catalog_section(
                                    "Music Sources",
                                    &available_sources,
                                    cx,
                                ))
                            })
                            .when(!available_renderers.is_empty(), |col| {
                                col.child(self.render_plugin_catalog_section(
                                    "Output Protocols",
                                    &available_renderers,
                                    cx,
                                ))
                            })
                            .when(!available_metadata.is_empty(), |col| {
                                col.child(self.render_plugin_catalog_section(
                                    "Metadata & Gallery Providers",
                                    &available_metadata,
                                    cx,
                                ))
                            })
                            .when(!available_discover.is_empty(), |col| {
                                col.child(self.render_plugin_catalog_section(
                                    "Discovery Providers",
                                    &available_discover,
                                    cx,
                                ))
                            })
                            .when(!available_observers.is_empty(), |col| {
                                col.child(self.render_plugin_catalog_section(
                                    "Scrobblers & Playback Observers",
                                    &available_observers,
                                    cx,
                                ))
                            })
                            .when(!available_dsp.is_empty(), |col| {
                                col.child(self.render_plugin_catalog_section(
                                    "Audio Processing",
                                    &available_dsp,
                                    cx,
                                ))
                            }),
                    ),
            )
            // Installed Plugins List
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_size(theme.font_base())
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(theme.text_primary())
                                    .child(format!("Installed Plugins ({})", status.plugins.len())),
                            )
                            .child(
                                styled_btn(
                                    Button::new("refresh-plugins-btn")
                                        .label("Refresh")
                                        .outline()
                                        .small(),
                                    theme,
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.refresh_all(cx);
                                })),
                            ),
                    )
                    .when(status.plugins.is_empty(), |col| {
                        col.child(
                            div()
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
                                        .child("No plugins installed."),
                                ),
                        )
                    })
                    .children(plugin_cards),
            )
            .into_any_element()
    }

    fn render_plugin_catalog_section(
        &self,
        title: &'static str,
        items: &[(&'static str, &'static str, &'static str)],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        v_flex()
            .w_full()
            .min_w_0()
            .gap_2()
            .pt_3()
            .border_t_1()
            .border_color(theme.border())
            .child(
                div()
                    .text_size(theme.font_small())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_secondary())
                    .child(title),
            )
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .children(items.iter().copied().map(|(ref_id, ref_name, ref_desc)| {
                        let id_owned = ref_id.to_string();
                        div()
                            .w_full()
                            .min_w_0()
                            .px_3()
                            .py_2p5()
                            .rounded(theme.radius())
                            .bg(theme.card_elevated_bg())
                            .border_1()
                            .border_color(theme.border())
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .justify_between()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_0p5()
                                            .child(
                                                div()
                                                    .text_size(theme.font_small())
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_primary())
                                                    .child(ref_name),
                                            )
                                            .child(
                                                div()
                                                    .text_size(theme.font_small())
                                                    .text_color(theme.text_muted())
                                                    .child(ref_desc),
                                            ),
                                    )
                                    .child(
                                        styled_btn(
                                            Button::new(SharedString::from(format!(
                                                "install-ref-{ref_id}"
                                            )))
                                            .label("Install")
                                            .outline()
                                            .small(),
                                            theme,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.install_reference_plugin(id_owned.clone(), cx);
                                        })),
                                    ),
                            )
                    })),
            )
            .into_any_element()
    }

    fn render_plugin_card(
        &self,
        plugin: &PluginInfo,
        accent: u32,
        success: u32,
        danger: u32,
        amber: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let pid = plugin.id.clone();
        let pid_toggle = pid.clone();
        let pid_remove = pid.clone();
        let pid_test = pid.clone();
        let pid_sync = pid.clone();
        let pid_disc = pid.clone();
        let pid_meta_test = pid.clone();
        let pid_meta_clear = pid.clone();
        let pid_discover_test = pid.clone();
        let pid_discover_clear = pid.clone();
        let pid_observer_test = pid.clone();
        let is_enabled = plugin.enabled;
        let affects_bp = plugin.affects_bit_perfect;

        let is_source = plugin.capabilities.contains(&PluginCapability::MusicSource);
        let is_renderer = plugin
            .capabilities
            .contains(&PluginCapability::RendererProtocol);
        let is_metadata = plugin
            .capabilities
            .contains(&PluginCapability::MetadataProvider);
        let is_discover = plugin
            .capabilities
            .contains(&PluginCapability::DiscoverProvider);
        let is_observer = plugin
            .capabilities
            .contains(&PluginCapability::PlaybackObserver);
        let has_ui_verify = plugin_ui_has_connection_verify_action(plugin.ui.as_ref());

        let caps_label = plugin
            .capabilities
            .iter()
            .map(|c| c.display_name())
            .collect::<Vec<_>>()
            .join(" · ");

        let perm_summary = if plugin.permissions.allowed_hosts.is_empty()
            && !plugin.permissions.allow_lan
        {
            "Sandboxed · Offline".to_string()
        } else {
            let mut parts = Vec::new();
            if !plugin.permissions.allowed_hosts.is_empty() {
                parts.push(format!(
                    "Hosts: {}",
                    plugin.permissions.allowed_hosts.join(", ")
                ));
            }
            if plugin.permissions.allow_lan {
                parts.push("Local network".to_string());
            }
            format!("Sandboxed · {}", parts.join(" · "))
        };

        let (status_text, status_color) = match plugin.status {
            PluginStatus::Active => ("Active", success),
            PluginStatus::Disabled => ("Disabled", 0x94A3B8),
            PluginStatus::Faulted => ("Isolated (Fault)", danger),
        };

        div()
            .w_full()
            .min_w_0()
            .p_4()
            .rounded(theme.radius_lg())
            .bg(theme.card_bg())
            .border_1()
            .border_color(if is_enabled && affects_bp {
                rgb(amber).opacity(0.65)
            } else if is_enabled {
                rgb(accent).opacity(0.55)
            } else {
                theme.border()
            })
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    // Header row
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_start()
                            .gap_3()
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
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(theme.text_primary())
                                                    .child(plugin.name.clone()),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded(theme.radius())
                                                    .bg(rgb(status_color).opacity(0.16))
                                                    .text_size(theme.font_small())
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(status_color))
                                                    .child(status_text),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .py_0p5()
                                                    .rounded(theme.radius())
                                                    .bg(if affects_bp {
                                                        rgb(amber).opacity(0.16)
                                                    } else {
                                                        rgb(success).opacity(0.14)
                                                    })
                                                    .text_size(theme.font_small())
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(if affects_bp {
                                                        rgb(amber)
                                                    } else {
                                                        rgb(success)
                                                    })
                                                    .child(if affects_bp {
                                                        "Modifies Signal"
                                                    } else {
                                                        "Direct"
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_secondary())
                                            .child(plugin.description.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child(format!(
                                                "v{} · {} · {} · {}",
                                                plugin.version,
                                                plugin.author,
                                                caps_label,
                                                perm_summary
                                            )),
                                    ),
                            )
                            // Controls
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        styled_btn(
                                            if is_enabled {
                                                Button::new(SharedString::from(format!("toggle-plugin-{pid}")))
                                                    .label("Disable")
                                                    .outline()
                                                    .small()
                                            } else {
                                                Button::new(SharedString::from(format!("toggle-plugin-{pid}")))
                                                    .label("Enable")
                                                    .primary()
                                                    .small()
                                            },
                                            theme,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_plugin(
                                                pid_toggle.clone(),
                                                !is_enabled,
                                                affects_bp,
                                                cx,
                                            );
                                        })),
                                    )
                                    .when(is_source && is_enabled, |row| {
                                        let is_testing = self.busy_plugin_tests.contains(&pid);
                                        let server_sync = plugin.sync_status.as_ref();
                                        let optimistic_mode =
                                            self.busy_plugin_sync_starts.get(&pid).copied();
                                        let is_stopping = self.busy_plugin_sync_stops.contains(&pid)
                                            || server_sync.is_some_and(|s| {
                                                s.state == PluginSourceSyncState::Stopping
                                            });
                                        let is_syncing = optimistic_mode.is_some()
                                            || server_sync.is_some_and(|s| s.state.is_active());
                                        let active_mode = server_sync
                                            .filter(|s| s.state.is_active())
                                            .map(|s| s.mode)
                                            .or(optimistic_mode)
                                            .unwrap_or(PluginSourceSyncMode::Incremental);
                                        let pid_inc = pid_sync.clone();
                                        let pid_full = pid_sync.clone();
                                        let pid_stop = pid_sync.clone();

                                        row.when(!has_ui_verify, |row| {
                                            row.child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "test-src-{pid}"
                                                    )))
                                                    .label(if is_testing {
                                                        "Testing…"
                                                    } else {
                                                        "Test"
                                                    })
                                                    .outline()
                                                    .small()
                                                    .loading(is_testing)
                                                    .disabled(is_syncing),
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.test_plugin_source(pid_test.clone(), cx);
                                                })),
                                            )
                                        })
                                        .when(!is_syncing, |row| {
                                            row.child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "sync-inc-{pid}"
                                                    )))
                                                    .label("Update Library")
                                                    .outline()
                                                    .small(),
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.start_plugin_source_sync(
                                                        pid_inc.clone(),
                                                        PluginSourceSyncMode::Incremental,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "sync-full-{pid}"
                                                    )))
                                                    .label("Full Sync")
                                                    .outline()
                                                    .small(),
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.start_plugin_source_sync(
                                                        pid_full.clone(),
                                                        PluginSourceSyncMode::Full,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(is_syncing, |row| {
                                            let active_label = if is_stopping {
                                                "Stopping…"
                                            } else if active_mode == PluginSourceSyncMode::Full {
                                                "Syncing…"
                                            } else {
                                                "Updating…"
                                            };
                                            row.child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "sync-active-{pid}"
                                                    )))
                                                    .label(active_label)
                                                    .outline()
                                                    .small()
                                                    .loading(true),
                                                    theme,
                                                ),
                                            )
                                            .child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "sync-stop-{pid}"
                                                    )))
                                                    .label(if is_stopping {
                                                        "Stopping…"
                                                    } else {
                                                        "Stop Sync"
                                                    })
                                                    .outline()
                                                    .small()
                                                    .loading(is_stopping)
                                                    .disabled(is_stopping),
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.stop_plugin_source_sync(
                                                        pid_stop.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                    })
                                    .when(is_renderer && is_enabled, |row| {
                                        let is_discovering =
                                            self.busy_plugin_discoveries.contains(&pid);
                                        row.child(
                                            styled_btn(
                                                Button::new(SharedString::from(format!(
                                                    "disc-rend-{pid}"
                                                )))
                                                .label(if is_discovering {
                                                    "Discovering…"
                                                } else {
                                                    "Discover Devices"
                                                })
                                                .outline()
                                                .small()
                                                .loading(is_discovering),
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.discover_plugin_renderers(
                                                    pid_disc.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .when(is_metadata && is_enabled, |row| {
                                        let is_testing = self.busy_plugin_tests.contains(&pid);
                                        row.when(!has_ui_verify, |row| {
                                            row.child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "test-meta-{pid}"
                                                    )))
                                                    .label(if is_testing {
                                                        "Testing…"
                                                    } else {
                                                        "Test"
                                                    })
                                                    .outline()
                                                    .small()
                                                    .loading(is_testing),
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.test_plugin_metadata(
                                                        pid_meta_test.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .child(
                                            styled_btn(
                                                Button::new(SharedString::from(format!(
                                                    "clear-meta-cache-{pid}"
                                                )))
                                                .label("Clear Cache")
                                                .outline()
                                                .small(),
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.clear_plugin_metadata_cache(
                                                    pid_meta_clear.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .when(is_discover && is_enabled, |row| {
                                        let is_testing = self.busy_plugin_tests.contains(&pid);
                                        row.when(!has_ui_verify, |row| {
                                            row.child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "test-discover-{pid}"
                                                    )))
                                                    .label(if is_testing {
                                                        "Testing…"
                                                    } else {
                                                        "Test"
                                                    })
                                                    .outline()
                                                    .small()
                                                    .loading(is_testing),
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.test_plugin_discover(
                                                        pid_discover_test.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(!is_metadata, |row| {
                                            row.child(
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "clear-discover-cache-{pid}"
                                                    )))
                                                    .label("Clear Cache")
                                                    .outline()
                                                    .small(),
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.clear_plugin_metadata_cache(
                                                        pid_discover_clear.clone(),
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                    })
                                    .when(is_observer && is_enabled && !has_ui_verify, |row| {
                                        let is_testing = self.busy_plugin_tests.contains(&pid);
                                        row.child(
                                            styled_btn(
                                                Button::new(SharedString::from(format!(
                                                    "test-observer-{pid}"
                                                )))
                                                .label(if is_testing {
                                                    "Testing…"
                                                } else {
                                                    "Test"
                                                })
                                                .outline()
                                                .small()
                                                .loading(is_testing),
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.test_plugin_observer(
                                                    pid_observer_test.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .child(
                                        styled_btn(
                                            Button::new(SharedString::from(format!("remove-plugin-{pid}")))
                                                .label("Remove")
                                                .ghost()
                                                .small(),
                                            theme,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.uninstall_plugin(pid_remove.clone(), cx);
                                        })),
                                    ),
                            ),
                    )
                    // Live sync progress panel (or most recent sync summary) for music_source plugins
                    .when(is_source, |col| {
                        let optimistic_mode = self.busy_plugin_sync_starts.get(&pid).copied();
                        let sync_opt = plugin.sync_status.as_ref();
                        let is_stopping = self.busy_plugin_sync_stops.contains(&pid)
                            || sync_opt
                                .is_some_and(|s| s.state == PluginSourceSyncState::Stopping);
                        let is_active = optimistic_mode.is_some()
                            || sync_opt.is_some_and(|s| s.state.is_active());

                        if is_active {
                            let mode = sync_opt
                                .filter(|s| s.state.is_active())
                                .map(|s| s.mode)
                                .or(optimistic_mode)
                                .unwrap_or(PluginSourceSyncMode::Incremental);
                            let heading = if is_stopping {
                                "Stopping sync…"
                            } else if mode == PluginSourceSyncMode::Full {
                                "Full sync in progress…"
                            } else {
                                "Updating library…"
                            };
                            let detail = sync_opt
                                .filter(|s| s.state.is_active())
                                .map(format_sync_progress_summary)
                                .unwrap_or_else(|| "Starting sync…".to_string());
                            let current_item = sync_opt
                                .filter(|s| s.state.is_active())
                                .and_then(|s| s.current_item.clone());
                            let bar_phase =
                                ((self.anim_secs * 0.55) % 1.0 + 1.0) % 1.0;
                            let bar_left_pct = bar_phase * 72.0;
                            let bar_color = if is_stopping { amber } else { accent };

                            col.child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_1p5()
                                    .px_3()
                                    .py_2()
                                    .rounded(theme.radius())
                                    .bg(rgb(bar_color).opacity(0.10))
                                    .border_1()
                                    .border_color(rgb(bar_color).opacity(0.38))
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .flex_wrap()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                h_flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(render_spinner(
                                                        sync_progress_spinner_spec(
                                                            self.anim_secs,
                                                            bar_color,
                                                        ),
                                                    ))
                                                    .child(
                                                        div()
                                                            .text_size(theme.font_small())
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_color(theme.text_primary())
                                                            .child(heading),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.text_secondary())
                                                    .child(detail),
                                            ),
                                    )
                                    .when_some(current_item, |inner, item| {
                                        inner.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child(item),
                                        )
                                    })
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(4.0))
                                            .rounded(px(2.0))
                                            .bg(rgb(bar_color).opacity(0.18))
                                            .relative()
                                            .overflow_hidden()
                                            .child(
                                                div()
                                                    .absolute()
                                                    .top_0()
                                                    .bottom_0()
                                                    .left(relative(bar_left_pct / 100.0))
                                                    .w(relative(0.28))
                                                    .rounded(px(2.0))
                                                    .bg(rgb(bar_color)),
                                            ),
                                    ),
                            )
                        } else if let Some(st) = sync_opt.filter(|s| {
                            matches!(
                                s.state,
                                PluginSourceSyncState::Completed
                                    | PluginSourceSyncState::Cancelled
                                    | PluginSourceSyncState::Failed
                            )
                        }) {
                            let tone = match st.state {
                                PluginSourceSyncState::Completed => success,
                                PluginSourceSyncState::Cancelled => amber,
                                PluginSourceSyncState::Failed => danger,
                                _ => accent,
                            };
                            col.child(
                                div()
                                    .w_full()
                                    .px_3()
                                    .py_1p5()
                                    .rounded(theme.radius())
                                    .bg(rgb(tone).opacity(0.10))
                                    .border_1()
                                    .border_color(rgb(tone).opacity(0.32))
                                    .text_xs()
                                    .text_color(if st.state == PluginSourceSyncState::Failed {
                                        rgb(danger)
                                    } else {
                                        theme.text_secondary()
                                    })
                                    .child(format_sync_outcome_banner(st)),
                            )
                        } else {
                            col
                        }
                    })
                    // Notice when an active global Audio DSP plugin is bypassed on the active zone
                    .when_some(
                        if is_enabled && plugin.capabilities.contains(&PluginCapability::AudioDsp) {
                            self.active_zone().and_then(|z| {
                                let zs = self
                                    .snapshot
                                    .zone_dsp_status
                                    .as_ref()
                                    .filter(|s| s.zone_id == z.id)?;
                                if zs.bit_perfect_mode {
                                    Some((z.id.clone(), z.name.clone(), true))
                                } else if !zs.instances.is_empty()
                                    && !zs
                                        .instances
                                        .iter()
                                        .any(|inst| inst.enabled && inst.plugin_id == plugin.id)
                                {
                                    Some((z.id.clone(), z.name.clone(), false))
                                } else {
                                    None
                                }
                            })
                        } else {
                            None
                        },
                        |col, (zid, zname, locked_bp)| {
                            let zid_btn = zid.clone();
                            let pid_btn = pid.clone();
                            col.child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .px_3()
                                    .py_2()
                                    .rounded(theme.radius())
                                    .bg(rgb(amber).opacity(0.12))
                                    .border_1()
                                    .border_color(rgb(amber).opacity(0.45))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_secondary())
                                            .child(if locked_bp {
                                                format!(
                                                    "Bypassed on {zname} — Bit-Perfect Mode is enabled for this zone."
                                                )
                                            } else {
                                                format!(
                                                    "Overridden on {zname} by its per-zone DSP chain."
                                                )
                                            }),
                                    )
                                    .when(locked_bp, |row| {
                                        row.child(
                                            styled_btn(
                                                Button::new(SharedString::from(format!(
                                                    "allow-dsp-active-zone-{pid_btn}"
                                                )))
                                                .label("Allow DSP")
                                                .outline()
                                                .small(),
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_zone_dsp_bit_perfect(
                                                    zid_btn.clone(),
                                                    false,
                                                    cx,
                                                );
                                            })),
                                        )
                                    }),
                            )
                        },
                    )
                    .when_some(plugin.last_error.clone(), |col, err| {
                        let clean_err = crate::app::format_user_error_message(&err);
                        col.child(
                            div()
                                .w_full()
                                .p_2p5()
                                .rounded(theme.radius())
                                .bg(rgb(danger).opacity(0.14))
                                .border_1()
                                .border_color(rgb(danger).opacity(0.5))
                                .child(
                                    div()
                                        .text_size(theme.font_small())
                                        .text_color(rgb(danger))
                                        .child(format!(
                                            "Plugin fault ({} total): {clean_err}",
                                            plugin.fault_count
                                        )),
                                ),
                        )
                    })
                    // Rich declarative UI (if declared by plugin) or flat schema-driven settings
                    .when(
                        plugin.ui.is_some()
                            || plugin.settings_schema.iter().any(|schema| {
                                !is_transport_bar_volume_setting(
                                    &plugin.capabilities,
                                    &plugin.settings_schema,
                                    &schema.key,
                                )
                            }),
                        |col| {
                            if let Some(ref ui_schema) = plugin.ui {
                                col.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .pt_3()
                                        .border_t_1()
                                        .border_color(theme.border())
                                        .child(self.render_plugin_declarative_ui(
                                            PluginUiTarget::GlobalPlugin {
                                                plugin_id: plugin.id.clone(),
                                            },
                                            ui_schema,
                                            &plugin.settings_schema,
                                            &plugin.settings,
                                            &plugin.configured_secrets,
                                            accent,
                                            success,
                                            danger,
                                            amber,
                                            cx,
                                        )),
                                )
                            } else {
                                let setting_rows: Vec<AnyElement> = plugin
                                    .settings_schema
                                    .iter()
                                    .filter(|schema| {
                                        !is_transport_bar_volume_setting(
                                            &plugin.capabilities,
                                            &plugin.settings_schema,
                                            &schema.key,
                                        )
                                    })
                                    .map(|schema| {
                                        self.render_plugin_setting_row(plugin, schema, accent, cx)
                                    })
                                    .collect();
                                col.child(
                                    v_flex()
                                        .w_full()
                                        .min_w_0()
                                        .gap_2()
                                        .pt_3()
                                        .border_t_1()
                                        .border_color(theme.border())
                                        .children(setting_rows),
                                )
                            }
                        },
                    ),
            )
            .into_any_element()
    }

    fn render_plugin_setting_row(
        &self,
        plugin: &PluginInfo,
        schema: &PluginSettingSchema,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let pid = plugin.id.clone();
        let key = schema.key.clone();
        let current_val = plugin
            .settings
            .get(&schema.key)
            .cloned()
            .unwrap_or_else(|| schema.default.clone());

        let control: AnyElement = match schema.kind {
            PluginSettingKind::Boolean => {
                let checked = current_val.as_bool().unwrap_or(false);
                styled_btn(
                    if checked {
                        Button::new(SharedString::from(format!("pset-{pid}-{key}")))
                            .label("On")
                            .primary()
                            .small()
                    } else {
                        Button::new(SharedString::from(format!("pset-{pid}-{key}")))
                            .label("Off")
                            .outline()
                            .small()
                    },
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_single_plugin_setting(pid.clone(), key.clone(), Value::Bool(!checked), cx);
                }))
                .into_any_element()
            }
            PluginSettingKind::Number => {
                let cur = current_val.as_f64().unwrap_or(0.0);
                let step = schema.step.unwrap_or(1.0);
                let min = schema.min.unwrap_or(f64::NEG_INFINITY);
                let max = schema.max.unwrap_or(f64::INFINITY);
                let unit = schema.unit.as_deref().unwrap_or("");
                let dec_val = ((cur - step) * 1000.0).round() / 1000.0;
                let inc_val = ((cur + step) * 1000.0).round() / 1000.0;
                let dec_clamped = crate::plugin_canvas::safe_clamp_f64(dec_val, min, max);
                let inc_clamped = crate::plugin_canvas::safe_clamp_f64(inc_val, min, max);
                let pid_dec = pid.clone();
                let key_dec = key.clone();
                let pid_inc = pid.clone();
                let key_inc = key.clone();

                let formatted = if step >= 1.0 && (cur.fract()).abs() < 1e-6 {
                    format!("{:.0}{}", cur, if unit.is_empty() { String::new() } else { format!(" {unit}") })
                } else {
                    format!("{:.2}{}", cur, if unit.is_empty() { String::new() } else { format!(" {unit}") })
                };

                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        styled_btn(
                            Button::new(SharedString::from(format!("pset-dec-{pid}-{key}")))
                                .label("-")
                                .outline()
                                .small(),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_single_plugin_setting(
                                pid_dec.clone(),
                                key_dec.clone(),
                                Value::from(dec_clamped),
                                cx,
                            );
                        })),
                    )
                    .child(
                        div()
                            .min_w(rems(4.5))
                            .text_center()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(formatted),
                    )
                    .child(
                        styled_btn(
                            Button::new(SharedString::from(format!("pset-inc-{pid}-{key}")))
                                .label("+")
                                .outline()
                                .small(),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_single_plugin_setting(
                                pid_inc.clone(),
                                key_inc.clone(),
                                Value::from(inc_clamped),
                                cx,
                            );
                        })),
                    )
                    .into_any_element()
            }
            PluginSettingKind::Select => {
                let cur_str = current_val.as_str().unwrap_or_default().to_string();
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .children(schema.options.iter().map(|opt| {
                        let active = opt.value == cur_str;
                        let p = pid.clone();
                        let k = key.clone();
                        let v = opt.value.clone();
                        styled_btn(
                            if active {
                                Button::new(SharedString::from(format!("pset-{p}-{k}-{v}")))
                                    .label(opt.label.clone())
                                    .primary()
                                    .small()
                            } else {
                                Button::new(SharedString::from(format!("pset-{p}-{k}-{v}")))
                                    .label(opt.label.clone())
                                    .outline()
                                    .small()
                            },
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_single_plugin_setting(
                                p.clone(),
                                k.clone(),
                                Value::String(v.clone()),
                                cx,
                            );
                        }))
                    }))
                    .into_any_element()
            }
            PluginSettingKind::String | PluginSettingKind::Secret => {
                let is_secret = schema.kind == PluginSettingKind::Secret;
                let display = if is_secret {
                    if plugin.configured_secrets.contains(&schema.key) {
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
                let edit_target = PluginSettingEditTarget::GlobalString {
                    plugin_id: pid.clone(),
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
                            styled_btn(
                                Button::new(SharedString::from(format!("pset-save-{pid}-{key}")))
                                    .label("Save")
                                    .primary()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_active_plugin_setting_edit(window, cx);
                            })),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("pset-cancel-{pid}-{key}")))
                                    .label("Cancel")
                                    .ghost()
                                    .small(),
                                theme,
                            )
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
                                .text_color(rgb(accent))
                                .child(display),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("pset-edit-{pid}-{key}")))
                                    .label("Edit")
                                    .outline()
                                    .small(),
                                theme,
                            )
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
                let current_name = current_val.as_str().unwrap_or_default();
                let display = if current_name.is_empty() {
                    "No file uploaded".to_string()
                } else {
                    current_name.to_string()
                };
                let edit_target = PluginSettingEditTarget::GlobalFile {
                    plugin_id: pid.clone(),
                    key: key.clone(),
                };
                let is_editing = self.editing_plugin_setting.as_ref() == Some(&edit_target);
                if is_editing {
                    h_flex()
                        .flex_wrap()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .w(rems(16.0))
                                .child(Input::new(&self.plugin_setting_value_input).small()),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("pset-upload-{pid}-{key}")))
                                    .label("Upload File")
                                    .primary()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_active_plugin_setting_edit(window, cx);
                            })),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("pset-fcancel-{pid}-{key}")))
                                    .label("Cancel")
                                    .ghost()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_active_plugin_setting_edit(window, cx);
                            })),
                        )
                        .into_any_element()
                } else {
                    let placeholder = plugin_setting_placeholder(schema);
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(rgb(accent))
                                .child(display),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("pset-fchoose-{pid}-{key}")))
                                    .label("Upload File…")
                                    .outline()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_plugin_setting_edit(
                                    edit_target.clone(),
                                    String::new(),
                                    placeholder.clone(),
                                    false,
                                    window,
                                    cx,
                                );
                            })),
                        )
                        .into_any_element()
                }
            }
        };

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
                    .min_w_0()
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_primary())
                            .child(schema.label.clone()),
                    )
                    .when_some(schema.description.clone(), |col, desc| {
                        col.child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(theme.text_muted())
                                .child(desc),
                        )
                    }),
            )
            .child(control)
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Per-Zone Audio Processing Chain Builder UI
    // -------------------------------------------------------------------------

    fn render_zone_dsp_chain_builder(
        &self,
        accent: u32,
        success: u32,
        danger: u32,
        amber: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let active_zid = self.active_zone_id();
        let server_zones = crate::app::filter_dsp_zones(
            &self.snapshot.zones,
            active_zid.as_deref(),
            self.embedded_bridge_id.as_deref(),
        );
        let dsp_plugins: Vec<&PluginInfo> = self
            .snapshot
            .plugin_status
            .plugins
            .iter()
            .filter(|p| p.capabilities.contains(&PluginCapability::AudioDsp))
            .collect();

        let selected_zid = self
            .selected_dsp_zone_id
            .clone()
            .filter(|id| server_zones.iter().any(|z| &z.id == id))
            .or_else(|| {
                active_zid
                    .clone()
                    .filter(|id| server_zones.iter().any(|z| &z.id == id))
            })
            .or_else(|| {
                self.snapshot
                    .zone_dsp_status
                    .as_ref()
                    .map(|s| s.zone_id.clone())
                    .filter(|id| server_zones.iter().any(|z| &z.id == id))
            })
            .or_else(|| server_zones.first().map(|z| z.id.clone()));

        let selected_zone_name = selected_zid
            .as_deref()
            .and_then(|zid| server_zones.iter().find(|z| z.id == zid))
            .map(|z| z.name.clone())
            .or_else(|| selected_zid.clone())
            .unwrap_or_else(|| "No Zone".to_string());

        let chain_status = self.snapshot.zone_dsp_status.as_ref().filter(|s| {
            selected_zid
                .as_deref()
                .is_some_and(|zid| s.zone_id == zid)
        });

        let zone_bit_perfect = chain_status.map(|s| s.signal_path_bit_perfect).unwrap_or(true);
        let zone_forced_bp = chain_status.map(|s| s.bit_perfect_mode).unwrap_or(false);
        let global_strict = self.snapshot.plugin_status.strict_bit_perfect_mode;

        div()
            .w_full()
            .min_w_0()
            .p_4()
            .rounded(theme.radius_lg())
            .bg(theme.card_bg())
            .border_1()
            .border_color(if !zone_bit_perfect {
                rgb(amber).opacity(0.60)
            } else {
                theme.border()
            })
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(theme.font_base())
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.text_primary())
                                            .child("Per-Zone Audio Processing"),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child("Configure DSP independently for each zone."),
                                    ),
                            )
                            .when_some(selected_zid.clone(), |row, zid| {
                                let zid_bp = zid.clone();
                                let turn_on_bp = !zone_forced_bp;
                                row.child(
                                    h_flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .px_2p5()
                                                .py_1()
                                                .rounded(theme.radius())
                                                .bg(if zone_bit_perfect {
                                                    rgb(success).opacity(0.14)
                                                } else {
                                                    rgb(amber).opacity(0.16)
                                                })
                                                .text_size(theme.font_small())
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if zone_bit_perfect {
                                                    rgb(success)
                                                } else {
                                                    rgb(amber)
                                                })
                                                .child(if zone_bit_perfect {
                                                    format!("{selected_zone_name}: Bit-Perfect")
                                                } else {
                                                    format!("{selected_zone_name}: Enhanced")
                                                }),
                                        )
                                        .child(
                                            styled_btn(
                                                Button::new("zone-dsp-bp-toggle")
                                                    .label(if turn_on_bp {
                                                        "Enable Bit-Perfect (This Zone)"
                                                    } else {
                                                        "Allow DSP (This Zone)"
                                                    })
                                                    .outline()
                                                    .small(),
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.set_zone_dsp_bit_perfect(
                                                    zid_bp.clone(),
                                                    turn_on_bp,
                                                    cx,
                                                );
                                            })),
                                        ),
                                )
                            }),
                    )
                    // Zone selector pills
                    .when(!server_zones.is_empty(), |col| {
                        col.child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .flex_wrap()
                                .items_center()
                                .gap_1p5()
                                .child(
                                    div()
                                        .text_size(theme.font_small())
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text_secondary())
                                        .child("Zone:"),
                                )
                                .children(server_zones.iter().map(|z| {
                                    let is_selected = selected_zid.as_deref() == Some(z.id.as_str());
                                    let label = z.name.clone();
                                    let zid_pick = z.id.clone();
                                    styled_btn(
                                        if is_selected {
                                            Button::new(SharedString::from(format!(
                                                "zdsp-zone-{}",
                                                z.id
                                            )))
                                            .label(label)
                                            .primary()
                                            .small()
                                        } else {
                                            Button::new(SharedString::from(format!(
                                                "zdsp-zone-{}",
                                                z.id
                                            )))
                                            .label(label)
                                            .outline()
                                            .small()
                                        },
                                        theme,
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.select_dsp_zone(zid_pick.clone(), cx);
                                    }))
                                })),
                        )
                    })
                    .when(server_zones.is_empty(), |col| {
                        col.child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(theme.text_muted())
                                .child("No playback zones discovered yet. Connect a DAC or network streamer to configure per-zone audio chains."),
                        )
                    })
                    // Live zone processing speed / clipping telemetry strip
                    .when_some(
                        chain_status.and_then(|s| s.telemetry.as_ref()).cloned(),
                        |col, tel| {
                            let speed_color = if tel.processing_speed_x >= 2.0 {
                                success
                            } else if tel.processing_speed_x >= 1.0 {
                                amber
                            } else {
                                danger
                            };
                            col.child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(theme.radius())
                                            .bg(rgb(speed_color).opacity(0.14))
                                            .text_size(theme.font_small())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(speed_color))
                                            .child(format!(
                                                "Processing speed: {:.1}x",
                                                tel.processing_speed_x
                                            )),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(theme.radius())
                                            .bg(theme.card_elevated_bg())
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_secondary())
                                            .child(format!("Peak: {:.1} dBFS", tel.peak_dbfs)),
                                    )
                                    .when(tel.clipped_samples > 0, |row| {
                                        row.child(
                                            div()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(theme.radius())
                                                .bg(rgb(danger).opacity(0.18))
                                                .text_size(theme.font_small())
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(danger))
                                                .child(format!(
                                                    "⚠ Clipping ({} samples) — lower preamp",
                                                    tel.clipped_samples
                                                )),
                                        )
                                    }),
                            )
                        },
                    )
                    // Add Filter buttons row
                    .when_some(selected_zid.clone(), |col, zid| {
                        col.child(
                            v_flex()
                                .w_full()
                                .min_w_0()
                                .gap_2()
                                .pt_2()
                                .border_t_1()
                                .border_color(theme.border())
                                .child(
                                    div()
                                        .text_size(theme.font_small())
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text_secondary())
                                        .child(format!("Add DSP to {selected_zone_name}:")),
                                )
                                .when(dsp_plugins.is_empty(), |box_| {
                                    box_.child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child("Install an audio processing plugin below to add it to this zone."),
                                    )
                                })
                                .when(!dsp_plugins.is_empty(), |box_| {
                                    box_.child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .flex_wrap()
                                            .gap_1p5()
                                            .children(dsp_plugins.iter().map(|p| {
                                                let zid_add = zid.clone();
                                                let pid_add = p.id.clone();
                                                let existing_count = chain_status
                                                    .map(|cs| {
                                                        cs.instances
                                                            .iter()
                                                            .filter(|i| i.plugin_id == p.id)
                                                            .count()
                                                    })
                                                    .unwrap_or(0);
                                                let label_opt = if existing_count > 0 {
                                                    Some(format!(
                                                        "{} #{}",
                                                        p.name,
                                                        existing_count + 1
                                                    ))
                                                } else {
                                                    None
                                                };
                                                styled_btn(
                                                    Button::new(SharedString::from(format!(
                                                        "zdsp-add-{}-{}",
                                                        zid, p.id
                                                    )))
                                                    .label(format!("+ {}", p.name))
                                                    .outline()
                                                    .small(),
                                                    theme,
                                                )
                                                .on_click(cx.listener(
                                                    move |this, _, _, cx| {
                                                        this.add_zone_dsp_instance(
                                                            zid_add.clone(),
                                                            pid_add.clone(),
                                                            label_opt.clone(),
                                                            cx,
                                                        );
                                                    },
                                                ))
                                            })),
                                    )
                                }),
                        )
                    })
                    // Active ordered DSP instances list for the selected zone
                    .when_some(chain_status, |col, cs| {
                        let total = cs.instances.len();
                        let all_ids: Vec<String> =
                            cs.instances.iter().map(|i| i.instance_id.clone()).collect();
                        col.when(cs.instances.is_empty(), |box_| {
                            box_.child(
                                div()
                                    .p_3()
                                    .rounded(theme.radius())
                                    .bg(theme.card_elevated_bg())
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child(if global_strict || cs.bit_perfect_mode {
                                        "Bit-Perfect Mode is active for this zone (DSP bypassed)."
                                    } else if !cs.signal_path_bit_perfect {
                                        "Using active global DSP plugins."
                                    } else {
                                        "No DSP configured for this zone."
                                    }),
                            )
                        })
                        .when(!cs.instances.is_empty(), |box_| {
                            box_.child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2p5()
                                    .children(cs.instances.iter().enumerate().map(|(idx, inst)| {
                                        self.render_zone_dsp_instance_card(
                                            &cs.zone_id,
                                            inst,
                                            idx,
                                            total,
                                            &all_ids,
                                            accent,
                                            success,
                                            danger,
                                            amber,
                                            cx,
                                        )
                                    })),
                            )
                        })
                    }),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_zone_dsp_instance_card(
        &self,
        zone_id: &str,
        inst: &ZoneDspInstanceInfo,
        idx: usize,
        total: usize,
        all_ids: &[String],
        accent: u32,
        success: u32,
        danger: u32,
        amber: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let plugin_meta = self
            .snapshot
            .plugin_status
            .plugins
            .iter()
            .find(|p| p.id == inst.plugin_id);

        let zid_toggle = zone_id.to_string();
        let iid_toggle = inst.instance_id.clone();
        let next_enabled = !inst.enabled;

        let zid_remove = zone_id.to_string();
        let iid_remove = inst.instance_id.clone();

        let (status_label, status_color) = if inst.last_error.is_some() {
            ("Fault", danger)
        } else if inst.enabled {
            ("Active", amber)
        } else {
            ("Bypassed", 0x94A3B8)
        };

        let mut up_ids = all_ids.to_vec();
        if idx > 0 {
            up_ids.swap(idx, idx - 1);
        }
        let mut down_ids = all_ids.to_vec();
        if idx + 1 < total {
            down_ids.swap(idx, idx + 1);
        }
        let zid_up = zone_id.to_string();
        let zid_down = zone_id.to_string();

        let setting_rows: Vec<AnyElement> = plugin_meta
            .map(|p| {
                p.settings_schema
                    .iter()
                    .filter(|schema| {
                        !is_transport_bar_volume_setting(
                            &p.capabilities,
                            &p.settings_schema,
                            &schema.key,
                        )
                    })
                    .map(|schema| {
                        self.render_zone_dsp_setting_row(zone_id, inst, schema, accent, cx)
                    })
                    .collect()
            })
            .unwrap_or_default();

        div()
            .w_full()
            .min_w_0()
            .p_3()
            .rounded(theme.radius())
            .bg(theme.card_elevated_bg())
            .border_1()
            .border_color(if inst.enabled {
                rgb(amber).opacity(0.55)
            } else {
                theme.border()
            })
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_2p5()
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(theme.radius())
                                            .bg(rgb(accent).opacity(0.18))
                                            .text_size(theme.font_small())
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(rgb(accent))
                                            .child(format!("#{}", idx + 1)),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme.font_small())
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.text_primary())
                                            .child(inst.label.clone()),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(theme.radius())
                                            .bg(rgb(status_color).opacity(0.16))
                                            .text_size(theme.font_small())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(status_color))
                                            .child(status_label),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        styled_btn(
                                            if inst.enabled {
                                                Button::new(SharedString::from(format!(
                                                    "zdsp-tog-{}",
                                                    inst.instance_id
                                                )))
                                                .label("Bypass")
                                                .outline()
                                                .small()
                                            } else {
                                                Button::new(SharedString::from(format!(
                                                    "zdsp-tog-{}",
                                                    inst.instance_id
                                                )))
                                                .label("Enable")
                                                .primary()
                                                .small()
                                            },
                                            theme,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.toggle_zone_dsp_instance(
                                                zid_toggle.clone(),
                                                iid_toggle.clone(),
                                                next_enabled,
                                                cx,
                                            );
                                        })),
                                    )
                                    .when(idx > 0, |row| {
                                        let ids = up_ids.clone();
                                        let z = zid_up.clone();
                                        row.child(
                                            styled_btn(
                                                Button::new(SharedString::from(format!(
                                                    "zdsp-up-{}",
                                                    inst.instance_id
                                                )))
                                                .label("↑")
                                                .outline()
                                                .small(),
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.reorder_zone_dsp_instances(
                                                    z.clone(),
                                                    ids.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .when(idx + 1 < total, |row| {
                                        let ids = down_ids.clone();
                                        let z = zid_down.clone();
                                        row.child(
                                            styled_btn(
                                                Button::new(SharedString::from(format!(
                                                    "zdsp-dn-{}",
                                                    inst.instance_id
                                                )))
                                                .label("↓")
                                                .outline()
                                                .small(),
                                                theme,
                                            )
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.reorder_zone_dsp_instances(
                                                    z.clone(),
                                                    ids.clone(),
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .child(
                                        styled_btn(
                                            Button::new(SharedString::from(format!(
                                                "zdsp-rm-{}",
                                                inst.instance_id
                                            )))
                                            .label("Remove")
                                            .ghost()
                                            .small(),
                                            theme,
                                        )
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_zone_dsp_instance(
                                                zid_remove.clone(),
                                                iid_remove.clone(),
                                                cx,
                                            );
                                        })),
                                    ),
                            ),
                    )
                    // Uploaded impulse / filter file badges
                    .when(!inst.uploaded_blobs.is_empty(), |col| {
                        col.child(
                            h_flex()
                                .flex_wrap()
                                .gap_1p5()
                                .children(inst.uploaded_blobs.iter().map(|b| {
                                    let kb = (b.byte_len as f64) / 1024.0;
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(theme.radius())
                                        .bg(rgb(success).opacity(0.14))
                                        .text_size(theme.font_small())
                                        .text_color(rgb(success))
                                        .child(format!(
                                            "Loaded {}: {} ({:.1} KB)",
                                            b.key, b.filename, kb
                                        ))
                                })),
                        )
                    })
                    .when_some(inst.last_error.clone(), |col, err| {
                        let clean_err = crate::app::format_user_error_message(&err);
                        col.child(
                            div()
                                .p_2()
                                .rounded(theme.radius())
                                .bg(rgb(danger).opacity(0.14))
                                .text_size(theme.font_small())
                                .text_color(rgb(danger))
                                .child(format!("DSP paused after error: {clean_err}")),
                        )
                    })
                    // Per-instance rich declarative UI or flat schema settings
                    .when(inst.ui.is_some() || !setting_rows.is_empty(), |col| {
                        if let Some(ref ui_schema) = inst.ui {
                            col.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .pt_2()
                                    .border_t_1()
                                    .border_color(theme.border())
                                    .child(self.render_plugin_declarative_ui(
                                        PluginUiTarget::ZoneDspInstance {
                                            zone_id: zone_id.to_string(),
                                            instance_id: inst.instance_id.clone(),
                                            plugin_id: inst.plugin_id.clone(),
                                        },
                                        ui_schema,
                                        &inst.settings_schema,
                                        &inst.settings,
                                        &[],
                                        accent,
                                        success,
                                        danger,
                                        amber,
                                        cx,
                                    )),
                            )
                        } else {
                            col.child(
                                v_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .pt_2()
                                    .border_t_1()
                                    .border_color(theme.border())
                                    .children(setting_rows),
                            )
                        }
                    }),
            )
            .into_any_element()
    }

    fn render_zone_dsp_setting_row(
        &self,
        zone_id: &str,
        inst: &ZoneDspInstanceInfo,
        schema: &PluginSettingSchema,
        accent: u32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.gui_theme;
        let zid = zone_id.to_string();
        let iid = inst.instance_id.clone();
        let key = schema.key.clone();
        let current_val = inst
            .settings
            .get(&schema.key)
            .cloned()
            .unwrap_or_else(|| schema.default.clone());

        let control: AnyElement = match schema.kind {
            PluginSettingKind::Boolean => {
                let checked = current_val.as_bool().unwrap_or(false);
                styled_btn(
                    if checked {
                        Button::new(SharedString::from(format!("zset-{iid}-{key}")))
                            .label("On")
                            .primary()
                            .small()
                    } else {
                        Button::new(SharedString::from(format!("zset-{iid}-{key}")))
                            .label("Off")
                            .outline()
                            .small()
                    },
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.update_zone_dsp_instance_setting(
                        zid.clone(),
                        iid.clone(),
                        key.clone(),
                        Value::Bool(!checked),
                        cx,
                    );
                }))
                .into_any_element()
            }
            PluginSettingKind::Number => {
                let cur = current_val.as_f64().unwrap_or(0.0);
                let step = schema.step.unwrap_or(1.0);
                let min = schema.min.unwrap_or(f64::NEG_INFINITY);
                let max = schema.max.unwrap_or(f64::INFINITY);
                let unit = schema.unit.as_deref().unwrap_or("");
                let dec_clamped =
                    crate::plugin_canvas::safe_clamp_f64(((cur - step) * 1000.0).round() / 1000.0, min, max);
                let inc_clamped =
                    crate::plugin_canvas::safe_clamp_f64(((cur + step) * 1000.0).round() / 1000.0, min, max);
                let formatted = if step >= 1.0 && cur.fract().abs() < 1e-6 {
                    format!(
                        "{:.0}{}",
                        cur,
                        if unit.is_empty() {
                            String::new()
                        } else {
                            format!(" {unit}")
                        }
                    )
                } else {
                    format!(
                        "{:.2}{}",
                        cur,
                        if unit.is_empty() {
                            String::new()
                        } else {
                            format!(" {unit}")
                        }
                    )
                };
                let (z1, i1, k1) = (zid.clone(), iid.clone(), key.clone());
                let (z2, i2, k2) = (zid.clone(), iid.clone(), key.clone());
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        styled_btn(
                            Button::new(SharedString::from(format!("zset-dec-{iid}-{key}")))
                                .label("-")
                                .outline()
                                .small(),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_zone_dsp_instance_setting(
                                z1.clone(),
                                i1.clone(),
                                k1.clone(),
                                Value::from(dec_clamped),
                                cx,
                            );
                        })),
                    )
                    .child(
                        div()
                            .min_w(rems(4.5))
                            .text_center()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(formatted),
                    )
                    .child(
                        styled_btn(
                            Button::new(SharedString::from(format!("zset-inc-{iid}-{key}")))
                                .label("+")
                                .outline()
                                .small(),
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_zone_dsp_instance_setting(
                                z2.clone(),
                                i2.clone(),
                                k2.clone(),
                                Value::from(inc_clamped),
                                cx,
                            );
                        })),
                    )
                    .into_any_element()
            }
            PluginSettingKind::Select => {
                let cur_str = current_val.as_str().unwrap_or_default().to_string();
                h_flex()
                    .flex_wrap()
                    .gap_1p5()
                    .children(schema.options.iter().map(|opt| {
                        let active = opt.value == cur_str;
                        let (z, i, k, v) =
                            (zid.clone(), iid.clone(), key.clone(), opt.value.clone());
                        styled_btn(
                            if active {
                                Button::new(SharedString::from(format!("zset-{i}-{k}-{v}")))
                                    .label(opt.label.clone())
                                    .primary()
                                    .small()
                            } else {
                                Button::new(SharedString::from(format!("zset-{i}-{k}-{v}")))
                                    .label(opt.label.clone())
                                    .outline()
                                    .small()
                            },
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.update_zone_dsp_instance_setting(
                                z.clone(),
                                i.clone(),
                                k.clone(),
                                Value::String(v.clone()),
                                cx,
                            );
                        }))
                    }))
                    .into_any_element()
            }
            PluginSettingKind::String | PluginSettingKind::Secret => {
                let is_secret = schema.kind == PluginSettingKind::Secret;
                let display = {
                    let s = current_val.as_str().unwrap_or_default();
                    if s.is_empty() {
                        "Not set".to_string()
                    } else if is_secret {
                        "Configured".to_string()
                    } else {
                        s.to_string()
                    }
                };
                let edit_target = ZoneDspSettingEditTarget::String {
                    zone_id: zid.clone(),
                    instance_id: iid.clone(),
                    key: key.clone(),
                };
                let is_editing = self.editing_zone_dsp_setting.as_ref() == Some(&edit_target);
                if is_editing {
                    let input_el = if is_secret {
                        Input::new(&self.zone_dsp_value_input).small().mask_toggle()
                    } else {
                        Input::new(&self.zone_dsp_value_input).small()
                    };
                    h_flex()
                        .flex_wrap()
                        .gap_1p5()
                        .items_center()
                        .child(div().w(rems(16.0)).child(input_el))
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("zset-save-{iid}-{key}")))
                                    .label("Save")
                                    .primary()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_active_zone_dsp_setting_edit(window, cx);
                            })),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("zset-cancel-{iid}-{key}")))
                                    .label("Cancel")
                                    .ghost()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_active_zone_dsp_setting_edit(window, cx);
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
                                .text_color(rgb(accent))
                                .child(display),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("zset-edit-{iid}-{key}")))
                                    .label("Edit")
                                    .outline()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_zone_dsp_setting_edit(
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
                let blob_match = inst.uploaded_blobs.iter().find(|b| b.key == schema.key);
                let display = blob_match
                    .map(|b| format!("{} ({:.1} KB)", b.filename, (b.byte_len as f64) / 1024.0))
                    .or_else(|| {
                        current_val
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .map(|s| s.to_string())
                    })
                    .unwrap_or_else(|| "No file uploaded".to_string());
                let edit_target = ZoneDspSettingEditTarget::File {
                    zone_id: zid.clone(),
                    instance_id: iid.clone(),
                    key: key.clone(),
                };
                let is_editing = self.editing_zone_dsp_setting.as_ref() == Some(&edit_target);
                if is_editing {
                    h_flex()
                        .flex_wrap()
                        .gap_1p5()
                        .items_center()
                        .child(
                            div()
                                .w(rems(16.0))
                                .child(Input::new(&self.zone_dsp_value_input).small()),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("zset-up-{iid}-{key}")))
                                    .label("Upload File")
                                    .primary()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.commit_active_zone_dsp_setting_edit(window, cx);
                            })),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("zset-fcancel-{iid}-{key}")))
                                    .label("Cancel")
                                    .ghost()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.cancel_active_zone_dsp_setting_edit(window, cx);
                            })),
                        )
                        .into_any_element()
                } else {
                    let placeholder = plugin_setting_placeholder(schema);
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(rgb(accent))
                                .child(display),
                        )
                        .child(
                            styled_btn(
                                Button::new(SharedString::from(format!("zset-fpick-{iid}-{key}")))
                                    .label("Upload File…")
                                    .outline()
                                    .small(),
                                theme,
                            )
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.begin_zone_dsp_setting_edit(
                                    edit_target.clone(),
                                    String::new(),
                                    placeholder.clone(),
                                    false,
                                    window,
                                    cx,
                                );
                            })),
                        )
                        .into_any_element()
                }
            }
        };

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
                    .min_w_0()
                    .child(
                        div()
                            .text_size(theme.font_small())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_primary())
                            .child(schema.label.clone()),
                    )
                    .when_some(schema.description.clone(), |col, desc| {
                        col.child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(theme.text_muted())
                                .child(desc),
                        )
                    }),
            )
            .child(control)
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Plugin Manager & Bit-Perfect Mode Async Actions
    // -------------------------------------------------------------------------

    fn had_active_playback_for_dsp_change(&self, target_zone_id: Option<&str>) -> bool {
        self.snapshot.zones.iter().any(|z| {
            if let Some(target) = target_zone_id {
                let is_target = z.id == target;
                let contains_target = z
                    .group
                    .as_ref()
                    .is_some_and(|g| g.members.iter().any(|m| m.zone_id == target));
                if !is_target && !contains_target {
                    return false;
                }
            }
            matches!(
                z.state.status,
                resonance_core::PlaybackStatus::Playing
                    | resonance_core::PlaybackStatus::Paused
                    | resonance_core::PlaybackStatus::Buffering
            )
        })
    }

    fn clear_stopped_zones_in_snapshot(&mut self, target_zone_id: Option<&str>) {
        let mut cleared_any = false;
        let mut cleared_active = false;
        let active_id = self.active_zone_id();
        for z in &mut self.snapshot.zones {
            if let Some(target) = target_zone_id {
                let is_target = z.id == target;
                let contains_target = z
                    .group
                    .as_ref()
                    .is_some_and(|g| g.members.iter().any(|m| m.zone_id == target));
                if !is_target && !contains_target {
                    continue;
                }
            }
            if matches!(
                z.state.status,
                resonance_core::PlaybackStatus::Playing
                    | resonance_core::PlaybackStatus::Paused
                    | resonance_core::PlaybackStatus::Buffering
            ) {
                z.state.status = resonance_core::PlaybackStatus::Stopped;
                z.state.position_ms = 0;
                z.state.signal_path = None;
                cleared_any = true;
                if active_id.as_deref() == Some(z.id.as_str()) {
                    cleared_active = true;
                }
            }
        }
        if cleared_any {
            self.transport_epoch = self.transport_epoch.wrapping_add(1);
        }
        if cleared_active {
            self.active_seek_drag = None;
        }
    }

    pub(crate) fn set_bit_perfect_mode(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let had_active = self.had_active_playback_for_dsp_change(None);
        cx.spawn(async move |this, cx| {
            let Ok((stopped_local, res)) = crate::app::spawn_on_tokio(&rt, async move {
                let stopped_local = local.stop_if_active_for_dsp_change(None).await;
                let res = client.set_bit_perfect_mode(enabled).await;
                (stopped_local, res)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(resp) => {
                    let paused_for_change = stopped_local || had_active;
                    if paused_for_change {
                        app.clear_stopped_zones_in_snapshot(None);
                    }
                    let resume_hint = if paused_for_change {
                        " — press Play to resume"
                    } else {
                        ""
                    };
                    if resp.disabled_plugin_names.is_empty() {
                        app.status_banner = Some(if resp.strict_bit_perfect_mode {
                            format!("Bit-Perfect Mode enabled{resume_hint}")
                        } else {
                            format!("Bit-Perfect Mode unlocked for audio plugins{resume_hint}")
                        });
                    } else {
                        app.status_banner = Some(format!(
                            "Bit-Perfect Mode restored — disabled: {}{resume_hint}",
                            resp.disabled_plugin_names.join(", ")
                        ));
                    }
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn install_plugin_from_input(&mut self, cx: &mut Context<Self>) {
        let path_str = self
            .plugin_package_path_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if path_str.is_empty() {
            self.error_banner = Some("Enter the path to a .rplugin file to install.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let bytes = crate::app::read_local_file_bounded(
                    &path_str,
                    crate::app::MAX_GUI_UPLOAD_FILE_BYTES,
                )
                .await?;
                let fname = std::path::Path::new(&path_str)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned());
                client.install_plugin_bytes(fname, &bytes, false).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(info) => {
                    app.status_banner = Some(format!(
                        "Installed '{}' v{}.",
                        info.name, info.version
                    ));
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn install_reference_plugin(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.install_reference_plugin(&plugin_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(info) => {
                    app.status_banner = Some(format!(
                        "Installed '{}' v{}.",
                        info.name, info.version
                    ));
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn toggle_plugin(
        &mut self,
        plugin_id: String,
        enable: bool,
        affects_bit_perfect: bool,
        cx: &mut Context<Self>,
    ) {
        let is_dsp_plugin = self
            .snapshot
            .plugin_status
            .plugins
            .iter()
            .find(|p| p.id == plugin_id)
            .is_some_and(|p| p.capabilities.contains(&PluginCapability::AudioDsp));
        let had_active = is_dsp_plugin && self.had_active_playback_for_dsp_change(None);
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok((stopped_local, res)) = crate::app::spawn_on_tokio(&rt, async move {
                let stopped_local = if is_dsp_plugin {
                    local.stop_if_active_for_dsp_change(None).await
                } else {
                    false
                };
                let res = if enable {
                    client.enable_plugin(&plugin_id, affects_bit_perfect).await
                } else {
                    client.disable_plugin(&plugin_id).await
                };
                (stopped_local, res)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(info) => {
                    let is_dsp = info.capabilities.contains(&PluginCapability::AudioDsp);
                    let paused_for_change = is_dsp && (stopped_local || had_active);
                    if paused_for_change {
                        app.clear_stopped_zones_in_snapshot(None);
                    }
                    let resume_hint = if paused_for_change {
                        " — press Play to resume"
                    } else {
                        ""
                    };
                    app.status_banner = Some(if info.enabled {
                        if info.affects_bit_perfect {
                            format!(
                                "Enabled '{}' (Enhanced signal path){resume_hint}",
                                info.name
                            )
                        } else {
                            format!("Enabled plugin '{}'{}", info.name, resume_hint)
                        }
                    } else {
                        format!("Disabled plugin '{}'{}", info.name, resume_hint)
                    });
                    app.clear_artist_photo_state();
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn uninstall_plugin(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        let is_dsp_plugin = self
            .snapshot
            .plugin_status
            .plugins
            .iter()
            .find(|p| p.id == plugin_id)
            .is_some_and(|p| p.capabilities.contains(&PluginCapability::AudioDsp));
        let had_active = is_dsp_plugin && self.had_active_playback_for_dsp_change(None);
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_for_prune = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok((stopped_local, res)) = crate::app::spawn_on_tokio(&rt, async move {
                let stopped_local = if is_dsp_plugin {
                    local.stop_if_active_for_dsp_change(None).await
                } else {
                    false
                };
                let res = client.uninstall_plugin(&plugin_id).await;
                (stopped_local, res)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(()) => {
                    let key = format!("global:{pid_for_prune}");
                    app.plugin_ui_curves.remove(&key);
                    app.selected_curve_handle.remove(&key);
                    app.plugin_ui_action_feedback.remove(&key);
                    if let Some(ref zds) = app.snapshot.zone_dsp_status {
                        for inst in &zds.instances {
                            if inst.plugin_id == pid_for_prune {
                                let zkey = format!("zone:{}:{}", zds.zone_id, inst.instance_id);
                                app.plugin_ui_curves.remove(&zkey);
                                app.selected_curve_handle.remove(&zkey);
                                app.plugin_ui_action_feedback.remove(&zkey);
                            }
                        }
                    }
                    let paused_for_change = is_dsp_plugin && (stopped_local || had_active);
                    if paused_for_change {
                        app.clear_stopped_zones_in_snapshot(None);
                    }
                    let resume_hint = if paused_for_change {
                        " — press Play to resume"
                    } else {
                        ""
                    };
                    app.clear_artist_photo_state();
                    app.status_banner = Some(format!("Removed plugin{resume_hint}"));
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn update_single_plugin_setting(
        &mut self,
        plugin_id: String,
        key: String,
        value: Value,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let mut settings = Map::new();
        settings.insert(key, value);
        let req = UpdatePluginSettingsRequest {
            settings,
            priority: None,
        };
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.update_plugin_settings(&plugin_id, req).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(info) => {
                    let is_dsp = info.capabilities.contains(&PluginCapability::AudioDsp);
                    app.status_banner = Some(format!("Updated settings for '{}'", info.name));
                    if is_dsp {
                        app.reapply_client_local_dsp(None, 280, cx);
                    }
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn test_plugin_source(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.busy_plugin_tests.contains(&plugin_id) {
            return;
        }
        self.busy_plugin_tests.insert(plugin_id.clone());
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_done = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.test_plugin_source(&plugin_id).await
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.busy_plugin_tests.remove(&pid_done);
                });
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.busy_plugin_tests.remove(&pid_done);
                match res {
                    Ok(r) => {
                        let msg = crate::app::format_user_error_message(&r.message);
                        if r.ok {
                            app.status_banner = Some(msg);
                        } else {
                            app.error_banner = Some(msg);
                        }
                        cx.notify();
                    }
                    Err(e) => {
                        app.error_banner = Some(e.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn test_plugin_metadata(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.busy_plugin_tests.contains(&plugin_id) {
            return;
        }
        self.busy_plugin_tests.insert(plugin_id.clone());
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_done = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.test_plugin_metadata(&plugin_id).await
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.busy_plugin_tests.remove(&pid_done);
                });
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.busy_plugin_tests.remove(&pid_done);
                match res {
                    Ok(r) => {
                        let msg = crate::app::format_user_error_message(&r.message);
                        if r.ok {
                            app.status_banner = Some(msg);
                        } else {
                            app.error_banner = Some(msg);
                        }
                        cx.notify();
                    }
                    Err(e) => {
                        app.error_banner = Some(e.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn test_plugin_discover(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.busy_plugin_tests.contains(&plugin_id) {
            return;
        }
        self.busy_plugin_tests.insert(plugin_id.clone());
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_done = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.test_plugin_discover(&plugin_id).await
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.busy_plugin_tests.remove(&pid_done);
                });
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.busy_plugin_tests.remove(&pid_done);
                match res {
                    Ok(r) => {
                        let msg = crate::app::format_user_error_message(&r.message);
                        if r.ok {
                            app.status_banner = Some(msg);
                        } else {
                            app.error_banner = Some(msg);
                        }
                        cx.notify();
                    }
                    Err(e) => {
                        app.error_banner = Some(e.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn test_plugin_observer(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.busy_plugin_tests.contains(&plugin_id) {
            return;
        }
        self.busy_plugin_tests.insert(plugin_id.clone());
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_done = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.test_plugin_observer(&plugin_id).await
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.busy_plugin_tests.remove(&pid_done);
                });
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.busy_plugin_tests.remove(&pid_done);
                match res {
                    Ok(r) => {
                        let msg = crate::app::format_user_error_message(&r.message);
                        if r.ok {
                            app.status_banner = Some(msg);
                        } else {
                            app.error_banner = Some(msg);
                        }
                        cx.notify();
                    }
                    Err(e) => {
                        app.error_banner = Some(e.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub(crate) fn clear_plugin_metadata_cache(
        &mut self,
        plugin_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.clear_plugin_metadata_cache(&plugin_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(()) => {
                        app.clear_artist_photo_state();
                        app.status_banner = Some("Cleared plugin metadata and image cache".into());
                    }
                    Err(e) => {
                        app.error_banner = Some(e.to_string());
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn start_plugin_source_sync(
        &mut self,
        plugin_id: String,
        mode: PluginSourceSyncMode,
        cx: &mut Context<Self>,
    ) {
        let already_active = self.busy_plugin_sync_starts.contains_key(&plugin_id)
            || self
                .snapshot
                .plugin_status
                .plugins
                .iter()
                .find(|p| p.id == plugin_id)
                .and_then(|p| p.sync_status.as_ref())
                .is_some_and(|s| s.state.is_active());
        if already_active {
            return;
        }

        self.busy_plugin_sync_starts
            .insert(plugin_id.clone(), mode);
        self.busy_plugin_sync_stops.remove(&plugin_id);
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_done = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.start_plugin_source_sync(&plugin_id, mode).await
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.busy_plugin_sync_starts.remove(&pid_done);
                });
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    app.busy_plugin_sync_starts.remove(&pid_done);
                    let is_active = status.state.is_active();
                    if is_active {
                        app.active_source_sync_ids.insert(pid_done.clone());
                    } else if status.state == PluginSourceSyncState::Completed
                        || status.state == PluginSourceSyncState::Cancelled
                    {
                        app.status_banner = Some(format_sync_outcome_banner(&status));
                    } else if status.state == PluginSourceSyncState::Failed {
                        app.error_banner = Some(format_sync_outcome_banner(&status));
                    }
                    if let Some(p) = app
                        .snapshot
                        .plugin_status
                        .plugins
                        .iter_mut()
                        .find(|p| p.id == pid_done)
                    {
                        p.sync_status = Some(status);
                    }
                    if !is_active {
                        app.refresh_all(cx);
                    } else {
                        cx.notify();
                    }
                }
                Err(e) => {
                    app.busy_plugin_sync_starts.remove(&pid_done);
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn stop_plugin_source_sync(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.busy_plugin_sync_stops.contains(&plugin_id) {
            return;
        }
        self.busy_plugin_sync_stops.insert(plugin_id.clone());
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_done = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.stop_plugin_source_sync(&plugin_id).await
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.busy_plugin_sync_stops.remove(&pid_done);
                });
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    if !status.state.is_active() {
                        app.busy_plugin_sync_stops.remove(&pid_done);
                        app.busy_plugin_sync_starts.remove(&pid_done);
                        app.active_source_sync_ids.remove(&pid_done);
                        app.status_banner = Some(format_sync_outcome_banner(&status));
                    }
                    if let Some(p) = app
                        .snapshot
                        .plugin_status
                        .plugins
                        .iter_mut()
                        .find(|p| p.id == pid_done)
                    {
                        p.sync_status = Some(status);
                    }
                    cx.notify();
                }
                Err(e) => {
                    app.busy_plugin_sync_stops.remove(&pid_done);
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn discover_plugin_renderers(&mut self, plugin_id: String, cx: &mut Context<Self>) {
        if self.busy_plugin_discoveries.contains(&plugin_id) {
            return;
        }
        self.busy_plugin_discoveries.insert(plugin_id.clone());
        cx.notify();

        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let pid_done = plugin_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.discover_plugin_renderers(&plugin_id).await
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.busy_plugin_discoveries.remove(&pid_done);
                });
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.busy_plugin_discoveries.remove(&pid_done);
                match res {
                    Ok(devs) => {
                        app.status_banner = Some(format!(
                            "Discovered {} device(s) from plugin",
                            devs.len()
                        ));
                        app.refresh_all(cx);
                    }
                    Err(e) => {
                        app.error_banner = Some(e.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    // -------------------------------------------------------------------------
    // Per-Zone Audio Processing & Filter File Upload Async Actions
    // -------------------------------------------------------------------------

    pub(crate) fn select_dsp_zone(&mut self, zone_id: String, cx: &mut Context<Self>) {
        self.selected_dsp_zone_id = Some(zone_id.clone());
        self.editing_zone_dsp_setting = None;
        self.refresh_zone_dsp(zone_id, cx);
    }

    pub(crate) fn refresh_zone_dsp(&mut self, zone_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.get_zone_dsp(&zone_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    app.snapshot.zone_dsp_status = Some(status);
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

    pub(crate) fn set_zone_dsp_bit_perfect(
        &mut self,
        zone_id: String,
        bit_perfect: bool,
        cx: &mut Context<Self>,
    ) {
        let had_active = self.had_active_playback_for_dsp_change(Some(&zone_id));
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok((stopped_local, res)) = crate::app::spawn_on_tokio(&rt, async move {
                let stopped_local = local.stop_if_active_for_dsp_change(Some(&zone_id)).await;
                let res = client.set_zone_dsp_bit_perfect(&zone_id, bit_perfect).await;
                (stopped_local, res)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    let zid = status.zone_id.clone();
                    let paused_for_change = stopped_local || had_active;
                    if paused_for_change {
                        app.clear_stopped_zones_in_snapshot(Some(&zid));
                    }
                    let resume_hint = if paused_for_change {
                        " — press Play to resume"
                    } else {
                        ""
                    };
                    app.status_banner = Some(if status.signal_path_bit_perfect {
                        format!("Bit-Perfect Mode enabled for this zone{resume_hint}")
                    } else {
                        format!("DSP allowed for this zone{resume_hint}")
                    });
                    app.snapshot.zone_dsp_status = Some(status);
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn add_zone_dsp_instance(
        &mut self,
        zone_id: String,
        plugin_id: String,
        label: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let had_active = self.had_active_playback_for_dsp_change(Some(&zone_id));
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let req = AddZoneDspInstanceRequest {
            plugin_id,
            label,
            enabled: true,
            settings: Map::new(),
            allow_non_bit_perfect: true,
        };
        cx.spawn(async move |this, cx| {
            let Ok((stopped_local, res)) = crate::app::spawn_on_tokio(&rt, async move {
                let stopped_local = local.stop_if_active_for_dsp_change(Some(&zone_id)).await;
                let res = client.add_zone_dsp_instance(&zone_id, req).await;
                (stopped_local, res)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    let zid = status.zone_id.clone();
                    let paused_for_change = stopped_local || had_active;
                    if paused_for_change {
                        app.clear_stopped_zones_in_snapshot(Some(&zid));
                    }
                    let resume_hint = if paused_for_change {
                        " — press Play to resume"
                    } else {
                        ""
                    };
                    app.status_banner = Some(format!("Added DSP to zone chain{resume_hint}"));
                    app.snapshot.zone_dsp_status = Some(status);
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn toggle_zone_dsp_instance(
        &mut self,
        zone_id: String,
        instance_id: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        let had_active = self.had_active_playback_for_dsp_change(Some(&zone_id));
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let req = UpdateZoneDspInstanceRequest {
            label: None,
            enabled: Some(enabled),
            settings: None,
            allow_non_bit_perfect: enabled,
        };
        cx.spawn(async move |this, cx| {
            let Ok((stopped_local, res)) = crate::app::spawn_on_tokio(&rt, async move {
                let stopped_local = local.stop_if_active_for_dsp_change(Some(&zone_id)).await;
                let res = client
                    .update_zone_dsp_instance(&zone_id, &instance_id, req)
                    .await;
                (stopped_local, res)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    let zid = status.zone_id.clone();
                    let paused_for_change = stopped_local || had_active;
                    if paused_for_change {
                        app.clear_stopped_zones_in_snapshot(Some(&zid));
                    }
                    let resume_hint = if paused_for_change {
                        " — press Play to resume"
                    } else {
                        ""
                    };
                    app.status_banner = Some(if enabled {
                        format!("DSP enabled in zone chain{resume_hint}")
                    } else {
                        format!("DSP bypassed in zone chain{resume_hint}")
                    });
                    app.snapshot.zone_dsp_status = Some(status);
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn update_zone_dsp_instance_setting(
        &mut self,
        zone_id: String,
        instance_id: String,
        key: String,
        value: Value,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let mut settings = Map::new();
        settings.insert(key, value);
        let req = UpdateZoneDspInstanceRequest {
            label: None,
            enabled: None,
            settings: Some(settings),
            allow_non_bit_perfect: true,
        };
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client
                    .update_zone_dsp_instance(&zone_id, &instance_id, req)
                    .await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    let zid = status.zone_id.clone();
                    app.snapshot.zone_dsp_status = Some(status);
                    app.status_banner = Some("Updated DSP setting".into());
                    app.reapply_client_local_dsp(Some(zid), 280, cx);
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

    pub(crate) fn reorder_zone_dsp_instances(
        &mut self,
        zone_id: String,
        ordered_instance_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client
                    .reorder_zone_dsp(&zone_id, ordered_instance_ids)
                    .await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    let zid = status.zone_id.clone();
                    app.snapshot.zone_dsp_status = Some(status);
                    app.status_banner = Some("Updated DSP chain order".into());
                    app.reapply_client_local_dsp(Some(zid), 280, cx);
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

    pub(crate) fn remove_zone_dsp_instance(
        &mut self,
        zone_id: String,
        instance_id: String,
        cx: &mut Context<Self>,
    ) {
        let had_active = self.had_active_playback_for_dsp_change(Some(&zone_id));
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let zkey = format!("zone:{zone_id}:{instance_id}");
        cx.spawn(async move |this, cx| {
            let Ok((stopped_local, res)) = crate::app::spawn_on_tokio(&rt, async move {
                let stopped_local = local.stop_if_active_for_dsp_change(Some(&zone_id)).await;
                let res = client
                    .remove_zone_dsp_instance(&zone_id, &instance_id)
                    .await;
                (stopped_local, res)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(status) => {
                    let zid = status.zone_id.clone();
                    app.plugin_ui_curves.remove(&zkey);
                    app.selected_curve_handle.remove(&zkey);
                    app.plugin_ui_action_feedback.remove(&zkey);
                    let paused_for_change = stopped_local || had_active;
                    if paused_for_change {
                        app.clear_stopped_zones_in_snapshot(Some(&zid));
                    }
                    let resume_hint = if paused_for_change {
                        " — press Play to resume"
                    } else {
                        ""
                    };
                    app.snapshot.zone_dsp_status = Some(status);
                    app.status_banner = Some(format!("Removed DSP from zone chain{resume_hint}"));
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn upload_plugin_blob_from_path(
        &mut self,
        plugin_id: String,
        key: String,
        path_str: String,
        cx: &mut Context<Self>,
    ) {
        if path_str.is_empty() {
            self.error_banner = Some("Enter a path to the file you want to upload.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let bytes = crate::app::read_local_file_bounded(
                    &path_str,
                    crate::app::MAX_GUI_UPLOAD_FILE_BYTES,
                )
                .await?;
                let filename = std::path::Path::new(&path_str)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "filter.wav".to_string());
                client
                    .upload_plugin_blob(&plugin_id, &key, &filename, &bytes)
                    .await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(blob) => {
                    app.status_banner = Some(format!(
                        "Uploaded '{}' ({:.1} KB)",
                        blob.filename,
                        (blob.byte_len as f64) / 1024.0
                    ));
                    app.reapply_client_local_dsp(None, 200, cx);
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn upload_zone_dsp_blob_from_path(
        &mut self,
        zone_id: String,
        instance_id: String,
        key: String,
        path_str: String,
        cx: &mut Context<Self>,
    ) {
        if path_str.is_empty() {
            self.error_banner = Some("Enter a path to the impulse or filter file to upload.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = std::sync::Arc::clone(&self.rt);
        let zid_after = zone_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let bytes = crate::app::read_local_file_bounded(
                    &path_str,
                    crate::app::MAX_GUI_UPLOAD_FILE_BYTES,
                )
                .await?;
                let filename = std::path::Path::new(&path_str)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "filter.wav".to_string());
                client
                    .upload_zone_dsp_blob(&zone_id, &instance_id, &key, &filename, &bytes)
                    .await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(blob) => {
                    app.status_banner = Some(format!(
                        "Loaded '{}' ({:.1} KB) into zone filter",
                        blob.filename,
                        (blob.byte_len as f64) / 1024.0
                    ));
                    app.reapply_client_local_dsp(Some(zid_after), 200, cx);
                    app.refresh_all(cx);
                }
                Err(e) => {
                    app.error_banner = Some(e.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn begin_plugin_setting_edit(
        &mut self,
        target: PluginSettingEditTarget,
        prefill: String,
        placeholder: String,
        masked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_plugin_setting = Some(target);
        self.plugin_setting_value_input.update(cx, |inp, cx| {
            inp.set_masked(masked, window, cx);
            inp.set_placeholder(placeholder, window, cx);
            inp.set_value(prefill, window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn cancel_active_plugin_setting_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_plugin_setting = None;
        self.plugin_setting_value_input.update(cx, |inp, cx| {
            inp.set_value(String::new(), window, cx);
            inp.set_masked(false, window, cx);
        });
        cx.notify();
    }

    pub(crate) fn commit_active_plugin_setting_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.editing_plugin_setting.take() else {
            return;
        };
        let raw_text = self
            .plugin_setting_value_input
            .read(cx)
            .value()
            .to_string();
        self.plugin_setting_value_input.update(cx, |inp, cx| {
            inp.set_value(String::new(), window, cx);
            inp.set_masked(false, window, cx);
        });

        match target {
            PluginSettingEditTarget::GlobalString { plugin_id, key } => {
                self.update_single_plugin_setting(plugin_id, key, Value::String(raw_text), cx);
            }
            PluginSettingEditTarget::GlobalFile { plugin_id, key } => {
                self.upload_plugin_blob_from_path(plugin_id, key, raw_text.trim().to_string(), cx);
            }
            PluginSettingEditTarget::DeclarativeString { target, key } => {
                let mut patch = Map::new();
                patch.insert(key, Value::String(raw_text));
                self.commit_declarative_settings_patch(target, patch, cx);
            }
        }
    }

    pub(crate) fn begin_zone_dsp_setting_edit(
        &mut self,
        target: ZoneDspSettingEditTarget,
        prefill: String,
        placeholder: String,
        masked: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_zone_dsp_setting = Some(target);
        self.zone_dsp_value_input.update(cx, |inp, cx| {
            inp.set_masked(masked, window, cx);
            inp.set_placeholder(placeholder, window, cx);
            inp.set_value(prefill, window, cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub(crate) fn cancel_active_zone_dsp_setting_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing_zone_dsp_setting = None;
        self.zone_dsp_value_input.update(cx, |inp, cx| {
            inp.set_value(String::new(), window, cx);
            inp.set_masked(false, window, cx);
        });
        cx.notify();
    }

    pub(crate) fn commit_active_zone_dsp_setting_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.editing_zone_dsp_setting.take() else {
            return;
        };
        let raw_text = self.zone_dsp_value_input.read(cx).value().to_string();
        self.zone_dsp_value_input.update(cx, |inp, cx| {
            inp.set_value(String::new(), window, cx);
            inp.set_masked(false, window, cx);
        });

        match target {
            ZoneDspSettingEditTarget::String {
                zone_id,
                instance_id,
                key,
            } => {
                self.update_zone_dsp_instance_setting(
                    zone_id,
                    instance_id,
                    key,
                    Value::String(raw_text),
                    cx,
                );
            }
            ZoneDspSettingEditTarget::File {
                zone_id,
                instance_id,
                key,
            } => {
                self.upload_zone_dsp_blob_from_path(
                    zone_id,
                    instance_id,
                    key,
                    raw_text.trim().to_string(),
                    cx,
                );
            }
        }
    }
}

/// Returns `true` when an audio DSP plugin exposes software volume control.
pub(crate) fn is_volume_control_plugin(
    capabilities: &[PluginCapability],
    settings_schema: &[PluginSettingSchema],
) -> bool {
    capabilities.contains(&PluginCapability::AudioDsp)
        && settings_schema
            .iter()
            .any(|s| s.key == "volume" && s.kind == PluginSettingKind::Number)
}

/// Returns `true` for settings controlled directly from the bottom transport bar
/// rather than inside plugin settings cards.
pub(crate) fn is_transport_bar_volume_setting(
    capabilities: &[PluginCapability],
    settings_schema: &[PluginSettingSchema],
    key: &str,
) -> bool {
    is_volume_control_plugin(capabilities, settings_schema) && matches!(key, "volume" | "muted")
}

fn sync_progress_spinner_spec(anim_secs: f32, color_hex: u32) -> SpinnerSpec {
    SpinnerSpec {
        phase_secs: anim_secs,
        color_hex,
        size_px: 14.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resonance_core::{PluginUiAction, PluginUiActionStyle};

    fn schema_entry(key: &str, kind: PluginSettingKind) -> PluginSettingSchema {
        PluginSettingSchema {
            key: key.into(),
            label: key.into(),
            description: None,
            kind,
            default: Value::Null,
            min: None,
            max: None,
            step: None,
            unit: None,
            scale: resonance_core::PluginNumberScale::default(),
            options: Vec::new(),
        }
    }

    #[test]
    fn hides_volume_and_mute_only_for_volume_dsp_plugins() {
        let sw_vol_schema = vec![
            schema_entry("volume", PluginSettingKind::Number),
            schema_entry("muted", PluginSettingKind::Boolean),
            schema_entry("balance", PluginSettingKind::Number),
        ];
        let dsp_caps = vec![PluginCapability::AudioDsp];

        assert!(is_transport_bar_volume_setting(&dsp_caps, &sw_vol_schema, "volume"));
        assert!(is_transport_bar_volume_setting(&dsp_caps, &sw_vol_schema, "muted"));
        assert!(!is_transport_bar_volume_setting(&dsp_caps, &sw_vol_schema, "balance"));

        // Non-volume DSP plugins keep all their settings visible.
        let eq_schema = vec![
            schema_entry("preamp_db", PluginSettingKind::Number),
            schema_entry("muted", PluginSettingKind::Boolean),
        ];
        assert!(!is_transport_bar_volume_setting(&dsp_caps, &eq_schema, "muted"));

        // Non-DSP plugins are unaffected.
        let source_caps = vec![PluginCapability::MusicSource];
        assert!(!is_transport_bar_volume_setting(&source_caps, &sw_vol_schema, "volume"));
    }

    #[test]
    fn setting_placeholders_match_field_kind_and_never_suggest_file_path_for_urls() {
        let mut server_url = schema_entry("server_url", PluginSettingKind::String);
        server_url.label = "Server URL".into();
        server_url.description = Some(
            "Base URL of your Subsonic server (e.g. http://192.168.1.50:4533 or https://music.example.com).".into(),
        );
        let url_ph = plugin_setting_placeholder(&server_url);
        assert_eq!(url_ph, "http://192.168.1.50:4533");
        assert!(!url_ph.to_ascii_lowercase().contains("file path"));

        let mut bare_url = schema_entry("server_url", PluginSettingKind::String);
        bare_url.label = "Server URL".into();
        assert_eq!(plugin_setting_placeholder(&bare_url), "https://example.com");

        let mut user = schema_entry("username", PluginSettingKind::String);
        user.label = "Username".into();
        assert_eq!(plugin_setting_placeholder(&user), "Enter username...");

        let mut lib_id = schema_entry("library_id", PluginSettingKind::String);
        lib_id.label = "Music Library ID (Optional)".into();
        assert_eq!(plugin_setting_placeholder(&lib_id), "Enter music library ID...");

        let mut pass_or_key = schema_entry("password", PluginSettingKind::Secret);
        pass_or_key.label = "Password or API Key".into();
        assert_eq!(
            plugin_setting_placeholder(&pass_or_key),
            "Enter password or API key..."
        );

        let mut pass = schema_entry("password", PluginSettingKind::Secret);
        pass.label = "Password".into();
        assert_eq!(plugin_setting_placeholder(&pass), "Enter password...");

        let mut ir = schema_entry("ir_file", PluginSettingKind::File);
        ir.label = "Impulse Response".into();
        assert_eq!(plugin_setting_placeholder(&ir), "/path/to/filter.wav");

        let mut generic_file = schema_entry("config_blob", PluginSettingKind::File);
        generic_file.label = "Data File".into();
        assert_eq!(plugin_setting_placeholder(&generic_file), "/path/to/file");
    }

    #[test]
    fn detects_verify_connection_action_in_declarative_ui() {
        let action = |id: &str, label: &str| PluginUiAction {
            id: id.into(),
            label: label.into(),
            description: None,
            style: PluginUiActionStyle::Primary,
            accepts_text_input: false,
            input_placeholder: None,
        };

        let subsonic_like = PluginUiSchema {
            title: Some("Subsonic".into()),
            elements: vec![PluginUiElement::ActionBar {
                actions: vec![action("verify_connection", "Verify Connection")],
            }],
        };
        assert!(plugin_ui_has_connection_verify_action(Some(&subsonic_like)));

        let nested_section = PluginUiSchema {
            title: None,
            elements: vec![PluginUiElement::Section {
                title: "Connection".into(),
                description: None,
                collapsible: false,
                default_collapsed: false,
                elements: vec![PluginUiElement::ActionBar {
                    actions: vec![action("custom_ping", "Test Connection")],
                }],
            }],
        };
        assert!(plugin_ui_has_connection_verify_action(Some(&nested_section)));

        let jellyfin_like = PluginUiSchema {
            title: Some("Jellyfin".into()),
            elements: vec![PluginUiElement::ActionBar {
                actions: vec![
                    action("sign_in", "Sign In with Password"),
                    action("sign_out", "Sign Out"),
                ],
            }],
        };
        assert!(!plugin_ui_has_connection_verify_action(Some(&jellyfin_like)));
        assert!(!plugin_ui_has_connection_verify_action(None));
    }

    #[test]
    fn formats_live_progress_and_outcome_banners_for_incremental_full_and_cancelled() {
        let mut st = PluginSourceSyncStatus::idle("org.resonance.source.jellyfin", "Jellyfin");
        st.state = PluginSourceSyncState::Running;
        st.mode = PluginSourceSyncMode::Incremental;
        st.pages_fetched = 3;
        st.tracks_scanned = 150;
        st.new_tracks = 12;
        st.skipped_tracks = 138;
        st.elapsed_ms = 2_400;
        assert_eq!(
            format_sync_progress_summary(&st),
            "Page 3 · 150 scanned · 12 new · 138 unchanged · 2.4s"
        );

        st.state = PluginSourceSyncState::Completed;
        assert_eq!(
            format_sync_outcome_banner(&st),
            "Updated 'Jellyfin': 12 new, 138 unchanged (2.4s)"
        );

        st.mode = PluginSourceSyncMode::Full;
        st.updated_tracks = 120;
        st.removed_tracks = 4;
        assert_eq!(
            format_sync_outcome_banner(&st),
            "Full sync of 'Jellyfin': 12 new, 120 updated, 4 removed (2.4s)"
        );

        st.state = PluginSourceSyncState::Cancelled;
        assert_eq!(
            format_sync_outcome_banner(&st),
            "Stopped sync for 'Jellyfin' (12 new, 150 scanned, 2.4s)"
        );
    }

    #[test]
    fn sync_progress_spinner_stays_compact_as_anim_time_grows() {
        let early = sync_progress_spinner_spec(0.25, 0x38BDF8);
        let later = sync_progress_spinner_spec(233.0, 0x38BDF8);
        let marathon = sync_progress_spinner_spec(86_400.0, 0xF59E0B);

        assert_eq!(early.size_px, 14.0);
        assert_eq!(later.size_px, 14.0);
        assert_eq!(marathon.size_px, 14.0);
        assert_eq!(early.clamped_size_px(), 14.0);
        assert_eq!(later.clamped_size_px(), 14.0);
        assert!(later.phase_secs > early.phase_secs);
        assert_eq!(marathon.phase_secs, 86_400.0);
        assert_eq!(marathon.color_hex, 0xF59E0B);
    }
}
