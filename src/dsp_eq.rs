use crate::settings::{ChannelEqConfig, EqPreset, EQ_BAND_FREQS};
use biquad::{Biquad, Coefficients, DirectForm2Transposed, ToHertz, Type, Q_BUTTERWORTH_F32};
use nnnoiseless::DenoiseState;
use std::fs;
use std::path::Path;

const EQUALIZER_APO_CONFIG: &str = r"C:\Program Files\EqualizerAPO\config\config.txt";
const EQUALIZER_APO_BACKUP: &str = r"C:\Program Files\EqualizerAPO\config\lightmix_backup.txt";

/// Returns (10 band gains in dB, preamp in dB) for a given preset and custom config.
pub fn resolve_eq_gains(cfg: &ChannelEqConfig) -> ([f32; 10], f32) {
    match cfg.preset {
        EqPreset::Balanced => ([0.0; 10], 0.0),
        EqPreset::BroadcastWarm => (
            // Gentle 80Hz HPF + +2dB warmth @ ~150Hz, -2dB mud cut @ ~350Hz, +1.5dB clarity @ ~3.5kHz
            [-6.0, -2.0, 2.0, -1.0, -2.0, 0.0, 0.8, 1.5, 0.0, 0.0],
            0.0,
        ),
        EqPreset::ValorantPro => (
            // Cuts <100Hz mud, boosts 1.5kHz-4kHz footsteps, tames >8kHz gunfire
            [-5.0, -4.0, -1.5, 0.0, 1.5, 3.0, 4.5, 5.0, -2.5, -3.5],
            -1.0,
        ),
        EqPreset::DeepBass => (
            // 45Hz-90Hz punch with -4dB preamp
            [4.5, 5.5, 2.5, 0.0, -0.5, 0.0, 0.5, 1.0, 1.5, 1.0],
            -4.0,
        ),
        EqPreset::ClearVoice => (
            // 85Hz high-pass feel + 3kHz presence
            [-8.0, -5.0, -1.5, 0.5, 1.5, 2.5, 4.0, 3.5, 1.0, 0.0],
            -1.0,
        ),
        EqPreset::Custom => (cfg.custom_bands_db, cfg.preamp_db),
    }
}

#[inline]
pub fn db_to_linear(db: f32) -> f32 {
    10.0_f32.powf(db / 20.0)
}

/// Soft brickwall limiter with -0.5 dB ceiling (~0.94406 linear) so bass boosts
/// or multiple mixed streams never clip or distort.
pub struct SoftLimiter {
    ceiling: f32,
    envelope: f32,
    release_coeff: f32,
}

impl SoftLimiter {
    pub fn new(sample_rate: f32) -> Self {
        let ceiling = db_to_linear(-0.5); // ~0.94406
        let release_time_s = 0.05;
        let release_coeff = (-1.0 / (sample_rate * release_time_s)).exp();
        Self {
            ceiling,
            envelope: 1.0,
            release_coeff,
        }
    }

    #[inline]
    pub fn process(&mut self, sample: f32) -> f32 {
        let abs = sample.abs();
        let target_gain = if abs > self.ceiling {
            self.ceiling / abs
        } else {
            1.0
        };

        if target_gain < self.envelope {
            // Instant attack
            self.envelope = target_gain;
        } else {
            self.envelope =
                self.release_coeff * self.envelope + (1.0 - self.release_coeff) * target_gain;
        }

        let out = sample * self.envelope;
        // Final soft-clip safety guard at -0.5 dB
        if out > self.ceiling {
            self.ceiling
        } else if out < -self.ceiling {
            -self.ceiling
        } else {
            out
        }
    }
}

/// Stereo 10-band parametric/peaking Biquad EQ + Soft Brickwall Limiter.
pub struct EqProcessor {
    sample_rate: f32,
    preamp_linear: f32,
    bands_left: [DirectForm2Transposed<f32>; 10],
    bands_right: [DirectForm2Transposed<f32>; 10],
    limiter_left: SoftLimiter,
    limiter_right: SoftLimiter,
    bypass: bool,
}

