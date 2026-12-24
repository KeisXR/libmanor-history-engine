#[path = "common/mod.rs"]
mod common;

use libmanor_history::{CaptureReason, CasStorageMode, OpenOptions, Store};
use std::fs;

#[test]
fn reduced_tree_reuse_does_not_store_point_path_product() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let input = tmp.path().join("input");
    for dir in 0..4 {
        let folder = input.join(format!("d{dir}"));
        fs::create_dir_all(&folder).unwrap();
        for file in 0..20 {
            fs::write(folder.join(format!("f{file}.mat")), b"same").unwrap();
        }
    }
    let mut opened = Store::create(&store, "proj", "Avatar", OpenOptions::default()).unwrap();
    let mut ids = Vec::new();
    for version in 0..5 {
        fs::write(input.join("d0").join("f0.mat"), format!("v{version}")).unwrap();
        ids.push(
            opened
                .capture(&input, CaptureReason::Manual)
                .unwrap()
                .point_id,
        );
    }
    let entries = opened.index_entry_count().unwrap();
    let product = 5 * 4 * 20;
    assert!(
        entries < product * 4,
        "entries {entries} look like a cartesian product"
    );
    assert!(opened.index_lookup(&ids[4], "d0/f0.mat").unwrap().is_some());
    assert!(opened
        .index_lookup(&ids[0], "d3/f19.mat")
        .unwrap()
        .is_some());
}

#[test]
fn parallel_stage_raw_deduplicates_and_rechecks_sources() {
    parallel_stage_roundtrip(CasStorageMode::Raw);
}

#[test]
fn parallel_stage_chunked_deduplicates_and_rechecks_sources() {
    parallel_stage_roundtrip(CasStorageMode::ChunkedCompressed);
}

fn parallel_stage_roundtrip(mode: CasStorageMode) {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir(&input).unwrap();
    let original = vec![17u8; 5 * 1024 * 1024];
    let short = vec![22u8; 64 * 1024];
    for i in 0..4 {
        fs::write(input.join(format!("copy{i}")), &original).unwrap();
    }
    fs::write(input.join("short"), &short).unwrap();
    let mut store = Store::create(
        &tmp.path().join("store"),
        "proj",
        "Avatar",
        OpenOptions {
            cas_storage: mode,
            ..Default::default()
        },
    )
    .unwrap();
    let first = store.capture(&input, CaptureReason::WorkingBackup).unwrap();
    let unique = (original.len() + short.len()) as u64;
    assert!(first.stage_bytes_written > 0);
    match mode {
        CasStorageMode::Raw => assert_eq!(first.stage_bytes_written, unique),
        CasStorageMode::ChunkedCompressed => assert!(first.stage_bytes_written < unique),
    }
    let same = store.capture(&input, CaptureReason::WorkingBackup).unwrap();
    assert!(same.reused);
    assert_eq!(same.point_id, first.point_id);
    assert_eq!(same.stage_bytes_written, 0);
    assert_eq!(same.reread_bytes, unique + 3 * original.len() as u64);

    let mut changed = original.clone();
    changed[17] ^= 1;
    fs::write(input.join("copy0"), &changed).unwrap();
    let next = store.capture(&input, CaptureReason::WorkingBackup).unwrap();
    assert!(!next.reused);
    assert_ne!(next.point_id, first.point_id);
    assert!(store.verify(&first.point_id).unwrap());
    let dest = tmp.path().join("out");
    let plan = store.plan_export(&next.point_id, &dest).unwrap();
    store.export(&plan).unwrap();
    for i in 0..4 {
        let expected = if i == 0 { &changed } else { &original };
        assert!(fs::read(dest.join(format!("copy{i}"))).unwrap() == *expected);
    }
    assert!(fs::read(dest.join("short")).unwrap() == short);
}
