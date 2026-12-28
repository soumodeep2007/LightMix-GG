use crate::audio_sessions::ActiveAudioApp;
use crate::device_watchdog::DeviceSnapshot;
use crate::policy_config::SinkStatus;
use crate::process_loopback::RunningProcessInfo;
use crate::settings::AppSettings;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct MeterSnapshot {
    pub master: f32,
    pub game: f32,
    pub chat: f32,
    pub media: f32,
    pub media_stream: f32,
    pub mic: f32,
    #[serde(default)]
    pub mic_pre_gate: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DaemonToUi {
    FullState {
        settings: AppSettings,
        devices: DeviceSnapshot,
        processes: Vec<RunningProcessInfo>,
        active_audio_apps: Vec<ActiveAudioApp>,
        meters: MeterSnapshot,
        sink_status: SinkStatus,
        cable_ok: bool,
        active_clips: usize,
        #[serde(default)]
        policy_status: String,
        #[serde(default)]
        mic_status: String,
    },
    LiveTick {
        devices: DeviceSnapshot,
        processes: Vec<RunningProcessInfo>,
        active_audio_apps: Vec<ActiveAudioApp>,
        meters: MeterSnapshot,
        sink_status: SinkStatus,
        cable_ok: bool,
        active_clips: usize,
        status_msg: Option<String>,
        #[serde(default)]
        policy_status: String,
        #[serde(default)]
        mic_status: String,
    },
    SettingsUpdated(AppSettings),
    CloseUi,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum UiToDaemon {
    UpdateSettings {
        settings: AppSettings,
        hotkeys_changed: bool,
    },
    PanicReset,
    TriggerSoundboard(usize),
    StopAllSoundboard,
    SetAutostart(bool),
}
