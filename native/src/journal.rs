//! Recoverable journal compatible with Second Brain schema version 2.
//!
//! The journal is deliberately independent from the search index: `journal.db`
//! holds revisions, operation replay records, events and revocations, while
//! `revocations.log` is the authoritative append-only retraction chain.  The
//! SQLite tables are written with the same column layout as the TypeScript
//! implementation, so a database created by either side can be opened by the
//! other one.  JSON arrays hashed for idempotency are serialized byte for byte
//! like `JSON.stringify` does in JavaScript.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const JOURNAL_SCHEMA_VERSION: i64 = 2;
const BUSY_TIMEOUT_MS: u64 = 5_000;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;
#[cfg(unix)]
const EVIDENCE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;
const MAX_EVIDENCE_FILES: usize = 10_000;
const COPY_BUFFER: usize = 64 * 1024;

type BusyDeadline = Instant;

fn busy_deadline() -> BusyDeadline {
    Instant::now() + Duration::from_millis(BUSY_TIMEOUT_MS)
}

fn busy_window_open(deadline: BusyDeadline) -> bool {
    Instant::now() < deadline
}

fn remaining_busy_time(deadline: BusyDeadline) -> Duration {
    deadline
        .checked_duration_since(Instant::now())
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalErrorCode {
    ValidationError,
    RevisionConflict,
    OperationConflict,
    Retracted,
    BindingUnavailable,
    StorageUnavailable,
    RevocationLogUnavailable,
}

impl JournalErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ValidationError => "validation_error",
            Self::RevisionConflict => "revision_conflict",
            Self::OperationConflict => "operation_conflict",
            Self::Retracted => "retracted",
            Self::BindingUnavailable => "binding_unavailable",
            Self::StorageUnavailable => "storage_unavailable",
            Self::RevocationLogUnavailable => "revocation_log_unavailable",
        }
    }
}

#[derive(Debug)]
pub struct JournalError {
    pub code: JournalErrorCode,
    pub message: String,
}

impl JournalError {
    fn new(code: JournalErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for JournalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JournalError {}

pub fn error_code(error: &(dyn std::error::Error + 'static)) -> Option<JournalErrorCode> {
    error.downcast_ref::<JournalError>().map(|error| error.code)
}

fn jerr(code: JournalErrorCode, message: impl Into<String>) -> crate::Error {
    Box::new(JournalError::new(code, message))
}

fn fail<T>(code: JournalErrorCode, message: impl Into<String>) -> crate::Result<T> {
    Err(jerr(code, message))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ref {
    pub id: String,
    pub revision: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub basis: String,
    pub source: String,
    pub receipt: String,
    #[serde(rename = "callId", skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub kind: String,
    pub key: String,
    pub version: u64,
    pub request: String,
    pub session: String,
    pub outcome: String,
    pub summary: String,
    pub next: String,
    pub refs: Vec<Ref>,
    #[serde(rename = "externalId")]
    pub external_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationEntry {
    pub seq: u64,
    pub project: String,
    pub request: String,
    pub key: String,
    pub version: u64,
    pub operation: String,
    pub at: String,
    #[serde(rename = "prevHash")]
    pub prev_hash: String,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevocationLog {
    pub entries: Vec<RevocationEntry>,
    pub seq: u64,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watermark {
    pub seq: u64,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PutInput {
    kind: String,
    key: String,
    outcome: String,
    summary: String,
    next: String,
    refs: Vec<Ref>,
    external_id: String,
    expected: u64,
    operation: String,
    provenance: Option<Provenance>,
}

#[derive(Clone)]
struct StoredHead {
    version: u64,
    status: String,
    operation: String,
    kind: String,
    outcome: String,
    summary: String,
    next_action: String,
    refs: String,
    external_id: String,
    session: String,
}

struct Inner {
    conn: Connection,
    fts: bool,
    log_cache: Option<LogCache>,
}

struct LogCache {
    signature: FileSignature,
    log: Arc<RevocationLog>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileSignature {
    len: u64,
    modified: Option<SystemTime>,
    changed: (i64, i64),
    inode: u64,
    device: u64,
}

impl FileSignature {
    fn from_metadata(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                // ctime catches same-length rewrites that restore mtime.
                changed: (metadata.ctime(), metadata.ctime_nsec()),
                inode: metadata.ino(),
                device: metadata.dev(),
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            Self {
                len: metadata.len(),
                modified: metadata.modified().ok(),
                changed: (
                    metadata.creation_time() as i64,
                    metadata.last_write_time() as i64,
                ),
                inode: 0,
                device: 0,
            }
        }
    }
}

pub struct Journal {
    project: String,
    state_dir: PathBuf,
    log_path: PathBuf,
    inner: Mutex<Option<Inner>>,
}

impl Journal {
    pub fn open(state_dir: &Path, project: &str) -> crate::Result<Self> {
        let project = validate_project(project)?;
        let state_dir = real_state_dir(state_dir)?;
        let dir = storage_dir(&state_dir, &project)?;
        ensure_private_dir(&dir)?;
        let db_path = dir.join("journal.db");
        let log_path = dir.join("revocations.log");
        check_private_file(&db_path)?;

        let conn = Connection::open(&db_path).map_err(|_| {
            jerr(
                JournalErrorCode::StorageUnavailable,
                "journal storage unavailable",
            )
        })?;
        let mut inner = Inner {
            conn,
            fts: false,
            log_cache: None,
        };
        let setup = setup_database(&mut inner, &db_path, &log_path, &project);
        if let Err(error) = setup {
            return Err(normalize_error(error));
        }

        Ok(Self {
            project,
            state_dir,
            log_path,
            inner: Mutex::new(Some(inner)),
        })
    }

    fn with_inner<T>(&self, f: impl FnOnce(&mut Inner) -> crate::Result<T>) -> crate::Result<T> {
        let mut guard = self.inner.lock().map_err(|_| {
            jerr(
                JournalErrorCode::StorageUnavailable,
                "journal storage unavailable",
            )
        })?;
        let inner = guard
            .as_mut()
            .ok_or_else(|| jerr(JournalErrorCode::StorageUnavailable, "journal is closed"))?;
        f(inner).map_err(normalize_error)
    }

    pub fn requests(&self) -> crate::Result<Vec<String>> {
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            let mut statement = inner.conn.prepare_cached(
                "SELECT DISTINCT request FROM head WHERE status = 'live' ORDER BY request",
            )?;
            let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
            let mut requests = Vec::new();
            for row in rows {
                requests.push(row?);
            }
            Ok(requests)
        })
    }

    // No global latest-wins rule: callers may resume only a unique live task.
    pub(crate) fn pending_checkpoints(&self) -> crate::Result<Vec<Entry>> {
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            let mut stmt = inner.conn.prepare_cached(
                "SELECT * FROM head WHERE key='auto-checkpoint' AND kind='checkpoint' \
                 AND status='live' AND external_id IN ('auto-pending','auto-pending-rpc') \
                 AND unixepoch(created_at) >= unixepoch('now','-14 days') LIMIT 2",
            )?;
            let rows = stmt.query_map([], to_entry)?;
            collect_entries(rows)
        })
    }

    pub fn recall(&self, query: &str) -> crate::Result<Vec<Entry>> {
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            recall_entries(&inner.conn, inner.fts, query, false)
        })
    }

    pub(crate) fn recall_related(&self, query: &str, related: &str) -> crate::Result<Vec<Entry>> {
        if related.is_empty() {
            return self.recall(query);
        }
        let (direct, extra) = self.channels(query, related, false)?;
        Ok(crate::concepts::combine(direct, extra, 5, |a, b| {
            a.request == b.request && a.key == b.key
        }))
    }

    // Keep ranking metadata out of Entry: its serialization is part of the journal contract.
    pub(crate) fn channels(
        &self,
        query: &str,
        related: &str,
        automatic: bool,
    ) -> crate::Result<(Vec<Entry>, Vec<Entry>)> {
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            let tx = inner.conn.transaction()?;
            let direct = recall_entries(&tx, inner.fts, query, automatic)?;
            let extra = if related.is_empty() {
                Vec::new()
            } else {
                recall_entries(&tx, inner.fts, related, automatic)?
            };
            tx.commit()?;
            Ok((direct, extra))
        })
    }

    #[cfg(feature = "semantic")]
    pub(crate) fn memory_page(&self, request: &str, key: &str) -> crate::Result<Vec<Entry>> {
        self.with_inner(|inner| {
            ensure_authority(inner,&self.log_path,&self.project)?;
            let mut stmt=inner.conn.prepare_cached("SELECT * FROM head WHERE (request,key)>(?1,?2) AND status='live' AND kind='memory' ORDER BY request,key LIMIT 8")?;
            let rows=stmt.query_map(params![request,key],to_entry)?;
            collect_entries(rows)
        })
    }

    pub(crate) fn confirmations(&self, row: &Entry) -> crate::Result<(i64, String)> {
        self.with_inner(|inner| {
            Ok(inner.conn.prepare_cached("SELECT count(*), coalesce(max(created_at),'') FROM operations WHERE request=?1 AND key=?2 AND version=?3")?
                .query_row(params![row.request,row.key,row.version as i64], |r| Ok((r.get(0)?,r.get(1)?)))?)
        })
    }

    pub(crate) fn age(&self, entry: &Entry) -> crate::Result<Option<i64>> {
        self.with_inner(|inner| {
            Ok(inner.conn.prepare_cached("SELECT max(0, unixepoch() - unixepoch(created_at)) FROM revisions WHERE request=?1 AND key=?2 AND version=?3")?
                .query_row(params![entry.request, entry.key, entry.version as i64], |r| r.get(0))?)
        })
    }

