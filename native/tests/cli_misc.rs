//! Toc, attrs, secrets, health and map behaviour.

mod cli_support;

use std::fs;

use brain_kb_worker::cli::{attrs, health, map, run, secrets, toc};
use cli_support::TempRepo;

fn args(repo: &TempRepo, rest: &[&str]) -> Vec<String> {
    let mut out = vec![
        "--root".to_owned(),
        repo.root().to_string_lossy().into_owned(),
    ];
    out.extend(rest.iter().map(|value| (*value).to_owned()));
    out
}

#[test]
fn run_wires_map_toc_attrs_and_secrets() {
    let repo = TempRepo::new();
    repo.write("README.md", "# Root\n");
    repo.write(
        "docs/README.md",
        "# Docs\n<!-- gitmark:toc -->\n<!-- /gitmark:toc -->\n",
    );
    repo.write(
        "docs/leak.md",
        "---\nnode_type: reference\ntitle: Leak\n---\npassword = \"hunter2hunter2\"\n",
    );
    assert_eq!(run(&args(&repo, &["map"])).expect("map run"), 0);
    assert!(repo.path("docs/docs-map.html").exists());
    assert_eq!(run(&args(&repo, &["toc"])).expect("toc check"), 1);
    assert_eq!(
        run(&args(&repo, &["toc", "--write"])).expect("toc write"),
        0
    );
    assert_eq!(run(&args(&repo, &["toc"])).expect("toc stable"), 0);
    assert_eq!(run(&args(&repo, &["attrs"])).expect("attrs check"), 1);
    assert_eq!(
        run(&args(&repo, &["attrs", "--write"])).expect("attrs write"),
        0
    );
    assert_eq!(run(&args(&repo, &["secrets"])).expect("secrets"), 1);
    assert_eq!(run(&args(&repo, &["health"])).expect("health"), 0);
    assert_eq!(
        run(&args(&repo, &["health", "--json"])).expect("health json"),
        0
    );
    assert_no_temp_files(repo.root());
}

fn assert_no_temp_files(root: &std::path::Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("read dir").flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.contains(".gitmark-tmp-"),
                "leftover atomic temp file: {name}"
            );
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                stack.push(entry.path());
            }
        }
    }
}

#[test]
fn toc_checks_then_writes_generated_blocks() {
    let repo = TempRepo::new();
    repo.write(
        "docs/README.md",
        "# Docs\n\nintro\n\n<!-- gitmark:toc -->\nold\n<!-- /gitmark:toc -->\n",
    );
    repo.write(
        "docs/a.md",
        "---\nnode_type: reference\ntitle: A\ndescription: desc a\n---\n# A\n",
    );
    repo.write(
        "docs/sub/README.md",
        "# Sub\n<!-- gitmark:toc -->\n<!-- /gitmark:toc -->\n",
    );
    repo.write(
        "docs/sub/b.md",
        "---\nnode_type: reference\ntitle: B\ndescription: desc b\n---\n# B\n",
    );

    let checked = toc::execute(repo.root(), false).expect("toc check");
    assert_eq!(checked.checked, 2);
    assert_eq!(
        checked.stale,
        vec!["docs/README.md".to_owned(), "docs/sub/README.md".to_owned()]
    );

    let written = toc::execute(repo.root(), true).expect("toc write");
    assert_eq!(written.stale.len(), 2);
    let index = fs::read_to_string(repo.path("docs/README.md")).unwrap();
    assert!(index.contains("intro"));
    assert!(!index.contains("old"));
    assert!(index.contains("- [A](a.md) — desc a"));
    assert!(index.contains("- [Sub](sub/README.md)"));
    assert!(index.contains("<!-- /gitmark:toc -->"));
    let sub = fs::read_to_string(repo.path("docs/sub/README.md")).unwrap();
    assert!(sub.contains("- [B](b.md) — desc b"));

    let again = toc::execute(repo.root(), false).expect("toc stable");
    assert!(again.stale.is_empty());

    repo.write(
        "docs/new.md",
        "---\nnode_type: reference\ntitle: New\n---\n# New\n",
    );
    let changed = toc::execute(repo.root(), false).expect("toc changed");
    assert_eq!(changed.stale, vec!["docs/README.md".to_owned()]);
}

