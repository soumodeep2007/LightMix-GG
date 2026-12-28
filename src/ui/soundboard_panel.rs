use crate::settings::{AppSettings, SoundboardModifier, SoundboardTriggerKey};
use egui::{Color32, Frame, RichText, ScrollArea, Slider, Stroke, TextEdit, Ui, Vec2};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Default)]
pub struct SoundboardUiState {
    pending_browse_result: Arc<Mutex<Option<(usize, String)>>>,
}

pub struct SoundboardChange {
    pub any_changed: bool,
    pub hotkeys_changed: bool,
    pub trigger_slot: Option<usize>,
    pub stop_all: bool,
}

pub fn draw_soundboard_panel(
    ui: &mut Ui,
    settings: &mut AppSettings,
    active_clips: usize,
    sb_state: &SoundboardUiState,
) -> SoundboardChange {
    let mut change = SoundboardChange {
        any_changed: false,
        hotkeys_changed: false,
        trigger_slot: None,
        stop_all: false,
    };

    if let Ok(mut guard) = sb_state.pending_browse_result.try_lock() {
        if let Some((idx, path)) = guard.take() {
            if let Some(slot) = settings.soundboard_slots.get_mut(idx) {
                slot.path = Some(path);
                change.any_changed = true;
            }
        }
    }

    // Top control bar: Title, Modifier selector, Master Volume, Stop All
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new("Soundboard (20 Compact Slots)")
                .strong()
                .size(16.0)
                .color(Color32::from_rgb(255, 106, 0)),
        );
        ui.separator();

        ui.label(RichText::new("Modifier:").small());
        egui::ComboBox::from_id_salt("sb_modifier_combo")
            .width(95.0)
            .selected_text(settings.soundboard_modifier.label())
            .show_ui(ui, |ui| {
                for m in SoundboardModifier::ALL {
                    if ui
                        .selectable_value(&mut settings.soundboard_modifier, m, m.label())
                        .changed()
                    {
                        change.any_changed = true;
                        change.hotkeys_changed = true;
                    }
                }
            });

        ui.separator();
        ui.label(RichText::new("Master:").small());
        let mut mpct = (settings.soundboard_master_volume * 100.0).clamp(0.0, 100.0);
        if ui
            .add(Slider::new(&mut mpct, 0.0..=100.0).show_value(false))
            .changed()
        {
            settings.soundboard_master_volume = mpct / 100.0;
            change.any_changed = true;
        }
        ui.label(RichText::new(format!("{:.0}%", mpct)).small());

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui
                .add(
                    egui::Button::new(
                        RichText::new("Stop All (Ctrl+Alt+S)")
                            .small()
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(Color32::from_rgb(190, 45, 55)),
                )
                .clicked()
            {
                change.stop_all = true;
            }
            ui.label(
                RichText::new(format!("Active: {}", active_clips))
                    .small()
                    .weak(),
            );
        });
    });

    ui.add_space(6.0);

    let avail_w = ui.available_width();
    let col_w = ((avail_w - 16.0) / 2.0).max(320.0);

    ScrollArea::vertical()
        .id_salt("sb_20_slots_scroll")
        .show(ui, |ui| {
            egui::Grid::new("sb_20_grid")
                .num_columns(2)
                .spacing(Vec2::new(10.0, 8.0))
                .show(ui, |ui| {
                    for idx in 0..20 {
                        let slot = &mut settings.soundboard_slots[idx];
                        ui.allocate_ui_with_layout(
                            Vec2::new(col_w, 72.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                Frame::none()
                                    .fill(Color32::from_rgb(24, 27, 34))
                                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(45, 50, 62)))
                                    .rounding(6.0)
                                    .inner_margin(6.0)
                                    .show(ui, |ui| {
                                        ui.set_width(col_w - 14.0);
                                        ui.horizontal(|ui| {
                                            if ui
                                                .add(
                                                    TextEdit::singleline(&mut slot.name)
                                                        .desired_width(115.0),
                                                )
                                                .changed()
                                            {
                                                change.any_changed = true;
                                            }

                                            egui::ComboBox::from_id_salt(("sb_key", idx))
                                                .width(68.0)
                                                .selected_text(slot.trigger_key.label())
                                                .show_ui(ui, |ui| {
                                                    for k in SoundboardTriggerKey::ALL {
                                                        if ui
                                                            .selectable_value(
                                                                &mut slot.trigger_key,
                                                                k,
                                                                k.label(),
                                                            )
                                                            .changed()
                                                        {
                                                            change.any_changed = true;
                                                            change.hotkeys_changed = true;
                                                        }
                                                    }
                                                });

                                            let mut vol_pct =
                                                (slot.volume * 100.0).clamp(0.0, 100.0);
                                            if ui
                                                .add(
                                                    Slider::new(&mut vol_pct, 0.0..=100.0)
                                                        .show_value(false),
                                                )
                                                .changed()
                                            {
                                                slot.volume = vol_pct / 100.0;
                                                change.any_changed = true;
                                            }

                                            let can_play = slot.path.is_some();
                                            if ui
                                                .add_enabled(
                                                    can_play,
                                                    egui::Button::new(
                                                        RichText::new("Play")
                                                            .small()
                                                            .strong()
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(Color32::from_rgb(34, 150, 90)),
                                                )
                                                .clicked()
                                            {
                                                change.trigger_slot = Some(idx);
                                            }
                                        });

                                        ui.horizontal(|ui| {
                                            let mut path_str = slot.path.clone().unwrap_or_default();
                                            if ui
                                                .add(
                                                    TextEdit::singleline(&mut path_str)
                                                        .hint_text("Paste MP3/WAV/OGG path...")
                                                        .desired_width((col_w - 92.0).max(120.0)),
                                                )
                                                .changed()
                                            {
                                                let trimmed = path_str.trim().trim_matches('"');
                                                slot.path = if trimmed.is_empty() {
                                                    None
                                                } else {
                                                    Some(trimmed.to_string())
                                                };
                                                change.any_changed = true;
                                            }

                                            if ui
                                                .small_button("...")
                                                .on_hover_text("Browse audio file")
                                                .clicked()
                                            {
                                                let pending =
                                                    Arc::clone(&sb_state.pending_browse_result);
                                                let ctx = ui.ctx().clone();
                                                thread::spawn(move || {
                                                    if let Some(picked) = open_audio_file_dialog() {
                                                        if let Ok(mut g) = pending.lock() {
                                                            *g = Some((idx, picked));
                                                        }
                                                        ctx.request_repaint();
                                                    }
                                                });
                                            }

                                            if ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new("X")
                                                            .small()
                                                            .color(Color32::WHITE),
                                                    )
                                                    .fill(Color32::from_rgb(130, 45, 50)),
                                                )
                                                .on_hover_text("Clear slot")
                                                .clicked()
                                            {
                                                slot.path = None;
                                                change.any_changed = true;
                                            }
                                        });
                                    });
                            },
                        );

                        if idx % 2 == 1 {
                            ui.end_row();
                        }
                    }
                });
        });

    change
}

fn open_audio_file_dialog() -> Option<String> {
    let script = "Add-Type -AssemblyName System.Windows.Forms; $d = New-Object System.Windows.Forms.OpenFileDialog; $d.Filter = 'Audio Files (*.mp3;*.wav;*.ogg)|*.mp3;*.wav;*.ogg|All Files (*.*)|*.*'; if ($d.ShowDialog() -eq 'OK') { Write-Output $d.FileName }";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-STA", "-Command", script])
        .output()
        .ok()?;
    let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if path.is_empty() {
        None
    } else {
        Some(path)
    }
}
