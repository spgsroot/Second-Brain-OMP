//! GitMark 0.3.1 policy: safe approved paths, exact bytes, eligibility and metadata.
//!
//! Everything here fails closed: no text, path or secret leaves this module on error.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::Value as JsonValue;
use serde_yaml::{Mapping, Value as Yaml};
use sha2::{Digest, Sha256};

use crate::model::Document;

#[derive(Debug)]
pub struct Denied;

const OPT_OUT_KEYS: &[&str] = &[
    "noindex",
    "no_index",
    "no-index",
    "opt_out",
    "opt-out",
    "exclude_from_index",
    "exclude_from_search",
    "do_not_remember",
    "do-not-remember",
];

const OFF_KEYS: &[&str] = &["index", "searchable", "search", "remember", "memory"];

/// GitMark's discovery excludes these directory names when it builds the index.
const EXCLUDE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    ".next",
    "dist",
    "build",
    "__pycache__",
    ".pytest_cache",
    "_vendor",
    ".venv",
    "venv",
    "vendor",
    ".gitmark",
    ".worktrees",
];

pub struct Entry {
    pub revision: String,
    pub trust: String,
    pub stale_at: Option<f64>,
}

impl Entry {
    pub fn stale_now(&self) -> bool {
        self.stale_at.is_some_and(|at| now_secs() >= at)
    }
}

pub struct Corpus {
    root_fd: OwnedFd,
    root_path: PathBuf,
    root_dev: libc::dev_t,
    root_ino: libc::ino_t,
    temp: PathBuf,
    temp_dev: u64,
    temp_ino: u64,
    temp_arg: String,
    approved: BTreeMap<String, String>,
    entries: BTreeMap<String, Entry>,
    documents: Vec<Document>,
    generation: String,
}

struct Eligible {
    document: Document,
    trust: String,
    stale_at: Option<f64>,
}

impl Corpus {
    pub fn temp_arg(&self) -> &str {
        &self.temp_arg
    }

    pub fn generation(&self) -> &str {
        &self.generation
    }

    pub fn documents(&self) -> &[Document] {
        &self.documents
    }

    /// GitMark computes the stale prior when it builds the index, not at open.
    pub fn refresh_stale(&mut self) {
        for document in &mut self.documents {
            if let Some(entry) = self.entries.get(&document.id) {
                document.stale = entry.stale_now();
            }
        }
    }

    pub fn contains(&self, rel: &str) -> bool {
        self.entries.contains_key(rel)
    }

    pub fn entry(&self, rel: &str) -> Option<&Entry> {
        self.entries.get(rel)
    }

    /// The by-path root must still be the directory pinned at open.
    pub fn verify_root(&self) -> Result<(), Denied> {
        let current = fs::canonicalize(&self.root_path).map_err(|_| Denied)?;
        if current != self.root_path {
            return Err(Denied);
        }
        let fd = open_root(&self.root_path)?;
        let (dev, ino) = fd_identity(fd.as_raw_fd())?;
        if dev != self.root_dev || ino != self.root_ino {
            return Err(Denied);
        }
        Ok(())
    }

    /// Stream-hash every eligible source again before ranking.
    pub fn verify_all(&self) -> Result<(), Denied> {
        self.verify_root()?;
        let mut buffer = [0u8; 64 * 1024];
        for rel in self.entries.keys() {
            digest_verified(self.root_fd.as_raw_fd(), &self.approved, rel, &mut buffer)?;
        }
        self.verify_root()
    }

    /// Read one approved source, rechecking root, symlinks, exact bytes and UTF-8.
    pub fn read_verified(&self, rel: &str) -> Result<String, Denied> {
        self.verify_root()?;
        let text = read_verified(self.root_fd.as_raw_fd(), &self.approved, rel)?;
        self.verify_root()?;
        Ok(text)
    }

    pub fn cleanup(&self) {
        let Ok(meta) = fs::symlink_metadata(&self.temp) else {
            return;
        };
        if meta.dev() != self.temp_dev || meta.ino() != self.temp_ino || !meta.is_dir() {
            return;
        }
        // Never recursive: the caller-supplied path may hold foreign files.
        let _ = fs::remove_dir(&self.temp);
    }
}

impl Drop for Corpus {
    fn drop(&mut self) {
        self.cleanup();
    }
}

