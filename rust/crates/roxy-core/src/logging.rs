use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_LOCK: Mutex<()> = Mutex::new(());
const MAX_LOG_BYTES: u64 = 1024 * 1024; // 1 MB rotation limit

/// Returns `%TEMP%\RoxyRoom_audio.log`.
pub fn audio_log_path() -> PathBuf {
    std::env::temp_dir().join("RoxyRoom_audio.log")
}

/// Rotates `%TEMP%\RoxyRoom_audio.log` if it exceeds 1 MB.
pub fn rotate_audio_log() {
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = audio_log_path();
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() > MAX_LOG_BYTES {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Appends a timestamped UTF-8 line to `%TEMP%\RoxyRoom_audio.log`.
pub fn audio_log(msg: &str) {
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = audio_log_path();
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) else {
        return;
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() % 86_400;
    let h = secs / 3_600;
    let m = (secs % 3_600) / 60;
    let s = secs % 60;
    let ms = now.subsec_millis();

    let _ = writeln!(file, "[{:02}:{:02}:{:02}.{:03}] {}", h, m, s, ms, msg);
}
