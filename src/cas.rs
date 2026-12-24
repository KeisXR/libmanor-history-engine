use crate::chunk;
use crate::error::{ErrorCode, HistoryError, Result, Stage};
use crate::ids::{is_valid_sha256, sha256_file, sha256_hex};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_CHUNK_FRAME_SLACK: u64 = 64 * 1024;
const MIN_CHUNK_FRAME_LEN: u64 = 16;

fn invalid_sha256_err(stage: Stage, sha256: &str) -> HistoryError {
    HistoryError::new(
        ErrorCode::Corrupt,
        stage,
        format!("不正な SHA-256 識別子を検出しました: {sha256}"),
        false,
        &["保存領域の整合性を確認する"],
    )
}

fn max_chunk_frame_bytes(expected_raw_size: u64) -> Option<u64> {
    let cap = (chunk::MAX_CHUNK_SIZE as u64) * 2;
    if expected_raw_size == 0 || expected_raw_size > cap {
        return None;
    }
    expected_raw_size.checked_add(MAX_CHUNK_FRAME_SLACK)
}

/// Build the CAS raw-object path for a validated 64-char lowercase hex SHA-256.
/// Callers with untrusted input MUST use `checked_object_path` or check `ids::is_valid_sha256` first.
pub fn object_path(root: &Path, sha256: &str) -> PathBuf {
    debug_assert!(is_valid_sha256(sha256));
    root.join("cas")
        .join("sha256")
        .join(&sha256[0..2])
        .join(&sha256[2..4])
        .join(sha256)
}

pub fn checked_object_path(root: &Path, sha256: &str, stage: Stage) -> Result<PathBuf> {
    if !is_valid_sha256(sha256) {
        return Err(invalid_sha256_err(stage, sha256));
    }
    Ok(object_path(root, sha256))
}

/// Build the CAS chunk-object path for a validated 64-char lowercase hex SHA-256.
/// Callers with untrusted input MUST use `checked_chunk_path` or check `ids::is_valid_sha256` first.
pub fn chunk_path(root: &Path, sha256: &str) -> PathBuf {
    debug_assert!(is_valid_sha256(sha256));
    root.join("cas")
        .join("chunks")
        .join("sha256")
        .join(&sha256[0..2])
        .join(&sha256[2..4])
        .join(sha256)
}

pub fn checked_chunk_path(root: &Path, sha256: &str, stage: Stage) -> Result<PathBuf> {
    if !is_valid_sha256(sha256) {
        return Err(invalid_sha256_err(stage, sha256));
    }
    Ok(chunk_path(root, sha256))
}

fn read_chunk_frame_bounded(
    path: &Path,
    expected_raw_size: u64,
    stage: Stage,
) -> Result<Option<Vec<u8>>> {
    let Some(max_len) = max_chunk_frame_bytes(expected_raw_size) else {
        return Ok(None);
    };
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(None);
    };
    if meta.file_type().is_symlink() || crate::fsutil::is_link(path)? || !meta.is_file() {
        return Ok(None);
    }
    let disk_len = meta.len();
    if disk_len < MIN_CHUNK_FRAME_LEN || disk_len > max_len {
        return Ok(None);
    }
    let frame = fs::read(path).map_err(|e| HistoryError::io(stage, path, e))?;
    if (frame.len() as u64) < MIN_CHUNK_FRAME_LEN || (frame.len() as u64) > max_len {
        return Ok(None);
    }
    Ok(Some(frame))
}

pub fn place_noclobber(stage: &Path, dest: &Path, expected: &str, size: u64) -> Result<()> {
    if !is_valid_sha256(expected) {
        return Err(invalid_sha256_err(Stage::Place, expected));
    }
    if fs::symlink_metadata(dest).is_ok() {
        if crate::fsutil::is_link(dest)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Place,
                format!("配置先がリンクまたはジャンクションです: {}", dest.display()),
                false,
                &["書き込みを止める"],
            ));
        }
        let (got, got_size) = sha256_file(dest)?;
        if got == expected && got_size == size {
            return Ok(());
        }
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Place,
            format!("既存の大容量実体が一致しません: {}", dest.display()),
            false,
            &["不一致の実体を隔離する", "正常なコピーを探す"],
        ));
    }
    if !stage.exists() {
        return Err(HistoryError::new(
            ErrorCode::MissingObject,
            Stage::Place,
            "配置するステージ実体がありません",
            false,
            &["候補を保留する"],
        ));
    }
    let (got, got_size) = sha256_file(stage)?;
    if got != expected || got_size != size {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Place,
            "ステージ実体の内容が取得記録と一致しません",
            false,
            &["自動確定しない", "確認できたファイルだけ救出する"],
        ));
    }
    if let Some(parent) = dest.parent() {
        crate::fsutil::ensure_dir(parent)?;
    }
    match fs::rename(stage, dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.exists() => {
            let (got, got_size) = sha256_file(dest)?;
            if got == expected && got_size == size {
                Ok(())
            } else {
                Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Place,
                    "配置先に別内容の実体があります",
                    false,
                    &["書き込みを止める"],
                ))
            }
        }
        Err(err) => Err(HistoryError::io(Stage::Place, dest, err)),
    }
}

