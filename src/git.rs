use crate::error::{ErrorCode, HistoryError, Result, Stage};
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

pub type RawGitObject = (String, Vec<u8>);
pub type BatchObjects = BTreeMap<String, Option<RawGitObject>>;
pub type TreeSpecEntry = (String, String, String);
pub type TreeSpec = Vec<TreeSpecEntry>;

#[derive(Clone, Debug)]
pub struct Git {
    exe: PathBuf,
    git_dir: PathBuf,
    home: PathBuf,
    spawns: Arc<AtomicU64>,
}

impl Git {
    pub fn discover(explicit: Option<&Path>) -> Result<PathBuf> {
        Self::discover_with_fallback(explicit, true)
    }

    pub fn discover_with_fallback(
        explicit: Option<&Path>,
        allow_system_fallback: bool,
    ) -> Result<PathBuf> {
        if let Some(path) = explicit {
            if path.is_file() {
                return Ok(path.to_path_buf());
            }
            return Err(HistoryError::new(
                ErrorCode::NotFound,
                Stage::Open,
                format!("指定した Git が見つかりません: {}", path.display()),
                false,
                &["同梱または指定の Git 実行ファイルを確認する"],
            ));
        }
        if !allow_system_fallback {
            return Err(HistoryError::new(
                ErrorCode::NotFound,
                Stage::Open,
                "同梱または明示指定の Git 実行ファイルが見つかりません（システム PATH へのフォールバックは無効です）",
                false,
                &["同梱 Git の配置または指定パスを確認する"],
            ));
        }
        if let Ok(path) = std::env::var("LIBMANOR_GIT") {
            let path = PathBuf::from(path);
            if path.is_file() {
                return Ok(path);
            }
        }
        which_git().ok_or_else(|| {
            HistoryError::new(
                ErrorCode::NotFound,
                Stage::Open,
                "Git 実行ファイルが見つかりません。試作は Git CLI を使います。",
                false,
                &["Git を導入する", "LIBMANOR_GIT で実行ファイルを指定する"],
            )
        })
    }

