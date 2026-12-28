use crate::audio_sessions::poll_audio_sessions_and_meters;
use crate::device_watchdog::{AudioDeviceInfo, DeviceSnapshot};
use crate::dsp_eq::{sync_equalizer_apo, EqProcessor, SoftLimiter, VocalCompressor, VoiceDspChain};
use crate::policy_config::{
    restore_all_redirected_apps, select_isolation_sink, unmute_all_physical_devices,
    PolicyIsolationManager, SinkStatus,
};
use crate::process_loopback::{is_system_noise_exe, ProcessLoopbackCapture};
use crate::settings::{AppSettings, ChannelEqConfig, ChannelId, WATCH_PARTY_OUTPUT_ID};
use crate::soundboard::SoundboardEngine;
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapRb};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use windows::core::{w, GUID, HRESULT, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eMultimedia, eRender, IAudioCaptureClient, IAudioClient, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};

const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

struct MmcssGuard(Option<HANDLE>);

impl MmcssGuard {
    unsafe fn enter_pro_audio() -> Self {
        let mut task_index = 0_u32;
        let handle = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task_index).ok();
        Self(handle)
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            unsafe {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum SampleEncoding {
    Float32,
    Pcm16,
    Pcm32,
}

#[derive(Clone, Copy)]
struct ParsedWaveFormat {
    sample_rate: u32,
    channels: usize,
    encoding: SampleEncoding,
}

unsafe fn parse_wave_format(wfx_ptr: *const WAVEFORMATEX) -> ParsedWaveFormat {
    let wfx = std::ptr::read_unaligned(wfx_ptr);
    let sample_rate = wfx.nSamplesPerSec.max(8000);
    let channels = (wfx.nChannels as usize).max(1);
    let bits = wfx.wBitsPerSample;
    let tag = wfx.wFormatTag;

    let encoding = if tag == 0xFFFE && wfx.cbSize >= 22 {
        let ext = std::ptr::read_unaligned(wfx_ptr as *const WAVEFORMATEXTENSIBLE);
        let sub = std::ptr::addr_of!(ext.SubFormat).read_unaligned();
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT && bits == 32 {
            SampleEncoding::Float32
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 16 {
            SampleEncoding::Pcm16
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM && bits == 32 {
            SampleEncoding::Pcm32
        } else if bits == 32 {
            SampleEncoding::Float32
        } else {
            SampleEncoding::Pcm16
        }
    } else if tag == 0x0003 && bits == 32 {
        SampleEncoding::Float32
    } else if tag == 0x0001 && bits == 32 {
        SampleEncoding::Pcm32
    } else if bits == 32 {
        SampleEncoding::Float32
    } else {
        SampleEncoding::Pcm16
    };

    ParsedWaveFormat {
        sample_rate,
        channels,
        encoding,
    }
}

struct MicDiagCounters {
    underruns: AtomicU64,
    overruns: AtomicU64,
    discontinuities: AtomicU64,
    ring_fill_ms: AtomicU64,
    capture_rate_hz: AtomicU64,
    capture_channels: AtomicU64,
    render_rate_hz: AtomicU64,
    render_channels: AtomicU64,
    cable_render_active: AtomicBool,
}

impl MicDiagCounters {
    const fn new() -> Self {
        Self {
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            discontinuities: AtomicU64::new(0),
            ring_fill_ms: AtomicU64::new(0),
            capture_rate_hz: AtomicU64::new(0),
            capture_channels: AtomicU64::new(0),
            render_rate_hz: AtomicU64::new(0),
            render_channels: AtomicU64::new(0),
            cable_render_active: AtomicBool::new(false),
        }
    }
}

static MIC_DIAG: MicDiagCounters = MicDiagCounters::new();
static LAST_MIC_STATUS: OnceLock<Mutex<String>> = OnceLock::new();

fn record_mic_status(msg: String) {
    if let Ok(mut g) = LAST_MIC_STATUS
        .get_or_init(|| Mutex::new("Idle (Streamer Mode OFF or Mic Muted)".to_string()))
        .lock()
    {
        *g = msg;
    }
}

pub fn last_mic_capture_status() -> String {
    let base = LAST_MIC_STATUS
        .get_or_init(|| Mutex::new("Idle (Streamer Mode OFF or Mic Muted)".to_string()))
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| "Unknown".to_string());
    let cap_hz = MIC_DIAG.capture_rate_hz.load(Ordering::Relaxed);
    let cap_ch = MIC_DIAG.capture_channels.load(Ordering::Relaxed);
    let ren_hz = MIC_DIAG.render_rate_hz.load(Ordering::Relaxed);
    let ren_ch = MIC_DIAG.render_channels.load(Ordering::Relaxed);
    let fill_ms = MIC_DIAG.ring_fill_ms.load(Ordering::Relaxed);
    let underruns = MIC_DIAG.underruns.load(Ordering::Relaxed);
    let overruns = MIC_DIAG.overruns.load(Ordering::Relaxed);
    let discontinuities = MIC_DIAG.discontinuities.load(Ordering::Relaxed);
    format!(
        "{} | capture_fmt={}Hz/{}ch, render_fmt={}Hz/{}ch, mic_ring_fill_ms={}, mic_underruns={}, mic_overruns={}, capture_discontinuities={}",
        base, cap_hz, cap_ch, ren_hz, ren_ch, fill_ms, underruns, overruns, discontinuities
    )
}

#[inline]
fn store_f32(atom: &AtomicU32, val: f32) {
    atom.store(val.to_bits(), Ordering::Relaxed);
}

#[inline]
fn load_f32(atom: &AtomicU32) -> f32 {
    f32::from_bits(atom.load(Ordering::Relaxed))
}

#[derive(Clone)]
pub struct SharedMeterState {
    pub master: Arc<AtomicU32>,
    pub game: Arc<AtomicU32>,
    pub chat: Arc<AtomicU32>,
    pub media: Arc<AtomicU32>,
    pub media_stream: Arc<AtomicU32>,
    pub mic: Arc<AtomicU32>,
    pub mic_pre_gate: Arc<AtomicU32>,
}

impl SharedMeterState {
    pub fn new() -> Self {
        Self {
            master: Arc::new(AtomicU32::new(0)),
            game: Arc::new(AtomicU32::new(0)),
            chat: Arc::new(AtomicU32::new(0)),
            media: Arc::new(AtomicU32::new(0)),
            media_stream: Arc::new(AtomicU32::new(0)),
            mic: Arc::new(AtomicU32::new(0)),
            mic_pre_gate: Arc::new(AtomicU32::new(0)),
        }
    }

    pub fn get(&self, ch: ChannelId) -> f32 {
        match ch {
            ChannelId::Master => load_f32(&self.master),
            ChannelId::Game => load_f32(&self.game),
            ChannelId::Chat => load_f32(&self.chat),
            ChannelId::Media => load_f32(&self.media),
            ChannelId::Mic => load_f32(&self.mic),
        }
    }

    pub fn get_media_stream(&self) -> f32 {
        load_f32(&self.media_stream)
    }

    pub fn get_mic_pre_gate(&self) -> f32 {
        load_f32(&self.mic_pre_gate)
    }

    pub fn set(&self, ch: ChannelId, val: f32) {
        let clamped = val.clamp(0.0, 1.0);
        match ch {
            ChannelId::Master => store_f32(&self.master, clamped),
            ChannelId::Game => store_f32(&self.game, clamped),
            ChannelId::Chat => store_f32(&self.chat, clamped),
            ChannelId::Media => store_f32(&self.media, clamped),
            ChannelId::Mic => store_f32(&self.mic, clamped),
        }
    }
}

/// Shared atomic parameters read lock-free by audio callbacks.
struct LiveMixerParams {
    master_personal_vol: AtomicU32,
    master_muted: AtomicBool,
    mic_personal_vol: AtomicU32,
    mic_stream_vol: AtomicU32,
    mic_muted: AtomicBool,
    mic_stream_muted: AtomicBool,
    mic_noise_gate_db: AtomicU32,
    mic_clear_voice: AtomicBool,
    mic_boost_db: AtomicU32,
    mic_clear_voice_strength: AtomicU32,
    mic_low_latency: AtomicBool,
    media_stream_vol: AtomicU32,
    media_stream_muted: AtomicBool,
    media_hear_comp: AtomicU32,
    streamer_mode: AtomicBool,
    test_live_mix: AtomicBool,
}

impl LiveMixerParams {
    fn new(settings: &AppSettings) -> Self {
        let p = Self {
            master_personal_vol: AtomicU32::new(1.0_f32.to_bits()),
            master_muted: AtomicBool::new(false),
            mic_personal_vol: AtomicU32::new(1.0_f32.to_bits()),
            mic_stream_vol: AtomicU32::new(1.0_f32.to_bits()),
            mic_muted: AtomicBool::new(true),
            mic_stream_muted: AtomicBool::new(false),
            mic_noise_gate_db: AtomicU32::new((-80.0_f32).to_bits()),
            mic_clear_voice: AtomicBool::new(true),
            mic_boost_db: AtomicU32::new(12.0_f32.to_bits()),
            mic_clear_voice_strength: AtomicU32::new(0.85_f32.to_bits()),
            mic_low_latency: AtomicBool::new(false),
            media_stream_vol: AtomicU32::new(1.0_f32.to_bits()),
            media_stream_muted: AtomicBool::new(false),
            media_hear_comp: AtomicU32::new(1.0_f32.to_bits()),
            streamer_mode: AtomicBool::new(false),
            test_live_mix: AtomicBool::new(false),
        };
        p.update(settings);
        p
    }

    fn update(&self, settings: &AppSettings) {
        let mic = settings.channel(ChannelId::Mic);
        let media = settings.channel(ChannelId::Media);
        let master = settings.channel(ChannelId::Master);
        store_f32(&self.master_personal_vol, master.personal_volume);
        self.master_muted.store(master.muted, Ordering::Relaxed);
        store_f32(&self.mic_personal_vol, mic.personal_volume);
        store_f32(&self.mic_stream_vol, mic.stream_volume);
        self.mic_muted.store(mic.muted, Ordering::Relaxed);
        self.mic_stream_muted
            .store(mic.stream_muted, Ordering::Relaxed);
        store_f32(&self.mic_noise_gate_db, settings.mic_noise_gate_db);
        self.mic_clear_voice
            .store(settings.mic_clear_voice, Ordering::Relaxed);
        store_f32(&self.mic_boost_db, settings.mic_boost_db);
        store_f32(&self.mic_clear_voice_strength, settings.mic_clear_voice_strength);
        self.mic_low_latency
            .store(settings.mic_low_latency, Ordering::Relaxed);
        store_f32(&self.media_stream_vol, media.stream_volume);
        self.media_stream_muted
            .store(media.stream_muted, Ordering::Relaxed);
        let hear_gain = if master.muted || media.muted {
            0.0
        } else {
            (master.personal_volume * media.personal_volume).clamp(0.0, 1.0)
        };
        let comp = if hear_gain > 0.05 {
            (1.0 / hear_gain).min(8.0)
        } else {
            1.0
        };
        store_f32(&self.media_hear_comp, comp);
        self.streamer_mode
            .store(settings.streamer_mode, Ordering::Relaxed);
        self.test_live_mix
            .store(settings.test_live_mix, Ordering::Relaxed);
    }
}

/// Persistent WASAPI Shared Mode microphone capture thread (`AUDCLNT_SHAREMODE_SHARED`,
/// native `GetMixFormat` downmixed cleanly to 48 kHz mono, MMCSS `"Pro Audio"`,
/// event-driven WASAPI with `>= 50 ms` buffer, exponential error backoff and idle teardown).
/// Never restarts on slider, EQ, Watch Party, or unrelated device changes.
struct MicCaptureManager {
    device_id: String,
    cable_rate: u32,
    stop_flag: Arc<AtomicBool>,
    alive_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    mic_eq_cfg: Arc<Mutex<ChannelEqConfig>>,
    mic_eq_dirty: Arc<AtomicBool>,
}

impl MicCaptureManager {
    #[allow(clippy::too_many_arguments)]
    fn start(
        device_id: String,
        cable_rate: u32,
        settings: &AppSettings,
        params: &Arc<LiveMixerParams>,
        meters: &SharedMeterState,
        mic_cons_slot: &Arc<Mutex<Option<HeapCons<f32>>>>,
        mic_cons_pending: &Arc<AtomicBool>,
        sidetone_cons_slot: &Arc<Mutex<Option<HeapCons<f32>>>>,
        sidetone_cons_pending: &Arc<AtomicBool>,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let alive_flag = Arc::new(AtomicBool::new(true));
        let stop_cb = Arc::clone(&stop_flag);
        let alive_cb = Arc::clone(&alive_flag);

        MIC_DIAG.underruns.store(0, Ordering::Relaxed);
        MIC_DIAG.overruns.store(0, Ordering::Relaxed);
        MIC_DIAG.discontinuities.store(0, Ordering::Relaxed);
        MIC_DIAG.ring_fill_ms.store(0, Ordering::Relaxed);

        let mic_rb = HeapRb::<f32>::new(16384);
        let (mut mic_prod, mic_cons) = mic_rb.split();
        if let Ok(mut g) = mic_cons_slot.lock() {
            *g = Some(mic_cons);
            mic_cons_pending.store(true, Ordering::Release);
        }

        let st_rb = HeapRb::<f32>::new(16384);
        let (mut st_prod, st_cons) = st_rb.split();
        if let Ok(mut g) = sidetone_cons_slot.lock() {
            *g = Some(st_cons);
            sidetone_cons_pending.store(true, Ordering::Release);
        }

        let mic_eq_cfg = Arc::new(Mutex::new(settings.channel(ChannelId::Mic).eq.clone()));
        let mic_eq_dirty = Arc::new(AtomicBool::new(false));
        let mic_eq_cfg_cb = Arc::clone(&mic_eq_cfg);
        let mic_eq_dirty_cb = Arc::clone(&mic_eq_dirty);
        let mic_params = Arc::clone(params);
        let mic_meter = Arc::clone(&meters.mic);
        let mic_pre_gate_meter = Arc::clone(&meters.mic_pre_gate);
        let dev_id_clone = device_id.clone();

        let thread = thread::Builder::new()
            .name("lightmix-mic-shared".to_string())
            .spawn(move || unsafe {
                let _mmcss = MmcssGuard::enter_pro_audio();
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let mut backoff_ms = 500_u64;

                while !stop_cb.load(Ordering::Relaxed) {
                    let res = Self::run_capture_loop(
                        &dev_id_clone,
                        cable_rate,
                        &stop_cb,
                        &mic_params,
                        &mic_eq_cfg_cb,
                        &mic_eq_dirty_cb,
                        &mic_meter,
                        &mic_pre_gate_meter,
                        &mut mic_prod,
                        &mut st_prod,
                    );
                    match res {
                        Ok(()) => {
                            // Clean stop requested
                            break;
                        }
                        Err(hr) => {
                            record_mic_status(format!(
                                "Capture error (HRESULT=0x{:08X}), retrying in {}ms",
                                hr.0 as u32, backoff_ms
                            ));
                            let steps = (backoff_ms / 50).max(1);
                            for _ in 0..steps {
                                if stop_cb.load(Ordering::Relaxed) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                            backoff_ms = (backoff_ms * 2).min(5000);
                        }
                    }
                }

                MIC_DIAG.capture_rate_hz.store(0, Ordering::Relaxed);
                MIC_DIAG.capture_channels.store(0, Ordering::Relaxed);
                store_f32(&mic_meter, 0.0);
                store_f32(&mic_pre_gate_meter, 0.0);
                alive_cb.store(false, Ordering::SeqCst);
                CoUninitialize();
            })
            .ok();

        Self {
            device_id,
            cable_rate,
            stop_flag,
            alive_flag,
            thread,
            mic_eq_cfg,
            mic_eq_dirty,
        }
    }

    fn update_eq(&self, cfg: &ChannelEqConfig) {
        if let Ok(mut g) = self.mic_eq_cfg.lock() {
            *g = cfg.clone();
            self.mic_eq_dirty.store(true, Ordering::Release);
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn run_capture_loop(
        device_id: &str,
        cable_rate: u32,
        stop_cb: &AtomicBool,
        mic_params: &LiveMixerParams,
        mic_eq_cfg_cb: &Mutex<ChannelEqConfig>,
        mic_eq_dirty_cb: &AtomicBool,
        mic_meter: &AtomicU32,
        mic_pre_gate_meter: &AtomicU32,
        mic_prod: &mut ringbuf::HeapProd<f32>,
        st_prod: &mut ringbuf::HeapProd<f32>,
    ) -> Result<(), HRESULT> {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| e.code())?;
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        let mm_dev = enumerator
            .GetDevice(PCWSTR(wide.as_ptr()))
            .map_err(|e| e.code())?;
        let audio_client: IAudioClient = mm_dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| e.code())?;

        // Use native shared-mode GetMixFormat() with >= 50 ms buffer and event-driven callback.
        // We downmix all capture channels cleanly to 1 mono stream and resample to 48000 Hz.
        let mix_ptr = audio_client.GetMixFormat().map_err(|e| e.code())?;
        let fmt = parse_wave_format(mix_ptr);
        let init_res = audio_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            500_000, // 50 ms buffer
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const _));
        init_res.map_err(|e| e.code())?;

        let event = CreateEventW(None, false, false, None).map_err(|e| e.code())?;
        if let Err(e) = audio_client.SetEventHandle(event) {
            let _ = CloseHandle(event);
            return Err(e.code());
        }
        let capture_client: IAudioCaptureClient = match audio_client.GetService() {
            Ok(c) => c,
            Err(e) => {
                let _ = CloseHandle(event);
                return Err(e.code());
            }
        };
        if let Err(e) = audio_client.Start() {
            let _ = CloseHandle(event);
            return Err(e.code());
        }

        let src_rate = fmt.sample_rate;
        let src_channels = fmt.channels;
        MIC_DIAG
            .capture_rate_hz
            .store(src_rate as u64, Ordering::Relaxed);
        MIC_DIAG
            .capture_channels
            .store(src_channels as u64, Ordering::Relaxed);

        record_mic_status(format!(
            "Active Shared Mode ({} Hz, {} ch)",
            src_rate, src_channels
        ));

        let _ = (cable_rate,);
        let init_eq_cfg = mic_eq_cfg_cb
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let mut local_eq = EqProcessor::new(48000.0, &init_eq_cfg);
        let mut voice_dsp = VoiceDspChain::new(
            48000.0,
            load_f32(&mic_params.mic_noise_gate_db),
            mic_params.mic_clear_voice.load(Ordering::Relaxed),
            load_f32(&mic_params.mic_boost_db),
            load_f32(&mic_params.mic_clear_voice_strength),
        );
        let mut compressor = VocalCompressor::new(48000.0);
        let mut fifo_48k: std::collections::VecDeque<f32> =
            std::collections::VecDeque::with_capacity(4096);

        let ratio_to_48k = src_rate as f64 / 48000.0;
        let mut phase_48k = 0.0_f64;
        let mut prev_48k = 0.0_f32;

        let mut process_mono_48k = |mono_48k: f32,
                                    voice_dsp: &mut VoiceDspChain,
                                    compressor: &mut VocalCompressor,
                                    eq: &mut EqProcessor,
                                    vol: f32,
                                    muted: bool,
                                    hear_active: bool,
                                    cable_active: bool,
                                    peak: &mut f32| {
            let mut processed = voice_dsp.process(mono_48k);
            processed = eq.process_mono_sample(processed);
            processed = compressor.process(processed);
            if hear_active {
                let _ = st_prod.try_push(processed);
            }
            let out = if muted { 0.0 } else { processed * vol };
            *peak = peak.max(out.abs());
            if cable_active && mic_prod.try_push(out).is_err() {
                MIC_DIAG.overruns.fetch_add(1, Ordering::Relaxed);
            }
        };

        while !stop_cb.load(Ordering::Relaxed) {
            let wait = WaitForSingleObject(event, 50);
            if wait != WAIT_OBJECT_0 && stop_cb.load(Ordering::Relaxed) {
                break;
            }

            if mic_eq_dirty_cb.swap(false, Ordering::AcqRel) {
                if let Ok(cfg) = mic_eq_cfg_cb.lock() {
                    local_eq.update_config(&cfg);
                }
            }

            voice_dsp.update(
                load_f32(&mic_params.mic_noise_gate_db),
                mic_params.mic_clear_voice.load(Ordering::Relaxed),
                load_f32(&mic_params.mic_boost_db),
                load_f32(&mic_params.mic_clear_voice_strength),
            );
            let stream_muted = mic_params.mic_stream_muted.load(Ordering::Relaxed);
            let hear_active = !mic_params.mic_muted.load(Ordering::Relaxed)
                && !mic_params.test_live_mix.load(Ordering::Relaxed)
                && !mic_params.master_muted.load(Ordering::Relaxed);
            let cable_active = MIC_DIAG.cable_render_active.load(Ordering::Relaxed);
            let vol = load_f32(&mic_params.mic_stream_vol);
            let mut peak = 0.0_f32;
            let mut pre_gate_peak = 0.0_f32;

            loop {
                let packet_len = match capture_client.GetNextPacketSize() {
                    Ok(n) => n,
                    Err(e) => {
                        let _ = audio_client.Stop();
                        let _ = CloseHandle(event);
                        return Err(e.code());
                    }
                };
                if packet_len == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut buf_flags: u32 = 0;
                if let Err(e) = capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut num_frames,
                    &mut buf_flags,
                    None,
                    None,
                ) {
                    let _ = audio_client.Stop();
                    let _ = CloseHandle(event);
                    return Err(e.code());
                }

                if (buf_flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0 {
                    MIC_DIAG.discontinuities.fetch_add(1, Ordering::Relaxed);
                }

                let frames = num_frames as usize;
                let silent = (buf_flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                let inv_ch = 1.0_f32 / (src_channels as f32);

                for f in 0..frames {
                    let sample = if silent || data_ptr.is_null() {
                        0.0
                    } else {
                        match fmt.encoding {
                            SampleEncoding::Float32 => {
                                let slice = std::slice::from_raw_parts(
                                    data_ptr as *const f32,
                                    frames * src_channels,
                                );
                                let base = f * src_channels;
                                let mut sum = 0.0_f32;
                                for c in 0..src_channels {
                                    sum += slice[base + c];
                                }
                                sum * inv_ch
                            }
                            SampleEncoding::Pcm16 => {
                                let slice = std::slice::from_raw_parts(
                                    data_ptr as *const i16,
                                    frames * src_channels,
                                );
                                let base = f * src_channels;
                                let mut sum = 0.0_f32;
                                for c in 0..src_channels {
                                    sum += slice[base + c] as f32 / 32768.0;
                                }
                                sum * inv_ch
                            }
                            SampleEncoding::Pcm32 => {
                                let slice = std::slice::from_raw_parts(
                                    data_ptr as *const i32,
                                    frames * src_channels,
                                );
                                let base = f * src_channels;
                                let mut sum = 0.0_f32;
                                for c in 0..src_channels {
                                    sum += slice[base + c] as f32 / 2_147_483_648.0;
                                }
                                sum * inv_ch
                            }
                        }
                    };

                    if src_rate == 48000 {
                        fifo_48k.push_back(sample);
                    } else {
                        while phase_48k < 1.0 {
                            let s = prev_48k + (sample - prev_48k) * (phase_48k as f32);
                            fifo_48k.push_back(s);
                            phase_48k += ratio_to_48k;
                        }
                        phase_48k -= 1.0;
                        prev_48k = sample;
                    }
                }

                let _ = capture_client.ReleaseBuffer(num_frames);
            }

            let cv_on = mic_params.mic_clear_voice.load(Ordering::Relaxed);
            if cv_on {
                // Strict continuous 480-sample FIFO framing (never zero-pad partial packets)
                while fifo_48k.len() >= 480 {
                    for _ in 0..480 {
                        if let Some(s) = fifo_48k.pop_front() {
                            process_mono_48k(
                                s,
                                &mut voice_dsp,
                                &mut compressor,
                                &mut local_eq,
                                vol,
                                stream_muted,
                                hear_active,
                                cable_active,
                                &mut peak,
                            );
                            pre_gate_peak = pre_gate_peak.max(voice_dsp.last_pre_gate_rms);
                        }
                    }
                }
            } else {
                // Bit-clean studio bypass: drain immediately with zero framing delay
                while let Some(s) = fifo_48k.pop_front() {
                    process_mono_48k(
                        s,
                        &mut voice_dsp,
                        &mut compressor,
                        &mut local_eq,
                        vol,
                        stream_muted,
                        hear_active,
                        cable_active,
                        &mut peak,
                    );
                    pre_gate_peak = pre_gate_peak.max(voice_dsp.last_pre_gate_rms);
                }
            }

            store_f32(mic_meter, peak.min(1.0));
            store_f32(mic_pre_gate_meter, pre_gate_peak.min(1.0));
        }

        let _ = audio_client.Stop();
        let _ = CloseHandle(event);
        Ok(())
    }
}

impl Drop for MicCaptureManager {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        record_mic_status("Idle (Stopped cleanly)".to_string());
    }
}

/// Lightweight Shared-Mode MIC HEAR (sidetone) render stream on Top Deck's Auto (eMultimedia) device.
/// Immediately stopped & dropped when MIC HEAR is muted (0% CPU, keeps Bluetooth asleep).
struct MicSidetoneOutput {
    device_id: String,
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MicSidetoneOutput {
    fn start(
        device_id: String,
        sidetone_cons_slot: Arc<Mutex<Option<HeapCons<f32>>>>,
        sidetone_cons_pending: Arc<AtomicBool>,
        params: Arc<LiveMixerParams>,
    ) -> Option<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop_flag);
        let dev_id_cb = device_id.clone();

        let thread = thread::Builder::new()
            .name("lightmix-mic-sidetone".to_string())
            .spawn(move || unsafe {
                let _mmcss = MmcssGuard::enter_pro_audio();
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let Ok(enumerator) =
                    CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                else {
                    CoUninitialize();
                    return;
                };
                let wide: Vec<u16> = dev_id_cb.encode_utf16().chain(std::iter::once(0)).collect();
                let Ok(mm_dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) else {
                    CoUninitialize();
                    return;
                };
                let Ok(audio_client) = mm_dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                    CoUninitialize();
                    return;
                };
                let wfx = WAVEFORMATEX {
                    wFormatTag: 0x0003,
                    nChannels: 2,
                    nSamplesPerSec: 48000,
                    nAvgBytesPerSec: 48000 * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                let Ok(event) = CreateEventW(None, false, false, None) else {
                    CoUninitialize();
                    return;
                };
                if audio_client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 500_000, 0, &wfx, None)
                    .is_err()
                {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                }
                if audio_client.SetEventHandle(event).is_err() {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                }
                let Ok(buffer_frames) = audio_client.GetBufferSize() else {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                };
                let Ok(render_client) = audio_client.GetService::<IAudioRenderClient>() else {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                };
                let _ = audio_client.Start();
                let mut local_st_cons: Option<HeapCons<f32>> = None;
                let mut primed = false;
                let mut last_s = 0.0_f32;
                let mut fade_rem = 0_usize;

                while !stop_cb.load(Ordering::Relaxed) {
                    let wait = WaitForSingleObject(event, 50);
                    if wait != WAIT_OBJECT_0 && stop_cb.load(Ordering::Relaxed) {
                        break;
                    }
                    if sidetone_cons_pending.swap(false, Ordering::AcqRel) {
                        if let Ok(mut g) = sidetone_cons_slot.lock() {
                            local_st_cons = g.take();
                            primed = false;
                        }
                    }

                    let Ok(pad) = audio_client.GetCurrentPadding() else {
                        break;
                    };
                    let avail = buffer_frames.saturating_sub(pad).min(480) as usize;
                    if avail == 0 {
                        continue;
                    }

                    let hear_gain = if params.master_muted.load(Ordering::Relaxed)
                        || params.mic_muted.load(Ordering::Relaxed)
                    {
                        0.0
                    } else {
                        (load_f32(&params.master_personal_vol) * load_f32(&params.mic_personal_vol))
                            .clamp(0.0, 1.0)
                    };

                    if let Some(ref mut sc) = local_st_cons {
                        let occ = sc.occupied_len();
                        if !primed && occ >= 1200 {
                            primed = true;
                        }
                        while sc.occupied_len() > 2880 {
                            let _ = sc.try_pop();
                        }
                    } else {
                        primed = false;
                    }

                    if let Ok(ptr) = render_client.GetBuffer(avail as u32) {
                        let out = std::slice::from_raw_parts_mut(ptr as *mut f32, avail * 2);
                        for i in 0..avail {
                            let s = if primed {
                                if let Some(ref mut sc) = local_st_cons {
                                    if let Some(v) = sc.try_pop() {
                                        last_s = v;
                                        fade_rem = 48;
                                        v
                                    } else if fade_rem > 0 {
                                        fade_rem -= 1;
                                        last_s * (fade_rem as f32 / 48.0)
                                    } else {
                                        primed = false;
                                        0.0
                                    }
                                } else {
                                    0.0
                                }
                            } else {
                                0.0
                            };
                            let val = (s * hear_gain).clamp(-0.98, 0.98);
                            out[i * 2] = val;
                            out[i * 2 + 1] = val;
                        }
                        let _ = render_client.ReleaseBuffer(avail as u32, 0);
                    }
                }
                if let Some(sc) = local_st_cons.take() {
                    if !sidetone_cons_pending.load(Ordering::Acquire) {
                        if let Ok(mut g) = sidetone_cons_slot.lock() {
                            if g.is_none() {
                                *g = Some(sc);
                                sidetone_cons_pending.store(true, Ordering::Release);
                            }
                        }
                    }
                }
                let _ = audio_client.Stop();
                let _ = CloseHandle(event);
                CoUninitialize();
            })
            .ok()?;

        Some(Self {
            device_id,
            stop_flag,
            thread: Some(thread),
        })
    }
}

