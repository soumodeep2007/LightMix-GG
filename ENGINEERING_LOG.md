# LightMix-GG — Engineering Journey: Real Bugs & How I Fixed Them

Building a pure-Rust Windows Core Audio mixer without hijacking system defaults meant running head-first into undocumented WinRT interfaces, Chromium multi-process audio sandboxing, WASAPI clock drift, and Windows privacy protections. This log documents seven real bugs encountered during development and the exact fixes implemented in [`src/`](./src).

---

## #1 Unassigned Apps & Chromium Multi-Process Audio Bleed

**Symptom:**
Even after routing `brave.exe` or other Chromium-based browsers to a channel or trying to isolate unassigned apps, audio continued leaking straight to the primary headphones—or only some browser tabs were affected.

**Root Cause:**
1. Standard `IPolicyConfig` does not support persistent per-process output redirection on Windows 10/11; per-app routing requires the internal WinRT activation factory `Windows.Media.Internal.AudioPolicyConfig` (`IAudioPolicyConfigFactory`).
2. Chromium browsers do not play audio from their main UI PID (`brave.exe` root process). Audio rendering is offloaded to a utility child process (`--utility-sub-type=audio.mojom.AudioService`), while `IAudioPolicyConfigFactory` expects exact WinRT Software Device (SWD) interface IDs (`\\?\SWD#MMDEVAPI#<id>#{e6327cad-dcec-4949-ae8a-991e976a79d2}`), not raw `IMMDevice` IDs.

**Fix Implemented:**
- Implemented [`src/policy_config.rs`](./src/policy_config.rs) querying `RoGetActivationFactory("Windows.Media.Internal.AudioPolicyConfig")` for both Windows 11 (`IID_POLICY_CONFIG_WIN11`) and Windows 10 (`IID_POLICY_CONFIG_WIN10`) vtables, formatting every endpoint with `format_swd_device_id()` across `[eConsole, eMultimedia, eCommunications]`.
- Added `poll_all_render_sessions()` in [`src/audio_sessions.rs`](./src/audio_sessions.rs) + `find_all_pids_by_name()` in [`src/process_loopback.rs`](./src/process_loopback.rs) so *both* ToolHelp PIDs and live WASAPI Audio Service session PIDs receive endpoint redirection.
- In `find_pid_by_name()`, walked up the `PROCESSENTRY32W` parent PID chain within the same executable so `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE` captures the entire browser process tree from a single loopback stream.
- Cached `last_assigned` per PID in `PolicyIsolationManager` so `SetPersistedDefaultAudioEndpoint` is called **strictly once** per PID/target change, preventing Chromium `AUDCLNT_E_DEVICE_INVALIDATED` playback crashes.

---

## #2 `CABLE In 16ch` Breaking Browsers & Colliding With Streamer Mode

**Symptom:**
Using VB-CABLE's secondary `CABLE In 16ch` endpoint as a silent dummy sink caused YouTube and Chromium browsers to throw `"Audio renderer error. Please restart your computer"` and leaked/collided with `CABLE Input` during Streamer Mode.

**Root Cause:**
`CABLE In 16ch` is a 16-channel virtual endpoint within the same VB-CABLE driver pipe as `CABLE Input`. Chromium's audio sandbox rejects 16-channel spatial layouts when forced as a persisted endpoint, and sharing the VB-CABLE pipe contaminates Streamer Mode's `CABLE Output` mix.

**Fix Implemented:**
- Permanently blacklisted `16ch` in `select_isolation_sink()` ([`src/policy_config.rs`](./src/policy_config.rs)) and added `clear_stale_cable_16ch_persisted_endpoints()` to scrub any leftover Windows persisted overrides on startup and `Panic Reset Audio`.
- Invented the **Smart Hybrid Mode A/B** architecture in [`src/mixer_engine.rs`](./src/mixer_engine.rs):
  - **Mode B (Full DSP)** automatically activates when a free 2-channel virtual cable is available (e.g., an optional 2nd virtual cable, or `CABLE Input` when Streamer Mode is OFF).
  - **Mode A (Smart Hybrid)** automatically takes over when `Streamer Mode == ON` with a single VB-CABLE (or with 0 virtual cables installed), scaling/muting sessions directly via `ISimpleAudioVolume` while keeping Watch Party and Streamer Mode 100% conflict-free.

---

## #3 Silent Empty `Live WASAPI Sessions` Bug

**Symptom:**
Active apps playing audio (such as browsers or games) occasionally failed to appear in the mixer's live app list and showed an empty `Live WASAPI Sessions:` section in `Copy Debug Info`.

