use crate::error::{ErrorCode, HistoryError, Result, Stage};
use crate::git::Git;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const CATALOG_REF: &str = "refs/libmanor/catalog";
pub const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CatalogState {
    pub format: u32,
    pub generation: u64,
    pub live: BTreeMap<String, LivePoint>,
    pub dead: BTreeMap<String, DeadPoint>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LivePoint {
    pub op_id: String,
    pub content_id: String,
    pub files_tree: String,
    pub meta_tree: String,
    pub protected: bool,
    pub reason: String,
    pub captured_at: String,
    #[serde(default)]
    pub created_generation: u64,
    #[serde(default)]
    pub recovered_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeadPoint {
    pub op_id: String,
    pub content_id: String,
    pub files_tree: String,
    pub meta_tree: String,
    pub delete_op_id: String,
    pub delete_generation: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChunkRef {
    pub sha256: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileMeta {
    pub kind: String,
    pub size: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunks: Option<Vec<ChunkRef>>,
}

impl CatalogState {
    pub fn empty() -> Self {
        Self {
            format: FORMAT_VERSION,
            generation: 0,
            live: BTreeMap::new(),
            dead: BTreeMap::new(),
        }
    }
}

pub fn generation_ref(generation: u64) -> String {
    format!("refs/libmanor/generations/{generation:08}")
}

pub fn pending_ref(op_id: &str) -> String {
    format!("refs/libmanor/pending/{op_id}")
}

pub fn quarantine_ref(op_id: &str) -> String {
    format!("refs/libmanor/quarantine/{op_id}")
}

pub fn read_catalog(git: &Git) -> Result<Option<(String, CatalogState)>> {
    let Some(oid) = git.get_ref(CATALOG_REF)? else {
        return Ok(None);
    };
    Ok(Some((oid.clone(), read_state(git, &oid)?)))
}

pub fn read_state(git: &Git, commit: &str) -> Result<CatalogState> {
    let bytes = git.cat_blob(&format!("{commit}:STATE")).map_err(|_| {
        HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Open,
            "カタログに STATE がありません",
            false,
            &["正本を検査する"],
        )
    })?;
    let parsed: CatalogState = serde_json::from_slice(&bytes).map_err(|err| {
        HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Open,
            format!("カタログ STATE を読めません: {err}"),
            false,
            &["正本を検査する"],
        )
    })?;
    if parsed.format != FORMAT_VERSION {
        return Err(HistoryError::new(
            ErrorCode::UnsupportedFormat,
            Stage::Open,
            format!("未対応の形式版です: {}", parsed.format),
            false,
            &["読み取り専用で維持する"],
        ));
    }
    Ok(parsed)
}

pub fn write_catalog_commit(git: &Git, state: &CatalogState) -> Result<String> {
    write_catalog_commit_with_extras(git, state, &[], &[])
}

/// Batch-write optional extra file/meta blobs and post-order trees TOGETHER with catalog blobs/trees
/// into ONE `batch_hash_blobs` + ONE `batch_mktree` + ONE `commit_tree` call, eliminating 2 Git spawns
/// on every capture that adds or edits files.
pub fn write_catalog_commit_with_extras(
    git: &Git,
    state: &CatalogState,
    extra_blobs: &[(&String, &[u8])],
    extra_trees: &[(String, crate::git::TreeSpec)],
) -> Result<String> {
    let state_bytes = serde_json::to_vec(state).map_err(|err| {
        HistoryError::new(
            ErrorCode::Io,
            Stage::Publish,
            format!("カタログを書けません: {err}"),
            true,
            &["再試行"],
        )
    })?;
    let format_bytes = FORMAT_VERSION.to_string().into_bytes();

    // Batch all extra file/meta blobs + format/state/manifest/tombstone blobs into ONE Git call.
    let mut catalog_payloads: Vec<Vec<u8>> =
        Vec::with_capacity(2 + state.live.len() + state.dead.len());
    catalog_payloads.push(format_bytes);
    catalog_payloads.push(state_bytes);
    let live_items: Vec<(&String, &LivePoint)> = state.live.iter().collect();
    for (_, point) in &live_items {
        catalog_payloads.push(serde_json::to_vec(point).unwrap());
    }
    let dead_items: Vec<(&String, &DeadPoint)> = state.dead.iter().collect();
    for (_, point) in &dead_items {
        catalog_payloads.push(serde_json::to_vec(point).unwrap());
    }

    let mut payload_refs: Vec<&[u8]> =
        Vec::with_capacity(extra_blobs.len() + catalog_payloads.len());
    for (_, bytes) in extra_blobs {
        payload_refs.push(bytes);
    }
    for bytes in &catalog_payloads {
        payload_refs.push(bytes.as_slice());
    }
    let all_blob_oids = git.batch_hash_blobs(&payload_refs)?;

    // Verify extra file/meta blob OIDs match in-process precomputed OIDs.
    for ((exp, _), got) in extra_blobs.iter().zip(all_blob_oids.iter()) {
        if *exp != got {
            return Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Capture,
                format!("Git blob OID 不一致: expected {exp}, got {got}"),
                true,
                &["再試行"],
            ));
        }
    }
    let blob_oids = &all_blob_oids[extra_blobs.len()..];

    let format_oid = blob_oids[0].clone();
    let state_oid = blob_oids[1].clone();
    // Build all extra post-order trees + catalog trees in ONE `batch_mktree` call.
    let mut tree_specs: Vec<Vec<(String, String, String)>> =
        Vec::with_capacity(extra_trees.len() + live_items.len() + dead_items.len() + 3);
    for (_, entries) in extra_trees {
        tree_specs.push(entries.clone());
    }
    let mut live_entries = Vec::with_capacity(live_items.len() + dead_items.len());
    for (idx, (point_id, point)) in live_items.iter().enumerate() {
        let manifest_oid = blob_oids[2 + idx].clone();
        let pt_entries = vec![
            ("100644".into(), manifest_oid, "manifest".into()),
            ("040000".into(), point.files_tree.clone(), "files".into()),
            ("040000".into(), point.meta_tree.clone(), "meta".into()),
        ];
        let pt_oid = crate::ids::git_tree_oid(&pt_entries);
        tree_specs.push(pt_entries);
        live_entries.push(("040000".into(), pt_oid, (*point_id).clone()));
    }
    let mut dead_entries = Vec::with_capacity(dead_items.len());
    for (idx, (point_id, point)) in dead_items.iter().enumerate() {
        let tomb_oid = blob_oids[2 + live_items.len() + idx].clone();
        let pt_entries = vec![
            ("100644".into(), tomb_oid.clone(), "tombstone".into()),
            ("040000".into(), point.files_tree.clone(), "files".into()),
            ("040000".into(), point.meta_tree.clone(), "meta".into()),
        ];
        let pt_oid = crate::ids::git_tree_oid(&pt_entries);
        tree_specs.push(pt_entries);
        dead_entries.push(("100644".into(), tomb_oid, (*point_id).clone()));
        live_entries.push(("040000".into(), pt_oid, format!("dead-{point_id}")));
    }
    let live_tree_oid = crate::ids::git_tree_oid(&live_entries);
    let dead_tree_oid = crate::ids::git_tree_oid(&dead_entries);
    tree_specs.push(live_entries);
    tree_specs.push(dead_entries);
    tree_specs.push(vec![
        ("100644".into(), format_oid, "FORMAT".into()),
        ("100644".into(), state_oid, "STATE".into()),
        ("040000".into(), live_tree_oid, "live".into()),
        ("040000".into(), dead_tree_oid, "dead".into()),
    ]);
    let tree_oids = git.batch_mktree(&tree_specs)?;
    for ((exp, _), got) in extra_trees.iter().zip(tree_oids.iter()) {
        if exp != got {
            return Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Capture,
                format!("Git tree OID 不一致: expected {exp}, got {got}"),
                true,
                &["再試行"],
            ));
        }
    }
    let root = tree_oids.last().cloned().unwrap();
    git.commit_tree(&root, "local catalog")
}

pub fn content_id(files_tree: &str, meta_tree: &str) -> String {
    crate::ids::sha256_hex(format!("{files_tree}:{meta_tree}").as_bytes())
}
