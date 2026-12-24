#[path = "common/mod.rs"]
mod common;

use common::*;
use libmanor_history::{CaptureReason, OpenOptions, Store};
use std::fs;
use std::process::Command;

#[test]
fn x01_first_capture_seal_decides_publish() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let input = tmp.path().join("input");
    write_point(&input, "a", &texture(1));
    Store::create(&store, "proj", "Avatar", OpenOptions::default()).unwrap();
    crash(
        "unsealed",
        &["capture", store.to_str().unwrap(), input.to_str().unwrap()],
    );
    let opened = recover_twice(&store);
    assert!(opened.list().unwrap().is_empty());

    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let input = tmp.path().join("input");
    write_point(&input, "a", &texture(1));
    let expected = snapshot(&input);
    Store::create(&store, "proj", "Avatar", OpenOptions::default()).unwrap();
    crash(
        "sealed",
        &["capture", store.to_str().unwrap(), input.to_str().unwrap()],
    );
    let mut opened = recover_twice(&store);
    let points = opened.list().unwrap();
    assert_eq!(points.len(), 1);
    let got = export_point(&mut opened, &points[0].point_id, &tmp.path().join("out"));
    assert_eq!(got, expected);
}

#[test]
fn x02_preserves_bytes_and_reports_nested_git() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("nested/.git")).unwrap();
    fs::write(input.join("nested/.git/config"), b"secret").unwrap();
    fs::write(input.join("nested/keep.txt"), b"keep").unwrap();
    fs::create_dir_all(input.join("空")).unwrap();
    fs::write(input.join(".gitignore"), b"ignored.txt\n").unwrap();
    fs::write(input.join(".gitattributes"), b"* text=auto\n").unwrap();
    fs::write(input.join("ignored.txt"), b"keep me\r\n").unwrap();
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(b"bom\r\n");
    fs::write(input.join("bom.txt"), &bom).unwrap();
    fs::write(input.join("がぎ.txt"), "濁点\r\n".as_bytes()).unwrap();
    let expected = snapshot(&input);
    let mut opened = Store::create(&store, "proj", "Avatar", OpenOptions::default()).unwrap();
    let captured = opened.capture(&input, CaptureReason::Manual).unwrap();
    assert!(captured.excluded.iter().any(|p| p.contains(".git")));
    let got = export_point(&mut opened, &captured.point_id, &tmp.path().join("out"));
    let expected: Vec<_> = expected
        .into_iter()
        .filter(|(path, _)| path != "nested/.git/" && !path.starts_with("nested/.git/"))
        .collect();
    assert_eq!(got, expected);
    assert_eq!(fs::read(input.join("ignored.txt")).unwrap(), b"keep me\r\n");
}

#[test]
fn x03_shared_object_and_pointer_text() {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let input = tmp.path().join("input");
    let shared = texture(7);
    fs::create_dir_all(&input).unwrap();
    fs::write(input.join("shared.bin"), &shared).unwrap();
    let pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nsize 12\n";
    fs::write(input.join("looks-like-pointer.txt"), pointer).unwrap();
    let mut opened = Store::create(&store, "proj", "Avatar", OpenOptions::default()).unwrap();
    let a = opened.capture(&input, CaptureReason::Manual).unwrap();
    fs::write(input.join("note.txt"), b"second").unwrap();
    let b = opened.capture(&input, CaptureReason::Manual).unwrap();
    opened.logical_delete(&a.point_id).unwrap();
    let got = export_point(&mut opened, &b.point_id, &tmp.path().join("out"));
    let pointer_out = got
        .iter()
        .find(|(p, _)| p == "looks-like-pointer.txt")
        .unwrap();
    assert_eq!(pointer_out.1, pointer);
    let shared_out = got.iter().find(|(p, _)| p == "shared.bin").unwrap();
    assert_eq!(shared_out.1, shared);
}

#[test]
fn x04_second_writer_is_rejected_and_generation_conflict_stops() {
    let (fx, _, _) = setup_a();
    let mut child = Command::new(env!("CARGO_BIN_EXE_crash_worker"))
        .args([
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ])
        .env("LIBMANOR_CRASH_STAGE", "intent")
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    use std::io::BufRead;
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "intent");
    let mut store = Store::open(
        &fx.store,
        OpenOptions {
            lock_wait: std::time::Duration::from_millis(200),
            ..OpenOptions::default()
        },
    )
    .unwrap();
    let err = store.capture(&fx.input, CaptureReason::Manual).unwrap_err();
    assert_eq!(err.code, libmanor_history::HistoryErrorCode::Busy);
    child.kill().unwrap();
    child.wait().unwrap();

    let gen = catalog(&fx.store);
    // Pre-create the next generation hold with a different id so publish must stop.
    let state_gen = 2u64; // after capture A and protect
    let _ = state_gen;
    git_ok(
        &fx.store,
        &["update-ref", "refs/libmanor/generations/00000002", &gen, ""],
    );
    // The current catalog generation after protect is 2, so the next hold uses 00000002.
    // It already points at the current catalog. A second capture holds the same id and succeeds.
    // Force a different id into the generation that the next capture must hold.
    let other = git_ok(
        &fx.store,
        &["commit-tree", &format!("{gen}^{{tree}}"), "-m", "other"],
    );
    git_ok(
        &fx.store,
        &[
            "update-ref",
            "refs/libmanor/generations/00000002",
            &other,
            &gen,
        ],
    );
    prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let err = store.capture(&fx.input, CaptureReason::Manual).unwrap_err();
    assert_eq!(err.code, libmanor_history::HistoryErrorCode::Conflict);
    assert_eq!(catalog(&fx.store), gen);
}

