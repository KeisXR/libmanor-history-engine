mod cas;
mod catalog;
#[cfg(windows)]
mod change_watch;
mod chunk;
pub mod compare;
mod crash;
mod error;
mod export_destination;
mod fsutil;
#[cfg(test)]
mod gate_tests;
mod git;
mod ids;
mod index;
#[cfg(test)]
mod limited_volume;
mod lock;
mod retention;
pub use retention::CasRetentionAudit;
mod scale;
mod stage;
mod walk;

pub use crate::scale::{run_tree_index, ScaleReport};

use crate::catalog::{
    content_id, generation_ref, pending_ref, quarantine_ref, read_catalog, write_catalog_commit,
    write_catalog_commit_with_extras, CatalogState, ChunkRef, DeadPoint, FileMeta, LivePoint,
    CATALOG_REF, FORMAT_VERSION,
};
use crate::error::{ErrorCode, HistoryError, PublishStatus, Stage};
use crate::export_destination::ExportDestination;
use crate::git::Git;
use crate::lock::StoreLock;
use crate::walk::{
    file_fingerprint_meta, listing_fingerprint, listing_fingerprint_from_meta,
    validate_export_paths, walk_input_scoped,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[cfg(feature = "test-hooks")]
pub use crate::crash::{set_inject as set_test_inject, set_sync_hook as set_test_sync_hook};
pub use crate::error::{
    ErrorCode as HistoryErrorCode, HistoryError as Error, PublishStatus as HistoryPublishStatus,
    Result, Stage as HistoryStage,
};
pub use crate::ids::looks_like_lfs_pointer;

/// Check a batch of pointer candidates before creating a history store.
/// The caller owns an empty scratch directory for projects without a Git repository.
pub fn check_lfs_paths(exe: &Path, scratch: &Path, root: &Path, paths: &[String]) -> Result<()> {
    if paths.is_empty() {
        return Ok(());
    }
    let git = Git::open(
        exe.to_owned(),
        scratch.join("attributes.git"),
        scratch.join("home"),
    );
    git.init_bare()?;
    git.check_lfs_paths(root, paths)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProgressUpdate {
    pub stage: &'static str,
    pub current: u64,
    pub total: u64,
}

pub type ProgressCallback = Arc<dyn Fn(ProgressUpdate) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CasStorageMode {
    /// Whole-file uncompressed CAS under `cas/sha256/` (original B+ format, default for full backward compat).
    #[default]
    Raw,
    /// Content-defined FastCDC chunking + adaptive LZ4 block compression under `cas/chunks/sha256/`.
    /// Existing `cas` (Raw) points remain 100% readable without migration.
    ChunkedCompressed,
}

#[derive(Clone)]
pub struct OpenOptions {
    pub git_executable: Option<PathBuf>,
    /// When false, `Store` strictly requires `git_executable: Some(...)` and never falls back to
    /// `LIBMANOR_GIT` or system `PATH`.
    pub allow_system_git_fallback: bool,
    pub large_threshold: u64,
    pub lock_wait: Duration,
    pub max_retained_old_indexes: usize,
    /// Optional top-level directory allowlist (e.g. `["Assets", "Packages", "ProjectSettings"]`
    /// for Unity projects so volatile locked directories like `Library/` and `Temp/` are excluded).
    /// Persisted in `store.json` on creation so subsequent opens keep the exact same scope.
    pub include_top_level: Option<Vec<String>>,
    /// CAS storage mode for newly created stores (existing stores always keep their persisted mode
    /// from `store.json` without silent migration).
    pub cas_storage: CasStorageMode,
    /// Optional cooperative cancellation flag polled during capture/export before publish.
    pub cancel_flag: Option<Arc<AtomicBool>>,
    /// Optional progress callback invoked across walk/hash/reread/commit/export stages.
    pub progress: Option<ProgressCallback>,
}

impl std::fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOptions")
            .field("git_executable", &self.git_executable)
            .field("allow_system_git_fallback", &self.allow_system_git_fallback)
            .field("large_threshold", &self.large_threshold)
            .field("lock_wait", &self.lock_wait)
            .field("max_retained_old_indexes", &self.max_retained_old_indexes)
            .field("include_top_level", &self.include_top_level)
            .field("cas_storage", &self.cas_storage)
            .field("has_cancel_flag", &self.cancel_flag.is_some())
            .field("has_progress", &self.progress.is_some())
            .finish()
    }
}

