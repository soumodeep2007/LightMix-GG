# LightMix-GG — System Architecture Blueprint

This document is a reverse-engineered technical reference of **LightMix-GG v1.0.0**, verified directly against every source file in [`src/`](./src).

---

## 1. Codebase Module Map

| File | Primary Responsibility | Key Structs, Enums & Windows / Rust APIs |
| :--- | :--- | :--- |
| [`src/main.rs`](./src/main.rs) | Dual-mode entrypoint (Win32 tray daemon + `--ui-port` UI subprocess), single-instance lock, panic safety hook, local TCP IPC server | `CreateMutexW`, `CreateEventW`, `GetMessageW`, `SetTimer`, `TrayIconBuilder`, `TcpListener`, `Command::new` (`--ui-port`), `AppSettings` |
| [`src/ipc.rs`](./src/ipc.rs) | NDJSON IPC protocol between the background audio daemon and on-demand `eframe` UI process | `DaemonToUi` (`FullState`, `LiveTick`, `SettingsUpdated`, `CloseUi`), `UiToDaemon` (`UpdateSettings`, `PanicReset`, `TriggerSoundboard`, `StopAllSoundboard`, `SetAutostart`), `MeterSnapshot` |
| [`src/mixer_engine.rs`](./src/mixer_engine.rs) | Real-time audio engine orchestration, mic capture, sidetone, `CABLE Input` mixing, Mode-B DSP hear renderer, and Watch Party multi-device engine | `MixerEngine`, `LiveMixerParams`, `SharedMeterState`, `MmcssGuard` (`AvSetMmThreadCharacteristicsW("Pro Audio")`), `MicCaptureManager`, `MicSidetoneOutput`, `CablePassthroughEngine`, `TestMonitorOutput`, `WatchPartyEngine`, `IsolatedMixerHearEngine` |
| [`src/dsp_eq.rs`](./src/dsp_eq.rs) | 10-band Biquad EQ, `-0.5 dB` soft brickwall limiter, 2:1 vocal compressor, RNNoise voice DSP chain, optional Equalizer APO sync | `EqProcessor`, `SoftLimiter`, `VocalCompressor`, `VoiceDspChain`, `nnnoiseless::DenoiseState`, `biquad::DirectForm2Transposed`, `sync_equalizer_apo`, `restore_equalizer_apo` |
| [`src/policy_config.rs`](./src/policy_config.rs) | Per-PID Windows endpoint redirection, Mode A/B routing matrix, `CABLE In 16ch` cleanup, session volume/mute management | `PolicyIsolationManager`, `SinkStatus`, `PolicyConfigVtbl` (`IAudioPolicyConfigFactory`), `RoGetActivationFactory`, `ISimpleAudioVolume`, `IAudioEndpointVolume`, `select_isolation_sink` |
| [`src/process_loopback.rs`](./src/process_loopback.rs) | Per-process-tree WASAPI loopback capture, root-PID parent-chain walking, system/recorder process protection | `ProcessLoopbackCapture`, `ActivationHandler`, `ActivateAudioInterfaceAsync`, `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK`, `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`, `CreateToolhelp32Snapshot`, `SYSTEM_NOISE_EXES` |
| [`src/audio_sessions.rs`](./src/audio_sessions.rs) | Multi-endpoint WASAPI session & peak-meter enumeration across all active render devices | `ActiveAudioApp`, `AudioSessionSnapshot`, `poll_audio_sessions_and_meters`, `poll_all_render_sessions`, `IAudioSessionManager2`, `IAudioMeterInformation`, `QueryFullProcessImageNameW` |
| [`src/device_watchdog.rs`](./src/device_watchdog.rs) | Hardware-agnostic WASAPI device discovery and `<300 ms` hot-plug/unplug event watchdog | `DeviceWatchdog`, `NotificationClient` (`IMMNotificationClient`), `DeviceSnapshot`, `AudioDeviceInfo`, `DeviceKind`, `IMMDeviceEnumerator`, `cpal` fallback |
| [`src/soundboard.rs`](./src/soundboard.rs) | Lazy on-demand 20-slot soundboard decoding and dual local + `CABLE Input` playback | `SoundboardEngine`, `symphonia`, `rubato::FftFixedIn`, `cpal`, `HeapRb<f32>` |
| [`src/hotkeys.rs`](./src/hotkeys.rs) | Global Windows hotkeys for Media-to-Chat mute, Stop All, and 20 customizable soundboard triggers | `HotkeyManager`, `HotkeyAction`, `GlobalHotKeyManager`, `GlobalHotKeyEvent` |
| [`src/settings.rs`](./src/settings.rs) | Persistent `config.json` schema (`config_version = 10`), auto-assign to `MEDIA`, Windows `--minimized` Registry autostart | `AppSettings`, `ChannelId`, `ChannelConfig`, `EqPreset`, `WatchPartyDeviceConfig`, `SoundboardSlotConfig`, `set_windows_autostart` |
| [`src/icon.rs`](./src/icon.rs) | Decodes embedded `logo.png` into RGBA buffers for window and tray icons | `egui_icon_data`, `create_tray_icon_image` |
| [`src/ui/mod.rs`](./src/ui/mod.rs) | `eframe` GPU UI shell, IPC reader thread, top nav, bottom status bar, FAQ modal, `Copy Debug Info` generator | `LightMixUiApp`, `ActiveTab`, `draw_guide_modal`, `build_debug_info` |
| [`src/ui/mixer_view.rs`](./src/ui/mixer_view.rs) | Mode cards, 5 channel strips, custom GPU faders, drag-and-drop pills, collapsible `%` sliders, Mic DSP panel, Unassigned Dock, `CHATMIX`, Watch Party Deck | `draw_mixer_view`, `draw_sonar_fader`, `draw_friend_bottom_deck`, `MixerUiState`, `PendingEchoCaution` |
| [`src/ui/eq_view.rs`](./src/ui/eq_view.rs) | 10-band interactive EQ frequency curve, band sliders, Preamp control, Equalizer APO indicator | `draw_eq_view`, `draw_eq_curve` |
| [`src/ui/soundboard_panel.rs`](./src/ui/soundboard_panel.rs) | 2-column 20-slot soundboard editor, modifier selector, master volume, file picker | `draw_soundboard_panel`, `SoundboardUiState` |
| [`build.rs`](./build.rs) | Build-time PNG-to-ICO conversion and Windows resource embedding | `winres::WindowsResource`, `image::ImageFormat::Ico` |

