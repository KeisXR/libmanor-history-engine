//! Stage 1 comparison harness for storage candidates B, B+, and C (§10.2 / §10.3).
//!
//! All operations run strictly on isolated temporary directories with synthetic data.
//! No external network servers, user projects, LibManor integration, or automatic physical GC are used.

#[cfg(test)]
#[path = "cleanup_comparison.rs"]
mod cleanup_comparison;

use crate::cas;
use crate::catalog::FileMeta;
use crate::error::{ErrorCode, HistoryError, Result, Stage};
use crate::fsutil;
use crate::git::Git;
use crate::ids;
use crate::walk::{validate_export_paths, walk_input};
use crate::{CaptureReason, OpenOptions, Store};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

type VerifiedTreeSet = (bool, BTreeMap<String, FileMeta>, BTreeMap<String, String>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendPoint {
    pub point_id: String,
    pub protected: bool,
    pub available: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StorageBreakdown {
    pub git_bytes: u64,
    pub cas_bytes: u64,
    pub index_bytes: u64,
    pub ops_bytes: u64,
    pub snapshot_repo_bytes: u64,
    pub transfer_stage_bytes: u64,
}

impl StorageBreakdown {
    pub fn total_bytes(&self) -> u64 {
        self.git_bytes
            + self.cas_bytes
            + self.index_bytes
            + self.ops_bytes
            + self.snapshot_repo_bytes
            + self.transfer_stage_bytes
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferReport {
    pub transferred_points: Vec<String>,
    pub transferred_wire_bytes: u64,
    pub receiver_git_objects: usize,
    pub receiver_cas_objects: usize,
    pub receiver_total_bytes: u64,
    pub leaked_local_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct TransferPointManifest {
    pub format: u32,
    pub point_id: String,
    pub content_id: String,
    pub files_tree: String,
    pub meta_tree: String,
    pub reason: String,
    pub captured_at: String,
    pub created_generation: u64,
}

/// Uniform interface for Stage 1 comparison of candidates B, B+, and C on identical inputs.
pub trait HistoryBackend {
    fn name(&self) -> &'static str;
    fn capture(&mut self, input: &Path, reason: CaptureReason) -> Result<BackendPoint>;
    fn list_points(&self) -> Result<Vec<BackendPoint>>;
    fn verify_point(&self, point_id: &str) -> Result<bool>;
    fn export_to_empty(&mut self, point_id: &str, dest: &Path) -> Result<()>;
    fn protect(&mut self, point_id: &str, protected: bool) -> Result<()>;
    fn logical_delete(&mut self, point_id: &str) -> Result<()>;
    fn selective_transfer(&self, point_ids: &[&str], target_dir: &Path) -> Result<TransferReport>;
    fn restore_from_transfer(&self, target_dir: &Path, point_id: &str, dest: &Path) -> Result<()>;
    fn storage_usage(&self) -> Result<StorageBreakdown>;
}

// ---------------------------------------------------------------------------
// Candidate B+: Wraps `crate::Store` (bare Git + external SHA-256 CAS)
// ---------------------------------------------------------------------------

pub struct BackendBPlus {
    store: Store,
    options: OpenOptions,
}

impl BackendBPlus {
    pub fn create(
        root: impl AsRef<Path>,
        project_id: &str,
        display_name: &str,
        options: OpenOptions,
    ) -> Result<Self> {
        let store = Store::create(root, project_id, display_name, options.clone())?;
        Ok(Self { store, options })
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn store_mut(&mut self) -> &mut Store {
        &mut self.store
    }
}

impl HistoryBackend for BackendBPlus {
    fn name(&self) -> &'static str {
        match self.options.cas_storage {
            crate::CasStorageMode::Raw => "B+",
            crate::CasStorageMode::ChunkedCompressed => "B+ (CDC+LZ4)",
        }
    }

    fn capture(&mut self, input: &Path, reason: CaptureReason) -> Result<BackendPoint> {
        let out = self.store.capture(input, reason)?;
        Ok(BackendPoint {
            point_id: out.point_id,
            protected: false,
            available: true,
        })
    }

    fn list_points(&self) -> Result<Vec<BackendPoint>> {
        Ok(self
            .store
            .list()?
            .into_iter()
            .map(|p| BackendPoint {
                point_id: p.point_id,
                protected: p.protected,
                available: p.available,
            })
            .collect())
    }

    fn verify_point(&self, point_id: &str) -> Result<bool> {
        self.store.verify(point_id)
    }

    fn export_to_empty(&mut self, point_id: &str, dest: &Path) -> Result<()> {
        let plan = self.store.plan_export(point_id, dest)?;
        if !plan.missing.is_empty() {
            return Err(HistoryError::new(
                ErrorCode::MissingObject,
                Stage::Export,
                format!("欠損オブジェクトがあります: {:?}", plan.missing),
                false,
                &["健全な時点を選ぶ"],
            ));
        }
        self.store.export(&plan)
    }

    fn protect(&mut self, point_id: &str, protected: bool) -> Result<()> {
        self.store.protect(point_id, protected)
    }

    fn logical_delete(&mut self, point_id: &str) -> Result<()> {
        self.store.logical_delete(point_id)
    }

    fn selective_transfer(&self, point_ids: &[&str], target_dir: &Path) -> Result<TransferReport> {
        self.store.selective_transfer_local(point_ids, target_dir)
    }

    fn restore_from_transfer(&self, target_dir: &Path, point_id: &str, dest: &Path) -> Result<()> {
        Store::restore_from_transfer_local(target_dir, point_id, dest, self.options.clone())
    }

    fn storage_usage(&self) -> Result<StorageBreakdown> {
        let root = self.store.root();
        Ok(StorageBreakdown {
            git_bytes: dir_size_bytes(&root.join("repo.git")),
            cas_bytes: dir_size_bytes(&root.join("cas")),
            index_bytes: dir_size_bytes(&root.join("index")),
            ops_bytes: dir_size_bytes(&root.join("ops")),
            snapshot_repo_bytes: 0,
            transfer_stage_bytes: 0,
        })
    }
}

// ---------------------------------------------------------------------------
// Candidate B: Pure Bare Git with Parentless Independent Snapshot Commits
// (No external CAS; all files including large binaries stored as raw Git blobs)
// ---------------------------------------------------------------------------

const B_CATALOG_REF: &str = "refs/libmanor-b/catalog";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BCatalogState {
    format: u32,
    generation: u64,
    live: BTreeMap<String, BPointMeta>,
    dead: BTreeMap<String, BPointMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BPointMeta {
    commit_oid: String,
    files_tree: String,
    meta_tree: String,
    content_id: String,
    protected: bool,
    reason: String,
    captured_at: String,
    created_generation: u64,
}

pub struct BackendB {
    root: PathBuf,
    git: Git,
    options: OpenOptions,
    known_oids: HashSet<String>,
    known_inputs: Vec<PathBuf>,
}

impl BackendB {
    pub fn create(root: impl AsRef<Path>, options: OpenOptions) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        if root.exists() && !fsutil::dir_is_empty(&root)? {
            return Err(HistoryError::new(
                ErrorCode::AlreadyExists,
                Stage::Open,
                "既存フォルダは初期化しません",
                false,
                &["空フォルダを指定する"],
            ));
        }
        fsutil::ensure_dir(&root)?;
        let git_exe = Git::discover(options.git_executable.as_deref())?;
        let git = Git::open(git_exe, root.join("repo.git"), root.join("git-home"));
        fsutil::ensure_dir(&root.join("git-home"))?;
        git.init_bare()?;
        let empty = BCatalogState {
            format: 1,
            generation: 0,
            live: BTreeMap::new(),
            dead: BTreeMap::new(),
        };
        let state_oid = git.hash_blob(&serde_json::to_vec(&empty).unwrap())?;
        let root_tree = git.mktree(&[("100644".into(), state_oid, "STATE".into())])?;
        let commit = git.commit_tree(&root_tree, "candidate-b catalog")?;
        git.update_ref(B_CATALOG_REF, &commit, Some(""))?;
        Ok(Self {
            root,
            git,
            options,
            known_oids: HashSet::new(),
            known_inputs: Vec::new(),
        })
    }

    fn read_state(&self) -> Result<(String, BCatalogState)> {
        let oid = self.git.get_ref(B_CATALOG_REF)?.ok_or_else(|| {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Open,
                "方式 B カタログ参照がありません",
                false,
                &["保存領域を確認する"],
            )
        })?;
        let bytes = self.git.cat_blob(&format!("{oid}:STATE"))?;
        let state: BCatalogState = serde_json::from_slice(&bytes).map_err(|err| {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Open,
                format!("方式 B カタログを読めません: {err}"),
                false,
                &["保存領域を確認する"],
            )
        })?;
        Ok((oid, state))
    }

    fn write_state(&self, old_oid: &str, state: &BCatalogState) -> Result<String> {
        let state_oid = self.git.hash_blob(&serde_json::to_vec(state).unwrap())?;
        let root_tree = self
            .git
            .mktree(&[("100644".into(), state_oid, "STATE".into())])?;
        let commit = self.git.commit_tree(&root_tree, "candidate-b catalog")?;
        self.git.update_ref(B_CATALOG_REF, &commit, Some(old_oid))?;
        Ok(commit)
    }

    fn verify_point_internal(&self, files_tree: &str, meta_tree: &str) -> Result<VerifiedTreeSet> {
        verify_git_only_trees(&self.git, files_tree, meta_tree)
    }
    fn capture_with_point_id(
        &mut self,
        input: &Path,
        reason: CaptureReason,
        explicit_point_id: Option<&str>,
    ) -> Result<BackendPoint> {
        if fsutil::paths_overlap(&self.root, input)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Capture,
                "作業フォルダと保存領域が重なっています",
                false,
                &["別の保存先を指定する"],
            ));
        }
        let norm_input = fsutil::normalize(input)?;
        if !self.known_inputs.contains(&norm_input) {
            self.known_inputs.push(norm_input);
        }

        let first = walk_input(input)?;
        let mut file_nodes: BTreeMap<String, BNode> = BTreeMap::new();
        let mut meta_nodes: BTreeMap<String, BNode> = BTreeMap::new();
        let mut pending_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut captured_hashes: BTreeMap<String, (String, u64)> = BTreeMap::new();

        for entry in &first.entries {
            if entry.is_dir {
                let meta_bytes = serde_json::to_vec(&FileMeta {
                    kind: "dir".into(),
                    size: 0,
                    sha256: ids::sha256_hex(b""),
                    chunks: None,
                })
                .unwrap();
                let meta_oid = ids::git_blob_oid(&meta_bytes);
                if !self.known_oids.contains(&meta_oid) {
                    pending_blobs.entry(meta_oid.clone()).or_insert(meta_bytes);
                }
                b_insert_file(&mut meta_nodes, &entry.rel, meta_oid);
                continue;
            }
            let bytes = fs::read(&entry.abs)
                .map_err(|e| HistoryError::io(Stage::Capture, &entry.abs, e))?;
            let sha = ids::sha256_hex(&bytes);
            let size = bytes.len() as u64;
            captured_hashes.insert(entry.rel.clone(), (sha.clone(), size));
            let file_oid = ids::git_blob_oid(&bytes);
            if !self.known_oids.contains(&file_oid) {
                pending_blobs.entry(file_oid.clone()).or_insert(bytes);
            }
            b_insert_file(&mut file_nodes, &entry.rel, file_oid);

            // Candidate B stores ALL files directly in Git (kind = "blob", no external CAS).
            let meta_bytes = serde_json::to_vec(&FileMeta {
                kind: "blob".into(),
                size,
                sha256: sha,
                chunks: None,
            })
            .unwrap();
            let meta_oid = ids::git_blob_oid(&meta_bytes);
            if !self.known_oids.contains(&meta_oid) {
                pending_blobs.entry(meta_oid.clone()).or_insert(meta_bytes);
            }
            b_insert_file(&mut meta_nodes, &entry.rel, meta_oid);
        }

        // Re-read verification matching B+ capture contract.
        let second = walk_input(input)?;
        if second.excluded != first.excluded || second.entries.len() != first.entries.len() {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Capture,
                "取得中に入力が変化しました",
                true,
                &["再試行"],
            ));
        }
        for (e1, e2) in first.entries.iter().zip(second.entries.iter()) {
            if e1.rel != e2.rel || e1.is_dir != e2.is_dir || e1.size != e2.size {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Capture,
                    "取得中に入力が変化しました",
                    true,
                    &["再試行"],
                ));
            }
            if !e2.is_dir {
                let (re_sha, re_size) = ids::sha256_file(&e2.abs)?;
                if captured_hashes.get(&e2.rel) != Some(&(re_sha, re_size)) {
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Capture,
                        "取得中に入力が変化しました",
                        true,
                        &["再試行"],
                    ));
                }
            }
        }

        if !pending_blobs.is_empty() {
            let payloads: Vec<&[u8]> = pending_blobs.values().map(Vec::as_slice).collect();
            let written = self.git.batch_hash_blobs(&payloads)?;
            for oid in written {
                self.known_oids.insert(oid);
            }
        }
        let mut pending_trees: Vec<(String, crate::git::TreeSpec)> = Vec::new();
        let mut seen = HashSet::new();
        let files_tree = b_plan_tree(&file_nodes, &self.known_oids, &mut seen, &mut pending_trees);
        let meta_tree = b_plan_tree(&meta_nodes, &self.known_oids, &mut seen, &mut pending_trees);
        if !pending_trees.is_empty() {
            let specs: Vec<crate::git::TreeSpec> =
                pending_trees.iter().map(|(_, s)| s.clone()).collect();
            let written = self.git.batch_mktree(&specs)?;
            for oid in written {
                self.known_oids.insert(oid);
            }
        }

        let (old_oid, mut state) = self.read_state()?;
        let point_id = match explicit_point_id {
            Some(id) => id.to_string(),
            None => ids::random_id()?,
        };
        state.generation += 1;
        let created_generation = state.generation;
        let content_id = crate::catalog::content_id(&files_tree, &meta_tree);
        let captured_at = ids::utc_now_rfc3339();
        let reason_str = reason.as_str().to_string();

        let manifest = TransferPointManifest {
            format: 1,
            point_id: point_id.clone(),
            content_id: content_id.clone(),
            files_tree: files_tree.clone(),
            meta_tree: meta_tree.clone(),
            reason: reason_str.clone(),
            captured_at: captured_at.clone(),
            created_generation,
        };
        let manifest_oid = self
            .git
            .hash_blob(&serde_json::to_vec(&manifest).unwrap())?;
        let pt_tree = self.git.mktree(&[
            ("100644".into(), manifest_oid, "manifest".into()),
            ("040000".into(), files_tree.clone(), "files".into()),
            ("040000".into(), meta_tree.clone(), "meta".into()),
        ])?;
        // Parentless independent commit per point.
        let commit_oid = self.git.commit_tree(&pt_tree, "candidate-b point")?;
        let ref_name = format!("refs/libmanor-b/points/{point_id}");
        let cur = self.git.get_ref(&ref_name)?;
        self.git
            .update_ref(&ref_name, &commit_oid, cur.as_deref().or(Some("")))?;

        state.live.insert(
            point_id.clone(),
            BPointMeta {
                commit_oid,
                files_tree,
                meta_tree,
                content_id,
                protected: false,
                reason: reason_str,
                captured_at,
                created_generation,
            },
        );
        self.write_state(&old_oid, &state)?;
        Ok(BackendPoint {
            point_id,
            protected: false,
            available: true,
        })
    }

    fn open_existing(root: impl AsRef<Path>, options: OpenOptions) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let git_exe = Git::discover(options.git_executable.as_deref())?;
        let git = Git::open(git_exe, root.join("repo.git"), root.join("git-home"));
        Ok(Self {
            root,
            git,
            options,
            known_oids: HashSet::new(),
            known_inputs: Vec::new(),
        })
    }
}

