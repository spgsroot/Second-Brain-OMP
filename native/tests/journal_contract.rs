//! Contract and compatibility tests for the native journal.  The shared
//! library target does not exist yet, so this integration test includes the
//! module directly and provides the crate-level aliases that `lib.rs` will
//! define.

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T, E = Error> = std::result::Result<T, E>;

#[path = "../src/journal.rs"]
mod journal;

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use journal::{
    backup, error_code, journal_path, read_revocation_log, restore, revocation_log_path, Entry,
    Journal, JournalErrorCode, RestoreOptions,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

fn temp_root() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "sb-journal-test-{}-{}",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    private_dir(&path);
    path
}

fn set_mode(path: &Path, mode: u32) {
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    #[cfg(not(unix))]
    let _ = (path, mode);
}

fn private_dir(path: &Path) {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).unwrap();
    set_mode(path, 0o700);
}

fn state_dir(root: &Path) -> PathBuf {
    let state = root.join("state");
    private_dir(&state);
    state
}

fn project_dir(state: &Path, project: &str) -> PathBuf {
    let dir = state.join("second-brain").join(project);
    private_dir(&dir);
    dir
}

fn sha256(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

fn put_value(expected: u64, operation: &str) -> Value {
    json!({
        "kind": "checkpoint", "key": "k", "outcome": "observed",
        "summary": "summary", "next": "next", "refs": [], "externalId": "",
        "expected": expected, "operation": operation
    })
}

fn error_kind(error: &Error) -> Option<JournalErrorCode> {
    error_code(error.as_ref())
}

fn counts(state: &Path, project: &str) -> (i64, i64, i64, i64) {
    let file = journal_path(state, project).unwrap();
    let conn = Connection::open_with_flags(file, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let count = |table: &str| -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    let result = (
        count("revisions"),
        count("events"),
        count("operations"),
        count("revocations"),
    );
    conn.close().unwrap();
    result
}

fn write_source(kb: &Path, name: &str, text: &str) -> String {
    let path = kb.join(name);
    if let Some(parent) = path.parent() {
        private_dir(parent);
    }
    fs::write(&path, text).unwrap();
    sha256(text.as_bytes())
}

fn install_log(source: &Path, state: &Path, project: &str) {
    let target = revocation_log_path(state, project).unwrap();
    private_dir(target.parent().unwrap());
    fs::copy(source, &target).unwrap();
    set_mode(&target, 0o600);
}

fn empty_log(root: &Path) -> PathBuf {
    let path = root.join("empty.log");
    fs::write(&path, b"").unwrap();
    set_mode(&path, 0o600);
    path
}

fn log_head(path: &Path) -> String {
    sha256(&fs::read(path).unwrap())
}

fn revocation_line(
    project: &str,
    request: &str,
    key: &str,
    version: u64,
    operation: &str,
    at: &str,
) -> String {
    let preimage =
        serde_json::to_string(&json!([request, key, version, operation, at, ""])).unwrap();
    let hash = sha256(preimage.as_bytes());
    serde_json::to_string(&json!({
        "seq": 1, "project": project, "request": request, "key": key,
        "version": version, "operation": operation, "at": at,
        "prevHash": "", "hash": hash
    }))
    .unwrap()
        + "\n"
}

fn open_error(state: &Path, project: &str) -> Error {
    match Journal::open(state, project) {
        Ok(journal) => {
            journal.close();
            panic!("journal open unexpectedly succeeded");
        }
        Err(error) => error,
    }
}

#[test]
fn put_read_list_requests_and_revisions_persist() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    let first = journal
        .put("req-1", "sess-1", put_value(0, "op-1"), None)
        .unwrap();
    assert_eq!(first.version, 1);
    let second = journal
        .put(
            "req-1",
            "sess-1",
            json!({
                "kind": "candidate", "key": "k", "outcome": "unknown",
                "summary": "later", "next": "verify",
                "refs": [{"id": "notes/a.md", "revision": "r1"}],
                "externalId": "job-42", "expected": 1, "operation": "op-2"
            }),
            None,
        )
        .unwrap();
    assert_eq!(second.version, 2);
    assert_eq!(journal.read("req-1", "k").unwrap(), Some(second.clone()));
    assert_eq!(journal.list("req-1").unwrap(), vec![second.clone()]);
    assert_eq!(journal.requests().unwrap(), vec!["req-1".to_string()]);
    assert_eq!(journal.read("req-1", "missing").unwrap(), None);
    journal.close();
    assert_eq!(counts(&state, "proj-a"), (2, 2, 2, 0));

    let reopened = Journal::open(&state, "proj-a").unwrap();
    assert_eq!(reopened.read("req-1", "k").unwrap(), Some(second));
    reopened.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn stale_expected_and_different_operation_are_rejected_without_rows() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("req-1", "sess-1", put_value(0, "op-1"), None)
        .unwrap();
    journal
        .put("req-1", "sess-1", put_value(1, "op-2"), None)
        .unwrap();
    let stale = journal
        .put("req-1", "sess-1", put_value(1, "op-stale"), None)
        .unwrap_err();
    assert_eq!(error_kind(&stale), Some(JournalErrorCode::RevisionConflict));
    let retract = journal
        .retract("req-1", "k", json!(1), "sess-1", "revoke-stale")
        .unwrap_err();
    assert_eq!(
        error_kind(&retract),
        Some(JournalErrorCode::RevisionConflict)
    );
    assert_eq!(journal.read("req-1", "k").unwrap().unwrap().version, 2);
    journal.close();
    assert_eq!(counts(&state, "proj-a"), (2, 2, 2, 0));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn lost_response_retry_replays_before_cas() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    let original = journal
        .put("req-1", "sess-1", put_value(0, "op-1"), None)
        .unwrap();
    assert_eq!(
        journal
            .put("req-1", "sess-1", put_value(0, "op-1"), None)
            .unwrap(),
        original
    );
    let second = journal
        .put("req-1", "sess-1", put_value(1, "op-2"), None)
        .unwrap();
    assert_eq!(second.version, 2);
    // Replay remains the prior result even after a newer head exists.
    assert_eq!(
        journal
            .put("req-1", "sess-1", put_value(0, "op-1"), None)
            .unwrap(),
        original
    );
    let changed = journal
        .put(
            "req-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "observed",
                "summary": "changed", "next": "next", "refs": [], "externalId": "",
                "expected": 0, "operation": "op-1"
            }),
            None,
        )
        .unwrap_err();
    assert_eq!(
        error_kind(&changed),
        Some(JournalErrorCode::OperationConflict)
    );
    let same_key = journal
        .put("req-1", "sess-1", put_value(1, "op-1"), None)
        .unwrap_err();
    assert_eq!(
        error_kind(&same_key),
        Some(JournalErrorCode::OperationConflict)
    );
    journal.close();
    assert_eq!(counts(&state, "proj-a"), (2, 2, 2, 0));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn session_read_version_is_checked_after_replay_before_cas() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("req-1", "sess-1", put_value(0, "op-1"), Some(json!(0)))
        .unwrap();
    let second = journal
        .put("req-1", "sess-1", put_value(1, "op-2"), Some(json!(1)))
        .unwrap();
    assert_eq!(
        journal
            .put(
                "req-1",
                "fresh-session",
                put_value(1, "op-2"),
                Some(json!(0))
            )
            .unwrap(),
        second
    );
    let stale = journal
        .put("req-1", "sess-1", put_value(2, "op-4"), Some(json!(1)))
        .unwrap_err();
    assert_eq!(error_kind(&stale), Some(JournalErrorCode::RevisionConflict));
    journal
        .put("req-1", "sess-1", put_value(2, "op-5"), Some(json!(2)))
        .unwrap();
    journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn retraction_is_final_and_reconciles_already_open_readers() {
    let root = temp_root();
    let state = state_dir(&root);
    let writer = Journal::open(&state, "proj-a").unwrap();
    let reader = Journal::open(&state, "proj-a").unwrap();
    let original = writer
        .put(
            "req-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "observed",
                "summary": "summary", "next": "next",
                "refs": [{"id": "notes/a.md", "revision": "r1"}],
                "externalId": "", "expected": 0, "operation": "op-1"
            }),
            None,
        )
        .unwrap();
    writer
        .retract("req-1", "k", json!(1), "sess-2", "forget")
        .unwrap();
    assert_eq!(reader.read("req-1", "k").unwrap(), None);
    assert_eq!(reader.requests().unwrap(), Vec::<String>::new());
    assert_eq!(reader.list("req-1").unwrap(), Vec::<Entry>::new());
    writer
        .retract("req-1", "k", json!(1), "sess-2", "forget")
        .unwrap();
    let again = writer
        .retract("req-1", "k", json!(1), "sess-2", "forget-2")
        .unwrap_err();
    assert_eq!(error_kind(&again), Some(JournalErrorCode::Retracted));
    let old = writer
        .put(
            "req-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "observed",
                "summary": "summary", "next": "next",
                "refs": [{"id": "notes/a.md", "revision": "r1"}],
                "externalId": "", "expected": 0, "operation": "op-1"
            }),
            None,
        )
        .unwrap_err();
    assert_eq!(error_kind(&old), Some(JournalErrorCode::Retracted));
    let new = writer
        .put("req-1", "sess-1", put_value(0, "op-new"), None)
        .unwrap_err();
    assert_eq!(error_kind(&new), Some(JournalErrorCode::Retracted));
    assert_eq!(original.version, 1);
    writer.close();
    reader.close();
    assert_eq!(counts(&state, "proj-a"), (2, 2, 1, 1));
    let log =
        read_revocation_log(&revocation_log_path(&state, "proj-a").unwrap(), "proj-a").unwrap();
    assert_eq!(log.seq, 1);
    let reopened = Journal::open(&state, "proj-a").unwrap();
    assert_eq!(reopened.read("req-1", "k").unwrap(), None);
    reopened.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn distinct_requests_do_not_share_keys_or_operation_ids() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    let a = journal
        .put("req-a", "sess-a", put_value(0, "same-operation"), None)
        .unwrap();
    let b = journal
        .put("req-b", "sess-b", put_value(0, "same-operation"), None)
        .unwrap();
    assert_eq!(a.version, 1);
    assert_eq!(b.version, 1);
    assert_eq!(
        journal.requests().unwrap(),
        vec!["req-a".to_string(), "req-b".to_string()]
    );
    journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn concurrent_writers_serialize_versions_without_lost_updates() {
    let root = temp_root();
    let state = state_dir(&root);
    Journal::open(&state, "race").unwrap().close();
    let writers = 3;
    let rounds = 10;
    let barrier = Arc::new(Barrier::new(writers));
    let mut handles = Vec::new();
    for writer in 0..writers {
        let state = state.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Vec<u64> {
            let journal = Journal::open(&state, "race").unwrap();
            barrier.wait();
            let mut versions = Vec::new();
            for round in 0..rounds {
                let operation = format!("op-{writer}-{round}");
                let summary = format!("writer {writer} round {round}");
                let mut saved = None;
                for _ in 0..10_000 {
                    let head = journal.read("race", "k").unwrap();
                    let expected = head.map(|entry| entry.version).unwrap_or(0);
                    let input = json!({
                        "kind": "checkpoint", "key": "k", "outcome": "observed",
                        "summary": summary, "next": "continue", "refs": [],
                        "externalId": "", "expected": expected, "operation": operation
                    });
                    match journal.put("race", &format!("s{writer}"), input, None) {
                        Ok(entry) => {
                            saved = Some(entry);
                            break;
                        }
                        Err(error)
                            if error_kind(&error) == Some(JournalErrorCode::RevisionConflict) =>
                        {
                            continue
                        }
                        Err(error) => panic!("writer failed: {error}"),
                    }
                }
                let saved = saved.expect("race writer exhausted retries");
                let replay = journal
                    .put(
                        "race",
                        &format!("s{writer}"),
                        json!({
                            "kind": "checkpoint", "key": "k", "outcome": "observed",
                            "summary": summary, "next": "continue", "refs": [],
                            "externalId": "", "expected": saved.version - 1,
                            "operation": operation
                        }),
                        None,
                    )
                    .unwrap();
                assert_eq!(replay.version, saved.version);
                versions.push(saved.version);
            }
            journal.close();
            versions
        }));
    }
    let mut versions: Vec<u64> = handles
        .into_iter()
        .flat_map(|handle| handle.join().unwrap())
        .collect();
    versions.sort_unstable();
    assert_eq!(
        versions,
        (1..=(writers * rounds) as u64).collect::<Vec<_>>()
    );
    assert_eq!(
        counts(&state, "race"),
        (
            (writers * rounds) as i64,
            (writers * rounds) as i64,
            (writers * rounds) as i64,
            0
        )
    );
    let journal = Journal::open(&state, "race").unwrap();
    assert_eq!(journal.read("race", "k").unwrap().unwrap().version, 30);
    journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
