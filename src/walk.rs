use crate::error::{ErrorCode, HistoryError, Result, Stage};
use crate::fsutil::is_link;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

#[derive(Debug, Clone)]
pub struct WalkEntry {
    pub rel: String,
    pub abs: PathBuf,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct WalkResult {
    pub entries: Vec<WalkEntry>,
    pub excluded: Vec<String>,
}

pub fn walk_input(root: &Path) -> Result<WalkResult> {
    walk_input_scoped(root, None)
}

/// Walk `root`, optionally restricting top-level entries to `include_top_level`
/// (e.g. `["Assets", "Packages", "ProjectSettings"]` for Unity projects so volatile
/// locked directories like `Library/` and `Temp/` are never opened).
pub fn walk_input_scoped(root: &Path, include_top_level: Option<&[String]>) -> Result<WalkResult> {
    if is_link(root)? {
        return Err(HistoryError::new(
            ErrorCode::PathRejected,
            Stage::Capture,
            "入力ルートがリンクです",
            false,
            &["実体のフォルダを指定する"],
        ));
    }
    let mut result = WalkResult::default();
    walk_dir(root, root, include_top_level, &mut result)?;
    result.entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    result.excluded.sort();
    Ok(result)
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    include_top_level: Option<&[String]>,
    out: &mut WalkResult,
) -> Result<()> {
    let mut children = Vec::new();
    for entry in fs::read_dir(dir).map_err(|e| HistoryError::io(Stage::Capture, dir, e))? {
        children.push(entry.map_err(|e| HistoryError::io(Stage::Capture, dir, e))?);
    }
    children.sort_by_key(|e| e.file_name());
    if children.is_empty() && dir != root {
        out.entries.push(WalkEntry {
            rel: rel_of(root, dir)?,
            abs: dir.to_path_buf(),
            is_dir: true,
            size: 0,
        });
        return Ok(());
    }
    for entry in children {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".git" {
            out.excluded.push(rel_of(root, &path)?);
            continue;
        }
        if dir == root {
            if let Some(allowed) = include_top_level {
                let matched = allowed.iter().any(|a| {
                    if cfg!(windows) {
                        a.eq_ignore_ascii_case(&name)
                    } else {
                        a == name.as_ref()
                    }
                });
                if !matched {
                    out.excluded.push(rel_of(root, &path)?);
                    continue;
                }
            }
        }
        if is_link(&path)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Capture,
                format!("リンクは保存できません: {}", rel_of(root, &path)?),
                false,
                &["リンクを外して再保存する"],
            ));
        }
        let meta =
            fs::symlink_metadata(&path).map_err(|e| HistoryError::io(Stage::Capture, &path, e))?;
        if meta.is_dir() {
            walk_dir(root, &path, None, out)?;
        } else if meta.is_file() {
            out.entries.push(WalkEntry {
                rel: rel_of(root, &path)?,
                abs: path,
                is_dir: false,
                size: meta.len(),
            });
        } else {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Capture,
                format!("対応できないファイル種別です: {}", rel_of(root, &path)?),
                false,
                &["対象から外すか実ファイルにする"],
            ));
        }
    }
    Ok(())
}

pub fn rel_of(root: &Path, path: &Path) -> Result<String> {
    let rel = path.strip_prefix(root).map_err(|_| {
        HistoryError::new(
            ErrorCode::PathRejected,
            Stage::Capture,
            "入力ルートの外を参照しました",
            false,
            &["入力フォルダを確認する"],
        )
    })?;
    let text = rel.to_str().ok_or_else(|| {
        HistoryError::new(
            ErrorCode::PathRejected,
            Stage::Capture,
            "ファイル名を Unicode として読み取れません",
            false,
            &["ファイル名を変更する"],
        )
    })?;
    #[cfg(windows)]
    let text = text.replace('\\', "/");
    #[cfg(not(windows))]
    let text = text.to_owned();
    validate_rel_path(&text, Stage::Capture)?;
    Ok(text)
}