    pub fn list(&self, request: &str) -> crate::Result<Vec<Entry>> {
        let request = validate_id(request, "request")?;
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            live_entries(&inner.conn, Some(&request))
        })
    }

    pub fn read(&self, request: &str, key: &str) -> crate::Result<Option<Entry>> {
        let request = validate_id(request, "request")?;
        let key = validate_id(key, "key")?;
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            let mut statement = inner.conn.prepare_cached(
                "SELECT * FROM revisions WHERE request = ?1 AND key = ?2 \
                 ORDER BY version DESC LIMIT 1",
            )?;
            let entry = statement
                .query_row(params![request, key], |row| {
                    let status: String = row.get("status")?;
                    if status == "live" {
                        to_entry(row)
                    } else {
                        Err(rusqlite::Error::QueryReturnedNoRows)
                    }
                })
                .optional()?;
            Ok(entry)
        })
    }

    pub fn put(
        &self,
        request: &str,
        session: &str,
        input: Value,
        read_version: Option<Value>,
    ) -> crate::Result<Entry> {
        let request = validate_id(request, "request")?;
        let session = validate_id(session, "session")?;
        let input = validate_put(&input)?;
        let read_version = match read_version {
            Some(value) => Some(json_integer(&value, "readVersion")?),
            None => None,
        };
        self.with_inner(|inner| {
            put_inner(inner, self, &request, &session, &input, read_version, false)
        })
    }

    // Only the grounded runtime path can opt in. Generic journal operations
    // retain their strict operation-key and expected-version semantics.
    pub(crate) fn remember(
        &self,
        request: &str,
        session: &str,
        input: Value,
    ) -> crate::Result<Entry> {
        let request = validate_id(request, "request")?;
        let session = validate_id(session, "session")?;
        let input = validate_put(&input)?;
        self.with_inner(|inner| put_inner(inner, self, &request, &session, &input, Some(0), true))
    }

    pub fn retract(
        &self,
        request: &str,
        key: &str,
        expected: Value,
        session: &str,
        operation: &str,
    ) -> crate::Result<()> {
        let request = validate_id(request, "request")?;
        let key = validate_id(key, "key")?;
        let expected = json_integer(&expected, "expected")?;
        let session = validate_id(session, "session")?;
        let operation = validate_id(operation, "operation")?;
        self.with_inner(|inner| {
            retract_inner(inner, self, &request, &key, expected, &session, &operation)
        })?;
        // The primary revocation is durable. A missing, corrupt or locked cache
        // must not turn it into a failed write. Resolution always checks the head.
        let _ = self.purge_vectors(&request, &key);
        Ok(())
    }

    fn purge_vectors(&self, request: &str, key: &str) -> crate::Result<()> {
        use rusqlite::OpenFlags;
        let path = self.log_path.with_file_name("semantic.db");
        if !path.exists() {
            return Ok(());
        }
        check_private_file(&path)?;
        #[cfg(unix)]
        if fs::metadata(&path)?.nlink() != 1 {
            return Ok(());
        }
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.busy_timeout(std::time::Duration::from_millis(10))?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA secure_delete=ON;")?;
        if db.query_row("PRAGMA application_id", [], |r| r.get::<_, i64>(0))? == 0x53424d31 {
            db.execute("DELETE FROM fragments WHERE project=?1 AND kind='entry' AND request=?2 AND source=?3",params![self.project,request,key])?;
        }
        Ok(())
    }

    pub fn close(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(inner) = guard.take() {
                drop(inner.conn);
            }
        }
    }

    pub fn backup(
        &self,
        kb_root: &Path,
        out: &Path,
        revocations: Option<&Path>,
    ) -> crate::Result<BackupReport> {
        backup(&self.state_dir, &self.project, kb_root, out, revocations)
    }

    pub fn restore(&self, options: &RestoreOptions<'_>) -> crate::Result<RestoreReport> {
        restore(&self.project, options)
    }

    /// Live entries for one request in the historical `/brain export` shape.
    pub fn export(&self, request: &str) -> crate::Result<Value> {
        let request = validate_id(request, "request")?;
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            let entries = live_entries(&inner.conn, Some(&request))?;
            #[derive(Serialize)]
            struct Export<'a> {
                project: &'a str,
                request: &'a str,
                entries: &'a [Entry],
            }
            serde_json::to_value(Export {
                project: &self.project,
                request: &request,
                entries: &entries,
            })
            .map_err(Into::into)
        })
    }

    pub fn export_all(&self) -> crate::Result<Value> {
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            let entries = live_entries(&inner.conn, None)?;
            #[derive(Serialize)]
            struct Export<'a> {
                project: &'a str,
                entries: &'a [Entry],
            }
            serde_json::to_value(Export {
                project: &self.project,
                entries: &entries,
            })
            .map_err(Into::into)
        })
    }

    pub fn integrity(&self) -> crate::Result<IntegrityReport> {
        self.with_inner(|inner| {
            ensure_authority(inner, &self.log_path, &self.project)?;
            assert_integrity(&inner.conn)?;
            verify_project(&inner.conn, &self.project)?;
            let watermark = stored_watermark(&inner.conn)?;
            let counts = table_counts(&inner.conn)?;
            Ok(IntegrityReport {
                ok: true,
                project: self.project.clone(),
                schema: user_version(&inner.conn)?,
                live: live_entries(&inner.conn, None)?.len(),
                revisions: counts.revisions,
                operations: counts.operations,
                events: counts.events,
                revocations: counts.revocations,
                watermark,
                fts: inner.fts,
            })
        })
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(inner) = guard.take() {
                drop(inner.conn);
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntegrityReport {
    pub ok: bool,
    pub project: String,
    pub schema: i64,
    pub live: usize,
    pub revisions: u64,
    pub operations: u64,
    pub events: u64,
    pub revocations: u64,
    pub watermark: Watermark,
    pub fts: bool,
}

pub fn journal_path(state_dir: &Path, project: &str) -> crate::Result<PathBuf> {
    let project = validate_project(project)?;
    let state_dir = real_state_dir(state_dir)?;
    Ok(storage_dir(&state_dir, &project)?.join("journal.db"))
}

pub fn revocation_log_path(state_dir: &Path, project: &str) -> crate::Result<PathBuf> {
    let project = validate_project(project)?;
    let state_dir = real_state_dir(state_dir)?;
    Ok(storage_dir(&state_dir, &project)?.join("revocations.log"))
}

fn setup_database(
    inner: &mut Inner,
    db_path: &Path,
    log_path: &Path,
    project: &str,
) -> crate::Result<()> {
    set_file_mode(db_path, PRIVATE_FILE_MODE)?;
    for suffix in ["-wal", "-shm"] {
        let path = with_suffix(db_path, suffix);
        if path.exists() {
            set_file_mode(&path, PRIVATE_FILE_MODE)?;
        }
    }

    let deadline = busy_deadline();
    inner.conn.busy_timeout(remaining_busy_time(deadline))?;
    // Concurrent first opens can race while switching the file to WAL.
    retry_busy(&inner.conn, deadline, || {
        inner
            .conn
            .query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        Ok(())
    })?;
    inner.conn.pragma_update(None, "synchronous", "FULL")?;
    init_schema(&mut inner.conn, project, deadline)?;
    inner.fts = index_memory(inner, deadline)?;
    let checkpoint_index: bool = inner.conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type='index' AND name='auto_checkpoint_key')",
        [], |row| row.get(0),
    )?;
    if !checkpoint_index {
        in_write_tx(&mut inner.conn, deadline, |tx| {
            tx.execute_batch("CREATE INDEX IF NOT EXISTS auto_checkpoint_key ON revisions(key,request,version DESC) WHERE key='auto-checkpoint'")?;
            Ok(())
        })?;
    }
    // A clean open must not take BEGIN IMMEDIATE just to discover that the
    // authoritative log and the stored watermark already agree.
    if !authority_in_sync(inner, log_path, project)? {
        let Inner {
            conn, log_cache, ..
        } = inner;
        in_write_tx(conn, deadline, |tx| {
            let stored = stored_watermark(tx)?;
            let log = read_log_cached(log_cache, log_path, project, stored.seq > 0)?;
            reconcile_tx(tx, &log, project, "reconcile").map(|_| ())
        })?;
    }
    for suffix in ["-wal", "-shm"] {
        let path = with_suffix(db_path, suffix);
        if path.exists() {
            set_file_mode(&path, PRIVATE_FILE_MODE)?;
        }
    }
    Ok(())
}

// A diagnostic describes a failed run, not a different command. Keep the
// revision in the identity; preserve the complete summary for the comparison.
fn check_identity(summary: &str) -> Option<(&str, &str, Option<&str>)> {
    let (kind, tail) = summary.split_once(' ')?;
    if !matches!(kind, "Tests" | "Verification") {
        return None;
    }
    let details = tail
        .strip_prefix("passed: ")
        .or_else(|| tail.strip_prefix("failed: "))?;
    let (run, revision) = details
        .split_once(" [revision:")
        .map_or((details, None), |(run, rev)| (run, Some(rev)));
    let command = run.split_once(" [diagnostic:").map_or(run, |(cmd, _)| cmd);
    Some((kind, command, revision))
}

// Consolidate within one request, under the same writer lock as insertion.
// A transition from passed -> failed -> passed is not a duplicate.
fn equivalent_memory(
    conn: &Connection,
    request: &str,
    input: &PutInput,
) -> crate::Result<Option<Entry>> {
    let Some(proof) = input.provenance.as_ref() else {
        return Ok(None);
    };
    if proof.basis != "tool-observation" || proof.source != input.summary {
        // A model can cite the same evidence from a differently worded prompt.
        // Compare its actual excerpt, not the turn-specific receipt. Never
        // equate paraphrases or promote a hypothesis to an observation.
        return Ok(conn
            .prepare_cached(
                "SELECT * FROM head WHERE request=?1 AND kind='memory' AND status='live'
             AND summary=?2 AND outcome=?3 AND external_id=?4
             AND json_extract(provenance,'$.source')=?5 AND json_extract(provenance,'$.basis')=?4
             ORDER BY created_at DESC, key LIMIT 1",
            )?
            .query_row(
                params![
                    request,
                    input.summary,
                    input.outcome,
                    proof.basis,
                    proof.source
                ],
                to_entry,
            )
            .optional()?);
    }
    let identity = check_identity(&input.summary);
    let mut statement = conn.prepare_cached(
        "SELECT h.* FROM events e JOIN head h ON h.request=e.request AND h.key=e.key AND h.version=e.version
         WHERE e.request=?1 AND h.kind='memory' AND h.status='live'
         AND (h.summary=?2 OR (?3 IS NOT NULL AND instr(h.summary, ?3)>0))
         AND h.external_id='tool-observation' AND json_extract(h.provenance,'$.source')=h.summary
         AND json_extract(h.provenance,'$.basis')='tool-observation' ORDER BY e.seq DESC"
    )?;
    let mut rows = statement.query(params![
        request,
        input.summary,
        identity.map(|(_, command, _)| command)
    ])?;
    while let Some(row) = rows.next()? {
        let summary: String = row.get("summary")?;
        if summary == input.summary {
            let previous = to_entry(row)?;
            return Ok((previous.outcome == input.outcome).then_some(previous));
        }
        if identity.is_some() && check_identity(&summary) == identity {
            return Ok(None);
        }
    }
    Ok(None)
}