#[test]
fn toc_write_preserves_file_mode() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let repo = TempRepo::new();
        repo.write(
            "docs/README.md",
            "# Docs\n<!-- gitmark:toc -->\n<!-- /gitmark:toc -->\n",
        );
        repo.write(
            "docs/a.md",
            "---\nnode_type: reference\ntitle: A\n---\n# A\n",
        );
        let path = repo.path("docs/README.md");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");
        toc::execute(repo.root(), true).expect("toc write");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "atomic write must preserve mode");
    }
}

#[test]
fn attrs_reports_and_appends_union_lines_atomically() {
    let repo = TempRepo::new();
    let check = attrs::execute(repo.root(), false).expect("attrs check");
    assert_eq!(check.missing.len(), 3);
    assert!(!check.written);
    assert!(!repo.path(".gitattributes").exists());

    let write = attrs::execute(repo.root(), true).expect("attrs write");
    assert!(write.written);
    let content = fs::read_to_string(repo.path(".gitattributes")).unwrap();
    assert!(content.contains("# gitmark: индексы базы знаний склеиваются при слиянии"));
    assert!(content.contains("docs/**/README.md merge=union"));
    assert!(content.contains("docs/README.md merge=union"));

    let stable = attrs::execute(repo.root(), false).expect("attrs stable");
    assert!(stable.missing.is_empty());

    repo.write(".gitattributes", "*.bin binary\n");
    attrs::execute(repo.root(), true).expect("attrs append");
    let content = fs::read_to_string(repo.path(".gitattributes")).unwrap();
    assert!(content.starts_with("*.bin binary\n\n# gitmark"));
}

#[test]
fn secrets_matches_pinned_github_and_assigned_case() {
    let repo = TempRepo::new();
    repo.write(
        "docs/ops/keys.md",
        &format!(
            "token: ghp_{}\npassword: <your-password>\napi_key=${{API_KEY}}\n",
            "a".repeat(36)
        ),
    );
    let result = secrets::execute(repo.root(), &[]).expect("secrets");
    let found: Vec<(String, usize, &str)> = result
        .found
        .iter()
        .map(|(path, line, kind, _)| (path.clone(), *line, *kind))
        .collect();
    assert_eq!(
        found,
        vec![
            ("docs/ops/keys.md".to_owned(), 1, "github-token"),
            ("docs/ops/keys.md".to_owned(), 1, "assigned-secret"),
        ]
    );
    assert!(result
        .found
        .iter()
        .all(|(_, _, _, masked)| !masked.contains(&"a".repeat(10))));
}

#[test]
fn secrets_masks_values_and_skips_placeholders() {
    let repo = TempRepo::new();
    repo.write(
        "docs/leak.md",
        "# Leak\npassword = \"hunter2hunter2\"\ntoken: sk-proj-abcdefghijklmnopqrstuvwxyz\naws_key = AKIAABCDEFGHIJKLMNOP\npassword = $PASSWORD\nurl = https://user:pass1234@example.invalid/x\n",
    );
    let result = secrets::execute(repo.root(), &[]).expect("secrets");
    assert_eq!(result.checked, 1);
    let kinds: Vec<&str> = result.found.iter().map(|found| found.2).collect();
    assert!(kinds.contains(&"assigned-secret"));
    assert!(kinds.contains(&"openai-key"));
    assert!(kinds.contains(&"aws-key"));
    assert!(kinds.contains(&"url-credentials"));
    assert!(result
        .found
        .iter()
        .all(|(_, _, _, masked)| !masked.contains("abcdefghij")));
    let openai = result
        .found
        .iter()
        .find(|found| found.2 == "openai-key")
        .expect("openai");
    assert!(openai.3.starts_with("sk-p…"));
    assert!(
        !result.found.iter().any(|(_, line, _, _)| *line == 5),
        "placeholder line must be ignored"
    );

    let explicit = secrets::execute(repo.root(), &["docs/leak.md".into()]).expect("explicit");
    assert_eq!(explicit.checked, 1);
    assert!(!explicit.found.is_empty());

    let clean = TempRepo::new();
    clean.write("docs/clean.md", "# Clean\nNothing to see.\n");
    let clean = secrets::execute(clean.root(), &[]).expect("clean");
    assert!(clean.found.is_empty());
}