pub fn validate_rel_path(text: &str, stage: Stage) -> Result<()> {
    if text.is_empty()
        || text.starts_with('/')
        || text.contains('\\')
        || text.contains('\0')
        || text
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
    {
        return Err(HistoryError::new(
            ErrorCode::PathRejected,
            stage,
            format!("保存または復元できないパスです: {text}"),
            false,
            &["相対パスを確認する"],
        ));
    }
    #[cfg(windows)]
    {
        for part in text.split('/') {
            if part.ends_with('.') || part.ends_with(' ') {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    stage,
                    format!("Windows で扱えない末尾文字を含むパスです: {text}"),
                    false,
                    &["ファイル名を変更する"],
                ));
            }
            let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
            if matches!(
                stem.as_str(),
                "CON"
                    | "PRN"
                    | "AUX"
                    | "NUL"
                    | "COM1"
                    | "COM2"
                    | "COM3"
                    | "COM4"
                    | "COM5"
                    | "COM6"
                    | "COM7"
                    | "COM8"
                    | "COM9"
                    | "LPT1"
                    | "LPT2"
                    | "LPT3"
                    | "LPT4"
                    | "LPT5"
                    | "LPT6"
                    | "LPT7"
                    | "LPT8"
                    | "LPT9"
            ) {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    stage,
                    format!("Windows 予約名を含むパスです: {text}"),
                    false,
                    &["ファイル名を変更する"],
                ));
            }
        }
    }
    Ok(())
}

pub fn validate_export_paths<'a>(
    dest: &Path,
    paths: impl IntoIterator<Item = &'a str>,
) -> Result<()> {
    // Empty directories and files are leaves. Check implied parent names too:
    // "ガ/a" and "ガ/b" would silently merge two different directories on APFS.
    let mut folded = BTreeMap::new();
    for path in paths {
        validate_rel_path(path, Stage::Export)?;
        #[cfg(windows)]
        if path.split('/').any(|p| p.encode_utf16().count() > 255)
            || std::os::windows::ffi::OsStrExt::encode_wide(dest.as_os_str()).count()
                + path.encode_utf16().count()
                + 96
                >= 32767
        {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                format!("復元先のパスが長すぎます: {path}"),
                false,
                &[
                    "ドライブ直下など短い復元先を選ぶ",
                    "長いファイル名を短くする",
                ],
            ));
        }
        #[cfg(not(windows))]
        let _ = dest;
        let mut parent = 0usize;
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            let leaf = parts.peek().is_none();
            let key: String = part.nfc().flat_map(char::to_lowercase).nfc().collect();
            let next = folded.len() + 1;
            let (original, was_leaf, id) =
                *folded.entry((parent, key)).or_insert((part, leaf, next));
            if id == next || (!leaf && !was_leaf && original == part) {
                parent = id;
                continue;
            }
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                format!("大小文字または Unicode 正規化で衝突するパスがあります: {path}"),
                false,
                &["衝突するパスを解消する"],
            ));
        }
    }
    Ok(())
}

pub fn listing_fingerprint(walk: &WalkResult) -> String {
    let mut lines = Vec::new();
    for entry in &walk.entries {
        lines.push(format!(
            "{}:{}:{}",
            if entry.is_dir { "d" } else { "f" },
            entry.size,
            entry.rel
        ));
    }
    crate::ids::sha256_hex(lines.join("\n").as_bytes())
}

pub fn listing_fingerprint_from_meta(
    files: &std::collections::BTreeMap<String, crate::catalog::FileMeta>,
) -> String {
    let mut lines = Vec::new();
    for (rel, meta) in files {
        lines.push(format!(
            "{}:{}:{}",
            if meta.kind == "dir" { "d" } else { "f" },
            meta.size,
            rel
        ));
    }
    crate::ids::sha256_hex(lines.join("\n").as_bytes())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFingerprintMeta {
    pub len: u64,
    pub modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    pub dev: u64,
    #[cfg(unix)]
    pub ino: u64,
    #[cfg(unix)]
    pub ctime: i64,
    #[cfg(unix)]
    pub ctime_nsec: i64,
    #[cfg(windows)]
    pub creation_time: u64,
    #[cfg(windows)]
    pub last_write_time: u64,
    #[cfg(windows)]
    pub file_attributes: u32,
}

pub fn file_fingerprint_meta(meta: &fs::Metadata) -> FileFingerprintMeta {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        FileFingerprintMeta {
            len: meta.len(),
            modified: meta.modified().ok(),
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        FileFingerprintMeta {
            len: meta.len(),
            modified: meta.modified().ok(),
            creation_time: meta.creation_time(),
            last_write_time: meta.last_write_time(),
            file_attributes: meta.file_attributes(),
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        FileFingerprintMeta {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}