fn put_inner(
    inner: &mut Inner,
    journal: &Journal,
    request: &str,
    session: &str,
    input: &PutInput,
    read_version: Option<u64>,
    consolidate: bool,
) -> crate::Result<Entry> {
    let input_hash = input_hash(input);
    let log_path = &journal.log_path;
    let project = journal.project.as_str();
    let deadline = busy_deadline();
    let Inner {
        conn, log_cache, ..
    } = inner;
    in_write_tx(conn, deadline, |tx| {
        reconcile_from_disk(tx, log_cache, log_path, project)?;
        if let Some((stored_hash, result)) = operation_row(tx, request, &input.operation)? {
            if stored_hash != input_hash {
                return fail(
                    JournalErrorCode::OperationConflict,
                    "operation key was used with different content",
                );
            }
            let saved: Entry = serde_json::from_str(&result)?;
            // Consolidated operations point to the original, not the new receipt key.
            let head = latest_head(tx, request, &saved.key)?;
            if head.as_ref().map(|head| head.status.as_str()) == Some("retracted") {
                return fail(JournalErrorCode::Retracted, "entry is retracted");
            }
            return Ok(saved);
        }
        if let Some(read_version) = read_version {
            if read_version != input.expected {
                return fail(
                    JournalErrorCode::RevisionConflict,
                    "session did not read the expected version",
                );
            }
        }
        let head = latest_head(tx, request, &input.key)?;
        if head.as_ref().map(|head| head.status.as_str()) == Some("retracted") {
            return fail(JournalErrorCode::Retracted, "entry is retracted");
        }
        let current = head.as_ref().map(|head| head.version).unwrap_or(0);
        if input.expected != current {
            return fail(
                JournalErrorCode::RevisionConflict,
                "expected version is stale",
            );
        }
        if consolidate {
            if let Some(existing) = equivalent_memory(tx, request, input)? {
                // Remember the idempotency key even when no new revision was needed.
                // Otherwise a retry after an intervening failure invents a new pass.
                tx.prepare_cached("INSERT INTO operations(request,operation,input_hash,key,version,result,created_at) VALUES (?1,?2,?3,?4,?5,?6,?7)")?
                    .execute(params![request,input.operation,input_hash,existing.key,existing.version as i64,serde_json::to_string(&existing)?,now_iso()])?;
                return Ok(existing);
            }
        }
        let version = current + 1;
        let at = now_iso();
        let entry = Entry {
            kind: input.kind.clone(),
            key: input.key.clone(),
            version,
            request: request.to_string(),
            session: session.to_string(),
            outcome: input.outcome.clone(),
            summary: input.summary.clone(),
            next: input.next.clone(),
            refs: input.refs.clone(),
            external_id: input.external_id.clone(),
            provenance: input.provenance.clone(),
        };
        let refs_json = serde_json::to_string(&entry.refs)?;
        let provenance_json = match &entry.provenance {
            Some(provenance) => Some(serde_json::to_string(provenance)?),
            None => None,
        };
        tx.prepare_cached(
            "INSERT INTO revisions(request, key, version, status, kind, outcome, summary, next_action, \
             refs, external_id, session, operation, input_hash, created_at, provenance) \
             VALUES (?1, ?2, ?3, 'live', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        )?
        .execute(params![
            request,
            input.key,
            version as i64,
            entry.kind,
            entry.outcome,
            entry.summary,
            entry.next,
            refs_json,
            entry.external_id,
            entry.session,
            input.operation,
            input_hash,
            at,
            provenance_json,
        ])?;
        tx.prepare_cached(
            "INSERT INTO events(request, key, operation, input_hash, version, event, session, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'put', ?6, ?7)",
        )?
        .execute(params![request, input.key, input.operation, input_hash, version as i64, session, at])?;
        let result = serde_json::to_string(&entry)?;
        tx.prepare_cached(
            "INSERT INTO operations(request, operation, input_hash, key, version, result, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?
        .execute(params![
            request,
            input.operation,
            input_hash,
            input.key,
            version as i64,
            result,
            at,
        ])?;
        Ok(entry)
    })
}

fn retract_inner(
    inner: &mut Inner,
    journal: &Journal,
    request: &str,
    key: &str,
    expected: u64,
    session: &str,
    operation: &str,
) -> crate::Result<()> {
    let log_path = &journal.log_path;
    let project = journal.project.as_str();
    let deadline = busy_deadline();
    let Inner {
        conn, log_cache, ..
    } = inner;
    in_write_tx(conn, deadline, |tx| {
        let stored = stored_watermark(tx)?;
        let log = read_log_cached(log_cache, log_path, project, stored.seq > 0)?;
        reconcile_tx(tx, &log, project, "reconcile")?;
        let head = latest_head(tx, request, key)?;
        let head = match head {
            Some(head) => head,
            None => return fail(JournalErrorCode::RevisionConflict, "entry does not exist"),
        };
        if head.status == "retracted" {
            if head.operation == operation {
                return Ok(());
            }
            return fail(JournalErrorCode::Retracted, "entry is retracted");
        }
        if head.version != expected {
            return fail(
                JournalErrorCode::RevisionConflict,
                "expected version is stale",
            );
        }
        let entry =
            append_revocation_log(log_path, project, &log, request, key, expected, operation)?;
        // Another process cannot append while we hold BEGIN IMMEDIATE, but the
        // file may still have gained the retraction before our commit.  Drop
        // the cached prefix so the next read parses the authoritative file.
        *log_cache = None;
        let next_version = expected + 1;
        let at = now_iso();
        tx.prepare_cached(
            "INSERT INTO revisions(request, key, version, status, kind, outcome, summary, next_action, \
             refs, external_id, session, operation, input_hash, created_at) \
             VALUES (?1, ?2, ?3, 'retracted', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '', ?12)",
        )?
        .execute(params![
            request,
            key,
            next_version as i64,
            head.kind,
            head.outcome,
            head.summary,
            head.next_action,
            head.refs,
            head.external_id,
            session,
            operation,
            at,
        ])?;
        tx.prepare_cached(
            "INSERT INTO events(request, key, operation, input_hash, version, event, session, created_at) \
             VALUES (?1, ?2, ?3, '', ?4, 'retract', ?5, ?6)",
        )?
        .execute(params![request, key, operation, next_version as i64, session, at])?;
        tx.prepare_cached(
            "INSERT INTO revocations(seq, request, key, version, operation, revoked_at, prev_hash, hash) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?
        .execute(params![
            entry.seq as i64,
            request,
            key,
            expected as i64,
            operation,
            entry.at,
            entry.prev_hash,
            entry.hash,
        ])?;
        set_meta(tx, "revocation_seq", &entry.seq.to_string())?;
        set_meta(tx, "revocation_hash", &entry.hash)?;
        Ok(())
    })
}

fn reconcile_from_disk(
    conn: &Connection,
    log_cache: &mut Option<LogCache>,
    log_path: &Path,
    project: &str,
) -> crate::Result<()> {
    let stored = stored_watermark(conn)?;
    let log = read_log_cached(log_cache, log_path, project, stored.seq > 0)?;
    reconcile_tx(conn, &log, project, "reconcile").map(|_| ())
}

fn authority_in_sync(inner: &mut Inner, log_path: &Path, project: &str) -> crate::Result<bool> {
    let stored = stored_watermark(&inner.conn)?;
    let log = read_log_cached(&mut inner.log_cache, log_path, project, stored.seq > 0)?;
    if log.seq != stored.seq || log.hash != stored.hash {
        return Ok(false);
    }
    let row_count: u64 = inner
        .conn
        .query_row("SELECT count(*) FROM revocations", [], |row| {
            row.get::<_, i64>(0)
        })
        .map(|value| value as u64)?;
    if row_count != stored.seq {
        return Ok(false);
    }
    if stored.seq == 0 {
        return Ok(true);
    }
    let anchor = inner
        .conn
        .prepare_cached("SELECT hash FROM revocations WHERE seq = ?1")?
        .query_row([stored.seq as i64], |row| row.get::<_, String>(0))
        .optional()?;
    Ok(anchor.as_deref() == Some(stored.hash.as_str()))
}

fn ensure_authority(inner: &mut Inner, log_path: &Path, project: &str) -> crate::Result<()> {
    let deadline = busy_deadline();
    for attempt in 0..2 {
        let stored = stored_watermark(&inner.conn)?;
        let log = read_log_cached(&mut inner.log_cache, log_path, project, stored.seq > 0)?;
        if log.seq == stored.seq {
            if log.hash != stored.hash {
                return fail(
                    JournalErrorCode::RevocationLogUnavailable,
                    "revocation log does not cover the journal",
                );
            }
            return Ok(());
        }
        if log.seq < stored.seq {
            return fail(
                JournalErrorCode::RevocationLogUnavailable,
                "revocation log is behind the journal",
            );
        }
        match in_write_tx(&mut inner.conn, deadline, |tx| {
            reconcile_tx(tx, &log, project, "reconcile").map(|_| ())
        }) {
            Ok(()) => return Ok(()),
            Err(error)
                if attempt == 0
                    && error_code(error.as_ref())
                        == Some(JournalErrorCode::RevocationLogUnavailable) =>
            {
                inner.log_cache = None;
            }
            Err(error) => return Err(error),
        }
    }
    fail(
        JournalErrorCode::RevocationLogUnavailable,
        "revocation log does not cover the journal",
    )
}

fn operation_row(
    conn: &Connection,
    request: &str,
    operation: &str,
) -> crate::Result<Option<(String, String)>> {
    let mut statement = conn.prepare_cached(
        "SELECT input_hash, result FROM operations WHERE request = ?1 AND operation = ?2",
    )?;
    statement
        .query_row(params![request, operation], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .optional()
        .map_err(Into::into)
}

fn latest_head(conn: &Connection, request: &str, key: &str) -> crate::Result<Option<StoredHead>> {
    let mut statement = conn.prepare_cached(
        "SELECT version, status, operation, kind, outcome, summary, next_action, refs, \
         external_id, session FROM revisions WHERE request = ?1 AND key = ?2 \
         ORDER BY version DESC LIMIT 1",
    )?;
    statement
        .query_row(params![request, key], |row| {
            Ok(StoredHead {
                version: row_u64(row, "version")?,
                status: row.get("status")?,
                operation: row.get("operation")?,
                kind: row.get("kind")?,
                outcome: row.get("outcome")?,
                summary: row.get("summary")?,
                next_action: row.get("next_action")?,
                refs: row.get("refs")?,
                external_id: row.get("external_id")?,
                session: row.get("session")?,
            })
        })
        .optional()
        .map_err(Into::into)
}

fn live_entries(conn: &Connection, request: Option<&str>) -> crate::Result<Vec<Entry>> {
    match request {
        Some(request) => {
            let mut statement = conn.prepare_cached(
                "SELECT * FROM head WHERE status = 'live' AND request = ?1 ORDER BY key",
            )?;
            let rows = statement.query_map([request], to_entry)?;
            collect_entries(rows)
        }
        None => {
            let mut statement = conn
                .prepare_cached("SELECT * FROM head WHERE status = 'live' ORDER BY request, key")?;
            let rows = statement.query_map([], to_entry)?;
            collect_entries(rows)
        }
    }
}

fn collect_entries<F>(rows: rusqlite::MappedRows<'_, F>) -> crate::Result<Vec<Entry>>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Entry>,
{
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

fn to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    let refs_json: String = row.get("refs")?;
    let refs: Vec<Ref> = serde_json::from_str(&refs_json).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })?;
    let provenance_json: Option<String> = optional_column(row, "provenance")?;
    let provenance = match provenance_json {
        Some(raw) => Some(serde_json::from_str(&raw).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?),
        None => None,
    };
    Ok(Entry {
        kind: row.get("kind")?,
        key: row.get("key")?,
        version: row_u64(row, "version")?,
        request: row.get("request")?,
        session: row.get("session")?,
        outcome: row.get("outcome")?,
        summary: row.get("summary")?,
        next: row.get("next_action")?,
        refs,
        external_id: row.get("external_id")?,
        provenance,
    })
}

fn optional_column(row: &rusqlite::Row<'_>, name: &str) -> rusqlite::Result<Option<String>> {
    match row.get::<_, Option<String>>(name) {
        Ok(value) => Ok(value),
        Err(rusqlite::Error::InvalidColumnName(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn row_u64(row: &rusqlite::Row<'_>, name: &str) -> rusqlite::Result<u64> {
    let value: i64 = row.get(name)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, value))
}

fn recall_entries(
    conn: &Connection,
    fts: bool,
    query: &str,
    automatic: bool,
) -> crate::Result<Vec<Entry>> {
    let limit = if automatic { 15 } else { 5 };
    let terms = recall_terms(query);
    if terms.is_empty() {
        if query.trim().is_empty() {
            let mut statement = conn.prepare_cached(
                "SELECT * FROM head WHERE kind IN ('memory', 'checkpoint') AND status = 'live' \
                 ORDER BY created_at DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([limit as i64], to_entry)?;
            return collect_entries(rows);
        }
        return Ok(Vec::new());
    }
    if fts {
        let expression = terms
            .iter()
            .map(|term| {
                let trimmed = if utf16_len(term) > 5 {
                    slice_utf16_drop_last(term, 2)
                } else {
                    term.clone()
                };
                format!("\"{trimmed}\"*")
            })
            .collect::<Vec<_>>()
            .join(" OR ");
        // For auto recall, rank rowids before decoding or joining documents. A
        // broad query can hit the whole journal. Always check live heads after
        // shortlisting; explicit recall retains its unbounded candidate set.
        let sql = if automatic {
            "WITH best AS MATERIALIZED (
               SELECT rowid AS doc,rank AS score FROM memory_fts WHERE memory_fts MATCH ?1
               ORDER BY rank,rowid DESC LIMIT 64
             ) SELECT h.* FROM best JOIN memory_fts f ON f.rowid=best.doc
               JOIN head h ON h.request=f.request AND h.key=f.key
             WHERE h.kind='memory' AND h.status='live'
             ORDER BY best.score,h.created_at DESC,best.doc DESC LIMIT ?2"
        } else {
            "SELECT h.* FROM memory_fts f JOIN head h \
             ON h.request = f.request AND h.key = f.key \
             WHERE memory_fts MATCH ?1 AND h.kind IN ('memory', 'checkpoint') \
             AND h.status = 'live' ORDER BY rank, h.created_at DESC LIMIT ?2"
        };
        let mut statement = conn.prepare_cached(sql)?;
        let rows = statement.query_map(params![expression, limit as i64], to_entry)?;
        return collect_entries(rows);
    }

    // FTS5 should be compiled into bundled SQLite; keep a correct fallback for
    // builds without it instead of failing recall outright.
    let mut statement = conn.prepare_cached(
        "SELECT * FROM head WHERE kind IN ('memory', 'checkpoint') AND status = 'live' \
         ORDER BY created_at DESC",
    )?;
    let rows = statement.query_map([], to_entry)?;
    let mut scored: Vec<(usize, Entry)> = Vec::new();
    for row in rows {
        let entry = row?;
        let haystack = format!(
            "{} {} {} {}",
            entry.summary,
            entry.next,
            entry.external_id,
            entry
                .provenance
                .as_ref()
                .map(|provenance| provenance.source.as_str())
                .unwrap_or("")
        )
        .to_lowercase();
        let score = terms
            .iter()
            .filter(|term| haystack.contains(term.as_str()))
            .count();
        if score > 0 {
            scored.push((score, entry));
        }
    }
    scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    Ok(scored
        .into_iter()
        .take(limit)
        .map(|(_, entry)| entry)
        .collect())
}

fn recall_terms(query: &str) -> Vec<String> {
    static TERM: OnceLock<Regex> = OnceLock::new();
    let term = TERM.get_or_init(|| Regex::new(r"[\p{L}\p{N}]+").expect("valid recall regex"));
    let lowered = query.to_lowercase();
    let mut terms = Vec::new();
    let mut seen = BTreeSet::new();
    for found in term.find_iter(&lowered) {
        add_recall_term(&mut terms, &mut seen, found.as_str());
    }
    terms.truncate(32);
    terms
}

fn add_recall_term(terms: &mut Vec<String>, seen: &mut BTreeSet<String>, term: &str) {
    if utf16_len(term) < 2 || is_stopword(term) || !seen.insert(term.to_string()) {
        return;
    }
    terms.push(term.to_string());
}

fn is_stopword(term: &str) -> bool {
    matches!(
        term,
        "the"
            | "and"
            | "for"
            | "was"
            | "with"
            | "what"
            | "как"
            | "это"
            | "что"
            | "для"
            | "или"
            | "наш"
            | "про"
            | "мы"
            | "вы"
            | "по"
            | "на"
            | "из"
            | "от"
    )
}

/// Digest of a live entry.  This is the exact `JSON.stringify` array used by
/// the TypeScript implementation, including conditional provenance handling.
pub fn entry_digest(entry: &Entry) -> String {
    let mut array = JsonArray::new();
    array.push(&entry.request);
    array.push(&entry.key);
    array.push(&entry.version);
    array.push(&entry.kind);
    array.push(&entry.session);
    array.push(&entry.outcome);
    array.push(&entry.summary);
    array.push(&entry.next);
    let refs: Vec<[&str; 2]> = entry
        .refs
        .iter()
        .map(|reference| [reference.id.as_str(), reference.revision.as_str()])
        .collect();
    array.push(&refs);
    array.push(&entry.external_id);
    if let Some(provenance) = &entry.provenance {
        array.push(provenance);
    }
    sha256_hex(array.finish().as_bytes())
}

fn input_hash(input: &PutInput) -> String {
    let mut array = JsonArray::new();
    array.push(&input.kind);
    array.push(&input.key);
    array.push(&input.outcome);
    array.push(&input.summary);
    array.push(&input.next);
    let refs: Vec<[&str; 2]> = input
        .refs
        .iter()
        .map(|reference| [reference.id.as_str(), reference.revision.as_str()])
        .collect();
    array.push(&refs);
    array.push(&input.external_id);
    array.push(&input.expected);
    if let Some(provenance) = &input.provenance {
        array.push(provenance);
    }
    sha256_hex(array.finish().as_bytes())
}

fn revision_hash(
    request: &str,
    key: &str,
    version: u64,
    operation: &str,
    at: &str,
    previous: &str,
) -> String {
    let mut array = JsonArray::new();
    array.push(&request);
    array.push(&key);
    array.push(&version);
    array.push(&operation);
    array.push(&at);
    array.push(&previous);
    sha256_hex(array.finish().as_bytes())
}

struct JsonArray {
    buffer: Vec<u8>,
    first: bool,
}

impl JsonArray {
    fn new() -> Self {
        Self {
            buffer: vec![b'['],
            first: true,
        }
    }

    fn push<T: Serialize>(&mut self, value: &T) {
        if !self.first {
            self.buffer.push(b',');
        }
        self.first = false;
        serde_json::to_writer(&mut self.buffer, value).expect("serializing to a byte vector");
    }

    fn finish(mut self) -> String {
        self.buffer.push(b']');
        String::from_utf8(self.buffer).expect("JSON is valid UTF-8")
    }
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

fn encode_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(HEX_DIGITS[(byte >> 4) as usize] as char);
        output.push(HEX_DIGITS[(byte & 0x0f) as usize] as char);
    }
    output
}

fn sha256_hex(bytes: &[u8]) -> String {
    encode_hex(&Sha256::digest(bytes))
}

fn hash_file(path: &Path) -> crate::Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; COPY_BUFFER];
    let mut total = 0u64;
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        total += read as u64;
    }
    Ok((total, encode_hex(&hasher.finalize())))
}

fn copy_file_verified(
    source_path: &Path,
    target_path: &Path,
    expected_len: u64,
    expected_sha: &str,
) -> crate::Result<()> {
    let result = (|| -> crate::Result<()> {
        let mut source = File::open(source_path)?;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW);
        let mut target = options.open(target_path)?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; COPY_BUFFER];
        let mut total = 0u64;
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
            target.write_all(&buffer[..read])?;
            total += read as u64;
        }
        target.sync_all()?;
        if total != expected_len || encode_hex(&hasher.finalize()) != expected_sha {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "backup does not match its manifest hash",
            );
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(target_path);
    }
    result
}

