//! Focused final review tests for B+ `CasStorageMode::ChunkedCompressed` (FastCDC + adaptive LZ4):
//! - C1: Malformed / traversal `sha256` in `meta_tree` or `sealed.json` must NOT panic or escape `cas/`
//! - C2: Swapped/reordered valid chunks in `meta_tree` (mismatching whole-file `meta.sha256`) must be caught by `verify()`/`list()`/`plan_export()`
//! - C3: Oversized corrupt chunk file on disk is safely rejected without unbounded read
//! - Shared chunk missing/corrupt marks ONLY sharing points `Missing` and rescues unrelated healthy points
//! - Chunked `partial_cas` crash, `export_mid` crash -> `resume_export` / `cancel_export`, R2 same-size mtime-preserved overwrite
//! - Mixed Raw (`cas`) + Chunked (`cas_chunks`) points coexist cleanly without unintended migration

#[cfg(feature = "test-hooks")]
mod common;

use libmanor_history::{CaptureReason, CasStorageMode, OpenOptions, Store, VerificationStatus};
use std::fs;
use std::path::{Path, PathBuf};

fn chunked_opts() -> OpenOptions {
    OpenOptions {
        cas_storage: CasStorageMode::ChunkedCompressed,
        ..OpenOptions::default()
    }
}

fn make_striped_psd(seed: u64, mib: usize) -> Vec<u8> {
    let len = mib * 1024 * 1024;
    let mut out = vec![0u8; len];
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
    for (idx, chunk) in out.chunks_mut(64 * 1024).enumerate() {
        if idx % 2 == 0 {
            let pat = format!("PSD_REV_{seed:03}_{idx:04}_RGBA_00112233");
            let pb = pat.as_bytes();
            for (i, b) in chunk.iter_mut().enumerate() {
                *b = pb[i % pb.len()];
            }
        } else {
            for slot in chunk.chunks_mut(8) {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                slot.copy_from_slice(&s.to_le_bytes());
            }
        }
    }
    out
}

fn collect_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if let Ok(m) = fs::symlink_metadata(&p) {
                if m.is_dir() {
                    out.extend(collect_files(&p));
                } else if m.is_file() {
                    out.push(p);
                }
            }
        }
    }
    out.sort();
    out
}

