use libmanor_history::{
    CaptureCoordinator, CaptureOverlay, CaptureReason, CasStorageMode, HistoryErrorCode,
    OpenOptions, Result, Store,
};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tempfile::tempdir;

const PATH: &str = "Assets/色.mat";
const BASE: &[u8] = b"_MainTexHSVG: 1";

struct Editor {
    edits: Vec<CaptureOverlay>,
    approve: bool,
    released: usize,
}
impl Editor {
    fn new(edits: Vec<CaptureOverlay>) -> Self {
        Self {
            edits,
            approve: true,
            released: 0,
        }
    }
}
impl CaptureCoordinator for Editor {
    fn begin_generation(&mut self) -> Result<Option<u64>> {
        Ok(Some(7))
    }
    fn overlays(&self) -> &[CaptureOverlay] {
        &self.edits
    }
    fn end_generation(&mut self, start: Option<u64>) -> Result<bool> {
        assert_eq!(start, Some(7));
        self.released += 1;
        Ok(self.approve)
    }
}

fn edit(rel: &str, original: &[u8], bytes: &[u8]) -> CaptureOverlay {
    CaptureOverlay {
        rel: rel.into(),
        original_sha256: hex::encode(Sha256::digest(original)),
        bytes: bytes.to_vec(),
    }
}

fn setup(tmp: &Path, opts: OpenOptions) -> (Store, std::path::PathBuf) {
    let project = tmp.join("project");
    fs::create_dir_all(project.join("Assets/empty")).unwrap();
    fs::write(project.join(PATH), BASE).unwrap();
    fs::write(project.join(format!("{PATH}.meta")), b"guid: original").unwrap();
    (
        Store::create(tmp.join("store"), "test", "test", opts).unwrap(),
        project,
    )
}

#[test]
fn overlays_roundtrip_in_both_storage_modes_and_across_blob_threshold() {
    for (cas_storage, reason, label) in [
        (
            CasStorageMode::Raw,
            CaptureReason::UnsavedMaterial,
            "unsaved_material",
        ),
        (
            CasStorageMode::ChunkedCompressed,
            CaptureReason::BeforeImport,
            "before_import",
        ),
    ] {
        let tmp = tempdir().unwrap();
        let (mut store, project) = setup(
            tmp.path(),
            OpenOptions {
                cas_storage,
                ..Default::default()
            },
        );
        let mut large = b"_MainTexHSVG: 2".to_vec();
        large.resize(512 * 1024, b' ');
        let other = "Assets/other.mat";
        fs::write(project.join(other), &large).unwrap();
        let mut editor = Editor::new(vec![
            edit(PATH, BASE, &large),
            edit(other, &large, b"small"),
        ]);
        let point = store
            .capture_with_coordinator(&project, reason, &mut editor)
            .unwrap();
        assert!(point.published);
        assert_eq!(editor.released, 1);
        assert_eq!(store.list_unverified().unwrap()[0].reason, label);
        assert!(store.verify(&point.point_id).unwrap());
        let destination = tmp.path().join("restored");
        let plan = store.plan_export(&point.point_id, &destination).unwrap();
        store.export(&plan).unwrap();
        assert_eq!(fs::read(project.join(PATH)).unwrap(), BASE);
        assert_eq!(fs::read(project.join(other)).unwrap(), large);
        assert_eq!(fs::read(destination.join(PATH)).unwrap(), large);
        assert_eq!(fs::read(destination.join(other)).unwrap(), b"small");
        assert_eq!(
            fs::read(destination.join(format!("{PATH}.meta"))).unwrap(),
            b"guid: original"
        );
    }
}