**Root Cause:**
1. Polling only the default multimedia endpoint missed apps playing on secondary physical headsets or virtual endpoints.
2. Threads calling Windows Core Audio without explicit `COINIT_MULTITHREADED` initialization or using truncated process name buffers silently dropped sessions.

**Fix Implemented:**
- Updated [`src/audio_sessions.rs`](./src/audio_sessions.rs) (`poll_audio_sessions_and_meters` and `poll_all_render_sessions`) to call `CoInitializeEx(None, COINIT_MULTITHREADED)` and iterate **every** `DEVICE_STATE_ACTIVE` `eRender` endpoint via `EnumAudioEndpoints`.
- Kept both `AudioSessionStateActive` and `AudioSessionStateInactive` sessions (filtering only `AudioSessionStateExpired` and `IsSystemSoundsSession() == S_OK`) and expanded `QueryFullProcessImageNameW` to a 512-`u16` buffer for reliable executable name resolution.

---

## #4 Solving the SteelSeries GG "Bricked Mic" Trap (Zero-Brick Safety)

**Symptom:**
Traditional software mixers change Windows' global Default Input/Output devices to virtual cables. If the mixer is killed in Task Manager, crashes, or a USB/Bluetooth headset is unplugged, Discord/Valorant/Windows are left pointing at a dead virtual sink—effectively bricking the user's mic and audio.

**Root Cause:**
Relying on `IPolicyConfig::SetDefaultEndpoint` mutates global OS state that does not self-heal if the user-mode audio router exits unexpectedly.

**Fix Implemented:**
- **Strictly forbade `SetDefaultEndpoint`** across the entire codebase. Users keep their physical microphone and headphones as Windows Default Input/Output, and select `CABLE Output` only inside the apps where they want Streamer Mode.
- Built [`src/device_watchdog.rs`](./src/device_watchdog.rs) around `IMMNotificationClient` (`OnDeviceAdded`, `OnDeviceRemoved`, `OnDefaultDeviceChanged`, `OnDeviceStateChanged`) with an `80 ms` coalesce window so device hot-plugs trigger `MixerEngine::sync(..., force_rebuild=true)` in under `300 ms`.
- Added a global `std::panic::set_hook` in [`src/main.rs`](./src/main.rs) plus `Panic Reset Audio` to restore all per-PID endpoints, session volumes, and physical device mute states on any failure.

---

## #5 390 Microphone Privacy Requests & Windows Sound Recorder Freeze

**Symptom:**
Windows Microphone Privacy history logged hundreds of rapid mic access requests in a single session, and opening **Windows Sound Recorder** (`Microsoft.WindowsSoundRecorder.exe`) caused audio capture freezes or conflicts.

**Root Cause:**
1. Early mixer rebuilds restarted `MicCaptureManager` whenever *unrelated* UI settings changed (sliders, EQ, Watch Party toggles, or unrelated device events), triggering a new Windows mic privacy access event every few milliseconds.
2. Sound Recorder and screen recorders were being picked up as "live audio apps" and redirected/captured, creating feedback or capture locks.
3. Non-shared WASAPI initialization or missing error backoff caused tight retry loops when a mic endpoint was temporarily busy.

**Fix Implemented:**
- Isolated `MicCaptureManager` in [`src/mixer_engine.rs`](./src/mixer_engine.rs) so it **only** starts/restarts when `should_capture_mic`, the selected mic `device_id`, or `cable_rate` actually changes—and tears down cleanly when idle (`mic_capture = None`). All fader, EQ, RNNoise, boost, and gate adjustments update lock-free via `LiveMixerParams` atomics and `mic_eq_dirty`.
- Enforced strict `AUDCLNT_SHAREMODE_SHARED` capture using native `GetMixFormat()` with `500_000` (`50 ms`) buffers and exponential error backoff (`500 ms` up to `5000 ms`).
- Added `voicerecorder.exe`, `soundrec.exe`, `soundrecorder.exe`, `microsoft.windowssoundrecorder.exe`, `obs64.exe`, `obs32.exe`, `audacity.exe`, and `snippingtool.exe` to `SYSTEM_NOISE_EXES` in [`src/process_loopback.rs`](./src/process_loopback.rs) and `purge_blacklisted_apps()` in [`src/settings.rs`](./src/settings.rs).

---

## #6 Rapid Rhythmic Mic Stuttering & Robotic Voice

**Symptom:**
Side-by-side comparison recordings proved the raw physical microphone was crystal clear, yet the processed `CABLE Output` stream exhibited rapid rhythmic stuttering, metallic artifacts, and chopped soft syllables.

