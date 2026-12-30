#[cfg(unix)]
use brain_kb_worker::host;
use brain_kb_worker::host::Binding;
use brain_kb_worker::runtime::{uuid, Runtime};
use serde_json::{json, Value};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::PathBuf;

struct Fixture {
    root: PathBuf,
    binding: Binding,
}
impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("brain-runtime-{}", uuid().unwrap()));
        fs::create_dir(&root).unwrap();
        let root = brain_kb_worker::canonical_path(&root).unwrap();
        let kb = root.join("notes");
        let state = root.join("state");
        fs::create_dir(&kb).unwrap();
        fs::create_dir(&state).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        Self {
            root,
            binding: Binding {
                project: "runtime".into(),
                worktrees: vec![],
                state_dir: state,
                kb_root: kb,
                conversation_memory: false,
            },
        }
    }
    fn open(&self) -> Runtime {
        Runtime::open(self.binding.clone()).unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn pi_observe(runtime: &mut Runtime, root: &std::path::Path, call: &str, passed: bool) -> Value {
    runtime.observe_scoped("pi-test", "pi", &json!({
        "toolName":"bash", "toolCallId":call, "input":{"command":"cargo test"},
        "isError":!passed, "content":[{"type":"text", "text":if passed {"5 passed"} else {"1 failed"}}]
    }), root).unwrap()
}

#[test]
fn pi_filters_checkpoints_before_limiting_and_keeps_manual_search_complete() {
    let f = Fixture::new();
    let mut rt = f.open();
    for i in 0..11 {
        let request = format!("task-{i}");
        let (kind, key, summary) = if i < 5 {
            ("memory", "fact", "cobalt reference with many extra words")
        } else {
            ("checkpoint", "checkpoint", "cobalt")
        };
        rt.journal_call("seed","put",&json!({"request":request,"input":{"kind":kind,"key":key,"operation":"put","summary":summary,"next":"inspect","refs":[],"externalId":"user","outcome":"unknown","expected":0}})).unwrap();
    }
    let manual = rt
        .tool("reader", "brain_recall", &json!({"query":"cobalt"}))
        .unwrap();
    assert_eq!(manual.as_array().unwrap().len(), 5);
    assert_eq!(manual[0]["key"], "checkpoint");
    rt.command_scoped("reader", "pi", "use task-6").unwrap();
    let turn = rt
        .begin_turn_with_origin("reader", "pi", "pi-rpc", "cobalt")
        .unwrap();
    let rows = turn["recent"].as_array().unwrap();
    // Five identical memory items across independent tasks need one model slot.
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["request"], "task-6");
    assert!(rows[1..].iter().all(|r| r["key"] == "fact"));
    assert_eq!(turn["trace"][0]["channel"], "checkpoint");
}

#[test]
fn pi_automatic_writes_require_consent_direct_input_and_safe_evidence() {
    for (enabled, kind, prompt) in [
        (false, "pi-interactive", "remember: Keep the old schema"),
        (true, "pi-indirect", "remember: Keep the old schema"),
        (true, "pi-interactive", "remember: password=example123456"),
        (true, "pi-interactive", "не запоминай"),
        (true, "pi-interactive", ""),
    ] {
        let mut f = Fixture::new();
        f.binding.conversation_memory = enabled;
        let mut runtime = f.open();
        let reply = runtime
            .begin_turn_with_origin("pi-test", "pi", kind, prompt)
            .unwrap();
        assert!(reply.get("automatic").is_none());
        assert!(pi_observe(&mut runtime, &f.root, "run", true)
            .get("automatic")
            .is_none());
        assert_eq!(
            runtime.tool("reader", "brain_recall", &json!({})).unwrap(),
            json!([])
        );
    }
    let mut f = Fixture::new();
    f.binding.conversation_memory = true;
    let mut runtime = f.open();
    let rpc = runtime
        .begin_turn_with_origin(
            "pi-test",
            "pi",
            "pi-rpc",
            "remember: rpc is not direct user input",
        )
        .unwrap();
    assert_eq!(rpc["confirmation"]["quote"], "rpc is not direct user input");
    assert!(rpc.get("automatic").is_none());
    assert_eq!(
        runtime.tool("reader", "brain_recall", &json!({})).unwrap(),
        json!([])
    );
    let pending = json!({"toolName":"bash","toolCallId":"pending","input":{"command":"gh run view 42 --json databaseId,status,conclusion"},"content":[{"type":"text","text":"{\"databaseId\":42,\"status\":\"queued\",\"conclusion\":null}"}]});
    let obs = runtime
        .observe_scoped("pi-test", "pi", &pending, &f.root)
        .unwrap();
    assert_eq!(obs["terminal"], false);
    assert!(obs.get("automatic").is_none());
    assert_eq!(obs["checkpoint"]["key"], "auto-progress");
    runtime.command_scoped("pi-test", "pi", "leave").unwrap();
    runtime
        .begin_turn_with_origin("pi-test", "pi", "pi-interactive", "Запомни: detached task")
        .unwrap();
    assert!(pi_observe(&mut runtime, &f.root, "detached", true)
        .get("automatic")
        .is_none());
    let rows = runtime.tool("reader", "brain_recall", &json!({})).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["outcome"], "unknown");
    assert_eq!(rows[0]["quote"], "GitHub Actions run 42: queued");
}

