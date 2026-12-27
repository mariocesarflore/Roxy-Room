//! Native Windows screen and window capture using Direct3D 11 + DXGI Desktop Duplication.
//!
//! Designed for minimal CPU/RAM overhead:
//! - Enumerates real monitors and visible non-cloaked application windows
//! - Selects the DXGI adapter owning the target monitor (important on hybrid GPU systems)
//! - Uses a single reusable staging texture when CPU-readable frames are requested
//! - Zero busy-spinning: uses `AcquireNextFrame` timeout + clean `ACCESS_LOST` recovery

use roxy_core::pipeline::{BoundedDropQueue, CaptureTarget, RawVideoFrame, VideoPixelFormat};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("Falha ao inicializar Direct3D 11: {0}")]
    D3D11Init(String),
    #[error("Falha ao inicializar DXGI Desktop Duplication: {0}")]
    DxgiInit(String),
    #[error("Plataforma não suportada")]
    Unsupported,
}

/// Enumerates all active display monitors.
pub fn enumerate_monitors() -> Vec<CaptureTarget> {
    #[cfg(windows)]
    {
        win::enumerate_monitors()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Enumerates visible, non-cloaked application windows suitable for capture.
pub fn enumerate_windows() -> Vec<CaptureTarget> {
    #[cfg(windows)]
    {
        win::enumerate_windows()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// Native monitor capturer backed by D3D11 + DXGI Desktop Duplication.
pub struct NativeScreenCapturer {
    running: Arc<AtomicBool>,
    captured_frames: Arc<AtomicU64>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Default for NativeScreenCapturer {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeScreenCapturer {
    pub fn new() -> Self {
        Self {
            running: Arc::new(AtomicBool::new(false)),
            captured_frames: Arc::new(AtomicU64::new(0)),
            thread: Mutex::new(None),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }

    pub fn captured_frames(&self) -> u64 {
        self.captured_frames.load(Ordering::Relaxed)
    }

    /// Starts capturing `monitor_index` into `output_queue` (drop-oldest bounded queue).
    pub fn start_monitor(
        &self,
        monitor_index: usize,
        target_fps: u32,
        output_queue: BoundedDropQueue<RawVideoFrame>,
    ) -> Result<(), CaptureError> {
        self.stop();
        self.captured_frames.store(0, Ordering::Relaxed);
        self.running.store(true, Ordering::Release);

        let running = Arc::clone(&self.running);
        let frame_counter = Arc::clone(&self.captured_frames);
        let fps = target_fps.clamp(15, 60);

        let handle = thread::Builder::new()
            .name("roxy-dxgi-capture".into())
            .spawn(move || {
                #[cfg(windows)]
                {
                    if let Err(e) =
                        win::capture_monitor_loop(monitor_index, fps, running, frame_counter, output_queue)
                    {
                        roxy_core::logging::audio_log(&format!("[Capture] Erro DXGI: {}", e));
                    }
                }
                #[cfg(not(windows))]
                {
                    let _ = (monitor_index, fps, running, frame_counter, output_queue);
                }
            })
            .map_err(|e| CaptureError::D3D11Init(e.to_string()))?;

        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok(())
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        if let Some(h) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

impl Drop for NativeScreenCapturer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::core::Interface;
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
        D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication,
        DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    };
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic,
        IsWindowVisible,
    };

    const MONITORINFOF_PRIMARY: u32 = 1;

    fn utf16_z(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..end])
            .to_string_lossy()
            .into_owned()
    }

    unsafe extern "system" fn monitor_enum_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<CaptureTarget>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let width = (r.right - r.left).max(0) as u32;
            let height = (r.bottom - r.top).max(0) as u32;
            let primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
            let raw_name = utf16_z(&info.szDevice);
            let idx = list.len() + 1;
            let name = if primary {
                format!("Monitor {} (Principal) — {}x{}", idx, width, height)
            } else {
                format!("Monitor {} ({}) — {}x{}", idx, raw_name, width, height)
            };
            list.push(CaptureTarget::Monitor {
                id: hmon.0 as u64,
                name,
                width,
                height,
                primary,
            });
        }
        TRUE
    }

    pub fn enumerate_monitors() -> Vec<CaptureTarget> {
        let mut list: Vec<CaptureTarget> = Vec::new();
        unsafe {
            let _ = EnumDisplayMonitors(
                HDC::default(),
                None,
                Some(monitor_enum_cb),
                LPARAM(&mut list as *mut _ as isize),
            );
        }
        list
    }

    unsafe extern "system" fn window_enum_cb(hwnd: HWND, data: LPARAM) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<CaptureTarget>);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return TRUE;
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut _,
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return TRUE;
        }
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return TRUE;
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return TRUE;
        }
        let title = utf16_z(&buf[..copied as usize]).trim().to_string();
        if title.is_empty() || title == "Program Manager" || title == "Settings" {
            return TRUE;
        }

        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let exe_name = roxy_core::process::get_process_exe_name(pid).unwrap_or_default();

        list.push(CaptureTarget::Window {
            hwnd: hwnd.0 as u64,
            title,
            exe_name,
        });
        TRUE
    }

    pub fn enumerate_windows() -> Vec<CaptureTarget> {
        let mut list: Vec<CaptureTarget> = Vec::new();
        unsafe {
            let _ = EnumWindows(Some(window_enum_cb), LPARAM(&mut list as *mut _ as isize));
        }
        list
    }

    fn init_duplication(
        monitor_index: usize,
    ) -> Result<(ID3D11Device, ID3D11DeviceContext, IDXGIOutputDuplication, u32, u32), CaptureError>
    {
        unsafe {
            let factory: IDXGIFactory1 =
                CreateDXGIFactory1().map_err(|e| CaptureError::DxgiInit(e.to_string()))?;

            let mut current_idx = 0usize;
            let mut chosen: Option<(IDXGIAdapter1, IDXGIOutput1, u32, u32)> = None;

            let mut a_idx = 0u32;
            while let Ok(adapter) = factory.EnumAdapters1(a_idx) {
                a_idx += 1;
                let mut o_idx = 0u32;
                while let Ok(output) = adapter.EnumOutputs(o_idx) {
                    o_idx += 1;
                    let desc = output
                        .GetDesc()
                        .map_err(|e| CaptureError::DxgiInit(e.to_string()))?;
                    let w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left).max(0) as u32;
                    let h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top).max(0) as u32;
                    if current_idx == monitor_index {
                        let out1: IDXGIOutput1 = output
                            .cast()
                            .map_err(|e| CaptureError::DxgiInit(e.to_string()))?;
                        chosen = Some((adapter, out1, w, h));
                        break;
                    }
                    current_idx += 1;
                }
                if chosen.is_some() {
                    break;
                }
            }

            let (adapter, output1, width, height) = chosen.ok_or_else(|| {
                CaptureError::DxgiInit(format!("Monitor índice {} não encontrado", monitor_index))
            })?;

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .map_err(|e| CaptureError::D3D11Init(e.to_string()))?;

            let device = device.ok_or_else(|| CaptureError::D3D11Init("Device nulo".into()))?;
            let context = context.ok_or_else(|| CaptureError::D3D11Init("Context nulo".into()))?;
            let dupl = output1
                .DuplicateOutput(&device)
                .map_err(|e| CaptureError::DxgiInit(e.to_string()))?;

            Ok((device, context, dupl, width, height))
        }
    }

    pub fn capture_monitor_loop(
        monitor_index: usize,
        target_fps: u32,
        running: Arc<AtomicBool>,
        frame_counter: Arc<AtomicU64>,
        output_queue: BoundedDropQueue<RawVideoFrame>,
    ) -> Result<(), CaptureError> {
        let frame_interval = Duration::from_secs_f64(1.0 / target_fps.max(1) as f64);
        let start_time = Instant::now();

        let (mut device, mut context, mut dupl, mut width, mut height) =
            init_duplication(monitor_index)?;
        let mut staging: Option<ID3D11Texture2D> = None;

        while running.load(Ordering::Acquire) {
            let tick_start = Instant::now();
            unsafe {
                let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
                let mut resource = None;
                let timeout_ms = frame_interval.as_millis().clamp(4, 33) as u32;

                match dupl.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource) {
                    Ok(()) => {
                        if let Some(res) = resource {
                            if let Ok(tex) = res.cast::<ID3D11Texture2D>() {
                                let mut desc = D3D11_TEXTURE2D_DESC::default();
                                tex.GetDesc(&mut desc);
                                width = desc.Width;
                                height = desc.Height;

                                if staging.is_none() {
                                    let st_desc = D3D11_TEXTURE2D_DESC {
                                        Width: width,
                                        Height: height,
                                        MipLevels: 1,
                                        ArraySize: 1,
                                        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                        SampleDesc: desc.SampleDesc,
                                        Usage: D3D11_USAGE_STAGING,
                                        BindFlags: 0,
                                        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                                        MiscFlags: 0,
                                    };
                                    let mut st_tex: Option<ID3D11Texture2D> = None;
                                    if device.CreateTexture2D(&st_desc, None, Some(&mut st_tex)).is_ok() {
                                        staging = st_tex;
                                    }
                                }

                                if let Some(st) = &staging {
                                    context.CopyResource(st, &tex);
                                    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                                    if context.Map(st, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).is_ok() {
                                        let row_bytes = (width as usize) * 4;
                                        let src_pitch = mapped.RowPitch as usize;
                                        let mut data = vec![0u8; row_bytes * (height as usize)];
                                        let src = mapped.pData as *const u8;
                                        if src_pitch == row_bytes {
                                            std::ptr::copy_nonoverlapping(src, data.as_mut_ptr(), data.len());
                                        } else {
                                            for y in 0..(height as usize) {
                                                std::ptr::copy_nonoverlapping(
                                                    src.add(y * src_pitch),
                                                    data.as_mut_ptr().add(y * row_bytes),
                                                    row_bytes,
                                                );
                                            }
                                        }
                                        context.Unmap(st, 0);

                                        let ts_us = start_time.elapsed().as_micros() as u64;
                                        output_queue.push_drop_oldest(RawVideoFrame {
                                            data,
                                            width,
                                            height,
                                            stride: row_bytes,
                                            format: VideoPixelFormat::Bgra8,
                                            timestamp_us: ts_us,
                                        });
                                        frame_counter.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            }
                        }
                        let _ = dupl.ReleaseFrame();
                    }
                    Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                        // Normal: no desktop update within timeout
                    }
                    Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                        staging = None;
                        thread::sleep(Duration::from_millis(250));
                        if let Ok(re) = init_duplication(monitor_index) {
                            device = re.0;
                            context = re.1;
                            dupl = re.2;
                            width = re.3;
                            height = re.4;
                        }
                    }
                    Err(_) => {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
            }

            let elapsed = tick_start.elapsed();
            if elapsed < frame_interval {
                thread::sleep(frame_interval - elapsed);
            }
        }

        let _ = (width, height);
        Ok(())
    }
}
