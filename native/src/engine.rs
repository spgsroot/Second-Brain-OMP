//! Persistent shared search index.
//!
//! One SQLite database in WAL mode is shared by every session working on the same root.
//! Opening an existing index never scans the corpus; `refresh` is the authoritative sync.
//! A refresh prepares its file snapshot first, then takes the single writer transaction with
//! `BEGIN IMMEDIATE` and rechecks the index generation. If another writer won the race, the
//! prepared snapshot is used when it already matches the committed generation; otherwise the
//! current state is rescanned once while the writer lock is held. There is no reacquire loop:
//! the initial scan is outside the busy budget, and the single `BEGIN IMMEDIATE` carries the
//! five-second lock-wait deadline. Readers use one deferred read transaction for every search
//! channel, generation and excerpt source row, so a packet never mixes index revisions.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    params, Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::model::Hit;
use crate::packet::{self, DEFAULT_BUDGET};
use crate::policy;
use crate::rank::{self, Scope, SearchFilter};
use crate::{Error, Result};

pub const SCHEMA_VERSION: i64 = 3;
pub const DEFAULT_DB_REL: &str = ".gitmark/index.db";
pub const MAX_QUERY: usize = 2048;
const BUSY_DEADLINE: Duration = Duration::from_secs(5);

const STORAGE: &str = "storage";
const NOT_FOUND: &str = "not_found";
const INVALID: &str = "invalid_input";
const BUSY: &str = "busy";
const REVISION_UNAVAILABLE: &str = "revision_unavailable";

#[derive(Debug)]
pub struct EngineError {
    code: &'static str,
    message: String,
}

impl EngineError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EngineError {}

fn engine_err(code: &'static str, message: impl Into<String>) -> Error {
    Box::new(EngineError::new(code, message))
}

fn policy_error(error: policy::PolicyError) -> Error {
    let code = match error.kind() {
        policy::PolicyErrorKind::InvalidPath => INVALID,
        policy::PolicyErrorKind::NotFound => NOT_FOUND,
        policy::PolicyErrorKind::InvalidUtf8 => STORAGE,
        policy::PolicyErrorKind::RootChanged => STORAGE,
        policy::PolicyErrorKind::Io => STORAGE,
    };
    engine_err(code, error.to_string())
}

fn typed<T>(result: Result<T>) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => match error.downcast::<EngineError>() {
            Ok(error) => Err(error),
            Err(error) => Err(Box::new(EngineError::new(STORAGE, error.to_string()))),
        },
    }
}

pub struct Engine {
    conn: Option<Connection>,
    root: policy::Root,
    index_path: PathBuf,
    ready: bool,
    stale_schema: bool,
    trigram: bool,
    watch: Option<Watch>,
    watch_failed: bool,
    watch_retry_at: Option<Instant>,
    watch_fallback_at: Option<Instant>,
}

struct Watch {
    _watcher: Option<RecommendedWatcher>,
    receiver: Receiver<notify::Result<notify::Event>>,
}

#[derive(Debug)]
enum WatchEvent {
    None,
    Full,
    Paths(Vec<String>),
}

impl Engine {
    /// Open an existing index for a root. Missing or foreign schemas open successfully but
    /// report `indexed:false` / `stale_schema:true`; only `refresh` creates or rebuilds tables.
    pub fn open(root: &Path, index_path: &Path) -> Result<Self> {
        typed(Self::open_inner(root, index_path))
    }