impl Default for OpenOptions {
    fn default() -> Self {
        Self {
            git_executable: None,
            allow_system_git_fallback: true,
            large_threshold: 64 * 1024,
            lock_wait: Duration::from_secs(2),
            max_retained_old_indexes: index::DEFAULT_MAX_RETAINED_OLD_INDEXES,
            include_top_level: None,
            cas_storage: CasStorageMode::Raw,
            cancel_flag: None,
            progress: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CaptureReason {
    Initial,
    Manual,
    BeforeImport,
    OnExit,
    OnResume,
    UnsavedMaterial,
    WorkingBackup,
    SavedBackup,
}

impl CaptureReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Manual => "manual",
            Self::BeforeImport => "before_import",
            Self::OnExit => "on_exit",
            Self::OnResume => "on_resume",
            Self::UnsavedMaterial => "unsaved_material",
            Self::WorkingBackup => "working_backup",
            Self::SavedBackup => "saved_backup",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerificationStatus {
    Unverified,
    Verified,
    Missing,
}

/// Snapshot bytes supplied by the editor, in place of one existing regular file.
/// The working file itself is never written. `rel` must match the walked spelling
/// exactly (including case and '/' separators). The digest is lowercase hex.
#[derive(Clone)]
pub struct CaptureOverlay {
    pub rel: String,
    pub original_sha256: String,
    pub bytes: Vec<u8>,
}

/// Optional coordination interface for external writers (e.g., Unity save coordination or test harnesses).
/// Without a coordinator, capture relies on full re-read verification and does NOT claim atomic
/// point-in-time consistency against uncoordinated external writers.
///
/// Contract: If `begin_generation` returns `Ok(start)`, `Store` guarantees that either
/// `end_generation(start)` (on normal completion) or `abort_generation(start)` (on early error return)
/// is called exactly once.
pub trait CaptureCoordinator {
    fn begin_generation(&mut self) -> Result<Option<u64>>;
    /// Immutable for the generation. The coordinator must confirm that the
    /// editor still represents these bytes before approving end_generation.
    fn overlays(&self) -> &[CaptureOverlay] {
        &[]
    }
    fn end_generation(&mut self, start: Option<u64>) -> Result<bool>;
    fn abort_generation(&mut self, start: Option<u64>) {
        let _ = self.end_generation(start);
    }
}

struct CoordinatorGuard<'a> {
    coord: Option<&'a mut dyn CaptureCoordinator>,
    start_gen: Option<u64>,
    active: bool,
}

impl<'a> CoordinatorGuard<'a> {
    fn begin(coord: Option<&'a mut dyn CaptureCoordinator>) -> Result<Self> {
        match coord {
            Some(c) => {
                let start_gen = c.begin_generation()?;
                Ok(Self {
                    coord: Some(c),
                    start_gen,
                    active: true,
                })
            }
            None => Ok(Self {
                coord: None,
                start_gen: None,
                active: false,
            }),
        }
    }

    fn finish(mut self) -> Result<bool> {
        self.active = false;
        match self.coord.take() {
            Some(c) => c.end_generation(self.start_gen),
            None => Ok(true),
        }
    }
}

impl Drop for CoordinatorGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            if let Some(c) = self.coord.take() {
                c.abort_generation(self.start_gen);
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LocalHints {
    input_roots: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rescue_only: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoreIdentity {
    format: u32,
    store_id: String,
    project_id: String,
    display_name: String,
    large_threshold: u64,
    #[serde(default)]
    cas_storage: CasStorageMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    include_top_level: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct IntentRecord {
    from: Option<String>,
    op_id: String,
    point_id: String,
    reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SealRecord {
    from: Option<String>,
    op_id: String,
    point_id: String,
    to: String,
    listing: String,
    content_id: String,
    files_tree: String,
    meta_tree: String,
    objects: Vec<StagedObject>,
    excluded: Vec<String>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct StagedObject {
    sha256: String,
    size: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    chunked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReceiptRecord {
    op_id: String,
    point_id: String,
    candidate: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DoneRecord {
    op_id: String,
    status: String,
    candidate: Option<String>,
    point_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ExportStateRecord {
    export_id: String,
    store_id: String,
    point_id: String,
    catalog_oid: String,
    destination: PathBuf,
    // Records created before destination binding remain visible and cancellable.
    #[serde(default)]
    binding: Option<ExportDestination>,
    stage_root: PathBuf,
    status: String,
}

pub struct Store {
    root: PathBuf,
    git: Git,
    identity: StoreIdentity,
    options: OpenOptions,
    #[cfg(test)]
    limited_stage: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointSummary {
    pub point_id: String,
    pub op_id: String,
    pub content_id: String,
    pub protected: bool,
    pub available: bool,
    pub status: VerificationStatus,
    pub reason: String,
    pub captured_at: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeadPointSummary {
    pub point_id: String,
    pub op_id: String,
    pub content_id: String,
    pub delete_op_id: String,
    pub delete_generation: u64,
    pub expired: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CaptureTimings {
    pub walk1_ms: u64,
    pub hash_stage_ms: u64,
    pub reread_ms: u64,
    pub git_write_ms: u64,
    pub seal_verify_ms: u64,
    pub publish_post_ms: u64,
}

#[derive(Debug, Clone)]
pub struct CaptureOutcome {
    /// A consecutive identical working backup returned the existing, verified point.
    pub reused: bool,
    pub op_id: String,
    pub point_id: String,
    pub content_id: String,
    pub published: bool,
    pub publish_status: PublishStatus,
    pub index_updated: bool,
    pub post_process_pending: bool,
    pub excluded: Vec<String>,
    pub reread_bytes: u64,
    pub stage_bytes_written: u64,
    pub git_spawns: u64,
    pub timings: CaptureTimings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CasReachabilityReport {
    pub live_point_count: usize,
    pub dead_point_count: usize,
    pub total_cas_objects: usize,
    pub total_cas_bytes: u64,
    pub live_referenced_bytes: u64,
    pub protected_referenced_bytes: u64,
    pub shared_live_bytes: u64,
    pub dead_only_object_count: usize,
    pub dead_only_reclaimable_bytes: u64,
}

fn collect_cas_files(dir: &Path, out: &mut BTreeMap<String, u64>) -> Result<()> {
    if fsutil::is_link(dir)? {
        return Err(HistoryError::new(
            ErrorCode::PathRejected,
            Stage::Verify,
            "CAS にリンクがあります",
            false,
            &["保存領域を検査する"],
        ));
    }
    for entry in fs::read_dir(dir).map_err(|e| HistoryError::io(Stage::Verify, dir, e))? {
        let entry = entry.map_err(|e| HistoryError::io(Stage::Verify, dir, e))?;
        let p = entry.path();
        let meta = fs::symlink_metadata(&p).map_err(|e| HistoryError::io(Stage::Verify, &p, e))?;
        if meta.is_dir() {
            collect_cas_files(&p, out)?;
        } else if meta.is_file() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() == 64 && name.chars().all(|c| c.is_ascii_hexdigit()) {
                out.insert(name, meta.len());
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct RecoverReport {
    pub catalog_oid: Option<String>,
    pub published: Vec<String>,
    pub held: Vec<String>,
    pub finished: Vec<String>,
    pub index_rebuilt: bool,
    pub reconcile_ops_ms: u64,
    pub index_matches_ms: u64,
    pub index_rebuild_ms: u64,
    pub git_spawns: u64,
}

#[derive(Debug, Clone)]
pub struct ExportPlan {
    pub export_id: String,
    pub store_id: String,
    pub point_id: String,
    pub catalog_oid: String,
    pub destination: PathBuf,
    binding: ExportDestination,
    pub required_bytes: u64,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncompleteExport {
    pub export_id: String,
    pub store_id: String,
    pub point_id: String,
    pub catalog_oid: String,
    pub destination: PathBuf,
    pub stage_root: PathBuf,
    pub status: String,
}

#[derive(Debug, Clone)]
pub struct DiffEntry {
    pub path: String,
    pub change: String,
    pub content_changed: bool,
    pub kind_changed: bool,
}

struct PointVerification {
    status: VerificationStatus,
    missing_paths: Vec<String>,
    files: BTreeMap<String, FileMeta>,
    file_blobs: BTreeMap<String, String>,
}

impl Store {
    pub fn create(
        root: impl AsRef<Path>,
        project_id: &str,
        display_name: &str,
        options: OpenOptions,
    ) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        if root.exists() && !fsutil::dir_is_empty(&root)? {
            return Err(HistoryError::new(
                ErrorCode::AlreadyExists,
                Stage::Open,
                "既存または不明な領域は初期化しません",
                false,
                &["別の空フォルダを指定する", "既存領域を open する"],
            ));
        }
        fsutil::ensure_dir(&root)?;
        let git_exe = Git::discover_with_fallback(
            options.git_executable.as_deref(),
            options.allow_system_git_fallback,
        )?;
        let identity = StoreIdentity {
            format: FORMAT_VERSION,
            store_id: ids::random_id()?,
            project_id: project_id.to_string(),
            display_name: display_name.to_string(),
            large_threshold: options.large_threshold,
            cas_storage: options.cas_storage,
            include_top_level: options.include_top_level.clone(),
        };
        let git = Git::open(git_exe, root.join("repo.git"), root.join("git-home"));
        fsutil::ensure_dir(&root.join("git-home"))?;
        git.init_bare()?;
        let state = CatalogState::empty();
        let commit = write_catalog_commit(&git, &state)?;
        git.update_ref(CATALOG_REF, &commit, Some(""))?;
        // Persist store.json after initial catalog ref is committed so any opened store must have a catalog ref.
        fsutil::write_atomic(
            &root.join("store.json"),
            &serde_json::to_vec_pretty(&identity).unwrap(),
        )?;
        let store = Self {
            root,
            git,
            identity,
            options,
            #[cfg(test)]
            limited_stage: None,
        };
        store.with_lock(|store| {
            index::rebuild(
                &store.root,
                &store.identity.store_id,
                &store.git,
                &commit,
                &state,
                false,
                store.options.max_retained_old_indexes,
            )?;
            Ok(())
        })?;
        Ok(store)
    }

    pub fn open(root: impl AsRef<Path>, mut options: OpenOptions) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        let identity = read_identity(&root)?;
        if identity.format != FORMAT_VERSION {
            return Err(HistoryError::new(
                ErrorCode::UnsupportedFormat,
                Stage::Open,
                "未対応の保存形式です",
                false,
                &["読み取り専用で維持する"],
            ));
        }
        if let Some(ref persisted_scope) = identity.include_top_level {
            if let Some(ref requested_scope) = options.include_top_level {
                if requested_scope != persisted_scope {
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Open,
                        "ストアに記録された対象フォルダ範囲と指定範囲が一致しません",
                        false,
                        &["正しいプロジェクトとストアを確認する"],
                    ));
                }
            }
            options.include_top_level = Some(persisted_scope.clone());
        }
        let git_exe = Git::discover_with_fallback(
            options.git_executable.as_deref(),
            options.allow_system_git_fallback,
        )?;
        let git = Git::open(git_exe, root.join("repo.git"), root.join("git-home"));
        Ok(Self {
            root,
            git,
            identity,
            options,
            #[cfg(test)]
            limited_stage: None,
        })
    }

    pub fn store_id(&self) -> &str {
        &self.identity.store_id
    }

    pub fn project_id(&self) -> &str {
        &self.identity.project_id
    }

    pub fn display_name(&self) -> &str {
        &self.identity.display_name
    }

    pub fn cas_storage(&self) -> CasStorageMode {
        self.identity.cas_storage
    }

    pub fn include_top_level(&self) -> Option<&[String]> {
        self.identity
            .include_top_level
            .as_deref()
            .or(self.options.include_top_level.as_deref())
    }

    pub fn inspect(root: impl AsRef<Path>, options: OpenOptions) -> Result<InspectReport> {
        let store = Self::open(root, options)?;
        let (oid, state) = store.require_catalog()?;
        Ok(InspectReport {
            store_id: store.identity.store_id,
            project_id: store.identity.project_id,
            display_name: store.identity.display_name,
            format: store.identity.format,
            catalog_oid: Some(oid),
            generation: Some(state.generation),
            live_points: state.live.len(),
            working_backups: state
                .live
                .values()
                .filter(|p| p.reason == CaptureReason::WorkingBackup.as_str())
                .count(),
        })
    }

    pub fn capture(&mut self, input: &Path, reason: CaptureReason) -> Result<CaptureOutcome> {
        self.with_lock(|store| store.capture_locked(input, reason, None, None))
    }

    pub fn capture_with_coordinator(
        &mut self,
        input: &Path,
        reason: CaptureReason,
        coordinator: &mut dyn CaptureCoordinator,
    ) -> Result<CaptureOutcome> {
        self.with_lock(|store| store.capture_locked(input, reason, Some(coordinator), None))
    }

    /// Bind a pre-persisted initial operation to exactly one point.
    pub fn capture_initial(&mut self, input: &Path, operation: &str) -> Result<CaptureOutcome> {
        self.with_lock(|store| {
            if operation.len() != 32
                || !operation.bytes().all(|b| b.is_ascii_hexdigit())
                || store.op_dir(operation).try_exists().unwrap_or(true)
            {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Capture,
                    "初回保存の操作 ID が不正または使用済みです",
                    false,
                    &[],
                ));
            }
            store.capture_locked(input, CaptureReason::Initial, None, Some(operation))
        })
    }

    /// Explicit relink, including a return to the original path.
    pub fn register_input_root(&mut self, input: &Path) -> Result<()> {
        self.update_input_root(input, true)
    }

    /// Passive registry reconciliation must never widen a limited rescue.
    pub fn protect_input_root(&mut self, input: &Path) -> Result<()> {
        self.update_input_root(input, false)
    }

    fn update_input_root(&mut self, input: &Path, relink: bool) -> Result<()> {
        self.with_lock(|store| {
            if !input.is_dir()
                || fsutil::is_link(input)?
                || fsutil::paths_overlap(&store.root, input)?
            {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Capture,
                    "作業フォルダを登録できません",
                    false,
                    &[],
                ));
            }
            store.record_input_root(input, relink)
        })
    }

    pub fn cancel(&mut self, op_id: &str) -> Result<()> {
        self.with_lock(|store| {
            let (_, state) = store.require_catalog()?;
            if state.live.values().any(|p| p.op_id == op_id)
                || state.dead.values().any(|p| p.op_id == op_id)
            {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Capture,
                    "既に保存済みのため取消できません",
                    false,
                    &["削除は別操作で行う"],
                )
                .with_target(op_id));
            }
            let dir = store.op_dir(op_id);
            if !dir.exists() {
                return Err(HistoryError::new(
                    ErrorCode::NotFound,
                    Stage::Capture,
                    "取消対象の操作がありません",
                    false,
                    &["操作 ID を確認する"],
                )
                .with_target(op_id));
            }
            fsutil::write_atomic(&dir.join("cancelled.json"), br#"{"cancelled":true}"#)?;
            Ok(())
        })
    }

    /// Return point metadata in monotonic display order without reading blob/CAS contents.
    /// Every point is marked `VerificationStatus::Unverified` (`available = false`).
    pub fn list_unverified(&self) -> Result<Vec<PointSummary>> {
        let (_, state) = self.require_catalog()?;
        let mut out: Vec<PointSummary> = state
            .live
            .into_iter()
            .map(|(point_id, point)| PointSummary {
                point_id,
                op_id: point.op_id,
                content_id: point.content_id,
                protected: point.protected,
                available: false,
                status: VerificationStatus::Unverified,
                reason: point.reason,
                captured_at: point.captured_at,
                generation: point.created_generation,
            })
            .collect();
        out.sort_by(|a, b| {
            a.generation
                .cmp(&b.generation)
                .then_with(|| a.point_id.cmp(&b.point_id))
        });
        Ok(out)
    }

    /// Return all dead (expired or logically deleted) points from the current catalog,
    /// sorted by `(delete_generation, point_id)`, without reading blob/CAS contents.
    pub fn dead_points(&self) -> Result<Vec<DeadPointSummary>> {
        let (_, state) = self.require_catalog()?;
        let mut out: Vec<DeadPointSummary> = state
            .dead
            .into_iter()
            .map(|(point_id, point)| {
                let expired = point.delete_op_id.starts_with("expiry-");
                DeadPointSummary {
                    point_id,
                    op_id: point.op_id,
                    content_id: point.content_id,
                    delete_op_id: point.delete_op_id,
                    delete_generation: point.delete_generation,
                    expired,
                }
            })
            .collect();
        out.sort_by(|a, b| {
            a.delete_generation
                .cmp(&b.delete_generation)
                .then_with(|| a.point_id.cmp(&b.point_id))
        });
        Ok(out)
    }

    /// Return all live points in monotonic display order with full verification status.
    /// A corrupt or missing object in one point marks only that point as `Missing` without failing the whole list.
    /// Deduplicates shared Git trees, Git blobs, and CAS SHA-256 verification across points within this call.
    pub fn list(&self) -> Result<Vec<PointSummary>> {
        self.list_with_results(|_, _, _| {})
    }

    /// Report each completed verification newest first. Caches are scoped to this
    /// run only. The returned list retains the original ascending order.
    pub fn list_with_results(
        &self,
        mut on_point: impl FnMut(&PointSummary, usize, usize),
    ) -> Result<Vec<PointSummary>> {
        let (_, state) = self.require_catalog()?;
        if state.live.is_empty() {
            return Ok(Vec::new());
        }

        // List two roots concurrently regardless of depth.
        // For long histories batch shared subtrees of the older points together
        // after reporting the latest point.
        let mut points: Vec<_> = state.live.into_iter().collect();
        points.sort_by_key(|(_, p)| std::cmp::Reverse(p.created_generation));
        let total = points.len();
        let mut out = Vec::with_capacity(total);
        let mut all_objs = crate::git::BatchObjects::new();
        let mut cas_cache = BTreeMap::new();
        let mut whole_chunk_cache = BTreeMap::new();
        let mut blob_hashes = BTreeMap::new();
        let mut statuses = BTreeMap::new();
        let mut verify = |point_id: String,
                          point: LivePoint,
                          trees: Option<&BTreeMap<String, Option<Vec<crate::git::TreeEntry>>>>|
         -> Result<()> {
            let key = (
                point.meta_tree.clone(),
                point.files_tree.clone(),
                point.content_id.clone(),
            );
            let status = if let Some(&known) = statuses.get(&key) {
                known
            } else {
                let (meta, meta_ok, files, files_ok) = if let Some(cache) = trees {
                    let (meta, meta_ok) = expand_cached_tree(cache, &point.meta_tree);
                    let (files, files_ok) = expand_cached_tree(cache, &point.files_tree);
                    (meta, meta_ok, files, files_ok)
                } else {
                    self.walk_two_tree_blobs(&point.meta_tree, &point.files_tree)?
                };
                let needed: Vec<_> = meta
                    .values()
                    .chain(files.values())
                    .filter(|oid| !all_objs.contains_key(*oid))
                    .cloned()
                    .collect();
                all_objs.extend(self.git.batch_cat_objects(&needed)?);
                let status = self
                    .verify_point_from_loaded(
                        &point,
                        &meta,
                        meta_ok,
                        &files,
                        files_ok,
                        &all_objs,
                        &mut cas_cache,
                        &mut whole_chunk_cache,
                        &mut blob_hashes,
                        None,
                        None,
                    )
                    .status;
                statuses.insert(key, status);
                status
            };
            let summary = PointSummary {
                available: status == VerificationStatus::Verified,
                status,
                point_id,
                op_id: point.op_id,
                content_id: point.content_id,
                protected: point.protected,
                reason: point.reason,
                captured_at: point.captured_at,
                generation: point.created_generation,
            };
            on_point(&summary, out.len() + 1, total);
            out.push(summary);
            Ok(())
        };
        if total <= 6 {
            for (id, point) in points {
                verify(id, point, None)?;
            }
        } else {
            let (id, latest) = points.remove(0);
            verify(id, latest, None)?;
            let roots: Vec<_> = points
                .iter()
                .flat_map(|(_, p)| [p.meta_tree.clone(), p.files_tree.clone()])
                .collect();
            let tree_cache = self.git.read_tree_closure(&roots)?;
            for (id, point) in points {
                verify(id, point, Some(&tree_cache))?;
            }
        }
        out.sort_by(|a, b| {
            a.generation
                .cmp(&b.generation)
                .then_with(|| a.point_id.cmp(&b.point_id))
        });
        Ok(out)
    }

    /// Verify and describe only the requested point without scanning unrelated points.
    pub fn describe(&self, point_id: &str) -> Result<PointSummary> {
        let (_, state) = self.require_catalog()?;
        let point = state
            .live
            .get(point_id)
            .ok_or_else(|| missing_point(point_id))?;
        let status = match self.verify_point_full(point) {
            Ok(v) => v.status,
            Err(_) => VerificationStatus::Missing,
        };
        Ok(PointSummary {
            point_id: point_id.to_string(),
            op_id: point.op_id.clone(),
            content_id: point.content_id.clone(),
            protected: point.protected,
            available: status == VerificationStatus::Verified,
            status,
            reason: point.reason.clone(),
            captured_at: point.captured_at.clone(),
            generation: point.created_generation,
        })
    }

    /// Read a limited set of UTF-8 versions for a display-only comparison.
    /// Metadata for unchanged paths is never loaded. Omitted or unreadable
    /// text leaves the file change intact and is not evidence of deletion.
    pub fn diff_with_text(
        &self,
        left: &str,
        right: &str,
        priority: impl Fn(&str) -> Option<u8>,
    ) -> Result<(Vec<DiffEntry>, BTreeMap<String, [Option<String>; 2]>)> {
        let (_, state) = self.require_catalog()?;
        let a = state.live.get(left).ok_or_else(|| missing_point(left))?;
        let b = state.live.get(right).ok_or_else(|| missing_point(right))?;
        let mut paths = self.git.changed_paths(&a.meta_tree, &b.meta_tree)?;
        paths.sort();
        let specs: Vec<_> = paths
            .iter()
            .flat_map(|path| [a, b].map(|point| format!("{}:{path}", point.meta_tree)))
            .collect();
        let metas = self.git.batch_cat_objects(&specs)?;
        let mut entries = Vec::new();
        let mut selected = Vec::new();
        for (path, pair) in paths.into_iter().zip(specs.chunks_exact(2)) {
            let get = |spec: &str| -> Result<Option<FileMeta>> {
                let invalid = || {
                    HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Verify,
                        "変更情報を読めません",
                        false,
                        &["正本を検査する"],
                    )
                };
                match metas.get(spec) {
                    Some(Some((kind, bytes))) if kind == "blob" => serde_json::from_slice(bytes)
                        .map(Some)
                        .map_err(|_| invalid()),
                    Some(None) => Ok(None),
                    Some(Some((kind, _))) if kind == "tree" => Ok(None),
                    _ => Err(invalid()),
                }
            };
            let sides = [get(&pair[0])?, get(&pair[1])?];
            let (change, content_changed, kind_changed) = match (&sides[0], &sides[1]) {
                (None, Some(_)) => ("added", true, true),
                (Some(_), None) => ("deleted", true, true),
                (Some(x), Some(y)) if x != y => (
                    "changed",
                    x.sha256 != y.sha256 || x.size != y.size,
                    x.kind != y.kind,
                ),
                _ => continue,
            };
            if let Some(rank) = priority(&path) {
                selected.push((rank, path.clone(), sides));
            }
            entries.push(DiffEntry {
                path,
                change: change.into(),
                content_changed,
                kind_changed,
            });
        }
        selected.sort_by_key(|x| x.0);
        let mut budget = 8 * 1024 * 1024u64;
        let mut requests = Vec::new();
        for (_, path, sides) in selected.into_iter().take(256) {
            for (side, meta) in sides.into_iter().enumerate() {
                let Some(meta) = meta else { continue };
                if meta.size > budget.min(2 * 1024 * 1024) || !ids::is_valid_sha256(&meta.sha256) {
                    continue;
                }
                budget -= meta.size;
                requests.push((
                    format!("{}:{path}", [a, b][side].files_tree),
                    path.clone(),
                    side,
                    meta,
                ));
            }
        }
        let specs: Vec<_> = requests
            .iter()
            .filter(|r| r.3.kind == "blob")
            .map(|r| r.0.clone())
            .collect();
        let mut blobs = self.git.batch_cat_objects(&specs).unwrap_or_default();
        let mut text = BTreeMap::new();
        for (spec, path, side, meta) in requests {
            if let Some(data) = self.saved_bytes(&meta, || {
                blobs.remove(&spec).flatten().map(|(_, data)| data)
            }) {
                text.entry(path).or_insert([None, None])[side] = String::from_utf8(data).ok();
            }
        }
        Ok((entries, text))
    }

    fn saved_bytes(
        &self,
        meta: &FileMeta,
        blob: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        let bytes = match meta.kind.as_str() {
            "blob" => blob(),
            "cas" => {
                use std::io::Read;
                let mut buf = Vec::new();
                fs::File::open(cas::object_path(&self.root, &meta.sha256))
                    .ok()
                    .and_then(|f| f.take(meta.size + 1).read_to_end(&mut buf).ok())
                    .map(|_| buf)
            }
            "cas_chunks" => meta.chunks.as_ref().and_then(|chunks| {
                let mut buf = Vec::new();
                for chunk in chunks {
                    if !ids::is_valid_sha256(&chunk.sha256)
                        || chunk.size == 0
                        || chunk.size > meta.size - buf.len() as u64
                    {
                        return None;
                    }
                    buf.extend(
                        cas::read_chunk_verified(&self.root, &chunk.sha256, chunk.size).ok()?,
                    );
                }
                Some(buf)
            }),
            _ => None,
        };
        bytes.filter(|d| d.len() as u64 == meta.size && ids::sha256_hex(d) == meta.sha256)
    }

    pub fn diff(&self, left: &str, right: &str) -> Result<Vec<DiffEntry>> {
        let (_, state) = self.require_catalog()?;
        let left = state.live.get(left).ok_or_else(|| missing_point(left))?;
        let right = state.live.get(right).ok_or_else(|| missing_point(right))?;
        let left_files = self.collect_meta_map(&left.meta_tree)?;
        let right_files = self.collect_meta_map(&right.meta_tree)?;
        let mut paths = BTreeSet::new();
        paths.extend(left_files.keys().cloned());
        paths.extend(right_files.keys().cloned());
        let mut diff = Vec::new();
        for path in paths {
            match (left_files.get(&path), right_files.get(&path)) {
                (None, Some(_)) => diff.push(DiffEntry {
                    path,
                    change: "added".into(),
                    content_changed: true,
                    kind_changed: true,
                }),
                (Some(_), None) => diff.push(DiffEntry {
                    path,
                    change: "deleted".into(),
                    content_changed: true,
                    kind_changed: true,
                }),
                (Some(a), Some(b)) if a != b => diff.push(DiffEntry {
                    path,
                    change: "changed".into(),
                    content_changed: a.sha256 != b.sha256 || a.size != b.size,
                    kind_changed: a.kind != b.kind,
                }),
                _ => {}
            }
        }
        Ok(diff)
    }

    /// Read-only diff between the current `workspace` directory (respecting `include_top_level`)
    /// and a saved `point_id`. Direction is `workspace -> point_id`:
    /// - `"added"`: exists in `point_id`, missing in current `workspace`
    /// - `"deleted"`: exists in current `workspace`, absent in `point_id`
    /// - `"changed"`: content or kind differs between current `workspace` and `point_id`
    pub fn diff_against_workspace(
        &self,
        point_id: &str,
        workspace: &Path,
    ) -> Result<Vec<DiffEntry>> {
        let (_, state) = self.require_catalog()?;
        let target = state
            .live
            .get(point_id)
            .ok_or_else(|| missing_point(point_id))?;
        let target_files = self.collect_meta_map(&target.meta_tree)?;
        let scope = self
            .identity
            .include_top_level
            .as_deref()
            .or(self.options.include_top_level.as_deref());
        let walked = walk::walk_input_scoped(workspace, scope)?;
        let mut ws_map: BTreeMap<String, walk::WalkEntry> = BTreeMap::new();
        for entry in walked.entries {
            ws_map.insert(entry.rel.clone(), entry);
        }
        let mut paths = BTreeSet::new();
        paths.extend(ws_map.keys().cloned());
        paths.extend(target_files.keys().cloned());
        let mut diff = Vec::new();
        let total = paths.len() as u64;
        let mut tick = Instant::now();
        for (idx, path) in paths.into_iter().enumerate() {
            if idx == 0 || tick.elapsed().as_millis() >= 100 {
                self.emit_progress("workspace", idx as u64, total);
                tick = Instant::now();
            }
            match (ws_map.get(&path), target_files.get(&path)) {
                (None, Some(_)) => diff.push(DiffEntry {
                    path,
                    change: "added".into(),
                    content_changed: true,
                    kind_changed: true,
                }),
                (Some(_), None) => diff.push(DiffEntry {
                    path,
                    change: "deleted".into(),
                    content_changed: true,
                    kind_changed: true,
                }),
                (Some(w), Some(t)) => {
                    let target_is_dir = t.kind == "dir";
                    if w.is_dir != target_is_dir {
                        diff.push(DiffEntry {
                            path,
                            change: "changed".into(),
                            content_changed: true,
                            kind_changed: true,
                        });
                    } else if !w.is_dir {
                        let same = if w.size != t.size {
                            false
                        } else {
                            let (ws_sha, _) = ids::sha256_file(&w.abs)?;
                            ws_sha == t.sha256
                        };
                        if !same {
                            diff.push(DiffEntry {
                                path,
                                change: "changed".into(),
                                content_changed: true,
                                kind_changed: false,
                            });
                        }
                    }
                }
                (None, None) => {}
            }
        }
        self.emit_progress("workspace", total, total);
        Ok(diff)
    }

    pub fn recover(&mut self) -> Result<RecoverReport> {
        self.with_lock(|store| store.recover_locked(true))
    }

    /// Catalog reads do not use the derived SQLite index. Reconcile interrupted
    /// writes before listing, but leave a full index audit to recover/write paths.
    pub fn recover_pending_for_listing(&mut self) -> Result<RecoverReport> {
        self.with_lock(|store| store.recover_locked(false))
    }

    pub fn verify_status(&self, point_id: &str) -> Result<VerificationStatus> {
        Ok(self.describe(point_id)?.status)
    }

    pub fn verify(&self, point_id: &str) -> Result<bool> {
        Ok(self.verify_status(point_id)? == VerificationStatus::Verified)
    }

    pub fn rebuild_index(&mut self) -> Result<()> {
        self.with_lock(|store| {
            let (oid, state) = store.require_catalog()?;
            index::rebuild(
                &store.root,
                &store.identity.store_id,
                &store.git,
                &oid,
                &state,
                true,
                store.options.max_retained_old_indexes,
            )?;
            Ok(())
        })
    }

    pub fn plan_export(&self, point_id: &str, destination: &Path) -> Result<ExportPlan> {
        self.plan_export_inspecting(point_id, destination, |_, _| ())
            .map(|(plan, _)| plan)
    }

    /// Inspect only files from the verified point, without a second catalog read.
    pub fn plan_export_inspecting<T>(
        &self,
        point_id: &str,
        destination: &Path,
        inspect: impl FnOnce(&BTreeSet<&str>, &dyn Fn(&str) -> Option<String>) -> T,
    ) -> Result<(ExportPlan, T)> {
        let (catalog_oid, state) = self.require_catalog()?;
        let point = state
            .live
            .get(point_id)
            .ok_or_else(|| missing_point(point_id))?;
        let binding = self.validate_destination(destination)?;
        let verification = self.verify_point_full(point)?;
        validate_export_paths(&binding.path, verification.files.keys().map(String::as_str))?;
        let required: u64 = verification.files.values().map(|m| m.size).sum();
        let paths = verification.files.keys().map(String::as_str).collect();
        let info = inspect(&paths, &|path| {
            let meta = verification.files.get(path)?;
            if meta.size > 2 * 1024 * 1024 || !ids::is_valid_sha256(&meta.sha256) {
                return None;
            }
            let bytes = self.saved_bytes(meta, || {
                self.git.cat_blob(verification.file_blobs.get(path)?).ok()
            })?;
            String::from_utf8(bytes).ok()
        });
        Ok((
            ExportPlan {
                export_id: ids::random_id()?,
                store_id: self.identity.store_id.clone(),
                point_id: point_id.to_string(),
                catalog_oid,
                destination: destination.to_path_buf(),
                binding,
                required_bytes: required,
                missing: verification.missing_paths,
            },
            info,
        ))
    }

    pub fn export(&mut self, plan: &ExportPlan) -> Result<()> {
        self.with_lock(|store| store.export_locked(plan))
    }

    pub fn list_incomplete_exports(&self) -> Result<Vec<IncompleteExport>> {
        let dir = self.root.join("exports");
        if !dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir).map_err(|e| HistoryError::io(Stage::Export, &dir, e))? {
            let entry = entry.map_err(|e| HistoryError::io(Stage::Export, &dir, e))?;
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(rec) = read_json::<ExportStateRecord>(&path) {
                if rec.store_id == self.identity.store_id {
                    out.push(IncompleteExport {
                        export_id: rec.export_id,
                        store_id: rec.store_id,
                        point_id: rec.point_id,
                        catalog_oid: rec.catalog_oid,
                        destination: rec.destination,
                        stage_root: rec.stage_root,
                        status: rec.status,
                    });
                }
            }
        }
        out.sort_by(|a, b| a.export_id.cmp(&b.export_id));
        Ok(out)
    }

    pub fn resume_export(&mut self, export_id: &str) -> Result<()> {
        self.with_lock(|store| {
            let rec_path = store.export_record_path(export_id);
            let rec: ExportStateRecord = read_json(&rec_path).map_err(|_| {
                HistoryError::new(
                    ErrorCode::NotFound,
                    Stage::Export,
                    "再開対象の出力記録がありません",
                    false,
                    &["出力計画からやり直す"],
                )
                .with_target(export_id)
            })?;
            if rec.store_id != store.identity.store_id || rec.export_id != export_id {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Export,
                    "別ストアの出力記録は再開できません",
                    false,
                    &["出力先を確認する"],
                )
                .with_target(export_id));
            }
            let plan = ExportPlan {
                export_id: rec.export_id,
                store_id: rec.store_id,
                point_id: rec.point_id,
                catalog_oid: rec.catalog_oid,
                destination: rec.destination,
                binding: rec.binding.ok_or_else(ExportDestination::changed)?,
                required_bytes: 0,
                missing: Vec::new(),
            };
            store.export_locked(&plan)
        })
    }

    pub fn cancel_export(&mut self, export_id: &str) -> Result<()> {
        self.with_lock(|store| {
            let rec_path = store.export_record_path(export_id);
            let rec: ExportStateRecord = read_json(&rec_path).map_err(|_| {
                HistoryError::new(
                    ErrorCode::NotFound,
                    Stage::Export,
                    "取消対象の出力記録がありません",
                    false,
                    &["出力一覧を確認する"],
                )
                .with_target(export_id)
            })?;
            if rec.store_id != store.identity.store_id || rec.export_id != export_id {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Export,
                    "別ストアの出力は取り消せません",
                    false,
                    &["出力先を確認する"],
                )
                .with_target(export_id));
            }
            if fs::symlink_metadata(&rec.stage_root).is_ok() {
                if fsutil::is_link(&rec.stage_root)? {
                    return Err(HistoryError::new(
                        ErrorCode::PathRejected,
                        Stage::Export,
                        "出力ステージがリンクに置き換わっているため削除しません",
                        false,
                        &["ステージを確認する"],
                    )
                    .with_target(export_id));
                }
                let meta_path = rec.stage_root.join("meta.json");
                if fs::symlink_metadata(&meta_path).is_err() || fsutil::is_link(&meta_path)? {
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Export,
                        "出力ステージの所有者記録を確認できないため削除しません",
                        false,
                        &["ステージを確認する"],
                    )
                    .with_target(export_id));
                }
                let meta: ExportStateRecord = read_json(&meta_path).map_err(|_| {
                    HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Export,
                        "出力ステージの所有者を確認できないため削除しません",
                        false,
                        &["ステージを確認する"],
                    )
                    .with_target(export_id)
                })?;
                if meta.store_id != store.identity.store_id || meta.export_id != export_id {
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Export,
                        "出力ステージの所有者が一致しません",
                        false,
                        &["ステージを確認する"],
                    )
                    .with_target(export_id));
                }
                fsutil::remove_dir_all_nofollow(&rec.stage_root)?;
            }
            let _ = fs::remove_file(&rec_path);
            Ok(())
        })
    }

    /// A resumable export is bound to the current catalog OID. Do not let an
    /// automatic backup invalidate it. Unknown files or I/O failures also block.
    fn require_idle_exports(&self) -> Result<()> {
        let dir = self.root.join("exports");
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(HistoryError::io(Stage::Export, &dir, e)),
            Ok(meta)
                if meta.is_dir()
                    && !fsutil::is_link(&dir)?
                    && fs::read_dir(&dir)
                        .map_err(|e| HistoryError::io(Stage::Export, &dir, e))?
                        .next()
                        .is_none() =>
            {
                return Ok(())
            }
            _ => {}
        }
        Err(HistoryError::new(
            ErrorCode::Busy,
            Stage::Export,
            "復元が完了していないため、作業中のバックアップを保留しました",
            true,
            &["復元を再開または取り消す"],
        ))
    }

    /// Reclassify the verified point in place without reading the project or
    /// duplicating its objects. Promotion survives later protection changes.
    pub fn promote_working_backup(&mut self, point_id: &str) -> Result<()> {
        self.with_lock(|store| {
            let (old, mut state) = store.require_catalog()?;
            let point = state
                .live
                .get_mut(point_id)
                .ok_or_else(|| missing_point(point_id))?;
            if point.reason != CaptureReason::WorkingBackup.as_str() {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Protect,
                    "作業中のバックアップ以外は履歴へ変更できません",
                    false,
                    &["一覧を更新してください"],
                )
                .with_target(point_id));
            }
            store.require_idle_exports()?;
            if store.verify_point_full(point)?.status != VerificationStatus::Verified {
                return Err(HistoryError::new(
                    ErrorCode::MissingObject,
                    Stage::Verify,
                    "バックアップの内容を確認できません",
                    false,
                    &["履歴の状態を確認してください"],
                )
                .with_target(point_id));
            }
            point.reason = CaptureReason::SavedBackup.as_str().into();
            let published = store.publish_state(&old, state)?;
            if store.require_catalog()?.0 != published {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Publish,
                    "履歴への変更結果を確認できません",
                    true,
                    &["一覧を更新してください"],
                )
                .with_target(point_id)
                .with_publish_status(PublishStatus::Uncertain));
            }
            Ok(())
        })
    }

    pub fn protect(&mut self, point_id: &str, protected: bool) -> Result<()> {
        self.with_lock(|store| {
            let (old, mut state) = store.require_catalog()?;
            let point = state
                .live
                .get_mut(point_id)
                .ok_or_else(|| missing_point(point_id))?;
            point.protected = protected;
            store.publish_state(&old, state)?;
            Ok(())
        })
    }

    pub fn logical_delete(&mut self, point_id: &str) -> Result<()> {
        self.with_lock(|store| {
            let (old, mut state) = store.require_catalog()?;
            let is_protected = state
                .live
                .get(point_id)
                .ok_or_else(|| missing_point(point_id))?
                .protected;
            if is_protected {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Delete,
                    "保護された時点は削除できません。先に保護を解除してください",
                    false,
                    &["保護を解除してから論理削除する"],
                )
                .with_target(point_id));
            }
            let point = state
                .live
                .remove(point_id)
                .ok_or_else(|| missing_point(point_id))?;
            let delete_op = ids::random_id()?;
            state.generation += 1;
            state.dead.insert(
                point_id.to_string(),
                DeadPoint {
                    op_id: point.op_id.clone(),
                    content_id: point.content_id.clone(),
                    files_tree: point.files_tree.clone(),
                    meta_tree: point.meta_tree.clone(),
                    delete_op_id: delete_op.clone(),
                    delete_generation: state.generation,
                },
            );
            store
                .git
                .hold_ref(&generation_ref(state.generation - 1), &old)?;
            store.git.hold_ref(&quarantine_ref(&delete_op), &old)?;
            let commit = write_catalog_commit(&store.git, &state)?;
            store.git.update_ref(CATALOG_REF, &commit, Some(&old))?;
            let reread = store.git.get_ref(CATALOG_REF)?;
            if reread.as_deref() != Some(commit.as_str()) {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Delete,
                    "削除後の正本を確認できません",
                    true,
                    &["正本を再読込する"],
                ));
            }
            let _ = index::update_incremental(
                &store.root,
                &store.identity.store_id,
                &store.git,
                Some(&old),
                &commit,
                &state,
                false,
                store.options.max_retained_old_indexes,
            );
            Ok(())
        })
    }

    pub fn retire_incomplete(&mut self, op_id: &str) -> Result<()> {
        self.with_lock(|store| store.retire_locked(op_id))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn git_spawn_count(&self) -> u64 {
        self.git.spawn_count()
    }

    pub fn reset_git_spawn_count(&self) {
        self.git.reset_spawn_count();
    }

    pub fn index_entry_count(&self) -> Result<i64> {
        index::tree_entry_count(&self.root)
    }

    pub fn index_tree_count(&self) -> Result<i64> {
        index::distinct_tree_count(&self.root)
    }

    pub fn index_lookup(&self, point_id: &str, rel: &str) -> Result<Option<String>> {
        index::lookup_path(&self.root, point_id, rel)
    }

    /// Read-only CAS reachability accounting for T07 (performs NO physical deletion).
    /// Reports which CAS bytes are referenced by live points (split by protected vs unprotected)
    /// versus objects positively identified in a deleted point. Unknown objects are retained.
    /// The result is an estimate, never authority to delete. It explains
    /// why shared bytes cannot be freed while protected or live points still need them.
    pub fn analyze_cas_reachability(&self) -> Result<CasReachabilityReport> {
        self.with_lock(|store| store.cas_inventory().map(|(report, _)| report))
    }

    fn cas_inventory(&self) -> Result<(CasReachabilityReport, Vec<PathBuf>)> {
        let (_, state) = self.require_catalog()?;
        let mut dead_refs = BTreeSet::new();
        for point in state.dead.values() {
            for meta in self.collect_meta_map(&point.meta_tree)?.into_values() {
                match meta.kind.as_str() {
                    "cas" => {
                        dead_refs.insert((meta.sha256, false));
                    }
                    "cas_chunks" => dead_refs
                        .extend(meta.chunks.into_iter().flatten().map(|c| (c.sha256, true))),
                    _ => {}
                }
            }
        }
        let mut candidates = Vec::new();
        let mut live_refs: BTreeMap<(String, bool), (BTreeSet<String>, bool)> = BTreeMap::new();
        for (pid, pt) in &state.live {
            let v = self.verify_point_full(pt)?;
            if v.status != VerificationStatus::Verified || !v.missing_paths.is_empty() {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Verify,
                    "復元点を検証できないため整理容量を算出できません",
                    false,
                    &["保存領域を検査する"],
                ));
            }
            for meta in v.files.values() {
                if meta.kind == "cas" {
                    let entry = live_refs
                        .entry((meta.sha256.clone(), false))
                        .or_insert_with(|| (BTreeSet::new(), false));
                    entry.0.insert(pid.clone());
                    if pt.protected {
                        entry.1 = true;
                    }
                } else if meta.kind == "cas_chunks" {
                    if let Some(chunks) = &meta.chunks {
                        for c in chunks {
                            let entry = live_refs
                                .entry((c.sha256.clone(), true))
                                .or_insert_with(|| (BTreeSet::new(), false));
                            entry.0.insert(pid.clone());
                            if pt.protected {
                                entry.1 = true;
                            }
                        }
                    }
                }
            }
        }
        for dir in [self.root.join("cas"), self.root.join("cas/chunks")] {
            if dir
                .try_exists()
                .map_err(|e| HistoryError::io(Stage::Verify, &dir, e))?
                && fsutil::is_link(&dir)?
            {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Verify,
                    "CAS にリンクがあります",
                    false,
                    &["保存領域を検査する"],
                ));
            }
        }
        let mut on_disk_cas: BTreeMap<(String, bool), u64> = BTreeMap::new();
        let cas_root = self.root.join("cas").join("sha256");
        if cas_root.exists() {
            let mut raw_map = BTreeMap::new();
            collect_cas_files(&cas_root, &mut raw_map)?;
            for (sha, sz) in raw_map {
                on_disk_cas.insert((sha, false), sz);
            }
        }
        let chunk_root = self.root.join("cas").join("chunks").join("sha256");
        if chunk_root.exists() {
            let mut chunk_map = BTreeMap::new();
            collect_cas_files(&chunk_root, &mut chunk_map)?;
            for (sha, sz) in chunk_map {
                on_disk_cas.insert((sha, true), sz);
            }
        }
        let mut live_referenced_bytes = 0u64;
        let mut protected_referenced_bytes = 0u64;
        let mut shared_live_bytes = 0u64;
        let mut dead_only_reclaimable_bytes = 0u64;
        let mut dead_only_object_count = 0usize;
        for (key, size) in &on_disk_cas {
            if let Some((holders, any_protected)) = live_refs.get(key) {
                live_referenced_bytes += *size;
                if *any_protected {
                    protected_referenced_bytes += *size;
                }
                if holders.len() >= 2 {
                    shared_live_bytes += *size;
                }
            } else if dead_refs.contains(key) {
                let path = if key.1 {
                    cas::checked_chunk_path(&self.root, &key.0, Stage::Verify)?
                } else {
                    cas::checked_object_path(&self.root, &key.0, Stage::Verify)?
                };
                let meta = fs::symlink_metadata(&path)
                    .map_err(|e| HistoryError::io(Stage::Verify, &path, e))?;
                if !meta.is_file() || fsutil::is_link(&path)? || meta.len() != *size {
                    return Err(HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Verify,
                        "CAS の配置が不正です",
                        false,
                        &["保存領域を検査する"],
                    ));
                }
                candidates.push(path);
                dead_only_reclaimable_bytes += *size;
                dead_only_object_count += 1;
            }
        }
        Ok((
            CasReachabilityReport {
                live_point_count: state.live.len(),
                dead_point_count: state.dead.len(),
                total_cas_objects: on_disk_cas.len(),
                total_cas_bytes: on_disk_cas.values().sum(),
                live_referenced_bytes,
                protected_referenced_bytes,
                shared_live_bytes,
                dead_only_object_count,
                dead_only_reclaimable_bytes,
            },
            candidates,
        ))
    }

    /// Export ONLY the selected live points to an isolated local transfer target (`target_dir/repo.git` +
    /// `target_dir/cas/`). Generates parentless per-point transfer commits and never pushes local
    /// `catalog`, `generations`, `pending`, `quarantine`, or `dead` refs/records.
    pub fn selective_transfer_local(
        &self,
        point_ids: &[&str],
        target_dir: &Path,
    ) -> Result<crate::compare::TransferReport> {
        let (_, state) = self.require_catalog()?;
        let target_repo = target_dir.join("repo.git");
        let target_home = target_dir.join("git-home");
        let git_exe = Git::discover_with_fallback(
            self.options.git_executable.as_deref(),
            self.options.allow_system_git_fallback,
        )?;
        let target_git = Git::open(git_exe, target_repo.clone(), target_home.clone());
        if !target_repo.join("HEAD").exists() {
            fsutil::ensure_dir(&target_home)?;
            target_git.init_bare()?;
        }

        let mut transfers: Vec<(String, String)> = Vec::with_capacity(point_ids.len());
        let mut transferred = Vec::with_capacity(point_ids.len());
        let mut required_cas: BTreeSet<(String, u64)> = BTreeSet::new();
        let mut required_chunks: BTreeSet<(String, u64)> = BTreeSet::new();

        for &pid in point_ids {
            let point = state.live.get(pid).ok_or_else(|| missing_point(pid))?;
            let verification = self.verify_point_full(point)?;
            if verification.status != VerificationStatus::Verified
                || !verification.missing_paths.is_empty()
            {
                return Err(HistoryError::new(
                    ErrorCode::MissingObject,
                    Stage::Verify,
                    format!("選択転送対象の時点を完全確認できません: {pid}"),
                    false,
                    &["健全な時点を選ぶ"],
                )
                .with_target(pid));
            }
            for meta in verification.files.values() {
                if meta.kind == "cas" {
                    required_cas.insert((meta.sha256.clone(), meta.size));
                } else if meta.kind == "cas_chunks" {
                    if let Some(chunks) = &meta.chunks {
                        for c in chunks {
                            required_chunks.insert((c.sha256.clone(), c.size));
                        }
                    }
                }
            }
            let manifest = crate::compare::TransferPointManifest {
                format: FORMAT_VERSION,
                point_id: pid.to_string(),
                content_id: point.content_id.clone(),
                files_tree: point.files_tree.clone(),
                meta_tree: point.meta_tree.clone(),
                reason: point.reason.clone(),
                captured_at: point.captured_at.clone(),
                created_generation: point.created_generation,
            };
            let manifest_oid = self
                .git
                .hash_blob(&serde_json::to_vec(&manifest).unwrap())?;
            let pt_tree = self.git.mktree(&[
                ("100644".into(), manifest_oid, "manifest".into()),
                ("040000".into(), point.files_tree.clone(), "files".into()),
                ("040000".into(), point.meta_tree.clone(), "meta".into()),
            ])?;
            let transfer_commit = self.git.commit_tree(&pt_tree, "selective transfer point")?;
            transfers.push((format!("refs/libmanor/transfer/{pid}"), transfer_commit));
            transferred.push(pid.to_string());
        }

        // Copy only CAS objects & chunks referenced by selected points (skipping already verified receiver copies).
        let mut transferred_cas_bytes = 0u64;
        for (sha, size) in required_cas {
            if cas::verify_object(target_dir, &sha, size)? {
                continue;
            }
            let src = cas::checked_object_path(&self.root, &sha, Stage::Export)?;
            let dst = cas::checked_object_path(target_dir, &sha, Stage::Export)?;
            fsutil::copy_file_verified_atomic(&src, &dst, &sha, size, Stage::Export)?;
            transferred_cas_bytes += size;
        }
        for (sha, raw_size) in required_chunks {
            if cas::verify_chunk(target_dir, &sha, raw_size)? {
                continue;
            }
            let frame_bytes =
                cas::copy_chunk_verified_atomic(&self.root, target_dir, &sha, raw_size)?;
            transferred_cas_bytes += frame_bytes;
        }

        let pack_bytes = self.git.transfer_commits_local(&target_git, &transfers)?;
        crate::compare::inspect_transfer_target(
            &target_git,
            target_dir,
            transferred,
            pack_bytes + transferred_cas_bytes,
        )
    }

    /// Restore a transferred point directly from a local transfer target (`target_dir`)
    /// without accessing the sender store.
    pub fn restore_from_transfer_local(
        target_dir: &Path,
        point_id: &str,
        dest: &Path,
        options: OpenOptions,
    ) -> Result<()> {
        let git_exe = Git::discover_with_fallback(
            options.git_executable.as_deref(),
            options.allow_system_git_fallback,
        )?;
        let git = Git::open(
            git_exe,
            target_dir.join("repo.git"),
            target_dir.join("git-home"),
        );
        let ref_name = format!("refs/libmanor/transfer/{point_id}");
        let commit = git.get_ref(&ref_name)?.ok_or_else(|| {
            HistoryError::new(
                ErrorCode::NotFound,
                Stage::Export,
                format!("転送先に時点がありません: {point_id}"),
                false,
                &["転送範囲を確認する"],
            )
            .with_target(point_id)
        })?;
        let manifest_bytes = git.cat_blob(&format!("{commit}:manifest"))?;
        let manifest: crate::compare::TransferPointManifest =
            serde_json::from_slice(&manifest_bytes).map_err(|err| {
                HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Verify,
                    format!("転送マニフェストを読めません: {err}"),
                    false,
                    &["転送先を検査する"],
                )
            })?;
        if manifest.point_id != point_id {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Verify,
                "転送マニフェストの時点 ID が一致しません",
                false,
                &[],
            ));
        }
        let cas_root = if target_dir.join("cas").exists() {
            Some(target_dir)
        } else {
            None
        };
        crate::compare::restore_from_git_trees(
            &git,
            cas_root,
            &manifest.files_tree,
            &manifest.meta_tree,
            dest,
        )
    }

    /// Regression fixture: republish one live point under a different operation id.
    /// Compiled only when `test-hooks` feature is enabled. Not a product operation.
    #[cfg(feature = "test-hooks")]
    pub fn regression_conflicting_op(&mut self, point_id: &str, new_op: &str) -> Result<()> {
        self.with_lock(|store| {
            let (old, mut state) = store.require_catalog()?;
            let point = state
                .live
                .get_mut(point_id)
                .ok_or_else(|| missing_point(point_id))?;
            point.op_id = new_op.to_string();
            let previous_generation = state.generation;
            state.generation += 1;
            store
                .git
                .hold_ref(&generation_ref(previous_generation), &old)?;
            let commit = write_catalog_commit(&store.git, &state)?;
            store.git.update_ref(CATALOG_REF, &commit, Some(&old))?;
            let _ = index::update_incremental(
                &store.root,
                &store.identity.store_id,
                &store.git,
                Some(&old),
                &commit,
                &state,
                false,
                store.options.max_retained_old_indexes,
            );
            Ok(())
        })
    }

    fn with_lock<T>(&self, f: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let _lock = StoreLock::acquire(&self.root.join("LOCK"), self.options.lock_wait)?;
        f(self)
    }

    fn is_cancelled(&self) -> bool {
        self.options
            .cancel_flag
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }

    fn check_cancelled(&self, stage: Stage) -> Result<()> {
        if self.is_cancelled() {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                stage,
                "利用者または設定変更により処理を取り消しました",
                true,
                &["必要に応じてやり直す"],
            )
            .with_publish_status(PublishStatus::NotPublished));
        }
        Ok(())
    }

    fn emit_progress(&self, stage: &'static str, current: u64, total: u64) {
        if let Some(ref cb) = self.options.progress {
            cb(ProgressUpdate {
                stage,
                current,
                total,
            });
        }
    }

    fn capture_locked(
        &self,
        input: &Path,
        reason: CaptureReason,
        coordinator: Option<&mut dyn CaptureCoordinator>,
        initial_id: Option<&str>,
    ) -> Result<CaptureOutcome> {
        self.check_cancelled(Stage::Capture)?;
        if reason == CaptureReason::WorkingBackup {
            self.require_idle_exports()?;
        }
        self.emit_progress("walk", 0, 0);
        if fsutil::paths_overlap(&self.root, input)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Capture,
                "作業フォルダと保存領域が重なっています",
                false,
                &["別の保存先を指定する"],
            ));
        }
        if crash::inject("disk_full") {
            return Err(HistoryError::new(
                ErrorCode::Io,
                Stage::Capture,
                "空き容量が不足しています",
                true,
                &["保存先を変える", "再試行"],
            ));
        }
        if fs::symlink_metadata(input).is_ok() && !fsutil::is_link(input)? {
            self.record_input_root(input, false)?;
        }
        let spawns_before = self.git.spawn_count();
        let (old_oid, mut state) = self.require_catalog()?;
        let old_generation = state.generation;
        let from = Some(old_oid.clone());
        let known_oids = index::load_known_oids(&self.root, &self.identity.store_id, &old_oid);
        let op_id = match initial_id {
            Some(id) => id.to_owned(),
            None => ids::random_id()?,
        };
        let point_id = ids::random_id()?;
        let op_dir = self.op_dir(&op_id);
        fsutil::ensure_dir(&op_dir)?;
        let intent = IntentRecord {
            from: from.clone(),
            op_id: op_id.clone(),
            point_id: point_id.clone(),
            reason: reason.as_str().to_string(),
        };
        fsutil::write_atomic(
            &op_dir.join("intent.json"),
            &serde_json::to_vec(&intent).unwrap(),
        )?;
        crash::hit("intent");

        let coord_guard = CoordinatorGuard::begin(coordinator)?;

        let t_walk1 = Instant::now();
        let mut first = walk_input_scoped(input, self.include_top_level())?;
        // Only index entries from the validated walk. Never open a caller-supplied path.
        let mut overlays = BTreeMap::new();
        let mut overlay_bases = Vec::new();
        if let Some(coord) = coord_guard.coord.as_deref() {
            for overlay in coord.overlays() {
                let idx = first
                    .entries
                    .binary_search_by(|e| e.rel.cmp(&overlay.rel))
                    .map_err(|_| changed_input())?;
                if first.entries[idx].is_dir || overlays.insert(idx, overlay).is_some() {
                    return Err(changed_input());
                }
            }
        }
        if reason == CaptureReason::UnsavedMaterial && overlays.is_empty() {
            return Err(changed_input());
        }
        let walk1_ms = t_walk1.elapsed().as_millis() as u64;
        self.check_cancelled(Stage::Capture)?;
        let total_entries = first.entries.len() as u64;
        self.emit_progress("hash", 0, total_entries);
        let mut listing = listing_fingerprint(&first);
        let t_hash_stage = Instant::now();
        let stage_dir = op_dir.join("stage");
        #[cfg(test)]
        let stage_dir = self.limited_stage.clone().unwrap_or(stage_dir);
        let stage::Batch {
            files: mut large,
            objects,
            verified: mut verified_cas_in_lock,
            written: stage_bytes_written,
        } = stage::prepare_large(self, &stage_dir, &first.entries, &overlays)?;
        let mut verified_whole_chunks_in_lock = BTreeSet::new();
        let mut done = large.len() as u64;
        let mut file_nodes: BTreeMap<String, Node> = BTreeMap::new();
        let mut meta_nodes: BTreeMap<String, Node> = BTreeMap::new();
        let mut pending_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut pointers = Vec::new();
        let mut disk_hashes: BTreeMap<String, (String, u64)> = BTreeMap::new();

        for (entry_idx, entry) in first.entries.iter().enumerate() {
            let prepared = large.remove(&entry_idx);
            if prepared.is_none() {
                done += 1;
            }
            if entry_idx.is_multiple_of(16) {
                self.check_cancelled(Stage::Capture)?;
                self.emit_progress("hash", done, total_entries);
            }
            if entry.is_dir {
                let meta_bytes = serde_json::to_vec(&FileMeta {
                    kind: "dir".into(),
                    size: 0,
                    sha256: ids::sha256_hex(b""),
                    chunks: None,
                })
                .unwrap();
                let meta_oid = ids::git_blob_oid(&meta_bytes);
                if !known_oids.contains(&meta_oid) {
                    pending_blobs.entry(meta_oid.clone()).or_insert(meta_bytes);
                }
                insert_file(&mut meta_nodes, &entry.rel, meta_oid);
                continue;
            }
            let before = match &prepared {
                Some(file) => file.before.clone(),
                None => file_fingerprint_meta(
                    &fs::metadata(&entry.abs)
                        .map_err(|e| HistoryError::io(Stage::Capture, &entry.abs, e))?,
                ),
            };
            let overlay = overlays.get(&entry_idx);
            if let Some(edit) = overlay {
                if check_overlay_base(input, entry, &before, &edit.original_sha256)? {
                    pointers.push(entry.rel.clone());
                }
                overlay_bases.push((entry_idx, before.clone()));
            }
            let snapshot_size = overlay.map_or(before.len, |edit| edit.bytes.len() as u64);
            let (sha, size, meta_kind, meta_chunks, file_blob_bytes) = if let Some(file) = prepared
            {
                let kind = if let Some(chunks) = &file.chunks {
                    verified_whole_chunks_in_lock.insert(whole_chunk_manifest_key(
                        &file.sha,
                        snapshot_size,
                        chunks,
                    ));
                    "cas_chunks"
                } else {
                    "cas"
                };
                let ptr = ids::lfs_pointer(&file.sha, snapshot_size);
                (file.sha, snapshot_size, kind, file.chunks, ptr)
            } else {
                if snapshot_size >= self.identity.large_threshold {
                    return Err(changed_input());
                }
                let bytes = match overlay {
                    Some(edit) => edit.bytes.clone(),
                    None => fs::read(&entry.abs)
                        .map_err(|e| HistoryError::io(Stage::Capture, &entry.abs, e))?,
                };
                let after = file_fingerprint_meta(
                    &fs::metadata(&entry.abs)
                        .map_err(|e| HistoryError::io(Stage::Capture, &entry.abs, e))?,
                );
                if before != after || bytes.len() as u64 != snapshot_size {
                    return Err(changed_input());
                }
                let sha = ids::sha256_hex(&bytes);
                let size = bytes.len() as u64;
                if size >= self.identity.large_threshold {
                    return Err(changed_input());
                }
                (sha, size, "blob", None, bytes)
            };
            if meta_kind == "blob" && looks_like_lfs_pointer(&file_blob_bytes) {
                pointers.push(entry.rel.clone());
            }
            let disk = match overlay {
                Some(edit) => (edit.original_sha256.clone(), entry.size),
                None => (sha.clone(), size),
            };
            disk_hashes.insert(entry.rel.clone(), disk);
            let file_oid = ids::git_blob_oid(&file_blob_bytes);
            if !known_oids.contains(&file_oid) {
                pending_blobs
                    .entry(file_oid.clone())
                    .or_insert(file_blob_bytes);
            }
            insert_file(&mut file_nodes, &entry.rel, file_oid);

            let meta_bytes = serde_json::to_vec(&FileMeta {
                kind: meta_kind.into(),
                size,
                sha256: sha,
                chunks: meta_chunks,
            })
            .unwrap();
            let meta_oid = ids::git_blob_oid(&meta_bytes);
            if !known_oids.contains(&meta_oid) {
                pending_blobs.entry(meta_oid.clone()).or_insert(meta_bytes);
            }
            insert_file(&mut meta_nodes, &entry.rel, meta_oid);
            crash::sync_point("after_file_read", &entry.rel);
        }

        self.emit_progress("hash", total_entries, total_entries);
        self.git.check_lfs_paths(input, &pointers)?;
        let hash_stage_ms = t_hash_stage.elapsed().as_millis() as u64;
        crash::sync_point("before_reread", "");

        // R2: Full re-walk and re-read verification pass before sealing.
        // Without a trusted external save coordinator, re-read hashing detects same-size overwrites,
        // file replacements, and timestamp-preserved updates. Parallelizes multi-file hashing across
        // up to 4 threads while verifying 100% of every byte of every file.
        self.check_cancelled(Stage::Capture)?;
        #[cfg(windows)]
        let fence = change_watch::Fence::start(input, self.include_top_level());
        self.emit_progress("reread", 0, 0);
        let t_reread = Instant::now();
        let second = walk_input_scoped(input, self.include_top_level())?;
        if second.excluded != first.excluded
            || second.entries.len() != first.entries.len()
            || listing_fingerprint(&second) != listing
        {
            return Err(changed_input());
        }
        let mut files_to_reread: Vec<(&str, &Path, u64)> = Vec::new();
        let mut total_expected_reread = 0u64;
        for (e1, e2) in first.entries.iter().zip(second.entries.iter()) {
            if e1.rel != e2.rel || e1.is_dir != e2.is_dir || e1.size != e2.size {
                return Err(changed_input());
            }
            if !e2.is_dir {
                files_to_reread.push((&e2.rel, &e2.abs, e2.size));
                total_expected_reread += e2.size;
            }
        }
        let reread_total = files_to_reread.len() as u64;
        let reread_done = std::sync::Mutex::new(0u64);
        let advance = || {
            let mut done = reread_done.lock().unwrap_or_else(|p| p.into_inner());
            *done += 1;
            if *done == 1 || *done == reread_total || done.is_multiple_of(128) {
                self.emit_progress("reread", *done, reread_total);
            }
        };
        let mut reread_bytes = 0u64;
        let reread_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(4);
        if reread_workers <= 1
            || files_to_reread.len() < 2
            || total_expected_reread < 4 * 1024 * 1024
        {
            for (rel, abs, _) in &files_to_reread {
                let (re_sha, re_size) = ids::sha256_file(abs).map_err(|_| changed_input())?;
                reread_bytes += re_size;
                advance();
                match disk_hashes.get(*rel) {
                    Some((orig_sha, orig_size)) if *orig_sha == re_sha && *orig_size == re_size => {
                    }
                    _ => return Err(changed_input()),
                }
            }
        } else {
            // Balance large files across worker buckets (descending size, greedy LPT assignment).
            files_to_reread.sort_by_key(|a| std::cmp::Reverse(a.2));
            let mut buckets: Vec<Vec<(&str, &Path)>> =
                (0..reread_workers).map(|_| Vec::new()).collect();
            let mut bucket_loads = vec![0u64; reread_workers];
            for (rel, abs, sz) in files_to_reread {
                let min_idx = bucket_loads
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, &load)| load)
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                buckets[min_idx].push((rel, abs));
                bucket_loads[min_idx] += sz;
            }
            let any_changed = std::sync::atomic::AtomicBool::new(false);
            let total_read_atomic = std::sync::atomic::AtomicU64::new(0);
            let hashes_ref = &disk_hashes;
            std::thread::scope(|s| {
                for bucket in &buckets {
                    if bucket.is_empty() {
                        continue;
                    }
                    let changed_flag = &any_changed;
                    let read_counter = &total_read_atomic;
                    let advance = &advance;
                    s.spawn(move || {
                        for &(rel, abs) in bucket {
                            if changed_flag.load(std::sync::atomic::Ordering::Relaxed) {
                                break;
                            }
                            match ids::sha256_file(abs) {
                                Ok((re_sha, re_size)) => {
                                    advance();
                                    read_counter
                                        .fetch_add(re_size, std::sync::atomic::Ordering::Relaxed);
                                    let matched = matches!(
                                        hashes_ref.get(rel),
                                        Some((orig_sha, orig_size))
                                            if *orig_sha == re_sha && *orig_size == re_size
                                    );
                                    if !matched {
                                        changed_flag
                                            .store(true, std::sync::atomic::Ordering::Relaxed);
                                        break;
                                    }
                                }
                                Err(_) => {
                                    changed_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                                    break;
                                }
                            }
                        }
                    });
                }
            });
            if any_changed.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(changed_input());
            }
            reread_bytes = total_read_atomic.load(std::sync::atomic::Ordering::Relaxed);
        }
        // Reread used the original listing. Seal the sizes that export will see.
        if !overlays.is_empty() {
            for (idx, edit) in overlays {
                first.entries[idx].size = edit.bytes.len() as u64;
            }
            listing = listing_fingerprint(&first);
        }
        #[cfg(windows)]
        {
            fence.check()?;
            drop(fence);
        }
        if !coord_guard.finish()? {
            return Err(changed_input());
        }
        self.check_cancelled(Stage::Capture)?;
        self.emit_progress("commit", 0, 1);
        let reread_ms = t_reread.elapsed().as_millis() as u64;
        let t_git_write = Instant::now();

        // R7: Plan post-order trees in-process, then write ALL new blobs + catalog blobs in ONE
        // `batch_hash_blobs` and ALL new trees + catalog trees in ONE `batch_mktree` + `commit_tree`.
        let mut pending_trees: Vec<(String, crate::git::TreeSpec)> = Vec::new();
        let mut pending_tree_seen: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        let files_tree = plan_tree(
            &file_nodes,
            &known_oids,
            &mut pending_tree_seen,
            &mut pending_trees,
        );
        let meta_tree = plan_tree(
            &meta_nodes,
            &known_oids,
            &mut pending_tree_seen,
            &mut pending_trees,
        );
        let content = content_id(&files_tree, &meta_tree);
        if reason == CaptureReason::WorkingBackup && stage_bytes_written == 0 {
            // Only coalesce a consecutive working backup. A normal event with
            // identical bytes must retain its own time and reason.
            if let Some((id, previous)) =
                state.live.iter().max_by_key(|(_, p)| p.created_generation)
            {
                if previous.reason == reason.as_str()
                    && previous.content_id == content
                    && self
                        .verify_point_full_with_cache(
                            previous,
                            Some(&verified_cas_in_lock),
                            Some(&verified_whole_chunks_in_lock),
                        )?
                        .status
                        == VerificationStatus::Verified
                {
                    for (idx, before) in overlay_bases {
                        let entry = &first.entries[idx];
                        check_overlay_base(input, entry, &before, &disk_hashes[&entry.rel].0)?;
                    }
                    self.check_cancelled(Stage::Publish)?;
                    // No seal, pending ref, or staged object exists for this op.
                    let intent_path = op_dir.join("intent.json");
                    fs::remove_file(&intent_path)
                        .map_err(|e| HistoryError::io(Stage::Capture, &intent_path, e))?;
                    fs::remove_dir(&op_dir)
                        .map_err(|e| HistoryError::io(Stage::Capture, &op_dir, e))?;
                    return Ok(CaptureOutcome {
                        reused: true,
                        op_id: previous.op_id.clone(),
                        point_id: id.clone(),
                        content_id: content,
                        published: true,
                        publish_status: PublishStatus::Published,
                        index_updated: false,
                        post_process_pending: false,
                        excluded: first.excluded,
                        reread_bytes,
                        stage_bytes_written,
                        git_spawns: self.git.spawn_count().saturating_sub(spawns_before),
                        timings: CaptureTimings {
                            walk1_ms,
                            hash_stage_ms,
                            reread_ms,
                            seal_verify_ms: t_git_write.elapsed().as_millis() as u64,
                            ..Default::default()
                        },
                    });
                }
            }
        }
        state.generation += 1;
        let created_generation = state.generation;
        state.live.insert(
            point_id.clone(),
            LivePoint {
                op_id: op_id.clone(),
                content_id: content.clone(),
                files_tree: files_tree.clone(),
                meta_tree: meta_tree.clone(),
                protected: false,
                reason: reason.as_str().to_string(),
                captured_at: ids::utc_now_rfc3339(),
                created_generation,
                recovered_at: None,
            },
        );
        if reason == CaptureReason::WorkingBackup {
            expire_working_backups(&mut state);
        }
        let extra_blob_refs: Vec<(&String, &[u8])> = pending_blobs
            .iter()
            .map(|(oid, bytes)| (oid, bytes.as_slice()))
            .collect();
        let candidate =
            write_catalog_commit_with_extras(&self.git, &state, &extra_blob_refs, &pending_trees)?;
        let preloaded_trees: BTreeMap<String, crate::git::TreeSpec> =
            pending_trees.into_iter().collect();
        let git_write_ms = t_git_write.elapsed().as_millis() as u64;
        let t_seal_verify = Instant::now();
        self.git.hold_ref(&pending_ref(&op_id), &candidate)?;
        crash::hit("unsealed");
        let seal = SealRecord {
            from: from.clone(),
            op_id: op_id.clone(),
            point_id: point_id.clone(),
            to: candidate.clone(),
            listing,
            content_id: content.clone(),
            files_tree,
            meta_tree,
            objects,
            excluded: first.excluded.clone(),
        };
        // A sealed candidate can be published by crash recovery. For overlays,
        // delay that decision until the editor has released its generation and
        // the original files have passed the final check below.
        let write_seal = || {
            fsutil::write_atomic(
                &op_dir.join("sealed.json"),
                &serde_json::to_vec(&seal).unwrap(),
            )?;
            crash::hit("sealed");
            Ok::<(), HistoryError>(())
        };
        if overlay_bases.is_empty() {
            write_seal()?;
        }
        self.place_objects_with_cache(&op_dir, &seal, Some(&mut verified_cas_in_lock))?;
        crash::hit("ready_cas");
        self.verify_seal_with_cache(
            &op_dir,
            &seal,
            Some(&verified_cas_in_lock),
            Some(&verified_whole_chunks_in_lock),
        )?;
        if let Some(old) = &from {
            self.git.hold_ref(&generation_ref(old_generation), old)?;
        }
        crash::hit("verified");
        let seal_verify_ms = t_seal_verify.elapsed().as_millis() as u64;
        self.emit_progress("publish", 1, 1);
        if !overlay_bases.is_empty() {
            for (idx, before) in overlay_bases {
                let entry = &first.entries[idx];
                check_overlay_base(input, entry, &before, &disk_hashes[&entry.rel].0)?;
            }
            self.check_cancelled(Stage::Publish)?;
            write_seal()?;
        }
        // Pending refs can be recovered by a later reader. A cancelled reply
        // must therefore be backed by a durable decision under this same lock.
        if let Err(cancel) = self.check_cancelled(Stage::Publish) {
            fsutil::write_atomic(&op_dir.join("cancelled.json"), br#"{"cancelled":true}"#)
                .map_err(|e| {
                    e.with_target(&op_id)
                        .with_publish_status(PublishStatus::Uncertain)
                })?;
            return Err(cancel.with_target(&op_id));
        }
        let t_publish_post = Instant::now();

        // Publish boundary: update catalog ref and re-confirm against the real catalog by (op_id, point_id, content_id).
        let update_res = self
            .git
            .update_ref(CATALOG_REF, &candidate, from.as_deref().or(Some("")));

        if crash::inject("publish_confirm_fail") {
            return Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Publish,
                "公開後の正本再確認に失敗しました（結果未確定のため自動再保存しません）",
                true,
                &["正本を再確認する", "同一操作で復旧する"],
            )
            .with_target(&op_id)
            .with_publish_status(PublishStatus::Uncertain));
        }

        let confirm = read_catalog(&self.git);
        let confirmed_state = match confirm {
            Err(err) => {
                return Err(err
                    .with_target(&op_id)
                    .with_publish_status(PublishStatus::Uncertain));
            }
            Ok(None) => {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Publish,
                    "公開後に正本参照を確認できません（結果未確定）",
                    true,
                    &["正本を再確認する", "同一操作で復旧する"],
                )
                .with_target(&op_id)
                .with_publish_status(PublishStatus::Uncertain));
            }
            Ok(Some((actual_oid, actual_state))) => {
                let in_live = actual_state
                    .live
                    .get(&point_id)
                    .is_some_and(|p| p.op_id == op_id && p.content_id == content);
                let in_dead = actual_state
                    .dead
                    .get(&point_id)
                    .is_some_and(|p| p.op_id == op_id && p.content_id == content);
                if in_live || in_dead {
                    (actual_oid, actual_state)
                } else {
                    return Err(update_res
                        .err()
                        .unwrap_or_else(|| {
                            HistoryError::new(
                                ErrorCode::Conflict,
                                Stage::Publish,
                                "公開は確定しませんでした",
                                true,
                                &["正本を再読込して再試行する"],
                            )
                        })
                        .with_target(&op_id)
                        .with_publish_status(PublishStatus::NotPublished));
                }
            }
        };

        // From here on, the point IS confirmed published in the canonical catalog.
        // Any post-processing error must NOT hide the fact that the point is already saved!
        crash::hit("published");
        let index_updated = index::update_incremental_with_trees(
            &self.root,
            &self.identity.store_id,
            &self.git,
            Some(&old_oid),
            &confirmed_state.0,
            &confirmed_state.1,
            true,
            self.options.max_retained_old_indexes,
            Some(&preloaded_trees),
        )
        .is_ok();
        let receipt_ok = self
            .write_receipt(&op_dir, &op_id, &point_id, &candidate)
            .is_ok();
        crash::hit("receipt");
        let finish_ok = if receipt_ok {
            self.finish_op(&op_id, &point_id, &candidate).is_ok()
        } else {
            false
        };
        let post_process_pending = !index_updated || !receipt_ok || !finish_ok;
        let publish_status = if post_process_pending {
            PublishStatus::PublishedPendingPostProcess
        } else {
            PublishStatus::Published
        };
        let publish_post_ms = t_publish_post.elapsed().as_millis() as u64;
        let git_spawns = self.git.spawn_count().saturating_sub(spawns_before);
        Ok(CaptureOutcome {
            reused: false,
            op_id,
            point_id,
            content_id: content,
            published: true,
            publish_status,
            index_updated,
            post_process_pending,
            excluded: first.excluded,
            reread_bytes,
            stage_bytes_written,
            git_spawns,
            timings: CaptureTimings {
                walk1_ms,
                hash_stage_ms,
                reread_ms,
                git_write_ms,
                seal_verify_ms,
                publish_post_ms,
            },
        })
    }

    fn recover_locked(&self, audit_index: bool) -> Result<RecoverReport> {
        let spawns_before = self.git.spawn_count();
        // Verify the canonical catalog ref is readable ONCE upfront before attempting any recovery decisions.
        // Ref read errors or a missing catalog ref on an existing store must NOT be treated as an empty store.
        let (mut catalog_oid, mut catalog_state) = self.require_catalog()?;

        let mut report = RecoverReport {
            catalog_oid: None,
            published: Vec::new(),
            held: Vec::new(),
            finished: Vec::new(),
            index_rebuilt: false,
            reconcile_ops_ms: 0,
            index_matches_ms: 0,
            index_rebuild_ms: 0,
            git_spawns: 0,
        };
        let t_ops = Instant::now();
        let ops = self.root.join("ops");
        if ops.exists() {
            let mut ids = Vec::new();
            for entry in
                fs::read_dir(&ops).map_err(|e| HistoryError::io(Stage::Recover, &ops, e))?
            {
                let entry = entry.map_err(|e| HistoryError::io(Stage::Recover, &ops, e))?;
                if entry.path().is_dir() {
                    ids.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            ids.sort();
            if !ids.is_empty() {
                // Batch-read all pending refs in ONE Git call instead of spawning `git rev-parse` per op.
                let mut pending_batch = self
                    .git
                    .list_refs_with_prefix("refs/libmanor/pending/")
                    .ok();
                let loose_pending_dir = self
                    .root
                    .join("repo.git")
                    .join("refs")
                    .join("libmanor")
                    .join("pending");
                for op_id in ids {
                    let full_pending = pending_ref(&op_id);
                    let pending_res = match &pending_batch {
                        Some(map) => {
                            if let Some(oid) = map.get(&full_pending) {
                                Ok(Some(oid.clone()))
                            } else if loose_pending_dir.join(&op_id).exists() {
                                // Loose ref exists on disk but was not returned by for-each-ref (e.g. corrupt ref):
                                // fall back to `get_ref` so corrupt pending refs are still detected and Held.
                                self.git.get_ref(&full_pending)
                            } else {
                                Ok(None)
                            }
                        }
                        None => self.git.get_ref(&full_pending),
                    };
                    match self.reconcile_op_with_context(
                        &op_id,
                        &catalog_oid,
                        &catalog_state,
                        pending_res,
                    )? {
                        Reconcile::Published(point) => {
                            report.published.push(point);
                            let fresh = self.require_catalog()?;
                            catalog_oid = fresh.0;
                            catalog_state = fresh.1;
                            pending_batch = self
                                .git
                                .list_refs_with_prefix("refs/libmanor/pending/")
                                .ok();
                        }
                        Reconcile::Finished => {
                            report.finished.push(op_id);
                            let fresh = self.require_catalog()?;
                            catalog_oid = fresh.0;
                            catalog_state = fresh.1;
                            pending_batch = self
                                .git
                                .list_refs_with_prefix("refs/libmanor/pending/")
                                .ok();
                        }
                        Reconcile::Held => report.held.push(op_id),
                        Reconcile::None => {}
                    }
                }
            }
        }
        report.reconcile_ops_ms = t_ops.elapsed().as_millis() as u64;
        report.catalog_oid = Some(catalog_oid.clone());
        if !audit_index && report.published.is_empty() {
            report.git_spawns = self.git.spawn_count().saturating_sub(spawns_before);
            return Ok(report);
        }
        let t_match = Instant::now();
        let matched = index::index_matches(
            &self.root,
            &self.identity.store_id,
            &self.git,
            &catalog_oid,
            &catalog_state,
        )?;
        report.index_matches_ms = t_match.elapsed().as_millis() as u64;
        if !matched {
            let t_rebuild = Instant::now();
            if index::rebuild(
                &self.root,
                &self.identity.store_id,
                &self.git,
                &catalog_oid,
                &catalog_state,
                true,
                self.options.max_retained_old_indexes,
            )
            .is_ok()
            {
                report.index_rebuilt = true;
            }
            report.index_rebuild_ms = t_rebuild.elapsed().as_millis() as u64;
        }
        report.git_spawns = self.git.spawn_count().saturating_sub(spawns_before);
        Ok(report)
    }

    fn reconcile_op_with_context(
        &self,
        op_id: &str,
        catalog_oid: &str,
        catalog_state: &CatalogState,
        pending_res: Result<Option<String>>,
    ) -> Result<Reconcile> {
        let dir = self.op_dir(op_id);

        // Check pending ref; if ref itself is corrupt/unreadable, hold for inspection.
        let pending = match pending_res {
            Ok(p) => p,
            Err(_) => return Ok(Reconcile::Held),
        };

        if dir.join("done.json").exists() {
            let Ok(done) = read_json::<DoneRecord>(&dir.join("done.json")) else {
                // Corrupt done.json: NEVER blindly delete pending ref.
                return Ok(Reconcile::Held);
            };
            if done.op_id != op_id {
                return Ok(Reconcile::Held);
            }
            match done.status.as_str() {
                "published" => {
                    let (Some(expected_cand), Some(pid)) = (&done.candidate, &done.point_id) else {
                        return Ok(Reconcile::Held);
                    };
                    let in_live = catalog_state
                        .live
                        .get(pid)
                        .is_some_and(|p| p.op_id == op_id);
                    let in_dead = catalog_state
                        .dead
                        .get(pid)
                        .is_some_and(|p| p.op_id == op_id);
                    if !in_live && !in_dead {
                        return Ok(Reconcile::Held);
                    }
                    let mut did_cleanup = false;
                    // Ensure receipt.json is present and consistent before concluding post-processing.
                    let receipt_path = dir.join("receipt.json");
                    if receipt_path.exists() {
                        match read_json::<ReceiptRecord>(&receipt_path) {
                            Ok(rec)
                                if rec.op_id == op_id
                                    && rec.point_id == *pid
                                    && rec.candidate == *expected_cand => {}
                            _ => return Ok(Reconcile::Held),
                        }
                    } else {
                        self.write_receipt(&dir, op_id, pid, expected_cand)?;
                        did_cleanup = true;
                    }
                    if let Some(p) = pending {
                        if &p != expected_cand {
                            // Pending points to a different candidate than done.json recorded: hold!
                            return Ok(Reconcile::Held);
                        }
                        self.git.delete_ref(&pending_ref(op_id), expected_cand)?;
                        did_cleanup = true;
                    }
                    let stage_dir = dir.join("stage");
                    if stage_dir.exists() {
                        fs::remove_dir_all(&stage_dir)
                            .map_err(|e| HistoryError::io(Stage::Recover, &stage_dir, e))?;
                        did_cleanup = true;
                    }
                    return Ok(if did_cleanup {
                        Reconcile::Finished
                    } else {
                        Reconcile::None
                    });
                }
                "retired" => {
                    if let Some(p) = pending {
                        let quarantined = self.git.get_ref(&quarantine_ref(op_id)).ok().flatten();
                        if done.candidate.as_deref() == Some(p.as_str())
                            && quarantined.as_deref() == Some(p.as_str())
                        {
                            self.git.delete_ref(&pending_ref(op_id), &p)?;
                            return Ok(Reconcile::Finished);
                        }
                        return Ok(Reconcile::Held);
                    }
                    return Ok(Reconcile::None);
                }
                _ => return Ok(Reconcile::Held),
            }
        }

        if dir.join("retired.json").exists() || dir.join("retiring.json").exists() {
            self.retire_locked(op_id)?;
            return Ok(Reconcile::Finished);
        }

        let seal = read_json::<SealRecord>(&dir.join("sealed.json")).ok();
        if let Some(seal) = &seal {
            if let Some(live) = catalog_state.live.get(&seal.point_id) {
                if live.op_id == seal.op_id && live.content_id == seal.content_id {
                    self.write_receipt(&dir, op_id, &seal.point_id, &seal.to)?;
                    self.finish_op(op_id, &seal.point_id, &seal.to)?;
                    return Ok(Reconcile::Finished);
                }
                return Ok(Reconcile::Held);
            }
            if let Some(dead) = catalog_state.dead.get(&seal.point_id) {
                if dead.op_id == seal.op_id && dead.content_id == seal.content_id {
                    self.write_receipt(&dir, op_id, &seal.point_id, &seal.to)?;
                    self.finish_op(op_id, &seal.point_id, &seal.to)?;
                    return Ok(Reconcile::Finished);
                }
                return Ok(Reconcile::Held);
            }
        }

        if dir.join("cancelled.json").try_exists().unwrap_or(true) {
            return Ok(Reconcile::Held);
        }
        let Some(seal) = seal else {
            return Ok(if pending.is_some() || dir.join("intent.json").exists() {
                Reconcile::Held
            } else {
                Reconcile::None
            });
        };
        if pending.as_deref() != Some(seal.to.as_str()) {
            return Ok(Reconcile::Held);
        }
        if Some(catalog_oid) != seal.from.as_deref() {
            return Ok(Reconcile::Held);
        }
        if self.place_objects(&dir, &seal).is_err() || self.verify_seal(&dir, &seal).is_err() {
            return Ok(Reconcile::Held);
        }
        if let Some(old) = &seal.from {
            let old_state = catalog::read_state(&self.git, old)?;
            self.git
                .hold_ref(&generation_ref(old_state.generation), old)?;
        }
        crash::hit("pre_promote");
        self.git
            .update_ref(CATALOG_REF, &seal.to, seal.from.as_deref().or(Some("")))?;
        crash::hit("post_promote");
        let state = catalog::read_state(&self.git, &seal.to)?;
        let _ = index::update_incremental(
            &self.root,
            &self.identity.store_id,
            &self.git,
            seal.from.as_deref(),
            &seal.to,
            &state,
            true,
            self.options.max_retained_old_indexes,
        );
        self.write_receipt(&dir, op_id, &seal.point_id, &seal.to)?;
        self.finish_op(op_id, &seal.point_id, &seal.to)?;
        Ok(Reconcile::Published(seal.point_id))
    }

    fn retire_locked(&self, op_id: &str) -> Result<()> {
        let dir = self.op_dir(op_id);
        if !dir.exists() {
            return Err(HistoryError::new(
                ErrorCode::NotFound,
                Stage::Retire,
                "退役対象の操作がありません",
                false,
                &["操作 ID を確認する"],
            )
            .with_target(op_id));
        }
        let (_, state) = self.require_catalog()?;
        if state.live.values().any(|p| p.op_id == op_id) {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Retire,
                "公開済みの操作は退役できません",
                false,
                &["論理削除を使う"],
            ));
        }
        fsutil::write_atomic(&dir.join("retiring.json"), br#"{"retiring":true}"#)?;
        let pending_oid = self.git.get_ref(&pending_ref(op_id))?;
        if let Some(pending) = &pending_oid {
            self.git.hold_ref(&quarantine_ref(op_id), pending)?;
            crash::hit("retiring");
            self.git.delete_ref(&pending_ref(op_id), pending)?;
        }
        fsutil::write_atomic(&dir.join("retired.json"), br#"{"retired":true}"#)?;
        let done = DoneRecord {
            op_id: op_id.to_string(),
            status: "retired".into(),
            candidate: pending_oid,
            point_id: None,
        };
        fsutil::write_atomic(&dir.join("done.json"), &serde_json::to_vec(&done).unwrap())?;
        Ok(())
    }

    fn local_hints_path(&self) -> PathBuf {
        self.root.join("local_hints.json")
    }

    /// Protected workspaces persisted by capture and relink, for independent rescue.
    pub fn known_input_roots(&self) -> Result<Vec<PathBuf>> {
        Ok(self.read_local_hints()?.input_roots)
    }

    fn read_local_hints(&self) -> Result<LocalHints> {
        let path = self.local_hints_path();
        if !path
            .try_exists()
            .map_err(|e| HistoryError::io(Stage::Export, &path, e))?
        {
            return Ok(LocalHints::default());
        }
        let hints: LocalHints = read_json(&path).map_err(|_| {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Export,
                "ローカル入力ヒント local_hints.json を読めません",
                false,
                &["保存領域の整合性を確認する"],
            )
        })?;
        if hints.input_roots.iter().chain(&hints.rescue_only).any(|p| {
            !p.is_absolute()
                || p.components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
        }) {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Export,
                "保存済みの入力先が不正です",
                false,
                &[],
            ));
        }
        Ok(hints)
    }

    /// Explicit recovery only. Preserve readable roots and archive invalid bytes
    /// before atomically replacing hints. An absent source authorizes one path.
    pub fn repair_input_hints(
        &mut self,
        inputs: &[PathBuf],
        rescue_only: Option<&Path>,
    ) -> Result<()> {
        self.with_lock(|store| {
            let path = store.local_hints_path();
            let mut hints = match store.read_local_hints() {
                Ok(hints) => hints,
                Err(e) if e.code == ErrorCode::Corrupt && !fsutil::is_link(&path)? => {
                    let bytes =
                        fs::read(&path).map_err(|e| HistoryError::io(Stage::Export, &path, e))?;
                    let backup = store
                        .root
                        .join(format!("local_hints.{}.bak", ids::random_id()?));
                    fsutil::write_new(&backup, &bytes)?;
                    LocalHints::default()
                }
                Err(e) => return Err(e),
            };
            for input in inputs {
                if !input.is_absolute() || fsutil::paths_overlap(&store.root, input)? {
                    return Err(Self::missing_protection());
                }
                let norm = fsutil::normalize(input)?;
                hints.input_roots.retain(|p| p != &norm);
                hints.input_roots.push(norm);
            }
            hints.rescue_only = match rescue_only {
                Some(dest) => {
                    if !dest.is_absolute()
                        || dest
                            .try_exists()
                            .map_err(|e| HistoryError::io(Stage::Export, dest, e))?
                        || !dest.parent().is_some_and(Path::is_dir)
                        || fsutil::paths_overlap(&store.root, dest)?
                    {
                        return Err(Self::missing_protection());
                    }
                    Self::outside_unity(dest)?;
                    Some(fsutil::normalize(dest)?)
                }
                None if hints.input_roots.is_empty() => return Err(Self::missing_protection()),
                None => None,
            };
            fsutil::write_atomic(&path, &serde_json::to_vec_pretty(&hints).unwrap())
        })
    }

    fn missing_protection() -> HistoryError {
        HistoryError::new(
            ErrorCode::PathRejected,
            Stage::Export,
            "元のプロジェクトを確認できないため復元できません",
            false,
            &["独立救出で元のプロジェクトを指定するか、消失時は新しい救出先を確認する"],
        )
    }

    fn outside_unity(dest: &Path) -> Result<()> {
        let norm = fsutil::normalize(dest)?;
        for dir in norm.ancestors().skip(1) {
            let marker = dir.join("ProjectSettings/ProjectVersion.txt");
            if marker
                .try_exists()
                .map_err(|e| HistoryError::io(Stage::Export, &marker, e))?
                || (dir.join("Assets").is_dir() && dir.join("ProjectSettings").is_dir())
            {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Export,
                    "Unity プロジェクト内には復元できません",
                    false,
                    &["プロジェクト外の新規フォルダを指定する"],
                ));
            }
        }
        Ok(())
    }

    fn record_input_root(&self, input: &Path, relink: bool) -> Result<()> {
        let norm = fsutil::normalize(input)?;
        let path = self.local_hints_path();
        let mut hints = self.read_local_hints()?;
        let cleared = relink && hints.rescue_only.take().is_some();
        if cleared || hints.input_roots.last() != Some(&norm) {
            hints.input_roots.retain(|p| p != &norm);
            hints.input_roots.push(norm);
            fsutil::write_atomic(&path, &serde_json::to_vec_pretty(&hints).unwrap())?;
        }
        Ok(())
    }

    fn validate_destination(&self, destination: &Path) -> Result<ExportDestination> {
        if fsutil::paths_overlap(&self.root, destination)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                "復元先が保存領域と重なっています",
                false,
                &["別の空フォルダを指定する"],
            ));
        }
        let hints = self.read_local_hints()?;
        if let Some(only) = hints.rescue_only {
            if only != fsutil::normalize(destination)? {
                return Err(Self::missing_protection());
            }
        } else if hints.input_roots.is_empty() {
            return Err(Self::missing_protection());
        }
        for input_root in hints.input_roots {
            if fsutil::paths_overlap(&input_root, destination)? {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Export,
                    "復元先が元の入力作業領域と重なっています",
                    false,
                    &["元のプロジェクト外の空フォルダを指定する"],
                ));
            }
        }
        Self::outside_unity(destination)?;
        if fs::symlink_metadata(destination).is_ok() {
            if fsutil::is_link(destination)? {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Export,
                    "復元先がリンクです",
                    false,
                    &["実体の空フォルダを指定する"],
                ));
            }
            if !destination.is_dir() || !fsutil::dir_is_empty(destination)? {
                return Err(HistoryError::new(
                    ErrorCode::DestinationNotEmpty,
                    Stage::Export,
                    "復元先は新規または空のフォルダに限ります",
                    false,
                    &["空の別フォルダを指定する"],
                ));
            }
        }
        ExportDestination::inspect(destination)
    }

    fn export_locked(&self, plan: &ExportPlan) -> Result<()> {
        plan.binding
            .check(&self.validate_destination(&plan.destination)?)?;
        let (catalog_oid, state) = self.require_catalog()?;
        if catalog_oid != plan.catalog_oid || self.identity.store_id != plan.store_id {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Export,
                "復元計画のあとで正本が変わりました",
                true,
                &["計画をやり直す"],
            ));
        }
        let point = state
            .live
            .get(&plan.point_id)
            .ok_or_else(|| missing_point(&plan.point_id))?;
        let verification = self.verify_point_full(point)?;
        if verification.status != VerificationStatus::Verified
            || !verification.missing_paths.is_empty()
        {
            return Err(HistoryError::new(
                ErrorCode::MissingObject,
                Stage::Export,
                "復元に必要な原本が不足しています",
                false,
                &["健全な時点を選ぶ"],
            )
            .with_target(&plan.point_id));
        }
        validate_export_paths(
            &plan.binding.path,
            verification.files.keys().map(String::as_str),
        )?;

        let dest = &plan.destination;
        // Verification can take minutes. Recheck before creating any directories.
        let binding = plan.binding.prepare_parent(dest)?;
        let dest_norm = &binding.path;
        let parent = dest_norm.parent().ok_or_else(ExportDestination::changed)?;
        let stage_root = parent.join(format!(".libmanor-export-{}.tmp", plan.export_id));
        if fsutil::paths_overlap(&self.root, &stage_root)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                "出力ステージが保存領域と重なっています",
                false,
                &["別の出力先を指定する"],
            ));
        }
        for input_root in self.known_input_roots()? {
            if fsutil::paths_overlap(&input_root, &stage_root)? {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Export,
                    "出力ステージが元の入力作業領域と重なっています",
                    false,
                    &["元のプロジェクト外の出力先を指定する"],
                ));
            }
        }
        let stage_data = stage_root.join("data");

        let (expected_files, expected_dirs) = expected_stage_sets(&verification.files);

        // If resuming an existing stage, verify stage_root, meta.json, stage_data, and all existing
        // stage contents are genuine (no links, no stray files/dirs) BEFORE writing anything.
        if fs::symlink_metadata(&stage_root).is_ok() {
            if fsutil::is_link(&stage_root)? || !stage_root.is_dir() {
                return Err(HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Export,
                    "出力ステージがリンクまたは非ディレクトリに置き換わっています",
                    false,
                    &["出力を取り消して別の場所へやり直す"],
                ));
            }
            let meta_path = stage_root.join("meta.json");
            if fs::symlink_metadata(&meta_path).is_err()
                || fsutil::is_link(&meta_path)?
                || !meta_path.is_file()
            {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Export,
                    "出力ステージの所有者記録が不正です",
                    false,
                    &["出力を取り消してやり直す"],
                ));
            }
            let existing: ExportStateRecord = read_json(&meta_path).map_err(|_| {
                HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Export,
                    "出力ステージの記録が破損しています",
                    false,
                    &["出力を取り消してやり直す"],
                )
            })?;
            if existing.store_id != self.identity.store_id
                || existing.export_id != plan.export_id
                || existing.point_id != plan.point_id
                || existing.catalog_oid != plan.catalog_oid
                || existing.destination != *dest_norm
                || existing.binding.as_ref() != Some(&binding)
            {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Export,
                    "出力ステージの所有者が一致しません",
                    false,
                    &["別の場所に出力する"],
                ));
            }
            if fs::symlink_metadata(&stage_data).is_ok() {
                audit_stage_tree(&stage_data, &expected_files, &expected_dirs, false)?;
            }
        }

        let mut export_rec = ExportStateRecord {
            export_id: plan.export_id.clone(),
            store_id: self.identity.store_id.clone(),
            point_id: plan.point_id.clone(),
            catalog_oid: plan.catalog_oid.clone(),
            destination: dest_norm.clone(),
            binding: Some(binding.clone()),
            stage_root: stage_root.clone(),
            status: "staging".into(),
        };
        fsutil::ensure_dir(&stage_data)?;
        if fsutil::is_link(&stage_data)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                "出力ステージデータ領域がリンクです",
                false,
                &["出力を取り消してやり直す"],
            ));
        }
        fsutil::write_atomic(
            &stage_root.join("meta.json"),
            &serde_json::to_vec(&export_rec).unwrap(),
        )?;
        fsutil::write_atomic(
            &self.export_record_path(&plan.export_id),
            &serde_json::to_vec(&export_rec).unwrap(),
        )?;

        // Batch-read all small blobs needed for export.
        let small_oids: Vec<String> = verification
            .files
            .iter()
            .filter(|(_, m)| m.kind == "blob")
            .filter_map(|(rel, _)| verification.file_blobs.get(rel).cloned())
            .collect();
        let small_blobs = self.git.batch_cat_objects(&small_oids)?;

        let total_export_files = verification.files.len() as u64;
        self.emit_progress("export", 0, total_export_files);
        let mut written_files = 0usize;
        for (rel, meta) in &verification.files {
            if written_files.is_multiple_of(8) {
                self.check_cancelled(Stage::Export)?;
                self.emit_progress("export", written_files as u64, total_export_files);
            }
            let out = stage_data.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            verify_no_link_components(&stage_data, rel)?;
            if meta.kind == "dir" {
                fsutil::ensure_dir(&out)?;
                continue;
            }
            if let Some(parent_dir) = out.parent() {
                fsutil::ensure_dir(parent_dir)?;
            }
            // Reuse already-staged regular file when resuming if hash and size match.
            if let Ok(existing_meta) = fs::symlink_metadata(&out) {
                if existing_meta.file_type().is_symlink() || fsutil::is_link(&out)? {
                    return Err(HistoryError::new(
                        ErrorCode::PathRejected,
                        Stage::Export,
                        format!("出力ステージ内にリンクを検出しました: {rel}"),
                        false,
                        &["出力を取り消してやり直す"],
                    ));
                }
                if !existing_meta.is_file() {
                    return Err(HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Export,
                        format!("出力ステージ内の種別が一致しません: {rel}"),
                        false,
                        &["出力を取り消してやり直す"],
                    ));
                }
                if let Ok((got_sha, got_size)) = ids::sha256_file(&out) {
                    if got_sha == meta.sha256 && got_size == meta.size {
                        written_files += 1;
                        continue;
                    }
                }
                fs::remove_file(&out).map_err(|e| HistoryError::io(Stage::Export, &out, e))?;
            }
            if meta.kind == "cas" {
                let cas_src = cas::checked_object_path(&self.root, &meta.sha256, Stage::Export)?;
                fsutil::copy_file_verified_new(
                    &cas_src,
                    &out,
                    &meta.sha256,
                    meta.size,
                    Stage::Export,
                )?;
            } else if meta.kind == "cas_chunks" {
                let chunks = meta.chunks.as_deref().ok_or_else(|| {
                    HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Export,
                        format!("チャンク一覧が欠落しています: {rel}"),
                        false,
                        &["時点を再検証する"],
                    )
                })?;
                cas::export_chunks_verified_new(&self.root, chunks, &out, &meta.sha256, meta.size)?;
            } else {
                let blob_oid = verification.file_blobs.get(rel).ok_or_else(|| {
                    HistoryError::new(
                        ErrorCode::MissingObject,
                        Stage::Export,
                        format!("時点に小ファイルがありません: {rel}"),
                        false,
                        &["時点を再検証する"],
                    )
                })?;
                let bytes = match small_blobs.get(blob_oid) {
                    Some(Some((kind, data))) if kind == "blob" => data,
                    _ => {
                        return Err(HistoryError::new(
                            ErrorCode::MissingObject,
                            Stage::Export,
                            format!("小ファイルの原本を取得できません: {rel}"),
                            false,
                            &["時点を再検証する"],
                        ));
                    }
                };
                if ids::sha256_hex(bytes) != meta.sha256 || bytes.len() as u64 != meta.size {
                    return Err(HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Export,
                        format!("復元中に内容が一致しません: {rel}"),
                        false,
                        &["時点を再検証する"],
                    ));
                }
                fsutil::write_new(&out, bytes)?;
            }
            written_files += 1;
            if written_files == 1 {
                crash::hit("export_mid");
                if crash::inject("export_fail_second") {
                    return Err(HistoryError::new(
                        ErrorCode::Io,
                        Stage::Export,
                        "復元ステージの書込中に障害が発生しました",
                        true,
                        &["続きから取り出す", "出力を取り消す"],
                    )
                    .with_target(&plan.export_id));
                }
            }
        }

        // Full exhaustive stage audit right before publish: exact files/dirs parity, zero links,
        // zero stray files/dirs, and SHA-256/size verification of every file.
        audit_stage_tree(&stage_data, &expected_files, &expected_dirs, true)?;
        for (rel, meta) in &verification.files {
            if meta.kind == "dir" {
                continue;
            }
            let out = stage_data.join(rel.replace('/', std::path::MAIN_SEPARATOR_STR));
            let (got_sha, got_size) = ids::sha256_file(&out)?;
            if got_sha != meta.sha256 || got_size != meta.size {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Export,
                    format!("ステージ照合に失敗しました: {rel}"),
                    true,
                    &["続きから取り出す"],
                ));
            }
        }
        export_rec.status = "verified".into();
        fsutil::write_atomic(
            &stage_root.join("meta.json"),
            &serde_json::to_vec(&export_rec).unwrap(),
        )?;
        fsutil::write_atomic(
            &self.export_record_path(&plan.export_id),
            &serde_json::to_vec(&export_rec).unwrap(),
        )?;

        // Re-check destination identity immediately before atomic publish.
        crash::sync_point("export_before_publish", &plan.export_id);
        binding.check(&self.validate_destination(dest)?)?;
        if binding.existed() {
            // `remove_dir` succeeds ONLY if `dest` is genuinely an empty directory (never deletes files).
            fs::remove_dir(dest_norm).map_err(|e| {
                if e.kind() == std::io::ErrorKind::DirectoryNotEmpty {
                    HistoryError::new(
                        ErrorCode::DestinationNotEmpty,
                        Stage::Export,
                        "公開直前に復元先へファイルが追加されました",
                        false,
                        &["空の別フォルダを指定する"],
                    )
                } else {
                    HistoryError::io(Stage::Export, dest, e)
                }
            })?;
        }
        fs::rename(&stage_data, dest_norm).map_err(|e| HistoryError::io(Stage::Export, dest, e))?;

        let _ = fsutil::remove_dir_all_nofollow(&stage_root);
        let _ = fs::remove_file(self.export_record_path(&plan.export_id));
        Ok(())
    }

    fn publish_state(&self, old: &str, mut state: CatalogState) -> Result<String> {
        let old_state = catalog::read_state(&self.git, old)?;
        state.generation = old_state.generation + 1;
        self.git
            .hold_ref(&generation_ref(old_state.generation), old)?;
        let commit = write_catalog_commit(&self.git, &state)?;
        self.git.update_ref(CATALOG_REF, &commit, Some(old))?;
        let _ = index::update_incremental(
            &self.root,
            &self.identity.store_id,
            &self.git,
            Some(old),
            &commit,
            &state,
            false,
            self.options.max_retained_old_indexes,
        );
        Ok(commit)
    }

    fn place_objects(&self, op_dir: &Path, seal: &SealRecord) -> Result<()> {
        self.place_objects_with_cache(op_dir, seal, None)
    }

    fn place_objects_with_cache(
        &self,
        op_dir: &Path,
        seal: &SealRecord,
        mut verified_cas_in_lock: Option<&mut BTreeSet<(String, u64, bool)>>,
    ) -> Result<()> {
        for object in &seal.objects {
            if !ids::is_valid_sha256(&object.sha256) {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Place,
                    format!("不正な実体識別子を検出しました: {}", object.sha256),
                    false,
                    &["候補を保留する"],
                ));
            }
            let key = (object.sha256.clone(), object.size, object.chunked);
            if object.chunked {
                let dest = cas::checked_chunk_path(&self.root, &object.sha256, Stage::Place)?;
                if dest.exists() {
                    let already_verified = verified_cas_in_lock
                        .as_deref()
                        .is_some_and(|set| set.contains(&key))
                        && fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() >= 16);
                    if already_verified {
                        continue;
                    }
                    if !cas::verify_chunk(&self.root, &object.sha256, object.size)? {
                        return Err(HistoryError::new(
                            ErrorCode::Corrupt,
                            Stage::Place,
                            "既存のチャンク実体が壊れています",
                            false,
                            &["自動確定しない"],
                        ));
                    }
                    if let Some(ref mut set) = verified_cas_in_lock {
                        set.insert(key);
                    }
                    continue;
                }
                let stage = op_dir.join("stage").join("chunks").join(&object.sha256);
                cas::place_chunk_noclobber(&stage, &dest, &object.sha256, object.size)?;
                if let Some(ref mut set) = verified_cas_in_lock {
                    set.insert(key);
                }
                continue;
            }
            let dest = cas::checked_object_path(&self.root, &object.sha256, Stage::Place)?;
            if dest.exists() {
                let already_verified = verified_cas_in_lock
                    .as_deref()
                    .is_some_and(|set| set.contains(&key))
                    && fs::metadata(&dest).is_ok_and(|m| m.is_file() && m.len() == object.size);
                if already_verified {
                    continue;
                }
                if !cas::verify_object(&self.root, &object.sha256, object.size)? {
                    return Err(HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Place,
                        "既存の大容量実体が壊れています",
                        false,
                        &["自動確定しない"],
                    ));
                }
                if let Some(ref mut set) = verified_cas_in_lock {
                    set.insert(key);
                }
                continue;
            }
            let stage = op_dir.join("stage").join(&object.sha256);
            cas::place_noclobber(&stage, &dest, &object.sha256, object.size)?;
            if let Some(ref mut set) = verified_cas_in_lock {
                set.insert(key);
            }
        }
        Ok(())
    }

    fn verify_seal(&self, op_dir: &Path, seal: &SealRecord) -> Result<()> {
        self.verify_seal_with_cache(op_dir, seal, None, None)
    }

    fn verify_seal_with_cache(
        &self,
        op_dir: &Path,
        seal: &SealRecord,
        verified_cas_in_lock: Option<&BTreeSet<(String, u64, bool)>>,
        verified_whole_chunks_in_lock: Option<&BTreeSet<String>>,
    ) -> Result<()> {
        // 1. Verify intent record consistency.
        let intent: IntentRecord = read_json(&op_dir.join("intent.json")).map_err(|_| {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "開始記録 intent.json を確認できません",
                false,
                &["候補を保留する"],
            )
        })?;
        if intent.op_id != seal.op_id
            || intent.point_id != seal.point_id
            || intent.from != seal.from
        {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Verify,
                "開始記録と取得完了記録が一致しません",
                false,
                &["候補を保留する"],
            ));
        }

        // 2. Recursively list meta_tree & files_tree (two concurrent reads regardless of nesting depth),
        //    then read [STATE, pt_tree, manifest, old_STATE] AND all point blobs in ONE `batch_cat_objects` call!
        let (meta_blob_paths, meta_trees_ok, file_blobs, files_trees_ok) =
            self.walk_two_tree_blobs(&seal.meta_tree, &seal.files_tree)?;

        let state_spec = format!("{}:STATE", seal.to);
        let pt_tree_spec = format!("{}:live/{}", seal.to, seal.point_id);
        let manifest_spec = format!("{}:live/{}/manifest", seal.to, seal.point_id);
        let old_state_spec = seal.from.as_ref().map(|old| format!("{old}:STATE"));
        let mut specs = Vec::with_capacity(4 + meta_blob_paths.len() + file_blobs.len());
        specs.push(state_spec.clone());
        specs.push(pt_tree_spec.clone());
        specs.push(manifest_spec.clone());
        if let Some(ref os) = old_state_spec {
            specs.push(os.clone());
        }
        specs.extend(meta_blob_paths.values().cloned());
        specs.extend(file_blobs.values().cloned());
        let batch = self.git.batch_cat_objects(&specs)?;

        let state: CatalogState = match batch.get(&state_spec) {
            Some(Some((kind, bytes))) if kind == "blob" => {
                serde_json::from_slice(bytes).map_err(|_| {
                    HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Verify,
                        "候補カタログ STATE を読めません",
                        false,
                        &["候補を保留する"],
                    )
                })?
            }
            _ => {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Verify,
                    "候補カタログ STATE がありません",
                    false,
                    &["候補を保留する"],
                ));
            }
        };
        if state.format != FORMAT_VERSION {
            return Err(HistoryError::new(
                ErrorCode::UnsupportedFormat,
                Stage::Verify,
                "候補カタログの形式版が未対応です",
                false,
                &["候補を保留する"],
            ));
        }
        let point = state.live.get(&seal.point_id).ok_or_else(|| {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "候補カタログに時点がありません",
                false,
                &["候補を保留する"],
            )
        })?;
        if point.content_id != seal.content_id
            || point.op_id != seal.op_id
            || point.files_tree != seal.files_tree
            || point.meta_tree != seal.meta_tree
            || content_id(&point.files_tree, &point.meta_tree) != seal.content_id
        {
            return Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Verify,
                "候補の識別子が完了記録と一致しません",
                false,
                &["候補を保留する"],
            ));
        }

        let pt_children = match batch.get(&pt_tree_spec) {
            Some(Some((kind, bytes))) if kind == "tree" => crate::git::parse_raw_tree(bytes)?,
            _ => {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Verify,
                    "候補カタログの live ツリーに時点がありません",
                    false,
                    &["候補を保留する"],
                ));
            }
        };
        let has_files = pt_children
            .iter()
            .any(|e| e.name == "files" && e.kind == "tree" && e.oid == seal.files_tree);
        let has_meta = pt_children
            .iter()
            .any(|e| e.name == "meta" && e.kind == "tree" && e.oid == seal.meta_tree);
        let manifest_ok = match batch.get(&manifest_spec) {
            Some(Some((kind, bytes))) if kind == "blob" => {
                serde_json::from_slice::<LivePoint>(bytes)
                    .ok()
                    .is_some_and(|m| &m == point)
            }
            _ => false,
        };
        if !has_files || !has_meta || !manifest_ok {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "候補ツリーの構造が STATE と一致しません",
                false,
                &["候補を保留する"],
            ));
        }

        // 3. Verify old base consistency.
        if let Some(ref os_spec) = old_state_spec {
            let old_state: CatalogState = match batch.get(os_spec) {
                Some(Some((kind, bytes))) if kind == "blob" => serde_json::from_slice(bytes)
                    .map_err(|_| {
                        HistoryError::new(
                            ErrorCode::Corrupt,
                            Stage::Verify,
                            "旧基点カタログ STATE を読めません",
                            false,
                            &["候補を保留する"],
                        )
                    })?,
                _ => {
                    return Err(HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Verify,
                        "旧基点カタログ STATE がありません",
                        false,
                        &["候補を保留する"],
                    ));
                }
            };
            if state.generation != old_state.generation + 1 {
                return Err(HistoryError::new(
                    ErrorCode::Conflict,
                    Stage::Verify,
                    "候補の世代番号が旧基点と連続していません",
                    false,
                    &["候補を保留する"],
                ));
            }
            // Recovery may publish this same candidate. Recompute exactly
            // which backups can expire from the canonical predecessor, never
            // trust a candidate to choose the points it removes.
            let mut old_state = old_state;
            if intent.reason == CaptureReason::WorkingBackup.as_str() {
                self.require_idle_exports()?;
                if point.reason != intent.reason
                    || point.created_generation != state.generation
                    || point.protected
                    || old_state.live.contains_key(&seal.point_id)
                    || old_state.dead.contains_key(&seal.point_id)
                {
                    return Err(changed_input());
                }
                old_state.generation = state.generation;
                old_state.live.insert(seal.point_id.clone(), point.clone());
                expire_working_backups(&mut old_state);
                if state != old_state {
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Verify,
                        "作業中のバックアップの保持対象が一致しません",
                        false,
                        &["候補を保留する"],
                    ));
                }
            }
            for (k, v) in &old_state.live {
                if state.live.get(k) != Some(v) {
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Verify,
                        "候補カタログが旧基点の生存時点を保持していません",
                        false,
                        &["候補を保留する"],
                    ));
                }
            }
            for (k, v) in &old_state.dead {
                if state.dead.get(k) != Some(v) {
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Verify,
                        "候補カタログが旧基点の削除記録を保持していません",
                        false,
                        &["候補を保留する"],
                    ));
                }
            }
        }

        // 4. Verify every small Git blob, meta entry, LFS pointer, and CAS/chunk object using the single batch.
        let mut cas_cache: BTreeMap<(String, u64, bool), bool> = BTreeMap::new();
        let mut whole_chunk_cache: BTreeMap<String, bool> = BTreeMap::new();
        let verification = self.verify_point_from_loaded(
            point,
            &meta_blob_paths,
            meta_trees_ok,
            &file_blobs,
            files_trees_ok,
            &batch,
            &mut cas_cache,
            &mut whole_chunk_cache,
            &mut BTreeMap::new(),
            verified_cas_in_lock,
            verified_whole_chunks_in_lock,
        );
        if verification.status != VerificationStatus::Verified
            || !verification.missing_paths.is_empty()
        {
            return Err(HistoryError::new(
                ErrorCode::MissingObject,
                Stage::Verify,
                "取得完了後のファイルまたは実体を完全確認できません",
                false,
                &["候補を保留する"],
            ));
        }

        // 5. Verify listing fingerprint and declared CAS objects match meta_tree.
        if listing_fingerprint_from_meta(&verification.files) != seal.listing {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "一覧要約が候補メタデータと一致しません",
                false,
                &["候補を保留する"],
            ));
        }
        let mut expected_cas: BTreeSet<StagedObject> = BTreeSet::new();
        for meta in verification.files.values() {
            if meta.kind == "cas" {
                expected_cas.insert(StagedObject {
                    sha256: meta.sha256.clone(),
                    size: meta.size,
                    chunked: false,
                });
            } else if meta.kind == "cas_chunks" {
                if let Some(chunks) = &meta.chunks {
                    for c in chunks {
                        expected_cas.insert(StagedObject {
                            sha256: c.sha256.clone(),
                            size: c.size,
                            chunked: true,
                        });
                    }
                }
            }
        }
        let declared_cas: BTreeSet<StagedObject> = seal.objects.iter().cloned().collect();
        if expected_cas != declared_cas {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "宣言された大容量実体の一覧が候補メタデータと一致しません",
                false,
                &["候補を保留する"],
            ));
        }
        Ok(())
    }

    fn write_receipt(
        &self,
        op_dir: &Path,
        op_id: &str,
        point_id: &str,
        candidate: &str,
    ) -> Result<()> {
        if crash::inject("receipt_fail") {
            return Err(HistoryError::new(
                ErrorCode::Io,
                Stage::Publish,
                "receipt の書込に失敗しました",
                true,
                &["同一操作で復旧する"],
            )
            .with_target(op_id));
        }
        let rec = ReceiptRecord {
            op_id: op_id.to_string(),
            point_id: point_id.to_string(),
            candidate: candidate.to_string(),
        };
        fsutil::write_atomic(
            &op_dir.join("receipt.json"),
            &serde_json::to_vec(&rec).unwrap(),
        )
    }

    fn finish_op(&self, op_id: &str, point_id: &str, candidate: &str) -> Result<()> {
        let dir = self.op_dir(op_id);
        if crash::inject("done_fail") {
            return Err(HistoryError::new(
                ErrorCode::Io,
                Stage::Publish,
                "done の書込に失敗しました",
                true,
                &["同一操作で復旧する"],
            )
            .with_target(op_id));
        }
        let done = DoneRecord {
            op_id: op_id.to_string(),
            status: "published".into(),
            candidate: Some(candidate.to_string()),
            point_id: Some(point_id.to_string()),
        };
        fsutil::write_atomic(&dir.join("done.json"), &serde_json::to_vec(&done).unwrap())?;
        if crash::inject("delete_pending_fail") {
            return Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Publish,
                "pending 参照の解除に失敗しました",
                true,
                &["同一操作で復旧する"],
            )
            .with_target(op_id));
        }
        // Optimistic atomic `update-ref -d <pending> <candidate>` saves 1 `git rev-parse` spawn.
        if self.git.delete_ref(&pending_ref(op_id), candidate).is_err() {
            if let Some(actual) = self.git.get_ref(&pending_ref(op_id))? {
                if actual == candidate {
                    self.git.delete_ref(&pending_ref(op_id), candidate)?;
                }
            }
        }
        // R6: Clean up completed operation's stage directory (resumable if interrupted here).
        crash::hit("before_stage_cleanup");
        let stage_dir = dir.join("stage");
        if stage_dir.exists() {
            fs::remove_dir_all(&stage_dir)
                .map_err(|e| HistoryError::io(Stage::Publish, &stage_dir, e))?;
        }
        Ok(())
    }

    /// Full R1 verification of a point: checks content_id, meta_tree, files_tree path parity,
    /// small Git blob bytes/size/SHA-256, LFS pointer text, and CAS object bytes/size/SHA-256.
    fn verify_point_full(&self, point: &LivePoint) -> Result<PointVerification> {
        self.verify_point_full_with_cache(point, None, None)
    }

    fn verify_point_full_with_cache(
        &self,
        point: &LivePoint,
        verified_cas_in_lock: Option<&BTreeSet<(String, u64, bool)>>,
        verified_whole_chunks_in_lock: Option<&BTreeSet<String>>,
    ) -> Result<PointVerification> {
        // Read both trees concurrently, then batch-read all blobs in one Git call.
        let (meta_blob_paths, meta_trees_ok, file_blobs, files_trees_ok) =
            self.walk_two_tree_blobs(&point.meta_tree, &point.files_tree)?;
        let mut all_blob_oids: Vec<String> =
            Vec::with_capacity(meta_blob_paths.len() + file_blobs.len());
        all_blob_oids.extend(meta_blob_paths.values().cloned());
        all_blob_oids.extend(file_blobs.values().cloned());
        let all_objs = self.git.batch_cat_objects(&all_blob_oids)?;
        let mut cas_cache: BTreeMap<(String, u64, bool), bool> = BTreeMap::new();
        let mut whole_chunk_cache: BTreeMap<String, bool> = BTreeMap::new();
        Ok(self.verify_point_from_loaded(
            point,
            &meta_blob_paths,
            meta_trees_ok,
            &file_blobs,
            files_trees_ok,
            &all_objs,
            &mut cas_cache,
            &mut whole_chunk_cache,
            &mut BTreeMap::new(),
            verified_cas_in_lock,
            verified_whole_chunks_in_lock,
        ))
    }

    // Populate only this verification's caches. Each multi-chunk file still has
    // its complete byte stream checked in order, independently of other files.
    fn verify_large_files(
        &self,
        files: &BTreeMap<String, FileMeta>,
        cas_cache: &mut BTreeMap<(String, u64, bool), bool>,
        whole_cache: &mut BTreeMap<String, bool>,
    ) {
        let mut pending = BTreeMap::new();
        for meta in files.values() {
            if !ids::is_valid_sha256(&meta.sha256) {
                continue;
            }
            let key = match (meta.kind.as_str(), meta.chunks.as_deref()) {
                ("cas", _) => (meta.sha256.clone(), meta.size, false),
                ("cas_chunks", Some([only]))
                    if only.sha256 == meta.sha256 && only.size == meta.size =>
                {
                    (meta.sha256.clone(), meta.size, true)
                }
                ("cas_chunks", Some(chunks)) if chunks.len() > 1 => {
                    let key = whole_chunk_manifest_key(&meta.sha256, meta.size, chunks);
                    if whole_cache.contains_key(&key) {
                        continue;
                    }
                    // The third field distinguishes chunk storage. Zero length
                    // is reserved for whole-manifest cache keys (chunks are nonempty).
                    (key, 0, true)
                }
                _ => continue,
            };
            if !cas_cache.contains_key(&key) {
                pending.insert(key, meta);
            }
        }
        if pending.len() < 8 {
            return;
        }
        let total = pending.len() as u64;
        self.emit_progress("verify_large", 0, total);
        let mut tick = Instant::now();
        let queue = std::sync::Mutex::new(pending.into_iter());
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        std::thread::scope(|scope| {
            let (tx, rx) = std::sync::mpsc::channel();
            for _ in 0..workers {
                let tx = tx.clone();
                let queue = &queue;
                scope.spawn(move || loop {
                    let next = queue.lock().unwrap_or_else(|p| p.into_inner()).next();
                    let Some((key, meta)) = next else { break };
                    let ok = if key.2 {
                        cas::verify_chunks_whole_sha256(
                            &self.root,
                            meta.chunks.as_deref().unwrap_or_default(),
                            &meta.sha256,
                            meta.size,
                        )
                    } else {
                        cas::verify_object(&self.root, &meta.sha256, meta.size)
                    }
                    .unwrap_or(false);
                    if tx.send((key, ok)).is_err() {
                        break;
                    }
                });
            }
            drop(tx);
            for (i, (key, ok)) in rx.into_iter().enumerate() {
                if key.2 && key.1 == 0 {
                    whole_cache.insert(key.0, ok);
                } else {
                    cas_cache.insert(key, ok);
                }
                if tick.elapsed().as_millis() >= 100 || i + 1 == total as usize {
                    self.emit_progress("verify_large", i as u64 + 1, total);
                    tick = Instant::now();
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_point_from_loaded(
        &self,
        point: &LivePoint,
        meta_blob_paths: &BTreeMap<String, String>,
        meta_trees_ok: bool,
        file_blobs: &BTreeMap<String, String>,
        files_trees_ok: bool,
        all_objs: &crate::git::BatchObjects,
        verified_cas_cache: &mut BTreeMap<(String, u64, bool), bool>,
        verified_whole_chunk_cache: &mut BTreeMap<String, bool>,
        blob_hashes: &mut BTreeMap<String, String>,
        verified_cas_in_lock: Option<&BTreeSet<(String, u64, bool)>>,
        verified_whole_chunks_in_lock: Option<&BTreeSet<String>>,
    ) -> PointVerification {
        let mut missing_paths = Vec::new();
        let mut structural_ok = content_id(&point.files_tree, &point.meta_tree) == point.content_id;
        if !structural_ok {
            missing_paths.push("<content_id>".into());
        }
        if !meta_trees_ok {
            structural_ok = false;
            missing_paths.push("<meta_tree>".into());
        }
        if !files_trees_ok {
            structural_ok = false;
            missing_paths.push("<files_tree>".into());
        }

        let mut files: BTreeMap<String, FileMeta> = BTreeMap::new();
        for (rel, oid) in meta_blob_paths {
            match all_objs.get(oid) {
                Some(Some((kind, bytes))) if kind == "blob" => {
                    match serde_json::from_slice::<FileMeta>(bytes) {
                        Ok(meta) => {
                            files.insert(rel.clone(), meta);
                        }
                        Err(_) => {
                            structural_ok = false;
                            missing_paths.push(rel.clone());
                        }
                    }
                }
                _ => {
                    structural_ok = false;
                    missing_paths.push(rel.clone());
                }
            }
        }
        let file_objs = all_objs;
        if verified_cas_in_lock.is_none() {
            self.verify_large_files(&files, verified_cas_cache, verified_whole_chunk_cache);
        }

        // 3. Cross-check every meta entry against files_tree and actual object contents.
        let empty_sha = ids::sha256_hex(b"");
        let mut last_progress = Instant::now();
        for (idx, (rel, meta)) in files.iter().enumerate() {
            if idx == 0 || last_progress.elapsed().as_millis() >= 100 {
                self.emit_progress("verify", idx as u64, files.len() as u64);
                last_progress = Instant::now();
            }
            match meta.kind.as_str() {
                "dir" => {
                    if file_blobs.contains_key(rel) || meta.size != 0 || meta.sha256 != empty_sha {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                    }
                }
                "blob" => {
                    let Some(oid) = file_blobs.get(rel) else {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                        continue;
                    };
                    match file_objs.get(oid) {
                        Some(Some((kind, bytes)))
                            if kind == "blob"
                                && bytes.len() as u64 == meta.size
                                && *blob_hashes
                                    .entry(oid.clone())
                                    .or_insert_with(|| ids::sha256_hex(bytes))
                                    == meta.sha256 => {}
                        _ => {
                            structural_ok = false;
                            missing_paths.push(rel.clone());
                        }
                    }
                }
                "cas" => {
                    let Some(oid) = file_blobs.get(rel) else {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                        continue;
                    };
                    if !ids::is_valid_sha256(&meta.sha256) {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                        continue;
                    }
                    let expected_ptr = ids::lfs_pointer(&meta.sha256, meta.size);
                    let ptr_ok = matches!(
                        file_objs.get(oid),
                        Some(Some((kind, bytes))) if kind == "blob" && bytes == &expected_ptr
                    );
                    let cas_key = (meta.sha256.clone(), meta.size, false);
                    let cas_ok = if let Some(&cached) = verified_cas_cache.get(&cas_key) {
                        cached
                    } else if verified_cas_in_lock.is_some_and(|set| set.contains(&cas_key))
                        && fs::metadata(cas::object_path(&self.root, &meta.sha256))
                            .is_ok_and(|m| m.is_file() && m.len() == meta.size)
                    {
                        verified_cas_cache.insert(cas_key, true);
                        true
                    } else {
                        let ok = cas::verify_object(&self.root, &meta.sha256, meta.size)
                            .unwrap_or(false);
                        verified_cas_cache.insert(cas_key, ok);
                        ok
                    };
                    if !ptr_ok || !cas_ok {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                    }
                }
                "cas_chunks" => {
                    let Some(oid) = file_blobs.get(rel) else {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                        continue;
                    };
                    if !ids::is_valid_sha256(&meta.sha256) {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                        continue;
                    }
                    let expected_ptr = ids::lfs_pointer(&meta.sha256, meta.size);
                    let ptr_ok = matches!(
                        file_objs.get(oid),
                        Some(Some((kind, bytes))) if kind == "blob" && bytes == &expected_ptr
                    );
                    let chunks_ok = match &meta.chunks {
                        Some(chunks) if !chunks.is_empty() => {
                            let mut sum_size = 0u64;
                            let mut meta_valid = true;
                            for c in chunks {
                                if !ids::is_valid_sha256(&c.sha256) || c.size == 0 {
                                    meta_valid = false;
                                    break;
                                }
                                match sum_size.checked_add(c.size) {
                                    Some(next) => sum_size = next,
                                    None => {
                                        meta_valid = false;
                                        break;
                                    }
                                }
                            }
                            if !meta_valid || sum_size != meta.size {
                                false
                            } else if chunks.len() == 1 {
                                let c = &chunks[0];
                                if c.sha256 != meta.sha256 || c.size != meta.size {
                                    false
                                } else {
                                    let cas_key = (c.sha256.clone(), c.size, true);
                                    if let Some(&cached) = verified_cas_cache.get(&cas_key) {
                                        cached
                                    } else if verified_cas_in_lock
                                        .is_some_and(|set| set.contains(&cas_key))
                                        && fs::metadata(cas::chunk_path(&self.root, &c.sha256))
                                            .is_ok_and(|m| m.is_file() && m.len() >= 16)
                                    {
                                        verified_cas_cache.insert(cas_key, true);
                                        true
                                    } else {
                                        let v = cas::verify_chunk(&self.root, &c.sha256, c.size)
                                            .unwrap_or(false);
                                        verified_cas_cache.insert(cas_key, v);
                                        v
                                    }
                                }
                            } else {
                                let whole_key =
                                    whole_chunk_manifest_key(&meta.sha256, meta.size, chunks);
                                if let Some(&cached_whole) =
                                    verified_whole_chunk_cache.get(&whole_key)
                                {
                                    cached_whole
                                } else if verified_whole_chunks_in_lock
                                    .is_some_and(|set| set.contains(&whole_key))
                                    && chunks.iter().all(|c| {
                                        let cas_key = (c.sha256.clone(), c.size, true);
                                        verified_cas_in_lock
                                            .is_some_and(|set| set.contains(&cas_key))
                                            && fs::metadata(cas::chunk_path(&self.root, &c.sha256))
                                                .is_ok_and(|m| m.is_file() && m.len() >= 16)
                                    })
                                {
                                    for c in chunks {
                                        verified_cas_cache
                                            .insert((c.sha256.clone(), c.size, true), true);
                                    }
                                    verified_whole_chunk_cache.insert(whole_key, true);
                                    true
                                } else {
                                    let v = cas::verify_chunks_whole_sha256(
                                        &self.root,
                                        chunks,
                                        &meta.sha256,
                                        meta.size,
                                    )
                                    .unwrap_or(false);
                                    if v {
                                        for c in chunks {
                                            verified_cas_cache
                                                .insert((c.sha256.clone(), c.size, true), true);
                                        }
                                    }
                                    verified_whole_chunk_cache.insert(whole_key, v);
                                    v
                                }
                            }
                        }
                        _ => false,
                    };
                    if !ptr_ok || !chunks_ok {
                        structural_ok = false;
                        missing_paths.push(rel.clone());
                    }
                }
                _ => {
                    structural_ok = false;
                    missing_paths.push(rel.clone());
                }
            }
        }

        self.emit_progress("verify", files.len() as u64, files.len() as u64);
        // 4. Reject stray entries in files_tree that are missing from meta_tree.
        for rel in file_blobs.keys() {
            if !files.contains_key(rel) {
                structural_ok = false;
                missing_paths.push(rel.clone());
            }
        }

        missing_paths.sort();
        missing_paths.dedup();
        let status = if structural_ok && missing_paths.is_empty() {
            VerificationStatus::Verified
        } else {
            VerificationStatus::Missing
        };
        PointVerification {
            status,
            missing_paths,
            files,
            file_blobs: file_blobs.clone(),
        }
    }

    /// A damaged subtree must mark only its point unavailable. Retain the separate
    /// ls-tree error handling for each root, but overlap the two independent reads.
    #[allow(clippy::type_complexity)]
    fn walk_two_tree_blobs(
        &self,
        root_a: &str,
        root_b: &str,
    ) -> Result<(
        BTreeMap<String, String>,
        bool,
        BTreeMap<String, String>,
        bool,
    )> {
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(|| self.git.ls_tree_recursive(root_a));
            let right = self.git.ls_tree_recursive(root_b);
            (left.join().unwrap(), right)
        });
        let (blobs_a, ok_a) = match left? {
            Some(map) => (map, true),
            None => (BTreeMap::new(), false),
        };
        let (blobs_b, ok_b) = match right? {
            Some(map) => (map, true),
            None => (BTreeMap::new(), false),
        };
        Ok((blobs_a, ok_a, blobs_b, ok_b))
    }

    fn walk_tree_blobs(&self, root_tree: &str) -> Result<(BTreeMap<String, String>, bool)> {
        let trees = self.git.read_tree_closure(&[root_tree.to_owned()])?;
        Ok(expand_cached_tree(&trees, root_tree))
    }

    fn collect_meta_map(&self, meta_tree: &str) -> Result<BTreeMap<String, FileMeta>> {
        let (blob_paths, ok) = self.walk_tree_blobs(meta_tree)?;
        if !ok {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "付随ツリーを読めません",
                false,
                &["正本を検査する"],
            ));
        }
        let oids: Vec<String> = blob_paths.values().cloned().collect();
        let objs = self.git.batch_cat_objects(&oids)?;
        let mut files = BTreeMap::new();
        for (rel, oid) in blob_paths {
            let bytes = match objs.get(&oid) {
                Some(Some((kind, bytes))) if kind == "blob" => bytes,
                _ => {
                    return Err(HistoryError::new(
                        ErrorCode::Corrupt,
                        Stage::Verify,
                        format!("付随情報オブジェクトが欠損しています: {rel}"),
                        false,
                        &["正本を検査する"],
                    ));
                }
            };
            let meta: FileMeta = serde_json::from_slice(bytes).map_err(|err| {
                HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Verify,
                    format!("付随情報を読めません: {err}"),
                    false,
                    &["正本を検査する"],
                )
            })?;
            files.insert(rel, meta);
        }
        Ok(files)
    }

    fn require_catalog(&self) -> Result<(String, CatalogState)> {
        read_catalog(&self.git)?.ok_or_else(|| {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Open,
                "公開カタログ参照 refs/libmanor/catalog が欠落しています",
                false,
                &["書き込みを止める", "保存領域の正本を確認する"],
            )
        })
    }

    fn op_dir(&self, op_id: &str) -> PathBuf {
        self.root.join("ops").join(op_id)
    }

    fn export_record_path(&self, export_id: &str) -> PathBuf {
        self.root.join("exports").join(format!("{export_id}.json"))
    }
}

