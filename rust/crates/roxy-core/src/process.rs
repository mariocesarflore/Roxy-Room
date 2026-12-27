//! Windows process tree discovery and root PID resolution.
//!
//! Used by WASAPI Process Loopback exclusion so that excluding a PID (e.g. a Discord
//! renderer/audio child process) excludes the *entire* process tree starting at the root.

use crate::logging::audio_log;

pub const DISCORD_EXE_CANDIDATES: &[&str] = &[
    "Discord.exe",
    "DiscordPTB.exe",
    "DiscordCanary.exe",
    "Vesktop.exe",
];

/// Returns the root PID for a running Discord variant, or `0` if none is running.
pub fn find_discord_root_pid() -> u32 {
    for name in DISCORD_EXE_CANDIDATES {
        let pid = find_process_id(name);
        if pid > 0 {
            return get_root_process_id(pid);
        }
    }
    0
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::Foundation::{CloseHandle, MAX_PATH};
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_FORMAT,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    fn utf16_z_to_string(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        OsString::from_wide(&buf[..end])
            .to_string_lossy()
            .into_owned()
    }

    struct HandleGuard(windows::Win32::Foundation::HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn snapshot_processes() -> Vec<(u32, u32, String)> {
        let mut procs = Vec::with_capacity(256);
        unsafe {
            let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                return procs;
            };
            let _guard = HandleGuard(snap);

            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };

            if Process32FirstW(snap, &mut entry).is_ok() {
                loop {
                    let exe = utf16_z_to_string(&entry.szExeFile);
                    procs.push((entry.th32ProcessID, entry.th32ParentProcessID, exe));
                    if Process32NextW(snap, &mut entry).is_err() {
                        break;
                    }
                }
            }
        }
        procs
    }

    pub fn find_process_id(process_name: &str) -> u32 {
        let procs = snapshot_processes();
        let target_lower = process_name.to_ascii_lowercase();
        let matches: Vec<(u32, u32)> = procs
            .iter()
            .filter(|(_, _, exe)| exe.to_ascii_lowercase() == target_lower)
            .map(|(pid, ppid, _)| (*pid, *ppid))
            .collect();

        if matches.is_empty() {
            return 0;
        }

        // Root process: its parent is not another process with the same exe name
        for &(pid, ppid) in &matches {
            let parent_is_match = matches.iter().any(|&(other_pid, _)| other_pid == ppid);
            if !parent_is_match {
                audio_log(&format!(
                    "[Process] Processo raiz de {} encontrado: PID {}",
                    process_name, pid
                ));
                return pid;
            }
        }

        matches[0].0
    }

    pub fn get_root_process_id(pid: u32) -> u32 {
        if pid == 0 {
            return 0;
        }

        let procs = snapshot_processes();
        let Some((_, _, target_exe)) = procs.iter().find(|(p, _, _)| *p == pid) else {
            return pid;
        };
        let target_lower = target_exe.to_ascii_lowercase();

        let mut current = pid;
        let mut visited = vec![current];
        for _ in 0..32 {
            let Some(&(_, ppid, _)) = procs.iter().find(|(p, _, _)| *p == current) else {
                break;
            };
            if ppid == current || visited.contains(&ppid) {
                break;
            }
            let parent_same_exe = procs
                .iter()
                .any(|(p, _, exe)| *p == ppid && exe.to_ascii_lowercase() == target_lower);
            if !parent_same_exe {
                break;
            }
            current = ppid;
            visited.push(current);
        }

        if current != pid {
            audio_log(&format!(
                "[Process] PID fornecido {} -> PID raiz resolvido {} ({})",
                pid, current, target_exe
            ));
        }
        current
    }

    pub fn get_process_exe_name(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
            let _guard = HandleGuard(handle);
            let mut buf = [0u16; MAX_PATH as usize];
            let mut size = buf.len() as u32;
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_FORMAT(0),
                windows::core::PWSTR(buf.as_mut_ptr()),
                &mut size,
            )
            .ok()?;
            let full = utf16_z_to_string(&buf[..size as usize]);
            full.rsplit(['\\', '/']).next().map(|s| s.to_string())
        }
    }
}

#[cfg(windows)]
pub use win::{find_process_id, get_process_exe_name, get_root_process_id};

#[cfg(not(windows))]
pub fn find_process_id(_process_name: &str) -> u32 {
    0
}

#[cfg(not(windows))]
pub fn get_root_process_id(pid: u32) -> u32 {
    pid
}

#[cfg(not(windows))]
pub fn get_process_exe_name(_pid: u32) -> Option<String> {
    None
}
