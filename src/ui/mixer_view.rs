use crate::audio_sessions::ActiveAudioApp;
use crate::device_watchdog::{DeviceKind, DeviceSnapshot};
use crate::ipc::MeterSnapshot;
use crate::mixer_engine::format_device_label;
use crate::process_loopback::{is_system_noise_exe, RunningProcessInfo};
use crate::settings::{
    apply_watch_party_channel_override, AppSettings, ChannelId, EqPreset, WATCH_PARTY_OUTPUT_ID,
};
use egui::{Color32, Frame, Pos2, Rect, RichText, ScrollArea, Sense, Slider, Stroke, Ui, Vec2};
use std::collections::{BTreeSet, HashSet};

#[derive(Default, Clone, Copy)]
pub struct MixerChange {
    pub any_changed: bool,
}

#[derive(Debug, Clone)]
pub enum PendingEchoCaution {
    EnableWatchPartyDevice { device_id: String },
    AddTopApp { target_ch: ChannelId, app: String },
}

#[derive(Default, Clone)]
pub struct MixerUiState {
    pub pending_echo_caution: Option<PendingEchoCaution>,
    pub open_help_key: Option<&'static str>,
    pub expanded_app_sliders: HashSet<String>,
    pub show_all_app_sliders: [bool; 3], // [Game, Chat, Media]
    pub expand_all_app_sliders: bool,
}

fn ch_slider_idx(ch: ChannelId) -> Option<usize> {
    match ch {
        ChannelId::Game => Some(0),
        ChannelId::Chat => Some(1),
        ChannelId::Media => Some(2),
        _ => None,
    }
}

fn draw_grip_dots(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(10.0, 14.0), Sense::hover());
    let p = ui.painter();
    let cx = rect.center().x;
    let cy = rect.center().y;
    for dx in [-2.2_f32, 2.2_f32] {
        for dy in [-4.0_f32, 0.0_f32, 4.0_f32] {
            p.circle_filled(Pos2::new(cx + dx, cy + dy), 1.3, color);
        }
    }
}

fn draw_inline_help_badge(
    ui: &mut Ui,
    ui_state: &mut MixerUiState,
    key: &'static str,
    tooltip: &str,
) {
    let active = ui_state.open_help_key == Some(key);
    let fill = if active {
        Color32::from_rgb(56, 189, 248)
    } else {
        Color32::from_rgb(48, 56, 72)
    };
    if ui
        .add(
            egui::Button::new(RichText::new("?").size(11.0).strong().color(Color32::WHITE))
                .fill(fill)
                .rounding(10.0)
                .min_size(Vec2::new(18.0, 18.0)),
        )
        .on_hover_text(tooltip)
        .clicked()
    {
        ui_state.open_help_key = if active { None } else { Some(key) };
    }
}

fn top_deck_output_device_id<'a>(
    settings: &'a AppSettings,
    devices: &'a DeviceSnapshot,
) -> Option<&'a str> {
    settings
        .channel(ChannelId::Master)
        .device_id
        .as_deref()
        .filter(|id| *id != WATCH_PARTY_OUTPUT_ID)
        .or(devices.fallback_render_id.as_deref())
}

pub fn channel_accent(ch: ChannelId) -> Color32 {
    match ch {
        ChannelId::Master => Color32::from_rgb(255, 106, 0),  // SteelSeries Orange
        ChannelId::Game => Color32::from_rgb(0, 200, 255),    // Cyan
        ChannelId::Chat => Color32::from_rgb(138, 92, 246),   // Purple
        ChannelId::Media => Color32::from_rgb(34, 197, 94),   // Green
        ChannelId::Mic => Color32::from_rgb(244, 63, 94),     // Coral Red
    }
}