#[derive(Debug, Clone)]
pub struct InspectReport {
    pub store_id: String,
    pub project_id: String,
    pub display_name: String,
    pub format: u32,
    pub catalog_oid: Option<String>,
    pub generation: Option<u64>,
    pub live_points: usize,
    pub working_backups: usize,
}

enum Reconcile {
    Published(String),
    Finished,
    Held,
    None,
}

fn expand_cached_tree(
    tree_cache: &BTreeMap<String, Option<Vec<crate::git::TreeEntry>>>,
    root_oid: &str,
) -> (BTreeMap<String, String>, bool) {
    let mut blobs = BTreeMap::new();
    let mut ok = true;
    let mut stack: Vec<(String, String)> = vec![(String::new(), root_oid.to_string())];
    while let Some((prefix, oid)) = stack.pop() {
        match tree_cache.get(&oid) {
            Some(Some(entries)) => {
                for entry in entries {
                    let path = if prefix.is_empty() {
                        entry.name.clone()
                    } else {
                        format!("{prefix}/{}", entry.name)
                    };
                    if entry.kind == "tree" {
                        stack.push((path, entry.oid.clone()));
                    } else if entry.kind == "blob" {
                        blobs.insert(path, entry.oid.clone());
                    } else {
                        ok = false;
                    }
                }
            }
            _ => ok = false,
        }
    }
    (blobs, ok)
}

