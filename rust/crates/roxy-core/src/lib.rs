//! Core library for the Roxy Room Rust backend.
//!
//! Provides:
//! - Windows process tree discovery and root PID resolution (`process`)
//! - Lock-free-friendly audio format conversion, stereo downmix, and 48kHz resampling (`audio_dsp`)
//! - Real Windows WASAPI Process Loopback per-app audio exclusion (`audio_capture`)
//! - High-throughput local WebSocket server for 48kHz stereo f32 PCM (`ws_server`)
//! - Rotating diagnostic file logging to `%TEMP%\RoxyRoom_audio.log` (`logging`)

pub mod audio_capture;
pub mod audio_dsp;
pub mod logging;
pub mod pipeline;
pub mod process;
pub mod ws_server;

pub use audio_capture::{AudioAppInfo, AudioExclusionCapturer, AudioStatus};
pub use pipeline::{
    AbrController, AudioPcmPacket, BoundedDropQueue, CaptureTarget, EncodedVideoPacket,
    RawVideoFrame, StreamConfig, StreamStats, VideoCodec, VideoPixelFormat,
};
pub use process::{find_discord_root_pid, find_process_id, get_root_process_id};
pub use ws_server::AudioWsServer;
