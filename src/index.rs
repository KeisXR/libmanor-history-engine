use crate::catalog::CatalogState;
use crate::crash;
use crate::error::{ErrorCode, HistoryError, Result, Stage};
use crate::git::Git;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const INDEX_SCHEMA: i64 = 1;
pub const DEFAULT_MAX_RETAINED_OLD_INDEXES: usize = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VerifiedIndexMarker {
    store_id: String,
    generation: u64,
    schema: i64,
}

pub struct IndexPaths {
    pub root: PathBuf,
}

impl IndexPaths {
    pub fn new(store: &Path) -> Self {
        Self {
            root: store.join("index"),
        }
    }

    pub fn current_file(&self) -> PathBuf {
        self.root.join("CURRENT")
    }

    pub fn current_gen_name(&self) -> Result<Option<String>> {
        let current = self.current_file();
        if !current.exists() {
            return Ok(None);
        }
        let name = fs::read_to_string(&current)
            .map_err(|e| HistoryError::io(Stage::Index, &current, e))?
            .trim()
            .to_string();
        if name.is_empty() {
            return Ok(None);
        }
        Ok(Some(name))
    }

    pub fn current_db(&self) -> Result<Option<PathBuf>> {
        Ok(self
            .current_gen_name()?
            .map(|name| self.root.join(name).join("history.sqlite")))
    }
}

pub fn rebuild(
    store: &Path,
    store_id: &str,
    git: &Git,
    catalog_oid: &str,
    state: &CatalogState,
    crash_prefix: bool,
    max_retained_old: usize,
) -> Result<PathBuf> {
    if crash::inject("index_unwritable") {
        return Err(HistoryError::new(
            ErrorCode::Io,
            Stage::Index,
            "索引を書き込めません",
            true,
            &["正本から直接救出する", "別領域で再構築する"],
        ));
    }
    let paths = IndexPaths::new(store);
    crate::fsutil::ensure_dir(&paths.root)?;
    let gen_name = format!("gen-{:08}-{}", state.generation, crate::ids::random_id()?);
    let gen_dir = paths.root.join(&gen_name);
    crate::fsutil::ensure_dir(&gen_dir)?;
    let db_path = gen_dir.join("history.sqlite");
    {
        let conn = open_db(&db_path)?;
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             PRAGMA synchronous=FULL;
             PRAGMA journal_mode=WAL;
             CREATE TABLE index_state(
               store_id TEXT NOT NULL,
               schema INTEGER NOT NULL,
               catalog_oid TEXT NOT NULL,
               generation INTEGER NOT NULL,
               point_count INTEGER NOT NULL
             );
             CREATE TABLE points(
               point_id TEXT PRIMARY KEY,
               op_id TEXT NOT NULL,
               content_id TEXT NOT NULL,
               protected INTEGER NOT NULL,
               reason TEXT NOT NULL,
               captured_at TEXT NOT NULL,
               created_generation INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE point_roots(
               point_id TEXT PRIMARY KEY,
               files_tree TEXT NOT NULL,
               meta_tree TEXT NOT NULL
             );
             CREATE TABLE tree_entries(
               tree_oid TEXT NOT NULL,
               name TEXT NOT NULL,
               kind TEXT NOT NULL,
               child_oid TEXT NOT NULL,
               PRIMARY KEY(tree_oid, name)
             );",
        )
        .map_err(sqlite_err)?;
        let tx = conn.unchecked_transaction().map_err(sqlite_err)?;
        if crash_prefix {
            crash::hit("sqlite_begin");
        }
        tx.execute(
            "INSERT INTO index_state(store_id, schema, catalog_oid, generation, point_count)
             VALUES(?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                store_id,
                INDEX_SCHEMA,
                catalog_oid,
                state.generation as i64,
                state.live.len() as i64
            ],
        )
        .map_err(sqlite_err)?;
        let mut roots = Vec::new();
        for (point_id, point) in &state.live {
            tx.execute(
                "INSERT INTO points(point_id, op_id, content_id, protected, reason, captured_at, created_generation)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    point_id,
                    point.op_id,
                    point.content_id,
                    point.protected as i64,
                    point.reason,
                    point.captured_at,
                    point.created_generation as i64
                ],
            )
            .map_err(sqlite_err)?;
            tx.execute(
                "INSERT INTO point_roots(point_id, files_tree, meta_tree) VALUES(?1, ?2, ?3)",
                rusqlite::params![point_id, point.files_tree, point.meta_tree],
            )
            .map_err(sqlite_err)?;
            roots.push(point.files_tree.clone());
            roots.push(point.meta_tree.clone());
        }
        index_trees_batched(git, &tx, &roots)?;
        tx.commit().map_err(sqlite_err)?;
        if crash_prefix {
            crash::hit("sqlite_committed");
        }
        let check: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(sqlite_err)?;
        if check != "ok" {
            return Err(HistoryError::new(
                ErrorCode::Sqlite,
                Stage::Index,
                "新しい索引の構造検査に失敗しました",
                true,
                &["再構築する"],
            ));
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(sqlite_err)?;
    }
    let marker = VerifiedIndexMarker {
        store_id: store_id.to_string(),
        generation: state.generation,
        schema: INDEX_SCHEMA,
    };
    crate::fsutil::write_atomic(
        &gen_dir.join("verified.json"),
        &serde_json::to_vec(&marker).unwrap(),
    )?;
    crate::fsutil::write_atomic(&paths.current_file(), gen_name.as_bytes())?;
    if crash_prefix {
        crash::hit("indexed");
    }
    prune_old_verified_generations(&paths, store_id, &gen_name, max_retained_old);
    Ok(db_path)
}

