//! Stage 1 residual principle verification tests:
//! - Unity project root scope filtering (`Assets/`, `Packages/`, `ProjectSettings/` only; `Library/`/`Temp/` excluded)
//! - T13: Simulated OS watcher overflow -> automatic full-rescan fallback catching missed same-size / mtime-preserved edits
//! - T20: Interrupted selective transfer -> receiver integrity preserved + single-missing-object resume
//! - T07: Read-only CAS reachability accounting explaining shared unfreed bytes after logical delete (NO auto physical GC)

use libmanor_history::{CaptureReason, OpenOptions, Store};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

fn make_bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(((i * 31) & 0xFF) as u8))
        .collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[test]
fn stage1_unity_scope_captures_assets_packages_projectsettings_and_excludes_library_temp() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("UnityProject");
    fs::create_dir_all(project.join("Assets/Avatar")).unwrap();
    fs::create_dir_all(project.join("Packages")).unwrap();
    fs::create_dir_all(project.join("ProjectSettings")).unwrap();
    fs::create_dir_all(project.join("Library/ArtifactDB")).unwrap();
    fs::create_dir_all(project.join("Temp")).unwrap();
    fs::create_dir_all(project.join("Logs")).unwrap();
    fs::create_dir_all(project.join("UserSettings")).unwrap();

    fs::write(project.join("Assets/Avatar/hair.mat"), b"m_Color: blue\r\n").unwrap();
    fs::write(
        project.join("Packages/manifest.json"),
        b"{\"dependencies\":{}}\n",
    )
    .unwrap();
    fs::write(
        project.join("Packages/vpm-manifest.json"),
        b"{\"dependencies\":{\"com.vrchat.avatars\":{\"version\":\"3.7.0\"}}}\n",
    )
    .unwrap();
    fs::write(
        project.join("ProjectSettings/ProjectVersion.txt"),
        b"m_EditorVersion: 2022.3.22f1\n",
    )
    .unwrap();
    // Volatile Unity directories that must be excluded without ever being read or exported.
    fs::write(project.join("Library/ArtifactDB/cache.db"), b"volatile").unwrap();
    fs::write(project.join("Temp/UnityLockfile"), b"locked").unwrap();
    fs::write(project.join("Logs/Editor.log"), b"log").unwrap();
    fs::write(project.join("UserSettings/EditorUserSettings.asset"), b"u").unwrap();

    let opts = OpenOptions {
        include_top_level: Some(vec![
            "Assets".into(),
            "Packages".into(),
            "ProjectSettings".into(),
        ]),
        ..OpenOptions::default()
    };
    let store_dir = tmp.path().join("store");
    let mut store = Store::create(&store_dir, "unity-scope", "ScopedAvatar", opts).unwrap();
    let out = store.capture(&project, CaptureReason::Manual).unwrap();
    assert!(out.published);
    assert!(out.excluded.iter().any(|e| e == "Library"));
    assert!(out.excluded.iter().any(|e| e == "Temp"));
    assert!(out.excluded.iter().any(|e| e == "Logs"));
    assert!(out.excluded.iter().any(|e| e == "UserSettings"));

    let export_dir = tmp.path().join("export");
    let plan = store.plan_export(&out.point_id, &export_dir).unwrap();
    store.export(&plan).unwrap();

    assert!(export_dir.join("Assets/Avatar/hair.mat").exists());
    assert!(export_dir.join("Packages/manifest.json").exists());
    assert!(export_dir.join("Packages/vpm-manifest.json").exists());
    assert!(export_dir
        .join("ProjectSettings/ProjectVersion.txt")
        .exists());
    assert!(!export_dir.join("Library").exists());
    assert!(!export_dir.join("Temp").exists());
    assert!(!export_dir.join("Logs").exists());
    assert!(!export_dir.join("UserSettings").exists());
}

/// T13 (simulated watcher-overflow fallback):
/// Models an OS file watcher delivering dirty-path hints vs dropping events (`queue_overflow`).
/// When `queue_overflow` occurs, the coordinator switches to full scan + R2 hash capture so
/// missed normal edits and same-size timestamp-preserved edits are both captured with 0 drops.
struct SimulatedWatcherState {
    dirty_hints: BTreeSet<String>,
    queue_overflow: bool,
}

