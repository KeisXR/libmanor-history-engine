#[path = "common/mod.rs"]
mod common;

use common::*;
use libmanor_history::{CaptureCoordinator, CaptureReason, HistoryErrorCode, HistoryPublishStatus};
use std::fs;
use std::process::Command;

#[test]
fn r09_replaced_empty_directory_is_not_the_planned_destination() {
    let (fx, point, expected) = setup_a();
    let dest = fx.tmp.path().join("planned");
    let moved = fx.tmp.path().join("original");
    let mut store = open_store(&fx.store);
    let absent = store.plan_export(&point, &dest).unwrap();
    fs::create_dir(&dest).unwrap();
    assert_eq!(
        store.export(&absent).unwrap_err().code,
        HistoryErrorCode::Conflict
    );

    let plan = store.plan_export(&point, &dest).unwrap();
    fs::rename(&dest, &moved).unwrap();
    assert_eq!(
        store.export(&plan).unwrap_err().code,
        HistoryErrorCode::Conflict
    );
    fs::create_dir(&dest).unwrap();
    assert_eq!(
        store.export(&plan).unwrap_err().code,
        HistoryErrorCode::Conflict
    );
    assert!(store.list_incomplete_exports().unwrap().is_empty());
    assert!(snapshot(&dest).is_empty());
    assert!(snapshot(&moved).is_empty());
    // A new plan for the replacement can still be explicitly approved.
    let new_plan = store.plan_export(&point, &dest).unwrap();
    store.export(&new_plan).unwrap();
    assert_eq!(snapshot(&dest), expected);
}

#[test]
fn r09_crash_resume_rejects_replacement_then_accepts_original() {
    let (fx, point, expected) = setup_a();
    let dest = fx.tmp.path().join("target");
    let moved = fx.tmp.path().join("original");
    fs::create_dir(&dest).unwrap();
    crash(
        "export_mid",
        &[
            "export",
            fx.store.to_str().unwrap(),
            &point,
            dest.to_str().unwrap(),
        ],
    );
    let mut store = open_store(&fx.store);
    let pending = store.list_incomplete_exports().unwrap().pop().unwrap();
    let stage = snapshot(&pending.stage_root);
    fs::rename(&dest, &moved).unwrap();
    fs::create_dir(&dest).unwrap();
    let err = store.resume_export(&pending.export_id).unwrap_err();
    assert_eq!(err.code, HistoryErrorCode::Conflict);
    assert!(err.message.contains("復元先"));
    assert!(snapshot(&dest).is_empty());
    assert!(snapshot(&moved).is_empty());
    assert_eq!(snapshot(&pending.stage_root), stage);
    assert_eq!(snapshot(&fx.input), expected);
    fs::remove_dir(&dest).unwrap();
    fs::rename(&moved, &dest).unwrap();
    store.resume_export(&pending.export_id).unwrap();
    assert_eq!(snapshot(&dest), expected);
    assert!(store.list_incomplete_exports().unwrap().is_empty());
}

#[test]
fn r09_publish_rechecks_after_staging_and_legacy_record_is_cancellable() {
    let (fx, point, _) = setup_a();
    let dest = fx.tmp.path().join("target");
    let moved = fx.tmp.path().join("moved");
    fs::create_dir(&dest).unwrap();
    let mut store = open_store(&fx.store);
    let plan = store.plan_export(&point, &dest).unwrap();
    let swap = dest.clone();
    libmanor_history::set_test_sync_hook(Some(Box::new(move |stage, _| {
        if stage == "export_before_publish" {
            fs::rename(&swap, &moved).unwrap();
            fs::create_dir(&swap).unwrap();
        }
    })));
    let result = store.export(&plan);
    libmanor_history::set_test_sync_hook(None);
    assert_eq!(result.unwrap_err().code, HistoryErrorCode::Conflict);
    assert!(snapshot(&dest).is_empty());
    let pending = store.list_incomplete_exports().unwrap().pop().unwrap();
    let record = fx
        .store
        .join("exports")
        .join(format!("{}.json", pending.export_id));
    for path in [record, pending.stage_root.join("meta.json")] {
        let mut data: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(data.as_object_mut().unwrap().remove("binding").is_some());
        fs::write(&path, serde_json::to_vec(&data).unwrap()).unwrap();
    }
    let mut reopened = open_store(&fx.store);
    assert_eq!(reopened.list_incomplete_exports().unwrap().len(), 1);
    assert_eq!(
        reopened.resume_export(&pending.export_id).unwrap_err().code,
        HistoryErrorCode::Conflict
    );
    reopened.cancel_export(&pending.export_id).unwrap();
    assert!(snapshot(&dest).is_empty());
    assert!(!pending.stage_root.exists());
}