fn init_schema(conn: &mut Connection, expected: &str, deadline: BusyDeadline) -> crate::Result<()> {
    let version = user_version(conn)?;
    if version == JOURNAL_SCHEMA_VERSION {
        return verify_project(conn, expected);
    }
    if version != 0 && version != 1 {
        return fail(
            JournalErrorCode::StorageUnavailable,
            format!("journal schema version {version} is not supported"),
        );
    }
    in_write_tx(conn, deadline, |tx| {
        let current = user_version(tx)?;
        if current == JOURNAL_SCHEMA_VERSION {
            return verify_project(tx, expected);
        }
        if current == 1 {
            verify_project(tx, expected)?;
            tx.execute_batch(
                "DROP TRIGGER IF EXISTS memory_insert;
                 DROP TABLE IF EXISTS memory_fts;
                 ALTER TABLE revisions ADD COLUMN provenance TEXT;
                 PRAGMA user_version = 2;",
            )?;
            return Ok(());
        }
        if current != 0 || table_count(tx)? != 0 {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "journal database is not recognized",
            );
        }
        create_schema(tx, expected)
    })
}

fn create_schema(conn: &Connection, expected: &str) -> crate::Result<()> {
    conn.execute_batch(
        "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE revisions (
           request TEXT NOT NULL, key TEXT NOT NULL, version INTEGER NOT NULL,
           status TEXT NOT NULL CHECK (status IN ('live','retracted')),
           kind TEXT NOT NULL, outcome TEXT NOT NULL, summary TEXT NOT NULL, next_action TEXT NOT NULL,
           refs TEXT NOT NULL, external_id TEXT NOT NULL, session TEXT NOT NULL,
           operation TEXT NOT NULL, input_hash TEXT NOT NULL, created_at TEXT NOT NULL,
           provenance TEXT,
           PRIMARY KEY (request, key, version)
         ) WITHOUT ROWID;
         CREATE TABLE operations (
           request TEXT NOT NULL, operation TEXT NOT NULL, input_hash TEXT NOT NULL,
           key TEXT NOT NULL, version INTEGER NOT NULL, result TEXT NOT NULL, created_at TEXT NOT NULL,
           PRIMARY KEY (request, operation)
         ) WITHOUT ROWID;
         CREATE TABLE events (
           seq INTEGER PRIMARY KEY, request TEXT NOT NULL, key TEXT NOT NULL,
           operation TEXT NOT NULL, input_hash TEXT NOT NULL, version INTEGER NOT NULL,
           event TEXT NOT NULL, session TEXT NOT NULL, created_at TEXT NOT NULL
         );
         CREATE INDEX events_request ON events(request, seq);
         CREATE TABLE revocations (
           seq INTEGER PRIMARY KEY, request TEXT NOT NULL, key TEXT NOT NULL, version INTEGER NOT NULL,
           operation TEXT NOT NULL, revoked_at TEXT NOT NULL, prev_hash TEXT NOT NULL, hash TEXT NOT NULL
         );
         CREATE VIEW head AS SELECT r.* FROM revisions r
           WHERE r.version = (SELECT MAX(m.version) FROM revisions m WHERE m.request = r.request AND m.key = r.key);",
    )?;
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)",
        params!["project", expected],
    )?;
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)",
        params!["revocation_seq", "0"],
    )?;
    conn.execute(
        "INSERT INTO meta(key, value) VALUES (?1, ?2)",
        params!["revocation_hash", ""],
    )?;
    conn.execute_batch("PRAGMA user_version = 2")?;
    Ok(())
}

fn verify_project(conn: &Connection, expected: &str) -> crate::Result<()> {
    if read_meta(conn, "project")?.as_deref() != Some(expected) {
        return fail(
            JournalErrorCode::BindingUnavailable,
            "journal project does not match binding",
        );
    }
    for name in [
        "revisions",
        "operations",
        "events",
        "revocations",
        "meta",
        "head",
    ] {
        let count: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type IN ('table','view') AND name = ?1",
            [name],
            |row| row.get(0),
        )?;
        if count == 0 {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "journal schema is incomplete",
            );
        }
    }
    Ok(())
}

fn table_count(conn: &Connection) -> crate::Result<i64> {
    Ok(conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
        [],
        |row| row.get(0),
    )?)
}

fn user_version(conn: &Connection) -> crate::Result<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn read_meta(conn: &Connection, key: &str) -> crate::Result<Option<String>> {
    let mut statement = conn.prepare_cached("SELECT value FROM meta WHERE key = ?1")?;
    statement
        .query_row([key], |row| row.get::<_, String>(0))
        .optional()
        .map_err(Into::into)
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> crate::Result<()> {
    conn.prepare_cached(
        "INSERT INTO meta(key, value) VALUES (?1, ?2) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )?
    .execute(params![key, value])?;
    Ok(())
}

fn stored_watermark(conn: &Connection) -> crate::Result<Watermark> {
    let seq = match read_meta(conn, "revocation_seq")? {
        Some(raw) => parse_meta_integer(&raw)?,
        None => 0,
    };
    let hash = read_meta(conn, "revocation_hash")?.unwrap_or_default();
    Ok(Watermark { seq, hash })
}

fn parse_meta_integer(raw: &str) -> crate::Result<u64> {
    if let Ok(value) = raw.parse::<u64>() {
        return Ok(value);
    }
    let value: f64 = raw.parse().map_err(|_| {
        jerr(
            JournalErrorCode::StorageUnavailable,
            "journal revocation state is inconsistent",
        )
    })?;
    if value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value <= MAX_SAFE_INTEGER as f64
    {
        return Ok(value as u64);
    }
    fail(
        JournalErrorCode::StorageUnavailable,
        "journal revocation state is inconsistent",
    )
}

fn index_memory(inner: &mut Inner, deadline: BusyDeadline) -> crate::Result<bool> {
    let fts_compiled: i64 = inner
        .conn
        .query_row(
            "SELECT sqlite_compileoption_used('ENABLE_FTS5')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if fts_compiled == 0 {
        return Ok(false);
    }
    if table_exists(&inner.conn, "memory_fts")? {
        return Ok(true);
    }
    let Inner { conn, .. } = inner;
    in_write_tx(conn, deadline, |tx| {
        if table_exists(tx, "memory_fts")? {
            return Ok(true);
        }
        tx.execute_batch(
            "CREATE VIRTUAL TABLE memory_fts USING fts5(summary, next_action, external_id, evidence, \
             request UNINDEXED, key UNINDEXED);
             INSERT INTO memory_fts
             SELECT summary,next_action,external_id,json_extract(provenance,'$.source'),request,key
             FROM head WHERE kind IN ('memory','checkpoint') AND status='live';
             CREATE TRIGGER memory_insert AFTER INSERT ON revisions
             WHEN NEW.kind IN ('memory','checkpoint') BEGIN
               DELETE FROM memory_fts WHERE NEW.version>1 AND request=NEW.request AND key=NEW.key;
               INSERT INTO memory_fts
               SELECT NEW.summary,NEW.next_action,NEW.external_id,
                      json_extract(NEW.provenance,'$.source'),NEW.request,NEW.key
               WHERE NEW.status='live';
             END;",
        )?;
        Ok(true)
    })
}

fn table_exists(conn: &Connection, name: &str) -> crate::Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE name = ?1",
        [name],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn reconcile_tx(
    conn: &Connection,
    log: &RevocationLog,
    expected_project: &str,
    event: &str,
) -> crate::Result<u64> {
    let stored = stored_watermark(conn)?;
    let stored_seq = stored.seq;
    let stored_hash = stored.hash;
    let row_count: u64 = conn
        .query_row("SELECT count(*) FROM revocations", [], |row| {
            row.get::<_, i64>(0)
        })
        .map(|value| value as u64)?;
    let anchor: Option<String> = if stored_seq > 0 {
        let mut statement = conn.prepare_cached("SELECT hash FROM revocations WHERE seq = ?1")?;
        statement
            .query_row([stored_seq as i64], |row| row.get(0))
            .optional()?
    } else {
        None
    };
    if row_count != stored_seq
        || (stored_seq > 0 && anchor.as_deref() != Some(stored_hash.as_str()))
    {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "journal revocation state is inconsistent",
        );
    }
    if log.seq < stored_seq {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is behind the journal",
        );
    }
    if stored_seq > 0 {
        let anchor = log.entries.get(stored_seq as usize - 1);
        if anchor.map(|entry| entry.hash.as_str()) != Some(stored_hash.as_str()) {
            return fail(
                JournalErrorCode::RevocationLogUnavailable,
                "revocation log does not cover the journal",
            );
        }
    } else if !stored_hash.is_empty() {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log does not cover the journal",
        );
    }
    if log.seq == stored_seq {
        if log.hash != stored_hash {
            return fail(
                JournalErrorCode::RevocationLogUnavailable,
                "revocation log does not cover the journal",
            );
        }
        return Ok(0);
    }
    let tail = &log.entries[stored_seq as usize..];
    for entry in tail {
        apply_tombstone(conn, entry, expected_project, event)?;
    }
    set_meta(conn, "revocation_seq", &log.seq.to_string())?;
    set_meta(conn, "revocation_hash", &log.hash)?;
    Ok(tail.len() as u64)
}

fn apply_tombstone(
    conn: &Connection,
    entry: &RevocationEntry,
    expected_project: &str,
    event: &str,
) -> crate::Result<()> {
    if entry.project != expected_project {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is invalid",
        );
    }
    conn.prepare_cached(
        "INSERT INTO revocations(seq, request, key, version, operation, revoked_at, prev_hash, hash) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?
    .execute(params![
        entry.seq as i64,
        entry.request,
        entry.key,
        entry.version as i64,
        entry.operation,
        entry.at,
        entry.prev_hash,
        entry.hash,
    ])?;
    let head = latest_head(conn, &entry.request, &entry.key)?;
    if head.as_ref().map(|head| head.status.as_str()) == Some("retracted") {
        return Ok(());
    }
    let version = head
        .as_ref()
        .map(|head| head.version + 1)
        .unwrap_or_else(|| entry.version.max(1));
    conn.prepare_cached(
        "INSERT INTO revisions(request, key, version, status, kind, outcome, summary, next_action, \
         refs, external_id, session, operation, input_hash, created_at) \
         VALUES (?1, ?2, ?3, 'retracted', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, '', ?12)",
    )?
    .execute(params![
        entry.request,
        entry.key,
        version as i64,
        head.as_ref().map(|head| head.kind.as_str()).unwrap_or("checkpoint"),
        head.as_ref().map(|head| head.outcome.as_str()).unwrap_or("unknown"),
        head.as_ref().map(|head| head.summary.as_str()).unwrap_or(""),
        head.as_ref().map(|head| head.next_action.as_str()).unwrap_or(""),
        head.as_ref().map(|head| head.refs.as_str()).unwrap_or("[]"),
        head.as_ref().map(|head| head.external_id.as_str()).unwrap_or(""),
        head.as_ref().map(|head| head.session.as_str()).unwrap_or(""),
        entry.operation,
        entry.at,
    ])?;
    conn.prepare_cached(
        "INSERT INTO events(request, key, operation, input_hash, version, event, session, created_at) \
         VALUES (?1, ?2, ?3, '', ?4, ?5, '', ?6)",
    )?
    .execute(params![
        entry.request,
        entry.key,
        entry.operation,
        version as i64,
        event,
        entry.at,
    ])?;
    Ok(())
}

fn all_revocations(conn: &Connection) -> crate::Result<Vec<RevocationEntry>> {
    let project = read_meta(conn, "project")?.unwrap_or_default();
    let mut statement = conn.prepare_cached("SELECT * FROM revocations ORDER BY seq")?;
    let rows = statement.query_map([], |row| {
        Ok(RevocationEntry {
            seq: row_u64(row, "seq")?,
            project: project.clone(),
            request: row.get("request")?,
            key: row.get("key")?,
            version: row_u64(row, "version")?,
            operation: row.get("operation")?,
            at: row.get("revoked_at")?,
            prev_hash: row.get("prev_hash")?,
            hash: row.get("hash")?,
        })
    })?;
    let mut entries = Vec::new();
    for row in rows {
        entries.push(row?);
    }
    Ok(entries)
}

pub fn parse_revocation_log(raw: &str, expected_project: &str) -> crate::Result<RevocationLog> {
    let mut entries = Vec::new();
    let mut previous = String::new();
    for line in raw.split('\n') {
        if line.is_empty() {
            continue;
        }
        let invalid = || {
            jerr(
                JournalErrorCode::RevocationLogUnavailable,
                "revocation log is invalid",
            )
        };
        let parsed: Value = serde_json::from_str(line).map_err(|_| invalid())?;
        let object = parsed.as_object().ok_or_else(invalid)?;
        let project = object
            .get("project")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let seq = object
            .get("seq")
            .ok_or_else(invalid)
            .and_then(|value| json_integer(value, "seq").map_err(|_| invalid()))?;
        let request = object
            .get("request")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let key = object
            .get("key")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let version = object
            .get("version")
            .ok_or_else(invalid)
            .and_then(|value| json_integer(value, "version").map_err(|_| invalid()))?;
        let operation = object
            .get("operation")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let at = object
            .get("at")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(invalid)?;
        let prev_hash = object
            .get("prevHash")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        let hash = object
            .get("hash")
            .and_then(Value::as_str)
            .ok_or_else(invalid)?;
        if project != expected_project
            || seq != entries.len() as u64 + 1
            || version < 1
            || prev_hash != previous
            || !is_hex_sha256(hash)
        {
            return Err(invalid());
        }
        let expected_hash = revision_hash(request, key, version, operation, at, &previous);
        if expected_hash != hash {
            return Err(invalid());
        }
        entries.push(RevocationEntry {
            seq,
            project: expected_project.to_string(),
            request: request.to_string(),
            key: key.to_string(),
            version,
            operation: operation.to_string(),
            at: at.to_string(),
            prev_hash: previous.clone(),
            hash: hash.to_string(),
        });
        previous = hash.to_string();
    }
    Ok(RevocationLog {
        seq: entries.len() as u64,
        entries,
        hash: previous,
    })
}

