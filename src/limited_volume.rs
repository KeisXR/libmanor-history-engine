//! Opt-in only. Point LIBMANOR_EMPTY_32M_VOLUME at the empty root of a dedicated
//! disposable 32 MiB volume (no other users). Never exhaust the project drive.
use crate::{CaptureReason, CasStorageMode, OpenOptions, Store};
use std::{fs, path::PathBuf};

// GetDiskFreeSpaceEx on a WSL share can return the distro's root size.
fn space(root: &std::path::Path) -> (u64, u64) {
    #[cfg(windows)]
    if let Some(rest) = root.to_str().unwrap().strip_prefix(r"\\wsl.localhost\") {
        let (distro, path) = rest.split_once('\\').unwrap();
        let out = std::process::Command::new("wsl.exe")
            .args([
                "-d",
                distro,
                "--",
                "stat",
                "-f",
                "-c",
                "%S %b %a",
                "--",
                &format!("/{}", path.replace('\\', "/")),
            ])
            .output()
            .unwrap();
        assert!(out.status.success());
        let n: Vec<u64> = std::str::from_utf8(&out.stdout)
            .unwrap()
            .split_whitespace()
            .map(|s| s.parse().unwrap())
            .collect();
        return (n[0] * n[1], n[0] * n[2]);
    }
    (
        fs2::total_space(root).unwrap(),
        fs2::available_space(root).unwrap(),
    )
}

#[test]
#[ignore = "requires an empty, dedicated 32 MiB filesystem"]
fn real_disk_full_preserves_the_last_point() {
    let root = PathBuf::from(std::env::var_os("LIBMANOR_EMPTY_32M_VOLUME").expect("scratch mount"));
    assert_eq!(space(&root).0, 32 << 20);
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    let scratch = tempfile::tempdir_in(&root).unwrap();
    // Some shares do not implement file locks. Report their I/O failure
    // immediately instead of claiming that another writer owns this new file.
    if let Err(err) =
        crate::lock::StoreLock::acquire(&scratch.path().join("LOCK"), std::time::Duration::ZERO)
    {
        eprintln!("scratch lock error={err}");
        assert_eq!(err.code, crate::HistoryErrorCode::Io);
    }
    let project = tempfile::tempdir().unwrap();
    let local = tempfile::tempdir().unwrap();
    let store_dir = local.path().join("history");
    let reserve = scratch.path().join("reserve");
    let options = OpenOptions {
        cas_storage: CasStorageMode::ChunkedCompressed,
        ..Default::default()
    };
    let mut store = Store::create(&store_dir, "t03", "test", options.clone()).unwrap();
    let source = project.path().join("avatar.bin");
    fs::write(&source, vec![11; 128 << 10]).unwrap();
    let old = store
        .capture(project.path(), CaptureReason::Manual)
        .unwrap();
    store.protect(&old.point_id, true).unwrap();
    fs::write(&reserve, vec![42; 24 << 20]).unwrap();
    let mut data = vec![0; 12 << 20];
    getrandom::fill(&mut data).unwrap();
    fs::write(&source, &data).unwrap();
    // Only stage the large objects on the bounded volume. WSL's file share does
    // not support the exclusive store lock. Keep the real lock, catalog and index local.
    store.limited_stage = Some(scratch.path().join("stage"));
    let failure = store
        .capture(project.path(), CaptureReason::BeforeImport)
        .unwrap_err();
    let left = space(&root).1;
    eprintln!("remaining={left} error={failure}");
    assert!(left < 65536);
    #[cfg(windows)]
    assert!(failure.message.contains("(os error 112)"), "{failure}");
    assert_eq!(
        failure.publish_status,
        crate::HistoryPublishStatus::NotPublished
    );
    assert_eq!(failure.code, crate::HistoryErrorCode::Io);
    assert_eq!(store.list_unverified().unwrap().len(), 1);
    drop(store);
    fs::remove_file(&reserve).unwrap();
    let mut store = Store::open(store_dir, options).unwrap();
    assert!(store.recover().unwrap().published.is_empty());
    assert_eq!(store.list().unwrap().len(), 1);
    let dest = tempfile::tempdir().unwrap();
    let plan = store
        .plan_export(&old.point_id, &dest.path().join("restored"))
        .unwrap();
    store.export(&plan).unwrap();
    assert_eq!(
        fs::read(plan.destination.join("avatar.bin")).unwrap(),
        vec![11; 128 << 10]
    );
    let retry = store
        .capture(project.path(), CaptureReason::BeforeImport)
        .unwrap();
    assert!(store.verify(&retry.point_id).unwrap());
    assert!(store.verify(&old.point_id).unwrap());
}
