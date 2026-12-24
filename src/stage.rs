//! Prepare large objects before assembling the trees. Workers read published
//! objects but write only to this operation’s staging directory.
use crate::walk::{FileFingerprintMeta, WalkEntry};
use crate::{
    cas, changed_input, chunk, file_fingerprint_meta, fsutil, ids, write_stage_chunk,
    write_stage_stream, CaptureOverlay, CasStorageMode, ChunkRef, ErrorCode, HistoryError, Result,
    Stage, StagedObject, Store,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{mpsc, Mutex};

pub(super) struct Prepared {
    pub before: FileFingerprintMeta,
    pub sha: String,
    pub chunks: Option<Vec<ChunkRef>>,
}

#[derive(Default)]
pub(super) struct Batch {
    pub files: BTreeMap<usize, Prepared>,
    pub objects: Vec<StagedObject>,
    pub verified: BTreeSet<(String, u64, bool)>,
    pub written: u64,
}

#[derive(Default)]
struct ObjectUpdates {
    verified: Vec<(String, u64, bool)>,
    written: u64,
}

struct Staging<'a> {
    store: &'a Store,
    dir: &'a Path,
    // A single worker checks or stages each object. All workers must finish
    // successfully before any claims can be used to build a seal.
    claimed: Mutex<BTreeSet<StagedObject>>,
}

impl Staging<'_> {
    fn object(
        &self,
        output: &mut ObjectUpdates,
        sha: &str,
        size: u64,
        chunked: bool,
        write: impl FnOnce(&Path) -> Result<u64>,
    ) -> Result<()> {
        let obj = StagedObject {
            sha256: sha.to_owned(),
            size,
            chunked,
        };
        if !self.claimed.lock().unwrap().insert(obj) {
            return Ok(());
        }
        let root = &self.store.root;
        let existing = if chunked {
            if cas::chunk_path(root, sha).exists() {
                if !cas::verify_chunk(root, sha, size)? {
                    return Err(HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Place,
                        "既存のチャンク実体が壊れています",
                        false,
                        &["自動確定しない"],
                    ));
                }
                true
            } else {
                false
            }
        } else {
            cas::verify_object(root, sha, size)?
        };
        if existing {
            output.verified.push((sha.to_owned(), size, chunked));
        } else {
            let dir = if chunked {
                self.dir.join("chunks")
            } else {
                self.dir.to_owned()
            };
            output.written += write(&dir.join(sha))?;
        }
        Ok(())
    }

    fn prepare(
        &self,
        output: &mut ObjectUpdates,
        entry: &WalkEntry,
        edit: Option<&CaptureOverlay>,
    ) -> Result<Prepared> {
        let path = &entry.abs;
        let fingerprint = || {
            std::fs::metadata(path)
                .map(|m| file_fingerprint_meta(&m))
                .map_err(|e| HistoryError::io(Stage::Capture, path, e))
        };
        let before = fingerprint()?;
        if before.len != entry.size {
            return Err(changed_input());
        }
        let size = edit.map_or(entry.size, |e| e.bytes.len() as u64);
        let (sha, chunks) = match self.store.identity.cas_storage {
            CasStorageMode::Raw => {
                let sha = if let Some(e) = edit {
                    ids::sha256_hex(&e.bytes)
                } else {
                    let (sha, n) = ids::sha256_file(path).map_err(|_| changed_input())?;
                    if n != size {
                        return Err(changed_input());
                    }
                    sha
                };
                self.object(output, &sha, size, false, |dest| {
                    if let Some(e) = edit {
                        fsutil::write_atomic(dest, &e.bytes)?;
                    } else {
                        write_stage_stream(path, dest, &sha, size)?;
                    }
                    Ok(size)
                })?;
                (sha, None)
            }
            CasStorageMode::ChunkedCompressed => {
                let mut whole = Sha256::new();
                let mut refs = Vec::new();
                let mut total = 0;
                let mut add = |bytes: &[u8]| -> Result<()> {
                    self.store.check_cancelled(Stage::Capture)?;
                    let n = bytes.len() as u64;
                    total += n;
                    // A single chunk is byte-for-byte the whole file.
                    if n != size {
                        whole.update(bytes);
                    }
                    let sha = ids::sha256_hex(bytes);
                    self.object(output, &sha, n, true, |dest| {
                        let frame = chunk::encode_chunk_frame(bytes);
                        write_stage_chunk(dest, &frame)?;
                        Ok(frame.len() as u64)
                    })?;
                    refs.push(ChunkRef {
                        sha256: sha,
                        size: n,
                    });
                    Ok(())
                };
                if let Some(e) = edit {
                    let mut rest = e.bytes.as_slice();
                    while !rest.is_empty() {
                        let cut = chunk::find_fastcdc_cut(rest);
                        add(&rest[..cut])?;
                        rest = &rest[cut..];
                    }
                } else {
                    chunk::chunk_file_stream(path, add)?;
                }
                if total != size || refs.is_empty() {
                    return Err(changed_input());
                }
                let sha = if refs.len() == 1 {
                    refs[0].sha256.clone()
                } else {
                    hex::encode(whole.finalize())
                };
                (sha, Some(refs))
            }
        };
        if before != fingerprint()? {
            return Err(changed_input());
        }
        Ok(Prepared {
            before,
            sha,
            chunks,
        })
    }
}

pub(super) fn prepare_large(
    store: &Store,
    dir: &Path,
    entries: &[WalkEntry],
    overlays: &BTreeMap<usize, &CaptureOverlay>,
) -> Result<Batch> {
    let mut jobs = Vec::new();
    for (idx, entry) in entries.iter().enumerate().filter(|(_, e)| !e.is_dir) {
        let edit = overlays.get(&idx).copied();
        let size = edit.map_or(entry.size, |e| e.bytes.len() as u64);
        if size >= store.identity.large_threshold {
            jobs.push((size, idx, entry, edit));
        }
    }
    if jobs.is_empty() {
        return Ok(Batch::default());
    }
    // Start the biggest files first. Only metadata, never a queue of file
    // contents, is retained. The ordered tree walk still runs on the caller.
    jobs.sort_unstable_by_key(|j| j.0);
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(4)
        .min(jobs.len());
    let staging = Staging {
        store,
        dir,
        claimed: Mutex::default(),
    };
    let queue = Mutex::new(jobs);
    let mut batch = Batch::default();
    std::thread::scope(|scope| -> Result<()> {
        let (tx, rx) = mpsc::channel();
        for _ in 0..workers {
            let (tx, queue, staging) = (tx.clone(), &queue, &staging);
            scope.spawn(move || loop {
                let Some((_, idx, entry, edit)) = queue.lock().unwrap().pop() else {
                    break;
                };
                let mut result = ObjectUpdates::default();
                let file = store
                    .check_cancelled(Stage::Capture)
                    .and_then(|_| staging.prepare(&mut result, entry, edit));
                let failed = file.is_err();
                if tx.send(file.map(|file| (idx, file, result))).is_err() || failed {
                    break;
                }
            });
        }
        drop(tx);
        for ready in rx {
            let (idx, file, partial) = ready?;
            batch.files.insert(idx, file);
            batch.verified.extend(partial.verified);
            batch.written += partial.written;
            if batch.files.len() == 1 || batch.files.len().is_multiple_of(8) {
                store.emit_progress("hash", batch.files.len() as u64, entries.len() as u64);
            }
        }
        Ok(())
    })?;
    batch.objects = staging.claimed.into_inner().unwrap().into_iter().collect();
    Ok(batch)
}
