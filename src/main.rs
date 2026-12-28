#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio_sessions;
mod device_watchdog;
mod dsp_eq;
mod hotkeys;
mod icon;
mod ipc;
mod mixer_engine;
mod policy_config;
mod process_loopback;
mod settings;
mod soundboard;
mod ui;

use crate::audio_sessions::poll_audio_sessions_and_meters;
use crate::device_watchdog::{scan_devices, DeviceWatchdog};
use crate::dsp_eq::restore_equalizer_apo;
use crate::hotkeys::{HotkeyAction, HotkeyManager};
use crate::icon::{create_tray_icon_image, egui_icon_data};
use crate::ipc::{DaemonToUi, MeterSnapshot, UiToDaemon};
use crate::mixer_engine::{last_mic_capture_status, MixerEngine};
use crate::policy_config::{
    clear_stale_cable_16ch_persisted_endpoints, last_policy_config_status,
    restore_all_muted_sessions, restore_all_redirected_apps, unmute_all_physical_devices,
    SinkStatus,
};
use crate::process_loopback::enumerate_filtered_processes;
use crate::settings::{
    apply_watch_party_channel_override, set_windows_autostart, AppSettings, ChannelId,
};
use crate::soundboard::SoundboardEngine;
use crate::ui::LightMixUiApp;
use global_hotkey::GlobalHotKeyEvent;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, TrayIconBuilder, TrayIconEvent};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, WAIT_OBJECT_0,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowW, GetMessageW, KillTimer, PostQuitMessage, SetForegroundWindow,
    SetTimer, ShowWindow, TranslateMessage, MSG, SW_RESTORE, WM_TIMER,
};

const MUTEX_NAME: &str = "Local\\LightMixGG_SingleInstance";
const SHOW_EVENT_NAME: &str = "Local\\LightMixGG_ShowWindow";

struct TrayMenuIds {
    show: MenuId,
    toggle_streamer: MenuId,
    toggle_watch_party: MenuId,
    panic_reset: MenuId,
    exit: MenuId,
}

enum WorkerNotice {
    DeviceChanged,
    RefreshIsolation,
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn acquire_single_instance_lock() -> bool {
    let name = to_wide(MUTEX_NAME);
    unsafe {
        let handle = CreateMutexW(None, true, PCWSTR(name.as_ptr()));
        if handle.is_err() {
            return false;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let ev_name = to_wide(SHOW_EVENT_NAME);
            if let Ok(ev) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(ev_name.as_ptr())) {
                let _ = SetEvent(ev);
                let _ = CloseHandle(ev);
            }
            let title = to_wide("LightMix-GG");
            if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) {
                if !hwnd.0.is_null() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
            }
            return false;
        }
        std::mem::forget(handle);
        true
    }
}

fn create_show_window_event() -> Option<HANDLE> {
    let ev_name = to_wide(SHOW_EVENT_NAME);
    unsafe { CreateEventW(None, false, false, PCWSTR(ev_name.as_ptr())).ok() }
}

fn create_tray_icon() -> (Option<tray_icon::TrayIcon>, TrayMenuIds) {
    let show = MenuItem::new("Open LightMix-GG", true, None);
    let toggle_streamer = MenuItem::new("Toggle Streamer Mode", true, None);
    let toggle_watch_party = MenuItem::new("Toggle Watch Party", true, None);
    let panic_reset = MenuItem::new("Panic Reset Audio", true, None);
    let exit = MenuItem::new("Restore Native Windows Audio & Exit", true, None);

    let ids = TrayMenuIds {
        show: show.id().clone(),
        toggle_streamer: toggle_streamer.id().clone(),
        toggle_watch_party: toggle_watch_party.id().clone(),
        panic_reset: panic_reset.id().clone(),
        exit: exit.id().clone(),
    };

    let menu = Menu::new();
    let _ = menu.append(&show);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&toggle_streamer);
    let _ = menu.append(&toggle_watch_party);
    let _ = menu.append(&panic_reset);
    let _ = menu.append(&PredefinedMenuItem::separator());
    let _ = menu.append(&exit);

    let icon = create_tray_icon_image();
    let tray = icon.and_then(|ic| {
        TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("LightMix-GG Audio Mixer")
            .with_icon(ic)
            .build()
            .ok()
    });

    (tray, ids)
}