pub fn read_revocation_log(path: &Path, expected_project: &str) -> crate::Result<RevocationLog> {
    let bytes = fs::read(path).map_err(|_| {
        jerr(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is unavailable",
        )
    })?;
    let raw = String::from_utf8_lossy(&bytes);
    parse_revocation_log(&raw, expected_project)
}

fn read_log_cached(
    cache: &mut Option<LogCache>,
    path: &Path,
    expected_project: &str,
    required: bool,
) -> crate::Result<Arc<RevocationLog>> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if required {
                return fail(
                    JournalErrorCode::RevocationLogUnavailable,
                    "revocation log is unavailable",
                );
            }
            return Ok(Arc::new(RevocationLog {
                entries: Vec::new(),
                seq: 0,
                hash: String::new(),
            }));
        }
        Err(_) => {
            return fail(
                JournalErrorCode::RevocationLogUnavailable,
                "revocation log is unavailable",
            )
        }
    };
    let signature = FileSignature::from_metadata(&metadata);
    if let Some(cached) = cache {
        if cached.signature == signature {
            return Ok(Arc::clone(&cached.log));
        }
    }
    let bytes = fs::read(path).map_err(|_| {
        jerr(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is unavailable",
        )
    })?;
    let raw = String::from_utf8_lossy(&bytes);
    let log = Arc::new(parse_revocation_log(&raw, expected_project)?);
    *cache = Some(LogCache {
        signature,
        log: Arc::clone(&log),
    });
    Ok(log)
}

fn append_revocation_log(
    path: &Path,
    expected_project: &str,
    log: &RevocationLog,
    request: &str,
    key: &str,
    version: u64,
    operation: &str,
) -> crate::Result<RevocationEntry> {
    if log
        .entries
        .iter()
        .any(|entry| entry.project != expected_project)
    {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is invalid",
        );
    }
    let at = now_iso();
    let prev_hash = log.hash.clone();
    let hash = revision_hash(request, key, version, operation, &at, &prev_hash);
    let entry = RevocationEntry {
        seq: log.seq + 1,
        project: expected_project.to_string(),
        request: request.to_string(),
        key: key.to_string(),
        version,
        operation: operation.to_string(),
        at,
        prev_hash,
        hash,
    };
    let mut line = serde_json::to_string(&entry)?;
    line.push('\n');
    let existed = path.exists();
    let write = (|| -> crate::Result<()> {
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        options
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW);
        let mut file = options.open(path)?;
        file.write_all(line.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    if write.is_err() {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is unavailable",
        );
    }
    if !existed {
        fsync_directory(path.parent().unwrap_or_else(|| Path::new(".")));
    }
    Ok(entry)
}

fn table_counts(conn: &Connection) -> crate::Result<Counts> {
    Ok(Counts {
        revisions: count_table(conn, "revisions")?,
        operations: count_table(conn, "operations")?,
        events: count_table(conn, "events")?,
        revocations: count_table(conn, "revocations")?,
    })
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Counts {
    pub revisions: u64,
    pub operations: u64,
    pub events: u64,
    pub revocations: u64,
}

fn count_table(conn: &Connection, table: &str) -> crate::Result<u64> {
    let sql = format!("SELECT count(*) FROM {table}");
    let value: i64 = conn.query_row(&sql, [], |row| row.get(0))?;
    Ok(value as u64)
}

fn assert_integrity(conn: &Connection) -> crate::Result<()> {
    let mut statement = conn.prepare("PRAGMA integrity_check")?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let mut values = Vec::new();
    for row in rows {
        values.push(row?);
    }
    if values.len() != 1 || values[0] != "ok" {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "database integrity check failed",
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Backup / restore / export helpers

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct BackupReport {
    pub ok: bool,
    pub action: String,
    pub backup: String,
    pub manifest: String,
    pub evidence: String,
    pub project: String,
    pub watermark: Watermark,
    pub revocations: Option<String>,
    #[serde(rename = "revocationHead")]
    pub revocation_head: String,
    pub live: usize,
    pub revisions: u64,
    #[serde(rename = "evidenceFiles")]
    pub evidence_files: usize,
    pub sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RestoreReport {
    pub ok: bool,
    pub action: String,
    pub restored: String,
    pub project: String,
    pub watermark: Watermark,
    #[serde(rename = "appliedRevocations")]
    pub applied_revocations: u64,
    pub live: usize,
    pub revisions: u64,
    #[serde(rename = "evidenceFiles")]
    pub evidence_files: usize,
    #[serde(rename = "evidenceRefs")]
    pub evidence_refs: usize,
}

pub struct RestoreOptions<'a> {
    pub from: &'a Path,
    pub out: &'a Path,
    pub revocations: &'a Path,
    pub head: &'a str,
    pub manifest: Option<&'a Path>,
    pub evidence: Option<&'a Path>,
}

#[derive(Clone, Debug, Serialize)]
struct Manifest {
    format: u32,
    project: String,
    schema: i64,
    #[serde(rename = "createdAt")]
    created_at: String,
    file: ManifestFile,
    watermark: Watermark,
    counts: ManifestCounts,
    live: Vec<ManifestLive>,
    evidence: Vec<EvidenceItem>,
}

#[derive(Clone, Debug, Serialize)]
struct ManifestFile {
    name: String,
    bytes: u64,
    sha256: String,
}

#[derive(Clone, Debug, Serialize)]
struct ManifestCounts {
    revisions: u64,
    live: u64,
    operations: u64,
    events: u64,
    revocations: u64,
}

#[derive(Clone, Debug, Serialize)]
struct ManifestLive {
    request: String,
    key: String,
    version: u64,
    digest: String,
    refs: Vec<Ref>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct EvidenceItem {
    id: String,
    revisions: Vec<String>,
    path: String,
    bytes: u64,
    sha256: String,
}

struct Snapshot {
    project: String,
    schema: i64,
    live: Vec<Entry>,
    watermark: Watermark,
    counts: Counts,
}

pub fn backup(
    state_dir: &Path,
    project: &str,
    kb_root: &Path,
    out: &Path,
    revocations: Option<&Path>,
) -> crate::Result<BackupReport> {
    let project = validate_project(project)?;
    let result = backup_inner(state_dir, &project, kb_root, out, revocations);
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if error.downcast_ref::<JournalError>().is_some() {
                Err(error)
            } else {
                Err(jerr(JournalErrorCode::StorageUnavailable, "backup failed"))
            }
        }
    }
}

fn backup_inner(
    state_dir: &Path,
    project: &str,
    kb_root: &Path,
    out: &Path,
    revocations: Option<&Path>,
) -> crate::Result<BackupReport> {
    private_destination(out)?;
    let db_file = journal_path(state_dir, project)?;
    if !db_file.exists() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "journal file is unavailable",
        );
    }
    let manifest_file = with_suffix(out, ".manifest.json");
    let evidence_dir = with_suffix(out, ".evidence");
    assert_absent(out, "backup")?;
    assert_absent(&manifest_file, "manifest")?;
    assert_absent(&evidence_dir, "evidence directory")?;

    let stamp = format!("{}-{}", std::process::id(), unix_millis());
    let tmp_db = with_suffix(out, &format!(".tmp-{stamp}"));
    let tmp_manifest = with_suffix(&manifest_file, &format!(".tmp-{stamp}"));
    let log_path = match revocations {
        Some(path) => path.to_path_buf(),
        None => revocation_log_path(state_dir, project)?,
    };

    let mut snapshot: Option<Connection> = None;
    let mut tmp_db_created = false;
    let mut tmp_manifest_created = false;
    let mut manifest_linked = false;
    let mut db_linked = false;
    let mut evidence_created = false;
    let outcome = (|| -> crate::Result<BackupReport> {
        {
            let live_db = open_readonly(&db_file)?;
            let integrity = assert_integrity(&live_db);
            if let Err(error) = integrity {
                drop(live_db);
                return Err(error);
            }
            let path = tmp_db
                .to_str()
                .ok_or_else(|| jerr(JournalErrorCode::StorageUnavailable, "backup failed"))?;
            live_db.execute("VACUUM INTO ?1", [path])?;
        }
        tmp_db_created = true;
        set_file_mode(&tmp_db, PRIVATE_FILE_MODE)?;

        snapshot = Some(open_readonly(&tmp_db)?);
        let snapshot_db = snapshot.as_ref().expect("snapshot just opened");
        assert_integrity(snapshot_db)?;
        let info = inspect_snapshot(snapshot_db, project)?;
        let evidence = collect_evidence(kb_root, &info.live, &evidence_dir)?;
        evidence_created = true;

        let log_present = log_path.exists();
        if !log_present && info.watermark.seq != 0 {
            return fail(
                JournalErrorCode::RevocationLogUnavailable,
                "revocation log is unavailable",
            );
        }
        let log_bytes = if log_present {
            fs::read(&log_path).map_err(|_| {
                jerr(
                    JournalErrorCode::RevocationLogUnavailable,
                    "revocation log is unavailable",
                )
            })?
        } else {
            Vec::new()
        };
        let log = parse_revocation_log(&String::from_utf8_lossy(&log_bytes), project)?;
        assert_log_covers(&log, &info.watermark)?;
        drop(snapshot.take());

        let (file_bytes, digest) = hash_file(&tmp_db)?;
        let manifest = Manifest {
            format: 1,
            project: info.project.clone(),
            schema: info.schema,
            created_at: now_iso(),
            file: ManifestFile {
                name: out
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                bytes: file_bytes,
                sha256: digest.clone(),
            },
            watermark: info.watermark.clone(),
            counts: ManifestCounts {
                revisions: info.counts.revisions,
                live: info.live.len() as u64,
                operations: info.counts.operations,
                events: info.counts.events,
                revocations: info.counts.revocations,
            },
            live: manifest_live(&info.live),
            evidence: evidence.clone(),
        };
        let mut serialized = serde_json::to_string_pretty(&manifest)?;
        serialized.push('\n');
        write_private_file(&tmp_manifest, serialized.as_bytes())?;
        tmp_manifest_created = true;
        fs::hard_link(&tmp_manifest, &manifest_file)?;
        manifest_linked = true;
        fs::hard_link(&tmp_db, out)?;
        db_linked = true;
        fsync_parent(out);
        fs::remove_file(&tmp_manifest)?;
        tmp_manifest_created = false;
        fs::remove_file(&tmp_db)?;
        tmp_db_created = false;

        Ok(BackupReport {
            ok: true,
            action: "backup".to_string(),
            backup: out.to_string_lossy().into_owned(),
            manifest: manifest_file.to_string_lossy().into_owned(),
            evidence: evidence_dir.to_string_lossy().into_owned(),
            project: info.project,
            watermark: info.watermark,
            revocations: if log_present {
                Some(log_path.to_string_lossy().into_owned())
            } else {
                None
            },
            revocation_head: sha256_hex(&log_bytes),
            live: info.live.len(),
            revisions: info.counts.revisions,
            evidence_files: evidence.len(),
            sha256: digest,
        })
    })();

    if outcome.is_err() {
        drop(snapshot.take());
        if db_linked {
            let _ = fs::remove_file(out);
        }
        if manifest_linked {
            let _ = fs::remove_file(&manifest_file);
        }
        if tmp_db_created {
            let _ = fs::remove_file(&tmp_db);
        }
        if tmp_manifest_created {
            let _ = fs::remove_file(&tmp_manifest);
        }
        if evidence_created {
            let _ = fs::remove_dir_all(&evidence_dir);
        }
    }
    outcome
}

fn inspect_snapshot(conn: &Connection, expected_project: &str) -> crate::Result<Snapshot> {
    let schema = user_version(conn)?;
    if schema != 1 && schema != JOURNAL_SCHEMA_VERSION {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "backup schema version is not supported",
        );
    }
    let project = read_meta(conn, "project")?.ok_or_else(|| {
        jerr(
            JournalErrorCode::StorageUnavailable,
            "backup project is missing",
        )
    })?;
    if project != expected_project {
        return fail(
            JournalErrorCode::BindingUnavailable,
            "backup project does not match binding",
        );
    }
    let watermark = stored_watermark(conn)?;
    if watermark.seq == 0 {
        if !watermark.hash.is_empty() {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "backup revocation watermark is invalid",
            );
        }
    } else if !is_hex_sha256(&watermark.hash) {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "backup revocation watermark is invalid",
        );
    }
    let live = live_entries(conn, None)?;
    Ok(Snapshot {
        project,
        schema,
        live,
        watermark,
        counts: table_counts(conn)?,
    })
}

fn manifest_live(live: &[Entry]) -> Vec<ManifestLive> {
    live.iter()
        .map(|entry| ManifestLive {
            request: entry.request.clone(),
            key: entry.key.clone(),
            version: entry.version,
            digest: entry_digest(entry),
            refs: entry.refs.clone(),
        })
        .collect()
}

fn assert_log_covers(log: &RevocationLog, watermark: &Watermark) -> crate::Result<()> {
    if watermark.seq == 0 {
        if !watermark.hash.is_empty() {
            return fail(
                JournalErrorCode::RevocationLogUnavailable,
                "revocation watermark is invalid",
            );
        }
        return Ok(());
    }
    let anchor = log.entries.get(watermark.seq as usize - 1);
    if anchor.map(|entry| entry.hash.as_str()) != Some(watermark.hash.as_str()) {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log does not cover the backup watermark",
        );
    }
    Ok(())
}

fn evidence_file_name(index: usize) -> crate::Result<String> {
    if index >= MAX_EVIDENCE_FILES {
        return fail(
            JournalErrorCode::ValidationError,
            "too many evidence files for the manifest format",
        );
    }
    Ok(format!("{index:04}.md"))
}

