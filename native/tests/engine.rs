use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use brain_kb_worker::engine::{Engine, EngineError};
use brain_kb_worker::Error;
use serde_json::Value;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Dir {
    path: PathBuf,
}

impl Dir {
    fn new(prefix: &str) -> Self {
        let base = brain_kb_worker::canonical_path(&std::env::temp_dir()).expect("temp dir");
        loop {
            let name = format!(
                "{prefix}{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = base.join(name);
            match fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create dir: {error}"),
            }
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent");
    }
    fs::write(path, text).expect("write fixture");
}

fn code(error: Error) -> &'static str {
    match error.downcast::<EngineError>() {
        Ok(error) => error.code(),
        Err(_) => "untyped",
    }
}

fn results(packet: &Value) -> &Vec<Value> {
    packet["results"].as_array().expect("results")
}

#[test]
fn opens_without_index_refreshes_and_reads_latest_or_revision() {
    let root = Dir::new("kb-engine-");
    let index = root.path.join(".gitmark/index.db");
    write(&root.path, "plain.md", "ordinary markdown saffron\n");
    write(
        &root.path,
        "runbooks/active.md",
        "---\ntitle: Rotation\nnode_type: runbook\nstatus: active\nverified:\n  - by: human:alice\n---\n# Certificate rotation\n\nsaffron certificate\n",
    );
    write(&root.path, "vendor/skipped.md", "vendor saffron\n");
    let mut engine = Engine::open(&root.path, &index).expect("open without index");
    assert!(!engine.ready());
    assert_eq!(engine.index_stats().expect("stats")["indexed"], false);
    assert_eq!(code(engine.search("saffron", 5).unwrap_err()), "not_found");
    assert_eq!(engine.refresh().expect("refresh")["files"], 2);
    assert!(engine.ready());
    assert!(engine.index_stats().expect("stats")["trigram"]
        .as_bool()
        .unwrap());
    let stats = engine.index_stats().expect("stats");
    assert_eq!(stats["files"], 2);
    assert!(stats["chunks"].as_i64().unwrap() >= 2);
    assert_eq!(stats["types"][0][0], "runbook");
    let check = rusqlite::Connection::open(&index).expect("index connection");
    let mode: String = check
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    assert_eq!(mode.to_lowercase(), "wal");
    let integrity: String = check
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .expect("integrity");
    assert_eq!(integrity, "ok");

    let packet = engine.search("saffron", 5).expect("search");
    let rows = results(&packet);
    assert!(!rows.is_empty());
    let hit = &rows[0];
    for field in [
        "id",
        "revision",
        "heading",
        "line",
        "offset",
        "trust",
        "status",
        "stale",
        "excerpt",
        "requiresRead",
        "body",
    ] {
        assert!(hit.get(field).is_some(), "missing {field}");
    }
    assert_eq!(hit["status"], "active");
    let plain_packet = engine.search("ordinary", 5).expect("plain search");
    let plain_hit = results(&plain_packet)
        .iter()
        .find(|row| row["id"] == "plain.md")
        .expect("plain hit");
    assert_eq!(plain_hit["status"], "");
    assert!(hit["line"].as_u64().unwrap() >= 1);
    assert!(packet["bytes"].as_u64().unwrap() <= 2048);
    assert_eq!(packet["generation"].as_str().map(str::len), Some(64));
    assert!(
        packet["evaluatedAt"].as_f64().unwrap_or(0.0) > 0.0,
        "packet must expose its query-time stale evaluation clock"
    );

    let latest = engine.read("plain.md", None).expect("latest read");
    let revision = latest["revision"].as_str().expect("revision").to_string();
    assert_eq!(latest["text"], "ordinary markdown saffron\n");
    let exact = engine
        .read("plain.md", Some(&revision))
        .expect("current revision");
    assert_eq!(exact["text"], "ordinary markdown saffron\n");
    assert_eq!(
        code(
            engine
                .read("plain.md", Some("0".repeat(64).as_str()))
                .unwrap_err()
        ),
        "revision_unavailable"
    );
    assert_eq!(
        code(engine.read("../outside.md", None).unwrap_err()),
        "invalid_input"
    );

    // Reopening must not rescan: a file added after the last refresh stays invisible until refresh.
    write(&root.path, "later.md", "later saffron\n");
    let mut reopened = Engine::open(&root.path, &index).expect("reopen");
    assert!(reopened.ready());
    assert!(reopened.search("later", 5).expect("search")["results"]
        .as_array()
        .unwrap()
        .is_empty());
    let fresh = reopened.refresh().expect("incremental refresh");
    assert_eq!(fresh["added"], 1);
    assert!(!reopened.search("later", 5).expect("search")["results"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn incremental_refresh_handles_same_size_edits_replacements_and_deletes() {
    let root = Dir::new("kb-engine-inc-");
    let index = root.path.join(".gitmark/index.db");
    let path = root.path.join("note.md");
    fs::write(&path, "alpha token\n").expect("write");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    assert_eq!(
        results(&engine.search("alpha", 5).expect("search")).len(),
        1
    );

    fs::write(&path, "bravo token\n").expect("same-size edit");
    let stats = engine.refresh().expect("refresh");
    assert_eq!(stats["updated"], 1);
    assert_eq!(stats["unchanged"], 0);
    assert!(results(&engine.search("alpha", 5).expect("search")).is_empty());
    assert_eq!(
        results(&engine.search("bravo", 5).expect("search")).len(),
        1
    );

    let staging = root.path.join("staging.md");
    fs::write(&staging, "charlie token\n").expect("stage");
    fs::rename(&staging, &path).expect("atomic replace");
    engine.refresh().expect("refresh");
    assert_eq!(
        results(&engine.search("charlie", 5).expect("search")).len(),
        1
    );

    fs::remove_file(&path).expect("delete");
    let stats = engine.refresh().expect("refresh");
    assert_eq!(stats["removed"], 1);
    assert!(results(&engine.search("charlie", 5).expect("search")).is_empty());
    assert_eq!(engine.index_stats().expect("stats")["files"], 0);
}

#[test]
fn filters_apply_before_top_k_and_match_upstream_fields() {
    let root = Dir::new("kb-engine-filter-");
    let index = root.path.join("test-index.db");
    write(
        &root.path,
        "plan.md",
        "---\nnode_type: plan\nstatus: active\nservice: api\n---\n# Plan\n\nbilling gateway billing gateway\n",
    );
    write(
        &root.path,
        "ref.md",
        "---\nnode_type: reference\nstatus: active\nservice: billing,api\n---\n# Ref\n\nbilling gateway\n",
    );
    write(
        &root.path,
        "old.md",
        "---\nnode_type: reference\nstatus: archived\nservice: other\n---\n# Old\n\nbilling gateway\n",
    );
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");

    let live = engine
        .search_raw("billing gateway", 1, None, None, None, "live")
        .expect("live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0]["path"], "ref.md");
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
        assert!(live[0].get(key).is_some(), "missing {key}");
    }
    let history = engine
        .search_raw("billing gateway", 10, None, None, None, "history")
        .expect("history");
    assert_eq!(history[0]["node_type"], "plan");

    let archived = engine
        .search_raw(
            "billing gateway",
            10,
            None,
            Some(&["archived".to_string()]),
            None,
            "all",
        )
        .expect("archived");
    assert_eq!(archived.len(), 1);
    assert_eq!(archived[0]["path"], "old.md");
    let services = engine
        .search_raw(
            "billing gateway",
            10,
            None,
            None,
            Some(&["billing".to_string()]),
            "all",
        )
        .expect("services");
    assert_eq!(services.len(), 1);
    let types = engine
        .search_raw(
            "billing gateway",
            10,
            Some(&["reference".to_string()]),
            None,
            None,
            "all",
        )
        .expect("types");
    assert!(types.iter().all(|row| row["node_type"] == "reference"));
    assert_eq!(
        code(
            engine
                .search_raw("x", 5, None, None, None, "bad")
                .unwrap_err()
        ),
        "invalid_input"
    );
}

#[test]
fn index_stats_and_stale_schema_rebuild() {
    let root = Dir::new("kb-engine-schema-");
    let index = root.path.join("old.db");
    write(
        &root.path,
        "docs/a.md",
        "---\nnode_type: reference\nservice: api\nlinks:\n  documents: [docs/b.md]\n---\n# A\n\nsee [b](b.md)\n",
    );
    write(&root.path, "docs/b.md", "# B\n\nbody\n");
    let conn = rusqlite::Connection::open(&index).expect("old db");
    conn.execute_batch("CREATE TABLE files(path TEXT PRIMARY KEY, trust TEXT);")
        .expect("old schema");
    drop(conn);
    let mut engine = Engine::open(&root.path, &index).expect("open old schema");
    let stats = engine.index_stats().expect("stats");
    assert_eq!(stats["indexed"], false);
    assert_eq!(stats["stale_schema"], true);
    assert_eq!(code(engine.search("body", 5).unwrap_err()), "not_found");
    let refreshed = engine.refresh().expect("rebuild");
    assert_eq!(refreshed["rebuilt"], true);
    let stats = engine.index_stats().expect("stats");
    assert_eq!(stats["indexed"], true);
    assert_eq!(stats["files"], 2);
    assert_eq!(stats["links"], 1);
    assert_eq!(stats["typed_links"], 1);
    assert_eq!(stats["areas"], 1);
    assert_eq!(stats["types"][0][0], "reference");
    let packet = engine.search("body", 5).expect("search");
    assert!(!results(&packet).is_empty());
}

#[test]
fn reads_unindexed_files_but_rejects_traversal_and_symlinks() {
    let root = Dir::new("kb-engine-read-");
    let index = root.path.join("test.db");
    write(&root.path, "vendor/skip.md", "# Vendor\n\nreadable\n");
    write(&root.path, "note.md", "# Note\n\nbody\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    assert!(!results(&engine.search("vendor", 5).expect("search"))
        .iter()
        .any(|row| row["id"] == "vendor/skip.md"));
    let vendor = engine.read("vendor/skip.md", None).expect("read unindexed");
    assert_eq!(vendor["text"], "# Vendor\n\nreadable\n");
    assert_eq!(
        code(engine.read("../note.md", None).unwrap_err()),
        "invalid_input"
    );
    assert_eq!(
        code(engine.read("/etc/passwd.md", None).unwrap_err()),
        "invalid_input"
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path.join("note.md"), root.path.join("linked.md"))
            .expect("symlink");
        assert_eq!(
            code(engine.read("linked.md", None).unwrap_err()),
            "not_found"
        );
    }
    assert_eq!(
        code(engine.read("missing.md", None).unwrap_err()),
        "not_found"
    );
}

#[test]
fn two_engines_share_one_index_without_losing_updates() {
    let root = Dir::new("kb-engine-share-");
    let index = root.path.join("shared.db");
    write(&root.path, "a.md", "alpha\n");
    let mut first = Engine::open(&root.path, &index).expect("open first");
    first.refresh().expect("refresh first");
    write(&root.path, "b.md", "bravo\n");
    let mut second = Engine::open(&root.path, &index).expect("open second");
    assert!(second.ready());
    second.refresh().expect("refresh second");
    assert_eq!(second.index_stats().expect("stats")["files"], 2);
    first.refresh().expect("refresh first again");
    let stats = first.index_stats().expect("stats");
    assert_eq!(stats["files"], 2);
    assert_eq!(results(&first.search("bravo", 5).expect("search")).len(), 1);
}

#[test]
fn concurrent_refreshes_do_not_duplicate_or_lose_documents() {
    let root = Dir::new("kb-engine-race-");
    let index = root.path.join("race.db");
    for number in 0..12 {
        write(
            &root.path,
            &format!("docs/{number}.md"),
            &format!("# Doc {number}\n\nshared query text {number}\n"),
        );
    }
    let mut engines = Vec::new();
    for _ in 0..4 {
        engines.push(Engine::open(&root.path, &index).expect("open"));
    }
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for engine in &mut engines {
            handles.push(scope.spawn(move || engine.refresh().expect("refresh")));
        }
        for handle in handles {
            handle.join().expect("thread");
        }
    });
    let stats = engines[0].index_stats().expect("stats");
    assert_eq!(stats["files"], 12);
    assert_eq!(
        engines[0]
            .search_raw("shared query", 20, None, None, None, "all")
            .expect("raw")
            .len(),
        12
    );
    let packet = engines[0].search("shared query", 5).expect("search");
    assert!(!results(&packet).is_empty());
    assert_eq!(
        engines[0].read("docs/0.md", None).expect("read")["id"],
        "docs/0.md"
    );
}

