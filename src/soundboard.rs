use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use ringbuf::traits::{Consumer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use rubato::{FftFixedIn, Resampler};
use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// Lazy on-demand soundboard engine.
/// Decodes audio files ONLY when triggered and immediately frees memory when finished.
pub struct SoundboardEngine {
    stop_signal: Arc<AtomicBool>,
    active_count: Arc<Mutex<usize>>,
    /// Lock-free producer to push soundboard audio into Streamer Mode's `CABLE Input` mix
    stream_prod: Arc<Mutex<Option<HeapProd<f32>>>>,
}

impl SoundboardEngine {
    pub fn new() -> Self {
        Self {
            stop_signal: Arc::new(AtomicBool::new(false)),
            active_count: Arc::new(Mutex::new(0)),
            stream_prod: Arc::new(Mutex::new(None)),
        }
    }

    pub fn attach_stream_producer(&self, prod: Option<HeapProd<f32>>) {
        if let Ok(mut guard) = self.stream_prod.lock() {
            *guard = prod;
        }
    }

    pub fn stop_all(&self) {
        self.stop_signal.store(true, Ordering::SeqCst);
    }

    pub fn active_clips(&self) -> usize {
        self.active_count.lock().map(|g| *g).unwrap_or(0)
    }

    /// Decodes `path` on-demand and plays it to local headphones (and `CABLE Input` if `stream_to_chat` is true).
    pub fn trigger(
        &self,
        path: String,
        slot_volume: f32,
        master_volume: f32,
        stream_to_chat: bool,
        local_device_name: Option<String>,
    ) {
        self.stop_signal.store(false, Ordering::SeqCst);
        let stop = Arc::clone(&self.stop_signal);
        let active = Arc::clone(&self.active_count);
        let stream_prod = Arc::clone(&self.stream_prod);
        let gain = (slot_volume * master_volume).clamp(0.0, 1.5);

        let _ = thread::Builder::new()
            .name("lightmix-soundboard-clip".to_string())
            .spawn(move || {
                if let Ok(mut c) = active.lock() {
                    *c += 1;
                }

                if let Ok((samples_48k_stereo, _sr)) = decode_to_48k_stereo(&path) {
                    play_decoded_clip(
                        &samples_48k_stereo,
                        gain,
                        stream_to_chat,
                        local_device_name.as_deref(),
                        &stop,
                        &stream_prod,
                    );
                }
                // `samples_48k_stereo` is dropped right here, freeing all decoded RAM immediately!

                if let Ok(mut c) = active.lock() {
                    *c = c.saturating_sub(1);
                }
            });
    }
}

fn decode_to_48k_stereo(path: &str) -> Result<(Vec<f32>, u32), String> {
    let file = File::open(path).map_err(|e| format!("Failed to open soundboard file: {e}"))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = std::path::Path::new(path)
        .extension()
        .and_then(|s| s.to_str())
    {
        hint.with_extension(ext);
    }

    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .map_err(|e| format!("Unsupported audio format: {e}"))?;

    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| "No default audio track".to_string())?;
    let track_id = track.id;
    let src_rate = track.codec_params.sample_rate.unwrap_or(48000);
    let channels = track
        .codec_params
        .channels
        .map(|c| c.count())
        .unwrap_or(2)
        .max(1);

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| format!("Decoder init failed: {e}"))?;

    let mut left_all = Vec::new();
    let mut right_all = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(_) => break,
        };
        if packet.track_id() != track_id {
            continue;
        }
        if let Ok(decoded) = decoder.decode(&packet) {
            let spec = *decoded.spec();
            let mut sbuf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
            sbuf.copy_interleaved_ref(decoded);
            let samples = sbuf.samples();
            for frame in samples.chunks_exact(channels) {
                let l = frame[0];
                let r = if channels > 1 { frame[1] } else { l };
                left_all.push(l);
                right_all.push(r);
            }
        }
    }

    if left_all.is_empty() {
        return Err("Decoded audio was empty".to_string());
    }

    // Resample to 48000 Hz using rubato if needed
    let (out_l, out_r) = if src_rate != 48000 {
        resample_stereo(&left_all, &right_all, src_rate, 48000)
    } else {
        (left_all, right_all)
    };

    let mut interleaved = Vec::with_capacity(out_l.len() * 2);
    for i in 0..out_l.len() {
        interleaved.push(out_l[i]);
        interleaved.push(out_r[i]);
    }
    Ok((interleaved, 48000))
}