pub fn draw_mixer_view(
    ui: &mut Ui,
    settings: &mut AppSettings,
    devices: &DeviceSnapshot,
    processes: &[RunningProcessInfo],
    active_audio_apps: &[ActiveAudioApp],
    meters: &MeterSnapshot,
    cable_ok: bool,
    ui_state: &mut MixerUiState,
) -> MixerChange {
    let mut change = MixerChange::default();
    let mut pending_move: Option<(ChannelId, String)> = None;
    let mut pending_remove: Option<(ChannelId, String)> = None;

    // Prominent Mode Control Deck above Mixer channels
    ui.columns(2, |cols| {
        // Streamer Mode Card
        Frame::none()
            .fill(Color32::from_rgb(22, 26, 34))
            .stroke(Stroke::new(
                1.5_f32,
                if settings.streamer_mode {
                    Color32::from_rgb(255, 106, 0)
                } else {
                    Color32::from_rgb(55, 62, 78)
                },
            ))
            .rounding(8.0)
            .inner_margin(10.0)
            .show(&mut cols[0], |ui| {
                ui.horizontal(|ui| {
                    let btn_col = if settings.streamer_mode {
                        Color32::from_rgb(255, 106, 0)
                    } else {
                        Color32::from_rgb(48, 55, 68)
                    };
                    let btn_txt = if settings.streamer_mode {
                        "Streamer Mode: ON"
                    } else {
                        "Streamer Mode: OFF"
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(btn_txt).size(14.0).strong().color(Color32::WHITE),
                            )
                            .fill(btn_col)
                            .min_size(Vec2::new(160.0, 32.0)),
                        )
                        .clicked()
                    {
                        settings.streamer_mode = !settings.streamer_mode;
                        if settings.watch_party_mode {
                            apply_watch_party_channel_override(settings, true);
                        }
                        change.any_changed = true;
                    }

                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        let badge = if cable_ok {
                            RichText::new("VB-Cable: Connected")
                                .small()
                                .strong()
                                .color(Color32::from_rgb(34, 197, 94))
                        } else {
                            RichText::new("Optional — Only needed for Mic/Music into Game Chat")
                                .small()
                                .color(Color32::from_rgb(245, 158, 11))
                        };
                        ui.label(badge);

                        let live_apps = settings.channel(ChannelId::Media).effective_apps();
                        let live_summary = if settings.streamer_mode {
                            if live_apps.is_empty() {
                                "LIVE: Mic".to_string()
                            } else {
                                format!("LIVE: Mic + {}", live_apps.join(", "))
                            }
                        } else {
                            "Solo Mode (Mic passthrough only)".to_string()
                        };
                        ui.label(RichText::new(live_summary).small().weak());
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        draw_inline_help_badge(
                            ui,
                            ui_state,
                            "streamer_mode",
                            "Sends your Mic + LIVE Media + Soundboard to CABLE Output for teammates in game/Discord chat.",
                        );
                    });
                });
                if ui_state.open_help_key == Some("streamer_mode") {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Streamer Mode mixes your Mic + LIVE Media + Soundboard into CABLE Output. Set your game/Discord mic to CABLE Output so teammates hear them.")
                            .small()
                            .color(Color32::from_rgb(180, 210, 240)),
                    );
                }
            });

        // Watch Party & Multi-Headphone Mode Card
        Frame::none()
            .fill(Color32::from_rgb(22, 26, 34))
            .stroke(Stroke::new(
                1.5_f32,
                if settings.watch_party_mode {
                    Color32::from_rgb(56, 189, 248)
                } else {
                    Color32::from_rgb(55, 62, 78)
                },
            ))
            .rounding(8.0)
            .inner_margin(10.0)
            .show(&mut cols[1], |ui| {
                ui.horizontal(|ui| {
                    let wp_col = if settings.watch_party_mode {
                        Color32::from_rgb(14, 130, 200)
                    } else {
                        Color32::from_rgb(48, 55, 68)
                    };
                    let wp_txt = if settings.watch_party_mode {
                        "Watch Party: ON"
                    } else {
                        "Watch Party: OFF"
                    };
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(wp_txt).size(14.0).strong().color(Color32::WHITE),
                            )
                            .fill(wp_col)
                            .min_size(Vec2::new(155.0, 32.0)),
                        )
                        .clicked()
                    {
                        settings.watch_party_mode = !settings.watch_party_mode;
                        let wp_on = settings.watch_party_mode;
                        apply_watch_party_channel_override(settings, wp_on);
                        change.any_changed = true;
                    }

                    ui.add_space(6.0);
                    ui.vertical(|ui| {
                        let active_friends = settings
                            .watch_party_devices
                            .values()
                            .filter(|c| c.included)
                            .count();
                        let wp_summary = if settings.watch_party_mode {
                            format!("Watch Party Deck: {} device(s) enabled", active_friends)
                        } else {
                            "Toggle ON to open Watch Party Device Deck".to_string()
                        };
                        ui.label(
                            RichText::new(if settings.watch_party_mode {
                                "2-Deck Split View"
                            } else {
                                "Friend / Watch Party Mixer"
                            })
                            .small()
                            .strong()
                            .color(if settings.watch_party_mode {
                                Color32::from_rgb(56, 189, 248)
                            } else {
                                Color32::from_rgb(160, 170, 185)
                            }),
                        );
                        ui.label(RichText::new(wp_summary).small().weak());
                    });

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        draw_inline_help_badge(
                            ui,
                            ui_state,
                            "watch_party",
                            "Opens the Bottom Friend Deck to stream chosen apps to a friend's earbuds/speakers independently.",
                        );
                    });
                });
                if ui_state.open_help_key == Some("watch_party") {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Watch Party opens the Bottom Friend Deck below. Pick a friend's device and move apps into FRIEND MEDIA—everything else stays 100% silent for them.")
                            .small()
                            .color(Color32::from_rgb(180, 210, 240)),
                    );
                }
            });
    });

    ui.add_space(8.0);

    ui.horizontal_top(|ui| {
        let avail_w = ui.available_width();
        let strip_w = ((avail_w - 32.0) / 5.0).max(165.0);

        for ch in ChannelId::ALL {
            ui.allocate_ui_with_layout(
                Vec2::new(strip_w, 480.0),
                egui::Layout::top_down(egui::Align::Center),
                |ui| {
                    Frame::none()
                        .fill(Color32::from_rgb(24, 27, 34))
                        .stroke(Stroke::new(1.5_f32, Color32::from_rgb(65, 74, 92)))
                        .rounding(8.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            let ch_res = draw_channel_strip_contents(
                                ui,
                                ch,
                                settings,
                                devices,
                                processes,
                                meters,
                                ui_state,
                                &mut pending_move,
                                &mut pending_remove,
                            );
                            change.any_changed |= ch_res.any_changed;
                        });
                },
            );
        }
    });

    if let Some((target_ch, app_name)) = pending_move {
        let top_dev = top_deck_output_device_id(settings, devices);
        let conflict = settings.watch_party_mode
            && top_dev.is_some()
            && top_dev
                .and_then(|id| settings.watch_party_devices.get(id))
                .map(|c| {
                    c.included
                        && (!c.per_app_routing
                            || !c
                                .excluded_apps
                                .iter()
                                .any(|e| e.eq_ignore_ascii_case(&app_name)))
                })
                .unwrap_or(false);
        if conflict {
            ui_state.pending_echo_caution = Some(PendingEchoCaution::AddTopApp {
                target_ch,
                app: app_name,
            });
        } else {
            move_app_to_channel(settings, target_ch, &app_name);
            change.any_changed = true;
        }
    }
    if let Some((target_ch, app_name)) = pending_remove {
        settings.channel_mut(target_ch).remove_routed_app(&app_name);
        settings.mark_explicitly_unassigned(&app_name);
        change.any_changed = true;
    }

    ui.add_space(8.0);

    // Unassigned / Muted Apps Dock directly below the 5 Top Deck columns
    let unassigned_apps: Vec<&ActiveAudioApp> = active_audio_apps
        .iter()
        .filter(|a| {
            !is_system_noise_exe(&a.process_name)
                && !is_app_in_any_mixer_channel(settings, &a.process_name)
        })
        .collect();

    Frame::none()
        .fill(Color32::from_rgb(20, 23, 30))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(52, 58, 72)))
        .rounding(8.0)
        .inner_margin(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("UNASSIGNED / MUTED APPS DOCK")
                        .small()
                        .strong()
                        .color(Color32::from_rgb(245, 158, 11)),
                );
                draw_inline_help_badge(
                    ui,
                    ui_state,
                    "unassigned_dock",
                    "Apps here are silenced in your headphones (HEAR = 0%) until you drag them or click G / C / M.",
                );
                ui.label(
                    RichText::new("(HEAR = 0% — Drag or click G / C / M to hear)")
                        .small()
                        .weak(),
                );
                ui.separator();

                if unassigned_apps.is_empty() {
                    ui.label(
                        RichText::new("No unassigned sound-producing apps detected.")
                            .small()
                            .weak(),
                    );
                } else {
                    for app in unassigned_apps {
                        let dock_id = ui.make_persistent_id(("unassigned_dock_pill", &app.process_name));
                        let mut dock_move: Option<ChannelId> = None;
                        Frame::none()
                            .fill(Color32::from_rgb(30, 35, 45))
                            .stroke(Stroke::new(1.2_f32, Color32::from_rgb(80, 92, 115)))
                            .rounding(5.0)
                            .inner_margin(egui::Margin::symmetric(6.0, 3.0))
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.dnd_drag_source(dock_id, app.process_name.clone(), |ui| {
                                        ui.horizontal(|ui| {
                                            draw_grip_dots(ui, Color32::from_rgb(245, 158, 11));
                                            ui.label(
                                                RichText::new(&app.process_name)
                                                    .size(13.5)
                                                    .strong(),
                                            );
                                        });
                                    });
                                    if quick_route_btn(ui, "G", false) {
                                        dock_move = Some(ChannelId::Game);
                                    }
                                    if quick_route_btn(ui, "C", false) {
                                        dock_move = Some(ChannelId::Chat);
                                    }
                                    if quick_route_btn(ui, "M", false) {
                                        dock_move = Some(ChannelId::Media);
                                    }
                                });
                            });
                        if let Some(target) = dock_move {
                            let top_dev = top_deck_output_device_id(settings, devices);
                            let conflict = settings.watch_party_mode
                                && top_dev.is_some()
                                && top_dev
                                    .and_then(|id| settings.watch_party_devices.get(id))
                                    .map(|c| {
                                        c.included
                                            && (!c.per_app_routing
                                                || !c.excluded_apps.iter().any(|e| {
                                                    e.eq_ignore_ascii_case(&app.process_name)
                                                }))
                                    })
                                    .unwrap_or(false);
                            if conflict {
                                ui_state.pending_echo_caution = Some(PendingEchoCaution::AddTopApp {
                                    target_ch: target,
                                    app: app.process_name.clone(),
                                });
                            } else {
                                move_app_to_channel(settings, target, &app.process_name);
                                change.any_changed = true;
                            }
                        }
                    }
                }
            });
            if ui_state.open_help_key == Some("unassigned_dock") {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Apps in this dock are isolated to the silent virtual sink so you don't hear them until you drag them or click G / C / M. You can still route them to a Friend below while keeping them muted for yourself.")
                        .small()
                        .color(Color32::from_rgb(180, 210, 240)),
                );
            }
        });

    ui.add_space(8.0);
    ui.separator();
    ui.add_space(6.0);

    // Bottom ChatMix Slider balancing Game vs Chat volume
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("CHATMIX")
                .strong()
                .color(Color32::from_rgb(220, 225, 235)),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new("GAME")
                .color(channel_accent(ChannelId::Game))
                .small(),
        );
        let resp = ui.add(
            Slider::new(&mut settings.chat_mix, -1.0..=1.0)
                .show_value(false)
                .trailing_fill(false),
        );
        if resp.changed() {
            change.any_changed = true;
        }
        ui.label(
            RichText::new("CHAT")
                .color(channel_accent(ChannelId::Chat))
                .small(),
        );
        let pct = (settings.chat_mix * 100.0).round() as i32;
        ui.label(
            RichText::new(if pct == 0 {
                "50 / 50".to_string()
            } else if pct < 0 {
                format!("Game +{}%", -pct)
            } else {
                format!("Chat +{}%", pct)
            })
            .weak()
            .small(),
        );
    });

    // Integrated Bottom Deck: Single Full-Width Friend / Watch Party Mixer (appears when Watch Party: ON)
    if settings.watch_party_mode {
        ui.add_space(10.0);
        if draw_friend_bottom_deck(ui, settings, devices, active_audio_apps, ui_state) {
            change.any_changed = true;
        }
    }

    // Centered Echo & Routing Conflict Caution Modal Popup
    if let Some(pending) = ui_state.pending_echo_caution.clone() {
        let mut close_modal = false;
        egui::Window::new("Echo & Routing Conflict Caution")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .default_width(460.0)
            .show(ui.ctx(), |ui| {
                ui.label(
                    RichText::new(
                        "Caution: Routing this app/device while it is already streaming to the same headset will cause double-audio echo. Do you want to go with it anyway?",
                    )
                    .size(13.5),
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Go With Anyway").strong().color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(200, 95, 20))
                            .min_size(Vec2::new(130.0, 28.0)),
                        )
                        .clicked()
                    {
                        match pending {
                            PendingEchoCaution::EnableWatchPartyDevice { device_id } => {
                                let entry = settings
                                    .watch_party_devices
                                    .entry(device_id)
                                    .or_default();
                                entry.included = true;
                                change.any_changed = true;
                            }
                            PendingEchoCaution::AddTopApp { target_ch, app } => {
                                move_app_to_channel(settings, target_ch, &app);
                                change.any_changed = true;
                            }
                        }
                        close_modal = true;
                    }
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Cancel").strong())
                                .min_size(Vec2::new(90.0, 28.0)),
                        )
                        .clicked()
                    {
                        close_modal = true;
                    }
                });
            });
        if close_modal {
            ui_state.pending_echo_caution = None;
        }
    }

    change
}