    pub fn open(exe: PathBuf, git_dir: PathBuf, home: PathBuf) -> Self {
        Self {
            exe,
            git_dir: strip_win_verbatim(git_dir),
            home: strip_win_verbatim(home),
            spawns: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn spawn_count(&self) -> u64 {
        self.spawns.load(Ordering::Relaxed)
    }

    pub fn reset_spawn_count(&self) {
        self.spawns.store(0, Ordering::Relaxed);
    }

    pub fn init_bare(&self) -> Result<()> {
        crate::fsutil::ensure_dir(&self.git_dir)?;
        self.run(["init", "--bare", "-q", "--template="], None)?;
        self.run(["config", "core.fsync", "all"], None)?;
        self.run(["config", "gc.auto", "0"], None)?;
        self.run(["config", "gc.autoDetach", "false"], None)?;
        let hooks = self.home.join("empty-hooks");
        crate::fsutil::ensure_dir(&hooks)?;
        self.run(
            [
                "config",
                "core.hooksPath",
                hooks.to_str().unwrap_or("empty-hooks"),
            ],
            None,
        )?;
        Ok(())
    }

    pub fn check_lfs_paths(&self, root: &Path, paths: &[String]) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }
        let input = strip_win_verbatim(
            root.canonicalize()
                .map_err(|e| HistoryError::io(Stage::Capture, root, e))?,
        );
        // Worktrees and submodules may use a .git file. Let Git resolve it.
        // Only use the isolated bare repository when there is no enclosing checkout.
        let mut work = input.as_path();
        let mut git_dir = None;
        for ancestor in input.ancestors() {
            let marker = ancestor.join(".git");
            match std::fs::symlink_metadata(&marker) {
                Ok(_) => {
                    work = ancestor;
                    git_dir = Some(marker);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(HistoryError::io(Stage::Capture, &marker, e)),
            }
        }
        let prefix = input.strip_prefix(work).unwrap();
        let paths: Vec<_> = paths
            .iter()
            .map(|p| prefix.join(p).to_string_lossy().replace('\\', "/"))
            .collect();
        let mut stdin = Vec::new();
        for path in &paths {
            stdin.extend_from_slice(path.as_bytes());
            stdin.push(0);
        }
        let mut args = vec!["-C".to_owned(), work.to_string_lossy().into_owned()];
        if let Some(dir) = git_dir {
            args.push(format!("--git-dir={}", dir.display()));
        }
        args.extend([
            format!("--work-tree={}", work.display()),
            "check-attr".into(),
            "-z".into(),
            "--stdin".into(),
            "filter".into(),
        ]);
        let output = self.run_owned(&args, Some(&stdin))?;
        let mut fields = output.split(|&b| b == 0);
        for path in paths {
            if fields.next() != Some(path.as_bytes()) || fields.next() != Some(b"filter".as_slice())
            {
                return Err(HistoryError::new(
                    ErrorCode::Git,
                    Stage::Capture,
                    "Git 属性を確認できません",
                    true,
                    &[],
                ));
            }
            match fields.next() {
                Some(b"lfs") => {
                    let msg = format!("未展開の Git LFS ポインターを検出しました（{path}）。実体を展開してください");
                    return Err(HistoryError::new(
                        ErrorCode::Conflict,
                        Stage::Capture,
                        msg,
                        true,
                        &[],
                    ));
                }
                Some(_) => {}
                None => {
                    return Err(HistoryError::new(
                        ErrorCode::Git,
                        Stage::Capture,
                        "Git 属性が不足しています",
                        true,
                        &[],
                    ))
                }
            }
        }
        Ok(())
    }

    pub fn hash_blob(&self, bytes: &[u8]) -> Result<String> {
        let out = self.run(
            ["hash-object", "-w", "--no-filters", "--stdin"],
            Some(bytes),
        )?;
        Ok(trim_oid(&out))
    }

    /// Write multiple blobs to the object database in a single `git fast-import` process.
    /// Identical payloads are deduplicated in memory before sending to Git.
    pub fn batch_hash_blobs(&self, blobs: &[&[u8]]) -> Result<Vec<String>> {
        if blobs.is_empty() {
            return Ok(Vec::new());
        }
        if blobs.len() == 1 {
            return Ok(vec![self.hash_blob(blobs[0])?]);
        }
        let mut unique: Vec<&[u8]> = Vec::new();
        let mut map: HashMap<&[u8], usize> = HashMap::new();
        let mut indices: Vec<usize> = Vec::with_capacity(blobs.len());
        for &b in blobs {
            if let Some(&idx) = map.get(b) {
                indices.push(idx);
            } else {
                let idx = unique.len();
                unique.push(b);
                map.insert(b, idx);
                indices.push(idx);
            }
        }
        let mut stream = Vec::new();
        for (i, data) in unique.iter().enumerate() {
            let mark = i + 1;
            stream
                .extend_from_slice(format!("blob\nmark :{mark}\ndata {}\n", data.len()).as_bytes());
            stream.extend_from_slice(data);
            stream.push(b'\n');
        }
        for i in 0..unique.len() {
            stream.extend_from_slice(format!("get-mark :{}\n", i + 1).as_bytes());
        }
        stream.extend_from_slice(b"done\n");
        let out = self.run(["fast-import", "--quiet", "--done"], Some(&stream))?;
        let text = String::from_utf8_lossy(&out);
        let oids: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToString::to_string)
            .collect();
        if oids.len() != unique.len() || oids.iter().any(|o| !is_valid_oid(o)) {
            return Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Git,
                format!(
                    "fast-import の出力件数が一致しません (expected {}, got {})",
                    unique.len(),
                    oids.len()
                ),
                true,
                &["再試行"],
            ));
        }
        Ok(indices.into_iter().map(|i| oids[i].clone()).collect())
    }

    pub fn cat_blob(&self, oid: &str) -> Result<Vec<u8>> {
        self.run(["cat-file", "blob", oid], None)
    }

    /// Read any number of objects in a single `git cat-file --batch` invocation.
    /// Missing objects map to `None`.
    pub fn batch_cat_objects(&self, oids: &[String]) -> Result<BatchObjects> {
        let mut out_map = BTreeMap::new();
        if oids.is_empty() {
            return Ok(out_map);
        }
        let mut unique: Vec<&str> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for oid in oids {
            if seen.insert(oid.as_str()) {
                unique.push(oid.as_str());
            }
        }
        let mut input = Vec::with_capacity(unique.len() * 42);
        for oid in &unique {
            input.extend_from_slice(oid.as_bytes());
            input.push(b'\n');
        }
        let raw = self.run(["cat-file", "--batch"], Some(&input))?;
        let mut reader = raw.as_slice();
        for requested in unique {
            out_map.insert(
                requested.to_owned(),
                read_batch_object(&mut reader, requested)?,
            );
        }
        Ok(out_map)
    }

    /// Follow only links found in the actual Git trees. A local session avoids a
    /// separate process for each level, and never caches across verifications.
    pub fn read_tree_closure(
        &self,
        roots: &[String],
    ) -> Result<BTreeMap<String, Option<Vec<TreeEntry>>>> {
        let mut trees = BTreeMap::new();
        if roots.is_empty() {
            return Ok(trees);
        }
        // Plain --batch flushes every response. Send one request at a time, so
        // neither end can block trying to write a full tree to a full pipe.
        let mut child = self.spawn(["cat-file", "--batch"], true)?;
        let result = std::thread::scope(|scope| {
            let mut errors = child.stderr.take().unwrap();
            let drain = scope.spawn(move || {
                let mut buf = Vec::new();
                errors.read_to_end(&mut buf).map(|_| buf)
            });
            let read = (|| -> Result<()> {
                let mut input = child.stdin.take().unwrap();
                let mut output = BufReader::new(child.stdout.take().unwrap());
                let mut todo = roots.to_vec();
                while let Some(oid) = todo.pop() {
                    if trees.contains_key(&oid) {
                        continue;
                    }
                    if !is_valid_oid(&oid) {
                        return Err(corrupt_tree("invalid tree oid"));
                    }
                    writeln!(input, "{oid}").map_err(batch_io_error)?;
                    let entries = match read_batch_object(&mut output, &oid)? {
                        Some((kind, data)) if kind == "tree" => {
                            let entries = parse_raw_tree(&data)?;
                            todo.extend(
                                entries
                                    .iter()
                                    .filter(|e| e.kind == "tree")
                                    .map(|e| e.oid.clone()),
                            );
                            Some(entries)
                        }
                        _ => None,
                    };
                    trees.insert(oid, entries);
                }
                Ok(())
            })();
            // Both pipes have now been dropped, even on parse failure.
            let status = child.wait().map_err(batch_io_error)?;
            let stderr = drain.join().unwrap().map_err(batch_io_error)?;
            if !status.success() {
                return Err(HistoryError::new(
                    ErrorCode::Git,
                    Stage::Git,
                    format!(
                        "Git ツリーを取得できません: {}",
                        String::from_utf8_lossy(&stderr).trim()
                    ),
                    true,
                    &["正本を検査する"],
                ));
            }
            read
        });
        result?;
        Ok(trees)
    }

    pub fn batch_ls_trees(
        &self,
        tree_oids: &[String],
    ) -> Result<BTreeMap<String, Option<Vec<TreeEntry>>>> {
        let raw_objs = self.batch_cat_objects(tree_oids)?;
        let mut result = BTreeMap::new();
        for (oid, obj) in raw_objs {
            match obj {
                Some((kind, bytes)) if kind == "tree" => {
                    result.insert(oid, Some(parse_raw_tree(&bytes)?));
                }
                _ => {
                    result.insert(oid, None);
                }
            }
        }
        Ok(result)
    }

    pub fn mktree(&self, entries: &[(String, String, String)]) -> Result<String> {
        let mut sorted = entries.to_vec();
        sorted.sort_by(|a, b| a.2.as_bytes().cmp(b.2.as_bytes()));
        let mut input = Vec::new();
        for (mode, oid, name) in sorted {
            input.extend_from_slice(mode.as_bytes());
            input.push(b' ');
            let kind = if mode == "040000" { "tree" } else { "blob" };
            input.extend_from_slice(kind.as_bytes());
            input.push(b' ');
            input.extend_from_slice(oid.as_bytes());
            input.push(b'\t');
            input.extend_from_slice(name.as_bytes());
            input.push(b'\0');
        }
        let out = self.run(["mktree", "-z"], Some(&input))?;
        Ok(trim_oid(&out))
    }

    /// Build multiple Git trees in a single `git mktree -z --batch` call.
    pub fn batch_mktree(&self, trees: &[Vec<(String, String, String)>]) -> Result<Vec<String>> {
        if trees.is_empty() {
            return Ok(Vec::new());
        }
        if trees.len() == 1 {
            return Ok(vec![self.mktree(&trees[0])?]);
        }
        let mut input = Vec::new();
        for entries in trees {
            let mut sorted = entries.clone();
            sorted.sort_by(|a, b| a.2.as_bytes().cmp(b.2.as_bytes()));
            for (mode, oid, name) in sorted {
                input.extend_from_slice(mode.as_bytes());
                input.push(b' ');
                let kind = if mode == "040000" { "tree" } else { "blob" };
                input.extend_from_slice(kind.as_bytes());
                input.push(b' ');
                input.extend_from_slice(oid.as_bytes());
                input.push(b'\t');
                input.extend_from_slice(name.as_bytes());
                input.push(b'\0');
            }
            input.push(b'\0');
        }
        let out = self.run(["mktree", "-z", "--batch"], Some(&input))?;
        let text = String::from_utf8_lossy(&out);
        let oids: Vec<String> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToString::to_string)
            .collect();
        if oids.len() != trees.len() || oids.iter().any(|o| !is_valid_oid(o)) {
            return Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Git,
                format!(
                    "mktree --batch の出力件数が一致しません (expected {}, got {})",
                    trees.len(),
                    oids.len()
                ),
                true,
                &["再試行"],
            ));
        }
        Ok(oids)
    }

    pub fn commit_tree(&self, tree: &str, message: &str) -> Result<String> {
        let out = self.run(["commit-tree", tree, "-m", message], None)?;
        Ok(trim_oid(&out))
    }

    #[allow(dead_code)]
    pub fn rev_parse(&self, spec: &str) -> Result<String> {
        let out = self.run(["rev-parse", spec], None)?;
        Ok(trim_oid(&out))
    }

    /// Read a Git ref, distinguishing cleanly absent refs (`Ok(None)`) from broken/corrupt refs
    /// or repository errors (`Err(...)`).
    pub fn get_ref(&self, name: &str) -> Result<Option<String>> {
        if !self.git_dir.join("HEAD").exists() {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Git,
                format!(
                    "Git リポジトリの HEAD がありません: {}",
                    self.git_dir.display()
                ),
                false,
                &["正本を検査する"],
            ));
        }
        let output = self.command(["rev-parse", "--verify", name], None)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            if stderr.contains("warning:") || stderr.contains("broken") {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Git,
                    format!(
                        "参照 {name} の読み取りで破損警告が発生しました: {}",
                        stderr.trim()
                    ),
                    false,
                    &["書き込みを止める", "正本を検査する"],
                )
                .with_target(name));
            }
            let oid = trim_oid(&output.stdout);
            if !is_valid_oid(&oid) {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Git,
                    format!("参照 {name} の OID が不正です: {oid}"),
                    false,
                    &["書き込みを止める", "正本を検査する"],
                )
                .with_target(name));
            }
            return Ok(Some(oid));
        }

        // Non-zero exit: check whether the ref file itself exists on disk or stderr shows corruption.
        let loose_path = self
            .git_dir
            .join(name.replace('/', std::path::MAIN_SEPARATOR_STR));
        if std::fs::symlink_metadata(&loose_path).is_ok() {
            return Err(HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Git,
                format!("参照ファイル {name} が破損しています: {}", stderr.trim()),
                false,
                &["書き込みを止める", "正本を検査する"],
            )
            .with_target(name));
        }
        let packed = self.git_dir.join("packed-refs");
        if packed.exists() {
            let content = std::fs::read_to_string(&packed)
                .map_err(|e| HistoryError::io(Stage::Git, &packed, e))?;
            if content.lines().any(|line| {
                !line.starts_with('#')
                    && !line.starts_with('^')
                    && line.split_whitespace().nth(1) == Some(name)
            }) {
                return Err(HistoryError::new(
                    ErrorCode::Corrupt,
                    Stage::Git,
                    format!("packed-refs 内の参照 {name} が破損しています"),
                    false,
                    &["書き込みを止める", "正本を検査する"],
                )
                .with_target(name));
            }
        }

        let trimmed_err = stderr.trim();
        let cleanly_missing = trimmed_err == "fatal: Needed a single revision"
            && !trimmed_err.contains("warning:")
            && !trimmed_err.contains("broken");
        if cleanly_missing {
            Ok(None)
        } else {
            Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Git,
                format!("参照 {name} を読み取れません: {trimmed_err}"),
                true,
                &["書き込みを止める", "正本を検査する"],
            )
            .with_target(name))
        }
    }

    pub fn update_ref(&self, name: &str, new: &str, old: Option<&str>) -> Result<()> {
        let mut args = vec!["update-ref".to_string(), name.to_string(), new.to_string()];
        if let Some(old) = old {
            args.push(old.to_string());
        } else {
            args.push(String::new());
        }
        self.run_owned(&args, None)?;
        Ok(())
    }

    pub fn delete_ref(&self, name: &str, old: &str) -> Result<()> {
        self.run(["update-ref", "-d", name, old], None)?;
        Ok(())
    }

    /// Transfer selected parentless commits and ONLY their reachable objects to another local bare
    /// repository using native `git pack-objects --revs --stdout` -> `git unpack-objects -q`
    /// (avoiding shell/MSYS transport helpers and returning the exact packed transfer byte length).
    pub fn transfer_commits_local(
        &self,
        target_git: &Git,
        transfers: &[(String, String)],
    ) -> Result<u64> {
        if transfers.is_empty() {
            return Ok(0);
        }
        // Exclude commits already present on the receiver so expanding a selection transfers only the delta.
        let mut existing_on_receiver = Vec::new();
        for r in target_git.list_ref_names()? {
            if let Some(oid) = target_git.get_ref(&r)? {
                // Only exclude if sender also knows the commit.
                if self
                    .batch_cat_objects(std::slice::from_ref(&oid))?
                    .get(&oid)
                    .is_some_and(Option::is_some)
                {
                    existing_on_receiver.push(oid);
                }
            }
        }
        let mut rev_input = Vec::new();
        for (_, commit_oid) in transfers {
            rev_input.extend_from_slice(commit_oid.as_bytes());
            rev_input.push(b'\n');
        }
        for have in &existing_on_receiver {
            rev_input.push(b'^');
            rev_input.extend_from_slice(have.as_bytes());
            rev_input.push(b'\n');
        }
        let pack_bytes = self.run(
            ["pack-objects", "--stdout", "--revs", "-q"],
            Some(&rev_input),
        )?;
        let pack_len = pack_bytes.len() as u64;
        if !pack_bytes.is_empty() {
            target_git.run(["unpack-objects", "-q"], Some(&pack_bytes))?;
        }
        for (dst_ref, commit_oid) in transfers {
            let current = target_git.get_ref(dst_ref)?;
            target_git.update_ref(dst_ref, commit_oid, current.as_deref().or(Some("")))?;
        }
        Ok(pack_len)
    }

    /// List all object OIDs reachable from any ref in this repository.
    pub fn list_reachable_objects(&self) -> Result<std::collections::BTreeSet<String>> {
        let out = self.run(["rev-list", "--objects", "--all"], None)?;
        let mut set = std::collections::BTreeSet::new();
        for line in String::from_utf8_lossy(&out).lines() {
            if let Some(oid) = line.split_whitespace().next() {
                if is_valid_oid(oid) {
                    set.insert(oid.to_string());
                }
            }
        }
        Ok(set)
    }

    /// List all full ref names in this repository.
    pub fn list_ref_names(&self) -> Result<Vec<String>> {
        let out = self.run(["for-each-ref", "--format=%(refname)"], None)?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(ToString::to_string)
            .collect())
    }

    #[cfg(test)]
    pub fn repack_fixture(&self, scratch: &tempfile::TempDir) -> Result<()> {
        assert_eq!(
            self.git_dir.canonicalize().unwrap(),
            scratch
                .path()
                .canonicalize()
                .unwrap()
                .join("store/repo.git")
        );
        self.run(["repack", "-ad"], None)?;
        self.run(["prune", "--expire=now"], None)?;
        Ok(())
    }

    /// Cleanup diagnostics must never silently omit broken, symbolic or unreadable refs.
    pub fn retention_refs(&self) -> Result<BTreeMap<String, String>> {
        let invalid = || {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "復旧用の参照をすべて確認できません",
                false,
                &["保存領域を検査する"],
            )
        };
        let out = self.command(
            [
                "for-each-ref",
                "--format=%(refname) %(objectname) %(symref)",
                "refs/",
            ],
            None,
        )?;
        if !out.status.success() || !out.stderr.is_empty() {
            return Err(invalid());
        }
        let mut refs = BTreeMap::new();
        for line in std::str::from_utf8(&out.stdout)
            .map_err(|_| invalid())?
            .lines()
        {
            let (name, oid) = line
                .strip_suffix(' ')
                .and_then(|s| s.split_once(' '))
                .ok_or_else(invalid)?;
            if !is_valid_oid(oid) || refs.insert(name.to_owned(), oid.to_owned()).is_some() {
                return Err(invalid());
            }
        }
        Ok(refs)
    }

    /// List `(full_refname -> object_oid)` for all refs under `prefix` in a single Git call.
    pub fn list_refs_with_prefix(&self, prefix: &str) -> Result<BTreeMap<String, String>> {
        let out = self.run(
            ["for-each-ref", "--format=%(refname) %(objectname)", prefix],
            None,
        )?;
        let mut map = BTreeMap::new();
        for line in String::from_utf8_lossy(&out).lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some((name, oid)) = line.split_once(' ') {
                if is_valid_oid(oid) {
                    map.insert(name.to_string(), oid.to_string());
                }
            }
        }
        Ok(map)
    }

    pub fn hold_ref(&self, name: &str, value: &str) -> Result<()> {
        // Optimistic atomic create-if-absent saves 1 `git rev-parse` spawn on the common path.
        if self.update_ref(name, value, Some("")).is_ok() {
            return Ok(());
        }
        match self.get_ref(name)? {
            Some(current) if current == value => Ok(()),
            Some(current) => Err(HistoryError::new(
                ErrorCode::Conflict,
                Stage::Protect,
                format!("保護参照 {name} が別の ID を指しています: {current}"),
                false,
                &["書き込みを止める", "正本を再読込する"],
            )
            .with_target(name)),
            None => self.update_ref(name, value, Some("")),
        }
    }

    /// Return only changed leaf paths, without reading unchanged subtrees or
    /// invoking text conversion / rename detection.
    pub fn changed_paths(&self, left: &str, right: &str) -> Result<Vec<String>> {
        let invalid = || {
            HistoryError::new(
                ErrorCode::Corrupt,
                Stage::Verify,
                "変更パスを読み取れません",
                false,
                &["正本を検査する"],
            )
        };
        if !is_valid_oid(left) || !is_valid_oid(right) {
            return Err(invalid());
        }
        if left == right {
            return Ok(Vec::new());
        }
        let raw = self.run(
            [
                "diff-tree",
                "-r",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                left,
                right,
                "--",
            ],
            None,
        )?;
        raw.split(|b| *b == 0)
            .filter(|p| !p.is_empty())
            .map(|p| {
                let path = std::str::from_utf8(p).map_err(|_| invalid())?;
                if path.contains(['\n', '\r']) {
                    return Err(invalid());
                }
                Ok(path.to_owned())
            })
            .collect()
    }

    /// Recursively list all leaf blobs under `tree` in a single `git ls-tree -r -z` invocation
    /// regardless of directory nesting depth. Returns `Ok(None)` if the tree or any subtree is
    /// missing, corrupt, or contains an unexpected entry kind.
    pub fn ls_tree_recursive(&self, tree: &str) -> Result<Option<BTreeMap<String, String>>> {
        let output = self.command(["ls-tree", "-r", "-z", tree], None)?;
        if !output.status.success() {
            return Ok(None);
        }
        let mut blobs = BTreeMap::new();
        for rec in output.stdout.split(|b| *b == 0) {
            if rec.is_empty() {
                continue;
            }
            let Some(tab) = rec.iter().position(|b| *b == b'\t') else {
                return Ok(None);
            };
            let Ok(header) = std::str::from_utf8(&rec[..tab]) else {
                return Ok(None);
            };
            let mut parts = header.split(' ');
            let _mode = parts.next();
            let Some(kind) = parts.next() else {
                return Ok(None);
            };
            let Some(oid) = parts.next() else {
                return Ok(None);
            };
            if kind != "blob" || !is_valid_oid(oid) {
                return Ok(None);
            }
            let Ok(path) = std::str::from_utf8(&rec[tab + 1..]) else {
                return Ok(None);
            };
            blobs.insert(path.to_string(), oid.to_string());
        }
        Ok(Some(blobs))
    }

    #[allow(dead_code)]
    pub fn ls_tree(&self, tree: &str) -> Result<Vec<TreeEntry>> {
        let out = self.run(["ls-tree", "-z", tree], None)?;
        let mut entries = Vec::new();
        for rec in out.split(|b| *b == 0) {
            if rec.is_empty() {
                continue;
            }
            let tab = rec.iter().position(|b| *b == b'\t').ok_or_else(|| {
                HistoryError::new(
                    ErrorCode::Git,
                    Stage::Verify,
                    "Git ツリーの形式が不正です",
                    false,
                    &["正本を検査する"],
                )
            })?;
            let header = std::str::from_utf8(&rec[..tab]).map_err(|_| {
                HistoryError::new(
                    ErrorCode::Git,
                    Stage::Verify,
                    "Git ツリーの見出しが不正です",
                    false,
                    &["正本を検査する"],
                )
            })?;
            let mut parts = header.split(' ');
            let mode = parts.next().unwrap_or("").to_string();
            let kind = parts.next().unwrap_or("").to_string();
            let oid = parts.next().unwrap_or("").to_string();
            let name = String::from_utf8_lossy(&rec[tab + 1..]).into_owned();
            entries.push(TreeEntry {
                mode,
                kind,
                oid,
                name,
            });
        }
        Ok(entries)
    }

    fn run<I, S>(&self, args: I, input: Option<&[u8]>) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.command(args, input)?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(HistoryError::new(
                ErrorCode::Git,
                Stage::Git,
                format!(
                    "Git 操作に失敗しました: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                true,
                &["再試行", "保存領域の正本を検査する"],
            ))
        }
    }

    fn run_owned(&self, args: &[String], input: Option<&[u8]>) -> Result<Vec<u8>> {
        self.run(args.iter().map(String::as_str), input)
    }

    fn spawn<I, S>(&self, args: I, pipe_input: bool) -> Result<std::process::Child>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.spawns.fetch_add(1, Ordering::Relaxed);
        let mut cmd = Command::new(&self.exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: prevent console window flashes when invoked from GUI apps.
            cmd.creation_flags(0x0800_0000);
        }
        cmd.args(args)
            .env_clear()
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", self.home.join("gitconfig-none"))
            .env("GIT_CONFIG_SYSTEM", self.home.join("gitconfig-none"))
            .env("GIT_TEMPLATE_DIR", "")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("GIT_AUTHOR_NAME", "libmanor-history")
            .env("GIT_AUTHOR_EMAIL", "history@invalid")
            .env("GIT_COMMITTER_NAME", "libmanor-history")
            .env("GIT_COMMITTER_EMAIL", "history@invalid")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("LC_ALL", "C")
            .stdin(if pipe_input {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(exe_dir) = self.exe.parent() {
            if !exe_dir.as_os_str().is_empty() {
                cmd.env("GIT_EXEC_PATH", exe_dir);
            }
        }
        if let Some(path) = std::env::var_os("PATH") {
            cmd.env("PATH", path);
        }
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", system_root);
        }
        cmd.spawn().map_err(|e| {
            HistoryError::new(
                ErrorCode::Git,
                Stage::Git,
                format!("Git を起動できません: {e}"),
                true,
                &["Git の実行ファイルを確認する"],
            )
        })
    }

    fn command<I, S>(&self, args: I, input: Option<&[u8]>) -> Result<std::process::Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut child = self.spawn(args, input.is_some())?;
        if let Some(bytes) = input {
            let mut stdin = child.stdin.take();
            std::thread::scope(|s| {
                let writer = s.spawn(move || -> std::io::Result<()> {
                    if let Some(mut handle) = stdin.take() {
                        handle.write_all(bytes)?;
                    }
                    Ok(())
                });
                let out = child.wait_with_output();
                let write_res = writer.join();
                let output = out.map_err(|e| {
                    HistoryError::new(
                        ErrorCode::Git,
                        Stage::Git,
                        format!("Git の終了を待てません: {e}"),
                        true,
                        &["再試行"],
                    )
                })?;
                if output.status.success() {
                    if let Ok(Err(e)) = write_res {
                        return Err(HistoryError::new(
                            ErrorCode::Git,
                            Stage::Git,
                            format!("Git へ書き込めません: {e}"),
                            true,
                            &["再試行"],
                        ));
                    }
                }
                Ok(output)
            })
        } else {
            child.wait_with_output().map_err(|e| {
                HistoryError::new(
                    ErrorCode::Git,
                    Stage::Git,
                    format!("Git の終了を待てません: {e}"),
                    true,
                    &["再試行"],
                )
            })
        }
    }
}