fn health_fixture() -> TempRepo {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    let long = "same words ".repeat(30);
    repo.write(
        "docs/a.md",
        &format!(
            "---\nnode_type: reference\ntitle: A\ndescription: first\nupdated: 2026-01-01\nverified:\n  - by: human:alice\nlinks:\n  documents: [b.md]\n---\n{long}\n"
        ),
    );
    repo.write(
        "docs/b.md",
        &format!("---\nnode_type: reference\ntitle: B\n---\n{long}\n"),
    );
    repo.write(
        "docs/c.md",
        "---\nnode_type: reference\ntitle: C\n---\nunique c\n",
    );
    repo.write(
        "docs/d.md",
        "---\nnode_type: runbook\ntitle: D\nstale_after: 2020-01-01\nlinks:\n  relates_to: [b.md]\n---\nunique d\n",
    );
    repo
}

#[test]
fn health_scorecard_counts_duplicates_orphans_and_trust() {
    let repo = health_fixture();
    let result = health::execute(repo.root());
    assert_eq!(result.docs, 4);
    assert_eq!(result.indexes, 1);
    assert_eq!(result.all_md, 5);
    assert_eq!(result.typed_pct, 100);
    assert_eq!(result.orphans, 1);
    assert_eq!(result.broken_links, 0);
    assert_eq!(result.stale, 1);
    assert_eq!(result.duplicate_groups, 1);
    assert_eq!(
        result.duplicates,
        vec![vec!["docs/a.md".to_owned(), "docs/b.md".to_owned()]]
    );
    assert_eq!(
        result.trust,
        vec![("human".to_owned(), 1), ("unverified".to_owned(), 3)]
    );
    assert_eq!(
        result.types,
        vec![("reference".to_owned(), 3), ("runbook".to_owned(), 1)]
    );
    assert!(result.score > 0 && result.score <= 100);

    let json = health::render_json(&result);
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("health JSON");
    assert_eq!(parsed["docs"], 4);
    assert_eq!(parsed["types"][0][0], "reference");
    assert_eq!(parsed["types"][0][1], 3);
    let text = health::render_text(&result);
    assert!(text.contains("GitMark health ·"));
    assert!(text.contains("trust {'human': 1, 'unverified': 3}"));
    assert!(text.contains("типы: reference:3 runbook:1"));
}

#[test]
fn map_embeds_graph_data_and_escapes_script_tags() {
    let repo = TempRepo::new();
    repo.write("README.md", "# Root\nSee [A](docs/a.md).\n");
    repo.write(
        "docs/a.md",
        "---\nnode_type: reference\ntitle: A\n---\n# A\nBeware </script> in text.\n",
    );
    let out = repo.path("docs-map.html");
    let result = map::execute(repo.root(), &out).expect("map");
    assert_eq!(result.files, 2);
    assert_eq!(result.refs, 1);
    assert!(map::format(&result).contains("✓ map:"));

    let html = fs::read_to_string(&out).expect("map file");
    let start = html.find("const DATA=").expect("data marker") + "const DATA=".len();
    let end = html[start..].find(",F=DATA.files").expect("data end") + start;
    let payload = &html[start..end];
    assert!(!payload.contains("</script>"));
    assert!(payload.contains("<\\/script>"));
    let data: serde_json::Value = serde_json::from_str(payload).expect("map JSON");
    assert!(data["files"]["docs/a.md"]["html"]
        .as_str()
        .unwrap()
        .contains("<h1>A</h1>"));
    assert_eq!(data["root"], "README.md");
    assert_eq!(data["stats"]["files"], 2);
    assert_eq!(data["stats"]["refs"], 1);
    assert_eq!(data["files"]["docs/a.md"]["type"], "reference");
    let nodes = data["nodes"].as_array().unwrap();
    assert!(nodes
        .iter()
        .any(|node| node["id"] == "docs/a.md" && node["lvl"] == 1));
    assert!(nodes
        .iter()
        .any(|node| node["id"] == "area::(root)" && node["kind"] == "area"));
}

