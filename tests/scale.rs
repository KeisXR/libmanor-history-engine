#[path = "common/mod.rs"]
mod common;

use common::*;
use libmanor_history::{CaptureReason, OpenOptions, Store};
use std::fs;
use std::time::Instant;

/// Tree-index X08. Separated from the normal suite.
/// cargo test --test scale --offline -- --ignored --nocapture x08_tree_index_hundred_thousand_paths
#[test]
#[ignore]
fn x08_tree_index_hundred_thousand_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let report = libmanor_history::run_tree_index(tmp.path()).unwrap();
    assert_eq!(report.points, 300);
    assert_eq!(report.distinct_trees, 699);
    assert_eq!(report.entries, 429_000);
    assert!(report.entries < 30_000_000);

    // Independently verify exact content OIDs at points 0, 1, 100, 101, 201, 299 for
    // past-modified, currently-modified, and unmodified paths.
    let db = rusqlite::Connection::open(tmp.path().join("probe.sqlite")).unwrap();
    let lookup_oid = |point: i64, dir: &str, file: &str| -> String {
        db.query_row(
            "SELECT file.child FROM points p
             JOIN entries d ON p.tree=d.tree
             JOIN entries file ON d.child=file.tree
             WHERE p.id=?1 AND d.name=?2 AND file.name=?3",
            rusqlite::params![point, dir, file],
            |row| row.get(0),
        )
        .unwrap()
    };
    let expected_blob = |s: &str| -> String {
        let out = std::process::Command::new("git")
            .args(["hash-object", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin.take().unwrap().write_all(s.as_bytes())?;
                c.wait_with_output()
            })
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let base = expected_blob("unchanged");
    let v1 = expected_blob("version 1");
    let v99 = expected_blob("version 99");
    let v100 = expected_blob("version 100");
    let v101 = expected_blob("version 101");
    let v199 = expected_blob("version 199");
    let v201 = expected_blob("version 201");
    let v299 = expected_blob("version 299");

    // Point 0: all unmodified
    assert_eq!(lookup_oid(0, "d001", "f001-0001.mat"), base);
    assert_eq!(lookup_oid(0, "d000", "f000-0100.mat"), base);
    // Point 1: d001/f001-0001.mat changed, others unmodified
    assert_eq!(lookup_oid(1, "d001", "f001-0001.mat"), v1);
    assert_eq!(lookup_oid(1, "d001", "f001-0101.mat"), base);
    assert_eq!(lookup_oid(1, "d001", "f001-0999.mat"), base);
    // Point 100: d000/f000-0100.mat changed, prior d001/f001-0001.mat still v1
    assert_eq!(lookup_oid(100, "d000", "f000-0100.mat"), v100);
    assert_eq!(lookup_oid(100, "d001", "f001-0001.mat"), v1);
    assert_eq!(lookup_oid(100, "d000", "f000-0999.mat"), base);
    // Point 101: revisits d001 — MUST keep prior f001-0001.mat == v1 AND update f001-0101.mat == v101!
    assert_eq!(
        lookup_oid(101, "d001", "f001-0001.mat"),
        v1,
        "X08: revisiting d001 at point 101 must preserve version 1"
    );
    assert_eq!(lookup_oid(101, "d001", "f001-0101.mat"), v101);
    assert_eq!(lookup_oid(101, "d001", "f001-0999.mat"), base);
    // Point 201: revisits d001 a second time — must preserve v1 & v101 and add v201!
    assert_eq!(lookup_oid(201, "d001", "f001-0001.mat"), v1);
    assert_eq!(lookup_oid(201, "d001", "f001-0101.mat"), v101);
    assert_eq!(lookup_oid(201, "d001", "f001-0201.mat"), v201);
    assert_eq!(lookup_oid(201, "d001", "f001-0999.mat"), base);
    // Point 299: revisits d099 — must preserve v99 & v199 and add v299, plus prior d001 changes!
    assert_eq!(lookup_oid(299, "d099", "f099-0099.mat"), v99);
    assert_eq!(lookup_oid(299, "d099", "f099-0199.mat"), v199);
    assert_eq!(lookup_oid(299, "d099", "f099-0299.mat"), v299);
    assert_eq!(lookup_oid(299, "d001", "f001-0001.mat"), v1);
    assert_eq!(lookup_oid(299, "d099", "f099-0999.mat"), base);

    println!(
        "X08 tree-index points={} distinct_trees={} entries={} changed_at_last={} sqlite_bytes={} first_ms={} add_ms={} rebuild_ms={}",
        report.points,
        report.distinct_trees,
        report.entries,
        report.changed_paths_at_last,
        report.sqlite_bytes,
        report.first_ms,
        report.add_ms,
        report.rebuild_ms
    );
}

fn dir_size_bytes(dir: &std::path::Path) -> u64 {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0u64;
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if path.is_dir() {
            total += dir_size_bytes(&path);
        } else if let Ok(m) = entry.metadata() {
            total += m.len();
        }
    }
    total
}

