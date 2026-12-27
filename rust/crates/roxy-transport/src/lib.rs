//! Native transport client for LiveKit Cloud SFU token acquisition.
//!
//! Uses the deployed Cloudflare Worker endpoint (`https://roxy-room-tokens.mariocesar77866.workers.dev`)
//! so end users never need API secrets or manual backend configuration.

pub mod discord_ipc;
pub use discord_ipc::{fetch_discord_api_profile, probe_discord_ipc, DiscordStatus};

use serde::{Deserialize, Serialize};

pub const DEFAULT_TOKEN_SERVER_URL: &str = "https://roxy-room-tokens.mariocesar77866.workers.dev";

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("Código de sala inválido")]
    InvalidRoom,
    #[error("Erro HTTP ao solicitar token LiveKit: {0}")]
    Http(String),
    #[error("Resposta inválida do servidor de tokens: {0}")]
    InvalidResponse(String),
}

#[derive(Debug, Clone, Serialize)]
pub struct TokenRequest<'a> {
    pub room: &'a str,
    pub identity: &'a str,
    pub name: &'a str,
    pub role: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub token: String,
    pub url: String,
    pub room: String,
    pub identity: String,
    pub name: String,
    #[serde(rename = "canPublish")]
    pub can_publish: bool,
}

/// Sanitizes room codes identically to the web/app client (`A-Z`, `0-9`, `_`, `-`).
pub fn sanitize_room_code(raw: &str) -> String {
    raw.trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(48)
        .collect()
}

/// Requests a LiveKit Cloud JWT from the token backend.
pub fn fetch_livekit_token(
    backend_url: &str,
    room: &str,
    identity: &str,
    name: &str,
    role: &str,
    metadata: Option<serde_json::Value>,
) -> Result<TokenResponse, TransportError> {
    let clean_room = sanitize_room_code(room);
    if clean_room.len() < 2 {
        return Err(TransportError::InvalidRoom);
    }

    let endpoint = format!("{}/api/token", backend_url.trim_end_matches('/'));
    let body = TokenRequest {
        room: &clean_room,
        identity,
        name,
        role,
        metadata,
    };

    let resp = ureq::post(&endpoint)
        .set("Content-Type", "application/json")
        .send_json(&body)
        .map_err(|e| TransportError::Http(e.to_string()))?;

    resp.into_json::<TokenResponse>()
        .map_err(|e| TransportError::InvalidResponse(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_room_codes() {
        assert_eq!(sanitize_room_code("  sala-6863!! "), "SALA-6863");
        assert_eq!(sanitize_room_code("dc_12345"), "DC_12345");
    }
}
