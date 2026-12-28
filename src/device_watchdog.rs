use cpal::traits::{DeviceTrait, HostTrait};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::{implement, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eCapture, eMultimedia, eRender, EDataFlow, ERole, IMMDeviceCollection, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator, DEVICE_STATE,
    DEVICE_STATE_ACTIVE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeviceKind {
    VirtualCable,
    HeadsetOrEarbuds,
    Speakers,
    Microphone,
    Other,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    #[allow(dead_code)]
    pub is_render: bool,
    pub is_default: bool,
    pub kind: DeviceKind,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct DeviceSnapshot {
    pub render_devices: Vec<AudioDeviceInfo>,
    pub capture_devices: Vec<AudioDeviceInfo>,
    pub vb_cable_input_id: Option<String>,
    pub vb_cable_output_id: Option<String>,
    pub fallback_render_id: Option<String>,
    pub fallback_capture_id: Option<String>,
    #[serde(default)]
    pub e_multimedia_default_id: Option<String>,
    #[serde(default)]
    pub e_multimedia_default_name: Option<String>,
    #[serde(default)]
    pub e_communications_default_id: Option<String>,
    #[serde(default)]
    pub e_communications_default_name: Option<String>,
    #[serde(default)]
    pub e_communications_is_cable: bool,
    #[serde(default)]
    pub default_capture_is_cable: bool,
}

fn classify_device(name: &str, is_render: bool) -> DeviceKind {
    let lower = name.to_lowercase();
    if lower.contains("cable input")
        || lower.contains("cable output")
        || lower.contains("cable in 16ch")
        || lower.contains("vb-audio")
    {
        DeviceKind::VirtualCable
    } else if lower.contains("headphone")
        || lower.contains("headset")
        || lower.contains("earbud")
        || lower.contains("buds")
        || lower.contains("bluetooth")
        || lower.contains("usb")
    {
        if is_render {
            DeviceKind::HeadsetOrEarbuds
        } else {
            DeviceKind::Microphone
        }
    } else if lower.contains("speaker") || lower.contains("realtek") {
        if is_render {
            DeviceKind::Speakers
        } else {
            DeviceKind::Microphone
        }
    } else if !is_render {
        DeviceKind::Microphone
    } else {
        DeviceKind::Other
    }
}

fn enumerate_wasapi_flow(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    is_render: bool,
) -> Vec<AudioDeviceInfo> {
    let mut list = Vec::new();
    unsafe {
        let default_id = enumerator
            .GetDefaultAudioEndpoint(flow, eMultimedia)
            .ok()
            .and_then(|dev| dev.GetId().ok())
            .and_then(|pw| pw.to_string().ok());

        let collection: IMMDeviceCollection =
            match enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) {
                Ok(c) => c,
                Err(_) => return list,
            };

        let count = collection.GetCount().unwrap_or(0);
        for i in 0..count {
            if let Ok(device) = collection.Item(i) {
                let id = device
                    .GetId()
                    .ok()
                    .and_then(|pw| pw.to_string().ok())
                    .unwrap_or_default();
                let mut name = String::new();
                if let Ok(store) = device.OpenPropertyStore(STGM_READ) {
                    if let Ok(prop) = store.GetValue(&PKEY_Device_FriendlyName as *const PROPERTYKEY) {
                        name = prop.to_string();
                    }
                }
                if name.is_empty() {
                    name = format!("Audio Device {}", i + 1);
                }
                let is_default = default_id.as_deref() == Some(id.as_str());
                let kind = classify_device(&name, is_render);
                list.push(AudioDeviceInfo {
                    id,
                    name,
                    is_render,
                    is_default,
                    kind,
                });
            }
        }
    }
    list
}

fn enumerate_cpal_fallback(is_render: bool) -> Vec<AudioDeviceInfo> {
    let host = cpal::default_host();
    let devices = if is_render {
        host.output_devices().ok()
    } else {
        host.input_devices().ok()
    };
    let mut out = Vec::new();
    if let Some(iter) = devices {
        for (idx, dev) in iter.enumerate() {
            let name = dev
                .name()
                .unwrap_or_else(|_| format!("CPAL Device {}", idx + 1));
            let kind = classify_device(&name, is_render);
            out.push(AudioDeviceInfo {
                id: name.clone(),
                name,
                is_render,
                is_default: idx == 0,
                kind,
            });
        }
    }
    out
}

pub fn scan_devices() -> DeviceSnapshot {
    let mut snap = DeviceSnapshot::default();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        {
            snap.render_devices = enumerate_wasapi_flow(&enumerator, eRender, true);
            snap.capture_devices = enumerate_wasapi_flow(&enumerator, eCapture, false);

            if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
                snap.e_multimedia_default_id =
                    dev.GetId().ok().and_then(|pw| pw.to_string().ok());
            }
            if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, ERole(2)) {
                snap.e_communications_default_id =
                    dev.GetId().ok().and_then(|pw| pw.to_string().ok());
            }
            if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eCapture, eMultimedia) {
                if let Ok(id) = dev.GetId().ok().and_then(|pw| pw.to_string().ok()).ok_or(()) {
                    snap.default_capture_is_cable = snap
                        .capture_devices
                        .iter()
                        .find(|d| d.id == id)
                        .map(|d| d.kind == DeviceKind::VirtualCable)
                        .unwrap_or_else(|| snap.vb_cable_output_id.as_deref() == Some(id.as_str()));
                }
            }
        }
    }
    snap.e_multimedia_default_name = snap
        .e_multimedia_default_id
        .as_deref()
        .and_then(|id| snap.render_devices.iter().find(|d| d.id == id))
        .map(|d| d.name.clone());
    snap.e_communications_default_name = snap
        .e_communications_default_id
        .as_deref()
        .and_then(|id| snap.render_devices.iter().find(|d| d.id == id))
        .map(|d| d.name.clone());
    snap.e_communications_is_cable = snap
        .e_communications_default_name
        .as_deref()
        .map(|n| n.to_lowercase().contains("cable"))
        .unwrap_or(false);

    if snap.render_devices.is_empty() {
        snap.render_devices = enumerate_cpal_fallback(true);
    }
    if snap.capture_devices.is_empty() {
        snap.capture_devices = enumerate_cpal_fallback(false);
    }

    // Auto-detect VB-Audio Virtual Cable Input (Render) & Output (Capture)
    snap.vb_cable_input_id = snap
        .render_devices
        .iter()
        .find(|d| d.name.to_lowercase().contains("cable input"))
        .map(|d| d.id.clone());

    snap.vb_cable_output_id = snap
        .capture_devices
        .iter()
        .find(|d| d.name.to_lowercase().contains("cable output"))
        .map(|d| d.id.clone());

    // Never expose CABLE Output as a selectable Capture microphone in the MIC dropdown
    // to prevent audio feedback loops.
    snap.capture_devices
        .retain(|d| !d.name.to_lowercase().contains("cable output"));

    // Fallback render: strictly prefer eMultimedia non-virtual, non-HFP device.
    let is_hfp = |name: &str| {
        let l = name.to_lowercase();
        l.contains("hands-free") || l.contains("hfp") || l.contains("ag audio")
    };
    snap.fallback_render_id = snap
        .render_devices
        .iter()
        .find(|d| d.is_default && d.kind != DeviceKind::VirtualCable && !is_hfp(&d.name))
        .or_else(|| {
            snap.render_devices.iter().find(|d| {
                d.kind == DeviceKind::HeadsetOrEarbuds
                    && !d.name.to_lowercase().contains("cable")
                    && !is_hfp(&d.name)
            })
        })
        .or_else(|| {
            snap.render_devices.iter().find(|d| {
                d.kind == DeviceKind::Speakers
                    && !d.name.to_lowercase().contains("cable")
                    && !is_hfp(&d.name)
            })
        })
        .or_else(|| {
            snap.render_devices
                .iter()
                .find(|d| d.kind != DeviceKind::VirtualCable && !is_hfp(&d.name))
        })
        .or_else(|| {
            snap.render_devices
                .iter()
                .find(|d| d.kind != DeviceKind::VirtualCable)
        })
        .map(|d| d.id.clone());

    // Fallback capture: prefer default non-virtual mic
    snap.fallback_capture_id = snap
        .capture_devices
        .iter()
        .find(|d| d.is_default && d.kind != DeviceKind::VirtualCable)
        .or_else(|| {
            snap.capture_devices
                .iter()
                .find(|d| d.kind != DeviceKind::VirtualCable)
        })
        .map(|d| d.id.clone());

    snap
}