impl Drop for MicSidetoneOutput {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// Conditional Streamer Mode output to CABLE Input (mixes MicCaptureManager + MEDIA + Soundboard)
/// using event-driven Shared-Mode WASAPI with MMCSS "Pro Audio" and >= 50 ms buffer.
/// Also feeds an independent SPSC ring buffer for `MONITORING LIVE MIX` (`Test Mic/Live`).
struct CablePassthroughEngine {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _media_captures: Vec<ProcessLoopbackCapture>,
    media_apps: Vec<String>,
    cable_rate: u32,
    media_eq_cfg: Arc<Mutex<ChannelEqConfig>>,
    media_eq_dirty: Arc<AtomicBool>,
    media_app_comps: HashMap<String, Arc<AtomicU32>>,
    _test_monitor: Option<TestMonitorOutput>,
}

struct TestMonitorOutput {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TestMonitorOutput {
    fn start(target_dev_id: String, src_rate: u32, mut cons: HeapCons<f32>) -> Option<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop_flag);
        let thread = thread::Builder::new()
            .name("lightmix-test-monitor".to_string())
            .spawn(move || unsafe {
                let _mmcss = MmcssGuard::enter_pro_audio();
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let Ok(enumerator) =
                    CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                else {
                    CoUninitialize();
                    return;
                };
                let wide: Vec<u16> = target_dev_id.encode_utf16().chain(std::iter::once(0)).collect();
                let Ok(mm_dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) else {
                    CoUninitialize();
                    return;
                };
                let Ok(audio_client) = mm_dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                    CoUninitialize();
                    return;
                };
                let wfx = WAVEFORMATEX {
                    wFormatTag: 0x0003,
                    nChannels: 2,
                    nSamplesPerSec: src_rate.max(8000),
                    nAvgBytesPerSec: src_rate.max(8000) * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                let Ok(event) = CreateEventW(None, false, false, None) else {
                    CoUninitialize();
                    return;
                };
                if audio_client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 500_000, 0, &wfx, None)
                    .is_err()
                {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                }
                if audio_client.SetEventHandle(event).is_err() {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                }
                let Ok(buffer_frames) = audio_client.GetBufferSize() else {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                };
                let Ok(render_client) = audio_client.GetService::<IAudioRenderClient>() else {
                    let _ = CloseHandle(event);
                    CoUninitialize();
                    return;
                };
                let _ = audio_client.Start();
                while !stop_cb.load(Ordering::Relaxed) {
                    let wait = WaitForSingleObject(event, 50);
                    if wait != WAIT_OBJECT_0 && stop_cb.load(Ordering::Relaxed) {
                        break;
                    }
                    while cons.occupied_len() > 1920 * 2 {
                        let _ = cons.try_pop();
                        let _ = cons.try_pop();
                    }
                    let Ok(pad) = audio_client.GetCurrentPadding() else {
                        break;
                    };
                    let avail = buffer_frames.saturating_sub(pad).min(480) as usize;
                    if avail == 0 {
                        continue;
                    }
                    if let Ok(ptr) = render_client.GetBuffer(avail as u32) {
                        let out = std::slice::from_raw_parts_mut(ptr as *mut f32, avail * 2);
                        for i in 0..avail {
                            out[i * 2] = cons.try_pop().unwrap_or(0.0);
                            out[i * 2 + 1] = cons.try_pop().unwrap_or(0.0);
                        }
                        let _ = render_client.ReleaseBuffer(avail as u32, 0);
                    }
                }
                let _ = audio_client.Stop();
                let _ = CloseHandle(event);
                CoUninitialize();
            })
            .ok()?;
        Some(Self {
            stop_flag,
            thread: Some(thread),
        })
    }
}