impl HistoryBackend for BackendB {
    fn name(&self) -> &'static str {
        "B"
    }

    fn capture(&mut self, input: &Path, reason: CaptureReason) -> Result<BackendPoint> {
        self.capture_with_point_id(input, reason, None)
    }

    fn list_points(&self) -> Result<Vec<BackendPoint>> {
        let (_, state) = self.read_state()?;
        let mut items: Vec<(u64, BackendPoint)> = Vec::new();
        for (pid, pt) in state.live {
            let ok = self
                .verify_point_internal(&pt.files_tree, &pt.meta_tree)
                .map(|(v, _, _)| v)
                .unwrap_or(false);
            items.push((
                pt.created_generation,
                BackendPoint {
                    point_id: pid,
                    protected: pt.protected,
                    available: ok,
                },
            ));
        }
        items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.point_id.cmp(&b.1.point_id)));
        Ok(items.into_iter().map(|(_, p)| p).collect())
    }

    fn verify_point(&self, point_id: &str) -> Result<bool> {
        let (_, state) = self.read_state()?;
        let pt = state.live.get(point_id).ok_or_else(|| {
            HistoryError::new(
                ErrorCode::NotFound,
                Stage::Verify,
                "時点がありません",
                false,
                &[],
            )
            .with_target(point_id)
        })?;
        Ok(self
            .verify_point_internal(&pt.files_tree, &pt.meta_tree)
            .map(|(v, _, _)| v)
            .unwrap_or(false))
    }

    fn export_to_empty(&mut self, point_id: &str, dest: &Path) -> Result<()> {
        if fsutil::paths_overlap(&self.root, dest)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                "復元先が保存領域と重なっています",
                false,
                &[],
            ));
        }
        for input in &self.known_inputs {
            if fsutil::paths_overlap(input, dest)? {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Export,
                    "復元先が入力作業領域と重なっています",
                    false,
                    &[],
                ));
            }
        }
        let (_, state) = self.read_state()?;
        let pt = state.live.get(point_id).ok_or_else(|| {
            HistoryError::new(
                ErrorCode::NotFound,
                Stage::Export,
                "時点がありません",
                false,
                &[],
            )
        })?;
        restore_from_git_trees(&self.git, None, &pt.files_tree, &pt.meta_tree, dest)
    }

    fn protect(&mut self, point_id: &str, protected: bool) -> Result<()> {
        let (old_oid, mut state) = self.read_state()?;
        let pt = state.live.get_mut(point_id).ok_or_else(|| {
            HistoryError::new(
                ErrorCode::NotFound,
                Stage::Protect,
                "時点がありません",
                false,
                &[],
            )
        })?;
        pt.protected = protected;
        state.generation += 1;
        self.write_state(&old_oid, &state)?;
        Ok(())
    }

    fn logical_delete(&mut self, point_id: &str) -> Result<()> {
        let (old_oid, mut state) = self.read_state()?;
        let protected = state
            .live
            .get(point_id)
            .ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::NotFound,
                    Stage::Delete,
                    "時点がありません",
                    false,
                    &[],
                )
            })?
            .protected;
        if protected {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Delete,
                "保護中の時点は削除できません",
                false,
                &["保護を解除する"],
            ));
        }
        let pt = state.live.remove(point_id).unwrap();
        self.git.hold_ref(
            &format!("refs/libmanor-b/quarantine/{point_id}"),
            &pt.commit_oid,
        )?;
        let _ = self.git.delete_ref(
            &format!("refs/libmanor-b/points/{point_id}"),
            &pt.commit_oid,
        );
        state.dead.insert(point_id.to_string(), pt);
        state.generation += 1;
        self.write_state(&old_oid, &state)?;
        Ok(())
    }

    fn selective_transfer(&self, point_ids: &[&str], target_dir: &Path) -> Result<TransferReport> {
        let (_, state) = self.read_state()?;
        let target_repo = target_dir.join("repo.git");
        let target_home = target_dir.join("git-home");
        let git_exe = Git::discover(self.options.git_executable.as_deref())?;
        let target_git = Git::open(git_exe, target_repo.clone(), target_home.clone());
        if !target_repo.join("HEAD").exists() {
            fsutil::ensure_dir(&target_home)?;
            target_git.init_bare()?;
        }

        let mut transfers: Vec<(String, String)> = Vec::with_capacity(point_ids.len());
        let mut transferred = Vec::with_capacity(point_ids.len());
        for &pid in point_ids {
            let pt = state.live.get(pid).ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::NotFound,
                    Stage::Export,
                    format!("選択転送対象の時点がありません: {pid}"),
                    false,
                    &[],
                )
            })?;
            let (ok, _, _) = self.verify_point_internal(&pt.files_tree, &pt.meta_tree)?;
            if !ok {
                return Err(HistoryError::new(
                    ErrorCode::MissingObject,
                    Stage::Verify,
                    format!("選択転送対象の時点が破損しています: {pid}"),
                    false,
                    &[],
                ));
            }
            transfers.push((
                format!("refs/libmanor/transfer/{pid}"),
                pt.commit_oid.clone(),
            ));
            transferred.push(pid.to_string());
        }
        let pack_bytes = self.git.transfer_commits_local(&target_git, &transfers)?;
        inspect_transfer_target(&target_git, target_dir, transferred, pack_bytes)
    }

    fn restore_from_transfer(&self, target_dir: &Path, point_id: &str, dest: &Path) -> Result<()> {
        Store::restore_from_transfer_local(target_dir, point_id, dest, self.options.clone())
    }

    fn storage_usage(&self) -> Result<StorageBreakdown> {
        Ok(StorageBreakdown {
            git_bytes: dir_size_bytes(&self.root.join("repo.git")),
            cas_bytes: 0,
            index_bytes: 0,
            ops_bytes: 0,
            snapshot_repo_bytes: 0,
            transfer_stage_bytes: 0,
        })
    }
}

