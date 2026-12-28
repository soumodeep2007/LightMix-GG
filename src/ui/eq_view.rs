use crate::dsp_eq::{is_equalizer_apo_installed, resolve_eq_gains};
use crate::settings::{AppSettings, ChannelId, EqPreset, EQ_BAND_FREQS};
use crate::ui::mixer_view::channel_accent;
use egui::{Color32, Pos2, RichText, Slider, Stroke, Ui, Vec2};

pub fn draw_eq_view(ui: &mut Ui, ch: ChannelId, settings: &mut AppSettings) -> bool {
    let mut changed = false;
    let accent = channel_accent(ch);

    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{} — 10-Band Parametric Equalizer", ch.label()))
                .strong()
                .size(16.0)
                .color(accent),
        );

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let apo_installed = is_equalizer_apo_installed();
            let apo_text = if apo_installed {
                "Equalizer APO: Active (Zero-Latency Hardware EQ)"
            } else {
                "Equalizer APO: Not Installed (Internal DSP Active)"
            };
            ui.label(RichText::new(apo_text).small().weak());
        });
    });

    ui.add_space(8.0);

    if ch == ChannelId::Mic {
        ui.horizontal(|ui| {
            if ui
                .checkbox(
                    &mut settings.mic_clear_voice,
                    "Clear Voice Filter (105Hz HPF + 3kHz Presence)",
                )
                .changed()
            {
                changed = true;
            }
            ui.add_space(12.0);
            let gate_label = if settings.mic_noise_gate_db <= -59.5 {
                "Fan Noise Gate: Off".to_string()
            } else {
                format!("Fan Noise Gate: {:.0} dB", settings.mic_noise_gate_db)
            };
            ui.label(gate_label);
            if ui
                .add(Slider::new(&mut settings.mic_noise_gate_db, -60.0..=-25.0).show_value(false))
                .changed()
            {
                changed = true;
            }
        });
        ui.add_space(6.0);
    }

    let cfg = settings.channel_mut(ch);

    ui.horizontal(|ui| {
        ui.label("Preset:");
        egui::ComboBox::from_id_salt(("eq_view_preset", ch))
            .selected_text(cfg.eq.preset.label())
            .show_ui(ui, |ui| {
                for preset in EqPreset::ALL {
                    if ui
                        .selectable_value(&mut cfg.eq.preset, preset, preset.label())
                        .changed()
                    {
                        changed = true;
                    }
                }
            });

        ui.add_space(16.0);
        if ui.button("Reset to Balanced").clicked() {
            cfg.eq.preset = EqPreset::Balanced;
            cfg.eq.custom_bands_db = [0.0; 10];
            cfg.eq.preamp_db = 0.0;
            changed = true;
        }
    });

    ui.add_space(8.0);

    // Visual frequency curve
    let (gains, preamp) = resolve_eq_gains(&cfg.eq);
    draw_eq_curve(ui, &gains, accent);
    ui.add_space(10.0);

    // 10 vertical band sliders + Preamp
    egui::Frame::none()
        .fill(Color32::from_rgb(22, 25, 32))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(42, 47, 58)))
        .rounding(8.0)
        .inner_margin(12.0)
        .show(ui, |ui| {
            ui.columns(11, |cols| {
                // Preamp
                cols[0].vertical_centered(|ui| {
                    ui.label(RichText::new("PRE").strong().small().color(Color32::from_rgb(255, 180, 60)));
                    let mut pre = preamp;
                    if ui
                        .add(Slider::new(&mut pre, -12.0..=6.0).vertical().show_value(false))
                        .changed()
                    {
                        cfg.eq.preset = EqPreset::Custom;
                        cfg.eq.custom_bands_db = gains;
                        cfg.eq.preamp_db = pre;
                        changed = true;
                    }
                    ui.label(RichText::new(format!("{:+.1}dB", pre)).small());
                });

                for (i, &freq) in EQ_BAND_FREQS.iter().enumerate() {
                    cols[i + 1].vertical_centered(|ui| {
                        let label = if freq >= 1000.0 {
                            format!("{:.0}k", freq / 1000.0)
                        } else {
                            format!("{:.0}", freq)
                        };
                        ui.label(RichText::new(label).small().weak());

                        let mut g = gains[i];
                        if ui
                            .add(Slider::new(&mut g, -12.0..=12.0).vertical().show_value(false))
                            .changed()
                        {
                            cfg.eq.preset = EqPreset::Custom;
                            cfg.eq.custom_bands_db = gains;
                            cfg.eq.custom_bands_db[i] = g;
                            cfg.eq.preamp_db = preamp;
                            changed = true;
                        }
                        ui.label(RichText::new(format!("{:+.1}", g)).small());
                    });
                }
            });
        });

    ui.add_space(6.0);
    ui.label(
        RichText::new("Soft Brickwall Limiter (-0.5 dB ceiling) is always active to prevent clipping.")
            .weak()
            .small(),
    );

    changed
}

fn draw_eq_curve(ui: &mut Ui, gains: &[f32; 10], accent: Color32) {
    let desired = Vec2::new(ui.available_width(), 110.0);
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    let painter = ui.painter();

    painter.rect_filled(rect, 6.0, Color32::from_rgb(16, 18, 24));
    painter.rect_stroke(rect, 6.0, Stroke::new(1.0_f32, Color32::from_rgb(40, 44, 54)));

    // 0 dB center line
    let mid_y = rect.center().y;
    painter.line_segment(
        [Pos2::new(rect.left(), mid_y), Pos2::new(rect.right(), mid_y)],
        Stroke::new(1.0_f32, Color32::from_rgb(55, 60, 72)),
    );

    let mut points = Vec::with_capacity(10);
    for (i, &g) in gains.iter().enumerate() {
        let x = rect.left() + (i as f32 / 9.0) * (rect.width() - 24.0) + 12.0;
        let norm = (g / 12.0).clamp(-1.0, 1.0);
        let y = mid_y - norm * (rect.height() * 0.42);
        points.push(Pos2::new(x, y));
    }

    for w in points.windows(2) {
        painter.line_segment([w[0], w[1]], Stroke::new(2.5_f32, accent));
    }
    for p in points {
        painter.circle_filled(p, 4.0, accent);
    }
}