#[derive(Clone)]
enum Node {
    Dir(BTreeMap<String, Node>),
    File(String),
}

fn insert_file(nodes: &mut BTreeMap<String, Node>, rel: &str, oid: String) {
    let parts: Vec<&str> = rel.split('/').collect();
    insert_file_parts(nodes, &parts, oid);
}

fn insert_file_parts(nodes: &mut BTreeMap<String, Node>, parts: &[&str], oid: String) {
    if parts.len() == 1 {
        nodes.insert(parts[0].to_string(), Node::File(oid));
        return;
    }
    let child = nodes
        .entry(parts[0].to_string())
        .or_insert_with(|| Node::Dir(BTreeMap::new()));
    if let Node::Dir(map) = child {
        insert_file_parts(map, &parts[1..], oid);
    }
}

fn plan_tree(
    nodes: &BTreeMap<String, Node>,
    known_oids: &std::collections::HashSet<String>,
    seen: &mut std::collections::HashSet<String>,
    pending_trees: &mut Vec<(String, crate::git::TreeSpec)>,
) -> String {
    let mut entries = Vec::with_capacity(nodes.len());
    for (name, node) in nodes {
        match node {
            Node::Dir(children) => {
                let oid = plan_tree(children, known_oids, seen, pending_trees);
                entries.push(("040000".into(), oid, name.clone()));
            }
            Node::File(oid) => entries.push(("100644".into(), oid.clone(), name.clone())),
        }
    }
    let oid = ids::git_tree_oid(&entries);
    if !known_oids.contains(&oid) && seen.insert(oid.clone()) {
        pending_trees.push((oid.clone(), entries));
    }
    oid
}