// ---------------------------------------------------------------------------
// Candidate C: Real `restic` CLI Adapter (NO fixed-length math substitution!)
// ---------------------------------------------------------------------------

pub struct BackendC {
    root: PathBuf,
    restic_exe: PathBuf,
    repo_dir: PathBuf,
    cache_dir: PathBuf,
    transfer_stage_dir: PathBuf,
    options: OpenOptions,
    state: CMetadataState,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct CMetadataState {
    points: BTreeMap<String, CPointRecord>,
    dead: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CPointRecord {
    snapshot_id: String,
    protected: bool,
    input_root: PathBuf,
    snapshot_subpath: String,
}

impl BackendC {
    pub fn discover_restic(explicit: Option<&Path>) -> Result<PathBuf> {
        if let Some(p) = explicit {
            if p.exists() {
                return Ok(p.to_path_buf());
            }
            return Err(HistoryError::new(
                ErrorCode::NotFound,
                Stage::Open,
                format!(
                    "指定された restic 実行ファイルが見つからないため方式 C の実測は未実行です: {}",
                    p.display()
                ),
                false,
                &["restic のパスを確認する"],
            ));
        }
        if let Ok(env_p) = std::env::var("LIBMANOR_RESTIC") {
            let p = PathBuf::from(env_p);
            if p.exists() {
                return Ok(p);
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                let cand = dir.join(if cfg!(windows) {
                    "restic.exe"
                } else {
                    "restic"
                });
                if cand.exists() {
                    return Ok(cand);
                }
            }
        }
        Err(HistoryError::new(
            ErrorCode::NotFound,
            Stage::Open,
            "restic 実行ファイルが見つからないため方式 C の実測は未実行です（要件 §10.2 に従い固定長試算で代用しません）",
            false,
            &["restic を導入して方式 C の比較を実行する"],
        ))
    }

    pub fn create(
        root: impl AsRef<Path>,
        restic_executable: Option<&Path>,
        options: OpenOptions,
    ) -> Result<Self> {
        let restic_exe = Self::discover_restic(restic_executable)?;
        let root = root.as_ref().to_path_buf();
        let repo_dir = root.join("restic-repo");
        let cache_dir = root.join("restic-cache");
        let transfer_stage_dir = root.join("git-transfer-stage");
        fsutil::ensure_dir(&repo_dir)?;
        fsutil::ensure_dir(&cache_dir)?;
        let backend = Self {
            root,
            restic_exe,
            repo_dir,
            cache_dir,
            transfer_stage_dir,
            options,
            state: CMetadataState::default(),
        };
        backend.run_restic(&["init"])?;
        backend.save_meta()?;
        Ok(backend)
    }

    fn strip_win_verbatim(path: &Path) -> PathBuf {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{rest}"))
        } else if let Some(rest) = s.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            path.to_path_buf()
        }
    }