fn collect_evidence(
    kb_root: &Path,
    live: &[Entry],
    evidence_dir: &Path,
) -> crate::Result<Vec<EvidenceItem>> {
    let mut wanted: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in live {
        for reference in &entry.refs {
            wanted
                .entry(reference.id.clone())
                .or_default()
                .insert(reference.revision.clone());
        }
    }
    #[allow(unused_mut)]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(EVIDENCE_DIR_MODE);
    builder.create(evidence_dir).map_err(|_| {
        jerr(
            JournalErrorCode::StorageUnavailable,
            "evidence directory is unavailable",
        )
    })?;
    let result = (|| -> crate::Result<Vec<EvidenceItem>> {
        if wanted.is_empty() {
            return Ok(Vec::new());
        }

        let root = fs::canonicalize(kb_root)
            .ok()
            .filter(|root| {
                fs::symlink_metadata(root)
                    .map(|metadata| metadata.is_dir())
                    .unwrap_or(false)
            })
            .ok_or_else(|| {
                jerr(
                    JournalErrorCode::StorageUnavailable,
                    "source evidence root is unavailable",
                )
            })?;
        let mut items = Vec::new();
        let mut ids: Vec<&String> = wanted.keys().collect();
        ids.sort_by(|left, right| js_utf16_cmp(left, right));
        for (index, id) in ids.into_iter().enumerate() {
            let revisions: Vec<String> = sorted_utf16(
                wanted
                    .get(id)
                    .map(|revisions| revisions.iter().cloned())
                    .unwrap_or_default(),
            );
            if !safe_markdown_ref(id) {
                return fail(JournalErrorCode::ValidationError, "source path is invalid");
            }
            let real = match fs::canonicalize(root.join(id)) {
                Ok(real) if real != root && real.starts_with(&root) => real,
                _ => {
                    return fail(
                        JournalErrorCode::StorageUnavailable,
                        "source evidence is unavailable",
                    )
                }
            };
            let bytes = fs::read(&real).map_err(|_| {
                jerr(
                    JournalErrorCode::StorageUnavailable,
                    "source evidence is unavailable",
                )
            })?;
            let digest = sha256_hex(&bytes);
            if revisions
                .iter()
                .any(|revision| !is_hex_sha256(revision) || revision != &digest)
            {
                return fail(
                    JournalErrorCode::ValidationError,
                    "source revision is not the content hash",
                );
            }
            let name = evidence_file_name(index)?;
            write_private_file(&evidence_dir.join(&name), &bytes)?;
            items.push(EvidenceItem {
                id: id.clone(),
                revisions,
                path: name,
                bytes: bytes.len() as u64,
                sha256: digest,
            });
        }
        Ok(items)
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(evidence_dir);
    }
    result
}

fn sorted_utf16(values: impl Iterator<Item = String>) -> Vec<String> {
    let mut values: Vec<String> = values.collect();
    values.sort_by(|left, right| js_utf16_cmp(left, right));
    values
}

fn js_utf16_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16()
        .collect::<Vec<_>>()
        .cmp(&right.encode_utf16().collect::<Vec<_>>())
}

fn safe_markdown_ref(id: &str) -> bool {
    id.ends_with(".md")
        && id
            .split('/')
            .all(|part| !part.is_empty() && part != ".." && !part.starts_with('.'))
}

fn private_destination(path: &Path) -> crate::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).map_err(|_| {
        jerr(
            JournalErrorCode::StorageUnavailable,
            "backup and restore require a private output directory",
        )
    })?;
    let metadata = fs::symlink_metadata(&parent).map_err(|_| {
        jerr(
            JournalErrorCode::StorageUnavailable,
            "backup and restore require a private output directory",
        )
    })?;
    if !metadata.is_dir() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "backup and restore require a private output directory",
        );
    }
    #[cfg(unix)]
    if metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "backup and restore require a private output directory",
        );
    }
    Ok(())
}

fn assert_absent(path: &Path, label: &str) -> crate::Result<()> {
    if fs::symlink_metadata(path).is_ok() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            format!("{label} already exists"),
        );
    }
    Ok(())
}

fn write_private_file(path: &Path, data: &[u8]) -> crate::Result<()> {
    let result = (|| -> crate::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options
            .mode(PRIVATE_FILE_MODE)
            .custom_flags(libc::O_NOFOLLOW);
        let mut file = options.open(path)?;
        file.write_all(data)?;
        file.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn fsync_parent(path: &Path) {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fsync_directory(parent);
}

fn fsync_directory(path: &Path) {
    if let Ok(file) = File::open(path) {
        let _ = file.sync_all();
    }
}

fn open_readonly(path: &Path) -> crate::Result<Connection> {
    if !path.exists() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "journal file is unavailable",
        );
    }
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
    Ok(conn)
}

pub fn restore(project: &str, options: &RestoreOptions<'_>) -> crate::Result<RestoreReport> {
    let project = validate_project(project)?;
    let result = restore_inner(&project, options);
    match result {
        Ok(report) => Ok(report),
        Err(error) => {
            if error.downcast_ref::<JournalError>().is_some() {
                Err(error)
            } else {
                Err(jerr(JournalErrorCode::StorageUnavailable, "restore failed"))
            }
        }
    }
}

fn restore_inner(project: &str, options: &RestoreOptions<'_>) -> crate::Result<RestoreReport> {
    private_destination(options.out)?;
    if !is_hex_sha256(options.head) {
        return fail(
            JournalErrorCode::ValidationError,
            "--head must be the SHA-256 of the authoritative log bytes",
        );
    }
    let manifest_file = match options.manifest {
        Some(path) => path.to_path_buf(),
        None => with_suffix(options.from, ".manifest.json"),
    };
    let evidence_dir = match options.evidence {
        Some(path) => path.to_path_buf(),
        None => with_suffix(options.from, ".evidence"),
    };
    if !options.from.exists() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "backup is unavailable",
        );
    }
    if !manifest_file.exists() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "manifest is unavailable",
        );
    }
    if !options.revocations.exists() {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is unavailable",
        );
    }
    assert_absent(options.out, "restore target")?;
    assert_absent(&with_suffix(options.out, "-wal"), "restore target wal")?;
    assert_absent(&with_suffix(options.out, "-shm"), "restore target shm")?;

    let manifest_raw = fs::read_to_string(&manifest_file)?;
    let manifest = parse_manifest(&manifest_raw)?;
    if manifest.project != project {
        return fail(
            JournalErrorCode::BindingUnavailable,
            "backup project does not match binding",
        );
    }
    {
        let source = open_readonly(options.from)?;
        assert_integrity(&source)?;
        let snapshot = inspect_snapshot(&source, project)?;
        assert_manifest_matches_snapshot(&manifest, &snapshot)?;
    }
    if !manifest.evidence.is_empty() && !evidence_dir.exists() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "backed-up evidence is unavailable",
        );
    }
    verify_evidence(&manifest, &evidence_dir)?;
    let log_bytes = fs::read(options.revocations).map_err(|_| {
        jerr(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log is unavailable",
        )
    })?;
    if sha256_hex(&log_bytes) != options.head {
        return fail(
            JournalErrorCode::RevocationLogUnavailable,
            "revocation log does not match the confirmed head",
        );
    }
    let log = parse_revocation_log(&String::from_utf8_lossy(&log_bytes), project)?;
    assert_log_covers(&log, &manifest.watermark)?;

    let stamp = format!("{}-{}", std::process::id(), unix_millis());
    let tmp = with_suffix(options.out, &format!(".tmp-{stamp}"));
    let mut restored: Option<Connection> = None;
    let mut linked = false;
    let mut tmp_created = false;
    let outcome = (|| -> crate::Result<RestoreReport> {
        copy_file_verified(
            options.from,
            &tmp,
            manifest.file.bytes,
            &manifest.file.sha256,
        )?;
        tmp_created = true;
        let conn = Connection::open(&tmp)?;
        conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS))?;
        conn.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))?;
        restored = Some(conn);
        let conn = restored.as_mut().expect("restore connection just opened");
        if user_version(conn)? != manifest.schema {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "restored schema does not match backup",
            );
        }
        let applied = reconcile(conn, &log, project)?;
        assert_integrity(conn)?;
        assert_revocations_match(conn, &log)?;
        assert_restored_live(conn, &manifest, &log)?;
        let restored_live = live_entries(conn, None)?;
        let live = restored_live.len();
        let evidence_refs = restored_live
            .iter()
            .map(|entry| entry.refs.len())
            .sum::<usize>();
        let revisions = count_table(conn, "revisions")?;
        drop(restored.take());

        {
            let file = OpenOptions::new().read(true).write(true).open(&tmp)?;
            file.sync_all()?;
        }
        fs::hard_link(&tmp, options.out)?;
        linked = true;
        fsync_parent(options.out);
        fs::remove_file(&tmp)?;
        tmp_created = false;
        let watermark = if log.seq == 0 {
            Watermark {
                seq: 0,
                hash: String::new(),
            }
        } else {
            Watermark {
                seq: log.seq,
                hash: log.hash.clone(),
            }
        };
        Ok(RestoreReport {
            ok: true,
            action: "restore".to_string(),
            restored: options.out.to_string_lossy().into_owned(),
            project: manifest.project.clone(),
            watermark,
            applied_revocations: applied,
            live,
            revisions,
            evidence_files: manifest.evidence.len(),
            evidence_refs,
        })
    })();

    if outcome.is_err() {
        drop(restored.take());
        if linked {
            let _ = fs::remove_file(options.out);
        }
        if tmp_created {
            let _ = fs::remove_file(&tmp);
        }
    }
    outcome
}

fn reconcile(conn: &mut Connection, log: &RevocationLog, project: &str) -> crate::Result<u64> {
    in_write_tx(conn, busy_deadline(), |tx| {
        reconcile_tx(tx, log, project, "restore")
    })
}

fn assert_manifest_matches_snapshot(manifest: &Manifest, snapshot: &Snapshot) -> crate::Result<()> {
    if manifest.schema != snapshot.schema {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "manifest schema does not match backup",
        );
    }
    if manifest.project != snapshot.project {
        return fail(
            JournalErrorCode::BindingUnavailable,
            "manifest project does not match backup",
        );
    }
    if manifest.watermark != snapshot.watermark {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "manifest watermark does not match backup",
        );
    }
    if manifest.counts.revisions != snapshot.counts.revisions
        || manifest.counts.live != snapshot.live.len() as u64
        || manifest.counts.operations != snapshot.counts.operations
        || manifest.counts.events != snapshot.counts.events
        || manifest.counts.revocations != snapshot.counts.revocations
    {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "manifest counts do not match backup",
        );
    }
    let mut expected = HashMap::new();
    for item in &manifest.live {
        expected.insert((item.request.clone(), item.key.clone()), item);
    }
    if expected.len() != snapshot.live.len() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "manifest entries do not match backup",
        );
    }
    for entry in &snapshot.live {
        let Some(item) = expected.get(&(entry.request.clone(), entry.key.clone())) else {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "manifest entries do not match backup",
            );
        };
        if entry.version != item.version || entry_digest(entry) != item.digest {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "manifest entries do not match backup",
            );
        }
    }
    Ok(())
}

fn verify_evidence(manifest: &Manifest, evidence_dir: &Path) -> crate::Result<()> {
    let mut by_id: HashMap<String, &EvidenceItem> = HashMap::new();
    if !manifest.evidence.is_empty() {
        let metadata = fs::symlink_metadata(evidence_dir).map_err(|_| {
            jerr(
                JournalErrorCode::StorageUnavailable,
                "backed-up evidence is unavailable",
            )
        })?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "backed-up evidence directory is not a regular directory",
            );
        }
    }
    for item in &manifest.evidence {
        if by_id.contains_key(&item.id) {
            return fail(
                JournalErrorCode::ValidationError,
                "manifest evidence is duplicated",
            );
        }
        if item.revisions.is_empty()
            || item
                .revisions
                .iter()
                .any(|revision| !is_hex_sha256(revision) || revision != &item.sha256)
        {
            return fail(
                JournalErrorCode::ValidationError,
                "manifest evidence revision is invalid",
            );
        }
        let path = evidence_dir.join(&item.path);
        let metadata = fs::symlink_metadata(&path).map_err(|_| {
            jerr(
                JournalErrorCode::StorageUnavailable,
                "backed-up evidence is unavailable",
            )
        })?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "backed-up evidence is not a regular file",
            );
        }
        let bytes = fs::read(&path).map_err(|_| {
            jerr(
                JournalErrorCode::StorageUnavailable,
                "backed-up evidence is unavailable",
            )
        })?;
        if bytes.len() as u64 != item.bytes || sha256_hex(&bytes) != item.sha256 {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "backed-up evidence does not match its hash",
            );
        }
        by_id.insert(item.id.clone(), item);
    }
    for entry in &manifest.live {
        for reference in &entry.refs {
            let covered = by_id
                .get(&reference.id)
                .map(|item| {
                    item.revisions
                        .iter()
                        .any(|revision| revision == &reference.revision)
                })
                .unwrap_or(false);
            if !covered {
                return fail(
                    JournalErrorCode::StorageUnavailable,
                    "backed-up evidence is missing",
                );
            }
        }
    }
    Ok(())
}

fn assert_revocations_match(conn: &Connection, log: &RevocationLog) -> crate::Result<()> {
    let rows = all_revocations(conn)?;
    if rows.len() as u64 != log.seq {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "restored revocations do not match the log",
        );
    }
    for (index, row) in rows.iter().enumerate() {
        let Some(entry) = log.entries.get(index) else {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "restored revocations do not match the log",
            );
        };
        if row.seq != entry.seq
            || row.hash != entry.hash
            || row.prev_hash != entry.prev_hash
            || row.request != entry.request
            || row.key != entry.key
            || row.version != entry.version
        {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "restored revocations do not match the log",
            );
        }
    }
    Ok(())
}