#[test]
fn r09_new_destination_remains_bound_to_its_parent_across_resume() {
    let (fx, point, expected) = setup_a();
    let parent = fx.tmp.path().join("new/subdir");
    let moved = fx.tmp.path().join("other");
    let dest = parent.join("target");
    let mut store = open_store(&fx.store);
    let plan = store.plan_export(&point, &dest).unwrap();
    libmanor_history::set_test_inject(Some("export_fail_second".into()));
    let result = store.export(&plan);
    libmanor_history::set_test_inject(None);
    assert_eq!(result.unwrap_err().code, HistoryErrorCode::Io);
    fs::create_dir(&dest).unwrap();
    assert_eq!(
        store.resume_export(&plan.export_id).unwrap_err().code,
        HistoryErrorCode::Conflict
    );
    fs::remove_dir(&dest).unwrap();
    fs::rename(&parent, &moved).unwrap();
    fs::create_dir(&parent).unwrap();
    assert_eq!(
        store.resume_export(&plan.export_id).unwrap_err().code,
        HistoryErrorCode::Conflict
    );
    assert!(snapshot(&parent).is_empty());
    fs::remove_dir(&parent).unwrap();
    fs::rename(&moved, &parent).unwrap();
    store.resume_export(&plan.export_id).unwrap();
    assert_eq!(snapshot(&dest), expected);
}

#[test]
fn f1_export_rejects_input_subdir_after_capture_reopen_and_resume() {
    let (fx, a, _expected_a) = setup_a();
    let empty_sub = fx.input.join("Empty");
    let new_sub = fx.input.join("NewRestoreSub");

    // 1. Freshly reopened store must still know the captured input root and reject backflow.
    let store = open_store(&fx.store);
    let err_empty = store
        .plan_export(&a, &empty_sub)
        .expect_err("F1: export into empty subdir of input must be rejected after reopen");
    assert_eq!(err_empty.code, HistoryErrorCode::PathRejected);

    let err_new = store
        .plan_export(&a, &new_sub)
        .expect_err("F1: export into new subdir of input must be rejected after reopen");
    assert_eq!(err_new.code, HistoryErrorCode::PathRejected);
    drop(store);

    // 2. Even if an export was planned/interrupted before a path became an input root,
    // resume_export must re-check against known input roots and refuse backflow.
    let other_work = fx.tmp.path().join("second-work");
    let out_inside_other = other_work.join("restored-sub");
    fs::create_dir_all(&out_inside_other).unwrap();
    crash(
        "export_mid",
        &[
            "export",
            fx.store.to_str().unwrap(),
            &a,
            out_inside_other.to_str().unwrap(),
        ],
    );
    let mut store = open_store(&fx.store);
    let exp_id = store.list_incomplete_exports().unwrap()[0]
        .export_id
        .clone();
    // Now capture `other_work` as an input root (put a sample file in it).
    fs::write(other_work.join("note.txt"), b"work").unwrap();
    store.capture(&other_work, CaptureReason::Manual).unwrap();

    let err_resume = store
        .resume_export(&exp_id)
        .expect_err("F1: resume_export into a captured input root must be rejected");
    assert_eq!(err_resume.code, HistoryErrorCode::PathRejected);
    assert!(
        fs::read_dir(&out_inside_other).unwrap().next().is_none(),
        "F1: rejected resume_export must leave destination untouched"
    );
}

