use crate::error::{ErrorCode, HistoryError, Result, Stage};
use crate::git::Git;
use crate::ids::git_blob_oid;
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ScaleReport {
    pub points: usize,
    pub distinct_trees: usize,
    pub entries: i64,
    pub sqlite_bytes: u64,
    pub first_ms: u128,
    pub add_ms: u128,
    pub rebuild_ms: u128,
    pub changed_paths_at_last: usize,
}

/// Tree-index measurement used by the separate X08 command.
/// It builds the same cumulative 100 x 1,000 synthetic trees as `reference/tree_index_probe.py`.
/// Note: this uses dedicated `points` / `entries` tables (TEXT OIDs, `PRAGMA synchronous=FULL`)
/// separate from the full `Store::capture` filesystem pipeline.
pub fn run_tree_index(root: &Path) -> Result<ScaleReport> {
    run_tree_index_dims(root, 100, 1000, 300)
}

pub fn run_tree_index_dims(
    root: &Path,
    dirs: usize,
    files_per_dir: usize,
    points: usize,
) -> Result<ScaleReport> {
    crate::fsutil::ensure_dir(root)?;
    let git_exe = Git::discover(None)?;
    let git = Git::open(git_exe, root.join("repo.git"), root.join("git-home"));
    crate::fsutil::ensure_dir(&root.join("git-home"))?;
    git.init_bare()?;

    // Prepare all synthetic blobs in one batched Git call.
    let mut blob_data: Vec<Vec<u8>> = Vec::with_capacity(points);
    blob_data.push(b"unchanged".to_vec());
    for version in 1..points {
        blob_data.push(format!("version {version}").into_bytes());
    }
    let blob_refs: Vec<&[u8]> = blob_data.iter().map(Vec::as_slice).collect();
    let blob_oids = git.batch_hash_blobs(&blob_refs)?;
    let base = blob_oids[0].clone();

    let first_started = Instant::now();
    let mut leaf_entries: Vec<Vec<(String, String, String)>> = Vec::with_capacity(dirs);
    for dir in 0..dirs {
        let mut entries = Vec::with_capacity(files_per_dir);
        for file in 0..files_per_dir {
            entries.push((
                "100644".into(),
                base.clone(),
                format!("f{dir:03}-{file:04}.mat"),
            ));
        }
        leaf_entries.push(entries);
    }
    let mut leaves = git.batch_mktree(&leaf_entries)?;
    let mut top: Vec<(String, String, String)> = leaves
        .iter()
        .enumerate()
        .map(|(dir, leaf)| ("040000".into(), leaf.clone(), format!("d{dir:03}")))
        .collect();
    let initial_root = git.mktree(&top)?;
    let mut snapshots = Vec::with_capacity(points);
    snapshots.push(initial_root);
    let first_ms = first_started.elapsed().as_millis();

    let add_started = Instant::now();
    // Accumulate changes in each leaf directory (never resetting prior changes when revisiting a dir).
    // Build all updated leaf + root trees in a single post-order `batch_mktree` invocation.
    let mut batch_trees: Vec<Vec<(String, String, String)>> =
        Vec::with_capacity((points.saturating_sub(1)) * 2);
    for version in 1..points {
        let dir = version % dirs;
        let blob = blob_oids[version].clone();
        leaf_entries[dir][version].1 = blob;
        let leaf_oid = crate::ids::git_tree_oid(&leaf_entries[dir]);
        batch_trees.push(leaf_entries[dir].clone());
        leaves[dir] = leaf_oid.clone();
        top[dir].1 = leaf_oid;
        batch_trees.push(top.clone());
    }
    if !batch_trees.is_empty() {
        let written = git.batch_mktree(&batch_trees)?;
        for chunk in written.as_chunks::<2>().0 {
            snapshots.push(chunk[1].clone());
        }
    }
    let add_ms = add_started.elapsed().as_millis();

    let rebuild_started = Instant::now();
    let db_path = root.join("probe.sqlite");
    let (distinct, entries) = index_snapshots(&git, &db_path, &snapshots)?;
    let rebuild_ms = rebuild_started.elapsed().as_millis();

    // Independently verify expected OIDs at key snapshots.
    let expected_base = git_blob_oid(b"unchanged");
    let mut check_points = vec![0usize];
    if points > 1 {
        check_points.push(1);
    }
    if points > dirs {
        check_points.push(dirs);
    }
    if points > dirs + 1 {
        check_points.push(dirs + 1);
    }
    if points > 2 * dirs + 1 {
        check_points.push(2 * dirs + 1);
    }
    if points > 1 {
        check_points.push(points - 1);
    }
    check_points.sort_unstable();
    check_points.dedup();

    let conn = Connection::open(&db_path).map_err(sqlite_err)?;
    for &p in &check_points {
        // Check unmodified path in d001 (or d000 if dirs == 1)
        let unmod_dir = 1 % dirs;
        let unmod_file = files_per_dir - 1;
        verify_lookup(
            &conn,
            p,
            &format!("d{unmod_dir:03}"),
            &format!("f{unmod_dir:03}-{unmod_file:04}.mat"),
            &expected_base,
        )?;
        if p > 0 {
            let cur_dir = p % dirs;
            // Verify current change
            verify_lookup(
                &conn,
                p,
                &format!("d{cur_dir:03}"),
                &format!("f{cur_dir:03}-{p:04}.mat"),
                &git_blob_oid(format!("version {p}").as_bytes()),
            )?;
            // Verify all earlier changes in the SAME revisited directory are preserved!
            let mut earlier = p;
            while earlier > dirs {
                earlier -= dirs;
                verify_lookup(
                    &conn,
                    p,
                    &format!("d{cur_dir:03}"),
                    &format!("f{cur_dir:03}-{earlier:04}.mat"),
                    &git_blob_oid(format!("version {earlier}").as_bytes()),
                )?;
            }
        }
    }

    let changed_paths_at_last: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM points p
             JOIN entries d ON p.tree=d.tree
             JOIN entries f ON d.child=f.tree
             WHERE p.id=?1 AND f.child != ?2",
            rusqlite::params![(points - 1) as i64, expected_base],
            |row| row.get(0),
        )
        .map_err(sqlite_err)?;
    if changed_paths_at_last as usize != points - 1 {
        return Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!(
                "最終時点の変更件数が一致しません (expected {}, got {changed_paths_at_last})",
                points - 1
            ),
            false,
            &["生成規則を確認する"],
        ));
    }
    drop(conn);

    let sqlite_bytes = std::fs::metadata(&db_path)
        .map_err(|e| HistoryError::io(Stage::Index, &db_path, e))?
        .len();
    Ok(ScaleReport {
        points: snapshots.len(),
        distinct_trees: distinct,
        entries,
        sqlite_bytes,
        first_ms,
        add_ms,
        rebuild_ms,
        changed_paths_at_last: changed_paths_at_last as usize,
    })
}