fn batch_io_error(err: std::io::Error) -> HistoryError {
    HistoryError::new(
        ErrorCode::Git,
        Stage::Git,
        format!("Git との通信に失敗しました: {err}"),
        true,
        &["再試行"],
    )
}

fn read_batch_object(reader: &mut impl BufRead, requested: &str) -> Result<Option<RawGitObject>> {
    let mut header = String::new();
    reader.read_line(&mut header).map_err(batch_io_error)?;
    let header = header
        .strip_suffix('\n')
        .ok_or_else(|| corrupt_tree("truncated batch header"))?;
    if header.ends_with(" missing") || header.ends_with(" ambiguous") {
        return Ok(None);
    }
    let mut fields = header.split(' ');
    let oid = fields.next().unwrap_or_default();
    let kind = fields.next().unwrap_or_default();
    let size = fields
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| corrupt_tree("invalid batch length"))?;
    // Other callers may also request a commit:path spec, resolved by Git.
    if !is_valid_oid(oid)
        || (is_valid_oid(requested) && !oid.eq_ignore_ascii_case(requested))
        || fields.next().is_some()
    {
        return Err(corrupt_tree("unexpected batch response"));
    }
    let mut body = Vec::new();
    let actual = reader
        .take(size)
        .read_to_end(&mut body)
        .map_err(batch_io_error)?;
    let mut terminator = [0u8];
    if actual as u64 != size || reader.read_exact(&mut terminator).is_err() || terminator != [b'\n']
    {
        return Err(corrupt_tree("incomplete batch response"));
    }
    Ok(Some((kind.to_owned(), body)))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub mode: String,
    pub kind: String,
    pub oid: String,
    pub name: String,
}

