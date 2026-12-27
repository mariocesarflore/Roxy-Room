//! RoxyAudioHelper (Rust) — Echo-free WASAPI Process Loopback helper for Vencord/Discord.
//!
//! Preserves 100% compatibility with the C++ helper CLI & stdout/stdin protocol:
//! - `--port <u16>` (default 8095)
//! - `--exclude-pid <u32>` (optional; defaults to auto-detecting Discord root PID)
//! - `--parent-pid <u32>` (optional; exits automatically if parent process terminates)
//! - Outputs `READY <port> <pid>`, `STATUS <state>`, `ERROR <reason>`
//! - Monitors stdin for `'q'` / EOF for clean shutdown
//! - Includes dynamic Discord root PID guardian to survive Discord restarts without echo leaks

use roxy_core::{
    find_discord_root_pid, get_root_process_id, AudioExclusionCapturer, AudioWsServer,
};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn println_flush(line: &str) {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    let _ = writeln!(handle, "{}", line);
    let _ = handle.flush();
}

fn parse_args() -> (u16, u32, u32) {
    let mut port: u16 = 8095;
    let mut exclude_pid: u32 = 0;
    let mut parent_pid: u32 = 0;

    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--port" if i + 1 < args.len() => {
                if let Ok(p) = args[i + 1].parse::<u16>() {
                    port = p;
                }
                i += 1;
            }
            "--exclude-pid" if i + 1 < args.len() => {
                if let Ok(p) = args[i + 1].parse::<u32>() {
                    exclude_pid = p;
                }
                i += 1;
            }
            "--parent-pid" if i + 1 < args.len() => {
                if let Ok(p) = args[i + 1].parse::<u32>() {
                    parent_pid = p;
                }
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }

    (port, exclude_pid, parent_pid)
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
    if pid == 0 {
        return true;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let alive = WaitForSingleObject(h, 0) == WAIT_TIMEOUT;
        let _ = CloseHandle(h);
        alive
    }
}

#[cfg(not(windows))]
fn is_process_alive(_pid: u32) -> bool {
    true
}

fn main() {
    let (requested_port, raw_exclude_pid, parent_pid) = parse_args();

    let exclude_pid = if raw_exclude_pid > 0 {
        get_root_process_id(raw_exclude_pid)
    } else {
        find_discord_root_pid()
    };

    if exclude_pid == 0 {
        println_flush("ERROR NO_DISCORD_PID");
        std::process::exit(2);
    }

    let mut server = match AudioWsServer::start(requested_port) {
        Ok(s) => Arc::new(s),
        Err(_) => {
            println_flush("ERROR SERVER_START_FAILED");
            std::process::exit(3);
        }
    };

    let capturer = Arc::new(AudioExclusionCapturer::new());
    capturer.set_status_callback(Arc::new(|status| {
        println_flush(&format!("STATUS {}", status.as_str()));
    }));

    let ws_for_cb = Arc::clone(&server);
    let audio_cb: roxy_core::audio_capture::AudioDataCallback =
        Arc::new(move |samples, rate, ch| {
            ws_for_cb.broadcast_audio(samples, rate, ch);
        });

    capturer.start_capture(exclude_pid, Arc::clone(&audio_cb));
    println_flush(&format!("READY {} {}", server.port(), exclude_pid));

    let should_exit = Arc::new(AtomicBool::new(false));

    // Watch stdin for 'q' or EOF
    let exit_stdin = Arc::clone(&should_exit);
    thread::spawn(move || {
        let mut buf = [0u8; 16];
        let mut stdin = io::stdin();
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if buf[..n].iter().any(|&b| b == b'q' || b == b'Q') {
                        break;
                    }
                }
            }
        }
        exit_stdin.store(true, Ordering::Release);
    });

    // Dynamic Discord root PID guardian (restarts exclusion automatically if Discord restarts)
    let exit_guard = Arc::clone(&should_exit);
    let cap_guard = Arc::clone(&capturer);
    let ws_guard = Arc::clone(&server);
    let cb_guard = Arc::clone(&audio_cb);
    let auto_discord = raw_exclude_pid == 0;

    let pid_watcher = thread::spawn(move || {
        let mut current = exclude_pid;
        while !exit_guard.load(Ordering::Acquire) {
            for _ in 0..25 {
                if exit_guard.load(Ordering::Acquire) {
                    return;
                }
                thread::sleep(Duration::from_millis(200));
            }
            if !auto_discord {
                continue;
            }
            let resolved = find_discord_root_pid();
            if resolved == 0 || resolved == current {
                continue;
            }

            println_flush("STATUS reconnecting");
            cap_guard.stop_capture();
            if exit_guard.load(Ordering::Acquire) {
                break;
            }
            cap_guard.start_capture(resolved, Arc::clone(&cb_guard));
            current = resolved;
            println_flush(&format!("READY {} {}", ws_guard.port(), resolved));
        }
    });

    // Wait for exit signal or parent termination
    while !should_exit.load(Ordering::Acquire) {
        if parent_pid > 0 && !is_process_alive(parent_pid) {
            should_exit.store(true, Ordering::Release);
            break;
        }
        thread::sleep(Duration::from_millis(150));
    }

    let _ = pid_watcher.join();
    capturer.stop_capture();
    if let Some(s) = Arc::get_mut(&mut server) {
        s.stop();
    }
}