#[implement(IMMNotificationClient)]
struct NotificationClient {
    dirty: Arc<AtomicBool>,
}

impl IMMNotificationClient_Impl for NotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn OnDeviceAdded(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _pwstrdeviceid: &PCWSTR) -> windows::core::Result<()> {
        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        _flow: EDataFlow,
        _role: ERole,
        _pwstrdefaultdeviceid: &PCWSTR,
    ) -> windows::core::Result<()> {
        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _pwstrdeviceid: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        self.dirty.store(true, Ordering::SeqCst);
        Ok(())
    }
}

/// Watches Windows audio device hot-plug/unplug events via `IMMNotificationClient`
/// and updates the shared `DeviceSnapshot` within <300ms.
pub struct DeviceWatchdog {
    snapshot: Arc<Mutex<DeviceSnapshot>>,
    changed_flag: Arc<AtomicBool>,
    stop_flag: Arc<AtomicBool>,
    _thread: Option<JoinHandle<()>>,
}

impl DeviceWatchdog {
    pub fn start() -> Self {
        let initial = scan_devices();
        let snapshot = Arc::new(Mutex::new(initial));
        let changed_flag = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let snap_clone = Arc::clone(&snapshot);
        let changed_clone = Arc::clone(&changed_flag);
        let stop_clone = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("lightmix-device-watchdog".to_string())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let dirty = Arc::new(AtomicBool::new(false));

                let enumerator = CoCreateInstance::<_, IMMDeviceEnumerator>(
                    &MMDeviceEnumerator,
                    None,
                    CLSCTX_ALL,
                )
                .ok();

                let client: Option<IMMNotificationClient> = if enumerator.is_some() {
                    let c: IMMNotificationClient = NotificationClient {
                        dirty: Arc::clone(&dirty),
                    }
                    .into();
                    if let Some(ref en) = enumerator {
                        let _ = en.RegisterEndpointNotificationCallback(&c);
                    }
                    Some(c)
                } else {
                    None
                };

                while !stop_clone.load(Ordering::Relaxed) {
                    if dirty.swap(false, Ordering::SeqCst) {
                        // Small 80ms coalesce window, well under 300ms fallback target
                        thread::sleep(Duration::from_millis(80));
                        let updated = scan_devices();
                        if let Ok(mut guard) = snap_clone.lock() {
                            *guard = updated;
                        }
                        changed_clone.store(true, Ordering::SeqCst);
                    }
                    thread::sleep(Duration::from_millis(100));
                }

                if let (Some(en), Some(c)) = (enumerator, client) {
                    let _ = en.UnregisterEndpointNotificationCallback(&c);
                }
                CoUninitialize();
            })
            .ok();

        Self {
            snapshot,
            changed_flag,
            stop_flag,
            _thread: handle,
        }
    }

    pub fn snapshot(&self) -> DeviceSnapshot {
        self.snapshot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Returns true once whenever a hot-plug/unplug event updated the device list.
    pub fn take_changed(&self) -> bool {
        self.changed_flag.swap(false, Ordering::SeqCst)
    }

    pub fn force_refresh(&self) {
        let updated = scan_devices();
        if let Ok(mut guard) = self.snapshot.lock() {
            *guard = updated;
        }
        self.changed_flag.store(true, Ordering::SeqCst);
    }
}

impl Drop for DeviceWatchdog {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }
}
