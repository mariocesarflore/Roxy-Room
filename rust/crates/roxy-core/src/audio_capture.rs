//! Real Windows WASAPI Process Loopback audio isolation.
//!
//! Preserves 100% of the C++ `AudioExclusionCapturer` behavior:
//! - Enumerates active audio sessions (deduplicated by exe name, always listing Discord if running)
//! - Excludes an entire target process tree using `ActivateAudioInterfaceAsync` with
//!   `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` + `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`
//!   (Windows 10 2004 / build 19041+)
//! - Falls back gracefully to standard device loopback with `"fallback"` status when unavailable
//! - Converts any device format -> guaranteed 48 kHz stereo `f32`
//! - Uses MMCSS `"Audio"` priority and recovers automatically from device loss/change

use crate::audio_dsp::{AudioFormat, SampleFormat, StereoResampler48k, TARGET_SAMPLE_RATE};
use crate::logging::{audio_log, rotate_audio_log};
use crate::process::{find_process_id, get_process_exe_name, get_root_process_id};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioAppInfo {
    pub pid: u32,
    #[serde(rename = "name")]
    pub display_name: String,
    pub exe: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioStatus {
    /// Per-app process loopback exclusion is active.
    Exclude,
    /// Capturing all system audio (no exclusion requested).
    All,
    /// Process loopback was unavailable; fell back to full system loopback.
    Fallback,
    /// Capture failed after retries.
    Failed,
}

impl AudioStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AudioStatus::Exclude => "exclude",
            AudioStatus::All => "all",
            AudioStatus::Fallback => "fallback",
            AudioStatus::Failed => "failed",
        }
    }
}

/// Callback receiving guaranteed 48 kHz stereo interleaved `f32` PCM samples.
pub type AudioDataCallback = Arc<dyn Fn(&[f32], u32, u16) + Send + Sync + 'static>;
/// Callback receiving audio engine state transitions.
pub type AudioStatusCallback = Arc<dyn Fn(AudioStatus) + Send + Sync + 'static>;

pub struct AudioExclusionCapturer {
    is_capturing: Arc<AtomicBool>,
    capture_thread: Mutex<Option<JoinHandle<()>>>,
    status_callback: Mutex<Option<AudioStatusCallback>>,
    #[cfg(windows)]
    stop_event: windows::Win32::Foundation::HANDLE,
}

unsafe impl Send for AudioExclusionCapturer {}
unsafe impl Sync for AudioExclusionCapturer {}

impl Default for AudioExclusionCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioExclusionCapturer {
    pub fn new() -> Self {
        #[cfg(windows)]
        let stop_event = unsafe {
            windows::Win32::System::Threading::CreateEventW(None, true, false, None)
                .unwrap_or_default()
        };

        Self {
            is_capturing: Arc::new(AtomicBool::new(false)),
            capture_thread: Mutex::new(None),
            status_callback: Mutex::new(None),
            #[cfg(windows)]
            stop_event,
        }
    }

    pub fn set_status_callback(&self, cb: AudioStatusCallback) {
        if let Ok(mut guard) = self.status_callback.lock() {
            *guard = Some(cb);
        }
    }

    pub fn is_capturing(&self) -> bool {
        self.is_capturing.load(Ordering::Acquire)
    }

    /// Enumerates running audio apps suitable for per-app exclusion.
    pub fn enumerate_audio_apps() -> Vec<AudioAppInfo> {
        #[cfg(windows)]
        {
            win::enumerate_audio_apps()
        }
        #[cfg(not(windows))]
        {
            Vec::new()
        }
    }

