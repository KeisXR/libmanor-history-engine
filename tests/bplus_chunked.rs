//! Integration tests for B+ `CasStorageMode::ChunkedCompressed` (FastCDC + adaptive LZ4):
//! - Byte-for-byte roundtrip, in-place & byte-shifted partial-edit deduplication, R6 zero-stage-write on unchanged chunks
//! - Backward read compatibility with existing Raw CAS stores (NO silent migration)
//! - Single-chunk corruption detection & healthy-point rescue (R1)
//! - Selective transfer T08/T19 (0 B-exclusive chunks) & single-chunk resume T20
//! - Read-only reachability accounting T07 (no auto physical GC)
//! - Crash recovery (sealed auto-promote & corrupt staged chunk rejection under `test-hooks`)

#[cfg(feature = "test-hooks")]
mod common;

use libmanor_history::compare::{run_stage1_comparison, BackendBPlus, HistoryBackend};
use libmanor_history::{CaptureReason, CasStorageMode, OpenOptions, Store, VerificationStatus};
use std::fs;
use std::path::Path;

fn chunked_opts() -> OpenOptions {
    OpenOptions {
        cas_storage: CasStorageMode::ChunkedCompressed,
        ..OpenOptions::default()
    }
}

fn dir_size(dir: &Path) -> u64 {
    let mut sum = 0u64;
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if let Ok(m) = fs::symlink_metadata(&p) {
                if m.is_dir() {
                    sum += dir_size(&p);
                } else if m.is_file() {
                    sum += m.len();
                }
            }
        }
    }
    sum
}

fn make_striped_psd(seed: u64, mib: usize) -> Vec<u8> {
    let len = mib * 1024 * 1024;
    let mut out = vec![0u8; len];
    let mut s = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
    for (idx, chunk) in out.chunks_mut(64 * 1024).enumerate() {
        if idx % 2 == 0 {
            let pat = format!("PSD_CHUNK_TEST_{seed:03}_{idx:04}_RGBA_00112233");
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

#[test]
fn chunked_bplus_deduplicates_shifted_edits_preserves_r6_and_restores_exact_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets/Textures")).unwrap();
    fs::create_dir_all(input.join("Assets/Materials")).unwrap();
    fs::write(input.join("Assets/Materials/hair.mat"), b"color: red\r\n").unwrap();

    let psd_v1 = make_striped_psd(1, 6); // 6 MiB
    fs::write(input.join("Assets/Textures/avatar.psd"), &psd_v1).unwrap();

    let store_dir = tmp.path().join("store-chunked");
    let mut store = Store::create(&store_dir, "chunk-proj", "ChunkAvatar", chunked_opts()).unwrap();

    // 1. Initial capture
    let p1 = store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p1.published);
    assert!(p1.stage_bytes_written > 0);
    // Compressed chunks must be significantly smaller than 6 MiB raw!
    let cas_after_p1 = dir_size(&store_dir.join("cas"));
    assert!(
        cas_after_p1 < 4 * 1024 * 1024,
        "expected compressible 6 MiB PSD to shrink below 4 MiB, got {cas_after_p1}B"
    );

    // 2. Unchanged capture -> R6: 0 bytes written to stage!
    let p_noop = store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p_noop.published);
    assert_eq!(
        p_noop.stage_bytes_written, 0,
        "unchanged chunked file must reuse all verified chunks with 0 stage bytes"
    );

    // 3. Shift-insert 137 bytes near start of 6 MiB PSD -> FastCDC reuses majority of chunks!
    let mut psd_v2 = Vec::with_capacity(psd_v1.len() + 137);
    psd_v2.extend_from_slice(&psd_v1[..128 * 1024]);
    psd_v2.extend_from_slice(&[0x7Au8; 137]);
    psd_v2.extend_from_slice(&psd_v1[128 * 1024..]);
    fs::write(input.join("Assets/Textures/avatar.psd"), &psd_v2).unwrap();

    let p2 = store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p2.published);
    let cas_after_p2 = dir_size(&store_dir.join("cas"));
    let delta_bytes = cas_after_p2 - cas_after_p1;
    assert!(
        delta_bytes < (cas_after_p1 * 6) / 10,
        "FastCDC shift-insert delta ({delta_bytes}B) must be well below full copy ({cas_after_p1}B)"
    );

    // 4. Export both p1 and p2 and verify 100% byte-for-byte identity
    let out1 = tmp.path().join("out1");
    let plan1 = store.plan_export(&p1.point_id, &out1).unwrap();
    store.export(&plan1).unwrap();
    assert_eq!(
        fs::read(out1.join("Assets/Textures/avatar.psd")).unwrap(),
        psd_v1
    );

    let out2 = tmp.path().join("out2");
    let plan2 = store.plan_export(&p2.point_id, &out2).unwrap();
    store.export(&plan2).unwrap();
    assert_eq!(
        fs::read(out2.join("Assets/Textures/avatar.psd")).unwrap(),
        psd_v2
    );

    // 5. Reopen + recover twice converges cleanly without rebuilding index
    let mut reopened = Store::open(&store_dir, OpenOptions::default()).unwrap();
    let r1 = reopened.recover().unwrap();
    let r2 = reopened.recover().unwrap();
    assert!(!r1.index_rebuilt);
    assert!(!r2.index_rebuilt);
    assert_eq!(r1.catalog_oid, r2.catalog_oid);
    assert_eq!(reopened.list().unwrap().len(), 3);
}

