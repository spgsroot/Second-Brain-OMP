//! Subprocess resource tests: deep flow nesting and alias expansion must not
//! abort or stall the CLI/shared worker; documents stay readable with empty
//! resource-limited metadata.

mod cli_support;

use cli_support::{run_gitmark, TempRepo};

#[test]
fn deep_flow_and_alias_bombs_do_not_abort_or_stall() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    let deep = format!("a: {}{}", "[".repeat(5_000), "]".repeat(5_000));
    repo.write(
        "docs/deep.md",
        &format!("---\n{deep}\n---\n# Deep\ndeepmarker\n"),
    );
    let fallback_deep = format!("title: a: b\ndeep: {}{}", "[".repeat(500), "]".repeat(500));
    repo.write(
        "docs/fallback_deep.md",
        &format!("---\n{fallback_deep}\n---\n# Fallback\ndeepmarker\n"),
    );
    let mut bomb = String::from("a0: &a0 [x]\n");
    for level in 1..=30 {
        bomb.push_str(&format!(
            "a{level}: &a{level} [*a{}, *a{}]\n",
            level - 1,
            level - 1
        ));
    }
    repo.write(
        "docs/bomb.md",
        &format!("---\n{bomb}---\n# Bomb\ndeepmarker\n"),
    );

    let root = repo.root().to_string_lossy().into_owned();
    let output = run_gitmark(&["--root", &root, "query", "--json"], 10);
    assert!(
        output.status.success(),
        "query status {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("stack overflow"), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("query JSON stays valid");
    assert_eq!(json["matched"], 3);

    let output = run_gitmark(&["--root", &root, "index"], 10);
    assert!(
        output.status.success(),
        "index status {:?}, stderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("stack overflow"));
}