#[test]
fn pi_rpc_confirmation_is_bound_to_the_pending_turn_and_does_not_grant_direct_origin() {
    let mut f = Fixture::new();
    f.binding.conversation_memory = true;
    let mut rt = f.open();
    let turn = |rt: &mut Runtime, text| {
        rt.begin_turn_with_origin("rpc", "pi", "pi-rpc", text)
            .unwrap()
    };
    let first = turn(&mut rt, "Remember: old queue design");
    let next = turn(&mut rt, "Remember: new queue design");
    let old = first["confirmation"]["challenge"].as_str().unwrap();
    let live = next["confirmation"]["challenge"].as_str().unwrap();
    assert!(rt.confirm_rpc_quote("rpc", "pi", old).is_err());
    assert!(rt.confirm_rpc_quote("other", "pi", live).is_err());
    let saved = rt.confirm_rpc_quote("rpc", "pi", live).unwrap();
    assert_eq!(saved["source"], "rpc-ui-confirmed");
    assert!(rt.confirm_rpc_quote("rpc", "pi", live).is_err());
    assert!(rt.tool_scoped("rpc", "pi", "brain_remember", &json!({
        "quote":"new queue design","decision":"queue/design","expected":0,"operation":uuid().unwrap()
    })).is_err());
    assert_eq!(
        rt.tool("reader", "brain_recall", &json!({"query":"queue"}))
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for text in ["не запоминай", "Remember: another design"] {
        assert!(turn(&mut rt, text).get("confirmation").is_none());
    }
}

#[test]
fn pi_pending_recovery_is_versioned_unambiguous_and_revocable() {
    let mut f = Fixture::new();
    f.binding.conversation_memory = true;
    let mut a = f.open();
    let mut b = f.open();
    let start = |rt: &mut Runtime, id, text| {
        rt.begin_turn_with_origin(id, "pi", "pi-interactive", text)
            .unwrap()
    };
    let put = start(
        &mut a,
        "owner",
        "Pending: Cobalt migration; next: inspect schema",
    );
    assert_eq!(put["automatic"]["version"], 1);
    let resumed = start(&mut b, "new", "continue");
    assert_eq!(resumed["restored"], "owner");
    assert_eq!(resumed["recent"][0]["next"], "inspect schema");
    assert_eq!(
        start(
            &mut a,
            "owner",
            "Pending: Cobalt migration; next: verify fixtures"
        )["automatic"]["reason"],
        "checkpoint-version-conflict"
    );
    assert_eq!(
        start(
            &mut b,
            "new",
            "Pending@1: Cobalt migration; next: verify fixtures"
        )["automatic"]["version"],
        2
    );
    start(&mut a, "other", "Pending: Quartz audit; next: read logs");
    let ambiguous = start(&mut b, "fresh", "continue");
    assert_eq!(ambiguous["recovery"], "ambiguous-checkpoints");
    assert!(ambiguous["recent"].as_array().unwrap().is_empty());
    assert_eq!(
        start(&mut b, "new", "Resolved@2: Cobalt migration")["automatic"]["version"],
        3
    );
    assert_eq!(start(&mut a, "later", "continue")["restored"], "other");
    a.command_scoped("other", "pi", "retract auto-checkpoint 1")
        .unwrap();
    assert_eq!(
        start(&mut b, "newest", "continue")["recovery"],
        "no-pending-checkpoint"
    );
}

#[test]
fn pi_decisions_and_retracted_progress_keep_only_live_evidence() {
    let mut f = Fixture::new();
    f.binding.conversation_memory = true;
    let mut rt = f.open();
    let start = |rt: &mut Runtime, text| {
        rt.begin_turn_with_origin("pi-test", "pi", "pi-interactive", text)
            .unwrap()
    };
    assert_eq!(
        start(&mut rt, "Decision: build/strategy = mineral additive")["automatic"]["version"],
        1
    );
    assert_eq!(
        start(&mut rt, "Decision: build/strategy = quartz only")["automatic"]["reason"],
        "decision-version-conflict"
    );
    assert_eq!(
        start(&mut rt, "Decision: build/strategy@1 = quartz only")["automatic"]["version"],
        2
    );
    assert_eq!(
        start(&mut rt, "Decision: build/strategy@1 = quartz only")["automatic"]["version"],
        2
    );
    assert!(start(&mut rt, "mineral additive")["recent"]
        .as_array()
        .unwrap()
        .is_empty());
    let observation = pi_observe(&mut rt, &f.root, "test", true);
    assert_eq!(
        start(&mut rt, "cargo test")["recent"][0]["quote"],
        "Tests passed: cargo test"
    );
    rt.command_scoped(
        "pi-test",
        "pi",
        &format!(
            "retract {} 1",
            observation["automatic"]["key"].as_str().unwrap()
        ),
    )
    .unwrap();
    assert!(start(&mut rt, "cargo test")["recent"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn pi_compiler_diagnostics_do_not_collapse_a_later_recovery() {
    let mut f = Fixture::new();
    f.binding.conversation_memory = true;
    let mut rt = f.open();
    rt.begin_turn_with_origin("pi-test", "pi", "pi-rpc", "Check the build")
        .unwrap();
    let mut check = |call: &str, failure: bool| {
        rt.observe_scoped("pi-test", "pi", &json!({
            "toolName":"bash", "toolCallId":call, "input":{"command":"cargo check"},
            "isError":failure, "content":[{"type":"text","text":if failure {"error[E0308]: type mismatch"} else {"Finished `dev` profile in 0.1s"}}]
        }), &f.root).unwrap()
    };
    let first = check("initial", false);
    assert_eq!(check("failed", true)["checkpoint"]["version"], 2);
    let recovered = check("recovered", false);
    assert_ne!(first["automatic"]["key"], recovered["automatic"]["key"]);
    assert_eq!(recovered["checkpoint"]["version"], 3);
    assert_eq!(check("repeat", false)["automatic"]["consolidated"], true);
    let resumed = rt
        .begin_turn_with_origin("pi-test", "pi", "pi-rpc", "continue")
        .unwrap();
    assert_eq!(
        resumed["recent"][0]["quote"],
        "Verification passed: cargo check"
    );
}

#[test]
fn pi_test_history_separates_revisions_and_deduplicates_replayed_confirmations() {
    let mut f = Fixture::new();
    f.binding.conversation_memory = true;
    let mut rt = f.open();
    rt.begin_turn_with_origin("pi-test", "pi", "pi-interactive", "Run tests")
        .unwrap();
    let run = |rt: &mut Runtime, call: &str, rev: &str, pass: bool| {
        rt.observe_scoped("pi-test","pi", &json!({
        "toolName":"bash","toolCallId":call,"input":{"command":"cargo test"},"revision":rev,
        "isError":!pass,"content":[{"type":"text","text": if pass {"4 passed"} else {"1 failed"}}]
    }),&f.root)
    };
    let rev = "a".repeat(40);
    let first = run(&mut rt, "one", &rev, true).unwrap();
    let second = run(&mut rt, "two", &rev, true).unwrap();
    assert_eq!(second["automatic"]["key"], first["automatic"]["key"]);
    run(&mut rt, "three", &rev, false).unwrap();
    run(&mut rt, "two", &rev, true).unwrap(); // timed-out call after a transition
    let list = rt.command_scoped("pi-test", "pi", "list").unwrap();
    let list = list.as_array().unwrap();
    assert_eq!(list.iter().filter(|e| e["kind"] == "memory").count(), 2);
    assert_eq!(
        list.iter().find(|e| e["key"] == "auto-progress").unwrap()["version"],
        2
    );
    let pass = run(&mut rt, "four", &rev, true).unwrap();
    let other = run(&mut rt, "five", &"b".repeat(40), true).unwrap();
    assert_ne!(other["automatic"]["key"], pass["automatic"]["key"]);
    let rows = rt
        .tool("reader", "brain_recall", &json!({"query":"cargo"}))
        .unwrap();
    let row = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["key"] == first["automatic"]["key"])
        .unwrap();
    assert_eq!(row["testedRevision"], rev);
    assert_eq!(row["confirmations"], 2);
    assert!(row["lastConfirmed"].is_string());
    rt.command_scoped(
        "pi-test",
        "pi",
        &format!("retract {} 1", row["key"].as_str().unwrap()),
    )
    .unwrap();
    assert!(run(&mut rt, "two", &rev, true).is_err());
}

#[test]
fn decisions_require_direct_quotes_and_a_fresh_read_across_agents() {
    let f = Fixture::new();
    let mut a = f.open();
    let mut b = f.open();
    let quote = "Use bun for builds";
    let key = "build/package_manager";
    let make = |text: &str, expected: u64, op: &str| json!({"quote":text,"decision":key,"operation":op,"expected":expected});
    a.begin_turn("one", quote).unwrap();
    a.tool("one", "brain_remember", &make(quote, 0, "init"))
        .unwrap();
    let read = json!({"type":"entry","request":"project-decisions","key":key});
    a.begin_turn("one", "Use npm instead").unwrap();
    b.begin_turn("two", "Use yarn instead").unwrap();
    let update = make("Use npm instead", 1, "update");
    assert!(a.tool("one", "brain_remember", &update).is_err());
    a.tool("one", "brain_read", &read).unwrap();
    b.tool("two", "brain_read", &read).unwrap();
    assert_eq!(
        a.tool("one", "brain_remember", &update).unwrap()["version"],
        2
    );
    assert_eq!(
        a.tool("one", "brain_remember", &update).unwrap()["version"],
        2
    );
    let conflict = b
        .tool(
            "two",
            "brain_remember",
            &make("Use yarn instead", 1, "other"),
        )
        .unwrap_err();
    assert!(conflict
        .to_string()
        .contains("brain_read request=project-decisions"));
    assert_eq!(
        b.tool("two", "brain_read", &read).unwrap()["summary"],
        "Use npm instead"
    );
    assert_eq!(
        b.tool("two", "brain_recall", &json!({"query":"bun"}))
            .unwrap(),
        json!([])
    );
    b.begin_turn("two", "do not remember: Use yarn instead")
        .unwrap();
    assert!(b
        .tool(
            "two",
            "brain_remember",
            &make("Use yarn instead", 2, "paused")
        )
        .is_err());
}

#[test]
fn pi_consolidation_preserves_transitions_proof_and_task_boundaries() {
    let mut f = Fixture::new();
    f.binding.conversation_memory = true;
    let mut runtime = f.open();
    runtime
        .begin_turn_with_origin("pi-test", "pi", "pi-interactive", "Run tests")
        .unwrap();
    let first = pi_observe(&mut runtime, &f.root, "run1", true);
    let mut other = f.open();
    other
        .begin_turn_with_origin("pi-test", "pi", "pi-interactive", "Repeat")
        .unwrap();
    let duplicate = pi_observe(&mut other, &f.root, "run2", true);
    assert_eq!(duplicate["automatic"]["consolidated"], true);
    assert_eq!(duplicate["automatic"]["key"], first["automatic"]["key"]);
    assert_eq!(
        duplicate["automatic"]["provenance"]["receipt"],
        first["receipt"]
    );
    assert_ne!(first["receipt"], duplicate["receipt"]);
    assert_eq!(
        pi_observe(&mut runtime, &f.root, "run3", false)["automatic"]["consolidated"],
        false
    );
    assert_eq!(
        pi_observe(&mut other, &f.root, "run4", true)["automatic"]["consolidated"],
        false
    );
    let rows = runtime.command_scoped("pi-test", "pi", "list").unwrap();
    assert_eq!(
        rows.as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "memory")
            .count(),
        3
    );
    runtime.command_scoped("pi-test", "pi", "new").unwrap();
    runtime
        .begin_turn_with_origin("pi-test", "pi", "pi-interactive", "Run again")
        .unwrap();
    let separate = pi_observe(&mut runtime, &f.root, "run5", true);
    assert_ne!(
        separate["automatic"]["request"],
        first["automatic"]["request"]
    );
    let rows = runtime.command_scoped("pi-test", "pi", "list").unwrap();
    assert_eq!(
        rows.as_array()
            .unwrap()
            .iter()
            .filter(|e| e["kind"] == "memory")
            .count(),
        1
    );
}

#[test]
fn equivalent_notes_require_identical_evidence_and_preserve_the_original() {
    let f = Fixture::new();
    let mut runtime = f.open();
    let args = json!({"note":"Keep backups", "userEvidence":"retain copies"});
    runtime.begin_turn("owner", "Please retain copies").unwrap();
    let original = runtime.tool("owner", "brain_remember", &args).unwrap();
    runtime
        .begin_turn("owner", "Always retain copies before writes")
        .unwrap();
    let again = runtime.tool("owner", "brain_remember", &args).unwrap();
    assert_eq!(again["consolidated"], true);
    assert_eq!(original["provenance"], again["provenance"]);
    let changed = runtime
        .tool(
            "owner",
            "brain_remember",
            &json!({"note":"Keep backups", "userEvidence":"retain copies before writes"}),
        )
        .unwrap();
    assert_eq!(changed["consolidated"], false);
    assert_eq!(
        runtime
            .command("owner", "list")
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        2
    );
}

#[test]
fn concept_channel_retrieves_without_common_tokens_and_honours_retraction() {
    let f = Fixture::new();
    fs::write(
        f.binding.kb_root.join("ops.md"),
        "Rollback requires an immutable revision",
    )
    .unwrap();
    let mut runtime = f.open();
    let quote = "Revert to previous build";
    runtime.begin_turn("writer", quote).unwrap();
    let key = runtime
        .tool("writer", "brain_remember", &json!({"quote":quote}))
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();
    let query = json!({"query":"откатить"});
    let context = runtime.tool("reader", "brain_context", &query).unwrap();
    assert_eq!(context["results"][0]["id"], "ops.md");
    assert_eq!(
        runtime.begin_turn("reader", "откатить").unwrap()["recent"][0]["quote"],
        quote
    );
    runtime
        .command("writer", &format!("retract {key} 1"))
        .unwrap();
    assert_eq!(
        runtime.tool("reader", "brain_recall", &query).unwrap(),
        json!([])
    );
    assert!(runtime
        .set_concepts(vec![vec!["x".into(), "not a token".into()]])
        .is_err());
}

#[test]
fn subagents_read_and_write_shared_history_without_capture_or_approval() {
    let fixture = Fixture::new();
    let mut first = fixture.open();
    let mut second = fixture.open();
    let quote = "Keep stable export ordering for equal timestamps";
    first.begin_turn("main", quote).unwrap();
    let saved = first
        .tool("main", "brain_remember", &json!({"quote":quote}))
        .unwrap();
    let hits = second
        .tool(
            "subagent",
            "brain_recall",
            &json!({"query":"export ordering"}),
        )
        .unwrap();
    assert_eq!(hits[0]["quote"], quote);
    let row = second
        .tool(
            "subagent",
            "brain_read",
            &json!({"type":"entry","request":"main","key":saved["key"]}),
        )
        .unwrap();
    assert_eq!(row["summary"], quote);
    second
        .begin_turn("subagent", "Regression fixture verifies Unicode offsets")
        .unwrap();
    second
        .tool(
            "subagent",
            "brain_remember",
            &json!({"quote":"Regression fixture verifies Unicode offsets"}),
        )
        .unwrap();
    let hits = first
        .tool("main", "brain_recall", &json!({"query":"Unicode offsets"}))
        .unwrap();
    assert_eq!(hits[0]["session"], "subagent");
}

#[test]
fn task_selection_is_per_session_and_existing_memory_remains_readable_when_paused() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    let main = runtime.command("main", "new").unwrap()["selected"]
        .as_str()
        .unwrap()
        .to_owned();
    let child = runtime.command("child", "new").unwrap()["selected"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(main, child);
    let quote = "Rollback is pending; verify the deployed revision";
    runtime.begin_turn("main", quote).unwrap();
    let saved = runtime
        .tool("main", "brain_remember", &json!({"quote":quote}))
        .unwrap();
    assert_eq!(saved["request"], main);
    runtime
        .begin_turn("child", "do not remember this turn")
        .unwrap();
    let hits = runtime
        .tool("child", "brain_recall", &json!({"query":"Rollback"}))
        .unwrap();
    assert_eq!(hits[0]["quote"], quote);
    let error = runtime
        .tool(
            "child",
            "brain_remember",
            &json!({"quote":"do not remember this turn"}),
        )
        .unwrap_err();
    assert!(error.to_string().contains("paused"));
    assert_eq!(runtime.command("main", "status").unwrap()["selected"], main);
}

#[test]
fn latest_documents_are_readable_without_metadata_or_approved_hash() {
    let fixture = Fixture::new();
    let path = fixture.binding.kb_root.join("runbook.md");
    fs::write(&path, "# Recovery\nInspect the current deployment.\n").unwrap();
    let mut runtime = fixture.open();
    let source = runtime
        .tool(
            "child",
            "brain_read",
            &json!({"type":"source","id":"runbook.md"}),
        )
        .unwrap();
    assert!(source["text"].as_str().unwrap().contains("Inspect"));
    let revision = source["revision"].as_str().unwrap().to_owned();
    fs::write(
        &path,
        "---\nstatus: deprecated\n---\n# Recovery\nUse the revised procedure.\n",
    )
    .unwrap();
    let latest = runtime
        .tool(
            "child",
            "brain_read",
            &json!({"type":"source","id":"runbook.md"}),
        )
        .unwrap();
    assert_ne!(latest["revision"], revision);
    assert!(latest["text"].as_str().unwrap().contains("revised"));
    let error = runtime
        .tool(
            "child",
            "brain_read",
            &json!({"type":"source","id":"runbook.md","revision":revision}),
        )
        .unwrap_err();
    assert!(error.to_string().contains("revision"));
    let packet = runtime
        .tool(
            "child",
            "brain_context",
            &json!({"query":"Recovery revised"}),
        )
        .unwrap();
    assert_eq!(packet["results"][0]["id"], "runbook.md");
}

#[test]
fn capture_screening_does_not_hide_existing_files_or_close_history() {
    let fixture = Fixture::new();
    let content = format!("Authorization: Bearer {}\n", "fixture".repeat(4));
    fs::write(fixture.binding.kb_root.join("existing.md"), &content).unwrap();
    let mut runtime = fixture.open();
    runtime.begin_turn("child", &content).unwrap();
    assert!(runtime
        .tool("child", "brain_remember", &json!({"quote":content.trim()}))
        .is_err());
    assert_eq!(
        runtime
            .tool(
                "child",
                "brain_read",
                &json!({"type":"source","id":"existing.md"})
            )
            .unwrap()["text"],
        content
    );
    assert!(runtime
        .tool("child", "brain_recall", &json!({"query":""}))
        .is_ok());
}

#[test]
fn host_receipt_is_session_local_and_unknown_outcomes_cannot_be_promoted() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    runtime
        .begin_turn("a", "Check the staging operation")
        .unwrap();
    runtime
        .begin_turn("b", "Check the staging operation")
        .unwrap();
    let event = json!({"toolName":"bash","toolCallId":"ci-call","isError":false,"input":{"command":"gh run view 42 --json databaseId,status,conclusion"},"content":[{"type":"text","text":r#"{"databaseId":42,"status":"in_progress","conclusion":""}"#}]});
    let observation = runtime.observe("a", &event, &fixture.root).unwrap();
    let args = json!({"expected":0,"operation":uuid().unwrap(),"summary":observation["source"],"next":"Check the final job conclusion","refs":[],"externalId":"42","outcome":"observed","receipt":observation["receipt"]});
    assert!(runtime
        .tool("a", "brain_checkpoint", &args)
        .unwrap_err()
        .to_string()
        .contains("unknown"));
    assert!(runtime
        .tool("b", "brain_checkpoint", &args)
        .unwrap_err()
        .to_string()
        .contains("receipt"));
    let mut unknown = args.clone();
    unknown["outcome"] = json!("unknown");
    let saved = runtime.tool("a", "brain_checkpoint", &unknown).unwrap();
    assert_eq!(saved["version"], 1);
    runtime
        .begin_turn("a", "A new turn has no prior receipts")
        .unwrap();
    assert!(runtime.tool("a", "brain_checkpoint", &unknown).is_err());
}

#[test]
#[cfg(unix)]
fn source_observations_do_not_claim_symlinks_or_outside_files_as_project_evidence() {
    let fixture = Fixture::new();
    fs::write(fixture.root.join("parser.rs"), "fn parse() {}\n").unwrap();
    symlink("parser.rs", fixture.root.join("link.rs")).unwrap();
    let observe = |path: &str| -> Option<host::Observation> {
        host::observe(
            &json!({"toolName":"read","toolCallId":"read-1","isError":false,"input":{"path":path},"content":[{"type":"text","text":"fn parse() {}"}]}),
            &fixture.root,
            "session",
        )
    };
    assert!(observe("parser.rs:1")
        .unwrap()
        .source
        .starts_with("Read parser.rs; result sha256 "));
    assert!(observe("./parser.rs")
        .unwrap()
        .source
        .starts_with("Read parser.rs; result sha256 "));
    assert!(observe("link.rs").is_none());
    assert!(observe("link.rs/../parser.rs").is_none());
    assert!(host::observe(
        &json!({"toolName":"bash","toolCallId":"t","isError":false,"input":{"command":"pytest link.rs"},"content":[{"type":"text","text":"1 passed"}]}),
        &fixture.root, "session"
    ).is_none());
    assert!(observe("../parser.rs").is_none());
    assert!(observe(".env").is_none());
    let linked_cwd = fixture.root.join("cwd-link");
    symlink(&fixture.root, &linked_cwd).unwrap();
    let observation = host::observe(
        &json!({"toolName":"read","toolCallId":"read-2","isError":false,"input":{"path":"parser.rs"},"content":[{"type":"text","text":"fn parse() {}"}]}),
        &linked_cwd,
        "session",
    )
    .expect("relative path through a symlinked cwd");
    assert!(observation
        .source
        .starts_with("Read parser.rs; result sha256 "));
}

#[test]
fn low_level_journal_crud_is_shared_and_retries_do_not_duplicate_writes() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    let args = json!({"request":"shared","readVersion":0,"input":{"kind":"memory","key":"record","expected":0,"operation":"stable-operation","summary":"Use stable sorting","next":"","refs":[],"outcome":"unknown","externalId":"agent"}});
    let first = runtime.journal_call("a", "put", &args).unwrap();
    let retry = runtime.journal_call("b", "put", &args).unwrap();
    assert_eq!(first, retry);
    let read = runtime
        .journal_call("b", "read", &json!({"request":"shared","key":"record"}))
        .unwrap();
    assert_eq!(read["summary"], "Use stable sorting");
    runtime.journal_call("b","retract",&json!({"request":"shared","key":"record","expected":1,"operation":"retract-operation"})).unwrap();
    assert_eq!(
        runtime
            .journal_call("a", "read", &json!({"request":"shared","key":"record"}))
            .unwrap(),
        Value::Null
    );
}

#[test]
fn agent_identity_isolates_state_within_one_session() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    let session = "shared-session";
    let prompt = "Deploy pending; verify revision";
    runtime.begin_turn_scoped(session, "Main", prompt).unwrap();
    runtime
        .begin_turn_scoped(session, "advisor", prompt)
        .unwrap();
    let event = json!({
        "toolName":"bash",
        "toolCallId":"ci-call",
        "isError":false,
        "input":{"command":"gh run view 42 --json databaseId,status,conclusion"},
        "content":[{"type":"text","text":r#"{"databaseId":42,"status":"in_progress","conclusion":""}"#}]
    });
    let main_observation = runtime
        .observe_scoped(session, "Main", &event, &fixture.root)
        .unwrap();
    let advisor_observation = runtime
        .observe_scoped(session, "advisor", &event, &fixture.root)
        .unwrap();
    assert_ne!(main_observation["receipt"], advisor_observation["receipt"]);
    let cross = json!({
        "expected":0,
        "operation":uuid().unwrap(),
        "summary":"Deploy pending",
        "next":"Check the final job",
        "refs":[],
        "externalId":"42",
        "outcome":"unknown",
        "receipt":advisor_observation["receipt"]
    });
    assert!(runtime
        .tool_scoped(session, "Main", "brain_checkpoint", &cross)
        .unwrap_err()
        .to_string()
        .contains("receipt"));

    runtime
        .begin_turn_scoped(session, "advisor", "do not remember this")
        .unwrap();
    assert!(runtime
        .tool_scoped(
            session,
            "advisor",
            "brain_recall",
            &json!({"query":"Deploy"})
        )
        .is_ok());
    assert!(runtime
        .tool_scoped(
            session,
            "advisor",
            "brain_remember",
            &json!({"quote":"do not remember this"})
        )
        .is_err());
    let saved = runtime
        .tool_scoped(session, "Main", "brain_remember", &json!({"quote":prompt}))
        .unwrap();
    assert_eq!(saved["request"], json!(session));

    let main_request = runtime.command_scoped(session, "Main", "new").unwrap()["selected"]
        .as_str()
        .unwrap()
        .to_owned();
    let advisor_request = runtime.command_scoped(session, "advisor", "new").unwrap()["selected"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(main_request, advisor_request);
    assert_eq!(
        runtime.command_scoped(session, "Main", "status").unwrap()["selected"],
        main_request
    );
    assert_eq!(
        runtime
            .command_scoped(session, "advisor", "status")
            .unwrap()["selected"],
        advisor_request
    );
    runtime
        .begin_turn_scoped(session, "advisor", "Advisor resumed")
        .unwrap();
    assert!(runtime
        .tool_scoped(
            session,
            "advisor",
            "brain_remember",
            &json!({"quote":"Advisor resumed"}),
        )
        .unwrap_err()
        .to_string()
        .contains("paused"));
    runtime
        .begin_turn_scoped(session, "Main", "Main remains writable")
        .unwrap();
    let main_saved = runtime
        .tool_scoped(
            session,
            "Main",
            "brain_remember",
            &json!({"quote":"Main remains writable"}),
        )
        .unwrap();
    assert_eq!(main_saved["request"], json!(main_request));
    assert!(runtime
        .tool_scoped(
            session,
            "advisor",
            "brain_recall",
            &json!({"query":"Deploy"})
        )
        .is_ok());
}

#[test]
fn leave_stays_detached_and_context_reads_survive() {
    let fixture = Fixture::new();
    fs::write(
        fixture.binding.kb_root.join("runbook.md"),
        "# Recovery\nInspect the current deployment.\n",
    )
    .unwrap();
    let mut runtime = fixture.open();
    let request = runtime.command("main", "new").unwrap()["selected"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        runtime.command("main", "status").unwrap()["selected"],
        request
    );
    assert_eq!(
        runtime.command("main", "leave").unwrap()["selected"],
        Value::Null
    );
    assert_eq!(
        runtime.command("main", "status").unwrap()["selected"],
        Value::Null
    );
    assert_eq!(runtime.command("main", "list").unwrap(), json!([]));
    let context = runtime
        .tool("main", "brain_context", &json!({"query":"Recovery"}))
        .unwrap();
    assert!(context["request"].is_null());
    assert!(context["refresh"].is_object());
    assert!(!context["results"].as_array().unwrap().is_empty());
    runtime
        .begin_turn("main", "Use the recovery procedure")
        .unwrap();
    assert!(runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"quote":"Use the recovery procedure"})
        )
        .unwrap_err()
        .to_string()
        .contains("no task selected"));
    let next = runtime.command("main", "new").unwrap()["selected"].clone();
    assert_ne!(next, Value::Null);
}

#[test]
fn age_is_soft_and_automatic_only_while_explicit_source_expiry_wins() {
    let f = Fixture::new();
    let mut rt = f.open();
    let db = rusqlite::Connection::open(
        brain_kb_worker::journal::journal_path(&f.binding.state_dir, &f.binding.project).unwrap(),
    )
    .unwrap();
    for (key, summary, origin) in [
        (
            "test",
            "Tests passed: cargo test cobalt",
            "tool-observation",
        ),
        ("incident", "Incident: cobalt outage", "user"),
        ("rule", "Always protect cobalt artifacts", "user"),
    ] {
        rt.journal_call("seed","put",&json!({"request":"task","input":{"kind":"memory","key":key,"expected":0,"operation":key,"summary":summary,"externalId":origin,"outcome":"observed","refs":[],"next":""}})).unwrap();
    }
    for (days, expected) in [(1, 0), (6, 0), (7, 1), (30, 1), (89, 1), (90, 2), (365, 2)] {
        db.execute(
            "UPDATE revisions SET created_at=datetime('now',?1)",
            [format!("-{days} days")],
        )
        .unwrap();
        let turn = rt
            .begin_turn_with_origin("task", "pi", "pi-interactive", "cobalt")
            .unwrap();
        let trace = turn["trace"].as_array().unwrap();
        assert_eq!(
            trace.iter().filter(|r| r["demoted"] == true).count(),
            expected
        );
        assert_eq!(trace.len(), 3);
        assert_eq!(trace[0]["demoted"], false);
        assert_eq!(
            rt.tool("reader", "brain_recall", &json!({"query":"cobalt"}))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            3
        );
    }
    fs::write(
        f.binding.kb_root.join("expired.md"),
        "---\nstale_after: 2000-01-01\n---\nOld runbook",
    )
    .unwrap();
    let src = rt
        .tool(
            "user",
            "brain_read",
            &json!({"type":"source","id":"expired.md"}),
        )
        .unwrap();
    rt.tool("user","brain_checkpoint",&json!({"expected":0,"operation":"expired","summary":"Old runbook","next":"verify","outcome":"unknown","refs":[{"id":"expired.md","revision":src["revision"]}]})).unwrap();
    let checkpoint = rt
        .tool(
            "user",
            "brain_read",
            &json!({"type":"entry","key":"checkpoint"}),
        )
        .unwrap();
    assert_eq!(checkpoint["unavailableRefs"][0]["reason"], "stale");
    assert_eq!(rt.command("user", "usage").unwrap()["citedReads"], 0);
}

#[test]
fn checkpoint_refs_are_annotated_not_hidden() {
    let fixture = Fixture::new();
    let path = fixture.binding.kb_root.join("runbook.md");
    fs::write(&path, "# Recovery\nInspect the current deployment.\n").unwrap();
    let mut runtime = fixture.open();
    let source = runtime
        .tool(
            "main",
            "brain_read",
            &json!({"type":"source","id":"runbook.md"}),
        )
        .unwrap();
    let revision = source["revision"].as_str().unwrap().to_owned();
    assert_eq!(runtime.command("main", "usage").unwrap()["citedReads"], 0);
    let saved = runtime
        .tool(
            "main",
            "brain_checkpoint",
            &json!({
                "expected":0,
                "operation":uuid().unwrap(),
                "summary":"# Recovery",
                "next":"Check staging after rollback",
                "refs":[{"id":"runbook.md","revision":revision}],
                "outcome":"unknown"
            }),
        )
        .unwrap();
    assert_eq!(saved["version"], 1);
    let context = runtime
        .tool("main", "brain_context", &json!({"query":"Recovery"}))
        .unwrap();
    assert_eq!(context["checkpoint"]["refsStatus"], "verified");
    assert_eq!(runtime.command("main", "usage").unwrap()["citedReads"], 1);
    fs::write(&path, "# Recovery\nUse the revised procedure.\n").unwrap();
    let context = runtime
        .tool("main", "brain_context", &json!({"query":"Recovery"}))
        .unwrap();
    assert_eq!(context["checkpoint"]["refsStatus"], "unavailable");
    assert_eq!(context["checkpoint"]["summary"], "# Recovery");
    assert!(!context["checkpoint"]["unavailableRefs"]
        .as_array()
        .unwrap()
        .is_empty());
    let recall = runtime
        .tool("main", "brain_recall", &json!({"query":"Recovery"}))
        .unwrap();
    assert_eq!(recall[0]["refsStatus"], "unavailable");
    let entry = runtime
        .tool(
            "main",
            "brain_read",
            &json!({"type":"entry","key":"checkpoint"}),
        )
        .unwrap();
    assert_eq!(entry["refsStatus"], "unavailable");
    assert_eq!(entry["summary"], "# Recovery");
}

#[test]
fn nonterminal_tool_evidence_stays_unknown() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    runtime
        .begin_turn("main", "Check the staging operation")
        .unwrap();
    let event = json!({
        "toolName":"bash",
        "toolCallId":"ci-call",
        "isError":false,
        "input":{"command":"gh run view 42 --json databaseId,status,conclusion"},
        "content":[{"type":"text","text":r#"{"databaseId":42,"status":"in_progress","conclusion":""}"#}]
    });
    let observation = runtime.observe("main", &event, &fixture.root).unwrap();
    let saved = runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"note":observation["source"],"receipt":observation["receipt"]}),
        )
        .unwrap();
    let entry = runtime
        .tool(
            "main",
            "brain_read",
            &json!({"type":"entry","key":saved["key"]}),
        )
        .unwrap();
    assert_eq!(entry["outcome"], "unknown");
}

#[test]
fn delegated_brief_is_hypothesis_while_real_receipts_stay_observations() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    let delegated = "Delegated: inspect export ordering";
    runtime
        .begin_turn_with_origin("shared", "child", "sub", delegated)
        .unwrap();
    let quote = runtime
        .tool_scoped(
            "shared",
            "child",
            "brain_remember",
            &json!({"quote":delegated}),
        )
        .unwrap();
    assert_eq!(quote["source"], "agent-hypothesis");
    let entry = runtime
        .tool(
            "shared",
            "brain_read",
            &json!({"type":"entry","request":"shared","key":quote["key"]}),
        )
        .unwrap();
    assert_eq!(entry["summary"], delegated);
    assert_eq!(entry["outcome"], "unknown");
    let note = runtime
        .tool_scoped(
            "shared",
            "child",
            "brain_remember",
            &json!({"note":delegated,"userEvidence":delegated}),
        )
        .unwrap();
    assert_eq!(note["source"], "agent-hypothesis");

    runtime
        .begin_turn_with_origin("shared", "Main", "main", "Direct user quote")
        .unwrap();
    let direct = runtime
        .tool_scoped(
            "shared",
            "Main",
            "brain_remember",
            &json!({"quote":"Direct user quote"}),
        )
        .unwrap();
    assert_eq!(direct["source"], "user");
    let direct_note = runtime
        .tool_scoped(
            "shared",
            "Main",
            "brain_remember",
            &json!({"note":"Direct user quote","userEvidence":"Direct user quote"}),
        )
        .unwrap();
    assert_eq!(direct_note["source"], "user-report");

    runtime
        .begin_turn_with_origin("shared", "child", "sub", "Run the regression")
        .unwrap();
    let event = json!({
        "toolName":"bash",
        "toolCallId":"test-call",
        "isError":false,
        "input":{"command":"bun test parser.test.ts"},
        "content":[{"type":"text","text":"1 pass, 0 fail"}]
    });
    let observation = runtime
        .observe_scoped("shared", "child", &event, &fixture.root)
        .unwrap();
    let tool_note = runtime
        .tool_scoped(
            "shared",
            "child",
            "brain_remember",
            &json!({"note":observation["source"],"receipt":observation["receipt"]}),
        )
        .unwrap();
    assert_eq!(tool_note["source"], "tool-observation");
}

