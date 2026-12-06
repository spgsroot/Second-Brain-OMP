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