fn parse_ui_port_arg() -> Option<u16> {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--ui-port" {
            if let Some(p) = args.next() {
                return p.parse::<u16>().ok();
            }
        }
    }
    None
}

fn send_ipc_line(stream: &mut TcpStream, msg: &DaemonToUi) -> bool {
    let Ok(mut line) = serde_json::to_string(msg) else {
        return false;
    };
    line.push('\n');
    stream.write_all(line.as_bytes()).is_ok() && stream.flush().is_ok()
}

fn open_or_focus_ui(ui_child: &mut Option<Child>, ipc_port: u16) {
    if let Some(ref mut child) = ui_child {
        if matches!(child.try_wait(), Ok(None)) {
            let title = to_wide("LightMix-GG");
            unsafe {
                if let Ok(hwnd) = FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) {
                    if !hwnd.0.is_null() {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = SetForegroundWindow(hwnd);
                    }
                }
            }
            return;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Ok(child) = Command::new(exe)
            .args(["--ui-port", &ipc_port.to_string()])
            .spawn()
        {
            *ui_child = Some(child);
        }
    }
}

fn main() -> eframe::Result<()> {
    // Subprocess UI mode: renders eframe GPU window on demand and exits cleanly when closed to tray
    if let Some(port) = parse_ui_port_arg() {
        let native_options = eframe::NativeOptions {
            multisampling: 0,
            vsync: true,
            viewport: egui::ViewportBuilder::default()
                .with_title("LightMix-GG")
                .with_icon(egui_icon_data())
                .with_inner_size([1160.0, 720.0])
                .with_min_inner_size([980.0, 580.0])
                .with_visible(true),
            ..Default::default()
        };

        return eframe::run_native(
            "LightMix-GG",
            native_options,
            Box::new(move |cc| Ok(Box::new(LightMixUiApp::new(cc, port)))),
        );
    }

    // Main Daemon Mode: owns Audio Engine, PolicyIsolationManager, Tray Icon, and Global Hotkeys (0% UI CPU when closed)
    if !acquire_single_instance_lock() {
        return Ok(());
    }

    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let devs = scan_devices();
        restore_equalizer_apo();
        restore_all_redirected_apps();
        restore_all_muted_sessions(&devs);
        unmute_all_physical_devices(&devs);
        default_hook(info);
    }));

    let start_minimized = std::env::args().any(|arg| arg == "--minimized");
    let show_event = create_show_window_event();
    let (_tray_icon, tray_ids) = create_tray_icon();

    let (tray_tx, tray_click_rx) = mpsc::channel();
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        let _ = tray_tx.send(ev);
    }));
    let (menu_tx, menu_event_rx) = mpsc::channel();
    MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
        let _ = menu_tx.send(ev);
    }));
    let (hk_tx, hotkey_rx) = mpsc::channel();
    GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
        let _ = hk_tx.send(ev);
    }));

    let settings = Arc::new(Mutex::new(AppSettings::load()));
    let watchdog = Arc::new(DeviceWatchdog::start());
    let initial_devices = watchdog.snapshot();
    clear_stale_cable_16ch_persisted_endpoints(&initial_devices);
    let soundboard = Arc::new(SoundboardEngine::new());
    let mut mixer = MixerEngine::new(&settings.lock().unwrap(), &initial_devices, &soundboard);
    let shared_meters = mixer.meters.clone();
    let shared_sink_status: Arc<Mutex<SinkStatus>> =
        Arc::new(Mutex::new(mixer.sink_status.clone()));
    let mut hotkeys = HotkeyManager::new(&settings.lock().unwrap());

    // Bind local IPC server for on-demand eframe UI child process
    let listener = TcpListener::bind("127.0.0.1:0").expect("Failed to bind LightMix IPC port");
    let ipc_port = listener.local_addr().unwrap().port();
    let _ = listener.set_nonblocking(true);

    let (ui_cmd_tx, ui_cmd_rx) = mpsc::channel::<UiToDaemon>();
    let (notice_tx, notice_rx) = mpsc::channel::<WorkerNotice>();
    let daemon_stop = Arc::new(AtomicBool::new(false));
    let ui_connected = Arc::new(AtomicBool::new(false));
    let settings_dirty_for_ui = Arc::new(AtomicBool::new(false));
    let pending_status: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    // IPC + Meter worker thread (0% session/process polling when UI is closed!)
    let worker_handle = {
        let settings = Arc::clone(&settings);
        let watchdog = Arc::clone(&watchdog);
        let meters = shared_meters.clone();
        let sink_status_arc = Arc::clone(&shared_sink_status);
        let soundboard = Arc::clone(&soundboard);
        let stop = Arc::clone(&daemon_stop);
        let ui_conn = Arc::clone(&ui_connected);
        let s_dirty = Arc::clone(&settings_dirty_for_ui);
        let status_arc = Arc::clone(&pending_status);

        thread::Builder::new()
            .name("lightmix-daemon-ipc".to_string())
            .spawn(move || {
                let mut ui_writer: Option<TcpStream> = None;
                let mut last_slow_scan = Instant::now() - Duration::from_secs(5);
                let mut last_isolation_check = Instant::now();
                let mut cached_procs = Vec::new();
                let mut smooth_master = 0.0_f32;
                let mut smooth_game = 0.0_f32;
                let mut smooth_chat = 0.0_f32;
                let mut smooth_media = 0.0_f32;

                while !stop.load(Ordering::Relaxed) {
                    if let Ok((stream, _)) = listener.accept() {
                        let _ = stream.set_nonblocking(false);
                        if let Ok(read_s) = stream.try_clone() {
                            let tx = ui_cmd_tx.clone();
                            let conn_flag = Arc::clone(&ui_conn);
                            conn_flag.store(true, Ordering::SeqCst);
                            thread::Builder::new()
                                .name("lightmix-ui-cmd-reader".to_string())
                                .spawn(move || {
                                    let reader = BufReader::new(read_s);
                                    for line in reader.lines().map_while(Result::ok) {
                                        if let Ok(cmd) = serde_json::from_str::<UiToDaemon>(&line) {
                                            let _ = tx.send(cmd);
                                        }
                                    }
                                    conn_flag.store(false, Ordering::SeqCst);
                                })
                                .ok();
                        }

                        let mut write_s = stream;
                        let devices = watchdog.snapshot();
                        let s_guard = settings.lock().unwrap().clone();
                        let sess = poll_audio_sessions_and_meters(None);
                        let active_names: Vec<String> =
                            sess.apps.iter().map(|a| a.process_name.clone()).collect();
                        cached_procs = enumerate_filtered_processes(&active_names);

                        let meters_snap = MeterSnapshot {
                            master: meters.get(ChannelId::Master),
                            game: meters.get(ChannelId::Game),
                            chat: meters.get(ChannelId::Chat),
                            media: meters.get(ChannelId::Media),
                            media_stream: meters.get_media_stream(),
                            mic: meters.get(ChannelId::Mic),
                            mic_pre_gate: meters.get_mic_pre_gate(),
                        };
                        let sink_status = sink_status_arc.lock().unwrap().clone();
                        let cable_ok = devices.vb_cable_input_id.is_some();
                        let full = DaemonToUi::FullState {
                            settings: s_guard,
                            devices,
                            processes: cached_procs.clone(),
                            active_audio_apps: sess.apps,
                            meters: meters_snap,
                            sink_status,
                            cable_ok,
                            active_clips: soundboard.active_clips(),
                            policy_status: last_policy_config_status(),
                            mic_status: last_mic_capture_status(),
                        };
                        if send_ipc_line(&mut write_s, &full) {
                            ui_writer = Some(write_s);
                            ui_conn.store(true, Ordering::SeqCst);
                        }
                    }

                    if watchdog.take_changed() {
                        let _ = notice_tx.send(WorkerNotice::DeviceChanged);
                    }

                    if last_isolation_check.elapsed() >= Duration::from_secs(3) {
                        last_isolation_check = Instant::now();
                        let _ = notice_tx.send(WorkerNotice::RefreshIsolation);
                    }

                    if ui_writer.is_some() && ui_conn.load(Ordering::Relaxed) {
                        let s_guard = settings.lock().unwrap().clone();
                        if s_dirty.swap(false, Ordering::SeqCst) {
                            if let Some(ref mut w) = ui_writer {
                                let _ = send_ipc_line(
                                    w,
                                    &DaemonToUi::SettingsUpdated(s_guard.clone()),
                                );
                            }
                        }

                        let sess = poll_audio_sessions_and_meters(None);
                        let find_peak = |apps: &[String]| -> f32 {
                            apps.iter()
                                .filter_map(|name| {
                                    sess.apps
                                        .iter()
                                        .find(|a| a.process_name.eq_ignore_ascii_case(name))
                                        .map(|a| a.peak)
                                })
                                .fold(0.0_f32, f32::max)
                        };

                        smooth_master = sess.master_peak.max(smooth_master * 0.72);
                        smooth_game = find_peak(&s_guard.channel(ChannelId::Game).effective_apps())
                            .max(smooth_game * 0.72);
                        smooth_chat = find_peak(&s_guard.channel(ChannelId::Chat).effective_apps())
                            .max(smooth_chat * 0.72);
                        smooth_media =
                            find_peak(&s_guard.channel(ChannelId::Media).effective_apps())
                                .max(smooth_media * 0.72);

                        if last_slow_scan.elapsed() >= Duration::from_millis(2500) {
                            last_slow_scan = Instant::now();
                            let active_names: Vec<String> =
                                sess.apps.iter().map(|a| a.process_name.clone()).collect();
                            cached_procs = enumerate_filtered_processes(&active_names);
                        }

                        let devices = watchdog.snapshot();
                        meters.set(ChannelId::Master, smooth_master);
                        meters.set(ChannelId::Game, smooth_game);
                        meters.set(ChannelId::Chat, smooth_chat);
                        meters.set(ChannelId::Media, smooth_media);

                        let meters_snap = MeterSnapshot {
                            master: smooth_master,
                            game: smooth_game,
                            chat: smooth_chat,
                            media: smooth_media,
                            media_stream: meters.get_media_stream(),
                            mic: meters.get(ChannelId::Mic),
                            mic_pre_gate: meters.get_mic_pre_gate(),
                        };
                        let sink_status = sink_status_arc.lock().unwrap().clone();
                        let status_msg = status_arc.lock().ok().and_then(|mut g| g.take());
                        let tick = DaemonToUi::LiveTick {
                            devices: devices.clone(),
                            processes: cached_procs.clone(),
                            active_audio_apps: sess.apps,
                            meters: meters_snap,
                            sink_status,
                            cable_ok: devices.vb_cable_input_id.is_some(),
                            active_clips: soundboard.active_clips(),
                            status_msg,
                            policy_status: last_policy_config_status(),
                            mic_status: last_mic_capture_status(),
                        };
                        if let Some(ref mut w) = ui_writer {
                            if !send_ipc_line(w, &tick) {
                                ui_writer = None;
                                ui_conn.store(false, Ordering::SeqCst);
                            }
                        }
                        thread::sleep(Duration::from_millis(55));
                    } else {
                        // Closed to tray: completely pause session/process polling (<0.5% CPU)
                        ui_writer = None;
                        thread::sleep(Duration::from_millis(300));
                    }
                }
            })
            .ok()
    };

    let mut ui_child: Option<Child> = None;
    if !start_minimized {
        open_or_focus_ui(&mut ui_child, ipc_port);
    }

    // Native Win32 GetMessageW loop (0.0% UI CPU when closed to tray)
    unsafe {
        let timer_id = SetTimer(HWND::default(), 1, 50, None);
        let mut msg = MSG::default();

        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            if msg.message == WM_TIMER {
                if let Some(ev) = show_event {
                    if WaitForSingleObject(ev, 0) == WAIT_OBJECT_0 {
                        open_or_focus_ui(&mut ui_child, ipc_port);
                    }
                }

                while let Ok(ev) = tray_click_rx.try_recv() {
                    if matches!(
                        ev,
                        TrayIconEvent::Click {
                            button: MouseButton::Left,
                            ..
                        } | TrayIconEvent::DoubleClick {
                            button: MouseButton::Left,
                            ..
                        }
                    ) {
                        open_or_focus_ui(&mut ui_child, ipc_port);
                    }
                }

                while let Ok(event) = menu_event_rx.try_recv() {
                    if event.id == tray_ids.show {
                        open_or_focus_ui(&mut ui_child, ipc_port);
                    } else if event.id == tray_ids.toggle_streamer {
                        let devices = watchdog.snapshot();
                        let mut s = settings.lock().unwrap();
                        s.streamer_mode = !s.streamer_mode;
                        s.save();
                        mixer.sync(&s, &devices, &soundboard, false);
                        *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                        settings_dirty_for_ui.store(true, Ordering::SeqCst);
                    } else if event.id == tray_ids.toggle_watch_party {
                        let devices = watchdog.snapshot();
                        let mut s = settings.lock().unwrap();
                        s.watch_party_mode = !s.watch_party_mode;
                        let wp_on = s.watch_party_mode;
                        apply_watch_party_channel_override(&mut s, wp_on);
                        s.save();
                        mixer.sync(&s, &devices, &soundboard, false);
                        *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                        settings_dirty_for_ui.store(true, Ordering::SeqCst);
                    } else if event.id == tray_ids.panic_reset {
                        watchdog.force_refresh();
                        let devices = watchdog.snapshot();
                        let mut s = settings.lock().unwrap();
                        if s.purge_blacklisted_apps() {
                            s.save();
                        }
                        clear_stale_cable_16ch_persisted_endpoints(&devices);
                        mixer.panic_reset(&s, &devices, &soundboard);
                        *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                        settings_dirty_for_ui.store(true, Ordering::SeqCst);
                    } else if event.id == tray_ids.exit {
                        daemon_stop.store(true, Ordering::SeqCst);
                        if let Some(ref mut ch) = ui_child {
                            let _ = ch.kill();
                        }
                        soundboard.stop_all();
                        let devs = watchdog.snapshot();
                        restore_equalizer_apo();
                        restore_all_redirected_apps();
                        restore_all_muted_sessions(&devs);
                        unmute_all_physical_devices(&devs);
                        settings.lock().unwrap().save();
                        if timer_id != 0 {
                            let _ = KillTimer(HWND::default(), timer_id);
                        }
                        PostQuitMessage(0);
                    }
                }

                while let Ok(_ev) = hotkey_rx.try_recv() {}
                for action in hotkeys.poll_actions() {
                    match action {
                        HotkeyAction::ToggleMediaToChat => {
                            let devices = watchdog.snapshot();
                            let mut s = settings.lock().unwrap();
                            let muted = {
                                let media = s.channel_mut(ChannelId::Media);
                                media.stream_muted = !media.stream_muted;
                                media.stream_muted
                            };
                            s.save();
                            mixer.sync(&s, &devices, &soundboard, false);
                            *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                            settings_dirty_for_ui.store(true, Ordering::SeqCst);
                            if let Ok(mut st) = pending_status.lock() {
                                *st = Some(if muted {
                                    "Media-to-Chat: MUTED".to_string()
                                } else {
                                    "Media-to-Chat: LIVE".to_string()
                                });
                            }
                        }
                        HotkeyAction::StopAllSoundboard => {
                            soundboard.stop_all();
                        }
                        HotkeyAction::TriggerSoundboard(idx) => {
                            let devices = watchdog.snapshot();
                            let s = settings.lock().unwrap();
                            if let Some(slot) = s.soundboard_slots.get(idx) {
                                if let Some(ref path) = slot.path {
                                    let local_dev = devices
                                        .fallback_render_id
                                        .as_deref()
                                        .and_then(|id| {
                                            devices.render_devices.iter().find(|d| d.id == id)
                                        })
                                        .map(|d| d.name.clone());
                                    soundboard.trigger(
                                        path.clone(),
                                        slot.volume,
                                        s.soundboard_master_volume,
                                        s.streamer_mode,
                                        local_dev,
                                    );
                                }
                            }
                        }
                    }
                }

                while let Ok(notice) = notice_rx.try_recv() {
                    match notice {
                        WorkerNotice::DeviceChanged => {
                            let devices = watchdog.snapshot();
                            let s = settings.lock().unwrap();
                            mixer.sync(&s, &devices, &soundboard, true);
                            *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                        }
                        WorkerNotice::RefreshIsolation => {
                            let devices = watchdog.snapshot();
                            let sess = poll_audio_sessions_and_meters(None);
                            let mut s = settings.lock().unwrap();
                            if s.auto_assign_new_audio_apps(&sess.apps) {
                                s.save();
                                mixer.sync(&s, &devices, &soundboard, false);
                                *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                                settings_dirty_for_ui.store(true, Ordering::SeqCst);
                            } else {
                                mixer.refresh_isolation(&s, &devices);
                            }
                        }
                    }
                }

                while let Ok(cmd) = ui_cmd_rx.try_recv() {
                    match cmd {
                        UiToDaemon::UpdateSettings {
                            settings: new_s,
                            hotkeys_changed,
                        } => {
                            let devices = watchdog.snapshot();
                            let mut s = settings.lock().unwrap();
                            *s = new_s;
                            s.save();
                            mixer.sync(&s, &devices, &soundboard, false);
                            *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                            if hotkeys_changed {
                                hotkeys.sync_soundboard_hotkeys(&s);
                            }
                        }
                        UiToDaemon::PanicReset => {
                            watchdog.force_refresh();
                            let devices = watchdog.snapshot();
                            let mut s = settings.lock().unwrap();
                            if s.purge_blacklisted_apps() {
                                s.save();
                            }
                            clear_stale_cable_16ch_persisted_endpoints(&devices);
                            mixer.panic_reset(&s, &devices, &soundboard);
                            *shared_sink_status.lock().unwrap() = mixer.sink_status.clone();
                            settings_dirty_for_ui.store(true, Ordering::SeqCst);
                        }
                        UiToDaemon::TriggerSoundboard(idx) => {
                            let devices = watchdog.snapshot();
                            let s = settings.lock().unwrap();
                            if let Some(slot) = s.soundboard_slots.get(idx) {
                                if let Some(ref path) = slot.path {
                                    let local_dev = devices
                                        .fallback_render_id
                                        .as_deref()
                                        .and_then(|id| {
                                            devices.render_devices.iter().find(|d| d.id == id)
                                        })
                                        .map(|d| d.name.clone());
                                    soundboard.trigger(
                                        path.clone(),
                                        slot.volume,
                                        s.soundboard_master_volume,
                                        s.streamer_mode,
                                        local_dev,
                                    );
                                }
                            }
                        }
                        UiToDaemon::StopAllSoundboard => {
                            soundboard.stop_all();
                        }
                        UiToDaemon::SetAutostart(enable) => {
                            let _ = set_windows_autostart(enable);
                        }
                    }
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if let Some(ev) = show_event {
            let _ = CloseHandle(ev);
        }
    }

    daemon_stop.store(true, Ordering::SeqCst);
    if let Some(h) = worker_handle {
        let _ = h.join();
    }
    Ok(())
}