#[test]
fn existing_raw_store_is_not_silently_migrated_and_remains_readable() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    let blob = vec![0x42u8; 128 * 1024];
    fs::write(input.join("Assets/tex.bin"), &blob).unwrap();

    let store_dir = tmp.path().join("raw-store");
    let mut raw_store =
        Store::create(&store_dir, "raw-proj", "RawAvatar", OpenOptions::default()).unwrap();
    let p1 = raw_store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p1.published);
    assert!(store_dir.join("cas/sha256").exists());
    assert!(!store_dir.join("cas/chunks").exists());

    // Even if caller passes `cas_storage: ChunkedCompressed` to `Store::open`, an existing Raw store
    // MUST keep its persisted `Raw` mode without silently migrating existing storage format!
    let mut reopened = Store::open(&store_dir, chunked_opts()).unwrap();
    fs::write(input.join("Assets/tex2.bin"), vec![0x43u8; 128 * 1024]).unwrap();
    let p2 = reopened.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p2.published);
    assert!(
        !store_dir.join("cas/chunks").exists(),
        "opening an existing Raw store must NOT silently migrate it to chunked CAS"
    );

    let out1 = tmp.path().join("out1");
    let plan1 = reopened.plan_export(&p1.point_id, &out1).unwrap();
    reopened.export(&plan1).unwrap();
    assert_eq!(fs::read(out1.join("Assets/tex.bin")).unwrap(), blob);
}