impl Drop for TestMonitorOutput {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn query_device_mix_rate(device_id: &str) -> Option<u32> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        let mm_dev = enumerator.GetDevice(PCWSTR(wide.as_ptr())).ok()?;
        let audio_client: IAudioClient = mm_dev.Activate(CLSCTX_ALL, None).ok()?;
        let mix_ptr = audio_client.GetMixFormat().ok()?;
        let fmt = parse_wave_format(mix_ptr);
        CoTaskMemFree(Some(mix_ptr as *const _));
        Some(fmt.sample_rate)
    }
}

impl CablePassthroughEngine {
    fn compute_media_app_comp(
        settings: &AppSettings,
        app: &str,
        is_mode_a: bool,
    ) -> f32 {
        if !is_mode_a {
            return 1.0;
        }
        let master = settings.channel(ChannelId::Master);
        let media = settings.channel(ChannelId::Media);
        if master.muted || media.muted {
            return 1.0;
        }
        let raw = (master.personal_volume * media.personal_volume).clamp(0.0, 1.0);
        let combined = (raw * settings.app_volume(app)).clamp(0.0, 1.0);
        if combined > 0.005 {
            (1.0 / combined.max(0.02)).min(50.0)
        } else {
            1.0
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        settings: &AppSettings,
        devices: &DeviceSnapshot,
        params: &Arc<LiveMixerParams>,
        meters: &SharedMeterState,
        soundboard: &SoundboardEngine,
        mic_cons_slot: &Arc<Mutex<Option<HeapCons<f32>>>>,
        mic_cons_pending: &Arc<AtomicBool>,
        is_mode_a: bool,
    ) -> Self {
        let cable_id = devices
            .render_devices
            .iter()
            .find(|d| {
                let l = d.name.to_lowercase();
                l.contains("cable input") && !l.contains("16ch")
            })
            .map(|d| d.id.clone());

        let cable_rate = cable_id
            .as_deref()
            .and_then(query_device_mix_rate)
            .unwrap_or(48000);

        let media_eq_cfg = Arc::new(Mutex::new(settings.channel(ChannelId::Media).eq.clone()));
        let media_eq_dirty = Arc::new(AtomicBool::new(false));

        let mut media_captures = Vec::new();
        let media_apps = settings.channel(ChannelId::Media).effective_apps();
        let mut media_consumers: Vec<(HeapCons<f32>, Arc<AtomicU32>)> = Vec::new();
        let mut media_app_comps: HashMap<String, Arc<AtomicU32>> = HashMap::new();
        let mut sb_cons: Option<HeapCons<f32>> = None;

        if settings.streamer_mode || settings.test_live_mix {
            let mut seen_media = HashSet::new();
            for proc_name in &media_apps {
                let lower = proc_name.to_lowercase();
                if seen_media.insert(lower.clone()) {
                    if let Ok((cap, cons)) =
                        ProcessLoopbackCapture::start_with_rate(proc_name, cable_rate)
                    {
                        let comp = Self::compute_media_app_comp(settings, &lower, is_mode_a);
                        let comp_atom = Arc::new(AtomicU32::new(comp.to_bits()));
                        media_captures.push(cap);
                        media_consumers.push((cons, Arc::clone(&comp_atom)));
                        media_app_comps.insert(lower, comp_atom);
                    }
                }
            }
            let sb_rb = HeapRb::<f32>::new(16384);
            let (sb_p, sb_c) = sb_rb.split();
            soundboard.attach_stream_producer(Some(sb_p));
            sb_cons = Some(sb_c);
        } else {
            soundboard.attach_stream_producer(None);
        }

        let (mut test_mon_prod, test_monitor) = if settings.test_live_mix {
            let rb = HeapRb::<f32>::new(16384 * 2);
            let (p, c) = rb.split();
            let mon = resolve_live_default_multimedia_render_id(devices)
                .and_then(|id| TestMonitorOutput::start(id, cable_rate, c));
            (Some(p), mon)
        } else {
            (None, None)
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop_flag);
        let cable_params = Arc::clone(params);
        let media_eq_cfg_cb = Arc::clone(&media_eq_cfg);
        let media_eq_dirty_cb = Arc::clone(&media_eq_dirty);
        let media_stream_meter = Arc::clone(&meters.media_stream);
        let mic_cons_slot_cb = Arc::clone(mic_cons_slot);
        let mic_cons_pending_cb = Arc::clone(mic_cons_pending);

        let thread = if settings.streamer_mode || settings.test_live_mix {
            cable_id.and_then(|dev_id| {
                thread::Builder::new()
                    .name("lightmix-cable-wasapi".to_string())
                    .spawn(move || unsafe {
                        let _mmcss = MmcssGuard::enter_pro_audio();
                        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                        MIC_DIAG.cable_render_active.store(true, Ordering::Release);

                        let init_eq_cfg = media_eq_cfg_cb
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        let mut local_media_eq = EqProcessor::new(cable_rate as f32, &init_eq_cfg);
                        let mut local_mic_cons: Option<HeapCons<f32>> = None;

                        let mut mic_primed = false;
                        let mut mic_ever_primed = false;
                        let mut mic_s0 = 0.0_f32;
                        let mut mic_s1 = 0.0_f32;
                        let mut mic_phase = 0.0_f64;
                        let mut mic_fade_in = 0_usize;
                        let mut mic_fade_out = 0_usize;

                        let mut backoff_ms = 250_u64;
                        while !stop_cb.load(Ordering::Relaxed) {
                            let Ok(enumerator) = CoCreateInstance::<_, IMMDeviceEnumerator>(
                                &MMDeviceEnumerator,
                                None,
                                CLSCTX_ALL,
                            ) else {
                                break;
                            };
                            let wide: Vec<u16> =
                                dev_id.encode_utf16().chain(std::iter::once(0)).collect();
                            let Ok(mm_dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) else {
                                break;
                            };
                            let Ok(audio_client) = mm_dev.Activate::<IAudioClient>(CLSCTX_ALL, None)
                            else {
                                break;
                            };
                            let Ok(mix_ptr) = audio_client.GetMixFormat() else {
                                break;
                            };
                            let fmt = parse_wave_format(mix_ptr);
                            let init_res = audio_client.Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                                500_000, // 50 ms shared buffer
                                0,
                                mix_ptr,
                                None,
                            );
                            CoTaskMemFree(Some(mix_ptr as *const _));
                            if init_res.is_err() {
                                let steps = (backoff_ms / 50).max(1);
                                for _ in 0..steps {
                                    if stop_cb.load(Ordering::Relaxed) {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(50));
                                }
                                backoff_ms = (backoff_ms * 2).min(2000);
                                continue;
                            }
                            backoff_ms = 250;

                            let Ok(event) = CreateEventW(None, false, false, None) else {
                                break;
                            };
                            if audio_client.SetEventHandle(event).is_err() {
                                let _ = CloseHandle(event);
                                break;
                            }
                            let Ok(buffer_frames) = audio_client.GetBufferSize() else {
                                let _ = CloseHandle(event);
                                break;
                            };
                            let Ok(render_client) = audio_client.GetService::<IAudioRenderClient>()
                            else {
                                let _ = CloseHandle(event);
                                break;
                            };

                            let render_rate = fmt.sample_rate;
                            let render_channels = fmt.channels;
                            MIC_DIAG
                                .render_rate_hz
                                .store(render_rate as u64, Ordering::Relaxed);
                            MIC_DIAG
                                .render_channels
                                .store(render_channels as u64, Ordering::Relaxed);

                            // Pre-fill entire render buffer with silence before Start()
                            if let Ok(ptr) = render_client.GetBuffer(buffer_frames) {
                                let bytes_per_frame = match fmt.encoding {
                                    SampleEncoding::Pcm16 => render_channels * 2,
                                    SampleEncoding::Float32 | SampleEncoding::Pcm32 => {
                                        render_channels * 4
                                    }
                                };
                                std::ptr::write_bytes(
                                    ptr,
                                    0,
                                    (buffer_frames as usize) * bytes_per_frame,
                                );
                                let _ = render_client.ReleaseBuffer(
                                    buffer_frames,
                                    AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
                                );
                            }

                            if audio_client.Start().is_err() {
                                let _ = CloseHandle(event);
                                continue;
                            }

                            let mut limiter_l = SoftLimiter::new(render_rate as f32);
                            let mut limiter_r = SoftLimiter::new(render_rate as f32);
                            let base_step = 48000.0 / render_rate.max(8000) as f64;

                            while !stop_cb.load(Ordering::Relaxed) {
                                let wait = WaitForSingleObject(event, 50);
                                if wait != WAIT_OBJECT_0 && stop_cb.load(Ordering::Relaxed) {
                                    break;
                                }

                                if mic_cons_pending_cb.swap(false, Ordering::AcqRel) {
                                    if let Ok(mut g) = mic_cons_slot_cb.lock() {
                                        local_mic_cons = g.take();
                                        mic_primed = false;
                                        mic_ever_primed = false;
                                        mic_phase = 0.0;
                                    }
                                }
                                if media_eq_dirty_cb.swap(false, Ordering::AcqRel) {
                                    if let Ok(cfg) = media_eq_cfg_cb.lock() {
                                        local_media_eq.update_config(&cfg);
                                    }
                                }

                                let Ok(pad) = audio_client.GetCurrentPadding() else {
                                    break;
                                };
                                let avail = buffer_frames.saturating_sub(pad) as usize;
                                if avail == 0 {
                                    continue;
                                }

                                let streamer = cable_params.streamer_mode.load(Ordering::Relaxed);
                                let test_mix = cable_params.test_live_mix.load(Ordering::Relaxed);
                                let low_lat = cable_params.mic_low_latency.load(Ordering::Relaxed);
                                let media_muted =
                                    cable_params.media_stream_muted.load(Ordering::Relaxed);
                                let media_vol = load_f32(&cable_params.media_stream_vol);
                                let _ = load_f32(&cable_params.media_hear_comp);

                                // 15 ms (720) or 40 ms (1920) mono @ 48 kHz
                                let target_cushion: usize = if low_lat { 720 } else { 1920 };
                                let reprime_cushion: usize =
                                    if mic_ever_primed {
                                        (target_cushion / 2).max(480)
                                    } else {
                                        target_cushion
                                    };
                                let mut drift_step = base_step;

                                if let Some(ref mut mc) = local_mic_cons {
                                    let mut occ = mc.occupied_len();
                                    // Trim excessive backlog (>100 ms above target)
                                    if occ > target_cushion + 4800 {
                                        let drop_n = occ - (target_cushion + 480);
                                        for _ in 0..drop_n {
                                            let _ = mc.try_pop();
                                        }
                                        MIC_DIAG.overruns.fetch_add(1, Ordering::Relaxed);
                                        occ = mc.occupied_len();
                                    }
                                    MIC_DIAG
                                        .ring_fill_ms
                                        .store(((occ as u64) * 1000) / 48000, Ordering::Relaxed);

                                    if !mic_primed {
                                        if occ >= reprime_cushion {
                                            mic_s0 = mc.try_pop().unwrap_or(0.0);
                                            mic_s1 = mc.try_pop().unwrap_or(mic_s0);
                                            mic_phase = 0.0;
                                            mic_primed = true;
                                            mic_ever_primed = true;
                                            mic_fade_in = 48;
                                            mic_fade_out = 48;
                                        }
                                    } else {
                                        // Gentle drift only outside ±480-sample deadband
                                        let drift_mult = if occ > target_cushion + 480 {
                                            1.001
                                        } else if occ + 480 < target_cushion {
                                            0.999
                                        } else {
                                            1.0
                                        };
                                        drift_step = base_step * drift_mult;
                                    }
                                } else {
                                    mic_primed = false;
                                    mic_ever_primed = false;
                                    MIC_DIAG.ring_fill_ms.store(0, Ordering::Relaxed);
                                }

                                for (mc, _) in media_consumers.iter_mut() {
                                    while mc.occupied_len() > 1920 * 2 {
                                        let _ = mc.try_pop();
                                        let _ = mc.try_pop();
                                    }
                                }

                                let Ok(ptr) = render_client.GetBuffer(avail as u32) else {
                                    break;
                                };
                                let mut med_peak = 0.0_f32;
                                let mut underrun_in_packet = false;
                                let exact_unity =
                                    (drift_step - 1.0).abs() < 1e-9 && mic_phase < 1e-6;

                                for i in 0..avail {
                                    // Read ONE mono mic sample per output frame -> duplicate L & R
                                    let mic_s = if mic_primed {
                                        if let Some(ref mut mc) = local_mic_cons {
                                            let mut underrun = false;
                                            if exact_unity && mic_phase < 1e-6 {
                                                mic_phase = 0.0;
                                                if let Some(next) = mc.try_pop() {
                                                    mic_s0 = mic_s1;
                                                    mic_s1 = next;
                                                } else {
                                                    underrun = true;
                                                }
                                            } else {
                                                mic_phase += drift_step;
                                                while mic_phase >= 1.0 {
                                                    mic_phase -= 1.0;
                                                    if let Some(next) = mc.try_pop() {
                                                        mic_s0 = mic_s1;
                                                        mic_s1 = next;
                                                    } else {
                                                        underrun = true;
                                                        break;
                                                    }
                                                }
                                            }

                                            if underrun {
                                                underrun_in_packet = true;
                                                if mic_fade_out == 0 {
                                                    mic_fade_out = 48;
                                                }
                                                mic_fade_out -= 1;
                                                let g = mic_fade_out as f32 / 48.0;
                                                if mic_fade_out == 0 {
                                                    mic_primed = false;
                                                }
                                                mic_s0 * g
                                            } else {
                                                mic_fade_out = 48;
                                                let interp = if mic_phase < 1e-6 {
                                                    mic_s0
                                                } else {
                                                    mic_s0 + (mic_s1 - mic_s0) * (mic_phase as f32)
                                                };
                                                if mic_fade_in > 0 {
                                                    let g = (49 - mic_fade_in) as f32 / 48.0;
                                                    mic_fade_in -= 1;
                                                    interp * g
                                                } else {
                                                    interp
                                                }
                                            }
                                        } else {
                                            0.0
                                        }
                                    } else {
                                        0.0
                                    };
                                    let (mic_l, mic_r) = (mic_s, mic_s);

                                    let mut med_l = 0.0_f32;
                                    let mut med_r = 0.0_f32;
                                    for (mc, comp_atom) in media_consumers.iter_mut() {
                                        let c = load_f32(comp_atom);
                                        med_l += mc.try_pop().unwrap_or(0.0) * c;
                                        med_r += mc.try_pop().unwrap_or(0.0) * c;
                                    }

                                    if streamer || test_mix {
                                        (med_l, med_r) =
                                            local_media_eq.process_stereo_frame(med_l, med_r);
                                        if media_muted {
                                            med_l = 0.0;
                                            med_r = 0.0;
                                        } else {
                                            med_l *= media_vol;
                                            med_r *= media_vol;
                                        }
                                        med_peak = med_peak.max(med_l.abs()).max(med_r.abs());
                                    }

                                    let (sb_l, sb_r) = if let Some(ref mut sc) = sb_cons {
                                        (
                                            sc.try_pop().unwrap_or(0.0),
                                            sc.try_pop().unwrap_or(0.0),
                                        )
                                    } else {
                                        (0.0, 0.0)
                                    };

                                    let mix_l = limiter_l.process(mic_l + med_l + sb_l);
                                    let mix_r = limiter_r.process(mic_r + med_r + sb_r);

                                    if let Some(ref mut tp) = test_mon_prod {
                                        let _ = tp.try_push(mix_l);
                                        let _ = tp.try_push(mix_r);
                                    }

                                    let (out_l, out_r) = if streamer {
                                        (mix_l, mix_r)
                                    } else {
                                        (0.0, 0.0)
                                    };
                                    let base = i * render_channels;
                                    match fmt.encoding {
                                        SampleEncoding::Float32 => {
                                            let out = std::slice::from_raw_parts_mut(
                                                ptr as *mut f32,
                                                avail * render_channels,
                                            );
                                            if render_channels == 1 {
                                                out[base] = (out_l + out_r) * 0.5;
                                            } else {
                                                out[base] = out_l;
                                                out[base + 1] = out_r;
                                                for ch in 2..render_channels {
                                                    out[base + ch] = 0.0;
                                                }
                                            }
                                        }
                                        SampleEncoding::Pcm16 => {
                                            let out = std::slice::from_raw_parts_mut(
                                                ptr as *mut i16,
                                                avail * render_channels,
                                            );
                                            let to_i16 = |v: f32| -> i16 {
                                                (v.clamp(-1.0, 1.0) * 32767.0) as i16
                                            };
                                            if render_channels == 1 {
                                                out[base] = to_i16((out_l + out_r) * 0.5);
                                            } else {
                                                out[base] = to_i16(out_l);
                                                out[base + 1] = to_i16(out_r);
                                                for ch in 2..render_channels {
                                                    out[base + ch] = 0;
                                                }
                                            }
                                        }
                                        SampleEncoding::Pcm32 => {
                                            let out = std::slice::from_raw_parts_mut(
                                                ptr as *mut i32,
                                                avail * render_channels,
                                            );
                                            let to_i32 = |v: f32| -> i32 {
                                                (v.clamp(-1.0, 1.0) * 2_147_483_647.0) as i32
                                            };
                                            if render_channels == 1 {
                                                out[base] = to_i32((out_l + out_r) * 0.5);
                                            } else {
                                                out[base] = to_i32(out_l);
                                                out[base + 1] = to_i32(out_r);
                                                for ch in 2..render_channels {
                                                    out[base + ch] = 0;
                                                }
                                            }
                                        }
                                    }
                                }

                                if underrun_in_packet {
                                    MIC_DIAG.underruns.fetch_add(1, Ordering::Relaxed);
                                }
                                let _ = render_client.ReleaseBuffer(avail as u32, 0);
                                store_f32(&media_stream_meter, med_peak.min(1.0));
                            }

                            let _ = audio_client.Stop();
                            let _ = CloseHandle(event);
                        }

                        // Return mic consumer if MicCaptureManager is still alive and didn't replace it
                        if let Some(mc) = local_mic_cons.take() {
                            if !mic_cons_pending_cb.load(Ordering::Acquire) {
                                if let Ok(mut g) = mic_cons_slot_cb.lock() {
                                    if g.is_none() {
                                        *g = Some(mc);
                                        mic_cons_pending_cb.store(true, Ordering::Release);
                                    }
                                }
                            }
                        }

                        MIC_DIAG.cable_render_active.store(false, Ordering::Release);
                        MIC_DIAG.render_rate_hz.store(0, Ordering::Relaxed);
                        MIC_DIAG.render_channels.store(0, Ordering::Relaxed);
                        MIC_DIAG.ring_fill_ms.store(0, Ordering::Relaxed);
                        CoUninitialize();
                    })
                    .ok()
            })
        } else {
            None
        };

        Self {
            stop_flag,
            thread,
            _media_captures: media_captures,
            media_apps,
            cable_rate,
            media_eq_cfg,
            media_eq_dirty,
            media_app_comps,
            _test_monitor: test_monitor,
        }
    }

