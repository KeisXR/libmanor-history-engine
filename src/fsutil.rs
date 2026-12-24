use crate::error::{ErrorCode, HistoryError, Result, Stage};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const STREAM_BUF_BYTES: usize = 1024 * 1024; // 1 MiB fixed streaming buffer

pub fn ensure_dir(path: &Path) -> Result<()> {
    fs::create_dir_all(path).map_err(|e| HistoryError::io(Stage::Open, path, e))
}

/// Stream-copy `src` into `dest` via a sibling `.tmp` file + fsync + atomic rename,
/// computing SHA-256 on the fly in constant O(1) memory and verifying `(expected_sha, expected_size)`.
pub fn copy_file_verified_atomic(
    src: &Path,
    dest: &Path,
    expected_sha: &str,
    expected_size: u64,
    stage: Stage,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        ensure_dir(parent)?;
    }
    let tmp = tmp_path(dest);
    let copy_res = (|| -> Result<(String, u64)> {
        let mut reader = File::open(src).map_err(|e| HistoryError::io(stage, src, e))?;
        let mut writer = File::create(&tmp).map_err(|e| HistoryError::io(stage, &tmp, e))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUF_BYTES];
        let mut total = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| HistoryError::io(stage, src, e))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            writer
                .write_all(&buf[..n])
                .map_err(|e| HistoryError::io(stage, &tmp, e))?;
            total += n as u64;
        }
        writer
            .sync_all()
            .map_err(|e| HistoryError::io(stage, &tmp, e))?;
        Ok((hex::encode(hasher.finalize()), total))
    })();
    match copy_res {
        Ok((got_sha, got_size)) if got_sha == expected_sha && got_size == expected_size => {
            fs::rename(&tmp, dest).map_err(|e| {
                let _ = fs::remove_file(&tmp);
                HistoryError::io(stage, dest, e)
            })
        }
        Ok(_) => {
            let _ = fs::remove_file(&tmp);
            Err(HistoryError::new(
                ErrorCode::Corrupt,
                stage,
                format!(
                    "ストリーミングコピー中に内容が一致しません: {}",
                    src.display()
                ),
                false,
                &["原本を再検証する"],
            ))
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp);
            Err(err)
        }
    }
}

/// Stream-copy `src` into a brand-new `dest` (`create_new(true)`) + fsync, verifying
/// `(expected_sha, expected_size)` in constant O(1) memory. Deletes `dest` on error/mismatch.
pub fn copy_file_verified_new(
    src: &Path,
    dest: &Path,
    expected_sha: &str,
    expected_size: u64,
    stage: Stage,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        ensure_dir(parent)?;
    }
    let copy_res = (|| -> Result<(String, u64)> {
        let mut reader = File::open(src).map_err(|e| HistoryError::io(stage, src, e))?;
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest)
            .map_err(|e| HistoryError::io(stage, dest, e))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; STREAM_BUF_BYTES];
        let mut total = 0u64;
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|e| HistoryError::io(stage, src, e))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            writer
                .write_all(&buf[..n])
                .map_err(|e| HistoryError::io(stage, dest, e))?;
            total += n as u64;
        }
        writer
            .sync_all()
            .map_err(|e| HistoryError::io(stage, dest, e))?;
        Ok((hex::encode(hasher.finalize()), total))
    })();
    match copy_res {
        Ok((got_sha, got_size)) if got_sha == expected_sha && got_size == expected_size => Ok(()),
        Ok(_) => {
            let _ = fs::remove_file(dest);
            Err(HistoryError::new(
                ErrorCode::Corrupt,
                stage,
                format!(
                    "復元ストリーミング中に内容が一致しません: {}",
                    dest.display()
                ),
                false,
                &["時点を再検証する"],
            ))
        }
        Err(err) => {
            let _ = fs::remove_file(dest);
            Err(err)
        }
    }
}

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let tmp = tmp_path(path);
    {
        let mut file = File::create(&tmp).map_err(|e| HistoryError::io(Stage::Capture, &tmp, e))?;
        file.write_all(bytes)
            .map_err(|e| HistoryError::io(Stage::Capture, &tmp, e))?;
        file.sync_all()
            .map_err(|e| HistoryError::io(Stage::Capture, &tmp, e))?;
    }
    fs::rename(&tmp, path).map_err(|e| HistoryError::io(Stage::Capture, path, e))?;
    Ok(())
}

pub fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| HistoryError::io(Stage::Place, path, e))?;
    file.write_all(bytes)
        .map_err(|e| HistoryError::io(Stage::Place, path, e))?;
    file.sync_all()
        .map_err(|e| HistoryError::io(Stage::Place, path, e))?;
    Ok(())
}