fn move_app_to_channel(settings: &mut AppSettings, target_ch: ChannelId, app_name: &str) {
    settings.clear_explicitly_unassigned(app_name);
    for ch_id in [ChannelId::Game, ChannelId::Chat, ChannelId::Media] {
        let cfg = settings.channel_mut(ch_id);
        if ch_id == target_ch {
            cfg.add_routed_app(app_name);
        } else {
            cfg.remove_routed_app(app_name);
        }
    }
}

/// Custom-painted GPU vertical fader with a dark translucent rail, glowing vertical VU level
/// indicator next to the track, and circular grab thumb so live audio pulses clearly even at 0%.
fn draw_sonar_fader(
    ui: &mut Ui,
    value: &mut f32,
    peak: f32,
    accent_color: Color32,
    muted: bool,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(50.0, 165.0), Sense::click_and_drag());
    let mut changed = false;

    let thumb_radius = 8.5_f32;
    let track_top = rect.top() + thumb_radius;
    let track_bottom = rect.bottom() - thumb_radius;
    let track_height = (track_bottom - track_top).max(1.0);

    if response.dragged() || response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let new_val = (1.0 - ((pos.y - track_top) / track_height)).clamp(0.0_f32, 1.0_f32);
            if (new_val - *value).abs() > 0.001 {
                *value = new_val;
                changed = true;
            }
        }
    }

    let p = ui.painter();
    let fader_cx = rect.center().x + 5.0;
    let vu_cx = rect.center().x - 10.0;

    // 1. Dedicated glowing vertical VU meter bar next to the fader track
    let vu_bg = Rect::from_min_max(
        Pos2::new(vu_cx - 3.5, track_top),
        Pos2::new(vu_cx + 3.5, track_bottom),
    );
    p.rect_filled(vu_bg, 3.0, Color32::from_rgb(16, 19, 25));

    let peak_clamped = peak.clamp(0.0_f32, 1.0_f32);
    if peak_clamped > 0.003 {
        let peak_y = track_bottom - track_height * peak_clamped;
        let peak_rect = Rect::from_min_max(
            Pos2::new(vu_cx - 3.0, peak_y),
            Pos2::new(vu_cx + 3.0, track_bottom),
        );
        let vu_col = if peak_clamped > 0.85 {
            Color32::from_rgb(239, 68, 68) // Red clip zone
        } else if peak_clamped > 0.55 {
            Color32::from_rgb(250, 204, 21) // Yellow high energy
        } else {
            Color32::from_rgb(34, 197, 94) // Green live signal
        };
        p.rect_filled(peak_rect, 2.5, vu_col);
    }

    // 2. Dark translucent fader rail (never hides live VU pulse)
    let rail_rect = Rect::from_min_max(
        Pos2::new(fader_cx - 4.0, track_top),
        Pos2::new(fader_cx + 4.0, track_bottom),
    );
    p.rect_filled(rail_rect, 4.0, Color32::from_rgba_unmultiplied(42, 48, 60, 190));

    // 3. Semi-transparent level bar from bottom up to `value`
    let val_clamped = (*value).clamp(0.0_f32, 1.0_f32);
    let active_col = if muted {
        Color32::from_rgb(85, 91, 102)
    } else {
        accent_color
    };
    let fill_col = Color32::from_rgba_unmultiplied(
        active_col.r(),
        active_col.g(),
        active_col.b(),
        145,
    );
    let thumb_y = track_bottom - track_height * val_clamped;
    if val_clamped > 0.002 {
        let fill_rect = Rect::from_min_max(
            Pos2::new(fader_cx - 4.0, thumb_y),
            Pos2::new(fader_cx + 4.0, track_bottom),
        );
        p.rect_filled(fill_rect, 4.0, fill_col);
    }

    // 4. Crisp circular grab thumb (radius 8.5, white border + accent_color fill)
    let thumb_center = Pos2::new(fader_cx, thumb_y);
    p.circle_filled(thumb_center, thumb_radius, active_col);
    p.circle_stroke(thumb_center, thumb_radius, Stroke::new(2.0_f32, Color32::WHITE));

    changed
}

