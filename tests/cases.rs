#[path = "common/mod.rs"]
mod common;

use common::*;
use libmanor_history::CaptureReason;
use std::fs;

fn restorable_labels(
    store: &libmanor_history::Store,
    a: &str,
    b: Option<&str>,
    c: Option<&str>,
    d: Option<&str>,
) -> String {
    let available = available_ids(store);
    let mut labels = String::new();
    if available.iter().any(|id| id == a) {
        labels.push('A');
    }
    if b.is_some_and(|id| available.iter().any(|got| got == id)) {
        labels.push('B');
    }
    if c.is_some_and(|id| available.iter().any(|got| got == id)) {
        labels.push('C');
    }
    if d.is_some_and(|id| available.iter().any(|got| got == id)) {
        labels.push('D');
    }
    labels
}

fn assert_export(
    store: &mut libmanor_history::Store,
    point: &str,
    dest: &std::path::Path,
    expected: &[(String, Vec<u8>)],
    case: &str,
) {
    let got = export_point(store, point, dest);
    assert_eq!(got, expected, "{case} export mismatch for {point}");
}

fn crash_capture(fx: &Fixture, stage: &str) {
    crash(
        stage,
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
}

fn crash_recover(fx: &Fixture, stage: &str) {
    crash(stage, &["recover", fx.store.to_str().unwrap()]);
}

#[test]
fn b01_intent() {
    stage_ab("B01", "intent", "A");
}
#[test]
fn b02_partial_cas() {
    stage_ab("B02", "partial_cas", "A");
}
#[test]
fn b03_unsealed() {
    stage_ab("B03", "unsealed", "A");
}
#[test]
fn b04_sealed() {
    stage_ab("B04", "sealed", "AB");
}
#[test]
fn b05_ready_cas() {
    stage_ab("B05", "ready_cas", "AB");
}
#[test]
fn b06_verified() {
    stage_ab("B06", "verified", "AB");
}
#[test]
fn b07_published() {
    stage_ab("B07", "published", "AB");
}
#[test]
fn b08_sqlite_begin() {
    stage_ab("B08", "sqlite_begin", "AB");
}
#[test]
fn b09_sqlite_committed() {
    stage_ab("B09", "sqlite_committed", "AB");
}
#[test]
fn b10_indexed() {
    stage_ab("B10", "indexed", "AB");
}
#[test]
fn b11_receipt() {
    stage_ab("B11", "receipt", "AB");
}

fn stage_ab(case: &str, stage: &str, expect: &str) {
    let (fx, a, expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    crash_capture(&fx, stage);
    let mut store = recover_twice(&fx.store);
    let points = store.list().unwrap();
    let b = points
        .iter()
        .find(|p| p.point_id != a)
        .map(|p| p.point_id.clone());
    let labels = restorable_labels(&store, &a, b.as_deref(), None, None);
    assert_eq!(labels, expect, "{case}");
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        case,
    );
    if expect.contains('B') {
        let b = b.expect("B point");
        assert_export(
            &mut store,
            &b,
            &fx.tmp.path().join("out-b"),
            &expected_b,
            case,
        );
    } else {
        assert!(
            b.is_none() || !available_ids(&store).contains(b.as_ref().unwrap()),
            "{case} B must not be restorable"
        );
    }
}

fn index_fault(case: &str, mutate: impl FnOnce(&Fixture)) {
    let (fx, a, expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    mutate(&fx);
    let mut store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, Some(&b.point_id), None, None),
        "AB",
        "{case}"
    );
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        case,
    );
    assert_export(
        &mut store,
        &b.point_id,
        &fx.tmp.path().join("out-b"),
        &expected_b,
        case,
    );
}

#[test]
fn b12_db_deleted() {
    index_fault("B12", |fx| {
        fs::remove_file(current_db(&fx.store)).unwrap();
    });
}