**Root Cause:**
Multiple subtle real-time audio bugs compounded together:
1. Capture and render threads ran at normal OS scheduling priority, causing buffer misses during game CPU spikes.
2. Sharing a single SPSC ring buffer between `CABLE Input` and local sidetone monitoring caused the monitor consumer to steal samples from the broadcast consumer.
3. Zero-padding partial WASAPI packets into `nnnoiseless` (`DenoiseState::FRAME_SIZE = 480`) injected 10 ms periodic discontinuities; furthermore, `DenoiseState::process_frame` introduces a **1-frame (480-sample) internal window delay**, so blending `denoised` with the *current* frame's dry signal created comb-filtering/robotic phasing.
4. Slight clock skew between the physical mic ADC crystal and VB-CABLE's virtual clock caused periodic ring buffer underruns/overruns.

**Fix Implemented (in [`src/mixer_engine.rs`](./src/mixer_engine.rs) & [`src/dsp_eq.rs`](./src/dsp_eq.rs)):**
- Pinned capture, sidetone, monitor, and `CABLE Input` threads to Windows **MMCSS `"Pro Audio"`** (`MmcssGuard` via `AvSetMmThreadCharacteristicsW`) with event-driven `50 ms` shared-mode WASAPI buffers.
- Split mic output into **dedicated lock-free SPSC ring buffers** (`mic_prod` exclusively for `CABLE Input`; `st_prod` exclusively for `MicSidetoneOutput`).
- Added a continuous 480-sample `VecDeque<f32>` FIFO (`fifo_48k`) so RNNoise never sees zero-padded partial packets, plus `dry_delay_frame` for **exact 1-frame phase-aligned dry blending** and a 250 ms VAD speech-hangover floor (`15%` dry signal during speech).
- Placed `Mic Boost` (`0..+24 dB`) *before* RNNoise and defaulted `Fan Gate` to Off (`-80 dB`, hard-bypassed `<= -78 dB`).
- Built a **40 ms Broadcast** (`1920` mono samples; **15 ms Low-Latency** = `720`) cushion with a `±480`-sample deadband and gentle `1.001` / `0.999` (`±0.1%`) adaptive drift resampling, 48-sample fade-in/fade-out on prime/underrun, and live `MIC_DIAG` counters (`mic_underruns`, `mic_overruns`, `capture_discontinuities`, `mic_ring_fill_ms`) exposed in `Copy Debug Info`.

---

## #7 Independent Watch Party Volume & 3-Tier Individual Per-App Sliders

**Symptom:**
1. Lowering a channel's `HEAR` fader or muting `HEAR` in Mode A caused Watch Party friends' headphones (or `LIVE` Media) to go quiet too, because `ProcessLoopbackCapture` captures audio *after* Windows' per-session `ISimpleAudioVolume` attenuation.
2. When an app was parked in the Unassigned Dock (`HEAR = 0%`) and enabled on a Watch Party device, opening a loopback stream played nothing—or opening a stream on the same headset caused echo.
3. Users needed per-app `0%–100%` sliders inside channels (e.g., lowering Discord vs. a friend, or Spotify vs. Chrome) without cluttering the 5-column mixer.

**Fix Implemented:**
- **Inverse Gain Compensation:** In `CablePassthroughEngine` and `WatchPartyEngine` ([`src/mixer_engine.rs`](./src/mixer_engine.rs)), Mode A computes `comp = min(1.0 / hear_gain, 50.0)` with a `0.02` physical-session floor whenever Watch Party or `LIVE` Media needs the signal—keeping Watch Party and Stream volume 100% independent of your personal `HEAR` fader.
- **Case-2 Direct Endpoint Switching:** When an app has `HEAR == 0%` or is omitted from the Top Deck while enabled in Watch Party (`!in_top && !wp_list.is_empty()`), `PolicyIsolationManager` routes that app's PIDs directly to `wp_targets[0]` via `IAudioPolicyConfigFactory` (zero loopback stream needed on the first Watch Party device, zero echo on your headset).
- **3-Tier Collapsible Per-App Sliders:** Added `app_volumes` and per-device `WatchPartyDeviceConfig::app_volumes` in [`src/settings.rs`](./src/settings.rs) with `100%` default `MASTER HEAR`, clickable `%` badges on app pills, channel `Per-App Vol` toggles, and `MASTER` `Expand All App Sliders` / `Reset App Vols (100%)` buttons—all synced lock-free via `AtomicU32` with zero stream restarts.