fn draw_channel_vector_icon(ui: &mut Ui, ch: ChannelId, accent: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(16.0, 16.0), Sense::hover());
    let p = ui.painter();
    let c = rect.center();
    let stroke = Stroke::new(1.6_f32, accent);

    match ch {
        ChannelId::Master => {
            p.circle_stroke(c, 5.5, stroke);
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x - 5.0, c.y + 2.0), Vec2::new(3.0, 5.5)),
                1.0,
                accent,
            );
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x + 5.0, c.y + 2.0), Vec2::new(3.0, 5.5)),
                1.0,
                accent,
            );
        }
        ChannelId::Game => {
            p.circle_stroke(c, 5.0, stroke);
            p.line_segment(
                [Pos2::new(c.x - 7.0, c.y), Pos2::new(c.x + 7.0, c.y)],
                stroke,
            );
            p.line_segment(
                [Pos2::new(c.x, c.y - 7.0), Pos2::new(c.x, c.y + 7.0)],
                stroke,
            );
        }
        ChannelId::Chat => {
            p.rect_stroke(
                Rect::from_center_size(Pos2::new(c.x, c.y - 1.0), Vec2::new(12.0, 9.0)),
                3.0,
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 3.0, c.y + 3.5),
                    Pos2::new(c.x - 5.0, c.y + 6.5),
                ],
                stroke,
            );
        }
        ChannelId::Media => {
            p.circle_filled(Pos2::new(c.x - 3.0, c.y + 4.0), 2.5, accent);
            p.circle_filled(Pos2::new(c.x + 4.0, c.y + 3.0), 2.5, accent);
            p.line_segment(
                [
                    Pos2::new(c.x - 1.0, c.y + 4.0),
                    Pos2::new(c.x - 1.0, c.y - 5.0),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x + 6.0, c.y + 3.0),
                    Pos2::new(c.x + 6.0, c.y - 6.0),
                ],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 1.0, c.y - 5.0),
                    Pos2::new(c.x + 6.0, c.y - 6.0),
                ],
                Stroke::new(2.2_f32, accent),
            );
        }
        ChannelId::Mic => {
            p.rect_filled(
                Rect::from_center_size(Pos2::new(c.x, c.y - 2.0), Vec2::new(5.0, 8.0)),
                2.5,
                accent,
            );
            p.line_segment(
                [Pos2::new(c.x, c.y + 3.0), Pos2::new(c.x, c.y + 6.5)],
                stroke,
            );
            p.line_segment(
                [
                    Pos2::new(c.x - 4.0, c.y + 6.5),
                    Pos2::new(c.x + 4.0, c.y + 6.5),
                ],
                stroke,
            );
        }
    }
}

