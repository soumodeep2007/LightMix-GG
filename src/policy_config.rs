use crate::audio_sessions::poll_all_render_sessions;
use crate::device_watchdog::{DeviceKind, DeviceSnapshot};
use crate::process_loopback::find_all_pids_by_name;
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use windows::core::{IInspectable, Interface, GUID, HRESULT, HSTRING, PCWSTR};
use windows::Win32::Foundation::BOOL;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, EDataFlow, ERole, IAudioSessionControl2,
    IAudioSessionEnumerator, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
    MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::WinRT::RoGetActivationFactory;

// Windows 10/11 IAudioPolicyConfigFactory GUIDs
const IID_POLICY_CONFIG_WIN11: GUID = GUID::from_u128(0xab3d4648_e242_459f_b02f_541c70306324);
const IID_POLICY_CONFIG_WIN10: GUID = GUID::from_u128(0x2a59116d_6c4f_45e0_a74f_707e3fef9258);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SinkStatus {
    Isolated { sink_id: String, sink_name: String },
    NoVirtualSink,
}

static GLOBAL_REDIRECTED_PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
static GLOBAL_MUTED_SESSION_PIDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();
static LAST_POLICY_STATUS: OnceLock<Mutex<String>> = OnceLock::new();
static PENDING_REOPEN_APPS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn tracked_pids() -> &'static Mutex<HashSet<u32>> {
    GLOBAL_REDIRECTED_PIDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn muted_session_pids() -> &'static Mutex<HashSet<u32>> {
    GLOBAL_MUTED_SESSION_PIDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn record_policy_status(msg: String) {
    if let Ok(mut g) = LAST_POLICY_STATUS.get_or_init(|| Mutex::new("Not yet invoked".to_string())).lock() {
        *g = msg;
    }
}

pub fn last_policy_config_status() -> String {
    let base = LAST_POLICY_STATUS
        .get_or_init(|| Mutex::new("Not yet invoked".to_string()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "Unknown".to_string());
    let pending = PENDING_REOPEN_APPS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    if pending.is_empty() {
        base
    } else {
        format!("{} | [Pending stream reopen on {}]", base, pending.join(", "))
    }
}

#[repr(C)]
struct PolicyConfigVtbl {
    base: [usize; 25], // IInspectable (6) + 19 methods
    set_persisted_default_audio_endpoint: unsafe extern "system" fn(
        this: *mut std::ffi::c_void,
        process_id: u32,
        flow: EDataFlow,
        role: ERole,
        device_id: *mut std::ffi::c_void,
    ) -> HRESULT,
    get_persisted_default_audio_endpoint: unsafe extern "system" fn(
        this: *mut std::ffi::c_void,
        process_id: u32,
        flow: EDataFlow,
        role: ERole,
        device_id: *mut *mut std::ffi::c_void,
    ) -> HRESULT,
    clear_all_persisted: unsafe extern "system" fn(this: *mut std::ffi::c_void) -> HRESULT,
}

unsafe fn get_policy_factory() -> Option<IInspectable> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    let class_id = HSTRING::from("Windows.Media.Internal.AudioPolicyConfig");

    if let Ok(factory) = RoGetActivationFactory::<IInspectable>(&class_id) {
        let mut out_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
        if factory
            .query(&IID_POLICY_CONFIG_WIN11, &mut out_ptr)
            .is_ok()
            && !out_ptr.is_null()
        {
            return Some(IInspectable::from_raw(out_ptr));
        }
        if factory
            .query(&IID_POLICY_CONFIG_WIN10, &mut out_ptr)
            .is_ok()
            && !out_ptr.is_null()
        {
            return Some(IInspectable::from_raw(out_ptr));
        }
    }
    None
}

fn format_swd_device_id(mmdevice_id: &str) -> HSTRING {
    if mmdevice_id.is_empty() {
        HSTRING::new()
    } else if mmdevice_id.starts_with(r"\\?\SWD#") {
        HSTRING::from(mmdevice_id)
    } else {
        HSTRING::from(format!(
            r"\\?\SWD#MMDEVAPI#{}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}",
            mmdevice_id
        ))
    }
}

