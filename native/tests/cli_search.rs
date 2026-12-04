//! Search/stat/index CLI flow against the shared engine contract, plus exit codes.

mod cli_support;

use brain_kb_worker::cli::{run, search, stat, DB_REL};
use brain_kb_worker::engine::Engine;
use cli_support::TempRepo;

fn args(root: &TempRepo, rest: &[&str]) -> Vec<String> {
    let mut out = vec![
        "--root".to_owned(),
        root.root().to_string_lossy().into_owned(),
    ];
    out.extend(rest.iter().map(|value| (*value).to_owned()));
    out
}

fn search_fixture() -> TempRepo {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/a.md",
        "---\nnode_type: reference\nstatus: active\ntitle: Billing A\n---\n# Billing A\nbilling gateway forwards requests\n",
    );
    repo.write(
        "docs/b.md",
        "---\nnode_type: plan\nstatus: active\ntitle: Billing plan\n---\n# Billing plan\nbilling plan history\n",
    );
    repo.write(
        "docs/c.md",
        "---\nnode_type: reference\nstatus: deprecated\nservice: api\ntitle: Legacy\n---\n# Legacy\nbilling legacy gateway\n",
    );
    repo
}

#[test]
fn index_search_stat_flow_and_filters() {
    let repo = search_fixture();
    assert_eq!(run(&args(&repo, &["version"])).expect("version"), 0);
    assert_eq!(run(&args(&repo, &["index", "--force"])).expect("index"), 0);
    let index = repo.path(DB_REL);
    assert!(index.exists(), "index command must create the index file");

    let canonical_root = std::fs::canonicalize(repo.root()).expect("canonical root");
    let canonical_index = canonical_root.join(DB_REL);
    let mut engine = Engine::open(&canonical_root, &canonical_index).expect("open engine");
    let stats = stat::Stats::from_value(&engine.index_stats().expect("stats"));
    assert!(stats.indexed);
    assert_eq!(stats.files, 4);
    assert!(stats.chunks > 0);
    assert!(stat::format_stat(&stats).contains("GitMark · 4 файлов"));

    let hits = search::execute(&mut engine, "billing", 5, None, None, None, "all").expect("search");
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|hit| hit.path.ends_with(".md")));
    assert!(hits.iter().all(|hit| hit.score > 0.0));

    let plan = search::execute(
        &mut engine,
        "billing",
        5,
        Some(&["plan".to_owned()]),
        None,
        None,
        "all",
    )
    .expect("type filter");
    assert!(!plan.is_empty());
    assert!(plan.iter().all(|hit| hit.node_type == "plan"));

    let deprecated = search::execute(
        &mut engine,
        "billing",
        5,
        None,
        Some(&["deprecated".to_owned()]),
        None,
        "all",
    )
    .expect("status filter");
    assert!(!deprecated.is_empty());
    assert!(deprecated.iter().all(|hit| hit.status == "deprecated"));

    let api = search::execute(
        &mut engine,
        "billing",
        5,
        None,
        None,
        Some(&["api".to_owned()]),
        "all",
    )
    .expect("service filter");
    assert!(!api.is_empty());
    assert!(api.iter().all(|hit| hit.path == "docs/c.md"));

    let live = search::execute(&mut engine, "billing", 5, None, None, None, "live").expect("live");
    assert!(live.iter().all(|hit| hit.node_type != "plan"));

    let history =
        search::execute(&mut engine, "billing", 5, None, None, None, "history").expect("history");
    assert!(!history.is_empty());
    assert!(history.iter().all(|hit| hit.node_type == "plan"));

    let json = search::to_json(&hits);
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("search JSON");
    let rows = parsed.as_array().expect("rows array");
    assert_eq!(rows.len(), hits.len());
    for row in rows {
        for key in [
            "path",
            "line",
            "heading",
            "snippet",
            "score",
            "via",
            "title",
            "node_type",
            "status",
            "trust",
            "stale",
        ] {
            assert!(row.get(key).is_some(), "missing key {key}");
        }
    }
    let text = search::format_text(&hits);
    assert!(text.contains("\x1b[32m"));
    assert!(text.contains(".md:"));

    assert_eq!(
        run(&args(
            &repo,
            &["search", "billing", "--type=plan", "-k3", "--json"]
        ))
        .expect("search run filters"),
        0
    );
    assert_eq!(
        run(&args(&repo, &["search", "billing", "--scope", "history"])).expect("search run scope"),
        0
    );
    assert_eq!(run(&args(&repo, &["stat"])).expect("stat run"), 0);
}

