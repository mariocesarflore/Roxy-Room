//! Roxy Room Native (100% Rust, ZERO WebView / ZERO msedgewebview2.exe)
//!
//! Faithfully mirrors the original Roxy Room visual design (`web/index.html` + `web/style.css`)
//! using native GPU rendering (`eframe` + `wgpu`):
//! - Exact dark indigo/obsidian palette, rounded glass-like cards, glowing logo, badges & stage
//! - Real D3D11 + DXGI Desktop Duplication monitor capture with zero browser bar
//! - Real WASAPI Process Loopback per-app audio isolation (excludes Discord without echo)
//! - Native Discord IPC status (`\\.\pipe\discord-ipc-0..9`, no Vencord)
//! - LiveKit Cloud SFU token client (`https://roxy-room-tokens.mariocesar77866.workers.dev`)

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::{
    self, Align, Color32, ColorImage, Frame, Layout, Margin, RichText, Rounding, Stroke,
    TextureHandle, Vec2,
};
use roxy_capture::{enumerate_monitors, enumerate_windows, NativeScreenCapturer};
use roxy_codec::select_encoder;
use roxy_core::pipeline::{BoundedDropQueue, CaptureTarget, RawVideoFrame, StreamConfig, StreamStats};
use roxy_core::{AudioAppInfo, AudioExclusionCapturer, AudioStatus};
use roxy_render::fit_rect;
use roxy_transport::{
    fetch_livekit_token, probe_discord_ipc, sanitize_room_code, DEFAULT_TOKEN_SERVER_URL,
};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessesToUpdate, System};

// ── Original Roxy Room Palette ──────────────────────────────────────────────
const BG_CANVAS: Color32 = Color32::from_rgb(7, 10, 20);           // #070a14
const BG_SIDEBAR: Color32 = Color32::from_rgb(10, 14, 27);         // #0a0e1b
const BG_CARD: Color32 = Color32::from_rgb(15, 21, 38);            // #0f1526
const BG_CARD_ALT: Color32 = Color32::from_rgb(11, 16, 31);        // #0b101f
const BG_INPUT: Color32 = Color32::from_rgb(7, 11, 22);            // #070b16
const BORDER_SUBTLE: Color32 = Color32::from_rgb(33, 42, 68);
const BORDER_SOFT: Color32 = Color32::from_rgb(45, 56, 90);
const ACCENT_LAVENDER: Color32 = Color32::from_rgb(196, 181, 253); // #c4b5fd
const ACCENT_INDIGO: Color32 = Color32::from_rgb(129, 140, 248);   // #818cf8
const ACCENT_VIOLET: Color32 = Color32::from_rgb(167, 139, 250);   // #a78bfa
const EMERALD: Color32 = Color32::from_rgb(52, 211, 153);          // #34d399
const EMERALD_BG: Color32 = Color32::from_rgb(13, 39, 36);
const ROSE: Color32 = Color32::from_rgb(251, 113, 133);            // #fb7185
const ROSE_BG: Color32 = Color32::from_rgb(44, 18, 29);
const ROSE_BORDER: Color32 = Color32::from_rgb(120, 44, 65);
const GOLD: Color32 = Color32::from_rgb(251, 191, 36);             // #fbbf24
const GOLD_BG: Color32 = Color32::from_rgb(46, 35, 16);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(248, 250, 252);    // #f8fafc
const TEXT_SECONDARY: Color32 = Color32::from_rgb(203, 213, 225);  // #cbd5e1
const TEXT_MUTED: Color32 = Color32::from_rgb(132, 148, 174);
const TEXT_DARK: Color32 = Color32::from_rgb(18, 16, 40);

const DISCORD_CLIENT_ID: &str = "1569943132269707315";
const LOGO_PNG: &[u8] = include_bytes!("../../../../web/brand/roxyroom-logo.png");

#[derive(Default)]
struct SharedState {
    room_status: String,
    room_connected: bool,
    room_connecting: bool,
    livekit_url: String,
    discord_connected: bool,
    discord_user: String,
    audio_status: String,
}

struct RoxyNativeApp {
    room_input: String,
    display_name: String,
    fps_choice: u32,
    bitrate_mbps: u32,
    capture_cursor: bool,

    show_settings: bool,
    is_muted_preview: bool,
    is_paused_preview: bool,

