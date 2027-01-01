//! In-library Discovery view (`Discover` button next to `Rescan`) and
//! Discovery & Local Audio Analysis settings tab.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, IconName, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use crate::ui_prelude::*;
use resonance_core::{
    DiscoverConfig, DiscoverFeedbackAction, DiscoverFeedbackRequest, DiscoverLens,
    SaveDiscoverPlaylistRequest, Track,
};
use std::sync::Arc;

use crate::app::{NavPage, ResonanceApp, SettingsTab, fmt_ms, spawn_on_tokio, truncate};
use crate::local_output::is_client_local_zone;
use crate::visualizers::{SpinnerSpec, render_spinner};

impl ResonanceApp {
    pub(crate) fn open_discover(
        &mut self,
        lens: Option<DiscoverLens>,
        refresh_seed: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(l) = lens {
            self.discover_lens = l;
        }
        if refresh_seed || self.discover_seed.is_none() {
            let next_seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(1);
            self.discover_seed = Some(next_seed);
        }
        self.discover_seq = self.discover_seq.wrapping_add(1);
        let seq = self.discover_seq;
        let epoch = self.view_epoch;
        let req_server_url = self.server_url.clone();
        self.page = NavPage::Discover;
        self.discover_loading = true;
        self.error_banner = None;
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let active_lens = self.discover_lens;
        let seed = self.discover_seed;

        cx.spawn(async move |this, cx| {
            let Ok(res) = spawn_on_tokio(&rt, async move {
                client
                    .get_discover_with_refresh(active_lens, Some(20), seed, None, refresh_seed)
                    .await
            })
            .await
            else {
                return;
            };

            let _ = this.update(cx, |app, cx| {
                if app.discover_seq != seq
                    || app.view_epoch != epoch
                    || app.server_url != req_server_url
                {
                    return;
                }
                app.discover_loading = false;
                match res {
                    Ok(overview) => {
                        let mut art_ids = Vec::new();
                        for p in &overview.mix.tracks {
                            if let Some(ref aid) = p.track.artwork_id {
                                art_ids.push(aid.clone());
                            }
                        }
                        for a in &overview.forgotten_albums {
                            if let Some(ref aid) = a.album.artwork_id {
                                art_ids.push(aid.clone());
                            }
                        }
                        for shelf in &overview.plugin_shelves {
                            for item in &shelf.items {
                                if let Some(ref aid) = item.matched_artwork_id {
                                    art_ids.push(aid.clone());
                                }
                            }
                        }
                        app.discover_overview = Some(overview);
                        for aid in art_ids {
                            app.ensure_artwork_loaded(&aid, cx);
                        }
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

    pub(crate) fn submit_discover_feedback(
        &mut self,
        track_id: String,
        action: DiscoverFeedbackAction,
        cx: &mut Context<Self>,
    ) {
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        let req = DiscoverFeedbackRequest {
            track_id,
            action,
            snooze_days: if action == DiscoverFeedbackAction::Snooze {
                Some(30)
            } else {
                None
            },
        };
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.submit_discover_feedback(&req).await })
                    .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(_) => {
                        app.status_banner = Some(match action {
                            DiscoverFeedbackAction::Love => "Marked as favorite".into(),
                            DiscoverFeedbackAction::Snooze => "Snoozed for 30 days".into(),
                            DiscoverFeedbackAction::Dismiss => "Hidden from Discover".into(),
                            DiscoverFeedbackAction::Clear => "Feedback cleared".into(),
                        });
                        app.open_discover(Some(app.discover_lens), false, cx);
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

    pub(crate) fn save_current_discover_mix(&mut self, cx: &mut Context<Self>) {
        let Some(ref ov) = self.discover_overview else {
            return;
        };
        if ov.mix.tracks.is_empty() {
            return;
        }
        let date_label = chrono::Local::now().format("%Y-%m-%d").to_string();
        let name = format!("{} ({})", ov.mix.title, date_label);
        let description = Some(ov.mix.description.clone());
        let track_ids: Vec<String> = ov.mix.tracks.iter().map(|p| p.track.id.clone()).collect();
        let req = SaveDiscoverPlaylistRequest {
            name: name.clone(),
            description,
            track_ids,
        };
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.save_discover_playlist(&req).await }).await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(detail) => {
                        app.status_banner = Some(format!(
                            "Saved playlist '{}' ({} tracks)",
                            detail.playlist.name, detail.playlist.track_count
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

    pub(crate) fn play_discover_tracks(
        &mut self,
        tracks: Vec<Track>,
        start_index: usize,
        queue_only: bool,
        cx: &mut Context<Self>,
    ) {
        if tracks.is_empty() {
            return;
        }
        let Some(zone_id) = self.active_zone_id() else {
            self.error_banner = Some(
                "No playback zone selected. Open Devices & Zones to select a DAC or streamer."
                    .into(),
            );
            cx.notify();
            return;
        };
        let is_local = is_client_local_zone(&zone_id);
        let client = self.client.clone();
        let local = self.local_playback.clone();
        let rt = Arc::clone(&self.rt);
        let track_ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
        self.error_banner = None;
        let op_epoch = if !queue_only {
            let epoch = self.begin_transport_op();
            self.last_previous_restart_at = None;
            self.active_seek_drag = None;
            self.synced_position_ms = 0;
            self.last_zone_sync_at = std::time::Instant::now();
            let start = start_index.min(tracks.len() - 1);
            if let Some(z) = self.snapshot.zones.iter_mut().find(|z| z.id == zone_id) {
                let preview = tracks[start].clone();
                z.state.status = resonance_core::PlaybackStatus::Buffering;
                z.state.current_queue_index = Some(start);
                z.state.duration_ms = preview.duration_ms;
                z.state.current_track = Some(preview);
                z.state.position_ms = 0;
                z.queue_len = tracks.len();
            }
            self.sync_now_playing_context(cx);
            cx.notify();
            Some(epoch)
        } else {
            None
        };

        cx.spawn(async move |this, cx| {
            let res = spawn_on_tokio(&rt, async move {
                let track_count = tracks.len();
                if queue_only {
                    if is_local {
                        local.enqueue_tracks(&zone_id, tracks, false).await?;
                    } else {
                        client.enqueue_tracks(&zone_id, track_ids, false).await?;
                    }
                    Ok::<String, resonance_core::ResonanceError>(format!(
                        "Queued {track_count} tracks from Discover"
                    ))
                } else if is_local {
                    let path = local
                        .play_tracks(&zone_id, tracks, start_index, &client)
                        .await?;
                    Ok(path.summary())
                } else {
                    let path = client
                        .play_tracks(&zone_id, track_ids, start_index)
                        .await?;
                    Ok(path.summary())
                }
            })
            .await;

            let _ = this.update(cx, |app, cx| {
                if let Ok(res) = res {
                    match res {
                        Ok(msg) if op_epoch.is_none_or(|e| app.transport_epoch == e) => {
                            app.status_banner = Some(msg);
                            app.error_banner = None;
                        }
                        Ok(_) => {}
                        Err(e) if !crate::app::is_superseded_track_load(&e) => {
                            app.error_banner = Some(e.to_string());
                        }
                        Err(_) => {}
                    }
                }
                if op_epoch.is_some() {
                    app.finish_transport_op(is_local, cx);
                } else {
                    if is_local {
                        app.sync_local_zones_fast(cx);
                    }
                    app.refresh_live_state(cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn save_discover_config(&mut self, next: DiscoverConfig, cx: &mut Context<Self>) {
        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        self.error_banner = None;
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.update_discover_config(&next).await })
                    .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                match res {
                    Ok(saved) => {
                        app.snapshot.discover_config = saved;
                        app.status_banner = Some("Saved discovery settings".into());
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn trigger_audio_analysis(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.analyzing_audio {
            return;
        }
        self.analyzing_audio = true;
        self.error_banner = None;
        self.status_banner = Some("Analyzing local audio features...".into());
        cx.notify();

        let client = self.client.clone();
        let rt = Arc::clone(&self.rt);
        cx.spawn(async move |this, cx| {
            let Ok(res) =
                spawn_on_tokio(&rt, async move { client.trigger_audio_analysis(force, None).await })
                    .await
            else {
                return;
            };
            let _ = this.update(cx, |app, cx| {
                app.analyzing_audio = false;
                match res {
                    Ok(report) => {
                        app.status_banner = Some(format!(
                            "Analyzed {} tracks ({} already cached)",
                            report.analyzed_tracks, report.skipped_cached
                        ));
                    }
                    Err(e) => app.error_banner = Some(e.to_string()),
                }
                app.refresh_all(cx);
                if app.page == NavPage::Discover {
                    app.open_discover(Some(app.discover_lens), false, cx);
                }
            });
        })
        .detach();
    }

    pub(crate) fn render_discover_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let accent2 = theme.accent_secondary_hex();
        let warn_hex = theme.warning_hex();

        let mix_tracks: Vec<Track> = self
            .discover_overview
            .as_ref()
            .map(|ov| ov.mix.tracks.iter().map(|p| p.track.clone()).collect())
            .unwrap_or_default();
        let has_mix = !mix_tracks.is_empty();
        let mix_for_play = mix_tracks.clone();
        let mix_for_queue = mix_tracks.clone();

        let mut root = v_flex()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_5()
            // Page header & primary controls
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
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(theme.font_heading())
                                    .font_weight(theme.typography.heading_font_weight.to_gpui())
                                    .text_color(theme.text_primary())
                                    .child("Discover"),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(theme.text_muted())
                                    .child(self.discover_lens.description()),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("btn-discover-play-mix")
                                    .small()
                                    .primary()
                                    .disabled(!has_mix)
                                    .label("Play Mix")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_discover_tracks(mix_for_play.clone(), 0, false, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-discover-queue-mix")
                                    .small()
                                    .outline()
                                    .disabled(!has_mix)
                                    .label("Queue")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_discover_tracks(mix_for_queue.clone(), 0, true, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-discover-save-playlist")
                                    .small()
                                    .outline()
                                    .disabled(!has_mix)
                                    .label("Save as Playlist")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.save_current_discover_mix(cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-discover-refresh")
                                    .small()
                                    .outline()
                                    .loading(self.discover_loading)
                                    .label("Refresh")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_discover(Some(this.discover_lens), true, cx);
                                    })),
                            )
                            .child(
                                Button::new("btn-discover-settings")
                                    .small()
                                    .ghost()
                                    .icon(IconName::Settings)
                                    .label("Settings")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings_tab = SettingsTab::Discovery;
                                        this.page = NavPage::Settings;
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            // Lens selector tabs
            .child(
                h_flex()
                    .w_full()
                    .min_w_0()
                    .flex_wrap()
                    .gap_1p5()
                    .p_1p5()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(theme.border())
                    .children(DiscoverLens::ALL.into_iter().map(|lens| {
                        let active = self.discover_lens == lens;
                        Button::new(SharedString::from(format!("discover-lens-{}", lens.as_str())))
                            .small()
                            .ghost()
                            .selected(active)
                            .label(lens.label())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open_discover(Some(lens), false, cx);
                            }))
                    })),
            );

        if self.discover_loading && self.discover_overview.is_none() {
            return root
                .child(
                    h_flex()
                        .w_full()
                        .p_6()
                        .gap_3()
                        .items_center()
                        .rounded(theme.radius_lg())
                        .bg(theme.card_bg())
                        .border_1()
                        .border_color(theme.border())
                        .child(render_spinner(SpinnerSpec {
                            phase_secs: self.anim_secs,
                            color_hex: accent,
                            size_px: 20.0,
                        }))
                        .child(
                            div()
                                .text_sm()
                                .text_color(theme.text_primary())
                                .child("Building recommendations from your library..."),
                        ),
                )
                .into_any_element();
        }

        let Some(ref ov) = self.discover_overview else {
            return root
                .child(
                    div()
                        .p_6()
                        .rounded(theme.radius_lg())
                        .bg(theme.card_bg())
                        .border_1()
                        .border_color(theme.border())
                        .text_sm()
                        .text_color(theme.text_muted())
                        .child("Click Refresh to explore forgotten albums and hidden gems in your library."),
                )
                .into_any_element();
        };

        // Telemetry & signal status strip
        let ts = &ov.telemetry_summary;
        let lb_label = if ts.listenbrainz_enabled {
            format!("ListenBrainz: ON ({} artists cached)", ts.listenbrainz_cached_artists)
        } else {
            "ListenBrainz: Off".into()
        };
        let audio_label = if ts.audio_analysis_enabled {
            format!("Audio profile: {}/{} analyzed", ts.analyzed_tracks, ts.total_tracks)
        } else {
            "Audio profile: Off".into()
        };

        root = root.child(
            h_flex()
                .w_full()
                .min_w_0()
                .flex_wrap()
                .gap_3()
                .px_3p5()
                .py_2p5()
                .items_center()
                .justify_between()
                .rounded(theme.radius())
                .bg(theme.card_bg())
                .border_1()
                .border_color(theme.border())
                .child(
                    h_flex()
                        .flex_wrap()
                        .gap_4()
                        .items_center()
                        .text_xs()
                        .text_color(theme.text_muted())
                        .child(format!("{} plays logged", ts.total_plays))
                        .child(format!("{} unplayed tracks", ts.unplayed_tracks))
                        .child(audio_label)
                        .child(lb_label),
                )
                .when_some(ts.notice.clone(), |row, notice| {
                    row.child(
                        div()
                            .text_xs()
                            .text_color(rgb(accent2))
                            .child(notice),
                    )
                }),
        );

        // Smart Mix Tracklist
        let mix_card = v_flex()
            .w_full()
            .min_w_0()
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
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child(format!("{} ({} tracks)", ov.mix.title, ov.mix.tracks.len())),
                    ),
            )
            .when(ov.mix.tracks.is_empty(), |col| {
                col.child(
                    div()
                        .py_4()
                        .text_sm()
                        .text_color(theme.text_muted())
                        .child("No recommendations available yet. Scan a music folder or play a few tracks to build your listening profile."),
                )
            })
            .children(ov.mix.tracks.iter().enumerate().map(|(idx, pick)| {
                let tid = pick.track.id.clone();
                let tid_love = tid.clone();
                let tid_snooze = tid.clone();
                let tid_dismiss = tid.clone();
                let all_mix = mix_tracks.clone();
                let artist_album = format!(
                    "{} · {}",
                    pick.track.artist_name.as_deref().unwrap_or("Unknown Artist"),
                    pick.track.album_title.as_deref().unwrap_or("Single")
                );
                let art_img = pick
                    .track
                    .artwork_id
                    .as_ref()
                    .and_then(|id| self.artwork_cache.get(id))
                    .cloned();
                let sonic_badge = match (pick.bpm, pick.dynamic_range_db) {
                    (Some(bpm), Some(dr)) => Some(format!("{bpm:.0} BPM · DR{dr:.0}")),
                    (None, Some(dr)) => Some(format!("DR{dr:.0} dB")),
                    _ => None,
                };
                let loved = pick.loved;

                h_flex()
                    .id(SharedString::from(format!("discover-pick-{idx}-{}", pick.track.id)))
                    .w_full()
                    .min_w_0()
                    .p_2p5()
                    .gap_3()
                    .items_center()
                    .rounded(theme.radius())
                    .bg(theme.card_elevated_bg())
                    .border_1()
                    .border_color(theme.border())
                    .child(
                        // Artwork thumbnail
                        div()
                            .size(px(44.0))
                            .flex_shrink_0()
                            .rounded(theme.radius())
                            .overflow_hidden()
                            .bg(theme.card_bg())
                            .border_1()
                            .border_color(theme.border())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(if let Some(im) = art_img {
                                img(im)
                                    .size(px(44.0))
                                    .object_fit(ObjectFit::Cover)
                                    .into_any_element()
                            } else {
                                div()
                                    .text_xs()
                                    .text_color(theme.text_muted())
                                    .child(format!("{}", idx + 1))
                                    .into_any_element()
                            }),
                    )
                    .child(
                        // Track title, artist/album, and explanation pills
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                h_flex()
                                    .w_full()
                                    .min_w_0()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(truncate(&pick.track.title, 54)),
                                    )
                                    .when_some(sonic_badge, |row, b| {
                                        row.child(
                                            div()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(4.0))
                                                .bg(rgb(accent2).opacity(0.14))
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child(b),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.text_muted())
                                    .child(truncate(&artist_album, 72)),
                            )
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_1p5()
                                    .children(pick.reasons.iter().map(|r| {
                                        div()
                                            .px_2()
                                            .py_0p5()
                                            .rounded(px(999.0))
                                            .bg(rgb(accent).opacity(0.14))
                                            .border_1()
                                            .border_color(rgb(accent).opacity(0.28))
                                            .text_xs()
                                            .text_color(theme.text_primary())
                                            .child(r.clone())
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.text_muted())
                            .flex_shrink_0()
                            .child(fmt_ms(pick.track.duration_ms)),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .items_center()
                            .child(
                                Button::new(SharedString::from(format!("disc-play-{idx}")))
                                    .xsmall()
                                    .primary()
                                    .label("Play")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_discover_tracks(all_mix.clone(), idx, false, cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("disc-love-{idx}")))
                                    .xsmall()
                                    .outline()
                                    .selected(loved)
                                    .label(if loved { "♥" } else { "♡" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let act = if loved {
                                            DiscoverFeedbackAction::Clear
                                        } else {
                                            DiscoverFeedbackAction::Love
                                        };
                                        this.submit_discover_feedback(tid_love.clone(), act, cx);
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("disc-snooze-{idx}")))
                                    .xsmall()
                                    .ghost()
                                    .label("Snooze")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.submit_discover_feedback(
                                            tid_snooze.clone(),
                                            DiscoverFeedbackAction::Snooze,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new(SharedString::from(format!("disc-hide-{idx}")))
                                    .xsmall()
                                    .ghost()
                                    .label("Hide")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.submit_discover_feedback(
                                            tid_dismiss.clone(),
                                            DiscoverFeedbackAction::Dismiss,
                                            cx,
                                        );
                                    })),
                            ),
                    )
            }));

        root = root.child(mix_card);

        // Forgotten Albums Shelf
        if !ov.forgotten_albums.is_empty() {
            root = root.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child("Forgotten Albums"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .gap_3()
                            .children(ov.forgotten_albums.iter().take(6).enumerate().map(
                                |(idx, ap)| {
                                    let aid_open = ap.album.id.clone();
                                    let aid_play = ap.album.id.clone();
                                    let art = ap
                                        .album
                                        .artwork_id
                                        .as_ref()
                                        .and_then(|id| self.artwork_cache.get(id))
                                        .cloned();
                                    let reason_line = ap
                                        .reasons
                                        .first()
                                        .cloned()
                                        .unwrap_or_else(|| "Ready to revisit".into());

                                    v_flex()
                                        .id(SharedString::from(format!("disc-album-{idx}")))
                                        .w(rems(13.5))
                                        .p_3()
                                        .gap_2()
                                        .rounded(theme.radius_lg())
                                        .bg(theme.card_bg())
                                        .border_1()
                                        .border_color(theme.border())
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_album(aid_open.clone(), cx);
                                        }))
                                        .child(
                                            div()
                                                .w_full()
                                                .h(rems(10.5))
                                                .rounded(theme.radius())
                                                .overflow_hidden()
                                                .bg(theme.card_elevated_bg())
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(if let Some(im) = art {
                                                    img(im)
                                                        .size_full()
                                                        .object_fit(ObjectFit::Cover)
                                                        .into_any_element()
                                                } else {
                                                    div()
                                                        .text_xs()
                                                        .text_color(theme.text_muted())
                                                        .child("Album")
                                                        .into_any_element()
                                                }),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.text_primary())
                                                .child(truncate(&ap.album.title, 26)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child(truncate(
                                                    ap.album
                                                        .album_artist_name
                                                        .as_deref()
                                                        .unwrap_or("Unknown Artist"),
                                                    26,
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(accent2))
                                                .child(truncate(&reason_line, 34)),
                                        )
                                        .child(
                                            Button::new(SharedString::from(format!(
                                                "disc-album-play-{idx}"
                                            )))
                                            .xsmall()
                                            .outline()
                                            .label("Play Album")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.play_album_now(aid_play.clone(), 0, cx);
                                            })),
                                        )
                                },
                            )),
                    ),
            );
        }

        // Rediscover Artists Row
        if !ov.rediscover_artists.is_empty() {
            root = root.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .gap_3()
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child("Rediscover Artists"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .gap_2p5()
                            .children(ov.rediscover_artists.iter().take(6).enumerate().map(
                                |(idx, ar)| {
                                    let artist_id = ar.artist.id.clone();
                                    let reason = ar
                                        .reasons
                                        .first()
                                        .cloned()
                                        .unwrap_or_else(|| "Worth revisiting".into());
                                    v_flex()
                                        .id(SharedString::from(format!("disc-artist-{idx}")))
                                        .min_w(rems(13.0))
                                        .p_3()
                                        .gap_1()
                                        .rounded(theme.radius_lg())
                                        .bg(theme.card_bg())
                                        .border_1()
                                        .border_color(theme.border())
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_artist(artist_id.clone(), cx);
                                        }))
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.text_primary())
                                                .child(truncate(&ar.artist.name, 28)),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child(format!(
                                                    "{} albums · {} tracks",
                                                    ar.artist.album_count, ar.artist.track_count
                                                )),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(accent2))
                                                .child(truncate(&reason, 36)),
                                        )
                                },
                            )),
                    ),
            );
        }

        // Spotlight Cluster Card
        if let Some(ref spot) = ov.spotlight {
            let spot_tracks: Vec<Track> = spot.tracks.iter().map(|p| p.track.clone()).collect();
            let spot_play = spot_tracks.clone();
            root = root.child(
                v_flex()
                    .w_full()
                    .min_w_0()
                    .p_4()
                    .gap_3()
                    .rounded(theme.radius_lg())
                    .bg(theme.card_bg())
                    .border_1()
                    .border_color(rgb(warn_hex).opacity(0.35))
                    .child(
                        h_flex()
                            .w_full()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(
                                v_flex()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(spot.title.clone()),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child(spot.subtitle.clone()),
                                    ),
                            )
                            .child(
                                Button::new("btn-discover-play-spotlight")
                                    .small()
                                    .outline()
                                    .disabled(spot_tracks.is_empty())
                                    .label("Play Spotlight")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.play_discover_tracks(spot_play.clone(), 0, false, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .children(spot.tracks.iter().take(6).map(|p| {
                                div()
                                    .px_2p5()
                                    .py_1()
                                    .rounded(theme.radius())
                                    .bg(theme.card_elevated_bg())
                                    .border_1()
                                    .border_color(theme.border())
                                    .text_xs()
                                    .text_color(theme.text_primary())
                                    .child(format!(
                                        "{} — {}",
                                        truncate(&p.track.title, 26),
                                        truncate(
                                            p.track.artist_name.as_deref().unwrap_or("Unknown"),
                                            20
                                        )
                                    ))
                            })),
                    ),
            );
        }

        // External Discover Provider Plugin Shelves (e.g. Mastodon #NowPlaying)
        for (shelf_idx, shelf) in ov.plugin_shelves.iter().enumerate() {
            if shelf.items.is_empty() {
                continue;
            }
            let success_hex = theme.success_hex();
            root = root.child(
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
                                v_flex()
                                    .min_w_0()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child(shelf.title.clone()),
                                    )
                                    .when_some(shelf.subtitle.clone(), |col, sub| {
                                        col.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child(sub),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .py_0p5()
                                    .rounded(theme.radius())
                                    .bg(rgb(accent).opacity(0.14))
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(accent))
                                    .child(shelf.provider_name.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .gap_3()
                            .children(shelf.items.iter().enumerate().map(|(item_idx, item)| {
                                let matched_album_id = item.matched_album_id.clone();
                                let matched_artist_id = item.matched_artist_id.clone();
                                let in_library = matched_album_id.is_some()
                                    || matched_artist_id.is_some()
                                    || item.matched_track_id.is_some();
                                let headline = match &item.title {
                                    Some(title) => format!(
                                        "{} — {}",
                                        truncate(&item.artist, 28),
                                        truncate(title, 30)
                                    ),
                                    None => truncate(&item.artist, 48),
                                };

                                v_flex()
                                    .id(SharedString::from(format!(
                                        "disc-plugin-{shelf_idx}-{item_idx}"
                                    )))
                                    .w(rems(19.0))
                                    .max_w_full()
                                    .p_3()
                                    .gap_1p5()
                                    .rounded(theme.radius_lg())
                                    .bg(theme.card_bg())
                                    .border_1()
                                    .border_color(if in_library {
                                        rgb(success_hex).opacity(0.45)
                                    } else {
                                        theme.border()
                                    })
                                    .when(in_library, |card| {
                                        let album_id = matched_album_id.clone();
                                        let artist_id = matched_artist_id.clone();
                                        card.cursor_pointer().on_click(cx.listener(
                                            move |this, _, _, cx| {
                                                if let Some(ref aid) = album_id {
                                                    this.open_album(aid.clone(), cx);
                                                } else if let Some(ref arid) = artist_id {
                                                    this.open_artist(arid.clone(), cx);
                                                }
                                            },
                                        ))
                                    })
                                    .child(
                                        h_flex()
                                            .w_full()
                                            .min_w_0()
                                            .justify_between()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_primary())
                                                    .child(headline),
                                            )
                                            .when(in_library, |row| {
                                                row.child(
                                                    div()
                                                        .px_1p5()
                                                        .py_0p5()
                                                        .rounded(theme.radius())
                                                        .bg(rgb(success_hex).opacity(0.18))
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(success_hex))
                                                        .child("In Library"),
                                                )
                                            }),
                                    )
                                    .when_some(item.reason.clone(), |card, reason| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(theme.text_muted())
                                                .child(truncate(&reason, 120)),
                                        )
                                    })
                                    .when_some(item.author.clone(), |card, author| {
                                        card.child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(accent2))
                                                .child(truncate(&author, 42)),
                                        )
                                    })
                            })),
                    ),
            );
        }

        root.into_any_element()
    }

    pub(crate) fn render_settings_discovery_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.gui_theme;
        let accent = theme.accent_primary_hex();
        let dc = self.snapshot.discover_config.clone();
        let dc_audio = dc.clone();
        let dc_import = dc.clone();
        let dc_lb = dc.clone();
        let status = &self.snapshot.audio_analysis_status;
        let analyzing = self.analyzing_audio || status.in_progress;

        v_flex()
            .w_full()
            .min_w_0()
            .gap_4()
            // Local Audio Feature Analysis card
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
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child("Audio Analysis"),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.text_muted())
                            .child("Measures tempo, tone, energy, and dynamic range on the server to improve Discover mixes."),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .p_3()
                            .rounded(theme.radius())
                            .bg(theme.card_elevated_bg())
                            .border_1()
                            .border_color(theme.border())
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(rems(14.0))
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child("Enable Audio Analysis"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child("Disable to reduce CPU and disk usage on lower-power servers."),
                                    ),
                            )
                            .child(
                                Button::new("btn-discover-toggle-audio")
                                    .small()
                                    .outline()
                                    .selected(dc.enable_audio_analysis)
                                    .label(if dc.enable_audio_analysis {
                                        "Audio Analysis: ON"
                                    } else {
                                        "Audio Analysis: OFF"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = dc_audio.clone();
                                        next.enable_audio_analysis = !next.enable_audio_analysis;
                                        this.save_discover_config(next, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .p_3()
                            .rounded(theme.radius())
                            .bg(theme.card_elevated_bg())
                            .border_1()
                            .border_color(theme.border())
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(rems(14.0))
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child("Analyze New Tracks on Import"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child("Analyze newly added tracks automatically after library scans."),
                                    ),
                            )
                            .child(
                                Button::new("btn-discover-toggle-import-analysis")
                                    .small()
                                    .outline()
                                    .disabled(!dc.enable_audio_analysis)
                                    .selected(dc.analyze_on_import)
                                    .label(if dc.analyze_on_import {
                                        "On Import: ON"
                                    } else {
                                        "On Import: OFF"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = dc_import.clone();
                                        next.analyze_on_import = !next.analyze_on_import;
                                        this.save_discover_config(next, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.text_muted())
                                    .child(format!(
                                        "{} of {} tracks analyzed ({} pending)",
                                        status.analyzed_tracks,
                                        status.total_tracks,
                                        status.pending_tracks
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .when(analyzing, |row| {
                                        row.child(render_spinner(SpinnerSpec {
                                            phase_secs: self.anim_secs,
                                            color_hex: accent,
                                            size_px: 16.0,
                                        }))
                                    })
                                    .child(
                                        Button::new("btn-discover-analyze-now")
                                            .small()
                                            .primary()
                                            .loading(analyzing)
                                            .label(if analyzing {
                                                "Analyzing..."
                                            } else {
                                                "Analyze Pending Tracks"
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.trigger_audio_analysis(false, cx);
                                            })),
                                    ),
                            ),
                    ),
            )
            // ListenBrainz Similarity & Forgotten Threshold card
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
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary())
                            .child("Recommendations & Similarity"),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .p_3()
                            .rounded(theme.radius())
                            .bg(theme.card_elevated_bg())
                            .border_1()
                            .border_color(theme.border())
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(rems(14.0))
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child("ListenBrainz Artist Similarity"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child("Looks up similar artists via ListenBrainz Labs using MusicBrainz IDs. No account required."),
                                    ),
                            )
                            .child(
                                Button::new("btn-discover-toggle-lb")
                                    .small()
                                    .outline()
                                    .selected(dc.enable_listenbrainz_similarity)
                                    .label(if dc.enable_listenbrainz_similarity {
                                        "ListenBrainz: ON"
                                    } else {
                                        "ListenBrainz: OFF"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let mut next = dc_lb.clone();
                                        next.enable_listenbrainz_similarity =
                                            !next.enable_listenbrainz_similarity;
                                        this.save_discover_config(next, cx);
                                    })),
                            ),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .min_w_0()
                            .flex_wrap()
                            .justify_between()
                            .items_center()
                            .gap_3()
                            .p_3()
                            .rounded(theme.radius())
                            .bg(theme.card_elevated_bg())
                            .border_1()
                            .border_color(theme.border())
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w(rems(14.0))
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary())
                                            .child("Forgotten Threshold"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(theme.text_muted())
                                            .child("Days since last play before a track appears in Forgotten Favorites."),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .children([30u32, 60, 90, 180].into_iter().map(|days| {
                                        let dc_days = dc.clone();
                                        let active = dc.forgotten_days_threshold == days;
                                        Button::new(SharedString::from(format!(
                                            "btn-discover-days-{days}"
                                        )))
                                        .small()
                                        .outline()
                                        .selected(active)
                                        .label(format!("{days}d"))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let mut next = dc_days.clone();
                                            next.forgotten_days_threshold = days;
                                            this.save_discover_config(next, cx);
                                        }))
                                    })),
                            ),
                    ),
            )
            .into_any_element()
    }
}