    fn open_inner(root: &Path, index_path: &Path) -> Result<Self> {
        if !index_path.is_absolute() {
            return Err(engine_err(INVALID, "index path must be absolute"));
        }
        let root = policy::Root::open(root).map_err(policy_error)?;
        let index_path = crate::strip_verbatim(index_path.to_path_buf());
        if !index_path.exists() {
            return Ok(Self {
                conn: None,
                root,
                index_path,
                ready: false,
                stale_schema: false,
                trigram: false,
                watch: None,
                watch_failed: false,
                watch_retry_at: None,
                watch_fallback_at: None,
            });
        }
        let conn = open_connection(&index_path, BUSY_DEADLINE)?;
        let ready = schema_ready(&conn).unwrap_or(false);
        let mut stale_schema = !ready;
        let mut trigram = false;
        if ready {
            let root_key = root_key(&root);
            if let Some(meta_root) = read_meta(&conn, "root")? {
                if meta_root != root_key {
                    return Err(engine_err(STORAGE, "index belongs to another root"));
                }
            }
            trigram = read_meta(&conn, "trigram")?.as_deref() == Some("1");
            stale_schema = false;
        }
        Ok(Self {
            conn: Some(conn),
            root,
            index_path,
            ready,
            stale_schema,
            trigram,
            watch: None,
            watch_failed: false,
            watch_retry_at: None,
            watch_fallback_at: None,
        })
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn index_path(&self) -> &Path {
        &self.index_path
    }

    pub fn ready(&self) -> bool {
        self.ready
    }

    pub fn stale_schema(&self) -> bool {
        self.stale_schema
    }

    /// Authoritative incremental sync. The initial scan/hash pass is followed by one writer
    /// transaction; a generation race may rescan current state once under that same lock.
    pub fn refresh(&mut self) -> Result<Value> {
        typed(self.refresh_inner())
    }

    fn refresh_inner(&mut self) -> Result<Value> {
        self.refresh_inner_with(BUSY_DEADLINE, || {})
    }

    fn refresh_inner_with<F: FnOnce()>(
        &mut self,
        busy_deadline: Duration,
        after_scan: F,
    ) -> Result<Value> {
        let started = Instant::now();
        self.ensure_connection()?;
        self.root.verify().map_err(policy_error)?;
        self.reload_state()?;
        let (observed_generation, known, observed_ready) = self.snapshot_state()?;
        let mut scan = self.root.scan(&known).map_err(policy_error)?;
        let mut target_generation = generation(&scan.docs);
        after_scan();

        let tx = begin_write(
            self.conn.as_mut().expect("connection ensured"),
            Instant::now() + busy_deadline,
        )?;
        let current_ready = schema_ready(&tx)?;
        let current_generation = if current_ready {
            read_meta(&tx, "generation")?
        } else {
            None
        };
        if current_ready {
            if let Some(meta_root) = read_meta(&tx, "root")? {
                if meta_root != root_key(&self.root) {
                    return Err(engine_err(STORAGE, "index belongs to another root"));
                }
            }
        }

        if current_ready != observed_ready || current_generation != observed_generation {
            // Another writer committed after our optimistic scan. The prepared snapshot is
            // reusable only when it already names the committed generation; otherwise read
            // the current state once while holding the writer lock. Readers keep their WAL
            // snapshots, and no lock is reacquired.
            if current_ready && current_generation.as_deref() == Some(target_generation.as_str()) {
                let (files, chunks, links) = counts(&tx)?;
                let (diagnostic_count, diagnostics) = diagnostics(&tx)?;
                let has_trigram = read_meta(&tx, "trigram")?.as_deref() == Some("1");
                let skipped: Vec<Value> = scan
                    .skipped
                    .iter()
                    .map(|skipped| json!({ "id": skipped.id, "reason": skipped.reason }))
                    .collect();
                let db = self
                    .index_path
                    .strip_prefix(self.root.path())
                    .unwrap_or(&self.index_path)
                    .display()
                    .to_string();
                let value = json!({
                    "generation": target_generation,
                    "files": files,
                    "chunks": chunks,
                    "links": links,
                    "trigram": has_trigram,
                    "diagnosticCount": diagnostic_count,
                    "diagnostics": diagnostics,
                    "added": 0,
                    "updated": 0,
                    "removed": 0,
                    "unchanged": scan.docs.len(),
                    "skipped": skipped,
                    "rebuilt": false,
                    "durationMs": started.elapsed().as_millis() as u64,
                    "db": db,
                });
                drop(tx);
                self.ready = true;
                self.stale_schema = false;
                self.trigram = has_trigram;
                self.root.verify().map_err(policy_error)?;
                return Ok(value);
            }
            if current_ready {
                let current_known = known_in_transaction(&tx)?;
                scan = self.root.scan(&current_known).map_err(policy_error)?;
                target_generation = generation(&scan.docs);
            } else {
                scan = self.root.scan(&BTreeMap::new()).map_err(policy_error)?;
                target_generation = generation(&scan.docs);
            }
        }

        let rebuilt = !current_ready;
        let (has_trigram, added, updated, removed, unchanged) = if rebuilt {
            drop_schema(&tx)?;
            let has_trigram = create_schema(&tx)?;
            let known_ids: HashSet<String> = scan.docs.iter().map(|doc| doc.id.clone()).collect();
            let mut added = 0;
            for doc in &scan.docs {
                insert_document(&tx, doc, &known_ids, has_trigram)?;
                added += 1;
            }
            (has_trigram, added, 0, 0, 0)
        } else {
            let has_trigram = read_meta(&tx, "trigram")?.as_deref() == Some("1");
            let (added, updated, removed, unchanged) = apply_diff(&tx, &scan.docs, has_trigram)?;
            (has_trigram, added, updated, removed, unchanged)
        };

        // Full sync also merges FTS segments; dirty-path refreshes keep their short write transaction.
        tx.execute_batch(
            "INSERT INTO fts(fts) VALUES('optimize'); INSERT INTO dfts(dfts) VALUES('optimize');",
        )?;
        if has_trigram {
            tx.execute("INSERT INTO tri(tri) VALUES('optimize')", [])?;
        }

        let (files, chunks, links) = counts(&tx)?;
        let (diagnostic_count, diagnostics) = diagnostics(&tx)?;
        set_meta(&tx, "generation", &target_generation)?;
        set_meta(&tx, "updated_at", &format!("{:.6}", policy::now_secs()))?;
        set_meta(&tx, "root", &root_key(&self.root))?;
        set_meta(&tx, "trigram", if has_trigram { "1" } else { "0" })?;
        set_meta(&tx, "version", "0.3.1")?;
        tx.commit()?;
        self.ready = true;
        self.stale_schema = false;
        self.trigram = has_trigram;
        self.root.verify().map_err(policy_error)?;

        let skipped: Vec<Value> = scan
            .skipped
            .iter()
            .map(|skipped| json!({ "id": skipped.id, "reason": skipped.reason }))
            .collect();
        let db = self
            .index_path
            .strip_prefix(self.root.path())
            .unwrap_or(&self.index_path)
            .display()
            .to_string();
        Ok(json!({
            "generation": target_generation,
            "files": files,
            "chunks": chunks,
            "links": links,
            "trigram": has_trigram,
            "diagnosticCount": diagnostic_count,
            "diagnostics": diagnostics,
            "added": added,
            "updated": updated,
            "removed": removed,
            "unchanged": unchanged,
            "skipped": skipped,
            "rebuilt": rebuilt,
            "durationMs": started.elapsed().as_millis() as u64,
            "db": db,
        }))
    }

    /// Apply a dirty-path set produced by an external watcher. No corpus hash: only the
    /// named files are read, and missing/ignored names become removals. Non-file events
    /// (directories, ignore-file changes) fall back to the authoritative refresh.
    pub fn refresh_paths(&mut self, paths: &[String]) -> Result<Value> {
        typed(self.refresh_paths_inner(paths))
    }

    fn refresh_paths_inner(&mut self, paths: &[String]) -> Result<Value> {
        let mut dirty: Vec<String> = Vec::new();
        let mut full = false;
        for raw in paths {
            let owned_path = crate::strip_verbatim(PathBuf::from(raw));
            let path = owned_path.as_path();
            let rel = if path.is_absolute() {
                match path.strip_prefix(self.root.path()) {
                    Ok(rel) => rel,
                    Err(_) => continue,
                }
            } else {
                path
            };
            let Some(rel) = rel.to_str() else {
                full = true;
                break;
            };
            #[cfg(windows)]
            let rel_owned = rel.replace('\\', "/");
            #[cfg(windows)]
            let rel = rel_owned.as_str();
            let rel = rel.strip_prefix("./").unwrap_or(rel);
            if rel.is_empty() || rel == "." {
                full = true;
                break;
            }
            if self.is_index_artifact(rel) || policy::excluded_path(rel) {
                continue;
            }
            if policy::indexable_path(rel) {
                dirty.push(rel.to_string());
            } else {
                full = true;
                break;
            }
        }
        if full {
            return self.full_refresh_with("dirty-path");
        }
        dirty.sort();
        dirty.dedup();
        if !self.ready {
            return self.full_refresh_with("startup");
        }
        if dirty.is_empty() {
            return self.no_change_value();
        }
        let started = Instant::now();
        let (observed_generation, known, observed_ready) = self.snapshot_state()?;
        if !observed_ready {
            return self.full_refresh_with("startup");
        }
        let visible = self.root.visible_ids().map_err(policy_error)?;
        let mut targets = Vec::new();
        let mut removals: HashSet<String> = HashSet::new();
        for rel in &dirty {
            let id = policy::nfc(rel);
            if visible.contains(&id) {
                targets.push(rel.clone());
            } else if known.contains_key(&id) {
                removals.insert(id);
            }
        }
        // Rename notifications may arrive in separate batches; reconcile names together.
        targets.extend(
            visible
                .iter()
                .filter(|id| !known.contains_key(*id))
                .cloned(),
        );
        removals.extend(known.keys().filter(|id| !visible.contains(*id)).cloned());
        targets.sort();
        targets.dedup();
        let scan = self
            .root
            .scan_paths(&targets, &known)
            .map_err(policy_error)?;
        let selected = scan.docs;
        let selected_ids: HashSet<String> = selected.iter().map(|doc| doc.id.clone()).collect();
        for target in &targets {
            let id = policy::nfc(target);
            if !selected_ids.contains(&id) {
                removals.insert(id);
            }
        }
        let changed = selected
            .iter()
            .any(|doc| known.get(&doc.id) != Some(&doc.revision))
            || removals.iter().any(|id| known.contains_key(id))
            || self.metadata_changed(&selected)?;
        if !changed {
            return self.no_change_value();
        }

        let deadline = Instant::now() + BUSY_DEADLINE;
        let wait_started = Instant::now();
        let tx = begin_write(
            self.conn.as_mut().expect("ready index has a connection"),
            deadline,
        )?;
        let waited = wait_started.elapsed();
        let current_ready = schema_ready(&tx)?;
        let current_generation = if current_ready {
            read_meta(&tx, "generation")?
        } else {
            None
        };
        if !current_ready || current_generation != observed_generation {
            drop(tx);
            let remaining = BUSY_DEADLINE.saturating_sub(waited);
            if remaining.is_zero() {
                return Err(engine_err(BUSY, "index busy"));
            }
            return self.full_refresh_with_deadline("generation-changed", remaining);
        }
        if let Some(meta_root) = read_meta(&tx, "root")? {
            if meta_root != root_key(&self.root) {
                return Err(engine_err(STORAGE, "index belongs to another root"));
            }
        }
        let has_trigram = read_meta(&tx, "trigram")?.as_deref() == Some("1");
        let mut known_ids: HashSet<String> = known.keys().cloned().collect();
        known_ids.extend(selected.iter().map(|doc| doc.id.clone()));
        let (added, updated, removed, unchanged) =
            apply_dirty(&tx, &selected, &removals, &known_ids, has_trigram)?;
        let target_generation = db_generation(&tx)?;
        let (files, chunks, links) = counts(&tx)?;
        let (diagnostic_count, diagnostics) = diagnostics(&tx)?;
        set_meta(&tx, "generation", &target_generation)?;
        set_meta(&tx, "updated_at", &format!("{:.6}", policy::now_secs()))?;
        set_meta(&tx, "root", &root_key(&self.root))?;
        set_meta(&tx, "trigram", if has_trigram { "1" } else { "0" })?;
        set_meta(&tx, "version", "0.3.1")?;
        tx.commit()?;
        self.ready = true;
        self.stale_schema = false;
        self.trigram = has_trigram;
        self.root.verify().map_err(policy_error)?;
        let skipped: Vec<Value> = scan
            .skipped
            .iter()
            .map(|skipped| json!({ "id": skipped.id, "reason": skipped.reason }))
            .collect();
        Ok(json!({
            "changed": true,
            "fullRefresh": false,
            "generation": target_generation,
            "files": files,
            "chunks": chunks,
            "links": links,
            "diagnosticCount": diagnostic_count,
            "diagnostics": diagnostics,
            "added": added,
            "updated": updated,
            "removed": removed,
            "unchanged": unchanged,
            "skipped": skipped,
            "durationMs": started.elapsed().as_millis() as u64,
        }))
    }

    /// Runtime entry point before a resident search. The first call performs an
    /// authoritative refresh and starts a recursive filesystem watcher; later calls either
    /// return immediately (no events), apply only dirty paths, or fall back to a full refresh
    /// on rescans, overflow, watcher loss, directories and ignore-file changes.
    pub fn refresh_if_changed(&mut self) -> Result<Value> {
        typed(self.refresh_if_changed_inner())
    }

    fn refresh_if_changed_inner(&mut self) -> Result<Value> {
        let now = Instant::now();
        let mut starting = false;
        if self.watch.is_none() && !self.watch_failed {
            starting = true;
            match start_watch(self.root.path()) {
                Ok(watch) => self.watch = Some(watch),
                Err(_) => {
                    self.watch_failed = true;
                    self.watch_retry_at = Some(now + Duration::from_secs(1));
                }
            }
        }
        if self.watch_failed && !starting {
            let retry = self.watch_retry_at.is_none_or(|at| now >= at);
            if retry {
                match start_watch(self.root.path()) {
                    Ok(watch) => {
                        self.watch = Some(watch);
                        self.watch_failed = false;
                        self.watch_retry_at = None;
                        starting = true;
                    }
                    Err(_) => self.watch_retry_at = Some(now + Duration::from_secs(1)),
                }
            }
        }
        if !self.ready || starting {
            let value = self.full_refresh_with("startup")?;
            return Ok(self.watched(value));
        }
        if self.watch_failed {
            // A broken watcher still must converge. Full refresh at most once per second;
            // between checks the caller sees watchFailed and a bounded staleness window.
            let due = self
                .watch_fallback_at
                .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(1));
            if !due {
                let value = self.no_change_value()?;
                return Ok(self.watched(value));
            }
            self.watch_fallback_at = Some(now);
            let value = self.full_refresh_with("watch-unavailable")?;
            return Ok(self.watched(value));
        }
        match self.drain_watch() {
            WatchEvent::None => self.no_change_value(),
            WatchEvent::Full => self.full_refresh_with("overflow"),
            WatchEvent::Paths(paths) => {
                let value = self.refresh_paths(&paths)?;
                Ok(self.watched(value))
            }
        }
    }