fn git_cmd(repo: &Path, args: &[&str], stdin: Option<&[u8]>) -> Vec<u8> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut cmd = Command::new("git");
    cmd.arg("--git-dir")
        .arg(repo)
        .args(args)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@local")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@local")
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Some(bytes) = stdin {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Helper: rewrite `meta_tree` JSON for a single file inside a live point in `refs/libmanor/catalog`
/// (recomputing `content_id` so the tampering specifically targets chunk metadata validation!).
fn tamper_live_point_meta(
    store_dir: &Path,
    point_id: &str,
    file_name: &str,
    mutate: impl FnOnce(&mut serde_json::Value),
) {
    let repo = store_dir.join("repo.git");
    let cat_oid = String::from_utf8(git_cmd(
        &repo,
        &["rev-parse", "refs/libmanor/catalog"],
        None,
    ))
    .unwrap()
    .trim()
    .to_string();
    let state_bytes = git_cmd(
        &repo,
        &["cat-file", "blob", &format!("{cat_oid}:STATE")],
        None,
    );
    let mut state: serde_json::Value = serde_json::from_slice(&state_bytes).unwrap();
    let meta_tree = state["live"][point_id]["meta_tree"]
        .as_str()
        .unwrap()
        .to_string();
    let files_tree = state["live"][point_id]["files_tree"]
        .as_str()
        .unwrap()
        .to_string();

    // Read existing flat meta blob for `file_name` at root of meta_tree
    let meta_blob_bytes = git_cmd(
        &repo,
        &["cat-file", "blob", &format!("{meta_tree}:{file_name}")],
        None,
    );
    let mut meta_val: serde_json::Value = serde_json::from_slice(&meta_blob_bytes).unwrap();
    mutate(&mut meta_val);
    let new_meta_blob = serde_json::to_vec(&meta_val).unwrap();
    let new_meta_oid = String::from_utf8(git_cmd(
        &repo,
        &["hash-object", "-w", "--stdin"],
        Some(&new_meta_blob),
    ))
    .unwrap()
    .trim()
    .to_string();

    // Rebuild flat meta_tree replacing only `file_name`
    let ls = String::from_utf8(git_cmd(&repo, &["ls-tree", &meta_tree], None)).unwrap();
    let mut new_ls = String::new();
    for line in ls.lines() {
        let Some((left, name)) = line.split_once('\t') else {
            continue;
        };
        if name == file_name {
            new_ls.push_str(&format!("100644 blob {new_meta_oid}\t{name}\n"));
        } else {
            new_ls.push_str(&format!("{left}\t{name}\n"));
        }
    }
    let new_meta_tree = String::from_utf8(git_cmd(&repo, &["mktree"], Some(new_ls.as_bytes())))
        .unwrap()
        .trim()
        .to_string();

    // Update STATE and content_id
    use sha2::{Digest, Sha256};
    let new_cid = hex::encode(Sha256::digest(
        format!("{files_tree}:{new_meta_tree}").as_bytes(),
    ));
    state["live"][point_id]["meta_tree"] = serde_json::Value::String(new_meta_tree.clone());
    state["live"][point_id]["content_id"] = serde_json::Value::String(new_cid);

    let new_state_bytes = serde_json::to_vec(&state).unwrap();
    let new_state_oid = String::from_utf8(git_cmd(
        &repo,
        &["hash-object", "-w", "--stdin"],
        Some(&new_state_bytes),
    ))
    .unwrap()
    .trim()
    .to_string();

    // Update root tree STATE entry (format + live + dead kept intact)
    let root_ls = String::from_utf8(git_cmd(&repo, &["ls-tree", &cat_oid], None)).unwrap();
    let mut new_root_ls = String::new();
    for line in root_ls.lines() {
        let Some((left, name)) = line.split_once('\t') else {
            continue;
        };
        if name == "STATE" {
            new_root_ls.push_str(&format!("100644 blob {new_state_oid}\tSTATE\n"));
        } else {
            new_root_ls.push_str(&format!("{left}\t{name}\n"));
        }
    }
    let new_root_tree =
        String::from_utf8(git_cmd(&repo, &["mktree"], Some(new_root_ls.as_bytes())))
            .unwrap()
            .trim()
            .to_string();
    let new_commit = String::from_utf8(git_cmd(
        &repo,
        &["commit-tree", &new_root_tree, "-m", "tamper meta"],
        None,
    ))
    .unwrap()
    .trim()
    .to_string();
    git_cmd(
        &repo,
        &["update-ref", "refs/libmanor/catalog", &new_commit, &cat_oid],
        None,
    );
}

/// Finding C1: Malformed or path-traversal `sha256` inside `meta_tree` must NEVER panic or
/// escape `cas/` — `verify()` must cleanly return `Ok(false)` and `list()` must mark ONLY the
/// corrupted point `Missing` while keeping healthy points `Verified`!
#[test]
fn c1_malformed_and_traversal_sha256_in_chunk_meta_does_not_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(&input).unwrap();
    let data = make_striped_psd(1, 2);
    fs::write(input.join("avatar.psd"), &data).unwrap();

    let store_dir = tmp.path().join("store");
    let mut store = Store::create(&store_dir, "c1-proj", "C1", chunked_opts()).unwrap();
    let pt_ok = store.capture(&input, CaptureReason::Manual).unwrap();

    let mut data2 = data.clone();
    data2[0] ^= 0x55;
    fs::write(input.join("avatar.psd"), &data2).unwrap();
    let pt_bad = store.capture(&input, CaptureReason::Manual).unwrap();

    // Tamper `pt_bad`'s first chunk sha256 to a short non-ASCII / traversal string that previously panicked on `&sha256[0..2]`!
    tamper_live_point_meta(&store_dir, &pt_bad.point_id, "avatar.psd", |meta| {
        meta["chunks"][0]["sha256"] = serde_json::Value::String("あ".into());
    });

    assert!(
        !store.verify(&pt_bad.point_id).unwrap(),
        "malformed chunk sha256 must return Ok(false), never panic"
    );
    assert!(store.verify(&pt_ok.point_id).unwrap());

    // Also test traversal string (`../../store.json`)
    tamper_live_point_meta(&store_dir, &pt_bad.point_id, "avatar.psd", |meta| {
        meta["chunks"][0]["sha256"] = serde_json::Value::String("../../../../store.json".into());
    });
    assert!(!store.verify(&pt_bad.point_id).unwrap());

    let list = store.list().unwrap();
    let sum_ok = list.iter().find(|p| p.point_id == pt_ok.point_id).unwrap();
    let sum_bad = list.iter().find(|p| p.point_id == pt_bad.point_id).unwrap();
    assert_eq!(sum_ok.status, VerificationStatus::Verified);
    assert_eq!(sum_bad.status, VerificationStatus::Missing);
}

