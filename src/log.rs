//! 轻量文件日志：`%APPDATA%\clash-hud\clash-hud.log`，带时间戳，超过 1MB 轮转为 `.old`。

use chrono::Local;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const LOG_FILE_NAME: &str = "clash-hud.log";
pub const MAX_LOG_BYTES: u64 = 1024 * 1024;

static LOG_TARGET: OnceLock<Mutex<PathBuf>> = OnceLock::new();

/// 进程级初始化（main 最开始调用一次）。
pub fn init(path: PathBuf) {
    let _ = LOG_TARGET.set(Mutex::new(path));
}

pub fn info(message: &str) {
    log("INFO", message);
}

pub fn warn(message: &str) {
    log("WARN", message);
}

pub fn error(message: &str) {
    log("ERROR", message);
}

pub fn log(level: &str, message: &str) {
    let Some(target) = LOG_TARGET.get() else {
        return;
    };
    let Ok(path) = target.lock() else {
        return;
    };
    let ts = Local::now().format("%Y-%m-%d %H:%M:%S%.3f");
    let line = format!("[{ts}] {level:<5} {message}");
    write_line(&path, &line);
}

/// 轮转后的归档文件名：`clash-hud.log` → `clash-hud.log.old`。
pub fn old_log_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| LOG_FILE_NAME.to_string());
    path.with_file_name(format!("{name}.old"))
}

/// 追加一行（不含换行符）到指定日志文件；写前检查 1MB 大小并轮转。
pub fn write_line(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_LOG_BYTES {
            let old = old_log_path(path);
            let _ = fs::remove_file(&old);
            let _ = fs::rename(path, &old);
        }
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn temp_file(tag: &str) -> PathBuf {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("clash-hud-log-{}-{}-{}.log", tag, std::process::id(), n))
    }

    #[test]
    fn old_path_appends_old_suffix() {
        let p = PathBuf::from(r"C:\x\clash-hud.log");
        assert_eq!(old_log_path(&p), PathBuf::from(r"C:\x\clash-hud.log.old"));
    }

    #[test]
    fn write_line_appends_and_creates_dir() {
        let dir = std::env::temp_dir().join(format!("clash-hud-logdir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("sub").join("clash-hud.log");
        write_line(&path, "[t1] INFO  hello");
        write_line(&path, "[t2] INFO  world");
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, "[t1] INFO  hello\n[t2] INFO  world\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_when_over_one_megabyte() {
        let path = temp_file("rotate");
        let old = old_log_path(&path);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&old);

        // 构造一个略超 1MB 的文件
        let big = "x".repeat(MAX_LOG_BYTES as usize + 10);
        fs::write(&path, &big).unwrap();
        write_line(&path, "[t] INFO  after rotate");

        assert!(old.exists(), "应生成 .old 轮转文件");
        assert_eq!(fs::metadata(&old).unwrap().len(), big.len() as u64);
        let current = fs::read_to_string(&path).unwrap();
        assert_eq!(current, "[t] INFO  after rotate\n");
        assert!(fs::metadata(&path).unwrap().len() < MAX_LOG_BYTES);

        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(&old);
    }
}