    fn restic_snapshot_subpath(clean_abs_path: &Path) -> String {
        let s = clean_abs_path.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            // restic 0.20 on Windows represents `C:\foo\bar` inside snapshots as `/C/foo/bar`
            // and requires forward slashes without colon in `restore <id>:<subpath>`.
            let bytes = s.as_bytes();
            if bytes.len() >= 2 && bytes[1] == b':' {
                let drive = bytes[0] as char;
                let rest = s[2..].trim_start_matches('/');
                if rest.is_empty() {
                    return format!("/{drive}");
                }
                return format!("/{drive}/{rest}");
            }
        }
        s
    }

    fn run_restic(&self, args: &[&str]) -> Result<Vec<u8>> {
        let repo_clean = Self::strip_win_verbatim(&self.repo_dir);
        let cache_clean = Self::strip_win_verbatim(&self.cache_dir);
        let out = Command::new(&self.restic_exe)
            .args(args)
            .env("RESTIC_REPOSITORY", &repo_clean)
            .env("RESTIC_CACHE_DIR", &cache_clean)
            .env("RESTIC_PASSWORD", "libmanor-synthetic-test-only")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|e| HistoryError::io(Stage::Open, &self.restic_exe, e))?;
        if !out.status.success() {
            return Err(HistoryError::new(
                ErrorCode::Io,
                Stage::Capture,
                format!(
                    "restic 実行に失敗しました: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                true,
                &["restic の状態を確認する"],
            ));
        }
        Ok(out.stdout)
    }

    fn restore_snapshot_to(&self, rec: &CPointRecord, dest: &Path) -> Result<()> {
        fsutil::ensure_dir(dest)?;
        let clean_dest = Self::strip_win_verbatim(&fsutil::normalize(dest)?);
        let target_arg = format!("--target={}", clean_dest.to_string_lossy());
        let spec = format!("{}:{}", rec.snapshot_id, rec.snapshot_subpath);
        self.run_restic(&["restore", &spec, &target_arg])?;
        Ok(())
    }

    fn save_meta(&self) -> Result<()> {
        fsutil::write_atomic(
            &self.root.join("c-meta.json"),
            &serde_json::to_vec_pretty(&self.state).unwrap(),
        )
    }
}