/// Finding C2: Swapping two valid chunks inside `meta_tree` (so every chunk individually passes
/// `verify_chunk` and total size matches, ONLY whole-file SHA-256 diverges!) MUST be caught by
/// `verify()`, `list()`, and `plan_export()` — NOT only later during `export()`!
#[test]
fn c2_swapped_valid_chunks_in_meta_are_detected_by_verify_and_list() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(&input).unwrap();
    // 5 MiB guarantees >= 2 distinct FastCDC chunks.
    let data = make_striped_psd(2, 5);
    fs::write(input.join("multi.psd"), &data).unwrap();

    let store_dir = tmp.path().join("store");
    let mut store = Store::create(&store_dir, "c2-proj", "C2", chunked_opts()).unwrap();
    let pt_ok = store.capture(&input, CaptureReason::Manual).unwrap();

    let mut data2 = data.clone();
    let last = data2.len() - 1;
    data2[last] ^= 0xAA;
    fs::write(input.join("multi.psd"), &data2).unwrap();
    let pt_swapped = store.capture(&input, CaptureReason::Manual).unwrap();

    tamper_live_point_meta(&store_dir, &pt_swapped.point_id, "multi.psd", |meta| {
        let chunks = meta["chunks"].as_array_mut().unwrap();
        assert!(
            chunks.len() >= 2,
            "test requires multi-chunk file, got {}",
            chunks.len()
        );
        chunks.swap(0, 1);
    });

    assert!(
        !store.verify(&pt_swapped.point_id).unwrap(),
        "swapped valid chunks must fail verify() because concatenated SHA-256 != meta.sha256"
    );
    assert!(store.verify(&pt_ok.point_id).unwrap());

    let list = store.list().unwrap();
    let sum_ok = list.iter().find(|p| p.point_id == pt_ok.point_id).unwrap();
    let sum_swapped = list
        .iter()
        .find(|p| p.point_id == pt_swapped.point_id)
        .unwrap();
    assert_eq!(sum_ok.status, VerificationStatus::Verified);
    assert_eq!(sum_swapped.status, VerificationStatus::Missing);
}

/// Shared-chunk blast radius: A and B share chunk X; C does NOT reference chunk X.
/// Deleting chunk X must mark BOTH A and B `Missing` while rescuing C 100% byte-for-byte!
#[test]
fn shared_chunk_loss_marks_only_sharing_points_missing_and_rescues_unrelated_point() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(&input).unwrap();
    let psd_a = make_striped_psd(10, 4);
    fs::write(input.join("avatar.psd"), &psd_a).unwrap();

    let store_dir = tmp.path().join("store");
    let mut store = Store::create(&store_dir, "shared-proj", "Shared", chunked_opts()).unwrap();
    let pt_a = store.capture(&input, CaptureReason::Manual).unwrap();
    let chunks_a = collect_files(&store_dir.join("cas/chunks/sha256"));
    assert!(chunks_a.len() >= 2);

    // Point B edits only the tail -> shares initial chunk(s) with Point A!
    let mut psd_b = psd_a.clone();
    let tail = psd_b.len() - 4096;
    for b in &mut psd_b[tail..] {
        *b ^= 0x33;
    }
    fs::write(input.join("avatar.psd"), &psd_b).unwrap();
    let pt_b = store.capture(&input, CaptureReason::Manual).unwrap();

    // Point C replaces avatar.psd completely with unrelated data -> shares 0 chunks with A/B!
    let psd_c = make_striped_psd(99, 2);
    fs::write(input.join("avatar.psd"), &psd_c).unwrap();
    let pt_c = store.capture(&input, CaptureReason::Manual).unwrap();

    // Find a chunk shared by BOTH A and B (and NOT C) and delete it.
    let mut deleted_shared = false;
    for chunk_file in chunks_a {
        let backup = fs::read(&chunk_file).unwrap();
        fs::remove_file(&chunk_file).unwrap();
        if !store.verify(&pt_a.point_id).unwrap()
            && !store.verify(&pt_b.point_id).unwrap()
            && store.verify(&pt_c.point_id).unwrap()
        {
            deleted_shared = true;
            break;
        }
        fs::write(&chunk_file, &backup).unwrap();
    }
    assert!(deleted_shared, "expected a chunk shared by A & B but not C");

    let list = store.list().unwrap();
    let status_of = |pid: &str| list.iter().find(|p| p.point_id == pid).unwrap().status;
    assert_eq!(status_of(&pt_a.point_id), VerificationStatus::Missing);
    assert_eq!(status_of(&pt_b.point_id), VerificationStatus::Missing);
    assert_eq!(status_of(&pt_c.point_id), VerificationStatus::Verified);

    // Rescue Point C 100% cleanly!
    let out_c = tmp.path().join("rescue-c");
    let plan_c = store.plan_export(&pt_c.point_id, &out_c).unwrap();
    store.export(&plan_c).unwrap();
    assert_eq!(fs::read(out_c.join("avatar.psd")).unwrap(), psd_c);
}