    fn update_media_eq(&self, cfg: &ChannelEqConfig) {
        if let Ok(mut g) = self.media_eq_cfg.lock() {
            *g = cfg.clone();
            self.media_eq_dirty.store(true, Ordering::Release);
        }
    }

    fn update_media_app_comps(&self, settings: &AppSettings, is_mode_a: bool) {
        for (lower_app, atom) in &self.media_app_comps {
            let c = Self::compute_media_app_comp(settings, lower_app, is_mode_a);
            store_f32(atom, c);
        }
    }
}

impl Drop for CablePassthroughEngine {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

struct WatchPartyWasapiTarget {
    audio_client: IAudioClient,
    render_client: IAudioRenderClient,
    buffer_frames: u32,
    eq: Arc<Mutex<EqProcessor>>,
    per_friend_consumers: Vec<(HeapCons<f32>, Arc<AtomicU32>, Arc<AtomicU32>)>, // (consumer, Mode-A comp, WP per-app vol)
    _per_friend_captures: Vec<ProcessLoopbackCapture>,
}

/// Conditional Watch Party engine: renders Case 3 apps to enabled Watch Party devices and
/// Case 2 apps to 2nd/3rd Watch Party devices (while Case 2's 1st device is routed directly
/// via IAudioPolicyConfigFactory with zero duplicate loopback stream).
struct WatchPartyEngine {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    volumes: HashMap<String, Arc<AtomicU32>>,
    eq_map: HashMap<String, Arc<Mutex<EqProcessor>>>,
    app_controls: Vec<(String, String, Arc<AtomicU32>, Arc<AtomicU32>)>, // (dev_id, lower_app, comp, wp_app_vol)
}

impl WatchPartyEngine {
    fn compute_comp(
        lower_app: &str,
        is_mode_a: bool,
        hybrid_app_gains: &HashMap<String, (f32, bool)>,
    ) -> f32 {
        if !is_mode_a {
            return 1.0;
        }
        if let Some(&(hear_g, hear_m)) = hybrid_app_gains.get(lower_app) {
            if !hear_m && hear_g > 0.005 {
                (1.0 / hear_g).min(50.0)
            } else {
                1.0
            }
        } else {
            1.0
        }
    }