/// Sets or clears (`None`) the persisted Windows audio output endpoint for a specific PID.
/// Returns `(success, last_hresult)`.
pub fn set_process_output_endpoint(pid: u32, device_id: Option<&str>) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Some(factory) = get_policy_factory() else {
            record_policy_status(format!(
                "PID {} -> {:?}: IAudioPolicyConfigFactory unavailable",
                pid, device_id
            ));
            return false;
        };
        let raw = factory.as_raw();
        let vtbl = &**(raw as *const *const PolicyConfigVtbl);
        let hstr = match device_id {
            Some(id) => format_swd_device_id(id),
            None => HSTRING::new(),
        };
        let hstr_abi: *mut std::ffi::c_void = std::mem::transmute_copy(&hstr);
        let mut ok = true;
        let mut last_hr = HRESULT(0);
        for role in [eConsole, eMultimedia, eCommunications] {
            let hr = (vtbl.set_persisted_default_audio_endpoint)(raw, pid, eRender, role, hstr_abi);
            last_hr = hr;
            if hr.is_err() {
                ok = false;
            }
        }
        record_policy_status(format!(
            "PID {} -> {} (HRESULT=0x{:08X}, ok={})",
            pid,
            device_id.unwrap_or("WindowsDefault"),
            last_hr.0 as u32,
            ok
        ));
        ok
    }
}