    fn watched(&self, mut value: Value) -> Value {
        if let Some(map) = value.as_object_mut() {
            map.insert("watched".to_string(), Value::Bool(self.watch.is_some()));
            if self.watch_failed {
                map.insert("watchFailed".to_string(), Value::Bool(true));
            }
        }
        value
    }

    fn drain_watch(&mut self) -> WatchEvent {
        let Some(watch) = self.watch.as_ref() else {
            return WatchEvent::Full;
        };
        let mut paths = Vec::new();
        let mut full = false;
        let mut disconnected = false;
        loop {
            match watch.receiver.try_recv() {
                Ok(Ok(event)) => {
                    if event.need_rescan() {
                        full = true;
                    }
                    if !event.kind.is_access() {
                        for path in event.paths {
                            match path.to_str() {
                                Some(path) => paths.push(path.to_string()),
                                None => full = true,
                            }
                        }
                    }
                }
                Ok(Err(_)) => full = true,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    full = true;
                    disconnected = true;
                    break;
                }
            }
        }
        if disconnected {
            self.watch = None;
        }
        if full {
            WatchEvent::Full
        } else if paths.is_empty() {
            WatchEvent::None
        } else {
            WatchEvent::Paths(paths)
        }
    }

    fn metadata_changed(&self, docs: &[policy::Scanned]) -> Result<bool> {
        if docs.is_empty() {
            return Ok(false);
        }
        let Some(conn) = self.conn.as_ref() else {
            return Ok(false);
        };
        let ids: Vec<&str> = docs.iter().map(|doc| doc.id.as_str()).collect();
        for batch in ids.chunks(500) {
            let sql = format!(
                "SELECT id,path,mtime_ns,inode,file_size FROM documents WHERE id IN ({})",
                sql_placeholders(batch.len())
            );
            let values: Vec<SqlValue> = batch
                .iter()
                .map(|id| SqlValue::Text((*id).to_string()))
                .collect();
            let mut stmt = conn.prepare_cached(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(values.iter()))?;
            while let Some(row) = rows.next()? {
                let id: String = row.get(0)?;
                let path: String = row.get(1)?;
                let mtime_ns: i64 = row.get(2)?;
                let inode: i64 = row.get(3)?;
                let file_size: i64 = row.get(4)?;
                if let Some(doc) = docs.iter().find(|doc| doc.id == id) {
                    if path != doc.path
                        || mtime_ns != doc.mtime_ns
                        || inode != doc.inode as i64
                        || file_size != doc.file_size as i64
                    {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }

    fn is_index_artifact(&self, rel: &str) -> bool {
        let candidate = if Path::new(rel).is_absolute() {
            PathBuf::from(rel)
        } else {
            self.root.path().join(rel)
        };
        if candidate == self.index_path {
            return true;
        }
        let index = self.index_path.to_string_lossy();
        let candidate = candidate.to_string_lossy();
        candidate == index || candidate.starts_with(&format!("{index}-"))
    }

    fn full_refresh_with(&mut self, reason: &str) -> Result<Value> {
        self.full_refresh_with_deadline(reason, BUSY_DEADLINE)
    }

    fn full_refresh_with_deadline(
        &mut self,
        reason: &str,
        busy_deadline: Duration,
    ) -> Result<Value> {
        let mut value = self.refresh_inner_with(busy_deadline, || {})?;
        if let Some(map) = value.as_object_mut() {
            map.insert("changed".to_string(), Value::Bool(true));
            map.insert("fullRefresh".to_string(), Value::Bool(true));
            map.insert("fallback".to_string(), Value::String(reason.to_string()));
        }
        Ok(value)
    }

    fn no_change_value(&self) -> Result<Value> {
        let generation = self
            .generation()?
            .ok_or_else(|| engine_err(NOT_FOUND, "index has no generation; run refresh"))?;
        Ok(json!({
            "changed": false,
            "generation": generation,
        }))
    }

    /// Index statistics matching GitMark `stat`; absent index is `indexed:false`, a foreign
    /// schema adds `stale_schema:true`.
    pub fn index_stats(&self) -> Result<Value> {
        typed(self.index_stats_inner())
    }

    fn index_stats_inner(&self) -> Result<Value> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(json!({ "indexed": false }));
        };
        if !self.ready {
            return Ok(json!({ "indexed": false, "stale_schema": true }));
        }
        let (files, bytes, chunks): (i64, i64, i64) = conn.query_row(
            "SELECT count(*), coalesce(sum(bytes),0), coalesce(sum(chunks),0) FROM documents",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let links: i64 =
            conn.query_row("SELECT count(*) FROM links WHERE kind='doc'", [], |row| {
                row.get(0)
            })?;
        let typed_links: i64 = conn.query_row(
            "SELECT count(*) FROM links WHERE type!='relates_to'",
            [],
            |row| row.get(0),
        )?;
        let areas: i64 =
            conn.query_row("SELECT count(DISTINCT area) FROM documents", [], |row| {
                row.get(0)
            })?;
        let mut types_stmt = conn.prepare(
            "SELECT node_type, count(*) FROM documents WHERE node_type!='' \
             GROUP BY 1 ORDER BY 2 DESC, 1 ASC",
        )?;
        let mut types = Vec::new();
        let mut rows = types_stmt.query([])?;
        while let Some(row) = rows.next()? {
            let node_type: String = row.get(0)?;
            let count: i64 = row.get(1)?;
            types.push(json!([node_type, count]));
        }
        let (diagnostic_count, diagnostics) = diagnostics(conn)?;
        Ok(json!({
            "indexed": true,
            "files": files,
            "bytes": bytes,
            "chunks": chunks,
            "links": links,
            "typed_links": typed_links,
            "areas": areas,
            "trigram": self.trigram,
            "types": types,
            "diagnosticCount": diagnostic_count,
            "diagnostics": diagnostics,
        }))
    }

    /// Ranked raw rows for CLI filters. Filters run inside every FTS channel before LIMIT.
    pub fn search_raw(
        &mut self,
        query: &str,
        limit: usize,
        types: Option<&[String]>,
        statuses: Option<&[String]>,
        services: Option<&[String]>,
        scope: &str,
    ) -> Result<Vec<Value>> {
        typed(self.search_raw_inner(query, limit, types, statuses, services, scope))
    }

    fn search_raw_inner(
        &mut self,
        query: &str,
        limit: usize,
        types: Option<&[String]>,
        statuses: Option<&[String]>,
        services: Option<&[String]>,
        scope: &str,
    ) -> Result<Vec<Value>> {
        validate_query(query)?;
        let scope = match scope {
            "all" => Scope::All,
            "live" => Scope::Live,
            "history" => Scope::History,
            _ => return Err(engine_err(INVALID, "scope must be all, live or history")),
        };
        self.guard_ready()?;
        self.root.verify().map_err(policy_error)?;
        let filter = SearchFilter {
            types,
            statuses,
            services,
            scope,
        };
        let conn = self.conn.as_mut().expect("ready index has a connection");
        // CLI row reads map index pages instead of filling a fresh private page cache.
        conn.pragma_update(None, "mmap_size", 64 * 1024 * 1024)?;
        let tx = conn.transaction()?;
        let rows = rank::search_at(
            &tx,
            self.trigram,
            query,
            limit,
            Some(&filter),
            false,
            policy::now_secs(),
        )?;
        tx.commit()?;
        self.root.verify().map_err(policy_error)?;
        Ok(rows.iter().map(rank_value).collect())
    }

    /// Every fused row best-first, matching Python's negative `-k` slice contract:
    /// per-channel candidate limit 60 and no final truncation. Snippet resolution runs for
    /// every fused row, so this is for the CLI's negative-k path, not the OMP packet path.
    pub fn search_raw_all(
        &mut self,
        query: &str,
        types: Option<&[String]>,
        statuses: Option<&[String]>,
        services: Option<&[String]>,
        scope: &str,
    ) -> Result<Vec<Value>> {
        typed(self.search_raw_all_inner(query, types, statuses, services, scope))
    }

    fn search_raw_all_inner(
        &mut self,
        query: &str,
        types: Option<&[String]>,
        statuses: Option<&[String]>,
        services: Option<&[String]>,
        scope: &str,
    ) -> Result<Vec<Value>> {
        validate_query(query)?;
        let scope = match scope {
            "all" => Scope::All,
            "live" => Scope::Live,
            "history" => Scope::History,
            _ => return Err(engine_err(INVALID, "scope must be all, live or history")),
        };
        self.guard_ready()?;
        self.root.verify().map_err(policy_error)?;
        let filter = SearchFilter {
            types,
            statuses,
            services,
            scope,
        };
        let conn = self.conn.as_mut().expect("ready index has a connection");
        conn.pragma_update(None, "mmap_size", 64 * 1024 * 1024)?;
        let tx = conn.transaction()?;
        let rows = rank::search_all(&tx, self.trigram, query, Some(&filter))?;
        tx.commit()?;
        self.root.verify().map_err(policy_error)?;
        Ok(rows.iter().map(rank_value).collect())
    }

    /// Complete OMP packet: results, serialized byte total, omitted count and generation.
    pub fn search(&mut self, query: &str, limit: usize) -> Result<Value> {
        typed(self.search_inner(query, limit))
    }

    fn search_inner(&mut self, query: &str, limit: usize) -> Result<Value> {
        self.search_related(query, limit, "")
    }

    pub(crate) fn search_related(
        &mut self,
        query: &str,
        limit: usize,
        related: &str,
    ) -> Result<Value> {
        let (generation, evaluated_at, hits) = self.collect_hits(query, limit, related)?;
        let packet = packet::pack(&hits, query, &generation, evaluated_at, DEFAULT_BUDGET)?;
        Ok(serde_json::to_value(packet)?)
    }

    /// Raw hits with snapshot text, used by the legacy row protocol and local callers.
    pub fn search_hits(&mut self, query: &str, limit: usize) -> Result<Vec<Hit>> {
        typed(self.search_hits_inner(query, limit))
    }

    fn search_hits_inner(&mut self, query: &str, limit: usize) -> Result<Vec<Hit>> {
        Ok(self.collect_hits(query, limit, "")?.2)
    }

    fn collect_hits(
        &mut self,
        query: &str,
        limit: usize,
        related: &str,
    ) -> Result<(String, f64, Vec<Hit>)> {
        let evaluated_at = policy::now_secs();
        validate_query(query)?;
        self.guard_ready()?;
        self.root.verify().map_err(policy_error)?;
        let conn = self.conn.as_mut().expect("ready index has a connection");
        let tx = conn.transaction()?;
        let generation = read_meta(&tx, "generation")?
            .ok_or_else(|| engine_err(NOT_FOUND, "index has no generation; run refresh"))?;
        let rows = rank::search_at(&tx, self.trigram, query, limit, None, true, evaluated_at)?;
        let rows = if related.is_empty() {
            rows
        } else {
            let extra =
                rank::search_at(&tx, self.trigram, related, limit, None, true, evaluated_at)?;
            crate::concepts::combine(rows, extra, limit, |a, b| a.path == b.path)
        };
        let hits = rows
            .into_iter()
            .map(|row| Hit {
                id: row.path,
                revision: row.revision,
                heading: row.heading,
                line: row.line.max(1),
                trust: row.trust,
                status: row.status,
                stale: row.stale,
                snippet: row.snippet,
                text: row.text,
            })
            .collect();
        tx.commit()?;
        self.root.verify().map_err(policy_error)?;
        Ok((generation, evaluated_at, hits))
    }

    /// Latest read or an explicit historical revision. A stale revision never returns fresh text.
    pub fn read(&self, id: &str, revision: Option<&str>) -> Result<Value> {
        typed(self.read_inner(id, revision))
    }

    fn read_inner(&self, id: &str, revision: Option<&str>) -> Result<Value> {
        if policy::relative_path(id).is_none() {
            return Err(engine_err(INVALID, "invalid Markdown path"));
        }
        let id = policy::nfc(id);
        if let Some(wanted) = revision {
            // A revision pinned by a previous search must remain readable after an external
            // edit: serve the indexed bytes for that exact revision, never the fresh file.
            if self.ready {
                if let Some(conn) = self.conn.as_ref() {
                    let text: Option<String> = conn
                        .query_row(
                            "SELECT text FROM documents WHERE id=? AND revision=?",
                            params![id, wanted],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if let Some(text) = text {
                        self.root.verify().map_err(policy_error)?;
                        return Ok(json!({
                            "id": id,
                            "revision": wanted,
                            "text": text,
                        }));
                    }
                }
            }
            let reading = self.root.read_file(&id).map_err(policy_error)?;
            if reading.revision != wanted {
                return Err(engine_err(
                    REVISION_UNAVAILABLE,
                    "requested revision is not indexed and is not the current file bytes",
                ));
            }
            return Ok(json!({
                "id": reading.id,
                "revision": reading.revision,
                "text": reading.text,
            }));
        }
        let reading = self.root.read_file(&id).map_err(policy_error)?;
        Ok(json!({
            "id": reading.id,
            "revision": reading.revision,
            "text": reading.text,
        }))
    }

    #[cfg(feature = "semantic")]
    pub(crate) fn document_page(&self, after: &str) -> Result<Vec<String>> {
        self.guard_ready()?;
        self.root.verify().map_err(policy_error)?;
        let conn = self.conn.as_ref().ok_or("index unavailable")?;
        let mut stmt = conn.prepare("SELECT id FROM documents WHERE id>?1 ORDER BY id LIMIT 8")?;
        let rows = stmt.query_map([after], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn generation(&self) -> Result<Option<String>> {
        typed(self.generation_inner())
    }

    fn generation_inner(&self) -> Result<Option<String>> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(None);
        };
        if !self.ready {
            return Ok(None);
        }
        Ok(read_meta(conn, "generation")?)
    }

    /// Cheap external-change detector: path metadata only. `refresh` is still the authority
    /// because same-size, same-mtime edits are not diagnosed here.
    pub fn freshness(&self) -> Result<Value> {
        typed(self.freshness_inner())
    }

    fn freshness_inner(&self) -> Result<Value> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(json!({ "indexed": false }));
        };
        if !self.ready {
            return Ok(json!({ "indexed": false, "stale_schema": true }));
        }
        let meta = self.root.scan_metadata().map_err(policy_error)?;
        let mut stored: HashMap<String, (String, i64, i64, i64)> = HashMap::new();
        {
            let mut stmt =
                conn.prepare("SELECT id,path,mtime_ns,inode,file_size FROM documents")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                stored.insert(
                    row.get(0)?,
                    (
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                    ),
                );
            }
        }
        let mut added = 0;
        let mut changed = 0;
        let mut seen = HashSet::with_capacity(meta.len());
        for file in &meta {
            seen.insert(file.id.clone());
            match stored.get(&file.id) {
                None => added += 1,
                Some((path, mtime_ns, inode, file_size)) => {
                    if path != &file.path
                        || *mtime_ns != file.mtime_ns
                        || *inode != file.inode as i64
                        || *file_size != file.file_size as i64
                    {
                        changed += 1;
                    }
                }
            }
        }
        let removed = stored.keys().filter(|id| !seen.contains(*id)).count();
        let updated_at = read_meta(conn, "updated_at")?.and_then(|value| value.parse::<f64>().ok());
        let now = policy::now_secs();
        Ok(json!({
            "indexed": true,
            "generation": read_meta(conn, "generation")?,
            "updatedAt": updated_at,
            "ageSeconds": updated_at.map(|updated| (now - updated).max(0.0)),
            "added": added,
            "changed": changed,
            "removed": removed,
            "stale": added + changed + removed > 0,
            "checkedAt": now,
        }))
    }

    fn ensure_connection(&mut self) -> Result<()> {
        if self.conn.is_some() {
            return Ok(());
        }
        if let Some(parent) = self.index_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = open_connection(&self.index_path, BUSY_DEADLINE)?;
        self.conn = Some(conn);
        Ok(())
    }

    fn reload_state(&mut self) -> Result<()> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok(());
        };
        if self.ready {
            return Ok(());
        }
        if schema_ready(conn).unwrap_or(false) {
            if let Some(meta_root) = read_meta(conn, "root")? {
                if meta_root != root_key(&self.root) {
                    return Err(engine_err(STORAGE, "index belongs to another root"));
                }
            }
            self.trigram = read_meta(conn, "trigram")?.as_deref() == Some("1");
            self.ready = true;
            self.stale_schema = false;
        }
        Ok(())
    }

    fn snapshot_state(&self) -> Result<(Option<String>, BTreeMap<String, String>, bool)> {
        let Some(conn) = self.conn.as_ref() else {
            return Ok((None, BTreeMap::new(), false));
        };
        if !self.ready {
            return Ok((None, BTreeMap::new(), false));
        }
        let generation = read_meta(conn, "generation")?;
        let mut known = BTreeMap::new();
        {
            let mut stmt = conn.prepare("SELECT id,revision FROM documents")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                known.insert(row.get(0)?, row.get(1)?);
            }
        }
        Ok((generation, known, true))
    }

    fn guard_ready(&self) -> Result<()> {
        if self.ready && self.conn.is_some() {
            Ok(())
        } else {
            Err(engine_err(NOT_FOUND, "index is not built; run refresh"))
        }
    }
}