impl HistoryBackend for BackendC {
    fn name(&self) -> &'static str {
        "C (restic)"
    }

    fn capture(&mut self, input: &Path, _reason: CaptureReason) -> Result<BackendPoint> {
        let norm_input = fsutil::normalize(input)?;
        let clean_input = Self::strip_win_verbatim(&norm_input);
        let input_str = clean_input.to_string_lossy().into_owned();
        let snapshot_subpath = Self::restic_snapshot_subpath(&clean_input);
        let out = self.run_restic(&[
            "backup",
            "--json",
            "--exclude=.git",
            "--exclude=**/.git",
            &input_str,
        ])?;
        let mut snap_id = None;
        for line in String::from_utf8_lossy(&out).lines() {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(line) {
                if val["message_type"].as_str() == Some("summary") {
                    snap_id = val["snapshot_id"].as_str().map(ToString::to_string);
                }
            }
        }
        let snapshot_id = snap_id.ok_or_else(|| {
            HistoryError::new(
                ErrorCode::Io,
                Stage::Capture,
                "restic backup の snapshot_id を取得できません",
                true,
                &[],
            )
        })?;
        let point_id = ids::random_id()?;
        self.state.points.insert(
            point_id.clone(),
            CPointRecord {
                snapshot_id,
                protected: false,
                input_root: norm_input,
                snapshot_subpath,
            },
        );
        self.save_meta()?;
        Ok(BackendPoint {
            point_id,
            protected: false,
            available: true,
        })
    }

    fn list_points(&self) -> Result<Vec<BackendPoint>> {
        Ok(self
            .state
            .points
            .iter()
            .map(|(pid, rec)| BackendPoint {
                point_id: pid.clone(),
                protected: rec.protected,
                available: true,
            })
            .collect())
    }

    fn verify_point(&self, point_id: &str) -> Result<bool> {
        if !self.state.points.contains_key(point_id) {
            return Ok(false);
        }
        self.run_restic(&["check", "--read-data"])?;
        Ok(true)
    }

    fn export_to_empty(&mut self, point_id: &str, dest: &Path) -> Result<()> {
        let rec = self
            .state
            .points
            .get(point_id)
            .ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::NotFound,
                    Stage::Export,
                    "時点がありません",
                    false,
                    &[],
                )
            })?
            .clone();
        if fsutil::paths_overlap(dest, &self.root)? || fsutil::paths_overlap(dest, &rec.input_root)?
        {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                "保存領域または元入力フォルダと重なる復元先は指定できません",
                false,
                &["別の空フォルダを指定する"],
            ));
        }
        if dest.exists() {
            if !dest.is_dir() {
                return Err(HistoryError::new(
                    ErrorCode::DestinationNotEmpty,
                    Stage::Export,
                    "復元先はディレクトリである必要があります",
                    false,
                    &[],
                ));
            }
            if fs::read_dir(dest)
                .map_err(|e| HistoryError::io(Stage::Export, dest, e))?
                .next()
                .is_some()
            {
                return Err(HistoryError::new(
                    ErrorCode::DestinationNotEmpty,
                    Stage::Export,
                    "復元先フォルダが空ではありません",
                    false,
                    &["空フォルダを指定する"],
                ));
            }
        }
        self.restore_snapshot_to(&rec, dest)
    }

    fn protect(&mut self, point_id: &str, protected: bool) -> Result<()> {
        let rec = self.state.points.get_mut(point_id).ok_or_else(|| {
            HistoryError::new(
                ErrorCode::NotFound,
                Stage::Protect,
                "時点がありません",
                false,
                &[],
            )
        })?;
        rec.protected = protected;
        self.save_meta()
    }

    fn logical_delete(&mut self, point_id: &str) -> Result<()> {
        let protected = self
            .state
            .points
            .get(point_id)
            .ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::NotFound,
                    Stage::Delete,
                    "時点がありません",
                    false,
                    &[],
                )
            })?
            .protected;
        if protected {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Delete,
                "保護中の時点は削除できません",
                false,
                &[],
            ));
        }
        self.state.points.remove(point_id);
        self.state.dead.insert(point_id.to_string());
        self.save_meta()
    }

    fn selective_transfer(&self, point_ids: &[&str], target_dir: &Path) -> Result<TransferReport> {
        // Candidate C requires converting selected snapshots into a Git transfer staging repo
        // (measuring dual-storage overhead honestly per §10.2 / §10.3!).
        let mut stage_store = if self.transfer_stage_dir.join("repo.git").exists() {
            BackendB::open_existing(&self.transfer_stage_dir, self.options.clone())?
        } else {
            BackendB::create(&self.transfer_stage_dir, self.options.clone())?
        };
        let already_staged: HashSet<String> = stage_store
            .list_points()?
            .into_iter()
            .map(|p| p.point_id)
            .collect();
        let tmp_extract = self
            .root
            .join(format!("tmp-transfer-extract-{}", ids::random_id()?));
        let stage_res = (|| -> Result<()> {
            for &pid in point_ids {
                if already_staged.contains(pid) {
                    continue;
                }
                let rec = self.state.points.get(pid).ok_or_else(|| {
                    HistoryError::new(
                        ErrorCode::NotFound,
                        Stage::Export,
                        "時点がありません",
                        false,
                        &[],
                    )
                })?;
                let sub = tmp_extract.join(pid);
                self.restore_snapshot_to(rec, &sub)?;
                let _ =
                    stage_store.capture_with_point_id(&sub, CaptureReason::Manual, Some(pid))?;
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(&tmp_extract);
        stage_res?;
        stage_store.selective_transfer(point_ids, target_dir)
    }

    fn restore_from_transfer(&self, target_dir: &Path, point_id: &str, dest: &Path) -> Result<()> {
        Store::restore_from_transfer_local(target_dir, point_id, dest, self.options.clone())
    }

    fn storage_usage(&self) -> Result<StorageBreakdown> {
        Ok(StorageBreakdown {
            git_bytes: 0,
            cas_bytes: 0,
            index_bytes: 0,
            ops_bytes: dir_size_bytes(&self.cache_dir),
            snapshot_repo_bytes: dir_size_bytes(&self.repo_dir),
            transfer_stage_bytes: dir_size_bytes(&self.transfer_stage_dir),
        })
    }
}

// ---------------------------------------------------------------------------
// Shared Comparison Sequence & Metrics (§10.2 / §10.3 Stage 1 small-scale run)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct ComparisonMetrics {
    pub backend_name: String,
    pub capture_a_ms: u128,
    pub capture_noop_ms: u128,
    pub capture_small_edit_ms: u128,
    pub capture_b_ms: u128,
    pub capture_c_ms: u128,
    pub verify_c_ms: u128,
    pub storage_after_c: StorageBreakdown,
    pub storage_after_transfer: StorageBreakdown,
    pub transfer_ac: TransferReport,
    pub transfer_c_only: TransferReport,
    pub transfer_abc_expanded: TransferReport,
    pub export_a_ms: u128,
    pub export_c_ms: u128,
}

/// Run the identical Stage 1 comparison sequence (verifying T05, T07, T08, T12, T19)
/// on any `HistoryBackend` implementation using small synthetic Unity-like files.
pub fn run_stage1_comparison<B: HistoryBackend>(
    backend: &mut B,
    work_root: &Path,
) -> Result<ComparisonMetrics> {
    let input = work_root.join("input");
    fsutil::ensure_dir(&input.join("Assets/Avatar/Materials"))?;
    fsutil::ensure_dir(&input.join("Assets/Avatar/Textures"))?;
    fsutil::ensure_dir(&input.join("Assets/Avatar/EmptyFolder"))?;
    fsutil::ensure_dir(&input.join("Assets/Tool/.git"))?;
    fsutil::ensure_dir(&input.join("ProjectSettings"))?;
    fsutil::ensure_dir(&input.join("Packages"))?;

    // T12 artifacts: .gitignore, .gitattributes, CRLF, BOM, Japanese voiced marks, LFS-like text, nested .git.
    fs::write(input.join(".gitignore"), b"Assets/Avatar/Textures/*.bin\n")
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(input.join(".gitattributes"), b"* text=auto\n")
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(
        input.join("Assets/Tool/.git/config"),
        b"[core]\n\tbare = false\n",
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(input.join("Assets/Tool/tool.cs"), b"class Tool {}\r\n")
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    let mut bom = vec![0xEF, 0xBB, 0xBF];
    bom.extend_from_slice(b"m_Color: red\r\n");
    fs::write(input.join("Assets/Avatar/Materials/hair.mat"), &bom)
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(
        input.join("Assets/Avatar/Materials/hair.mat.meta"),
        b"fileFormatVersion: 2\nguid: 1111\n",
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(
        input.join("Assets/Avatar/Materials/がぎぐ.mat"),
        "濁点マテリアル\r\n".as_bytes(),
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    let fake_pointer = b"version https://git-lfs.github.com/spec/v1\noid sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\nsize 99\n";
    fs::write(input.join("Assets/Avatar/pointer-note.txt"), fake_pointer)
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(
        input.join("Packages/vpm-manifest.json"),
        b"{\"dependencies\":{}}\n",
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;

    // Shared texture (> 64 KiB threshold for B+) + PSD/FBX-like asset.
    let tex_a = synthetic_compressible_bytes(1, 96 * 1024);
    fs::write(input.join("Assets/Avatar/Textures/body.bin"), &tex_a)
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    let expected_a = snapshot_excluding_nested_git(&input)?;

    // Op 0: Capture A
    let t = Instant::now();
    let pt_a = backend.capture(&input, CaptureReason::Manual)?;
    let capture_a_ms = t.elapsed().as_millis();
    backend.protect(&pt_a.point_id, true)?;

    // Op 1: No-op capture (0 changes)
    let t = Instant::now();
    let _pt_noop = backend.capture(&input, CaptureReason::Manual)?;
    let capture_noop_ms = t.elapsed().as_millis();

    // Op 2: 1 small setting change
    let mut bom2 = vec![0xEF, 0xBB, 0xBF];
    bom2.extend_from_slice(b"m_Color: blue\r\n");
    fs::write(input.join("Assets/Avatar/Materials/hair.mat"), &bom2)
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    let t = Instant::now();
    let _pt_small = backend.capture(&input, CaptureReason::Manual)?;
    let capture_small_edit_ms = t.elapsed().as_millis();

    // Op 3: Capture B — adds (1) B-shared large asset used later by C, and (2) B-exclusive small & large assets.
    let shared_from_b = synthetic_compressible_bytes(2, 80 * 1024);
    let only_b_large = synthetic_compressible_bytes(3, 88 * 1024);
    let only_b_small = b"b-exclusive-material-only-in-B\r\n".to_vec();
    fs::write(
        input.join("Assets/Avatar/Textures/shared_from_b.bin"),
        &shared_from_b,
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(
        input.join("Assets/Avatar/Textures/only_b.bin"),
        &only_b_large,
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::write(
        input.join("Assets/Avatar/Materials/only_b.mat"),
        &only_b_small,
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    let expected_b = snapshot_excluding_nested_git(&input)?;
    let t = Instant::now();
    let pt_b = backend.capture(&input, CaptureReason::BeforeImport)?;
    let capture_b_ms = t.elapsed().as_millis();

    // Op 4: Capture C — outfit import + rename + delete B-exclusive files while keeping `shared_from_b.bin`.
    fs::remove_file(input.join("Assets/Avatar/Textures/only_b.bin"))
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::remove_file(input.join("Assets/Avatar/Materials/only_b.mat"))
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    fs::rename(
        input.join("Assets/Avatar/Materials/がぎぐ.mat"),
        input.join("Assets/Avatar/Materials/がぎぐ_renamed.mat"),
    )
    .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    let outfit_tex = synthetic_compressible_bytes(4, 72 * 1024);
    fs::write(input.join("Assets/Avatar/Textures/outfit.bin"), &outfit_tex)
        .map_err(|e| HistoryError::io(Stage::Capture, &input, e))?;
    let expected_c = snapshot_excluding_nested_git(&input)?;
    let t = Instant::now();
    let pt_c = backend.capture(&input, CaptureReason::Manual)?;
    let capture_c_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let verified_c = backend.verify_point(&pt_c.point_id)?;
    let verify_c_ms = t.elapsed().as_millis();
    if !verified_c {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("{}: 時点 C の検証が false を返しました", backend.name()),
            false,
            &[],
        ));
    }

    let storage_after_c = backend.storage_usage()?;

    // Verify T08: selective transfer of {A, C} -> 0 B-exclusive objects on receiver!
    let target_ac = work_root.join("transfer-ac");
    let transfer_ac = backend.selective_transfer(&[&pt_a.point_id, &pt_c.point_id], &target_ac)?;
    assert_receiver_excludes_b(
        &target_ac,
        &only_b_small,
        &only_b_large,
        &shared_from_b,
        backend.name().starts_with("B+"),
    )?;
    let recv_a = work_root.join("recv-a");
    let recv_c = work_root.join("recv-c");
    backend.restore_from_transfer(&target_ac, &pt_a.point_id, &recv_a)?;
    backend.restore_from_transfer(&target_ac, &pt_c.point_id, &recv_c)?;
    if snapshot_all(&recv_a)? != expected_a || snapshot_all(&recv_c)? != expected_c {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("{}: T08 受信側復元内容が一致しません", backend.name()),
            false,
            &[],
        ));
    }

    // Verify T19: selective transfer of {C} alone includes `shared_from_b` and excludes all B-only objects!
    let target_c = work_root.join("transfer-c-only");
    let transfer_c_only = backend.selective_transfer(&[&pt_c.point_id], &target_c)?;
    assert_receiver_excludes_b(
        &target_c,
        &only_b_small,
        &only_b_large,
        &shared_from_b,
        backend.name().starts_with("B+"),
    )?;
    let recv_c_only = work_root.join("recv-c-only");
    backend.restore_from_transfer(&target_c, &pt_c.point_id, &recv_c_only)?;
    if snapshot_all(&recv_c_only)? != expected_c {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("{}: T19 C単独転送の復元内容が一致しません", backend.name()),
            false,
            &[],
        ));
    }

    // Verify T08/T19 expansion: expanding {A, C} target to also include {B} restores B cleanly without duplicating A/C.
    let transfer_abc_expanded = backend.selective_transfer(
        &[&pt_a.point_id, &pt_b.point_id, &pt_c.point_id],
        &target_ac,
    )?;
    let recv_b = work_root.join("recv-b");
    backend.restore_from_transfer(&target_ac, &pt_b.point_id, &recv_b)?;
    if snapshot_all(&recv_b)? != expected_b {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("{}: B追加転送後の復元内容が一致しません", backend.name()),
            false,
            &[],
        ));
    }

    let storage_after_transfer = backend.storage_usage()?;

    // Verify T07 & T05: protected A cannot be deleted; logically delete B; export A and C offline to empty dirs; input untouched!
    if backend.logical_delete(&pt_a.point_id).is_ok() {
        return Err(HistoryError::new(
            ErrorCode::Conflict,
            Stage::Delete,
            format!("{}: 保護中 A の論理削除が許可されました", backend.name()),
            false,
            &[],
        ));
    }
    backend.logical_delete(&pt_b.point_id)?;
    let out_a = work_root.join("out-a");
    let out_c = work_root.join("out-c");
    let t = Instant::now();
    backend.export_to_empty(&pt_a.point_id, &out_a)?;
    let export_a_ms = t.elapsed().as_millis();
    let t = Instant::now();
    backend.export_to_empty(&pt_c.point_id, &out_c)?;
    let export_c_ms = t.elapsed().as_millis();

    if snapshot_all(&out_a)? != expected_a || snapshot_all(&out_c)? != expected_c {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("{}: T05/T07 オフライン復元が一致しません", backend.name()),
            false,
            &[],
        ));
    }
    if snapshot_excluding_nested_git(&input)? != expected_c {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!("{}: T05 元入力フォルダが変更されました", backend.name()),
            false,
            &[],
        ));
    }

    Ok(ComparisonMetrics {
        backend_name: backend.name().to_string(),
        capture_a_ms,
        capture_noop_ms,
        capture_small_edit_ms,
        capture_b_ms,
        capture_c_ms,
        verify_c_ms,
        storage_after_c,
        storage_after_transfer,
        transfer_ac,
        transfer_c_only,
        transfer_abc_expanded,
        export_a_ms,
        export_c_ms,
    })
}

