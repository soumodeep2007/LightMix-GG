use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY_CURRENT_USER, KEY_WRITE,
    REG_SZ,
};

pub const WATCH_PARTY_OUTPUT_ID: &str = "__watch_party_synced__";

pub const EQ_BAND_FREQS: [f32; 10] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1000.0, 2000.0, 4000.0, 8000.0, 16000.0,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ChannelId {
    Master,
    Game,
    Chat,
    Media,
    Mic,
}

impl ChannelId {
    pub const ALL: [ChannelId; 5] = [
        ChannelId::Master,
        ChannelId::Game,
        ChannelId::Chat,
        ChannelId::Media,
        ChannelId::Mic,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ChannelId::Master => "MASTER",
            ChannelId::Game => "GAME",
            ChannelId::Chat => "CHAT",
            ChannelId::Media => "MEDIA",
            ChannelId::Mic => "MIC",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EqPreset {
    Balanced,
    BroadcastWarm,
    ValorantPro,
    DeepBass,
    ClearVoice,
    Custom,
}

impl EqPreset {
    pub const ALL: [EqPreset; 6] = [
        EqPreset::BroadcastWarm,
        EqPreset::Balanced,
        EqPreset::ValorantPro,
        EqPreset::DeepBass,
        EqPreset::ClearVoice,
        EqPreset::Custom,
    ];

    pub fn label(self) -> &'static str {
        match self {
            EqPreset::Balanced => "Flat (Raw Studio)",
            EqPreset::BroadcastWarm => "Broadcast Warm (Creator)",
            EqPreset::ValorantPro => "Valorant Pro",
            EqPreset::DeepBass => "Music: Deep Bass",
            EqPreset::ClearVoice => "Clear Voice",
            EqPreset::Custom => "Custom",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelEqConfig {
    pub preset: EqPreset,
    pub custom_bands_db: [f32; 10],
    pub preamp_db: f32,
}

impl Default for ChannelEqConfig {
    fn default() -> Self {
        Self {
            preset: EqPreset::Balanced,
            custom_bands_db: [0.0; 10],
            preamp_db: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelConfig {
    pub personal_volume: f32, // 0.0..=1.0
    pub stream_volume: f32,   // 0.0..=1.0
    pub muted: bool,
    pub stream_muted: bool,
    pub device_id: Option<String>,
    pub target_process: Option<String>,
    #[serde(default)]
    pub routed_apps: Vec<String>,
    pub eq: ChannelEqConfig,
}

impl ChannelConfig {
    pub fn default_for(id: ChannelId) -> Self {
        let (target_process, eq_preset, muted, stream_muted) = match id {
            ChannelId::Master => (None, EqPreset::Balanced, false, false),
            ChannelId::Game => (
                Some("VALORANT-Win64-Shipping.exe".to_string()),
                EqPreset::ValorantPro,
                false,
                true,
            ),
            ChannelId::Chat => (Some("Discord.exe".to_string()), EqPreset::ClearVoice, false, true),
            ChannelId::Media => (Some("brave.exe".to_string()), EqPreset::DeepBass, false, false),
            ChannelId::Mic => (None, EqPreset::BroadcastWarm, true, false),
        };
        let routed_apps = target_process.iter().cloned().collect();
        Self {
            personal_volume: 1.0,
            stream_volume: if stream_muted { 0.0 } else { 0.8 },
            muted,
            stream_muted,
            device_id: None,
            target_process,
            routed_apps,
            eq: ChannelEqConfig {
                preset: eq_preset,
                ..Default::default()
            },
        }
    }

    pub fn effective_apps(&self) -> Vec<String> {
        if !self.routed_apps.is_empty() {
            self.routed_apps.clone()
        } else if let Some(ref p) = self.target_process {
            vec![p.clone()]
        } else {
            Vec::new()
        }
    }

    pub fn add_routed_app(&mut self, app: &str) {
        if app.eq_ignore_ascii_case("lightmix-gg.exe") {
            return;
        }
        if self.routed_apps.is_empty() {
            if let Some(ref p) = self.target_process {
                self.routed_apps.push(p.clone());
            }
        }
        if !self
            .routed_apps
            .iter()
            .any(|a| a.eq_ignore_ascii_case(app))
        {
            self.routed_apps.push(app.to_string());
        }
        self.target_process = self.routed_apps.first().cloned();
    }

    pub fn remove_routed_app(&mut self, app: &str) {
        if self.routed_apps.is_empty() {
            if let Some(ref p) = self.target_process {
                if !p.eq_ignore_ascii_case(app) {
                    self.routed_apps.push(p.clone());
                }
            }
        } else {
            self.routed_apps.retain(|a| !a.eq_ignore_ascii_case(app));
        }
        self.target_process = self.routed_apps.first().cloned();
    }
}

fn default_eq_balanced() -> EqPreset {
    EqPreset::Balanced
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FriendDeckSlot {
    pub device_id: Option<String>,
    pub volume: f32, // 0.0..=1.0
    #[serde(default = "default_eq_balanced")]
    pub eq_preset: EqPreset,
    #[serde(default)]
    pub apps: Vec<String>,
}

impl Default for FriendDeckSlot {
    fn default() -> Self {
        Self {
            device_id: None,
            volume: 1.0,
            eq_preset: EqPreset::Balanced,
            apps: Vec::new(),
        }
    }
}

fn default_friend_decks() -> Vec<FriendDeckSlot> {
    vec![FriendDeckSlot::default()]
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchPartyDeviceConfig {
    pub included: bool,
    pub volume: f32, // 0.0..=1.0
    #[serde(default = "default_eq_balanced")]
    pub eq_preset: EqPreset,
    #[serde(default)]
    pub per_app_routing: bool,
    #[serde(default)]
    pub excluded_apps: HashSet<String>,
    #[serde(default)]
    pub app_volumes: HashMap<String, f32>,
}

impl Default for WatchPartyDeviceConfig {
    fn default() -> Self {
        Self {
            included: false,
            volume: 1.0,
            eq_preset: EqPreset::Balanced,
            per_app_routing: false,
            excluded_apps: HashSet::new(),
            app_volumes: HashMap::new(),
        }
    }
}

impl WatchPartyDeviceConfig {
    pub fn app_volume(&self, app: &str) -> f32 {
        self.app_volumes
            .get(&app.to_lowercase())
            .copied()
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
    }

    pub fn set_app_volume(&mut self, app: &str, vol: f32) {
        let clamped = vol.clamp(0.0, 1.0);
        let key = app.to_lowercase();
        if clamped >= 0.999 {
            self.app_volumes.remove(&key);
        } else {
            self.app_volumes.insert(key, clamped);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FriendRoutingRule {
    pub enabled: bool,
    pub apps: Vec<String>,
    pub volume: f32,
    pub eq_preset: EqPreset,
}

impl Default for FriendRoutingRule {
    fn default() -> Self {
        Self {
            enabled: false,
            apps: Vec::new(),
            volume: 1.0,
            eq_preset: EqPreset::Balanced,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SoundboardModifier {
    Ctrl,
    Alt,
    Shift,
    CtrlShift,
}

impl Default for SoundboardModifier {
    fn default() -> Self {
        Self::Ctrl
    }
}

impl SoundboardModifier {
    pub const ALL: [SoundboardModifier; 4] = [
        SoundboardModifier::Ctrl,
        SoundboardModifier::Alt,
        SoundboardModifier::Shift,
        SoundboardModifier::CtrlShift,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SoundboardModifier::Ctrl => "Ctrl",
            SoundboardModifier::Alt => "Alt",
            SoundboardModifier::Shift => "Shift",
            SoundboardModifier::CtrlShift => "Ctrl+Shift",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SoundboardTriggerKey {
    Key1,
    Key2,
    Key3,
    Key4,
    Key5,
    Key6,
    Key7,
    Key8,
    Key9,
    Key0,
    Numpad1,
    Numpad2,
    Numpad3,
    Numpad4,
    Numpad5,
    Numpad6,
    Numpad7,
    Numpad8,
    Numpad9,
    Numpad0,
}

impl SoundboardTriggerKey {
    pub const ALL: [SoundboardTriggerKey; 20] = [
        SoundboardTriggerKey::Key1,
        SoundboardTriggerKey::Key2,
        SoundboardTriggerKey::Key3,
        SoundboardTriggerKey::Key4,
        SoundboardTriggerKey::Key5,
        SoundboardTriggerKey::Key6,
        SoundboardTriggerKey::Key7,
        SoundboardTriggerKey::Key8,
        SoundboardTriggerKey::Key9,
        SoundboardTriggerKey::Key0,
        SoundboardTriggerKey::Numpad1,
        SoundboardTriggerKey::Numpad2,
        SoundboardTriggerKey::Numpad3,
        SoundboardTriggerKey::Numpad4,
        SoundboardTriggerKey::Numpad5,
        SoundboardTriggerKey::Numpad6,
        SoundboardTriggerKey::Numpad7,
        SoundboardTriggerKey::Numpad8,
        SoundboardTriggerKey::Numpad9,
        SoundboardTriggerKey::Numpad0,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SoundboardTriggerKey::Key1 => "1",
            SoundboardTriggerKey::Key2 => "2",
            SoundboardTriggerKey::Key3 => "3",
            SoundboardTriggerKey::Key4 => "4",
            SoundboardTriggerKey::Key5 => "5",
            SoundboardTriggerKey::Key6 => "6",
            SoundboardTriggerKey::Key7 => "7",
            SoundboardTriggerKey::Key8 => "8",
            SoundboardTriggerKey::Key9 => "9",
            SoundboardTriggerKey::Key0 => "0",
            SoundboardTriggerKey::Numpad1 => "Num 1",
            SoundboardTriggerKey::Numpad2 => "Num 2",
            SoundboardTriggerKey::Numpad3 => "Num 3",
            SoundboardTriggerKey::Numpad4 => "Num 4",
            SoundboardTriggerKey::Numpad5 => "Num 5",
            SoundboardTriggerKey::Numpad6 => "Num 6",
            SoundboardTriggerKey::Numpad7 => "Num 7",
            SoundboardTriggerKey::Numpad8 => "Num 8",
            SoundboardTriggerKey::Numpad9 => "Num 9",
            SoundboardTriggerKey::Numpad0 => "Num 0",
        }
    }

    pub fn default_for(idx: usize) -> Self {
        Self::ALL.get(idx).copied().unwrap_or(SoundboardTriggerKey::Key1)
    }
}

fn default_trigger_key() -> SoundboardTriggerKey {
    SoundboardTriggerKey::Key1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SoundboardSlotConfig {
    pub name: String,
    pub path: Option<String>,
    pub volume: f32,
    #[serde(default = "default_trigger_key")]
    pub trigger_key: SoundboardTriggerKey,
}

impl SoundboardSlotConfig {
    pub fn empty(idx: usize) -> Self {
        Self {
            name: format!("Slot {}", idx + 1),
            path: None,
            volume: 1.0,
            trigger_key: SoundboardTriggerKey::default_for(idx),
        }
    }
}

fn default_noise_gate_db() -> f32 {
    -80.0
}

fn default_mic_boost_db() -> f32 {
    12.0
}

fn default_clear_voice_strength() -> f32 {
    0.85
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub config_version: u32,
    pub streamer_mode: bool,
    pub watch_party_mode: bool,
    #[serde(default = "default_true")]
    pub watch_party_gaming_priority: bool,
    #[serde(default)]
    pub per_friend_routing: bool,
    pub start_minimized_with_windows: bool,
    pub apply_equalizer_apo: bool,
    #[serde(default = "default_noise_gate_db")]
    pub mic_noise_gate_db: f32,
    #[serde(default = "default_true")]
    pub mic_clear_voice: bool,
    #[serde(default = "default_mic_boost_db")]
    pub mic_boost_db: f32,
    #[serde(default = "default_clear_voice_strength")]
    pub mic_clear_voice_strength: f32,
    #[serde(default)]
    pub mic_low_latency: bool,
    #[serde(skip)]
    pub test_live_mix: bool,
    /// -1.0 = full Game, 0.0 = balanced, +1.0 = full Chat
    pub chat_mix: f32,
    pub channels: HashMap<ChannelId, ChannelConfig>,
    #[serde(default)]
    pub app_volumes: HashMap<String, f32>,
    pub watch_party_devices: HashMap<String, WatchPartyDeviceConfig>,
    pub friend_routing: HashMap<String, FriendRoutingRule>,
    #[serde(default = "default_friend_decks")]
    pub friend_decks: Vec<FriendDeckSlot>,
    #[serde(default)]
    pub explicitly_unassigned_apps: Vec<String>,
    pub soundboard_slots: Vec<SoundboardSlotConfig>,
    pub soundboard_master_volume: f32,
    #[serde(default)]
    pub soundboard_modifier: SoundboardModifier,
}

impl Default for AppSettings {
    fn default() -> Self {
        let mut channels = HashMap::new();
        for ch in ChannelId::ALL {
            channels.insert(ch, ChannelConfig::default_for(ch));
        }
        let soundboard_slots = (0..20).map(SoundboardSlotConfig::empty).collect();
        Self {
            config_version: 10,
            streamer_mode: false,
            watch_party_mode: false,
            watch_party_gaming_priority: true,
            per_friend_routing: false,
            start_minimized_with_windows: false,
            apply_equalizer_apo: true,
            mic_noise_gate_db: -80.0,
            mic_clear_voice: true,
            mic_boost_db: 12.0,
            mic_clear_voice_strength: 0.85,
            mic_low_latency: false,
            test_live_mix: false,
            chat_mix: 0.0,
            channels,
            app_volumes: HashMap::new(),
            watch_party_devices: HashMap::new(),
            friend_routing: HashMap::new(),
            friend_decks: default_friend_decks(),
            explicitly_unassigned_apps: Vec::new(),
            soundboard_slots,
            soundboard_master_volume: 1.0,
            soundboard_modifier: SoundboardModifier::Ctrl,
        }
    }
}

impl AppSettings {
    pub fn config_path() -> PathBuf {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                return dir.join("config.json");
            }
        }
        PathBuf::from("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(data) = fs::read_to_string(&path) {
            if let Ok(mut parsed) = serde_json::from_str::<AppSettings>(&data) {
                if parsed.config_version < 3 {
                    for ch in ChannelId::ALL {
                        let mut def = ChannelConfig::default_for(ch);
                        def.personal_volume = 1.0;
                        def.stream_volume = 0.8;
                        def.muted = false;
                        def.stream_muted = matches!(ch, ChannelId::Game | ChannelId::Chat);
                        parsed.channels.insert(ch, def);
                    }
                    parsed.chat_mix = 0.0;
                    parsed.config_version = 4;
                    parsed.friend_decks = default_friend_decks();
                    parsed.save();
                } else {
                    for ch in ChannelId::ALL {
                        parsed
                            .channels
                            .entry(ch)
                            .or_insert_with(|| ChannelConfig::default_for(ch));
                    }
                    if parsed.config_version < 10 {
                        if parsed.config_version < 4 {
                            parsed.friend_decks = default_friend_decks();
                            parsed.watch_party_devices.clear();
                        }
                        if parsed.config_version < 5 {
                            if let Some(mic) = parsed.channels.get_mut(&ChannelId::Mic) {
                                mic.muted = true;
                            }
                        }
                        if parsed.config_version < 9 {
                            if let Some(mic) = parsed.channels.get_mut(&ChannelId::Mic) {
                                mic.eq.preset = EqPreset::BroadcastWarm;
                            }
                            parsed.mic_clear_voice_strength = 0.85;
                            if parsed.mic_clear_voice {
                                parsed.mic_noise_gate_db = -80.0;
                            }
                        }
                        if let Some(master) = parsed.channels.get_mut(&ChannelId::Master) {
                            if (master.personal_volume - 0.70).abs() < 0.015 {
                                master.personal_volume = 1.0;
                            }
                        }
                        parsed.config_version = 10;
                        parsed.save();
                    }
                }
                while parsed.soundboard_slots.len() < 20 {
                    let idx = parsed.soundboard_slots.len();
                    parsed
                        .soundboard_slots
                        .push(SoundboardSlotConfig::empty(idx));
                }

                // Purge stale system/driver/recorder processes from saved routing
                if parsed.purge_blacklisted_apps() {
                    parsed.save();
                }

                return parsed;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        let path = Self::config_path();
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = fs::write(path, json);
        }
    }

    pub fn purge_blacklisted_apps(&mut self) -> bool {
        let mut purged = false;
        for ch in ChannelId::ALL {
            if let Some(cfg) = self.channels.get_mut(&ch) {
                let before = cfg.routed_apps.len();
                cfg.routed_apps
                    .retain(|a| !crate::process_loopback::is_system_noise_exe(a));
                if cfg.routed_apps.len() != before {
                    purged = true;
                }
                if let Some(ref tp) = cfg.target_process {
                    if crate::process_loopback::is_system_noise_exe(tp) {
                        cfg.target_process = cfg.routed_apps.first().cloned();
                        purged = true;
                    }
                }
            }
        }
        let before_unassigned = self.explicitly_unassigned_apps.len();
        self.explicitly_unassigned_apps
            .retain(|a| !crate::process_loopback::is_system_noise_exe(a));
        if self.explicitly_unassigned_apps.len() != before_unassigned {
            purged = true;
        }
        for rule in self.friend_routing.values_mut() {
            let before = rule.apps.len();
            rule.apps
                .retain(|a| !crate::process_loopback::is_system_noise_exe(a));
            if rule.apps.len() != before {
                purged = true;
            }
            if rule.apps.is_empty() && rule.enabled {
                rule.enabled = false;
                purged = true;
            }
        }
        if self.friend_decks.is_empty() {
            self.friend_decks.push(FriendDeckSlot::default());
        } else if self.friend_decks.len() > 5 {
            self.friend_decks.truncate(5);
        }
        if !self.watch_party_mode {
            for slot in self.friend_decks.iter_mut() {
                if slot.device_id.take().is_some() {
                    purged = true;
                }
            }
            for wp in self.watch_party_devices.values_mut() {
                if wp.included {
                    wp.included = false;
                    purged = true;
                }
            }
        }
        for slot in self.friend_decks.iter_mut() {
            let before = slot.apps.len();
            slot.apps
                .retain(|a| !crate::process_loopback::is_system_noise_exe(a));
            if slot.apps.len() != before {
                purged = true;
            }
        }
        purged
    }

    pub fn channel(&self, id: ChannelId) -> &ChannelConfig {
        &self.channels[&id]
    }

    pub fn channel_mut(&mut self, id: ChannelId) -> &mut ChannelConfig {
        self.channels
            .entry(id)
            .or_insert_with(|| ChannelConfig::default_for(id))
    }

    pub fn app_volume(&self, app: &str) -> f32 {
        self.app_volumes
            .get(&app.to_lowercase())
            .copied()
            .unwrap_or(1.0)
            .clamp(0.0, 1.0)
    }

    pub fn set_app_volume(&mut self, app: &str, vol: f32) {
        let clamped = vol.clamp(0.0, 1.0);
        let key = app.to_lowercase();
        if clamped >= 0.999 {
            self.app_volumes.remove(&key);
        } else {
            self.app_volumes.insert(key, clamped);
        }
    }

    pub fn reset_all_app_volumes(&mut self) {
        self.app_volumes.clear();
        for wp in self.watch_party_devices.values_mut() {
            wp.app_volumes.clear();
        }
    }

    pub fn mark_explicitly_unassigned(&mut self, app: &str) {
        if crate::process_loopback::is_system_noise_exe(app) {
            return;
        }
        if !self
            .explicitly_unassigned_apps
            .iter()
            .any(|a| a.eq_ignore_ascii_case(app))
        {
            self.explicitly_unassigned_apps.push(app.to_string());
        }
    }

    pub fn clear_explicitly_unassigned(&mut self, app: &str) {
        self.explicitly_unassigned_apps
            .retain(|a| !a.eq_ignore_ascii_case(app));
    }

    /// Automatically assigns newly detected live audio apps to `MEDIA` unless they are
    /// already assigned to `GAME`/`CHAT`/`MEDIA` or parked in `explicitly_unassigned_apps`.
    pub fn auto_assign_new_audio_apps(
        &mut self,
        active_apps: &[crate::audio_sessions::ActiveAudioApp],
    ) -> bool {
        let mut changed = false;
        for app in active_apps {
            if crate::process_loopback::is_system_noise_exe(&app.process_name) {
                continue;
            }
            let in_any_ch = [ChannelId::Game, ChannelId::Chat, ChannelId::Media]
                .iter()
                .any(|&ch| {
                    self.channel(ch)
                        .effective_apps()
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&app.process_name))
                });
            if in_any_ch {
                continue;
            }
            let is_unassigned = self
                .explicitly_unassigned_apps
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&app.process_name));
            if is_unassigned {
                continue;
            }
            self.channel_mut(ChannelId::Media)
                .add_routed_app(&app.process_name);
            changed = true;
        }
        changed
    }
}

/// Clears any legacy `WATCH_PARTY_OUTPUT_ID` channel override so the user's Top Deck
/// always stays on their chosen/default headset, and resets Friend Deck device assignments
/// when Watch Party turns OFF so Friend slots start cleanly at "Select Output Device (Off)".
pub fn apply_watch_party_channel_override(settings: &mut AppSettings, enable: bool) {
    for ch in [
        ChannelId::Master,
        ChannelId::Game,
        ChannelId::Chat,
        ChannelId::Media,
    ] {
        let cfg = settings.channel_mut(ch);
        if cfg.device_id.as_deref() == Some(WATCH_PARTY_OUTPUT_ID) {
            cfg.device_id = None;
        }
    }
    if !enable {
        for slot in settings.friend_decks.iter_mut() {
            slot.device_id = None;
        }
        for wp in settings.watch_party_devices.values_mut() {
            wp.included = false;
        }
    }
}

/// Writes or removes `--minimized` autostart entry under
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
pub fn set_windows_autostart(enable: bool) -> Result<(), String> {
    const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    const VALUE_NAME: &str = "LightMixGG";

    let subkey_wide: Vec<u16> = RUN_KEY.encode_utf16().chain(std::iter::once(0)).collect();
    let val_wide: Vec<u16> = VALUE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let mut hkey = Default::default();
        let status = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey_wide.as_ptr()),
            0,
            KEY_WRITE,
            &mut hkey,
        );
        if status.is_err() {
            return Err(format!("RegOpenKeyExW failed: {:?}", status));
        }

        let res = if enable {
            let exe = std::env::current_exe().map_err(|e| e.to_string())?;
            let cmd = format!("\"{}\" --minimized", exe.display());
            let cmd_wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let byte_len = (cmd_wide.len() * 2) as u32;
            let bytes = std::slice::from_raw_parts(cmd_wide.as_ptr() as *const u8, byte_len as usize);
            let s = RegSetValueExW(
                hkey,
                PCWSTR(val_wide.as_ptr()),
                0,
                REG_SZ,
                Some(bytes),
            );
            if s.is_err() {
                Err(format!("RegSetValueExW failed: {:?}", s))
            } else {
                Ok(())
            }
        } else {
            let s = RegDeleteValueW(hkey, PCWSTR(val_wide.as_ptr()));
            if s.is_err() {
                Ok(())
            } else {
                Ok(())
            }
        };
        let _ = RegCloseKey(hkey);
        let _ = PWSTR::null();
        res
    }
}
