#![allow(dead_code)]

use libmanor_history::{CaptureReason, OpenOptions, Store};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub struct Fixture {
    pub tmp: tempfile::TempDir,
    pub store: PathBuf,
    pub input: PathBuf,
}

pub fn texture(fill: u8) -> Vec<u8> {
    vec![fill; 80_000]
}

pub fn write_point(input: &Path, color: &str, tex: &[u8]) {
    fs::create_dir_all(input.join("Materials")).unwrap();
    fs::create_dir_all(input.join("Empty")).unwrap();
    fs::write(
        input.join("Materials/hair.mat"),
        format!("color: {color}\r\n"),
    )
    .unwrap();
    fs::write(input.join("Materials/body.mat"), b"color: body\n").unwrap();
    fs::write(input.join("Materials/hair.mat.meta"), b"guid: hair\n").unwrap();
    fs::create_dir_all(input.join("Textures")).unwrap();
    fs::write(input.join("Textures/skin.bin"), tex).unwrap();
}

pub fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if path.is_dir() {
                out.push((format!("{rel}/"), Vec::new()));
                walk(base, &path, out);
            } else {
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    walk(root, root, &mut out);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub fn setup_a() -> (Fixture, String, Vec<(String, Vec<u8>)>) {
    let tmp = tempfile::tempdir().unwrap();
    let store = tmp.path().join("store");
    let input = tmp.path().join("input");
    write_point(&input, "a", &texture(1));
    let expected = snapshot(&input);
    let mut opened = Store::create(&store, "proj", "Avatar", OpenOptions::default()).unwrap();
    let a = opened.capture(&input, CaptureReason::Manual).unwrap();
    opened.protect(&a.point_id, true).unwrap();
    (Fixture { tmp, store, input }, a.point_id, expected)
}

pub fn prepare_b(fx: &Fixture) -> Vec<(String, Vec<u8>)> {
    write_point(&fx.input, "b", &texture(2));
    snapshot(&fx.input)
}

pub fn crash(stage: &str, args: &[&str]) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_crash_worker"))
        .args(args)
        .env("LIBMANOR_CRASH_STAGE", stage)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let mut reader = BufReader::new(stdout);
        let _ = reader.read_line(&mut line);
        let _ = tx.send(line);
    });
    let line = rx
        .recv_timeout(Duration::from_secs(60))
        .unwrap_or_else(|_| {
            let _ = child.kill();
            panic!("stage {stage} timed out");
        });
    assert_eq!(line.trim(), stage, "stage unreachable: {stage}");
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success(), "child should have been killed");
}

pub fn git(store: &Path, args: &[&str]) -> std::process::Output {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .env("GIT_DIR", store.join("repo.git"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            store.join("git-home").join("gitconfig-none"),
        )
        .env("HOME", store.join("git-home"))
        .env("USERPROFILE", store.join("git-home"))
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@invalid")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@invalid");
    cmd.output().unwrap()
}

pub fn git_ok(store: &Path, args: &[&str]) -> String {
    let out = git(store, args);
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn catalog(store: &Path) -> String {
    git_ok(store, &["rev-parse", "refs/libmanor/catalog"])
}

pub fn ref_oid(store: &Path, name: &str) -> Option<String> {
    let out = git(store, &["rev-parse", "--verify", "--quiet", name]);
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

pub fn open_store(store: &Path) -> Store {
    Store::open(store, OpenOptions::default()).unwrap()
}

pub fn index_gen_dirs(store: &Path) -> Vec<String> {
    let idx = store.join("index");
    if !idx.exists() {
        return Vec::new();
    }
    let mut dirs = Vec::new();
    for entry in fs::read_dir(idx).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_dir() {
            dirs.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    dirs.sort();
    dirs
}

pub fn quarantine_ops(store: &Path) -> Vec<String> {
    let out = git_ok(
        store,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/libmanor/quarantine",
        ],
    );
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|l| {
            l.trim_start_matches("refs/libmanor/quarantine/")
                .to_string()
        })
        .collect()
}

pub fn recover_twice(store: &Path) -> Store {
    let mut opened = open_store(store);
    let _rep1 = opened.recover().unwrap();
    let cat1 = catalog(store);
    let first = opened.list().unwrap();
    let pending1 = pending_ops(store);
    let unfinished1 = unfinished_ops(store);
    let quarantine1 = quarantine_ops(store);
    let index_cur1 = fs::read_to_string(store.join("index/CURRENT")).ok();
    let index_dirs1 = index_gen_dirs(store);

    let rep2 = opened.recover().unwrap();
    let cat2 = catalog(store);
    let second = opened.list().unwrap();
    let pending2 = pending_ops(store);
    let unfinished2 = unfinished_ops(store);
    let quarantine2 = quarantine_ops(store);
    let index_cur2 = fs::read_to_string(store.join("index/CURRENT")).ok();
    let index_dirs2 = index_gen_dirs(store);

    assert_eq!(cat1, cat2, "second recover must not change catalog oid");
    assert_eq!(
        first, second,
        "second recover must preserve exact point list (ids, protected, available, status, order)"
    );
    assert!(
        rep2.published.is_empty(),
        "second recover must not publish again: {:?}",
        rep2.published
    );
    assert!(
        rep2.finished.is_empty(),
        "second recover must not re-run finished post-processing: {:?}",
        rep2.finished
    );
    assert!(
        !rep2.index_rebuilt,
        "second recover must not rebuild an already valid index"
    );
    assert_eq!(pending1, pending2, "pending refs must converge");
    assert_eq!(unfinished1, unfinished2, "unfinished ops must converge");
    assert_eq!(quarantine1, quarantine2, "quarantine refs must converge");
    assert_eq!(index_cur1, index_cur2, "index CURRENT must not change");
    assert_eq!(
        index_dirs1, index_dirs2,
        "second recover must not create unnecessary new index directories"
    );
    opened
}

pub fn available_ids(store: &Store) -> Vec<String> {
    store
        .list()
        .unwrap()
        .into_iter()
        .filter(|p| p.available)
        .map(|p| p.point_id)
        .collect()
}

pub fn export_point(store: &mut Store, point: &str, dest: &Path) -> Vec<(String, Vec<u8>)> {
    let plan = store.plan_export(point, dest).unwrap();
    assert!(plan.missing.is_empty(), "missing {:?}", plan.missing);
    store.export(&plan).unwrap();
    snapshot(dest)
}

pub fn pending_ops(store: &Path) -> Vec<String> {
    let out = git_ok(
        store,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/libmanor/pending",
        ],
    );
    out.lines()
        .filter(|l| !l.is_empty())
        .map(|l| l.trim_start_matches("refs/libmanor/pending/").to_string())
        .collect()
}

pub fn unfinished_ops(store: &Path) -> Vec<String> {
    let ops = store.join("ops");
    if !ops.exists() {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(ops).unwrap() {
        let entry = entry.unwrap();
        if entry.path().is_dir() && !entry.path().join("done.json").exists() {
            ids.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    ids.sort();
    ids
}

pub fn current_db(store: &Path) -> PathBuf {
    let name = fs::read_to_string(store.join("index/CURRENT")).unwrap();
    store.join("index").join(name.trim()).join("history.sqlite")
}

pub fn cas_path(store: &Path, bytes: &[u8]) -> PathBuf {
    use sha2::{Digest, Sha256};
    let sha = hex::encode(Sha256::digest(bytes));
    store
        .join("cas/sha256")
        .join(&sha[0..2])
        .join(&sha[2..4])
        .join(sha)
}