    fn start(
        settings: &AppSettings,
        devices: &DeviceSnapshot,
        hybrid_app_gains: &HashMap<String, (f32, bool)>,
        wp_app_targets: &HashMap<String, Vec<(String, f32)>>,
        is_mode_a: bool,
    ) -> Self {
        let stop_flag = Arc::new(AtomicBool::new(false));
        if !settings.watch_party_mode {
            return Self {
                stop_flag,
                thread: None,
                volumes: HashMap::new(),
                eq_map: HashMap::new(),
                app_controls: Vec::new(),
            };
        }
        let stop_clone = Arc::clone(&stop_flag);

        let mut volumes: HashMap<String, Arc<AtomicU32>> = HashMap::new();
        let mut eq_map: HashMap<String, Arc<Mutex<EqProcessor>>> = HashMap::new();
        let mut app_controls: Vec<(String, String, Arc<AtomicU32>, Arc<AtomicU32>)> = Vec::new();
        #[allow(clippy::type_complexity)]
        let mut target_configs: Vec<(
            String,
            Arc<AtomicU32>,
            Arc<Mutex<EqProcessor>>,
            Vec<(String, Arc<AtomicU32>, Arc<AtomicU32>)>,
        )> = Vec::new();
        let mut seen_devices = HashSet::new();

        let is_hfp = |name: &str| {
            let l = name.to_lowercase();
            l.contains("hands-free") || l.contains("hfp") || l.contains("ag audio")
        };

        for (dev_id, cfg) in &settings.watch_party_devices {
            if !cfg.included {
                continue;
            }
            let Some(dev_info) = devices.render_devices.iter().find(|d| &d.id == dev_id) else {
                continue;
            };
            if dev_info.kind == crate::device_watchdog::DeviceKind::VirtualCable
                || is_hfp(&dev_info.name)
            {
                continue;
            }

            let mut seen_apps = HashSet::new();
            let mut apps: Vec<(String, Arc<AtomicU32>, Arc<AtomicU32>)> = Vec::new();
            for (lower_app, wp_list) in wp_app_targets {
                if !wp_list.iter().any(|(d, _)| d == dev_id) {
                    continue;
                }
                let in_top = hybrid_app_gains.get(lower_app).copied();
                // Case 2 (!in_top): wp_list[0] receives direct IAudioPolicyConfigFactory audio (no loopback echo).
                // Only wp_list[1..] need per-process loopback capture!
                if in_top.is_none() && wp_list.first().map(|(d, _)| d == dev_id).unwrap_or(false) {
                    continue;
                }
                let comp = Self::compute_comp(lower_app, is_mode_a, hybrid_app_gains);
                let wp_app_vol = if cfg.per_app_routing {
                    cfg.app_volume(lower_app)
                } else {
                    1.0
                };
                if seen_apps.insert(lower_app.clone()) {
                    let comp_atom = Arc::new(AtomicU32::new(comp.to_bits()));
                    let wp_vol_atom = Arc::new(AtomicU32::new(wp_app_vol.to_bits()));
                    app_controls.push((
                        dev_id.clone(),
                        lower_app.clone(),
                        Arc::clone(&comp_atom),
                        Arc::clone(&wp_vol_atom),
                    ));
                    apps.push((lower_app.clone(), comp_atom, wp_vol_atom));
                }
            }

            // True idle stream teardown: do NOT open an IAudioClient render stream when 0 loopback apps
            if apps.is_empty() {
                continue;
            }
            if !seen_devices.insert(dev_id.clone()) {
                continue;
            }

            let vol_atom = Arc::new(AtomicU32::new(cfg.volume.clamp(0.0, 1.0).to_bits()));
            let eq_arc = Arc::new(Mutex::new(EqProcessor::new(
                48000.0,
                &ChannelEqConfig {
                    preset: cfg.eq_preset,
                    ..Default::default()
                },
            )));
            volumes.insert(dev_id.clone(), Arc::clone(&vol_atom));
            eq_map.insert(dev_id.clone(), Arc::clone(&eq_arc));

            target_configs.push((dev_id.clone(), vol_atom, eq_arc, apps));
        }

        let gaming_priority = settings.watch_party_gaming_priority;

        let handle = thread::Builder::new()
            .name("lightmix-watch-party-10ms".to_string())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

                let Ok(enumerator) =
                    CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                else {
                    CoUninitialize();
                    return;
                };

                let wfx = WAVEFORMATEX {
                    wFormatTag: 0x0003,
                    nChannels: 2,
                    nSamplesPerSec: 48000,
                    nAvgBytesPerSec: 48000 * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                let base_flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
                let hns_10ms: i64 = if gaming_priority { 80_000 } else { 100_000 };
                let master_event = CreateEventW(None, false, false, None).ok();

                let mut targets: Vec<(WatchPartyWasapiTarget, Arc<AtomicU32>)> = Vec::new();
                for (dev_id, vol_atom, eq_arc, per_friend_apps) in target_configs {
                    let wide: Vec<u16> = dev_id.encode_utf16().chain(std::iter::once(0)).collect();
                    let Ok(mm_dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) else {
                        continue;
                    };
                    let Ok(audio_client) = mm_dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                        continue;
                    };

                    let is_clock_master = targets.is_empty() && master_event.is_some();
                    let flags = if is_clock_master {
                        base_flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    } else {
                        base_flags
                    };

                    if audio_client
                        .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, hns_10ms, 0, &wfx, None)
                        .is_err()
                    {
                        continue;
                    }
                    if is_clock_master {
                        if let Some(ev) = master_event {
                            let _ = audio_client.SetEventHandle(ev);
                        }
                    }

                    let Ok(buffer_frames) = audio_client.GetBufferSize() else {
                        continue;
                    };
                    let Ok(render_client) = audio_client.GetService::<IAudioRenderClient>() else {
                        continue;
                    };

                    let prefill = buffer_frames.min(480);
                    if let Ok(ptr) = render_client.GetBuffer(prefill) {
                        std::ptr::write_bytes(ptr, 0, (prefill as usize) * 8);
                        let _ =
                            render_client.ReleaseBuffer(prefill, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
                    }

                    let mut per_friend_captures = Vec::new();
                    let mut per_friend_consumers = Vec::new();
                    for (app, comp_atom, wp_vol_atom) in &per_friend_apps {
                        if let Ok((cap, cons)) = ProcessLoopbackCapture::start(app) {
                            per_friend_captures.push(cap);
                            per_friend_consumers.push((
                                cons,
                                Arc::clone(comp_atom),
                                Arc::clone(wp_vol_atom),
                            ));
                        }
                    }

                    targets.push((
                        WatchPartyWasapiTarget {
                            audio_client,
                            render_client,
                            buffer_frames,
                            eq: eq_arc,
                            per_friend_consumers,
                            _per_friend_captures: per_friend_captures,
                        },
                        vol_atom,
                    ));
                }

                if targets.is_empty() {
                    if let Some(ev) = master_event {
                        let _ = CloseHandle(ev);
                    }
                    CoUninitialize();
                    return;
                }

                for (t, _) in &targets {
                    let _ = t.audio_client.Start();
                }

                while !stop_clone.load(Ordering::Relaxed) {
                    if let Some(ev) = master_event {
                        let wait = WaitForSingleObject(ev, 50);
                        if wait != WAIT_OBJECT_0 && stop_clone.load(Ordering::Relaxed) {
                            break;
                        }
                    } else {
                        thread::sleep(Duration::from_millis(10));
                    }

                    for (t, _) in targets.iter_mut() {
                        for (fc, _, _) in t.per_friend_consumers.iter_mut() {
                            while fc.occupied_len() > 960 * 2 {
                                let _ = fc.try_pop();
                                let _ = fc.try_pop();
                            }
                        }
                    }

                    let mut min_avail = u32::MAX;
                    let mut device_invalidated = false;
                    for (t, _) in &targets {
                        let Ok(pad) = t.audio_client.GetCurrentPadding() else {
                            device_invalidated = true;
                            break;
                        };
                        let avail = t.buffer_frames.saturating_sub(pad);
                        min_avail = min_avail.min(avail);
                    }
                    if device_invalidated {
                        break;
                    }

                    let frames_to_write = min_avail.min(480) as usize;
                    if frames_to_write == 0 {
                        continue;
                    }

                    for (t, vol_atom) in targets.iter_mut() {
                        let dev_vol = load_f32(vol_atom);
                        let mut eq_guard = t.eq.try_lock().ok();

                        if let Ok(ptr) = t.render_client.GetBuffer(frames_to_write as u32) {
                            let out = std::slice::from_raw_parts_mut(
                                ptr as *mut f32,
                                frames_to_write * 2,
                            );
                            if t.per_friend_consumers.is_empty() {
                                out.fill(0.0);
                                let _ = t.render_client.ReleaseBuffer(
                                    frames_to_write as u32,
                                    AUDCLNT_BUFFERFLAGS_SILENT.0 as u32,
                                );
                            } else {
                                for i in 0..frames_to_write {
                                    let mut fl = 0.0_f32;
                                    let mut fr = 0.0_f32;
                                    for (fc, comp_atom, wp_vol_atom) in
                                        t.per_friend_consumers.iter_mut()
                                    {
                                        let scale = load_f32(comp_atom) * load_f32(wp_vol_atom);
                                        fl += fc.try_pop().unwrap_or(0.0) * scale;
                                        fr += fc.try_pop().unwrap_or(0.0) * scale;
                                    }
                                    let sl = fl * dev_vol;
                                    let sr = fr * dev_vol;
                                    let (l, r) = if let Some(ref mut eq) = eq_guard {
                                        eq.process_stereo_frame(sl, sr)
                                    } else {
                                        (sl, sr)
                                    };
                                    out[i * 2] = l.tanh() * 0.98;
                                    out[i * 2 + 1] = r.tanh() * 0.98;
                                }
                                let _ = t.render_client.ReleaseBuffer(frames_to_write as u32, 0);
                            }
                        }
                    }
                }

                for (t, _) in &targets {
                    let _ = t.audio_client.Stop();
                }
                if let Some(ev) = master_event {
                    let _ = CloseHandle(ev);
                }
                CoUninitialize();
            })
            .ok();

