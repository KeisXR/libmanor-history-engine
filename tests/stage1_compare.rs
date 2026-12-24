use libmanor_history::compare::{
    run_stage1_comparison, BackendB, BackendBPlus, BackendC, HistoryBackend,
};
use libmanor_history::{
    CaptureCoordinator, CaptureReason, Error, HistoryErrorCode, HistoryStage, OpenOptions, Result,
    Store,
};
use std::fs;
use std::path::{Path, PathBuf};

fn local_restic_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("LIBMANOR_RESTIC") {
        let path = PathBuf::from(p);
        if path.exists() {
            return Some(path);
        }
    }
    let bundled = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("tools")
        .join(if cfg!(windows) {
            "restic.exe"
        } else {
            "restic"
        });
    if bundled.exists() {
        return Some(bundled);
    }
    BackendC::discover_restic(None).ok()
}

/// Stage 1 comparison harness run: executes the exact same synthetic Unity-like operation sequence
/// (verifying T05, T07, T08, T12, T19) against Candidate B (pure bare Git), Candidate B+
/// (bare Git + external SHA-256 CAS), and Candidate C (real `restic` CLI when present).
/// Note: This is a small-scale principle & comparison harness run, NOT the full §10.2 benchmark.
#[test]
fn stage1_compare_b_bplus_and_c_on_identical_input_sequence() {
    let tmp_b = tempfile::tempdir().unwrap();
    let mut backend_b =
        BackendB::create(tmp_b.path().join("store-b"), OpenOptions::default()).unwrap();
    let metrics_b = run_stage1_comparison(&mut backend_b, &tmp_b.path().join("work-b")).unwrap();

    let tmp_bp = tempfile::tempdir().unwrap();
    let mut backend_bp = BackendBPlus::create(
        tmp_bp.path().join("store-bplus"),
        "stage1-proj",
        "Stage1Avatar",
        OpenOptions::default(),
    )
    .unwrap();
    let metrics_bp =
        run_stage1_comparison(&mut backend_bp, &tmp_bp.path().join("work-bplus")).unwrap();

    let mut all_metrics = vec![metrics_b, metrics_bp];

    // Candidate C: run real `restic` execution if verified binary is available locally.
    let tmp_c = tempfile::tempdir().unwrap();
    if let Some(restic_exe) = local_restic_path() {
        let mut backend_c = BackendC::create(
            tmp_c.path().join("store-c"),
            Some(&restic_exe),
            OpenOptions::default(),
        )
        .unwrap();
        assert_eq!(backend_c.name(), "C (restic)");
        let metrics_c =
            run_stage1_comparison(&mut backend_c, &tmp_c.path().join("work-c")).unwrap();
        assert!(metrics_c.storage_after_c.snapshot_repo_bytes > 0);
        assert!(
            metrics_c.storage_after_transfer.transfer_stage_bytes > 0,
            "Candidate C selective transfer must accurately record Git dual-storage staging bytes"
        );
        all_metrics.push(metrics_c);
    } else {
        println!(
            "STAGE1_COMPARE backend=C_restic status=UNEXECUTED reason=restic binary not found"
        );
    }

    for m in &all_metrics {
        assert!(
            m.transfer_ac.leaked_local_refs.is_empty(),
            "{}",
            m.backend_name
        );
        assert!(
            m.transfer_c_only.leaked_local_refs.is_empty(),
            "{}",
            m.backend_name
        );
        assert!(
            m.transfer_abc_expanded.leaked_local_refs.is_empty(),
            "{}",
            m.backend_name
        );
        assert_eq!(m.transfer_ac.transferred_points.len(), 2);
        assert_eq!(m.transfer_c_only.transferred_points.len(), 1);
        assert_eq!(m.transfer_abc_expanded.transferred_points.len(), 3);
    }

    // Candidate B keeps everything in Git (cas_bytes == 0), while B+ separates large objects into CAS.
    assert_eq!(all_metrics[0].storage_after_c.cas_bytes, 0);
    assert_eq!(all_metrics[0].transfer_ac.receiver_cas_objects, 0);
    assert!(all_metrics[1].storage_after_c.cas_bytes > 0);
    assert!(all_metrics[1].transfer_ac.receiver_cas_objects > 0);
    assert!(
        all_metrics[1].transfer_abc_expanded.receiver_cas_objects
            > all_metrics[1].transfer_ac.receiver_cas_objects,
        "expanding transfer to include B must add B's exclusive CAS object"
    );

    for m in &all_metrics {
        println!(
            "STAGE1_COMPARE backend={} capA={}ms noop={}ms small={}ms capB={}ms capC={}ms verifyC={}ms exportA={}ms exportC={}ms store_before_xfer={}B store_after_xfer={}B (git={}B cas={}B idx={}B ops_or_cache={}B restic_repo={}B dual_git_stage={}B) xferAC=wire:{}B/recv:{}B(git_obj={},cas={}) xferC=wire:{}B/recv:{}B(git_obj={},cas={}) xferABC_delta=wire:{}B/recv:{}B(git_obj={},cas={})",
            m.backend_name,
            m.capture_a_ms,
            m.capture_noop_ms,
            m.capture_small_edit_ms,
            m.capture_b_ms,
            m.capture_c_ms,
            m.verify_c_ms,
            m.export_a_ms,
            m.export_c_ms,
            m.storage_after_c.total_bytes(),
            m.storage_after_transfer.total_bytes(),
            m.storage_after_transfer.git_bytes,
            m.storage_after_transfer.cas_bytes,
            m.storage_after_transfer.index_bytes,
            m.storage_after_transfer.ops_bytes,
            m.storage_after_transfer.snapshot_repo_bytes,
            m.storage_after_transfer.transfer_stage_bytes,
            m.transfer_ac.transferred_wire_bytes,
            m.transfer_ac.receiver_total_bytes,
            m.transfer_ac.receiver_git_objects,
            m.transfer_ac.receiver_cas_objects,
            m.transfer_c_only.transferred_wire_bytes,
            m.transfer_c_only.receiver_total_bytes,
            m.transfer_c_only.receiver_git_objects,
            m.transfer_c_only.receiver_cas_objects,
            m.transfer_abc_expanded.transferred_wire_bytes,
            m.transfer_abc_expanded.receiver_total_bytes,
            m.transfer_abc_expanded.receiver_git_objects,
            m.transfer_abc_expanded.receiver_cas_objects,
        );
    }
}