fn map_payload(path: &std::path::Path) -> serde_json::Value {
    let html = fs::read_to_string(path).expect("map file");
    let start = html.find("const DATA=").expect("data marker") + "const DATA=".len();
    let end = html[start..].find(",F=DATA.files").expect("data end") + start;
    serde_json::from_str(&html[start..end]).expect("map JSON")
}

#[test]
fn supplied_root_stays_exactly_supplied_inside_git_repo() {
    let repo = TempRepo::new();
    repo.write("rootdoc.md", "# Root\n");
    repo.write(
        "kb/note.md",
        "---\nnode_type: reference\ntitle: Note\n---\n# Note\n",
    );
    repo.git_init();
    let out = repo.path("map.html");
    let code = run(&[
        "--root".to_owned(),
        repo.path("kb").to_string_lossy().into_owned(),
        "map".to_owned(),
        "-o".to_owned(),
        out.to_string_lossy().into_owned(),
    ])
    .expect("map with supplied root");
    assert_eq!(code, 0);
    let data = map_payload(&out);
    let files = data["files"].as_object().expect("files");
    assert_eq!(files.len(), 1, "supplied root must not climb to git root");
    assert!(files.contains_key("note.md"));
    assert_eq!(data["stats"]["files"], 1);
}

#[cfg(unix)]
#[test]
fn symlinked_markdown_outside_root_is_not_discovered() {
    let outside = TempRepo::new();
    outside.write(
        "secret.md",
        "# Outside\noutside-marker-12345\ntoken: ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
    );
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/real.md",
        "---\nnode_type: reference\ntitle: Real\n---\n# Real\n",
    );
    std::os::unix::fs::symlink(outside.path("secret.md"), repo.path("docs/link.md"))
        .expect("symlink");

    let corpus = brain_kb_worker::cli::doc::Corpus::load(repo.root());
    let keys: Vec<&str> = corpus.docs.iter().map(|doc| doc.key.as_str()).collect();
    assert!(!keys.contains(&"docs/link.md"));
    assert!(keys.contains(&"docs/real.md"));

    let out = repo.path("map.html");
    map::execute(repo.root(), &out).expect("map");
    let data = map_payload(&out);
    assert!(!data["files"]
        .as_object()
        .unwrap()
        .contains_key("docs/link.md"));
    assert!(!data["files"].to_string().contains("outside-marker-12345"));

    let health = health::execute(repo.root());
    assert_eq!(health.all_md, 2);
    let found = secrets::execute(repo.root(), &[]).expect("secrets");
    assert!(found.found.is_empty(), "outside secret must not be scanned");

    repo.git_init();
    if repo.commit_all("symlink scope") {
        let corpus = brain_kb_worker::cli::doc::Corpus::load(repo.root());
        assert!(!corpus.docs.iter().any(|doc| doc.key == "docs/link.md"));
    }
}

#[test]
fn health_json_limits_duplicate_groups_to_ten() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    for group in 0..12 {
        let body = format!("group{group} {}", "word ".repeat(40));
        for suffix in ["a", "b"] {
            repo.write(
                &format!("docs/g{group}{suffix}.md"),
                &format!("---\nnode_type: reference\ntitle: G{group}{suffix}\n---\n{body}\n"),
            );
        }
    }
    let health = health::execute(repo.root());
    assert_eq!(health.duplicate_groups, 12);
    let json: serde_json::Value =
        serde_json::from_str(&health::render_json(&health)).expect("health JSON");
    assert_eq!(json["duplicate_groups"], 12);
    assert_eq!(json["duplicates"].as_array().unwrap().len(), 10);
}
