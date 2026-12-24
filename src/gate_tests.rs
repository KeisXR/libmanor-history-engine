use super::*;

#[test]
fn portable_export_rejects_aliases_before_staging() {
    let destination = Path::new("test");
    for paths in [
        ["ガ.meta", "カ\u{3099}.meta"],
        ["が/a", "か\u{3099}/b"],
        ["A/b", "a/c"],
        ["a", "a/b"],
        ["a/b", "a"],
        ["a/b", "a/b"],
    ] {
        assert_eq!(
            validate_export_paths(destination, paths).unwrap_err().code,
            ErrorCode::PathRejected
        );
    }
    validate_export_paths(destination, ["髪/が.meta", "髪/か.meta", "髪/ガ"]).unwrap();
    #[cfg(windows)]
    assert!(validate_export_paths(destination, ["あ".repeat(256).as_str()]).is_err());
}

#[test]
fn t18_deep_japanese_meta_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    let nested = PathBuf::from("髪と衣装/").join("設定/".repeat(30));
    fs::create_dir_all(input.join(&nested)).unwrap();
    let file = nested.join("がくせい.prefab.meta");
    fs::write(input.join(&file), b"guid: 123\n").unwrap();
    let mut store =
        Store::create(tmp.path().join("store"), "t18", "test", Default::default()).unwrap();
    let point = store.capture(&input, CaptureReason::Manual).unwrap();
    let dest = tmp.path().join("out");
    let plan = store.plan_export(&point.point_id, &dest).unwrap();
    store.export(&plan).unwrap();
    assert_eq!(fs::read(dest.join(file)).unwrap(), b"guid: 123\n");
}

#[cfg(windows)]
#[test]
fn t13_last_file_changes_after_hash_before_seal() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    let file = input.join("Assets/color");
    fs::write(&file, b"blue").unwrap();
    let opts = OpenOptions {
        include_top_level: Some(vec!["Assets".into()]),
        progress: Some(Arc::new(move |p| {
            if p.stage == "reread" && p.current == 1 {
                fs::write(&file, b"pink").unwrap();
            }
        })),
        ..Default::default()
    };
    let mut store = Store::create(tmp.path().join("store"), "t13", "test", opts).unwrap();
    assert_eq!(
        store
            .capture(&input, CaptureReason::Manual)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    store.recover().unwrap();
    assert!(store.list().unwrap().is_empty());
}

#[test]
fn t07_offline_restore_after_manual_cas_reclamation() {
    for mode in [CasStorageMode::Raw, CasStorageMode::ChunkedCompressed] {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("input");
        fs::create_dir(&input).unwrap();
        let root = tmp.path().join("store");
        let opts = OpenOptions {
            cas_storage: mode,
            ..Default::default()
        };
        let mut store = Store::create(&root, "t07", "test", opts.clone()).unwrap();
        let shared = vec![1u8; 512 * 1024];
        let live = vec![2u8; 512 * 1024];
        fs::write(input.join("shared"), &shared).unwrap();
        let a = store.capture(&input, CaptureReason::Manual).unwrap();
        store.protect(&a.point_id, true).unwrap();
        fs::write(input.join("live"), &live).unwrap();
        fs::write(input.join("dead"), vec![3u8; 512 * 1024]).unwrap();
        let b = store.capture(&input, CaptureReason::Manual).unwrap();
        fs::remove_file(input.join("dead")).unwrap();
        let c = store.capture(&input, CaptureReason::Manual).unwrap();
        store.logical_delete(&b.point_id).unwrap();
        let unknown = cas::object_path(&root, &ids::sha256_hex(b"unknown"));
        fs::create_dir_all(unknown.parent().unwrap()).unwrap();
        fs::write(&unknown, b"unknown").unwrap();
        let plan = store.analyze_cas_reachability().unwrap();
        assert!(plan.shared_live_bytes > 0 && plan.dead_only_reclaimable_bytes > 0);
        assert_eq!(plan.protected_referenced_bytes, plan.shared_live_bytes);
        assert_eq!(
            plan.total_cas_bytes,
            plan.live_referenced_bytes + plan.dead_only_reclaimable_bytes + 7
        );
        let held = store.audit_cas_retention().unwrap();
        assert_eq!(held.quarantine_refs, 1);
        assert_eq!(held.retained_dead_only_objects, plan.dead_only_object_count);
        assert_eq!(
            held.retained_dead_only_bytes,
            plan.dead_only_reclaimable_bytes
        );
        let (_, state) = store.require_catalog().unwrap();
        let quarantine = quarantine_ref(&state.dead[&b.point_id].delete_op_id);
        let original = store.git.get_ref(&quarantine).unwrap().unwrap();
        store.git.delete_ref(&quarantine, &original).unwrap();
        assert!(store.audit_cas_retention().is_err());
        store.git.hold_ref(&quarantine, &original).unwrap();
        // Destructive exercise is confined to this newly created fixture. No production
        // API accepts paths or authorizes physical deletion from a reachability report.
        store
            .with_lock(|locked| {
                let (actual, paths) = locked.cas_inventory()?;
                assert_eq!(actual, plan);
                assert!(locked.list_incomplete_exports()?.is_empty());
                assert!(locked
                    .git
                    .list_refs_with_prefix("refs/libmanor/pending/")?
                    .is_empty());
                for path in paths {
                    assert!(path.starts_with(root.join("cas")));
                    fs::remove_file(path).unwrap();
                }
                Ok(())
            })
            .unwrap();
        drop(store);
        let mut store = Store::open(&root, opts).unwrap();
        store.recover().unwrap();
        // A/C still restore, but the recovery generation containing B is damaged.
        assert!(store.audit_cas_retention().is_err());
        assert_eq!(fs::read(&unknown).unwrap(), b"unknown");
        assert_eq!(
            store
                .analyze_cas_reachability()
                .unwrap()
                .dead_only_object_count,
            0
        );
        for (point, count) in [(a, 1), (c, 2)] {
            let dest = tmp.path().join(&point.point_id);
            let export = store.plan_export(&point.point_id, &dest).unwrap();
            store.export(&export).unwrap();
            assert_eq!(fs::read_dir(&dest).unwrap().count(), count);
            assert_eq!(fs::read(dest.join("shared")).unwrap(), shared);
            if count == 2 {
                assert_eq!(fs::read(dest.join("live")).unwrap(), live);
            }
        }
    }
}

