//! Service logs written in the format s6-log uses in the container.
//!
//! MyNVR's log API reads LOG_DIR/<service>/current and expects each line to
//! start with a "YYYY-MM-DD HH:MM:SS.nnnnnnnnn" timestamp followed by two
//! spaces.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

/// s6-log is configured with s10000000 n0: start over after 10MB, keep nothing
pub const MAX_LOG_BYTES: u64 = 10_000_000;

/// The current local time like s6-log's T directive.
pub fn s6_timestamp() -> String {
    chrono::Local::now()
        .format("%Y-%m-%d %H:%M:%S%.9f")
        .to_string()
}

/// A timestamped log file for one service, optionally echoed to stdout.
pub struct ServiceLog {
    pub name: String,
    file: Mutex<Option<File>>,
    echo: AtomicBool,
}

impl ServiceLog {
    pub fn open(log_dir: &str, name: &str, echo: bool) -> io::Result<Self> {
        let dir = Path::new(log_dir).join(name);
        fs::create_dir_all(&dir)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("current"))?;

        Ok(Self {
            name: name.to_string(),
            file: Mutex::new(Some(file)),
            echo: AtomicBool::new(echo),
        })
    }

    pub fn write(&self, line: &str) {
        let stamped = format!("{}  {}", s6_timestamp(), line.trim_end());

        if let Ok(mut guard) = self.file.lock()
            && let Some(file) = guard.as_mut()
        {
            let _ = file.write_all(format!("{stamped}\n").as_bytes());

            if file
                .stream_position()
                .is_ok_and(|position| position >= MAX_LOG_BYTES)
            {
                // the log API may hold the file open, which prevents renaming
                // it on Windows, so start over in place
                let _ = file.set_len(0);
                let _ = file.seek(SeekFrom::Start(0));
            }
        }

        if self.echo.load(Ordering::Relaxed) {
            let mut stdout = io::stdout().lock();

            if writeln!(stdout, "{stamped}")
                .and_then(|_| stdout.flush())
                .is_err()
            {
                // nothing shows the output anymore, its console was closed
                self.echo.store(false, Ordering::Relaxed);
            }
        }
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.file.lock() {
            guard.take();
        }
    }
}

/// Keep the log of the previous run as "previous" and start a new one.
///
/// Called before the log is opened, since Windows cannot rename an open file.
pub fn archive_log(log_dir: &str, name: &str) -> io::Result<()> {
    let dir: PathBuf = Path::new(log_dir).join(name);
    let current = dir.join("current");

    if !current.is_file() {
        return Ok(());
    }

    fs::rename(current, dir.join("previous"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamp_format() {
        let stamp = s6_timestamp();
        let re = regex::Regex::new(r"^\d{4}-\d\d-\d\d \d\d:\d\d:\d\d\.\d{9}$").unwrap();
        assert!(re.is_match(&stamp), "{stamp}");
    }

    #[test]
    fn writes_and_archives() {
        let dir = std::env::temp_dir().join(format!("mynvr-logs-{}", std::process::id()));
        let dir_str = dir.to_string_lossy().to_string();
        let log = ServiceLog::open(&dir_str, "svc", false).unwrap();
        log.write("hello\n");
        log.close();
        let text = fs::read_to_string(dir.join("svc").join("current")).unwrap();
        assert!(text.ends_with("  hello\n"), "{text}");
        archive_log(&dir_str, "svc").unwrap();
        assert!(dir.join("svc").join("previous").is_file());
        assert!(!dir.join("svc").join("current").exists());
        let _ = fs::remove_dir_all(dir);
    }
}