#[test]
fn b13_db_header() {
    index_fault("B13", |fx| {
        let db = current_db(&fx.store);
        let mut bytes = fs::read(&db).unwrap();
        bytes[..16].copy_from_slice(b"corrupt sqlite!!");
        fs::write(&db, bytes).unwrap();
        assert!(db.exists());
    });
}

#[test]
fn b14_stale() {
    let (fx, a, expected_a) = setup_a();
    // Snapshot the pre-B index generation directory so CURRENT can be reverted to a genuinely stale index
    // even when normal capture updates the active SQLite incrementally.
    let stale_name = "gen-stale-snapshot";
    let stale_src = current_db(&fx.store).parent().unwrap().to_path_buf();
    let stale_dst = fx.store.join("index").join(stale_name);
    fs::create_dir_all(&stale_dst).unwrap();
    for entry in fs::read_dir(&stale_src).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_file() {
            fs::copy(entry.path(), stale_dst.join(entry.file_name())).unwrap();
        }
    }
    let expected_b = prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    fs::write(fx.store.join("index/CURRENT"), stale_name).unwrap();
    let mut store = open_store(&fx.store);
    let rep = store.recover().unwrap();
    assert!(rep.index_rebuilt, "B14: stale index must trigger rebuild");
    drop(store);
    let mut store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, Some(&b.point_id), None, None),
        "AB"
    );
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        "B14",
    );
    assert_export(
        &mut store,
        &b.point_id,
        &fx.tmp.path().join("out-b"),
        &expected_b,
        "B14",
    );
}

#[test]
fn b15_silent_row_loss() {
    let (fx, a, expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let db = current_db(&fx.store);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("DELETE FROM points WHERE point_id=?1", [&a])
        .unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    drop(conn);
    let mut store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, Some(&b.point_id), None, None),
        "AB"
    );
    assert!(store
        .list()
        .unwrap()
        .iter()
        .any(|p| p.point_id == a && p.protected));
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        "B15",
    );
    assert_export(
        &mut store,
        &b.point_id,
        &fx.tmp.path().join("out-b"),
        &expected_b,
        "B15",
    );
}

#[test]
fn b16_rebuild_killed() {
    let (fx, a, expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let db = current_db(&fx.store);
    let mut bytes = fs::read(&db).unwrap();
    bytes[..16].copy_from_slice(b"corrupt sqlite!!");
    fs::write(&db, bytes).unwrap();
    crash("sqlite_begin", &["rebuild", fx.store.to_str().unwrap()]);
    let mut store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, Some(&b.point_id), None, None),
        "AB"
    );
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        "B16",
    );
    assert_export(
        &mut store,
        &b.point_id,
        &fx.tmp.path().join("out-b"),
        &expected_b,
        "B16",
    );
}

#[test]
fn b17_missing_cas() {
    cas_fault("B17", true);
}
#[test]
fn b18_wrong_cas() {
    cas_fault("B18", false);
}

fn cas_fault(case: &str, missing: bool) {
    let (fx, a, expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let path = cas_path(&fx.store, &texture(2));
    if missing {
        fs::remove_file(&path).unwrap();
    } else {
        fs::write(&path, vec![3u8; 80_000]).unwrap();
    }
    let mut store = recover_twice(&fx.store);
    let listed = store.list().unwrap();
    assert!(
        listed
            .iter()
            .any(|p| p.point_id == b.point_id && !p.available),
        "{case}"
    );
    assert_eq!(
        restorable_labels(&store, &a, Some(&b.point_id), None, None),
        "A"
    );
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        case,
    );
    let plan = store
        .plan_export(&b.point_id, &fx.tmp.path().join("out-b"))
        .unwrap();
    assert!(!plan.missing.is_empty());
    let _ = expected_b;
}

#[test]
fn b19_both_databases() {
    both_db("B19", false);
}
#[test]
fn b26_sealed_both_db() {
    both_db("B26", true);
}

