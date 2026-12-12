use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::logging;

/// Upload sample rate. Speech models work on 16 kHz internally, so sending
/// the microphone's native format only costs bytes: 48 kHz stereo is 6x
/// larger, and a 120 s take would sit just under OpenRouter's 25 MB
/// multipart cap.
pub const UPLOAD_RATE: u32 = 16_000;

pub struct Recorder {
    stream: cpal::Stream,
    buffer: Arc<Mutex<Vec<i16>>>,
    sample_rate: u32,
    channels: u16,
    started: Instant,
}

/// A finished capture: interleaved samples at the microphone's native rate
/// and channel count.
pub struct Take {
    pub samples: Vec<i16>,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration: Duration,
}

impl Take {
    /// Encode as the upload format: 16 kHz mono 16-bit PCM WAV.
    pub fn to_wav(&self) -> Vec<u8> {
        let mono = mix_down(&self.samples, self.channels);
        let samples = resample(&mono, self.sample_rate, UPLOAD_RATE);
        wav16(&samples, UPLOAD_RATE, 1)
    }
}

/// Seconds of audio in a WAV produced by `Take::to_wav`.
pub fn wav_seconds(wav: &[u8]) -> f32 {
    (wav.len().saturating_sub(44) / 2) as f32 / UPLOAD_RATE as f32
}

/// Parse a 16-bit PCM WAV (any rate or channel count) as a `Take`.
pub fn decode_wav(bytes: &[u8]) -> Result<Take, String> {
    let mut reader = hound::WavReader::new(std::io::Cursor::new(bytes))
        .map_err(|e| format!("not a WAV file: {e}"))?;
    let spec = reader.spec();
    if spec.sample_format != hound::SampleFormat::Int || spec.bits_per_sample != 16 {
        return Err("WAV must be 16-bit PCM".into());
    }
    let samples: Vec<i16> = reader
        .samples()
        .collect::<Result<_, _>>()
        .map_err(|e| format!("cannot read WAV samples: {e}"))?;
    let frames_per_sec = u64::from(spec.sample_rate) * u64::from(spec.channels);
    if frames_per_sec == 0 {
        return Err("WAV has no sample rate or channels".into());
    }
    let duration = Duration::from_secs_f64(samples.len() as f64 / frames_per_sec as f64);
    Ok(Take {
        samples,
        sample_rate: spec.sample_rate,
        channels: spec.channels,
        duration,
    })
}

/// Interleaved multi-channel audio -> mono, by averaging the channels.
fn mix_down(samples: &[i16], channels: u16) -> Vec<i16> {
    if channels <= 1 {
        return samples.to_vec();
    }
    samples
        .chunks_exact(usize::from(channels))
        .map(|frame| {
            (frame.iter().map(|&s| i32::from(s)).sum::<i32>() / i32::from(channels)) as i16
        })
        .collect()
}

/// Half-width of the resampling kernel, in output samples on each side of
/// the point being reconstructed.
const KERNEL_HALF_WIDTH: f64 = 16.0;
/// Fractional positions of the kernel that are tabulated.
const PHASES: usize = 1024;

/// Resample mono audio between any two rates with a windowed-sinc kernel
/// low-passed at 90% of the lower rate's Nyquist frequency, so decimation
/// cannot alias and interpolation cannot image. Every tabulated phase is
/// normalised to unit DC gain: a tone keeps its amplitude and the output
/// never exceeds the input's range.
fn resample(input: &[i16], in_rate: u32, out_rate: u32) -> Vec<i16> {
    if in_rate == out_rate {
        return input.to_vec();
    }
    if input.is_empty() {
        return Vec::new();
    }
    // Input samples per output sample.
    let step = f64::from(in_rate) / f64::from(out_rate);
    let half = (KERNEL_HALF_WIDTH * step.max(1.0)).ceil() as usize;
    let taps = 2 * half + 1;
    let kernel = kernel_table(step, half);
    let out_len = (input.len() as f64 / step).floor() as usize;
    let last = input.len() - 1;
    let mut out = Vec::with_capacity(out_len);
    for n in 0..out_len {
        let centre = n as f64 * step;
        let base = centre as usize;
        let phase = (((centre - base as f64) * PHASES as f64) as usize).min(PHASES - 1);
        let weights = &kernel[phase * taps..phase * taps + taps];
        let lo = base as isize - half as isize;
        let mut acc = 0f32;
        if lo >= 0 && lo + taps as isize <= input.len() as isize {
            for (s, w) in input[lo as usize..lo as usize + taps].iter().zip(weights) {
                acc += f32::from(*s) * w;
            }
        } else {
            // The window crosses an edge: replicate the first/last sample.
            for (j, w) in weights.iter().enumerate() {
                let idx = (lo + j as isize).clamp(0, last as isize) as usize;
                acc += f32::from(input[idx]) * w;
            }
        }
        out.push(acc.round().clamp(-32768.0, 32767.0) as i16);
    }
    out
}