#[test]
fn f2_resume_export_rejects_stray_file_and_stray_dir_in_stage() {
    let (fx, a, expected_a) = setup_a();
    let dest = fx.tmp.path().join("dest-stage-check");
    fs::create_dir_all(&dest).unwrap();
    crash(
        "export_mid",
        &[
            "export",
            fx.store.to_str().unwrap(),
            &a,
            dest.to_str().unwrap(),
        ],
    );
    let mut store = open_store(&fx.store);
    let inc = store.list_incomplete_exports().unwrap();
    assert_eq!(inc.len(), 1);
    let exp_id = inc[0].export_id.clone();
    let stage_data = inc[0].stage_root.join("data");

    // Plant an unexpected stray file in stage_data.
    let rogue_file = stage_data.join("rogue.txt");
    fs::write(&rogue_file, b"unexpected").unwrap();
    let err = store
        .resume_export(&exp_id)
        .expect_err("F2: stray file in stage must be rejected on resume");
    assert!(matches!(
        err.code,
        HistoryErrorCode::Corrupt | HistoryErrorCode::PathRejected
    ));
    assert!(
        fs::read_dir(&dest).unwrap().next().is_none(),
        "F2: destination must stay empty when stray file is rejected"
    );
    fs::remove_file(&rogue_file).unwrap();

    // Plant an unexpected stray directory in stage_data.
    let rogue_dir = stage_data.join("RogueDir");
    fs::create_dir_all(&rogue_dir).unwrap();
    let err = store
        .resume_export(&exp_id)
        .expect_err("F2: stray directory in stage must be rejected on resume");
    assert!(matches!(
        err.code,
        HistoryErrorCode::Corrupt | HistoryErrorCode::PathRejected
    ));
    assert!(
        fs::read_dir(&dest).unwrap().next().is_none(),
        "F2: destination must stay empty when stray dir is rejected"
    );
    fs::remove_dir(&rogue_dir).unwrap();

    // After removing stray entries, resume completes cleanly and matches original bytes.
    store.resume_export(&exp_id).unwrap();
    assert_eq!(snapshot(&dest), expected_a);
}

#[test]
fn f2_resume_and_cancel_reject_links_inside_stage_without_touching_target() {
    let (fx, a, _expected_a) = setup_a();
    let dest = fx.tmp.path().join("dest-link-stage");
    fs::create_dir_all(&dest).unwrap();
    crash(
        "export_mid",
        &[
            "export",
            fx.store.to_str().unwrap(),
            &a,
            dest.to_str().unwrap(),
        ],
    );
    let mut store = open_store(&fx.store);
    let inc = store.list_incomplete_exports().unwrap();
    assert_eq!(inc.len(), 1);
    let exp_id = inc[0].export_id.clone();
    let stage_data = inc[0].stage_root.join("data");

    let outside = fx.tmp.path().join("outside-target");
    fs::create_dir_all(&outside).unwrap();
    let victim = outside.join("keep.txt");
    fs::write(&victim, b"do-not-touch").unwrap();

    // Replace/plant a junction/symlink at `stage_data/Textures` pointing outside stage.
    let tex_in_stage = stage_data.join("Textures");
    if tex_in_stage.exists() {
        fs::remove_dir_all(&tex_in_stage).unwrap();
    }
    #[cfg(windows)]
    {
        let status = Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                tex_in_stage.to_str().unwrap(),
                outside.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, &tex_in_stage).unwrap();
    }

    let err = store
        .resume_export(&exp_id)
        .expect_err("F2: link inside stage must be rejected on resume");
    assert_eq!(err.code, HistoryErrorCode::PathRejected);
    assert!(
        !outside.join("skin.bin").exists(),
        "F2: resume must never write outside stage through a link"
    );
    assert!(
        fs::read_dir(&dest).unwrap().next().is_none(),
        "F2: destination must stay untouched"
    );

    // Cancel must clean stage without deleting files in `outside`!
    store.cancel_export(&exp_id).unwrap();
    assert_eq!(
        fs::read(&victim).unwrap(),
        b"do-not-touch",
        "F2: cancel_export must never delete target files outside stage"
    );
    assert!(!inc[0].stage_root.exists());
}