fn write_stage_chunk(dest: &Path, frame: &[u8]) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fsutil::ensure_dir(parent)?;
    }
    #[cfg(feature = "test-hooks")]
    if frame.len() > 64 {
        fsutil::write_atomic(dest, &frame[..64])?;
        crash::hit("partial_cas");
    }
    fsutil::write_atomic(dest, frame)?;
    Ok(())
}

fn write_stage_stream(
    src: &Path,
    dest: &Path,
    expected_sha: &str,
    expected_size: u64,
) -> Result<()> {
    if let Some(parent) = dest.parent() {
        fsutil::ensure_dir(parent)?;
    }
    #[cfg(feature = "test-hooks")]
    if expected_size > 4096 {
        use std::io::Read;
        let mut f = fs::File::open(src).map_err(|e| HistoryError::io(Stage::Capture, src, e))?;
        let mut head = [0u8; 4096];
        f.read_exact(&mut head).map_err(|_| changed_input())?;
        fsutil::write_atomic(dest, &head)?;
        crash::hit("partial_cas");
    }
    fsutil::copy_file_verified_atomic(src, dest, expected_sha, expected_size, Stage::Capture)
        .map_err(|e| {
            if e.code == ErrorCode::Corrupt {
                changed_input()
            } else {
                e
            }
        })
}

