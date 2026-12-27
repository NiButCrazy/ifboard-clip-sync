use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 256 * 1024;

static LOGGER: OnceLock<Logger> = OnceLock::new();

pub struct Logger {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Logger {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn init_default() -> &'static Self {
        LOGGER.get_or_init(|| Self::new(default_log_path()))
    }

    pub fn global() -> &'static Self {
        LOGGER.get_or_init(|| Self::new(default_log_path()))
    }

    pub fn write_line(&self, msg: &str) {
        let Ok(_guard) = self.lock.lock() else { return };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(meta) = fs::metadata(&self.path) {
            if meta.len() > MAX_LOG_BYTES {
                let _ = fs::remove_file(&self.path);
            }
        }
        let line = format!("{}  {}\r\n", chrono::Local::now().format("%m-%d %H:%M:%S"), msg);
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = f.write_all(line.as_bytes());
        }
    }
}

pub fn default_log_path() -> PathBuf {
    if let Some(dir) = dirs::data_local_dir() {
        return dir.join("Ifboard").join("clipsync.log");
    }
    Path::new("clipsync.log").to_path_buf()
}

pub fn log(msg: impl AsRef<str>) {
    Logger::global().write_line(msg.as_ref());
}