#[test]
fn f3_receipt_failure_recovers_complete_receipt_and_converges() {
    let (fx, _a, _expected_a) = setup_a();
    let expected_b = prepare_b(&fx);
    let mut store = open_store(&fx.store);

    // 1. Inject receipt_fail during capture.
    libmanor_history::set_test_inject(Some("receipt_fail".into()));
    let outcome = store
        .capture(&fx.input, CaptureReason::Manual)
        .expect("F3: published capture must return Ok even if receipt fails");
    libmanor_history::set_test_inject(None);
    assert!(outcome.published);
    assert_eq!(
        outcome.publish_status,
        HistoryPublishStatus::PublishedPendingPostProcess
    );
    assert!(outcome.post_process_pending);

    let op_dir = fx.store.join("ops").join(&outcome.op_id);
    assert!(
        !op_dir.join("receipt.json").exists(),
        "F3: receipt.json should be absent right after injected failure"
    );
    drop(store);

    // Recover twice and verify receipt.json + done.json are complete and converge.
    let mut store = recover_twice(&fx.store);
    assert!(
        op_dir.join("receipt.json").exists(),
        "F3: recover must regenerate missing receipt.json"
    );
    assert!(op_dir.join("done.json").exists());
    let receipt: serde_json::Value =
        serde_json::from_slice(&fs::read(op_dir.join("receipt.json")).unwrap()).unwrap();
    assert_eq!(receipt["op_id"].as_str(), Some(outcome.op_id.as_str()));
    assert_eq!(
        receipt["point_id"].as_str(),
        Some(outcome.point_id.as_str())
    );
    assert_eq!(store.list().unwrap().len(), 2);
    assert!(pending_ops(&fx.store).is_empty());
    assert_eq!(
        export_point(&mut store, &outcome.point_id, &fx.tmp.path().join("out-b")),
        expected_b
    );

    // 2. Even if done.json already exists while receipt.json is missing, recover must restore receipt.json
    // and converge cleanly on the 2nd recover without duplicates.
    fs::remove_file(op_dir.join("receipt.json")).unwrap();
    drop(store);
    let store = recover_twice(&fx.store);
    assert!(
        op_dir.join("receipt.json").exists(),
        "F3: missing receipt.json with existing done.json must be regenerated by recover"
    );
    assert_eq!(store.list().unwrap().len(), 2);
}

#[test]
fn f4_coordinator_is_always_released_on_early_return_and_normal_capture() {
    struct TrackingCoordinator {
        fail_begin: bool,
        begin_count: usize,
        end_count: usize,
        in_progress: bool,
    }
    impl CaptureCoordinator for TrackingCoordinator {
        fn begin_generation(&mut self) -> libmanor_history::Result<Option<u64>> {
            self.begin_count += 1;
            if self.fail_begin {
                return Err(libmanor_history::Error::new(
                    HistoryErrorCode::Busy,
                    libmanor_history::HistoryStage::Capture,
                    "begin failed",
                    true,
                    &[],
                ));
            }
            self.in_progress = true;
            Ok(Some(1))
        }
        fn end_generation(&mut self, _start: Option<u64>) -> libmanor_history::Result<bool> {
            self.end_count += 1;
            self.in_progress = false;
            Ok(true)
        }
    }

    let (fx, _a, _expected_a) = setup_a();
    let mut store = open_store(&fx.store);

    // Case A: walk_input fails (missing input dir) after begin_generation succeeded.
    let missing_input = fx.tmp.path().join("does-not-exist");
    let mut coord = TrackingCoordinator {
        fail_begin: false,
        begin_count: 0,
        end_count: 0,
        in_progress: false,
    };
    let err = store
        .capture_with_coordinator(&missing_input, CaptureReason::Manual, &mut coord)
        .unwrap_err();
    let _ = err;
    assert_eq!(coord.begin_count, 1);
    assert!(
        !coord.in_progress && coord.end_count == 1,
        "F4: coordinator must be released when walk_input fails after begin_generation"
    );

    // Case B: mid-capture input change causes early return after begin_generation succeeded.
    let body_path = fx.input.join("Materials/body.mat");
    fs::write(&body_path, b"color: 1111\n").unwrap();
    let body_clone = body_path.clone();
    libmanor_history::set_test_sync_hook(Some(Box::new(move |point, detail| {
        if point == "after_file_read" && detail == "Materials/body.mat" {
            fs::write(&body_clone, b"color: 2222\n").unwrap();
        }
    })));
    let mut coord_b = TrackingCoordinator {
        fail_begin: false,
        begin_count: 0,
        end_count: 0,
        in_progress: false,
    };
    let res = store.capture_with_coordinator(&fx.input, CaptureReason::Manual, &mut coord_b);
    libmanor_history::set_test_sync_hook(None);
    assert!(res.is_err());
    assert_eq!(coord_b.begin_count, 1);
    assert!(
        !coord_b.in_progress && coord_b.end_count == 1,
        "F4: coordinator must be released when input changes mid-capture"
    );

    // Case C: begin_generation fails -> end_generation must NOT be called.
    let mut coord_c = TrackingCoordinator {
        fail_begin: true,
        begin_count: 0,
        end_count: 0,
        in_progress: false,
    };
    assert!(store
        .capture_with_coordinator(&fx.input, CaptureReason::Manual, &mut coord_c)
        .is_err());
    assert_eq!(coord_c.begin_count, 1);
    assert_eq!(coord_c.end_count, 0);

    // Case D: normal capture calls begin once and end once.
    let mut coord_d = TrackingCoordinator {
        fail_begin: false,
        begin_count: 0,
        end_count: 0,
        in_progress: false,
    };
    store
        .capture_with_coordinator(&fx.input, CaptureReason::Manual, &mut coord_d)
        .unwrap();
    assert_eq!(coord_d.begin_count, 1);
    assert_eq!(coord_d.end_count, 1);
    assert!(!coord_d.in_progress);

    // Case E: custom abort_generation override is called on early abort and NOT on normal completion.
    struct AbortTrackingCoordinator {
        aborted: usize,
        ended: usize,
    }
    impl CaptureCoordinator for AbortTrackingCoordinator {
        fn begin_generation(&mut self) -> libmanor_history::Result<Option<u64>> {
            Ok(Some(7))
        }
        fn end_generation(&mut self, _start: Option<u64>) -> libmanor_history::Result<bool> {
            self.ended += 1;
            Ok(true)
        }
        fn abort_generation(&mut self, start: Option<u64>) {
            assert_eq!(start, Some(7));
            self.aborted += 1;
        }
    }
    let mut coord_e = AbortTrackingCoordinator {
        aborted: 0,
        ended: 0,
    };
    assert!(store
        .capture_with_coordinator(&missing_input, CaptureReason::Manual, &mut coord_e)
        .is_err());
    assert_eq!(coord_e.aborted, 1);
    assert_eq!(coord_e.ended, 0);
}