#[test]
fn overlays_require_unique_exact_regular_files_and_matching_bases() {
    let tmp = tempdir().unwrap();
    let (mut store, project) = setup(tmp.path(), OpenOptions::default());
    let valid = edit(PATH, BASE, b"new");
    let mut invalid = vec![
        vec![],
        vec![valid.clone(), valid.clone()],
        vec![edit(PATH, b"_MainTexHSVG: 3", b"new")],
    ];
    for rel in [
        "Assets/missing.mat",
        "Assets/empty",
        "Assets/色.MAT",
        "Assets/../Assets/色.mat",
        "Assets\\色.mat",
    ] {
        invalid.push(vec![edit(rel, BASE, b"new")]);
    }
    for edits in invalid {
        let mut editor = Editor::new(edits);
        let error = store
            .capture_with_coordinator(&project, CaptureReason::UnsavedMaterial, &mut editor)
            .unwrap_err();
        assert_eq!(error.code, HistoryErrorCode::Conflict);
        assert_eq!(editor.released, 1);
    }
    let mut editor = Editor::new(vec![valid]);
    editor.approve = false;
    assert!(store
        .capture_with_coordinator(&project, CaptureReason::BeforeImport, &mut editor)
        .is_err());
    assert_eq!(editor.released, 1);
    store.recover().unwrap();
    assert!(store.list_unverified().unwrap().is_empty());
    assert_eq!(fs::read(project.join(PATH)).unwrap(), BASE);
    assert!(!project.join("Assets/missing.mat").exists());
}

#[test]
fn changed_or_cancelled_overlay_cannot_publish_even_after_recovery() {
    for (stage, cancel) in [("reread", false), ("publish", false), ("publish", true)] {
        let tmp = tempdir().unwrap();
        let path = tmp.path().join("project").join(PATH);
        let flag = Arc::new(AtomicBool::new(false));
        let signal = flag.clone();
        let opts = OpenOptions {
            cancel_flag: Some(flag.clone()),
            progress: Some(Arc::new(move |p| {
                if stage == p.stage {
                    if cancel {
                        signal.store(true, Ordering::Release);
                    } else {
                        fs::write(&path, b"_MainTexHSVG: 3").unwrap();
                    }
                }
            })),
            ..Default::default()
        };
        let (mut store, project) = setup(tmp.path(), opts);
        let mut editor = Editor::new(vec![edit(PATH, BASE, b"new")]);
        let error = store
            .capture_with_coordinator(&project, CaptureReason::UnsavedMaterial, &mut editor)
            .unwrap_err();
        assert_eq!(error.code, HistoryErrorCode::Conflict);
        assert_eq!(editor.released, 1);
        assert_eq!(flag.swap(false, Ordering::AcqRel), cancel);
        store.recover().unwrap();
        assert!(store.list_unverified().unwrap().is_empty());
        assert_eq!(
            fs::read(project.join(PATH)).unwrap(),
            if cancel { BASE } else { b"_MainTexHSVG: 3" }
        );
    }
}