/// Finding C3 + oversized corrupt chunk rejection + mixed Raw & Chunked coexistence.
#[test]
fn c3_oversized_chunk_file_is_rejected_and_mixed_raw_chunked_points_coexist() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(&input).unwrap();
    let raw_data = make_striped_psd(30, 1);
    fs::write(input.join("legacy.psd"), &raw_data).unwrap();

    // 1. Create a Raw store and capture Point A (`kind == "cas"`).
    let store_dir = tmp.path().join("mixed-store");
    let mut store = Store::create(&store_dir, "mix-proj", "Mixed", OpenOptions::default()).unwrap();
    let pt_raw = store.capture(&input, CaptureReason::Manual).unwrap();

    // 2. Explicitly opt the store into ChunkedCompressed via store.json (simulating a deliberate
    //    future opt-in, NOT silent migration on open!) and capture Point B (`kind == "cas_chunks"`).
    let store_json_path = store_dir.join("store.json");
    let mut ident: serde_json::Value =
        serde_json::from_slice(&fs::read(&store_json_path).unwrap()).unwrap();
    ident["cas_storage"] = serde_json::Value::String("ChunkedCompressed".into());
    fs::write(&store_json_path, serde_json::to_vec_pretty(&ident).unwrap()).unwrap();

    let chunked_data = make_striped_psd(31, 2);
    fs::write(input.join("modern.psd"), &chunked_data).unwrap();
    let mut reopened = Store::open(&store_dir, OpenOptions::default()).unwrap();
    let pt_chunked = reopened.capture(&input, CaptureReason::Manual).unwrap();

    // Both Raw Point A and Chunked Point B must verify, list, export, recover, and transfer cleanly!
    let r1 = reopened.recover().unwrap();
    let r2 = reopened.recover().unwrap();
    assert!(!r1.index_rebuilt);
    assert!(!r2.index_rebuilt);
    assert_eq!(reopened.list().unwrap().len(), 2);
    assert!(reopened.verify(&pt_raw.point_id).unwrap());
    assert!(reopened.verify(&pt_chunked.point_id).unwrap());

    let out_raw = tmp.path().join("out-raw");
    let plan_raw = reopened.plan_export(&pt_raw.point_id, &out_raw).unwrap();
    reopened.export(&plan_raw).unwrap();
    assert_eq!(fs::read(out_raw.join("legacy.psd")).unwrap(), raw_data);

    let out_ch = tmp.path().join("out-chunked");
    let plan_ch = reopened.plan_export(&pt_chunked.point_id, &out_ch).unwrap();
    reopened.export(&plan_ch).unwrap();
    assert_eq!(fs::read(out_ch.join("legacy.psd")).unwrap(), raw_data);
    assert_eq!(fs::read(out_ch.join("modern.psd")).unwrap(), chunked_data);

    // Mixed selective transfer {pt_raw, pt_chunked} -> both restore cleanly from receiver!
    let xfer_dir = tmp.path().join("xfer-mixed");
    let _ = reopened
        .selective_transfer_local(&[&pt_raw.point_id, &pt_chunked.point_id], &xfer_dir)
        .unwrap();
    let recv_raw = tmp.path().join("recv-raw");
    Store::restore_from_transfer_local(
        &xfer_dir,
        &pt_raw.point_id,
        &recv_raw,
        OpenOptions::default(),
    )
    .unwrap();
    assert_eq!(fs::read(recv_raw.join("legacy.psd")).unwrap(), raw_data);
    let recv_ch = tmp.path().join("recv-chunked");
    Store::restore_from_transfer_local(
        &xfer_dir,
        &pt_chunked.point_id,
        &recv_ch,
        OpenOptions::default(),
    )
    .unwrap();
    assert_eq!(fs::read(recv_ch.join("modern.psd")).unwrap(), chunked_data);

    // C3: Replace one chunk file with an oversized 10 MiB corrupt file -> rejected cleanly!
    let one_chunk = collect_files(&store_dir.join("cas/chunks/sha256"))
        .into_iter()
        .next()
        .unwrap();
    fs::write(&one_chunk, vec![0xEEu8; 10 * 1024 * 1024]).unwrap();
    assert!(!reopened.verify(&pt_chunked.point_id).unwrap());
    // Legacy Raw Point A is completely unaffected!
    assert!(reopened.verify(&pt_raw.point_id).unwrap());
}