#[test]
fn yaml11_status_reaches_engine_metadata() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/flags.md",
        "---\nnode_type: reference\ntitle: Flags\nstatus: yes\n---\n# Flags\nuniqueyamlterm\n",
    );
    assert_eq!(run(&args(&repo, &["index"])).expect("index"), 0);
    let canonical_root = std::fs::canonicalize(repo.root()).expect("canonical root");
    let index = canonical_root.join(DB_REL);
    let mut engine = Engine::open(&canonical_root, &index).expect("open engine");
    let hits =
        search::execute(&mut engine, "uniqueyamlterm", 5, None, None, None, "all").expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].status, "True");
}

#[test]
fn negative_and_zero_k_follow_python_slice_semantics() {
    let repo = search_fixture();
    assert_eq!(run(&args(&repo, &["index"])).expect("index"), 0);
    let canonical_root = std::fs::canonicalize(repo.root()).expect("canonical root");
    let index = canonical_root.join(DB_REL);
    let mut engine = Engine::open(&canonical_root, &index).expect("open engine");

    let all =
        search::execute(&mut engine, "billing", 100, None, None, None, "all").expect("all results");
    assert!(all.len() >= 3);
    let paths =
        |hits: &[search::Hit]| -> Vec<String> { hits.iter().map(|hit| hit.path.clone()).collect() };

    let zero =
        search::execute(&mut engine, "billing", 0, None, None, None, "all").expect("zero results");
    assert!(zero.is_empty());

    let minus_one =
        search::execute(&mut engine, "billing", -1, None, None, None, "all").expect("-1 results");
    assert_eq!(paths(&minus_one), paths(&all[..all.len() - 1]));

    let minus_two =
        search::execute(&mut engine, "billing", -2, None, None, None, "all").expect("-2 results");
    assert_eq!(paths(&minus_two), paths(&all[..all.len() - 2]));

    let minus_many = search::execute(&mut engine, "billing", -1000, None, None, None, "all")
        .expect("-1000 results");
    assert!(minus_many.is_empty());
}

#[test]
fn quasi_yaml_fallback_is_searchable_and_quoted_status_is_string() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/quasi.md",
        "---\ntitle: a: b\nnode_type: plan\n---\n# Q\nuniquefallbackterm\n",
    );
    repo.write(
        "docs/quoted.md",
        "---\nnode_type: reference\ntitle: Quoted\nstatus: \"yes\"\n---\n# Quoted\nuniquefallbackterm\n",
    );
    assert_eq!(run(&args(&repo, &["index"])).expect("index"), 0);
    let canonical_root = std::fs::canonicalize(repo.root()).expect("canonical root");
    let index = canonical_root.join(DB_REL);
    let mut engine = Engine::open(&canonical_root, &index).expect("open engine");
    let hits = search::execute(
        &mut engine,
        "uniquefallbackterm",
        5,
        None,
        None,
        None,
        "all",
    )
    .expect("search");
    assert_eq!(hits.len(), 2);
    let quasi = hits
        .iter()
        .find(|hit| hit.path == "docs/quasi.md")
        .expect("quasi hit");
    assert_eq!(quasi.title, "a: b");
    assert_eq!(quasi.node_type, "plan");
    let quoted = hits
        .iter()
        .find(|hit| hit.path == "docs/quoted.md")
        .expect("quoted hit");
    assert_eq!(quoted.status, "yes");
}