        Self {
            stop_flag,
            thread: handle,
            volumes,
            eq_map,
            app_controls,
        }
    }

    /// Lock-free atomic update of all Watch Party device volumes, per-app volumes, Mode-A
    /// compensation, and EQ presets (0ms, zero audio dropouts).
    fn update_params(
        &self,
        settings: &AppSettings,
        is_mode_a: bool,
        hybrid_app_gains: &HashMap<String, (f32, bool)>,
    ) {
        for (id, cfg) in &settings.watch_party_devices {
            if let Some(atom) = self.volumes.get(id) {
                store_f32(atom, cfg.volume.clamp(0.0, 1.0));
            }
            if let Some(eq_arc) = self.eq_map.get(id) {
                if let Ok(mut eq) = eq_arc.try_lock() {
                    eq.update_config(&ChannelEqConfig {
                        preset: cfg.eq_preset,
                        ..Default::default()
                    });
                }
            }
        }
        for (dev_id, lower_app, comp_atom, wp_vol_atom) in &self.app_controls {
            let comp = Self::compute_comp(lower_app, is_mode_a, hybrid_app_gains);
            store_f32(comp_atom, comp);
            let wp_vol = settings
                .watch_party_devices
                .get(dev_id)
                .map(|cfg| {
                    if cfg.per_app_routing {
                        cfg.app_volume(lower_app)
                    } else {
                        1.0
                    }
                })
                .unwrap_or(1.0);
            store_f32(wp_vol_atom, wp_vol);
        }
    }
}

impl Drop for WatchPartyEngine {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn resolve_live_default_multimedia_render_id(devices: &DeviceSnapshot) -> Option<String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        {
            if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) {
                if let Ok(pw) = dev.GetId() {
                    if let Ok(id) = pw.to_string() {
                        let is_vc = devices
                            .render_devices
                            .iter()
                            .find(|d| d.id == id)
                            .map(|d| d.kind == crate::device_watchdog::DeviceKind::VirtualCable)
                            .unwrap_or(false);
                        if !id.is_empty() && !is_vc {
                            return Some(id);
                        }
                    }
                }
            }
        }
    }
    devices.fallback_render_id.clone()
}

/// Renders isolated Mixer channel apps (`GAME`, `CHAT`, `MEDIA`) to the user's physical
/// `HEAR` device(s) using lock-free AtomicU32 f32 DSP gain scaling (0.0..=1.0 of Windows ceiling)
/// plus per-channel 10-band Biquad EQ.
struct IsolatedMixerHearEngine {
    stop_flag: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    gains: [Arc<AtomicU32>; 3], // [Game, Chat, Media]
    app_vols: HashMap<String, Arc<AtomicU32>>,
    eqs: Arc<Mutex<[EqProcessor; 3]>>,
}

impl IsolatedMixerHearEngine {
    fn compute_gains(settings: &AppSettings) -> [f32; 3] {
        let master = settings.channel(ChannelId::Master);
        let m_vol = if master.muted {
            0.0
        } else {
            master.personal_volume.clamp(0.0, 1.0)
        };
        let calc = |ch: ChannelId| -> f32 {
            let c = settings.channel(ch);
            if c.muted {
                return 0.0;
            }
            let chatmix = match ch {
                ChannelId::Game if settings.chat_mix > 0.0 => (1.0 - settings.chat_mix).clamp(0.0, 1.0),
                ChannelId::Chat if settings.chat_mix < 0.0 => (1.0 + settings.chat_mix).clamp(0.0, 1.0),
                _ => 1.0,
            };
            (c.personal_volume.clamp(0.0, 1.0) * m_vol * chatmix).clamp(0.0, 1.0)
        };
        [calc(ChannelId::Game), calc(ChannelId::Chat), calc(ChannelId::Media)]
    }