fn validate_query(query: &str) -> Result<()> {
    if query.chars().count() > MAX_QUERY {
        return Err(engine_err(INVALID, "query is too long"));
    }
    Ok(())
}

fn rank_value(row: &rank::RankRow) -> Value {
    json!({
        "path": row.path,
        "line": row.line,
        "heading": row.heading,
        "snippet": row.snippet,
        "score": row.score,
        "via": row.via,
        "title": row.title,
        "node_type": row.node_type,
        "status": row.status,
        "trust": row.trust,
        "stale": row.stale,
    })
}

fn start_watch(root: &Path) -> notify::Result<Watch> {
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let _ = sender.send(event);
    })?;
    watcher.watch(root, RecursiveMode::Recursive)?;
    Ok(Watch {
        _watcher: Some(watcher),
        receiver,
    })
}

#[cfg(test)]
fn drain_events(receiver: &Receiver<notify::Result<notify::Event>>) -> (WatchEvent, bool) {
    let mut paths = Vec::new();
    let mut full = false;
    let mut disconnected = false;
    loop {
        match receiver.try_recv() {
            Ok(Ok(event)) => {
                if event.need_rescan() {
                    full = true;
                }
                if !event.kind.is_access() {
                    for path in event.paths {
                        match path.to_str() {
                            Some(path) => paths.push(path.to_string()),
                            None => full = true,
                        }
                    }
                }
            }
            Ok(Err(_)) => full = true,
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                full = true;
                disconnected = true;
                break;
            }
        }
    }
    let event = if full {
        WatchEvent::Full
    } else if paths.is_empty() {
        WatchEvent::None
    } else {
        WatchEvent::Paths(paths)
    };
    (event, disconnected)
}