fn assert_receiver_excludes_b(
    target_dir: &Path,
    only_b_small: &[u8],
    only_b_large: &[u8],
    shared_from_b: &[u8],
    uses_cas: bool,
) -> Result<()> {
    let git_exe = Git::discover(None)?;
    let recv_git = Git::open(
        git_exe,
        target_dir.join("repo.git"),
        target_dir.join("git-home"),
    );
    let refs = recv_git.list_ref_names()?;
    for r in &refs {
        if !r.starts_with("refs/libmanor/transfer/") {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Verify,
                format!("ローカル管理参照が転送先へ漏洩しました: {r}"),
                false,
                &[],
            ));
        }
    }
    let objs = recv_git.list_reachable_objects()?;
    let b_small_oid = ids::git_blob_oid(only_b_small);
    if objs.contains(&b_small_oid) {
        return Err(HistoryError::new(
            ErrorCode::Conflict,
            Stage::Verify,
            "B 限定小ファイルが受信側 Git に混入しました",
            false,
            &[],
        ));
    }
    if uses_cas {
        let only_b_sha = ids::sha256_hex(only_b_large);
        let shared_sha = ids::sha256_hex(shared_from_b);
        let only_b_ptr_oid =
            ids::git_blob_oid(&ids::lfs_pointer(&only_b_sha, only_b_large.len() as u64));
        if objs.contains(&only_b_ptr_oid) {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Verify,
                "B 限定ポインターが受信側 Git に混入しました",
                false,
                &[],
            ));
        }
        if cas::object_path(target_dir, &only_b_sha).exists()
            || cas::chunk_path(target_dir, &only_b_sha).exists()
        {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Verify,
                "B 限定大容量実体が受信側 CAS に混入しました",
                false,
                &[],
            ));
        }
        let shared_present =
            cas::verify_object(target_dir, &shared_sha, shared_from_b.len() as u64)?
                || cas::verify_chunk(target_dir, &shared_sha, shared_from_b.len() as u64)?;
        if !shared_present {
            return Err(HistoryError::new(
                ErrorCode::MissingObject,
                Stage::Verify,
                "B で追加され C が参照する共有実体が受信側 CAS にありません",
                false,
                &[],
            ));
        }
    } else {
        let only_b_large_oid = ids::git_blob_oid(only_b_large);
        let shared_oid = ids::git_blob_oid(shared_from_b);
        if objs.contains(&only_b_large_oid) {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Verify,
                "B 限定大容量ファイルが受信側 Git に混入しました",
                false,
                &[],
            ));
        }
        if !objs.contains(&shared_oid) {
            return Err(HistoryError::new(
                ErrorCode::MissingObject,
                Stage::Verify,
                "B で追加され C が参照する共有実体が受信側 Git にありません",
                false,
                &[],
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared internal helpers for transfer inspection & restoration
// ---------------------------------------------------------------------------

pub(crate) fn inspect_transfer_target(
    target_git: &Git,
    target_dir: &Path,
    transferred_points: Vec<String>,
    transferred_wire_bytes: u64,
) -> Result<TransferReport> {
    let refs = target_git.list_ref_names()?;
    let leaked_local_refs: Vec<String> = refs
        .into_iter()
        .filter(|r| !r.starts_with("refs/libmanor/transfer/"))
        .collect();
    let receiver_git_objects = target_git.list_reachable_objects()?.len();
    let receiver_cas_objects = count_files_recursive(&target_dir.join("cas"));
    let receiver_total_bytes = dir_size_bytes(target_dir);
    Ok(TransferReport {
        transferred_points,
        transferred_wire_bytes,
        receiver_git_objects,
        receiver_cas_objects,
        receiver_total_bytes,
        leaked_local_refs,
    })
}

pub(crate) fn restore_from_git_trees(
    git: &Git,
    cas_root: Option<&Path>,
    files_tree: &str,
    meta_tree: &str,
    dest: &Path,
) -> Result<()> {
    if fs::symlink_metadata(dest).is_ok() {
        if fsutil::is_link(dest)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                "復元先がリンクです",
                false,
                &[],
            ));
        }
        if !dest.is_dir() || !fsutil::dir_is_empty(dest)? {
            return Err(HistoryError::new(
                ErrorCode::DestinationNotEmpty,
                Stage::Export,
                "復元先は新規または空のフォルダに限ります",
                false,
                &[],
            ));
        }
    }
    let (ok, files, file_blobs) = match cas_root {
        Some(root) => verify_trees_with_cas(git, root, files_tree, meta_tree)?,
        None => verify_git_only_trees(git, files_tree, meta_tree)?,
    };
    if !ok {
        return Err(HistoryError::new(
            ErrorCode::MissingObject,
            Stage::Export,
            "転送先または正本に不足・破損オブジェクトがあります",
            false,
            &[],
        ));
    }
    let dest_norm = fsutil::normalize(dest)?;
    validate_export_paths(&dest_norm, files.keys().map(String::as_str))?;
    let parent = dest_norm.parent().ok_or_else(|| {
        HistoryError::new(
            ErrorCode::PathRejected,
            Stage::Export,
            "復元先の親フォルダがありません",
            false,
            &[],
        )
    })?;
    fsutil::ensure_dir(parent)?;
    let stage = parent.join(format!(".libmanor-restore-{}.tmp", ids::random_id()?));
    let stage_data = stage.join("data");
    fsutil::ensure_dir(&stage_data)?;

    let blob_oids: Vec<String> = files
        .iter()
        .filter(|(_, m)| m.kind == "blob")
        .filter_map(|(rel, _)| file_blobs.get(rel).cloned())
        .collect();
    let blobs = git.batch_cat_objects(&blob_oids)?;

    for (rel, meta) in &files {
        let out = stage_data.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
        if meta.kind == "dir" {
            fsutil::ensure_dir(&out)?;
            continue;
        }
        if meta.kind == "cas" {
            let root = cas_root.ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::MissingObject,
                    Stage::Export,
                    "CAS 領域が指定されていません",
                    false,
                    &[],
                )
            })?;
            let cas_src = cas::checked_object_path(root, &meta.sha256, Stage::Export)?;
            if let Err(err) = fsutil::copy_file_verified_new(
                &cas_src,
                &out,
                &meta.sha256,
                meta.size,
                Stage::Export,
            ) {
                let _ = fsutil::remove_dir_all_nofollow(&stage);
                return Err(err);
            }
        } else if meta.kind == "cas_chunks" {
            let root = cas_root.ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::MissingObject,
                    Stage::Export,
                    "CAS 領域が指定されていません",
                    false,
                    &[],
                )
            })?;
            let chunks = meta.chunks.as_deref().ok_or_else(|| {
                let _ = fsutil::remove_dir_all_nofollow(&stage);
                HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Export,
                    format!("チャンク一覧が欠落しています: {rel}"),
                    false,
                    &[],
                )
            })?;
            if let Err(err) =
                cas::export_chunks_verified_new(root, chunks, &out, &meta.sha256, meta.size)
            {
                let _ = fsutil::remove_dir_all_nofollow(&stage);
                return Err(err);
            }
        } else {
            let oid = file_blobs.get(rel).unwrap();
            let bytes = match blobs.get(oid) {
                Some(Some((k, b))) if k == "blob" => b,
                _ => {
                    let _ = fsutil::remove_dir_all_nofollow(&stage);
                    return Err(HistoryError::new(
                        ErrorCode::MissingObject,
                        Stage::Export,
                        format!("blob が取得できません: {rel}"),
                        false,
                        &[],
                    ));
                }
            };
            if ids::sha256_hex(bytes) != meta.sha256 || bytes.len() as u64 != meta.size {
                let _ = fsutil::remove_dir_all_nofollow(&stage);
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Export,
                    format!("復元内容が一致しません: {rel}"),
                    false,
                    &[],
                ));
            }
            fsutil::write_new(&out, bytes)?;
        }
    }

    if fs::symlink_metadata(dest).is_ok() {
        fs::remove_dir(dest).map_err(|e| HistoryError::io(Stage::Export, dest, e))?;
    }
    fs::rename(&stage_data, dest).map_err(|e| HistoryError::io(Stage::Export, dest, e))?;
    let _ = fsutil::remove_dir_all_nofollow(&stage);
    Ok(())
}