fn read_identity(root: &Path) -> Result<StoreIdentity> {
    let path = root.join("store.json");
    let bytes = fs::read(&path).map_err(|_| {
        HistoryError::new(
            ErrorCode::UnknownStore,
            Stage::Open,
            "保存領域の識別情報がないため初期化しません",
            false,
            &["正しい保存領域を指定する"],
        )
    })?;
    serde_json::from_slice(&bytes).map_err(|err| {
        HistoryError::new(
            ErrorCode::UnknownStore,
            Stage::Open,
            format!("保存領域の識別情報を読めません: {err}"),
            false,
            &["読み取り専用で維持する"],
        )
    })
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).map_err(|e| HistoryError::io(Stage::Recover, path, e))?;
    serde_json::from_slice(&bytes).map_err(|err| {
        HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Recover,
            format!("操作記録を読めません: {err}"),
            false,
            &["候補を保留する"],
        )
    })
}

fn missing_point(point_id: &str) -> HistoryError {
    HistoryError::new(
        ErrorCode::NotFound,
        Stage::Verify,
        "指定した時点がありません",
        false,
        &["一覧を再読込する"],
    )
    .with_target(point_id)
}

fn expected_stage_sets(files: &BTreeMap<String, FileMeta>) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut expected_files = BTreeSet::new();
    let mut expected_dirs = BTreeSet::new();
    for (rel, meta) in files {
        if meta.kind == "dir" {
            expected_dirs.insert(rel.clone());
        } else {
            expected_files.insert(rel.clone());
        }
        let mut prefix = String::new();
        let parts: Vec<&str> = rel.split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            expected_dirs.insert(prefix.clone());
        }
    }
    (expected_files, expected_dirs)
}