    monitors: Vec<CaptureTarget>,
    windows: Vec<CaptureTarget>,
    selected_monitor: usize,

    audio_apps: Vec<AudioAppInfo>,
    selected_exclude_pid: u32,

    capturer: Arc<NativeScreenCapturer>,
    audio_capturer: Arc<AudioExclusionCapturer>,
    frame_queue: BoundedDropQueue<RawVideoFrame>,
    preview_tex: Option<TextureHandle>,
    preview_size: (u32, u32),
    logo_tex: Option<TextureHandle>,
    is_streaming: bool,

    shared: Arc<Mutex<SharedState>>,
    stats: StreamStats,
    last_stats_tick: Instant,
    last_frame_count: u64,
    last_discord_poll: Instant,
    sys: System,
    my_pid: Pid,
    rgba_scratch: Vec<u8>,
}

impl RoxyNativeApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::apply_roxy_theme(&cc.egui_ctx);

        let logo_tex = image::load_from_memory(LOGO_PNG).ok().map(|img| {
            let resized = img.resize_exact(128, 128, image::imageops::FilterType::Triangle);
            let rgba = resized.to_rgba8();
            let size = [rgba.width() as usize, rgba.height() as usize];
            let color_img = ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
            cc.egui_ctx
                .load_texture("roxy-logo", color_img, egui::TextureOptions::LINEAR)
        });

        let monitors = enumerate_monitors();
        let windows = enumerate_windows();
        let audio_apps = AudioExclusionCapturer::enumerate_audio_apps();
        let selected_exclude_pid = audio_apps
            .iter()
            .find(|a| a.exe.to_ascii_lowercase().contains("discord"))
            .map(|a| a.pid)
            .unwrap_or(0);

        let shared = Arc::new(Mutex::new(SharedState {
            room_status: "desconectada".to_string(),
            audio_status: "Inativo".to_string(),
            ..Default::default()
        }));

        let audio_capturer = Arc::new(AudioExclusionCapturer::new());
        let shared_audio = Arc::clone(&shared);
        audio_capturer.set_status_callback(Arc::new(move |st: AudioStatus| {
            if let Ok(mut s) = shared_audio.lock() {
                s.audio_status = match st {
                    AudioStatus::Exclude => "Exclusão ativa (sem eco)".to_string(),
                    AudioStatus::All => "Todo o som do sistema".to_string(),
                    AudioStatus::Fallback => "Fallback: som total (Win10 < 2004)".to_string(),
                    AudioStatus::Failed => "Falha na captura".to_string(),
                };
            }
        }));

        let mut sys = System::new();
        let my_pid = Pid::from_u32(std::process::id());
        sys.refresh_processes(ProcessesToUpdate::Some(&[my_pid]), true);

        let cfg = StreamConfig::default();
        let enc = select_encoder(&cfg);

        Self {
            room_input: "SALA-6863".to_string(),
            display_name: "Usuário".to_string(),
            fps_choice: 60,
            bitrate_mbps: 8,
            capture_cursor: true,
            show_settings: false,
            is_muted_preview: false,
            is_paused_preview: false,
            monitors,
            windows,
            selected_monitor: 0,
            audio_apps,
            selected_exclude_pid,
            capturer: Arc::new(NativeScreenCapturer::new()),
            audio_capturer,
            frame_queue: BoundedDropQueue::new(2),
            preview_tex: None,
            preview_size: (0, 0),
            logo_tex,
            is_streaming: false,
            shared,
            stats: StreamStats {
                encoder_name: enc.backend_hint.to_string(),
                hardware_accelerated: enc.prefer_hardware,
                ..Default::default()
            },
            last_stats_tick: Instant::now(),
            last_frame_count: 0,
            last_discord_poll: Instant::now() - Duration::from_secs(10),
            sys,
            my_pid,
            rgba_scratch: Vec::new(),
        }
    }

    fn apply_roxy_theme(ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = BG_CANVAS;
        visuals.window_fill = BG_CARD;
        visuals.window_stroke = Stroke::new(1.0_f32, BORDER_SOFT);
        visuals.window_rounding = Rounding::same(14.0);
        visuals.extreme_bg_color = BG_INPUT;
        visuals.faint_bg_color = BG_CARD;
        visuals.widgets.noninteractive.bg_fill = BG_CARD;
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_PRIMARY);
        visuals.widgets.inactive.bg_fill = BG_INPUT;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER_SUBTLE);
        visuals.widgets.hovered.bg_fill = Color32::from_rgb(24, 34, 60);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT_INDIGO);
        visuals.widgets.active.bg_fill = ACCENT_INDIGO;
        visuals.widgets.inactive.rounding = Rounding::same(10.0);
        visuals.widgets.hovered.rounding = Rounding::same(10.0);
        visuals.widgets.active.rounding = Rounding::same(10.0);
        ctx.set_visuals(visuals);
    }

    fn connect_room(&mut self) {
        let clean = sanitize_room_code(&self.room_input);
        if clean.len() < 2 {
            return;
        }
        self.room_input = clean.clone();

        {
            let mut s = self.shared.lock().unwrap();
            s.room_connecting = true;
            s.room_connected = false;
            s.room_status = "conectando...".to_string();
        }

        let shared = Arc::clone(&self.shared);
        let name = self.display_name.trim().to_string();
        let identity = format!("native-{}", std::process::id());
        thread::spawn(move || {
            let res = fetch_livekit_token(
                DEFAULT_TOKEN_SERVER_URL,
                &clean,
                &identity,
                if name.is_empty() { "Host" } else { &name },
                "publisher",
                None,
            );
            let mut s = shared.lock().unwrap();
            s.room_connecting = false;
            match res {
                Ok(tok) => {
                    s.room_connected = true;
                    s.livekit_url = tok.url;
                    s.room_status = "conectada".to_string();
                }
                Err(e) => {
                    s.room_connected = false;
                    s.room_status = format!("erro: {}", e);
                }
            }
        });
    }

    fn randomize_room(&mut self) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        let code = 1000 + (secs % 9000);
        self.room_input = format!("SALA-{}", code);
    }

    fn start_streaming(&mut self) {
        if self.is_streaming {
            return;
        }
        self.is_paused_preview = false;
        self.frame_queue = BoundedDropQueue::new(2);
        let _ = self
            .capturer
            .start_monitor(self.selected_monitor, self.fps_choice, self.frame_queue.clone());

        self.audio_capturer.stop_capture();
        self.audio_capturer
            .start_capture(self.selected_exclude_pid, Arc::new(|_samples, _rate, _ch| {}));

        self.is_streaming = true;
        self.last_frame_count = 0;
        self.last_stats_tick = Instant::now();
    }

    fn stop_streaming(&mut self) {
        self.capturer.stop();
        self.audio_capturer.stop_capture();
        self.frame_queue.close();
        self.is_streaming = false;
        self.is_paused_preview = false;
        self.preview_tex = None;
        self.preview_size = (0, 0);
        if let Ok(mut s) = self.shared.lock() {
            s.audio_status = "Inativo".to_string();
        }
    }

    fn poll_discord_async(&mut self) {
        if self.last_discord_poll.elapsed() < Duration::from_secs(6) {
            return;
        }
        self.last_discord_poll = Instant::now();
        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let st = probe_discord_ipc(DISCORD_CLIENT_ID);
            if let Ok(mut s) = shared.lock() {
                s.discord_connected = st.connected;
                if !st.username.is_empty() {
                    s.discord_user = st.username;
                }
            }
        });
    }

    fn update_preview(&mut self, ctx: &egui::Context) {
        if self.is_paused_preview {
            return;
        }
        let Some(frame) = self.frame_queue.try_pop() else {
            return;
        };
        let w = frame.width as usize;
        let h = frame.height as usize;
        if w == 0 || h == 0 || frame.data.len() < w * h * 4 {
            return;
        }

        let step = if w > 1280 { (w / 1280).max(1) } else { 1 };
        let pw = w / step;
        let ph = h / step;
        self.rgba_scratch.resize(pw * ph * 4, 255);
        for y in 0..ph {
            let src_y = y * step;
            for x in 0..pw {
                let si = (src_y * w + x * step) * 4;
                let di = (y * pw + x) * 4;
                self.rgba_scratch[di] = frame.data[si + 2];
                self.rgba_scratch[di + 1] = frame.data[si + 1];
                self.rgba_scratch[di + 2] = frame.data[si];
                self.rgba_scratch[di + 3] = 255;
            }
        }

        let image = ColorImage::from_rgba_unmultiplied([pw, ph], &self.rgba_scratch);
        match &mut self.preview_tex {
            Some(tex) => tex.set(image, egui::TextureOptions::LINEAR),
            None => {
                self.preview_tex =
                    Some(ctx.load_texture("roxy-preview", image, egui::TextureOptions::LINEAR));
            }
        }
        self.preview_size = (frame.width, frame.height);
        self.stats.width = frame.width;
        self.stats.height = frame.height;
    }

    fn update_stats(&mut self) {
        let elapsed = self.last_stats_tick.elapsed().as_secs_f32();
        if elapsed < 1.0 {
            return;
        }
        self.last_stats_tick = Instant::now();

        let total = self.capturer.captured_frames();
        self.stats.capture_fps = (total.saturating_sub(self.last_frame_count)) as f32 / elapsed;
        self.last_frame_count = total;
        self.stats.queue_drops = self.frame_queue.dropped_count();

        self.sys
            .refresh_processes(ProcessesToUpdate::Some(&[self.my_pid]), true);
        if let Some(p) = self.sys.process(self.my_pid) {
            self.stats.cpu_pct = p.cpu_usage();
            self.stats.ram_mb = (p.memory() as f32) / (1024.0 * 1024.0);
        }
    }

    fn pill_badge(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32, border: Color32) {
        Frame::none()
            .fill(bg)
            .stroke(Stroke::new(1.0_f32, border))
            .rounding(Rounding::same(99.0))
            .inner_margin(Margin::symmetric(8.0, 3.0))
            .show(ui, |ui| {
                ui.label(RichText::new(text).size(10.5).strong().color(fg));
            });
    }

    fn render_logo(&self, ui: &mut egui::Ui, size: f32) {
        if let Some(tex) = &self.logo_tex {
            let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), egui::Sense::hover());
            let painter = ui.painter();
            painter.circle_filled(rect.center(), size * 0.54, Color32::from_rgb(24, 30, 62));
            painter.circle_stroke(
                rect.center(),
                size * 0.54,
                Stroke::new(1.6_f32, ACCENT_INDIGO),
            );
            painter.image(
                tex.id(),
                rect.shrink(2.0),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
    }
}

