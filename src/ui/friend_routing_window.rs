use crate::device_watchdog::{DeviceKind, DeviceSnapshot};
use crate::process_loopback::{RunningProcessInfo, KNOWN_AUDIO_APPS};
use crate::settings::{AppSettings, EqPreset, FriendRoutingRule};
use egui::{Color32, Context, RichText, Slider, ViewportBuilder, ViewportId};
use std::collections::BTreeSet;

/// Opens a separate floating `egui` viewport window ONLY when `Per-Friend Routing` Toggle is ON.
/// Lists connected headphones/earbuds as cards where each card picks which specific app(s)
/// stream exclusively to that headphone with its own volume slider and EQ preset.
pub fn show_friend_routing_window(
    ctx: &Context,
    settings: &mut AppSettings,
    devices: &DeviceSnapshot,
    processes: &[RunningProcessInfo],
) -> bool {
    let mut changed = false;
    let viewport_id = ViewportId::from_hash_of("lightmix_friend_routing_viewport");

    let builder = ViewportBuilder::default()
        .with_title("LightMix-GG — Per-Friend App Routing")
        .with_inner_size([620.0, 460.0])
        .with_min_inner_size([480.0, 320.0]);

    ctx.show_viewport_immediate(viewport_id, builder, |ctx, _class| {
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            settings.per_friend_routing = false;
            changed = true;
            return;
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.label(
                RichText::new("🎧 Per-Friend App Router")
                    .strong()
                    .size(16.0)
                    .color(Color32::from_rgb(34, 197, 94)),
            );
            ui.label(
                RichText::new("Select which app(s) stream exclusively to each connected headphone/earbud.")
                    .weak()
                    .small(),
            );
            ui.add_space(8.0);

            // Build candidate app list (known apps + running processes)
            let mut app_names = BTreeSet::new();
            for &known in KNOWN_AUDIO_APPS {
                app_names.insert(known.to_string());
            }
            for p in processes.iter().take(15) {
                app_names.insert(p.name.clone());
            }

            egui::ScrollArea::vertical().show(ui, |ui| {
                for dev in &devices.render_devices {
                    if dev.kind == DeviceKind::VirtualCable {
                        continue;
                    }
                    let rule = settings
                        .friend_routing
                        .entry(dev.id.clone())
                        .or_insert_with(FriendRoutingRule::default);

                    ui.push_id(&dev.id, |ui| {
                    egui::Frame::none()
                        .fill(Color32::from_rgb(24, 28, 36))
                        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(48, 54, 68)))
                        .rounding(8.0)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut rule.enabled, RichText::new(&dev.name).strong()).changed() {
                                    changed = true;
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    egui::ComboBox::from_id_salt(("friend_eq", &dev.id))
                                        .selected_text(rule.eq_preset.label())
                                        .show_ui(ui, |ui| {
                                            for preset in EqPreset::ALL {
                                                if ui
                                                    .selectable_value(&mut rule.eq_preset, preset, preset.label())
                                                    .changed()
                                                {
                                                    changed = true;
                                                }
                                            }
                                        });
                                    ui.label(RichText::new("EQ:").small().weak());
                                });
                            });

                            ui.horizontal(|ui| {
                                let mut pct = rule.volume * 100.0;
                                ui.label(RichText::new("Volume:").small());
                                if ui
                                    .add(Slider::new(&mut pct, 0.0..=150.0).show_value(false))
                                    .changed()
                                {
                                    rule.volume = pct / 100.0;
                                    changed = true;
                                }
                                ui.label(RichText::new(format!("{:.0}%", pct)).small());
                            });

                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                for app in &app_names {
                                    let mut checked = rule.apps.iter().any(|a| a.eq_ignore_ascii_case(app));
                                    if ui.checkbox(&mut checked, app).changed() {
                                        if checked {
                                            rule.apps.push(app.clone());
                                        } else {
                                            rule.apps.retain(|a| !a.eq_ignore_ascii_case(app));
                                        }
                                        changed = true;
                                    }
                                }
                            });
                        });
                    });
                    ui.add_space(6.0);
                }
            });
        });
    });

    changed
}
