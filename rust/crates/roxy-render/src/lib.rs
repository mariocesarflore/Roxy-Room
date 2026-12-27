//! Native rendering viewport & aspect-ratio/zoom math (`roxy-render`).
//!
//! Shared between the native `egui`/`wgpu` UI and future direct D3D11 SwapChain presentation.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, Copy)]
pub struct ViewTransform {
    pub zoom: f32,
    pub pan_x: f32,
    pub pan_y: f32,
}

impl Default for ViewTransform {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            pan_x: 0.0,
            pan_y: 0.0,
        }
    }
}

impl ViewTransform {
    pub fn set_zoom(&mut self, zoom: f32) {
        self.zoom = zoom.clamp(1.0, 5.0);
        if self.zoom <= 1.0 {
            self.pan_x = 0.0;
            self.pan_y = 0.0;
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Computes a letterboxed / pillarboxed rect preserving the video frame's aspect ratio.
pub fn fit_rect(
    container_w: f32,
    container_h: f32,
    frame_w: u32,
    frame_h: u32,
) -> ViewportRect {
    if container_w <= 0.0 || container_h <= 0.0 || frame_w == 0 || frame_h == 0 {
        return ViewportRect {
            x: 0.0,
            y: 0.0,
            width: container_w.max(0.0),
            height: container_h.max(0.0),
        };
    }

    let container_aspect = container_w / container_h;
    let frame_aspect = frame_w as f32 / frame_h as f32;

    if frame_aspect > container_aspect {
        let w = container_w;
        let h = w / frame_aspect;
        ViewportRect {
            x: 0.0,
            y: (container_h - h) * 0.5,
            width: w,
            height: h,
        }
    } else {
        let h = container_h;
        let w = h * frame_aspect;
        ViewportRect {
            x: (container_w - w) * 0.5,
            y: 0.0,
            width: w,
            height: h,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letterbox_16_9_in_square() {
        let r = fit_rect(1000.0, 1000.0, 1920, 1080);
        assert!((r.width - 1000.0).abs() < 1e-2);
        assert!((r.height - 562.5).abs() < 1e-1);
        assert!((r.y - 218.75).abs() < 1e-1);
    }
}
