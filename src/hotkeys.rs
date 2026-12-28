use crate::settings::{AppSettings, SoundboardModifier, SoundboardTriggerKey};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    ToggleMediaToChat,
    StopAllSoundboard,
    TriggerSoundboard(usize), // 0..20
}

fn modifier_to_flags(m: SoundboardModifier) -> Modifiers {
    match m {
        SoundboardModifier::Ctrl => Modifiers::CONTROL,
        SoundboardModifier::Alt => Modifiers::ALT,
        SoundboardModifier::Shift => Modifiers::SHIFT,
        SoundboardModifier::CtrlShift => Modifiers::CONTROL | Modifiers::SHIFT,
    }
}

fn trigger_to_code(k: SoundboardTriggerKey) -> Code {
    match k {
        SoundboardTriggerKey::Key1 => Code::Digit1,
        SoundboardTriggerKey::Key2 => Code::Digit2,
        SoundboardTriggerKey::Key3 => Code::Digit3,
        SoundboardTriggerKey::Key4 => Code::Digit4,
        SoundboardTriggerKey::Key5 => Code::Digit5,
        SoundboardTriggerKey::Key6 => Code::Digit6,
        SoundboardTriggerKey::Key7 => Code::Digit7,
        SoundboardTriggerKey::Key8 => Code::Digit8,
        SoundboardTriggerKey::Key9 => Code::Digit9,
        SoundboardTriggerKey::Key0 => Code::Digit0,
        SoundboardTriggerKey::Numpad1 => Code::Numpad1,
        SoundboardTriggerKey::Numpad2 => Code::Numpad2,
        SoundboardTriggerKey::Numpad3 => Code::Numpad3,
        SoundboardTriggerKey::Numpad4 => Code::Numpad4,
        SoundboardTriggerKey::Numpad5 => Code::Numpad5,
        SoundboardTriggerKey::Numpad6 => Code::Numpad6,
        SoundboardTriggerKey::Numpad7 => Code::Numpad7,
        SoundboardTriggerKey::Numpad8 => Code::Numpad8,
        SoundboardTriggerKey::Numpad9 => Code::Numpad9,
        SoundboardTriggerKey::Numpad0 => Code::Numpad0,
    }
}

pub struct HotkeyManager {
    manager: Option<GlobalHotKeyManager>,
    id_map: HashMap<u32, HotkeyAction>,
    registered_sb_hotkeys: Vec<HotKey>,
}

impl HotkeyManager {
    pub fn new(settings: &AppSettings) -> Self {
        let manager = GlobalHotKeyManager::new().ok();
        let mut id_map = HashMap::new();

        if let Some(ref mgr) = manager {
            // Ctrl+Alt+M -> Toggle Media-to-Chat
            let hk_media = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyM);
            if mgr.register(hk_media).is_ok() {
                id_map.insert(hk_media.id(), HotkeyAction::ToggleMediaToChat);
            }

            // Ctrl+Alt+S -> Stop all Soundboard clips
            let hk_stop = HotKey::new(Some(Modifiers::CONTROL | Modifiers::ALT), Code::KeyS);
            if mgr.register(hk_stop).is_ok() {
                id_map.insert(hk_stop.id(), HotkeyAction::StopAllSoundboard);
            }
        }

        let mut hk_mgr = Self {
            manager,
            id_map,
            registered_sb_hotkeys: Vec::new(),
        };
        hk_mgr.sync_soundboard_hotkeys(settings);
        hk_mgr
    }

    pub fn sync_soundboard_hotkeys(&mut self, settings: &AppSettings) {
        let Some(ref mgr) = self.manager else {
            return;
        };

        if !self.registered_sb_hotkeys.is_empty() {
            let _ = mgr.unregister_all(&self.registered_sb_hotkeys);
            for hk in &self.registered_sb_hotkeys {
                self.id_map.remove(&hk.id());
            }
            self.registered_sb_hotkeys.clear();
        }

        let mods = Some(modifier_to_flags(settings.soundboard_modifier));
        for (idx, slot) in settings.soundboard_slots.iter().enumerate().take(20) {
            let hk = HotKey::new(mods, trigger_to_code(slot.trigger_key));
            if mgr.register(hk).is_ok() {
                self.id_map.insert(hk.id(), HotkeyAction::TriggerSoundboard(idx));
                self.registered_sb_hotkeys.push(hk);
            }
        }
    }

    pub fn poll_actions(&self) -> Vec<HotkeyAction> {
        let mut actions = Vec::new();
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.state == HotKeyState::Pressed {
                if let Some(&action) = self.id_map.get(&event.id) {
                    actions.push(action);
                }
            }
        }
        actions
    }
}