pub fn tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_os_string();
    tmp.push(".tmp");
    PathBuf::from(tmp)
}

pub fn is_link(path: &Path) -> Result<bool> {
    let meta = fs::symlink_metadata(path).map_err(|e| HistoryError::io(Stage::Capture, path, e))?;
    Ok(meta.file_type().is_symlink() || is_reparse(&meta))
}

#[cfg(windows)]
fn is_reparse(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse(_meta: &fs::Metadata) -> bool {
    false
}

pub fn paths_overlap(a: &Path, b: &Path) -> Result<bool> {
    let a = normalize(a)?;
    let b = normalize(b)?;
    #[cfg(windows)]
    {
        let a_parts: Vec<String> = a
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        let b_parts: Vec<String> = b
            .components()
            .map(|c| c.as_os_str().to_string_lossy().to_lowercase())
            .collect();
        Ok(a_parts.starts_with(&b_parts) || b_parts.starts_with(&a_parts))
    }
    #[cfg(not(windows))]
    {
        Ok(a.starts_with(&b) || b.starts_with(&a))
    }
}

/// Recursively remove a directory without ever following symlinks or Windows junctions.
/// Refuses if `root` itself is a symlink/junction.
pub fn remove_dir_all_nofollow(root: &Path) -> Result<()> {
    let meta = match fs::symlink_metadata(root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(HistoryError::io(Stage::Export, root, e)),
    };
    if meta.file_type().is_symlink() || is_reparse(&meta) {
        return Err(HistoryError::new(
            crate::error::ErrorCode::PathRejected,
            Stage::Export,
            format!("リンクは削除対象にできません: {}", root.display()),
            false,
            &["ステージを確認する"],
        ));
    }
    if !meta.is_dir() {
        return fs::remove_file(root).map_err(|e| HistoryError::io(Stage::Export, root, e));
    }
    remove_dir_children_nofollow(root)?;
    fs::remove_dir(root).map_err(|e| HistoryError::io(Stage::Export, root, e))
}

fn remove_dir_children_nofollow(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(|e| HistoryError::io(Stage::Export, dir, e))? {
        let entry = entry.map_err(|e| HistoryError::io(Stage::Export, dir, e))?;
        let path = entry.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|e| HistoryError::io(Stage::Export, &path, e))?;
        if meta.file_type().is_symlink() || is_reparse(&meta) {
            // Remove ONLY the link/junction entry itself, never recursing into its target.
            // On Windows, directory junctions/symlinks have FILE_ATTRIBUTE_DIRECTORY and must be
            // removed via `remove_dir` (RemoveDirectoryW), whereas file symlinks use `remove_file`.
            remove_link_entry(&path, &meta)?;
        } else if meta.is_dir() {
            remove_dir_children_nofollow(&path)?;
            fs::remove_dir(&path).map_err(|e| HistoryError::io(Stage::Export, &path, e))?;
        } else {
            fs::remove_file(&path).map_err(|e| HistoryError::io(Stage::Export, &path, e))?;
        }
    }
    Ok(())
}

fn remove_link_entry(path: &Path, meta: &fs::Metadata) -> Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        if meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 {
            fs::remove_dir(path)
                .or_else(|_| fs::remove_file(path))
                .map_err(|e| HistoryError::io(Stage::Export, path, e))
        } else {
            fs::remove_file(path)
                .or_else(|_| fs::remove_dir(path))
                .map_err(|e| HistoryError::io(Stage::Export, path, e))
        }
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        fs::remove_file(path)
            .or_else(|_| fs::remove_dir(path))
            .map_err(|e| HistoryError::io(Stage::Export, path, e))
    }
}

pub fn normalize(path: &Path) -> Result<PathBuf> {
    if path.exists() {
        fs::canonicalize(path).map_err(|e| HistoryError::io(Stage::Open, path, e))
    } else if let Some(parent) = path.parent() {
        let parent = if parent.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            parent.to_path_buf()
        };
        let parent = if parent.exists() {
            fs::canonicalize(&parent).map_err(|e| HistoryError::io(Stage::Open, &parent, e))?
        } else {
            normalize(&parent)?
        };
        Ok(parent.join(path.file_name().unwrap_or_default()))
    } else {
        Ok(path.to_path_buf())
    }
}

pub fn dir_is_empty(path: &Path) -> Result<bool> {
    if !path.exists() {
        return Ok(true);
    }
    let mut entries = fs::read_dir(path).map_err(|e| HistoryError::io(Stage::Export, path, e))?;
    Ok(entries.next().is_none())
}
