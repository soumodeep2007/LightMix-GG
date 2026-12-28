pub mod eq_view;
pub mod mixer_view;
pub mod soundboard_panel;

use crate::audio_sessions::ActiveAudioApp;
use crate::device_watchdog::DeviceSnapshot;
use crate::ipc::{DaemonToUi, MeterSnapshot, UiToDaemon};
use crate::policy_config::SinkStatus;
use crate::process_loopback::RunningProcessInfo;
use crate::settings::{AppSettings, ChannelId};
use crate::ui::mixer_view::MixerUiState;
use crate::ui::soundboard_panel::SoundboardUiState;
use egui::{Color32, RichText, ViewportCommand};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Mixer,
    GameEq,
    ChatEq,
    MediaEq,
    MicEq,
    Soundboard,
}

impl ActiveTab {
    const ALL: [(ActiveTab, &'static str); 6] = [
        (ActiveTab::Mixer, "Mixer"),
        (ActiveTab::GameEq, "Game EQ"),
        (ActiveTab::ChatEq, "Chat EQ"),
        (ActiveTab::MediaEq, "Media EQ"),
        (ActiveTab::MicEq, "Mic EQ"),
        (ActiveTab::Soundboard, "Soundboard"),
    ];
}

pub struct LightMixUiApp {
    pub settings: AppSettings,
    pub active_tab: ActiveTab,
    pub devices: DeviceSnapshot,
    pub processes: Vec<RunningProcessInfo>,
    pub active_audio_apps: Vec<ActiveAudioApp>,
    pub meters: MeterSnapshot,
    pub sink_status: SinkStatus,
    pub cable_ok: bool,
    pub active_clips: usize,
    pub policy_status: String,
    pub mic_status: String,
    pub sb_ui_state: SoundboardUiState,
    pub mixer_ui_state: MixerUiState,
    pub guide_modal_open: bool,
    pub status_banner: Option<(String, Instant)>,
    ipc_rx: mpsc::Receiver<DaemonToUi>,
    ipc_tx: Option<TcpStream>,
}

impl LightMixUiApp {
    pub fn new(cc: &eframe::CreationContext<'_>, port: u16) -> Self {
        apply_gamer_dark_theme(&cc.egui_ctx);

        let (tx, ipc_rx) = mpsc::channel();
        let stream = TcpStream::connect(("127.0.0.1", port)).ok();
        let write_stream = stream.as_ref().and_then(|s| s.try_clone().ok());

        if let Some(read_stream) = stream {
            let ctx = cc.egui_ctx.clone();
            thread::Builder::new()
                .name("lightmix-ui-ipc-reader".to_string())
                .spawn(move || {
                    let reader = BufReader::new(read_stream);
                    for line in reader.lines().map_while(Result::ok) {
                        if let Ok(msg) = serde_json::from_str::<DaemonToUi>(&line) {
                            let _ = tx.send(msg);
                            ctx.request_repaint();
                        }
                    }
                })
                .ok();
        }

        let settings = AppSettings::load();

        cc.egui_ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        cc.egui_ctx.request_repaint();

        Self {
            settings,
            active_tab: ActiveTab::Mixer,
            devices: DeviceSnapshot::default(),
            processes: Vec::new(),
            active_audio_apps: Vec::new(),
            meters: MeterSnapshot::default(),
            sink_status: SinkStatus::NoVirtualSink,
            cable_ok: false,
            active_clips: 0,
            policy_status: String::new(),
            mic_status: String::new(),
            sb_ui_state: SoundboardUiState::default(),
            mixer_ui_state: MixerUiState::default(),
            guide_modal_open: false,
            status_banner: None,
            ipc_rx,
            ipc_tx: write_stream,
        }
    }

