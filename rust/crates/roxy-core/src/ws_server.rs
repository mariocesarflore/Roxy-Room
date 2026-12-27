//! Async Tokio HTTP + WebSocket server on `127.0.0.1:<port>` (default 8085).
//!
//! Handles:
//! 1. **WebSocket upgrade** (`ws://127.0.0.1:8085`): broadcasts guaranteed 48 kHz stereo `f32` PCM
//!    using the Roxy 8-byte `'A'` binary header.
//! 2. **HTTP `GET /discord/callback`**: serves the Discord OAuth2 callback page that extracts
//!    `#access_token=...` / `?code=...` and relays it via `POST /discord/token-relay`.
//! 3. **HTTP `POST /discord/token-relay`**: invokes the registered `OAuthCallback` so the
//!    desktop app connects the user's Discord account seamlessly.

use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Builder, Runtime};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;

const BROADCAST_CAPACITY: usize = 64;

pub type OAuthCallback = Arc<dyn Fn(String) + Send + Sync + 'static>;

const DISCORD_CALLBACK_HTML: &str = r#"<!DOCTYPE html>
<html lang="pt-BR">
<head>
<meta charset="UTF-8">
<title>Roxy Room • Discord OAuth2</title>
<style>
  body { margin:0; background:#060911; color:#f8fafc; font-family:'Segoe UI',system-ui,sans-serif; display:flex; align-items:center; justify-content:center; height:100vh; }
  .card { background:#0b1020; border:1px solid rgba(129,140,248,0.35); border-radius:16px; padding:28px 32px; text-align:center; max-width:420px; box-shadow:0 20px 60px rgba(0,0,0,0.7); }
  h2 { margin:0 0 8px; font-size:1.25rem; }
  p { margin:0; color:#94a3b8; font-size:0.9rem; line-height:1.5; }
  .ok { color:#34d399; }
  .err { color:#fb7185; }
</style>
</head>
<body>
<div class="card">
  <h2 id="title">Finalizando conexão...</h2>
  <p id="desc">Retornando os dados para o Roxy Room.</p>
</div>
<script>
(function() {
  const qs = new URLSearchParams(window.location.search);
  const hs = new URLSearchParams(window.location.hash.replace(/^#/, ''));
  const payload = {
    code: qs.get('code') || hs.get('code') || '',
    state: qs.get('state') || hs.get('state') || '',
    error: qs.get('error') || hs.get('error') || '',
    error_description: qs.get('error_description') || hs.get('error_description') || '',
    access_token: hs.get('access_token') || '',
    token_type: hs.get('token_type') || '',
    expires_in: hs.get('expires_in') || '',
    scope: hs.get('scope') || ''
  };
  fetch('/discord/token-relay', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(payload)
  }).then(() => {
    const t = document.getElementById('title');
    const d = document.getElementById('desc');
    if (payload.error) {
      t.textContent = 'Autorização cancelada';
      t.className = 'err';
      d.textContent = payload.error_description || payload.error;
    } else {
      t.textContent = 'Discord conectado ao Roxy Room!';
      t.className = 'ok';
      d.textContent = 'Você já pode fechar esta aba e voltar para o aplicativo.';
      setTimeout(() => { try { window.close(); } catch (e) {} }, 1200);
    }
  }).catch(() => {
    const t = document.getElementById('title');
    const d = document.getElementById('desc');
    t.textContent = 'Erro ao enviar resposta ao app';
    t.className = 'err';
    d.textContent = 'Mantenha o Roxy Room aberto e tente novamente.';
  });
})();
</script>
</body>
</html>"#;

pub struct AudioWsServer {
    port: u16,
    tx: broadcast::Sender<Vec<u8>>,
    running: Arc<AtomicBool>,
    oauth_cb: Arc<Mutex<Option<OAuthCallback>>>,
    runtime: Option<Runtime>,
}

impl AudioWsServer {
    /// Binds and starts the HTTP + WebSocket server on `127.0.0.1:<port>`.
    pub fn start(port: u16) -> Result<Self, String> {
        let rt = Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("roxy-ws")
            .enable_all()
            .build()
            .map_err(|e| format!("Falha ao iniciar runtime Tokio: {}", e))?;

        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let listener = rt
            .block_on(TcpListener::bind(addr))
            .map_err(|e| format!("Falha ao abrir porta {}: {}", port, e))?;
        let actual_port = listener.local_addr().map(|a| a.port()).unwrap_or(port);

        let (tx, _rx) = broadcast::channel::<Vec<u8>>(BROADCAST_CAPACITY);
        let running = Arc::new(AtomicBool::new(true));
        let oauth_cb: Arc<Mutex<Option<OAuthCallback>>> = Arc::new(Mutex::new(None));

        let accept_tx = tx.clone();
        let accept_running = Arc::clone(&running);
        let accept_oauth = Arc::clone(&oauth_cb);

        rt.spawn(async move {
            while accept_running.load(Ordering::Acquire) {
                match listener.accept().await {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nodelay(true);
                        let tx_c = accept_tx.clone();
                        let run_c = Arc::clone(&accept_running);
                        let oauth_c = Arc::clone(&accept_oauth);
                        tokio::spawn(async move {
                            handle_connection(stream, tx_c, run_c, oauth_c).await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    }
                }
            }
        });

        Ok(Self {
            port: actual_port,
            tx,
            running,
            oauth_cb,
            runtime: Some(rt),
        })
    }

    pub fn set_discord_oauth_callback(&self, cb: OAuthCallback) {
        if let Ok(mut guard) = self.oauth_cb.lock() {
            *guard = Some(cb);
        }
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Broadcasts interleaved `f32` PCM samples with the Roxy 8-byte `'A'` header.
    /// Zero allocations when no WebSocket clients are connected.
    pub fn broadcast_audio(&self, samples: &[f32], sample_rate: u32, channels: u16) {
        if samples.is_empty() || self.tx.receiver_count() == 0 {
            return;
        }

        let pcm_bytes = samples.len() * 4;
        let mut frame = Vec::with_capacity(8 + pcm_bytes);
        frame.push(b'A');
        frame.push(0);
        frame.extend_from_slice(&sample_rate.to_be_bytes());
        frame.extend_from_slice(&channels.to_be_bytes());
        for &s in samples {
            frame.extend_from_slice(&s.to_le_bytes());
        }

        let _ = self.tx.send(frame);
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_background();
        }
    }
}

impl Drop for AudioWsServer {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    tx: broadcast::Sender<Vec<u8>>,
    running: Arc<AtomicBool>,
    oauth_cb: Arc<Mutex<Option<OAuthCallback>>>,
) {
    // Peek request headers to distinguish WebSocket upgrades from Discord OAuth2 HTTP callbacks
    let mut peek_buf = [0u8; 4096];
    let n = match stream.peek(&mut peek_buf).await {
        Ok(n) if n > 0 => n,
        _ => return,
    };
    let head_lower = String::from_utf8_lossy(&peek_buf[..n]).to_ascii_lowercase();

    if head_lower.contains("upgrade: websocket") {
        let Ok(ws_stream) = tokio_tungstenite::accept_async(stream).await else {
            return;
        };
        let mut rx = tx.subscribe();
        let (mut write, mut read) = ws_stream.split();

        loop {
            if !running.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                biased;
                pkt = rx.recv() => {
                    match pkt {
                        Ok(bytes) => {
                            if write.send(Message::Binary(bytes)).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                incoming = read.next() => {
                    match incoming {
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Err(_)) => break,
                        Some(Ok(Message::Ping(p))) => {
                            let _ = write.send(Message::Pong(p)).await;
                        }
                        _ => {}
                    }
                }
            }
        }
        let _ = write.close().await;
        return;
    }

    // Plain HTTP request (Discord OAuth2 callback / token relay)
    let mut req_buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        let read_n = match stream.read(&mut tmp).await {
            Ok(n) if n > 0 => n,
            _ => return,
        };
        req_buf.extend_from_slice(&tmp[..read_n]);
        if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos;
            break;
        }
        if req_buf.len() > 32 * 1024 {
            return;
        }
    }

    let header_str = String::from_utf8_lossy(&req_buf[..header_end]).to_string();
    let first_line = header_str.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("/");
    let path = raw_target.split('?').next().unwrap_or("/");

    if path == "/discord/callback" {
        let body = DISCORD_CALLBACK_HTML.as_bytes();
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.write_all(body).await;
        let _ = stream.flush().await;
        return;
    }

    if path == "/discord/token-relay" {
        if method == "OPTIONS" {
            let opt = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(opt.as_bytes()).await;
            let _ = stream.flush().await;
            return;
        }

        // Parse Content-Length to make sure we read the entire JSON body
        let content_len = header_str
            .lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("content-length:") {
                    line.split(':').nth(1)?.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0)
            .min(64 * 1024);

        let body_start = header_end + 4;
        while req_buf.len() < body_start + content_len {
            match stream.read(&mut tmp).await {
                Ok(n) if n > 0 => req_buf.extend_from_slice(&tmp[..n]),
                _ => break,
            }
        }
        let body_slice = &req_buf[body_start..req_buf.len().min(body_start + content_len)];
        let body_str = String::from_utf8_lossy(body_slice).to_string();

        if !body_str.is_empty() {
            if let Ok(guard) = oauth_cb.lock() {
                if let Some(cb) = &*guard {
                    cb(body_str);
                }
            }
        }

        let ok = br#"{"ok":true}"#;
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
            ok.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.write_all(ok).await;
        let _ = stream.flush().await;
        return;
    }

    let not_found = b"Not Found";
    let resp = format!(
        "HTTP/1.1 404 Not Found\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        not_found.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.write_all(not_found).await;
    let _ = stream.flush().await;
}