#[test]
fn fragment_capture_checks_the_source_context() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    runtime.begin_turn("main", "password: hunter2").unwrap();
    assert!(runtime
        .tool("main", "brain_remember", &json!({"quote":"hunter2"}))
        .unwrap_err()
        .to_string()
        .contains("sensitive"));
    assert!(runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"note":"hunter2","userEvidence":"hunter2"}),
        )
        .unwrap_err()
        .to_string()
        .contains("sensitive"));
    runtime.begin_turn("main", "password:\nhunter2").unwrap();
    assert!(runtime
        .tool("main", "brain_remember", &json!({"quote":"hunter2"}))
        .unwrap_err()
        .to_string()
        .contains("sensitive"));
    assert!(runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"note":"hunter2","userEvidence":"hunter2"}),
        )
        .unwrap_err()
        .to_string()
        .contains("sensitive"));
    assert!(runtime
        .tool("main", "brain_recall", &json!({"query":"hunter2"}))
        .is_ok());

    runtime
        .begin_turn("main", "Contact alice@example.com\nToken budget is 1000")
        .unwrap();
    let saved = runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"quote":"Token budget is 1000"}),
        )
        .unwrap();
    assert_eq!(saved["source"], "user");
}

#[test]
fn automatic_recall_is_a_read_when_capture_is_disabled_paused_or_sensitive() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    let quote = "Rollback pending; check the deployed revision";
    runtime.begin_turn("main", quote).unwrap();
    runtime
        .tool("main", "brain_remember", &json!({"quote":quote}))
        .unwrap();
    let paused = runtime
        .begin_turn("child", &format!("do not remember this: {quote}"))
        .unwrap();
    assert!(!paused["recent"].as_array().unwrap().is_empty());
    let sensitive = runtime
        .begin_turn("child", &format!("password: hunter2 {quote}"))
        .unwrap();
    assert!(!sensitive["recent"].as_array().unwrap().is_empty());
}