pub(crate) fn parse_raw_tree(bytes: &[u8]) -> Result<Vec<TreeEntry>> {
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let sp = bytes[pos..]
            .iter()
            .position(|b| *b == b' ')
            .ok_or_else(|| corrupt_tree("mode separator missing"))?;
        let mode_raw = std::str::from_utf8(&bytes[pos..pos + sp])
            .map_err(|_| corrupt_tree("invalid mode utf8"))?;
        pos += sp + 1;
        let nul = bytes[pos..]
            .iter()
            .position(|b| *b == 0)
            .ok_or_else(|| corrupt_tree("name terminator missing"))?;
        let name = String::from_utf8_lossy(&bytes[pos..pos + nul]).into_owned();
        pos += nul + 1;
        if pos + 20 > bytes.len() {
            return Err(corrupt_tree("truncated oid"));
        }
        let oid = hex::encode(&bytes[pos..pos + 20]);
        pos += 20;
        let (mode, kind) = if mode_raw == "40000" || mode_raw == "040000" {
            ("040000".to_string(), "tree".to_string())
        } else if mode_raw == "160000" {
            ("160000".to_string(), "commit".to_string())
        } else {
            (mode_raw.to_string(), "blob".to_string())
        };
        entries.push(TreeEntry {
            mode,
            kind,
            oid,
            name,
        });
    }
    Ok(entries)
}

fn corrupt_tree(msg: &str) -> HistoryError {
    HistoryError::new(
        ErrorCode::Corrupt,
        Stage::Verify,
        format!("Git ツリーの形式が不正です: {msg}"),
        false,
        &["正本を検査する"],
    )
}

pub fn is_valid_oid(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn trim_oid(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).trim().to_string()
}

fn strip_win_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

fn which_git() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(if cfg!(windows) { "git.exe" } else { "git" });
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}
