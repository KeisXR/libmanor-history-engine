use super::*;

/// Diagnostic only. Every dead-only object in a successful audit is still
/// needed for recovery. No path or authorization for physical deletion.
#[derive(Debug, PartialEq, Eq)]
pub struct CasRetentionAudit {
    pub store_id: String,
    pub catalog_oid: String,
    pub generation_refs: u64,
    pub quarantine_refs: usize,
    pub retained_dead_only_objects: usize,
    pub retained_dead_only_bytes: u64,
}

fn blocked() -> HistoryError {
    HistoryError::new(
        ErrorCode::Conflict,
        Stage::Verify,
        "保存操作または復旧用の記録を確認できないため、整理の判定を保留しました",
        false,
        &["保存領域の復旧と検査を行う"],
    )
}

impl Store {
    /// Explicit, potentially expensive check outside normal startup and listing.
    /// Version 1 retains all generations and the pre-delete quarantine refs.
    pub fn audit_cas_retention(&self) -> Result<CasRetentionAudit> {
        self.with_lock(|store| {
            store.require_idle_exports()?;
            let refs = store.git.retention_refs()?;
            let (oid, state) = store.require_catalog()?;
            if refs.get(CATALOG_REF) != Some(&oid)
                || state.generation >= refs.len() as u64
                || !index::index_matches(
                    &store.root,
                    &store.identity.store_id,
                    &store.git,
                    &oid,
                    &state,
                )?
            {
                return Err(blocked());
            }
            let mut receipts = store.check_completed_operations(&state)?;
            let verify_receipt = |id: &str,
                                  snapshot: &CatalogState,
                                  receipts: &mut BTreeMap<String, ReceiptRecord>|
             -> Result<()> {
                if let Some(rec) = receipts.remove(id) {
                    let p = snapshot.live.get(&rec.point_id).ok_or_else(blocked)?;
                    if p.op_id != rec.op_id || p.created_generation != snapshot.generation {
                        return Err(blocked());
                    }
                }
                Ok(())
            };
            verify_receipt(&oid, &state, &mut receipts)?;
            let mut remaining = refs.clone();
            remaining.remove(CATALOG_REF);
            for generation in 0..state.generation {
                store.check_cancelled(Stage::Verify)?;
                let id = remaining
                    .remove(&generation_ref(generation))
                    .ok_or_else(blocked)?;
                let snapshot = catalog::read_state(&store.git, &id)?;
                verify_receipt(&id, &snapshot, &mut receipts)?;
                if snapshot.generation != generation {
                    return Err(blocked());
                }
            }
            let mut quarantine_refs = 0;
            for (pid, dead) in &state.dead {
                store.check_cancelled(Stage::Verify)?;
                let before = dead.delete_generation.checked_sub(1).ok_or_else(blocked)?;
                if before >= state.generation {
                    return Err(blocked());
                }
                let id = refs.get(&generation_ref(before)).ok_or_else(blocked)?;
                // Expiry is committed with a new working backup. Only explicit
                // deletion also holds a quarantine ref to the previous catalog.
                if dead.delete_op_id != format!("expiry-{pid}") {
                    if remaining
                        .remove(&quarantine_ref(&dead.delete_op_id))
                        .as_ref()
                        != Some(id)
                    {
                        return Err(blocked());
                    }
                    quarantine_refs += 1;
                }
                let old = catalog::read_state(&store.git, id)?;
                let point = old.live.get(pid).ok_or_else(blocked)?;
                if point.op_id != dead.op_id
                    || point.content_id != dead.content_id
                    || point.files_tree != dead.files_tree
                    || point.meta_tree != dead.meta_tree
                    || point.content_id != content_id(&point.files_tree, &point.meta_tree)
                {
                    return Err(blocked());
                }
                let check = store.verify_point_full(point)?;
                if check.status != VerificationStatus::Verified || !check.missing_paths.is_empty() {
                    return Err(blocked());
                }
            }
            // Refuse pending operations, unknown namespaces and extra quarantines.
            if !remaining.is_empty() || !receipts.is_empty() {
                return Err(blocked());
            }
            let (inventory, _) = store.cas_inventory()?;
            if refs != store.git.retention_refs()? {
                return Err(blocked());
            }
            Ok(CasRetentionAudit {
                store_id: store.identity.store_id.clone(),
                catalog_oid: oid,
                generation_refs: state.generation,
                quarantine_refs,
                retained_dead_only_objects: inventory.dead_only_object_count,
                retained_dead_only_bytes: inventory.dead_only_reclaimable_bytes,
            })
        })
    }

    fn check_completed_operations(
        &self,
        state: &CatalogState,
    ) -> Result<BTreeMap<String, ReceiptRecord>> {
        let mut receipts = BTreeMap::new();
        let ops = self.root.join("ops");
        let mut points: BTreeMap<_, _> = state
            .live
            .iter()
            .map(|(pid, p)| (&p.op_id, pid))
            .chain(state.dead.iter().map(|(pid, p)| (&p.op_id, pid)))
            .collect();
        if points.len() != state.live.len() + state.dead.len() {
            return Err(blocked());
        }
        match fs::symlink_metadata(&ops) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && points.is_empty() => {
                return Ok(receipts)
            }
            Err(e) => return Err(HistoryError::io(Stage::Verify, &ops, e)),
            Ok(meta) if meta.is_dir() && !fsutil::is_link(&ops)? => {}
            _ => return Err(blocked()),
        }
        let io = |e| HistoryError::io(Stage::Verify, &ops, e);
        for entry in fs::read_dir(&ops).map_err(io)? {
            let dir = entry.map_err(io)?.path();
            let done = dir.join("done.json");
            let receipt = dir.join("receipt.json");
            if fsutil::is_link(&dir)?
                || !dir.is_dir()
                || fsutil::is_link(&done)?
                || fsutil::is_link(&receipt)?
                || !done.is_file()
                || !receipt.is_file()
            {
                return Err(blocked());
            }
            let done: DoneRecord = read_json(&done)?;
            let receipt: ReceiptRecord = read_json(&receipt)?;
            if dir.file_name().and_then(|s| s.to_str()) != Some(&done.op_id)
                || done.status != "published"
                || receipt.op_id != done.op_id
                || done.point_id.as_ref() != Some(&receipt.point_id)
                || done.candidate.as_ref() != Some(&receipt.candidate)
                || points.remove(&receipt.op_id) != Some(&receipt.point_id)
                || receipts
                    .insert(receipt.candidate.clone(), receipt)
                    .is_some()
            {
                return Err(blocked());
            }
        }
        if !points.is_empty() {
            return Err(blocked());
        }
        Ok(receipts)
    }
}