#[test]
fn command_retract_reuses_the_same_operation_on_retry() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    let quote = "Retry-safe retraction";
    runtime.begin_turn("main", quote).unwrap();
    let saved = runtime
        .tool("main", "brain_remember", &json!({"quote":quote}))
        .unwrap();
    let command = format!("retract {} 1", saved["key"].as_str().unwrap());
    assert_eq!(
        runtime.command("main", &command).unwrap()["retracted"],
        true
    );
    assert_eq!(
        runtime.command("main", &command).unwrap()["retracted"],
        true
    );
    assert_eq!(
        runtime
            .tool(
                "main",
                "brain_read",
                &json!({"type":"entry","key":saved["key"]}),
            )
            .unwrap(),
        Value::Null
    );
    runtime
        .begin_turn("main", "Explicit operation retraction")
        .unwrap();
    let second = runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"quote":"Explicit operation retraction"}),
        )
        .unwrap();
    let explicit = format!(
        "retract {} 1 explicit-operation",
        second["key"].as_str().unwrap()
    );
    assert_eq!(
        runtime.command("main", &explicit).unwrap()["retracted"],
        true
    );
    assert_eq!(
        runtime
            .tool(
                "main",
                "brain_read",
                &json!({"type":"entry","key":second["key"]}),
            )
            .unwrap(),
        Value::Null
    );
}