    fn send_cmd(&mut self, cmd: &UiToDaemon) {
        if let Some(ref mut s) = self.ipc_tx {
            if let Ok(mut line) = serde_json::to_string(cmd) {
                line.push('\n');
                let _ = s.write_all(line.as_bytes());
                let _ = s.flush();
            }
        }
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_banner = Some((msg.into(), Instant::now()));
    }
}

impl eframe::App for LightMixUiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(msg) = self.ipc_rx.try_recv() {
            match msg {
                DaemonToUi::FullState {
                    settings,
                    devices,
                    processes,
                    active_audio_apps,
                    meters,
                    sink_status,
                    cable_ok,
                    active_clips,
                    policy_status,
                    mic_status,
                } => {
                    self.settings = settings;
                    self.devices = devices;
                    self.processes = processes;
                    self.active_audio_apps = active_audio_apps;
                    self.meters = meters;
                    self.sink_status = sink_status;
                    self.cable_ok = cable_ok;
                    self.active_clips = active_clips;
                    self.policy_status = policy_status;
                    self.mic_status = mic_status;
                }
                DaemonToUi::LiveTick {
                    devices,
                    processes,
                    active_audio_apps,
                    meters,
                    sink_status,
                    cable_ok,
                    active_clips,
                    status_msg,
                    policy_status,
                    mic_status,
                } => {
                    self.devices = devices;
                    self.processes = processes;
                    self.active_audio_apps = active_audio_apps;
                    self.meters = meters;
                    self.sink_status = sink_status;
                    self.cable_ok = cable_ok;
                    self.active_clips = active_clips;
                    self.policy_status = policy_status;
                    self.mic_status = mic_status;
                    if let Some(txt) = status_msg {
                        self.set_status(txt);
                    }
                }
                DaemonToUi::SettingsUpdated(new_settings) => {
                    self.settings = new_settings;
                }
                DaemonToUi::CloseUi => {
                    ctx.send_viewport_cmd(ViewportCommand::Close);
                    return;
                }
            }
        }

        let mut changed = false;
        let mut hotkeys_changed = false;
        let cable_ok = self.cable_ok;

        // Top Navigation Bar
        egui::TopBottomPanel::top("top_nav").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("LightMix-GG")
                        .strong()
                        .size(16.0)
                        .color(Color32::from_rgb(255, 106, 0)),
                );
                ui.separator();

                for (tab, label) in ActiveTab::ALL {
                    let selected = self.active_tab == tab;
                    if ui.selectable_label(selected, label).clicked() {
                        self.active_tab = tab;
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.style_mut().spacing.button_padding = egui::vec2(12.0, 6.0);
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("Panic Reset Audio")
                                    .size(13.5)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(185, 45, 55))
                            .min_size(egui::vec2(135.0, 30.0)),
                        )
                        .clicked()
                    {
                        self.send_cmd(&UiToDaemon::PanicReset);
                        self.set_status("Audio buffers flushed & devices re-synced.");
                    }

                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("? Guide & Cautions")
                                    .size(13.5)
                                    .strong()
                                    .color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(45, 56, 74))
                            .min_size(egui::vec2(135.0, 30.0)),
                        )
                        .clicked()
                    {
                        self.guide_modal_open = !self.guide_modal_open;
                    }
                });
            });
            ui.add_space(4.0);
        });

        // Bottom status bar
        egui::TopBottomPanel::bottom("bottom_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let cable_txt = if cable_ok {
                    "VB-CABLE: Connected"
                } else {
                    "VB-CABLE: Not Found (Optional — only needed for Streamer Mode)"
                };
                let cable_col = if cable_ok {
                    Color32::from_rgb(34, 197, 94)
                } else {
                    Color32::from_rgb(245, 158, 11)
                };
                ui.colored_label(cable_col, format!("● {}", cable_txt));

                ui.separator();
                match &self.sink_status {
                    SinkStatus::Isolated { sink_name, .. } => {
                        ui.colored_label(
                            Color32::from_rgb(34, 197, 94),
                            format!("Full DSP Mode | Dummy Sink: {}", sink_name),
                        );
                    }
                    SinkStatus::NoVirtualSink => {
                        if cable_ok && self.settings.streamer_mode {
                            ui.colored_label(
                                Color32::from_rgb(34, 197, 94),
                                "Smart Hybrid Mode | VB-CABLE: Streamer Active | Per-App Volume Active",
                            );
                        } else {
                            ui.colored_label(
                                Color32::from_rgb(56, 189, 248),
                                "Smart Hybrid Mode | Watch Party & Per-App Volume Active (Install free VB-CABLE for Streamer Mode)",
                            );
                        }
                    }
                }

                if self.devices.e_communications_is_cable || self.devices.default_capture_is_cable
                {
                    ui.separator();
                    ui.colored_label(
                        Color32::from_rgb(245, 158, 11),
                        "Tip: Set physical headset/mic as Windows Default in mmsys.cpl",
                    );
                }

                if let Some((ref msg, ts)) = self.status_banner {
                    if ts.elapsed() < Duration::from_secs(4) {
                        ui.separator();
                        ui.label(
                            RichText::new(msg)
                                .small()
                                .color(Color32::from_rgb(56, 189, 248)),
                        );
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .checkbox(
                            &mut self.settings.start_minimized_with_windows,
                            "Start Minimized with Windows",
                        )
                        .changed()
                    {
                        self.send_cmd(&UiToDaemon::SetAutostart(
                            self.settings.start_minimized_with_windows,
                        ));
                        changed = true;
                    }
                    if ui
                        .small_button("Copy Debug Info")
                        .on_hover_text(
                            "Copy active modes, sink target, routing, and warnings to clipboard",
                        )
                        .clicked()
                    {
                        let dbg = build_debug_info(
                            &self.settings,
                            &self.devices,
                            &self.active_audio_apps,
                            &self.sink_status,
                            cable_ok,
                            &self.policy_status,
                            &self.mic_status,
                        );
                        ctx.copy_text(dbg);
                        self.set_status("Copied debug info to clipboard.");
                    }
                });
            });
        });

        // Main content area
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| match self.active_tab {
                ActiveTab::Mixer => {
                    let m_res = mixer_view::draw_mixer_view(
                        ui,
                        &mut self.settings,
                        &self.devices,
                        &self.processes,
                        &self.active_audio_apps,
                        &self.meters,
                        cable_ok,
                        &mut self.mixer_ui_state,
                    );
                    if m_res.any_changed {
                        changed = true;
                    }
                }
                ActiveTab::GameEq => {
                    if eq_view::draw_eq_view(ui, ChannelId::Game, &mut self.settings) {
                        changed = true;
                    }
                }
                ActiveTab::ChatEq => {
                    if eq_view::draw_eq_view(ui, ChannelId::Chat, &mut self.settings) {
                        changed = true;
                    }
                }
                ActiveTab::MediaEq => {
                    if eq_view::draw_eq_view(ui, ChannelId::Media, &mut self.settings) {
                        changed = true;
                    }
                }
                ActiveTab::MicEq => {
                    if eq_view::draw_eq_view(ui, ChannelId::Mic, &mut self.settings) {
                        changed = true;
                    }
                }
                ActiveTab::Soundboard => {
                    let sb_res = soundboard_panel::draw_soundboard_panel(
                        ui,
                        &mut self.settings,
                        self.active_clips,
                        &self.sb_ui_state,
                    );
                    if sb_res.any_changed {
                        changed = true;
                    }
                    if sb_res.hotkeys_changed {
                        hotkeys_changed = true;
                    }
                    if let Some(slot_idx) = sb_res.trigger_slot {
                        self.send_cmd(&UiToDaemon::TriggerSoundboard(slot_idx));
                    }
                    if sb_res.stop_all {
                        self.send_cmd(&UiToDaemon::StopAllSoundboard);
                    }
                }
            });
        });

        if self.guide_modal_open {
            draw_guide_modal(ctx, &mut self.guide_modal_open);
        }

        if changed {
            let cmd = UiToDaemon::UpdateSettings {
                settings: self.settings.clone(),
                hotkeys_changed,
            };
            self.send_cmd(&cmd);
        }
    }
}