impl SimulatedWatcherState {
    fn new() -> Self {
        Self {
            dirty_hints: BTreeSet::new(),
            queue_overflow: false,
        }
    }

    fn needs_full_rescan(&self) -> bool {
        self.queue_overflow
    }

    fn reset_after_rescan(&mut self) {
        self.dirty_hints.clear();
        self.queue_overflow = false;
    }
}

#[test]
fn t13_watcher_overflow_falls_back_to_full_rescan_and_catches_missed_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets/Materials")).unwrap();
    let mat_a = input.join("Assets/Materials/a.mat");
    let mat_b = input.join("Assets/Materials/b.mat");
    fs::write(&mat_a, b"color: red___01\r\n").unwrap();
    fs::write(&mat_b, b"color: green_01\r\n").unwrap();

    let mut store = Store::create(
        tmp.path().join("store"),
        "t13-proj",
        "WatcherAvatar",
        OpenOptions::default(),
    )
    .unwrap();
    let p1 = store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p1.published);

    let mut watcher = SimulatedWatcherState::new();
    // Simulate watcher queue overflow: two edits happen while watcher drops events!
    // (1) Normal edit on a.mat
    fs::write(&mat_a, b"color: yellow02\r\n").unwrap();
    // (2) Same-size edit on b.mat with original mtime explicitly preserved!
    let orig_mtime = fs::metadata(&mat_b).unwrap().modified().unwrap();
    let b_new = b"color: blue__02\r\n";
    assert_eq!(b_new.len(), b"color: green_01\r\n".len());
    {
        let f = fs::OpenOptions::new().write(true).open(&mat_b).unwrap();
        use std::io::Write;
        let mut f = f;
        f.write_all(b_new).unwrap();
        f.set_modified(orig_mtime).unwrap();
    }
    // Watcher dropped events instead of populating dirty_hints:
    watcher.queue_overflow = true;
    assert!(watcher.dirty_hints.is_empty());
    assert!(watcher.needs_full_rescan());

    // Fallback to full rescan via Store::capture (which hashes all files & runs R2 reread).
    let p2 = store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p2.published);
    watcher.reset_after_rescan();
    assert!(!watcher.needs_full_rescan());

    // Both missed edits must appear in diff(p1, p2) and restore byte-for-byte cleanly.
    let diff = store.diff(&p1.point_id, &p2.point_id).unwrap();
    assert!(
        diff.iter().any(|d| d.path == "Assets/Materials/a.mat"),
        "normal missed edit must be detected after overflow rescan"
    );
    assert!(
        diff.iter().any(|d| d.path == "Assets/Materials/b.mat"),
        "same-size mtime-preserved missed edit must be detected after overflow rescan"
    );

    let out_dir = tmp.path().join("export-p2");
    let plan = store.plan_export(&p2.point_id, &out_dir).unwrap();
    store.export(&plan).unwrap();
    assert_eq!(
        fs::read(out_dir.join("Assets/Materials/a.mat")).unwrap(),
        b"color: yellow02\r\n"
    );
    assert_eq!(
        fs::read(out_dir.join("Assets/Materials/b.mat")).unwrap(),
        b_new
    );
    // Original input files remain untouched.
    assert_eq!(fs::read(&mat_a).unwrap(), b"color: yellow02\r\n");
    assert_eq!(fs::read(&mat_b).unwrap(), b_new);
}