/// Applies `ISimpleAudioVolume::SetMasterVolume` and/or `SetMute` on active render sessions
/// matching `(pid, endpoint_id)` on physical (non-virtual) render endpoints.
/// Never modifies Windows Master Endpoint Volume (`IAudioEndpointVolume`).
fn set_session_volume_and_mute_for_targets(
    targets: &HashMap<(u32, String), (Option<f32>, Option<bool>)>,
    devices: &DeviceSnapshot,
) {
    if targets.is_empty() {
        return;
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return;
        };
        let Ok(collection) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return;
        };
        let count = collection.GetCount().unwrap_or(0);
        for d_idx in 0..count {
            let Ok(device) = collection.Item(d_idx) else {
                continue;
            };
            let dev_id = device
                .GetId()
                .ok()
                .and_then(|pw| pw.to_string().ok())
                .unwrap_or_default();
            let is_virtual = devices
                .render_devices
                .iter()
                .find(|d| d.id == dev_id)
                .map(|d| d.kind == DeviceKind::VirtualCable)
                .unwrap_or(false);
            if is_virtual {
                continue;
            }
            let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(session_enum): Result<IAudioSessionEnumerator, _> = mgr.GetSessionEnumerator()
            else {
                continue;
            };
            let scount = session_enum.GetCount().unwrap_or(0);
            for i in 0..scount {
                let Ok(ctrl) = session_enum.GetSession(i) else {
                    continue;
                };
                let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let spid = ctrl2.GetProcessId().unwrap_or(0);
                let action = targets
                    .get(&(spid, dev_id.clone()))
                    .or_else(|| targets.get(&(spid, String::new())));
                if let Some(&(vol_opt, mute_opt)) = action {
                    if let Ok(vol) = ctrl.cast::<ISimpleAudioVolume>() {
                        if let Some(target_v) = vol_opt {
                            let cur_v = vol.GetMasterVolume().unwrap_or(1.0);
                            if (cur_v - target_v).abs() > 0.005 {
                                let _ = vol.SetMasterVolume(target_v.clamp(0.0, 1.0), std::ptr::null());
                            }
                        }
                        if let Some(mute) = mute_opt {
                            let cur_m = vol.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                            if cur_m != mute {
                                let _ = vol.SetMute(BOOL(if mute { 1 } else { 0 }), std::ptr::null());
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Restores `SetMasterVolume(1.0)` and `SetMute(FALSE)` on all WASAPI sessions modified by LightMix-GG.
pub fn restore_all_muted_sessions(devices: &DeviceSnapshot) {
    let pids: HashSet<u32> = {
        if let Ok(mut guard) = muted_session_pids().lock() {
            let set = guard.clone();
            guard.clear();
            set
        } else {
            HashSet::new()
        }
    };
    let targets: HashMap<(u32, String), (Option<f32>, Option<bool>)> = pids
        .into_iter()
        .map(|p| ((p, String::new()), (Some(1.0), Some(false))))
        .collect();
    set_session_volume_and_mute_for_targets(&targets, devices);
}

/// Ensures ALL physical headphones/speakers are unmuted (`SetMute(false)`) so LightMix-GG
/// never blocks or mutes any physical device.
pub fn unmute_all_physical_devices(devices: &DeviceSnapshot) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return;
        };
        for dev in &devices.render_devices {
            if dev.kind == DeviceKind::VirtualCable {
                continue;
            }
            let wide: Vec<u16> = dev.id.encode_utf16().chain(std::iter::once(0)).collect();
            if let Ok(mm_dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) {
                if let Ok(ep_vol) = mm_dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None) {
                    if ep_vol.GetMute().map(|b| b.as_bool()).unwrap_or(false) {
                        let _ = ep_vol.SetMute(BOOL(0), std::ptr::null());
                    }
                }
            }
        }
    }
}

/// Clears any stale persisted Windows endpoint overrides pointing to `CABLE In 16ch`.
pub fn clear_stale_cable_16ch_persisted_endpoints(devices: &DeviceSnapshot) {
    let cable_16ch_ids: HashSet<String> = devices
        .render_devices
        .iter()
        .filter(|d| d.name.to_lowercase().contains("cable in 16ch"))
        .map(|d| d.id.clone())
        .collect();
    if cable_16ch_ids.is_empty() {
        return;
    }

    let mut pids_to_clear: HashSet<u32> = HashSet::new();
    for s in poll_all_render_sessions() {
        if cable_16ch_ids.contains(&s.endpoint_id) && s.pid != 0 {
            pids_to_clear.insert(s.pid);
        }
    }

    unsafe {
        if let Some(factory) = get_policy_factory() {
            let raw = factory.as_raw();
            let vtbl = &**(raw as *const *const PolicyConfigVtbl);
            for s in poll_all_render_sessions() {
                if s.pid == 0 {
                    continue;
                }
                let mut out_ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                let hr = (vtbl.get_persisted_default_audio_endpoint)(
                    raw,
                    s.pid,
                    eRender,
                    eMultimedia,
                    &mut out_ptr,
                );
                if hr.is_ok() && !out_ptr.is_null() {
                    let hstr: HSTRING = std::mem::transmute(out_ptr);
                    let val = hstr.to_string_lossy();
                    if cable_16ch_ids.iter().any(|id| val.contains(id)) {
                        pids_to_clear.insert(s.pid);
                    }
                }
            }
        }
    }

    for pid in pids_to_clear {
        let _ = set_process_output_endpoint(pid, None);
    }
}

/// Restores all PIDs previously redirected by LightMix-GG back to Windows Default Output.
pub fn restore_all_redirected_apps() {
    let pids: Vec<u32> = {
        if let Ok(mut guard) = tracked_pids().lock() {
            let list: Vec<u32> = guard.iter().copied().collect();
            guard.clear();
            list
        } else {
            Vec::new()
        }
    };
    for pid in pids {
        let _ = set_process_output_endpoint(pid, None);
    }
}

/// Strictly virtual-only 2-channel dummy sink selector.
/// NEVER picks `CABLE In 16ch` (which breaks Chromium & collides with Streamer Mode)
/// and NEVER picks any physical headphone, earbud, or speaker.
/// Allows a secondary 2-channel virtual cable first, or `CABLE Input` ONLY when `streamer_mode == false`.
pub fn select_isolation_sink(devices: &DeviceSnapshot, streamer_mode: bool) -> SinkStatus {
    // 1. Prefer a secondary 2-channel virtual sink if installed (never `cable in 16ch` or `cable input`)
    if let Some(dev) = devices.render_devices.iter().find(|d| {
        let lower = d.name.to_lowercase();
        d.kind == DeviceKind::VirtualCable
            && !lower.contains("16ch")
            && !lower.contains("cable input")
            && !lower.contains("cable output")
    }) {
        return SinkStatus::Isolated {
            sink_id: dev.id.clone(),
            sink_name: dev.name.clone(),
        };
    }

    // 2. Allow `CABLE Input` ONLY when Streamer Mode is OFF
    if !streamer_mode {
        if let Some(dev) = devices.render_devices.iter().find(|d| {
            let lower = d.name.to_lowercase();
            d.kind == DeviceKind::VirtualCable
                && lower.contains("cable input")
                && !lower.contains("16ch")
        }) {
            return SinkStatus::Isolated {
                sink_id: dev.id.clone(),
                sink_name: dev.name.clone(),
            };
        }
    }

    SinkStatus::NoVirtualSink
}

/// Synchronizes per-app Windows endpoint redirections to the virtual dummy sink
/// and restores unrouted apps back to Windows Default Output.
/// Calls `IPolicyConfig::SetPersistedDefaultAudioEndpoint` STRICTLY ONCE per PID
/// when first assigned or when its target endpoint actually changes, preventing
/// Chromium/YouTube `AUDCLNT_E_DEVICE_INVALIDATED` stream errors.
pub struct PolicyIsolationManager {
    active_redirects: HashMap<u32, (String, String)>, // pid -> (exe, sink_id)
    last_assigned: HashMap<u32, Option<String>>,    // pid -> last endpoint sent to IPolicyConfig
    modified_targets: HashMap<(u32, String), (Option<f32>, Option<bool>)>,
}

impl PolicyIsolationManager {
    pub fn new() -> Self {
        Self {
            active_redirects: HashMap::new(),
            last_assigned: HashMap::new(),
            modified_targets: HashMap::new(),
        }
    }

    pub fn sync_isolated_apps(
        &mut self,
        managed_apps: &[String],
        unassigned_apps: &[String],
        hybrid_app_gains: &HashMap<String, (f32, bool)>,
        wp_app_targets: &HashMap<String, Vec<(String, f32)>>,
        allowed_physical_endpoints: &HashSet<String>,
        sink: &SinkStatus,
        devices: &DeviceSnapshot,
    ) {
        let sink_id = match sink {
            SinkStatus::Isolated { sink_id, .. } => Some(sink_id.as_str()),
            SinkStatus::NoVirtualSink => None,
        };

        let all_sessions = poll_all_render_sessions();

        // Compute desired per-PID endpoint overrides:
        // - Case 2 (!in_top && wp_targets non-empty): route ALL PIDs (ToolHelp + live WASAPI session PIDs)
        //   directly to wp_targets[0] via SetPersistedDefaultAudioEndpoint, even in Mode A (NoVirtualSink).
        // - Mode B (sink_id is Some) for Top Deck / unassigned apps: route to dummy sink.
        let mut desired_pid_endpoints: HashMap<u32, (String, String)> = HashMap::new();

        for (lower_app, wp_list) in wp_app_targets {
            if !hybrid_app_gains.contains_key(lower_app) && !wp_list.is_empty() {
                let target_wp_dev = &wp_list[0].0;
                for pid in find_all_pids_by_name(lower_app) {
                    desired_pid_endpoints
                        .insert(pid, (lower_app.clone(), target_wp_dev.clone()));
                }
                for s in &all_sessions {
                    if s.pid != 0 && s.process_name.eq_ignore_ascii_case(lower_app) {
                        desired_pid_endpoints
                            .insert(s.pid, (s.process_name.clone(), target_wp_dev.clone()));
                    }
                }
            }
        }

        if let Some(dummy_sink) = sink_id {
            for exe in managed_apps {
                if crate::process_loopback::is_system_noise_exe(exe) {
                    continue;
                }
                for pid in find_all_pids_by_name(exe) {
                    desired_pid_endpoints
                        .entry(pid)
                        .or_insert_with(|| (exe.clone(), dummy_sink.to_string()));
                }
            }
        }

        let to_restore: Vec<u32> = self
            .active_redirects
            .iter()
            .filter(|(pid, (_, cur_sink))| {
                desired_pid_endpoints
                    .get(pid)
                    .map(|(_, target)| target != cur_sink)
                    .unwrap_or(true)
            })
            .map(|(pid, _)| *pid)
            .collect();

        for pid in to_restore {
            if !matches!(self.last_assigned.get(&pid), Some(None)) {
                let _ = set_process_output_endpoint(pid, None);
                self.last_assigned.insert(pid, None);
            }
            self.active_redirects.remove(&pid);
            if let Ok(mut g) = tracked_pids().lock() {
                g.remove(&pid);
            }
        }

        for (pid, (exe, target_ep)) in &desired_pid_endpoints {
            let already_at_target = matches!(
                self.last_assigned.get(pid),
                Some(Some(prev)) if prev == target_ep
            );
            if !already_at_target {
                if set_process_output_endpoint(*pid, Some(target_ep)) {
                    self.last_assigned.insert(*pid, Some(target_ep.clone()));
                    self.active_redirects
                        .insert(*pid, (exe.clone(), target_ep.clone()));
                    if let Ok(mut g) = tracked_pids().lock() {
                        g.insert(*pid);
                    }
                }
            } else if !self.active_redirects.contains_key(pid) {
                self.active_redirects
                    .insert(*pid, (exe.clone(), target_ep.clone()));
            }
        }

        // Exact 4-case physical-endpoint session control via IAudioSessionManager2:
        let mut desired_modifications: HashMap<(u32, String), (Option<f32>, Option<bool>)> =
            HashMap::new();
        let mut pending_reopen: Vec<String> = Vec::new();

        for s in &all_sessions {
            if crate::process_loopback::is_system_noise_exe(&s.process_name) || s.pid == 0 {
                continue;
            }
            let on_virtual = devices
                .render_devices
                .iter()
                .find(|d| d.id == s.endpoint_id)
                .map(|d| d.kind == DeviceKind::VirtualCable)
                .unwrap_or(false);
            if on_virtual {
                continue;
            }

            let lower = s.process_name.to_lowercase();
            let in_top = hybrid_app_gains.get(&lower).copied();
            let wp_list = wp_app_targets.get(&lower);
            let is_unassigned = unassigned_apps
                .iter()
                .any(|u| u.eq_ignore_ascii_case(&s.process_name));

            if let Some(wp_targets) = wp_list.filter(|v| !v.is_empty()) {
                if let Some((gain, muted)) = in_top {
                    // Case 3: Active on BOTH Top Deck + 1+ Watch Party devices
                    if sink_id.is_none() && allowed_physical_endpoints.contains(&s.endpoint_id) {
                        desired_modifications.insert(
                            (s.pid, s.endpoint_id.clone()),
                            (Some(gain.clamp(0.0, 1.0)), Some(muted)),
                        );
                    } else if !allowed_physical_endpoints.contains(&s.endpoint_id) {
                        desired_modifications
                            .insert((s.pid, s.endpoint_id.clone()), (Some(1.0), Some(true)));
                    }
                } else {
                    // Case 2: Watch-Party-Only (Unassigned on Top Deck + Enabled on 1+ Watch Party devices)
                    // First Watch Party device gets direct routed stream unmuted & scaled; primary headset stays 100% SILENT.
                    let (ref first_wp_dev, first_wp_vol) = wp_targets[0];
                    if &s.endpoint_id == first_wp_dev {
                        desired_modifications.insert(
                            (s.pid, s.endpoint_id.clone()),
                            (Some(first_wp_vol.clamp(0.0, 1.0)), Some(false)),
                        );
                    } else {
                        desired_modifications
                            .insert((s.pid, s.endpoint_id.clone()), (Some(1.0), Some(true)));
                        if !pending_reopen
                            .iter()
                            .any(|p| p.eq_ignore_ascii_case(&s.process_name))
                        {
                            pending_reopen.push(s.process_name.clone());
                        }
                    }
                }
            } else if let Some((gain, muted)) = in_top {
                // Case 1: Top Deck ONLY
                if sink_id.is_none() {
                    if allowed_physical_endpoints.contains(&s.endpoint_id) {
                        desired_modifications.insert(
                            (s.pid, s.endpoint_id.clone()),
                            (Some(gain.clamp(0.0, 1.0)), Some(muted)),
                        );
                    } else {
                        desired_modifications
                            .insert((s.pid, s.endpoint_id.clone()), (Some(1.0), Some(true)));
                    }
                } else if !allowed_physical_endpoints.contains(&s.endpoint_id) {
                    desired_modifications
                        .insert((s.pid, s.endpoint_id.clone()), (Some(1.0), Some(true)));
                }
            } else if is_unassigned {
                // Case 4: Unassigned/Muted on Top Deck + NOT enabled on any Watch Party device
                desired_modifications
                    .insert((s.pid, s.endpoint_id.clone()), (Some(1.0), Some(true)));
            }
        }

        let mut to_apply: HashMap<(u32, String), (Option<f32>, Option<bool>)> = HashMap::new();
        for key in self.modified_targets.keys() {
            if !desired_modifications.contains_key(key) {
                to_apply.insert(key.clone(), (Some(1.0), Some(false)));
            }
        }
        for (key, val) in &desired_modifications {
            if self.modified_targets.get(key) != Some(val) {
                to_apply.insert(key.clone(), *val);
            }
        }

        if !to_apply.is_empty() {
            set_session_volume_and_mute_for_targets(&to_apply, devices);
        }
        self.modified_targets = desired_modifications;
        if let Ok(mut g) = muted_session_pids().lock() {
            *g = self.modified_targets.keys().map(|(p, _)| *p).collect();
        }
        if let Ok(mut g) = PENDING_REOPEN_APPS.get_or_init(|| Mutex::new(Vec::new())).lock() {
            *g = pending_reopen;
        }
    }

    pub fn restore_all(&mut self, devices: &DeviceSnapshot) {
        let pids: Vec<u32> = self
            .last_assigned
            .iter()
            .filter_map(|(&pid, ep)| if ep.is_some() { Some(pid) } else { None })
            .collect();
        for pid in pids {
            let _ = set_process_output_endpoint(pid, None);
        }
        if !self.modified_targets.is_empty() {
            let restore_map: HashMap<(u32, String), (Option<f32>, Option<bool>)> = self
                .modified_targets
                .keys()
                .map(|k| (k.clone(), (Some(1.0), Some(false))))
                .collect();
            set_session_volume_and_mute_for_targets(&restore_map, devices);
            self.modified_targets.clear();
        }
        self.active_redirects.clear();
        self.last_assigned.clear();
        restore_all_redirected_apps();
        restore_all_muted_sessions(devices);
    }
}

impl Drop for PolicyIsolationManager {
    fn drop(&mut self) {
        let empty = DeviceSnapshot::default();
        self.restore_all(&empty);
    }
}