fn draw_guide_modal(ctx: &egui::Context, open: &mut bool) {
    egui::Window::new("LightMix-GG — Q&A Troubleshooting Guide & Cautions")
        .open(open)
        .collapsible(false)
        .resizable(true)
        .default_size(egui::vec2(680.0, 500.0))
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("Quick Setup Rules")
                            .strong()
                            .size(15.0)
                            .color(Color32::from_rgb(0, 200, 255)),
                    );
                    ui.label(
                        "Keep Windows Sound Output set to your primary headset at your preferred max volume (e.g., 60%). LightMix-GG scales channel faders internally via DSP without altering your Windows Volume Mixer sliders.",
                    );
                    ui.add_space(10.0);

                    ui.label(
                        RichText::new("Q&A Troubleshooting FAQ")
                            .strong()
                            .size(15.0)
                            .color(Color32::from_rgb(56, 189, 248)),
                    );
                    ui.add_space(6.0);

                    egui::CollapsingHeader::new(
                        RichText::new("Q: Why can't I hear Brave/Spotify when I open it?").strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(
                            "Unselected apps are intentionally isolated to the silent Virtual Dummy Sink and wait quietly in the Unassigned / Muted Apps Dock below the 5 columns (HEAR = 0%). Drag the app pill—or click G / C / M—into GAME, CHAT, or MEDIA to hear it immediately. Your channel assignments are saved automatically.",
                        );
                    });
                    ui.add_space(6.0);

                    egui::CollapsingHeader::new(
                        RichText::new(
                            "Q: Why can't my teammates hear my music/soundboard in Valorant or Discord (Streamer Mode)?",
                        )
                        .strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(
                            "1. Turn Streamer Mode: ON in the top-left card.\n2. Under MEDIA, click the LIVE button (so it is not S-MUTE) and raise its CHAT fader.\n3. In Valorant or Discord Voice Settings, set your Input Device (Microphone) to 'CABLE Output (VB-Audio Virtual Cable)'.",
                        );
                    });
                    ui.add_space(6.0);

                    egui::CollapsingHeader::new(
                        RichText::new(
                            "Q: How do I let a friend hear a separate browser/movie on their earbuds (Watch Party)?",
                        )
                        .strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(
                            "1. Turn Watch Party: ON and scroll down to the Friend / Watch Party Mixer (Bottom Deck).\n2. Pick your friend's earbuds or speaker from the top-left Friend Output Device dropdown.\n3. Move the app (e.g., brave.exe or vlc.exe) from the Friend Available Dock into FRIEND MEDIA. Everything else stays 100% silent on their device.",
                        );
                    });
                    ui.add_space(6.0);

                    egui::CollapsingHeader::new(
                        RichText::new(
                            "Q: Why do I hear double audio / echo, or how do I reset stuck audio?",
                        )
                        .strong(),
                    )
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(
                            "Echo happens if both your Top Deck and the Friend Deck stream the same app to the exact same physical headset—always pick a separate output device for your friend. If any app or device ever gets stuck, click the red 'Panic Reset Audio' button in the top-right bar to flush WASAPI buffers and restore all apps cleanly.",
                        );
                    });
                    ui.add_space(10.0);

                    ui.label(
                        RichText::new("VB-Cable & Bluetooth Latency Notes")
                            .strong()
                            .size(14.0)
                            .color(Color32::from_rgb(245, 158, 11)),
                    );
                    ui.label(
                        "• VB-Cable: 'CABLE In 16ch' enables silent headset isolation for the Unassigned Dock. 'CABLE Input' / 'CABLE Output' are used for Streamer Mode voice chat.\n• Bluetooth Latency: Wireless Bluetooth earbuds add ~100–200ms codec delay vs. wired/USB-C (<10ms). Keep 'Zero-Delay Gaming Priority (<10ms)' ON so wired headsets stay instant.",
                    );
                });
        });
}