fn open_connection(path: &Path, busy_deadline: Duration) -> Result<Connection> {
    let conn = Connection::open(path)?;
    let deadline = Instant::now() + busy_deadline;
    conn.busy_timeout(busy_deadline)?;
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        let mut delay = Duration::from_millis(1);
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(engine_err(BUSY, "index busy enabling WAL"));
            }
            conn.busy_timeout(remaining)?;
            let changed: rusqlite::Result<String> =
                conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0));
            match changed {
                Ok(mode) if mode.eq_ignore_ascii_case("wal") => break,
                Ok(mode) => {
                    return Err(engine_err(
                        STORAGE,
                        format!("could not enable WAL journal mode (got {mode})"),
                    ))
                }
                Err(error) if is_busy(&error) => {
                    // WAL's lock upgrade may bypass SQLite's busy handler; the failed statement has released its read lock.
                    std::thread::sleep(
                        delay.min(deadline.saturating_duration_since(Instant::now())),
                    );
                    delay = (delay * 2).min(Duration::from_millis(50));
                }
                Err(error) => return Err(error.into()),
            }
        }
        conn.busy_timeout(busy_deadline)?;
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    Ok(conn)
}

fn root_key(root: &policy::Root) -> String {
    root.path().to_string_lossy().into_owned()
}

fn table_exists(conn: &Connection, name: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |row| row.get(0),
    )
}

fn schema_ready(conn: &Connection) -> rusqlite::Result<bool> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SCHEMA_VERSION {
        return Ok(false);
    }
    for table in [
        "documents",
        "doc_chunks",
        "raw_links",
        "links",
        "fts",
        "dfts",
        "meta",
    ] {
        if !table_exists(conn, table)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn read_meta(conn: &Connection, key: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT v FROM meta WHERE k=?", [key], |row| row.get(0))
        .optional()
}

fn set_meta(conn: &Connection, key: &str, value: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO meta(k,v) VALUES(?,?) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        params![key, value],
    )?;
    Ok(())
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(code.code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

fn begin_write<'a>(conn: &'a mut Connection, deadline: Instant) -> Result<Transaction<'a>> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(engine_err(BUSY, "index busy"));
    }
    conn.busy_timeout(remaining)?;
    match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(tx) => Ok(tx),
        Err(error) if is_busy(&error) => Err(engine_err(BUSY, "index busy")),
        Err(error) => Err(engine_err(STORAGE, error.to_string())),
    }
}

