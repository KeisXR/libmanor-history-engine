#[path = "common/mod.rs"]
mod common;

use common::*;
use libmanor_history::{CaptureReason, HistoryErrorCode, OpenOptions, Store};
use std::fs;
use std::path::Path;

fn remove_git_object(store: &Path, oid: &str) {
    let path = store
        .join("repo.git")
        .join("objects")
        .join(&oid[0..2])
        .join(&oid[2..]);
    #[cfg(windows)]
    {
        #[allow(clippy::permissions_set_readonly_false)]
        {
            let mut perms = fs::metadata(&path).unwrap().permissions();
            perms.set_readonly(false);
            fs::set_permissions(&path, perms).unwrap();
        }
    }
    fs::remove_file(&path).unwrap();
}

fn find_blob_oid_in_point(store: &Path, point_id: &str, tree_kind: &str, rel: &str) -> String {
    let cat = catalog(store);
    git_ok(
        store,
        &[
            "rev-parse",
            &format!("{cat}:live/{point_id}/{tree_kind}/{rel}"),
        ],
    )
}

#[test]
fn r1_missing_small_blob_after_publish_marks_b_missing_and_rescues_a() {
    let (fx, a, expected_a) = setup_a();
    prepare_b(&fx);
    fs::write(
        fx.input.join("Materials/only_b.mat"),
        b"color: unique-to-b\n",
    )
    .unwrap();
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);

    let blob_oid = find_blob_oid_in_point(&fx.store, &b.point_id, "files", "Materials/only_b.mat");
    remove_git_object(&fx.store, &blob_oid);

    let mut store = recover_twice(&fx.store);
    assert!(
        !store.verify(&b.point_id).unwrap(),
        "R1: B must not verify when its small Git blob is missing"
    );
    let desc_b = store.describe(&b.point_id).unwrap();
    assert!(
        !desc_b.available,
        "R1: describe(B) must report unavailable when small Git blob is missing"
    );
    let plan_b = store
        .plan_export(&b.point_id, &fx.tmp.path().join("out-b"))
        .unwrap();
    assert!(
        !plan_b.missing.is_empty(),
        "R1: plan_export(B) must report missing small blob"
    );

    assert!(store.describe(&a).unwrap().available);
    let got_a = export_point(&mut store, &a, &fx.tmp.path().join("out-a"));
    assert_eq!(got_a, expected_a);
}

#[test]
fn r1_missing_small_blob_before_publish_blocks_auto_promote() {
    let (fx, a, expected_a) = setup_a();
    prepare_b(&fx);
    fs::write(
        fx.input.join("Materials/only_b_sealed.mat"),
        b"color: unique-to-sealed-b\n",
    )
    .unwrap();
    crash(
        "sealed",
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
    let op = unfinished_ops(&fx.store).into_iter().next().unwrap();
    let seal_bytes = fs::read(fx.store.join("ops").join(&op).join("sealed.json")).unwrap();
    let seal_json: serde_json::Value = serde_json::from_slice(&seal_bytes).unwrap();
    let files_tree = seal_json["files_tree"].as_str().unwrap();
    let blob_oid = git_ok(
        &fx.store,
        &[
            "rev-parse",
            &format!("{files_tree}:Materials/only_b_sealed.mat"),
        ],
    );
    remove_git_object(&fx.store, &blob_oid);

    let mut store = recover_twice(&fx.store);
    let points = store.list().unwrap();
    assert_eq!(
        points.len(),
        1,
        "R1: sealed candidate with missing small blob must NOT auto-promote"
    );
    assert_eq!(points[0].point_id, a);
    let got_a = export_point(&mut store, &a, &fx.tmp.path().join("out-a"));
    assert_eq!(got_a, expected_a);
}

#[test]
fn r1_corrupt_meta_blob_on_b_allows_describe_and_export_of_a() {
    let (fx, a, expected_a) = setup_a();
    prepare_b(&fx);
    fs::write(
        fx.input.join("Materials/only_b_meta.mat"),
        b"color: unique-meta\n",
    )
    .unwrap();
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);

    let meta_oid =
        find_blob_oid_in_point(&fx.store, &b.point_id, "meta", "Materials/only_b_meta.mat");
    remove_git_object(&fx.store, &meta_oid);

    let mut store = open_store(&fx.store);
    let desc_a = store
        .describe(&a)
        .expect("R1: describe(A) must succeed even if B has corrupt metadata");
    assert!(desc_a.available);
    let got_a = export_point(&mut store, &a, &fx.tmp.path().join("out-a"));
    assert_eq!(got_a, expected_a);

    let listed = store
        .list()
        .expect("R1: list() must not fail when one point has corrupt metadata");
    let listed_b = listed.iter().find(|p| p.point_id == b.point_id).unwrap();
    assert!(!listed_b.available);
}

