//! Native Windows Discord IPC connector (`\\.\pipe\discord-ipc-0..9`).
//!
//! Preserves Roxy Room's native Discord connection without requiring Vencord:
//! - Detects whether Discord desktop client is running via its local IPC named pipe
//! - Sends standard Discord RPC handshake (opcode 0) to retrieve the connected user info

use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{Read, Write};

#[derive(Debug, Clone, Default)]
pub struct DiscordStatus {
    pub connected: bool,
    pub username: String,
    pub pipe_name: String,
}

/// Probes `\\.\pipe\discord-ipc-0..9` and returns connection status.
/// Never panics or blocks long if Discord is closed.
pub fn probe_discord_ipc(client_id: &str) -> DiscordStatus {
    #[cfg(windows)]
    {
        for i in 0..10 {
            let pipe_path = format!(r"\\.\pipe\discord-ipc-{}", i);
            let Ok(mut pipe) = OpenOptions::new().read(true).write(true).open(&pipe_path) else {
                continue;
            };

            let payload = json!({
                "v": 1,
                "client_id": client_id,
            })
            .to_string();
            let bytes = payload.as_bytes();
            let mut frame = Vec::with_capacity(8 + bytes.len());
            frame.extend_from_slice(&0u32.to_le_bytes()); // opcode 0 = HANDSHAKE
            frame.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            frame.extend_from_slice(bytes);

            if pipe.write_all(&frame).is_err() {
                continue;
            }
            let _ = pipe.flush();

            let mut hdr = [0u8; 8];
            if pipe.read_exact(&mut hdr).is_err() {
                return DiscordStatus {
                    connected: true,
                    username: String::new(),
                    pipe_name: pipe_path,
                };
            }
            let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
            if len > 0 && len <= 65_536 {
                let mut body = vec![0u8; len];
                if pipe.read_exact(&mut body).is_ok() {
                    if let Ok(val) = serde_json::from_slice::<Value>(&body) {
                        let username = val
                            .pointer("/data/user/global_name")
                            .or_else(|| val.pointer("/data/user/username"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        return DiscordStatus {
                            connected: true,
                            username,
                            pipe_name: pipe_path,
                        };
                    }
                }
            }

            return DiscordStatus {
                connected: true,
                username: String::new(),
                pipe_name: pipe_path,
            };
        }
        DiscordStatus::default()
    }
    #[cfg(not(windows))]
    {
        let _ = client_id;
        DiscordStatus::default()
    }
}

/// Calls Discord REST API v10 using the user's OAuth2 access token to fetch
/// `@me`, `@me/guilds?with_counts=true`, and `@me/connections`.
/// Returns the exact JSON payload expected by `web/discord.js` (`discordApiProfile`).
pub fn fetch_discord_api_profile(access_token: &str) -> Value {
    let auth = format!("Bearer {}", access_token.trim());

    let fetch_json = |url: &str| -> (u16, Value) {
        match ureq::get(url)
            .set("Authorization", &auth)
            .set("User-Agent", "RoxyRoom/2.0")
            .call()
        {
            Ok(resp) => {
                let status = resp.status();
                let val = resp.into_json::<Value>().unwrap_or(Value::Null);
                (status, val)
            }
            Err(ureq::Error::Status(code, resp)) => {
                let val = resp.into_json::<Value>().unwrap_or(Value::Null);
                (code, val)
            }
            Err(_) => (0, Value::Null),
        }
    };

    let (user_status, user) = fetch_json("https://discord.com/api/v10/users/@me");
    let (guilds_status, guilds) = if user_status == 200 {
        fetch_json("https://discord.com/api/v10/users/@me/guilds?with_counts=true")
    } else {
        (0, Value::Array(vec![]))
    };
    let (conns_status, connections) = if user_status == 200 {
        fetch_json("https://discord.com/api/v10/users/@me/connections")
    } else {
        (0, Value::Array(vec![]))
    };

    json!({
        "type": "discordApiProfile",
        "userStatus": user_status,
        "user": user,
        "guilds": if guilds_status == 200 && guilds.is_array() { guilds } else { json!([]) },
        "connections": if conns_status == 200 && connections.is_array() { connections } else { json!([]) }
    })
}