fn draw_channel_strip_contents(
    ui: &mut Ui,
    ch: ChannelId,
    settings: &mut AppSettings,
    devices: &DeviceSnapshot,
    processes: &[RunningProcessInfo],
    meters: &MeterSnapshot,
    ui_state: &mut MixerUiState,
    pending_move: &mut Option<(ChannelId, String)>,
    pending_remove: &mut Option<(ChannelId, String)>,
) -> MixerChange {
    let mut change = MixerChange::default();
    let accent = channel_accent(ch);
    let streamer_mode = settings.streamer_mode;
    let mut mic_gate_db = settings.mic_noise_gate_db;
    let mut mic_clear_voice = settings.mic_clear_voice;
    let mut mic_boost_db = settings.mic_boost_db;
    let mut mic_cv_strength = settings.mic_clear_voice_strength;
    let mut mic_low_latency = settings.mic_low_latency;
    let mut test_live_mix = settings.test_live_mix;
    let mut mic_dsp_changed = false;
    let app_vols_snapshot = settings.app_volumes.clone();
    let wp_custom_vol_count: usize = settings
        .watch_party_devices
        .values()
        .map(|d| d.app_volumes.len())
        .sum();
    let mut pending_app_vol_updates: Vec<(String, f32)> = Vec::new();
    let mut pending_reset_all_app_vols = false;
    let cfg = settings.channel_mut(ch);

    // Channel Header with vector icon + Per-App Vol toggle
    ui.horizontal(|ui| {
        draw_channel_vector_icon(ui, ch, accent);
        ui.label(
            RichText::new(ch.label())
                .strong()
                .size(14.0)
                .color(Color32::WHITE),
        );
        if let Some(idx) = ch_slider_idx(ch) {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let active = ui_state.show_all_app_sliders[idx] || ui_state.expand_all_app_sliders;
                let fill = if active {
                    accent
                } else {
                    Color32::from_rgb(40, 46, 58)
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Per-App Vol")
                                .size(9.5)
                                .strong()
                                .color(Color32::WHITE),
                        )
                        .fill(fill)
                        .min_size(Vec2::new(62.0, 17.0)),
                    )
                    .on_hover_text("Toggle inline 0%-100% volume sliders for all apps in this channel")
                    .clicked()
                {
                    let next = !active;
                    ui_state.show_all_app_sliders[idx] = next;
                    if !next {
                        ui_state.expand_all_app_sliders = false;
                    }
                }
            });
        }
    });
    ui.add_space(6.0);

    // EQ Preset Dropdown
    let eq_label = cfg.eq.preset.label();
    egui::ComboBox::from_id_salt(("eq_preset", ch))
        .width(ui.available_width())
        .selected_text(eq_label)
        .show_ui(ui, |ui| {
            for preset in EqPreset::ALL {
                if ui
                    .selectable_value(&mut cfg.eq.preset, preset, preset.label())
                    .changed()
                {
                    change.any_changed = true;
                }
            }
        });

    ui.add_space(4.0);

    // Device Selector (includes Watch Party Output (Synced) when Watch Party Mode is ON)
    let filtered_devs: Vec<_> = if ch == ChannelId::Mic {
        devices.capture_devices.iter().collect()
    } else {
        devices
            .render_devices
            .iter()
            .filter(|d| d.kind != DeviceKind::VirtualCable)
            .collect()
    };
    let auto_render_label = devices
        .e_multimedia_default_name
        .as_deref()
        .or_else(|| {
            devices
                .fallback_render_id
                .as_deref()
                .and_then(|id| devices.render_devices.iter().find(|d| d.id == id))
                .map(|d| d.name.as_str())
        })
        .map(|n| format!("Auto ({})", truncate_label(n, 16)))
        .unwrap_or_else(|| "Auto (Default Output)".to_string());

    let selected_dev_name = cfg
        .device_id
        .as_deref()
        .and_then(|id| filtered_devs.iter().find(|d| d.id == id))
        .map(|d| d.name.clone())
        .unwrap_or_else(|| {
            if ch == ChannelId::Mic {
                "Auto (Default Mic)".to_string()
            } else {
                auto_render_label.clone()
            }
        });

    egui::ComboBox::from_id_salt(("dev_sel", ch))
        .width(ui.available_width())
        .selected_text(truncate_label(&selected_dev_name, 20))
        .show_ui(ui, |ui| {
            let auto_lbl = if ch == ChannelId::Mic {
                "Auto (Default Mic)".to_string()
            } else {
                auto_render_label.clone()
            };
            if ui
                .selectable_value(&mut cfg.device_id, None, auto_lbl)
                .changed()
            {
                change.any_changed = true;
            }
            for d in &filtered_devs {
                let label = format_device_label(d);
                if ui
                    .selectable_value(&mut cfg.device_id, Some(d.id.clone()), label)
                    .changed()
                {
                    change.any_changed = true;
                }
            }
        });

    ui.add_space(4.0);

    // Fixed-height 190px routing / MIC Voice DSP region
    let strip_w = ui.available_width();
    ui.allocate_ui_with_layout(
        Vec2::new(strip_w, 190.0),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            if matches!(ch, ChannelId::Game | ChannelId::Chat | ChannelId::Media) {
                let mut add_app: Option<String> = None;
                egui::ComboBox::from_id_salt(("app_sel", ch))
                    .width(ui.available_width())
                    .selected_text("+ Route App...")
                    .show_ui(ui, |ui| {
                        for p in processes.iter().take(25) {
                            if ui.selectable_label(false, &p.name).clicked() {
                                add_app = Some(p.name.clone());
                            }
                        }
                    });
                if let Some(app) = add_app {
                    *pending_move = Some((ch, app));
                }

                ui.add_space(4.0);
                let routed = cfg.effective_apps();
                let drop_frame = Frame::none()
                    .fill(Color32::from_rgb(16, 18, 24))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(36, 40, 50)))
                    .rounding(5.0)
                    .inner_margin(4.0);

                let (drop_resp, dropped) = ui.dnd_drop_zone::<String, ()>(drop_frame, |ui| {
                    ui.set_width(ui.available_width());
                    ScrollArea::vertical()
                        .id_salt(("routed_scroll", ch))
                        .max_height(148.0)
                        .min_scrolled_height(132.0)
                        .show(ui, |ui| {
                            if routed.is_empty() {
                                ui.label(RichText::new("Drop app here").small().weak());
                            } else {
                                let ch_idx = ch_slider_idx(ch).unwrap_or(0);
                                for app in &routed {
                                    let pill_id = ui.make_persistent_id(("ch_app_pill", ch, app));
                                    let lower_app = app.to_lowercase();
                                    let slider_key = format!("top:{}", lower_app);
                                    let mut app_vol = app_vols_snapshot
                                        .get(&lower_app)
                                        .copied()
                                        .unwrap_or(1.0)
                                        .clamp(0.0, 1.0);
                                    let is_expanded = ui_state.expand_all_app_sliders
                                        || ui_state.show_all_app_sliders[ch_idx]
                                        || ui_state.expanded_app_sliders.contains(&slider_key);

                                    Frame::none()
                                        .fill(Color32::from_rgb(30, 35, 45))
                                        .stroke(Stroke::new(
                                            1.5_f32,
                                            if app_vol < 0.999 {
                                                accent
                                            } else {
                                                Color32::from_rgb(95, 110, 135)
                                            },
                                        ))
                                        .rounding(5.0)
                                        .inner_margin(egui::Margin::symmetric(5.0, 2.0))
                                        .show(ui, |ui| {
                                            ui.allocate_ui_with_layout(
                                                Vec2::new(ui.available_width(), 24.0),
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    // Left zone: painted 6-dot grip + app name smoothly draggable
                                                    ui.dnd_drag_source(pill_id, app.clone(), |ui| {
                                                        ui.horizontal(|ui| {
                                                            draw_grip_dots(ui, accent);
                                                            ui.label(
                                                                RichText::new(truncate_label(
                                                                    app, 9,
                                                                ))
                                                                .size(12.5)
                                                                .strong(),
                                                            )
                                                            .on_hover_text(app);
                                                        });
                                                    });

                                                    // Right zone: % | G | C | M | X
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if remove_app_btn(ui) {
                                                                *pending_remove =
                                                                    Some((ch, app.clone()));
                                                            }
                                                            if quick_route_btn(
                                                                ui,
                                                                "M",
                                                                ch == ChannelId::Media,
                                                            ) {
                                                                *pending_move = Some((
                                                                    ChannelId::Media,
                                                                    app.clone(),
                                                                ));
                                                            }
                                                            if quick_route_btn(
                                                                ui,
                                                                "C",
                                                                ch == ChannelId::Chat,
                                                            ) {
                                                                *pending_move = Some((
                                                                    ChannelId::Chat,
                                                                    app.clone(),
                                                                ));
                                                            }
                                                            if quick_route_btn(
                                                                ui,
                                                                "G",
                                                                ch == ChannelId::Game,
                                                            ) {
                                                                *pending_move = Some((
                                                                    ChannelId::Game,
                                                                    app.clone(),
                                                                ));
                                                            }
                                                            if app_vol_badge_btn(
                                                                ui,
                                                                app_vol,
                                                                is_expanded,
                                                                accent,
                                                            ) {
                                                                if is_expanded {
                                                                    ui_state
                                                                        .expanded_app_sliders
                                                                        .remove(&slider_key);
                                                                } else {
                                                                    ui_state
                                                                        .expanded_app_sliders
                                                                        .insert(slider_key.clone());
                                                                }
                                                            }
                                                        },
                                                    );
                                                },
                                            );

                                            if is_expanded {
                                                if let Some(new_vol) = draw_inline_app_vol_slider(
                                                    ui,
                                                    &mut app_vol,
                                                ) {
                                                    pending_app_vol_updates
                                                        .push((lower_app, new_vol));
                                                }
                                            }
                                        });
                                    ui.add_space(2.0);
                                }
                            }
                        });
                });

                if drop_resp.response.dnd_hover_payload::<String>().is_some() {
                    ui.painter().rect_stroke(
                        drop_resp.response.rect,
                        5.0,
                        Stroke::new(1.8_f32, accent),
                    );
                }
                if let Some(app_name) = dropped {
                    *pending_move = Some((ch, (*app_name).clone()));
                }
            } else if ch == ChannelId::Mic {
                Frame::none()
                    .fill(Color32::from_rgb(16, 18, 24))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(36, 40, 50)))
                    .rounding(5.0)
                    .inner_margin(6.0)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(178.0);
                        if ui
                            .checkbox(
                                &mut mic_clear_voice,
                                RichText::new("Clear Voice Filter").small(),
                            )
                            .changed()
                        {
                            if mic_clear_voice {
                                mic_gate_db = -80.0;
                            }
                            mic_dsp_changed = true;
                        }
                        if mic_clear_voice {
                            let mut str_pct = (mic_cv_strength * 100.0).clamp(50.0, 100.0);
                            ui.label(
                                RichText::new(format!("Clear Voice Strength: {:.0}%", str_pct))
                                    .small()
                                    .weak(),
                            );
                            if ui
                                .add(Slider::new(&mut str_pct, 50.0..=100.0).show_value(false))
                                .changed()
                            {
                                mic_cv_strength = str_pct / 100.0;
                                mic_dsp_changed = true;
                            }
                        }
                        let gate_txt = if mic_gate_db <= -78.0 {
                            "Gate: Off".to_string()
                        } else {
                            format!("Fan Gate: {:.0} dB", mic_gate_db)
                        };
                        ui.label(RichText::new(gate_txt).small().weak());
                        if ui
                            .add(Slider::new(&mut mic_gate_db, -80.0..=-20.0).show_value(false))
                            .changed()
                        {
                            mic_dsp_changed = true;
                        }
                        ui.label(
                            RichText::new(format!("Mic Boost: +{:.0} dB", mic_boost_db))
                                .small()
                                .weak(),
                        );
                        if ui
                            .add(Slider::new(&mut mic_boost_db, 0.0..=24.0).show_value(false))
                            .changed()
                        {
                            mic_dsp_changed = true;
                        }

                        // Pre-Gate / Post-DSP Mic Level Meter (-60 dB to 0 dB, green target -12 to -6 dB)
                        let pre_db = if meters.mic_pre_gate > 0.0001 {
                            (20.0 * meters.mic_pre_gate.log10()).clamp(-60.0, 0.0)
                        } else {
                            -60.0
                        };
                        let norm = ((pre_db + 60.0) / 60.0).clamp(0.0, 1.0);
                        let (m_rect, _) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), 8.0),
                            Sense::hover(),
                        );
                        let p = ui.painter();
                        p.rect_filled(m_rect, 3.0, Color32::from_rgb(12, 14, 20));
                        if norm > 0.01 {
                            let fill_w = m_rect.width() * norm;
                            let fill_rect = Rect::from_min_size(
                                m_rect.min,
                                Vec2::new(fill_w, m_rect.height()),
                            );
                            let col = if pre_db > -3.0 {
                                Color32::from_rgb(239, 68, 68)
                            } else if pre_db >= -18.0 {
                                Color32::from_rgb(34, 197, 94)
                            } else {
                                Color32::from_rgb(56, 189, 248)
                            };
                            p.rect_filled(fill_rect, 3.0, col);
                        }

                        ui.add_space(3.0);
                        let buf_txt = if mic_low_latency {
                            "Low-Latency (15ms)"
                        } else {
                            "Broadcast (40ms, Zero-Stutter)"
                        };
                        if ui
                            .add_sized(
                                Vec2::new(ui.available_width(), 19.0),
                                egui::Button::new(
                                    RichText::new(buf_txt).size(10.5).color(Color32::WHITE),
                                )
                                .fill(Color32::from_rgb(34, 42, 56)),
                            )
                            .on_hover_text("Click to switch between Broadcast (40ms zero-stutter) and Low-Latency (15ms)")
                            .clicked()
                        {
                            mic_low_latency = !mic_low_latency;
                            mic_dsp_changed = true;
                        }

                        ui.add_space(3.0);
                        let mon_fill = if test_live_mix {
                            Color32::from_rgb(200, 110, 20)
                        } else {
                            Color32::from_rgb(38, 46, 62)
                        };
                        let mon_txt = if test_live_mix {
                            "MONITORING LIVE MIX"
                        } else {
                            "Test Mic/Live"
                        };
                        if ui
                            .add_sized(
                                Vec2::new(ui.available_width(), 20.0),
                                egui::Button::new(
                                    RichText::new(mon_txt).size(11.0).strong().color(Color32::WHITE),
                                )
                                .fill(mon_fill),
                            )
                            .on_hover_text("Temporarily hear the final CABLE Input mix (Mic + LIVE + Soundboard) in your Auto headphones")
                            .clicked()
                        {
                            test_live_mix = !test_live_mix;
                            mic_dsp_changed = true;
                        }
                    });
            } else {
                Frame::none()
                    .fill(Color32::from_rgb(16, 18, 24))
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(36, 40, 50)))
                    .rounding(5.0)
                    .inner_margin(8.0)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_min_height(174.0);
                        ui.label(
                            RichText::new("PER-APP CONTROLS")
                                .small()
                                .strong()
                                .color(accent),
                        );
                        ui.add_space(6.0);
                        let exp_lbl = if ui_state.expand_all_app_sliders {
                            "Collapse All App Sliders"
                        } else {
                            "Expand All App Sliders"
                        };
                        let exp_fill = if ui_state.expand_all_app_sliders {
                            accent
                        } else {
                            Color32::from_rgb(40, 48, 62)
                        };
                        if ui
                            .add_sized(
                                Vec2::new(ui.available_width(), 26.0),
                                egui::Button::new(
                                    RichText::new(exp_lbl)
                                        .size(11.0)
                                        .strong()
                                        .color(Color32::WHITE),
                                )
                                .fill(exp_fill),
                            )
                            .on_hover_text("Reveal or collapse every per-app volume slider across GAME, CHAT, MEDIA, and Watch Party")
                            .clicked()
                        {
                            let next = !ui_state.expand_all_app_sliders;
                            ui_state.expand_all_app_sliders = next;
                            ui_state.show_all_app_sliders = [next; 3];
                            if !next {
                                ui_state.expanded_app_sliders.clear();
                            }
                        }

                        ui.add_space(6.0);
                        let custom_count = app_vols_snapshot.len() + wp_custom_vol_count;
                        let reset_fill = if custom_count > 0 {
                            Color32::from_rgb(185, 95, 25)
                        } else {
                            Color32::from_rgb(36, 42, 54)
                        };
                        if ui
                            .add_sized(
                                Vec2::new(ui.available_width(), 24.0),
                                egui::Button::new(
                                    RichText::new("Reset App Vols (100%)")
                                        .size(11.0)
                                        .color(Color32::WHITE),
                                )
                                .fill(reset_fill),
                            )
                            .on_hover_text("Reset all individual app volume sliders back to 100%")
                            .clicked()
                        {
                            pending_reset_all_app_vols = true;
                        }

                        ui.add_space(8.0);
                        let summary = if custom_count > 0 {
                            format!("{} app(s) tuned below 100%.", custom_count)
                        } else {
                            "All apps at 100% (group faders active).".to_string()
                        };
                        ui.label(RichText::new(summary).small().weak());
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("Click any % badge on an app pill to expand its 0%-100% slider.")
                                .small()
                                .weak(),
                        );
                    });
            }
        },
    );

    if pending_reset_all_app_vols {
        settings.reset_all_app_volumes();
        change.any_changed = true;
    }
    for (app_key, new_vol) in pending_app_vol_updates {
        settings.set_app_volume(&app_key, new_vol);
        change.any_changed = true;
    }

    if mic_dsp_changed {
        settings.mic_noise_gate_db = mic_gate_db;
        settings.mic_clear_voice = mic_clear_voice;
        settings.mic_boost_db = mic_boost_db;
        settings.mic_clear_voice_strength = mic_cv_strength;
        settings.mic_low_latency = mic_low_latency;
        settings.test_live_mix = test_live_mix;
        change.any_changed = true;
    }
    let cfg = settings.channel_mut(ch);

    ui.add_space(6.0);

    let peak = match ch {
        ChannelId::Master => meters.master,
        ChannelId::Game => meters.game,
        ChannelId::Chat => meters.chat,
        ChannelId::Media => meters.media,
        ChannelId::Mic => meters.mic,
    };

    // Custom-painted GPU faders across ALL 5 columns
    if !streamer_mode {
        ui.vertical_centered(|ui| {
            let hear_lbl = ui.label(RichText::new("HEAR").small().weak());
            if ch == ChannelId::Master {
                hear_lbl.on_hover_text(
                    "Master ceiling multiplier for all channels (keep at 100% for full Windows volume range)",
                );
            }
            let mut val = cfg.personal_volume.clamp(0.0, 1.0);
            let fader_scope = ui.scope(|ui| draw_sonar_fader(ui, &mut val, peak, accent, cfg.muted));
            if ch == ChannelId::Master {
                fader_scope.response.on_hover_text(
                    "Master ceiling multiplier for all channels (keep at 100% for full Windows volume range)",
                );
            }
            if fader_scope.inner {
                cfg.personal_volume = val;
                change.any_changed = true;
            }
            ui.label(
                RichText::new(format!("{:.0}%", cfg.personal_volume * 100.0))
                    .strong()
                    .color(Color32::from_rgb(210, 215, 225)),
            );
        });
    } else {
        ui.columns(2, |cols| {
            cols[0].vertical_centered(|ui| {
                let hear_lbl = ui.label(RichText::new("HEAR").small().weak());
                if ch == ChannelId::Master {
                    hear_lbl.on_hover_text(
                        "Master ceiling multiplier for all channels (keep at 100% for full Windows volume range)",
                    );
                }
                let mut val = cfg.personal_volume.clamp(0.0, 1.0);
                let fader_scope =
                    ui.scope(|ui| draw_sonar_fader(ui, &mut val, peak, accent, cfg.muted));
                if ch == ChannelId::Master {
                    fader_scope.response.on_hover_text(
                        "Master ceiling multiplier for all channels (keep at 100% for full Windows volume range)",
                    );
                }
                if fader_scope.inner {
                    cfg.personal_volume = val;
                    change.any_changed = true;
                }
                ui.label(RichText::new(format!("{:.0}%", cfg.personal_volume * 100.0)).small());
            });

            cols[1].vertical_centered(|ui| {
                ui.label(RichText::new("CHAT").small().weak());
                let mut sval = cfg.stream_volume.clamp(0.0, 1.0);
                let stream_peak = if ch == ChannelId::Media {
                    meters.media_stream
                } else {
                    peak
                };
                if draw_sonar_fader(ui, &mut sval, stream_peak, accent, cfg.stream_muted) {
                    cfg.stream_volume = sval;
                    change.any_changed = true;
                }
                ui.label(RichText::new(format!("{:.0}%", cfg.stream_volume * 100.0)).small());
            });
        });
    }

    ui.add_space(4.0);

    // Dual independent Mute/Unmute toggle buttons directly under the slider region
    ui.columns(2, |cols| {
        if draw_mute_button(&mut cols[0], "MUTED", "HEAR", &mut cfg.muted) {
            change.any_changed = true;
        }
        if draw_mute_button(&mut cols[1], "S-MUTE", "LIVE", &mut cfg.stream_muted) {
            change.any_changed = true;
        }
    });

    change
}