fn assert_restored_live(
    conn: &Connection,
    manifest: &Manifest,
    log: &RevocationLog,
) -> crate::Result<()> {
    let mut revoked_after: BTreeSet<(String, String)> = BTreeSet::new();
    for entry in &log.entries {
        if entry.seq > manifest.watermark.seq {
            revoked_after.insert((entry.request.clone(), entry.key.clone()));
        }
    }
    let expected: HashMap<(String, String), &ManifestLive> = manifest
        .live
        .iter()
        .filter(|item| !revoked_after.contains(&(item.request.clone(), item.key.clone())))
        .map(|item| ((item.request.clone(), item.key.clone()), item))
        .collect();
    let actual = live_entries(conn, None)?;
    if expected.len() != actual.len() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "restored entries do not match the manifest",
        );
    }
    let revoked_anywhere: BTreeSet<(String, String)> = log
        .entries
        .iter()
        .map(|entry| (entry.request.clone(), entry.key.clone()))
        .collect();
    for entry in &actual {
        let key = (entry.request.clone(), entry.key.clone());
        let Some(item) = expected.get(&key) else {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "restored entries do not match the manifest",
            );
        };
        if revoked_anywhere.contains(&key)
            || entry.version != item.version
            || entry_digest(entry) != item.digest
        {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "restored entries do not match the manifest",
            );
        }
    }
    Ok(())
}

fn parse_manifest(raw: &str) -> crate::Result<Manifest> {
    let invalid = || jerr(JournalErrorCode::ValidationError, "manifest is invalid");
    let value: Value = serde_json::from_str(raw).map_err(|_| invalid())?;
    let object = value.as_object().ok_or_else(invalid)?;
    let format = object
        .get("format")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    let schema = object
        .get("schema")
        .and_then(Value::as_i64)
        .ok_or_else(invalid)?;
    if format != 1 || (schema != 1 && schema != JOURNAL_SCHEMA_VERSION) {
        return fail(
            JournalErrorCode::ValidationError,
            "manifest version is not supported",
        );
    }
    let project = manifest_text(object.get("project"), "manifest project")?;
    let created_at = manifest_text(object.get("createdAt"), "manifest createdAt")?;
    let file = object
        .get("file")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let file_bytes = manifest_integer(file.get("bytes"), "manifest file is invalid")?;
    let file_sha = manifest_text(file.get("sha256"), "manifest sha256")?;
    if !is_hex_sha256(&file_sha) {
        return fail(
            JournalErrorCode::ValidationError,
            "manifest file is invalid",
        );
    }
    let file_name = manifest_text(file.get("name"), "manifest file name")?;
    let watermark = object
        .get("watermark")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let seq = manifest_integer(watermark.get("seq"), "manifest watermark is invalid")?;
    let hash = watermark
        .get("hash")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            jerr(
                JournalErrorCode::ValidationError,
                "manifest watermark is invalid",
            )
        })?
        .to_string();
    if (seq == 0 && !hash.is_empty()) || (seq > 0 && !is_hex_sha256(&hash)) {
        return fail(
            JournalErrorCode::ValidationError,
            "manifest watermark is invalid",
        );
    }
    let counts = object
        .get("counts")
        .and_then(Value::as_object)
        .ok_or_else(invalid)?;
    let count = |key: &str| manifest_integer(counts.get(key), "manifest counts is invalid");
    let counts = ManifestCounts {
        revisions: count("revisions")?,
        live: count("live")?,
        operations: count("operations")?,
        events: count("events")?,
        revocations: count("revocations")?,
    };
    let live_values = object
        .get("live")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            jerr(
                JournalErrorCode::ValidationError,
                "manifest lists are invalid",
            )
        })?;
    let evidence_values = object
        .get("evidence")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            jerr(
                JournalErrorCode::ValidationError,
                "manifest lists are invalid",
            )
        })?;
    let mut live = Vec::new();
    for item in live_values {
        let value = item.as_object().ok_or_else(|| {
            jerr(
                JournalErrorCode::ValidationError,
                "manifest entry is invalid",
            )
        })?;
        let version = manifest_integer(value.get("version"), "manifest entry is invalid")?;
        let digest = manifest_text(value.get("digest"), "manifest digest")?;
        if version < 1 || !is_hex_sha256(&digest) {
            return fail(
                JournalErrorCode::ValidationError,
                "manifest entry is invalid",
            );
        }
        let refs = value.get("refs").and_then(Value::as_array).ok_or_else(|| {
            jerr(
                JournalErrorCode::ValidationError,
                "manifest entry is invalid",
            )
        })?;
        let mut parsed_refs = Vec::new();
        for reference in refs {
            let reference = reference.as_object().ok_or_else(|| {
                jerr(JournalErrorCode::ValidationError, "manifest ref is invalid")
            })?;
            parsed_refs.push(Ref {
                id: manifest_text(reference.get("id"), "manifest ref id")?,
                revision: manifest_text(reference.get("revision"), "manifest ref revision")?,
            });
        }
        live.push(ManifestLive {
            request: manifest_text(value.get("request"), "manifest request")?,
            key: manifest_text(value.get("key"), "manifest key")?,
            version,
            digest,
            refs: parsed_refs,
        });
    }
    let mut evidence = Vec::new();
    for item in evidence_values {
        let value = item.as_object().ok_or_else(|| {
            jerr(
                JournalErrorCode::ValidationError,
                "manifest evidence is invalid",
            )
        })?;
        let revisions = value
            .get("revisions")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                jerr(
                    JournalErrorCode::ValidationError,
                    "manifest evidence is invalid",
                )
            })?
            .iter()
            .map(|revision| manifest_text(Some(revision), "manifest revision"))
            .collect::<crate::Result<Vec<_>>>()?;
        let path = manifest_text(value.get("path"), "manifest evidence path")?;
        let bytes = manifest_integer(value.get("bytes"), "manifest evidence is invalid")?;
        let sha = manifest_text(value.get("sha256"), "manifest evidence sha256")?;
        if !is_evidence_path(&path) || !is_hex_sha256(&sha) {
            return fail(
                JournalErrorCode::ValidationError,
                "manifest evidence is invalid",
            );
        }
        evidence.push(EvidenceItem {
            id: manifest_text(value.get("id"), "manifest evidence id")?,
            revisions,
            path,
            bytes,
            sha256: sha,
        });
    }
    Ok(Manifest {
        format: 1,
        project,
        schema,
        created_at,
        file: ManifestFile {
            name: file_name,
            bytes: file_bytes,
            sha256: file_sha,
        },
        watermark: Watermark { seq, hash },
        counts,
        live,
        evidence,
    })
}

fn manifest_text(value: Option<&Value>, field: &str) -> crate::Result<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            jerr(
                JournalErrorCode::ValidationError,
                format!("{field} is invalid"),
            )
        })
}

fn manifest_integer(value: Option<&Value>, message: &str) -> crate::Result<u64> {
    match value {
        Some(value) => json_integer(value, "manifest")
            .map_err(|_| jerr(JournalErrorCode::ValidationError, message)),
        None => fail(JournalErrorCode::ValidationError, message),
    }
}

fn is_evidence_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() == 7 && bytes[..4].iter().all(|byte| byte.is_ascii_digit()) && &bytes[4..] == b".md"
}

// ---------------------------------------------------------------------------
// Validation and value helpers

fn validate_project(project: &str) -> crate::Result<String> {
    let bytes = project.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 80
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'));
    if !valid {
        return fail(
            JournalErrorCode::BindingUnavailable,
            "journal binding unavailable",
        );
    }
    Ok(project.to_string())
}

fn validate_id(value: &str, field: &str) -> crate::Result<String> {
    let invalid = || {
        jerr(
            JournalErrorCode::ValidationError,
            format!("{field} is invalid"),
        )
    };
    if value.is_empty() || utf16_len(value) > 256 {
        return Err(invalid());
    }
    if value.chars().any(|ch| {
        let code = ch as u32;
        code <= 0x1f || code == 0x7f
    }) {
        return Err(invalid());
    }
    Ok(value.to_string())
}

fn validate_put(input: &Value) -> crate::Result<PutInput> {
    let object = input
        .as_object()
        .ok_or_else(|| jerr(JournalErrorCode::ValidationError, "entry is invalid"))?;
    let kind = match object.get("kind") {
        Some(Value::String(kind))
            if matches!(kind.as_str(), "checkpoint" | "candidate" | "memory") =>
        {
            kind.clone()
        }
        _ => {
            return fail(JournalErrorCode::ValidationError, "kind is invalid");
        }
    };
    let outcome = match object.get("outcome") {
        Some(Value::String(outcome)) if matches!(outcome.as_str(), "unknown" | "observed") => {
            outcome.clone()
        }
        _ => {
            return fail(JournalErrorCode::ValidationError, "outcome is invalid");
        }
    };
    if let Some(provenance) = object.get("provenance").filter(|value| js_truthy(value)) {
        let basis_agent =
            provenance.get("basis").and_then(Value::as_str) == Some("agent-hypothesis");
        let refs_bad = !matches!(
            object.get("refs"),
            Some(Value::Array(refs)) if refs.is_empty()
        );
        if kind == "candidate" || refs_bad || (basis_agent && outcome == "observed") {
            return fail(JournalErrorCode::ValidationError, "incompatible evidence");
        }
    }
    let key = id_field(object.get("key"), "key")?;
    let summary = text_field(object.get("summary"), "summary", 20_000, true)?;
    let next = text_field(object.get("next"), "next", 2_000, true)?;
    let refs = refs_field(object.get("refs"))?;
    let external_id = match object.get("externalId") {
        Some(Value::String(value)) if value.is_empty() => String::new(),
        value => text_field(value, "externalId", 512, false)?,
    };
    let provenance = match object.get("provenance").filter(|value| js_truthy(value)) {
        Some(value) => Some(validate_provenance(value)?),
        None => None,
    };
    let expected = json_integer(
        object
            .get("expected")
            .ok_or_else(|| jerr(JournalErrorCode::ValidationError, "expected is invalid"))?,
        "expected",
    )?;
    let operation = id_field(object.get("operation"), "operation")?;
    Ok(PutInput {
        kind,
        key,
        outcome,
        summary,
        next,
        refs,
        external_id,
        expected,
        operation,
        provenance,
    })
}

fn validate_provenance(value: &Value) -> crate::Result<Provenance> {
    let invalid = || jerr(JournalErrorCode::ValidationError, "invalid provenance");
    let object = value.as_object().ok_or_else(invalid)?;
    let basis = object
        .get("basis")
        .and_then(Value::as_str)
        .filter(|basis| {
            matches!(
                *basis,
                "user-report" | "tool-observation" | "agent-hypothesis"
            )
        })
        .ok_or_else(invalid)?
        .to_string();
    let source = text_field(object.get("source"), "evidence", 512, false)?;
    let receipt = id_field(object.get("receipt"), "receipt")?;
    let call_id = match object.get("callId").filter(|value| js_truthy(value)) {
        Some(value) => Some(id_field(Some(value), "tool call id")?),
        None => None,
    };
    Ok(Provenance {
        basis,
        source,
        receipt,
        call_id,
    })
}

fn id_field(value: Option<&Value>, field: &str) -> crate::Result<String> {
    let value = value.and_then(Value::as_str).ok_or_else(|| {
        jerr(
            JournalErrorCode::ValidationError,
            format!("{field} is invalid"),
        )
    })?;
    validate_id(value, field)
}

fn text_field(
    value: Option<&Value>,
    field: &str,
    max: usize,
    empty: bool,
) -> crate::Result<String> {
    let invalid = || {
        jerr(
            JournalErrorCode::ValidationError,
            format!("{field} is invalid"),
        )
    };
    let value = value.and_then(Value::as_str).ok_or_else(invalid)?;
    if (!empty && value.is_empty()) || utf16_len(value) > max {
        return Err(invalid());
    }
    if value.chars().any(|ch| {
        let code = ch as u32;
        (0x00..=0x08).contains(&code)
            || code == 0x0b
            || code == 0x0c
            || (0x0e..=0x1f).contains(&code)
    }) {
        return Err(invalid());
    }
    Ok(value.to_string())
}

fn refs_field(value: Option<&Value>) -> crate::Result<Vec<Ref>> {
    let invalid = || jerr(JournalErrorCode::ValidationError, "refs is invalid");
    let array = value.and_then(Value::as_array).ok_or_else(invalid)?;
    if array.len() > 64 {
        return Err(invalid());
    }
    let mut refs = Vec::with_capacity(array.len());
    for value in array {
        let object = value.as_object().ok_or_else(invalid)?;
        refs.push(Ref {
            id: text_field(object.get("id"), "ref id", 512, false)?,
            revision: text_field(object.get("revision"), "ref revision", 256, false)?,
        });
    }
    Ok(refs)
}

fn json_integer(value: &Value, field: &str) -> crate::Result<u64> {
    let invalid = || {
        jerr(
            JournalErrorCode::ValidationError,
            format!("{field} is invalid"),
        )
    };
    let result = match value {
        Value::Number(number) => {
            if let Some(value) = number.as_u64() {
                if value <= MAX_SAFE_INTEGER {
                    Some(value)
                } else {
                    None
                }
            } else if let Some(value) = number.as_i64() {
                if value >= 0 && (value as u64) <= MAX_SAFE_INTEGER {
                    Some(value as u64)
                } else {
                    None
                }
            } else {
                number.as_f64().and_then(|value| {
                    if value.is_finite()
                        && value >= 0.0
                        && value.fract() == 0.0
                        && value <= MAX_SAFE_INTEGER as f64
                    {
                        Some(value as u64)
                    } else {
                        None
                    }
                })
            }
        }
        _ => None,
    };
    result.ok_or_else(invalid)
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value
            .as_f64()
            .map(|value| value != 0.0 && !value.is_nan())
            .unwrap_or(false),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn slice_utf16_drop_last(value: &str, drop_units: usize) -> String {
    let total = utf16_len(value);
    if drop_units >= total {
        return String::new();
    }
    let keep = total - drop_units;
    let mut used = 0;
    let mut output = String::new();
    for ch in value.chars() {
        let width = ch.len_utf16();
        if used + width > keep {
            break;
        }
        used += width;
        output.push(ch);
    }
    output
}

fn is_hex_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn now_iso() -> String {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = duration.as_secs() as i64;
    let nanos = duration.subsec_millis() * 1_000_000;
    let datetime = chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, nanos)
        .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap());
    datetime.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