/// Apply an incremental delta to the active verified index when its base matches `expected_old_oid`.
/// Falls back to a full `rebuild` if the active index is missing, stale, or inconsistent.
#[allow(clippy::too_many_arguments)]
pub fn update_incremental(
    store: &Path,
    store_id: &str,
    git: &Git,
    expected_old_oid: Option<&str>,
    new_catalog_oid: &str,
    state: &CatalogState,
    crash_prefix: bool,
    max_retained_old: usize,
) -> Result<PathBuf> {
    update_incremental_with_trees(
        store,
        store_id,
        git,
        expected_old_oid,
        new_catalog_oid,
        state,
        crash_prefix,
        max_retained_old,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn update_incremental_with_trees(
    store: &Path,
    store_id: &str,
    git: &Git,
    expected_old_oid: Option<&str>,
    new_catalog_oid: &str,
    state: &CatalogState,
    crash_prefix: bool,
    max_retained_old: usize,
    preloaded_trees: Option<&BTreeMap<String, crate::git::TreeSpec>>,
) -> Result<PathBuf> {
    if crash::inject("index_unwritable") {
        return Err(HistoryError::new(
            ErrorCode::Io,
            Stage::Index,
            "索引を書き込めません",
            true,
            &["正本から直接救出する", "別領域で再構築する"],
        ));
    }
    let paths = IndexPaths::new(store);
    let Some(old_oid) = expected_old_oid else {
        return rebuild(
            store,
            store_id,
            git,
            new_catalog_oid,
            state,
            crash_prefix,
            max_retained_old,
        );
    };
    let Some(db_path) = paths.current_db()? else {
        return rebuild(
            store,
            store_id,
            git,
            new_catalog_oid,
            state,
            crash_prefix,
            max_retained_old,
        );
    };
    if !db_path.exists() {
        return rebuild(
            store,
            store_id,
            git,
            new_catalog_oid,
            state,
            crash_prefix,
            max_retained_old,
        );
    }

    let can_incremental = (|| -> std::result::Result<bool, rusqlite::Error> {
        let conn = Connection::open(&db_path)?;
        let quick: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if quick != "ok" {
            return Ok(false);
        }
        let header: Option<(String, i64, String)> = conn
            .query_row(
                "SELECT store_id, schema, catalog_oid FROM index_state LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        Ok(matches!(
            header,
            Some((sid, schema, oid)) if sid == store_id && schema == INDEX_SCHEMA && oid == old_oid
        ))
    })()
    .unwrap_or(false);

    if !can_incremental {
        return rebuild(
            store,
            store_id,
            git,
            new_catalog_oid,
            state,
            crash_prefix,
            max_retained_old,
        );
    }

    {
        let conn = open_db(&db_path)?;
        conn.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL; PRAGMA journal_mode=WAL;",
        )
        .map_err(sqlite_err)?;
        let tx = conn.unchecked_transaction().map_err(sqlite_err)?;
        if crash_prefix {
            crash::hit("sqlite_begin");
        }

        // Load existing points in DB to compute exact delta.
        let existing_ids: BTreeSet<String> = {
            let mut stmt = tx
                .prepare("SELECT point_id FROM points")
                .map_err(sqlite_err)?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(sqlite_err)?;
            let mut set = BTreeSet::new();
            for r in rows {
                set.insert(r.map_err(sqlite_err)?);
            }
            set
        };

        // Remove deleted points.
        for id in &existing_ids {
            if !state.live.contains_key(id) {
                tx.execute("DELETE FROM points WHERE point_id=?1", [id])
                    .map_err(sqlite_err)?;
                tx.execute("DELETE FROM point_roots WHERE point_id=?1", [id])
                    .map_err(sqlite_err)?;
            }
        }

        // Insert new points or update metadata of existing points.
        let mut new_roots = Vec::new();
        for (point_id, point) in &state.live {
            if existing_ids.contains(point_id) {
                tx.execute(
                    "UPDATE points SET op_id=?2, content_id=?3, protected=?4, reason=?5, captured_at=?6, created_generation=?7
                     WHERE point_id=?1",
                    rusqlite::params![
                        point_id,
                        point.op_id,
                        point.content_id,
                        point.protected as i64,
                        point.reason,
                        point.captured_at,
                        point.created_generation as i64
                    ],
                )
                .map_err(sqlite_err)?;
                tx.execute(
                    "UPDATE point_roots SET files_tree=?2, meta_tree=?3 WHERE point_id=?1",
                    rusqlite::params![point_id, point.files_tree, point.meta_tree],
                )
                .map_err(sqlite_err)?;
            } else {
                tx.execute(
                    "INSERT INTO points(point_id, op_id, content_id, protected, reason, captured_at, created_generation)
                     VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        point_id,
                        point.op_id,
                        point.content_id,
                        point.protected as i64,
                        point.reason,
                        point.captured_at,
                        point.created_generation as i64
                    ],
                )
                .map_err(sqlite_err)?;
                tx.execute(
                    "INSERT INTO point_roots(point_id, files_tree, meta_tree) VALUES(?1, ?2, ?3)",
                    rusqlite::params![point_id, point.files_tree, point.meta_tree],
                )
                .map_err(sqlite_err)?;
                new_roots.push(point.files_tree.clone());
                new_roots.push(point.meta_tree.clone());
            }
        }

        if !new_roots.is_empty() {
            index_missing_trees_batched(git, &tx, &new_roots, preloaded_trees)?;
        }

        tx.execute(
            "UPDATE index_state SET catalog_oid=?1, generation=?2, point_count=?3",
            rusqlite::params![
                new_catalog_oid,
                state.generation as i64,
                state.live.len() as i64
            ],
        )
        .map_err(sqlite_err)?;

        tx.commit().map_err(sqlite_err)?;
        if crash_prefix {
            crash::hit("sqlite_committed");
        }
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(sqlite_err)?;
    }
    if crash_prefix {
        crash::hit("indexed");
    }
    Ok(db_path)
}

