//! CLI lint invariants I1–I9, text/JSON shape, strict exit code, baseline ratchet.

mod cli_support;

use brain_kb_worker::cli::lint;
use brain_kb_worker::cli::run;
use cli_support::{find_issue, issue_codes, TempRepo};

fn lint_fixture() -> TempRepo {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write("docs/reference/README.md", "# Reference\n");
    repo.write("docs/reference/no_fm.md", "# No fm\n");
    repo.write(
        "docs/reference/bad.md",
        "---\nnode_type: weird\nservice: mystery\nstatus: wip\nlinks:\n  strange: [x.md]\n---\n# Bad\n[x](missing.md)\n",
    );
    repo.write(
        "docs/reference/arch.md",
        "---\nnode_type: reference\ntitle: Arch\nstatus: active\n---\n# Arch\n",
    );
    repo.write(
        "docs/reference/orphan.md",
        "---\nnode_type: reference\ntitle: Orphan\n---\n# Orphan\nNo links.\n",
    );
    repo.write(
        "docs/reference/supersedes_active.md",
        "---\nnode_type: decision\ntitle: New\nlinks:\n  supersedes: [arch.md]\n---\n# New\n",
    );
    repo.write(
        "docs/reference/stale.md",
        "---\nnode_type: reference\ntitle: Stale\nstale_after: 2020-01-01\n---\n# Stale\nSee [arch](arch.md).\n",
    );
    repo.write(
        "docs/reference/code_link.md",
        "---\nnode_type: reference\ntitle: Code\nlinks:\n  documents: [../../src/missing.py]\n---\n# Code\n",
    );
    repo.write(
        "docs/ops/runbook.md",
        "---\nnode_type: runbook\ntitle: Deploy\nlinks:\n  relates_to: [../reference/arch.md]\n---\n# Deploy\n",
    );
    repo
}

#[test]
fn lint_reports_each_invariant() {
    let repo = lint_fixture();
    let result = lint::execute(repo.root(), None);
    assert!(
        find_issue(&result, "I1", "docs/reference/no_fm.md").is_some(),
        "I1 missing: {:?}",
        issue_codes(&result)
    );
    let i2 = find_issue(&result, "I2", "docs/reference/bad.md").expect("I2");
    assert_eq!(i2.level, "ERR");
    assert!(i2.msg.contains("node_type='weird'"));
    assert!(result
        .issues
        .iter()
        .any(|issue| issue.code == "I2" && issue.msg == "service='mystery' вне словаря"));
    assert!(result
        .issues
        .iter()
        .any(|issue| issue.code == "I2" && issue.msg == "status='wip' вне словаря"));
    assert!(result
        .issues
        .iter()
        .any(|issue| issue.code == "I2" && issue.msg.contains("тип связи 'strange'")));
    assert!(find_issue(&result, "I3", "docs/reference/orphan.md").is_some());
    assert!(result.issues.iter().any(|issue| issue.code == "I4"
        && issue.path == "docs/reference/bad.md"
        && issue.msg.contains("missing.md")));
    assert!(find_issue(&result, "I5", "docs/ops/").is_some());
    assert!(find_issue(&result, "I6", "docs/reference/supersedes_active.md").is_some());
    assert!(find_issue(&result, "I7", "docs/reference/code_link.md").is_some());
    assert!(find_issue(&result, "I8", "docs/reference/stale.md").is_some());
    assert!(find_issue(&result, "I9", "AGENTS.md").is_some());
    assert_eq!(result.checked, 10);
    assert!(result.errors() > 0);
    assert!(result.warnings() > 0);
}

#[test]
fn lint_json_and_text_summary() {
    let repo = lint_fixture();
    let result = lint::execute(repo.root(), None);
    let json = lint::render_json(&result);
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("lint JSON");
    assert_eq!(parsed["errors"], result.errors());
    assert_eq!(parsed["warnings"], result.warnings());
    assert_eq!(
        parsed["issues"].as_array().unwrap().len(),
        result.issues.len()
    );
    assert!(parsed["issues"][0]["level"].is_string());
    let text = lint::render_text(&result);
    assert!(text.contains("ERR"));
    assert!(text.contains("файлов"));
    assert!(text.contains("I1×1"));
}