#[test]
fn argument_parser_accepts_attached_short_values_and_separator() {
    use brain_kb_worker::cli::args::{self, Command, Parsed, Scope};

    match args::parse(&["map".into(), "-oout.html".into()]).expect("map args") {
        Parsed::Run {
            command: Command::Map { out },
            ..
        } => assert_eq!(out.unwrap().to_string_lossy(), "out.html"),
        _ => panic!("expected map command"),
    }
    match args::parse(&["serve".into(), "-p9001".into()]).expect("serve args") {
        Parsed::Run {
            command: Command::Serve { port },
            ..
        } => assert_eq!(port, 9001),
        _ => panic!("expected serve command"),
    }
    match args::parse(&["search".into(), "--".into(), "-weird-query".into()])
        .expect("search separator")
    {
        Parsed::Run {
            command:
                Command::Search {
                    query,
                    scope: Scope::All,
                    ..
                },
            ..
        } => assert_eq!(query, "-weird-query"),
        _ => panic!("expected search command"),
    }
    match args::parse(&["lint".into(), "--".into(), "--strict".into()]).expect("lint separator") {
        Parsed::Run {
            command: Command::Lint { paths, strict, .. },
            ..
        } => {
            assert_eq!(paths, vec!["--strict".to_owned()]);
            assert!(!strict);
        }
        _ => panic!("expected lint command"),
    }

    // argparse: unknown options are errors, even for secrets.
    assert!(args::parse(&["secrets".into(), "--bogus".into()]).is_err());

    // argparse: a dash-prefixed token with whitespace is a positional query.
    match args::parse(&["search".into(), "-foo bar".into()]).expect("dash query") {
        Parsed::Run {
            command: Command::Search { query, .. },
            ..
        } => assert_eq!(query, "-foo bar"),
        _ => panic!("expected search command"),
    }
    assert!(args::parse(&["search".into(), "-foo".into()]).is_err());

    // argparse unambiguous long-option abbreviations.
    match args::parse(&["search".into(), "q".into(), "--js".into()]).expect("abbreviated json") {
        Parsed::Run {
            command: Command::Search { json, .. },
            ..
        } => assert!(json),
        _ => panic!("expected search command"),
    }
    match args::parse(&["query".into(), "--count=status".into()]).expect("abbreviated count-by") {
        Parsed::Run {
            command: Command::Query { count_by, .. },
            ..
        } => assert_eq!(count_by.as_deref(), Some("status")),
        _ => panic!("expected query command"),
    }
    assert!(args::parse(&["search".into(), "q".into(), "--s".into(), "x".into()]).is_err());
    match args::parse(&["map".into(), "--o=out.html".into()]).expect("abbreviated out") {
        Parsed::Run {
            command: Command::Map { out },
            ..
        } => assert_eq!(out.unwrap().to_string_lossy(), "out.html"),
        _ => panic!("expected map command"),
    }
    match args::parse(&["--ro".into(), "/tmp/kb".into(), "version".into()])
        .expect("abbreviated root")
    {
        Parsed::Run { root, .. } => assert_eq!(root.unwrap().to_string_lossy(), "/tmp/kb"),
        _ => panic!("expected run"),
    }
    match args::parse(&["secrets".into(), "--".into(), "--bogus".into()])
        .expect("secrets separator")
    {
        Parsed::Run {
            command: Command::Secrets { files },
            ..
        } => assert_eq!(files, vec!["--bogus".to_owned()]),
        _ => panic!("expected secrets command"),
    }
    match args::parse(&["secrets".into(), "--".into()]).expect("bare secrets separator") {
        Parsed::Run {
            command: Command::Secrets { files },
            ..
        } => assert!(files.is_empty()),
        _ => panic!("expected secrets command"),
    }
    match args::parse(&["query".into(), "--".into()]).expect("bare query separator") {
        Parsed::Run {
            command: Command::Query { conds, .. },
            ..
        } => assert!(conds.is_empty()),
        _ => panic!("expected query command"),
    }
    // Argparse rejects `--` for commands without positionals.
    assert!(args::parse(&["version".into(), "--".into()]).is_err());
    assert!(args::parse(&["map".into(), "--".into()]).is_err());
    assert!(args::parse(&["index".into(), "--".into()]).is_err());
}

#[test]
fn search_reports_missing_index_and_exit_codes() {
    let repo = search_fixture();
    assert_eq!(
        run(&args(&repo, &["search", "billing", "--json"])).expect("missing index"),
        1
    );
    let empty = TempRepo::new();
    assert_eq!(run(&[]).expect("no command"), 2);
    assert_eq!(run(&["search".into()]).expect("missing query"), 2);
    assert_eq!(run(&["--root".into()]).expect("missing root value"), 2);
    assert_eq!(
        run(&["lint".into(), "--baseline".into()]).expect("missing baseline value"),
        2
    );
    assert_eq!(run(&["no-such-command".into()]).expect("bad command"), 2);
    assert_eq!(
        run(&["secrets".into(), "--bogus".into()]).expect("unknown option"),
        2
    );
    assert_eq!(run(&["--help".into()]).expect("help"), 0);
    assert_eq!(run(&args(&empty, &["attrs"])).expect("attrs check"), 1);
    assert_eq!(
        run(&args(&empty, &["search", "x", "-k"])).expect("missing -k"),
        2
    );
}
