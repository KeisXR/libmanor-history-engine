#[cfg(feature = "test-hooks")]
mod imp {
    use std::cell::RefCell;
    use std::io::{self, Write};
    use std::thread;
    use std::time::Duration;

    pub type SyncCallback = Box<dyn FnMut(&str, &str)>;

    thread_local! {
        static INJECT: RefCell<Option<String>> = const { RefCell::new(None) };
        static SYNC_HOOK: RefCell<Option<SyncCallback>> = RefCell::new(None);
    }

    /// Test-only crash boundary. Compiled only when `test-hooks` feature is enabled.
    pub fn hit(stage: &str) {
        if std::env::var("LIBMANOR_CRASH_STAGE").ok().as_deref() == Some(stage) {
            let mut out = io::stdout();
            let _ = writeln!(out, "{stage}");
            let _ = out.flush();
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
    }

    pub fn set_inject(name: Option<String>) {
        INJECT.with(|slot| *slot.borrow_mut() = name);
    }

    pub fn inject(name: &str) -> bool {
        let local = INJECT.with(|slot| slot.borrow().as_deref() == Some(name));
        local || std::env::var("LIBMANOR_INJECT").ok().as_deref() == Some(name)
    }

    pub fn set_sync_hook(hook: Option<SyncCallback>) {
        SYNC_HOOK.with(|slot| *slot.borrow_mut() = hook);
    }

    pub fn sync_point(point: &str, detail: &str) {
        SYNC_HOOK.with(|slot| {
            if let Some(cb) = slot.borrow_mut().as_mut() {
                cb(point, detail);
            }
        });
    }
}

#[cfg(not(feature = "test-hooks"))]
mod imp {
    #[inline]
    pub fn hit(_stage: &str) {}

    #[inline]
    pub fn inject(_name: &str) -> bool {
        false
    }

    #[inline]
    pub fn sync_point(_point: &str, _detail: &str) {}
}

pub use imp::{hit, inject, sync_point};
#[cfg(feature = "test-hooks")]
pub use imp::{set_inject, set_sync_hook};