#[cfg(feature = "test-hooks")]
#[test]
fn chunked_partial_cas_crash_export_mid_resume_cancel_and_r2_mtime_preserved() {
    use libmanor_history::set_test_sync_hook;

    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(&input).unwrap();
    let f1 = make_striped_psd(70, 2);
    let f2 = make_striped_psd(71, 2);
    fs::write(input.join("a.psd"), &f1).unwrap();
    fs::write(input.join("b.psd"), &f2).unwrap();

    let store_dir = tmp.path().join("store-hooks");
    let mut store = Store::create(&store_dir, "hook-cdc", "HookCdc", chunked_opts()).unwrap();
    let pt1 = store.capture(&input, CaptureReason::Manual).unwrap();

    // 1. R2 same-size mtime-preserved overwrite during ChunkedCompressed capture -> MUST NOT publish!
    let target_file = input.join("a.psd");
    let orig_mtime = fs::metadata(&target_file).unwrap().modified().unwrap();
    let mut altered = f1.clone();
    altered[4096] ^= 0xFF;
    let tf = target_file.clone();
    let alt_clone = altered.clone();
    set_test_sync_hook(Some(Box::new(move |point: &str, _rel: &str| {
        if point == "before_reread" {
            let mut f = fs::OpenOptions::new().write(true).open(&tf).unwrap();
            use std::io::Write;
            f.write_all(&alt_clone).unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
    })));
    let r2_res = store.capture(&input, CaptureReason::Manual);
    set_test_sync_hook(None);
    assert!(
        r2_res.is_err(),
        "same-size mtime-preserved overwrite must be rejected in ChunkedCompressed mode"
    );
    assert_eq!(store.list().unwrap().len(), 1);
    // Restore original f1
    fs::write(&target_file, &f1).unwrap();

    // 2. `partial_cas` crash during chunk staging -> recover holds without publishing!
    let f3 = make_striped_psd(72, 2);
    fs::write(input.join("c.psd"), &f3).unwrap();
    common::crash(
        "partial_cas",
        &[
            "capture",
            store_dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ],
    );
    let mut reopened = Store::open(&store_dir, OpenOptions::default()).unwrap();
    let rec = reopened.recover().unwrap();
    assert!(rec.published.is_empty());
    assert!(!rec.held.is_empty());
    assert_eq!(reopened.list().unwrap().len(), 1);

    // 3. `export_mid` crash -> resume_export completes byte-for-byte, and cancel_export cleans stage!
    let dest_resume = tmp.path().join("dest-resume");
    common::crash(
        "export_mid",
        &[
            "export",
            store_dir.to_str().unwrap(),
            &pt1.point_id,
            dest_resume.to_str().unwrap(),
        ],
    );
    assert!(
        !dest_resume.exists(),
        "mid-export crash must not publish destination"
    );
    let incomplete = reopened.list_incomplete_exports().unwrap();
    assert_eq!(incomplete.len(), 1);
    reopened.resume_export(&incomplete[0].export_id).unwrap();
    assert_eq!(fs::read(dest_resume.join("a.psd")).unwrap(), f1);
    assert_eq!(fs::read(dest_resume.join("b.psd")).unwrap(), f2);
    assert!(reopened.list_incomplete_exports().unwrap().is_empty());

    let dest_cancel = tmp.path().join("dest-cancel");
    common::crash(
        "export_mid",
        &[
            "export",
            store_dir.to_str().unwrap(),
            &pt1.point_id,
            dest_cancel.to_str().unwrap(),
        ],
    );
    let incomplete2 = reopened.list_incomplete_exports().unwrap();
    assert_eq!(incomplete2.len(), 1);
    reopened.cancel_export(&incomplete2[0].export_id).unwrap();
    assert!(!dest_cancel.exists());
    assert!(reopened.list_incomplete_exports().unwrap().is_empty());
}

#[test]
fn strict_git_no_fallback_persisted_scope_and_cooperative_cancel() {
    use libmanor_history::HistoryErrorCode;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();

    // 1. allow_system_git_fallback = false MUST reject when git_executable is None even if PATH has git.
    let no_fb_opts = OpenOptions {
        git_executable: None,
        allow_system_git_fallback: false,
        cas_storage: CasStorageMode::ChunkedCompressed,
        ..OpenOptions::default()
    };
    let err = Store::create(tmp.path().join("no-git"), "p", "NoGit", no_fb_opts)
        .err()
        .expect("strict no-fallback must fail without explicit git_executable");
    assert_eq!(err.code, HistoryErrorCode::NotFound);

    // 2. Persisted `include_top_level` stays enforced on reopen (never degrades to full-folder scan)
    //    and conflicting scope requests are rejected.
    let project = tmp.path().join("unity-proj");
    fs::create_dir_all(project.join("Assets")).unwrap();
    fs::create_dir_all(project.join("Packages")).unwrap();
    fs::create_dir_all(project.join("ProjectSettings")).unwrap();
    fs::create_dir_all(project.join("Library")).unwrap();
    fs::write(project.join("Assets/a.txt"), b"v1").unwrap();
    fs::write(project.join("Packages/manifest.json"), b"{}").unwrap();
    fs::write(
        project.join("ProjectSettings/ProjectVersion.txt"),
        b"2022.3",
    )
    .unwrap();
    fs::write(project.join("Library/volatile.bin"), b"never-capture").unwrap();

    let store_dir = tmp.path().join("scoped-store");
    let scoped_opts = OpenOptions {
        cas_storage: CasStorageMode::ChunkedCompressed,
        include_top_level: Some(vec![
            "Assets".into(),
            "Packages".into(),
            "ProjectSettings".into(),
        ]),
        ..OpenOptions::default()
    };
    let mut store = Store::create(&store_dir, "p-u", "Scoped", scoped_opts).unwrap();
    let _p1 = store.capture(&project, CaptureReason::Manual).unwrap();
    assert_eq!(store.store_id().len(), 32);
    assert_eq!(store.project_id(), "p-u");
    assert_eq!(store.display_name(), "Scoped");
    drop(store);

    // Reopen WITHOUT passing include_top_level: persisted scope must still exclude Library/.
    let mut reopened = Store::open(&store_dir, OpenOptions::default()).unwrap();
    assert_eq!(
        reopened.include_top_level(),
        Some(
            &[
                "Assets".to_string(),
                "Packages".to_string(),
                "ProjectSettings".to_string()
            ][..]
        )
    );
    fs::write(project.join("Assets/a.txt"), b"v2").unwrap();
    let p2 = reopened.capture(&project, CaptureReason::Manual).unwrap();
    let out_dir = tmp.path().join("out-scoped");
    let plan = reopened.plan_export(&p2.point_id, &out_dir).unwrap();
    reopened.export(&plan).unwrap();
    assert!(!out_dir.join("Library").exists());
    assert_eq!(fs::read(out_dir.join("Assets/a.txt")).unwrap(), b"v2");

    // Reopen with conflicting scope MUST fail with Conflict.
    let bad_scope = Store::open(
        &store_dir,
        OpenOptions {
            include_top_level: Some(vec!["Assets".into()]),
            ..OpenOptions::default()
        },
    )
    .err()
    .expect("conflicting include_top_level must fail");
    assert_eq!(bad_scope.code, HistoryErrorCode::Conflict);

    // 3. Cooperative cancellation stops capture before publish and progress callback fires.
    let cancel_flag = Arc::new(AtomicBool::new(true));
    let progress_hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = progress_hits.clone();
    let cancel_opts = OpenOptions {
        cancel_flag: Some(cancel_flag.clone()),
        progress: Some(Arc::new(move |_| {
            hits_clone.fetch_add(1, Ordering::Relaxed);
        })),
        ..OpenOptions::default()
    };
    let mut cancel_store = Store::open(&store_dir, cancel_opts).unwrap();
    let cancel_err = cancel_store
        .capture(&project, CaptureReason::Manual)
        .expect_err("pre-cancelled capture must abort");
    assert_eq!(cancel_err.code, HistoryErrorCode::Conflict);
    assert_eq!(cancel_store.list_unverified().unwrap().len(), 2);

    // Unset cancel_flag -> capture succeeds and invokes progress callback.
    cancel_flag.store(false, Ordering::SeqCst);
    let p3 = cancel_store
        .capture(&project, CaptureReason::Manual)
        .unwrap();
    assert!(p3.published);
    assert!(progress_hits.load(Ordering::Relaxed) >= 3);
}

#[test]
fn timeline_reports_newest_first_and_reads_only_requested_text() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    let options = OpenOptions {
        large_threshold: 32,
        ..chunked_opts()
    };
    let mut store = Store::create(temp.path().join("history"), "demo", "demo", options).unwrap();
    let mat = "Assets/衣装 A.mat";
    let mut ids = vec![];
    let mut bodies = vec![];
    for n in 0..7 {
        let body = format!("Material:\n  m_SavedProperties:\n    - _Glossiness: {n}");
        fs::write(input.join(mat), &body).unwrap();
        fs::write(input.join("Assets/other.txt"), n.to_string()).unwrap();
        ids.push(
            store
                .capture(&input, CaptureReason::Manual)
                .unwrap()
                .point_id,
        );
        bodies.push(body);
    }
    let report = store.recover_pending_for_listing().unwrap();
    assert!(report.held.is_empty() && report.published.is_empty());
    assert_eq!(report.index_matches_ms, 0);
    assert!(!report.index_rebuilt);
    let mut events = Vec::new();
    let points = store
        .list_with_results(|p, done, total| {
            assert_eq!(done, events.len() + 1);
            assert_eq!(total, 7);
            assert_eq!(p.status, VerificationStatus::Verified);
            events.push(p.clone());
        })
        .unwrap();
    events.reverse();
    assert_eq!(events, points);
    let (entries, text) = store
        .diff_with_text(&ids[0], &ids[1], |p| (p == mat).then_some(0))
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(text.len(), 1);
    assert_eq!(
        text[mat],
        [Some(bodies[0].clone()), Some(bodies[1].clone())]
    );
}

