//! Pure-Rust audio normalization pipeline:
//! Any WASAPI input format (PCM 8/16/24/32, IEEE float 32/64, mono/stereo/quad/surround)
//! -> guaranteed interleaved 48,000 Hz stereo `f32`.
//!
//! Pre-allocated scratch buffers eliminate per-packet heap allocations during streaming.

pub const TARGET_SAMPLE_RATE: u32 = 48_000;
pub const TARGET_CHANNELS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleFormat {
    Float32,
    Float64,
    Pcm8,
    Pcm16,
    Pcm24,
    Pcm32,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: usize,
    pub sample_format: SampleFormat,
}

/// Converts raw WASAPI bytes into normalized `f32` samples in `out`.
pub fn convert_to_float32(src: &[u8], frames: usize, fmt: AudioFormat, out: &mut Vec<f32>) {
    let total_samples = frames.saturating_mul(fmt.channels);
    out.clear();
    out.reserve(total_samples);

    match fmt.sample_format {
        SampleFormat::Float32 => {
            let needed = total_samples * 4;
            if src.len() >= needed {
                for chunk in src[..needed].chunks_exact(4) {
                    out.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
                }
            }
        }
        SampleFormat::Float64 => {
            let needed = total_samples * 8;
            if src.len() >= needed {
                for chunk in src[..needed].chunks_exact(8) {
                    let v = f64::from_le_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3],
                        chunk[4], chunk[5], chunk[6], chunk[7],
                    ]);
                    out.push(v as f32);
                }
            }
        }
        SampleFormat::Pcm16 => {
            const RECIP_16: f32 = 1.0 / 32_768.0;
            let needed = total_samples * 2;
            if src.len() >= needed {
                for chunk in src[..needed].chunks_exact(2) {
                    let v = i16::from_le_bytes([chunk[0], chunk[1]]) as f32;
                    out.push(v * RECIP_16);
                }
            }
        }
        SampleFormat::Pcm24 => {
            const RECIP_24: f32 = 1.0 / 8_388_608.0;
            let needed = total_samples * 3;
            if src.len() >= needed {
                for chunk in src[..needed].chunks_exact(3) {
                    let val = (chunk[0] as i32)
                        | ((chunk[1] as i32) << 8)
                        | (((chunk[2] as i8) as i32) << 16);
                    out.push(val as f32 * RECIP_24);
                }
            }
        }
        SampleFormat::Pcm32 => {
            const RECIP_32: f32 = 1.0 / 2_147_483_648.0;
            let needed = total_samples * 4;
            if src.len() >= needed {
                for chunk in src[..needed].chunks_exact(4) {
                    let v = i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as f32;
                    out.push(v * RECIP_32);
                }
            }
        }
        SampleFormat::Pcm8 => {
            const RECIP_8: f32 = 1.0 / 128.0;
            if src.len() >= total_samples {
                for &b in &src[..total_samples] {
                    out.push((b as f32 - 128.0) * RECIP_8);
                }
            }
        }
        SampleFormat::Unknown => {
            out.resize(total_samples, 0.0);
        }
    }
}

/// Downmixes interleaved float samples with `ch` channels into interleaved stereo.
pub fn downmix_to_stereo(input: &[f32], frames: usize, ch: usize, out: &mut Vec<f32>) {
    out.clear();
    out.reserve(frames.saturating_mul(2));
    if ch == 0 || frames == 0 || input.len() < frames * ch {
        return;
    }

    const K: f32 = 0.707_106_78;
    let gain = if ch == 4 {
        1.0 / (1.0 + K)
    } else if (5..8).contains(&ch) {
        1.0 / (1.0 + 2.0 * K)
    } else if ch >= 8 {
        1.0 / (1.0 + 3.0 * K)
    } else {
        1.0
    };

    for f in 0..frames {
        let s = &input[f * ch..(f + 1) * ch];
        let (l, r) = match ch {
            1 => (s[0], s[0]),
            2 => (s[0], s[1]),
            4 => ((s[0] + s[2] * K) * gain, (s[1] + s[3] * K) * gain),
            _ => {
                let mut l = s[0];
                let mut r = s[1];
                let c = s[2] * K;
                l += c;
                r += c;
                if ch >= 6 {
                    l += s[4] * K;
                    r += s[5] * K;
                }
                if ch >= 8 {
                    l += s[6] * K;
                    r += s[7] * K;
                }
                (l * gain, r * gain)
            }
        };
        out.push(l);
        out.push(r);
    }
}