*(Note: `src/ui/friend_routing_window.rs` exists in the repository as an uncompiled earlier prototype and is intentionally omitted from `src/ui/mod.rs`.)*

---

## 2. Diagram 1 — Process & Low-RAM Tray Architecture

LightMix-GG avoids keeping an idle OpenGL/Direct3D GPU context resident in RAM. Instead, the **Main Daemon Process** runs a pure Win32 `GetMessageW` event loop (`~4.2 MB` RAM, `0%` GPU when idle) and spawns a separate **GPU UI Subprocess** (`lightmix-gg.exe --ui-port <port>`) only when the user opens the window from the system tray.

```mermaid
flowchart TB
    subgraph Daemon["Main Process: Win32 Tray Daemon (Always Resident)"]
        LOCK["Single-Instance Mutex\n(Local\\LightMixGG_SingleInstance)"]
        W32["Win32 Message Loop\n(GetMessageW + 50ms WM_TIMER)"]
        TRAY["System Tray Icon & Menu\n(tray-icon)"]
        HK["Global Hotkey Listener\n(Ctrl+Alt+M, Ctrl+Alt+S, 20 Slots)"]
        MIX["MixerEngine + SoundboardEngine\n+ PolicyIsolationManager"]
        WD["DeviceWatchdog\n(IMMNotificationClient, 80ms coalesce)"]
        IPC_S["IPC Worker Thread (lightmix-daemon-ipc)\nTcpListener 127.0.0.1:0\n55ms ticks if UI open | 300ms sleep if closed"]
    end

    subgraph Child["Child Process: GPU UI (--ui-port, Spawned On Demand)"]
        EFRAME["eframe / egui Window\n(glow OpenGL backend, 60 FPS)"]
        UITHREAD["IPC Reader Thread\n(lightmix-ui-ipc-reader)"]
        VIEWS["Mixer / 4x EQ / Soundboard Views\n+ Echo Modal + Debug Info"]
    end

    LOCK --> W32
    W32 --> TRAY
    W32 --> HK
    W32 --> MIX
    WD -->|"DeviceChanged"| W32
    TRAY -->|"Open LightMix-GG"| Child
    IPC_S <-->|"NDJSON over Loopback TCP\n(FullState, LiveTick, UiToDaemon)"| UITHREAD
    UITHREAD --> EFRAME --> VIEWS
    EFRAME -->|"User Closes Window"| CHILD_EXIT["Child Process Exits\n(0% GPU, 0 MB UI RAM)"]
```

**Why RAM drops to ~4.2 MB when closed to tray:**
1. Closing the window terminates the `--ui-port` child process completely, releasing all `eframe`/`glow` GPU textures, font atlases, and window buffers.
2. When `ui_connected == false`, `lightmix-daemon-ipc` stops polling `IAudioSessionManager2` and `CreateToolhelp32Snapshot`, sleeping in `300 ms` intervals while `GetMessageW` sleeps on the Win32 message queue (`~0.1–0.5%` CPU).
3. If Streamer Mode and Watch Party are both OFF (or idle), audio capture/render threads are torn down completely.