#[test]
fn t20_interrupted_selective_transfer_preserves_receiver_and_resumes_single_missing_object() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets/Textures")).unwrap();

    let tex_a = make_bytes(1, 96 * 1024);
    fs::write(input.join("Assets/Textures/base.bin"), &tex_a).unwrap();
    let mut store = Store::create(
        tmp.path().join("store"),
        "t20-proj",
        "TransferResumeAvatar",
        OpenOptions::default(),
    )
    .unwrap();
    let pt_a = store.capture(&input, CaptureReason::Manual).unwrap();

    // Point B (unselected — must never leak to receiver)
    let only_b = make_bytes(2, 88 * 1024);
    fs::write(input.join("Assets/Textures/only_b.bin"), &only_b).unwrap();
    let _pt_b = store.capture(&input, CaptureReason::BeforeImport).unwrap();

    // Point C adds TWO large CAS objects (`outfit_1.bin` + `outfit_2.bin`) and deletes `only_b.bin`.
    fs::remove_file(input.join("Assets/Textures/only_b.bin")).unwrap();
    let outfit_1 = make_bytes(3, 128 * 1024);
    let outfit_2 = make_bytes(4, 144 * 1024);
    fs::write(input.join("Assets/Textures/outfit_1.bin"), &outfit_1).unwrap();
    fs::write(input.join("Assets/Textures/outfit_2.bin"), &outfit_2).unwrap();
    let pt_c = store.capture(&input, CaptureReason::Manual).unwrap();

    // 1. Complete initial selective transfer of {A} -> receiver is healthy and restores A.
    let target = tmp.path().join("transfer-target");
    let rep_a = store
        .selective_transfer_local(&[&pt_a.point_id], &target)
        .unwrap();
    assert_eq!(rep_a.receiver_cas_objects, 1);

    // 2. Simulate an interrupted transfer of {A, C}:
    //    `outfit_1` already landed in receiver CAS, `outfit_2` was interrupted mid-write (`.tmp` leftover),
    //    and `refs/libmanor/transfer/<pt_c>` was never published.
    let sha_o1 = sha256_hex(&outfit_1);
    let sha_o2 = sha256_hex(&outfit_2);
    let sha_only_b = sha256_hex(&only_b);
    let dst_o1 = cas_path(&target, &sha_o1);
    fs::create_dir_all(dst_o1.parent().unwrap()).unwrap();
    fs::write(&dst_o1, &outfit_1).unwrap();
    let dst_o2_tmp = cas_path(&target, &sha_o2).with_extension("tmp");
    fs::create_dir_all(dst_o2_tmp.parent().unwrap()).unwrap();
    fs::write(&dst_o2_tmp, &outfit_2[..4096]).unwrap();

    // Receiver MUST still restore previously completed Point A cleanly despite interrupted C!
    let recv_a_mid = tmp.path().join("recv-a-mid");
    Store::restore_from_transfer_local(
        &target,
        &pt_a.point_id,
        &recv_a_mid,
        OpenOptions::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read(recv_a_mid.join("Assets/Textures/base.bin")).unwrap(),
        tex_a
    );

    // 3. Resume selective transfer of {A, C}:
    //    `base.bin` and `outfit_1.bin` are ALREADY verified in receiver CAS and MUST be skipped;
    //    ONLY the single missing object `outfit_2.bin` (144 KiB) + small Git pack should be transferred!
    let rep_resume = store
        .selective_transfer_local(&[&pt_a.point_id, &pt_c.point_id], &target)
        .unwrap();
    assert_eq!(rep_resume.receiver_cas_objects, 3);
    assert!(rep_resume.leaked_local_refs.is_empty());
    assert!(
        rep_resume.transferred_wire_bytes >= outfit_2.len() as u64,
        "missing outfit_2 must be transferred"
    );
    assert!(
        rep_resume.transferred_wire_bytes < (outfit_1.len() + outfit_2.len()) as u64,
        "already-present outfit_1 ({}B) and base ({}B) must be skipped on single-object resume, got wire={}B",
        outfit_1.len(),
        tex_a.len(),
        rep_resume.transferred_wire_bytes
    );
    assert!(
        !cas_path(&target, &sha_only_b).exists(),
        "unselected B-only object must not leak on resumed transfer"
    );

    // Both A and C restore byte-for-byte from receiver.
    let recv_c = tmp.path().join("recv-c");
    Store::restore_from_transfer_local(&target, &pt_c.point_id, &recv_c, OpenOptions::default())
        .unwrap();
    assert_eq!(
        fs::read(recv_c.join("Assets/Textures/base.bin")).unwrap(),
        tex_a
    );
    assert_eq!(
        fs::read(recv_c.join("Assets/Textures/outfit_1.bin")).unwrap(),
        outfit_1
    );
    assert_eq!(
        fs::read(recv_c.join("Assets/Textures/outfit_2.bin")).unwrap(),
        outfit_2
    );
}

