//! CLI query/discovery parity with OntoShip `test_gitmark.py`.

mod cli_support;

use brain_kb_worker::cli::doc::{self, Corpus};
use brain_kb_worker::cli::query;
use cli_support::TempRepo;

fn fixture() -> TempRepo {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n- [Arch](reference/arch.md)\n");
    repo.write("docs/reference/README.md", "# Ref\n");
    repo.write(
        "docs/reference/arch.md",
        "---\nnode_type: reference\ntitle: Architecture\ndescription: How requests flow from the gateway to the billing service.\nstatus: deprecated\n---\n# Architecture\nGateway forwards to billing.\n",
    );
    repo.write(
        "docs/reference/arch2.md",
        "---\nnode_type: reference\ntitle: Architecture v2\nstatus: active\nlinks:\n  supersedes: [arch.md]\n  documents: [../../src/missing.py]\n---\n# Architecture v2\nGateway forwards to billing via the queue. See [old](arch.md) and [gone](nope.md).\n",
    );
    repo.write("notes/scratch.md", "# Scratch\nTODO: ask about billing.\n");
    repo.write("vendor-ish/lib.md", "# Vendored\nbilling gateway\n");
    repo.write(".gitignore", "vendor-ish/\n");
    repo.git_init();
    repo
}

#[test]
fn discovery_respects_gitignore_and_gitmarkignore() {
    let repo = fixture();
    repo.write(".gitmarkignore", "notes\n");
    let rels: std::collections::BTreeSet<String> = doc::iter_md(repo.root()).into_iter().collect();
    assert!(!rels.contains("vendor-ish/lib.md"));
    assert!(!rels.contains("notes/scratch.md"));
    assert!(rels.contains("docs/reference/arch2.md"));
    let corpus = Corpus::load(repo.root());
    assert!(corpus
        .docs
        .iter()
        .any(|doc| doc.key == "docs/reference/arch2.md"));
}

#[test]
fn query_filters_frontmatter_and_computed_fields() {
    let repo = fixture();
    let all = query::execute(repo.root(), &[], None).expect("query");
    assert_eq!(all.total, 2);
    assert_eq!(all.matched, 2);

    let deprecated = query::execute(repo.root(), &["status=deprecated".into()], None).unwrap();
    assert_eq!(deprecated.matched, 1);
    assert_eq!(
        deprecated.rows[0]
            .iter()
            .find(|(k, _)| k == "path")
            .unwrap()
            .1,
        doc::Fm::Str("docs/reference/arch.md".into())
    );

    let active = query::execute(
        repo.root(),
        &["type=reference".into(), "status!=deprecated".into()],
        None,
    )
    .unwrap();
    assert_eq!(active.matched, 1);
    assert_eq!(
        active.rows[0].iter().find(|(k, _)| k == "path").unwrap().1,
        doc::Fm::Str("docs/reference/arch2.md".into())
    );

    let supersedes =
        query::execute(repo.root(), &["links.supersedes=arch.md".into()], None).unwrap();
    assert_eq!(supersedes.matched, 1);

    let by_path =
        query::execute(repo.root(), &["path=docs/reference/arch2.md".into()], None).unwrap();
    assert_eq!(by_path.matched, 1);

    let missing = query::execute(repo.root(), &["service?".into()], None).unwrap();
    assert_eq!(missing.matched, 0);

    let invalid = query::execute(repo.root(), &["not a condition".into()], None);
    assert!(invalid.is_err());
}

#[test]
fn query_count_by_and_text_rendering() {
    let repo = fixture();
    let counted = query::execute(repo.root(), &[], Some("status")).unwrap();
    assert_eq!(
        counted.counts,
        Some(vec![("deprecated".to_owned(), 1), ("active".to_owned(), 1)])
    );
    let text = query::render_text(&counted, "path,type");
    assert!(text.contains("    1  deprecated"));
    assert!(text.contains("2 из 2 документов с frontmatter"));

    let rows = query::execute(repo.root(), &[], None).unwrap();
    let text = query::render_text(&rows, "path,type,title,status");
    assert!(text.contains("docs/reference/arch.md  reference  Architecture  deprecated"));

    let json = query::render_json(&rows);
    let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["rows"][0]["path"], "docs/reference/arch.md");
    assert_eq!(parsed["rows"][1]["stale"], false);
}