#[ignore = "spawned by eight_processes_serialize_versions_without_lost_updates"]
fn process_race_worker() {
    let Ok(state) = std::env::var("SB_JOURNAL_PROCESS_STATE") else {
        return;
    };
    let writer = std::env::var("SB_JOURNAL_PROCESS_WRITER").unwrap();
    let rounds: u64 = std::env::var("SB_JOURNAL_PROCESS_ROUNDS")
        .unwrap()
        .parse()
        .unwrap();
    let ready = std::env::var("SB_JOURNAL_PROCESS_READY").unwrap();
    let gate = std::env::var("SB_JOURNAL_PROCESS_GATE").unwrap();
    let journal = Journal::open(Path::new(&state), "race").unwrap();
    fs::write(&ready, b"ready").unwrap();
    while !Path::new(&gate).exists() {
        thread::sleep(Duration::from_millis(1));
    }
    let start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64;
    let mut versions = Vec::new();
    for round in 0..rounds {
        let operation = format!("process-{writer}-{round}");
        let summary = format!("process writer {writer} round {round}");
        let mut saved = None;
        for _ in 0..10_000 {
            let head = journal.read("race", "k").unwrap();
            let expected = head.map(|entry| entry.version).unwrap_or(0);
            let input = json!({
                "kind": "checkpoint", "key": "k", "outcome": "observed",
                "summary": summary, "next": "continue", "refs": [],
                "externalId": "", "expected": expected, "operation": operation
            });
            match journal.put("race", &format!("s{writer}"), input, None) {
                Ok(entry) => {
                    saved = Some(entry);
                    break;
                }
                Err(error)
                    if error_code(error.as_ref()) == Some(JournalErrorCode::RevisionConflict) =>
                {
                    continue
                }
                Err(error) => panic!("process writer failed: {error}"),
            }
        }
        let saved = saved.expect("process writer exhausted retries");
        let replay = journal
            .put(
                "race",
                &format!("s{writer}"),
                json!({
                    "kind": "checkpoint", "key": "k", "outcome": "observed",
                    "summary": summary, "next": "continue", "refs": [],
                    "externalId": "", "expected": saved.version - 1,
                    "operation": operation
                }),
                None,
            )
            .unwrap();
        assert_eq!(replay.version, saved.version);
        versions.push(saved.version);
    }
    let end = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64;
    journal.close();
    println!(
        "PROCESS_RESULT:{}",
        serde_json::to_string(&json!({
            "versions": versions, "start": start, "end": end
        }))
        .unwrap()
    );
}