    /// Starts audio capture.
    /// - If `exclude_pid > 0`, excludes that entire process tree via WASAPI Process Loopback.
    /// - If `exclude_pid == 0`, captures all system audio.
    pub fn start_capture(&self, exclude_pid: u32, on_audio: AudioDataCallback) -> bool {
        if self.is_capturing.swap(true, Ordering::AcqRel) {
            return true;
        }

        let mut handle_guard = self.capture_thread.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = handle_guard.take() {
            let _ = old.join();
        }

        #[cfg(windows)]
        unsafe {
            if !self.stop_event.is_invalid() {
                let _ = windows::Win32::System::Threading::ResetEvent(self.stop_event);
            }
        }

        let running = Arc::clone(&self.is_capturing);
        let status_cb = self
            .status_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        #[cfg(windows)]
        let stop_evt_raw = self.stop_event.0 as usize;

        let join = thread::Builder::new()
            .name("roxy-audio-capture".into())
            .spawn(move || {
                #[cfg(windows)]
                win::capture_thread_func(exclude_pid, running, stop_evt_raw, on_audio, status_cb);
                #[cfg(not(windows))]
                {
                    let _ = (exclude_pid, running, on_audio);
                    if let Some(cb) = status_cb {
                        cb(AudioStatus::Failed);
                    }
                }
            });

        match join {
            Ok(h) => {
                *handle_guard = Some(h);
                true
            }
            Err(e) => {
                self.is_capturing.store(false, Ordering::Release);
                audio_log(&format!("[Audio] Falha ao criar thread de captura: {}", e));
                false
            }
        }
    }