#[test]
fn r3_corrupt_catalog_ref_is_not_treated_as_empty_store() {
    let (fx, _a, _expected_a) = setup_a();
    let ref_file = fx.store.join("repo.git/refs/libmanor/catalog");
    fs::write(&ref_file, b"not-a-valid-oid\n").unwrap();

    let inspect_res = Store::inspect(&fx.store, OpenOptions::default());
    assert!(
        inspect_res.is_err(),
        "R3: corrupt catalog ref must return an error, not look like an empty store"
    );

    let mut store = open_store(&fx.store);
    assert!(
        store.list().is_err(),
        "R3: list() on corrupt catalog ref must fail"
    );
    let rec = store.recover();
    assert!(
        rec.is_err(),
        "R3: recover() on corrupt catalog ref must not treat store as empty"
    );
}

#[test]
fn r3_corrupt_done_json_does_not_delete_pending_ref() {
    let (fx, _a, _expected_a) = setup_a();
    prepare_b(&fx);
    crash(
        "sealed",
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
    let op = unfinished_ops(&fx.store).into_iter().next().unwrap();
    let pending_before = ref_oid(&fx.store, &format!("refs/libmanor/pending/{op}")).unwrap();
    fs::write(fx.store.join("ops").join(&op).join("done.json"), b"{broken").unwrap();

    let mut store = open_store(&fx.store);
    let report = store.recover().unwrap();
    assert!(
        report.held.contains(&op),
        "R3: corrupt done.json must be held"
    );
    assert_eq!(
        ref_oid(&fx.store, &format!("refs/libmanor/pending/{op}")).as_deref(),
        Some(pending_before.as_str()),
        "R3: corrupt done.json must NOT delete pending ref"
    );
}

#[test]
fn r3_done_json_mismatched_pending_ref_is_not_deleted() {
    let (fx, _a, _expected_a) = setup_a();
    prepare_b(&fx);
    crash(
        "sealed",
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
    let op = unfinished_ops(&fx.store).into_iter().next().unwrap();
    let pending_before = ref_oid(&fx.store, &format!("refs/libmanor/pending/{op}")).unwrap();
    let other = catalog(&fx.store);
    assert_ne!(pending_before, other);
    fs::write(
        fx.store.join("ops").join(&op).join("done.json"),
        other.as_bytes(),
    )
    .unwrap();

    let mut store = open_store(&fx.store);
    let report = store.recover().unwrap();
    assert!(
        report.held.contains(&op),
        "R3: mismatched done.json/pending must be held"
    );
    assert_eq!(
        ref_oid(&fx.store, &format!("refs/libmanor/pending/{op}")).as_deref(),
        Some(pending_before.as_str()),
        "R3: done.json with different candidate must NOT delete pending ref"
    );
}

#[test]
fn r5_mid_export_failure_leaves_destination_clean() {
    let (fx, a, _expected_a) = setup_a();
    let mut store = open_store(&fx.store);
    let dest = fx.tmp.path().join("partial-dest");
    let plan = store.plan_export(&a, &dest).unwrap();
    assert!(plan.missing.is_empty());

    // Delete a small Git blob after planning so export fails mid-way.
    let blob_oid = find_blob_oid_in_point(&fx.store, &a, "files", "Materials/hair.mat");
    remove_git_object(&fx.store, &blob_oid);

    let err = store.export(&plan).unwrap_err();
    let _ = err;
    let clean = !dest.exists() || fs::read_dir(&dest).unwrap().next().is_none();
    assert!(
        clean,
        "R5: failed export must not leave partial files in destination"
    );
}

#[test]
fn s4_logical_delete_rejects_protected_point() {
    let (fx, a, _expected_a) = setup_a();
    let mut store = open_store(&fx.store);
    let err = store
        .logical_delete(&a)
        .expect_err("Section 4: protected point must not be logically deleted");
    assert_eq!(err.code, HistoryErrorCode::Conflict);
    assert!(store.list().unwrap().iter().any(|p| p.point_id == a));

    store.protect(&a, false).unwrap();
    store.logical_delete(&a).unwrap();
    assert!(!store.list().unwrap().iter().any(|p| p.point_id == a));
}

#[test]
fn s4_captured_at_is_real_timestamp_not_literal_captured() {
    let (fx, _a, _expected_a) = setup_a();
    let db = current_db(&fx.store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let ts: String = conn
        .query_row("SELECT captured_at FROM points LIMIT 1", [], |r| r.get(0))
        .unwrap();
    assert_ne!(
        ts, "captured",
        "Section 4: captured_at must be a real timestamp"
    );
    assert!(
        ts.ends_with('Z') && ts.contains('T') && ts.len() >= 20,
        "Section 4: expected RFC3339 UTC timestamp, got {ts}"
    );
}

#[test]
fn s4_index_validation_detects_empty_db_wrong_store_id_and_missing_rows() {
    let (fx, a, _expected_a) = setup_a();
    let inspect = Store::inspect(&fx.store, OpenOptions::default()).unwrap();

    // 1. index_state.store_id must match real store_id
    let db = current_db(&fx.store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    let stored_id: String = conn
        .query_row("SELECT store_id FROM index_state LIMIT 1", [], |r| r.get(0))
        .unwrap();
    drop(conn);
    assert_eq!(
        stored_id, inspect.store_id,
        "Section 4: index_state.store_id must equal actual store_id"
    );

    // 2. Missing row in point_roots must trigger rebuild
    let db = current_db(&fx.store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("DELETE FROM point_roots WHERE point_id=?1", [&a])
        .unwrap();
    drop(conn);
    let mut store = open_store(&fx.store);
    let rep = store.recover().unwrap();
    assert!(
        rep.index_rebuilt,
        "Section 4: missing point_roots row must trigger rebuild"
    );

    // 3. Corrupted child_oid in tree_entries must trigger rebuild
    let db = current_db(&fx.store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE tree_entries SET child_oid='0000000000000000000000000000000000000000' WHERE rowid = (SELECT rowid FROM tree_entries LIMIT 1)",
        [],
    )
    .unwrap();
    drop(conn);
    let rep = store.recover().unwrap();
    assert!(
        rep.index_rebuilt,
        "Section 4: wrong child_oid in tree_entries must trigger rebuild"
    );

    // 4. Wrong store_id in index_state must trigger rebuild
    let db = current_db(&fx.store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("UPDATE index_state SET store_id='other-store'", [])
        .unwrap();
    drop(conn);
    let rep = store.recover().unwrap();
    assert!(
        rep.index_rebuilt,
        "Section 4: foreign store_id in index_state must trigger rebuild"
    );

    // 5. Empty 0-byte SQLite file must trigger rebuild cleanly (not error)
    let db = current_db(&fx.store);
    fs::write(&db, b"").unwrap();
    let rep = store.recover().unwrap();
    assert!(
        rep.index_rebuilt,
        "Section 4: empty 0-byte SQLite file must trigger rebuild"
    );
}

#[test]
fn r2_same_size_overwrite_is_detected_and_not_published() {
    let (fx, _a, _expected_a) = setup_a();
    fs::write(fx.input.join("Materials/hair.mat"), b"color: aaaa\r\n").unwrap();
    fs::write(fx.input.join("Materials/body.mat"), b"color: 1111\n").unwrap();

    let hair_path = fx.input.join("Materials/hair.mat");
    let body_path = fx.input.join("Materials/body.mat");
    libmanor_history::set_test_sync_hook(Some(Box::new(move |point, detail| {
        if point == "after_file_read" && detail == "Materials/body.mat" {
            // Overwrite already-read body.mat and not-yet-read hair.mat with same lengths.
            fs::write(&body_path, b"color: 2222\n").unwrap();
            fs::write(&hair_path, b"color: bbbb\r\n").unwrap();
        }
    })));
    let mut store = open_store(&fx.store);
    let res = store.capture(&fx.input, CaptureReason::Manual);
    libmanor_history::set_test_sync_hook(None);

    assert!(
        res.is_err(),
        "R2: same-size overwrite mid-capture must be rejected"
    );
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn r2_same_size_file_replacement_is_detected_and_not_published() {
    let (fx, _a, _expected_a) = setup_a();
    fs::write(fx.input.join("Materials/body.mat"), b"color: 1111\n").unwrap();

    let body_path = fx.input.join("Materials/body.mat");
    let replacement = fx.tmp.path().join("replacement.mat");
    fs::write(&replacement, b"color: 9999\n").unwrap();
    libmanor_history::set_test_sync_hook(Some(Box::new(move |point, detail| {
        if point == "after_file_read" && detail == "Materials/body.mat" {
            fs::remove_file(&body_path).unwrap();
            fs::rename(&replacement, &body_path).unwrap();
        }
    })));
    let mut store = open_store(&fx.store);
    let res = store.capture(&fx.input, CaptureReason::Manual);
    libmanor_history::set_test_sync_hook(None);

    assert!(
        res.is_err(),
        "R2: same-size file replacement mid-capture must be rejected"
    );
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn r2_same_size_timestamp_preserved_overwrite_is_detected() {
    let (fx, _a, _expected_a) = setup_a();
    let body_path = fx.input.join("Materials/body.mat");
    fs::write(&body_path, b"color: 1111\n").unwrap();
    let orig_mtime = fs::metadata(&body_path).unwrap().modified().unwrap();

    let body_clone = body_path.clone();
    libmanor_history::set_test_sync_hook(Some(Box::new(move |point, detail| {
        if point == "after_file_read" && detail == "Materials/body.mat" {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&body_clone)
                .unwrap();
            use std::io::Write;
            f.write_all(b"color: 7777\n").unwrap();
            f.sync_all().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
    })));
    let mut store = open_store(&fx.store);
    let res = store.capture(&fx.input, CaptureReason::Manual);
    libmanor_history::set_test_sync_hook(None);

    assert!(
        res.is_err(),
        "R2: same-size mtime-preserved overwrite mid-capture must be rejected"
    );
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn r1_unverified_missing_verified_states_are_distinguished() {
    let (fx, a, _expected_a) = setup_a();
    prepare_b(&fx);
    fs::write(fx.input.join("Materials/only_b_status.mat"), b"b-only\n").unwrap();
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);

    let blob_oid = find_blob_oid_in_point(
        &fx.store,
        &b.point_id,
        "files",
        "Materials/only_b_status.mat",
    );
    remove_git_object(&fx.store, &blob_oid);

    let store = open_store(&fx.store);
    let unverified = store.list_unverified().unwrap();
    assert_eq!(unverified.len(), 2);
    assert!(unverified
        .iter()
        .all(|p| p.status == libmanor_history::VerificationStatus::Unverified && !p.available));

    let verified_list = store.list().unwrap();
    let pa = verified_list.iter().find(|p| p.point_id == a).unwrap();
    let pb = verified_list
        .iter()
        .find(|p| p.point_id == b.point_id)
        .unwrap();
    assert_eq!(pa.status, libmanor_history::VerificationStatus::Verified);
    assert_eq!(pb.status, libmanor_history::VerificationStatus::Missing);
}

#[test]
fn r1_intent_mismatch_blocks_auto_promote() {
    let (fx, a, expected_a) = setup_a();
    prepare_b(&fx);
    crash(
        "sealed",
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
    let op = unfinished_ops(&fx.store).into_iter().next().unwrap();
    fs::write(
        fx.store.join("ops").join(&op).join("intent.json"),
        br#"{"from":null,"op_id":"wrong","point_id":"wrong","reason":"manual"}"#,
    )
    .unwrap();

    let mut store = recover_twice(&fx.store);
    assert_eq!(store.list().unwrap().len(), 1);
    assert_eq!(
        export_point(&mut store, &a, &fx.tmp.path().join("out-a")),
        expected_a
    );
}

#[test]
fn r2_coordinator_generation_change_blocks_capture() {
    struct ChangingCoord;
    impl libmanor_history::CaptureCoordinator for ChangingCoord {
        fn begin_generation(&mut self) -> libmanor_history::Result<Option<u64>> {
            Ok(Some(1))
        }
        fn end_generation(&mut self, _start: Option<u64>) -> libmanor_history::Result<bool> {
            Ok(false)
        }
    }

    let (fx, _a, _expected_a) = setup_a();
    prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let mut coord = ChangingCoord;
    let err = store
        .capture_with_coordinator(&fx.input, CaptureReason::Manual, &mut coord)
        .unwrap_err();
    assert_eq!(err.code, HistoryErrorCode::Conflict);
    assert_eq!(store.list().unwrap().len(), 1);
}

#[test]
fn r3_post_publish_failures_report_published_and_recover_without_duplicates() {
    for inject_name in ["receipt_fail", "done_fail", "delete_pending_fail"] {
        let (fx, a, _expected_a) = setup_a();
        let expected_b = prepare_b(&fx);
        let mut store = open_store(&fx.store);
        libmanor_history::set_test_inject(Some(inject_name.into()));
        let outcome = store
            .capture(&fx.input, CaptureReason::Manual)
            .expect("R3: post-publish failure must still return Ok with published=true");
        libmanor_history::set_test_inject(None);

        assert!(outcome.published, "{inject_name}: published must be true");
        assert_eq!(
            outcome.publish_status,
            libmanor_history::HistoryPublishStatus::PublishedPendingPostProcess,
            "{inject_name}: must report PublishedPendingPostProcess"
        );
        assert!(outcome.post_process_pending, "{inject_name}");
        drop(store);

        let mut store = recover_twice(&fx.store);
        let points = store.list().unwrap();
        assert_eq!(points.len(), 2, "{inject_name}: must not duplicate point");
        assert!(points.iter().any(|p| p.point_id == a));
        assert!(points.iter().any(|p| p.point_id == outcome.point_id));
        assert!(
            pending_ops(&fx.store).is_empty(),
            "{inject_name}: pending must be cleaned after recover"
        );
        let op_dir = fx.store.join("ops").join(&outcome.op_id);
        assert!(
            op_dir.join("receipt.json").exists(),
            "{inject_name}: receipt.json must exist after recover"
        );
        assert!(
            op_dir.join("done.json").exists(),
            "{inject_name}: done.json must exist after recover"
        );
        let got_b = export_point(&mut store, &outcome.point_id, &fx.tmp.path().join("out-b"));
        assert_eq!(got_b, expected_b, "{inject_name}");
    }
}

#[test]
fn r3_publish_confirm_failure_reports_uncertain_not_unpublished() {
    let (fx, _a, _expected_a) = setup_a();
    prepare_b(&fx);
    let mut store = open_store(&fx.store);
    libmanor_history::set_test_inject(Some("publish_confirm_fail".into()));
    let err = store.capture(&fx.input, CaptureReason::Manual).unwrap_err();
    libmanor_history::set_test_inject(None);
    assert_eq!(
        err.publish_status,
        libmanor_history::HistoryPublishStatus::Uncertain
    );
    assert!(err.target_id.is_some());
    drop(store);

    // Reconcile resolves the already-published op cleanly without creating a duplicate.
    let store = recover_twice(&fx.store);
    assert_eq!(store.list().unwrap().len(), 2);
    assert!(pending_ops(&fx.store).is_empty());
}

#[test]
fn r5_export_crash_resume_cancel_and_empty_dest_replacement() {
    let (fx, a, expected_a) = setup_a();

    // 1. Export into an existing empty directory replaces it cleanly.
    let existing_empty = fx.tmp.path().join("existing-empty");
    fs::create_dir_all(&existing_empty).unwrap();
    let mut store = open_store(&fx.store);
    let got = export_point(&mut store, &a, &existing_empty);
    assert_eq!(got, expected_a);
    assert!(store.list_incomplete_exports().unwrap().is_empty());
    drop(store);

    // 2. Forced kill mid-export leaves destination clean and allows resume_export.
    let dest_resume = fx.tmp.path().join("dest-resume");
    fs::create_dir_all(&dest_resume).unwrap();
    crash(
        "export_mid",
        &[
            "export",
            fx.store.to_str().unwrap(),
            &a,
            dest_resume.to_str().unwrap(),
        ],
    );
    assert!(
        fs::read_dir(&dest_resume).unwrap().next().is_none(),
        "R5: crashed export must leave empty destination completely untouched"
    );
    let mut store = open_store(&fx.store);
    let incomplete = store.list_incomplete_exports().unwrap();
    assert_eq!(incomplete.len(), 1);
    let exp_id = incomplete[0].export_id.clone();
    assert!(incomplete[0].stage_root.exists());
    store.resume_export(&exp_id).unwrap();
    assert_eq!(snapshot(&dest_resume), expected_a);
    assert!(store.list_incomplete_exports().unwrap().is_empty());
    assert!(!incomplete[0].stage_root.exists());
    drop(store);

    // 3. Forced kill mid-export followed by cancel_export cleans only its stage without touching destination.
    let dest_cancel = fx.tmp.path().join("dest-cancel");
    fs::create_dir_all(&dest_cancel).unwrap();
    crash(
        "export_mid",
        &[
            "export",
            fx.store.to_str().unwrap(),
            &a,
            dest_cancel.to_str().unwrap(),
        ],
    );
    let mut store = open_store(&fx.store);
    let incomplete = store.list_incomplete_exports().unwrap();
    assert_eq!(incomplete.len(), 1);
    let stage_root = incomplete[0].stage_root.clone();
    store.cancel_export(&incomplete[0].export_id).unwrap();
    assert!(!stage_root.exists());
    assert!(dest_cancel.exists());
    assert!(fs::read_dir(&dest_cancel).unwrap().next().is_none());
    assert!(store.list_incomplete_exports().unwrap().is_empty());
}
