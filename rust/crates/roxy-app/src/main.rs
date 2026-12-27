//! Roxy Room Desktop (Rust) — WebView2 shell hosting the exact existing `web/` UI.
//!
//! - Preserves 100% of the visual design, layout, CSS, fonts, icons, and LiveKit SFU client.
//! - Exposes the exact `window.roxyBridge` / `window.mdpBridge` API expected by `web/renderer.js`.
//! - Runs the Rust WASAPI Process Loopback audio isolation engine + local WebSocket server (port 8085).
//! - Provides global hotkey (`Alt+G`) and system tray controls.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;

use bridge::BridgeCommand;
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use roxy_capture::{enumerate_monitors, enumerate_windows};
use roxy_core::{AudioExclusionCapturer, AudioWsServer};
use roxy_transport::{fetch_discord_api_profile, probe_discord_ipc};
use serde_json::json;
use std::borrow::Cow;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use sysinfo::{Pid, ProcessesToUpdate, System};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::TrayIconBuilder;
use wry::http::{header::CONTENT_TYPE, Response};
use wry::WebViewBuilder;

enum AppEvent {
    IpcMessage(String),
    EmitJson(String),
    ToggleStreamHotkey,
    TrayShow,
    TrayQuit,
}

fn find_web_root() -> PathBuf {
    let candidates = [
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("web"))),
        Some(PathBuf::from("web")),
        Some(PathBuf::from("../web")),
    ];
    for c in candidates.into_iter().flatten() {
        if c.join("index.html").is_file() {
            return c;
        }
    }
    PathBuf::from("web")
}

fn mime_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        _ => "application/octet-stream",
    }
}

fn serve_web_asset(web_root: &Path, uri: &str) -> Response<Cow<'static, [u8]>> {
    let raw_path = uri
        .split('?')
        .next()
        .unwrap_or("/")
        .split('#')
        .next()
        .unwrap_or("/");
    let trimmed = raw_path.trim_start_matches('/');
    let rel = if trimmed.is_empty() { "index.html" } else { trimmed };

    // Prevent directory traversal
    if rel.contains("..") {
        return Response::builder()
            .status(403)
            .body(Cow::Borrowed(b"Forbidden".as_slice()))
            .unwrap();
    }

    let full = web_root.join(rel);
    match fs::read(&full) {
        Ok(bytes) => Response::builder()
            .status(200)
            .header(CONTENT_TYPE, mime_type_for(&full))
            .body(Cow::Owned(bytes))
            .unwrap(),
        Err(_) => Response::builder()
            .status(404)
            .body(Cow::Borrowed(b"Not Found".as_slice()))
            .unwrap(),
    }
}

/// Injects the exact `window.roxyBridge` / `window.mdpBridge` API expected by `web/renderer.js`.
const BRIDGE_INIT_SCRIPT: &str = r#"
(function () {
  window.__roxyListeners = window.__roxyListeners || [];
  window.__roxyEmit = function (data) {
    for (const cb of window.__roxyListeners) {
      try { cb(data); } catch (e) { console.error('[roxyBridge]', e); }
    }
  };
  window.roxyBridge = window.mdpBridge = {
    send: function (msg) {
      if (window.ipc && typeof window.ipc.postMessage === 'function') {
        window.ipc.postMessage(String(msg));
      }
    },
    onMessage: function (cb) {
      if (typeof cb === 'function') window.__roxyListeners.push(cb);
    }
  };
})();
"#;

#[cfg(windows)]
fn hide_share_indicator_windows(main_pid: u32) {
    use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT, TRUE};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible,
        ShowWindow, SW_HIDE,
    };

    unsafe extern "system" fn cb(hwnd: HWND, data: LPARAM) -> BOOL {
        let root_pid = data.0 as u32;
        if !IsWindowVisible(hwnd).as_bool() {
            return TRUE;
        }
        let mut win_pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut win_pid));
        if win_pid == 0 || win_pid == root_pid {
            return TRUE;
        }

        // Only inspect Chrome/Edge widget popup windows belonging to our WebView2 child tree
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut cls);
        if n <= 0 {
            return TRUE;
        }
        let class_name = String::from_utf16_lossy(&cls[..n as usize]);
        if class_name != "Chrome_WidgetWin_1" {
            return TRUE;
        }

        // The Chromium "is sharing your screen" floating bar is a short wide pill window
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() {
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            if (260..=720).contains(&w) && (30..=90).contains(&h) {
                let mut child_text = [0u16; 128];
                let tlen = windows::Win32::UI::WindowsAndMessaging::GetWindowTextW(
                    hwnd,
                    &mut child_text,
                );
                let title = if tlen > 0 {
                    String::from_utf16_lossy(&child_text[..tlen as usize]).to_lowercase()
                } else {
                    String::new()
                };
                if title.is_empty()
                    || title.contains("roxyroom")
                    || title.contains("compartilh")
                    || title.contains("sharing")
                {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
        }
        TRUE
    }

    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(main_pid as isize));
    }
}