    pub fn stop_capture(&self) {
        self.is_capturing.store(false, Ordering::Release);

        #[cfg(windows)]
        unsafe {
            if !self.stop_event.is_invalid() {
                let _ = windows::Win32::System::Threading::SetEvent(self.stop_event);
            }
        }

        let handle = self
            .capture_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

impl Drop for AudioExclusionCapturer {
    fn drop(&mut self) {
        self.stop_capture();
        #[cfg(windows)]
        unsafe {
            if !self.stop_event.is_invalid() {
                let _ = windows::Win32::Foundation::CloseHandle(self.stop_event);
            }
        }
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use crate::audio_dsp::convert_to_float32;
    use std::ffi::c_void;
    use windows::core::{implement, w, IUnknown, Interface, PROPVARIANT};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::*;
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
        IAgileObject_Impl, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{
        AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW, SetEvent,
        WaitForMultipleObjects, WaitForSingleObject,
    };
    use windows::Win32::System::Variant::VT_BLOB;

    enum SessionResult {
        Stopped,
        Failed,
        DeviceLost,
    }

    struct CoTaskMemWaveFormat(*mut WAVEFORMATEX);
    impl Drop for CoTaskMemWaveFormat {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) };
            }
        }
    }

    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn report_status(cb: &Option<AudioStatusCallback>, status: AudioStatus) {
        audio_log(&format!("Status do audio: {}", status.as_str()));
        if let Some(f) = cb {
            f(status);
        }
    }

    fn parse_wave_format(wfx: &WAVEFORMATEX) -> AudioFormat {
        let mut is_float = wfx.wFormatTag == WAVE_FORMAT_IEEE_FLOAT as u16;
        if wfx.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 && wfx.cbSize >= 22 {
            unsafe {
                let ext = &*(wfx as *const WAVEFORMATEX as *const WAVEFORMATEXTENSIBLE);
                let sub = ext.SubFormat;
                if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                    is_float = true;
                } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
                    is_float = false;
                }
            }
        }

        let sample_format = if is_float {
            match wfx.wBitsPerSample {
                32 => SampleFormat::Float32,
                64 => SampleFormat::Float64,
                _ => SampleFormat::Unknown,
            }
        } else {
            match wfx.wBitsPerSample {
                8 => SampleFormat::Pcm8,
                16 => SampleFormat::Pcm16,
                24 => SampleFormat::Pcm24,
                32 => SampleFormat::Pcm32,
                _ => SampleFormat::Unknown,
            }
        };

        AudioFormat {
            sample_rate: wfx.nSamplesPerSec,
            channels: wfx.nChannels as usize,
            sample_format,
        }
    }

    const KSDATAFORMAT_SUBTYPE_PCM: windows::core::GUID =
        windows::core::GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);

    fn fmt_str(wfx: &WAVEFORMATEX) -> String {
        let rate = unsafe { std::ptr::addr_of!(wfx.nSamplesPerSec).read_unaligned() };
        let ch = unsafe { std::ptr::addr_of!(wfx.nChannels).read_unaligned() };
        let bits = unsafe { std::ptr::addr_of!(wfx.wBitsPerSample).read_unaligned() };
        let tag = unsafe { std::ptr::addr_of!(wfx.wFormatTag).read_unaligned() };
        format!("{}Hz {}ch {}bit tag=0x{:x}", rate, ch, bits, tag)
    }

    pub fn enumerate_audio_apps() -> Vec<AudioAppInfo> {
        let mut result = Vec::new();
        let mut seen_exes: Vec<String> = Vec::new();

        unsafe {
            let hr_com = CoInitializeEx(None, COINIT_MULTITHREADED);
            let need_uninit = hr_com.is_ok();

            let mut populate = || -> windows::core::Result<()> {
                let enumerator: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole)?;
                let session_mgr: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
                let session_enum = session_mgr.GetSessionEnumerator()?;
                let count = session_enum.GetCount()?;

                for i in 0..count {
                    let Ok(ctrl) = session_enum.GetSession(i) else {
                        continue;
                    };
                    let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                        continue;
                    };
                    if ctrl2.IsSystemSoundsSession().is_ok() {
                        continue;
                    }
                    let Ok(pid) = ctrl2.GetProcessId() else {
                        continue;
                    };
                    if pid == 0 {
                        continue;
                    }
                    let Some(exe) = get_process_exe_name(pid) else {
                        continue;
                    };
                    let lower = exe.to_ascii_lowercase();
                    if seen_exes.contains(&lower) {
                        continue;
                    }
                    seen_exes.push(lower);

                    let root_pid = get_root_process_id(pid);
                    let display_name = ctrl
                        .GetDisplayName()
                        .ok()
                        .and_then(|pwstr| {
                            let s = pwstr.to_string().ok()?;
                            CoTaskMemFree(Some(pwstr.0 as *const c_void));
                            let trimmed = s.trim().to_string();
                            if trimmed.is_empty() { None } else { Some(trimmed) }
                        })
                        .unwrap_or_else(|| {
                            exe.rsplit_once('.')
                                .map(|(base, _)| base.to_string())
                                .unwrap_or_else(|| exe.clone())
                        });

                    result.push(AudioAppInfo {
                        pid: root_pid,
                        display_name,
                        exe,
                    });
                }
                Ok(())
            };

            let _ = populate();

            // Always list Discord if running so the user can exclude it even before speaking
            let mut discord_pid = find_process_id("Discord.exe");
            if discord_pid == 0 {
                discord_pid = find_process_id("DiscordCanary.exe");
            }
            if discord_pid == 0 {
                discord_pid = find_process_id("DiscordPTB.exe");
            }
            if discord_pid > 0 {
                let already_seen = seen_exes.iter().any(|s| s.contains("discord"));
                if !already_seen {
                    result.insert(
                        0,
                        AudioAppInfo {
                            pid: get_root_process_id(discord_pid),
                            display_name: "Discord (Voz e Áudio)".to_string(),
                            exe: "Discord.exe".to_string(),
                        },
                    );
                }
            }

            if need_uninit {
                CoUninitialize();
            }
        }

        result
    }

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct ActivationHandler {
        event: HANDLE,
        client: Arc<Mutex<Option<IAudioClient>>>,
    }

    impl IAgileObject_Impl for ActivationHandler_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
        fn ActivateCompleted(
            &self,
            operation: Option<&IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            if let Some(op) = operation {
                unsafe {
                    let mut hr_activate = windows::core::HRESULT(0);
                    let mut unk: Option<IUnknown> = None;
                    if op.GetActivateResult(&mut hr_activate, &mut unk).is_ok()
                        && hr_activate.is_ok()
                    {
                        if let Some(u) = unk {
                            if let Ok(ac) = u.cast::<IAudioClient>() {
                                if let Ok(mut guard) = self.client.lock() {
                                    *guard = Some(ac);
                                }
                            }
                        }
                    } else {
                        audio_log(&format!(
                            "Process Loopback GetActivateResult falhou: hrActivate=0x{:08X}",
                            hr_activate.0
                        ));
                    }
                }
            }
            unsafe {
                let _ = SetEvent(self.event);
            }
            Ok(())
        }
    }

    /// Activates a WASAPI Process Loopback client that EXCLUDES `root_pid` and all its children.
    fn activate_process_loopback_exclude(root_pid: u32) -> Option<IAudioClient> {
        unsafe {
            let event = CreateEventW(None, false, false, None).ok()?;
            let _event_guard = HandleGuard(event);

            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: root_pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };

            // IMPORTANTE: ManuallyDrop impede que `Drop for PROPVARIANT` chame
            // `PropVariantClear` -> `CoTaskMemFree(&mut params)` (que estava na stack!),
            // o que causava STATUS_HEAP_CORRUPTION (0xc0000374) em ntdll.dll.
            let mut prop = std::mem::ManuallyDrop::new(PROPVARIANT::default());
            let raw_prop = &mut *prop as *mut PROPVARIANT as *mut u8;
            std::ptr::write_bytes(raw_prop, 0, std::mem::size_of::<PROPVARIANT>());
            // Offset 0: VARTYPE vt (u16) = VT_BLOB
            *(raw_prop as *mut u16) = VT_BLOB.0;
            // x64 layout: Offset 8 = BLOB.cbSize (u32), Offset 16 = BLOB.pBlobData (*mut u8)
            *(raw_prop.add(8) as *mut u32) =
                std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
            *(raw_prop.add(16) as *mut *mut u8) = &mut params as *mut _ as *mut u8;

            let client_slot: Arc<Mutex<Option<IAudioClient>>> = Arc::new(Mutex::new(None));
            let handler_impl = ActivationHandler {
                event,
                client: Arc::clone(&client_slot),
            };
            let handler: IActivateAudioInterfaceCompletionHandler = handler_impl.into();

            let async_op = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*prop),
                &handler,
            );
            let _op = match async_op {
                Ok(op) => op,
                Err(e) => {
                    audio_log(&format!(
                        "ActivateAudioInterfaceAsync falhou: {} (requer Windows 10 2004 / build 19041+)",
                        e
                    ));
                    return None;
                }
            };

            let waited = WaitForSingleObject(event, 5000);
            if waited != WAIT_OBJECT_0 {
                audio_log("Timeout aguardando ativacao do Process Loopback");
                return None;
            }

            // Garante que a operação assíncrona termine antes de `params` sair de escopo
            drop(_op);
            drop(handler);

            if let Ok(mut guard) = client_slot.lock() {
                return guard.take();
            }
            None
        }
    }

    fn run_session(
        exclude_pid: u32,
        running: &AtomicBool,
        stop_event: HANDLE,
        on_audio: &AudioDataCallback,
        status_cb: &Option<AudioStatusCallback>,
    ) -> SessionResult {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(e) => e,
                    Err(e) => {
                        audio_log(&format!("CoCreateInstance(MMDeviceEnumerator) falhou: {}", e));
                        return SessionResult::Failed;
                    }
                };

            let device = match enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                Ok(d) => d,
                Err(e) => {
                    audio_log(&format!("Sem dispositivo de saida padrao: {}", e));
                    return SessionResult::Failed;
                }
            };

            let probe: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(e) => {
                    audio_log(&format!("Activate(probe IAudioClient) falhou: {}", e));
                    return SessionResult::Failed;
                }
            };

            let mix_raw = match probe.GetMixFormat() {
                Ok(f) => f,
                Err(e) => {
                    audio_log(&format!("GetMixFormat falhou: {}", e));
                    return SessionResult::Failed;
                }
            };
            let _mix_guard = CoTaskMemWaveFormat(mix_raw);
            let mix_fmt = &*mix_raw;
            audio_log(&format!("Dispositivo padrao, mix: {}", fmt_str(mix_fmt)));

            let our_fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT as u16,
                nChannels: 2,
                nSamplesPerSec: TARGET_SAMPLE_RATE,
                wBitsPerSample: 32,
                nBlockAlign: 8,
                nAvgBytesPerSec: TARGET_SAMPLE_RATE * 8,
                cbSize: 0,
            };

            let mut client: Option<IAudioClient> = None;
            let mut cap_fmt = parse_wave_format(mix_fmt);
            let mut event_mode = false;
            let mut exclusion_active = false;

            // 1) Try WASAPI Process Loopback EXCLUDE mode when requested
            if exclude_pid > 0 {
                let root_pid = get_root_process_id(exclude_pid);
                audio_log(&format!(
                    "Tentando Process Loopback EXCLUDE, PID raiz = {}",
                    root_pid
                ));
                let flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

                for cand in [&our_fmt as *const WAVEFORMATEX, mix_raw as *const WAVEFORMATEX] {
                    let Some(c) = activate_process_loopback_exclude(root_pid) else {
                        break;
                    };
                    if c.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 0, 0, cand, None)
                        .is_ok()
                    {
                        cap_fmt = parse_wave_format(&*cand);
                        audio_log(&format!(
                            "Process Loopback EXCLUDE ativo com {}",
                            fmt_str(&*cand)
                        ));
                        client = Some(c);
                        event_mode = true;
                        exclusion_active = true;
                        break;
                    } else {
                        audio_log(&format!(
                            "Initialize Process Loopback falhou ({})",
                            fmt_str(&*cand)
                        ));
                    }
                }
            }

            // 2) Fallback / ALL mode: standard WASAPI render loopback
            if client.is_none() {
                let c: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                    Ok(c) => c,
                    Err(e) => {
                        audio_log(&format!("Activate(loopback) falhou: {}", e));
                        return SessionResult::Failed;
                    }
                };
                if let Err(e) = c.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    1_000_000,
                    0,
                    mix_raw,
                    None,
                ) {
                    audio_log(&format!("Initialize(loopback) falhou: {}", e));
                    return SessionResult::Failed;
                }
                cap_fmt = parse_wave_format(mix_fmt);
                client = Some(c);
                event_mode = false;
            }

            let client = client.unwrap();
            let status = if exclusion_active {
                AudioStatus::Exclude
            } else if exclude_pid > 0 {
                AudioStatus::Fallback
            } else {
                AudioStatus::All
            };
            report_status(status_cb, status);

            let pkt_event = if event_mode {
                let ev = match CreateEventW(None, false, false, None) {
                    Ok(e) => e,
                    Err(_) => return SessionResult::Failed,
                };
                if client.SetEventHandle(ev).is_err() {
                    let _ = CloseHandle(ev);
                    audio_log("SetEventHandle falhou");
                    return SessionResult::Failed;
                }
                Some(HandleGuard(ev))
            } else {
                None
            };

            let capture: IAudioCaptureClient = match client.GetService() {
                Ok(c) => c,
                Err(e) => {
                    audio_log(&format!("GetService(IAudioCaptureClient) falhou: {}", e));
                    return SessionResult::Failed;
                }
            };

            if let Err(e) = client.Start() {
                audio_log(&format!("IAudioClient::Start falhou: {}", e));
                return SessionResult::Failed;
            }

            let mut resampler = StereoResampler48k::new(cap_fmt.sample_rate, cap_fmt.channels);
            let mut conv_buf: Vec<f32> = Vec::with_capacity(8192);
            let mut out_stereo: Vec<f32> = Vec::with_capacity(8192);
            let block_align = (cap_fmt.channels * match cap_fmt.sample_format {
                SampleFormat::Float32 | SampleFormat::Pcm32 => 4,
                SampleFormat::Float64 => 8,
                SampleFormat::Pcm24 => 3,
                SampleFormat::Pcm16 => 2,
                SampleFormat::Pcm8 => 1,
                SampleFormat::Unknown => 0,
            }) as usize;

            let waits: Vec<HANDLE> = match &pkt_event {
                Some(g) => vec![stop_event, g.0],
                None => vec![stop_event],
            };
            let timeout_ms = if pkt_event.is_some() { 30 } else { 12 };

            let mut result = SessionResult::Stopped;
            while running.load(Ordering::Acquire) {
                let w = WaitForMultipleObjects(&waits, false, timeout_ms);
                if w == WAIT_OBJECT_0 || !running.load(Ordering::Acquire) {
                    break;
                }

                loop {
                    let pkt_frames = match capture.GetNextPacketSize() {
                        Ok(n) => n,
                        Err(e) => {
                            let code = e.code();
                            result = if code == AUDCLNT_E_DEVICE_INVALIDATED
                                || code == AUDCLNT_E_SERVICE_NOT_RUNNING
                            {
                                SessionResult::DeviceLost
                            } else {
                                SessionResult::Failed
                            };
                            audio_log(&format!("GetNextPacketSize falhou: {}", e));
                            break;
                        }
                    };
                    if pkt_frames == 0 {
                        break;
                    }

                    let mut data_ptr: *mut u8 = std::ptr::null_mut();
                    let mut frames: u32 = 0;
                    let mut flags: u32 = 0;
                    if let Err(e) =
                        capture.GetBuffer(&mut data_ptr, &mut frames, &mut flags, None, None)
                    {
                        let code = e.code();
                        result = if code == AUDCLNT_E_DEVICE_INVALIDATED {
                            SessionResult::DeviceLost
                        } else {
                            SessionResult::Failed
                        };
                        audio_log(&format!("GetBuffer falhou: {}", e));
                        break;
                    }

                    if frames > 0 && !data_ptr.is_null() {
                        let is_silent = (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
                        if !is_silent && block_align > 0 {
                            let byte_len = frames as usize * block_align;
                            let bytes = std::slice::from_raw_parts(data_ptr, byte_len);
                            convert_to_float32(bytes, frames as usize, cap_fmt, &mut conv_buf);
                            out_stereo.clear();
                            resampler.process(&conv_buf, frames as usize, &mut out_stereo);
                            if !out_stereo.is_empty() {
                                on_audio(&out_stereo, TARGET_SAMPLE_RATE, 2);
                            }
                        }
                        let _ = capture.ReleaseBuffer(frames);
                    } else {
                        break;
                    }
                }

                if !matches!(result, SessionResult::Stopped) {
                    break;
                }
            }

            let _ = client.Stop();
            result
        }
    }

    pub fn capture_thread_func(
        exclude_pid: u32,
        running: Arc<AtomicBool>,
        stop_evt_raw: usize,
        on_audio: AudioDataCallback,
        status_cb: Option<AudioStatusCallback>,
    ) {
        unsafe {
            let hr_com = CoInitializeEx(None, COINIT_MULTITHREADED);
            rotate_audio_log();
            audio_log(&format!(
                "==== Nova captura Rust WASAPI (excludePid={}) ====",
                exclude_pid
            ));

            let mut task_index = 0u32;
            let mmcss = AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_index).ok();
            let stop_event = HANDLE(stop_evt_raw as *mut c_void);

            let mut failures = 0u32;
            while running.load(Ordering::Acquire) {
                match run_session(exclude_pid, &running, stop_event, &on_audio, &status_cb) {
                    SessionResult::Stopped => break,
                    SessionResult::Failed => {
                        failures += 1;
                        if failures >= 3 {
                            report_status(&status_cb, AudioStatus::Failed);
                            break;
                        }
                    }
                    SessionResult::DeviceLost => {
                        audio_log("Dispositivo de audio perdido/trocado, reiniciando captura...");
                        failures = 0;
                    }
                }
                if WaitForSingleObject(stop_event, 700) == WAIT_OBJECT_0 {
                    break;
                }
            }

            if let Some(h) = mmcss {
                let _ = AvRevertMmThreadCharacteristics(h);
            }
            audio_log("Captura de audio Rust encerrada");
            if hr_com.is_ok() {
                CoUninitialize();
            }
        }
    }
}