fn verify_git_only_trees(git: &Git, files_tree: &str, meta_tree: &str) -> Result<VerifiedTreeSet> {
    verify_trees_common(git, None, files_tree, meta_tree)
}

fn verify_trees_with_cas(
    git: &Git,
    cas_root: &Path,
    files_tree: &str,
    meta_tree: &str,
) -> Result<VerifiedTreeSet> {
    verify_trees_common(git, Some(cas_root), files_tree, meta_tree)
}

fn verify_trees_common(
    git: &Git,
    cas_root: Option<&Path>,
    files_tree: &str,
    meta_tree: &str,
) -> Result<VerifiedTreeSet> {
    let (meta_blobs, meta_ok) = walk_tree_blobs(git, meta_tree)?;
    let (file_blobs, files_ok) = walk_tree_blobs(git, files_tree)?;
    let mut ok = meta_ok && files_ok;
    let mut all_oids: Vec<String> = Vec::with_capacity(meta_blobs.len() + file_blobs.len());
    all_oids.extend(meta_blobs.values().cloned());
    all_oids.extend(file_blobs.values().cloned());
    let objs = git.batch_cat_objects(&all_oids)?;

    let mut files = BTreeMap::new();
    for (rel, oid) in &meta_blobs {
        match objs.get(oid) {
            Some(Some((k, b))) if k == "blob" => match serde_json::from_slice::<FileMeta>(b) {
                Ok(m) => {
                    files.insert(rel.clone(), m);
                }
                Err(_) => ok = false,
            },
            _ => ok = false,
        }
    }
    let empty_sha = ids::sha256_hex(b"");
    for (rel, meta) in &files {
        match meta.kind.as_str() {
            "dir" => {
                if file_blobs.contains_key(rel) || meta.size != 0 || meta.sha256 != empty_sha {
                    ok = false;
                }
            }
            "blob" => {
                let Some(oid) = file_blobs.get(rel) else {
                    ok = false;
                    continue;
                };
                if !matches!(
                    objs.get(oid),
                    Some(Some((k, b)))
                        if k == "blob"
                            && b.len() as u64 == meta.size
                            && ids::sha256_hex(b) == meta.sha256
                ) {
                    ok = false;
                }
            }
            "cas" => {
                let Some(oid) = file_blobs.get(rel) else {
                    ok = false;
                    continue;
                };
                if !ids::is_valid_sha256(&meta.sha256) {
                    ok = false;
                    continue;
                }
                let expected_ptr = ids::lfs_pointer(&meta.sha256, meta.size);
                let ptr_ok = matches!(
                    objs.get(oid),
                    Some(Some((k, b))) if k == "blob" && b == &expected_ptr
                );
                let cas_ok = cas_root
                    .and_then(|root| cas::verify_object(root, &meta.sha256, meta.size).ok())
                    .unwrap_or(false);
                if !ptr_ok || !cas_ok {
                    ok = false;
                }
            }
            "cas_chunks" => {
                let Some(oid) = file_blobs.get(rel) else {
                    ok = false;
                    continue;
                };
                if !ids::is_valid_sha256(&meta.sha256) {
                    ok = false;
                    continue;
                }
                let expected_ptr = ids::lfs_pointer(&meta.sha256, meta.size);
                let ptr_ok = matches!(
                    objs.get(oid),
                    Some(Some((k, b))) if k == "blob" && b == &expected_ptr
                );
                let chunks_ok = match (&meta.chunks, cas_root) {
                    (Some(chunks), Some(root)) if !chunks.is_empty() => {
                        cas::verify_chunks_whole_sha256(root, chunks, &meta.sha256, meta.size)
                            .unwrap_or(false)
                    }
                    _ => false,
                };
                if !ptr_ok || !chunks_ok {
                    ok = false;
                }
            }
            _ => ok = false,
        }
    }
    for rel in file_blobs.keys() {
        if !files.contains_key(rel) {
            ok = false;
        }
    }
    Ok((ok, files, file_blobs))
}