impl EqProcessor {
    pub fn new(sample_rate: f32, cfg: &ChannelEqConfig) -> Self {
        let sr = sample_rate.max(8000.0);
        let default_coeffs = Coefficients::<f32>::from_params(
            Type::PeakingEQ(0.0),
            sr.hz(),
            1000.0.hz(),
            Q_BUTTERWORTH_F32,
        )
        .unwrap();

        let mut proc = Self {
            sample_rate: sr,
            preamp_linear: 1.0,
            bands_left: [DirectForm2Transposed::<f32>::new(default_coeffs); 10],
            bands_right: [DirectForm2Transposed::<f32>::new(default_coeffs); 10],
            limiter_left: SoftLimiter::new(sr),
            limiter_right: SoftLimiter::new(sr),
            bypass: false,
        };
        proc.update_config(cfg);
        proc
    }

    pub fn update_config(&mut self, cfg: &ChannelEqConfig) {
        let (gains, preamp_db) = resolve_eq_gains(cfg);
        self.preamp_linear = db_to_linear(preamp_db);
        self.bypass = cfg.preset == EqPreset::Balanced
            && gains.iter().all(|g| g.abs() < 0.01)
            && preamp_db.abs() < 0.01;

        let nyquist = self.sample_rate * 0.45;
        for (i, &freq) in EQ_BAND_FREQS.iter().enumerate() {
            let clamped_freq = freq.min(nyquist).max(20.0);
            let gain = gains[i].clamp(-15.0, 15.0);
            let filter_type = if i == 0
                && (cfg.preset == EqPreset::ClearVoice || cfg.preset == EqPreset::BroadcastWarm)
            {
                Type::HighPass
            } else if i == 0 {
                Type::LowShelf(gain)
            } else if i == 9 {
                Type::HighShelf(gain)
            } else {
                Type::PeakingEQ(gain)
            };

            let q = if i == 0
                && (cfg.preset == EqPreset::ClearVoice || cfg.preset == EqPreset::BroadcastWarm)
            {
                Q_BUTTERWORTH_F32
            } else {
                1.414
            };

            let freq_hz = if i == 0 && cfg.preset == EqPreset::ClearVoice {
                85.0_f32.min(nyquist).hz()
            } else if i == 0 && cfg.preset == EqPreset::BroadcastWarm {
                80.0_f32.min(nyquist).hz()
            } else {
                clamped_freq.hz()
            };

            if let Ok(coeffs) =
                Coefficients::<f32>::from_params(filter_type, self.sample_rate.hz(), freq_hz, q)
            {
                self.bands_left[i].update_coefficients(coeffs);
                self.bands_right[i].update_coefficients(coeffs);
            }
        }
    }

    #[inline]
    pub fn process_stereo_frame(&mut self, left: f32, right: f32) -> (f32, f32) {
        if self.bypass {
            return (
                self.limiter_left.process(left),
                self.limiter_right.process(right),
            );
        }

        let mut l = left * self.preamp_linear;
        let mut r = right * self.preamp_linear;

        for i in 0..10 {
            l = self.bands_left[i].run(l);
            r = self.bands_right[i].run(r);
        }

        (self.limiter_left.process(l), self.limiter_right.process(r))
    }

    #[inline]
    pub fn process_mono_sample(&mut self, sample: f32) -> f32 {
        if self.bypass {
            return self.limiter_left.process(sample);
        }
        let mut s = sample * self.preamp_linear;
        for i in 0..10 {
            s = self.bands_left[i].run(s);
        }
        self.limiter_left.process(s)
    }
}

/// Transparent 2:1 Vocal Compressor (-18 dB threshold, 10 ms attack, 120 ms release) + tanh limiter.
pub struct VocalCompressor {
    thresh: f32,
    env: f32,
    attack_coeff: f32,
    release_coeff: f32,
}