fn app_vol_badge_btn(ui: &mut Ui, vol: f32, expanded: bool, accent: Color32) -> bool {
    let pct = (vol * 100.0).round() as i32;
    let fill = if vol <= 0.005 {
        Color32::from_rgb(170, 45, 55)
    } else if vol < 0.999 || expanded {
        Color32::from_rgba_unmultiplied(accent.r(), accent.g(), accent.b(), 195)
    } else {
        Color32::from_rgb(44, 52, 66)
    };
    ui.add(
        egui::Button::new(
            RichText::new(format!("{}%", pct))
                .size(9.5)
                .strong()
                .color(Color32::WHITE),
        )
        .fill(fill)
        .min_size(Vec2::new(30.0, 15.0)),
    )
    .on_hover_text("Click to adjust this app's individual volume")
    .clicked()
}

fn draw_inline_app_vol_slider(ui: &mut Ui, vol: &mut f32) -> Option<f32> {
    let mut updated: Option<f32> = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        let is_zero = *vol <= 0.005;
        let mute_fill = if is_zero {
            Color32::from_rgb(185, 45, 55)
        } else {
            Color32::from_rgb(44, 50, 62)
        };
        if ui
            .add(
                egui::Button::new(
                    RichText::new(if is_zero { "0%" } else { "M" })
                        .size(9.0)
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(mute_fill)
                .min_size(Vec2::new(18.0, 16.0)),
            )
            .on_hover_text(if is_zero {
                "Restore app volume to 100%"
            } else {
                "Mute this app (0%)"
            })
            .clicked()
        {
            let next = if is_zero { 1.0 } else { 0.0 };
            *vol = next;
            updated = Some(next);
        }

        let mut pct = (*vol * 100.0).clamp(0.0, 100.0);
        let slider_w = (ui.available_width() - 34.0).max(40.0);
        let resp = ui.add_sized(
            Vec2::new(slider_w, 16.0),
            Slider::new(&mut pct, 0.0..=100.0).show_value(false),
        );
        if resp.double_clicked() {
            *vol = 1.0;
            updated = Some(1.0);
        } else if resp.changed() {
            let next = (pct / 100.0).clamp(0.0, 1.0);
            *vol = next;
            updated = Some(next);
        }

        if ui
            .add(
                egui::Button::new(
                    RichText::new("100")
                        .size(9.0)
                        .color(Color32::from_rgb(205, 215, 230)),
                )
                .fill(Color32::from_rgb(38, 44, 56))
                .min_size(Vec2::new(26.0, 16.0)),
            )
            .on_hover_text("Reset to 100% (or double-click slider)")
            .clicked()
        {
            *vol = 1.0;
            updated = Some(1.0);
        }
    });
    updated
}

