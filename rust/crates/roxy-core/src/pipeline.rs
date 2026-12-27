//! Core types, traits, bounded low-latency queues, and adaptive bitrate logic
//! shared across `roxy-capture`, `roxy-codec`, `roxy-transport`, and `roxy-render`.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};

/// Pixel format used inside the native GPU/CPU pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoPixelFormat {
    Bgra8,
    Nv12,
}

/// Supported video codecs for real-time transmission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Vp8,
}

/// A capturable display monitor or application window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureTarget {
    Monitor {
        id: u64,
        name: String,
        width: u32,
        height: u32,
        primary: bool,
    },
    Window {
        hwnd: u64,
        title: String,
        exe_name: String,
    },
}

/// Stream encoding and capture configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_bitrate_bps: u32,
    pub min_bitrate_bps: u32,
    pub capture_cursor: bool,
    pub audio_enabled: bool,
    /// When > 0, excludes this process tree from system audio via WASAPI Process Loopback.
    pub exclude_pid: u32,
    pub prefer_hardware: bool,
    pub codec: VideoCodec,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            max_bitrate_bps: 8_000_000,
            min_bitrate_bps: 1_500_000,
            capture_cursor: true,
            audio_enabled: true,
            exclude_pid: 0,
            prefer_hardware: true,
            codec: VideoCodec::H264,
        }
    }
}

/// Encoded video access unit produced by `roxy-codec` and sent by `roxy-transport`.
#[derive(Debug, Clone)]
pub struct EncodedVideoPacket {
    pub data: Vec<u8>,
    pub timestamp_us: u64,
    pub keyframe: bool,
    pub width: u32,
    pub height: u32,
    pub codec: VideoCodec,
}

/// Decoded raw frame in host memory (used only as fallback when GPU interop is unavailable).
#[derive(Debug, Clone)]
pub struct RawVideoFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: VideoPixelFormat,
    pub timestamp_us: u64,
}

/// Guaranteed 48 kHz stereo interleaved `f32` PCM chunk from WASAPI.
#[derive(Debug, Clone)]
pub struct AudioPcmPacket {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
    pub timestamp_us: u64,
}

/// Real-time telemetry metrics exposed to the native UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreamStats {
    pub capture_fps: f32,
    pub encode_fps: f32,
    pub recv_fps: f32,
    pub bitrate_kbps: u32,
    pub rtt_ms: f32,
    pub packet_loss_pct: f32,
    pub dropped_frames: u64,
    pub queue_drops: u64,
    pub encoder_name: String,
    pub hardware_accelerated: bool,
    pub width: u32,
    pub height: u32,
    pub cpu_pct: f32,
    pub ram_mb: f32,
}

/// Bounded drop-oldest queue for real-time A/V frames.
///
/// Guarantees strict memory ceiling and ultra-low latency: when the consumer falls
/// behind, the *oldest* item is discarded and counted instead of growing latency.
pub struct BoundedDropQueue<T> {
    inner: Arc<(Mutex<QueueState<T>>, Condvar)>,
    capacity: usize,
}

struct QueueState<T> {
    items: VecDeque<T>,
    dropped: u64,
    closed: bool,
}

impl<T> Clone for BoundedDropQueue<T> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            capacity: self.capacity,
        }
    }
}

impl<T> BoundedDropQueue<T> {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            inner: Arc::new((
                Mutex::new(QueueState {
                    items: VecDeque::with_capacity(cap),
                    dropped: 0,
                    closed: false,
                }),
                Condvar::new(),
            )),
            capacity: cap,
        }
    }

    /// Pushes an item, evicting the oldest item if the queue is full.
    /// Returns `true` if an old item was dropped.
    pub fn push_drop_oldest(&self, item: T) -> bool {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return false;
        }
        let mut dropped = false;
        if st.items.len() >= self.capacity {
            st.items.pop_front();
            st.dropped += 1;
            dropped = true;
        }
        st.items.push_back(item);
        cv.notify_one();
        dropped
    }

    /// Non-blocking pop.
    pub fn try_pop(&self) -> Option<T> {
        let (lock, _) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.items.pop_front()
    }

    /// Blocking pop until an item arrives or the queue is closed.
    pub fn pop_wait(&self) -> Option<T> {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        while st.items.is_empty() && !st.closed {
            st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.items.pop_front()
    }

    pub fn dropped_count(&self) -> u64 {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap_or_else(|e| e.into_inner()).dropped
    }

    pub fn len(&self) -> usize {
        let (lock, _) = &*self.inner;
        lock.lock().unwrap_or_else(|e| e.into_inner()).items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn close(&self) {
        let (lock, cv) = &*self.inner;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
        cv.notify_all();
    }
}

/// Adaptive bitrate controller that avoids unnecessary quality drops on healthy links
/// while smoothly backing off during packet loss or high RTT.
#[derive(Debug, Clone)]
pub struct AbrController {
    target_bitrate_bps: u32,
    min_bitrate_bps: u32,
    max_bitrate_bps: u32,
    target_fps: u32,
}

impl AbrController {
    pub fn new(min_bitrate_bps: u32, max_bitrate_bps: u32, target_fps: u32) -> Self {
        let min_b = min_bitrate_bps.max(300_000);
        let max_b = max_bitrate_bps.max(min_b);
        Self {
            target_bitrate_bps: max_b,
            min_bitrate_bps: min_b,
            max_bitrate_bps: max_b,
            target_fps: target_fps.clamp(15, 60),
        }
    }

    pub fn current_bitrate_bps(&self) -> u32 {
        self.target_bitrate_bps
    }

    pub fn current_fps(&self) -> u32 {
        self.target_fps
    }

    /// Updates target bitrate and returns `Some(new_bitrate)` when it changed.
    pub fn update(&mut self, rtt_ms: f32, packet_loss_pct: f32) -> Option<u32> {
        let prev = self.target_bitrate_bps;
        let congested = packet_loss_pct > 3.5 || rtt_ms > 240.0;
        let healthy = packet_loss_pct < 0.8 && rtt_ms < 140.0;

        if congested {
            let next = ((self.target_bitrate_bps as f64) * 0.85) as u32;
            self.target_bitrate_bps = next.max(self.min_bitrate_bps);
        } else if healthy && self.target_bitrate_bps < self.max_bitrate_bps {
            let next = ((self.target_bitrate_bps as f64) * 1.12) as u32;
            self.target_bitrate_bps = next.min(self.max_bitrate_bps);
        }

        if self.target_bitrate_bps != prev {
            Some(self.target_bitrate_bps)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_queue_drops_oldest() {
        let q = BoundedDropQueue::new(2);
        assert!(!q.push_drop_oldest(1));
        assert!(!q.push_drop_oldest(2));
        assert!(q.push_drop_oldest(3)); // evicts 1
        assert_eq!(q.dropped_count(), 1);
        assert_eq!(q.try_pop(), Some(2));
        assert_eq!(q.try_pop(), Some(3));
        assert_eq!(q.try_pop(), None);
    }

    #[test]
    fn abr_backs_off_and_recovers() {
        let mut abr = AbrController::new(2_000_000, 8_000_000, 60);
        assert_eq!(abr.current_bitrate_bps(), 8_000_000);
        // Healthy link stays at max
        assert_eq!(abr.update(40.0, 0.1), None);
        // Congestion drops bitrate
        let lowered = abr.update(280.0, 5.0).expect("should lower bitrate");
        assert!(lowered < 8_000_000);
        // Recovery raises bitrate back
        let raised = abr.update(35.0, 0.0).expect("should recover bitrate");
        assert!(raised > lowered);
    }
}
