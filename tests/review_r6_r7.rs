#[path = "common/mod.rs"]
mod common;

use common::*;
use libmanor_history::{CaptureReason, OpenOptions, Store};
use std::fs;
use std::path::Path;

fn count_files_recursive(dir: &Path) -> usize {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0;
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            total += count_files_recursive(&path);
        } else {
            total += 1;
        }
    }
    total
}

fn total_stage_files(store: &Path) -> usize {
    let ops = store.join("ops");
    if !ops.exists() {
        return 0;
    }
    let mut total = 0;
    for entry in fs::read_dir(ops).unwrap() {
        let entry = entry.unwrap();
        let stage = entry.path().join("stage");
        total += count_files_recursive(&stage);
    }
    total
}

#[test]
fn r6_ten_saves_with_unchanged_large_file_leaves_one_cas_and_zero_stage_files() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Textures")).unwrap();
    fs::create_dir_all(input.join("Materials")).unwrap();
    let large_bytes = vec![42u8; 128 * 1024];
    fs::write(input.join("Textures/big.bin"), &large_bytes).unwrap();

    let mut store = Store::create(&store_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let mut last_id = String::new();
    for i in 0..10 {
        fs::write(input.join("Materials/hair.mat"), format!("v{i}\n")).unwrap();
        let out = store.capture(&input, CaptureReason::Manual).unwrap();
        if i == 0 {
            assert_eq!(out.stage_bytes_written, large_bytes.len() as u64);
        } else {
            assert_eq!(
                out.stage_bytes_written, 0,
                "R6: save {i} must not rewrite unchanged CAS object into stage"
            );
        }
        last_id = out.point_id;
    }

    assert_eq!(
        count_files_recursive(&store_dir.join("cas")),
        1,
        "R6: CAS must hold exactly one object for the unchanged large file"
    );
    assert_eq!(
        total_stage_files(&store_dir),
        0,
        "R6: completed operations must leave zero leftover stage files"
    );

    let got = export_point(&mut store, &last_id, &tmp.path().join("out"));
    assert_eq!(got, snapshot(&input));
}