fn quick_route_btn(ui: &mut Ui, label: &str, active: bool) -> bool {
    let fill = if active {
        Color32::from_rgb(255, 106, 0)
    } else {
        Color32::from_rgb(38, 44, 56)
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(9.0).strong().color(Color32::WHITE))
            .fill(fill)
            .min_size(Vec2::new(14.0, 14.0)),
    )
    .clicked()
}

fn remove_app_btn(ui: &mut Ui) -> bool {
    ui.add(
        egui::Button::new(RichText::new("X").size(11.0).strong().color(Color32::WHITE))
            .fill(Color32::from_rgb(175, 45, 52))
            .min_size(Vec2::new(22.0, 22.0)),
    )
    .on_hover_text("Unroute app from this channel")
    .clicked()
}

fn draw_mute_button(
    ui: &mut Ui,
    muted_label: &str,
    live_label: &str,
    muted: &mut bool,
) -> bool {
    let fill = if *muted {
        Color32::from_rgb(195, 45, 55)
    } else {
        Color32::from_rgb(42, 48, 60)
    };
    let text = if *muted { muted_label } else { live_label };
    if ui
        .add_sized(
            Vec2::new(ui.available_width(), 24.0),
            egui::Button::new(RichText::new(text).small().strong().color(Color32::WHITE))
                .fill(fill),
        )
        .clicked()
    {
        *muted = !*muted;
        true
    } else {
        false
    }
}