    fn start(settings: &AppSettings, devices: &DeviceSnapshot) -> Option<Self> {
        let target_dev_id = settings
            .channel(ChannelId::Master)
            .device_id
            .as_deref()
            .filter(|id| *id != WATCH_PARTY_OUTPUT_ID)
            .map(|s| s.to_string())
            .or_else(|| resolve_live_default_multimedia_render_id(devices))?;

        let mut ch_apps: [Vec<String>; 3] = [Vec::new(), Vec::new(), Vec::new()];
        for (idx, ch) in [ChannelId::Game, ChannelId::Chat, ChannelId::Media]
            .into_iter()
            .enumerate()
        {
            ch_apps[idx] = settings.channel(ch).effective_apps();
        }
        if ch_apps.iter().all(|v| v.is_empty()) {
            return None;
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop_flag);
        let init_g = Self::compute_gains(settings);
        let gains = [
            Arc::new(AtomicU32::new(init_g[0].to_bits())),
            Arc::new(AtomicU32::new(init_g[1].to_bits())),
            Arc::new(AtomicU32::new(init_g[2].to_bits())),
        ];
        let gains_cb = [
            Arc::clone(&gains[0]),
            Arc::clone(&gains[1]),
            Arc::clone(&gains[2]),
        ];
        let eqs = Arc::new(Mutex::new([
            EqProcessor::new(48000.0, &settings.channel(ChannelId::Game).eq),
            EqProcessor::new(48000.0, &settings.channel(ChannelId::Chat).eq),
            EqProcessor::new(48000.0, &settings.channel(ChannelId::Media).eq),
        ]));
        let eqs_cb = Arc::clone(&eqs);

        let mut app_vols: HashMap<String, Arc<AtomicU32>> = HashMap::new();
        let mut ch_app_entries: [Vec<(String, Arc<AtomicU32>)>; 3] =
            [Vec::new(), Vec::new(), Vec::new()];
        let mut seen_hear = HashSet::new();
        for (idx, apps) in ch_apps.iter().enumerate() {
            for app in apps {
                let lower = app.to_lowercase();
                if seen_hear.insert(lower.clone()) {
                    let atom = Arc::new(AtomicU32::new(settings.app_volume(&lower).to_bits()));
                    app_vols.insert(lower, Arc::clone(&atom));
                    ch_app_entries[idx].push((app.clone(), atom));
                }
            }
        }

        let handle = thread::Builder::new()
            .name("lightmix-isolated-hear".to_string())
            .spawn(move || unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let Ok(enumerator) =
                    CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
                else {
                    CoUninitialize();
                    return;
                };
                let wide: Vec<u16> = target_dev_id.encode_utf16().chain(std::iter::once(0)).collect();
                let Ok(mm_dev) = enumerator.GetDevice(PCWSTR(wide.as_ptr())) else {
                    CoUninitialize();
                    return;
                };
                let Ok(audio_client) = mm_dev.Activate::<IAudioClient>(CLSCTX_ALL, None) else {
                    CoUninitialize();
                    return;
                };

                let wfx = WAVEFORMATEX {
                    wFormatTag: 0x0003,
                    nChannels: 2,
                    nSamplesPerSec: 48000,
                    nAvgBytesPerSec: 48000 * 8,
                    nBlockAlign: 8,
                    wBitsPerSample: 32,
                    cbSize: 0,
                };
                let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                let event = CreateEventW(None, false, false, None).ok();
                if audio_client
                    .Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 100_000, 0, &wfx, None)
                    .is_err()
                {
                    if let Some(ev) = event {
                        let _ = CloseHandle(ev);
                    }
                    CoUninitialize();
                    return;
                }
                if let Some(ev) = event {
                    let _ = audio_client.SetEventHandle(ev);
                }
                let Ok(buffer_frames) = audio_client.GetBufferSize() else {
                    if let Some(ev) = event {
                        let _ = CloseHandle(ev);
                    }
                    CoUninitialize();
                    return;
                };
                let Ok(render_client) = audio_client.GetService::<IAudioRenderClient>() else {
                    if let Some(ev) = event {
                        let _ = CloseHandle(ev);
                    }
                    CoUninitialize();
                    return;
                };

                let mut captures = Vec::new();
                let mut consumers: [Vec<(HeapCons<f32>, Arc<AtomicU32>)>; 3] =
                    [Vec::new(), Vec::new(), Vec::new()];
                for (idx, entries) in ch_app_entries.iter().enumerate() {
                    for (app, vol_atom) in entries {
                        if let Ok((cap, cons)) = ProcessLoopbackCapture::start(app) {
                            captures.push(cap);
                            consumers[idx].push((cons, Arc::clone(vol_atom)));
                        }
                    }
                }

                let mut lim_l = SoftLimiter::new(48000.0);
                let mut lim_r = SoftLimiter::new(48000.0);
                let _ = audio_client.Start();

                while !stop_cb.load(Ordering::Relaxed) {
                    if let Some(ev) = event {
                        let wait = WaitForSingleObject(ev, 50);
                        if wait != WAIT_OBJECT_0 && stop_cb.load(Ordering::Relaxed) {
                            break;
                        }
                    } else {
                        thread::sleep(Duration::from_millis(10));
                    }

                    let Ok(pad) = audio_client.GetCurrentPadding() else {
                        break;
                    };
                    let avail = buffer_frames.saturating_sub(pad).min(480) as usize;
                    if avail == 0 {
                        continue;
                    }

                    let g = [
                        load_f32(&gains_cb[0]),
                        load_f32(&gains_cb[1]),
                        load_f32(&gains_cb[2]),
                    ];
                    let mut eq_guard = eqs_cb.try_lock().ok();
                    if let Ok(ptr) = render_client.GetBuffer(avail as u32) {
                        let out = std::slice::from_raw_parts_mut(ptr as *mut f32, avail * 2);
                        for i in 0..avail {
                            let mut sum_l = 0.0_f32;
                            let mut sum_r = 0.0_f32;
                            for ch_idx in 0..3 {
                                let ch_g = g[ch_idx];
                                let mut ch_l = 0.0_f32;
                                let mut ch_r = 0.0_f32;
                                for (cons, app_vol_atom) in consumers[ch_idx].iter_mut() {
                                    let av = load_f32(app_vol_atom);
                                    ch_l += cons.try_pop().unwrap_or(0.0) * av;
                                    ch_r += cons.try_pop().unwrap_or(0.0) * av;
                                }
                                if let Some(ref mut eq_arr) = eq_guard {
                                    (ch_l, ch_r) = eq_arr[ch_idx].process_stereo_frame(ch_l, ch_r);
                                }
                                sum_l += ch_l * ch_g;
                                sum_r += ch_r * ch_g;
                            }
                            out[i * 2] = lim_l.process(sum_l);
                            out[i * 2 + 1] = lim_r.process(sum_r);
                        }
                        let _ = render_client.ReleaseBuffer(avail as u32, 0);
                    }
                }

                let _ = audio_client.Stop();
                if let Some(ev) = event {
                    let _ = CloseHandle(ev);
                }
                drop(captures);
                CoUninitialize();
            })
            .ok()?;

        Some(Self {
            stop_flag,
            thread: Some(handle),
            gains,
            app_vols,
            eqs,
        })
    }

    fn update_params(&self, settings: &AppSettings) {
        let g = Self::compute_gains(settings);
        for i in 0..3 {
            store_f32(&self.gains[i], g[i]);
        }
        for (lower_app, atom) in &self.app_vols {
            store_f32(atom, settings.app_volume(lower_app));
        }
        if let Ok(mut eq_arr) = self.eqs.try_lock() {
            eq_arr[0].update_config(&settings.channel(ChannelId::Game).eq);
            eq_arr[1].update_config(&settings.channel(ChannelId::Chat).eq);
            eq_arr[2].update_config(&settings.channel(ChannelId::Media).eq);
        }
    }
}

impl Drop for IsolatedMixerHearEngine {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

/// Top-level modular audio router.
pub struct MixerEngine {
    params: Arc<LiveMixerParams>,
    pub meters: SharedMeterState,
    mic_cons_slot: Arc<Mutex<Option<HeapCons<f32>>>>,
    mic_cons_pending: Arc<AtomicBool>,
    sidetone_cons_slot: Arc<Mutex<Option<HeapCons<f32>>>>,
    sidetone_cons_pending: Arc<AtomicBool>,
    mic_capture: Option<MicCaptureManager>,
    mic_sidetone: Option<MicSidetoneOutput>,
    passthrough: Option<CablePassthroughEngine>,
    watch_party: Option<WatchPartyEngine>,
    isolated_hear: Option<IsolatedMixerHearEngine>,
    policy_isolation: PolicyIsolationManager,
    pub sink_status: SinkStatus,
    last_streamer_mode: bool,
    last_test_live_mix: bool,
    last_watch_party_sig: String,
    last_hear_sig: String,
}

impl MixerEngine {
    pub fn new(
        settings: &AppSettings,
        devices: &DeviceSnapshot,
        soundboard: &SoundboardEngine,
    ) -> Self {
        let params = Arc::new(LiveMixerParams::new(settings));
        let meters = SharedMeterState::new();
        let mut engine = Self {
            params,
            meters,
            mic_cons_slot: Arc::new(Mutex::new(None)),
            mic_cons_pending: Arc::new(AtomicBool::new(false)),
            sidetone_cons_slot: Arc::new(Mutex::new(None)),
            sidetone_cons_pending: Arc::new(AtomicBool::new(false)),
            mic_capture: None,
            mic_sidetone: None,
            passthrough: None,
            watch_party: None,
            isolated_hear: None,
            policy_isolation: PolicyIsolationManager::new(),
            sink_status: SinkStatus::NoVirtualSink,
            last_streamer_mode: false,
            last_test_live_mix: false,
            last_watch_party_sig: String::new(),
            last_hear_sig: String::new(),
        };
        // On startup, guarantee all physical devices are unmuted
        unmute_all_physical_devices(devices);
        engine.sync(settings, devices, soundboard, true);
        engine
    }

    fn collect_managed_and_unassigned_v2(
        settings: &AppSettings,
        sink: &SinkStatus,
    ) -> (Vec<String>, Vec<String>, Vec<String>) {
        let mut managed_apps: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        let mut push_unique = |app: &str| {
            if !is_system_noise_exe(app) && seen.insert(app.to_lowercase()) {
                managed_apps.push(app.to_string());
            }
        };

        let sess = poll_audio_sessions_and_meters(None);
        let live_apps: Vec<String> = sess
            .apps
            .iter()
            .filter(|a| !is_system_noise_exe(&a.process_name))
            .map(|a| a.process_name.clone())
            .collect();

        let mut assigned_top_or_wp: HashSet<String> = HashSet::new();
        for ch in [ChannelId::Game, ChannelId::Chat, ChannelId::Media] {
            for app in settings.channel(ch).effective_apps() {
                assigned_top_or_wp.insert(app.to_lowercase());
                push_unique(&app);
            }
        }
        if settings.watch_party_mode {
            for cfg in settings.watch_party_devices.values() {
                if !cfg.included {
                    continue;
                }
                for app in &live_apps {
                    let excluded = cfg.per_app_routing
                        && cfg
                            .excluded_apps
                            .iter()
                            .any(|e| e.eq_ignore_ascii_case(app));
                    if !excluded {
                        assigned_top_or_wp.insert(app.to_lowercase());
                        push_unique(app);
                    }
                }
            }
        }

        let mut unassigned_apps: Vec<String> = Vec::new();
        let mut seen_unassigned = HashSet::new();
        for app in &live_apps {
            let lower = app.to_lowercase();
            if !assigned_top_or_wp.contains(&lower) {
                if seen_unassigned.insert(lower) {
                    unassigned_apps.push(app.clone());
                }
                if matches!(sink, SinkStatus::Isolated { .. }) {
                    push_unique(app);
                }
            }
        }
        (managed_apps, unassigned_apps, live_apps)
    }

    fn collect_allowed_physical_endpoints(
        settings: &AppSettings,
        devices: &DeviceSnapshot,
    ) -> HashSet<String> {
        let mut allowed = HashSet::new();
        if let Some(top_id) = settings
            .channel(ChannelId::Master)
            .device_id
            .as_deref()
            .filter(|id| *id != WATCH_PARTY_OUTPUT_ID)
            .map(|s| s.to_string())
            .or_else(|| resolve_live_default_multimedia_render_id(devices))
        {
            allowed.insert(top_id);
        }
        if settings.watch_party_mode {
            for (dev_id, cfg) in &settings.watch_party_devices {
                if cfg.included {
                    allowed.insert(dev_id.clone());
                }
            }
        }
        allowed
    }

    fn compute_hybrid_app_gains(
        settings: &AppSettings,
        wp_app_targets: &HashMap<String, Vec<(String, f32)>>,
    ) -> HashMap<String, (f32, bool)> {
        let mut map = HashMap::new();
        let master = settings.channel(ChannelId::Master);
        let m_vol = if master.muted {
            0.0
        } else {
            master.personal_volume.clamp(0.0, 1.0)
        };
        for ch in [ChannelId::Game, ChannelId::Chat, ChannelId::Media] {
            let c = settings.channel(ch);
            let muted = master.muted || c.muted;
            let chatmix = match ch {
                ChannelId::Game if settings.chat_mix > 0.0 => (1.0 - settings.chat_mix).clamp(0.0, 1.0),
                ChannelId::Chat if settings.chat_mix < 0.0 => (1.0 + settings.chat_mix).clamp(0.0, 1.0),
                _ => 1.0,
            };
            let raw_gain = if muted {
                0.0
            } else {
                (c.personal_volume.clamp(0.0, 1.0) * m_vol * chatmix).clamp(0.0, 1.0)
            };
            for app in c.effective_apps() {
                if !is_system_noise_exe(&app) {
                    let lower = app.to_lowercase();
                    let wp_needs = wp_app_targets
                        .get(&lower)
                        .map(|v| !v.is_empty())
                        .unwrap_or(false);
                    let live_needs = settings.streamer_mode && ch == ChannelId::Media;
                    // When channel/master HEAR == 0% or muted while Watch Party needs the app, omit from Top Deck
                    // so Case 2 moves it directly to Watch Party at 100% while keeping headphones silent.
                    if (muted || raw_gain <= 0.001) && wp_needs {
                        continue;
                    }
                    let app_vol = settings.app_volume(&lower);
                    let combined = if muted {
                        0.0
                    } else {
                        (raw_gain * app_vol).clamp(0.0, 1.0)
                    };
                    // Keep app in Top Deck when individual_app_vol == 0.0 (never trigger IAudioPolicyConfigFactory);
                    // apply 0.02 floor only when combined > 0.001 and Watch Party or LIVE needs loopback signal.
                    let (effective_gain, effective_muted) =
                        if !muted && raw_gain > 0.001 && app_vol <= 0.001 {
                            (0.0, true)
                        } else if !muted && combined > 0.001 && (wp_needs || live_needs) {
                            (combined.max(0.02), false)
                        } else {
                            (combined, muted)
                        };
                    map.insert(lower, (effective_gain, effective_muted));
                }
            }
        }
        map
    }