#[test]
fn query_operators_cover_alternatives_negation_and_ranges() {
    let repo = fixture();
    let alternatives =
        query::execute(repo.root(), &["status=active|deprecated".into()], None).unwrap();
    assert_eq!(alternatives.matched, 2);

    let range = query::execute(repo.root(), &["status>active".into()], None).unwrap();
    assert_eq!(range.matched, 1);
    assert_eq!(
        range.rows[0].iter().find(|(k, _)| k == "path").unwrap().1,
        doc::Fm::Str("docs/reference/arch.md".into())
    );

    let negated = query::execute(repo.root(), &["!links".into()], None).unwrap();
    assert_eq!(negated.matched, 1);
    assert_eq!(
        negated.rows[0].iter().find(|(k, _)| k == "path").unwrap().1,
        doc::Fm::Str("docs/reference/arch.md".into())
    );

    let substring = query::execute(repo.root(), &["title~archi".into()], None).unwrap();
    assert_eq!(substring.matched, 2);
}

#[test]
fn query_matches_pinned_description_and_links_cases() {
    let repo = fixture();
    let described = query::execute(repo.root(), &["description?".into()], None).expect("query");
    assert_eq!(described.matched, 1);
    assert_eq!(
        described.rows[0]
            .iter()
            .find(|(k, _)| k == "path")
            .unwrap()
            .1,
        doc::Fm::Str("docs/reference/arch.md".into())
    );

    let links = query::execute(
        repo.root(),
        &["links.supersedes~arch".into()],
        Some("status"),
    )
    .expect("query");
    assert_eq!(links.rows.len(), 1);
    assert_eq!(links.counts, Some(vec![("active".to_owned(), 1)]));
}

#[test]
fn yaml11_scalars_match_pinned_python_output() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/flags.md",
        "---\nnode_type: reference\ntitle: Flags\nstatus: no\ntags: [yes, off]\nenabled: on\n---\n# Flags\n",
    );
    let output = query::execute(repo.root(), &[], None).expect("query");
    assert_eq!(output.matched, 1);
    let row = &output.rows[0];
    assert_eq!(
        row.iter().find(|(k, _)| k == "status").unwrap().1,
        doc::Fm::Bool(false)
    );
    assert_eq!(
        row.iter().find(|(k, _)| k == "tags").unwrap().1,
        doc::Fm::Seq(vec![doc::Fm::Bool(true), doc::Fm::Bool(false)])
    );
    assert_eq!(
        row.iter().find(|(k, _)| k == "enabled").unwrap().1,
        doc::Fm::Bool(true)
    );

    let json: serde_json::Value = serde_json::from_str(&query::render_json(&output)).expect("JSON");
    assert_eq!(json["rows"][0]["status"], false);
    assert_eq!(json["rows"][0]["tags"], serde_json::json!([true, false]));
    assert_eq!(json["rows"][0]["enabled"], true);

    let text = query::render_text(&output, "path,status,tags,enabled");
    assert!(text.contains("docs/flags.md  False  True, False  True"));
}

#[test]
fn yaml11_quoted_scalars_and_tags_survive_query_json() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/flags.md",
        "---\nnode_type: reference\ntitle: Flags\nplain: yes\nquoted: \"yes\"\nsingle: 'on'\nnested: [no, \"off\", {k: YES, \"q\": \"No\"}]\ntag_str: !!str yes\ntag_bool: !!bool \"yes\"\ntag_int: !!int \"012\"\ntag_null: !!null \"\"\n\"yes\": 1\nyes: 2\n---\n# Flags\n",
    );
    let output = query::execute(repo.root(), &[], None).expect("query");
    assert_eq!(output.matched, 1);
    let json: serde_json::Value = serde_json::from_str(&query::render_json(&output)).expect("JSON");
    let row = &json["rows"][0];
    assert_eq!(row["plain"], true);
    assert_eq!(row["quoted"], "yes");
    assert_eq!(row["single"], "on");
    assert_eq!(
        row["nested"],
        serde_json::json!([false, "off", {"k": true, "q": "No"}])
    );
    assert_eq!(row["tag_str"], "yes");
    assert_eq!(row["tag_bool"], true);
    assert_eq!(row["tag_int"], 10);
    assert_eq!(row["tag_null"], serde_json::Value::Null);
    assert_eq!(row["yes"], 1);
    assert_eq!(row["True"], 2);
}