fn drop_schema(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DROP TABLE IF EXISTS tri;\
         DROP TABLE IF EXISTS fts;\
         DROP TABLE IF EXISTS dfts;\
         DROP TABLE IF EXISTS doc_chunks;\
         DROP TABLE IF EXISTS raw_links;\
         DROP TABLE IF EXISTS links;\
         DROP TABLE IF EXISTS documents;\
         DROP TABLE IF EXISTS meta;\
         DROP TABLE IF EXISTS files;",
    )
}

fn create_schema(tx: &Transaction<'_>) -> Result<bool> {
    tx.execute_batch(
        "CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);\
         CREATE TABLE documents(\
             rowid INTEGER PRIMARY KEY,\
             id TEXT NOT NULL UNIQUE,\
             path TEXT NOT NULL,\
             revision TEXT NOT NULL,\
             title TEXT NOT NULL,\
             description TEXT NOT NULL,\
             tags TEXT NOT NULL,\
             aliases TEXT NOT NULL,\
             node_type TEXT NOT NULL,\
             status TEXT NOT NULL,\
             diagnostic TEXT,\
             service TEXT NOT NULL,\
             area TEXT NOT NULL,\
             updated TEXT NOT NULL,\
             trust TEXT NOT NULL,\
             stale_at REAL,\
             file_size INTEGER NOT NULL,\
             bytes INTEGER NOT NULL,\
             chunks INTEGER NOT NULL,\
             mtime_ns INTEGER NOT NULL,\
             inode INTEGER NOT NULL,\
             line_offset INTEGER NOT NULL,\
             text TEXT NOT NULL\
         );\
         CREATE INDEX documents_type ON documents(node_type);\
         CREATE INDEX documents_status ON documents(status);\
         CREATE TABLE doc_chunks(doc_id TEXT NOT NULL, rowid INTEGER PRIMARY KEY);\
         CREATE INDEX doc_chunks_doc ON doc_chunks(doc_id);\
         CREATE TABLE links(src TEXT NOT NULL, dst TEXT NOT NULL, type TEXT NOT NULL, kind TEXT NOT NULL);\
         CREATE INDEX links_src ON links(src);\
         CREATE INDEX links_dst ON links(dst);\
         CREATE TABLE raw_links(src TEXT NOT NULL, link_type TEXT NOT NULL, target TEXT NOT NULL, markdown INTEGER NOT NULL);\
         CREATE INDEX raw_links_src ON raw_links(src);",
    )?;
    let has_trigram = rank::create_search_tables(tx)?;
    tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(has_trigram)
}

fn generation(docs: &[policy::Scanned]) -> String {
    let mut order: Vec<(&str, &str)> = docs
        .iter()
        .map(|doc| (doc.id.as_str(), doc.revision.as_str()))
        .collect();
    order.sort_unstable();
    let mut hasher = Sha256::new();
    for (id, revision) in order {
        hasher.update(id.as_bytes());
        hasher.update([0u8]);
        hasher.update(revision.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

fn sql_placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}

fn db_generation(tx: &Transaction<'_>) -> rusqlite::Result<String> {
    let mut order: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = tx.prepare("SELECT id,revision FROM documents")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            order.push((row.get(0)?, row.get(1)?));
        }
    }
    order.sort_unstable();
    let mut hasher = Sha256::new();
    for (id, revision) in order {
        hasher.update(id.as_bytes());
        hasher.update([0u8]);
        hasher.update(revision.as_bytes());
        hasher.update(b"\n");
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn apply_dirty(
    tx: &Transaction<'_>,
    docs: &[policy::Scanned],
    removals: &HashSet<String>,
    known: &HashSet<String>,
    has_trigram: bool,
) -> Result<(usize, usize, usize, usize)> {
    struct Existing {
        rowid: i64,
        revision: String,
        path: String,
        mtime_ns: i64,
        inode: i64,
        file_size: i64,
    }

    let mut ids: Vec<&str> = docs.iter().map(|doc| doc.id.as_str()).collect();
    ids.extend(removals.iter().map(String::as_str));
    ids.sort_unstable();
    ids.dedup();
    let mut existing: HashMap<String, Existing> = HashMap::with_capacity(ids.len());
    for batch in ids.chunks(500) {
        let sql = format!(
            "SELECT rowid,id,revision,path,mtime_ns,inode,file_size FROM documents WHERE id IN ({})",
            sql_placeholders(batch.len())
        );
        let values: Vec<SqlValue> = batch
            .iter()
            .map(|id| SqlValue::Text((*id).to_string()))
            .collect();
        let mut stmt = tx.prepare_cached(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(values.iter()))?;
        while let Some(row) = rows.next()? {
            existing.insert(
                row.get(1)?,
                Existing {
                    rowid: row.get(0)?,
                    revision: row.get(2)?,
                    path: row.get(3)?,
                    mtime_ns: row.get(4)?,
                    inode: row.get(5)?,
                    file_size: row.get(6)?,
                },
            );
        }
    }

    let mut added = 0;
    let mut updated = 0;
    let mut unchanged = 0;
    for doc in docs {
        match existing.get(&doc.id) {
            Some(old) if old.revision == doc.revision => {
                unchanged += 1;
                if old.path != doc.path
                    || old.mtime_ns != doc.mtime_ns
                    || old.inode != doc.inode as i64
                    || old.file_size != doc.file_size as i64
                {
                    tx.execute(
                        "UPDATE documents SET path=?, mtime_ns=?, inode=?, file_size=? WHERE id=?",
                        params![
                            doc.path,
                            doc.mtime_ns,
                            doc.inode as i64,
                            doc.file_size as i64,
                            doc.id
                        ],
                    )?;
                }
            }
            Some(old) => {
                let content = doc.content.as_ref().ok_or_else(|| {
                    engine_err(STORAGE, "changed document was not decoded during refresh")
                })?;
                update_document(tx, doc, content, old.rowid, known, has_trigram)?;
                updated += 1;
            }
            None => {
                insert_document(tx, doc, known, has_trigram)?;
                added += 1;
            }
        }
    }
    let mut removed = 0;
    for id in removals {
        if let Some(old) = existing.get(id) {
            rank::delete_doc_fts(tx, id, old.rowid, has_trigram)?;
            tx.execute("DELETE FROM links WHERE src=? OR dst=?", params![id, id])?;
            tx.execute("DELETE FROM documents WHERE id=?", params![id])?;
            removed += 1;
        }
    }
    if added > 0 || removed > 0 {
        rebuild_links_from_raw(tx)?;
    }
    Ok((added, updated, removed, unchanged))
}

fn bounded_text(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

fn diagnostics(conn: &Connection) -> rusqlite::Result<(i64, Vec<Value>)> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM documents WHERE diagnostic IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT path,diagnostic FROM documents WHERE diagnostic IS NOT NULL          ORDER BY id LIMIT 100",
    )?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let path: String = row.get(0)?;
        let message: String = row.get(1)?;
        out.push(json!({
            "path": bounded_text(&path, 240),
            "diagnostic": bounded_text(&message, 240),
        }));
    }
    Ok((count, out))
}

fn known_in_transaction(tx: &Transaction<'_>) -> rusqlite::Result<BTreeMap<String, String>> {
    let mut stmt = tx.prepare("SELECT id,revision FROM documents")?;
    let mut rows = stmt.query([])?;
    let mut out = BTreeMap::new();
    while let Some(row) = rows.next()? {
        out.insert(row.get(0)?, row.get(1)?);
    }
    Ok(out)
}

fn counts(tx: &Transaction<'_>) -> rusqlite::Result<(i64, i64, i64)> {
    let files: i64 = tx.query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
    let chunks: i64 = tx.query_row("SELECT coalesce(sum(chunks),0) FROM documents", [], |row| {
        row.get(0)
    })?;
    let links: i64 = tx.query_row("SELECT count(*) FROM links WHERE kind='doc'", [], |row| {
        row.get(0)
    })?;
    Ok((files, chunks, links))
}

