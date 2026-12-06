use std::fs;
use std::path::Path;

use oxidepm_adapter_proto::manifest::Manifest;

const PHRASE: &str = "policy, not a wall while agents run as the same user";

fn first_paragraph(markdown: &str) -> String {
    let mut lines = Vec::new();
    let mut started = false;
    for line in markdown.lines() {
        let trimmed = line.trim();
        if !started {
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            started = true;
            lines.push(trimmed);
        } else if trimmed.is_empty() {
            break;
        } else {
            lines.push(trimmed);
        }
    }
    lines.join(" ")
}

fn check_no_os_reference(name: &str, text: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        !lower.contains("macos") && !lower.contains("mac os"),
        "{name} must not mention another operating system"
    );
}

#[test]
fn readme_page_and_manifest_state_the_same_user_limit_and_linux_scope() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let readme = fs::read_to_string(root.join("README.md")).expect("README.md must exist");
    let page = fs::read_to_string(root.join("docs/SECRETS.md"))
        .expect("secrets/docs/SECRETS.md must exist");
    let manifest_bytes = fs::read(root.join("manifest.json")).expect("manifest.json must exist");
    let manifest_text = String::from_utf8(manifest_bytes.clone()).unwrap();
    let manifest = Manifest::parse(&manifest_bytes).unwrap();

    let readme_first = first_paragraph(&readme);
    assert!(
        readme_first.contains(PHRASE),
        "README.md first paragraph must contain {PHRASE:?}; got: {readme_first:?}"
    );

    let page_first = first_paragraph(&page);
    assert!(
        page_first.contains(PHRASE),
        "docs/SECRETS.md first paragraph must contain {PHRASE:?}; got: {page_first:?}"
    );

    assert!(
        manifest.description.contains(PHRASE),
        "manifest description must contain {PHRASE:?}"
    );

    assert!(
        page.contains("Linux only") || page.contains("Linux-only"),
        "docs/SECRETS.md must include a Linux-only line"
    );
    assert!(
        page.contains("## Real separation"),
        "docs/SECRETS.md must include a Real separation section"
    );

    check_no_os_reference("README.md", &readme);
    check_no_os_reference("docs/SECRETS.md", &page);
    check_no_os_reference("manifest.json", &manifest_text);
}
