//! Server-side Mixed-Source Playlists UI (`Playlists` page, detail view, M3U8 import/export,
//! third-party source playlist import, and inline Add-to-Playlist picker).

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::Input;
use gpui_kit::component::{Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use crate::ui_prelude::*;
use resonance_core::{
    AddPlaylistTracksRequest, CreatePlaylistRequest, ImportM3uPlaylistRequest,
    ImportRemotePlaylistRequest, PluginCapability, UpdatePlaylistRequest,
};
use std::sync::Arc;

use crate::app::{NavPage, ResonanceApp};
use crate::local_output::is_client_local_zone;

/// Target items queued for the inline "Add to Playlist" picker bar.
#[derive(Debug, Clone)]
pub(crate) enum PlaylistPickerTarget {
    Track {
        track_id: String,
        label: String,
    },
    Album {
        album_id: String,
        label: String,
    },
    ZoneQueue {
        zone_id: String,
        track_ids: Vec<String>,
        label: String,
    },
}

impl PlaylistPickerTarget {
    pub(crate) fn summary(&self) -> &str {
        match self {
            Self::Track { label, .. }
            | Self::Album { label, .. }
            | Self::ZoneQueue { label, .. } => label.as_str(),
        }
    }
}

/// Identifies a music source plugin whose remote playlists can be listed and imported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RemotePlaylistSourceKind {
    Plugin { plugin_id: String, name: String },
}

impl RemotePlaylistSourceKind {
    pub(crate) fn label(&self) -> &str {
        match self {
            Self::Plugin { name, .. } => name.as_str(),
        }
    }
}

pub(crate) fn format_playlist_origin(source: Option<&str>) -> Option<String> {
    let raw = source?.trim();
    if raw.is_empty() {
        return None;
    }
    if raw == "m3u" {
        return Some("M3U".to_string());
    }
    if let Some(pid) = raw.strip_prefix("plugin:") {
        let label = match pid {
            "org.resonance.source.subsonic" => "Subsonic".to_string(),
            "org.resonance.source.plex" => "Plex".to_string(),
            "org.resonance.source.jellyfin" => "Jellyfin".to_string(),
            "org.resonance.source.emby" => "Emby".to_string(),
            other => {
                let seg = other.rsplit('.').next().unwrap_or(other);
                let mut chars = seg.chars();
                match chars.next() {
                    Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    None => "Plugin".to_string(),
                }
            }
        };
        return Some(label);
    }
    Some(raw.to_string())
}

pub(crate) fn source_badge_color(label: &str) -> u32 {
    match label {
        "Plex" => 0xE5A00D,
        "Jellyfin" => 0xA855F7,
        "Emby" => 0x52B54B,
        "Subsonic" => 0x38BDF8,
        "Local" => 0x94A3B8,
        _ => 0x60A5FA,
    }
}