fn apply_diff(
    tx: &Transaction<'_>,
    docs: &[policy::Scanned],
    has_trigram: bool,
) -> Result<(usize, usize, usize, usize)> {
    struct Existing {
        rowid: i64,
        revision: String,
        path: String,
        mtime_ns: i64,
        inode: i64,
        file_size: i64,
    }

    let mut existing: HashMap<String, Existing> = HashMap::new();
    {
        let mut stmt =
            tx.prepare("SELECT rowid,id,revision,path,mtime_ns,inode,file_size FROM documents")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            existing.insert(
                row.get(1)?,
                Existing {
                    rowid: row.get(0)?,
                    revision: row.get(2)?,
                    path: row.get(3)?,
                    mtime_ns: row.get(4)?,
                    inode: row.get(5)?,
                    file_size: row.get(6)?,
                },
            );
        }
    }

    let known: HashSet<String> = docs.iter().map(|doc| doc.id.clone()).collect();
    let mut added = 0;
    let mut updated = 0;
    let mut unchanged = 0;
    let mut seen = HashSet::with_capacity(docs.len());
    for doc in docs {
        seen.insert(doc.id.clone());
        match existing.get(&doc.id) {
            Some(old) if old.revision == doc.revision => {
                unchanged += 1;
                if old.path != doc.path
                    || old.mtime_ns != doc.mtime_ns
                    || old.inode != doc.inode as i64
                    || old.file_size != doc.file_size as i64
                {
                    tx.execute(
                        "UPDATE documents SET path=?, mtime_ns=?, inode=?, file_size=? WHERE id=?",
                        params![
                            doc.path,
                            doc.mtime_ns,
                            doc.inode as i64,
                            doc.file_size as i64,
                            doc.id
                        ],
                    )?;
                }
            }
            Some(old) => {
                let content = doc.content.as_ref().ok_or_else(|| {
                    engine_err(STORAGE, "changed document was not decoded during refresh")
                })?;
                update_document(tx, doc, content, old.rowid, &known, has_trigram)?;
                updated += 1;
            }
            None => {
                insert_document(tx, doc, &known, has_trigram)?;
                added += 1;
            }
        }
    }
    let mut removed = 0;
    for (id, old) in &existing {
        if !seen.contains(id) {
            rank::delete_doc_fts(tx, id, old.rowid, has_trigram)?;
            tx.execute("DELETE FROM links WHERE src=? OR dst=?", params![id, id])?;
            tx.execute("DELETE FROM raw_links WHERE src=?", [id])?;
            tx.execute("DELETE FROM documents WHERE id=?", [id])?;
            removed += 1;
        }
    }
    if added > 0 || removed > 0 {
        rebuild_links_from_raw(tx)?;
    }
    Ok((added, updated, removed, unchanged))
}

fn insert_document(
    tx: &Transaction<'_>,
    doc: &policy::Scanned,
    known: &HashSet<String>,
    has_trigram: bool,
) -> Result<()> {
    let content = doc
        .content
        .as_ref()
        .ok_or_else(|| engine_err(STORAGE, "document was not decoded during refresh"))?;
    let document = &content.document;
    let chunks = rank::chunk_count(document);
    let tags = serde_json::to_string(&document.tags)?;
    let aliases = serde_json::to_string(&document.aliases)?;
    tx.execute(
        "INSERT INTO documents(\
             id,path,revision,title,description,tags,aliases,node_type,status,diagnostic,service,area,\
             updated,trust,stale_at,file_size,bytes,chunks,mtime_ns,inode,line_offset,text\
         ) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        params![
            doc.id,
            doc.path,
            doc.revision,
            document.title,
            document.description,
            tags,
            aliases,
            document.node_type,
            content.status,
            content.diagnostic,
            content.service.join(","),
            policy::area_of(&doc.id),
            content.updated,
            content.trust,
            content.stale_at,
            doc.file_size as i64,
            content.indexed_bytes as i64,
            chunks as i64,
            doc.mtime_ns,
            doc.inode as i64,
            document.line_offset as i64,
            content.text,
        ],
    )?;
    let rowid = tx.last_insert_rowid();
    rank::insert_doc_fts(tx, document, rowid, has_trigram)?;
    insert_links(tx, doc, content, known)?;
    Ok(())
}

fn update_document(
    tx: &Transaction<'_>,
    doc: &policy::Scanned,
    content: &policy::ScannedContent,
    rowid: i64,
    known: &HashSet<String>,
    has_trigram: bool,
) -> Result<()> {
    let document = &content.document;
    let chunks = rank::chunk_count(document);
    let tags = serde_json::to_string(&document.tags)?;
    let aliases = serde_json::to_string(&document.aliases)?;
    tx.execute(
        "UPDATE documents SET \
             path=?, revision=?, title=?, description=?, tags=?, aliases=?, node_type=?, \
             status=?, diagnostic=?, service=?, area=?, updated=?, trust=?, stale_at=?, file_size=?, \
             bytes=?, chunks=?, mtime_ns=?, inode=?, line_offset=?, text=? WHERE id=?",
        params![
            doc.path,
            doc.revision,
            document.title,
            document.description,
            tags,
            aliases,
            document.node_type,
            content.status,
            content.diagnostic,
            content.service.join(","),
            policy::area_of(&doc.id),
            content.updated,
            content.trust,
            content.stale_at,
            doc.file_size as i64,
            content.indexed_bytes as i64,
            chunks as i64,
            doc.mtime_ns,
            doc.inode as i64,
            document.line_offset as i64,
            content.text,
            doc.id,
        ],
    )?;
    rank::delete_doc_fts(tx, &doc.id, rowid, has_trigram)?;
    rank::insert_doc_fts(tx, document, rowid, has_trigram)?;
    tx.execute("DELETE FROM links WHERE src=?", [&doc.id])?;
    insert_links(tx, doc, content, known)?;
    Ok(())
}

fn insert_links(
    tx: &Transaction<'_>,
    doc: &policy::Scanned,
    content: &policy::ScannedContent,
    known: &HashSet<String>,
) -> Result<()> {
    tx.execute("DELETE FROM raw_links WHERE src=?", [&doc.id])?;
    for (link_type, target) in &content.typed_links {
        tx.execute(
            "INSERT INTO raw_links(src,link_type,target,markdown) VALUES(?,?,?,0)",
            params![doc.id, link_type, target],
        )?;
    }
    for target in policy::markdown_links(&content.document.body) {
        tx.execute(
            "INSERT INTO raw_links(src,link_type,target,markdown) VALUES(?,? ,?,1)",
            params![doc.id, "relates_to", target],
        )?;
    }
    for edge in policy::edges(&doc.id, &content.typed_links, &content.document.body, known) {
        tx.execute(
            "INSERT INTO links(src,dst,type,kind) VALUES(?,?,?,?)",
            params![doc.id, edge.dst, edge.link_type, edge.kind],
        )?;
    }
    Ok(())
}