fn draw_friend_bottom_deck(
    ui: &mut Ui,
    settings: &mut AppSettings,
    devices: &DeviceSnapshot,
    active_audio_apps: &[ActiveAudioApp],
    ui_state: &mut MixerUiState,
) -> bool {
    let mut changed = false;

    let live_apps: Vec<String> = {
        let mut set = BTreeSet::new();
        for a in active_audio_apps {
            if !is_system_noise_exe(&a.process_name) {
                set.insert(a.process_name.clone());
            }
        }
        set.into_iter().collect()
    };

    let is_hfp = |name: &str| {
        let l = name.to_lowercase();
        l.contains("hands-free") || l.contains("hfp") || l.contains("ag audio")
    };
    let physical_devs: Vec<_> = devices
        .render_devices
        .iter()
        .filter(|d| d.kind != DeviceKind::VirtualCable && !is_hfp(&d.name))
        .collect();

    let top_dev_id = top_deck_output_device_id(settings, devices).map(|s| s.to_string());

    Frame::none()
        .fill(Color32::from_rgb(19, 24, 33))
        .stroke(Stroke::new(1.5_f32, Color32::from_rgb(56, 189, 248)))
        .rounding(8.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("WATCH PARTY DEVICE DECK")
                        .strong()
                        .size(14.5)
                        .color(Color32::from_rgb(56, 189, 248)),
                );
                draw_inline_help_badge(
                    ui,
                    ui_state,
                    "friend_device",
                    "All connected physical devices are listed below (default OFF). Toggle a device ON to stream.",
                );
                ui.label(
                    RichText::new("(All physical devices auto-listed — toggle ON to stream)")
                        .small()
                        .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .checkbox(
                            &mut settings.watch_party_gaming_priority,
                            RichText::new("Zero-Delay Gaming Priority (<10ms)")
                                .small()
                                .strong(),
                        )
                        .changed()
                    {
                        changed = true;
                    }
                });
            });

            if ui_state.open_help_key == Some("friend_device") {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Toggle Enable Device ON for any speakers/headphones you want to stream to. Leave Per-App Routing OFF to mirror all live audio, or turn it ON to deselect specific apps.")
                        .small()
                        .color(Color32::from_rgb(180, 210, 240)),
                );
            }

            ui.add_space(8.0);

            if physical_devs.is_empty() {
                ui.label(
                    RichText::new("No physical playback devices detected.")
                        .size(13.0)
                        .weak(),
                );
            }

            for dev in physical_devs {
                ui.push_id(&dev.id, |ui| {
                    let mut entry = settings
                        .watch_party_devices
                        .get(&dev.id)
                        .cloned()
                        .unwrap_or_default();
                    let mut entry_changed = false;

                    Frame::none()
                        .fill(Color32::from_rgb(24, 27, 34))
                        .stroke(Stroke::new(
                            1.5_f32,
                            if entry.included {
                                Color32::from_rgb(56, 189, 248)
                            } else {
                                Color32::from_rgb(52, 58, 72)
                            },
                        ))
                        .rounding(8.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            // Top Row: Per-Device Enable Toggle + Device Name + Volume + EQ Preset
                            ui.horizontal_wrapped(|ui| {
                                let mut want_included = entry.included;
                                let toggle_lbl = if entry.included {
                                    RichText::new(format!("ON  |  {}", format_device_label(dev)))
                                        .strong()
                                        .size(13.5)
                                        .color(Color32::from_rgb(34, 197, 94))
                                } else {
                                    RichText::new(format!("OFF |  {}", format_device_label(dev)))
                                        .strong()
                                        .size(13.5)
                                        .color(Color32::from_rgb(165, 175, 190))
                                };
                                if ui.checkbox(&mut want_included, toggle_lbl).changed() {
                                    if want_included && top_dev_id.as_deref() == Some(dev.id.as_str()) {
                                        ui_state.pending_echo_caution =
                                            Some(PendingEchoCaution::EnableWatchPartyDevice {
                                                device_id: dev.id.clone(),
                                            });
                                    } else {
                                        entry.included = want_included;
                                        entry_changed = true;
                                    }
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        egui::ComboBox::from_id_salt(("wp_eq", &dev.id))
                                            .width(135.0)
                                            .selected_text(entry.eq_preset.label())
                                            .show_ui(ui, |ui| {
                                                for preset in EqPreset::ALL {
                                                    if ui
                                                        .selectable_value(
                                                            &mut entry.eq_preset,
                                                            preset,
                                                            preset.label(),
                                                        )
                                                        .changed()
                                                    {
                                                        entry_changed = true;
                                                    }
                                                }
                                            });
                                        ui.label(RichText::new("EQ:").small().weak());

                                        let mut pct = (entry.volume * 100.0).clamp(0.0, 100.0);
                                        ui.label(
                                            RichText::new(format!("{:.0}%", pct))
                                                .small()
                                                .strong(),
                                        );
                                        if ui
                                            .add(
                                                Slider::new(&mut pct, 0.0..=100.0)
                                                    .show_value(false),
                                            )
                                            .changed()
                                        {
                                            entry.volume = pct / 100.0;
                                            entry_changed = true;
                                        }
                                        ui.label(RichText::new("Vol:").small().weak());
                                    },
                                );
                            });

                            if entry.included {
                                ui.add_space(6.0);
                                ui.separator();
                                ui.add_space(4.0);

                                // Toggle 2: Per-App Routing (OFF = All Media / Mirror, ON = Opt-Out)
                                ui.horizontal_wrapped(|ui| {
                                    let par_lbl = if entry.per_app_routing {
                                        RichText::new("Per-App Routing: ON")
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(56, 189, 248))
                                    } else {
                                        RichText::new("Per-App Routing: OFF (All Media / Mirror Mode — streaming all live audio)")
                                            .small()
                                            .strong()
                                            .color(Color32::from_rgb(34, 197, 94))
                                    };
                                    if ui.checkbox(&mut entry.per_app_routing, par_lbl).changed() {
                                        entry_changed = true;
                                    }
                                    if entry.per_app_routing {
                                        ui.label(
                                            RichText::new("(Green [ON] = Streaming | Grey [X] = Excluded — click to toggle)")
                                                .small()
                                                .weak(),
                                        );
                                    }
                                });

                                if entry.per_app_routing {
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        if live_apps.is_empty() {
                                            ui.label(
                                                RichText::new("No live sound-making apps detected right now.")
                                                    .small()
                                                    .weak(),
                                            );
                                        } else {
                                            for app in &live_apps {
                                                let is_excluded = entry
                                                    .excluded_apps
                                                    .iter()
                                                    .any(|e| e.eq_ignore_ascii_case(app));
                                                let mut checked = !is_excluded;
                                                let pill_fill = if checked {
                                                    Color32::from_rgb(18, 88, 62)
                                                } else {
                                                    Color32::from_rgb(28, 31, 38)
                                                };
                                                let pill_stroke = if checked {
                                                    Color32::from_rgb(34, 211, 153)
                                                } else {
                                                    Color32::from_rgb(65, 70, 82)
                                                };
                                                let pill_text = if checked {
                                                    RichText::new(format!("[ON] {}", app))
                                                        .size(13.0)
                                                        .strong()
                                                        .color(Color32::from_rgb(220, 255, 240))
                                                } else {
                                                    RichText::new(format!("[X] {}", app))
                                                        .size(13.0)
                                                        .color(Color32::from_rgb(130, 138, 152))
                                                };
                                                let wp_key =
                                                    format!("wp:{}:{}", dev.id, app.to_lowercase());
                                                let mut wp_app_vol = entry.app_volume(app);
                                                let wp_expanded = checked
                                                    && (ui_state.expand_all_app_sliders
                                                        || ui_state
                                                            .expanded_app_sliders
                                                            .contains(&wp_key));
                                                Frame::none()
                                                    .fill(pill_fill)
                                                    .stroke(Stroke::new(1.4_f32, pill_stroke))
                                                    .rounding(5.0)
                                                    .inner_margin(egui::Margin::symmetric(8.0, 3.0))
                                                    .show(ui, |ui| {
                                                        ui.horizontal(|ui| {
                                                            if ui.checkbox(&mut checked, pill_text).changed() {
                                                                if checked {
                                                                    entry.excluded_apps.retain(|e| {
                                                                        !e.eq_ignore_ascii_case(app)
                                                                    });
                                                                } else {
                                                                    entry
                                                                        .excluded_apps
                                                                        .insert(app.clone());
                                                                }
                                                                entry_changed = true;
                                                            }
                                                            if checked
                                                                && app_vol_badge_btn(
                                                                    ui,
                                                                    wp_app_vol,
                                                                    wp_expanded,
                                                                    Color32::from_rgb(56, 189, 248),
                                                                )
                                                            {
                                                                if wp_expanded {
                                                                    ui_state
                                                                        .expanded_app_sliders
                                                                        .remove(&wp_key);
                                                                } else {
                                                                    ui_state
                                                                        .expanded_app_sliders
                                                                        .insert(wp_key.clone());
                                                                }
                                                            }
                                                        });
                                                        if wp_expanded {
                                                            ui.allocate_ui(
                                                                Vec2::new(150.0, 18.0),
                                                                |ui| {
                                                                    if let Some(new_vol) =
                                                                        draw_inline_app_vol_slider(
                                                                            ui,
                                                                            &mut wp_app_vol,
                                                                        )
                                                                    {
                                                                        entry.set_app_volume(
                                                                            app, new_vol,
                                                                        );
                                                                        entry_changed = true;
                                                                    }
                                                                },
                                                            );
                                                        }
                                                    });
                                            }
                                        }
                                    });
                                }
                            }
                        });

                    if entry_changed {
                        settings.watch_party_devices.insert(dev.id.clone(), entry);
                        changed = true;
                    }
                });
                ui.add_space(6.0);
            }
        });

    changed
}

fn is_app_in_any_mixer_channel(settings: &AppSettings, app: &str) -> bool {
    for ch in [ChannelId::Game, ChannelId::Chat, ChannelId::Media] {
        if settings
            .channel(ch)
            .effective_apps()
            .iter()
            .any(|a| a.eq_ignore_ascii_case(app))
        {
            return true;
        }
    }
    false
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