/// `PHASES` rows of `2 * half + 1` normalised weights. Row q reconstructs
/// the point `base + q / PHASES` from the input samples around `base`.
fn kernel_table(step: f64, half: usize) -> Vec<f32> {
    use std::f64::consts::PI;

    // Cut-off in cycles per input sample.
    let cutoff = 0.45 / step.max(1.0);
    let span = 2.0 * half as f64;
    let mut table = Vec::with_capacity(PHASES * (2 * half + 1));
    for q in 0..PHASES {
        let offset = q as f64 / PHASES as f64;
        let row: Vec<f64> = (0..=2 * half)
            .map(|j| {
                let t = j as f64 - half as f64 - offset;
                let x = 2.0 * cutoff * t;
                let sinc = if x == 0.0 {
                    1.0
                } else {
                    (PI * x).sin() / (PI * x)
                };
                let phase = 2.0 * PI * (t + half as f64) / span;
                sinc * (0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos())
            })
            .collect();
        let gain: f64 = row.iter().sum();
        table.extend(row.into_iter().map(|w| (w / gain) as f32));
    }
    table
}

/// Minimal 16-bit PCM WAV: a 44-byte header followed by the samples.
fn wav16(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = samples.len() * 2;
    let mut out = vec![0u8; 44 + data_len];
    out[..4].copy_from_slice(b"RIFF");
    out[4..8].copy_from_slice(&(36 + data_len as u32).to_le_bytes());
    out[8..12].copy_from_slice(b"WAVE");
    out[12..16].copy_from_slice(b"fmt ");
    out[16..20].copy_from_slice(&16u32.to_le_bytes());
    out[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    out[22..24].copy_from_slice(&channels.to_le_bytes());
    out[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    out[28..32].copy_from_slice(&(sample_rate * u32::from(channels) * 2).to_le_bytes());
    out[32..34].copy_from_slice(&(u32::from(channels) * 2).to_le_bytes()[..2]);
    out[34..36].copy_from_slice(&16u16.to_le_bytes());
    out[36..40].copy_from_slice(b"data");
    out[40..44].copy_from_slice(&(data_len as u32).to_le_bytes());
    let (pairs, _) = out[44..].as_chunks_mut::<2>();
    for (bytes, s) in pairs.iter_mut().zip(samples) {
        *bytes = s.to_le_bytes();
    }
    out
}

/// Resolved once and cached: WASAPI device enumeration + config queries are
/// the slow part of a cold capture start (100 ms - 2 s after boot or long
/// idle). prewarm() forces resolution at app launch so the first hotkey
/// press does not pay the cold-enumeration cost.
static MIC: std::sync::LazyLock<Option<(cpal::Device, cpal::SupportedStreamConfig)>> =
    std::sync::LazyLock::new(|| resolve_mic().ok());

/// Pay the cold device-enumeration cost now (app launch) instead of at the
/// first dictation.
pub fn prewarm() {
    let t = Instant::now();
    match &*MIC {
        Some((_, cfg)) => logging::log(&format!(
            "mic prewarm ok ({} Hz, {} ch) in {} ms",
            cfg.sample_rate().0,
            cfg.channels(),
            t.elapsed().as_millis()
        )),
        None => logging::log("mic prewarm failed: no microphone found"),
    }
}

fn resolve_mic() -> Result<(cpal::Device, cpal::SupportedStreamConfig), String> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| "no microphone found".to_string())?;
    let cfg = device
        .default_input_config()
        .map_err(|e| format!("cannot query mic config: {e}"))?;
    Ok((device, cfg))
}