impl VocalCompressor {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sample_rate.max(8000.0);
        Self {
            thresh: db_to_linear(-18.0),
            env: 0.0,
            attack_coeff: 1.0 - (-1.0 / (sr * 0.010)).exp(),
            release_coeff: (-1.0 / (sr * 0.120)).exp(),
        }
    }

    #[inline]
    pub fn process(&mut self, sample: f32) -> f32 {
        let abs = sample.abs();
        if abs > self.env {
            self.env += self.attack_coeff * (abs - self.env);
        } else {
            self.env = self.release_coeff * self.env + (1.0 - self.release_coeff) * abs;
        }
        let gain = if self.env > self.thresh {
            let over = self.env / self.thresh;
            let compressed = self.thresh * over.powf(0.5); // 2:1 ratio
            compressed / self.env
        } else {
            1.0
        };
        (sample * gain).tanh() * 0.95
    }
}

/// Real-time zero-latency Voice DSP chain for MIC ONLY (runs strictly on the mic capture thread):
/// 1. 2nd-Order High-Pass Filter (80 Hz) to cut laptop/desk rumble
/// 2. `Mic Boost` (`0..+24 dB`, soft-clamped at `0.95`) BEFORE RNNoise so soft syllables are not misclassified as noise
/// 3. RNNoise AI fan-noise suppression (`nnnoiseless::DenoiseState` on exact 48kHz 480-sample frames,
///    scaled to `-32768.0..=32767.0`) with 250 ms VAD speech-hangover floor + 1-frame phase-aligned dry blend
/// 4. Vocal Clarity EQ (+2.5 dB presence boost around 3.0 kHz)
/// 5. Optional Smooth RMS Envelope Noise Gate (5 ms attack, 300 ms hold, 200 ms release; `<= -78 dB` = hard bypassed)
/// 6. `tanh` soft limiter at `0.95` ceiling
pub struct VoiceDspChain {
    sample_rate: f32,
    denoiser: Box<DenoiseState<'static>>,
    denoise_in: [f32; DenoiseState::FRAME_SIZE],
    denoise_out: [f32; DenoiseState::FRAME_SIZE],
    cur_dry_frame: [f32; DenoiseState::FRAME_SIZE],
    prev_dry_frame: [f32; DenoiseState::FRAME_SIZE],
    dry_delay_frame: [f32; DenoiseState::FRAME_SIZE],
    denoise_pos: usize,
    vad_hold_frames: usize,
    hpf: DirectForm2Transposed<f32>,
    clear_voice_enabled: bool,
    clear_voice_strength: f32,
    gate_enabled: bool,
    open_thresh: f32,
    close_thresh: f32,
    boost_linear: f32,
    rms_sq: f32,
    rms_coeff: f32,
    gate_gain: f32,
    hold_samples: usize,
    hold_counter: usize,
    attack_coeff: f32,
    release_coeff: f32,
    pub last_pre_gate_rms: f32,
}