fn both_db(case: &str, sealed_crash: bool) {
    let (fx, a, expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    if sealed_crash {
        crash_capture(&fx, "sealed");
    } else {
        let mut store = open_store(&fx.store);
        store.capture(&fx.input, CaptureReason::Manual).unwrap();
    }
    let db = current_db(&fx.store);
    if db.exists() {
        fs::write(&db, b"invalid index").unwrap();
    }
    let library = fx.tmp.path().join("library.sqlite");
    fs::write(&library, b"bad library").unwrap();
    let mut store = recover_twice(&fx.store);
    let points = store.list().unwrap();
    let b = points
        .iter()
        .find(|p| p.point_id != a)
        .unwrap()
        .point_id
        .clone();
    assert_eq!(
        restorable_labels(&store, &a, Some(&b), None, None),
        "AB",
        "{case}"
    );
    assert_eq!(fs::read(&library).unwrap(), b"bad library");
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        case,
    );
    assert_export(
        &mut store,
        &b,
        &fx.tmp.path().join("out-b"),
        &expected_b,
        case,
    );
}

#[test]
fn b20_pre_promote() {
    sealed_then_recover_crash("B20", "pre_promote");
}
#[test]
fn b21_post_promote() {
    sealed_then_recover_crash("B21", "post_promote");
}

fn sealed_then_recover_crash(case: &str, stage: &str) {
    let (fx, a, expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    crash_capture(&fx, "sealed");
    crash_recover(&fx, stage);
    let mut store = recover_twice(&fx.store);
    let points = store.list().unwrap();
    assert_eq!(points.len(), 2, "{case}");
    let b = points
        .iter()
        .find(|p| p.point_id != a)
        .unwrap()
        .point_id
        .clone();
    assert_eq!(restorable_labels(&store, &a, Some(&b), None, None), "AB");
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        case,
    );
    assert_export(
        &mut store,
        &b,
        &fx.tmp.path().join("out-b"),
        &expected_b,
        case,
    );
}

#[test]
fn b22_cancelled() {
    sealed_reject("B22", |fx| {
        let op = unfinished_ops(&fx.store).into_iter().next().unwrap();
        fs::write(
            fx.store.join("ops").join(op).join("cancelled.json"),
            b"{\"cancelled\":true}",
        )
        .unwrap();
    });
}
#[test]
fn b23_corrupt_stage() {
    sealed_reject("B23", |fx| {
        let op = unfinished_ops(&fx.store).into_iter().next().unwrap();
        let stage = fx.store.join("ops").join(op).join("stage");
        let file = fs::read_dir(stage).unwrap().next().unwrap().unwrap().path();
        let len = fs::metadata(&file).unwrap().len() as usize;
        fs::write(file, vec![b'x'; len]).unwrap();
    });
}
#[test]
fn b24_base_changed() {
    sealed_reject("B24", |fx| {
        let old = catalog(&fx.store);
        let tree = git_ok(&fx.store, &["rev-parse", &format!("{old}^{{tree}}")]);
        let new = git_ok(&fx.store, &["commit-tree", &tree, "-m", "unrelated"]);
        git_ok(
            &fx.store,
            &["update-ref", "refs/libmanor/catalog", &new, &old],
        );
    });
}
#[test]
fn b25_bad_proof() {
    sealed_reject("B25", |fx| {
        let op = unfinished_ops(&fx.store).into_iter().next().unwrap();
        fs::write(
            fx.store.join("ops").join(op).join("sealed.json"),
            b"{broken",
        )
        .unwrap();
    });
}

fn sealed_reject(case: &str, mutate: impl FnOnce(&Fixture)) {
    let (fx, a, expected_a) = setup_a();
    prepare_b(&fx);
    crash_capture(&fx, "sealed");
    mutate(&fx);
    let mut store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, None, None, None),
        "A",
        "{case}"
    );
    assert_eq!(store.list().unwrap().len(), 1, "{case}");
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        case,
    );
}