---

## 3. Diagram 2 — Smart Hybrid Engine & 3-Tier Gain Hierarchy

LightMix-GG dynamically switches between **Mode B (Full DSP Dummy-Sink Mode)** and **Mode A (Smart Hybrid Session-Scaling Mode)** via `select_isolation_sink()` in [`src/policy_config.rs`](./src/policy_config.rs).

```mermaid
flowchart TD
    START["MixerEngine::sync()"] --> SCAN["select_isolation_sink(devices, streamer_mode)\nBlacklists CABLE In 16ch & physical devices"]

    SCAN -->|"Free 2-ch virtual sink found\n(2nd cable OR CABLE Input when Streamer=OFF)"| MODEB["Mode B: Full DSP Dummy-Sink Mode\n(SinkStatus::Isolated)"]
    SCAN -->|"No free 2-ch virtual sink\n(1 VB-CABLE with Streamer=ON, or 0 cables)"| MODEA["Mode A: Smart Hybrid Session-Scaling\n(SinkStatus::NoVirtualSink)"]

    MODEB --> REDIR["PolicyIsolationManager\nIAudioPolicyConfigFactory -> Dummy Sink\n(called strictly once per PID/target change)"]
    REDIR --> HEAR_ENG["IsolatedMixerHearEngine\nProcessLoopbackCapture per channel\n-> 10-Band EqProcessor -> SoftLimiter"]

    MODEA --> SESS_SCALE["PolicyIsolationManager\nISimpleAudioVolume::SetMasterVolume / SetMute\nDirectly on live physical WASAPI sessions"]
    SESS_SCALE --> INV_COMP["Inverse Gain Compensation\ncomp = min(1.0 / hear_gain, 50.0)\nKeeps Watch Party & LIVE Media at 100% unity"]

    subgraph GainFormula["3-Tier Gain Hierarchy & Windows Ceiling Rule"]
        TIER["Effective HEAR Gain =\nMASTER_HEAR * CHANNEL_HEAR * CHATMIX * INDIVIDUAL_APP_VOL"]
        CEIL["Windows Ceiling Rule:\nNever modifies IAudioEndpointVolume\nor IPublic/IPolicyConfig::SetDefaultEndpoint"]
    end

    HEAR_ENG --> GainFormula
    SESS_SCALE --> GainFormula
```

**Exact Gain & `CHATMIX` Formulas (from [`src/mixer_engine.rs`](./src/mixer_engine.rs)):**
- **`CHATMIX` (`settings.chat_mix` in `-1.0..=1.0`):**
  - `Game`: `if chat_mix > 0.0 { (1.0 - chat_mix).clamp(0.0, 1.0) } else { 1.0 }`
  - `Chat`: `if chat_mix < 0.0 { (1.0 + chat_mix).clamp(0.0, 1.0) } else { 1.0 }`
  - `Media`: `1.0`
- **3-Tier Multiplier:** `raw_gain = (channel.personal_volume * master.personal_volume * chatmix).clamp(0.0, 1.0)`, then `combined = (raw_gain * app_volume).clamp(0.0, 1.0)`.
- **Mode-A Safety Floor (`0.02`):** If `combined > 0.001` and the app is needed by Watch Party or `LIVE` Media, the physical session is floored at `0.02` so Windows still produces non-silent loopback samples for inverse compensation (`min(1.0 / hear_gain, 50.0)`), while `individual_app_vol == 0.0` mutes the session cleanly without changing endpoints.

---

## 4. Diagram 3 — Zero-Stutter Broadcast Mic DSP Pipeline

Every stage below is verified directly from `MicCaptureManager`, `CablePassthroughEngine`, `MicSidetoneOutput`, and `TestMonitorOutput` in [`src/mixer_engine.rs`](./src/mixer_engine.rs) and `VoiceDspChain` / `EqProcessor` / `VocalCompressor` in [`src/dsp_eq.rs`](./src/dsp_eq.rs).