const LOGO_PNG: &[u8] = include_bytes!("../../../../web/brand/roxyroom-logo.png");

fn perform_app_update(download_url: String, proxy: tao::event_loop::EventLoopProxy<AppEvent>) {
    if !download_url.starts_with("https://github.com/mariocesarflore/Roxy-Room/") {
        let _ = proxy.send_event(AppEvent::EmitJson(
            json!({"type": "updateFailed", "error": "invalid_url"}).to_string(),
        ));
        return;
    }

    let _ = proxy.send_event(AppEvent::EmitJson(
        json!({"type": "updateProgress", "status": "downloading"}).to_string(),
    ));

    let Ok(exe_path) = std::env::current_exe() else {
        let _ = proxy.send_event(AppEvent::EmitJson(
            json!({"type": "updateFailed", "error": "no_exe_path"}).to_string(),
        ));
        return;
    };
    let Some(app_dir) = exe_path.parent() else {
        let _ = proxy.send_event(AppEvent::EmitJson(
            json!({"type": "updateFailed", "error": "no_app_dir"}).to_string(),
        ));
        return;
    };

    let tmp_dir = std::env::temp_dir().join("roxyroom_update");
    let zip_path = tmp_dir.join("update.zip");
    let extract_dir = tmp_dir.join("extracted");
    let bat_path = tmp_dir.join("apply_update.bat");

    let _ = fs::remove_dir_all(&tmp_dir);
    if fs::create_dir_all(&extract_dir).is_err() {
        let _ = proxy.send_event(AppEvent::EmitJson(
            json!({"type": "updateFailed", "error": "mkdir_failed"}).to_string(),
        ));
        return;
    }

    let ps_cmd = format!(
        "[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         Invoke-WebRequest -Uri '{}' -OutFile '{}' -UseBasicParsing; \
         Expand-Archive -Path '{}' -DestinationPath '{}' -Force",
        download_url.replace('\'', "''"),
        zip_path.display().to_string().replace('\'', "''"),
        zip_path.display().to_string().replace('\'', "''"),
        extract_dir.display().to_string().replace('\'', "''"),
    );

    let ok = std::process::Command::new("powershell")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", &ps_cmd])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if !ok || !extract_dir.join("RoxyRoom.exe").is_file() {
        let _ = proxy.send_event(AppEvent::EmitJson(
            json!({"type": "updateFailed", "error": "download_or_extract_failed"}).to_string(),
        ));
        return;
    }

    let bat_content = format!(
        "@echo off\r\n\
         timeout /t 2 /nobreak >nul\r\n\
         taskkill /IM RoxyRoom.exe /F >nul 2>&1\r\n\
         taskkill /IM RoxyAudioHelper.exe /F >nul 2>&1\r\n\
         timeout /t 1 /nobreak >nul\r\n\
         xcopy /E /Y /I \"{}\" \"{}\" >nul\r\n\
         if exist \"%LOCALAPPDATA%\\RoxyRoom\" copy /Y \"{}\\RoxyAudioHelper.exe\" \"%LOCALAPPDATA%\\RoxyRoom\\RoxyAudioHelper.exe\" >nul 2>&1\r\n\
         start \"\" \"{}\"\r\n\
         rmdir /S /Q \"{}\"\r\n",
        extract_dir.display(),
        app_dir.display(),
        extract_dir.display(),
        exe_path.display(),
        tmp_dir.display(),
    );

    if fs::write(&bat_path, bat_content).is_err() {
        let _ = proxy.send_event(AppEvent::EmitJson(
            json!({"type": "updateFailed", "error": "script_write_failed"}).to_string(),
        ));
        return;
    }

    let _ = proxy.send_event(AppEvent::EmitJson(
        json!({"type": "updateReady"}).to_string(),
    ));

    let _ = std::process::Command::new("cmd")
        .args(["/C", &bat_path.display().to_string()])
        .spawn();

    std::thread::sleep(std::time::Duration::from_millis(600));
    let _ = proxy.send_event(AppEvent::TrayQuit);
}

