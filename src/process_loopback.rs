use ringbuf::traits::{Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use std::collections::BTreeSet;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::{implement, Interface, HRESULT, PCWSTR, PROPVARIANT};
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVEFORMATEX,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, BLOB, COINIT_MULTITHREADED};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;

#[repr(C)]
struct RawBlobPropVariant {
    vt: u16,
    w_reserved1: u16,
    w_reserved2: u16,
    w_reserved3: u16,
    blob: BLOB,
}

const SYSTEM_NOISE_EXES: &[&str] = &[
    "lightmix-gg.exe",
    "dynamiclightingsync.exe",
    "voicerecorder.exe",
    "soundrec.exe",
    "soundrecorder.exe",
    "microsoft.windowssoundrecorder.exe",
    "snippingtool.exe",
    "screenclippinghost.exe",
    "obs64.exe",
    "obs32.exe",
    "audacity.exe",
    "atieclxx.exe",
    "amdppkgsvc.exe",
    "amdrsserv.exe",
    "aggregatorhost.exe",
    "csrss.exe",
    "svchost.exe",
    "dwm.exe",
    "lsass.exe",
    "services.exe",
    "smss.exe",
    "wininit.exe",
    "winlogon.exe",
    "fontdrvhost.exe",
    "conhost.exe",
    "runtimebroker.exe",
    "searchindexer.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
    "explorer.exe",
    "spoolsv.exe",
    "sihost.exe",
    "ctfmon.exe",
    "taskhostw.exe",
    "audiodg.exe",
    "dashost.exe",
    "dllhost.exe",
    "wudfhost.exe",
    "registry",
    "system",
    "memory compression",
    "idle",
    "[system process]",
];

pub fn is_system_noise_exe(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    lower.is_empty() || SYSTEM_NOISE_EXES.iter().any(|&n| n == lower)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunningProcessInfo {
    #[allow(dead_code)]
    pub pid: u32,
    pub name: String,
}

/// Enumerates ONLY live sound-producing user/media processes (from `active_audio_apps`),
/// hiding Windows system/driver noise and `lightmix-gg.exe`.
pub fn enumerate_filtered_processes(active_audio_apps: &[String]) -> Vec<RunningProcessInfo> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();

    unsafe {
        if let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };

            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                    let lower = name.to_lowercase();
                    let is_noise = is_system_noise_exe(&name);
                    let has_session = active_audio_apps
                        .iter()
                        .any(|a| a.eq_ignore_ascii_case(&name));

                    if !name.is_empty() && !is_noise && has_session && seen.insert(lower) {
                        found.push(RunningProcessInfo {
                            pid: entry.th32ProcessID,
                            name,
                        });
                    }
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
    }

    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    found
}

pub fn find_all_pids_by_name(exe_name: &str) -> Vec<u32> {
    if exe_name.eq_ignore_ascii_case("lightmix-gg.exe") {
        return Vec::new();
    }
    let mut pids = Vec::new();
    unsafe {
        if let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            let mut entry = PROCESSENTRY32W {
                dwSize: size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            if Process32FirstW(snapshot, &mut entry).is_ok() {
                loop {
                    let len = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                    if name.eq_ignore_ascii_case(exe_name) {
                        pids.push(entry.th32ProcessID);
                    }
                    if Process32NextW(snapshot, &mut entry).is_err() {
                        break;
                    }
                }
            }
            let _ = CloseHandle(snapshot);
        }
    }
    pids
}

pub fn find_pid_by_name(exe_name: &str) -> Option<u32> {
    if exe_name.eq_ignore_ascii_case("lightmix-gg.exe") {
        return None;
    }
    let active_audio_pid = crate::audio_sessions::find_audio_session_pid(exe_name);

    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return active_audio_pid;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut matches: Vec<(u32, u32)> = Vec::new();
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let len = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
                if name.eq_ignore_ascii_case(exe_name) {
                    matches.push((entry.th32ProcessID, entry.th32ParentProcessID));
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);

        // If we found an active audio session PID, walk up its parent chain within the same
        // executable so PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE covers both
        // the root browser process and its AudioService child process via a single root PID.
        if let Some(mut cur_pid) = active_audio_pid {
            let mut visited = std::collections::HashSet::new();
            visited.insert(cur_pid);
            while let Some(&(_, parent_pid)) = matches.iter().find(|&&(p, _)| p == cur_pid) {
                if parent_pid != 0
                    && !visited.contains(&parent_pid)
                    && matches.iter().any(|&(p, _)| p == parent_pid)
                {
                    visited.insert(parent_pid);
                    cur_pid = parent_pid;
                } else {
                    break;
                }
            }
            return Some(cur_pid);
        }

        // Fallback: pick ONLY the root parent PID whose parent is NOT also in `matches`
        matches
            .iter()
            .find(|&&(_, parent)| !matches.iter().any(|&(pid, _)| pid == parent))
            .or_else(|| matches.first())
            .map(|&(pid, _)| pid)
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivationHandler {
    done: Arc<(Mutex<Option<HRESULT>>, Condvar)>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let hr = if let Some(op) = activateoperation {
            let mut result_hr = HRESULT(0);
            let mut unk = None;
            unsafe {
                let _ = op.GetActivateResult(&mut result_hr, &mut unk);
            }
            result_hr
        } else {
            HRESULT(-1)
        };
        let (lock, cvar) = &*self.done;
        if let Ok(mut guard) = lock.lock() {
            *guard = Some(hr);
            cvar.notify_all();
        }
        Ok(())
    }
}