fn build_debug_info(
    settings: &AppSettings,
    devices: &DeviceSnapshot,
    active_audio_apps: &[ActiveAudioApp],
    sink_status: &SinkStatus,
    cable_ok: bool,
    policy_status: &str,
    mic_status: &str,
) -> String {
    let mut lines = Vec::new();
    lines.push(format!(
        "Modes: Streamer={}, WatchParty={}, GamingPriority={}",
        settings.streamer_mode, settings.watch_party_mode, settings.watch_party_gaming_priority
    ));
    lines.push(format!(
        "Windows Default (eMultimedia): {} [{}]",
        devices
            .e_multimedia_default_name
            .as_deref()
            .unwrap_or("None"),
        devices
            .e_multimedia_default_id
            .as_deref()
            .unwrap_or("None")
    ));
    lines.push(format!(
        "Windows Default (eCommunications): {} [{}]",
        devices
            .e_communications_default_name
            .as_deref()
            .unwrap_or("None"),
        devices
            .e_communications_default_id
            .as_deref()
            .unwrap_or("None")
    ));
    lines.push(format!(
        "VB-Cable: {}",
        if cable_ok { "Connected" } else { "Missing" }
    ));
    let sink_line = match sink_status {
        SinkStatus::Isolated { sink_name, .. } => {
            format!("Virtual Dummy Sink: Active ({})", sink_name)
        }
        SinkStatus::NoVirtualSink => {
            "Virtual Dummy Sink: Inactive (using per-session fail-safe mute for unassigned apps)"
                .to_string()
        }
    };
    lines.push(sink_line);
    lines.push(format!(
        "Last IAudioPolicyConfigFactory: {}",
        if policy_status.is_empty() {
            "Not yet invoked"
        } else {
            policy_status
        }
    ));
    lines.push(format!(
        "Mic Capture Status: {}",
        if mic_status.is_empty() {
            "Idle"
        } else {
            mic_status
        }
    ));

    // Open LightMix-GG Render Streams summary
    let mut open_streams = Vec::new();
    let top_dev_name = settings
        .channel(ChannelId::Master)
        .device_id
        .as_deref()
        .and_then(|id| devices.render_devices.iter().find(|d| d.id == id))
        .map(|d| d.name.as_str())
        .or(devices.e_multimedia_default_name.as_deref())
        .unwrap_or("Default");
    let has_top_apps = [ChannelId::Game, ChannelId::Chat, ChannelId::Media]
        .iter()
        .any(|&c| !settings.channel(c).effective_apps().is_empty());
    if matches!(sink_status, SinkStatus::Isolated { .. }) && has_top_apps {
        open_streams.push(format!("TopDeck->{}", top_dev_name));
    }
    if cable_ok {
        open_streams.push(format!(
            "Streamer/CablePassthrough->CABLE Input (Streamer={})",
            settings.streamer_mode
        ));
    }
    if settings.watch_party_mode {
        for (did, cfg) in &settings.watch_party_devices {
            if cfg.included {
                let dname = devices
                    .render_devices
                    .iter()
                    .find(|d| &d.id == did)
                    .map(|d| d.name.as_str())
                    .unwrap_or(did.as_str());
                let mode = if cfg.per_app_routing {
                    "Opt-Out"
                } else {
                    "AllMedia"
                };
                open_streams.push(format!("WatchParty({})->{}", mode, dname));
            }
        }
    }
    lines.push(format!(
        "Open LightMix Render Streams: [{}]",
        open_streams.join(", ")
    ));

    for ch in [ChannelId::Game, ChannelId::Chat, ChannelId::Media] {
        let cfg = settings.channel(ch);
        let apps = cfg.effective_apps();
        if !apps.is_empty() {
            let dev_name = cfg
                .device_id
                .as_deref()
                .and_then(|id| devices.render_devices.iter().find(|d| d.id == id))
                .map(|d| d.name.as_str())
                .unwrap_or("Auto (eMultimedia)");
            lines.push(format!(
                "Mixer {}: [{}] -> {} (Hear {:.0}%, Muted={})",
                ch.label(),
                apps.join(", "),
                dev_name,
                cfg.personal_volume * 100.0,
                cfg.muted
            ));
        }
    }

    lines.push("Live WASAPI Sessions:".to_string());
    for s in active_audio_apps {
        let mut assigned_to = Vec::new();
        for ch in [ChannelId::Game, ChannelId::Chat, ChannelId::Media] {
            if settings
                .channel(ch)
                .effective_apps()
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&s.process_name))
            {
                assigned_to.push(ch.label().to_string());
            }
        }
        if settings.watch_party_mode {
            for (did, cfg) in &settings.watch_party_devices {
                if cfg.included {
                    let excluded = cfg.per_app_routing
                        && cfg
                            .excluded_apps
                            .iter()
                            .any(|e| e.eq_ignore_ascii_case(&s.process_name));
                    if !excluded {
                        let dname = devices
                            .render_devices
                            .iter()
                            .find(|d| &d.id == did)
                            .map(|d| d.name.as_str())
                            .unwrap_or(did.as_str());
                        assigned_to.push(format!("WP({})", dname));
                    }
                }
            }
        }
        let assignment = if assigned_to.is_empty() {
            "Unassigned/MutedDock".to_string()
        } else {
            assigned_to.join("+")
        };
        lines.push(format!(
            "  - [{} (pid={}) | state={} | endpoint={} | channel={} | vol={:.0}% | muted={}]",
            s.process_name,
            s.pid,
            if s.state.is_empty() {
                if s.is_active { "Active" } else { "Inactive" }
            } else {
                s.state.as_str()
            },
            s.endpoint_name,
            assignment,
            s.volume * 100.0,
            s.is_muted
        ));
    }

    if settings.watch_party_mode {
        for (dev_id, cfg) in &settings.watch_party_devices {
            if cfg.included {
                let dev_name = devices
                    .render_devices
                    .iter()
                    .find(|d| &d.id == dev_id)
                    .map(|d| d.name.as_str())
                    .unwrap_or(dev_id.as_str());
                let mut ex: Vec<&str> = cfg.excluded_apps.iter().map(|s| s.as_str()).collect();
                ex.sort();
                lines.push(format!(
                    "WatchParty ({}): Vol {:.0}%, EQ={}, PerAppRouting={}, Excluded=[{}]",
                    dev_name,
                    cfg.volume * 100.0,
                    cfg.eq_preset.label(),
                    cfg.per_app_routing,
                    ex.join(", ")
                ));
            }
        }
    }
    lines.join("\n")
}

fn apply_gamer_dark_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(15, 17, 22);
    visuals.window_fill = Color32::from_rgb(20, 23, 30);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(24, 27, 34);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(34, 39, 49);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(48, 55, 68);
    visuals.widgets.active.bg_fill = Color32::from_rgb(255, 106, 0);
    visuals.selection.bg_fill = Color32::from_rgb(255, 106, 0);
    ctx.set_visuals(visuals);
}
