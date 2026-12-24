use libmanor_history::{CaptureReason, DeadPointSummary, OpenOptions, Store};
use std::fs;

fn init_store_and_input() -> (tempfile::TempDir, Store, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input_dir = tmp.path().join("input");
    fs::create_dir_all(&input_dir).unwrap();
    fs::write(input_dir.join("scene.txt"), b"initial").unwrap();
    let store = Store::create(&store_dir, "proj-visual", "Avatar", OpenOptions::default()).unwrap();
    (tmp, store, input_dir)
}

#[test]
fn capture_outcome_content_id_matches_list_unverified_list_and_describe() {
    let (_tmp, mut store, input) = init_store_and_input();
    let out = store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(!out.reused);
    assert_eq!(out.content_id.len(), 64);
    assert!(out.content_id.chars().all(|c| c.is_ascii_hexdigit()));

    let unverified = store.list_unverified().unwrap();
    assert_eq!(unverified.len(), 1);
    assert_eq!(unverified[0].point_id, out.point_id);
    assert_eq!(unverified[0].content_id, out.content_id);

    let verified = store.list().unwrap();
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0].point_id, out.point_id);
    assert_eq!(verified[0].content_id, out.content_id);

    let described = store.describe(&out.point_id).unwrap();
    assert_eq!(described.point_id, out.point_id);
    assert_eq!(described.content_id, out.content_id);
    assert!(store.dead_points().unwrap().is_empty());
}

#[test]
fn consecutive_working_backup_reuse_returns_same_point_id_and_content_id() {
    let (_tmp, mut store, input) = init_store_and_input();

    let first = store.capture(&input, CaptureReason::WorkingBackup).unwrap();
    assert!(!first.reused);

    let second = store.capture(&input, CaptureReason::WorkingBackup).unwrap();
    assert!(second.reused);
    assert_eq!(second.point_id, first.point_id);
    assert_eq!(second.op_id, first.op_id);
    assert_eq!(second.content_id, first.content_id);

    let listed = store.list_unverified().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].point_id, first.point_id);
    assert_eq!(listed[0].content_id, first.content_id);
}

#[test]
fn promote_working_backup_preserves_point_id_and_content_id() {
    let (_tmp, mut store, input) = init_store_and_input();

    let captured = store.capture(&input, CaptureReason::WorkingBackup).unwrap();
    let before = store.describe(&captured.point_id).unwrap();
    assert_eq!(before.reason, "working_backup");
    assert_eq!(before.content_id, captured.content_id);

    store.promote_working_backup(&captured.point_id).unwrap();

    let after = store.describe(&captured.point_id).unwrap();
    assert_eq!(after.point_id, captured.point_id);
    assert_eq!(after.content_id, captured.content_id);
    assert_eq!(after.reason, "saved_backup");

    let listed = store.list_unverified().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].point_id, captured.point_id);
    assert_eq!(listed[0].content_id, captured.content_id);
    assert_eq!(listed[0].reason, "saved_backup");
}

#[test]
fn sixth_working_backup_rotates_oldest_into_dead_points_as_expired() {
    let (_tmp, mut store, input) = init_store_and_input();
    let mut captured = Vec::new();

    for i in 0..6 {
        fs::write(input.join("scene.txt"), format!("working-v{i}")).unwrap();
        let outcome = store.capture(&input, CaptureReason::WorkingBackup).unwrap();
        assert!(!outcome.reused);
        captured.push(outcome);
    }

    let live = store.list_unverified().unwrap();
    assert_eq!(live.len(), 5);
    assert!(live.iter().all(|p| p.point_id != captured[0].point_id));

    let dead = store.dead_points().unwrap();
    assert_eq!(dead.len(), 1);
    let oldest = &dead[0];
    assert_eq!(oldest.point_id, captured[0].point_id);
    assert_eq!(oldest.op_id, captured[0].op_id);
    assert_eq!(oldest.content_id, captured[0].content_id);
    assert!(oldest.expired);
    assert!(oldest.delete_op_id.starts_with("expiry-"));
    assert!(oldest.delete_generation > 0);

    // Ensure DeadPointSummary round-trips via serde.
    let json = serde_json::to_string(oldest).unwrap();
    let parsed: DeadPointSummary = serde_json::from_str(&json).unwrap();
    assert_eq!(&parsed, oldest);
}

#[test]
fn logical_delete_moves_point_into_dead_points_as_not_expired_and_sorted() {
    let (_tmp, mut store, input) = init_store_and_input();

    fs::write(input.join("scene.txt"), b"v1").unwrap();
    let first = store.capture(&input, CaptureReason::Manual).unwrap();
    fs::write(input.join("scene.txt"), b"v2").unwrap();
    let second = store.capture(&input, CaptureReason::Manual).unwrap();

    store.logical_delete(&second.point_id).unwrap();
    store.logical_delete(&first.point_id).unwrap();

    assert!(store.list_unverified().unwrap().is_empty());

    let dead = store.dead_points().unwrap();
    assert_eq!(dead.len(), 2);

    // Sorted by (delete_generation, point_id), so `second` (deleted first) precedes `first`.
    assert_eq!(dead[0].point_id, second.point_id);
    assert_eq!(dead[0].op_id, second.op_id);
    assert_eq!(dead[0].content_id, second.content_id);
    assert!(!dead[0].expired);
    assert!(!dead[0].delete_op_id.starts_with("expiry-"));

    assert_eq!(dead[1].point_id, first.point_id);
    assert_eq!(dead[1].op_id, first.op_id);
    assert_eq!(dead[1].content_id, first.content_id);
    assert!(!dead[1].expired);
    assert!(!dead[1].delete_op_id.starts_with("expiry-"));
    assert!(dead[0].delete_generation < dead[1].delete_generation);
}
