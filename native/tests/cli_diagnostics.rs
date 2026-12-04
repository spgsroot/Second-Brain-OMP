//! Malformed-frontmatter diagnostics reach stderr; stdout stays upstream-shaped
//! and the document remains searchable through the shared fallback metadata.

mod cli_support;

use cli_support::{run_gitmark, TempRepo};

#[test]
fn quasi_yaml_is_searchable_and_diagnosed_on_stderr() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/quasi.md",
        "---\ntitle: a: b\nnode_type: plan\n---\n# Quasi\nquasiunique\n",
    );
    let root = repo.root().to_string_lossy().into_owned();

    let output = run_gitmark(&["--root", &root, "index"], 10);
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("✓ index:"), "stdout: {stdout}");
    assert!(!stdout.contains("frontmatter:"), "stdout: {stdout}");
    assert!(stderr.contains("frontmatter:"), "stderr: {stderr}");
    assert!(stderr.contains("docs/quasi.md"), "stderr: {stderr}");
    assert!(stderr.contains("invalid_frontmatter"), "stderr: {stderr}");

    let output = run_gitmark(&["--root", &root, "stat"], 10);
    assert!(output.status.success(), "{:?}", output.status);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.starts_with("GitMark ·"), "stdout: {stdout}");
    assert!(stderr.contains("docs/quasi.md"), "stderr: {stderr}");
    assert!(stderr.contains("invalid_frontmatter"), "stderr: {stderr}");

    let output = run_gitmark(&["--root", &root, "search", "quasiunique", "--json"], 10);
    assert!(output.status.success(), "{:?}", output.status);
    let hits: serde_json::Value = serde_json::from_slice(&output.stdout).expect("search JSON");
    assert_eq!(hits[0]["path"], "docs/quasi.md");
    assert_eq!(hits[0]["title"], "a: b");
    assert_eq!(hits[0]["node_type"], "plan");
}
