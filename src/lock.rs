use crate::error::{ErrorCode, HistoryError, Result, Stage};
use fs2::FileExt;
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::time::{Duration, Instant};

pub struct StoreLock {
    file: File,
}

impl StoreLock {
    pub fn acquire(path: &Path, wait: Duration) -> Result<Self> {
        if let Some(parent) = path.parent() {
            crate::fsutil::ensure_dir(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|e| HistoryError::io(Stage::Lock, path, e))?;
        let start = Instant::now();
        loop {
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(Self { file }),
                // A filesystem may reject locking entirely. Retrying it as a busy
                // writer hides the actual I/O error and cannot make the store safe.
                Err(err) if err.raw_os_error() != fs2::lock_contended_error().raw_os_error() => {
                    return Err(HistoryError::io(Stage::Lock, path, err));
                }
                Err(_) if start.elapsed() < wait => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => {
                    return Err(HistoryError::new(
                        ErrorCode::Busy,
                        Stage::Lock,
                        "同じ保存領域を別の処理が使用中です",
                        true,
                        &["待機して再試行", "読み取り専用で開く"],
                    ));
                }
            }
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}