/// Structural changes can change fallback/basename resolution. Re-resolve the stored raw
/// link targets against the new document set instead of reparsing every Markdown text.
fn rebuild_links_from_raw(tx: &Transaction<'_>) -> Result<()> {
    let known: HashSet<String> = {
        let mut stmt = tx.prepare("SELECT id FROM documents")?;
        let mut rows = stmt.query([])?;
        let mut out = HashSet::new();
        while let Some(row) = rows.next()? {
            out.insert(row.get::<_, String>(0)?);
        }
        out
    };
    let mut by_src: BTreeMap<String, Vec<(String, String, bool)>> = BTreeMap::new();
    {
        let mut stmt =
            tx.prepare("SELECT src,link_type,target,markdown FROM raw_links ORDER BY rowid")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let src: String = row.get(0)?;
            let link_type: String = row.get(1)?;
            let target: String = row.get(2)?;
            let markdown: i64 = row.get(3)?;
            by_src
                .entry(src)
                .or_default()
                .push((link_type, target, markdown != 0));
        }
    }
    tx.execute("DELETE FROM links", [])?;
    for (src, entries) in by_src {
        let mut seen_pairs: HashSet<(String, String)> = HashSet::new();
        let mut seen_dst: HashSet<String> = HashSet::new();
        for (link_type, target, _markdown) in entries.iter().filter(|entry| !entry.2) {
            let edge = policy::typed_edge(&src, link_type, target, &known);
            if seen_pairs.insert((edge.dst.clone(), edge.link_type.clone())) {
                seen_dst.insert(edge.dst.clone());
                tx.execute(
                    "INSERT INTO links(src,dst,type,kind) VALUES(?,?,?,?)",
                    params![src, edge.dst, edge.link_type, edge.kind],
                )?;
            }
        }
        for (_, target, _) in entries.iter().filter(|entry| entry.2) {
            if let Some(edge) = policy::markdown_edge(&src, target, &known) {
                if !seen_dst.contains(&edge.dst) {
                    seen_dst.insert(edge.dst.clone());
                    tx.execute(
                        "INSERT INTO links(src,dst,type,kind) VALUES(?,?,?,?)",
                        params![src, edge.dst, edge.link_type, edge.kind],
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod contention_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let base = crate::canonical_path(&std::env::temp_dir()).expect("temp dir");
            loop {
                let path = base.join(format!(
                    "{prefix}{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create temp dir: {error}"),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn error_code(error: Error) -> &'static str {
        match error.downcast::<EngineError>() {
            Ok(error) => error.code(),
            Err(_) => "untyped",
        }
    }

    #[test]
    fn wal_transition_returns_busy_when_a_reader_holds_the_old_journal_mode() {
        let root = TempDir::new("kb-engine-wal-busy-");
        let index = root.path.join("index.db");
        let reader = Connection::open(&index).expect("reader");
        reader
            .execute_batch("CREATE TABLE seed(id INTEGER); BEGIN; SELECT * FROM seed;")
            .expect("hold rollback-mode reader");
        let timeout = Duration::from_millis(50);
        let started = Instant::now();
        let error = open_connection(&index, timeout).expect_err("reader blocks WAL conversion");
        assert_eq!(error_code(error), BUSY);
        assert!(started.elapsed() >= timeout);
        assert!(started.elapsed() < Duration::from_secs(2));
        reader.execute_batch("ROLLBACK").expect("release reader");
        let conn = open_connection(&index, timeout).expect("enable WAL after release");
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("mode");
        assert_eq!(mode, "wal");
    }

    #[test]
    fn held_writer_returns_typed_busy_within_deadline() {
        let root = TempDir::new("kb-engine-busy-");
        let index = root.path.join("index.db");
        fs::write(root.path.join("a.md"), "alpha\n").expect("seed");
        let mut engine = Engine::open(&root.path, &index).expect("open");
        engine.refresh().expect("seed refresh");

        let writer = Connection::open(&index).expect("writer connection");
        writer
            .execute_batch("BEGIN IMMEDIATE")
            .expect("hold writer");
        let started = Instant::now();
        let error = engine
            .refresh_inner_with(Duration::from_millis(150), || {})
            .expect_err("a held writer must return busy");
        assert_eq!(error_code(error), BUSY);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "busy deadline was not bounded: {:?}",
            started.elapsed()
        );
        writer.execute_batch("ROLLBACK").expect("release writer");
        engine.refresh().expect("refresh after release");
    }

    #[test]
    fn scan_delay_does_not_consume_busy_deadline() {
        let root = TempDir::new("kb-engine-scan-");
        let index = root.path.join("index.db");
        fs::write(root.path.join("a.md"), "alpha\n").expect("seed");
        let mut engine = Engine::open(&root.path, &index).expect("open");
        engine.refresh().expect("seed refresh");

        let value = engine
            .refresh_inner_with(Duration::from_millis(80), || {
                std::thread::sleep(Duration::from_millis(200));
            })
            .expect("scan time must not consume the lock deadline");
        assert_eq!(value["files"], 1);
    }

    #[test]
    fn generation_change_rescans_once_under_lock_and_converges() {
        let root = TempDir::new("kb-engine-generation-");
        let index = root.path.join("index.db");
        fs::write(root.path.join("a.md"), "alpha\n").expect("seed");
        let mut first = Engine::open(&root.path, &index).expect("open first");
        first.refresh().expect("seed refresh");
        let mut second = Engine::open(&root.path, &index).expect("open second");

        let value = first
            .refresh_inner_with(Duration::from_secs(2), || {
                fs::write(root.path.join("b.md"), "bravo\n").expect("second file");
                second.refresh().expect("second writer commit");
            })
            .expect("first refresh after generation change");

        assert_eq!(value["files"], 2);
        assert_eq!(value["added"], 0);
        assert_eq!(value["unchanged"], 2);
        let generation = first.generation().expect("generation").expect("ready");
        assert_eq!(value["generation"], generation);
        assert_eq!(
            second.generation().expect("second generation"),
            Some(generation.clone())
        );
        let check = Engine::open(&root.path, &index).expect("reopen");
        assert_eq!(check.index_stats().expect("stats")["files"], 2);
        let mut check = check;
        let packet = check.search("bravo", 5).expect("search after rescan");
        assert_eq!(results(&packet).len(), 1);
    }

    #[test]
    fn matching_committed_generation_reuses_prepared_snapshot() {
        let root = TempDir::new("kb-engine-generation-match-");
        let index = root.path.join("index.db");
        fs::write(root.path.join("a.md"), "alpha\n").expect("seed");
        let mut first = Engine::open(&root.path, &index).expect("open first");
        first.refresh().expect("seed refresh");
        let mut second = Engine::open(&root.path, &index).expect("open second");
        fs::write(root.path.join("b.md"), "bravo\n").expect("second file");

        let value = first
            .refresh_inner_with(Duration::from_secs(2), || {
                second.refresh().expect("second writer commit");
            })
            .expect("prepared snapshot refresh");
        assert_eq!(value["files"], 2);
        assert_eq!(value["added"], 0);
        assert_eq!(value["unchanged"], 2);
        let check = Engine::open(&root.path, &index).expect("reopen");
        assert_eq!(check.index_stats().expect("stats")["files"], 2);
        let mut first = first;
        let packet = first.search("bravo", 5).expect("search reused snapshot");
        assert_eq!(results(&packet).len(), 1);
    }

    fn results(packet: &Value) -> &Vec<Value> {
        packet["results"].as_array().expect("results")
    }
}

#[cfg(test)]
mod watch_tests {
    use super::*;
    use notify::event::{Flag, ModifyKind};
    use notify::{Event, EventKind};

    #[test]
    fn drain_reports_paths_and_rescan_overflow() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut event = Event::new(EventKind::Modify(ModifyKind::Any));
        event.paths = vec![PathBuf::from("/root/docs/a.md")];
        sender.send(Ok(event)).expect("send event");
        sender
            .send(Ok(Event::new(EventKind::Any).set_flag(Flag::Rescan)))
            .expect("send rescan");
        let (event, disconnected) = drain_events(&receiver);
        assert!(!disconnected);
        assert!(matches!(event, WatchEvent::Full), "{event:?}");
    }

    #[test]
    fn drain_reports_disconnect_as_full_refresh() {
        let (sender, receiver) = std::sync::mpsc::channel::<notify::Result<notify::Event>>();
        drop(sender);
        let (event, disconnected) = drain_events(&receiver);
        assert!(disconnected);
        assert!(matches!(event, WatchEvent::Full), "{event:?}");
    }

    #[test]
    fn drain_ignores_access_events_and_keeps_paths() {
        let (sender, receiver) = std::sync::mpsc::channel();
        let mut access = Event::new(EventKind::Access(notify::event::AccessKind::Any));
        access.paths = vec![PathBuf::from("/root/docs/a.md")];
        sender.send(Ok(access)).expect("send access");
        let mut modify = Event::new(EventKind::Modify(ModifyKind::Any));
        modify.paths = vec![PathBuf::from("/root/docs/b.md")];
        sender.send(Ok(modify)).expect("send modify");
        let (event, disconnected) = drain_events(&receiver);
        assert!(!disconnected);
        match event {
            WatchEvent::Paths(paths) => assert_eq!(paths, vec!["/root/docs/b.md".to_string()]),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