#[test]
fn reads_do_not_create_a_default_task_selection() {
    let fixture = Fixture::new();
    fs::write(
        fixture.binding.kb_root.join("runbook.md"),
        "# Recovery\nInspect the current deployment.\n",
    )
    .unwrap();
    let mut runtime = fixture.open();
    assert_eq!(
        runtime.command("main", "status").unwrap()["selected"],
        Value::Null
    );
    assert_eq!(runtime.command("main", "list").unwrap(), json!([]));
    let context = runtime
        .tool("main", "brain_context", &json!({"query":"Recovery"}))
        .unwrap();
    assert!(context["request"].is_null());
    assert_eq!(
        runtime.command("main", "status").unwrap()["selected"],
        Value::Null
    );
    runtime
        .begin_turn("main", "Use the recovery procedure")
        .unwrap();
    let saved = runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"quote":"Use the recovery procedure"}),
        )
        .unwrap();
    assert_eq!(saved["request"], "main");
    assert_eq!(
        runtime.command("main", "status").unwrap()["selected"],
        "main"
    );
}

#[test]
fn opt_out_stays_paused_across_turns_new_and_use_for_that_agent_only() {
    let fixture = Fixture::new();
    let mut runtime = fixture.open();
    runtime.begin_turn("main", "Main request setup").unwrap();
    let existing = runtime
        .tool(
            "main",
            "brain_remember",
            &json!({"quote":"Main request setup"}),
        )
        .unwrap();
    let request = existing["request"].as_str().unwrap().to_owned();

    let opt_out = "do not remember this\nToken budget is 1000";
    runtime
        .begin_turn_scoped("shared", "child", opt_out)
        .unwrap();
    let note = json!({"note":"Token budget is 1000","userEvidence":"Token budget is 1000"});
    assert!(runtime
        .tool_scoped("shared", "child", "brain_remember", &note)
        .unwrap_err()
        .to_string()
        .contains("paused"));
    runtime
        .begin_turn_scoped("shared", "child", "Next turn\nToken budget is 1000")
        .unwrap();
    assert!(runtime
        .tool_scoped("shared", "child", "brain_remember", &note)
        .unwrap_err()
        .to_string()
        .contains("paused"));
    runtime.command_scoped("shared", "child", "new").unwrap();
    assert!(runtime
        .tool_scoped("shared", "child", "brain_remember", &note)
        .unwrap_err()
        .to_string()
        .contains("paused"));
    runtime
        .command_scoped("shared", "child", &format!("use {request}"))
        .unwrap();
    assert!(runtime
        .tool_scoped("shared", "child", "brain_remember", &note)
        .unwrap_err()
        .to_string()
        .contains("paused"));
    assert!(runtime
        .tool_scoped("shared", "child", "brain_recall", &json!({"query":"Main"}))
        .is_ok());

    runtime
        .begin_turn_scoped("shared", "Main", "Main can still write")
        .unwrap();
    let saved = runtime
        .tool_scoped(
            "shared",
            "Main",
            "brain_remember",
            &json!({"quote":"Main can still write"}),
        )
        .unwrap();
    assert_eq!(saved["source"], "user");
}