/// Captures stereo `f32` audio from a specific Windows process tree using
/// `ActivateAudioInterfaceAsync` + `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`.
/// Dropping this struct immediately stops the capture thread and releases all buffers (0% CPU, 0 RAM).
pub struct ProcessLoopbackCapture {
    #[allow(dead_code)]
    pub process_name: String,
    #[allow(dead_code)]
    pub sample_rate: u32,
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ProcessLoopbackCapture {
    /// Starts capturing `process_name` and delivers stereo `f32` at `target_sample_rate` Hz.
    pub fn start_with_rate(
        process_name: &str,
        target_sample_rate: u32,
    ) -> Result<(Self, HeapCons<f32>), String> {
        if process_name.eq_ignore_ascii_case("lightmix-gg.exe") {
            return Err("Self-loopback of lightmix-gg.exe is blocked".to_string());
        }
        let pid = find_pid_by_name(process_name)
            .ok_or_else(|| format!("Process '{}' is not currently running", process_name))?;

        let rb = HeapRb::<f32>::new(4800 * 4); // ~200ms capacity to absorb loopback bursts
        let (prod, cons) = rb.split();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop_flag);
        let proc_owned = process_name.to_string();

        let handle = thread::Builder::new()
            .name(format!("loopback-{}", process_name))
            .spawn(move || {
                run_loopback_thread(pid, target_sample_rate.max(8000), prod, stop_clone);
            })
            .map_err(|e| format!("Failed to spawn loopback thread: {e}"))?;

        Ok((
            Self {
                process_name: proc_owned,
                sample_rate: target_sample_rate,
                stop_flag,
                thread: Some(handle),
            },
            cons,
        ))
    }

    /// Starts capturing `process_name` at 48000 Hz stereo `f32`, returning `(capture_handle, consumer)`.
    pub fn start(process_name: &str) -> Result<(Self, HeapCons<f32>), String> {
        Self::start_with_rate(process_name, 48000)
    }
}

impl Drop for ProcessLoopbackCapture {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn run_loopback_thread(
    pid: u32,
    target_rate: u32,
    mut prod: HeapProd<f32>,
    stop: Arc<AtomicBool>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: windows::Win32::Media::Audio::AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };

        let raw_prop = RawBlobPropVariant {
            vt: VT_BLOB.0,
            w_reserved1: 0,
            w_reserved2: 0,
            w_reserved3: 0,
            blob: BLOB {
                cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                pBlobData: &mut params as *mut _ as *mut u8,
            },
        };

        let done = Arc::new((Mutex::new(None), Condvar::new()));
        let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler {
            done: Arc::clone(&done),
        }
        .into();

        let op = match ActivateAudioInterfaceAsync(
            PCWSTR(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK.as_ptr()),
            &IAudioClient::IID,
            Some(&raw_prop as *const RawBlobPropVariant as *const PROPVARIANT),
            &handler,
        ) {
            Ok(o) => o,
            Err(_) => {
                CoUninitialize();
                return;
            }
        };

        // Wait up to 2s for async activation
        {
            let (lock, cvar) = &*done;
            let guard = lock.lock().unwrap();
            let _ = cvar.wait_timeout_while(guard, Duration::from_secs(2), |s| s.is_none());
        }

        let mut hr = HRESULT(0);
        let mut unk = None;
        if op.GetActivateResult(&mut hr, &mut unk).is_err() || hr.is_err() {
            CoUninitialize();
            return;
        }