#[test]
fn lint_paths_limit_scope_but_keep_global_body_links() {
    let repo = lint_fixture();
    let result = lint::execute(repo.root(), Some(&["docs/reference/arch.md".to_owned()]));
    assert!(!result
        .issues
        .iter()
        .any(|issue| issue.code == "I1" && issue.path == "docs/reference/no_fm.md"));
    assert!(!result.issues.iter().any(|issue| issue.code == "I9"));
}

#[test]
fn strict_exit_code_via_run() {
    let repo = lint_fixture();
    let root = repo.root().to_string_lossy().into_owned();
    let code = run(&["--root".into(), root, "lint".into(), "--strict".into()]).expect("lint run");
    assert_eq!(code, 1);

    let clean = TempRepo::new();
    clean.write("docs/README.md", "# Docs\n");
    clean.write("docs/reference/README.md", "# Reference\n");
    clean.write(
        "docs/reference/arch.md",
        "---\nnode_type: reference\ntitle: Arch\nlinks:\n  relates_to: [../README.md]\n---\n# Arch\n",
    );
    let root = clean.root().to_string_lossy().into_owned();
    let code = run(&[
        "--root".into(),
        root,
        "lint".into(),
        "docs/reference/arch.md".into(),
        "--strict".into(),
    ])
    .expect("lint selection");
    assert_eq!(code, 0);
}