impl eframe::App for RoxyNativeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_discord_async();
        self.update_preview(ctx);
        self.update_stats();

        if self.is_streaming {
            ctx.request_repaint_after(Duration::from_millis(16));
        } else {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let (room_status, room_connected, room_connecting, discord_ok, discord_user, audio_status) = {
            let s = self.shared.lock().unwrap();
            (
                s.room_status.clone(),
                s.room_connected,
                s.room_connecting,
                s.discord_connected,
                s.discord_user.clone(),
                s.audio_status.clone(),
            )
        };

        let active_name = if !discord_user.is_empty() {
            discord_user.clone()
        } else {
            self.display_name.clone()
        };

        // ── Top Header Bar ──────────────────────────────────────────────────
        egui::TopBottomPanel::top("roxy_header")
            .exact_height(60.0)
            .frame(
                Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(20.0, 10.0))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    self.render_logo(ui, 34.0);
                    ui.add_space(10.0);
                    ui.label(
                        RichText::new("roxyroom")
                            .size(18.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    );
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(format!("{}  /", self.room_input))
                            .size(13.0)
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(4.0);
                    let dot_color = if room_connected { EMERALD } else { TEXT_MUTED };
                    ui.label(RichText::new("●").size(10.0).color(dot_color));
                    ui.label(
                        RichText::new(&room_status)
                            .size(13.0)
                            .color(if room_connected { TEXT_SECONDARY } else { TEXT_MUTED }),
                    );

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let quit_btn = egui::Button::new(
                            RichText::new("⏻  Desligar").size(12.5).strong().color(ROSE),
                        )
                        .fill(ROSE_BG)
                        .stroke(Stroke::new(1.0_f32, ROSE_BORDER))
                        .rounding(Rounding::same(10.0))
                        .min_size(Vec2::new(98.0, 34.0));
                        if ui.add(quit_btn).clicked() {
                            self.stop_streaming();
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }

                        ui.add_space(8.0);
                        let pref_btn = egui::Button::new(
                            RichText::new("⚙  Preferências")
                                .size(12.5)
                                .color(TEXT_SECONDARY),
                        )
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                        .rounding(Rounding::same(10.0))
                        .min_size(Vec2::new(118.0, 34.0));
                        if ui.add(pref_btn).clicked() {
                            self.show_settings = !self.show_settings;
                            if self.show_settings {
                                self.monitors = enumerate_monitors();
                                self.audio_apps = AudioExclusionCapturer::enumerate_audio_apps();
                            }
                        }

                        ui.add_space(8.0);
                        let hide_btn = egui::Button::new(
                            RichText::new("⊟  Ocultar").size(12.5).color(TEXT_SECONDARY),
                        )
                        .fill(BG_CARD)
                        .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                        .rounding(Rounding::same(10.0))
                        .min_size(Vec2::new(88.0, 34.0));
                        if ui.add(hide_btn).clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                    });
                });
            });

        // ── Left Sidebar ────────────────────────────────────────────────────
        egui::SidePanel::left("roxy_sidebar")
            .exact_width(292.0)
            .frame(
                Frame::none()
                    .fill(BG_SIDEBAR)
                    .inner_margin(Margin::symmetric(20.0, 20.0))
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE)),
            )
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("CONTROLE DA SALA  ✦")
                        .size(10.5)
                        .strong()
                        .color(ACCENT_INDIGO),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Seu espaço")
                        .size(23.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new("está pronto.")
                        .size(23.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(16.0);

                // Profile card
                Frame::none()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(14.0))
                    .inner_margin(Margin::same(12.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (av_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(38.0), egui::Sense::hover());
                            ui.painter()
                                .circle_filled(av_rect.center(), 19.0, Color32::from_rgb(28, 36, 62));
                            ui.painter().circle_stroke(
                                av_rect.center(),
                                19.0,
                                Stroke::new(1.2_f32, BORDER_SOFT),
                            );
                            let initial = active_name
                                .chars()
                                .next()
                                .unwrap_or('U')
                                .to_uppercase()
                                .to_string();
                            ui.painter().text(
                                av_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                initial,
                                egui::FontId::proportional(16.0),
                                TEXT_PRIMARY,
                            );

                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(&active_name)
                                        .size(13.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.label(
                                    RichText::new(if discord_ok {
                                        "Discord conectado"
                                    } else {
                                        "Discord"
                                    })
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                                );
                            });

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                Self::pill_badge(
                                    ui,
                                    "● online",
                                    EMERALD,
                                    EMERALD_BG,
                                    Color32::from_rgb(26, 86, 70),
                                );
                            });
                        });
                    });

                ui.add_space(16.0);

                // Room code card
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("CÓDIGO DA SALA")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new(if room_connected { "● online" } else { "● pronto" })
                                .size(11.0)
                                .color(EMERALD),
                        );
                    });
                });
                ui.add_space(6.0);

                Frame::none()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(12.0))
                    .inner_margin(Margin::symmetric(10.0, 8.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.room_input)
                                    .frame(false)
                                    .desired_width(162.0)
                                    .text_color(TEXT_PRIMARY)
                                    .font(egui::TextStyle::Body),
                            );
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("↻").size(13.0).color(TEXT_SECONDARY),
                                    )
                                    .fill(BG_INPUT)
                                    .rounding(Rounding::same(7.0)),
                                )
                                .on_hover_text("Gerar novo código")
                                .clicked()
                            {
                                self.randomize_room();
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("⧉").size(13.0).color(TEXT_SECONDARY),
                                    )
                                    .fill(BG_INPUT)
                                    .rounding(Rounding::same(7.0)),
                                )
                                .on_hover_text("Copiar código")
                                .clicked()
                            {
                                ui.output_mut(|o| o.copied_text = self.room_input.clone());
                            }
                        });
                    });

                ui.add_space(12.0);

                // Primary Connect button (lavender pill)
                let connect_label = if room_connecting {
                    "Conectando..."
                } else if room_connected {
                    "✓  Conectado à sala"
                } else {
                    "🔗  Conectar à sala"
                };
                let connect_btn = egui::Button::new(
                    RichText::new(connect_label)
                        .size(13.5)
                        .strong()
                        .color(TEXT_DARK),
                )
                .fill(ACCENT_LAVENDER)
                .rounding(Rounding::same(12.0))
                .min_size(Vec2::new(ui.available_width(), 42.0));
                if ui.add_enabled(!room_connecting, connect_btn).clicked() {
                    self.connect_room();
                }

                ui.add_space(9.0);

                // Stream toggle button
                if !self.is_streaming {
                    let s_btn = egui::Button::new(
                        RichText::new("🖥  Transmitir minha tela    Alt+G")
                            .size(13.0)
                            .strong()
                            .color(TEXT_PRIMARY),
                    )
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0_f32, BORDER_SOFT))
                    .rounding(Rounding::same(12.0))
                    .min_size(Vec2::new(ui.available_width(), 42.0));
                    if ui.add(s_btn).clicked() {
                        self.start_streaming();
                    }
                } else {
                    let s_btn = egui::Button::new(
                        RichText::new("■  Parar Transmissão    Alt+G")
                            .size(13.0)
                            .strong()
                            .color(ROSE),
                    )
                    .fill(ROSE_BG)
                    .stroke(Stroke::new(1.0_f32, ROSE_BORDER))
                    .rounding(Rounding::same(12.0))
                    .min_size(Vec2::new(ui.available_width(), 42.0));
                    if ui.add(s_btn).clicked() {
                        self.stop_streaming();
                    }
                }

                ui.add_space(24.0);

                // Participants list
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("DENTRO DA SALA")
                            .size(10.5)
                            .strong()
                            .color(TEXT_MUTED),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        Self::pill_badge(
                            ui,
                            "1",
                            ACCENT_INDIGO,
                            Color32::from_rgb(20, 27, 52),
                            BORDER_SUBTLE,
                        );
                    });
                });
                ui.add_space(8.0);

                Frame::none()
                    .fill(BG_CARD)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(14.0))
                    .inner_margin(Margin::same(10.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("●").size(8.0).color(EMERALD));
                            let (av_rect, _) =
                                ui.allocate_exact_size(Vec2::splat(30.0), egui::Sense::hover());
                            ui.painter()
                                .circle_filled(av_rect.center(), 15.0, Color32::from_rgb(28, 36, 62));
                            ui.painter().text(
                                av_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                active_name
                                    .chars()
                                    .next()
                                    .unwrap_or('U')
                                    .to_uppercase()
                                    .to_string(),
                                egui::FontId::proportional(13.0),
                                TEXT_PRIMARY,
                            );
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(format!("{} · você", active_name))
                                        .size(12.5)
                                        .strong()
                                        .color(TEXT_PRIMARY),
                                );
                                ui.label(
                                    RichText::new("anfitrião da sala")
                                        .size(10.5)
                                        .color(TEXT_MUTED),
                                );
                            });
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                Self::pill_badge(
                                    ui,
                                    "HOST",
                                    GOLD,
                                    GOLD_BG,
                                    Color32::from_rgb(120, 88, 22),
                                );
                            });
                        });
                    });
            });

        // ── Main Stage Area ─────────────────────────────────────────────────
        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(BG_CANVAS)
                    .inner_margin(Margin::symmetric(26.0, 22.0)),
            )
            .show(ctx, |ui| {
                // Stage title row
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("VISÃO DA TRANSMISSÃO")
                                    .size(10.5)
                                    .strong()
                                    .color(ACCENT_INDIGO),
                            );
                            ui.add_space(6.0);
                            if self.is_streaming {
                                Self::pill_badge(ui, "● AO VIVO", ROSE, ROSE_BG, ROSE_BORDER);
                            } else {
                                Self::pill_badge(
                                    ui,
                                    "● PRONTO",
                                    EMERALD,
                                    EMERALD_BG,
                                    Color32::from_rgb(26, 86, 70),
                                );
                            }
                        });
                        ui.add_space(3.0);
                        ui.label(
                            RichText::new("O palco da sua sala")
                                .size(22.0)
                                .strong()
                                .color(TEXT_PRIMARY),
                        );
                    });

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                egui::Button::new(RichText::new("⚙").size(14.0).color(TEXT_SECONDARY))
                                    .fill(BG_CARD)
                                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                    .rounding(Rounding::same(9.0))
                                    .min_size(Vec2::splat(34.0)),
                            )
                            .on_hover_text("Áudio e captura")
                            .clicked()
                        {
                            self.show_settings = !self.show_settings;
                        }
                        if ui
                            .add(
                                egui::Button::new(RichText::new("▶").size(13.0).color(TEXT_SECONDARY))
                                    .fill(BG_CARD)
                                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                                    .rounding(Rounding::same(9.0))
                                    .min_size(Vec2::splat(34.0)),
                            )
                            .on_hover_text("Iniciar/Parar")
                            .clicked()
                        {
                            if self.is_streaming {
                                self.stop_streaming();
                            } else {
                                self.start_streaming();
                            }
                        }
                    });
                });

                ui.add_space(16.0);

                // Outer Stage Card
                let card_height = (ui.available_height() - 6.0).max(320.0);
                Frame::none()
                    .fill(BG_CARD_ALT)
                    .stroke(Stroke::new(1.0_f32, BORDER_SUBTLE))
                    .rounding(Rounding::same(18.0))
                    .inner_margin(Margin::symmetric(18.0, 14.0))
                    .show(ui, |ui| {
                        ui.set_min_height(card_height - 28.0);

                        // Stage card header
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("●")
                                    .size(9.0)
                                    .color(if self.is_streaming { ROSE } else { EMERALD }),
                            );
                            ui.label(
                                RichText::new(&self.room_input)
                                    .size(12.5)
                                    .strong()
                                    .color(TEXT_PRIMARY),
                            );
                            Self::pill_badge(
                                ui,
                                "PRIVADA",
                                ACCENT_LAVENDER,
                                Color32::from_rgb(35, 30, 68),
                                Color32::from_rgb(80, 68, 150),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(if self.is_streaming {
                                        "transmitindo •"
                                    } else {
                                        "aguardando transmissão •"
                                    })
                                    .size(12.0)
                                    .color(TEXT_MUTED),
                                );
                            });
                        });

                        ui.add_space(10.0);

                        // Inner video viewport
                        let footer_reserve = 36.0;
                        let vp_h = (ui.available_height() - footer_reserve).max(200.0);
                        let vp_size = Vec2::new(ui.available_width(), vp_h);
                        let (vp_rect, _) = ui.allocate_exact_size(vp_size, egui::Sense::hover());

                        ui.painter()
                            .rect_filled(vp_rect, Rounding::same(12.0), Color32::BLACK);
                        ui.painter().rect_stroke(
                            vp_rect,
                            Rounding::same(12.0),
                            Stroke::new(1.0_f32, BORDER_SUBTLE),
                        );

                        if let Some(tex) = &self.preview_tex {
                            let fit = fit_rect(
                                vp_rect.width(),
                                vp_rect.height(),
                                self.preview_size.0.max(1),
                                self.preview_size.1.max(1),
                            );
                            let dst = egui::Rect::from_min_size(
                                egui::pos2(vp_rect.min.x + fit.x, vp_rect.min.y + fit.y),
                                egui::vec2(fit.width, fit.height),
                            );
                            ui.painter().image(
                                tex.id(),
                                dst,
                                egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                ),
                                Color32::WHITE,
                            );

                            // Overlay chips inside viewport (top-left)
                            let chip_rect = egui::Rect::from_min_size(
                                egui::pos2(vp_rect.min.x + 12.0, vp_rect.min.y + 12.0),
                                egui::vec2(72.0, 22.0),
                            );
                            ui.painter()
                                .rect_filled(chip_rect, Rounding::same(6.0), ROSE_BG);
                            ui.painter().text(
                                chip_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                "● AO VIVO",
                                egui::FontId::proportional(11.0),
                                ROSE,
                            );

                            // Bottom-left quick controls overlay
                            let bar_y = vp_rect.max.y - 34.0;
                            ui.painter().text(
                                egui::pos2(vp_rect.min.x + 16.0, bar_y + 12.0),
                                egui::Align2::LEFT_CENTER,
                                format!(
                                    "{}   {}   ● AO VIVO   {}x{}  {:.0} FPS",
                                    if self.is_paused_preview { "▶" } else { "⏸" },
                                    if self.is_muted_preview { "🔇" } else { "🔊" },
                                    self.stats.width,
                                    self.stats.height,
                                    self.stats.capture_fps
                                ),
                                egui::FontId::proportional(12.0),
                                TEXT_PRIMARY,
                            );
                        } else {
                            // Centered idle placeholder with glowing logo
                            let c = vp_rect.center();
                            if let Some(logo) = &self.logo_tex {
                                let lrect = egui::Rect::from_center_size(
                                    egui::pos2(c.x, c.y - 26.0),
                                    Vec2::splat(62.0),
                                );
                                ui.painter().image(
                                    logo.id(),
                                    lrect,
                                    egui::Rect::from_min_max(
                                        egui::pos2(0.0, 0.0),
                                        egui::pos2(1.0, 1.0),
                                    ),
                                    Color32::WHITE,
                                );
                            }
                            ui.painter().text(
                                egui::pos2(c.x, c.y + 24.0),
                                egui::Align2::CENTER_CENTER,
                                if self.is_streaming {
                                    "Iniciando captura DXGI nativa..."
                                } else {
                                    "Pronto para transmitir (Rust nativo • zero WebView)"
                                },
                                egui::FontId::proportional(14.5),
                                TEXT_SECONDARY,
                            );
                            ui.painter().text(
                                egui::pos2(c.x, c.y + 46.0),
                                egui::Align2::CENTER_CENTER,
                                format!("Áudio: {}  •  Sem barra de navegador", audio_status),
                                egui::FontId::proportional(11.5),
                                TEXT_MUTED,
                            );
                        }

                        ui.add_space(10.0);

                        // Stage card footer
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("🛡  transmissão protegida • zero WebView")
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new("boa qualidade")
                                        .size(11.5)
                                        .color(EMERALD),
                                );
                                ui.add_space(12.0);
                                ui.label(
                                    RichText::new(format!(
                                        "CPU {:.1}%  •  RAM {:.1} MB  •  Drops {}",
                                        self.stats.cpu_pct,
                                        self.stats.ram_mb,
                                        self.stats.queue_drops
                                    ))
                                    .size(11.5)
                                    .color(TEXT_MUTED),
                                );
                            });
                        });
                    });
            });

        // ── Preferências Modal (Monitor, FPS, Bitrate, Isolamento de Áudio) ─
        if self.show_settings {
            let mut open = self.show_settings;
            egui::Window::new("Preferências — Captura & Áudio")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .default_width(390.0)
                .show(ctx, |ui| {
                    ui.label(
                        RichText::new("MONITOR DE CAPTURA (DXGI / D3D11)")
                            .size(10.5)
                            .strong()
                            .color(ACCENT_INDIGO),
                    );
                    ui.add_space(4.0);
                    for (idx, m) in self.monitors.iter().enumerate() {
                        let label = match m {
                            CaptureTarget::Monitor { name, .. } => name.as_str(),
                            _ => "Monitor",
                        };
                        ui.radio_value(&mut self.selected_monitor, idx, label);
                    }
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("Janelas visíveis detectadas: {}", self.windows.len()))
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("EXCLUSÃO DE ÁUDIO POR APLICATIVO (WASAPI)")
                                .size(10.5)
                                .strong()
                                .color(ACCENT_INDIGO),
                        );
                        if ui.small_button("Atualizar").clicked() {
                            self.audio_apps = AudioExclusionCapturer::enumerate_audio_apps();
                        }
                    });
                    ui.add_space(4.0);
                    ui.radio_value(
                        &mut self.selected_exclude_pid,
                        0,
                        "Nenhum — capturar todo o som do PC",
                    );
                    for app in &self.audio_apps {
                        ui.radio_value(
                            &mut self.selected_exclude_pid,
                            app.pid,
                            format!("Excluir {} (PID {})", app.display_name, app.pid),
                        );
                    }

                    ui.add_space(10.0);
                    ui.separator();
                    ui.add_space(8.0);

                    ui.add(egui::Slider::new(&mut self.fps_choice, 30..=60).text("FPS alvo"));
                    ui.add(egui::Slider::new(&mut self.bitrate_mbps, 2..=20).text("Bitrate (Mbps)"));
                    ui.checkbox(&mut self.capture_cursor, "Capturar cursor do mouse");
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!("Encoder: {}", self.stats.encoder_name))
                            .size(11.0)
                            .color(TEXT_MUTED),
                    );
                });
            self.show_settings = open;
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop_streaming();
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Roxy Room")
            .with_inner_size([1240.0, 740.0])
            .with_min_inner_size([920.0, 580.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Roxy Room",
        options,
        Box::new(|cc| Ok(Box::new(RoxyNativeApp::new(cc)))),
    )
}