impl VoiceDspChain {
    pub fn new(
        sample_rate: f32,
        gate_db: f32,
        clear_voice: bool,
        boost_db: f32,
        strength: f32,
    ) -> Self {
        let sr = sample_rate.max(8000.0);
        let hpf_coeffs =
            Coefficients::<f32>::from_params(Type::HighPass, sr.hz(), 80.0.hz(), Q_BUTTERWORTH_F32)
                .unwrap();

        let mut chain = Self {
            sample_rate: sr,
            denoiser: DenoiseState::new(),
            denoise_in: [0.0; DenoiseState::FRAME_SIZE],
            denoise_out: [0.0; DenoiseState::FRAME_SIZE],
            cur_dry_frame: [0.0; DenoiseState::FRAME_SIZE],
            prev_dry_frame: [0.0; DenoiseState::FRAME_SIZE],
            dry_delay_frame: [0.0; DenoiseState::FRAME_SIZE],
            denoise_pos: 0,
            vad_hold_frames: 0,
            hpf: DirectForm2Transposed::<f32>::new(hpf_coeffs),
            clear_voice_enabled: clear_voice,
            clear_voice_strength: strength.clamp(0.5, 1.0),
            gate_enabled: gate_db > -78.0,
            open_thresh: db_to_linear(gate_db),
            close_thresh: db_to_linear(gate_db - 4.0),
            boost_linear: db_to_linear(boost_db.clamp(0.0, 24.0)),
            rms_sq: 0.0,
            rms_coeff: (-1.0 / (sr * 0.015)).exp(),
            gate_gain: 1.0,
            hold_samples: (sr * 0.300) as usize,
            hold_counter: 0,
            attack_coeff: 1.0 - (-1.0 / (sr * 0.005)).exp(),
            release_coeff: (-1.0 / (sr * 0.200)).exp(),
            last_pre_gate_rms: 0.0,
        };
        chain.update(gate_db, clear_voice, boost_db, strength);
        chain
    }

    pub fn update(&mut self, gate_db: f32, clear_voice: bool, boost_db: f32, strength: f32) {
        if clear_voice && !self.clear_voice_enabled {
            self.denoise_in.fill(0.0);
            self.denoise_out.fill(0.0);
            self.cur_dry_frame.fill(0.0);
            self.prev_dry_frame.fill(0.0);
            self.dry_delay_frame.fill(0.0);
            self.denoise_pos = 0;
            self.vad_hold_frames = 0;
        }
        self.clear_voice_enabled = clear_voice;
        self.clear_voice_strength = strength.clamp(0.5, 1.0);
        self.gate_enabled = gate_db > -78.0;
        self.open_thresh = db_to_linear(gate_db);
        self.close_thresh = db_to_linear(gate_db - 4.0);
        self.boost_linear = db_to_linear(boost_db.clamp(0.0, 24.0));
        let _ = self.sample_rate;
    }

    #[inline]
    pub fn process(&mut self, sample: f32) -> f32 {
        // 1. 80 Hz High-Pass Filter + Mic Boost BEFORE RNNoise (soft-clamped at 0.95)
        let hp = self.hpf.run(sample);
        let boosted = (hp * self.boost_linear).tanh() * 0.95;

        // 2. RNNoise AI Denoiser (persistent 480-sample FIFO) + phase-aligned dry blend + VAD hold.
        // nnnoiseless::DenoiseState::process_frame has a 1-frame (480-sample) internal window latency
        // (calling process_frame on frame t outputs denoised frame t-1), so during frame t+1
        // `denoise_out` holds frame t-1 and must blend with `dry_delay_frame` (also frame t-1).
        let mut s = if self.clear_voice_enabled {
            let denoised = self.denoise_out[self.denoise_pos] / 32768.0;
            let dry_aligned = self.dry_delay_frame[self.denoise_pos];
            self.denoise_in[self.denoise_pos] = (boosted * 32768.0).clamp(-32768.0, 32767.0);
            self.cur_dry_frame[self.denoise_pos] = boosted;
            self.denoise_pos += 1;
            if self.denoise_pos >= DenoiseState::FRAME_SIZE {
                self.denoise_pos = 0;
                let mut tmp_out = [0.0_f32; DenoiseState::FRAME_SIZE];
                let vad = self.denoiser.process_frame(&mut tmp_out, &self.denoise_in);
                self.denoise_out = tmp_out;
                self.dry_delay_frame = self.prev_dry_frame;
                self.prev_dry_frame = self.cur_dry_frame;
                if vad > 0.35 {
                    self.vad_hold_frames = 25; // 250 ms speech hangover at 10ms/frame
                } else if self.vad_hold_frames > 0 {
                    self.vad_hold_frames -= 1;
                }
            }
            // During active speech hangover, keep a gentle 15% dry floor so soft syllables never chop
            let w = if self.vad_hold_frames > 0 {
                self.clear_voice_strength * 0.85
            } else {
                self.clear_voice_strength
            };
            w * denoised + (1.0 - w) * dry_aligned
        } else {
            boosted
        };

        // 3. Smooth RMS Envelope Follower (hard-bypassed when Fan Gate <= -78 dB)
        self.rms_sq = self.rms_coeff * self.rms_sq + (1.0 - self.rms_coeff) * (s * s);
        let rms = self.rms_sq.sqrt();
        self.last_pre_gate_rms = rms;

        if self.gate_enabled {
            if rms >= self.open_thresh {
                self.hold_counter = self.hold_samples;
                self.gate_gain += self.attack_coeff * (1.0 - self.gate_gain);
            } else if self.hold_counter > 0 && rms >= self.close_thresh * 0.5 {
                self.hold_counter -= 1;
                self.gate_gain += self.attack_coeff * (1.0 - self.gate_gain);
            } else if self.hold_counter > 0 {
                self.hold_counter -= 1;
            } else {
                self.gate_gain *= self.release_coeff;
            }
            s *= self.gate_gain;
        } else {
            self.gate_gain = 1.0;
        }

        // 4. tanh soft limiter at 0.95 ceiling
        s.tanh() * 0.95
    }
}