#[test]
fn single_chunk_corruption_isolates_affected_point_and_rescues_healthy_point() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    let a_data = make_striped_psd(10, 1);
    fs::write(input.join("Assets/a.psd"), &a_data).unwrap();

    let store_dir = tmp.path().join("store-corrupt");
    let mut store =
        Store::create(&store_dir, "corrupt-proj", "CorruptAvatar", chunked_opts()).unwrap();
    let pt_a = store.capture(&input, CaptureReason::Manual).unwrap();

    // Point B adds a B-only chunked file
    let b_only = make_striped_psd(20, 1);
    fs::write(input.join("Assets/b_only.psd"), &b_only).unwrap();
    let pt_b = store.capture(&input, CaptureReason::Manual).unwrap();

    // Find a chunk that exists ONLY after B (corrupt 1 byte inside it)
    let all_chunks_after_b = collect_files(&store_dir.join("cas/chunks/sha256"));
    let mut corrupted_one = false;
    for chunk_file in all_chunks_after_b {
        let orig = fs::read(&chunk_file).unwrap();
        let mut flipped = orig.clone();
        let last = flipped.len() - 1;
        flipped[last] ^= 0x01;
        fs::write(&chunk_file, &flipped).unwrap();
        if store.verify(&pt_a.point_id).unwrap() && !store.verify(&pt_b.point_id).unwrap() {
            corrupted_one = true;
            break;
        }
        fs::write(&chunk_file, &orig).unwrap();
    }
    assert!(
        corrupted_one,
        "expected to locate a B-only chunk to corrupt"
    );

    // R1: list() marks ONLY B as Missing while A stays Verified, and A exports 100%!
    let list = store.list().unwrap();
    let sum_a = list.iter().find(|p| p.point_id == pt_a.point_id).unwrap();
    let sum_b = list.iter().find(|p| p.point_id == pt_b.point_id).unwrap();
    assert_eq!(sum_a.status, VerificationStatus::Verified);
    assert!(sum_a.available);
    assert_eq!(sum_b.status, VerificationStatus::Missing);
    assert!(!sum_b.available);

    let out_a = tmp.path().join("rescue-a");
    let plan_a = store.plan_export(&pt_a.point_id, &out_a).unwrap();
    store.export(&plan_a).unwrap();
    assert_eq!(fs::read(out_a.join("Assets/a.psd")).unwrap(), a_data);
}

#[test]
fn chunked_bplus_passes_full_stage1_comparison_and_t07_reachability() {
    let tmp = tempfile::tempdir().unwrap();
    let mut backend = BackendBPlus::create(
        tmp.path().join("store-bplus-cdc"),
        "stage1-cdc",
        "CdcAvatar",
        chunked_opts(),
    )
    .unwrap();
    assert_eq!(backend.name(), "B+ (CDC+LZ4)");
    let m = run_stage1_comparison(&mut backend, &tmp.path().join("work")).unwrap();
    assert!(m.transfer_ac.leaked_local_refs.is_empty());
    assert!(m.transfer_c_only.leaked_local_refs.is_empty());
    assert!(m.transfer_abc_expanded.leaked_local_refs.is_empty());
    assert!(m.storage_after_c.cas_bytes > 0);
    // T07 read-only reachability accounting works on chunked CAS too (B was logically deleted in comparison).
    let reach = backend.store().analyze_cas_reachability().unwrap();
    assert!(reach.dead_only_object_count >= 1);
    assert!(reach.dead_only_reclaimable_bytes > 0);
    assert!(reach.live_referenced_bytes > 0);
}

#[test]
fn chunked_bplus_interrupted_transfer_resumes_only_missing_chunks() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    let f1 = make_striped_psd(101, 2);
    fs::write(input.join("Assets/base.psd"), &f1).unwrap();

    let mut store = Store::create(
        tmp.path().join("store"),
        "t20-cdc",
        "ResumeCdc",
        chunked_opts(),
    )
    .unwrap();
    let pt_a = store.capture(&input, CaptureReason::Manual).unwrap();

    let f2 = make_striped_psd(202, 4);
    fs::write(input.join("Assets/outfit.psd"), &f2).unwrap();
    let pt_c = store.capture(&input, CaptureReason::Manual).unwrap();

    let target = tmp.path().join("target");
    let _ = store
        .selective_transfer_local(&[&pt_a.point_id], &target)
        .unwrap();

    // Pre-copy half of C's chunks to simulate interrupted transfer before ref update
    let src_chunks = collect_files(&store.root().join("cas/chunks/sha256"));
    let mut pre_copied_bytes = 0u64;
    for (idx, src) in src_chunks.iter().enumerate() {
        let rel = src.strip_prefix(store.root()).unwrap();
        let dst = target.join(rel);
        if !dst.exists() && idx % 2 == 0 {
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::copy(src, &dst).unwrap();
            pre_copied_bytes += fs::metadata(src).unwrap().len();
        }
    }
    assert!(pre_copied_bytes > 0);

    // Resumed transfer must skip already-verified chunks and transfer strictly less than full CAS size!
    let full_cas_bytes = dir_size(&store.root().join("cas/chunks/sha256"));
    let rep = store
        .selective_transfer_local(&[&pt_a.point_id, &pt_c.point_id], &target)
        .unwrap();
    assert!(
        rep.transferred_wire_bytes < full_cas_bytes,
        "resumed chunk transfer ({}B) should skip pre-existing chunks (full={}B)",
        rep.transferred_wire_bytes,
        full_cas_bytes
    );

    let recv_c = tmp.path().join("recv-c");
    Store::restore_from_transfer_local(&target, &pt_c.point_id, &recv_c, OpenOptions::default())
        .unwrap();
    assert_eq!(fs::read(recv_c.join("Assets/base.psd")).unwrap(), f1);
    assert_eq!(fs::read(recv_c.join("Assets/outfit.psd")).unwrap(), f2);
}