fn load_logo_rgba(size: u32) -> Option<(Vec<u8>, u32, u32)> {
    let img = image::load_from_memory(LOGO_PNG).ok()?;
    let resized = img.resize_exact(size, size, image::imageops::FilterType::Triangle);
    let rgba = resized.to_rgba8();
    let (w, h) = (rgba.width(), rgba.height());
    Some((rgba.into_raw(), w, h))
}

fn main() {
    std::panic::set_hook(Box::new(|info| {
        roxy_core::logging::audio_log(&format!("[PANIC] {}", info));
    }));

    // Hint Edge/WebView2 to suppress infobars where supported
    if std::env::var_os("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS").is_none() {
        std::env::set_var("WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS", "--disable-infobars");
    }

    let web_root = find_web_root();

    // Start local WebSocket server for 48kHz stereo f32 PCM audio (port 8085)
    let ws_server = Arc::new(
        AudioWsServer::start(8085)
            .or_else(|_| AudioWsServer::start(0))
            .expect("Falha ao iniciar servidor local de áudio WebSocket"),
    );
    let ws_port = ws_server.port();

    let capturer = Arc::new(AudioExclusionCapturer::new());

    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    // Relay Discord OAuth2 callback payloads from `http://127.0.0.1:8085/discord/token-relay` to UI
    let oauth_proxy = proxy.clone();
    ws_server.set_discord_oauth_callback(Arc::new(move |raw_json| {
        let parsed: serde_json::Value =
            serde_json::from_str(&raw_json).unwrap_or_else(|_| json!({}));
        let msg = json!({
            "type": "discordOAuthCallback",
            "payload": parsed
        })
        .to_string();
        let _ = oauth_proxy.send_event(AppEvent::EmitJson(msg));
        let _ = oauth_proxy.send_event(AppEvent::TrayShow);
    }));

    // Forward audio engine status updates to the WebView UI
    let status_proxy = proxy.clone();
    capturer.set_status_callback(Arc::new(move |status| {
        let payload = json!({
            "type": "audioStatus",
            "state": status.as_str(),
        })
        .to_string();
        let _ = status_proxy.send_event(AppEvent::EmitJson(payload));
    }));

    // Load Roxy Room logo for window title bar, taskbar, Alt+Tab, and tray icon
    let window_icon = load_logo_rgba(64)
        .and_then(|(rgba, w, h)| tao::window::Icon::from_rgba(rgba, w, h).ok());
    let tray_icon_img = load_logo_rgba(32)
        .and_then(|(rgba, w, h)| tray_icon::Icon::from_rgba(rgba, w, h).ok());

    // Build main window
    let mut wb = WindowBuilder::new()
        .with_title("Roxy Room")
        .with_inner_size(tao::dpi::LogicalSize::new(1240.0, 760.0))
        .with_min_inner_size(tao::dpi::LogicalSize::new(900.0, 600.0));
    if let Some(icon) = window_icon {
        wb = wb.with_window_icon(Some(icon));
    }
    let window = wb
        .build(&event_loop)
        .expect("Falha ao criar janela do Roxy Room");

    // System Tray Icon
    let tray_menu = Menu::new();
    let item_show = MenuItem::new("Abrir Roxy Room", true, None);
    let item_quit = MenuItem::new("Sair", true, None);
    let show_id = item_show.id().clone();
    let quit_id = item_quit.id().clone();
    let _ = tray_menu.append(&item_show);
    let _ = tray_menu.append(&item_quit);

    let mut tb = TrayIconBuilder::new()
        .with_menu(Box::new(tray_menu))
        .with_tooltip("Roxy Room (Rust + LiveKit SFU)");
    if let Some(icon) = tray_icon_img {
        tb = tb.with_icon(icon);
    }
    let _tray = tb.build().ok();

    let tray_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
        if ev.id == show_id {
            let _ = tray_proxy.send_event(AppEvent::TrayShow);
        } else if ev.id == quit_id {
            let _ = tray_proxy.send_event(AppEvent::TrayQuit);
        }
    }));

    // Global Hotkey: Alt+G toggles streaming
    let hotkey_mgr = GlobalHotKeyManager::new().ok();
    let toggle_hotkey = HotKey::new(Some(Modifiers::ALT), Code::KeyG);
    if let Some(mgr) = &hotkey_mgr {
        let _ = mgr.register(toggle_hotkey);
    }
    let hk_id = toggle_hotkey.id();
    let hk_proxy = proxy.clone();
    GlobalHotKeyEvent::set_event_handler(Some(move |ev: GlobalHotKeyEvent| {
        if ev.id == hk_id && ev.state == HotKeyState::Pressed {
            let _ = hk_proxy.send_event(AppEvent::ToggleStreamHotkey);
        }
    }));

    // Build WebView2 pointing to our exact existing `web/index.html`
    let ipc_proxy = proxy.clone();
    let webview = WebViewBuilder::new()
        .with_custom_protocol("roxyroom".into(), move |_id, request| {
            let uri = request.uri().to_string();
            let stripped = uri
                .strip_prefix("https://roxyroom.localhost")
                .or_else(|| uri.strip_prefix("http://roxyroom.localhost"))
                .or_else(|| uri.strip_prefix("roxyroom://localhost"))
                .or_else(|| uri.strip_prefix("roxyroom://"))
                .unwrap_or(&uri);
            serve_web_asset(&web_root, stripped)
        })
        .with_initialization_script(BRIDGE_INIT_SCRIPT)
        .with_ipc_handler(move |req| {
            let _ = ipc_proxy.send_event(AppEvent::IpcMessage(req.body().to_string()));
        })
        .with_url("roxyroom://localhost/index.html")
        .build(&window)
        .expect("Falha ao inicializar WebView2");

    let ws_for_audio = Arc::clone(&ws_server);
    let audio_cb: roxy_core::audio_capture::AudioDataCallback =
        Arc::new(move |samples, rate, ch| {
            ws_for_audio.broadcast_audio(samples, rate, ch);
        });

    let mut sys = System::new();
    let my_pid = Pid::from_u32(std::process::id());
    sys.refresh_processes(ProcessesToUpdate::Some(&[my_pid]), true);
    const DISCORD_CLIENT_ID: &str = "1569943132269707315";

    // Lightweight background watcher: keeps Chromium's floating "is sharing your screen" bar hidden
    let bar_hider_active = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    {
        let active = Arc::clone(&bar_hider_active);
        let root_pid = std::process::id();
        std::thread::Builder::new()
            .name("roxy-bar-hider".into())
            .spawn(move || {
                loop {
                    if active.load(Ordering::Acquire) {
                        hide_share_indicator_windows(root_pid);
                        std::thread::sleep(std::time::Duration::from_millis(120));
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(450));
                    }
                }
            })
            .ok();
    }

    let emit_json = |wv: &wry::WebView, json_str: &str| {
        let script = format!("window.__roxyEmit && window.__roxyEmit({});", json_str);
        let _ = wv.evaluate_script(&script);
    };

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                capturer.stop_capture();
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(ev) => match ev {
                AppEvent::EmitJson(payload) => emit_json(&webview, &payload),
                AppEvent::ToggleStreamHotkey => {
                    emit_json(&webview, r#"{"type":"hotkeyToggleStream"}"#);
                }
                AppEvent::TrayShow => {
                    window.set_visible(true);
                    window.set_focus();
                }
                AppEvent::TrayQuit => {
                    capturer.stop_capture();
                    *control_flow = ControlFlow::Exit;
                }
                AppEvent::IpcMessage(raw) => match BridgeCommand::parse(&raw) {
                    BridgeCommand::StartStream { exclude_pid } => {
                        roxy_core::logging::audio_log(&format!(
                            "[IPC] StartStream exclude_pid={}",
                            exclude_pid
                        ));
                        bar_hider_active.store(true, Ordering::Release);
                        capturer.stop_capture();
                        capturer.start_capture(exclude_pid, Arc::clone(&audio_cb));
                        let msg = json!({
                            "type": "streamStarted",
                            "excludePid": exclude_pid,
                            "wsPort": ws_port
                        })
                        .to_string();
                        emit_json(&webview, &msg);
                    }
                    BridgeCommand::StopStream => {
                        bar_hider_active.store(false, Ordering::Release);
                        capturer.stop_capture();
                        emit_json(&webview, r#"{"type":"streamStopped"}"#);
                    }
                    BridgeCommand::GetAudioApps => {
                        let apps = AudioExclusionCapturer::enumerate_audio_apps();
                        let msg = json!({
                            "type": "audioAppsList",
                            "apps": apps
                        })
                        .to_string();
                        emit_json(&webview, &msg);
                    }
                    BridgeCommand::GetCaptureSources => {
                        let monitors = enumerate_monitors();
                        let windows = enumerate_windows();
                        let msg = json!({
                            "type": "captureSources",
                            "monitors": monitors,
                            "windows": windows
                        })
                        .to_string();
                        emit_json(&webview, &msg);
                    }
                    BridgeCommand::GetSystemStats => {
                        sys.refresh_processes(ProcessesToUpdate::Some(&[my_pid]), true);
                        let (cpu_pct, ram_mb) = sys
                            .process(my_pid)
                            .map(|p| (p.cpu_usage(), (p.memory() as f32) / (1024.0 * 1024.0)))
                            .unwrap_or((0.0, 0.0));
                        let msg = json!({
                            "type": "systemStats",
                            "cpuPct": cpu_pct,
                            "ramMb": ram_mb
                        })
                        .to_string();
                        emit_json(&webview, &msg);
                    }
                    BridgeCommand::DiscordPollLocal => {
                        // Executa em thread separada para nunca bloquear o loop de eventos da UI/WebView2
                        let bg_proxy = proxy.clone();
                        std::thread::spawn(move || {
                            let st = probe_discord_ipc(DISCORD_CLIENT_ID);
                            let discord_running = st.connected
                                || roxy_core::find_discord_root_pid() > 0;
                            let msg = json!({
                                "type": "discordLocalStatus",
                                "discordRunning": discord_running,
                                "connected": st.connected,
                                "username": st.username,
                                "pipe": st.pipe_name
                            })
                            .to_string();
                            let _ = bg_proxy.send_event(AppEvent::EmitJson(msg));
                        });
                    }
                    BridgeCommand::DiscordFetchProfile(token) => {
                        let bg_proxy = proxy.clone();
                        std::thread::spawn(move || {
                            let payload = fetch_discord_api_profile(&token).to_string();
                            let _ = bg_proxy.send_event(AppEvent::EmitJson(payload));
                        });
                    }
                    BridgeCommand::DiscordConnectIpc(client_id) => {
                        let bg_proxy = proxy.clone();
                        std::thread::spawn(move || {
                            let cid = if client_id.is_empty() {
                                DISCORD_CLIENT_ID.to_string()
                            } else {
                                client_id
                            };
                            let st = probe_discord_ipc(&cid);
                            let msg = json!({
                                "type": "discordIpcStatus",
                                "connected": st.connected,
                                "username": st.username
                            })
                            .to_string();
                            let _ = bg_proxy.send_event(AppEvent::EmitJson(msg));
                        });
                    }
                    BridgeCommand::StartUpdate(url) => {
                        let bg_proxy = proxy.clone();
                        std::thread::spawn(move || {
                            perform_app_update(url, bg_proxy);
                        });
                    }
                    BridgeCommand::HideToTray => {
                        window.set_visible(false);
                    }
                    BridgeCommand::Quit => {
                        capturer.stop_capture();
                        *control_flow = ControlFlow::Exit;
                    }
                    BridgeCommand::OpenUrl(url) => {
                        if url.starts_with("https://") || url.starts_with("http://") {
                            let _ = open::that(url);
                        }
                    }
                    BridgeCommand::OpenFirewall => {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = std::process::Command::new("netsh")
                                .args([
                                    "advfirewall",
                                    "firewall",
                                    "add",
                                    "rule",
                                    "name=Roxy-Room-UDP",
                                    "dir=in",
                                    "action=allow",
                                    &format!("program={}", exe.display()),
                                    "protocol=udp",
                                    "enable=yes",
                                ])
                                .spawn();
                        }
                    }
                    BridgeCommand::DiscordGetServerPort => {
                        let msg = json!({
                            "type": "discordServerPort",
                            "port": ws_port
                        })
                        .to_string();
                        emit_json(&webview, &msg);
                    }
                    BridgeCommand::SetHotkey(_) | BridgeCommand::Unknown(_) => {}
                },
            },
            _ => {}
        }
    });
}