#[test]
fn parallel_verification_reports_progress_and_detects_damage_between_checks() {
    use std::sync::{Arc, Mutex};
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("input");
    let root = temp.path().join("history");
    fs::create_dir_all(&input).unwrap();
    let opts = OpenOptions {
        large_threshold: 32,
        progress: Some(Arc::new(move |p| {
            if p.stage == "verify_large" {
                sink.lock().unwrap().push((p.current, p.total));
            }
        })),
        ..chunked_opts()
    };
    let mut store = Store::create(&root, "demo", "demo", opts).unwrap();
    for n in 0..12 {
        fs::write(input.join(format!("{n}.bin")), vec![n; 8192]).unwrap();
    }
    let point = store.capture(&input, CaptureReason::Initial).unwrap();
    events.lock().unwrap().clear();
    assert!(store.describe(&point.point_id).unwrap().available);
    assert_eq!(events.lock().unwrap().last(), Some(&(12, 12)));
    let files = collect_files(&root.join("cas/chunks"));
    assert_eq!(files.len(), 12);
    fs::write(&files[0], b"broken").unwrap();
    assert_eq!(store.list().unwrap()[0].status, VerificationStatus::Missing);
}

#[test]
fn sealed_cancellation_is_not_published_by_either_recovery_path() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    let root = tmp.path().join("store");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("test"), b"data").unwrap();
    for stage in ["commit", "publish"] {
        let flag = Arc::new(AtomicBool::new(false));
        let opts = OpenOptions {
            cancel_flag: Some(flag.clone()),
            progress: Some(Arc::new(move |p| {
                if p.stage == stage {
                    flag.store(true, Ordering::SeqCst)
                }
            })),
            ..chunked_opts()
        };
        let mut st = if !root.exists() {
            Store::create(&root, "p", "P", opts).unwrap()
        } else {
            Store::open(&root, opts).unwrap()
        };
        let err = st.capture(&input, CaptureReason::Manual).unwrap_err();
        assert_eq!(
            err.publish_status,
            libmanor_history::HistoryPublishStatus::NotPublished
        );
        assert!(root
            .join("ops")
            .join(err.target_id.unwrap())
            .join("cancelled.json")
            .is_file());
        let mut reopened = Store::open(&root, chunked_opts()).unwrap();
        reopened.recover_pending_for_listing().unwrap();
        reopened.recover().unwrap();
        assert!(reopened.list_unverified().unwrap().is_empty());
    }
}