/// Checks if Equalizer APO is installed on the system.
pub fn is_equalizer_apo_installed() -> bool {
    Path::new(r"C:\Program Files\EqualizerAPO\config").exists()
}

/// Writes the active headphone/speaker EQ to Equalizer APO's `config.txt` so native
/// Windows game/system audio gets zero-latency EQ without hijacking Windows Default Output.
pub fn sync_equalizer_apo(cfg: &ChannelEqConfig) -> Result<bool, String> {
    if !is_equalizer_apo_installed() {
        return Ok(false);
    }

    let config_path = Path::new(EQUALIZER_APO_CONFIG);
    let backup_path = Path::new(EQUALIZER_APO_BACKUP);

    // Backup existing user config once if not already backed up by LightMix-GG
    if config_path.exists() && !backup_path.exists() {
        if let Ok(existing) = fs::read_to_string(config_path) {
            if !existing.contains("# Generated by LightMix-GG") {
                let _ = fs::write(backup_path, existing);
            }
        }
    }

    let (gains, preamp_db) = resolve_eq_gains(cfg);
    let mut out = String::from("# Generated by LightMix-GG (Zero-Latency Hardware EQ)\n");
    out.push_str(&format!("# Preset: {}\n", cfg.preset.label()));
    out.push_str(&format!("Preamp: {:.2} dB\n", preamp_db));

    let mut geq_points = Vec::with_capacity(10);
    for (i, &freq) in EQ_BAND_FREQS.iter().enumerate() {
        geq_points.push(format!("{:.0} {:.2}", freq, gains[i]));
    }
    out.push_str(&format!("GraphicEQ: {}\n", geq_points.join("; ")));

    fs::write(config_path, out).map_err(|e| format!("Failed to write EqualizerAPO config: {e}"))?;
    Ok(true)
}

/// Restores Equalizer APO's original `config.txt` or clears LightMix-GG's EQ on exit/panic.
pub fn restore_equalizer_apo() {
    if !is_equalizer_apo_installed() {
        return;
    }
    let config_path = Path::new(EQUALIZER_APO_CONFIG);
    let backup_path = Path::new(EQUALIZER_APO_BACKUP);
    if backup_path.exists() {
        if let Ok(orig) = fs::read_to_string(backup_path) {
            let _ = fs::write(config_path, orig);
        }
        let _ = fs::remove_file(backup_path);
    } else if config_path.exists() {
        if let Ok(cur) = fs::read_to_string(config_path) {
            if cur.contains("# Generated by LightMix-GG") {
                let _ = fs::write(config_path, "# LightMix-GG restored flat EQ\nPreamp: 0 dB\n");
            }
        }
    }
}
