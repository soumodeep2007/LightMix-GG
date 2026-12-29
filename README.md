# LightMix-GG

[![Release](https://img.shields.io/badge/release-v1.0.0-ff6a00?style=flat-square)](https://github.com/soumodeep2007/LightMix-GG/releases/tag/v1.0.0)
[![Rust](https://img.shields.io/badge/built%20with-Pure%20Rust-000000?style=flat-square&logo=rust)](https://www.rust-lang.org/)
[![Platform](https://img.shields.io/badge/platform-Windows%2010%20%2F%2011-0078d4?style=flat-square)](https://www.microsoft.com/windows)
[![License: MIT](https://img.shields.io/badge/license-MIT-22c55e?style=flat-square)](./LICENSE)

**A ~4.2 MB, pure-Rust Windows 10/11 desktop audio mixer, multi-headphone Watch Party router, broadcast microphone DSP processor, and 20-slot soundboard — engineered in one portable `.exe` with zero bloatware and zero hijacking of your Windows default mic or speakers.**

---

## Origin Story: From Imagination to Reality

LightMix-GG was designed and built from scratch in Rust without copying any existing mixer architecture.

It was born out of real frustration with 300–500 MB Electron/CEF audio suites like **SteelSeries GG / Sonar** — not just their background RAM and GPU footprint, but a much worse reliability flaw: hijacking Windows Default Input/Output devices onto virtual endpoints so that closing the app, crashing, or unplugging a headset leaves your microphone and speakers silently "bricked" until you dig through `mmsys.cpl`.

I wanted an audio command center that I imagined from first principles:
- **Zero-Brick Safety:** Never touch Windows Default Input or Default Output — killing LightMix-GG in Task Manager leaves Windows audio 100% intact.
- **Ultra-Light Footprint:** Drop the GPU window completely when minimized to the system tray (`~4.2 MB` RAM, `0%` GPU).
- **Watch Party Built In:** Stream games, movies, or specific apps to a friend's earbuds/speakers simultaneously with independent volume and EQ — **requiring 0 virtual drivers**.
- **Broadcast Mic + Streamer Mix:** AI fan-noise suppression (`nnnoiseless` RNNoise), warm broadcast EQ, and 2:1 vocal compression mixed cleanly with music and soundboard clips into a single virtual mic feed for Discord, Valorant, or OBS.

---

## Measured Performance Comparison: LightMix-GG vs. SteelSeries GG / Sonar

| Metric / State | **LightMix-GG v1.0.0** | **SteelSeries GG / Sonar** |
| :--- | :--- | :--- |
| **Closed to System Tray** | **~6.2 MB RAM \| ~0.1–0.5% CPU \| 0% GPU** *(Win32 tray daemon drops the `eframe` GPU UI process)* | ~300–500+ MB RAM \| background WebView/CEF helpers |
| **Active Audio Engine (UI Closed + Streamer Mode + Watch Party)** | **~45–65 MB RAM \| ~0.7% peak CPU** | ~350–600 MB RAM \| higher background overhead |
| **UI Open (60 FPS `egui`/`glow` Window)** | **~20–25 MB RAM \| ~0.5–1.9% CPU \| ~1.5% GPU** | ~400–700+ MB RAM \| heavy Chromium GPU layers |
| **Account / Telemetry** | **Zero login, zero telemetry, 100% offline** | Account sign-in & background telemetry services |
| **Windows Default Mic/Speaker Safety** | **Task-Manager-kill proof** *(never calls `SetDefaultEndpoint`)* | Hijacks Windows defaults onto Sonar virtual devices |
| **Distribution** | **Single portable `.exe` (`~9 MB`)** | Large multi-service installer + virtual driver pack |

---

## High-Level System Architecture

```mermaid
flowchart LR
    subgraph Sources["Audio Sources & Physical Mic"]
        APPS["Running Windows Apps\n(Games, Discord, Browsers, Music)"]
        MIC["Physical Microphone\n(Shared-Mode WASAPI Capture)"]
        SB["20-Slot Soundboard\n(Lazy Symphonia Decode)"]
    end

    subgraph Engine["LightMix-GG Smart Hybrid Engine"]
        HYBRID["Smart Hybrid Router\nMode A: ISimpleAudioVolume\nMode B: Virtual Dummy Sink + Process Loopback"]
        MICDSP["Broadcast 40ms Mic Pipeline\n80 Hz HPF -> Boost -> RNNoise\n-> Warm EQ -> 2:1 Compressor -> SPSC Ring"]
    end

    subgraph Outputs["Independent Audio Outputs"]
        TOP["Top Deck (Your Headphones)\n5 Channels + Per-App % + ChatMix"]
        STREAM["Streamer Mode (CABLE Input -> CABLE Output)\nClean Feed for Discord / Valorant / OBS"]
        WP["Watch Party Device Deck\nMulti-Headphone Output + Opt-Out Routing"]
    end

    APPS --> HYBRID
    HYBRID -->|"Top Deck HEAR"| TOP
    HYBRID -->|"LIVE Media (Mode A/B)"| STREAM
    HYBRID -->|"Mirrored or Per-App Audio"| WP
    MIC --> MICDSP
    MICDSP -->|"Dedicated 40ms / 15ms Ring"| STREAM
    MICDSP -->|"Optional MIC HEAR Sidetone"| TOP
    SB -->|"Local + LIVE Stream"| TOP
    SB -->|"LIVE Stream"| STREAM
```

> **Deep Dives:**
> - **[Full System Architecture & Diagrams (ARCHITECTURE.md)](./ARCHITECTURE.md)** — Reverse-engineered module map, low-RAM tray IPC design, 3-tier gain math, 40ms mic DSP chain, and 4-case Watch Party routing matrix.
> - **[Engineering Journey: Real Bugs & Fixes (ENGINEERING_LOG.md)](./ENGINEERING_LOG.md)** — Transparent post-mortem of 7 real Windows Core Audio bugs encountered and solved during development.

---

## Feature Breakdown

### 1. Top Deck 5-Channel Mixer, Per-App `%` Sliders & `CHATMIX`
- **5 Independent Columns:** `MASTER`, `GAME`, `CHAT`, `MEDIA`, and `MIC` — each with custom-painted vertical faders, live peak meters, independent `HEAR` / `LIVE` mute toggles, device selectors, and 10-band EQ presets (`Broadcast Warm`, `Flat (Raw Studio)`, `Valorant Pro`, `Music: Deep Bass`, `Clear Voice`, `Custom`).
- **Drag-and-Drop + Quick Route (`G` / `C` / `M` / `X`):** New audio-producing apps are auto-assigned to `MEDIA` unless already routed or parked in the **Unassigned / Muted Apps Dock** (`HEAR = 0%`).
- **Collapsible Per-App Volume Sliders:** Click the `%` badge on any app pill (or `Per-App Vol` on a channel, or `Expand All App Sliders` / `Reset App Vols (100%)` on `MASTER`) for inline `0%–100%` per-app scaling without restarting any audio stream.
- **`CHATMIX` Crossfader:** Smoothly balances `GAME` vs. `CHAT` (`-100%` Game priority to `+100%` Chat priority).

### 2. Smart Hybrid Engine (Mode A & Mode B)
LightMix-GG automatically selects the best routing mode based on what virtual audio cables are installed — no manual configuration needed:
- **0 Drivers Required for Watch Party & Per-App Volume:** Works out of the box on stock Windows 10/11.
- **1 Free VB-CABLE (`CABLE Input` / `CABLE Output`):** Enables **Streamer Mode** (`Mic + LIVE Media + Soundboard -> CABLE Output`). When Streamer Mode is OFF, `CABLE Input` automatically powers **Mode B Full DSP Isolation**. When Streamer Mode is ON, LightMix-GG seamlessly runs **Mode A Smart Hybrid** so your stream never collides with per-app routing.
- **Optional 2nd 2-Channel Virtual Cable (e.g., VB-Audio Hi-Fi Cable):** Automatically unlocks **Full DSP Mode B** even while Streamer Mode is active, giving every Top Deck channel hardware-independent `ProcessLoopbackCapture` + 10-band EQ. *(Note: `CABLE In 16ch` is intentionally never used because forcing 16-channel endpoints breaks Chromium browsers and shares pipes with `CABLE Input`.)*

### 3. Broadcast 40ms Mic Pipeline
Designed specifically to eliminate robotic voice, stuttering, and fan noise:
- **80 Hz High-Pass Filter** cuts desk/laptop vibration rumble.
- **Pre-RNNoise `Mic Boost` (`0..+24 dB`)** lifts quiet speech *before* noise suppression so soft syllables aren't mistreated as background noise.
- **`nnnoiseless` RNNoise AI Denoiser** on a continuous 480-sample FIFO with 250 ms VAD speech hangover and a **1-frame phase-aligned dry blend** (`Clear Voice Strength: 50%–100%`).
- **Optional Smooth RMS Fan Gate** (`-80 dB` = Off/Bypassed by default, `5 ms` attack / `300 ms` hold / `200 ms` release).
- **10-Band Mic EQ (`Broadcast Warm`) + 2:1 Vocal Compressor + `tanh` Limiter.**
- **Zero-Stutter SPSC Ring Buffer:** Default **Broadcast (`40 ms`)** or **Low-Latency (`15 ms`)** cushion with `±0.1%` adaptive drift compensation (`±480`-sample deadband) and MMCSS `"Pro Audio"` thread priority.
- **`Test Mic/Live` Monitor:** One click lets you audition your exact final `CABLE Input` broadcast mix (Mic + LIVE Media + Soundboard) in your own headphones.

### 4. Watch Party Device Deck (Multi-Headphone Output)
- **Auto-Discovered Physical Devices:** Lists all connected headsets, earbuds, and speakers (`Hands-Free / HFP` profiles excluded to protect audio quality). Idle `OFF` devices open **0** audio streams.
- **Mirror Mode (`Per-App Routing: OFF`):** Clones all live audio to your friend's device with independent volume and 10-band EQ.
- **Opt-Out Per-App Routing (`Per-App Routing: ON`):** Check/uncheck individual apps per device and tune per-app `%` sliders independently (great for sending only a movie or browser to a friend while keeping your game private).
- **Echo Caution & Zero-Delay Priority:** Built-in `Echo & Routing Conflict Caution` modal warns before routing an app to the same physical headset on both decks, and `Zero-Delay Gaming Priority (<10ms)` keeps wired headphones snappy.

### 5. 20-Slot Lazy Soundboard & Built-In Safety
- **20 Configurable Slots:** Supports MP3, WAV, and OGG via `symphonia` + `rubato`, decoding on demand only when triggered and freeing PCM buffers immediately on completion.
- **Global Hotkeys:** `Ctrl+Alt+M` (Toggle Media-to-Chat), `Ctrl+Alt+S` (Stop All Soundboard), plus customizable `Ctrl` / `Alt` / `Shift` / `Ctrl+Shift` + `1–0` or `Numpad 1–0` triggers.
- **One-Click Safety:**
  - **`Panic Reset Audio`:** Flushes buffers, restores all redirected PIDs & session volumes, unmutes all physical devices, and re-syncs cleanly.
  - **`Copy Debug Info`:** Copies active modes, Windows defaults, `IAudioPolicyConfigFactory` status, mic ring-buffer diagnostics (`underruns`, `overruns`, `discontinuities`), and live WASAPI sessions.
  - **`? Guide & Cautions`:** Built-in troubleshooting FAQ right inside the app.

---

## Quick Start & 1-Minute Windows Setup

### Option A: Download Standalone Release (Recommended)
1. Download **`lightmix-gg.exe`** from the **[v1.0.0 GitHub Release](https://github.com/soumodeep2007/LightMix-GG/releases/tag/v1.0.0)**.
2. Verify the SHA-256 checksum (published on the Release page) in PowerShell:
   ```powershell
   Get-FileHash .\lightmix-gg.exe -Algorithm SHA256
   ```
3. Run `lightmix-gg.exe` — no installer required.

> **Note on Windows SmartScreen:** Because `lightmix-gg.exe` is an unsigned indie open-source binary (no paid EV code-signing certificate), Windows Defender SmartScreen may show *"Windows protected your PC"* on first launch. You can verify the SHA-256 hash against the release notes, click **More info -> Run anyway**, or build directly from source below.

### Option B: Build from Source
Requires the [Rust toolchain](https://rustup.rs/) (`cargo`) on Windows 10/11:
```powershell
git clone https://github.com/soumodeep2007/LightMix-GG.git
cd LightMix-GG
cargo build --release
```
The compiled binary is generated at `target/release/lightmix-gg.exe`.

### 1-Minute Windows Setup (For Streamer Mode & Best Quality)
1. **Install VB-CABLE (Optional — only needed for Streamer Mode):** Download and install [VB-Audio Virtual Cable](https://vb-audio.com/Cable/) (and reboot if prompted).
2. **Set 48000 Hz Shared Mode:** In `mmsys.cpl` (Windows Sound Control Panel), ensure your physical microphone and `CABLE Input` / `CABLE Output` are set to **48000 Hz** in Shared Mode for clean, drift-free timing.
3. **Keep Physical Devices as Windows Defaults:** Leave your real microphone as Windows **Default Input** and your real headphones as Windows **Default Output** — **never** set `CABLE Output` as your Windows Default Mic (LightMix-GG keeps you safe from the "bricked mic" trap).
4. **Select `CABLE Output` Inside Apps:** Inside **Discord**, **Valorant**, or **OBS**, pick **`CABLE Output (VB-Audio Virtual Cable)`** as your microphone input device when using Streamer Mode.
5. **Disable `CABLE In 16ch` (Recommended):** In `mmsys.cpl` -> Playback tab, disabling `CABLE In 16ch` prevents Windows or browsers from accidentally routing audio to a 16-channel virtual pipe. *(LightMix-GG already ignores `CABLE In 16ch` automatically.)*

---

## License

MIT License — see [LICENSE](./LICENSE).