    fn collect_wp_app_targets(
        settings: &AppSettings,
        devices: &DeviceSnapshot,
        live_apps: &[String],
    ) -> HashMap<String, Vec<(String, f32)>> {
        let mut map: HashMap<String, Vec<(String, f32)>> = HashMap::new();
        if !settings.watch_party_mode {
            return map;
        }
        let is_hfp = |name: &str| {
            let l = name.to_lowercase();
            l.contains("hands-free") || l.contains("hfp") || l.contains("ag audio")
        };

        let mut enabled_devs: Vec<(&String, &crate::settings::WatchPartyDeviceConfig)> = settings
            .watch_party_devices
            .iter()
            .filter(|(id, cfg)| {
                cfg.included
                    && devices
                        .render_devices
                        .iter()
                        .find(|d| &d.id == *id)
                        .map(|d| {
                            d.kind != crate::device_watchdog::DeviceKind::VirtualCable
                                && !is_hfp(&d.name)
                        })
                        .unwrap_or(false)
            })
            .collect();
        enabled_devs.sort_by(|a, b| a.0.cmp(b.0));

        let mut candidate_apps: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for a in live_apps {
            if !is_system_noise_exe(a) && seen.insert(a.to_lowercase()) {
                candidate_apps.push(a.clone());
            }
        }
        for ch in [ChannelId::Game, ChannelId::Chat, ChannelId::Media] {
            for a in settings.channel(ch).effective_apps() {
                if !is_system_noise_exe(&a) && seen.insert(a.to_lowercase()) {
                    candidate_apps.push(a);
                }
            }
        }

        for (dev_id, cfg) in enabled_devs {
            for app in &candidate_apps {
                let excluded = cfg.per_app_routing
                    && cfg
                        .excluded_apps
                        .iter()
                        .any(|e| e.eq_ignore_ascii_case(app));
                if !excluded {
                    let app_vol = if cfg.per_app_routing {
                        cfg.app_volume(app)
                    } else {
                        1.0
                    };
                    let effective_wp_vol = (cfg.volume.clamp(0.0, 1.0) * app_vol).clamp(0.0, 1.0);
                    map.entry(app.to_lowercase())
                        .or_default()
                        .push((dev_id.clone(), effective_wp_vol));
                }
            }
        }
        map
    }

    fn resolve_selected_mic_device_id(
        settings: &AppSettings,
        devices: &DeviceSnapshot,
    ) -> Option<String> {
        settings
            .channel(ChannelId::Mic)
            .device_id
            .as_deref()
            .filter(|id| devices.capture_devices.iter().any(|d| d.id == *id))
            .map(|s| s.to_string())
            .or_else(|| devices.fallback_capture_id.clone())
    }

    pub fn sync(
        &mut self,
        settings: &AppSettings,
        devices: &DeviceSnapshot,
        soundboard: &SoundboardEngine,
        force_rebuild: bool,
    ) {
        self.params.update(settings);
        unmute_all_physical_devices(devices);

        // Strict virtual-only 2-channel dummy sink (never picks CABLE In 16ch or physical devices)
        self.sink_status = select_isolation_sink(devices, settings.streamer_mode);
        let (managed_apps, unassigned_apps, live_apps) =
            Self::collect_managed_and_unassigned_v2(settings, &self.sink_status);
        let allowed_endpoints = Self::collect_allowed_physical_endpoints(settings, devices);
        let wp_app_targets = Self::collect_wp_app_targets(settings, devices, &live_apps);
        let hybrid_gains = Self::compute_hybrid_app_gains(settings, &wp_app_targets);
        self.policy_isolation.sync_isolated_apps(
            &managed_apps,
            &unassigned_apps,
            &hybrid_gains,
            &wp_app_targets,
            &allowed_endpoints,
            &self.sink_status,
            devices,
        );

        let is_mode_a = matches!(self.sink_status, SinkStatus::NoVirtualSink);
        let media_apps = settings.channel(ChannelId::Media).effective_apps();
        let need_passthrough_rebuild = force_rebuild
            || self.passthrough.is_none()
            || self.last_streamer_mode != settings.streamer_mode
            || self.last_test_live_mix != settings.test_live_mix
            || self
                .passthrough
                .as_ref()
                .map(|p| p.media_apps != media_apps)
                .unwrap_or(true);

        if need_passthrough_rebuild {
            self.passthrough = None;
            self.passthrough = Some(CablePassthroughEngine::start(
                settings,
                devices,
                &self.params,
                &self.meters,
                soundboard,
                &self.mic_cons_slot,
                &self.mic_cons_pending,
                is_mode_a,
            ));
            self.last_streamer_mode = settings.streamer_mode;
            self.last_test_live_mix = settings.test_live_mix;
        } else if let Some(ref pt) = self.passthrough {
            pt.update_media_eq(&settings.channel(ChannelId::Media).eq);
            pt.update_media_app_comps(settings, is_mode_a);
        }

        // Independent MicCaptureManager: ONLY restarts when Streamer Mode / Test Mix / MIC active state,
        // selected mic device ID, or CABLE rate actually changes (or if thread invalidated).
        // Never restarts on slider, EQ, Watch Party, media_apps, or unrelated DeviceWatchdog events!
        let mic_cfg = settings.channel(ChannelId::Mic);
        let master_cfg = settings.channel(ChannelId::Master);
        let mic_hear_active = !mic_cfg.muted
            && !master_cfg.muted
            && (master_cfg.personal_volume * mic_cfg.personal_volume) > 0.001
            && !settings.test_live_mix;
        let should_capture_mic = (settings.streamer_mode && !mic_cfg.stream_muted)
            || mic_hear_active
            || settings.test_live_mix;
        let desired_mic_id = Self::resolve_selected_mic_device_id(settings, devices);
        let cable_rate = self
            .passthrough
            .as_ref()
            .map(|p| p.cable_rate)
            .unwrap_or(48000);

        if !should_capture_mic || desired_mic_id.is_none() {
            if self.mic_capture.is_some() {
                self.mic_capture = None;
                if let Ok(mut g) = self.mic_cons_slot.lock() {
                    *g = None;
                    self.mic_cons_pending.store(true, Ordering::Release);
                }
                if let Ok(mut g) = self.sidetone_cons_slot.lock() {
                    *g = None;
                    self.sidetone_cons_pending.store(true, Ordering::Release);
                }
            }
        } else if let Some(mic_id) = desired_mic_id {
            let needs_mic_start = match &self.mic_capture {
                None => true,
                Some(mc) => {
                    mc.device_id != mic_id
                        || mc.cable_rate != cable_rate
                        || !mc.alive_flag.load(Ordering::Relaxed)
                }
            };
            if needs_mic_start {
                self.mic_capture = None;
                self.mic_capture = Some(MicCaptureManager::start(
                    mic_id,
                    cable_rate,
                    settings,
                    &self.params,
                    &self.meters,
                    &self.mic_cons_slot,
                    &self.mic_cons_pending,
                    &self.sidetone_cons_slot,
                    &self.sidetone_cons_pending,
                ));
            } else if let Some(ref mc) = self.mic_capture {
                mc.update_eq(&mic_cfg.eq);
            }
        }

        // MIC HEAR (sidetone) shared-mode output on Auto (eMultimedia) device
        let sidetone_dev_id = if mic_hear_active {
            resolve_live_default_multimedia_render_id(devices)
        } else {
            None
        };
        if let Some(st_id) = sidetone_dev_id {
            let need_st = self
                .mic_sidetone
                .as_ref()
                .map(|st| st.device_id != st_id)
                .unwrap_or(true);
            if need_st {
                self.mic_sidetone = None;
                self.mic_sidetone = MicSidetoneOutput::start(
                    st_id,
                    Arc::clone(&self.sidetone_cons_slot),
                    Arc::clone(&self.sidetone_cons_pending),
                    Arc::clone(&self.params),
                );
            }
        } else if self.mic_sidetone.is_some() {
            self.mic_sidetone = None;
        }

        // Isolated Mixer HEAR DSP renderer (active ONLY in Mode B Full DSP Dummy-Sink Mode)
        if matches!(self.sink_status, SinkStatus::Isolated { .. }) {
            let hear_sig = format!(
                "{:?}|{:?}|{:?}|{:?}|{}",
                settings.channel(ChannelId::Game).effective_apps(),
                settings.channel(ChannelId::Chat).effective_apps(),
                media_apps,
                settings.channel(ChannelId::Master).device_id,
                settings.watch_party_mode
            );
            if force_rebuild || self.isolated_hear.is_none() || hear_sig != self.last_hear_sig {
                self.isolated_hear = None;
                self.isolated_hear = IsolatedMixerHearEngine::start(settings, devices);
                self.last_hear_sig = hear_sig;
            } else if let Some(ref ih) = self.isolated_hear {
                ih.update_params(settings);
            }
        } else {
            self.isolated_hear = None;
            self.last_hear_sig.clear();
        }

        // Watch Party Engine (Auto-Device + Two-Toggle + Opt-Out; never rebuilds on volume/EQ)
        if settings.watch_party_mode {
            let mut wp_entries: Vec<(&String, bool, bool, Vec<&String>)> = settings
                .watch_party_devices
                .iter()
                .filter(|(_, c)| c.included)
                .map(|(id, c)| {
                    let mut ex: Vec<&String> = c.excluded_apps.iter().collect();
                    ex.sort();
                    (id, c.included, c.per_app_routing, ex)
                })
                .collect();
            wp_entries.sort_by(|a, b| a.0.cmp(b.0));
            let sig = format!(
                "{}|{:?}|{:?}|{:?}|{:?}|{:?}",
                settings.watch_party_gaming_priority,
                wp_entries,
                live_apps,
                settings.channel(ChannelId::Game).effective_apps(),
                settings.channel(ChannelId::Chat).effective_apps(),
                media_apps
            );
            if force_rebuild || self.watch_party.is_none() || sig != self.last_watch_party_sig {
                self.watch_party = None;
                self.watch_party = Some(WatchPartyEngine::start(
                    settings,
                    devices,
                    &hybrid_gains,
                    &wp_app_targets,
                    is_mode_a,
                ));
                self.last_watch_party_sig = sig;
            } else if let Some(ref wp) = self.watch_party {
                wp.update_params(settings, is_mode_a, &hybrid_gains);
            }
        } else if self.watch_party.is_some() {
            self.watch_party = None;
            self.last_watch_party_sig.clear();
        }

        if settings.apply_equalizer_apo {
            let _ = sync_equalizer_apo(&settings.channel(ChannelId::Game).eq);
        }
    }

    pub fn panic_reset(
        &mut self,
        settings: &AppSettings,
        devices: &DeviceSnapshot,
        soundboard: &SoundboardEngine,
    ) {
        soundboard.stop_all();
        self.mic_sidetone = None;
        self.mic_capture = None;
        self.passthrough = None;
        self.watch_party = None;
        self.isolated_hear = None;
        self.policy_isolation.restore_all(devices);
        restore_all_redirected_apps();
        unmute_all_physical_devices(devices);
        thread::sleep(Duration::from_millis(50));
        self.sync(settings, devices, soundboard, true);
    }

    pub fn refresh_isolation(&mut self, settings: &AppSettings, devices: &DeviceSnapshot) {
        let (managed_apps, unassigned_apps, live_apps) =
            Self::collect_managed_and_unassigned_v2(settings, &self.sink_status);
        let allowed_endpoints = Self::collect_allowed_physical_endpoints(settings, devices);
        let wp_app_targets = Self::collect_wp_app_targets(settings, devices, &live_apps);
        let hybrid_gains = Self::compute_hybrid_app_gains(settings, &wp_app_targets);
        self.policy_isolation.sync_isolated_apps(
            &managed_apps,
            &unassigned_apps,
            &hybrid_gains,
            &wp_app_targets,
            &allowed_endpoints,
            &self.sink_status,
            devices,
        );
    }
}

pub fn format_device_label(dev: &AudioDeviceInfo) -> String {
    if dev.is_default {
        format!("[Default] {}", dev.name)
    } else {
        dev.name.clone()
    }
}