fn walk_tree_blobs(git: &Git, root_tree: &str) -> Result<(BTreeMap<String, String>, bool)> {
    let mut blobs = BTreeMap::new();
    let mut ok = true;
    let mut frontier = vec![(String::new(), root_tree.to_string())];
    while !frontier.is_empty() {
        let oids: Vec<String> = frontier.iter().map(|(_, o)| o.clone()).collect();
        let batch = git.batch_ls_trees(&oids)?;
        let mut next = Vec::new();
        for (prefix, oid) in frontier {
            match batch.get(&oid) {
                Some(Some(entries)) => {
                    for e in entries {
                        let path = if prefix.is_empty() {
                            e.name.clone()
                        } else {
                            format!("{prefix}/{}", e.name)
                        };
                        if e.kind == "tree" {
                            next.push((path, e.oid.clone()));
                        } else if e.kind == "blob" {
                            blobs.insert(path, e.oid.clone());
                        } else {
                            ok = false;
                        }
                    }
                }
                _ => ok = false,
            }
        }
        frontier = next;
    }
    Ok((blobs, ok))
}

#[derive(Clone)]
enum BNode {
    Dir(BTreeMap<String, BNode>),
    File(String),
}

fn b_insert_file(nodes: &mut BTreeMap<String, BNode>, rel: &str, oid: String) {
    let parts: Vec<&str> = rel.split('/').collect();
    b_insert_parts(nodes, &parts, oid);
}

fn b_insert_parts(nodes: &mut BTreeMap<String, BNode>, parts: &[&str], oid: String) {
    if parts.len() == 1 {
        nodes.insert(parts[0].to_string(), BNode::File(oid));
        return;
    }
    let child = nodes
        .entry(parts[0].to_string())
        .or_insert_with(|| BNode::Dir(BTreeMap::new()));
    if let BNode::Dir(map) = child {
        b_insert_parts(map, &parts[1..], oid);
    }
}

fn b_plan_tree(
    nodes: &BTreeMap<String, BNode>,
    known: &HashSet<String>,
    seen: &mut HashSet<String>,
    pending: &mut Vec<(String, crate::git::TreeSpec)>,
) -> String {
    let mut entries = Vec::with_capacity(nodes.len());
    for (name, node) in nodes {
        match node {
            BNode::Dir(children) => {
                let oid = b_plan_tree(children, known, seen, pending);
                entries.push(("040000".into(), oid, name.clone()));
            }
            BNode::File(oid) => entries.push(("100644".into(), oid.clone(), name.clone())),
        }
    }
    let oid = ids::git_tree_oid(&entries);
    if !known.contains(&oid) && seen.insert(oid.clone()) {
        pending.push((oid.clone(), entries));
    }
    oid
}

fn synthetic_compressible_bytes(seed: u8, len: usize) -> Vec<u8> {
    // Periodic gradient-like pattern + small deterministic variation (not uniform random noise, per §10.2).
    let mut buf = Vec::with_capacity(len);
    for i in 0..len {
        let band = ((i / 64) as u8).wrapping_mul(seed.wrapping_add(3));
        let local = ((i % 64) as u8).wrapping_add(seed);
        buf.push(band ^ (local & 0x0F));
    }
    buf
}

fn snapshot_all(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    walk_snap(root, root, false, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn snapshot_excluding_nested_git(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    walk_snap(root, root, true, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn walk_snap(
    base: &Path,
    dir: &Path,
    skip_git: bool,
    out: &mut Vec<(String, Vec<u8>)>,
) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(|e| HistoryError::io(Stage::Verify, dir, e))? {
        let entry = entry.map_err(|e| HistoryError::io(Stage::Verify, dir, e))?;
        let path = entry.path();
        if skip_git && entry.file_name() == ".git" {
            continue;
        }
        let rel = path
            .strip_prefix(base)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if path.is_dir() {
            out.push((format!("{rel}/"), Vec::new()));
            walk_snap(base, &path, skip_git, out)?;
        } else {
            let data = fs::read(&path).map_err(|e| HistoryError::io(Stage::Verify, &path, e))?;
            out.push((rel, data));
        }
    }
    Ok(())
}

pub fn dir_size_bytes(dir: &Path) -> u64 {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += dir_size_bytes(&path);
            } else if let Ok(m) = entry.metadata() {
                total += m.len();
            }
        }
    }
    total
}

fn count_files_recursive(dir: &Path) -> usize {
    if !dir.exists() {
        return 0;
    }
    let mut total = 0usize;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                total += count_files_recursive(&path);
            } else {
                total += 1;
            }
        }
    }
    total
}