/// Separate explicit check: missing `restic` binary must return structured `NotFound`
/// rather than substituting a fixed-length math estimate (§10.2).
/// Distinct from real `restic` execution above!
#[test]
fn stage1_backend_c_missing_binary_returns_not_found_without_fake_estimate() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("does-not-exist-restic.exe");
    let err = match BackendC::create(
        tmp.path().join("store-c-missing"),
        Some(&missing),
        OpenOptions::default(),
    ) {
        Ok(_) => panic!("missing restic path must return Err(NotFound)"),
        Err(e) => e,
    };
    assert_eq!(err.code, HistoryErrorCode::NotFound);
    assert!(err.message.contains("restic"));
}

/// Simulated Unity Editor coordinator for Stage 1 principle verification (T02 / T03 / R13).
/// IMPORTANT: This is a Rust-side simulation of the pause/generation/resume contract,
/// NOT real Unity Editor C# execution.
struct SimulatedUnityGate {
    unsaved_dirty: bool,
    domain_reload_mid_capture: bool,
    paused: bool,
    begin_calls: usize,
    end_calls: usize,
    abort_calls: usize,
    generation: u64,
    import_applied: usize,
}

impl SimulatedUnityGate {
    fn new() -> Self {
        Self {
            unsaved_dirty: false,
            domain_reload_mid_capture: false,
            paused: false,
            begin_calls: 0,
            end_calls: 0,
            abort_calls: 0,
            generation: 1,
            import_applied: 0,
        }
    }

    /// Simulate a managed package import: pause -> capture(BeforeImport) -> apply package ONLY on confirmed save.
    fn run_managed_import(
        &mut self,
        store: &mut Store,
        input: &Path,
        pkg_file: &str,
    ) -> Result<String> {
        let outcome = store.capture_with_coordinator(input, CaptureReason::BeforeImport, self)?;
        assert!(outcome.published);
        // Apply synthetic package only AFTER BeforeImport capture is confirmed published.
        fs::write(input.join(pkg_file), b"imported-outfit-asset\n").unwrap();
        self.import_applied += 1;
        Ok(outcome.point_id)
    }
}

impl CaptureCoordinator for SimulatedUnityGate {
    fn begin_generation(&mut self) -> Result<Option<u64>> {
        self.begin_calls += 1;
        if self.unsaved_dirty {
            return Err(Error::new(
                HistoryErrorCode::Conflict,
                HistoryStage::Capture,
                "未保存のシーン変更があるため手動記録を保留しました（模擬）",
                true,
                &["保存して記録", "後で記録", "中止"],
            ));
        }
        self.paused = true;
        Ok(Some(self.generation))
    }