/// Stateful linear resampler converting any channel layout / sample rate to 48kHz stereo.
pub struct StereoResampler48k {
    src_channels: usize,
    step: f64,
    pos: f64,
    prev_l: f32,
    prev_r: f32,
    stereo_tmp: Vec<f32>,
}

impl StereoResampler48k {
    pub fn new(src_rate: u32, src_channels: usize) -> Self {
        let ch = src_channels.max(1);
        let step = if src_rate > 0 && src_rate != TARGET_SAMPLE_RATE {
            src_rate as f64 / TARGET_SAMPLE_RATE as f64
        } else {
            1.0
        };
        Self {
            src_channels: ch,
            step,
            pos: 0.0,
            prev_l: 0.0,
            prev_r: 0.0,
            stereo_tmp: Vec::with_capacity(4096),
        }
    }

    pub fn process(&mut self, input: &[f32], frames: usize, out: &mut Vec<f32>) {
        if input.is_empty() || frames == 0 {
            return;
        }
        downmix_to_stereo(input, frames, self.src_channels, &mut self.stereo_tmp);
        if self.stereo_tmp.is_empty() {
            return;
        }

        if (self.step - 1.0).abs() < f64::EPSILON {
            out.extend_from_slice(&self.stereo_tmp);
            return;
        }

        let n = frames as f64;
        let mut p = self.pos;
        let est = ((n - p) / self.step).ceil().max(0.0) as usize + 2;
        out.reserve(est * 2);

        let sample = |k: usize, c: usize, prev_l: f32, prev_r: f32, buf: &[f32]| -> f32 {
            if k == 0 {
                if c == 0 { prev_l } else { prev_r }
            } else {
                buf[(k - 1) * 2 + c]
            }
        };

        while p < n {
            let k = p as usize;
            let k_next = (k + 1).min(frames);
            let fr = (p - k as f64) as f32;
            let l0 = sample(k, 0, self.prev_l, self.prev_r, &self.stereo_tmp);
            let l1 = sample(k_next, 0, self.prev_l, self.prev_r, &self.stereo_tmp);
            let r0 = sample(k, 1, self.prev_l, self.prev_r, &self.stereo_tmp);
            let r1 = sample(k_next, 1, self.prev_l, self.prev_r, &self.stereo_tmp);
            out.push(l0 * (1.0 - fr) + l1 * fr);
            out.push(r0 * (1.0 - fr) + r1 * fr);
            p += self.step;
        }

        self.pos = p - n;
        self.prev_l = self.stereo_tmp[(frames - 1) * 2];
        self.prev_r = self.stereo_tmp[(frames - 1) * 2 + 1];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmix_mono_to_stereo() {
        let mut out = Vec::new();
        downmix_to_stereo(&[0.5, -0.25], 2, 1, &mut out);
        assert_eq!(out, vec![0.5, 0.5, -0.25, -0.25]);
    }

    #[test]
    fn convert_pcm16_to_float32() {
        let bytes = [0u8, 0, 0, 64, 0, 192]; // 0, 16384, -16384
        let fmt = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
            sample_format: SampleFormat::Pcm16,
        };
        let mut out = Vec::new();
        convert_to_float32(&bytes, 3, fmt, &mut out);
        assert!((out[0] - 0.0).abs() < 1e-5);
        assert!((out[1] - 0.5).abs() < 1e-5);
        assert!((out[2] + 0.5).abs() < 1e-5);
    }

    #[test]
    fn resampler_passthrough_48k_stereo() {
        let mut r = StereoResampler48k::new(48_000, 2);
        let input = vec![0.1, 0.2, 0.3, 0.4];
        let mut out = Vec::new();
        r.process(&input, 2, &mut out);
        assert_eq!(out, input);
    }
}