pub fn index_matches(
    store: &Path,
    store_id: &str,
    git: &Git,
    catalog_oid: &str,
    state: &CatalogState,
) -> Result<bool> {
    let paths = IndexPaths::new(store);
    let Some(db) = paths.current_db()? else {
        return Ok(false);
    };
    if !db.exists() {
        return Ok(false);
    }
    // Empty 0-byte file or unreadable DB must return Ok(false) so recover rebuilds cleanly.
    if fs::metadata(&db).map(|m| m.len()).unwrap_or(0) == 0 {
        return Ok(false);
    }
    let conn = match Connection::open(&db) {
        Ok(conn) => conn,
        Err(_) => return Ok(false),
    };
    let quick: String = match conn.query_row("PRAGMA quick_check", [], |row| row.get(0)) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };
    if quick != "ok" {
        return Ok(false);
    }

    // Validate index_state, points, point_roots, and tree_entries. Any schema/corrupt SQLite error
    // returns Ok(false) so recovery rebuilds cleanly.
    match check_db_contents(&conn, store_id, git, catalog_oid, state) {
        Ok(matched) => Ok(matched),
        Err(CheckError::Sqlite) => Ok(false),
        Err(CheckError::History(e)) => Err(e),
    }
}

enum CheckError {
    Sqlite,
    History(HistoryError),
}