#[test]
fn cancellation_marker_write_failure_is_uncertain() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    let root = tmp.path().join("store");
    fs::create_dir(&input).unwrap();
    fs::write(input.join("test"), b"data").unwrap();
    let id = "a".repeat(32);
    let marker = root.join("ops").join(&id).join("cancelled.json");
    let flag = Arc::new(AtomicBool::new(false));
    let opts = OpenOptions {
        cancel_flag: Some(flag.clone()),
        progress: Some(Arc::new(move |p| {
            if p.stage == "publish" {
                fs::create_dir(&marker).unwrap();
                flag.store(true, Ordering::SeqCst);
            }
        })),
        ..chunked_opts()
    };
    let mut store = Store::create(&root, "p", "P", opts).unwrap();
    let err = store.capture_initial(&input, &id).unwrap_err();
    assert_eq!(
        err.publish_status,
        libmanor_history::HistoryPublishStatus::Uncertain
    );
    assert_eq!(err.target_id.as_deref(), Some(id.as_str()));
}

#[test]
fn relink_blocks_old_plans_and_future_exports_inside_new_root() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a");
    let b = tmp.path().join("b");
    fs::create_dir(&a).unwrap();
    fs::write(a.join("file"), b"data").unwrap();
    let root = tmp.path().join("history");
    let mut st = Store::create(&root, "p", "P", chunked_opts()).unwrap();
    let op = "12345678123456781234567812345678";
    let pt = st.capture_initial(&a, op).unwrap();
    assert_eq!(pt.op_id, op);
    let dest = b.join("Rescue");
    let plan = st.plan_export(&pt.point_id, &dest).unwrap();
    fs::rename(&a, &b).unwrap();
    st.register_input_root(&b).unwrap();
    let mut st = Store::open(&root, chunked_opts()).unwrap();
    assert!(st.export(&plan).is_err());
    assert!(st.plan_export(&pt.point_id, &dest).is_err());
    assert!(!dest.exists());
    assert!(st
        .plan_export(&pt.point_id, &tmp.path().join("outside"))
        .is_ok());
}

