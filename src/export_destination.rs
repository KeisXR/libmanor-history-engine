use crate::error::{ErrorCode, HistoryError, Result, Stage};
use crate::fsutil;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// A missing directory and an existing empty directory are distinct approvals.
/// Bind a new path to its closest existing ancestor until we create its parent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExportDestination {
    pub path: PathBuf,
    anchor: PathBuf,
    anchor_id: String,
    target: Target,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Target {
    Absent,
    Existing(String),
}

impl ExportDestination {
    pub fn changed() -> HistoryError {
        HistoryError::new(
            ErrorCode::Conflict,
            Stage::Export,
            "計画時と同じ復元先であることを確認できません。中断した復元があれば取り消して、復元先をもう一度指定してください。",
            false,
            &["復元先を確認して計画をやり直す"],
        )
    }

    pub fn inspect(destination: &Path) -> Result<Self> {
        let path = fsutil::normalize(destination)?;
        let mut anchor = path.parent().ok_or_else(Self::changed)?;
        while !directory_exists(anchor)? {
            anchor = anchor.parent().ok_or_else(Self::changed)?;
        }
        let target = if directory_exists(destination)? {
            Target::Existing(directory_id(destination)?)
        } else {
            Target::Absent
        };
        Ok(Self {
            anchor: anchor.to_path_buf(),
            anchor_id: directory_id(anchor)?,
            path,
            target,
        })
    }

    pub fn existed(&self) -> bool {
        matches!(self.target, Target::Existing(_))
    }

    pub fn check(&self, current: &Self) -> Result<()> {
        if self != current {
            return Err(Self::changed());
        }
        Ok(())
    }

    pub fn prepare_parent(&self, destination: &Path) -> Result<Self> {
        let current = Self::inspect(destination)?;
        self.check(&current)?;
        let parent = self.path.parent().ok_or_else(Self::changed)?;
        if self.anchor == parent {
            return Ok(current);
        }
        // Never adopt a directory another process created after approval.
        let mut dir = self.anchor.clone();
        for component in parent
            .strip_prefix(&self.anchor)
            .map_err(|_| Self::changed())?
        {
            dir.push(component);
            fs::create_dir(&dir).map_err(|e| HistoryError::io(Stage::Export, &dir, e))?;
        }
        let prepared = Self::inspect(destination)?;
        if prepared.path != self.path
            || prepared.target != self.target
            || prepared.anchor != parent
            || directory_id(&self.anchor)? != self.anchor_id
        {
            return Err(Self::changed());
        }
        Ok(prepared)
    }
}

fn directory_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() && !fsutil::is_link(path)? => Ok(true),
        Ok(_) => Err(ExportDestination::changed()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(HistoryError::io(Stage::Export, path, e)),
    }
}

#[cfg(unix)]
fn directory_id(path: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).map_err(|e| HistoryError::io(Stage::Export, path, e))?;
    if !meta.is_dir() {
        return Err(ExportDestination::changed());
    }
    // Include birth time where supported to distinguish recycled inode numbers.
    let birth = meta
        .created()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    Ok(format!(
        "unix:{}:{}:{:?}",
        meta.dev(),
        meta.ino(),
        birth.map(|d| d.as_nanos())
    ))
}

#[cfg(windows)]
fn directory_id(path: &Path) -> Result<String> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::AsRawHandle;

    // FileIdInfo carries the full 128-bit ReFS identifier, unlike the legacy
    // BY_HANDLE_FILE_INFORMATION index. Query the directory itself, not a link.
    #[repr(C)]
    #[derive(Default)]
    struct FileIdInfo {
        volume: u64,
        id: [u8; 16],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandleEx(
            handle: std::os::windows::io::RawHandle,
            class: i32,
            info: *mut FileIdInfo,
            size: u32,
        ) -> i32;
    }
    const FILE_ID_INFO: i32 = 18;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let dir = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|e| HistoryError::io(Stage::Export, path, e))?;
    let meta = dir
        .metadata()
        .map_err(|e| HistoryError::io(Stage::Export, path, e))?;
    if !meta.is_dir() || meta.file_attributes() & 0x400 != 0 {
        return Err(ExportDestination::changed());
    }
    let mut info = FileIdInfo::default();
    // SAFETY: dir owns the handle for the call. The output has the Win32
    // FILE_ID_INFO layout and its exact size is passed in bytes.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            dir.as_raw_handle(),
            FILE_ID_INFO,
            &mut info,
            std::mem::size_of::<FileIdInfo>() as u32,
        )
    };
    if ok == 0 || info.id == [0; 16] {
        return Err(ExportDestination::changed());
    }
    Ok(format!(
        "win:{}:{}:{}",
        info.volume,
        hex::encode(info.id),
        meta.creation_time()
    ))
}

#[cfg(not(any(windows, unix)))]
fn directory_id(_: &Path) -> Result<String> {
    Err(ExportDestination::changed())
}