impl From<rusqlite::Error> for CheckError {
    fn from(_err: rusqlite::Error) -> Self {
        Self::Sqlite
    }
}

impl From<HistoryError> for CheckError {
    fn from(err: HistoryError) -> Self {
        Self::History(err)
    }
}

fn check_db_contents(
    conn: &Connection,
    store_id: &str,
    git: &Git,
    catalog_oid: &str,
    state: &CatalogState,
) -> std::result::Result<bool, CheckError> {
    let state_rows: Vec<(String, i64, String, i64, i64)> = {
        let mut stmt = conn.prepare(
            "SELECT store_id, schema, catalog_oid, generation, point_count FROM index_state",
        )?;
        let iter = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in iter {
            out.push(r?);
        }
        out
    };
    if state_rows.len() != 1 {
        return Ok(false);
    }
    let (got_store, schema, oid, generation, count) = &state_rows[0];
    if got_store != store_id
        || *schema != INDEX_SCHEMA
        || oid != catalog_oid
        || *generation != state.generation as i64
        || *count != state.live.len() as i64
    {
        return Ok(false);
    }

    // 1. Validate ALL columns of points.
    let mut found_points = BTreeMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT point_id, op_id, content_id, protected, reason, captured_at, created_generation FROM points",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            let (id, op, content, protected, reason, captured_at, created_gen) = row?;
            found_points.insert(
                id,
                (
                    op,
                    content,
                    protected != 0,
                    reason,
                    captured_at,
                    created_gen,
                ),
            );
        }
    }
    if found_points.len() != state.live.len() {
        return Ok(false);
    }
    for (id, point) in &state.live {
        match found_points.get(id) {
            Some((op, content, protected, reason, captured_at, created_gen))
                if op == &point.op_id
                    && content == &point.content_id
                    && *protected == point.protected
                    && reason == &point.reason
                    && captured_at == &point.captured_at
                    && *created_gen == point.created_generation as i64 => {}
            _ => return Ok(false),
        }
    }

    // 2. Validate point_roots.
    let mut found_roots = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT point_id, files_tree, meta_tree FROM point_roots")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (id, files_tree, meta_tree) = row?;
            found_roots.insert(id, (files_tree, meta_tree));
        }
    }
    if found_roots.len() != state.live.len() {
        return Ok(false);
    }
    let mut root_trees = Vec::new();
    for (id, point) in &state.live {
        match found_roots.get(id) {
            Some((ft, mt)) if ft == &point.files_tree && mt == &point.meta_tree => {
                root_trees.push(point.files_tree.clone());
                root_trees.push(point.meta_tree.clone());
            }
            _ => return Ok(false),
        }
    }

    // 3. Validate tree_entries for all reachable unique trees against Git.
    let expected_trees = collect_git_trees(git, &root_trees)?;
    let mut stmt = conn.prepare(
        "SELECT name, kind, child_oid FROM tree_entries WHERE tree_oid=?1 ORDER BY name",
    )?;
    for (tree_oid, expected_entries) in expected_trees {
        let mut got_entries: Vec<(String, String, String)> = Vec::new();
        let rows = stmt.query_map([&tree_oid], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for r in rows {
            got_entries.push(r?);
        }
        let mut exp: Vec<(String, String, String)> = expected_entries
            .into_iter()
            .map(|e| (e.name, e.kind, e.oid))
            .collect();
        exp.sort_by(|a, b| a.0.cmp(&b.0));
        if got_entries != exp {
            return Ok(false);
        }
    }

    Ok(true)
}

fn collect_git_trees(
    git: &Git,
    roots: &[String],
) -> Result<BTreeMap<String, Vec<crate::git::TreeEntry>>> {
    Ok(git
        .read_tree_closure(roots)?
        .into_iter()
        .filter_map(|(oid, entries)| entries.map(|e| (oid, e)))
        .collect())
}