pub fn open(root: &JsonValue, files: &JsonValue, temp: &JsonValue) -> Result<Corpus, Denied> {
    let root_arg = root.as_str().ok_or(Denied)?;
    let temp_arg = temp.as_str().ok_or(Denied)?;
    let files = files.as_object().ok_or(Denied)?;

    let given = Path::new(root_arg);
    if !given.is_absolute() {
        return Err(Denied);
    }
    // A trailing slash makes lstat follow the final symlink; components() drops it.
    let given = given.components().as_path();
    if fs::symlink_metadata(given)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(true)
    {
        return Err(Denied);
    }
    let real = fs::canonicalize(given).map_err(|_| Denied)?;
    if !real.is_dir() || real != given {
        return Err(Denied);
    }
    let root_fd = open_root(&real)?;
    let (root_dev, root_ino) = fd_identity(root_fd.as_raw_fd())?;

    let target = Path::new(temp_arg);
    if !target.is_absolute() {
        return Err(Denied);
    }
    let target = target.components().as_path();
    if target.is_symlink() || !target.is_dir() {
        return Err(Denied);
    }
    if !target
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("brain-kb-"))
    {
        return Err(Denied);
    }
    let target_real = fs::canonicalize(target).map_err(|_| Denied)?;
    if target_real.starts_with(&real) {
        return Err(Denied);
    }
    let temp_meta = fs::metadata(target).map_err(|_| Denied)?;
    if temp_meta.uid() != unsafe { libc::getuid() } || temp_meta.mode() & 0o077 != 0 {
        return Err(Denied);
    }
    let temp_dev = temp_meta.dev();
    let temp_ino = temp_meta.ino();
    if fs::read_dir(target).map_err(|_| Denied)?.next().is_some() {
        return Err(Denied);
    }
    let mut approved = BTreeMap::new();
    for (rel, digest) in files {
        let rel = approved_path(rel).ok_or(Denied)?;
        let digest = digest.as_str().ok_or(Denied)?;
        if !is_hash(digest) {
            return Err(Denied);
        }
        approved.insert(rel.to_string(), digest.to_string());
    }

    // Walk every approved path from the root fd; no component may be a symlink.
    for rel in approved.keys() {
        verified_file(root_fd.as_raw_fd(), &approved, rel)?;
    }

    let mut entries = BTreeMap::new();
    let mut documents = Vec::new();
    for (rel, digest) in &approved {
        // One missing, changed or non-UTF-8 approved revision rejects the whole binding.
        let text = read_verified(root_fd.as_raw_fd(), &approved, rel)?;
        if let Some(eligible) = analyze(rel, &text) {
            entries.insert(
                rel.clone(),
                Entry {
                    revision: digest.clone(),
                    trust: eligible.trust,
                    stale_at: eligible.stale_at,
                },
            );
            // Eligible sources stay readable, but GitMark never indexes excluded dirs.
            if indexable(rel) {
                documents.push(eligible.document);
            }
        }
    }
    let generation = generation(&entries);
    let corpus = Corpus {
        root_fd,
        root_path: real,
        root_dev,
        root_ino,
        temp: target.to_path_buf(),
        temp_dev,
        temp_ino,
        temp_arg: target.to_str().unwrap_or(temp_arg).to_string(),
        approved,
        entries,
        documents,
        generation,
    };
    corpus.verify_root()?;
    Ok(corpus)
}

fn indexable(rel: &str) -> bool {
    let Some((dirs, _)) = rel.rsplit_once('/') else {
        return true;
    };
    !dirs.split('/').any(|part| EXCLUDE_DIRS.contains(&part))
}

fn is_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// GitMark's approved relative Markdown path: no traversal, no hidden segments, POSIX only.
fn approved_path(value: &str) -> Option<&str> {
    if !value.ends_with(".md") {
        return None;
    }
    if value.contains('\\') || value.chars().any(|ch| (ch as u32) < 32) {
        return None;
    }
    if value.starts_with('/') {
        return None;
    }
    for part in value.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.starts_with('.') {
            return None;
        }
    }
    Some(value)
}

fn read_verified(
    root_fd: RawFd,
    approved: &BTreeMap<String, String>,
    rel: &str,
) -> Result<String, Denied> {
    let expected = approved.get(rel).ok_or(Denied)?;
    let mut file = verified_file(root_fd, approved, rel)?;
    let mut data = Vec::new();
    file.read_to_end(&mut data).map_err(|_| Denied)?;
    if &hex(&data) != expected {
        return Err(Denied);
    }
    String::from_utf8(data).map_err(|_| Denied)
}

fn digest_verified(
    root_fd: RawFd,
    approved: &BTreeMap<String, String>,
    rel: &str,
    buffer: &mut [u8],
) -> Result<(), Denied> {
    let expected = approved.get(rel).ok_or(Denied)?;
    let mut file = verified_file(root_fd, approved, rel)?;
    let mut hasher = Sha256::new();
    loop {
        let read = file.read(buffer).map_err(|_| Denied)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    if format!("{:x}", hasher.finalize()) != *expected {
        return Err(Denied);
    }
    Ok(())
}

/// Open one approved regular file without following a symlink in any component.
fn verified_file(
    root_fd: RawFd,
    approved: &BTreeMap<String, String>,
    rel: &str,
) -> Result<File, Denied> {
    approved.get(rel).ok_or(Denied)?;
    open_relative(root_fd, rel)
}

fn open_root(path: &Path) -> Result<OwnedFd, Denied> {
    let name = CString::new(path.as_os_str().as_bytes()).map_err(|_| Denied)?;
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(Denied);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fd_identity(fd: RawFd) -> Result<(libc::dev_t, libc::ino_t), Denied> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err(Denied);
    }
    let stat = unsafe { stat.assume_init() };
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(Denied);
    }
    Ok((stat.st_dev, stat.st_ino))
}