#[cfg(feature = "test-hooks")]
#[test]
fn chunked_bplus_corrupt_staged_chunk_blocks_auto_promote_and_clean_sealed_recovers() {
    let tmp = tempfile::tempdir().unwrap();
    let input = tmp.path().join("input");
    fs::create_dir_all(input.join("Assets")).unwrap();
    let base = make_striped_psd(51, 1);
    fs::write(input.join("Assets/base.psd"), &base).unwrap();

    let store_dir = tmp.path().join("store-crash");
    let mut store = Store::create(&store_dir, "crash-cdc", "CrashCdc", chunked_opts()).unwrap();
    let p1 = store.capture(&input, CaptureReason::Manual).unwrap();
    assert!(p1.published);

    // 1. Kill `crash_worker` at `sealed` boundary on a chunked store -> recover MUST auto-promote cleanly!
    let second = make_striped_psd(52, 1);
    fs::write(input.join("Assets/second.psd"), &second).unwrap();
    common::crash(
        "sealed",
        &[
            "capture",
            store_dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ],
    );

    let mut reopened = Store::open(&store_dir, OpenOptions::default()).unwrap();
    let r1 = reopened.recover().unwrap();
    assert_eq!(r1.published.len(), 1, "sealed chunked op must auto-promote");
    let r2 = reopened.recover().unwrap();
    assert!(r2.published.is_empty());
    assert!(!r2.index_rebuilt);
    assert_eq!(r1.catalog_oid, r2.catalog_oid);

    let out2 = tmp.path().join("out-second");
    let plan2 = reopened.plan_export(&r1.published[0], &out2).unwrap();
    reopened.export(&plan2).unwrap();
    assert_eq!(fs::read(out2.join("Assets/second.psd")).unwrap(), second);

    // 2. Kill `crash_worker` at `sealed` boundary again, then tamper with a staged chunk -> MUST NOT promote!
    let third = make_striped_psd(53, 1);
    fs::write(input.join("Assets/third.psd"), &third).unwrap();
    common::crash(
        "sealed",
        &[
            "capture",
            store_dir.to_str().unwrap(),
            input.to_str().unwrap(),
        ],
    );
    let mut tampered = false;
    for op_entry in fs::read_dir(store_dir.join("ops")).unwrap().flatten() {
        let chunks_stage = op_entry.path().join("stage/chunks");
        if chunks_stage.exists() {
            if let Some(chunk_file) = collect_files(&chunks_stage).into_iter().next() {
                let mut bytes = fs::read(&chunk_file).unwrap();
                let last = bytes.len() - 1;
                bytes[last] ^= 0xFF;
                fs::write(&chunk_file, &bytes).unwrap();
                tampered = true;
                break;
            }
        }
    }
    assert!(tampered, "expected staged chunk file for sealed op");

    let r_bad = reopened.recover().unwrap();
    assert!(
        r_bad.published.is_empty(),
        "tampered staged chunk must NOT auto-promote"
    );
    assert!(
        !r_bad.held.is_empty(),
        "tampered staged chunk op must be held"
    );
    assert_eq!(reopened.list().unwrap().len(), 2);
}

fn collect_files(dir: &Path) -> Vec<std::path::PathBuf> {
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