fn index_trees_batched(git: &Git, tx: &rusqlite::Transaction<'_>, roots: &[String]) -> Result<()> {
    let trees = collect_git_trees(git, roots)?;
    let mut stmt = tx
        .prepare(
            "INSERT OR IGNORE INTO tree_entries(tree_oid, name, kind, child_oid) VALUES(?1, ?2, ?3, ?4)",
        )
        .map_err(sqlite_err)?;
    for (tree_oid, entries) in trees {
        for entry in entries {
            stmt.execute(rusqlite::params![
                tree_oid, entry.name, entry.kind, entry.oid
            ])
            .map_err(sqlite_err)?;
        }
    }
    Ok(())
}

/// Insert only trees that are not yet present in `tree_entries`.
/// Uses `preloaded_trees` (already verified via `batch_mktree` in the same capture) with 0 Git spawns,
/// falling back to `git.batch_ls_trees` for any tree not preloaded.
fn index_missing_trees_batched(
    git: &Git,
    tx: &rusqlite::Transaction<'_>,
    roots: &[String],
    preloaded_trees: Option<&BTreeMap<String, crate::git::TreeSpec>>,
) -> Result<()> {
    let mut exists_stmt = tx
        .prepare("SELECT 1 FROM tree_entries WHERE tree_oid=?1 LIMIT 1")
        .map_err(sqlite_err)?;
    let mut insert_stmt = tx
        .prepare(
            "INSERT OR IGNORE INTO tree_entries(tree_oid, name, kind, child_oid) VALUES(?1, ?2, ?3, ?4)",
        )
        .map_err(sqlite_err)?;

    let mut seen = BTreeSet::new();
    let mut frontier = Vec::new();
    for r in roots {
        if seen.insert(r.clone()) {
            let already: Option<i64> = exists_stmt
                .query_row([r], |row| row.get(0))
                .optional()
                .map_err(sqlite_err)?;
            if already.is_none() {
                frontier.push(r.clone());
            }
        }
    }

    while !frontier.is_empty() {
        let mut need_git = Vec::new();
        let mut next = Vec::new();
        for tree_oid in frontier {
            if let Some(entries) = preloaded_trees.and_then(|m| m.get(&tree_oid)) {
                for (mode, child_oid, name) in entries {
                    let kind = if mode == "040000" || mode == "40000" {
                        "tree"
                    } else {
                        "blob"
                    };
                    insert_stmt
                        .execute(rusqlite::params![tree_oid, name, kind, child_oid])
                        .map_err(sqlite_err)?;
                    if kind == "tree" && seen.insert(child_oid.clone()) {
                        let already: Option<i64> = exists_stmt
                            .query_row([child_oid], |row| row.get(0))
                            .optional()
                            .map_err(sqlite_err)?;
                        if already.is_none() {
                            next.push(child_oid.clone());
                        }
                    }
                }
            } else {
                need_git.push(tree_oid);
            }
        }
        if !need_git.is_empty() {
            let batch = git.batch_ls_trees(&need_git)?;
            for (tree_oid, maybe_entries) in batch {
                if let Some(entries) = maybe_entries {
                    for entry in &entries {
                        insert_stmt
                            .execute(rusqlite::params![
                                tree_oid, entry.name, entry.kind, entry.oid
                            ])
                            .map_err(sqlite_err)?;
                        if entry.kind == "tree" && seen.insert(entry.oid.clone()) {
                            let already: Option<i64> = exists_stmt
                                .query_row([&entry.oid], |row| row.get(0))
                                .optional()
                                .map_err(sqlite_err)?;
                            if already.is_none() {
                                next.push(entry.oid.clone());
                            }
                        }
                    }
                }
            }
        }
        frontier = next;
    }
    Ok(())
}