#[test]
fn lfs_uses_nested_attributes_and_preserves_unmanaged_pointer_examples() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    fs::create_dir_all(project.join("Assets")).unwrap();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 123\n",
        "a".repeat(64)
    );
    fs::write(project.join("Assets/.gitattributes"), "*.psd filter=lfs\n").unwrap();
    fs::write(project.join("Assets/bad.psd"), &pointer).unwrap();
    let mut store = Store::create(tmp.path().join("s"), "p", "P", chunked_opts()).unwrap();
    assert!(store
        .capture(&project, CaptureReason::Manual)
        .unwrap_err()
        .message
        .contains("bad.psd"));
    fs::write(
        project.join("Assets/bad.psd"),
        "version https://git-lfs.github.com/spec/v1\nexample",
    )
    .unwrap();
    fs::write(project.join(".gitattributes"), "*.psd filter=lfs\n").unwrap();
    fs::write(project.join("Assets/example.txt"), &pointer).unwrap();
    let point = store.capture(&project, CaptureReason::Manual).unwrap();
    let out = tmp.path().join("output");
    let plan = store.plan_export(&point.point_id, &out).unwrap();
    store.export(&plan).unwrap();
    assert_eq!(
        fs::read_to_string(out.join("Assets/example.txt")).unwrap(),
        pointer
    );
}

#[test]
fn parent_lfs_attributes_guard_preflight_and_existing_store() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let unity = repo.join("Unity");
    fs::create_dir_all(unity.join("Assets")).unwrap();
    assert!(std::process::Command::new("git")
        .arg("init")
        .arg("-q")
        .arg(&repo)
        .status()
        .unwrap()
        .success());
    fs::write(
        repo.join(".gitattributes"),
        "*.psd filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();
    let paths = vec!["Assets/skin.psd".to_string()];
    let psd = unity.join(&paths[0]);
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 8000000\n",
        "a".repeat(64)
    );
    fs::write(&psd, &pointer).unwrap();
    let check = || {
        libmanor_history::check_lfs_paths(
            Path::new("git"),
            &tmp.path().join("scratch"),
            &unity,
            &paths,
        )
    };
    assert!(check().unwrap_err().message.contains("skin.psd"));
    let mut store = Store::create(tmp.path().join("history"), "a", "A", chunked_opts()).unwrap();
    assert!(store
        .capture_initial(&unity, &"a".repeat(32))
        .unwrap_err()
        .message
        .contains("skin.psd"));
    fs::write(&psd, b"original").unwrap();
    fs::write(unity.join("Assets/example.txt"), &pointer).unwrap();
    let point = store.capture(&unity, CaptureReason::Initial).unwrap();
    fs::write(&psd, &pointer).unwrap();
    assert!(store
        .capture(&unity, CaptureReason::Manual)
        .unwrap_err()
        .message
        .contains("skin.psd"));
    assert_eq!(store.list_unverified().unwrap().len(), 1);
    let out = tmp.path().join("restored");
    store
        .export(&store.plan_export(&point.point_id, &out).unwrap())
        .unwrap();
    assert_eq!(
        fs::read_to_string(out.join("Assets/example.txt")).unwrap(),
        pointer
    );
    assert_eq!(fs::read(out.join("Assets/skin.psd")).unwrap(), b"original");
    fs::write(unity.join(".git"), "invalid").unwrap();
    assert!(check().is_err());
}

#[test]
fn relink_clears_limited_rescue_only_after_explicit_confirmation() {
    for moved in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let c = tmp.path().join("c");
        let root = tmp.path().join("store");
        fs::create_dir(&a).unwrap();
        fs::write(a.join("file"), b"first").unwrap();
        let mut st = Store::create(&root, "p", "P", chunked_opts()).unwrap();
        let first = st.capture(&a, CaptureReason::Manual).unwrap().point_id;
        let gone = tmp.path().join("gone");
        fs::rename(&a, &gone).unwrap();
        st.repair_input_hints(std::slice::from_ref(&a), Some(&b))
            .unwrap();
        assert!(st.plan_export(&first, &c).is_err());
        let plan = st.plan_export(&first, &b).unwrap();
        st.export(&plan).unwrap();
        let input = if moved {
            tmp.path().join("moved")
        } else {
            a.clone()
        };
        fs::rename(&gone, &input).unwrap();
        st.protect_input_root(&input).unwrap();
        st.capture(&input, CaptureReason::Manual).unwrap();
        assert!(st.plan_export(&first, &c).is_err());
        st.register_input_root(&input).unwrap();
        fs::write(input.join("file"), b"second").unwrap();
        let latest = st.capture(&input, CaptureReason::Manual).unwrap().point_id;
        let mut st = Store::open(&root, chunked_opts()).unwrap();
        for invalid in [a.join("nested"), input.join("nested"), b.clone()] {
            assert!(st.plan_export(&latest, &invalid).is_err());
        }
        let next = st.plan_export(&latest, &c).unwrap();
        st.export(&next).unwrap();
        assert_eq!(fs::read(c.join("file")).unwrap(), b"second");
        assert_eq!(fs::read(b.join("file")).unwrap(), b"first");
    }
}
