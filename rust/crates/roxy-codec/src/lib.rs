//! Native video/audio codec utilities (`roxy-codec`).
//!
//! Phase 4 foundation:
//! - Encoder backend trait + hardware-first selection metadata
//! - Fast BT.601 BGRA8 -> NV12 conversion writing into a reusable buffer (zero per-frame alloc)

use roxy_core::pipeline::{EncodedVideoPacket, RawVideoFrame, StreamConfig, VideoCodec};

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("Falha ao inicializar codificador: {0}")]
    Init(String),
    #[error("Falha ao codificar frame: {0}")]
    Encode(String),
    #[error("Codificador indisponível nesta plataforma")]
    Unsupported,
}

pub trait VideoEncoder: Send {
    fn name(&self) -> &str;
    fn is_hardware(&self) -> bool;
    fn set_bitrate(&mut self, bitrate_bps: u32) -> Result<(), CodecError>;
    fn encode(&mut self, frame: &RawVideoFrame) -> Result<Option<EncodedVideoPacket>, CodecError>;
}

/// Preferred codec descriptor selected for a given `StreamConfig`.
#[derive(Debug, Clone)]
pub struct EncoderSelection {
    pub codec: VideoCodec,
    pub prefer_hardware: bool,
    pub backend_hint: &'static str,
}

pub fn select_encoder(cfg: &StreamConfig) -> EncoderSelection {
    EncoderSelection {
        codec: cfg.codec,
        prefer_hardware: cfg.prefer_hardware,
        backend_hint: if cfg.prefer_hardware {
            "MediaFoundation H.264 HW (NVENC / AMF / QuickSync)"
        } else {
            "OpenH264 Software"
        },
    }
}

/// Converts BGRA8 (width × height) into packed NV12 (Y plane + interleaved UV plane)
/// reusing `dst` to avoid per-frame allocations.
pub fn bgra_to_nv12(src: &[u8], width: usize, height: usize, stride: usize, dst: &mut Vec<u8>) {
    let w = width & !1;
    let h = height & !1;
    if w == 0 || h == 0 {
        dst.clear();
        return;
    }

    let y_size = w * h;
    let total = y_size + y_size / 2;
    dst.resize(total, 0);

    let (y_plane, uv_plane) = dst.split_at_mut(y_size);

    for y in 0..h {
        let row = &src[y * stride..y * stride + w * 4];
        let y_row = &mut y_plane[y * w..(y + 1) * w];
        for x in 0..w {
            let b = row[x * 4] as i32;
            let g = row[x * 4 + 1] as i32;
            let r = row[x * 4 + 2] as i32;
            let yv = ((66 * r + 129 * g + 25 * b + 128) >> 8) + 16;
            y_row[x] = yv.clamp(0, 255) as u8;
        }
    }

    for y in (0..h).step_by(2) {
        let row = &src[y * stride..y * stride + w * 4];
        let uv_row = &mut uv_plane[(y / 2) * w..(y / 2 + 1) * w];
        for x in (0..w).step_by(2) {
            let b = row[x * 4] as i32;
            let g = row[x * 4 + 1] as i32;
            let r = row[x * 4 + 2] as i32;
            let u = ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
            let v = ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
            uv_row[x] = u.clamp(0, 255) as u8;
            uv_row[x + 1] = v.clamp(0, 255) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_to_nv12_sizes_correctly() {
        let w = 4;
        let h = 4;
        let src = vec![128u8; w * h * 4];
        let mut dst = Vec::new();
        bgra_to_nv12(&src, w, h, w * 4, &mut dst);
        assert_eq!(dst.len(), w * h * 3 / 2);
    }
}