pub fn verify_object(root: &Path, sha256: &str, size: u64) -> Result<bool> {
    if !is_valid_sha256(sha256) {
        return Ok(false);
    }
    let path = object_path(root, sha256);
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink()
        || crate::fsutil::is_link(&path)?
        || !meta.is_file()
        || meta.len() != size
    {
        return Ok(false);
    }
    let (got, got_size) = sha256_file(&path)?;
    Ok(got == sha256 && got_size == size)
}

pub fn verify_chunk_file(
    path: &Path,
    expected_sha256: &str,
    expected_raw_size: u64,
) -> Result<bool> {
    if !is_valid_sha256(expected_sha256) {
        return Ok(false);
    }
    let Some(frame) = read_chunk_frame_bounded(path, expected_raw_size, Stage::Verify)? else {
        return Ok(false);
    };
    let Ok(raw) = chunk::decode_chunk_frame(&frame, expected_raw_size) else {
        return Ok(false);
    };
    Ok(raw.len() as u64 == expected_raw_size && sha256_hex(&raw) == expected_sha256)
}

pub fn verify_chunk(root: &Path, sha256: &str, raw_size: u64) -> Result<bool> {
    if !is_valid_sha256(sha256) {
        return Ok(false);
    }
    verify_chunk_file(&chunk_path(root, sha256), sha256, raw_size)
}

pub fn read_chunk_verified(root: &Path, sha256: &str, raw_size: u64) -> Result<Vec<u8>> {
    let path = checked_chunk_path(root, sha256, Stage::Export)?;
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return Err(HistoryError::new(
            ErrorCode::MissingObject,
            Stage::Export,
            format!("チャンク実体が不足しています: {sha256}"),
            false,
            &["時点を再検証する"],
        ));
    };
    let Some(max_len) = max_chunk_frame_bytes(raw_size) else {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Export,
            format!("チャンク長が許容範囲外です: {sha256}"),
            false,
            &["時点を再検証する"],
        ));
    };
    if meta.file_type().is_symlink()
        || crate::fsutil::is_link(&path)?
        || !meta.is_file()
        || meta.len() < MIN_CHUNK_FRAME_LEN
        || meta.len() > max_len
    {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Export,
            format!("チャンク実体の形式またはサイズが不正です: {sha256}"),
            false,
            &["時点を再検証する"],
        ));
    }
    let frame = fs::read(&path).map_err(|e| HistoryError::io(Stage::Export, &path, e))?;
    let raw = chunk::decode_chunk_frame(&frame, raw_size)?;
    if raw.len() as u64 != raw_size || sha256_hex(&raw) != sha256 {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Export,
            format!("チャンク実体の内容が一致しません: {sha256}"),
            false,
            &["時点を再検証する"],
        ));
    }
    Ok(raw)
}

/// Stream-verify every chunk in `chunks` AND confirm that the concatenated raw bytes match
/// `(expected_whole_sha, expected_whole_size)` in constant O(max_chunk_size) memory.
pub fn verify_chunks_whole_sha256(
    root: &Path,
    chunks: &[crate::catalog::ChunkRef],
    expected_whole_sha: &str,
    expected_whole_size: u64,
) -> Result<bool> {
    use sha2::{Digest, Sha256};
    if chunks.is_empty() || !is_valid_sha256(expected_whole_sha) {
        return Ok(false);
    }
    let mut sum: u64 = 0;
    for c in chunks {
        if !is_valid_sha256(&c.sha256) || c.size == 0 {
            return Ok(false);
        }
        let Some(next) = sum.checked_add(c.size) else {
            return Ok(false);
        };
        sum = next;
    }
    if sum != expected_whole_size {
        return Ok(false);
    }
    if chunks.len() == 1 {
        let c = &chunks[0];
        if c.sha256 != expected_whole_sha || c.size != expected_whole_size {
            return Ok(false);
        }
        return verify_chunk(root, &c.sha256, c.size);
    }
    let mut hasher = Sha256::new();
    let mut total = 0u64;
    for c in chunks {
        let Ok(raw) = read_chunk_verified(root, &c.sha256, c.size) else {
            return Ok(false);
        };
        hasher.update(&raw);
        total += raw.len() as u64;
    }
    Ok(total == expected_whole_size && hex::encode(hasher.finalize()) == expected_whole_sha)
}