#[test]
fn opt_out_consent_survives_runtime_reopen_for_that_agent_only() {
    let fixture = Fixture::new();
    let mut first = fixture.open();
    let turn = first
        .begin_turn_with_origin("shared", "child", "sub", "do not remember this")
        .unwrap();
    assert_eq!(turn["paused"], true);
    let next = first
        .begin_turn_with_origin("shared", "child", "sub", "Next turn")
        .unwrap();
    assert_eq!(next["paused"], true);
    drop(first);

    let mut second = fixture.open();
    let restored = second.restore_paused("shared", "child", true).unwrap();
    assert_eq!(restored["paused"], true);
    second
        .begin_turn_with_origin("shared", "child", "sub", "Next turn\nToken budget is 1000")
        .unwrap();
    assert!(second
        .tool_scoped(
            "shared",
            "child",
            "brain_remember",
            &json!({"note":"Token budget is 1000","userEvidence":"Token budget is 1000"}),
        )
        .unwrap_err()
        .to_string()
        .contains("paused"));
    assert!(second
        .tool_scoped("shared", "child", "brain_recall", &json!({"query":"Next"}))
        .is_ok());
    second
        .begin_turn_with_origin("shared", "Main", "main", "Main can write")
        .unwrap();
    let saved = second
        .tool_scoped(
            "shared",
            "Main",
            "brain_remember",
            &json!({"quote":"Main can write"}),
        )
        .unwrap();
    assert_eq!(saved["source"], "user");
}