#[test]
fn freshness_observes_external_changes_without_rebuilding() {
    let root = Dir::new("kb-engine-fresh-");
    let index = root.path.join("fresh.db");
    write(&root.path, "a.md", "alpha\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    let clean = engine.freshness().expect("freshness");
    assert_eq!(clean["stale"], false);
    write(&root.path, "b.md", "bravo\n");
    let dirty = engine.freshness().expect("freshness");
    assert_eq!(dirty["added"], 1);
    assert_eq!(dirty["stale"], true);
    // Detection is metadata-only; the searchable snapshot remains the last refresh.
    assert!(results(&engine.search("bravo", 5).expect("search")).is_empty());
    engine.refresh().expect("refresh");
    let clean = engine.freshness().expect("freshness");
    assert_eq!(clean["stale"], false);
    assert_eq!(
        results(&engine.search("bravo", 5).expect("search")).len(),
        1
    );
}

#[test]
fn historical_revision_serves_indexed_snapshot_after_external_edit() {
    let root = Dir::new("kb-engine-history-");
    let index = root.path.join("history.db");
    write(&root.path, "note.md", "alpha revision one\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    let old = engine.read("note.md", None).expect("latest");
    let old_revision = old["revision"].as_str().expect("revision").to_string();
    assert_eq!(old["text"], "alpha revision one\n");

    write(&root.path, "note.md", "bravo revision two\n");
    let latest = engine.read("note.md", None).expect("latest after edit");
    assert_ne!(latest["revision"], old_revision);
    let historical = engine
        .read("note.md", Some(&old_revision))
        .expect("historical indexed revision");
    assert_eq!(historical["revision"], old_revision);
    assert_eq!(historical["text"], "alpha revision one\n");
    assert_eq!(
        code(
            engine
                .read("note.md", Some("0".repeat(64).as_str()))
                .unwrap_err()
        ),
        "revision_unavailable"
    );
}

fn wait_until(engine: &mut Engine, predicate: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..250 {
        let value = engine.refresh_if_changed().expect("refresh_if_changed");
        if predicate(&value) {
            return value;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!("watch did not report the expected change");
}

fn settle(engine: &mut Engine) {
    wait_until(engine, |value| value["changed"] == false);
}

#[test]
fn watcher_observes_same_size_atomic_rename_and_delete() {
    let root = Dir::new("kb-engine-watch-");
    let index = root.path.join("watch.db");
    write(&root.path, "a.md", "alpha token\n");
    write(&root.path, "b.md", "bravo token\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    let startup = engine.refresh_if_changed().expect("startup");
    assert_eq!(startup["changed"], true);
    assert_eq!(startup["fullRefresh"], true);
    settle(&mut engine);
    engine.refresh().expect("explicit refresh writes the index");
    std::thread::sleep(std::time::Duration::from_millis(100));
    settle(&mut engine);

    fs::write(root.path.join("a.md"), "gamma token\n").expect("same-size edit");
    let value = wait_until(&mut engine, |value| value["changed"] == true);
    assert_eq!(value["fullRefresh"], false);
    assert_eq!(value["updated"], 1);
    assert_eq!(
        results(&engine.search("gamma", 5).expect("search")).len(),
        1
    );
    assert!(results(&engine.search("alpha", 5).expect("search")).is_empty());

    let staging = root.path.join("staging.md");
    fs::write(&staging, "charlie token\n").expect("stage");
    fs::rename(&staging, root.path.join("b.md")).expect("atomic replace");
    wait_until(&mut engine, |value| value["changed"] == true);
    assert_eq!(
        results(&engine.search("charlie", 5).expect("search")).len(),
        1
    );
    assert!(results(&engine.search("bravo", 5).expect("search")).is_empty());

    write(&root.path, "c.md", "delta token\n");
    wait_until(&mut engine, |value| value["changed"] == true);
    fs::rename(root.path.join("c.md"), root.path.join("d.md")).expect("rename");
    wait_until(&mut engine, |value| value["changed"] == true);
    assert_eq!(
        results(&engine.search("delta", 5).expect("search")).len(),
        1
    );
    assert_eq!(
        results(&engine.search("delta", 5).expect("search"))[0]["id"],
        "d.md"
    );

    fs::remove_file(root.path.join("d.md")).expect("delete");
    wait_until(&mut engine, |value| value["changed"] == true);
    assert!(results(&engine.search("delta", 5).expect("search")).is_empty());
    assert_eq!(engine.index_stats().expect("stats")["files"], 2);
}

#[test]
fn refresh_paths_is_incremental_and_search_raw_never_syncs() {
    let root = Dir::new("kb-engine-paths-");
    let index = root.path.join("paths.db");
    write(&root.path, "a.md", "alpha token\n");
    write(&root.path, "b.md", "bravo token\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");

    fs::write(root.path.join("a.md"), "gamma token\n").expect("edit");
    assert!(engine
        .search_raw("gamma", 5, None, None, None, "all")
        .expect("raw")
        .is_empty());
    let stats = engine
        .refresh_paths(&["a.md".to_string()])
        .expect("refresh path");
    assert_eq!(stats["changed"], true);
    assert_eq!(stats["fullRefresh"], false);
    assert_eq!(stats["updated"], 1);
    assert_eq!(stats["unchanged"], 0);
    assert_eq!(
        results(&engine.search("gamma", 5).expect("search")).len(),
        1
    );

    let no_change = engine
        .refresh_paths(&["a.md".to_string()])
        .expect("no change");
    assert_eq!(no_change["changed"], false);
    std::thread::sleep(std::time::Duration::from_millis(5));
    fs::write(root.path.join("a.md"), "gamma token\n").expect("metadata-only touch");
    let touched = engine
        .refresh_paths(&["a.md".to_string()])
        .expect("metadata update");
    assert_eq!(touched["changed"], true);
    assert_eq!(touched["fullRefresh"], false);
    assert_eq!(engine.freshness().expect("freshness")["stale"], false);
    let ignored = engine
        .refresh_paths(&[".gitmark/index.db".to_string()])
        .expect("ignored index path");
    assert_eq!(ignored["changed"], false);
    let own_index = engine
        .refresh_paths(&["paths.db".to_string(), "paths.db-wal".to_string()])
        .expect("ignored own index artifacts");
    assert_eq!(own_index["changed"], false);

    write(&root.path, "c.md", "delta token\n");
    let directory_event = engine
        .refresh_paths(&[".".to_string()])
        .expect("full fallback");
    assert_eq!(directory_event["fullRefresh"], true);
    assert_eq!(directory_event["added"], 1);
    assert_eq!(
        results(&engine.search("delta", 5).expect("search")).len(),
        1
    );
}

#[test]
fn startup_sync_sees_changes_made_before_first_runtime_search() {
    let root = Dir::new("kb-engine-startup-");
    let index = root.path.join("startup.db");
    write(&root.path, "a.md", "alpha token\n");
    let mut writer = Engine::open(&root.path, &index).expect("open");
    writer.refresh().expect("refresh");
    drop(writer);
    fs::write(root.path.join("a.md"), "bravo token\n").expect("edit while resident");

    let mut engine = Engine::open(&root.path, &index).expect("reopen");
    let startup = engine.refresh_if_changed().expect("startup sync");
    assert_eq!(startup["changed"], true);
    assert_eq!(startup["fullRefresh"], true);
    assert_eq!(
        results(&engine.search("bravo", 5).expect("search")).len(),
        1
    );
    assert!(results(&engine.search("alpha", 5).expect("search")).is_empty());
}

#[test]
fn search_raw_all_returns_every_fused_file_for_negative_k() {
    let root = Dir::new("kb-engine-all-");
    let index = root.path.join("all.db");
    for number in 0..70 {
        write(
            &root.path,
            &format!("docs/{number}.md"),
            &format!("# Doc {number}\n\nshared query token {number}\n"),
        );
    }
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    let all = engine
        .search_raw_all("shared query", None, None, None, "all")
        .expect("all rows");
    assert!(
        all.len() > 60,
        "all fused rows must not be truncated to a fixed 60; fuzzy uses N*2 like Python"
    );
    let limited = engine
        .search_raw("shared query", 5, None, None, None, "all")
        .expect("limited");
    assert_eq!(limited.len(), 5);
    for (head, limited) in all.iter().take(5).zip(&limited) {
        assert_eq!(head["path"], limited["path"]);
    }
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
        assert!(all[0].get(key).is_some(), "missing {key}");
    }
}

#[test]
fn refresh_if_changed_creates_the_index_on_first_runtime_call() {
    let root = Dir::new("kb-engine-first-");
    let index = root.path.join("first.db");
    write(&root.path, "note.md", "alpha token\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    let startup = engine.refresh_if_changed().expect("startup");
    assert_eq!(startup["changed"], true);
    assert_eq!(startup["fullRefresh"], true);
    assert_eq!(startup["files"], 1);
    assert_eq!(startup["watched"], true);
    settle(&mut engine);
    assert_eq!(
        results(&engine.search("alpha", 5).expect("search")).len(),
        1
    );
}

#[test]
fn status_scalar_is_preserved_in_packet_and_filters() {
    let root = Dir::new("kb-engine-status-");
    let index = root.path.join("status.db");
    write(&root.path, "plain.md", "# Plain\n\nplainneedle\n");
    write(
        &root.path,
        "spaced.md",
        "---\nstatus: \" active \"\n---\n# Spaced\n\nspacedneedle\n",
    );
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");

    let plain = engine.search("plainneedle", 5).expect("plain packet");
    assert_eq!(results(&plain)[0]["status"], "");
    let spaced = engine.search("spacedneedle", 5).expect("spaced packet");
    assert_eq!(results(&spaced)[0]["status"], " active ");

    let active = engine
        .search_raw(
            "spacedneedle",
            5,
            None,
            Some(&["active".to_string()]),
            None,
            "all",
        )
        .expect("active filter");
    assert!(active.is_empty(), "trimmed status must not match");
    let exact = engine
        .search_raw(
            "spacedneedle",
            5,
            None,
            Some(&[" active ".to_string()]),
            None,
            "all",
        )
        .expect("exact filter");
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0]["status"], " active ");
}

#[test]
fn malformed_frontmatter_is_indexed_with_bounded_diagnostic() {
    let root = Dir::new("kb-engine-diagnostic-");
    let index = root.path.join("diagnostic.db");
    let text = "---\ntitle: a: b\nstatus: active\n---\n# Body\n\nquasi needle\n";
    write(&root.path, "quasi.md", text);
    let mut engine = Engine::open(&root.path, &index).expect("open");
    let stats = engine.refresh().expect("refresh");
    assert_eq!(stats["diagnosticCount"], 1);
    let diagnostics = stats["diagnostics"].as_array().expect("diagnostics");
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0]["path"], "quasi.md");
    assert!(diagnostics[0]["diagnostic"]
        .as_str()
        .expect("diagnostic")
        .starts_with("invalid_frontmatter"));
    let indexed = engine.index_stats().expect("stats");
    assert_eq!(indexed["diagnosticCount"], 1);
    assert_eq!(indexed["diagnostics"][0]["path"], "quasi.md");
    let packet = engine.search("quasi", 5).expect("search");
    let hit = &results(&packet)[0];
    assert_eq!(hit["id"], "quasi.md");
    assert_eq!(hit["status"], "active");
    assert!(hit["body"].as_str().expect("body").contains("quasi needle"));
    let read = engine.read("quasi.md", None).expect("read");
    assert_eq!(read["text"], text);
    engine
        .refresh()
        .expect("no-op refresh keeps persisted diagnostic");
    assert_eq!(engine.index_stats().expect("stats")["diagnosticCount"], 1);
}

#[test]
fn structural_changes_reresolve_raw_links_and_ambiguous_basenames() {
    let root = Dir::new("kb-engine-links-");
    let index = root.path.join("links.db");
    write(&root.path, "a.md", "# A\n\n[shared](shared.md)\n");
    write(&root.path, "docs/shared.md", "# Shared\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    assert_eq!(engine.index_stats().expect("stats")["links"], 1);

    write(&root.path, "other/shared.md", "# Other shared\n");
    engine
        .refresh_paths(&["other/shared.md".to_string()])
        .expect("add ambiguous basename");
    assert_eq!(
        engine.index_stats().expect("stats")["links"],
        0,
        "ambiguous basename must stop resolving through the unique fallback"
    );
    engine
        .refresh()
        .expect("full refresh agrees with raw re-resolution");
    assert_eq!(engine.index_stats().expect("stats")["links"], 0);

    fs::remove_file(root.path.join("other/shared.md")).expect("remove ambiguous");
    engine
        .refresh_paths(&["other/shared.md".to_string()])
        .expect("remove ambiguous basename");
    assert_eq!(engine.index_stats().expect("stats")["links"], 1);

    // Direct-path links survive unrelated additions and disappear with their target.
    write(
        &root.path,
        "direct.md",
        "---\nlinks:\n  documents: [docs/shared.md]\n---\n# Direct\n\n[shared](docs/shared.md)\n",
    );
    engine
        .refresh_paths(&["direct.md".to_string()])
        .expect("add direct link");
    assert_eq!(engine.index_stats().expect("stats")["links"], 2);
    fs::remove_file(root.path.join("docs/shared.md")).expect("remove target");
    engine
        .refresh_paths(&["docs/shared.md".to_string()])
        .expect("remove target");
    assert_eq!(engine.index_stats().expect("stats")["links"], 0);
}

#[test]
fn filtered_search_keeps_target_beyond_sixty_candidates() {
    let root = Dir::new("kb-engine-filtered-candidates-");
    let index = root.path.join("filtered.db");
    for number in 0..70 {
        write(
            &root.path,
            &format!("plans/{number}.md"),
            &format!(
                "---\nnode_type: plan\nstatus: active\n---\n# Plan {number}\n\nsharedneedle plan body {number}\n"
            ),
        );
    }
    write(
        &root.path,
        "reference/target.md",
        "---\nnode_type: reference\nstatus: active\n---\n# Target\n\nsharedneedle reference body\n",
    );
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    let filtered = engine
        .search_raw(
            "sharedneedle",
            1,
            Some(&["reference".to_string()]),
            None,
            None,
            "live",
        )
        .expect("filtered");
    assert_eq!(
        filtered.len(),
        1,
        "filtered result must not be hidden behind 60 plans"
    );
    assert_eq!(filtered[0]["path"], "reference/target.md");
    let unfiltered = engine
        .search_raw("sharedneedle", 1, None, None, None, "live")
        .expect("unfiltered");
    assert_eq!(unfiltered.len(), 1);
}

#[test]
fn index_stats_type_ties_are_deterministic_count_desc_then_name() {
    let root = Dir::new("kb-engine-types-");
    let index = root.path.join("types.db");
    write(&root.path, "a.md", "---\nnode_type: zzz\n---\n# A\n");
    write(&root.path, "b.md", "---\nnode_type: aaa\n---\n# B\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");
    let types = engine.index_stats().expect("stats")["types"]
        .as_array()
        .expect("types")
        .clone();
    assert_eq!(types[0][0], "aaa");
    assert_eq!(types[1][0], "zzz");
}

#[test]
fn already_wal_reader_opens_and_reads_under_active_writer() {
    let root = Dir::new("kb-engine-wal-reader-");
    let index = root.path.join("wal-reader.db");
    write(&root.path, "a.md", "alpha needle\n");
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("refresh");

    let writer = rusqlite::Connection::open(&index).expect("writer connection");
    writer
        .execute_batch("BEGIN IMMEDIATE")
        .expect("hold writer");
    let started = std::time::Instant::now();
    let mut reader = Engine::open(&root.path, &index).expect("open reader while writer holds lock");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "WAL open must not request a writer lock: {:?}",
        started.elapsed()
    );
    assert!(reader.ready());
    assert_eq!(reader.index_stats().expect("stats")["files"], 1);
    let packet = reader
        .search("alpha", 5)
        .expect("read while writer holds lock");
    assert_eq!(results(&packet).len(), 1);
    assert_eq!(
        reader
            .search_raw("alpha", 5, None, None, None, "all")
            .expect("mapped row read while writer holds lock")
            .len(),
        1
    );
    writer.execute_batch("ROLLBACK").expect("release writer");
}

#[test]
fn one_sided_rename_notifications_keep_the_document_searchable() {
    let root = Dir::new("kb-rename-events-");
    let index = root.path.join("index.db");
    write(&root.path, "before.md", "distinctiverename token\n");
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .arg("-C")
            .arg(&root.path)
            .args(args)
            .status()
            .expect("git")
            .success());
    };
    git(&["init", "--quiet"]);
    git(&["add", "before.md"]);
    let mut engine = Engine::open(&root.path, &index).expect("open");
    engine.refresh().expect("index");

    fs::rename(root.path.join("before.md"), root.path.join("after.md")).expect("rename");
    engine
        .refresh_paths(&["before.md".to_owned()])
        .expect("old-name event");
    let packet = engine
        .search("distinctiverename", 5)
        .expect("search after old-name event");
    assert_eq!(results(&packet).len(), 1);
    assert_eq!(results(&packet)[0]["id"], "after.md");
    git(&["add", "after.md"]);

    fs::rename(root.path.join("after.md"), root.path.join("final.md")).expect("rename again");
    engine
        .refresh_paths(&["final.md".to_owned()])
        .expect("new-name event");
    let packet = engine
        .search("distinctiverename", 5)
        .expect("search after new-name event");
    assert_eq!(results(&packet).len(), 1);
    assert_eq!(results(&packet)[0]["id"], "final.md");
    assert_eq!(engine.index_stats().expect("stats")["files"], 1);
}