pub fn start() -> Result<Recorder, String> {
    let t = Instant::now();
    let (device, cfg) = match &*MIC {
        Some(m) => (m.0.clone(), m.1.clone()),
        None => return Err("no microphone found".to_string()),
    };
    let sample_rate = cfg.sample_rate().0;
    let channels = cfg.channels();
    let sample_format = cfg.sample_format();

    let buffer = Arc::new(Mutex::new(Vec::<i16>::new()));
    let buf = buffer.clone();
    let err_fn = |err: cpal::StreamError| logging::log(&format!("audio stream error: {err}"));

    let stream = match sample_format {
        cpal::SampleFormat::I16 => device.build_input_stream(
            &cfg.clone().into(),
            move |d: &[i16], _| {
                if let Ok(mut b) = buf.lock() {
                    b.extend_from_slice(d);
                }
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_input_stream(
            &cfg.clone().into(),
            move |d: &[u16], _| {
                if let Ok(mut b) = buf.lock() {
                    b.extend(d.iter().map(|s| (*s as i32 - 32768) as i16));
                }
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::F32 => device.build_input_stream(
            &cfg.clone().into(),
            move |d: &[f32], _| {
                if let Ok(mut b) = buf.lock() {
                    b.extend(d.iter().map(|s| (s * 32767.0) as i16));
                }
            },
            err_fn,
            None,
        ),
        other => return Err(format!("unsupported mic sample format: {other:?}")),
    }
    .map_err(|e| format!("failed to open mic stream: {e}"))?;

    stream
        .play()
        .map_err(|e| format!("failed to start mic: {e}"))?;
    logging::log(&format!(
        "mic start: stream+play took {} ms",
        t.elapsed().as_millis()
    ));

    Ok(Recorder {
        stream,
        buffer,
        sample_rate,
        channels,
        started: Instant::now(),
    })
}

impl Recorder {
    /// Stop capture and hand over what was recorded.
    pub fn stop(self) -> Result<Take, String> {
        drop(self.stream);
        let mut buffer = self
            .buffer
            .lock()
            .map_err(|e| format!("buffer poisoned: {e}"))?;
        let samples = std::mem::take(&mut *buffer);
        Ok(Take {
            samples,
            sample_rate: self.sample_rate,
            channels: self.channels,
            duration: self.started.elapsed(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, freq: f64, secs: f64, amp: f64) -> Vec<i16> {
        (0..(f64::from(rate) * secs) as usize)
            .map(|i| {
                (amp * (2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin())
                    .round() as i16
            })
            .collect()
    }

    /// (peak, frequency in Hz) measured away from the edges, where the
    /// filter runs on replicated samples.
    fn tone(x: &[i16]) -> (f64, f64) {
        let inner = &x[x.len() / 8..x.len() * 7 / 8];
        let peak = f64::from(inner.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0));
        let crossings = inner
            .windows(2)
            .filter(|w| (w[0] < 0) != (w[1] < 0))
            .count();
        (
            peak,
            crossings as f64 / 2.0 / (inner.len() as f64 / f64::from(UPLOAD_RATE)),
        )
    }

    #[test]
    fn decimation_keeps_a_tone_and_its_pitch() {
        for rate in [44_100u32, 48_000, 96_000] {
            let out = resample(&sine(rate, 1000.0, 0.5, 8000.0), rate, UPLOAD_RATE);
            assert_eq!(out.len(), 8_000, "{rate} Hz");
            let (peak, freq) = tone(&out);
            assert!((peak - 8000.0).abs() < 160.0, "{rate} Hz: peak {peak}");
            assert!((freq - 1000.0).abs() < 6.0, "{rate} Hz: frequency {freq}");
        }
    }

    #[test]
    fn decimation_rejects_tones_above_the_new_nyquist() {
        // 12 kHz sampled at 48 kHz would fold onto 4 kHz without the low-pass.
        let out = resample(&sine(48_000, 12_000.0, 0.5, 8000.0), 48_000, UPLOAD_RATE);
        let (peak, _) = tone(&out);
        assert!(peak < 160.0, "aliased peak {peak}");
    }

    #[test]
    fn interpolation_keeps_a_tone() {
        let out = resample(&sine(8000, 1000.0, 0.5, 8000.0), 8000, UPLOAD_RATE);
        assert_eq!(out.len(), 8_000);
        let (peak, freq) = tone(&out);
        assert!((peak - 8000.0).abs() < 160.0, "peak {peak}");
        assert!((freq - 1000.0).abs() < 6.0, "frequency {freq}");
    }

    #[test]
    fn matching_rates_pass_samples_through() {
        let input = sine(16_000, 440.0, 0.1, 100.0);
        assert_eq!(resample(&input, 16_000, 16_000), input);
    }

    #[test]
    fn channels_are_averaged_into_mono() {
        assert_eq!(mix_down(&[100, 200, -300, 300, 5, 5], 2), [150, 0, 5]);
        assert_eq!(mix_down(&[1, -2, 3], 1), [1, -2, 3]);
    }

    #[test]
    fn take_encodes_as_16k_mono_wav() {
        let take = Take {
            samples: sine(48_000, 1000.0, 0.25, 8000.0),
            sample_rate: 48_000,
            channels: 1,
            duration: Duration::from_millis(250),
        };
        let wav = take.to_wav();
        assert_eq!(wav.len(), 44 + 8_000);
        assert_eq!(wav_seconds(&wav), 0.25);
        let back = decode_wav(&wav).unwrap();
        assert_eq!((back.sample_rate, back.channels), (UPLOAD_RATE, 1));
        let (peak, freq) = tone(&back.samples);
        assert!((peak - 8000.0).abs() < 160.0 && (freq - 1000.0).abs() < 8.0);
    }

    #[test]
    fn a_stereo_take_is_mixed_down_and_downsampled() {
        let left = sine(48_000, 1000.0, 0.25, 6000.0);
        let samples: Vec<i16> = left.iter().flat_map(|&s| [s, s]).collect();
        let take = Take {
            samples,
            sample_rate: 48_000,
            channels: 2,
            duration: Duration::from_millis(250),
        };
        let wav = take.to_wav();
        assert_eq!(
            wav.len(),
            44 + 8_000,
            "6x smaller than the 48 kHz stereo capture"
        );
        let (peak, freq) = tone(&decode_wav(&wav).unwrap().samples);
        assert!((peak - 6000.0).abs() < 150.0 && (freq - 1000.0).abs() < 10.0);
    }
}