#[test]
fn float_and_merge_output_matches_python_contract() {
    let repo = TempRepo::new();
    repo.write("docs/README.md", "# Docs\n");
    repo.write(
        "docs/floats.md",
        "---\nnode_type: reference\ntitle: Explicit\n<<: {title: Merged, other: x}\nouter: {z: 1, <<: {x: 2, y: 3}}\nf_large: 1.5e+20\nf_nan: .nan\nf_inf: .inf\nf_neg_inf: -.inf\nf_exp_small: 1e-5\nf_explicit: !!float \"1e3\"\nf_fixed: 1.0e+15\nf_sci: 1.0e+16\n---\n# Floats\n",
    );
    let output = query::execute(repo.root(), &[], None).expect("query");
    assert_eq!(output.matched, 1);
    let row = &output.rows[0];
    assert_eq!(
        row.iter().find(|(k, _)| k == "title").unwrap().1,
        doc::Fm::Str("Explicit".to_owned())
    );
    assert_eq!(
        row.iter().find(|(k, _)| k == "other").unwrap().1,
        doc::Fm::Str("x".to_owned())
    );

    let json = query::render_json(&output);
    assert!(json.contains("\"title\": \"Explicit\""));
    assert!(json.contains("\"f_large\": 1.5e+20"));
    assert!(json.contains("\"f_nan\": NaN"));
    assert!(json.contains("\"f_inf\": Infinity"));
    assert!(json.contains("\"f_neg_inf\": -Infinity"));
    assert!(json.contains("\"f_exp_small\": \"1e-5\""));
    assert!(json.contains("\"f_explicit\": 1000.0"));
    assert!(json.contains("\"f_fixed\": 1000000000000000.0"));
    assert!(json.contains("\"f_sci\": 1e+16"));

    let text = query::render_text(
        &output,
        "title,f_large,f_nan,f_inf,f_neg_inf,f_exp_small,f_explicit,f_fixed,f_sci",
    );
    assert!(
        text.contains("Explicit  1.5e+20  nan  inf  -inf  1e-5  1000.0  1000000000000000.0  1e+16"),
        "{text}"
    );
}

#[test]
fn ordinary_markdown_without_frontmatter_is_discoverable_but_not_queried() {
    let repo = fixture();
    repo.write("docs/plain.md", "# Plain\nNo metadata here.\n");
    let corpus = Corpus::load(repo.root());
    assert!(corpus.docs.iter().any(|doc| doc.key == "docs/plain.md"));
    let plain = corpus
        .docs
        .iter()
        .find(|doc| doc.key == "docs/plain.md")
        .expect("plain doc");
    assert!(plain.fm.is_none());
    assert_eq!(plain.meta.title, "Plain");
    let queried = query::execute(repo.root(), &[], None).unwrap();
    assert_eq!(queried.total, 2, "plain Markdown has no frontmatter record");
}

#[test]
fn frontmatter_parser_agrees_with_upstream_cases() {
    let text = "---\ntitle: a: b\nnode_type: plan\n---\n# Body\n";
    let fm = doc::parse_frontmatter(text).expect("frontmatter");
    assert_eq!(
        fm,
        doc::Fm::Map(vec![
            ("title".into(), doc::Fm::Str("a: b".into())),
            ("node_type".into(), doc::Fm::Str("plan".into()))
        ])
    );
    assert_eq!(doc::node_type_of(Some(&fm)), Some("plan".to_owned()));
    assert_eq!(doc::trust_tier(None), "unverified");
}