pub fn place_chunk_noclobber(
    stage: &Path,
    dest: &Path,
    expected_sha256: &str,
    expected_raw_size: u64,
) -> Result<()> {
    if !is_valid_sha256(expected_sha256) {
        return Err(invalid_sha256_err(Stage::Place, expected_sha256));
    }
    if fs::symlink_metadata(dest).is_ok() {
        if crate::fsutil::is_link(dest)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Place,
                format!(
                    "チャンク配置先がリンクまたはジャンクションです: {}",
                    dest.display()
                ),
                false,
                &["書き込みを止める"],
            ));
        }
        if verify_chunk_file(dest, expected_sha256, expected_raw_size)? {
            return Ok(());
        }
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Place,
            format!("既存のチャンク実体が一致しません: {}", dest.display()),
            false,
            &["不一致の実体を隔離する", "正常なコピーを探す"],
        ));
    }
    if !stage.exists() {
        return Err(HistoryError::new(
            ErrorCode::MissingObject,
            Stage::Place,
            "配置するチャンクステージ実体がありません",
            false,
            &["候補を保留する"],
        ));
    }
    if !verify_chunk_file(stage, expected_sha256, expected_raw_size)? {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Place,
            "ステージチャンクの内容が取得記録と一致しません",
            false,
            &["自動確定しない", "確認できたファイルだけ救出する"],
        ));
    }
    if let Some(parent) = dest.parent() {
        crate::fsutil::ensure_dir(parent)?;
    }
    match fs::rename(stage, dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.exists() => {
            if verify_chunk_file(dest, expected_sha256, expected_raw_size)? {
                Ok(())
            } else {
                Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Place,
                    "配置先に別内容のチャンク実体があります",
                    false,
                    &["書き込みを止める"],
                ))
            }
        }
        Err(err) => Err(HistoryError::io(Stage::Place, dest, err)),
    }
}

/// Verify and copy one compressed chunk frame atomically to `dst_root`, returning exact frame bytes transferred.
pub fn copy_chunk_verified_atomic(
    src_root: &Path,
    dst_root: &Path,
    sha256: &str,
    raw_size: u64,
) -> Result<u64> {
    let src = checked_chunk_path(src_root, sha256, Stage::Export)?;
    let dst = checked_chunk_path(dst_root, sha256, Stage::Export)?;
    let frame = read_chunk_frame_bounded(&src, raw_size, Stage::Export)?.ok_or_else(|| {
        HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("転送元チャンク実体が不足またはサイズ不正です: {sha256}"),
            false,
            &["原本を再検証する"],
        )
    })?;
    let raw = chunk::decode_chunk_frame(&frame, raw_size)?;
    if raw.len() as u64 != raw_size || sha256_hex(&raw) != sha256 {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("転送元チャンク実体が一致しません: {sha256}"),
            false,
            &["原本を再検証する"],
        ));
    }
    crate::fsutil::write_atomic(&dst, &frame)?;
    Ok(frame.len() as u64)
}

/// Stream-reconstruct a chunked file into a brand-new `dest` (`create_new(true)`), verifying
/// every chunk's SHA-256 + the whole-file SHA-256 and size in constant O(1) memory, followed by `sync_all`.
pub fn export_chunks_verified_new(
    root: &Path,
    chunks: &[crate::catalog::ChunkRef],
    dest: &Path,
    expected_whole_sha: &str,
    expected_whole_size: u64,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    use std::io::Write;
    if !is_valid_sha256(expected_whole_sha) || chunks.is_empty() {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Export,
            format!("チャンク復元先の全体識別子が不正です: {}", dest.display()),
            false,
            &["時点を再検証する"],
        ));
    }
    if let Some(parent) = dest.parent() {
        crate::fsutil::ensure_dir(parent)?;
    }
    let write_res = (|| -> Result<(String, u64)> {
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dest)
            .map_err(|e| HistoryError::io(Stage::Export, dest, e))?;
        let mut hasher = Sha256::new();
        let mut total = 0u64;
        for c in chunks {
            let raw = read_chunk_verified(root, &c.sha256, c.size)?;
            hasher.update(&raw);
            writer
                .write_all(&raw)
                .map_err(|e| HistoryError::io(Stage::Export, dest, e))?;
            total += raw.len() as u64;
        }
        writer
            .sync_all()
            .map_err(|e| HistoryError::io(Stage::Export, dest, e))?;
        Ok((hex::encode(hasher.finalize()), total))
    })();
    match write_res {
        Ok((got_sha, got_size))
            if got_sha == expected_whole_sha && got_size == expected_whole_size =>
        {
            Ok(())
        }
        Ok(_) => {
            let _ = fs::remove_file(dest);
            Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Export,
                format!("チャンク復元後の全体内容が一致しません: {}", dest.display()),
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