#[test]
fn eight_processes_serialize_versions_without_lost_updates() {
    let root = temp_root();
    let state = state_dir(&root);
    Journal::open(&state, "race").unwrap().close();
    let writers = 8u32;
    let rounds = 3u64;
    let executable = std::env::current_exe().unwrap();
    let gate = root.join("gate");
    let mut children = Vec::new();
    for writer in 0..writers {
        let ready = root.join(format!("ready-{writer}"));
        let child = Command::new(&executable)
            .args([
                "--ignored",
                "--exact",
                "process_race_worker",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("SB_JOURNAL_PROCESS_STATE", &state)
            .env("SB_JOURNAL_PROCESS_WRITER", writer.to_string())
            .env("SB_JOURNAL_PROCESS_ROUNDS", rounds.to_string())
            .env("SB_JOURNAL_PROCESS_READY", &ready)
            .env("SB_JOURNAL_PROCESS_GATE", &gate)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        children.push((writer, ready, child));
    }

    let ready_deadline = Instant::now() + Duration::from_secs(10);
    for (writer, ready, _) in &children {
        while !ready.exists() {
            assert!(
                Instant::now() < ready_deadline,
                "writer {writer} did not become ready"
            );
            thread::sleep(Duration::from_millis(2));
        }
    }
    fs::write(&gate, b"go").unwrap();

    let mut versions = Vec::new();
    let mut intervals = Vec::new();
    for (writer, _, child) in children {
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "process writer {writer} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let marker = stdout.find("PROCESS_RESULT:").unwrap_or_else(|| {
            panic!("process writer output missing\nstdout:\n{stdout}\nstderr:\n{stderr}")
        });
        let rest = &stdout[marker + "PROCESS_RESULT:".len()..];
        let end = rest.find('\n').unwrap_or(rest.len());
        let result: Value = serde_json::from_str(rest[..end].trim()).unwrap();
        versions.extend(
            result["versions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_u64().unwrap()),
        );
        intervals.push((
            result["start"].as_u64().unwrap(),
            result["end"].as_u64().unwrap(),
        ));
    }
    versions.sort_unstable();
    assert_eq!(
        versions,
        (1..=(writers as u64 * rounds)).collect::<Vec<_>>()
    );
    let mut max_overlap = 0;
    for (start, _) in &intervals {
        let concurrent = intervals
            .iter()
            .filter(|(other_start, other_end)| other_start <= start && start < other_end)
            .count();
        max_overlap = max_overlap.max(concurrent);
    }
    eprintln!("process overlap count: {max_overlap}");
    assert!(
        max_overlap >= 2,
        "process intervals did not overlap: {intervals:?}"
    );
    assert_eq!(
        counts(&state, "race"),
        (
            (writers as u64 * rounds) as i64,
            (writers as u64 * rounds) as i64,
            (writers as u64 * rounds) as i64,
            0,
        )
    );
    let journal = Journal::open(&state, "race").unwrap();
    assert_eq!(
        journal.read("race", "k").unwrap().unwrap().version,
        writers as u64 * rounds
    );
    journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn backup_restore_preserves_live_entries_and_refuses_resurrection() {
    let root = temp_root();
    let state = state_dir(&root);
    let kb = root.join("kb");
    private_dir(&kb);
    let revision = write_source(&kb, "notes/a.md", "# approved\n\nStep one.\n");
    let journal = Journal::open(&state, "proj-a").unwrap();
    let checkpoint = journal
        .put(
            "task-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "unknown",
                "summary": "checkpoint", "next": "verify",
                "refs": [{"id": "notes/a.md", "revision": revision}],
                "externalId": "job-42", "expected": 0, "operation": "cp-1"
            }),
            None,
        )
        .unwrap();
    let candidate = journal
        .put(
            "task-1",
            "sess-1",
            json!({
                "kind": "candidate", "key": "candidate-1", "outcome": "unknown",
                "summary": "candidate", "next": "review", "refs": [],
                "externalId": "", "expected": 0, "operation": "cand-1"
            }),
            None,
        )
        .unwrap();
    let backup_file = root.join("backup.db");
    let report = journal.backup(&kb, &backup_file, None).unwrap();
    assert_eq!(report.live, 2);
    assert_eq!(report.evidence_files, 1);
    assert!(report.revocations.is_none());
    let report_json = serde_json::to_value(&report).unwrap();
    assert_eq!(report_json["evidenceFiles"], 1);
    assert!(report_json.get("evidence_files").is_none());
    assert_eq!(report_json["action"], "backup");
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(root.join("backup.db.manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["project"], "proj-a");
    assert_eq!(manifest["live"].as_array().unwrap().len(), 2);
    assert_eq!(
        fs::read_to_string(root.join("backup.db.evidence/0000.md")).unwrap(),
        "# approved\n\nStep one.\n"
    );

    journal
        .retract("task-1", "k", json!(1), "sess-1", "revoke-after")
        .unwrap();

    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    let out = journal_path(&target, "proj-a").unwrap();
    let authoritative = revocation_log_path(&state, "proj-a").unwrap();
    let head = log_head(&authoritative);
    let restored = journal
        .restore(&RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &authoritative,
            head: &head,
            manifest: None,
            evidence: None,
        })
        .unwrap();
    journal.close();
    assert_eq!(restored.applied_revocations, 1);
    assert_eq!(restored.live, 1);
    assert_eq!(restored.evidence_files, 1);
    let restored_json = serde_json::to_value(&restored).unwrap();
    assert_eq!(restored_json["evidenceFiles"], 1);
    assert_eq!(restored_json["evidenceRefs"], 0);
    install_log(&authoritative, &target, "proj-a");
    let target_journal = Journal::open(&target, "proj-a").unwrap();
    assert_eq!(target_journal.read("task-1", "k").unwrap(), None);
    assert_eq!(
        target_journal.read("task-1", "candidate-1").unwrap(),
        Some(candidate)
    );
    assert_eq!(
        target_journal.read("task-1", "k").unwrap(),
        None,
        "retracted checkpoint stays retracted"
    );
    assert_eq!(checkpoint.version, 1);
    target_journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn backup_fails_without_artifacts_when_evidence_is_incomplete() {
    let root = temp_root();
    let state = state_dir(&root);
    let kb = root.join("kb");
    private_dir(&kb);
    write_source(&kb, "notes/a.md", "# current\n");
    let missing_revision = "a".repeat(64);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put(
            "task-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "unknown",
                "summary": "historical", "next": "verify",
                "refs": [{"id": "notes/a.md", "revision": missing_revision}],
                "externalId": "", "expected": 0, "operation": "cp-1"
            }),
            None,
        )
        .unwrap();
    journal.close();
    let backup_file = root.join("backup.db");
    let error = backup(&state, "proj-a", &kb, &backup_file, None).unwrap_err();
    assert_eq!(error_kind(&error), Some(JournalErrorCode::ValidationError));
    assert!(!backup_file.exists());
    assert!(!root.join("backup.db.manifest.json").exists());
    assert!(!root.join("backup.db.evidence").exists());

    let missing_state = root.join("missing-state");
    private_dir(&missing_state);
    let missing_kb = root.join("missing-kb");
    private_dir(&missing_kb);
    let missing_journal = Journal::open(&missing_state, "proj-a").unwrap();
    missing_journal
        .put(
            "task-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "unknown",
                "summary": "missing", "next": "verify",
                "refs": [{"id": "notes/missing.md", "revision": "b".repeat(64)}],
                "externalId": "", "expected": 0, "operation": "cp-1"
            }),
            None,
        )
        .unwrap();
    missing_journal.close();
    let missing_backup = root.join("missing-backup.db");
    let error = backup(&missing_state, "proj-a", &missing_kb, &missing_backup, None).unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::StorageUnavailable)
    );
    assert!(!missing_backup.exists());
    assert!(!root.join("missing-backup.db.manifest.json").exists());
    assert!(!root.join("missing-backup.db.evidence").exists());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn corrupt_backup_and_bad_revocation_history_are_refused() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    journal.close();
    let backup_file = root.join("backup.db");
    backup(&state, "proj-a", &root.join("kb"), &backup_file, None).unwrap();

    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    let out = journal_path(&target, "proj-a").unwrap();
    let log = empty_log(&root);
    let missing = root.join("missing.log");
    let error = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &missing,
            head: &sha256(b""),
            manifest: None,
            evidence: None,
        },
    )
    .unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::RevocationLogUnavailable)
    );
    assert!(!out.exists());

    let mut bytes = fs::read(&backup_file).unwrap();
    bytes.push(0);
    fs::write(&backup_file, &bytes).unwrap();
    let error = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &log,
            head: &log_head(&log),
            manifest: None,
            evidence: None,
        },
    )
    .unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::StorageUnavailable)
    );
    assert!(!out.exists());

    let error = restore(
        "nope",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &log,
            head: &log_head(&log),
            manifest: None,
            evidence: None,
        },
    )
    .unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::BindingUnavailable)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn log_path_failure_keeps_entry_live_and_recovers() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    let log_path = revocation_log_path(&state, "proj-a").unwrap();
    private_dir(&log_path);
    let error = journal
        .retract("task-1", "k", json!(1), "sess-1", "revoke-1")
        .unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::RevocationLogUnavailable)
    );
    let error = journal.read("task-1", "k").unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::RevocationLogUnavailable)
    );
    journal.close();
    fs::remove_dir_all(&log_path).unwrap();
    fs::write(&log_path, b"").unwrap();
    set_mode(&log_path, 0o600);
    let reopened = Journal::open(&state, "proj-a").unwrap();
    assert_eq!(reopened.read("task-1", "k").unwrap().unwrap().version, 1);
    reopened.close();
    assert_eq!(counts(&state, "proj-a"), (1, 1, 1, 0));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn log_ahead_of_database_is_reconciled_on_read() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    let at = "2026-12-04T12:34:56.789Z";
    let log_path = revocation_log_path(&state, "proj-a").unwrap();
    fs::write(
        &log_path,
        revocation_line("proj-a", "task-1", "k", 1, "revoke-crash", at),
    )
    .unwrap();
    set_mode(&log_path, 0o600);

    assert_eq!(journal.read("task-1", "k").unwrap(), None);
    assert_eq!(journal.requests().unwrap(), Vec::<String>::new());
    assert_eq!(counts(&state, "proj-a"), (2, 2, 1, 1));
    journal.close();

    let reopened = Journal::open(&state, "proj-a").unwrap();
    assert_eq!(reopened.read("task-1", "k").unwrap(), None);
    reopened.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn old_database_with_newer_log_does_not_resurrect() {
    let root = temp_root();
    let state = state_dir(&root);
    let kb = root.join("kb");
    private_dir(&kb);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    let backup_file = root.join("old.db");
    backup(&state, "proj-a", &kb, &backup_file, None).unwrap();
    journal
        .retract("task-1", "k", json!(1), "sess-1", "revoke-late")
        .unwrap();
    journal.close();

    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    fs::copy(&backup_file, journal_path(&target, "proj-a").unwrap()).unwrap();
    let target_log = revocation_log_path(&target, "proj-a").unwrap();
    fs::copy(revocation_log_path(&state, "proj-a").unwrap(), &target_log).unwrap();
    set_mode(&target_log, 0o600);

    let opened = Journal::open(&target, "proj-a").unwrap();
    assert_eq!(opened.read("task-1", "k").unwrap(), None);
    assert_eq!(opened.requests().unwrap(), Vec::<String>::new());
    assert_eq!(counts(&target, "proj-a"), (2, 2, 1, 1));
    opened.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn revocation_log_tamper_is_rejected_on_reopen() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    journal
        .retract("task-1", "k", json!(1), "sess-1", "revoke-1")
        .unwrap();
    journal.close();
    let log_path = revocation_log_path(&state, "proj-a").unwrap();
    let mut log = fs::read_to_string(&log_path).unwrap();
    let hash_start = log.find("\"hash\":\"").unwrap() + 8;
    let replacement = if log.as_bytes()[hash_start] == b'0' {
        "1"
    } else {
        "0"
    };
    log.replace_range(hash_start..hash_start + 1, replacement);
    fs::write(&log_path, log).unwrap();
    set_mode(&log_path, 0o600);
    let error = open_error(&state, "proj-a");
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::RevocationLogUnavailable)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn same_size_log_tamper_is_detected_while_the_journal_is_open() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    journal
        .retract("task-1", "k", json!(1), "sess-1", "revoke-1")
        .unwrap();
    // Populate the log cache with a successful read first.
    assert_eq!(journal.read("task-1", "k").unwrap(), None);
    let log_path = revocation_log_path(&state, "proj-a").unwrap();
    let mut log = fs::read_to_string(&log_path).unwrap();
    let hash_start = log.find("\"hash\":\"").unwrap() + 8;
    let replacement = if log.as_bytes()[hash_start] == b'0' {
        "1"
    } else {
        "0"
    };
    log.replace_range(hash_start..hash_start + 1, replacement);
    fs::write(&log_path, log).unwrap();
    let error = journal.read("task-1", "k").unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::RevocationLogUnavailable)
    );
    journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn legacy_schema_v1_is_upgraded_and_provenance_survives() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    let provenance = json!({
        "basis": "agent-hypothesis", "source": "Tests failed",
        "receipt": "receipt-1", "callId": "call-1"
    });
    let first = journal
        .put(
            "r",
            "s",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "unknown",
                "summary": "legacy", "next": "", "refs": [], "externalId": "",
                "expected": 0, "operation": "first", "provenance": provenance
            }),
            None,
        )
        .unwrap();
    journal.close();

    let file = journal_path(&state, "proj-a").unwrap();
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS memory_insert;
         DROP TABLE IF EXISTS memory_fts;
         ALTER TABLE revisions DROP COLUMN provenance;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    conn.close().unwrap();

    let migrated = Journal::open(&state, "proj-a").unwrap();
    let old = migrated.read("r", "k").unwrap().unwrap();
    assert_eq!(old.summary, "legacy");
    assert_eq!(old.provenance, None);
    let saved = migrated
        .put(
            "r",
            "s",
            json!({
                "kind": "checkpoint", "key": "finding", "outcome": "unknown",
                "summary": "Possible race", "next": "verify", "refs": [],
                "externalId": "48172", "expected": 0, "operation": "second",
                "provenance": provenance
            }),
            None,
        )
        .unwrap();
    assert_eq!(
        migrated.read("r", "finding").unwrap().unwrap().provenance,
        saved.provenance
    );
    assert_eq!(first.version, 1);
    migrated.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn corrupt_revocation_anchor_is_rejected_on_open() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    journal
        .retract("task-1", "k", json!(1), "sess-1", "revoke-1")
        .unwrap();
    journal.close();
    let conn = Connection::open(journal_path(&state, "proj-a").unwrap()).unwrap();
    let corrupt = "0".repeat(64);
    conn.execute("UPDATE revocations SET hash = ?1 WHERE seq = 1", [&corrupt])
        .unwrap();
    conn.close().unwrap();
    let error = open_error(&state, "proj-a");
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::StorageUnavailable)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn clean_open_does_not_take_a_write_lock() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    journal.close();

    let lock = rusqlite::Connection::open(journal_path(&state, "proj-a").unwrap()).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE").unwrap();
    let reopened = Journal::open(&state, "proj-a");
    lock.execute_batch("ROLLBACK").unwrap();
    assert!(
        reopened.is_ok(),
        "clean open blocked on an unnecessary write transaction"
    );
    reopened.unwrap().close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn foreign_schema_and_project_mismatch_are_refused() {
    let root = temp_root();
    let state = state_dir(&root);
    let dir = project_dir(&state, "proj-a");
    let file = dir.join("journal.db");
    {
        let foreign = Connection::open(&file).unwrap();
        foreign.pragma_update(None, "user_version", 9).unwrap();
    }
    let error = open_error(&state, "proj-a");
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::StorageUnavailable)
    );
    fs::remove_file(&file).unwrap();

    {
        let unknown = Connection::open(&file).unwrap();
        unknown.execute("CREATE TABLE other(x)", []).unwrap();
    }
    let error = open_error(&state, "proj-a");
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::StorageUnavailable)
    );
    fs::remove_file(&file).unwrap();

    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("req-1", "sess-1", put_value(0, "op-1"), None)
        .unwrap();
    journal.close();
    project_dir(&state, "proj-b");
    fs::copy(&file, state.join("second-brain/proj-b/journal.db")).unwrap();
    let error = open_error(&state, "proj-b");
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::BindingUnavailable)
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn export_integrity_and_claims_are_bounded_by_retraction() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("req-1", "sess-1", put_value(0, "op-1"), None)
        .unwrap();
    let export = journal.export("req-1").unwrap();
    assert_eq!(export["request"], "req-1");
    assert_eq!(export["entries"].as_array().unwrap().len(), 1);
    let integrity = journal.integrity().unwrap();
    assert!(integrity.ok);
    assert_eq!(integrity.live, 1);
    assert_eq!(integrity.watermark.seq, 0);
    journal
        .retract("req-1", "k", json!(1), "sess-1", "forget")
        .unwrap();
    assert_eq!(
        journal.export("req-1").unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        journal.export_all().unwrap()["entries"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    journal.close();
    let _ = fs::remove_dir_all(root);
}

#[cfg(unix)]
fn bun_available() -> bool {
    Command::new("bun")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn run_ts(script: &Path, state: &Path) -> Value {
    let output = Command::new("bun")
        .arg(script)
        .arg(state)
        .output()
        .expect("bun runs");
    assert!(
        output.status.success(),
        "typescript failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("typescript output");
    serde_json::from_str(line).expect("typescript JSON output")
}

#[cfg(unix)]
fn run_ts_args(script: &Path, args: &[&str]) -> Value {
    let output = Command::new("bun")
        .arg(script)
        .args(args)
        .output()
        .expect("bun runs");
    assert!(
        output.status.success(),
        "typescript failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .expect("typescript output");
    serde_json::from_str(line).expect("typescript JSON output")
}

#[cfg(unix)]
fn ts_oracle_root() -> PathBuf {
    if let Some(configured) = std::env::var_os("SB_JOURNAL_TS_ORACLE") {
        let path = PathBuf::from(configured);
        assert!(
            path.join("journal.ts").exists(),
            "SB_JOURNAL_TS_ORACLE has no journal.ts"
        );
        return path;
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo = manifest.parent().expect("crate parent");
    let oracle = repo.join("tools/upstream/second-brain-journal");
    assert!(
        oracle.join("journal.ts").exists(),
        "frozen TypeScript journal oracle is missing"
    );
    oracle
}

#[test]
#[cfg(unix)]
fn rust_backup_restores_through_the_typescript_oracle() {
    assert!(
        bun_available(),
        "Bun is required for the TypeScript compatibility test"
    );
    let root = temp_root();
    let state = state_dir(&root);
    let kb = root.join("kb");
    private_dir(&kb);
    let approved = write_source(&kb, "notes/a.md", "# evidence\n");
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put(
            "task-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "observed",
                "summary": "rust backup", "next": "verify",
                "refs": [{"id": "notes/a.md", "revision": approved}],
                "externalId": "", "expected": 0, "operation": "cp-1"
            }),
            None,
        )
        .unwrap();
    journal.close();
    let backup_file = root.join("backup.db");
    backup(&state, "proj-a", &kb, &backup_file, None).unwrap();
    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    let out = journal_path(&target, "proj-a").unwrap();
    let empty = empty_log(&root);
    let oracle = ts_oracle_root();
    let script = root.join("restore-oracle.ts");
    fs::write(
        &script,
        format!(
            r#"import {{readFileSync,writeFileSync,mkdirSync}} from "node:fs";
import {{createHash}} from "node:crypto";
import {{dirname,join}} from "node:path";
import {{runRestore}} from "{}/journal-cli.ts";
const [target,kb,from,empty,out] = process.argv.slice(2);
const approved = createHash("sha256").update(readFileSync(join(kb,"notes/a.md"))).digest("hex");
const binding = {{project:"proj-a",worktrees:[target],stateDir:target,kbRoot:kb,files:{{"notes/a.md":approved}}}};
const head = createHash("sha256").update(readFileSync(empty)).digest("hex");
const report = runRestore(binding,{{from,out,revocations:empty,head}});
const log = join(target,"second-brain","proj-a","revocations.log");
mkdirSync(dirname(log),{{recursive:true,mode:0o700}});
writeFileSync(log,readFileSync(empty),{{mode:0o600}});
console.log(JSON.stringify(report));
"#,
            oracle.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    let report = run_ts_args(
        &script,
        &[
            target.to_str().unwrap(),
            kb.to_str().unwrap(),
            backup_file.to_str().unwrap(),
            empty.to_str().unwrap(),
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(report["ok"], true);
    let target_journal = Journal::open(&target, "proj-a").unwrap();
    let entry = target_journal.read("task-1", "k").unwrap().unwrap();
    assert_eq!(entry.summary, "rust backup");
    assert_eq!(
        entry.refs,
        vec![journal::Ref {
            id: "notes/a.md".to_string(),
            revision: approved
        }]
    );
    target_journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
#[cfg(unix)]
fn typescript_backup_restores_through_rust() {
    assert!(
        bun_available(),
        "Bun is required for the TypeScript compatibility test"
    );
    let root = temp_root();
    let state = state_dir(&root);
    let kb = root.join("kb");
    private_dir(&kb);
    write_source(&kb, "notes/a.md", "# ts evidence\n");
    let backup_file = root.join("ts-backup.db");
    let oracle = ts_oracle_root();
    let script = root.join("backup-oracle.ts");
    fs::write(
        &script,
        format!(
            r#"import {{readFileSync}} from "node:fs";
import {{createHash}} from "node:crypto";
import {{join}} from "node:path";
import {{openJournal}} from "{}/journal.ts";
import {{runBackup}} from "{}/journal-cli.ts";
const [state,kb,backup] = process.argv.slice(2);
const approved = createHash("sha256").update(readFileSync(join(kb,"notes/a.md"))).digest("hex");
const binding = {{project:"proj-a",worktrees:[state],stateDir:state,kbRoot:kb,files:{{"notes/a.md":approved}}}};
const j = openJournal(binding);
const entry = j.put("task-1","sess-ts",{{kind:"checkpoint",key:"k",outcome:"observed",summary:"ts backup",next:"verify",refs:[{{id:"notes/a.md",revision:approved}}],externalId:"",expected:0,operation:"ts-cp"}});
const report = runBackup(binding,backup);
j.close();
console.log(JSON.stringify({{entry,report}}));
"#,
            oracle.to_string_lossy().replace('\\', "/"),
            oracle.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    let created = run_ts_args(
        &script,
        &[
            state.to_str().unwrap(),
            kb.to_str().unwrap(),
            backup_file.to_str().unwrap(),
        ],
    );
    assert_eq!(created["report"]["ok"], true);

    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    let out = journal_path(&target, "proj-a").unwrap();
    let empty = empty_log(&root);
    let restored = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &empty,
            head: &log_head(&empty),
            manifest: None,
            evidence: None,
        },
    )
    .unwrap();
    assert!(restored.ok);
    install_log(&empty, &target, "proj-a");
    let target_journal = Journal::open(&target, "proj-a").unwrap();
    let entry = target_journal.read("task-1", "k").unwrap().unwrap();
    assert_eq!(entry.summary, "ts backup");
    assert_eq!(entry.refs[0].id, "notes/a.md");
    target_journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
#[cfg(unix)]
fn typescript_and_rust_read_each_others_journal_and_log() {
    assert!(
        bun_available(),
        "Bun is required for the TypeScript compatibility test"
    );
    let root = temp_root();
    let state = state_dir(&root);
    let oracle = ts_oracle_root();
    let oracle = oracle.as_path();
    let create_script = root.join("create.ts");
    fs::write(
        &create_script,
        format!(
            r#"import {{ openJournal }} from "{}/journal.ts";
const state = process.argv[2];
const b = {{ project: "proj-a", worktrees: [state], stateDir: state, kbRoot: state, files: {{}} }};
const j = openJournal(b);
const finding = j.put("req-ts", "sess-ts", {{kind:"checkpoint",key:"finding",outcome:"unknown",summary:"Отчёт — строка\nвторая\tчасть",next:"проверить 100%",refs:[],externalId:"job-42",expected:0,operation:"op-ts-1",provenance:{{basis:"agent-hypothesis",source:"Tests failed: bun test queue.test.ts",receipt:"receipt-1",callId:"call-1"}}}});
const format = j.put("req-ts", "sess-ts", {{kind:"memory",key:"format",outcome:"observed",summary:"Markdown",next:"",refs:[],externalId:"",expected:0,operation:"op-ts-2"}});
j.retract("req-ts", "finding", 1, "sess-ts", "forget-ts");
console.log(JSON.stringify({{ finding, format }}));
j.close();
"#,
            oracle.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    let created = run_ts(&create_script, &state);
    assert_eq!(created["finding"]["version"], 1);

    let journal = Journal::open(&state, "proj-a").unwrap();
    assert_eq!(journal.read("req-ts", "finding").unwrap(), None);
    let format = journal.read("req-ts", "format").unwrap().unwrap();
    assert_eq!(format.summary, "Markdown");
    assert!(journal
        .recall("Markdown")
        .unwrap()
        .iter()
        .any(|entry| entry.key == "format"));
    // The operation row was written by TypeScript; a matching Rust retry must
    // replay instead of failing operation_conflict, which proves input-hash
    // serialization parity in both directions.
    let replay = journal
        .put(
            "req-ts",
            "sess-ts",
            json!({
                "kind": "memory", "key": "format", "outcome": "observed",
                "summary": "Markdown", "next": "", "refs": [], "externalId": "",
                "expected": 0, "operation": "op-ts-2"
            }),
            None,
        )
        .unwrap();
    assert_eq!(replay, format);
    journal
        .retract("req-ts", "format", json!(1), "sess-rust", "forget-rust")
        .unwrap();
    journal
        .put(
            "req-ts",
            "sess-rust",
            json!({
                "kind": "checkpoint", "key": "rust", "outcome": "observed",
                "summary": "Rust wrote this", "next": "continue", "refs": [],
                "externalId": "", "expected": 0, "operation": "op-rust-1"
            }),
            None,
        )
        .unwrap();
    journal.close();

    let read_script = root.join("read.ts");
    fs::write(
        &read_script,
        format!(
            r#"import {{ openJournal }} from "{}/journal.ts";
const state = process.argv[2];
const b = {{ project: "proj-a", worktrees: [state], stateDir: state, kbRoot: state, files: {{}} }};
const j = openJournal(b);
const replay = j.put("req-ts", "sess-ts", {{kind:"checkpoint",key:"rust",outcome:"observed",summary:"Rust wrote this",next:"continue",refs:[],externalId:"",expected:0,operation:"op-rust-1"}});
console.log(JSON.stringify({{finding:j.read("req-ts","finding"),format:j.read("req-ts","format"),rust:j.read("req-ts","rust"),replay,requests:j.requests()}}));
j.close();
"#,
            oracle.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    let read = run_ts(&read_script, &state);
    assert!(read["finding"].is_null());
    assert!(read["format"].is_null());
    assert_eq!(read["rust"]["summary"], "Rust wrote this");
    assert_eq!(read["replay"]["version"], 1);
    assert_eq!(read["requests"], json!(["req-ts"]));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn recall_is_always_available_and_respects_retraction() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put(
            "req-1",
            "sess-1",
            json!({
                "kind": "memory", "key": "format", "outcome": "observed",
                "summary": "Отчёты проекта храним в Markdown", "next": "",
                "refs": [], "externalId": "user", "expected": 0, "operation": "op-1"
            }),
            None,
        )
        .unwrap();
    journal
        .put(
            "req-1",
            "sess-1",
            json!({
                "kind": "memory", "key": "tokens", "outcome": "observed",
                "summary": "Расход токенов в промпте", "next": "",
                "refs": [], "externalId": "", "expected": 0, "operation": "op-2"
            }),
            None,
        )
        .unwrap();
    let recalled = journal.recall("В каком формате отчёты?").unwrap();
    assert_eq!(recalled.first().unwrap().key, "format");
    assert!(journal
        .recall("Markdown")
        .unwrap()
        .iter()
        .any(|entry| entry.key == "format"));
    assert!(journal.recall("несвязанная тема").unwrap().is_empty());
    assert!(journal.recall("как это что").unwrap().is_empty());
    assert_eq!(journal.recall("").unwrap().len(), 2);
    journal
        .retract("req-1", "format", json!(1), "sess-1", "forget")
        .unwrap();
    assert!(journal.recall("Markdown").unwrap().is_empty());
    assert!(journal.recall("отчёты").unwrap().is_empty());
    journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn backup_watermark_requires_a_covering_log_and_restore_is_incremental() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put("task-1", "sess-1", put_value(0, "cp-1"), None)
        .unwrap();
    let kept = journal
        .put(
            "task-2",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "observed",
                "summary": "kept", "next": "", "refs": [], "externalId": "",
                "expected": 0, "operation": "cp-2"
            }),
            None,
        )
        .unwrap();
    journal
        .retract("task-1", "k", json!(1), "sess-1", "revoke-1")
        .unwrap();
    journal.close();
    let log = revocation_log_path(&state, "proj-a").unwrap();
    let head = log_head(&log);
    let backup_file = root.join("backup.db");
    let report = backup(&state, "proj-a", &root.join("kb"), &backup_file, None).unwrap();
    assert_eq!(report.watermark.seq, 1);
    assert_eq!(report.revocations.as_deref(), Some(log.to_str().unwrap()));
    assert_eq!(report.revocation_head, head);
    assert_eq!(report.live, 1);

    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    let out = journal_path(&target, "proj-a").unwrap();
    let empty = empty_log(&root);
    let error = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &empty,
            head: &log_head(&empty),
            manifest: None,
            evidence: None,
        },
    )
    .unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::RevocationLogUnavailable)
    );
    assert!(!out.exists());

    let restored = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &log,
            head: &head,
            manifest: None,
            evidence: None,
        },
    )
    .unwrap();
    assert_eq!(restored.applied_revocations, 0);
    assert_eq!(restored.live, 1);
    install_log(&log, &target, "proj-a");
    let target_journal = Journal::open(&target, "proj-a").unwrap();
    assert_eq!(target_journal.read("task-2", "k").unwrap(), Some(kept));
    target_journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn legacy_v1_backup_restores_and_upgrades_on_open() {
    let root = temp_root();
    let state = state_dir(&root);
    let journal = Journal::open(&state, "proj-a").unwrap();
    let original = journal
        .put(
            "r",
            "s",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "unknown",
                "summary": "legacy", "next": "", "refs": [], "externalId": "",
                "expected": 0, "operation": "first",
                "provenance": {
                    "basis": "agent-hypothesis", "source": "Tests failed",
                    "receipt": "receipt-1"
                }
            }),
            None,
        )
        .unwrap();
    journal.close();
    let file = journal_path(&state, "proj-a").unwrap();
    let conn = Connection::open(&file).unwrap();
    conn.execute_batch(
        "DROP TRIGGER IF EXISTS memory_insert;
         DROP TABLE IF EXISTS memory_fts;
         ALTER TABLE revisions DROP COLUMN provenance;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    conn.close().unwrap();

    let backup_file = root.join("legacy.db");
    let report = backup(&state, "proj-a", &root.join("kb"), &backup_file, None).unwrap();
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(root.join("legacy.db.manifest.json")).unwrap())
            .unwrap();
    assert_eq!(manifest["schema"], 1);
    assert_eq!(report.live, 1);

    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    let out = journal_path(&target, "proj-a").unwrap();
    let log = empty_log(&root);
    restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &log,
            head: &log_head(&log),
            manifest: None,
            evidence: None,
        },
    )
    .unwrap();
    install_log(&log, &target, "proj-a");
    let target_journal = Journal::open(&target, "proj-a").unwrap();
    let restored = target_journal.read("r", "k").unwrap().unwrap();
    assert_eq!(restored.summary, original.summary);
    assert_eq!(restored.provenance, None);
    assert_eq!(target_journal.integrity().unwrap().schema, 2);
    target_journal.close();
    let _ = fs::remove_dir_all(root);
}

#[test]
fn restore_refuses_tampered_manifest_or_evidence() {
    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    let root = temp_root();
    let state = state_dir(&root);
    let kb = root.join("kb");
    private_dir(&kb);
    let revision = write_source(&kb, "notes/a.md", "# approved\n");
    let journal = Journal::open(&state, "proj-a").unwrap();
    journal
        .put(
            "task-1",
            "sess-1",
            json!({
                "kind": "checkpoint", "key": "k", "outcome": "unknown",
                "summary": "checkpoint", "next": "", "refs": [
                    {"id": "notes/a.md", "revision": revision}
                ], "externalId": "", "expected": 0, "operation": "cp-1"
            }),
            None,
        )
        .unwrap();
    journal.close();
    let backup_file = root.join("backup.db");
    backup(&state, "proj-a", &kb, &backup_file, None).unwrap();
    let manifest_path = root.join("backup.db.manifest.json");
    let manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();

    let target = root.join("target");
    private_dir(&target);
    project_dir(&target, "proj-a");
    let out = journal_path(&target, "proj-a").unwrap();
    let log = empty_log(&root);
    let head = log_head(&log);

    let tampered_manifest_path = root.join("tampered.manifest.json");
    let mut tampered = manifest.clone();
    tampered["counts"]["live"] = json!(2);
    fs::write(
        &tampered_manifest_path,
        serde_json::to_string(&tampered).unwrap(),
    )
    .unwrap();
    let error = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &log,
            head: &head,
            manifest: Some(&tampered_manifest_path),
            evidence: None,
        },
    )
    .unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::StorageUnavailable)
    );
    assert!(!out.exists());

    let wrong_revision_path = root.join("wrong-revision.manifest.json");
    let mut wrong_revision = manifest.clone();
    wrong_revision["evidence"][0]["revisions"] = json!(["r1"]);
    fs::write(
        &wrong_revision_path,
        serde_json::to_string(&wrong_revision).unwrap(),
    )
    .unwrap();
    let error = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &log,
            head: &head,
            manifest: Some(&wrong_revision_path),
            evidence: None,
        },
    )
    .unwrap_err();
    assert_eq!(error_kind(&error), Some(JournalErrorCode::ValidationError));
    assert!(!out.exists());

    let tampered_evidence = root.join("tampered.evidence");
    private_dir(&tampered_evidence);
    fs::copy(
        root.join("backup.db.evidence/0000.md"),
        tampered_evidence.join("0000.md"),
    )
    .unwrap();
    fs::write(tampered_evidence.join("0000.md"), "# tampered\n").unwrap();
    let error = restore(
        "proj-a",
        &RestoreOptions {
            from: &backup_file,
            out: &out,
            revocations: &log,
            head: &head,
            manifest: None,
            evidence: Some(&tampered_evidence),
        },
    )
    .unwrap_err();
    assert_eq!(
        error_kind(&error),
        Some(JournalErrorCode::StorageUnavailable)
    );
    assert!(!out.exists());

    #[cfg(unix)]
    {
        let linked_evidence = root.join("linked.evidence");
        private_dir(&linked_evidence);
        symlink(
            root.join("backup.db.evidence/0000.md"),
            linked_evidence.join("0000.md"),
        )
        .unwrap();
        let error = restore(
            "proj-a",
            &RestoreOptions {
                from: &backup_file,
                out: &out,
                revocations: &log,
                head: &head,
                manifest: None,
                evidence: Some(&linked_evidence),
            },
        )
        .unwrap_err();
        assert_eq!(
            error_kind(&error),
            Some(JournalErrorCode::StorageUnavailable)
        );
        assert!(!out.exists());
    }
    let _ = fs::remove_dir_all(root);
}
