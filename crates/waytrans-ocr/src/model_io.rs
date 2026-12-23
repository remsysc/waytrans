use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use waytrans_core::{Result, WaytransError};

pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (X11; Linux x86_64) waytrans";

static DOWNLOAD_LOCK: Mutex<()> = Mutex::new(());
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
pub struct DownloadConfig {
    pub connect_timeout: Duration,
    pub read_timeout: Duration,
    pub user_agent: &'static str,
}

impl DownloadConfig {
    pub const fn fast_background() -> Self {
        Self {
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(15),
            user_agent: DEFAULT_USER_AGENT,
        }
    }

    pub const fn setup() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            user_agent: DEFAULT_USER_AGENT,
        }
    }
}

pub fn build_http_agent(config: &DownloadConfig) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(config.connect_timeout)
        .timeout_read(config.read_timeout)
        .build()
}

pub fn next_temp_path(dest: &Path) -> PathBuf {
    let parent = dest.parent().unwrap_or_else(|| Path::new("."));
    let file_name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("model.bin");
    let seq = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()))
}

pub fn write_reader_atomically(reader: &mut impl io::Read, dest: &Path) -> io::Result<u64> {
    write_reader_atomically_checked(reader, dest, 0).map_err(|err| match err {
        AtomicWriteError::Io(io_err) => io_err,
        AtomicWriteError::TooSmall { .. } => {
            io::Error::new(io::ErrorKind::UnexpectedEof, "downloaded file is too small")
        }
    })
}

enum AtomicWriteError {
    Io(io::Error),
    TooSmall { actual: u64, expected: u64 },
}

fn write_reader_atomically_checked(
    reader: &mut impl io::Read,
    dest: &Path,
    min_bytes: u64,
) -> std::result::Result<u64, AtomicWriteError> {
    let tmp_path = next_temp_path(dest);

    let write_result = (|| -> std::result::Result<u64, AtomicWriteError> {
        let mut file = fs::File::create(&tmp_path).map_err(AtomicWriteError::Io)?;
        let written = io::copy(reader, &mut file).map_err(AtomicWriteError::Io)?;
        file.sync_all().map_err(AtomicWriteError::Io)?;
        if written < min_bytes {
            return Err(AtomicWriteError::TooSmall {
                actual: written,
                expected: min_bytes,
            });
        }
        Ok(written)
    })();

    let written = match write_result {
        Ok(bytes) => bytes,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if let Err(err) = fs::rename(&tmp_path, dest) {
        let _ = fs::remove_file(&tmp_path);
        return Err(AtomicWriteError::Io(err));
    }

    Ok(written)
}

pub fn file_meets_min_bytes(path: &Path, min_bytes: u64) -> bool {
    path.is_file()
        && fs::metadata(path)
            .map(|meta| meta.len() >= min_bytes)
            .unwrap_or(false)
}

pub fn download_file_atomic(
    url: &str,
    dest: &Path,
    min_bytes: u64,
    config: &DownloadConfig,
) -> Result<bool> {
    if file_meets_min_bytes(dest, min_bytes) {
        return Ok(false);
    }

    let _guard = DOWNLOAD_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    if file_meets_min_bytes(dest, min_bytes) {
        return Ok(false);
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            WaytransError::Ocr(format!(
                "Failed creating directory {}: {e}",
                parent.display()
            ))
        })?;
    }

    let agent = build_http_agent(config);
    let resp = agent
        .get(url)
        .set("User-Agent", config.user_agent)
        .call()
        .map_err(|e| WaytransError::Ocr(format!("Failed downloading {url}: {e}")))?;

    let mut reader = resp.into_reader();
    match write_reader_atomically_checked(&mut reader, dest, min_bytes) {
        Ok(_) => Ok(true),
        Err(AtomicWriteError::TooSmall { actual, expected }) => Err(WaytransError::Ocr(format!(
            "Downloaded file from {url} is too small ({actual} bytes, expected >= {expected})"
        ))),
        Err(AtomicWriteError::Io(e)) => Err(WaytransError::Ocr(format!(
            "Failed writing downloaded file to {}: {e}",
            dest.display()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_reader_atomically_commits_complete_file_and_cleans_up_on_error() {
        struct FailingReader;
        impl io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "simulated stream error",
                ))
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "waytrans_model_io_atomic_test_{}_{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let ok_dest = dir.join("jpn.traineddata");
        let mut cursor = io::Cursor::new(b"complete-model-bytes");
        let written = write_reader_atomically(&mut cursor, &ok_dest).unwrap();
        assert_eq!(written, b"complete-model-bytes".len() as u64);
        assert_eq!(fs::read(&ok_dest).unwrap(), b"complete-model-bytes");

        let fail_dest = dir.join("jpn_vert.traineddata");
        let mut failing = FailingReader;
        assert!(write_reader_atomically(&mut failing, &fail_dest).is_err());
        assert!(!fail_dest.exists());

        let entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["jpn.traineddata"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_reader_atomically_checked_rejects_undersized_stream_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!(
            "waytrans_model_io_min_bytes_test_{}_{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let dest = dir.join("det.onnx");
        let mut cursor = io::Cursor::new(b"tiny");
        let result = write_reader_atomically_checked(&mut cursor, &dest, 64);
        assert!(matches!(
            result,
            Err(AtomicWriteError::TooSmall {
                actual: 4,
                expected: 64
            })
        ));
        assert!(!dest.exists());
        assert!(fs::read_dir(&dir).unwrap().next().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_file_atomic_is_idempotent_when_file_meets_min_bytes() {
        let dir = std::env::temp_dir().join(format!(
            "waytrans_model_io_idempotent_test_{}_{}",
            std::process::id(),
            TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();

        let dest = dir.join("dict.txt");
        fs::write(&dest, vec![b'a'; 1_000]).unwrap();
        let downloaded = download_file_atomic(
            "unused-when-cached",
            &dest,
            1_000,
            &DownloadConfig::fast_background(),
        )
        .unwrap();
        assert!(!downloaded);

        let _ = fs::remove_dir_all(&dir);
    }
}