#[test]
fn b27_old_guard() {
    let (fx, a, _) = setup_a();
    let first = catalog(&fx.store);
    prepare_b(&fx);
    let mut store = open_store(&fx.store);
    store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let second = catalog(&fx.store);
    git_ok(
        &fx.store,
        &["update-ref", "refs/libmanor/previous", &first, ""],
    );
    let failed = git(
        &fx.store,
        &["update-ref", "refs/libmanor/previous", &second, ""],
    );
    assert!(!failed.status.success(), "legacy guard should fail");
    git_ok(
        &fx.store,
        &["update-ref", "refs/libmanor/previous", &second],
    );
    assert_eq!(
        ref_oid(&fx.store, "refs/libmanor/previous").unwrap(),
        second
    );
    let gen0 = ref_oid(&fx.store, "refs/libmanor/generations/00000000").unwrap();
    let again = git(
        &fx.store,
        &[
            "update-ref",
            "refs/libmanor/generations/00000000",
            &second,
            "",
        ],
    );
    assert!(!again.status.success());
    assert_eq!(
        ref_oid(&fx.store, "refs/libmanor/generations/00000000").unwrap(),
        gen0
    );
    let store = recover_twice(&fx.store);
    assert_eq!(store.list().unwrap().len(), 2);
    let _ = a;
}

#[test]
fn b28_chain() {
    let (fx, a, expected_a) = setup_a();
    let mut expected = vec![expected_a];
    let mut ids = vec![a];
    for (color, fill) in [("b", 2u8), ("c", 3), ("d", 4)] {
        write_point(&fx.input, color, &texture(fill));
        expected.push(snapshot(&fx.input));
        let mut store = open_store(&fx.store);
        ids.push(
            store
                .capture(&fx.input, CaptureReason::Manual)
                .unwrap()
                .point_id,
        );
    }
    let mut store = recover_twice(&fx.store);
    assert_eq!(store.list().unwrap().len(), 4);
    for (i, id) in ids.iter().enumerate() {
        assert_export(
            &mut store,
            id,
            &fx.tmp.path().join(format!("out-{i}")),
            &expected[i],
            "B28",
        );
    }
}

#[test]
fn b29_before_c() {
    before_c("B29", false);
}
#[test]
fn b30_recover_c() {
    before_c("B30", true);
}

fn before_c(case: &str, recover_crash: bool) {
    let (fx, a, expected_a) = setup_a();
    let catalog_after_a = catalog(&fx.store);
    prepare_b(&fx);
    let expected_b = snapshot(&fx.input);
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let catalog_after_b = catalog(&fx.store);
    write_point(&fx.input, "c", &texture(3));
    let expected_c = snapshot(&fx.input);
    crash_capture(&fx, "verified");
    assert_eq!(catalog(&fx.store), catalog_after_b);
    assert!(ref_oid(&fx.store, "refs/libmanor/generations/00000000").is_some());
    assert_eq!(
        ref_oid(&fx.store, "refs/libmanor/generations/00000002").as_deref(),
        Some(catalog_after_a.as_str()),
        "{case} A generation"
    );
    assert_eq!(
        ref_oid(&fx.store, "refs/libmanor/generations/00000003").as_deref(),
        Some(catalog_after_b.as_str()),
        "{case} B generation"
    );
    if recover_crash {
        crash_recover(&fx, "post_promote");
    }
    let mut store = recover_twice(&fx.store);
    let points = store.list().unwrap();
    assert_eq!(points.len(), 3, "{case}");
    let c = points
        .iter()
        .find(|p| p.point_id != a && p.point_id != b.point_id)
        .unwrap()
        .point_id
        .clone();
    assert_eq!(
        restorable_labels(&store, &a, Some(&b.point_id), Some(&c), None),
        "ABC"
    );
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        case,
    );
    assert_export(
        &mut store,
        &b.point_id,
        &fx.tmp.path().join("out-b"),
        &expected_b,
        case,
    );
    assert_export(
        &mut store,
        &c,
        &fx.tmp.path().join("out-c"),
        &expected_c,
        case,
    );
}

