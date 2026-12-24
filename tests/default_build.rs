#![cfg(not(feature = "test-hooks"))]

use libmanor_history::{CaptureReason, OpenOptions, Store, VerificationStatus};
use std::fs;

#[test]
fn r4_default_build_ignores_crash_inject_and_touch_env_vars() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    fs::create_dir_all(&input).unwrap();
    let sample = input.join("sample.mat");
    fs::write(&sample, b"original-bytes\n").unwrap();

    // Even if test environment variables are present, default build must ignore them completely.
    std::env::set_var("LIBMANOR_CRASH_STAGE", "intent");
    std::env::set_var("LIBMANOR_INJECT", "disk_full");
    std::env::set_var("LIBMANOR_TOUCH_INPUT", &sample);

    let result = (|| {
        let mut store = Store::create(&store_dir, "proj", "Avatar", OpenOptions::default())?;
        let out = store.capture(&input, CaptureReason::Manual)?;
        let unverified = store.list_unverified()?;
        assert_eq!(unverified.len(), 1);
        assert_eq!(unverified[0].status, VerificationStatus::Unverified);
        let verified = store.describe(&out.point_id)?;
        assert_eq!(verified.status, VerificationStatus::Verified);
        Ok::<_, libmanor_history::Error>(out)
    })();

    std::env::remove_var("LIBMANOR_CRASH_STAGE");
    std::env::remove_var("LIBMANOR_INJECT");
    std::env::remove_var("LIBMANOR_TOUCH_INPUT");

    let out = result.expect("default build must ignore test-only env vars");
    assert!(out.published);
    assert_eq!(
        fs::read(&sample).unwrap(),
        b"original-bytes\n",
        "default build must never mutate capture input"
    );
}