fn verify_no_link_components(stage_data: &Path, rel: &str) -> Result<()> {
    let mut cur = stage_data.to_path_buf();
    for part in rel.split('/') {
        cur.push(part);
        if fs::symlink_metadata(&cur).is_ok() && fsutil::is_link(&cur)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                format!("出力ステージの経路上にリンクを検出しました: {rel}"),
                false,
                &["出力を取り消してやり直す"],
            ));
        }
    }
    Ok(())
}

/// Exhaustively walk `stage_data` using `symlink_metadata` (never following links).
/// Rejects symlinks/junctions, stray files, and stray directories.
/// When `require_complete` is true, also requires exact equality with `expected_files` and `expected_dirs`.
fn audit_stage_tree(
    stage_data: &Path,
    expected_files: &BTreeSet<String>,
    expected_dirs: &BTreeSet<String>,
    require_complete: bool,
) -> Result<()> {
    let root_meta = fs::symlink_metadata(stage_data)
        .map_err(|e| HistoryError::io(Stage::Export, stage_data, e))?;
    if root_meta.file_type().is_symlink() || fsutil::is_link(stage_data)? || !root_meta.is_dir() {
        return Err(HistoryError::new(
            ErrorCode::PathRejected,
            Stage::Export,
            "出力ステージデータ領域がリンクまたは非ディレクトリです",
            false,
            &["出力を取り消してやり直す"],
        ));
    }
    let mut found_files = BTreeSet::new();
    let mut found_dirs = BTreeSet::new();
    walk_stage_audit(
        stage_data,
        stage_data,
        expected_files,
        expected_dirs,
        &mut found_files,
        &mut found_dirs,
    )?;
    if require_complete {
        if found_dirs != *expected_dirs {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Export,
                "出力ステージのディレクトリ構成が期待値と一致しません",
                false,
                &["出力を取り消してやり直す"],
            ));
        }
        if found_files != *expected_files {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Export,
                "出力ステージのファイル集合が期待値と一致しません",
                false,
                &["出力を取り消してやり直す"],
            ));
        }
    }
    Ok(())
}

