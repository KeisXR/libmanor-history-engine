//! Supplemental Windows change fence for the full reread. Never use the
//! absence of notifications as evidence that bytes can be skipped.
use std::cell::UnsafeCell;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::Path;
use windows_sys::Win32::{
    Foundation::{ERROR_IO_INCOMPLETE, ERROR_NOTIFY_ENUM_DIR},
    Storage::FileSystem::*,
    System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
};

struct Watch {
    directory: File,
    // The kernel owns both allocations until completion. Moving Watch only moves the boxes.
    request: Box<UnsafeCell<OVERLAPPED>>,
    _buffer: Box<[UnsafeCell<u32>]>,
}

#[derive(PartialEq, Debug)]
enum State {
    Quiet,
    Changed,
    Overflow,
    Failed,
}

impl Watch {
    fn start(path: &Path, words: usize) -> io::Result<Self> {
        let directory = OpenOptions::new()
            .access_mode(FILE_LIST_DIRECTORY)
            .custom_flags(
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED | FILE_FLAG_OPEN_REPARSE_POINT,
            )
            .open(path)?;
        let request: Box<UnsafeCell<OVERLAPPED>> = Box::default();
        let buffer: Box<[UnsafeCell<u32>]> = (0..words).map(|_| UnsafeCell::new(0)).collect();
        // SAFETY: aligned, stable storage and a dedicated directory handle. Drop
        // cancels and drains the only operation before releasing either buffer.
        let ok = unsafe {
            ReadDirectoryChangesW(
                directory.as_raw_handle(),
                buffer.as_ptr().cast_mut().cast(),
                (words * 4) as u32,
                1,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_DIR_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
                std::ptr::null_mut(),
                request.get(),
                None,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            directory,
            request,
            _buffer: buffer,
        })
    }

    fn state(&self) -> State {
        let mut bytes = 0;
        // SAFETY: same handle and request as start; never inspect the output buffer.
        let ok = unsafe {
            GetOverlappedResult(
                self.directory.as_raw_handle(),
                self.request.get(),
                &mut bytes,
                0,
            )
        };
        if ok != 0 {
            return if bytes == 0 {
                State::Overflow
            } else {
                State::Changed
            };
        }
        match io::Error::last_os_error().raw_os_error().map(|e| e as u32) {
            Some(ERROR_IO_INCOMPLETE) => State::Quiet,
            Some(ERROR_NOTIFY_ENUM_DIR) => State::Overflow,
            _ => State::Failed,
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        // SAFETY: cancellation is asynchronous; wait even if it raced completion.
        unsafe {
            let handle = self.directory.as_raw_handle();
            CancelIoEx(handle, self.request.get());
            GetOverlappedResult(handle, self.request.get(), &mut 0, 1);
        }
    }
}

pub(super) struct Fence(Vec<Watch>);
impl Fence {
    pub fn start(root: &Path, scope: Option<&[String]>) -> Self {
        // Library and Temp are noisy and intentionally excluded in Unity projects.
        // Unsupported filesystems still receive the complete two-pass scan.
        let paths = match scope {
            None => vec![root.to_owned()],
            Some(names) => names
                .iter()
                .filter(|name| {
                    matches!(
                        Path::new(name).components().collect::<Vec<_>>().as_slice(),
                        [std::path::Component::Normal(_)]
                    )
                })
                .map(|name| root.join(name))
                .collect(),
        };
        Self(
            paths
                .iter()
                .filter_map(|p| Watch::start(p, 4096).ok())
                .collect(),
        )
    }
    pub fn check(&self) -> crate::Result<()> {
        if self.0.iter().any(|w| w.state() != State::Quiet) {
            return Err(crate::changed_input());
        }
        Ok(())
    }
}

#[test]
fn real_overflow_forces_retry_with_complete_scan() {
    use crate::{CaptureReason, Store};
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("project");
    std::fs::create_dir(&input).unwrap();
    let file = input.join("avatar.mat");
    std::fs::write(&file, b"blue").unwrap();
    let time = file.metadata().unwrap().modified().unwrap();
    let mut store = Store::create(
        temp.path().join("history"),
        "t13",
        "test",
        Default::default(),
    )
    .unwrap();
    let old = store.capture(&input, CaptureReason::Manual).unwrap();
    // One notification exceeds this real kernel buffer (not a synthetic overflow flag).
    let fence = Fence(vec![Watch::start(&input, 8).unwrap()]);
    std::fs::write(input.join("long-filename-for-notification-overflow"), b"x").unwrap();
    std::fs::write(&file, b"pink").unwrap();
    File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(time)
        .unwrap();
    for _ in 0..100 {
        if fence.0[0].state() != State::Quiet {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(fence.0[0].state(), State::Overflow);
    assert!(fence.check().is_err());
    drop(fence);
    let new = store.capture(&input, CaptureReason::Manual).unwrap();
    for (point, color) in [(old, b"blue"), (new, b"pink")] {
        let dest = temp.path().join(&point.point_id);
        let plan = store.plan_export(&point.point_id, &dest).unwrap();
        store.export(&plan).unwrap();
        assert_eq!(std::fs::read(dest.join("avatar.mat")).unwrap(), color);
    }
}
