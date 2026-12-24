//! Real maintenance commands on disposable local repositories only.
use super::*;

#[test]
#[ignore = "requires Git and restic, runs physical cleanup in fresh fixtures"]
fn t07_repack_and_prune() {
    let mut bytes = vec![0; 12 << 20];
    getrandom::fill(&mut bytes).unwrap();
    let (shared, unique) = bytes.split_at(4 << 20);
    let (deleted, current) = unique.split_at(4 << 20);
    for mode in ["B", "B+", "C"] {
        let scratch = tempfile::tempdir().unwrap();
        let input = scratch.path().join("project");
        fs::create_dir(&input).unwrap();
        let root = scratch.path().join("store");
        let opts = OpenOptions {
            cas_storage: crate::CasStorageMode::ChunkedCompressed,
            ..Default::default()
        };
        enum Fixture {
            Git(BackendB),
            History(Box<BackendBPlus>),
            Restic(BackendC),
        }
        let mut fixture = match mode {
            "B" => Fixture::Git(BackendB::create(&root, opts).unwrap()),
            "B+" => Fixture::History(Box::new(
                BackendBPlus::create(&root, "t07", "test", opts).unwrap(),
            )),
            "C" => Fixture::Restic(BackendC::create(&root, None, opts).unwrap()),
            _ => unreachable!(),
        };
        let backend: &mut dyn HistoryBackend = match &mut fixture {
            Fixture::Git(b) => b,
            Fixture::History(plus) => plus.as_mut(),
            Fixture::Restic(c) => c,
        };
        fs::write(input.join("shared"), shared).unwrap();
        let a = backend
            .capture(&input, CaptureReason::Manual)
            .unwrap()
            .point_id;
        backend.protect(&a, true).unwrap();
        fs::write(input.join("deleted"), deleted).unwrap();
        let dead = backend
            .capture(&input, CaptureReason::Manual)
            .unwrap()
            .point_id;
        fs::remove_file(input.join("deleted")).unwrap();
        fs::write(input.join("current"), current).unwrap();
        let last = backend
            .capture(&input, CaptureReason::Manual)
            .unwrap()
            .point_id;
        assert!(backend.logical_delete(&a).is_err());
        backend.logical_delete(&dead).unwrap();
        // Prevent restoration from the original files.
        fs::remove_file(input.join("shared")).unwrap();
        fs::remove_file(input.join("current")).unwrap();
        let before = backend.storage_usage().unwrap();
        let held = if let Fixture::History(plus) = &fixture {
            let audit = plus.store.audit_cas_retention().unwrap();
            assert!(audit.retained_dead_only_bytes > 3 << 20);
            Some(audit)
        } else {
            None
        };
        let started = Instant::now();
        let backend: &mut dyn HistoryBackend = match &mut fixture {
            Fixture::Git(b) => {
                let (_, state) = b.read_state().unwrap();
                let oid = &state.dead[&dead].commit_oid;
                assert!(b.git.cat_blob(&format!("{oid}:manifest")).is_ok());
                b.git
                    .delete_ref(&format!("refs/libmanor-b/quarantine/{dead}"), oid)
                    .unwrap();
                b.git.repack_fixture(&scratch).unwrap();
                assert!(b.git.cat_blob(&format!("{oid}:manifest")).is_err());
                b
            }
            Fixture::History(plus) => {
                // Keep every historical ref. Check how much repack alone frees.
                plus.store
                    .with_lock(|s| s.git.repack_fixture(&scratch))
                    .unwrap();
                plus.as_mut()
            }
            Fixture::Restic(c) => {
                let snapshots = c.run_restic(&["snapshots", "--json"]).unwrap();
                let records: Vec<serde_json::Value> = serde_json::from_slice(&snapshots).unwrap();
                let removed: Vec<_> = records
                    .iter()
                    .map(|rec| rec["id"].as_str().unwrap())
                    .filter(|id| !c.state.points.values().any(|p| p.snapshot_id == *id))
                    .collect();
                assert_eq!(removed.len(), 1);
                assert_eq!(c.repo_dir, root.join("restic-repo"));
                c.run_restic(&["forget", "--prune", "--max-unused", "0", removed[0]])
                    .unwrap();
                c
            }
        };
        let elapsed = started.elapsed().as_millis();
        let after = backend.storage_usage().unwrap();
        let data_size = |u: &StorageBreakdown| u.git_bytes + u.cas_bytes + u.snapshot_repo_bytes;
        eprintln!(
            "T07 {mode} maintenance_ms={elapsed} data_before={} data_after={}",
            data_size(&before),
            data_size(&after)
        );
        if mode != "B+" {
            assert!(data_size(&before) > data_size(&after) + (3 << 20));
        }
        let points = backend.list_points().unwrap();
        assert_eq!(points.len(), 2);
        assert!(points.iter().any(|p| p.point_id == a && p.protected));
        for (id, count) in [(&a, 1), (&last, 2)] {
            assert!(backend.verify_point(id).unwrap());
            let dest = scratch.path().join(id);
            backend.export_to_empty(id, &dest).unwrap();
            assert_eq!(fs::read_dir(&dest).unwrap().count(), count);
            assert_eq!(fs::read(dest.join("shared")).unwrap(), shared);
            if count == 2 {
                assert_eq!(fs::read(dest.join("current")).unwrap(), current);
            }
        }
        if let Fixture::History(plus) = &fixture {
            assert_eq!(Some(plus.store.audit_cas_retention().unwrap()), held);
        }
    }
}
