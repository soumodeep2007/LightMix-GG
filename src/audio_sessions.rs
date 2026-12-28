use std::collections::HashMap;
use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::{CloseHandle, RPC_E_CHANGED_MODE, S_OK};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    eRender, AudioSessionStateActive, AudioSessionStateExpired, IAudioSessionControl2,
    IAudioSessionEnumerator, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ActiveAudioApp {
    pub process_name: String,
    pub pid: u32,
    pub peak: f32,
    pub is_active: bool,
    #[serde(default)]
    pub state: String,
    #[serde(default = "default_vol_one")]
    pub volume: f32,
    #[serde(default)]
    pub endpoint_id: String,
    #[serde(default)]
    pub endpoint_name: String,
    #[serde(default)]
    pub is_muted: bool,
}

fn default_vol_one() -> f32 {
    1.0
}

#[derive(Debug, Clone, Default)]
pub struct AudioSessionSnapshot {
    pub master_peak: f32,
    pub apps: Vec<ActiveAudioApp>,
}

fn ensure_com_init() {
    unsafe {
        let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = (hr, RPC_E_CHANGED_MODE);
    }
}

fn process_name_from_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        let exe = full.rsplit('\\').next().unwrap_or(&full).to_string();
        if crate::process_loopback::is_system_noise_exe(&exe) {
            None
        } else {
            Some(exe)
        }
    }
}

/// Polls Windows Core Audio `IAudioMeterInformation` + `IAudioSessionManager2`
/// across ALL active `eRender` endpoints (read-only: never modifies Windows Volume Mixer).
/// Called only from the background worker thread when the window is visible.
pub fn poll_audio_sessions_and_meters(_preferred_device_id: Option<&str>) -> AudioSessionSnapshot {
    let mut snap = AudioSessionSnapshot::default();
    unsafe {
        ensure_com_init();
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return snap;
        };

        let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return snap;
        };
        let dev_count = collection.GetCount().unwrap_or(0);
        let mut by_name: HashMap<String, ActiveAudioApp> = HashMap::new();

        for d_idx in 0..dev_count {
            let Ok(device) = collection.Item(d_idx) else {
                continue;
            };

            let endpoint_id = device
                .GetId()
                .ok()
                .and_then(|pw| pw.to_string().ok())
                .unwrap_or_default();
            let mut endpoint_name = String::new();
            if let Ok(store) = device.OpenPropertyStore(STGM_READ) {
                if let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName as *const PROPERTYKEY) {
                    endpoint_name = prop.to_string();
                }
            }
            if endpoint_name.is_empty() {
                endpoint_name = format!("Audio Device {}", d_idx + 1);
            }

            if let Ok(master_meter) = device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) {
                if let Ok(peak) = master_meter.GetPeakValue() {
                    snap.master_peak = snap.master_peak.max(peak.clamp(0.0, 1.0));
                }
            }

            let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(session_enum): Result<IAudioSessionEnumerator, _> = mgr.GetSessionEnumerator()
            else {
                continue;
            };

            let count = session_enum.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(ctrl) = session_enum.GetSession(i) else {
                    continue;
                };
                let state_enum = match ctrl.GetState() {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                if state_enum == AudioSessionStateExpired {
                    continue;
                }
                let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                if ctrl2.IsSystemSoundsSession() == S_OK {
                    continue;
                }
                let pid = ctrl2.GetProcessId().unwrap_or(0);
                let Some(exe) = process_name_from_pid(pid) else {
                    continue;
                };
                let is_active = state_enum == AudioSessionStateActive;
                let state_str = if is_active {
                    "Active".to_string()
                } else {
                    "Inactive".to_string()
                };
                let peak = ctrl
                    .cast::<IAudioMeterInformation>()
                    .ok()
                    .and_then(|m| m.GetPeakValue().ok())
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0);
                let (volume, is_muted) = ctrl
                    .cast::<ISimpleAudioVolume>()
                    .ok()
                    .map(|v| {
                        let vol = v.GetMasterVolume().unwrap_or(1.0).clamp(0.0, 1.0);
                        let muted = v.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                        (vol, muted)
                    })
                    .unwrap_or((1.0, false));

                let key = exe.to_lowercase();
                let entry = by_name.entry(key).or_insert_with(|| ActiveAudioApp {
                    process_name: exe,
                    pid,
                    peak: 0.0,
                    is_active: false,
                    state: state_str.clone(),
                    volume,
                    endpoint_id: endpoint_id.clone(),
                    endpoint_name: endpoint_name.clone(),
                    is_muted,
                });
                if peak > entry.peak || (is_active && !entry.is_active) {
                    entry.pid = pid;
                    entry.state = state_str;
                    entry.volume = volume;
                    entry.endpoint_id = endpoint_id.clone();
                    entry.endpoint_name = endpoint_name.clone();
                    entry.is_muted = is_muted;
                }
                entry.peak = entry.peak.max(peak);
                entry.is_active = entry.is_active || is_active;
            }
        }

        let mut apps: Vec<ActiveAudioApp> = by_name.into_values().collect();
        apps.sort_by(|a, b| {
            b.is_active
                .cmp(&a.is_active)
                .then_with(|| a.process_name.to_lowercase().cmp(&b.process_name.to_lowercase()))
        });
        snap.apps = apps;
    }
    snap
}