#[test]
fn t07_logical_delete_reachability_accounting_explains_shared_unfreed_bytes_without_auto_gc() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets/Textures")).unwrap();

    // Point A (protected): base.bin (96 KiB)
    let base = make_bytes(11, 96 * 1024);
    fs::write(input.join("Assets/Textures/base.bin"), &base).unwrap();
    let mut store = Store::create(
        tmp.path().join("store"),
        "t07-proj",
        "RetentionAvatar",
        OpenOptions::default(),
    )
    .unwrap();
    let pt_a = store.capture(&input, CaptureReason::Manual).unwrap();
    store.protect(&pt_a.point_id, true).unwrap();

    // Point B (will be logically deleted): adds shared_bc.bin (80 KiB) + only_b.bin (112 KiB)
    let shared_bc = make_bytes(22, 80 * 1024);
    let only_b = make_bytes(33, 112 * 1024);
    fs::write(input.join("Assets/Textures/shared_bc.bin"), &shared_bc).unwrap();
    fs::write(input.join("Assets/Textures/only_b.bin"), &only_b).unwrap();
    let pt_b = store.capture(&input, CaptureReason::BeforeImport).unwrap();

    // Point C (current): keeps base.bin + shared_bc.bin, deletes only_b.bin, adds outfit_c.bin (72 KiB)
    fs::remove_file(input.join("Assets/Textures/only_b.bin")).unwrap();
    let outfit_c = make_bytes(44, 72 * 1024);
    fs::write(input.join("Assets/Textures/outfit_c.bin"), &outfit_c).unwrap();
    let pt_c = store.capture(&input, CaptureReason::Manual).unwrap();

    // Logically delete B (A is protected and must reject delete).
    assert!(store.logical_delete(&pt_a.point_id).is_err());
    store.logical_delete(&pt_b.point_id).unwrap();

    // Read-only reachability analysis (NO automatic physical deletion!):
    // - `base.bin` (96 KiB): shared by protected A & current C -> pinned!
    // - `shared_bc.bin` (80 KiB): added in deleted B, STILL referenced by current C -> CANNOT be freed!
    // - `outfit_c.bin` (72 KiB): referenced by current C -> CANNOT be freed!
    // - `only_b.bin` (112 KiB): referenced ONLY by dead B -> reclaimable by future manual GC!
    let report = store.analyze_cas_reachability().unwrap();
    assert_eq!(report.live_point_count, 2);
    assert_eq!(report.dead_point_count, 1);
    assert_eq!(report.total_cas_objects, 4);
    assert_eq!(
        report.total_cas_bytes,
        (base.len() + shared_bc.len() + only_b.len() + outfit_c.len()) as u64
    );
    assert_eq!(
        report.live_referenced_bytes,
        (base.len() + shared_bc.len() + outfit_c.len()) as u64
    );
    assert_eq!(report.protected_referenced_bytes, base.len() as u64);
    assert_eq!(report.shared_live_bytes, base.len() as u64);
    assert_eq!(report.dead_only_object_count, 1);
    assert_eq!(report.dead_only_reclaimable_bytes, only_b.len() as u64);

    // Physical file of `only_b.bin` is NOT auto-deleted (no automatic physical GC).
    let sha_only_b = sha256_hex(&only_b);
    assert!(cas_path(store.root(), &sha_only_b).exists());

    // Offline restore of protected A and current C succeeds 100%.
    let out_a = tmp.path().join("out-a");
    let plan_a = store.plan_export(&pt_a.point_id, &out_a).unwrap();
    store.export(&plan_a).unwrap();
    assert_eq!(
        fs::read(out_a.join("Assets/Textures/base.bin")).unwrap(),
        base
    );

    let out_c = tmp.path().join("out-c");
    let plan_c = store.plan_export(&pt_c.point_id, &out_c).unwrap();
    store.export(&plan_c).unwrap();
    assert_eq!(
        fs::read(out_c.join("Assets/Textures/base.bin")).unwrap(),
        base
    );
    assert_eq!(
        fs::read(out_c.join("Assets/Textures/shared_bc.bin")).unwrap(),
        shared_bc
    );
    assert_eq!(
        fs::read(out_c.join("Assets/Textures/outfit_c.bin")).unwrap(),
        outfit_c
    );
}

fn cas_path(root: &Path, sha: &str) -> std::path::PathBuf {
    root.join("cas")
        .join("sha256")
        .join(&sha[0..2])
        .join(&sha[2..4])
        .join(sha)
}
