use std::fs::File;
use std::io::Write;
use std::sync::{Mutex, OnceLock};

static LOG_FILE: OnceLock<Mutex<Option<File>>> = OnceLock::new();

pub fn init() {
    let dir = crate::config::app_dir();
    let _ = std::fs::create_dir_all(&dir);
    let file = File::create(dir.join("rec.log")).ok();
    let _ = LOG_FILE.set(Mutex::new(file));
}

pub fn write(msg: &str) {
    let line = format!("[{}] {msg}", chrono::Local::now().format("%H:%M:%S%.3f"));
    eprintln!("{line}");
    if let Some(lock) = LOG_FILE.get() {
        if let Ok(mut guard) = lock.lock() {
            if let Some(f) = guard.as_mut() {
                let _ = writeln!(f, "{line}");
            }
        }
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(&format!($($arg)*)) };
}