fn walk_stage_audit(
    root: &Path,
    dir: &Path,
    expected_files: &BTreeSet<String>,
    expected_dirs: &BTreeSet<String>,
    found_files: &mut BTreeSet<String>,
    found_dirs: &mut BTreeSet<String>,
) -> Result<()> {
    for entry in fs::read_dir(dir).map_err(|e| HistoryError::io(Stage::Export, dir, e))? {
        let entry = entry.map_err(|e| HistoryError::io(Stage::Export, dir, e))?;
        let path = entry.path();
        let meta =
            fs::symlink_metadata(&path).map_err(|e| HistoryError::io(Stage::Export, &path, e))?;
        let rel = path
            .strip_prefix(root)
            .map_err(|_| {
                HistoryError::new(
                    ErrorCode::PathRejected,
                    Stage::Export,
                    "出力ステージ外へのパスを検出しました",
                    false,
                    &["出力を取り消してやり直す"],
                )
            })?
            .to_string_lossy()
            .replace('\\', "/");
        if meta.file_type().is_symlink() || fsutil::is_link(&path)? {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                format!("出力ステージ内にリンクまたはジャンクションを検出しました: {rel}"),
                false,
                &["出力を取り消してやり直す"],
            ));
        }
        if meta.is_dir() {
            if !expected_dirs.contains(&rel) {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Export,
                    format!("出力ステージ内に想定外のディレクトリを検出しました: {rel}"),
                    false,
                    &["出力を取り消してやり直す"],
                ));
            }
            found_dirs.insert(rel);
            walk_stage_audit(
                root,
                &path,
                expected_files,
                expected_dirs,
                found_files,
                found_dirs,
            )?;
        } else if meta.is_file() {
            if !expected_files.contains(&rel) {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Export,
                    format!("出力ステージ内に想定外のファイルを検出しました: {rel}"),
                    false,
                    &["出力を取り消してやり直す"],
                ));
            }
            found_files.insert(rel);
        } else {
            return Err(HistoryError::new(
                ErrorCode::PathRejected,
                Stage::Export,
                format!("出力ステージ内に不正なファイル種別を検出しました: {rel}"),
                false,
                &["出力を取り消してやり直す"],
            ));
        }
    }
    Ok(())
}

fn whole_chunk_manifest_key(whole_sha: &str, whole_size: u64, chunks: &[ChunkRef]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(whole_sha.as_bytes());
    hasher.update(b":");
    hasher.update(whole_size.to_le_bytes());
    for c in chunks {
        hasher.update(b"|");
        hasher.update(c.sha256.as_bytes());
        hasher.update(b":");
        hasher.update(c.size.to_le_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Reject stale editor data and preserve the LFS check on the original file.
fn check_overlay_base(
    input: &Path,
    entry: &walk::WalkEntry,
    before: &walk::FileFingerprintMeta,
    expected: &str,
) -> Result<bool> {
    use std::io::Read;
    if fsutil::is_link(input)? || !entry.abs.is_file() {
        return Err(changed_input());
    }
    verify_no_link_components(input, &entry.rel).map_err(|_| changed_input())?;
    let (sha, pointer) = if before.len <= 1024 {
        let mut bytes = Vec::new();
        fs::File::open(&entry.abs)
            .and_then(|file| file.take(1025).read_to_end(&mut bytes))
            .map_err(|_| changed_input())?;
        (ids::sha256_hex(&bytes), looks_like_lfs_pointer(&bytes))
    } else {
        (
            ids::sha256_file(&entry.abs).map_err(|_| changed_input())?.0,
            false,
        )
    };
    let after = fs::metadata(&entry.abs).map_err(|_| changed_input())?;
    if sha != expected || *before != file_fingerprint_meta(&after) {
        return Err(changed_input());
    }
    Ok(pointer)
}

/// Expiry is part of the new catalog commit and uses the existing tombstone
/// format. Historical refs and shared objects remain intact. Generations are
/// allocated under the store lock and do not depend on the system clock.
fn expire_working_backups(state: &mut CatalogState) {
    const KEEP: usize = 5;
    let mut candidates: Vec<_> = state
        .live
        .iter()
        .filter(|(_, p)| p.reason == CaptureReason::WorkingBackup.as_str() && !p.protected)
        .map(|(id, p)| (p.created_generation, id.clone()))
        .collect();
    if candidates.len() <= KEEP {
        return;
    }
    candidates.sort_unstable();
    if candidates[0].0 == 0
        || candidates.last().unwrap().0 > state.generation
        || candidates.windows(2).any(|pair| pair[0].0 == pair[1].0)
        || candidates.iter().any(|(_, id)| state.dead.contains_key(id))
    {
        return;
    }
    for (_, id) in candidates.iter().rev().skip(KEEP) {
        let point = state.live.remove(id).unwrap();
        state.dead.insert(
            id.clone(),
            DeadPoint {
                op_id: point.op_id,
                content_id: point.content_id,
                files_tree: point.files_tree,
                meta_tree: point.meta_tree,
                delete_op_id: format!("expiry-{id}"),
                delete_generation: state.generation,
            },
        );
    }
}

fn changed_input() -> HistoryError {
    HistoryError::new(
        ErrorCode::Conflict,
        Stage::Capture,
        "取得中に入力が変化したため確定しません",
        true,
        &["入力が静止してから再保存する"],
    )
}