#[test]
fn only_working_points_rotate_and_identical_captures_reuse_their_point() {
    use CaptureReason::*;
    let tmp = tempdir().unwrap();
    let (mut store, project) = setup(
        tmp.path(),
        OpenOptions {
            cas_storage: CasStorageMode::ChunkedCompressed,
            ..Default::default()
        },
    );
    let folder = store.root().to_path_buf();
    let large = vec![17; 768 * 1024];
    fs::write(project.join("Assets/shared.bin"), &large).unwrap();
    let normal = store.capture(&project, Initial).unwrap();
    let mut editor = Editor::new(vec![edit(PATH, BASE, b"draft")]);
    let pinned = store
        .capture_with_coordinator(&project, WorkingBackup, &mut editor)
        .unwrap();
    assert_eq!(pinned.stage_bytes_written, 0);
    let repeat = store
        .capture_with_coordinator(&project, WorkingBackup, &mut editor)
        .unwrap();
    assert!(repeat.reused && repeat.published);
    assert_eq!(pinned.point_id, repeat.point_id);
    assert_eq!(pinned.op_id, repeat.op_id);
    assert!(store.recover().unwrap().held.is_empty());
    store.protect(&pinned.point_id, true).unwrap();
    let manual = store
        .capture_with_coordinator(&project, SavedBackup, &mut editor)
        .unwrap();
    assert!(!manual.reused);
    assert!(store.promote_working_backup(&normal.point_id).is_err());
    let keep = store
        .capture_with_coordinator(&project, WorkingBackup, &mut editor)
        .unwrap();
    assert!(!keep.reused);
    fs::write(project.join(PATH), b"changed").unwrap();
    store.promote_working_backup(&keep.point_id).unwrap();
    let promoted = store.describe(&keep.point_id).unwrap();
    assert_eq!(promoted.reason, "saved_backup");
    assert_eq!(promoted.op_id, keep.op_id);
    let mut rotating = Vec::new();
    for i in 0..6 {
        fs::write(project.join(PATH), [i]).unwrap();
        let point = store.capture(&project, WorkingBackup).unwrap();
        assert_eq!(point.stage_bytes_written, 0);
        rotating.push(point.point_id);
    }
    let report = Store::inspect(&folder, OpenOptions::default()).unwrap();
    assert_eq!(report.working_backups, 6); // protected plus five
    assert_eq!(report.live_points, 9);
    let mut store = Store::open(&folder, OpenOptions::default()).unwrap();
    assert!(store.recover().unwrap().held.is_empty());
    assert!(store.describe(&rotating[0]).is_err());
    for id in &rotating[1..] {
        assert!(store.verify(id).unwrap());
    }
    assert_eq!(store.describe(&keep.point_id).unwrap(), promoted);
    assert!(store.verify(&manual.point_id).unwrap() && store.verify(&normal.point_id).unwrap());
    assert!(store.describe(&pinned.point_id).unwrap().protected);
    let dest = tmp.path().join("rescue");
    let plan = store.plan_export(&keep.point_id, &dest).unwrap();
    store.export(&plan).unwrap();
    assert_eq!(fs::read(dest.join(PATH)).unwrap(), b"draft");
    assert_eq!(fs::read(dest.join("Assets/shared.bin")).unwrap(), large);
}

#[cfg(feature = "test-hooks")]
mod common;

#[cfg(feature = "test-hooks")]
#[test]
fn recovery_applies_retention_only_after_resumable_exports_are_safe() {
    let tmp = tempdir().unwrap();
    let (mut store, project) = setup(tmp.path(), OpenOptions::default());
    let folder = store.root().to_path_buf();
    let mut ids = Vec::new();
    for i in 0..5 {
        fs::write(project.join(PATH), [i]).unwrap();
        ids.push(
            store
                .capture(&project, CaptureReason::WorkingBackup)
                .unwrap()
                .point_id,
        );
    }
    fs::write(project.join(PATH), [5]).unwrap();
    common::crash(
        "sealed",
        &[
            "working_backup",
            folder.to_str().unwrap(),
            project.to_str().unwrap(),
        ],
    );
    let dest = tmp.path().join("rescue");
    common::crash(
        "export_mid",
        &[
            "export",
            folder.to_str().unwrap(),
            &ids[0],
            dest.to_str().unwrap(),
        ],
    );
    let mut store = Store::open(&folder, OpenOptions::default()).unwrap();
    let report = store.recover().unwrap();
    assert_eq!(report.held.len(), 1);
    assert!(report.published.is_empty());
    assert!(store.verify(&ids[0]).unwrap());
    assert_eq!(
        store
            .capture(&project, CaptureReason::WorkingBackup)
            .unwrap_err()
            .code,
        HistoryErrorCode::Busy
    );
    assert_eq!(
        store.promote_working_backup(&ids[0]).unwrap_err().code,
        HistoryErrorCode::Busy
    );
    let exports = store.list_incomplete_exports().unwrap();
    store.resume_export(&exports[0].export_id).unwrap();
    assert_eq!(fs::read(dest.join(PATH)).unwrap(), [0]);
    let report = store.recover().unwrap();
    assert_eq!(report.published.len(), 1);
    assert!(store.describe(&ids[0]).is_err());
    assert_eq!(store.list().unwrap().len(), 5);
    assert!(store.recover().unwrap().published.is_empty());
}
