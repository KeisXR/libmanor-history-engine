use libmanor_history::{CaptureReason, OpenOptions, Store};
use std::fs;
use std::path::{Path, PathBuf};

fn write_fixture(root: &Path, color: &str, texture: &[u8]) {
    fs::create_dir_all(root.join("Materials")).unwrap();
    fs::create_dir_all(root.join("Empty")).unwrap();
    fs::write(
        root.join("Materials/hair.mat"),
        format!("color: {color}\r\n"),
    )
    .unwrap();
    fs::write(root.join("Materials/body.mat"), b"color: body\n").unwrap();
    fs::write(root.join("Materials/hair.mat.meta"), b"guid: hair\n").unwrap();
    fs::write(root.join("Textures.skin"), texture).unwrap();
    fs::create_dir_all(root.join("Textures")).unwrap();
    fs::write(root.join("Textures/skin.bin"), texture).unwrap();
}

fn snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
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

#[test]
fn save_reopen_export_matches_original_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let store_dir = tmp.path().join("store");
    let input = tmp.path().join("input");
    let texture_a = vec![7u8; 80_000];
    let texture_b = vec![9u8; 80_000];
    write_fixture(&input, "red", &texture_a);
    let expected_a = snapshot(&input);

    let mut store = Store::create(&store_dir, "proj", "Avatar", OpenOptions::default()).unwrap();
    let a = store.capture(&input, CaptureReason::Manual).unwrap();
    store.protect(&a.point_id, true).unwrap();

    write_fixture(&input, "blue", &texture_b);
    let expected_b = snapshot(&input);
    let b = store.capture(&input, CaptureReason::Manual).unwrap();
    let diff = store.diff(&a.point_id, &b.point_id).unwrap();
    let changed: Vec<_> = diff.iter().map(|d| d.path.as_str()).collect();
    assert!(changed.contains(&"Materials/hair.mat"));
    assert!(changed.contains(&"Textures/skin.bin"));
    assert!(!changed.contains(&"Materials/body.mat"));

    drop(store);
    fs::write(store_dir.join("index/CURRENT"), b"missing-generation").unwrap();
    fs::write(tmp.path().join("library.sqlite"), b"broken library").unwrap();

    let mut store = Store::open(&store_dir, OpenOptions::default()).unwrap();
    store.recover().unwrap();
    store.recover().unwrap();
    let points = store.list().unwrap();
    assert_eq!(points.len(), 2);
    assert!(points.iter().all(|p| p.available));

    let out_a = tmp.path().join("out-a");
    let out_b = tmp.path().join("out-b");
    let plan_a = store.plan_export(&a.point_id, &out_a).unwrap();
    store.export(&plan_a).unwrap();
    let plan_b = store.plan_export(&b.point_id, &out_b).unwrap();
    store.export(&plan_b).unwrap();

    assert_eq!(snapshot(&input), expected_b);
    assert_eq!(snapshot(&out_a), expected_a);
    assert_eq!(snapshot(&out_b), expected_b);
    let _ = PathBuf::from(&store_dir);
}