#[test]
fn b31_stale_live() {
    let (fx, a, _) = setup_a();
    prepare_b(&fx);
    crash_capture(&fx, "published");
    let b = open_store(&fx.store)
        .list()
        .unwrap()
        .into_iter()
        .find(|p| p.point_id != a)
        .unwrap()
        .point_id;
    write_point(&fx.input, "c", &texture(3));
    let mut store = open_store(&fx.store);
    let c = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, Some(&b), Some(&c.point_id), None),
        "ABC"
    );
    assert!(pending_ops(&fx.store).is_empty());
}

#[test]
fn b32_stale_deleted() {
    let (fx, a, expected_a) = setup_a();
    prepare_b(&fx);
    crash_capture(&fx, "published");
    let b = open_store(&fx.store)
        .list()
        .unwrap()
        .into_iter()
        .find(|p| p.point_id != a)
        .unwrap()
        .point_id;
    let mut store = open_store(&fx.store);
    store.logical_delete(&b).unwrap();
    drop(store);
    write_point(&fx.input, "c", &texture(3));
    let expected_c = snapshot(&fx.input);
    let mut store = open_store(&fx.store);
    let c = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let mut store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, Some(&b), Some(&c.point_id), None),
        "AC"
    );
    assert!(!store.list().unwrap().iter().any(|p| p.point_id == b));
    assert_export(
        &mut store,
        &a,
        &fx.tmp.path().join("out-a"),
        &expected_a,
        "B32",
    );
    assert_export(
        &mut store,
        &c.point_id,
        &fx.tmp.path().join("out-c"),
        &expected_c,
        "B32",
    );
}

#[test]
fn b33_retire() {
    retire_case("B33", false);
}
#[test]
fn b34_retire_crash() {
    retire_case("B34", true);
}

fn retire_case(case: &str, crash_retire: bool) {
    let (fx, a, _) = setup_a();
    prepare_b(&fx);
    crash_capture(&fx, "unsealed");
    write_point(&fx.input, "c", &texture(3));
    let mut store = open_store(&fx.store);
    let c = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let op = unfinished_ops(&fx.store)
        .into_iter()
        .next()
        .expect("unsealed B");
    assert!(!pending_ops(&fx.store).is_empty());
    if crash_retire {
        crash("retiring", &["retire", fx.store.to_str().unwrap(), &op]);
        assert!(ref_oid(&fx.store, &format!("refs/libmanor/quarantine/{op}")).is_some());
    }
    let mut store = open_store(&fx.store);
    store.retire_incomplete(&op).unwrap();
    drop(store);
    let store = recover_twice(&fx.store);
    assert_eq!(
        restorable_labels(&store, &a, None, Some(&c.point_id), None),
        "AC",
        "{case}"
    );
    assert!(pending_ops(&fx.store).is_empty());
    assert!(ref_oid(&fx.store, &format!("refs/libmanor/quarantine/{op}")).is_some());
    assert!(fx.store.join("ops").join(&op).join("retired.json").exists());
}

#[test]
fn b35_id_collision() {
    let (fx, a, _) = setup_a();
    prepare_b(&fx);
    crash_capture(&fx, "published");
    let b = open_store(&fx.store)
        .list()
        .unwrap()
        .into_iter()
        .find(|p| p.point_id != a)
        .unwrap()
        .point_id;
    let mut store = open_store(&fx.store);
    store.regression_conflicting_op(&b, "different-op").unwrap();
    drop(store);
    write_point(&fx.input, "c", &texture(3));
    let mut store = open_store(&fx.store);
    let c = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    drop(store);
    let before = catalog(&fx.store);
    let store = recover_twice(&fx.store);
    assert_eq!(catalog(&fx.store), before);
    assert_eq!(
        restorable_labels(&store, &a, Some(&b), Some(&c.point_id), None),
        "ABC"
    );
    assert!(
        !pending_ops(&fx.store).is_empty(),
        "conflicting pending must remain"
    );
    let op = unfinished_ops(&fx.store);
    assert!(!op.is_empty());
    assert!(fx
        .store
        .join("ops")
        .join(&op[0])
        .join("intent.json")
        .exists());
}