fn resample_stereo(
    left: &[f32],
    right: &[f32],
    from_rate: u32,
    to_rate: u32,
) -> (Vec<f32>, Vec<f32>) {
    let chunk_size = 1024;
    let Ok(mut resampler) = FftFixedIn::<f32>::new(
        from_rate as usize,
        to_rate as usize,
        chunk_size,
        2,
        2,
    ) else {
        return (left.to_vec(), right.to_vec());
    };

    let mut out_l = Vec::new();
    let mut out_r = Vec::new();
    let mut pos = 0;
    while pos < left.len() {
        let end = (pos + chunk_size).min(left.len());
        let mut l_chunk = left[pos..end].to_vec();
        let mut r_chunk = right[pos..end].to_vec();
        if l_chunk.len() < chunk_size {
            l_chunk.resize(chunk_size, 0.0);
            r_chunk.resize(chunk_size, 0.0);
        }
        if let Ok(res) = resampler.process(&[l_chunk, r_chunk], None) {
            out_l.extend_from_slice(&res[0]);
            out_r.extend_from_slice(&res[1]);
        }
        pos += chunk_size;
    }
    (out_l, out_r)
}

fn play_decoded_clip(
    samples_48k: &[f32],
    gain: f32,
    stream_to_chat: bool,
    local_device_name: Option<&str>,
    stop: &Arc<AtomicBool>,
    stream_prod: &Arc<Mutex<Option<HeapProd<f32>>>>,
) {
    let rb = HeapRb::<f32>::new(48000 * 2);
    let (mut local_prod, mut local_cons): (HeapProd<f32>, HeapCons<f32>) = rb.split();

    let host = cpal::default_host();
    let device = local_device_name
        .and_then(|name| {
            host.output_devices()
                .ok()?
                .find(|d| d.name().map(|n| n == name).unwrap_or(false))
        })
        .or_else(|| host.default_output_device());

    let done_playing = Arc::new(AtomicBool::new(false));
    let done_cb = Arc::clone(&done_playing);
    let stop_cb = Arc::clone(stop);

    let _stream = device.and_then(|dev| {
        let config = cpal::StreamConfig {
            channels: 2,
            sample_rate: cpal::SampleRate(48000),
            buffer_size: cpal::BufferSize::Default,
        };
        let s = dev
            .build_output_stream(
                &config,
                move |data: &mut [f32], _| {
                    if stop_cb.load(Ordering::Relaxed) {
                        data.fill(0.0);
                        done_cb.store(true, Ordering::Relaxed);
                        return;
                    }
                    let mut any = false;
                    for sample in data.iter_mut() {
                        if let Some(v) = local_cons.try_pop() {
                            *sample = v;
                            any = true;
                        } else {
                            *sample = 0.0;
                        }
                    }
                    if !any && done_cb.load(Ordering::Relaxed) {
                        // drained
                    }
                },
                |_| {},
                None,
            )
            .ok()?;
        let _ = s.play();
        Some(s)
    });

    // Feed local + stream ring buffers in small chunks
    let mut idx = 0;
    while idx < samples_48k.len() && !stop.load(Ordering::Relaxed) {
        let s = samples_48k[idx] * gain;
        // Wait briefly if local buffer is full
        let mut spins = 0;
        while local_prod.try_push(s).is_err() {
            if stop.load(Ordering::Relaxed) || spins > 100 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            spins += 1;
        }
        if stream_to_chat {
            if let Ok(mut guard) = stream_prod.try_lock() {
                if let Some(ref mut prod) = *guard {
                    let _ = prod.try_push(s);
                }
            }
        }
        idx += 1;
    }

    // Wait briefly for tail to finish
    if !stop.load(Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    done_playing.store(true, Ordering::SeqCst);
}