/// Prune old verified index generations beyond `max_retained_old`.
/// Never removes the current generation or unverified/corrupt directories (preserved for investigation).
fn prune_old_verified_generations(
    paths: &IndexPaths,
    store_id: &str,
    current_name: &str,
    max_retained_old: usize,
) {
    let Ok(entries) = fs::read_dir(&paths.root) else {
        return;
    };
    let mut verified_old: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == current_name {
            continue;
        }
        let marker_path = path.join("verified.json");
        let Ok(bytes) = fs::read(&marker_path) else {
            continue;
        };
        let Ok(marker) = serde_json::from_slice::<VerifiedIndexMarker>(&bytes) else {
            continue;
        };
        if marker.store_id != store_id {
            continue;
        }
        // Only prune if its SQLite still passes quick_check (preserve corrupt DBs for investigation).
        let db = path.join("history.sqlite");
        let healthy = db.exists()
            && Connection::open(&db)
                .and_then(|c| c.query_row("PRAGMA quick_check", [], |r| r.get::<_, String>(0)))
                .map(|s| s == "ok")
                .unwrap_or(false);
        if healthy {
            verified_old.push((marker.generation, name, path));
        }
    }
    // Keep newest `max_retained_old` verified old generations.
    verified_old.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (_, _, dir) in verified_old.into_iter().skip(max_retained_old) {
        let _ = fs::remove_dir_all(dir);
    }
}

/// Load the set of Git object IDs (trees and child blobs/trees) already indexed for the current catalog.
/// Returns empty set if index is missing or doesn't match `expected_catalog_oid`.
pub fn load_known_oids(
    store: &Path,
    store_id: &str,
    expected_catalog_oid: &str,
) -> std::collections::HashSet<String> {
    let mut oids = std::collections::HashSet::new();
    let Ok(Some(db)) = IndexPaths::new(store).current_db() else {
        return oids;
    };
    if !db.exists() {
        return oids;
    }
    let Ok(conn) = Connection::open(&db) else {
        return oids;
    };
    let header_ok = conn
        .query_row(
            "SELECT store_id, schema, catalog_oid FROM index_state LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
        .is_some_and(|(sid, schema, oid)| {
            sid == store_id && schema == INDEX_SCHEMA && oid == expected_catalog_oid
        });
    if !header_ok {
        return oids;
    }
    if let Ok(mut stmt) = conn.prepare("SELECT tree_oid, child_oid FROM tree_entries") {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for r in rows.flatten() {
                oids.insert(r.0);
                oids.insert(r.1);
            }
        }
    }
    oids
}

pub fn lookup_path(store: &Path, point_id: &str, rel: &str) -> Result<Option<String>> {
    let paths = IndexPaths::new(store);
    let Some(db) = paths.current_db()? else {
        return Ok(None);
    };
    let conn = Connection::open(&db).map_err(sqlite_err)?;
    let files_tree: String = conn
        .query_row(
            "SELECT files_tree FROM point_roots WHERE point_id=?1",
            [point_id],
            |row| row.get(0),
        )
        .map_err(sqlite_err)?;
    let mut current = files_tree;
    let parts: Vec<&str> = rel.split('/').collect();
    for (i, part) in parts.iter().enumerate() {
        let child: Option<(String, String)> = conn
            .query_row(
                "SELECT child_oid, kind FROM tree_entries WHERE tree_oid=?1 AND name=?2",
                rusqlite::params![current, part],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sqlite_err)?;
        let Some((oid, kind)) = child else {
            return Ok(None);
        };
        if i + 1 == parts.len() {
            return Ok(Some(oid));
        }
        if kind != "tree" {
            return Ok(None);
        }
        current = oid;
    }
    Ok(None)
}

pub fn tree_entry_count(store: &Path) -> Result<i64> {
    let paths = IndexPaths::new(store);
    let Some(db) = paths.current_db()? else {
        return Ok(0);
    };
    let conn = Connection::open(db).map_err(sqlite_err)?;
    conn.query_row("SELECT COUNT(*) FROM tree_entries", [], |row| row.get(0))
        .map_err(sqlite_err)
}

pub fn distinct_tree_count(store: &Path) -> Result<i64> {
    let paths = IndexPaths::new(store);
    let Some(db) = paths.current_db()? else {
        return Ok(0);
    };
    let conn = Connection::open(db).map_err(sqlite_err)?;
    conn.query_row(
        "SELECT COUNT(DISTINCT tree_oid) FROM tree_entries",
        [],
        |row| row.get(0),
    )
    .map_err(sqlite_err)
}

fn open_db(path: &Path) -> Result<Connection> {
    Connection::open(path).map_err(sqlite_err)
}

fn sqlite_err(err: rusqlite::Error) -> HistoryError {
    HistoryError::new(
        ErrorCode::Sqlite,
        Stage::Index,
        format!("索引を扱えません: {err}"),
        true,
        &["正本から索引を再構築する"],
    )
}