```mermaid
flowchart LR
    CAP["Shared-Mode WASAPI Capture\n(MMCSS 'Pro Audio', 50ms buffer,\nGetMixFormat -> downmix to 48kHz mono)"]
    HPF["80 Hz 2nd-Order\nButterworth HPF"]
    BOOST["Pre-Gain Mic Boost\n(0..+24 dB, tanh*0.95)"]
    FIFO["Continuous 480-Sample\nVecDeque FIFO (10ms frames)"]
    RNN["nnnoiseless RNNoise\n(±32768.0 scale, 250ms VAD hold)\n+ 1-Frame Phase-Aligned Dry Blend"]
    GATE["Optional Smooth RMS Gate\n(5ms atk / 300ms hold / 200ms rel\nBypassed when <= -78 dB)"]
    EQ["10-Band Mic EqProcessor\n(Default: Broadcast Warm)\n+ SoftLimiter (-0.5 dB)"]
    COMP["VocalCompressor\n(2:1 @ -18 dB, 10ms/120ms)\n+ tanh * 0.95 Limiter"]

    subgraph Rings["Dedicated Lock-Free SPSC Ring Buffers (16384 samples each)"]
        RB_CABLE["CABLE Input SPSC Ring\n40ms Broadcast (1920) / 15ms Low-Lat (720)\n±480 deadband + ±0.1% Drift Resampler"]
        RB_ST["MIC HEAR Sidetone Ring\n(1200-sample prime, 48-sample fade)"]
    end

    CABLE_REN["CABLE Input Shared Render\n(MMCSS 'Pro Audio', 50ms buffer\nMic + LIVE Media + Soundboard -> SoftLimiter)"]
    ST_OUT["MicSidetoneOutput\n(Auto eMultimedia Headset)"]
    TEST_OUT["TestMonitorOutput\n(MONITORING LIVE MIX)"]

    CAP --> HPF --> BOOST --> FIFO --> RNN --> GATE --> EQ --> COMP
    COMP --> RB_CABLE --> CABLE_REN
    COMP -->|"When MIC HEAR active"| RB_ST --> ST_OUT
    CABLE_REN -->|"When Test Mic/Live ON"| TEST_OUT
```

---

## 5. Diagram 4 — Watch Party 4-Case Routing Matrix

In [`src/policy_config.rs`](./src/policy_config.rs) (`PolicyIsolationManager::sync_isolated_apps`) and [`src/mixer_engine.rs`](./src/mixer_engine.rs) (`WatchPartyEngine`), every live sound-producing app falls into exactly one of four deterministic states:

```mermaid
flowchart TD
    APP["Live Audio App\n(Non-system, non-recorder)"] --> CHECK{"Assigned to\nTop Deck?"}

    CHECK -->|"Yes (GAME / CHAT / MEDIA)"| WP_CHECK1{"Enabled on 1+\nWatch Party devices?"}
    CHECK -->|"No (Unassigned / HEAR = 0%)"| WP_CHECK2{"Enabled on 1+\nWatch Party devices?"}

    WP_CHECK1 -->|"No"| CASE1["Case 1: Top Deck ONLY\nMode A: ISimpleAudioVolume on allowed headset\nMode B: Dummy Sink -> IsolatedMixerHearEngine\nPhysical non-allowed endpoints muted"]
    WP_CHECK1 -->|"Yes"| CASE3["Case 3: Shared Top Deck + Watch Party\nTop Deck plays via Mode A or Mode B\nWatchPartyEngine captures via ProcessLoopbackCapture\nMode-A inverse gain comp applied (no double audio)"]

    WP_CHECK2 -->|"Yes"| CASE2["Case 2: Watch-Party-Only (Zero Primary Playback)\nIAudioPolicyConfigFactory routes PID directly\nto wp_targets[0] (no loopback needed on device 0)\nAdditional devices wp_targets[1..] use ProcessLoopbackCapture\nPrimary headset remains 100% SILENT"]
    WP_CHECK2 -->|"No"| CASE4["Case 4: Unassigned / Muted Dock\nMode A: ISimpleAudioVolume SetMute(TRUE) on all physical endpoints\nMode B: Routed to Silent Virtual Dummy Sink"]
```

---

## 6. Background Safety Guarantees

1. **System & Recorder Exclusion (`SYSTEM_NOISE_EXES`):** `lightmix-gg.exe`, `voicerecorder.exe`, `soundrec.exe`, `soundrecorder.exe`, `microsoft.windowssoundrecorder.exe`, `obs64.exe`, `obs32.exe`, `audacity.exe`, `snippingtool.exe`, and Windows system/driver services (`audiodg.exe`, `svchost.exe`, `dwm.exe`, etc.) are permanently excluded from isolation, muting, scaling, and mixer docks.
2. **Panic & Exit Restoration:** Both the `std::panic::set_hook` handler and the tray menu's **Restore Native Windows Audio & Exit** action call:
   - `restore_equalizer_apo()`
   - `restore_all_redirected_apps()`
   - `restore_all_muted_sessions(&devs)`
   - `unmute_all_physical_devices(&devs)`
3. **`CABLE In 16ch` Protection:** At daemon startup and on `Panic Reset Audio`, `clear_stale_cable_16ch_persisted_endpoints()` inspects `IAudioPolicyConfigFactory::GetPersistedDefaultAudioEndpoint` and clears any legacy persisted override pointing to `CABLE In 16ch`.