#[cfg(unix)]
fn current_uid() -> u32 {
    unsafe { libc::geteuid() as u32 }
}

#[cfg(windows)]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

#[cfg(not(windows))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    path
}

fn real_state_dir(state_dir: &Path) -> crate::Result<PathBuf> {
    if !state_dir.is_absolute() {
        return fail(
            JournalErrorCode::BindingUnavailable,
            "journal binding unavailable",
        );
    }
    let root = fs::canonicalize(state_dir)
        .map(strip_verbatim)
        .map_err(|_| {
            jerr(
                JournalErrorCode::BindingUnavailable,
                "journal storage unavailable",
            )
        })?;
    let metadata = fs::symlink_metadata(&root).map_err(|_| {
        jerr(
            JournalErrorCode::BindingUnavailable,
            "journal storage unavailable",
        )
    })?;
    if !metadata.is_dir() {
        return fail(
            JournalErrorCode::BindingUnavailable,
            "journal storage unavailable",
        );
    }
    Ok(root)
}

fn storage_dir(state_dir: &Path, project: &str) -> crate::Result<PathBuf> {
    let base = state_dir.join("second-brain");
    if let Ok(metadata) = fs::symlink_metadata(&base) {
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "journal storage is not private",
            );
        }
        #[cfg(unix)]
        if metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "journal storage is not private",
            );
        }
    }
    Ok(base.join(project))
}

fn ensure_private_dir(path: &Path) -> crate::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(EVIDENCE_DIR_MODE);
    builder.create(path).map_err(|_| {
        jerr(
            JournalErrorCode::StorageUnavailable,
            "journal storage unavailable",
        )
    })?;
    let metadata = fs::symlink_metadata(path).map_err(|_| {
        jerr(
            JournalErrorCode::StorageUnavailable,
            "journal storage unavailable",
        )
    })?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "journal storage is not private",
        );
    }
    #[cfg(unix)]
    if metadata.uid() != current_uid() || metadata.mode() & 0o077 != 0 {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "journal storage is not private",
        );
    }
    Ok(())
}

fn check_private_file(path: &Path) -> crate::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            return fail(
                JournalErrorCode::StorageUnavailable,
                "journal storage unavailable",
            )
        }
    };
    if !metadata.is_file() || metadata.file_type().is_symlink() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "journal file is not private",
        );
    }
    #[cfg(unix)]
    if metadata.uid() != current_uid() {
        return fail(
            JournalErrorCode::StorageUnavailable,
            "journal file is not private",
        );
    }
    Ok(())
}

fn set_file_mode(path: &Path, mode: u32) -> crate::Result<()> {
    #[cfg(unix)]
    {
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(mode);
        fs::set_permissions(path, permissions)?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, mode);
    }
    Ok(())
}

fn is_busy(error: &rusqlite::Error) -> bool {
    if let rusqlite::Error::SqliteFailure(code, _) = error {
        if code.code == rusqlite::ErrorCode::DatabaseBusy
            || code.code == rusqlite::ErrorCode::DatabaseLocked
        {
            return true;
        }
    }
    let message = error.to_string();
    message.contains("database is locked")
        || message.contains("database table is locked")
        || message.contains("SQLITE_BUSY")
}

fn is_busy_boxed(error: &crate::Error) -> bool {
    error
        .downcast_ref::<rusqlite::Error>()
        .map(is_busy)
        .unwrap_or(false)
}

fn normalize_error(error: crate::Error) -> crate::Error {
    if error.downcast_ref::<JournalError>().is_some() {
        return error;
    }
    if let Some(error) = error.downcast_ref::<rusqlite::Error>() {
        if is_busy(error) {
            return jerr(JournalErrorCode::StorageUnavailable, "journal storage busy");
        }
    }
    jerr(
        JournalErrorCode::StorageUnavailable,
        "journal storage unavailable",
    )
}

fn retry_busy<T>(
    conn: &Connection,
    deadline: BusyDeadline,
    mut operation: impl FnMut() -> crate::Result<T>,
) -> crate::Result<T> {
    let mut attempt = 1;
    let result = loop {
        if !busy_window_open(deadline) {
            break fail(JournalErrorCode::StorageUnavailable, "journal storage busy");
        }
        if let Err(error) = conn.busy_timeout(remaining_busy_time(deadline)) {
            break Err(normalize_error(Box::new(error)));
        }
        match operation() {
            Ok(value) => break Ok(value),
            Err(error) => {
                if is_busy_boxed(&error) && busy_window_open(deadline) {
                    pause_before_retry(deadline, attempt);
                    attempt += 1;
                    continue;
                }
                break Err(normalize_error(error));
            }
        }
    };
    let _ = conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));
    result
}

fn in_write_tx<T>(
    conn: &mut Connection,
    deadline: BusyDeadline,
    mut operation: impl FnMut(&Connection) -> crate::Result<T>,
) -> crate::Result<T> {
    let mut attempt = 1;
    let result = loop {
        if !busy_window_open(deadline) {
            break fail(JournalErrorCode::StorageUnavailable, "journal storage busy");
        }
        if let Err(error) = conn.busy_timeout(remaining_busy_time(deadline)) {
            break Err(normalize_error(Box::new(error)));
        }
        let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
            Ok(tx) => tx,
            Err(error) => {
                if is_busy(&error) && busy_window_open(deadline) {
                    pause_before_retry(deadline, attempt);
                    attempt += 1;
                    continue;
                }
                break Err(normalize_error(Box::new(error)));
            }
        };
        match operation(&tx) {
            Ok(value) => match tx.commit() {
                Ok(()) => break Ok(value),
                Err(error) => {
                    if is_busy(&error) && busy_window_open(deadline) {
                        pause_before_retry(deadline, attempt);
                        attempt += 1;
                        continue;
                    }
                    break Err(normalize_error(Box::new(error)));
                }
            },
            Err(error) => {
                drop(tx);
                if is_busy_boxed(&error) && busy_window_open(deadline) {
                    pause_before_retry(deadline, attempt);
                    attempt += 1;
                    continue;
                }
                break Err(normalize_error(error));
            }
        }
    };
    // The reduced timeout is only for this bounded write attempt.  Reads on the
    // shared connection must not inherit the leftover budget.
    let _ = conn.busy_timeout(Duration::from_millis(BUSY_TIMEOUT_MS));
    result
}

/// Busy timeouts are a total budget, not a per-attempt timeout multiplied by
/// the retry count.  Sleep no longer than the budget still left.
fn pause_before_retry(deadline: BusyDeadline, attempt: usize) {
    let pause = Duration::from_millis((20 * attempt) as u64).min(remaining_busy_time(deadline));
    if !pause.is_zero() {
        std::thread::sleep(pause);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn javascript_hash_vectors_are_byte_compatible() {
        let input = PutInput {
            kind: "memory".to_string(),
            key: "finding".to_string(),
            outcome: "unknown".to_string(),
            summary: "Отчёт — строка\nвторая\tчасть".to_string(),
            next: "проверить 100%".to_string(),
            refs: vec![Ref {
                id: "notes/a.md".to_string(),
                revision: "abc123".to_string(),
            }],
            external_id: "job-42".to_string(),
            expected: 3,
            operation: "op-1".to_string(),
            provenance: Some(Provenance {
                basis: "agent-hypothesis".to_string(),
                source: "Tests failed: bun test queue.test.ts".to_string(),
                receipt: "r-1".to_string(),
                call_id: Some("call-9".to_string()),
            }),
        };
        assert_eq!(
            input_hash(&input),
            "91751e51bc2a9444287ffad66408b83a2c356a015d997ba6873dd5ffa5b8d390"
        );
        assert_eq!(
            revision_hash(
                "req-1",
                "finding",
                4,
                "op-1",
                "2026-12-04T12:34:56.789Z",
                "deadbeef"
            ),
            "5022c8b84220b7d652ff2b641647942311284c486311fe7e9fc5b0ec58e0e824"
        );
        let entry = Entry {
            kind: "memory".to_string(),
            key: "finding".to_string(),
            version: 4,
            request: "req-1".to_string(),
            session: "sess-1".to_string(),
            outcome: "unknown".to_string(),
            summary: "Отчёт — строка\nвторая\tчасть".to_string(),
            next: "проверить 100%".to_string(),
            refs: vec![Ref {
                id: "notes/a.md".to_string(),
                revision: "abc123".to_string(),
            }],
            external_id: "job-42".to_string(),
            provenance: Some(Provenance {
                basis: "agent-hypothesis".to_string(),
                source: "Tests failed: bun test queue.test.ts".to_string(),
                receipt: "r-1".to_string(),
                call_id: Some("call-9".to_string()),
            }),
        };
        assert_eq!(
            serde_json::to_string(&entry).unwrap(),
            "{\"kind\":\"memory\",\"key\":\"finding\",\"version\":4,\"request\":\"req-1\",\"session\":\"sess-1\",\"outcome\":\"unknown\",\"summary\":\"Отчёт — строка\\nвторая\\tчасть\",\"next\":\"проверить 100%\",\"refs\":[{\"id\":\"notes/a.md\",\"revision\":\"abc123\"}],\"externalId\":\"job-42\",\"provenance\":{\"basis\":\"agent-hypothesis\",\"source\":\"Tests failed: bun test queue.test.ts\",\"receipt\":\"r-1\",\"callId\":\"call-9\"}}"
        );
        assert_eq!(
            entry_digest(&entry),
            "8aed9fdd87905fa0581826f1db5b5dd675ccee80ba6f7acc318f95ac603e5f62"
        );

        let no_provenance = PutInput {
            kind: "checkpoint".to_string(),
            key: "k".to_string(),
            outcome: "observed".to_string(),
            summary: "summary".to_string(),
            next: "next".to_string(),
            refs: Vec::new(),
            external_id: String::new(),
            expected: 0,
            operation: "op-noprov".to_string(),
            provenance: None,
        };
        assert_eq!(
            input_hash(&no_provenance),
            "91d87add3647f60d926f842f14df9815fa3d5b9dd71065e5eb35927c729c7a93"
        );
        let plain = Entry {
            kind: "checkpoint".to_string(),
            key: "k".to_string(),
            version: 1,
            request: "req-1".to_string(),
            session: "sess-1".to_string(),
            outcome: "observed".to_string(),
            summary: "summary".to_string(),
            next: "next".to_string(),
            refs: Vec::new(),
            external_id: String::new(),
            provenance: None,
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            "{\"kind\":\"checkpoint\",\"key\":\"k\",\"version\":1,\"request\":\"req-1\",\"session\":\"sess-1\",\"outcome\":\"observed\",\"summary\":\"summary\",\"next\":\"next\",\"refs\":[],\"externalId\":\"\"}"
        );
        assert_eq!(
            entry_digest(&plain),
            "b365623b6b2ee5d42da2abb658d7702f5ad17e87f2fdde85eb78072c5cd8b68c"
        );
        assert_eq!(
            serde_json::to_string("del\u{7f} emoji😀 line\u{2028}sep\r\n\r").unwrap(),
            "\"del\u{7f} emoji😀 line\u{2028}sep\\r\\n\\r\""
        );
    }

    #[test]
    fn evidence_file_names_stay_inside_the_manifest_namespace() {
        assert_eq!(evidence_file_name(0).unwrap(), "0000.md");
        assert_eq!(evidence_file_name(9_999).unwrap(), "9999.md");
        let error = evidence_file_name(10_000).unwrap_err();
        assert_eq!(
            error_code(error.as_ref()),
            Some(JournalErrorCode::ValidationError)
        );
    }

    #[test]
    fn journal_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Journal>();
    }

    #[test]
    fn error_codes_match_typescript_strings() {
        assert_eq!(
            JournalErrorCode::ValidationError.as_str(),
            "validation_error"
        );
        assert_eq!(
            JournalErrorCode::RevisionConflict.as_str(),
            "revision_conflict"
        );
        assert_eq!(
            JournalErrorCode::OperationConflict.as_str(),
            "operation_conflict"
        );
        assert_eq!(JournalErrorCode::Retracted.as_str(), "retracted");
        assert_eq!(
            JournalErrorCode::BindingUnavailable.as_str(),
            "binding_unavailable"
        );
        assert_eq!(
            JournalErrorCode::StorageUnavailable.as_str(),
            "storage_unavailable"
        );
        assert_eq!(
            JournalErrorCode::RevocationLogUnavailable.as_str(),
            "revocation_log_unavailable"
        );
    }

    #[test]
    fn revocation_log_round_trip_is_js_shape() {
        let entry = RevocationEntry {
            seq: 1,
            project: "proj-a".to_string(),
            request: "req-1".to_string(),
            key: "k".to_string(),
            version: 1,
            operation: "forget".to_string(),
            at: "2026-12-04T12:34:56.789Z".to_string(),
            prev_hash: String::new(),
            hash: "0".repeat(64),
        };
        let line = serde_json::to_string(&entry).unwrap();
        assert!(line.starts_with(
            "{\"seq\":1,\"project\":\"proj-a\",\"request\":\"req-1\",\"key\":\"k\",\"version\":1,"
        ));
        assert!(line.contains("\"prevHash\":\"\""));
    }
}