#[test]
fn x05_changed_input_and_cancel_order() {
    let (fx, a, _) = setup_a();
    prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let hair_path = fx.input.join("Materials/hair.mat");
    libmanor_history::set_test_sync_hook(Some(Box::new(move |point, detail| {
        if point == "after_file_read" && detail == "Materials/hair.mat" {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(&hair_path)
                .unwrap();
            use std::io::Write;
            file.write_all(b"\nchanged\n").unwrap();
        }
    })));
    let err = {
        let result = store.capture(&fx.input, CaptureReason::Manual);
        libmanor_history::set_test_sync_hook(None);
        result.unwrap_err()
    };
    assert!(err.message.contains("変化"));
    assert_eq!(store.list().unwrap().len(), 1);

    prepare_b(&fx);
    crash_capture_store(&fx, "sealed");
    let op = unfinished_ops(&fx.store)
        .into_iter()
        .find(|id| fx.store.join("ops").join(id).join("sealed.json").exists())
        .unwrap();
    let mut store = open_store(&fx.store);
    store.cancel(&op).unwrap();
    assert!(fx
        .store
        .join("ops")
        .join(&op)
        .join("cancelled.json")
        .exists());
    drop(store);
    let store = recover_twice(&fx.store);
    assert_eq!(
        store.list().unwrap().len(),
        1,
        "cancelled op published; pending={:?} unfinished={:?}",
        pending_ops(&fx.store),
        unfinished_ops(&fx.store)
    );
    assert_eq!(store.list().unwrap()[0].point_id, a);

    let (fx, _, _) = setup_a();
    prepare_b(&fx);
    let mut store = open_store(&fx.store);
    let b = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    let err = store.cancel(&b.op_id).unwrap_err();
    assert!(err.message.contains("保存済み"));
}

fn crash_capture_store(fx: &Fixture, stage: &str) {
    crash(
        stage,
        &[
            "capture",
            fx.store.to_str().unwrap(),
            fx.input.to_str().unwrap(),
        ],
    );
}

#[test]
fn x06_injected_failure_keeps_old_point_and_exports_without_index() {
    let (fx, a, expected_a) = setup_a();
    prepare_b(&fx);
    let mut store = open_store(&fx.store);
    libmanor_history::set_test_inject(Some("disk_full".into()));
    let err = store.capture(&fx.input, CaptureReason::Manual).unwrap_err();
    libmanor_history::set_test_inject(None);
    assert!(err.message.contains("空き容量"));
    assert_eq!(store.list().unwrap().len(), 1);

    prepare_b(&fx);
    libmanor_history::set_test_inject(Some("index_unwritable".into()));
    let captured = store.capture(&fx.input, CaptureReason::Manual).unwrap();
    libmanor_history::set_test_inject(None);
    assert!(captured.published);
    assert!(!captured.index_updated);
    let got = export_point(&mut store, &a, &fx.tmp.path().join("out-a"));
    assert_eq!(got, expected_a);
    let b = store
        .list()
        .unwrap()
        .into_iter()
        .find(|p| p.point_id != a)
        .unwrap();
    assert!(b.available);
}

#[test]
fn x07_export_refuses_overwrite_and_links() {
    let (fx, a, _) = setup_a();
    let dest = fx.tmp.path().join("occupied");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("keep.txt"), b"keep").unwrap();
    let store = open_store(&fx.store);
    let err = store.plan_export(&a, &dest).unwrap_err();
    assert_eq!(
        err.code,
        libmanor_history::HistoryErrorCode::DestinationNotEmpty
    );
    assert_eq!(fs::read(dest.join("keep.txt")).unwrap(), b"keep");

    let empty = fx.tmp.path().join("planned");
    fs::create_dir_all(&empty).unwrap();
    let plan = store.plan_export(&a, &empty).unwrap();
    fs::write(empty.join("appeared.txt"), b"later").unwrap();
    let mut store = open_store(&fx.store);
    let err = store.export(&plan).unwrap_err();
    assert_eq!(
        err.code,
        libmanor_history::HistoryErrorCode::DestinationNotEmpty
    );
    assert_eq!(fs::read(empty.join("appeared.txt")).unwrap(), b"later");

    let link = fx.tmp.path().join("link-out");
    let target = fx.tmp.path().join("link-target");
    fs::create_dir_all(&target).unwrap();
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                target.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&target, &link).unwrap();
    }
    let err = store.plan_export(&a, &link).unwrap_err();
    assert_eq!(err.code, libmanor_history::HistoryErrorCode::PathRejected);
    assert!(fs::read_dir(&target).unwrap().next().is_none());
}