fn index_snapshots(git: &Git, db_path: &Path, snapshots: &[String]) -> Result<(usize, i64)> {
    let mut conn = Connection::open(db_path).map_err(sqlite_err)?;
    conn.execute_batch(
        "PRAGMA synchronous=FULL;
         PRAGMA journal_mode=WAL;
         CREATE TABLE points(id INTEGER PRIMARY KEY, tree TEXT NOT NULL);
         CREATE TABLE entries(tree TEXT, name TEXT, child TEXT, dir INTEGER, PRIMARY KEY(tree, name));",
    )
    .map_err(sqlite_err)?;

    // Walk all unique trees breadth-first in batched `cat-file --batch` calls.
    let mut seen = BTreeSet::new();
    let mut frontier: Vec<String> = Vec::new();
    for t in snapshots {
        if seen.insert(t.clone()) {
            frontier.push(t.clone());
        }
    }
    let mut all_trees: BTreeMap<String, Vec<crate::git::TreeEntry>> = BTreeMap::new();
    while !frontier.is_empty() {
        let batch = git.batch_ls_trees(&frontier)?;
        let mut next = Vec::new();
        for (tree_oid, maybe_entries) in batch {
            let entries = maybe_entries.ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Index,
                    format!("ツリー {tree_oid} を読めません"),
                    false,
                    &["再実行する"],
                )
            })?;
            for entry in &entries {
                if entry.kind == "tree" && seen.insert(entry.oid.clone()) {
                    next.push(entry.oid.clone());
                }
            }
            all_trees.insert(tree_oid, entries);
        }
        frontier = next;
    }

    let tx = conn.transaction().map_err(sqlite_err)?;
    {
        let mut entry_stmt = tx
            .prepare_cached(
                "INSERT OR IGNORE INTO entries(tree, name, child, dir) VALUES(?1, ?2, ?3, ?4)",
            )
            .map_err(sqlite_err)?;
        for (tree_oid, entries) in &all_trees {
            for entry in entries {
                entry_stmt
                    .execute(rusqlite::params![
                        tree_oid,
                        entry.name,
                        entry.oid,
                        i64::from(entry.kind == "tree")
                    ])
                    .map_err(sqlite_err)?;
            }
        }
        let mut pt_stmt = tx
            .prepare_cached("INSERT INTO points(id, tree) VALUES(?1, ?2)")
            .map_err(sqlite_err)?;
        for (n, tree) in snapshots.iter().enumerate() {
            pt_stmt
                .execute(rusqlite::params![n as i64, tree])
                .map_err(sqlite_err)?;
        }
    }
    tx.commit().map_err(sqlite_err)?;
    let entries: i64 = conn
        .query_row("SELECT COUNT(*) FROM entries", [], |row| row.get(0))
        .map_err(sqlite_err)?;
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(sqlite_err)?;
    if check != "ok" {
        return Err(HistoryError::new(
            ErrorCode::Sqlite,
            Stage::Index,
            "大規模索引の構造検査に失敗しました",
            false,
            &["再実行する"],
        ));
    }
    conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .map_err(sqlite_err)?;
    Ok((seen.len(), entries))
}