#[test]
fn t07_audit_refuses_unknown_refs_and_unfinished_work() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir(&input).unwrap();
    let root = tmp.path().join("store");
    let mut store = Store::create(&root, "t07", "test", OpenOptions::default()).unwrap();
    assert_eq!(store.audit_cas_retention().unwrap().generation_refs, 0);
    for i in 0..6 {
        fs::write(input.join("avatar"), vec![i; 512 * 1024]).unwrap();
        store.capture(&input, CaptureReason::WorkingBackup).unwrap();
    }
    let audit = store.audit_cas_retention().unwrap();
    assert_eq!(audit.generation_refs, 6);
    assert_eq!(audit.quarantine_refs, 0);
    assert!(audit.retained_dead_only_bytes > 0);
    for name in ["refs/libmanor/pending/test", "refs/other/unexpected"] {
        store.git.hold_ref(name, &audit.catalog_oid).unwrap();
        assert!(store.audit_cas_retention().is_err());
        store.git.delete_ref(name, &audit.catalog_oid).unwrap();
    }
    let broken = root.join("repo.git/refs/libmanor/broken");
    fs::write(&broken, b"bad ref").unwrap();
    assert!(store.audit_cas_retention().is_err());
    fs::remove_file(broken).unwrap();
    for dir in ["ops/unfinished", "exports/incomplete"] {
        let path = root.join(dir);
        fs::create_dir_all(&path).unwrap();
        assert!(store.audit_cas_retention().is_err());
        fs::remove_dir(path).unwrap();
    }
    assert_eq!(store.audit_cas_retention().unwrap(), audit);
    let (_, state) = store.require_catalog().unwrap();
    let op = &state.dead.values().next().unwrap().op_id;
    let receipt = store.op_dir(op).join("receipt.json");
    let done = store.op_dir(op).join("done.json");
    let mut rec: ReceiptRecord = read_json(&receipt).unwrap();
    let mut finished: DoneRecord = read_json(&done).unwrap();
    // Both files agree, but the catalog they name predates the point.
    rec.candidate = store.git.get_ref(&generation_ref(0)).unwrap().unwrap();
    finished.candidate = Some(rec.candidate.clone());
    fs::write(&receipt, serde_json::to_vec(&rec).unwrap()).unwrap();
    fs::write(done, serde_json::to_vec(&finished).unwrap()).unwrap();
    assert!(store.audit_cas_retention().is_err());
    fs::remove_file(receipt).unwrap();
    assert!(store.audit_cas_retention().is_err());
}
