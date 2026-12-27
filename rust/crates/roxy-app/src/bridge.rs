//! Typed parser for all JS -> Rust commands sent via `window.roxyBridge` / `window.mdpBridge`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeCommand {
    StartStream { exclude_pid: u32 },
    StopStream,
    GetAudioApps,
    GetCaptureSources,
    GetSystemStats,
    DiscordPollLocal,
    DiscordFetchProfile(String),
    DiscordConnectIpc(String),
    StartUpdate(String),
    HideToTray,
    Quit,
    OpenUrl(String),
    OpenFirewall,
    SetHotkey(String),
    DiscordGetServerPort,
    Unknown(String),
}

impl BridgeCommand {
    pub fn parse(raw: &str) -> Self {
        let msg = raw.trim();
        if msg == "startStream" {
            BridgeCommand::StartStream { exclude_pid: 0 }
        } else if let Some(rest) = msg.strip_prefix("startStreamExclude:") {
            let pid = rest.trim().parse::<u32>().unwrap_or(0);
            BridgeCommand::StartStream { exclude_pid: pid }
        } else if msg == "stopStream" {
            BridgeCommand::StopStream
        } else if msg == "getAudioApps" {
            BridgeCommand::GetAudioApps
        } else if msg == "getCaptureSources" {
            BridgeCommand::GetCaptureSources
        } else if msg == "getSystemStats" {
            BridgeCommand::GetSystemStats
        } else if msg == "discord:pollLocal" {
            BridgeCommand::DiscordPollLocal
        } else if let Some(token) = msg.strip_prefix("discord:fetchProfile:") {
            BridgeCommand::DiscordFetchProfile(token.trim().to_string())
        } else if let Some(cid) = msg.strip_prefix("discord:connectIpc:") {
            BridgeCommand::DiscordConnectIpc(cid.trim().to_string())
        } else if let Some(url) = msg.strip_prefix("startUpdate:") {
            BridgeCommand::StartUpdate(url.trim().to_string())
        } else if msg == "hideToTray" || msg == "minimize" {
            BridgeCommand::HideToTray
        } else if msg == "quit" {
            BridgeCommand::Quit
        } else if let Some(url) = msg.strip_prefix("openUrl:") {
            BridgeCommand::OpenUrl(url.trim().to_string())
        } else if msg == "openFirewall" {
            BridgeCommand::OpenFirewall
        } else if let Some(hk) = msg.strip_prefix("setHotkey:") {
            BridgeCommand::SetHotkey(hk.trim().to_string())
        } else if msg == "discord:getServerPort" {
            BridgeCommand::DiscordGetServerPort
        } else {
            BridgeCommand::Unknown(msg.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_audio_exclusion_commands() {
        assert_eq!(
            BridgeCommand::parse("startStream"),
            BridgeCommand::StartStream { exclude_pid: 0 }
        );
        assert_eq!(
            BridgeCommand::parse("startStreamExclude:12345"),
            BridgeCommand::StartStream { exclude_pid: 12345 }
        );
        assert_eq!(BridgeCommand::parse("getAudioApps"), BridgeCommand::GetAudioApps);
        assert_eq!(BridgeCommand::parse("stopStream"), BridgeCommand::StopStream);
    }
}
