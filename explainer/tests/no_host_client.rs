//! The model's text can never become an action: this crate holds no client that could act on a
//! host. The test reads the crate's own sources and manifest.

use std::fs;
use std::path::Path;

fn sources(dir: &Path, out: &mut Vec<(String, String)>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push((
                path.display().to_string(),
                fs::read_to_string(&path).unwrap(),
            ));
        }
    }
}

/// True when `Host` stands alone as a name: not part of a longer word and not reached through
/// a path such as `url::Host` or `Subject::Host`, which are plain data types.
fn bare_host_name(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut from = 0;
    while let Some(at) = line[from..].find("Host") {
        let start = from + at;
        let end = start + 4;
        let before = start.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(end).copied();
        let word = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
        let path = line[..start].ends_with("::");
        if !word(before) && !word(after) && !path {
            return true;
        }
        from = end;
    }
    false
}

#[test]
fn the_crate_has_no_host_client() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    sources(&root.join("src"), &mut files);
    assert!(files.len() >= 10, "found {} source files", files.len());
    for (name, text) in &files {
        for (n, line) in text.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            assert!(!bare_host_name(line), "{name}:{}: {line}", n + 1);
            // The binary may receive relayed invocations and send replies through the SDK.
            if name.ends_with("/src/main.rs")
                && matches!(
                    line,
                    "use oxidepm_adapter_proto::messages::{EventParams, InvokeParams, InvokeResult};"
                        | "use oxidepm_adapter_sdk::{run_with_host, Exit, Output, Service};"
                )
            {
                continue;
            }
            for banned in [
                "host.request",
                "HostClient",
                "oxidepm_adapter_sdk",
                "oxidepm_adapter_proto",
            ] {
                assert!(!line.contains(banned), "{name}:{}: {line}", n + 1);
            }
        }
    }
    let main = fs::read_to_string(root.join("src/main.rs")).unwrap();
    let factory = main
        .lines()
        .find(|line| line.contains("run_with_host("))
        .unwrap();
    assert!(
        factory.contains("|_, _|") || factory.contains("|init, _|"),
        "the service must discard the host client"
    );

    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    for line in manifest.lines().filter(|line| {
        !matches!(
            *line,
            "oxidepm-adapter-proto = { workspace = true }"
                | "oxidepm-adapter-sdk = { path = \"../sdk\" }"
        )
    }) {
        for banned in [
            "oxidepm-adapter-sdk",
            "oxidepm-adapter-proto",
            "oxidepm-core",
        ] {
            assert!(!line.contains(banned), "{banned} in Cargo.toml");
        }
    }
}

#[test]
fn the_check_itself_sees_a_bare_host_name() {
    assert!(bare_host_name("let h: Host = host;"));
    assert!(bare_host_name("use sdk::{Host, Other};"));
    assert!(!bare_host_name("Subject::Host(name)"));
    assert!(!bare_host_name("url::Host::Domain(_)"));
    assert!(!bare_host_name("NoHost, GhostHost"));
}