fn verify_lookup(
    conn: &Connection,
    point: usize,
    dir: &str,
    file: &str,
    expected_oid: &str,
) -> Result<()> {
    let found: Option<String> = conn
        .query_row(
            "SELECT file.child FROM points p
             JOIN entries d ON p.tree=d.tree
             JOIN entries file ON d.child=file.tree
             WHERE p.id=?1 AND d.name=?2 AND file.name=?3",
            rusqlite::params![point as i64, dir, file],
            |row| row.get(0),
        )
        .ok();
    match found {
        Some(got) if got == expected_oid => Ok(()),
        Some(got) => Err(HistoryError::new(
            ErrorCode::Corrupt,
            Stage::Verify,
            format!(
                "大規模索引の時点 {point} {dir}/{file} の内容 ID が一致しません (expected {expected_oid}, got {got})"
            ),
            false,
            &["生成規則を確認する"],
        )),
        None => Err(HistoryError::new(
            ErrorCode::NotFound,
            Stage::Index,
            format!("大規模索引で時点 {point} の {dir}/{file} を引けません"),
            false,
            &["索引を再構築する"],
        )),
    }
}

fn sqlite_err(err: rusqlite::Error) -> HistoryError {
    HistoryError::new(
        ErrorCode::Sqlite,
        Stage::Index,
        format!("大規模索引を扱えません: {err}"),
        true,
        &["再実行する"],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x08_revisited_dir_preserves_prior_changes_small_scale() {
        let tmp = tempfile::tempdir().unwrap();
        let report = run_tree_index_dims(tmp.path(), 4, 20, 12).unwrap();
        assert_eq!(report.points, 12);
        assert_eq!(report.changed_paths_at_last, 11);
        // 4 initial leaves + 11 updated leaves + 12 roots = 27 distinct trees
        assert_eq!(report.distinct_trees, 27);
    }
}