#[test]
fn r6_incomplete_op_preserves_stage_and_stage_cleanup_crash_resumes() {
    let (fx, _a, _expected_a) = setup_a();
    // 1. Unsealed crash with a NEW large file must preserve its stage file across recovery.
    write_point(&fx.input, "unsealed", &texture(99));
    crash(
        "unsealed",
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
    let unsealed_op = unfinished_ops(&fx.store).into_iter().next().unwrap();
    let unsealed_stage = fx.store.join("ops").join(&unsealed_op).join("stage");
    assert_eq!(count_files_recursive(&unsealed_stage), 1);
    let _store = recover_twice(&fx.store);
    assert_eq!(
        count_files_recursive(&unsealed_stage),
        1,
        "R6: incomplete operation's staged object must be preserved"
    );

    // 2. Crash right before stage cleanup on a completed op with an existing CAS object
    // (or a brand new large file) must finish cleanup on recover().
    write_point(&fx.input, "cleanme", &texture(88));
    crash(
        "before_stage_cleanup",
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
    let _store = recover_twice(&fx.store);
    // Only the unsealed op's single staged file may remain across the entire store.
    assert_eq!(
        total_stage_files(&fx.store),
        1,
        "R6: resumed stage cleanup must leave zero stage files for completed ops"
    );
    let completed_stage_dirs = fs::read_dir(fx.store.join("ops"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().join("done.json").exists() && e.path().join("stage").exists())
        .count();
    assert_eq!(
        completed_stage_dirs, 0,
        "R6: completed ops must have their stage directory removed after recovery"
    );
}

#[test]
fn r7_capture_batches_git_calls_and_updates_sqlite_incrementally() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    for d in 0..5 {
        let dir = input.join(format!("d{d}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..10 {
            fs::write(dir.join(format!("f{f}.mat")), format!("init-{d}-{f}\n")).unwrap();
        }
    }

    let mut store = Store::create(&store_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let cur_init = fs::read_to_string(store_dir.join("index/CURRENT")).unwrap();

    let out1 = store.capture(&input, CaptureReason::Manual).unwrap();
    let cur_after_1 = fs::read_to_string(store_dir.join("index/CURRENT")).unwrap();
    assert!(
        out1.git_spawns <= 25,
        "R7: first capture of 50 files should batch Git calls, got {} spawns",
        out1.git_spawns
    );
    assert_eq!(
        cur_after_1, cur_init,
        "R7: normal capture must update SQLite incrementally instead of creating a new generation dir"
    );

    // Modify 1 file out of 50 -> incremental capture must reuse unchanged blobs/subtrees and update SQLite incrementally.
    fs::write(input.join("d0/f0.mat"), b"modified-once\n").unwrap();
    let out2 = store.capture(&input, CaptureReason::Manual).unwrap();
    let cur_after_2 = fs::read_to_string(store_dir.join("index/CURRENT")).unwrap();
    assert!(
        out2.git_spawns <= 25,
        "R7: incremental capture should batch Git calls and reuse trees, got {} spawns",
        out2.git_spawns
    );
    assert_eq!(
        cur_after_2, cur_init,
        "R7: incremental capture must keep updating the active index DB"
    );

    // Protect and logical_delete also update SQLite incrementally.
    store.protect(&out1.point_id, true).unwrap();
    assert_eq!(
        fs::read_to_string(store_dir.join("index/CURRENT")).unwrap(),
        cur_init
    );
    store.logical_delete(&out2.point_id).unwrap();
    assert_eq!(
        fs::read_to_string(store_dir.join("index/CURRENT")).unwrap(),
        cur_init
    );

    // Verify recover_twice finds the incrementally updated index 100% consistent (no rebuild needed).
    let mut store = recover_twice(&store_dir);
    let got = export_point(&mut store, &out1.point_id, &tmp.path().join("out-1"));
    assert_eq!(got.len(), 55); // 5 dirs + 50 files
}

#[test]
fn r7_verified_old_index_retention_limit_preserves_corrupt_generations() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    write_point(&input, "a", &texture(1));

    let opts = OpenOptions {
        max_retained_old_indexes: 2,
        ..OpenOptions::default()
    };
    let mut store = Store::create(&store_dir, "proj", "Avatar", opts.clone()).unwrap();
    store.capture(&input, CaptureReason::Manual).unwrap();

    // Corrupt current index dir so it must be preserved for investigation after rebuild.
    let corrupt_gen = fs::read_to_string(store_dir.join("index/CURRENT"))
        .unwrap()
        .trim()
        .to_string();
    let corrupt_db = store_dir
        .join("index")
        .join(&corrupt_gen)
        .join("history.sqlite");
    let mut bytes = fs::read(&corrupt_db).unwrap();
    bytes[..16].copy_from_slice(b"corrupt sqlite!!");
    fs::write(&corrupt_db, bytes).unwrap();

    for _ in 0..5 {
        store.rebuild_index().unwrap();
    }

    let dirs = index_gen_dirs(&store_dir);
    assert!(
        dirs.contains(&corrupt_gen),
        "R7: corrupt old generation must be preserved for investigation"
    );
    let verified_count = dirs.iter().filter(|d| *d != &corrupt_gen).count();
    assert!(
        verified_count <= 3,
        "R7: expected at most 1 current + 2 retained verified index dirs, got {verified_count} ({dirs:?})"
    );
}

#[test]
fn r7_describe_single_point_does_not_scale_with_total_points() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    write_point(&input, "v0", &texture(1));
    let mut store = Store::create(&store_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let mut last = String::new();
    for i in 0..6 {
        write_point(&input, &format!("v{i}"), &texture(1));
        last = store
            .capture(&input, CaptureReason::Manual)
            .unwrap()
            .point_id;
    }
    store.reset_git_spawn_count();
    let desc = store.describe(&last).unwrap();
    assert!(desc.available);
    let spawns = store.git_spawn_count();
    assert!(
        spawns <= 10,
        "R7: describe(single point) must be O(1) Git spawns, got {spawns}"
    );
}

#[test]
fn deep_audit_uses_one_tree_session_and_detects_damage_between_checks() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    let deep = "Assets/a/b/c/d/e/f/g/h/i/j/k/l/m/n";
    fs::create_dir_all(input.join(deep)).unwrap();
    let file = "表面.mat";
    fs::write(input.join(deep).join(file), b"material-1").unwrap();
    let mut store = Store::create(&store_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let first = store.capture(&input, CaptureReason::Manual).unwrap();
    let report = store.recover().unwrap();
    assert!(!report.index_rebuilt);
    assert!(
        report.git_spawns < 10,
        "unexpected per-level Git spawns: {report:?}"
    );
    assert!(store.verify(&first.point_id).unwrap());
    let cur = fs::read_to_string(store_dir.join("index/CURRENT")).unwrap();
    let conn = rusqlite::Connection::open(
        store_dir
            .join("index")
            .join(cur.trim())
            .join("history.sqlite"),
    )
    .unwrap();
    assert!(
        conn.execute("DELETE FROM tree_entries WHERE name = ?1", [file])
            .unwrap()
            > 0
    );
    drop(conn);
    assert!(store.recover().unwrap().index_rebuilt);
    assert!(!store.recover().unwrap().index_rebuilt);
    let deepest_tree = git_ok(
        &store_dir,
        &[
            "rev-parse",
            &format!("refs/libmanor/catalog:live/{}/files/{deep}", first.point_id),
        ],
    );
    let object = store_dir
        .join("repo.git/objects")
        .join(&deepest_tree[..2])
        .join(&deepest_tree[2..]);
    fs::write(input.join(deep).join(file), b"material-2").unwrap();
    let second = store.capture(&input, CaptureReason::Manual).unwrap();
    fs::rename(&object, tmp.path().join("held")).unwrap();
    assert!(!store.verify(&first.point_id).unwrap());
    let missing = store.list().unwrap();
    assert!(!missing[0].available && missing[1].available);
    fs::write(&object, b"damaged tree").unwrap();
    let corrupt = store.list().unwrap();
    assert!(!corrupt[0].available && corrupt[1].available);
    assert!(store.verify(&second.point_id).unwrap());
    fs::rename(&object, tmp.path().join("corrupt")).unwrap();
    fs::rename(tmp.path().join("held"), &object).unwrap();
    assert!(store.verify(&first.point_id).unwrap());
}