/// Enumerates every live WASAPI audio session across ALL active `eRender` endpoints
/// without collapsing by executable name (used to detect rogue sessions on unselected physical devices).
pub fn poll_all_render_sessions() -> Vec<ActiveAudioApp> {
    let mut sessions = Vec::new();
    unsafe {
        ensure_com_init();
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return sessions;
        };
        let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return sessions;
        };
        let dev_count = collection.GetCount().unwrap_or(0);
        for d_idx in 0..dev_count {
            let Ok(device) = collection.Item(d_idx) else {
                continue;
            };
            let endpoint_id = device
                .GetId()
                .ok()
                .and_then(|pw| pw.to_string().ok())
                .unwrap_or_default();
            let mut endpoint_name = String::new();
            if let Ok(store) = device.OpenPropertyStore(STGM_READ) {
                if let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName as *const PROPERTYKEY) {
                    endpoint_name = prop.to_string();
                }
            }
            let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(session_enum): Result<IAudioSessionEnumerator, _> = mgr.GetSessionEnumerator()
            else {
                continue;
            };
            let count = session_enum.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(ctrl) = session_enum.GetSession(i) else {
                    continue;
                };
                let state_enum = match ctrl.GetState() {
                    Ok(s) => s,
                    Err(_) => continue,
                };
                if state_enum == AudioSessionStateExpired {
                    continue;
                }
                let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                if ctrl2.IsSystemSoundsSession() == S_OK {
                    continue;
                }
                let pid = ctrl2.GetProcessId().unwrap_or(0);
                let Some(exe) = process_name_from_pid(pid) else {
                    continue;
                };
                let is_active = state_enum == AudioSessionStateActive;
                let state_str = if is_active {
                    "Active".to_string()
                } else {
                    "Inactive".to_string()
                };
                let peak = ctrl
                    .cast::<IAudioMeterInformation>()
                    .ok()
                    .and_then(|m| m.GetPeakValue().ok())
                    .unwrap_or(0.0)
                    .clamp(0.0, 1.0);
                let (volume, is_muted) = ctrl
                    .cast::<ISimpleAudioVolume>()
                    .ok()
                    .map(|v| {
                        let vol = v.GetMasterVolume().unwrap_or(1.0).clamp(0.0, 1.0);
                        let muted = v.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                        (vol, muted)
                    })
                    .unwrap_or((1.0, false));
                sessions.push(ActiveAudioApp {
                    process_name: exe,
                    pid,
                    peak,
                    is_active,
                    state: state_str,
                    volume,
                    endpoint_id: endpoint_id.clone(),
                    endpoint_name: endpoint_name.clone(),
                    is_muted,
                });
            }
        }
    }
    sessions
}

/// Returns the PID of the most active audio session matching `exe_name` (across all active render endpoints).
pub fn find_audio_session_pid(exe_name: &str) -> Option<u32> {
    if exe_name.eq_ignore_ascii_case("lightmix-gg.exe") {
        return None;
    }
    let snap = poll_audio_sessions_and_meters(None);
    snap.apps
        .into_iter()
        .filter(|a| a.process_name.eq_ignore_ascii_case(exe_name) && a.pid != 0)
        .max_by(|a, b| {
            a.is_active
                .cmp(&b.is_active)
                .then_with(|| a.peak.total_cmp(&b.peak))
        })
        .map(|a| a.pid)
}
