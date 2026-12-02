use std::fs;
use std::path::Path;

use oxidepm_adapter_ledger::journal::hash;
use serde_json::{json, Value};

/// Set fixture creation times while keeping the journal's original field order and chaining.
pub fn age_manifest(root_state: &Path) {
    let file = root_state.join("manifest.jsonl");
    let mut log = String::new();
    let mut previous: Option<String> = None;
    let mut records = 0;
    for line in fs::read_to_string(&file).unwrap().lines() {
        let entry = line
            .strip_prefix("{\"entry\":")
            .unwrap()
            .rsplit_once(",\"sha256\":")
            .unwrap()
            .0;
        let value: Value = serde_json::from_str(entry).unwrap();
        let entry = entry
            .replacen(
                &format!("\"created\":{}", value["row"]["created"]),
                "\"created\":0",
                1,
            )
            .replacen(
                &format!("\"previous_sha256\":{}", value["previous_sha256"]),
                &format!("\"previous_sha256\":{}", json!(previous)),
                1,
            );
        let line = format!(
            "{{\"entry\":{entry},\"sha256\":\"{}\"}}\n",
            hash(entry.as_bytes())
        );
        previous = Some(hash(line.as_bytes()));
        log.push_str(&line);
        records += 1;
    }
    fs::write(file, log).unwrap();
    fs::write(
        root_state.join("manifest.head"),
        json!({"records": records, "sha256": previous}).to_string(),
    )
    .unwrap();
}

#[allow(dead_code)]
pub fn tree_checksum(root: &Path) -> String {
    fn walk(root: &Path, tree: &mut Vec<(String, Option<String>)>, dir: &Path) {
        let mut children: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        children.sort();
        for path in children {
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            let content = if kind.is_file() {
                Some(hash(&fs::read(&path).unwrap()))
            } else if kind.is_symlink() {
                Some(fs::read_link(&path).unwrap().to_str().unwrap().into())
            } else {
                assert!(kind.is_dir());
                walk(root, tree, &path);
                None
            };
            tree.push((
                path.strip_prefix(root).unwrap().to_str().unwrap().into(),
                content,
            ));
        }
    }

    let mut tree = Vec::new();
    walk(root, &mut tree, root);
    hash(&serde_json::to_vec(&tree).unwrap())
}