fn dup_fd(fd: RawFd) -> Result<OwnedFd, Denied> {
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(Denied);
    }
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

fn open_relative(root_fd: RawFd, rel: &str) -> Result<File, Denied> {
    let mut dir = dup_fd(root_fd)?;
    let mut parts = rel.split('/').peekable();
    let mut part = parts.next().ok_or(Denied)?;
    loop {
        let last = parts.peek().is_none();
        let name = CString::new(part.as_bytes()).map_err(|_| Denied)?;
        let flags = libc::O_RDONLY
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC
            | if last {
                libc::O_NONBLOCK
            } else {
                libc::O_DIRECTORY
            };
        let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0) };
        if fd < 0 {
            return Err(Denied);
        }
        if last {
            let file = unsafe { File::from_raw_fd(fd) };
            if !file.metadata().map_err(|_| Denied)?.file_type().is_file() {
                return Err(Denied);
            }
            return Ok(file);
        }
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
        part = parts.next().ok_or(Denied)?;
    }
}

fn hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn generation(entries: &BTreeMap<String, Entry>) -> String {
    let mut hasher = Sha256::new();
    for (rel, entry) in entries {
        hasher.update(rel.as_bytes());
        hasher.update([0u8]);
        hasher.update(entry.revision.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn analyze(rel: &str, text: &str) -> Option<Eligible> {
    let fm = parse_frontmatter(text)?;
    if !matches!(
        fm.get("status"),
        Some(Yaml::String(status)) if status.trim().to_lowercase() == "active"
    ) {
        return None;
    }
    if opt_out(&fm) || FORGET_RE.is_match(text) || contains_secret(text) {
        return None;
    }

    let stale_at = fm.get("stale_after").and_then(parse_when);
    let trust = trust_tier(&fm);

    // GitMark indexes normalized LF text; policy decisions use the exact approved text.
    let normalized = text.contains("\r\n").then(|| text.replace("\r\n", "\n"));
    let (_, body, line_offset) = split_frontmatter(normalized.as_deref().unwrap_or(text));
    let title = match fm.get("title") {
        Some(value) if yaml_truthy(value) => py_str(value),
        _ => title_of(body, rel),
    };
    let description = {
        let value = fm
            .get("description")
            .filter(|value| yaml_truthy(value))
            .or_else(|| fm.get("summary").filter(|value| yaml_truthy(value)));
        value.map(py_str).unwrap_or_default()
    };
    let node_type = fm
        .get("node_type")
        .filter(|value| yaml_truthy(value))
        .or_else(|| fm.get("type").filter(|value| yaml_truthy(value)))
        .map(|value| py_str(value).trim().to_string())
        .unwrap_or_default();
    let tags = as_list(fm.get("tags")).into_iter().map(py_str).collect();
    let aliases = as_list(fm.get("aliases")).into_iter().map(py_str).collect();
    let stale = stale_at.is_some_and(|at| now_secs() >= at);

    Some(Eligible {
        document: Document {
            id: rel.to_string(),
            title,
            description,
            aliases,
            tags,
            node_type,
            stale,
            body: body.to_string(),
            line_offset,
        },
        trust,
        stale_at,
    })
}

fn parse_frontmatter(text: &str) -> Option<Mapping> {
    let (raw, _, _) = split_frontmatter(text);
    // serde_yaml rejects duplicate keys; merges and non-string keys fail below.
    // shortcut: no mini-YAML fallback; quasi-YAML frontmatter is ineligible, not guessed.
    let value: Yaml = serde_yaml::from_str(raw?).ok()?;
    validate_yaml(&value)?;
    match value {
        Yaml::Mapping(mapping) => Some(mapping),
        _ => None,
    }
}

/// Reject merge keys, non-string keys and tags instead of guessing their precedence.
fn validate_yaml(value: &Yaml) -> Option<()> {
    match value {
        Yaml::Mapping(mapping) => {
            for (key, value) in mapping {
                let Yaml::String(key) = key else {
                    return None;
                };
                if key == "<<" {
                    return None;
                }
                validate_yaml(value)?;
            }
            Some(())
        }
        Yaml::Sequence(items) => {
            for item in items {
                validate_yaml(item)?;
            }
            Some(())
        }
        Yaml::Tagged(_) => None,
        _ => Some(()),
    }
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str, usize) {
    if let Some(captures) = FRONTMATTER_RE.captures(text) {
        let whole = captures.get(0).expect("frontmatter group 0");
        let raw = captures.get(1).expect("frontmatter group 1").as_str();
        let body = &text[whole.end()..];
        let line_offset = whole.as_str().matches('\n').count();
        (Some(raw), body, line_offset)
    } else {
        (None, text.trim_start_matches('\u{FEFF}'), 0)
    }
}

fn opt_out(fm: &Mapping) -> bool {
    for key in OPT_OUT_KEYS {
        if fm.get(*key).is_some_and(truthy_marker) {
            return true;
        }
    }
    for key in OFF_KEYS {
        if fm.get(*key).is_some_and(falsy_marker) {
            return true;
        }
    }
    false
}

fn truthy_marker(value: &Yaml) -> bool {
    match value {
        Yaml::Bool(true) => true,
        Yaml::Number(number) => number.as_f64() == Some(1.0),
        Yaml::String(value) => matches!(
            value.trim().to_lowercase().as_str(),
            "true" | "yes" | "1" | "on"
        ),
        _ => false,
    }
}

fn falsy_marker(value: &Yaml) -> bool {
    match value {
        Yaml::Bool(false) => true,
        Yaml::Number(number) => number.as_f64() == Some(0.0),
        Yaml::String(value) => matches!(
            value.trim().to_lowercase().as_str(),
            "false" | "no" | "off" | "0"
        ),
        _ => false,
    }
}

fn contains_secret(text: &str) -> bool {
    for line in text.split('\n') {
        for pattern in SECRET_PATTERNS.iter() {
            if pattern.capture {
                for captures in pattern.re.captures_iter(line) {
                    if let Some(value) = captures.get(1) {
                        if !PLACEHOLDER_RE.is_match(value.as_str().trim()) {
                            return true;
                        }
                    }
                }
            } else {
                for found in pattern.re.find_iter(line) {
                    if !PLACEHOLDER_RE.is_match(found.as_str().trim()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn trust_tier(fm: &Mapping) -> String {
    let Some(verified) = fm.get("verified") else {
        return "unverified".to_string();
    };
    if !yaml_truthy(verified) {
        return "unverified".to_string();
    }
    let evidence: Vec<&Yaml> = match verified {
        Yaml::Sequence(items) => items.iter().collect(),
        other => vec![other],
    };
    for item in evidence {
        let by = match item {
            Yaml::Mapping(mapping) => mapping.get("by").map(py_str).unwrap_or_default(),
            other => py_str(other),
        };
        if by.starts_with("human:") {
            return "human".to_string();
        }
    }
    "machine".to_string()
}

fn as_list(value: Option<&Yaml>) -> Vec<&Yaml> {
    match value {
        None | Some(Yaml::Null) => Vec::new(),
        Some(Yaml::String(value)) if value.is_empty() => Vec::new(),
        Some(Yaml::Sequence(items)) => items
            .iter()
            .filter(|item| {
                !matches!(item, Yaml::Null)
                    && !matches!(item, Yaml::String(value) if value.is_empty())
            })
            .collect(),
        Some(other) => vec![other],
    }
}

fn yaml_truthy(value: &Yaml) -> bool {
    match value {
        Yaml::Null => false,
        Yaml::Bool(value) => *value,
        Yaml::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Yaml::String(value) => yaml11_bool(value).unwrap_or(!value.is_empty()),
        Yaml::Sequence(items) => !items.is_empty(),
        Yaml::Mapping(mapping) => !mapping.is_empty(),
        Yaml::Tagged(tagged) => yaml_truthy(&tagged.value),
    }
}

/// PyYAML 1.1 reads these plain scalars as booleans; serde_yaml keeps them as strings.
/// shortcut: scalar quoting is lost, so quoted "no"/"yes" are treated as booleans too.
fn yaml11_bool(value: &str) -> Option<bool> {
    match value {
        "yes" | "Yes" | "YES" | "on" | "On" | "ON" => Some(true),
        "no" | "No" | "NO" | "off" | "Off" | "OFF" => Some(false),
        _ => None,
    }
}

fn py_str(value: &Yaml) -> String {
    match value {
        Yaml::Null => "None".to_string(),
        Yaml::Bool(value) => {
            if *value {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Yaml::Number(number) => {
            if let Some(value) = number.as_i64() {
                value.to_string()
            } else if let Some(value) = number.as_u64() {
                value.to_string()
            } else {
                format!("{:?}", number.as_f64().unwrap_or(0.0))
            }
        }
        Yaml::String(value) => match yaml11_bool(value) {
            Some(true) => "True".to_string(),
            Some(false) => "False".to_string(),
            None => value.clone(),
        },
        Yaml::Sequence(_) | Yaml::Mapping(_) => py_repr(value),
        Yaml::Tagged(tagged) => py_str(&tagged.value),
    }
}

fn py_repr(value: &Yaml) -> String {
    match value {
        Yaml::String(value) => match yaml11_bool(value) {
            Some(true) => "True".to_string(),
            Some(false) => "False".to_string(),
            None => {
                let escaped = value
                    .replace('\\', "\\\\")
                    .replace('\'', "\\'")
                    .replace('\n', "\\n");
                format!("'{escaped}'")
            }
        },
        Yaml::Sequence(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Yaml::Mapping(mapping) => {
            let parts: Vec<String> = mapping
                .iter()
                .map(|(key, value)| format!("{}: {}", py_repr(key), py_repr(value)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        other => py_str(other),
    }
}

fn parse_when(value: &Yaml) -> Option<f64> {
    if !yaml_truthy(value) {
        return None;
    }
    let raw = py_str(value);
    let stamp = raw.trim().replace('Z', "+00:00");
    parse_iso(&stamp).or_else(|| {
        let head: String = stamp.chars().take(10).collect();
        parse_iso(&head)
    })
}

fn parse_iso(stamp: &str) -> Option<f64> {
    if stamp.is_empty() || !stamp.is_char_boundary(10.min(stamp.len())) {
        return None;
    }
    if stamp.len() == 10 {
        let date = chrono::NaiveDate::parse_from_str(stamp, "%Y-%m-%d").ok()?;
        return Some(date.and_hms_opt(0, 0, 0)?.and_utc().timestamp() as f64);
    }
    if stamp.len() < 10 {
        return None;
    }
    if chrono::NaiveDate::parse_from_str(&stamp[..10], "%Y-%m-%d").is_err() {
        return None;
    }
    if !matches!(stamp.as_bytes().get(10), Some(b'T' | b't' | b' ')) {
        return None;
    }
    let candidate = format!("{}T{}", &stamp[..10], &stamp[11..]);
    const FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M:%S%.f%:z",
    ];
    for format in FORMATS {
        if let Ok(value) = chrono::DateTime::parse_from_str(&candidate, format) {
            return Some(value.timestamp() as f64 + value.timestamp_subsec_nanos() as f64 / 1e9);
        }
        if let Ok(value) = chrono::NaiveDateTime::parse_from_str(&candidate, format) {
            let utc = value.and_utc();
            return Some(utc.timestamp() as f64 + utc.timestamp_subsec_nanos() as f64 / 1e9);
        }
    }
    None
}

fn title_of(body: &str, rel: &str) -> String {
    if let Some(captures) = H1_RE.captures(body) {
        let title: String = captures
            .get(1)
            .map(|value| value.as_str())
            .unwrap_or_default()
            .chars()
            .filter(|ch| *ch != '`' && *ch != '*')
            .collect();
        return title.trim().chars().take(90).collect();
    }
    rel.rsplit('/').next().unwrap_or(rel).to_string()
}

static FRONTMATTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\A\u{FEFF}?---[ \t]*\r?\n(.*?)\r?\n---[ \t]*(?:\r?\n|\z)")
        .expect("frontmatter regex")
});

static H1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#\s+(.+)$").expect("h1 regex"));

static FORGET_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:не\s+запоминать|do\s+not\s+remember|don[’']t\s+remember)")
        .expect("forget regex")
});

struct SecretPattern {
    re: Regex,
    capture: bool,
}

static SECRET_PATTERNS: LazyLock<Vec<SecretPattern>> = LazyLock::new(|| {
    let patterns = [
        (r"-----BEGIN [A-Z ]*PRIVATE KEY-----", false),
        (r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}", false),
        (r"\bgh[pousr]_[A-Za-z0-9]{30,}", false),
        (r"\bglpat-[A-Za-z0-9_-]{20,}", false),
        (r"\bxox[abprs]-[A-Za-z0-9-]{10,}", false),
        (r"\bAKIA[0-9A-Z]{16}\b", false),
        (r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{24,}", false),
        (
            r#"(?i)\b(?:password|passwd|secret|token|api[_-]?key)\s*[:=]\s*['"]?([^\s'"<>`]{8,})"#,
            true,
        ),
        (r"\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s:@]{4,}@", false),
    ];
    patterns
        .into_iter()
        .map(|(pattern, capture)| SecretPattern {
            re: Regex::new(pattern).expect("secret regex"),
            capture,
        })
        .collect()
});

static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:\$\{?[A-Z_]+\}?|<[^>]*>|x{4,}|\*{4,}|\.{3,}|your[_-].*|changeme|example.*|placeholder.*)$",
    )
    .expect("placeholder regex")
});

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Dir {
        path: PathBuf,
    }

    impl Dir {
        fn new(prefix: &str) -> Self {
            let base = fs::canonicalize(std::env::temp_dir()).expect("temp dir");
            loop {
                let name = format!(
                    "{prefix}{}-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed),
                    now_secs() as u64
                );
                let path = base.join(name);
                match fs::create_dir(&path) {
                    Ok(()) => {
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                            .expect("private dir");
                        return Self { path };
                    }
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

    fn sha(data: &[u8]) -> String {
        hex(data)
    }

    fn write(root: &Path, rel: &str, data: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, data).expect("write fixture");
    }

    fn files(entries: &[(&str, &[u8])]) -> JsonValue {
        let mut map = serde_json::Map::new();
        for (rel, data) in entries {
            map.insert((*rel).to_string(), JsonValue::String(sha(data)));
        }
        JsonValue::Object(map)
    }

    fn value(path: &Path) -> JsonValue {
        JsonValue::String(path.to_str().expect("utf8 path").to_string())
    }

    fn open(root: &Path, files: JsonValue, temp: &Path) -> Result<Corpus, Denied> {
        super::open(&value(root), &files, &value(temp))
    }

    #[test]
    fn approved_paths_are_posix_relative_and_visible() {
        assert!(approved_path("dir/note.md").is_some());
        assert!(approved_path("note.md").is_some());
        for rejected in [
            "/abs/note.md",
            "../note.md",
            "dir/../note.md",
            "dir/./note.md",
            "dir//note.md",
            "dir/note.MD",
            "dir/note.txt",
            ".hidden/note.md",
            "dir/.note.md",
            "dir\\note.md",
            "dir/\u{1}note.md",
        ] {
            assert!(approved_path(rejected).is_none(), "{rejected}");
        }
    }

    #[test]
    fn active_fixture_maps_metadata() {
        let eligible = analyze(
            "runbooks/active.md",
            include_str!("../tests/fixtures/active.md"),
        )
        .expect("eligible");
        assert_eq!(eligible.trust, "human");
        assert!(eligible.stale_at.is_some());
        let document = eligible.document;
        assert_eq!(document.id, "runbooks/active.md");
        assert_eq!(document.title, "Runbook: rotation");
        assert_eq!(document.description, "Rotate the saffron certificate");
        assert_eq!(document.aliases, vec!["renewal", "saffron card"]);
        assert_eq!(document.tags, vec!["ops"]);
        assert_eq!(document.node_type, "runbook");
        assert!(!document.stale);
        assert_eq!(document.line_offset, 13);
        assert!(document.body.starts_with("# Certificate rotation"));
        assert!(!document.body.contains("---"));
    }

    #[test]
    fn opt_out_forget_and_secret_fixtures_are_ineligible() {
        for (rel, text) in [
            (
                "opted-out.md",
                include_str!("../tests/fixtures/opted-out.md"),
            ),
            ("forget.md", include_str!("../tests/fixtures/forget.md")),
            ("secret.md", include_str!("../tests/fixtures/secret.md")),
            (
                "duplicate.md",
                include_str!("../tests/fixtures/duplicate-keys.md"),
            ),
        ] {
            assert!(analyze(rel, text).is_none(), "{rel}");
        }
    }

    #[test]
    fn secret_patterns_match_gitmark_and_skip_placeholders() {
        for text in [
            "-----BEGIN RSA PRIVATE KEY-----",
            "sk-proj-abcdefghijklmnopqrstuvwxyz",
            "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "glpat-abcdefghijklmnopqrstuv",
            "xoxb-1234567890-abcdefghij",
            "AKIAABCDEFGHIJKLMNOP",
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz.0123456789",
            "password: hunter2hunter2",
            "https://alice:hunter2@example.test/path",
        ] {
            assert!(contains_secret(text), "{text}");
        }
        for text in [
            "token: ${EXAMPLE_TOKEN}",
            "password: <redacted>",
            "api_key: xxxxxxxxxxxx",
            "secret: ...",
            "password: your-token-here",
            "password: changeme",
            "url: https://example.test/path",
        ] {
            assert!(!contains_secret(text), "{text}");
        }
    }

    #[test]
    fn placeholders_do_not_count_as_secrets() {
        let eligible = analyze(
            "config.md",
            include_str!("../tests/fixtures/placeholders.md"),
        )
        .expect("placeholders are not secrets");
        assert_eq!(eligible.trust, "unverified");
    }

    #[test]
    fn status_noindex_and_remember_variants_follow_gitmark() {
        for frontmatter in [
            "status: draft",
            "status: active\nnoindex: true",
            "status: active\nnoindex: 1",
            "status: active\nnoindex: yes",
            "status: active\ndo-not-remember: ON",
            "status: active\nindex: false",
            "status: active\nsearchable: 0",
            "status: active\nsearch: \"off\"",
            "status: active\nremember: no",
            "status: active\nmemory: 0",
            "title: No status",
        ] {
            let text = format!("---\n{frontmatter}\n---\n# Body\n");
            assert!(analyze("note.md", &text).is_none(), "{frontmatter}");
        }
        for frontmatter in [
            "status: active\nnoindex: false\nindex: true",
            "status: ACTIVE\nnoindex: 0\nremember: yes",
        ] {
            let text = format!("---\n{frontmatter}\n---\n# Body\n");
            assert!(analyze("note.md", &text).is_some(), "{frontmatter}");
        }
    }

    #[test]
    fn forget_matches_case_insensitively() {
        for phrase in [
            "НЕ ЗАПОМИНАТЬ это",
            "Do Not Remember this",
            "DON’T REMEMBER this",
            "don't remember this",
        ] {
            let text = format!("---\nstatus: active\n---\n# Body\n\n{phrase}");
            assert!(analyze("note.md", &text).is_none(), "{phrase}");
        }
    }

    #[test]
    fn duplicate_and_merge_keys_fail_closed() {
        for frontmatter in [
            "status: active\nstatus: archived",
            "status: active\n\"status\": archived",
            "status: active\nnoindex: false\n\"noindex\": true",
            "base: &base\n  status: active\ntitle: \"Merged\"\n<<: *base",
        ] {
            let text = format!("---\n{frontmatter}\n---\n# Body\n");
            assert!(analyze("note.md", &text).is_none(), "{frontmatter}");
        }
    }

    #[test]
    fn trust_tiers_match_gitmark() {
        let fm = |raw: &str| -> Mapping { serde_yaml::from_str(raw).expect("yaml") };
        assert_eq!(trust_tier(&fm("status: active")), "unverified");
        assert_eq!(trust_tier(&fm("verified: []")), "unverified");
        assert_eq!(trust_tier(&fm("verified: false")), "unverified");
        assert_eq!(trust_tier(&fm("verified: machine:ingest")), "machine");
        assert_eq!(
            trust_tier(&fm("verified:\n  - by: machine:ingest\n    at: 2026-01-01")),
            "machine"
        );
        assert_eq!(
            trust_tier(&fm(
                "verified:\n  - by: machine:ingest\n  - by: human:alice"
            )),
            "human"
        );
        assert_eq!(trust_tier(&fm("verified: {by: human:alice}")), "human");
    }

    #[test]
    fn stale_after_parses_like_python() {
        let fm = |raw: &str| -> Mapping { serde_yaml::from_str(raw).expect("yaml") };
        let at = |raw: &str| parse_when(fm(raw).get("stale_after").expect("value"));
        assert_eq!(at("stale_after: 2000-01-01"), Some(946684800.0));
        assert_eq!(at("stale_after: 2000-01-01T00:00:00Z"), Some(946684800.0));
        assert_eq!(
            at("stale_after: 2000-01-01 03:00:00+03:00"),
            Some(946684800.0)
        );
        assert_eq!(at("stale_after: 2099-01-01"), Some(4070908800.0));
        assert_eq!(at("stale_after: 0"), None);
        assert_eq!(at("stale_after: false"), None);
        assert_eq!(at("stale_after: tomorrow"), None);
        assert_eq!(at("stale_after: 2000-01-01 extra"), Some(946684800.0));
    }

    #[test]
    fn titles_fall_back_to_h1_and_filename() {
        let text = "---\nstatus: active\n---\n# `Bold` *Title* #\nBody";
        let document = analyze("dir/note.md", text).expect("eligible").document;
        assert_eq!(document.title, "Bold Title #");
        let text = "---\nstatus: active\n---\nNo heading";
        let document = analyze("dir/note.md", text).expect("eligible").document;
        assert_eq!(document.title, "note.md");
    }

    #[test]
    fn corpus_open_verifies_and_excludes_before_metadata_cache() {
        let root = Dir::new("kb-root-");
        let temp = Dir::new("brain-kb-");
        let active = include_str!("../tests/fixtures/active.md").as_bytes();
        let opted = include_str!("../tests/fixtures/opted-out.md").as_bytes();
        let vendor = b"---\nstatus: active\n---\n# Vendor\n\nvendor-only text\n".to_vec();
        write(&root.path, "runbooks/active.md", active);
        write(&root.path, "runbooks/opted-out.md", opted);
        write(&root.path, "vendor/skipped.md", &vendor);
        let approved = files(&[
            ("runbooks/active.md", active),
            ("runbooks/opted-out.md", opted),
            ("vendor/skipped.md", &vendor),
        ]);
        let corpus = open(&root.path, approved, &temp.path).expect("open");
        assert!(corpus.contains("runbooks/active.md"));
        assert!(!corpus.contains("runbooks/opted-out.md"));
        assert!(corpus.contains("vendor/skipped.md"));
        assert_eq!(corpus.documents().len(), 1);
        assert!(corpus
            .documents()
            .iter()
            .all(|document| document.id == "runbooks/active.md"));
        assert_eq!(
            corpus.entry("runbooks/active.md").expect("entry").revision,
            sha(active)
        );
        assert_eq!(
            corpus.generation(),
            "99cc6e2029f7297e76964a2af9d961a9cc16abd6a286059ebaf45fa1115758c4"
        );
        assert_eq!(
            corpus.read_verified("runbooks/active.md").expect("read"),
            String::from_utf8_lossy(active).into_owned()
        );
        assert!(corpus.entry("runbooks/opted-out.md").is_none());
        assert_eq!(corpus.documents()[0].title, "Runbook: rotation");
        assert_eq!(corpus.temp_arg(), temp.path.to_str().expect("utf8"));
    }

    #[test]
    fn corpus_open_rejects_symlinks_missing_bytes_and_bad_hashes() {
        let root = Dir::new("kb-root-");
        let temp = Dir::new("brain-kb-");
        write(&root.path, "note.md", b"---\nstatus: active\n---\n# Note\n");
        let digest = sha(b"---\nstatus: active\n---\n# Note\n");
        assert!(open(
            &root.path,
            files(&[("note.md", b"other".as_slice())]),
            &temp.path
        )
        .is_err());

        let empty_temp = Dir::new("brain-kb-");
        assert!(open(
            &root.path,
            JsonValue::Object(serde_json::Map::new()),
            &empty_temp.path
        )
        .is_ok());

        let linked_root = Dir::new("kb-linked-");
        symlink(&root.path, linked_root.path.join("root")).expect("root symlink");
        assert!(open(&linked_root.path.join("root"), files(&[]), &temp.path).is_err());

        let ancestor = Dir::new("kb-ancestor-");
        fs::create_dir(root.path.join("child")).expect("child dir");
        symlink(&root.path, ancestor.path.join("link")).expect("ancestor symlink");
        assert!(open(
            &ancestor.path.join("link").join("child"),
            files(&[]),
            &temp.path
        )
        .is_err());
        let slashed = format!("{}/", linked_root.path.join("root").display());
        assert!(super::open(&JsonValue::String(slashed), &files(&[]), &value(&temp.path)).is_err());
        let root_slashed = format!("{}/", root.path.display());
        let slash_temp = Dir::new("brain-kb-");
        assert!(super::open(
            &JsonValue::String(root_slashed),
            &files(&[]),
            &value(&slash_temp.path)
        )
        .is_ok());

        symlink(root.path.join("note.md"), root.path.join("linked.md")).expect("file symlink");
        let mut symlinked = serde_json::Map::new();
        symlinked.insert("linked.md".to_string(), JsonValue::String(digest));
        assert!(open(&root.path, JsonValue::Object(symlinked), &temp.path).is_err());

        let outside = Dir::new("kb-outside-");
        write(
            &outside.path,
            "note.md",
            b"---\nstatus: active\n---\n# Note\n",
        );
        symlink(&outside.path, root.path.join("sub")).expect("parent symlink");
        assert!(open(
            &root.path,
            files(&[("sub/note.md", b"---\nstatus: active\n---\n# Note\n")]),
            &temp.path
        )
        .is_err());

        let temp_bad = Dir::new("brain-kb-");
        fs::set_permissions(&temp_bad.path, fs::Permissions::from_mode(0o755)).expect("chmod");
        assert!(open(
            &root.path,
            files(&[("note.md", b"---\nstatus: active\n---\n# Note\n")]),
            &temp_bad.path
        )
        .is_err());

        let inside = root.path.join("brain-kb-inside");
        fs::create_dir(&inside).expect("inside temp");
        fs::set_permissions(&inside, fs::Permissions::from_mode(0o700)).expect("chmod");
        assert!(open(&root.path, files(&[]), &inside).is_err());
    }

    #[test]
    fn reads_never_follow_a_replaced_parent_symlink() {
        let root = Dir::new("kb-root-");
        let temp = Dir::new("brain-kb-");
        let text = b"---\nstatus: active\n---\n# Note\n\nsaffron\n";
        write(&root.path, "sub/note.md", text);
        let approved = files(&[("sub/note.md", text)]);
        let corpus = open(&root.path, approved, &temp.path).expect("open");
        corpus.verify_all().expect("initial verify");
        corpus.read_verified("sub/note.md").expect("initial read");

        fs::rename(root.path.join("sub"), root.path.join("sub-real")).expect("rename");
        symlink(root.path.join("sub-real"), root.path.join("sub")).expect("parent symlink");
        assert!(corpus.verify_all().is_err());
        assert!(corpus.read_verified("sub/note.md").is_err());
    }

    #[test]
    fn renamed_or_replaced_root_is_rejected() {
        let root = Dir::new("kb-root-");
        let temp = Dir::new("brain-kb-");
        let text = b"---\nstatus: active\n---\n# Note\n\nsaffron\n";
        write(&root.path, "note.md", text);
        let corpus = open(&root.path, files(&[("note.md", text)]), &temp.path).expect("open");
        corpus.verify_all().expect("initial verify");
        corpus.read_verified("note.md").expect("initial read");

        let name = root.path.file_name().expect("name").to_string_lossy();
        let moved = root.path.with_file_name(format!("{name}-moved"));
        fs::rename(&root.path, &moved).expect("rename root");
        fs::create_dir(&root.path).expect("recreate root");
        write(&root.path, "note.md", text);

        // Same approved bytes and same path, but a different directory inode.
        assert!(corpus.verify_root().is_err());
        assert!(corpus.verify_all().is_err());
        assert!(corpus.read_verified("note.md").is_err());

        fs::remove_dir_all(&moved).expect("remove moved root");
    }

    #[test]
    fn generation_matches_python_digest_format() {
        let entries = BTreeMap::from([
            (
                "a.md".to_string(),
                Entry {
                    revision: "0".repeat(64),
                    trust: "unverified".to_string(),
                    stale_at: None,
                },
            ),
            (
                "b/c.md".to_string(),
                Entry {
                    revision: "f".repeat(64),
                    trust: "machine".to_string(),
                    stale_at: Some(0.0),
                },
            ),
        ]);
        let mut hasher = Sha256::new();
        hasher.update(b"a.md\0");
        hasher.update("0".repeat(64).as_bytes());
        hasher.update(b"\n");
        hasher.update(b"b/c.md\0");
        hasher.update("f".repeat(64).as_bytes());
        hasher.update(b"\n");
        assert_eq!(generation(&entries), format!("{:x}", hasher.finalize()));
    }
}