#[test]
fn lint_entry_point_transitions_match_pinned_cases() {
    use brain_kb_worker::cli::lint::LintResult;

    fn entry_issues(result: &LintResult) -> Vec<(String, String)> {
        result
            .issues
            .iter()
            .filter(|issue| issue.code == "I9")
            .map(|issue| {
                (
                    issue.path.clone(),
                    issue.msg.split(' ').next().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }

    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    assert_eq!(
        entry_issues(&lint::execute(repo.root(), None)),
        vec![("AGENTS.md".to_owned(), "нет".to_owned())]
    );

    repo.write("CLAUDE.md", "# Rules\nsee [docs](docs/README.md)\n");
    assert_eq!(
        entry_issues(&lint::execute(repo.root(), None)),
        vec![("CLAUDE.md".to_owned(), "вход".to_owned())]
    );

    repo.write(
        "AGENTS.md",
        "# Proj\n> Start: [docs/README.md](docs/README.md)\n",
    );
    assert_eq!(
        entry_issues(&lint::execute(repo.root(), None)),
        vec![("CLAUDE.md".to_owned(), "не".to_owned())]
    );

    repo.write("CLAUDE.md", "# CLAUDE.md\n\n@AGENTS.md\n");
    assert!(entry_issues(&lint::execute(repo.root(), None)).is_empty());

    repo.write("AGENTS.md", "# Proj\nno map\n");
    assert_eq!(
        entry_issues(&lint::execute(repo.root(), None)),
        vec![("AGENTS.md".to_owned(), "нет".to_owned())]
    );

    repo.write("AGENTS.md", "# Proj\n> KB: [kb/README.md](kb/README.md)\n");
    assert!(entry_issues(&lint::execute(repo.root(), None)).is_empty());
}

#[test]
fn summary_alias_and_frozen_status_are_valid() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write("docs/reference/README.md", "# Reference\n");
    repo.write(
        "docs/reference/snap.md",
        "---\nnode_type: report\nsummary: Fleet snapshot on a date\nstatus: frozen\n---\n# Snap\n",
    );
    let corpus = brain_kb_worker::cli::doc::Corpus::load(repo.root());
    let snap = corpus
        .docs
        .iter()
        .find(|doc| doc.key == "docs/reference/snap.md")
        .expect("snap doc");
    assert_eq!(snap.meta.description, "Fleet snapshot on a date");
    assert_eq!(snap.meta.status, "frozen");
    let result = lint::execute(repo.root(), None);
    assert!(!result
        .issues
        .iter()
        .any(|issue| issue.code == "I2" && issue.path == "docs/reference/snap.md"));
}

#[test]
fn baseline_ratchet_counts_only_new_findings() {
    let repo = TempRepo::new();
    repo.write("AGENTS.md", "# Agents\n\n[docs](docs/README.md)\n");
    repo.write("docs/README.md", "# Docs\n");
    repo.write("docs/reference/README.md", "# Reference\n");
    repo.write("src/exists.py", "print('ok')\n");
    repo.write(
        "docs/reference/arch.md",
        "---\nnode_type: reference\ntitle: Arch\nlinks:\n  documents: [../../src/exists.py]\n---\n# Arch\n",
    );
    repo.git_init();
    if !repo.commit_all("base") {
        return;
    }
    assert_eq!(lint::execute(repo.root(), None).errors(), 0);
    repo.write("docs/reference/new_bad.md", "# New\n");
    let compared = lint::baseline(repo.root(), "HEAD").expect("baseline");
    assert!(compared.grew);
    assert_eq!(compared.head, compared.base + 1);
    assert_eq!(compared.fresh.len(), 1);
    assert_eq!(compared.fresh[0].code, "I1");
    assert_eq!(compared.fresh[0].path, "docs/reference/new_bad.md");
    let text = lint::format_baseline(&compared, "HEAD");
    assert!(text.contains("выросло"));
    assert!(text.contains("новых 1"));

    let missing = lint::baseline(repo.root(), "no-such-ref");
    assert!(missing.is_err());
    let error = missing.err().unwrap();
    assert!(error.contains("git archive"));

    let root = repo.root().to_string_lossy().into_owned();
    let code = run(&[
        "--root".into(),
        root,
        "lint".into(),
        "--baseline".into(),
        "HEAD".into(),
    ])
    .expect("baseline run");
    assert_eq!(code, 1);
}

#[test]
fn baseline_reads_git_archive_pax_long_paths() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write("docs/reference/README.md", "# Reference\n");
    let long_name = format!("docs/reference/{}.md", "a".repeat(90));
    repo.write(&long_name, "# No fm\n");
    repo.git_init();
    if !repo.commit_all("base") {
        return;
    }
    let head = lint::execute(repo.root(), None);
    assert!(head
        .issues
        .iter()
        .any(|issue| issue.code == "I1" && issue.path == long_name));
    let compared = lint::baseline(repo.root(), "HEAD").expect("long-path baseline");
    assert!(
        !compared.grew,
        "pax long path missing from baseline extraction"
    );
    assert!(compared.fresh.is_empty());
}

#[test]
fn baseline_ignores_symlinked_documents_like_engine() {
    #[cfg(unix)]
    {
        let repo = TempRepo::new();
        repo.write("docs/README.md", "# Docs\n");
        repo.write("docs/reference/README.md", "# Reference\n");
        repo.write(
            "docs/reference/real.md",
            "---\nnode_type: reference\ntitle: Real\n---\n# Real\n",
        );
        std::os::unix::fs::symlink("real.md", repo.path("docs/reference/link.md"))
            .expect("symlink");
        repo.git_init();
        if !repo.commit_all("base") {
            return;
        }
        let head = lint::execute(repo.root(), None);
        // CLI discovery mirrors the engine and rejects symlinked documents, so
        // the symlink contributes no findings in either tree.
        assert!(!head
            .issues
            .iter()
            .any(|issue| issue.path == "docs/reference/link.md"));
        let compared = lint::baseline(repo.root(), "HEAD").expect("symlink baseline");
        assert!(!compared.grew, "symlink changed baseline findings");
        assert!(compared.fresh.is_empty());
    }
}

#[test]
fn baseline_reports_unchanged_tree_as_not_grown() {
    let repo = TempRepo::new();
    repo.write("AGENTS.md", "# Agents\n\n[docs](docs/README.md)\n");
    repo.write("docs/README.md", "# Docs\n");
    repo.write("docs/reference/README.md", "# Reference\n");
    repo.write("docs/reference/no_fm.md", "# No fm\n");
    repo.git_init();
    if !repo.commit_all("base") {
        return;
    }
    let compared = lint::baseline(repo.root(), "HEAD").expect("baseline");
    assert!(!compared.grew);
    assert!(compared.fresh.is_empty());
}