        let audio_client: IAudioClient = match unk.and_then(|u| u.cast().ok()) {
            Some(c) => c,
            None => {
                CoUninitialize();
                return;
            }
        };

        // Request target_rate stereo 32-bit float first, else fallback to 48000 Hz or mix format
        let make_wfx = |sr: u32| WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
            nChannels: 2,
            nSamplesPerSec: sr,
            nAvgBytesPerSec: sr * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        let mut wfx = make_wfx(target_rate);

        let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        if audio_client
            .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
            .is_err()
        {
            wfx = make_wfx(48000);
            if audio_client
                .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
                .is_err()
            {
                if let Ok(mix_ptr) = audio_client.GetMixFormat() {
                    wfx = *mix_ptr;
                    CoTaskMemFree(Some(mix_ptr as *const _));
                    if audio_client
                        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, &wfx, None)
                        .is_err()
                    {
                        CoUninitialize();
                        return;
                    }
                } else {
                    CoUninitialize();
                    return;
                }
            }
        }

        let event = match CreateEventW(None, false, false, None) {
            Ok(e) => e,
            Err(_) => {
                CoUninitialize();
                return;
            }
        };
        let _ = audio_client.SetEventHandle(event);

        let capture_client: IAudioCaptureClient = match audio_client.GetService() {
            Ok(c) => c,
            Err(_) => {
                let _ = CloseHandle(event);
                CoUninitialize();
                return;
            }
        };

        if audio_client.Start().is_err() {
            let _ = CloseHandle(event);
            CoUninitialize();
            return;
        }

        let channels = wfx.nChannels.max(1) as usize;
        let is_float = wfx.wBitsPerSample == 32;
        let src_rate = wfx.nSamplesPerSec.max(8000);
        let ratio = src_rate as f64 / target_rate as f64;
        let mut phase = 0.0_f64;
        let mut prev_l = 0.0_f32;
        let mut prev_r = 0.0_f32;

        let push_resampled = |l: f32,
                              r: f32,
                              prod: &mut HeapProd<f32>,
                              phase: &mut f64,
                              prev_l: &mut f32,
                              prev_r: &mut f32| {
            if src_rate == target_rate {
                let _ = prod.try_push(l);
                let _ = prod.try_push(r);
                return;
            }
            while *phase < 1.0 {
                let frac = *phase as f32;
                let out_l = *prev_l + (l - *prev_l) * frac;
                let out_r = *prev_r + (r - *prev_r) * frac;
                let _ = prod.try_push(out_l);
                let _ = prod.try_push(out_r);
                *phase += ratio;
            }
            *phase -= 1.0;
            *prev_l = l;
            *prev_r = r;
        };

        while !stop.load(Ordering::Relaxed) {
            let wait = WaitForSingleObject(event, 50);
            if wait != WAIT_OBJECT_0 && stop.load(Ordering::Relaxed) {
                break;
            }

            loop {
                let packet_len = capture_client.GetNextPacketSize().unwrap_or(0);
                if packet_len == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut buf_flags: u32 = 0;

                if capture_client
                    .GetBuffer(&mut data_ptr, &mut num_frames, &mut buf_flags, None, None)
                    .is_err()
                {
                    break;
                }

                let frames = num_frames as usize;
                let silent = (buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;

                if silent || data_ptr.is_null() {
                    for _ in 0..frames {
                        push_resampled(0.0, 0.0, &mut prod, &mut phase, &mut prev_l, &mut prev_r);
                    }
                } else if is_float {
                    let slice = std::slice::from_raw_parts(
                        data_ptr as *const f32,
                        frames * channels,
                    );
                    for f in 0..frames {
                        let l = slice[f * channels];
                        let r = if channels > 1 {
                            slice[f * channels + 1]
                        } else {
                            l
                        };
                        push_resampled(l, r, &mut prod, &mut phase, &mut prev_l, &mut prev_r);
                    }
                } else {
                    let slice = std::slice::from_raw_parts(
                        data_ptr as *const i16,
                        frames * channels,
                    );
                    for f in 0..frames {
                        let l = slice[f * channels] as f32 / 32768.0;
                        let r = if channels > 1 {
                            slice[f * channels + 1] as f32 / 32768.0
                        } else {
                            l
                        };
                        push_resampled(l, r, &mut prod, &mut phase, &mut prev_l, &mut prev_r);
                    }
                }

                let _ = capture_client.ReleaseBuffer(num_frames);
            }
        }

        let _ = audio_client.Stop();
        let _ = CloseHandle(event);
        CoUninitialize();
    }
}