    fn end_generation(&mut self, start: Option<u64>) -> Result<bool> {
        self.end_calls += 1;
        self.paused = false;
        if self.domain_reload_mid_capture {
            self.generation += 1;
            return Ok(false);
        }
        Ok(start == Some(self.generation))
    }

    fn abort_generation(&mut self, _start: Option<u64>) {
        self.abort_calls += 1;
        self.paused = false;
    }
}

#[test]
fn stage1_unity_sim_manual_save_pause_resume_and_reload_rejection_t02() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    fs::write(input.join("Assets/hair.mat"), b"color: red\n").unwrap();

    let mut store = Store::create(&store_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let mut unity = SimulatedUnityGate::new();

    // 1. Unsaved dirty scene -> refused before publishing, pause not stuck.
    unity.unsaved_dirty = true;
    let err = store
        .capture_with_coordinator(&input, CaptureReason::Manual, &mut unity)
        .unwrap_err();
    assert_eq!(err.code, HistoryErrorCode::Conflict);
    assert!(!unity.paused);
    assert!(store.list().unwrap().is_empty());

    // 2. Domain reload occurs mid-capture -> rejected, pause released, 0 published points.
    unity.unsaved_dirty = false;
    unity.domain_reload_mid_capture = true;
    let err = store
        .capture_with_coordinator(&input, CaptureReason::Manual, &mut unity)
        .unwrap_err();
    assert_eq!(err.code, HistoryErrorCode::Conflict);
    assert!(!unity.paused);
    assert!(store.list().unwrap().is_empty());

    // 3. Clean manual save -> pauses, publishes, resumes cleanly.
    unity.domain_reload_mid_capture = false;
    let out = store
        .capture_with_coordinator(&input, CaptureReason::Manual, &mut unity)
        .unwrap();
    assert!(out.published);
    assert!(!unity.paused);
    assert_eq!(store.list().unwrap().len(), 1);

    // 4. Managed before-import gate (normal path): pauses -> BeforeImport capture -> applies once -> recover never auto-reimports.
    let pre_pt = unity
        .run_managed_import(&mut store, &input, "Assets/normal_outfit.mat")
        .unwrap();
    assert_eq!(unity.import_applied, 1);
    assert!(!unity.paused);
    assert!(input.join("Assets/normal_outfit.mat").exists());
    let _ = store.recover().unwrap();
    assert_eq!(unity.import_applied, 1);
    assert!(store.verify(&pre_pt).unwrap());
}

#[cfg(feature = "test-hooks")]
#[test]
fn stage1_unity_sim_before_import_disk_full_blocks_import_and_recovery_never_auto_reimports_t03() {
    let tmp = tempfile::tempdir().unwrap();
    let store_a_dir = tmp.path().join("store-full");
    let store_b_dir = tmp.path().join("store-ok");
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    fs::write(input.join("Assets/hair.mat"), b"color: red\n").unwrap();

    let mut store_full =
        Store::create(&store_a_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let mut unity = SimulatedUnityGate::new();

    // T03: Disk full during BeforeImport save -> package import MUST NOT start!
    libmanor_history::set_test_inject(Some("disk_full".into()));
    let err = unity
        .run_managed_import(&mut store_full, &input, "Assets/outfit.mat")
        .unwrap_err();
    libmanor_history::set_test_inject(None);
    assert_eq!(err.code, HistoryErrorCode::Io);
    assert_eq!(
        unity.import_applied, 0,
        "T03: package import must not start when BeforeImport save fails"
    );
    assert!(!input.join("Assets/outfit.mat").exists());
    assert!(!unity.paused);

    // Switch store destination -> BeforeImport save succeeds, then package applies EXACTLY ONCE.
    let mut store_ok =
        Store::create(&store_b_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let pre_import_point = unity
        .run_managed_import(&mut store_ok, &input, "Assets/outfit.mat")
        .unwrap();
    assert_eq!(unity.import_applied, 1);
    assert!(input.join("Assets/outfit.mat").exists());

    // R13: Recovering the store later must preserve the BeforeImport point and NEVER auto-reapply import.
    let before_count = unity.import_applied;
    let rep = store_ok.recover().unwrap();
    assert!(rep.published.is_empty());
    assert_eq!(unity.import_applied, before_count);

    // Restoring pre_import_point to an empty dir produces the exact pre-import state (without outfit.mat).
    let out_dir = tmp.path().join("restored-pre-import");
    let plan = store_ok.plan_export(&pre_import_point, &out_dir).unwrap();
    store_ok.export(&plan).unwrap();
    assert!(out_dir.join("Assets/hair.mat").exists());
    assert!(!out_dir.join("Assets/outfit.mat").exists());
}