fn measure_fs_scale(label: &str, dirs: usize, files_per_dir: usize) {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    for d in 0..dirs {
        let folder = input.join(format!("d{d:03}"));
        fs::create_dir_all(&folder).unwrap();
        for f in 0..files_per_dir {
            fs::write(
                folder.join(format!("f{d:03}-{f:04}.mat")),
                format!("init-{d:03}-{f:04}\n"),
            )
            .unwrap();
        }
    }

    let mut opened = Store::create(&store_dir, "scale", "Scale", OpenOptions::default()).unwrap();
    let size_before = dir_size_bytes(&store_dir);
    let t1 = Instant::now();
    let first = opened.capture(&input, CaptureReason::Manual).unwrap();
    let first_ms = t1.elapsed().as_millis();
    let size_after_first = dir_size_bytes(&store_dir);

    // Modify 1 file and run incremental capture.
    fs::write(input.join("d000/f000-0000.mat"), b"updated-v1\n").unwrap();
    let t2 = Instant::now();
    let second = opened.capture(&input, CaptureReason::Manual).unwrap();
    let incr_ms = t2.elapsed().as_millis();
    let size_after_second = dir_size_bytes(&store_dir);

    assert!(
        first.git_spawns <= 30,
        "{label}: first git_spawns={}",
        first.git_spawns
    );
    assert!(
        second.git_spawns <= 30,
        "{label}: incr git_spawns={}",
        second.git_spawns
    );
    let entries = opened.index_entry_count().unwrap();
    let trees = opened.index_tree_count().unwrap();
    let last_dir = format!(
        "d{:03}/f{:03}-{:04}.mat",
        dirs - 1,
        dirs - 1,
        files_per_dir - 1
    );
    assert_eq!(
        opened.index_lookup(&first.point_id, &last_dir).unwrap(),
        opened.index_lookup(&second.point_id, &last_dir).unwrap()
    );
    assert_ne!(
        opened
            .index_lookup(&first.point_id, "d000/f000-0000.mat")
            .unwrap(),
        opened
            .index_lookup(&second.point_id, "d000/f000-0000.mat")
            .unwrap()
    );
    println!(
        "R7 {label} files={} first_ms={} first_spawns={} first_reread_bytes={} first_added_bytes={} incr_ms={} incr_spawns={} incr_reread_bytes={} incr_added_bytes={} index_trees={} index_entries={}",
        dirs * files_per_dir,
        first_ms,
        first.git_spawns,
        first.reread_bytes,
        size_after_first.saturating_sub(size_before),
        incr_ms,
        second.git_spawns,
        second.reread_bytes,
        size_after_second.saturating_sub(size_after_first),
        trees,
        entries
    );
}

/// R7 filesystem capture measurement: 1,000 files (10 dirs x 100 files). Opt-in.
/// cargo test --test scale --offline -- --ignored --nocapture r7_measure_1k_files
#[test]
#[ignore]
fn r7_measure_1k_files() {
    measure_fs_scale("1k", 10, 100);
}

/// R7 filesystem capture measurement: 10,000 files (100 dirs x 100 files). Opt-in.
/// cargo test --test scale --offline -- --ignored --nocapture r7_measure_10k_files
#[test]
#[ignore]
fn r7_measure_10k_files() {
    measure_fs_scale("10k", 100, 100);
}

/// Full filesystem capture of 100,000 files x 300 points. Opt-in.
/// cargo test --test scale --offline -- --ignored --nocapture x08_hundred
#[test]
#[ignore]
fn x08_hundred_thousand_paths_three_hundred_points() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let input = tmp.path().join("input");
    for dir in 0..100 {
        let folder = input.join(format!("d{dir:03}"));
        fs::create_dir_all(&folder).unwrap();
        for file in 0..1000 {
            fs::write(
                folder.join(format!("f{dir:03}-{file:04}.mat")),
                b"unchanged",
            )
            .unwrap();
        }
    }
    let mut opened = Store::create(&store, "scale", "Scale", OpenOptions::default()).unwrap();
    let started = Instant::now();
    let first = opened.capture(&input, CaptureReason::Manual).unwrap();
    let first_ms = started.elapsed().as_millis();
    let entries_after_first = opened.index_entry_count().unwrap();
    let trees_after_first = opened.index_tree_count().unwrap();
    let mut ids = vec![first.point_id];
    let add_started = Instant::now();
    for version in 1..300 {
        let dir = version % 100;
        let file = version;
        fs::write(
            input
                .join(format!("d{dir:03}"))
                .join(format!("f{dir:03}-{file:04}.mat")),
            format!("version {version}"),
        )
        .unwrap();
        ids.push(
            opened
                .capture(&input, CaptureReason::Manual)
                .unwrap()
                .point_id,
        );
    }
    let add_ms = add_started.elapsed().as_millis();
    let entries = opened.index_entry_count().unwrap();
    let trees = opened.index_tree_count().unwrap();
    assert!(entries < 30_000_000, "cartesian product must not be stored");
    assert!(
        entries < 2_000_000,
        "tree reuse should keep entries well below a point-path product"
    );
    for n in [0usize, 1, 100, 101, 201, 299] {
        let expected = if n == 0 { 1 } else { n };
        let dir = expected % 100;
        let rel = format!("d{dir:03}/f{dir:03}-{expected:04}.mat");
        let found = opened.index_lookup(&ids[n], &rel).unwrap();
        assert!(found.is_some(), "lookup {rel} at point {n}");
        if n > 100 {
            let earlier = n - 100;
            let earlier_rel = format!("d{dir:03}/f{dir:03}-{earlier:04}.mat");
            assert_eq!(
                opened.index_lookup(&ids[n], &earlier_rel).unwrap(),
                opened.index_lookup(&ids[earlier], &earlier_rel).unwrap(),
                "revisited dir at point {n} must preserve earlier change {earlier_rel}"
            );
        }
    }
    let rebuild_started = Instant::now();
    opened.rebuild_index().unwrap();
    let rebuild_ms = rebuild_started.elapsed().as_millis();
    let db = current_db(&store);
    let bytes = fs::metadata(&db).unwrap().len();
    println!(
        "X08 points=300 paths=100000 entries_first={entries_after_first} trees_first={trees_after_first} entries={entries} trees={trees} sqlite_bytes={bytes} first_ms={first_ms} add_ms={add_ms} rebuild_ms={rebuild_ms}"
    );
}