impl ResonanceApp {
    /// Inline banner rendered at the top of Tracks, Album Detail, or Queue whenever the user
    /// clicks `+ Playlist` or `Save as Playlist`.
    pub(crate) fn render_playlist_picker_banner(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let target = self.playlist_picker_target.clone()?;
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();

        let picker = div()
            .w_full()
            .min_w_0()
            .p_4()
            .rounded(theme.radius_lg())
            .bg(theme.card_bg())
            .border_1()
            .border_color(rgb(accent).opacity(0.65))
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
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme.font_base())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child(format!("Add to Playlist: {}", target.summary())),
                            )
                            .child(
                                Button::new("pl-picker-cancel")
                                    .xsmall()
                                    .ghost()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.playlist_picker_target = None;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when(!self.snapshot.playlists.is_empty(), |col| {
                        col.child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .flex_wrap()
                                .gap_2()
                                .children(self.snapshot.playlists.iter().map(|pl| {
                                    let pid = pl.id.clone();
                                    let pname = pl.name.clone();
                                    let tgt = target.clone();
                                    Button::new(SharedString::from(format!(
                                        "pl-pick-existing-{}",
                                        pl.id
                                    )))
                                    .small()
                                    .outline()
                                    .label(format!("{} ({})", pl.name, pl.track_count))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.add_target_to_playlist(
                                            pid.clone(),
                                            pname.clone(),
                                            tgt.clone(),
                                            cx,
                                        );
                                    }))
                                })),
                        )
                    })
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(rems(14.0))
                                    .child(Input::new(&self.playlist_picker_name_input).small()),
                            )
                            .child(
                                Button::new("pl-picker-create-and-add")
                                    .small()
                                    .primary()
                                    .label("Create & Add")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.create_playlist_and_add_target(target.clone(), cx);
                                    })),
                            ),
                    ),
            )
            .into_any_element();

        Some(picker)
    }

    pub(crate) fn render_playlists_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let playlists = &self.snapshot.playlists;

        // Collect all enabled music source plugins capable of supplying remote playlists
        let mut import_sources: Vec<RemotePlaylistSourceKind> = Vec::new();
        for plg in &self.snapshot.plugin_status.plugins {
            if plg.enabled && plg.capabilities.contains(&PluginCapability::MusicSource) {
                import_sources.push(RemotePlaylistSourceKind::Plugin {
                    plugin_id: plg.id.clone(),
                    name: plg.name.clone(),
                });
            }
        }

        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_5()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .text_size(theme.font_heading())
                            .font_weight(theme.typography.heading_font_weight.to_gpui())
                            .text_color(theme.text_primary())
                            .child(format!(
                                "Playlists ({})",
                                (self.snapshot.playlists_total as usize).max(playlists.len())
                            )),
                    )
                    .child(
                        Button::new("pl-refresh-btn")
                            .small()
                            .outline()
                            .label("Refresh")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_all(cx);
                            })),
                    ),
            )
            // Create Playlist Card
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
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child("New Playlist"),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(rems(13.0))
                                            .child(Input::new(&self.playlist_name_input).small()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(rems(15.0))
                                            .child(Input::new(&self.playlist_desc_input).small()),
                                    )
                                    .child(
                                        Button::new("pl-create-btn")
                                            .small()
                                            .primary()
                                            .label("Create Playlist")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.create_playlist_from_inputs(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            // View & Sort controls for Playlists
            .child(self.render_view_and_sort_bar(
                crate::library_views::LibrarySection::Playlists,
                &self.view_prefs.playlists,
                |this, field, cx| {
                    this.view_prefs.playlists.select_sort(field);
                    this.persist_view_prefs();
                    this.preload_section_artwork(
                        crate::library_views::LibrarySection::Playlists,
                        cx,
                    );
                    cx.notify();
                },
                |this, cx| {
                    this.view_prefs.playlists.flip_or_reshuffle();
                    this.persist_view_prefs();
                    this.preload_section_artwork(
                        crate::library_views::LibrarySection::Playlists,
                        cx,
                    );
                    cx.notify();
                },
                cx,
            ))
            // Server-side playlists collection (List / Grid / Cover Stage)
            .child(self.render_playlists_collection(cx))
            // Collaborative Rooms (standalone resonance-rooms companion)
            .child(self.render_collaborative_rooms_card(cx))
            // Import M3U / M3U8 Card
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
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child("Import M3U / M3U8 Playlist"),
                            )
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child("Load an .m3u or .m3u8 file and match its entries against your library."),
                            )
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(rems(16.0))
                                            .child(Input::new(&self.playlist_m3u_path_input).small()),
                                    )
                                    .child(
                                        Button::new("pl-import-m3u-btn")
                                            .small()
                                            .outline()
                                            .label("Import M3U")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.import_m3u_from_input(cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            // Import from Third-Party Sources (Subsonic, Plex, Jellyfin, Emby, etc.)
            .when(!import_sources.is_empty(), |col| {
                let active_source = self.remote_playlists_source.clone();
                let loading = self.loading_remote_playlists;
                col.child(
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
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text_primary())
                                        .child("Import from Connected Sources"),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .flex_wrap()
                                        .gap_2()
                                        .children(import_sources.into_iter().enumerate().map(
                                            |(idx, src)| {
                                                let selected = active_source.as_ref() == Some(&src);
                                                let label = src.label().to_string();
                                                let src_clone = src.clone();
                                                let btn = Button::new(SharedString::from(format!(
                                                    "pl-src-pick-{idx}"
                                                )))
                                                .small()
                                                .label(label);
                                                let btn = if selected {
                                                    btn.primary()
                                                } else {
                                                    btn.outline()
                                                };
                                                btn.on_click(cx.listener(move |this, _, _, cx| {
                                                    this.fetch_remote_playlists(
                                                        src_clone.clone(),
                                                        cx,
                                                    );
                                                }))
                                            },
                                        )),
                                )
                                .when(loading, |box_| {
                                    box_.child(
                                        div()
                                            .text_size(theme.font_small())
                                            .text_color(theme.text_muted())
                                            .child("Loading remote playlists..."),
                                    )
                                })
                                .when_some(active_source, |box_, src| {
                                    box_.when(!loading && self.remote_playlists.is_empty(), |inner| {
                                        inner.child(
                                            div()
                                                .text_size(theme.font_small())
                                                .text_color(theme.text_muted())
                                                .child(format!(
                                                    "No playlists found on {}.",
                                                    src.label()
                                                )),
                                        )
                                    })
                                    .when(!loading && !self.remote_playlists.is_empty(), |inner| {
                                        inner.child(
                                            v_flex().w_full().min_w_0().gap_2().children(
                                                self.remote_playlists.iter().map(|rp| {
                                                    let ext_id = rp.external_id.clone();
                                                    let src_imp = src.clone();
                                                    let desc_line = match &rp.description {
                                                        Some(d) => format!(
                                                            "{} • {} tracks",
                                                            d, rp.track_count
                                                        ),
                                                        None => format!("{} tracks", rp.track_count),
                                                    };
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
                                                                                .child(rp.name.clone()),
                                                                        )
                                                                        .child(
                                                                            div()
                                                                                .text_size(theme.font_small())
                                                                                .text_color(theme.text_muted())
                                                                                .child(desc_line),
                                                                        ),
                                                                )
                                                                .child(
                                                                    Button::new(SharedString::from(
                                                                        format!(
                                                                            "pl-imp-remote-{}",
                                                                            rp.external_id
                                                                        ),
                                                                    ))
                                                                    .small()
                                                                    .outline()
                                                                    .label("Import")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.import_remote_playlist_now(
                                                                                src_imp.clone(),
                                                                                ext_id.clone(),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                ),
                                                        )
                                                }),
                                            ),
                                        )
                                    })
                                }),
                        ),
                )
            })
            .into_any_element()
    }

    pub(crate) fn render_playlist_detail_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let Some(detail) = self.current_playlist.clone() else {
            return v_flex()
                .w_full()
                .p_6()
                .gap_3()
                .child(
                    h_flex().child(
                        Button::new("back-to-playlists-loading")
                            .xsmall()
                            .ghost()
                            .label("<- Back to Playlists")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = NavPage::Playlists;
                                cx.notify();
                            })),
                    ),
                )
                .child(
                    div()
                        .text_size(theme.font_base())
                        .text_color(theme.text_muted())
                        .child("Loading playlist..."),
                )
                .into_any_element();
        };

        let pl = &detail.playlist;
        let pid_play = pl.id.clone();
        let pid_shuffle = pl.id.clone();
        let pid_queue = pl.id.clone();
        let pid_export = pl.id.clone();
        let pid_save_edit = pl.id.clone();
        let origin = format_playlist_origin(pl.source.as_deref());
        let total_items = detail.items.len();
        let all_item_ids: Vec<String> = detail.items.iter().map(|i| i.item_id.clone()).collect();

        v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_5()
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .justify_between()
                    .items_center()
                    .gap_4()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w(rems(16.0))
                            .gap_1()
                            .child(
                                h_flex().child(
                                    Button::new("back-to-playlists")
                                        .xsmall()
                                        .ghost()
                                        .label("<- Back to Playlists")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.page = NavPage::Playlists;
                                            this.playlist_editing = false;
                                            cx.notify();
                                        })),
                                ),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_size(theme.font_heading())
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.text_primary())
                                            .child(pl.name.clone()),
                                    )
                                    .when_some(origin, |row, tag| {
                                        let col_hex = source_badge_color(&tag);
                                        row.child(
                                            div()
                                                .px_2()
                                                .py_0p5()
                                                .rounded(theme.radius())
                                                .bg(rgb(col_hex).opacity(0.16))
                                                .text_size(theme.font_small())
                                                .text_color(rgb(col_hex))
                                                .child(tag),
                                        )
                                    }),
                            )
                            .when_some(pl.description.clone(), |col, desc| {
                                col.child(
                                    div()
                                        .text_size(theme.font_small())
                                        .text_color(theme.text_secondary())
                                        .child(desc),
                                )
                            })
                            .child(
                                div()
                                    .text_size(theme.font_small())
                                    .text_color(theme.text_muted())
                                    .child(format!(
                                        "{} tracks • {}",
                                        pl.track_count,
                                        pl.format_duration()
                                    )),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("pl-detail-play")
                                    .small()
                                    .primary()
                                    .label("Play")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_playlist_now(pid_play.clone(), 0, false, cx);
                                    })),
                            )
                            .child(
                                Button::new("pl-detail-shuffle")
                                    .small()
                                    .outline()
                                    .label("Shuffle")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_playlist_now(pid_shuffle.clone(), 0, true, cx);
                                    })),
                            )
                            .child(
                                Button::new("pl-detail-enqueue")
                                    .small()
                                    .outline()
                                    .label("Add to Queue")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.enqueue_playlist_now(pid_queue.clone(), cx);
                                    })),
                            )
                            .child(
                                Button::new("pl-detail-edit-toggle")
                                    .small()
                                    .outline()
                                    .label(if self.playlist_editing { "Done" } else { "Edit" })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.toggle_playlist_edit(window, cx);
                                    })),
                            ),
                    ),
            )
            // Inline Rename / Description + Export M3U8 bar (shown when editing)
            .when(self.playlist_editing, |col| {
                col.child(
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
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(rems(13.0))
                                                .child(Input::new(&self.playlist_edit_name_input).small()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(rems(15.0))
                                                .child(Input::new(&self.playlist_edit_desc_input).small()),
                                        )
                                        .child(
                                            Button::new("pl-edit-save-btn")
                                                .small()
                                                .primary()
                                                .label("Save")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.save_playlist_edits(
                                                        pid_save_edit.clone(),
                                                        cx,
                                                    );
                                                })),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .min_w_0()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .pt_2()
                                        .border_t_1()
                                        .border_color(theme.border())
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(rems(16.0))
                                                .child(Input::new(&self.playlist_export_path_input).small()),
                                        )
                                        .child(
                                            Button::new("pl-export-m3u-btn")
                                                .small()
                                                .outline()
                                                .label("Export M3U8")
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.export_playlist_to_path(
                                                        pid_export.clone(),
                                                        cx,
                                                    );
                                                })),
                                        ),
                                ),
                        ),
                )
            })
            // Ordered mixed-source tracks
            .child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_1()
                    .when(detail.items.is_empty(), |col| {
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
                                        .child("This playlist is empty. Add tracks from Albums, Tracks, or the Queue."),
                                ),
                        )
                    })
                    .children(detail.items.iter().enumerate().map(|(idx, item)| {
                        let pid_row_play = pl.id.clone();
                        let pid_row_rem = pl.id.clone();
                        let item_id_rem = item.item_id.clone();
                        let pid_up = pl.id.clone();
                        let pid_down = pl.id.clone();
                        let ids_up = all_item_ids.clone();
                        let ids_down = all_item_ids.clone();
                        let source_label = item.track.source_label();
                        let source_color = source_badge_color(&source_label);

                        h_flex()
                            .w_full()
                            .min_w_0()
                            .px_3()
                            .py_2()
                            .rounded(theme.radius())
                            .bg(theme.card_bg())
                            .border_1()
                            .border_color(theme.border())
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                h_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .items_center()
                                    .gap_3()
                                    .child(
                                        div()
                                            .w(rems(1.75))
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child(format!("{:02}", idx + 1)),
                                    )
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.text_primary())
                                                    .child(item.track.title.clone()),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(theme.text_muted())
                                                    .child(format!(
                                                        "{} — {}",
                                                        item.track
                                                            .artist_name
                                                            .as_deref()
                                                            .unwrap_or("Unknown Artist"),
                                                        item.track
                                                            .album_title
                                                            .as_deref()
                                                            .unwrap_or("Unknown Album")
                                                    )),
                                            ),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(rgb(source_color).opacity(0.16))
                                            .text_xs()
                                            .text_color(rgb(source_color))
                                            .child(source_label),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_sm()
                                            .bg(rgb(0x23193b))
                                            .text_xs()
                                            .text_color(rgb(0xd8b4fe))
                                            .child(item.track.format_badge()),
                                    )
                                    .child(
                                        div()
                                            .w(rems(3.0))
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child(item.track.format_duration()),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "pli-play-{}",
                                            item.item_id
                                        )))
                                        .xsmall()
                                        .primary()
                                        .label("Play")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.play_playlist_now(
                                                pid_row_play.clone(),
                                                idx,
                                                false,
                                                cx,
                                            );
                                        })),
                                    )
                                    .when(idx > 0, |row| {
                                        row.child(
                                            Button::new(SharedString::from(format!(
                                                "pli-up-{}",
                                                item.item_id
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .label("↑")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = ids_up.clone();
                                                next.swap(idx, idx - 1);
                                                this.reorder_playlist_items(
                                                    pid_up.clone(),
                                                    next,
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .when(idx + 1 < total_items, |row| {
                                        row.child(
                                            Button::new(SharedString::from(format!(
                                                "pli-down-{}",
                                                item.item_id
                                            )))
                                            .xsmall()
                                            .ghost()
                                            .label("↓")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let mut next = ids_down.clone();
                                                next.swap(idx, idx + 1);
                                                this.reorder_playlist_items(
                                                    pid_down.clone(),
                                                    next,
                                                    cx,
                                                );
                                            })),
                                        )
                                    })
                                    .child(
                                        Button::new(SharedString::from(format!(
                                            "pli-rem-{}",
                                            item.item_id
                                        )))
                                        .xsmall()
                                        .danger()
                                        .ghost()
                                        .label("Remove")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_item_from_playlist(
                                                pid_row_rem.clone(),
                                                item_id_rem.clone(),
                                                cx,
                                            );
                                        })),
                                    ),
                            )
                    })),
            )
            .into_any_element()
    }

    // -------------------------------------------------------------------------
    // Playlist Actions
    // -------------------------------------------------------------------------

    pub(crate) fn open_playlist(&mut self, playlist_id: String, cx: &mut Context<Self>) {
        self.page = NavPage::PlaylistDetail(playlist_id.clone());
        self.scroll_main_to_top();
        self.current_playlist = None;
        self.playlist_editing = false;
        cx.notify();
        self.load_playlist_detail(playlist_id, cx);
    }

    pub(crate) fn load_playlist_detail(&mut self, playlist_id: String, cx: &mut Context<Self>) {
        self.playlist_detail_seq = self.playlist_detail_seq.wrapping_add(1);
        let seq = self.playlist_detail_seq;
        let epoch = self.view_epoch;
        let req_server_url = self.server_url.clone();
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.get_playlist(&playlist_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                if app.playlist_detail_seq != seq
                    || app.view_epoch != epoch
                    || app.server_url != req_server_url
                {
                    return;
                }
                match res {
                    Ok(detail) => {
                        app.current_playlist = Some(detail);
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

    fn toggle_playlist_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.playlist_editing = !self.playlist_editing;
        if self.playlist_editing
            && let Some(ref detail) = self.current_playlist
        {
            let name = detail.playlist.name.clone();
            let desc = detail.playlist.description.clone().unwrap_or_default();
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
            let default_export = dirs::download_dir()
                .or_else(dirs::home_dir)
                .unwrap_or_else(|| std::path::PathBuf::from("."))
                .join(format!("{}.m3u8", slug.trim_matches('-')))
                .to_string_lossy()
                .into_owned();

            self.playlist_edit_name_input
                .update(cx, |s, cx| s.set_value(name, window, cx));
            self.playlist_edit_desc_input
                .update(cx, |s, cx| s.set_value(desc, window, cx));
            self.playlist_export_path_input
                .update(cx, |s, cx| s.set_value(default_export, window, cx));
        }
        cx.notify();
    }

    fn create_playlist_from_inputs(&mut self, cx: &mut Context<Self>) {
        let name = self.playlist_name_input.read(cx).value().trim().to_string();
        let desc = self.playlist_desc_input.read(cx).value().trim().to_string();
        if name.is_empty() {
            self.error_banner = Some("Enter a playlist name first.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let description = (!desc.is_empty()).then_some(desc);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client
                    .create_playlist(CreatePlaylistRequest {
                        name,
                        description,
                        track_ids: Vec::new(),
                    })
                    .await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(pl) => {
                    app.status_banner = Some(format!("Created playlist '{}'.", pl.name));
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

    fn save_playlist_edits(&mut self, playlist_id: String, cx: &mut Context<Self>) {
        let name = self
            .playlist_edit_name_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        let desc = self
            .playlist_edit_desc_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if name.is_empty() {
            self.error_banner = Some("Playlist name cannot be empty.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let pid_reload = playlist_id.clone();
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client
                    .update_playlist(
                        &playlist_id,
                        UpdatePlaylistRequest {
                            name: Some(name),
                            description: Some(desc),
                        },
                    )
                    .await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(pl) => {
                    app.status_banner = Some(format!("Saved playlist '{}'.", pl.name));
                    app.playlist_editing = false;
                    app.load_playlist_detail(pid_reload, cx);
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

    pub(crate) fn delete_playlist_by_id(&mut self, playlist_id: String, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.delete_playlist(&playlist_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(()) => {
                    app.status_banner = Some("Deleted playlist.".into());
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

    pub(crate) fn add_target_to_playlist(
        &mut self,
        playlist_id: String,
        playlist_name: String,
        target: PlaylistPickerTarget,
        cx: &mut Context<Self>,
    ) {
        let req = match target {
            PlaylistPickerTarget::Track { track_id, .. } => AddPlaylistTracksRequest {
                track_ids: vec![track_id],
                ..Default::default()
            },
            PlaylistPickerTarget::Album { album_id, .. } => AddPlaylistTracksRequest {
                album_id: Some(album_id),
                ..Default::default()
            },
            PlaylistPickerTarget::ZoneQueue {
                zone_id, track_ids, ..
            } => {
                if is_client_local_zone(&zone_id) {
                    AddPlaylistTracksRequest {
                        track_ids,
                        ..Default::default()
                    }
                } else {
                    AddPlaylistTracksRequest {
                        from_zone_id: Some(zone_id),
                        ..Default::default()
                    }
                }
            }
        };

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        self.playlist_picker_target = None;
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.add_playlist_tracks(&playlist_id, req).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(detail) => {
                    app.status_banner = Some(format!(
                        "Added to '{}' ({} tracks).",
                        playlist_name, detail.playlist.track_count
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

    pub(crate) fn create_playlist_and_add_target(
        &mut self,
        target: PlaylistPickerTarget,
        cx: &mut Context<Self>,
    ) {
        let name = self
            .playlist_picker_name_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if name.is_empty() {
            self.error_banner = Some("Enter a name for the new playlist.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        self.playlist_picker_target = None;
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let pl = client
                    .create_playlist(CreatePlaylistRequest {
                        name,
                        description: None,
                        track_ids: Vec::new(),
                    })
                    .await?;
                let req = match target {
                    PlaylistPickerTarget::Track { track_id, .. } => AddPlaylistTracksRequest {
                        track_ids: vec![track_id],
                        ..Default::default()
                    },
                    PlaylistPickerTarget::Album { album_id, .. } => AddPlaylistTracksRequest {
                        album_id: Some(album_id),
                        ..Default::default()
                    },
                    PlaylistPickerTarget::ZoneQueue {
                        zone_id, track_ids, ..
                    } => {
                        if is_client_local_zone(&zone_id) {
                            AddPlaylistTracksRequest {
                                track_ids,
                                ..Default::default()
                            }
                        } else {
                            AddPlaylistTracksRequest {
                                from_zone_id: Some(zone_id),
                                ..Default::default()
                            }
                        }
                    }
                };
                client.add_playlist_tracks(&pl.id, req).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(detail) => {
                    app.status_banner = Some(format!(
                        "Created '{}' ({} tracks).",
                        detail.playlist.name, detail.playlist.track_count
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

    fn remove_item_from_playlist(
        &mut self,
        playlist_id: String,
        item_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.remove_playlist_item(&playlist_id, &item_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(detail) => {
                    app.current_playlist = Some(detail);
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

    fn reorder_playlist_items(
        &mut self,
        playlist_id: String,
        item_ids: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                client.reorder_playlist(&playlist_id, item_ids).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(detail) => {
                    app.current_playlist = Some(detail);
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

    pub(crate) fn play_playlist_now(
        &mut self,
        playlist_id: String,
        start_index: usize,
        shuffle: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(zone_id) = self.active_zone_id() else {
            self.error_banner =
                Some("No playback zone selected. Open Settings -> Devices & Zones.".into());
            cx.notify();
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let op_epoch = self.begin_transport_op();
        self.last_previous_restart_at = None;
        self.active_seek_drag = None;
        self.synced_position_ms = 0;
        self.last_zone_sync_at = std::time::Instant::now();
        self.error_banner = None;
        if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
            z.state.status = resonance_core::PlaybackStatus::Buffering;
            z.state.position_ms = 0;
        }
        cx.notify();

        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);

        cx.spawn(async move |this, cx| {
            let res = crate::app::spawn_on_tokio(&rt, async move {
                if is_local {
                    let detail = client.get_playlist(&playlist_id).await?;
                    let mut tracks: Vec<_> = detail.items.into_iter().map(|i| i.track).collect();
                    if tracks.is_empty() {
                        return Err(resonance_core::ResonanceError::InvalidArgument(
                            "playlist has no tracks".into(),
                        ));
                    }
                    let start = if shuffle {
                        let mut seed = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos() as u64)
                            .unwrap_or(0x9E37_79B9_7F4A_7C15);
                        for i in (1..tracks.len()).rev() {
                            seed = seed
                                .wrapping_mul(6364136223846793005)
                                .wrapping_add(1442695040888963407);
                            let j = ((seed >> 33) as usize) % (i + 1);
                            tracks.swap(i, j);
                        }
                        0
                    } else {
                        start_index.min(tracks.len().saturating_sub(1))
                    };
                    local.play_tracks(&zone_id, tracks, start, &client).await
                } else {
                    client
                        .play_playlist(&zone_id, &playlist_id, start_index, shuffle)
                        .await
                }
            })
            .await;
            let _ = this.update(cx, |app, cx| {
                if let Ok(res) = res {
                    match res {
                        Ok(path) if app.transport_epoch == op_epoch => {
                            app.status_banner = Some(path.summary());
                            app.error_banner = None;
                        }
                        Ok(_) => {}
                        Err(e) if !crate::app::is_superseded_track_load(&e) => {
                            app.error_banner = Some(e.to_string());
                        }
                        Err(_) => {}
                    }
                }
                app.finish_transport_op(is_local, cx);
            });
        })
        .detach();
    }

    fn enqueue_playlist_now(&mut self, playlist_id: String, cx: &mut Context<Self>) {
        let Some(zone_id) = self.active_zone_id() else {
            self.error_banner = Some("No playback zone selected.".into());
            cx.notify();
            return;
        };
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let detail = client.get_playlist(&playlist_id).await?;
                let tracks: Vec<_> = detail.items.into_iter().map(|i| i.track).collect();
                if is_client_local_zone(&zone_id) {
                    local.enqueue_tracks(&zone_id, tracks, false).await
                } else {
                    let ids = tracks.into_iter().map(|t| t.id).collect();
                    client.enqueue_tracks(&zone_id, ids, false).await.map(|_| ())
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(_) => app.status_banner = Some("Added playlist to queue.".into()),
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_live_state(cx);
            });
        })
        .detach();
    }

    fn export_playlist_to_path(&mut self, playlist_id: String, cx: &mut Context<Self>) {
        let path_str = self
            .playlist_export_path_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if path_str.is_empty() {
            self.error_banner = Some("Enter a destination file path for the .m3u8 export.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let body = client.export_playlist_m3u8(&playlist_id).await?;
                if let Some(parent) = std::path::Path::new(&path_str).parent()
                    && !parent.as_os_str().is_empty()
                {
                    let _ = tokio::fs::create_dir_all(parent).await;
                }
                tokio::fs::write(&path_str, body)
                    .await
                    .map_err(resonance_core::ResonanceError::Io)?;
                Ok::<String, resonance_core::ResonanceError>(path_str)
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(saved) => {
                    app.status_banner = Some(format!("Exported M3U8 playlist to {saved}."));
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

    fn import_m3u_from_input(&mut self, cx: &mut Context<Self>) {
        let path_str = self
            .playlist_m3u_path_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if path_str.is_empty() {
            self.error_banner = Some("Enter the path to an .m3u or .m3u8 file.".into());
            cx.notify();
            return;
        }
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let content = crate::app::read_local_file_to_string_bounded(
                    &path_str,
                    crate::app::MAX_GUI_PLAYLIST_IMPORT_BYTES,
                )
                .await?;
                let fallback_name = std::path::Path::new(&path_str)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(ToString::to_string);
                client
                    .import_m3u_playlist(ImportM3uPlaylistRequest {
                        name: fallback_name,
                        description: None,
                        content,
                        playlist_id: None,
                    })
                    .await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(report) => {
                    let msg = if report.skipped_entries > 0 {
                        format!(
                            "Imported '{}' ({} tracks matched, {} unmatched).",
                            report.playlist.name, report.imported_tracks, report.skipped_entries
                        )
                    } else {
                        format!(
                            "Imported '{}' ({} tracks).",
                            report.playlist.name, report.imported_tracks
                        )
                    };
                    app.status_banner = Some(msg);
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

    fn fetch_remote_playlists(&mut self, source: RemotePlaylistSourceKind, cx: &mut Context<Self>) {
        self.remote_playlists_source = Some(source.clone());
        self.remote_playlists.clear();
        self.loading_remote_playlists = true;
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                match source {
                    RemotePlaylistSourceKind::Plugin { plugin_id, .. } => {
                        client.list_plugin_source_playlists(&plugin_id).await
                    }
                }
            })
            .await
            else {
                let _ = this.update(cx, |app, _| {
                    app.loading_remote_playlists = false;
                });
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.loading_remote_playlists = false;
                match res {
                    Ok(list) => app.remote_playlists = list,
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn import_remote_playlist_now(
        &mut self,
        source: RemotePlaylistSourceKind,
        external_id: String,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                let req = ImportRemotePlaylistRequest {
                    external_id,
                    name: None,
                    playlist_id: None,
                };
                match source {
                    RemotePlaylistSourceKind::Plugin { plugin_id, .. } => {
                        client.import_plugin_source_playlist(&plugin_id, req).await
                    }
                }
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(report) => {
                    app.status_banner = Some(format!(
                        "Imported '{}' ({} tracks).",
                        report.playlist.name, report.imported_tracks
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

    fn render_collaborative_rooms_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let status = self.snapshot.rooms_status.as_ref();
        let rooms = &self.snapshot.collaborative_rooms;

        let status_label = match status {
            Some(st) if st.relay_mode == "disabled" => "Online • Local P2P",
            Some(_) => "Online • P2P Ready",
            None => "Companion Not Running",
        };
        let status_color = if status.is_some() { 0x34D399 } else { 0x94A3B8 };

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
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme.font_base())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary())
                                    .child(if rooms.is_empty() {
                                        "Collaborative Rooms".to_string()
                                    } else {
                                        format!("Collaborative Rooms ({})", rooms.len())
                                    }),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme.radius())
                                    .bg(rgb(status_color).opacity(0.16))
                                    .border_1()
                                    .border_color(rgb(status_color).opacity(0.45))
                                    .text_size(theme.font_small())
                                    .text_color(rgb(status_color))
                                    .child(status_label),
                            ),
                    )
                    .when(status.is_none(), |col| {
                        col.child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(theme.text_muted())
                                .child("Run `resonance-rooms serve` to share collaborative playlists peer-to-peer with friends and family."),
                        )
                    })
                    .when(status.is_some(), |col| {
                        col.child(
                            div()
                                .text_size(theme.font_small())
                                .text_color(theme.text_muted())
                                .child("Tracks are matched by metadata against each member's library. Edits to a room's linked playlist sync automatically."),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(rems(13.0))
                                        .child(Input::new(&self.room_create_name_input).small()),
                                )
                                .child(
                                    Button::new("room-create-btn")
                                        .small()
                                        .primary()
                                        .label("Create Room")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.create_collaborative_room(cx);
                                        })),
                                ),
                        )
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(rems(16.0))
                                        .child(Input::new(&self.room_join_invite_input).small()),
                                )
                                .child(
                                    Button::new("room-join-btn")
                                        .small()
                                        .outline()
                                        .label("Join Invite")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.join_collaborative_room(cx);
                                        })),
                                ),
                        )
                        .when(!rooms.is_empty(), |inner| {
                            inner.child(
                                v_flex().w_full().min_w_0().gap_2().children(rooms.iter().map(
                                    |room| {
                                        let rid_sync = room.room_id.clone();
                                        let rid_leave = room.room_id.clone();
                                        let invite_uri = room.invite_uri.clone();
                                        let local_pl = room.local_playlist_id.clone();
                                        let match_summary = if room.total_entries == 0 {
                                            "No tracks yet".to_string()
                                        } else {
                                            format!(
                                                "{} / {} matched in your library",
                                                room.matched_entries, room.total_entries
                                            )
                                        };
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
                                                    .flex_wrap()
                                                    .justify_between()
                                                    .items_center()
                                                    .gap_3()
                                                    .child(
                                                        v_flex()
                                                            .flex_1()
                                                            .min_w(rems(12.0))
                                                            .gap_1()
                                                            .child(
                                                                div()
                                                                    .text_size(theme.font_base())
                                                                    .font_weight(FontWeight::SEMIBOLD)
                                                                    .text_color(theme.text_primary())
                                                                    .child(room.name.clone()),
                                                            )
                                                            .child(
                                                                h_flex()
                                                                    .flex_wrap()
                                                                    .items_center()
                                                                    .gap_2()
                                                                    .child(
                                                                        div()
                                                                            .text_size(theme.font_small())
                                                                            .text_color(theme.text_muted())
                                                                            .child(match_summary),
                                                                    )
                                                                    .children(room.peers.iter().map(|p| {
                                                                        let (p_label, p_color) = match p.connection_kind.as_str() {
                                                                            "direct_p2p" => (
                                                                                format!("{} • Direct P2P", p.display_name),
                                                                                0x34D399,
                                                                            ),
                                                                            "relayed_encrypted" => (
                                                                                format!("{} • Relayed", p.display_name),
                                                                                0xFBBF24,
                                                                            ),
                                                                            _ => (
                                                                                format!("{} • Offline", p.display_name),
                                                                                0x94A3B8,
                                                                            ),
                                                                        };
                                                                        div()
                                                                            .px_1p5()
                                                                            .py_0p5()
                                                                            .rounded(theme.radius())
                                                                            .bg(rgb(p_color).opacity(0.14))
                                                                            .text_size(theme.font_small())
                                                                            .text_color(rgb(p_color))
                                                                            .child(p_label)
                                                                    })),
                                                            ),
                                                    )
                                                    .child(
                                                        h_flex()
                                                            .flex_wrap()
                                                            .items_center()
                                                            .gap_2()
                                                            .when_some(local_pl, |row, pl_id| {
                                                                row.child(
                                                                    Button::new(SharedString::from(
                                                                        format!(
                                                                            "room-open-pl-{}",
                                                                            room.room_id
                                                                        ),
                                                                    ))
                                                                    .small()
                                                                    .outline()
                                                                    .label("Open Playlist")
                                                                    .on_click(cx.listener(
                                                                        move |this, _, _, cx| {
                                                                            this.open_playlist(
                                                                                pl_id.clone(),
                                                                                cx,
                                                                            );
                                                                        },
                                                                    )),
                                                                )
                                                            })
                                                            .child(
                                                                Button::new(SharedString::from(
                                                                    format!(
                                                                        "room-copy-inv-{}",
                                                                        room.room_id
                                                                    ),
                                                                ))
                                                                .small()
                                                                .outline()
                                                                .label("Copy Invite")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        cx.write_to_clipboard(
                                                                            ClipboardItem::new_string(
                                                                                invite_uri.clone(),
                                                                            ),
                                                                        );
                                                                        this.status_banner = Some(
                                                                            "Room invite link copied to clipboard."
                                                                                .to_string(),
                                                                        );
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                            )
                                                            .child(
                                                                Button::new(SharedString::from(
                                                                    format!(
                                                                        "room-sync-{}",
                                                                        room.room_id
                                                                    ),
                                                                ))
                                                                .small()
                                                                .outline()
                                                                .label("Sync")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.sync_collaborative_room(
                                                                            rid_sync.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                            )
                                                            .child(
                                                                Button::new(SharedString::from(
                                                                    format!(
                                                                        "room-leave-{}",
                                                                        room.room_id
                                                                    ),
                                                                ))
                                                                .small()
                                                                .danger()
                                                                .ghost()
                                                                .label("Leave")
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.leave_collaborative_room(
                                                                            rid_leave.clone(),
                                                                            cx,
                                                                        );
                                                                    },
                                                                )),
                                                            ),
                                                    ),
                                            )
                                    },
                                )),
                            )
                        })
                    }),
            )
            .into_any_element()
    }

    fn create_collaborative_room(&mut self, cx: &mut Context<Self>) {
        let name = self
            .room_create_name_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if name.is_empty() {
            self.error_banner = Some("Enter a room name first.".to_string());
            cx.notify();
            return;
        }
        let rooms_client = self.rooms_client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                rooms_client.create_room(&name, None).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(detail) => {
                    cx.write_to_clipboard(ClipboardItem::new_string(
                        detail.summary.invite_uri.clone(),
                    ));
                    app.status_banner = Some(format!(
                        "Created room '{}' and copied invite link to clipboard.",
                        detail.summary.name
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

    fn join_collaborative_room(&mut self, cx: &mut Context<Self>) {
        let invite_uri = self
            .room_join_invite_input
            .read(cx)
            .value()
            .trim()
            .to_string();
        if invite_uri.is_empty() {
            self.error_banner = Some("Paste a resonance-room:// invite link first.".to_string());
            cx.notify();
            return;
        }
        let rooms_client = self.rooms_client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                rooms_client.join_room(&invite_uri).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(detail) => {
                    app.status_banner = Some(format!(
                        "Joined room '{}' ({} / {} tracks matched).",
                        detail.summary.name,
                        detail.summary.matched_entries,
                        detail.summary.total_entries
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

    fn sync_collaborative_room(&mut self, room_id: String, cx: &mut Context<Self>) {
        let rooms_client = self.rooms_client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                rooms_client.sync_room(&room_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(resp) => {
                    app.status_banner = Some(format!(
                        "Synced room '{}' ({} / {} tracks matched).",
                        resp.room.summary.name,
                        resp.room.summary.matched_entries,
                        resp.room.summary.total_entries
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

    fn leave_collaborative_room(&mut self, room_id: String, cx: &mut Context<Self>) {
        let rooms_client = self.rooms_client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) = crate::app::spawn_on_tokio(&rt, async move {
                rooms_client.leave_room(&room_id).await
            })
            .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| match res {
                Ok(()) => {
                    app.status_banner = Some("Left collaborative room.".to_string());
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
}