#[test]
fn rescue_missing_corrupt_hints_and_interrupted_exports_are_fail_closed() {
    let (fx, point, _) = setup_a();
    let dest = fx.tmp.path().join("outside");
    let hints = fx.store.join("local_hints.json");
    let mut store = open_store(&fx.store);
    let plan = store.plan_export(&point, &dest).unwrap();
    fs::remove_file(&hints).unwrap();
    assert!(store
        .plan_export(&point, &fx.input.join("Assets/Rescue"))
        .is_err());
    assert!(store.export(&plan).is_err());
    assert!(!dest.exists());
    fs::write(&hints, b"{").unwrap();
    assert!(store.plan_export(&point, &dest).is_err());
    store
        .repair_input_hints(std::slice::from_ref(&fx.input), None)
        .unwrap();
    assert!(fs::read_dir(&fx.store).unwrap().flatten().any(|e| e
        .path()
        .extension()
        .is_some_and(|x| x == "bak")
        && fs::read(e.path()).unwrap() == b"{"));
    drop(store);
    assert!(open_store(&fx.store)
        .plan_export(&point, &fx.input.join("Rescue"))
        .is_err());
    crash(
        "export_mid",
        &[
            "export",
            fx.store.to_str().unwrap(),
            &point,
            dest.to_str().unwrap(),
        ],
    );
    let mut store = open_store(&fx.store);
    let id = store.list_incomplete_exports().unwrap()[0]
        .export_id
        .clone();
    fs::remove_file(&hints).unwrap();
    assert!(store.resume_export(&id).is_err());
    let other = fx.tmp.path().join("other");
    fs::create_dir_all(other.join("ProjectSettings")).unwrap();
    fs::write(other.join("ProjectSettings/ProjectVersion.txt"), "v").unwrap();
    assert!(store
        .repair_input_hints(&[], Some(&other.join("Rescue")))
        .is_err());
    store.repair_input_hints(&[], Some(&dest)).unwrap();
    assert!(store.plan_export(&point, &other).is_err());
    store.resume_export(&id).unwrap();
    assert!(dest.is_dir());
}
