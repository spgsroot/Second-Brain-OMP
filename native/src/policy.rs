//! GitMark 0.3.1 discovery and file access: safe paths, exact bytes, metadata.
//!
//! Access is not approval-based: every readable Markdown file is discoverable and readable.
//! Policy here keeps only real path correctness (no traversal, no symlink components, pinned
//! root identity) and parses optional frontmatter as metadata. Search never depends on a
//! revision hash; SHA-256 only names the exact bytes.

use std::collections::{BTreeMap, HashSet};
#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::Read;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;

use crate::metadata::{self, as_list, py_str, truthy as yaml_truthy, Value as MetaValue};
use crate::model::Document;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyErrorKind {
    InvalidPath,
    NotFound,
    InvalidUtf8,
    RootChanged,
    Io,
}

#[derive(Debug)]
pub struct PolicyError {
    kind: PolicyErrorKind,
    message: String,
}

impl PolicyError {
    fn new(kind: PolicyErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn kind(&self) -> PolicyErrorKind {
        self.kind
    }
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PolicyError {}

impl From<std::io::Error> for PolicyError {
    fn from(error: std::io::Error) -> Self {
        PolicyError::new(PolicyErrorKind::Io, error.to_string())
    }
}

fn not_found(message: impl Into<String>) -> PolicyError {
    PolicyError::new(PolicyErrorKind::NotFound, message)
}

fn invalid_path(message: impl Into<String>) -> PolicyError {
    PolicyError::new(PolicyErrorKind::InvalidPath, message)
}

pub struct Reading {
    pub id: String,
    pub revision: String,
    pub text: String,
}

pub struct Scan {
    pub docs: Vec<Scanned>,
    pub skipped: Vec<Skipped>,
}

pub struct Skipped {
    pub id: String,
    pub reason: &'static str,
}

pub struct Scanned {
    pub id: String,
    pub path: String,
    pub revision: String,
    pub mtime_ns: i64,
    pub inode: u64,
    pub file_size: u64,
    pub content: Option<ScannedContent>,
}

pub struct ScannedContent {
    pub text: String,
    pub document: Document,
    pub trust: String,
    pub status: String,
    pub service: Vec<String>,
    pub updated: String,
    pub stale_at: Option<f64>,
    pub typed_links: Vec<(String, String)>,
    pub indexed_bytes: usize,
    pub diagnostic: Option<String>,
}

pub struct FileMeta {
    pub id: String,
    pub path: String,
    pub mtime_ns: i64,
    pub inode: u64,
    pub file_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    pub dst: String,
    pub link_type: String,
    pub kind: &'static str,
}

struct Analyzed {
    document: Document,
    trust: String,
    status: String,
    service: Vec<String>,
    updated: String,
    stale_at: Option<f64>,
    typed_links: Vec<(String, String)>,
    indexed_bytes: usize,
    diagnostic: Option<String>,
}

pub struct Root {
    #[cfg(unix)]
    root_fd: OwnedFd,
    root_path: PathBuf,
    #[cfg(unix)]
    root_dev: libc::dev_t,
    #[cfg(unix)]
    root_ino: libc::ino_t,
    #[cfg(windows)]
    root_vol: u32,
    #[cfg(windows)]
    root_index: u64,
}

impl Root {
    pub fn open(path: &Path) -> Result<Self, PolicyError> {
        if !path.is_absolute() {
            return Err(invalid_path("root must be absolute"));
        }
        // A trailing slash makes lstat follow the final symlink; components() drops it.
        let given = crate::strip_verbatim(path.components().as_path().to_path_buf());
        if fs::symlink_metadata(&given)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(true)
        {
            return Err(not_found("root is missing or a symlink"));
        }
        let real =
            crate::canonical_path(&given).map_err(|_| not_found("root cannot be canonicalized"))?;
        if !real.is_dir() || real != given {
            return Err(invalid_path("root must be a canonical directory"));
        }
        #[cfg(unix)]
        {
            let root_fd = open_root(&real)?;
            let (root_dev, root_ino) = fd_identity(root_fd.as_raw_fd())?;
            Ok(Self {
                root_fd,
                root_path: real,
                root_dev,
                root_ino,
            })
        }
        #[cfg(windows)]
        {
            let (root_vol, root_index) = win_path_identity(&real, true)?;
            Ok(Self {
                root_path: real,
                root_vol,
                root_index,
            })
        }
    }

    pub fn path(&self) -> &Path {
        &self.root_path
    }

    /// The by-path root must still be the directory pinned at open.
    pub fn verify(&self) -> Result<(), PolicyError> {
        let current = crate::canonical_path(&self.root_path)
            .map_err(|_| PolicyError::new(PolicyErrorKind::RootChanged, "root disappeared"))?;
        if current != self.root_path {
            return Err(PolicyError::new(
                PolicyErrorKind::RootChanged,
                "root path changed",
            ));
        }
        #[cfg(unix)]
        {
            let fd = open_root(&self.root_path)?;
            let (dev, ino) = fd_identity(fd.as_raw_fd())?;
            if dev != self.root_dev || ino != self.root_ino {
                return Err(PolicyError::new(
                    PolicyErrorKind::RootChanged,
                    "root identity changed",
                ));
            }
        }
        #[cfg(windows)]
        {
            if fs::symlink_metadata(&self.root_path)
                .map(|m| m.file_type().is_symlink() || !m.is_dir())
                .unwrap_or(true)
            {
                return Err(PolicyError::new(
                    PolicyErrorKind::RootChanged,
                    "root identity changed",
                ));
            }
            let (vol, index) = win_path_identity(&self.root_path, true).map_err(|_| {
                PolicyError::new(PolicyErrorKind::RootChanged, "root identity changed")
            })?;
            if vol != self.root_vol || index != self.root_index {
                return Err(PolicyError::new(
                    PolicyErrorKind::RootChanged,
                    "root identity changed",
                ));
            }
        }
        Ok(())
    }

    /// Read one Markdown source by its normalized id. Missing index entries never deny a read.
    pub fn read_file(&self, id: &str) -> Result<Reading, PolicyError> {
        self.verify()?;
        let rel = relative_path(id).ok_or_else(|| invalid_path("invalid Markdown path"))?;
        let mut file = self.open_existing(rel)?;
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        let revision = hex(&data);
        let text = String::from_utf8(data)
            .map_err(|_| PolicyError::new(PolicyErrorKind::InvalidUtf8, "file is not UTF-8"))?;
        self.verify()?;
        Ok(Reading {
            id: nfc(id),
            revision,
            text,
        })
    }

    /// Read and hash every discoverable Markdown file. A known identical revision skips
    /// decoding and metadata parsing; bytes are still hashed so same-size edits are caught.
    pub fn scan(&self, known: &BTreeMap<String, String>) -> Result<Scan, PolicyError> {
        self.verify()?;
        let mut docs: BTreeMap<String, Scanned> = BTreeMap::new();
        let mut skipped: Vec<Skipped> = Vec::new();
        let mut buffer: Vec<u8> = Vec::new();
        for rel in self.discover()? {
            let mut file = match self.open_existing(&rel) {
                Ok(file) => file,
                Err(error) if error.kind() == PolicyErrorKind::NotFound => {
                    skipped.push(Skipped {
                        id: nfc(&rel),
                        reason: "missing",
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            buffer.clear();
            file.read_to_end(&mut buffer)?;
            let revision = hex(&buffer);
            let meta = file.metadata()?;
            let id = nfc(&rel);
            let mtime_ns = mtime_ns(&meta);
            let inode = file_inode(&file, &meta);
            let file_size = meta.len();
            if known.get(&id) == Some(&revision) {
                docs.insert(
                    id.clone(),
                    Scanned {
                        id,
                        path: rel,
                        revision,
                        mtime_ns,
                        inode,
                        file_size,
                        content: None,
                    },
                );
                continue;
            }
            let text = match String::from_utf8(std::mem::take(&mut buffer)) {
                Ok(text) => text,
                Err(_) => {
                    skipped.push(Skipped {
                        id,
                        reason: "invalid_utf8",
                    });
                    continue;
                }
            };
            let analyzed = analyze(&rel, &text);
            docs.insert(
                id.clone(),
                Scanned {
                    id,
                    path: rel,
                    revision,
                    mtime_ns,
                    inode,
                    file_size,
                    content: Some(ScannedContent {
                        text,
                        document: analyzed.document,
                        trust: analyzed.trust,
                        status: analyzed.status,
                        service: analyzed.service,
                        updated: analyzed.updated,
                        stale_at: analyzed.stale_at,
                        typed_links: analyzed.typed_links,
                        indexed_bytes: analyzed.indexed_bytes,
                        diagnostic: analyzed.diagnostic,
                    }),
                },
            );
        }
        self.verify()?;
        skipped.sort_by(|a, b| a.id.cmp(&b.id).then(a.reason.cmp(b.reason)));
        Ok(Scan {
            docs: docs.into_values().collect(),
            skipped,
        })
    }

    /// Cheap external-change detection: path metadata only, no file contents or hashes.
    pub fn scan_metadata(&self) -> Result<Vec<FileMeta>, PolicyError> {
        self.verify()?;
        let mut out: BTreeMap<String, FileMeta> = BTreeMap::new();
        for rel in self.discover()? {
            let file = match self.open_existing(&rel) {
                Ok(file) => file,
                Err(error) if error.kind() == PolicyErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let meta = file.metadata()?;
            let id = nfc(&rel);
            out.insert(
                id.clone(),
                FileMeta {
                    id,
                    path: rel,
                    mtime_ns: mtime_ns(&meta),
                    inode: file_inode(&file, &meta),
                    file_size: meta.len(),
                },
            );
        }
        self.verify()?;
        Ok(out.into_values().collect())
    }

    /// Current visible Markdown ids (NFC), without reading file contents.
    pub fn visible_ids(&self) -> Result<HashSet<String>, PolicyError> {
        self.verify()?;
        let mut ids = HashSet::new();
        for rel in self.discover()? {
            match fs::symlink_metadata(self.root_path.join(&rel)) {
                Ok(metadata) if metadata.is_file() => {
                    ids.insert(nfc(&rel));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(ids)
    }

    /// Read and hash only the requested paths; unchanged revisions skip decoding/metadata.
    /// Visibility (git/.gitmarkignore) is the caller's responsibility.
    pub fn scan_paths(
        &self,
        paths: &[String],
        known: &BTreeMap<String, String>,
    ) -> Result<Scan, PolicyError> {
        self.verify()?;
        let mut docs: BTreeMap<String, Scanned> = BTreeMap::new();
        let mut skipped: Vec<Skipped> = Vec::new();
        let mut buffer: Vec<u8> = Vec::new();
        for rel in paths {
            if !indexable_path(rel) {
                skipped.push(Skipped {
                    id: nfc(rel),
                    reason: "invalid_path",
                });
                continue;
            }
            let mut file = match self.open_existing(rel) {
                Ok(file) => file,
                Err(error) if error.kind() == PolicyErrorKind::NotFound => {
                    skipped.push(Skipped {
                        id: nfc(rel),
                        reason: "missing",
                    });
                    continue;
                }
                Err(error) => return Err(error),
            };
            buffer.clear();
            file.read_to_end(&mut buffer)?;
            let revision = hex(&buffer);
            let meta = file.metadata()?;
            let id = nfc(rel);
            let mtime_ns = mtime_ns(&meta);
            let inode = file_inode(&file, &meta);
            let file_size = meta.len();
            if known.get(&id) == Some(&revision) {
                docs.insert(
                    id.clone(),
                    Scanned {
                        id,
                        path: rel.clone(),
                        revision,
                        mtime_ns,
                        inode,
                        file_size,
                        content: None,
                    },
                );
                continue;
            }
            let text = match String::from_utf8(std::mem::take(&mut buffer)) {
                Ok(text) => text,
                Err(_) => {
                    skipped.push(Skipped {
                        id,
                        reason: "invalid_utf8",
                    });
                    continue;
                }
            };
            let analyzed = analyze(rel, &text);
            docs.insert(
                id.clone(),
                Scanned {
                    id,
                    path: rel.clone(),
                    revision,
                    mtime_ns,
                    inode,
                    file_size,
                    content: Some(ScannedContent {
                        text,
                        document: analyzed.document,
                        trust: analyzed.trust,
                        status: analyzed.status,
                        service: analyzed.service,
                        updated: analyzed.updated,
                        stale_at: analyzed.stale_at,
                        typed_links: analyzed.typed_links,
                        indexed_bytes: analyzed.indexed_bytes,
                        diagnostic: analyzed.diagnostic,
                    }),
                },
            );
        }
        self.verify()?;
        skipped.sort_by(|a, b| a.id.cmp(&b.id).then(a.reason.cmp(b.reason)));
        Ok(Scan {
            docs: docs.into_values().collect(),
            skipped,
        })
    }

    /// GitMark discovery: git's visible `*.md` in a repository, otherwise a secure walk;
    /// both then drop EXCLUDE_DIRS path parts and `.gitmarkignore` prefixes.
    fn discover(&self) -> Result<Vec<String>, PolicyError> {
        let mut rels = match self.git_files() {
            Some(rels) => rels,
            None => self.walk_relatives()?,
        };
        let skip = ignored_prefixes(&self.root_path)?;
        rels.retain(|rel| {
            if !indexable_path(rel) {
                return false;
            }
            !skip
                .iter()
                .any(|prefix| rel == prefix || rel.starts_with(&format!("{prefix}/")))
        });
        rels.sort();
        rels.dedup();
        Ok(rels)
    }

    fn git_files(&self) -> Option<Vec<String>> {
        if std::env::var_os("GITMARK_NO_GIT").is_some_and(|value| !value.is_empty()) {
            return None;
        }
        // Avoid spawning git for ordinary non-repository roots. A KB root may sit inside
        // a repository, so probe ancestors instead of only the root itself.
        if !self
            .root_path
            .ancestors()
            .any(|ancestor| ancestor.join(".git").exists())
        {
            return None;
        }
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.root_path)
            .args(["ls-files", "-co", "--exclude-standard", "-z", "--", "*.md"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let decoded = String::from_utf8_lossy(&output.stdout);
        Some(
            decoded
                .split('\0')
                .filter(|rel| !rel.is_empty())
                .map(str::to_string)
                .collect(),
        )
    }

    fn walk_relatives(&self) -> Result<Vec<String>, PolicyError> {
        let mut out = Vec::new();
        #[cfg(unix)]
        self.collect_dir(self.root_fd.as_raw_fd(), "", &mut out)?;
        #[cfg(windows)]
        self.collect_dir_win(&self.root_path, "", &mut out)?;
        Ok(out)
    }

    #[cfg(unix)]
    fn collect_dir(
        &self,
        dir_fd: RawFd,
        rel_dir: &str,
        out: &mut Vec<String>,
    ) -> Result<(), PolicyError> {
        for name_bytes in list_dir(dir_fd)? {
            let Ok(name) = std::str::from_utf8(&name_bytes) else {
                continue;
            };
            if name == "." || name == ".." || !valid_component(name) {
                continue;
            }
            let cname = CString::new(name).map_err(|_| invalid_path("NUL in file name"))?;
            let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
            if unsafe {
                libc::fstatat(
                    dir_fd,
                    cname.as_ptr(),
                    stat.as_mut_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            } != 0
            {
                let error = std::io::Error::last_os_error();
                if error.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                return Err(error.into());
            }
            let stat = unsafe { stat.assume_init() };
            let mode = stat.st_mode & libc::S_IFMT;
            let rel = if rel_dir.is_empty() {
                name.to_string()
            } else {
                format!("{rel_dir}/{name}")
            };
            if mode == libc::S_IFDIR {
                if EXCLUDE_DIRS.contains(&name) {
                    continue;
                }
                let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC;
                let fd = unsafe { libc::openat(dir_fd, cname.as_ptr(), flags, 0) };
                if fd < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::NotFound
                        || error.raw_os_error() == Some(libc::ELOOP)
                    {
                        continue;
                    }
                    return Err(error.into());
                }
                let file = unsafe { File::from_raw_fd(fd) };
                self.collect_dir(file.as_raw_fd(), &rel, out)?;
            } else if mode == libc::S_IFREG && name.ends_with(".md") {
                out.push(rel);
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    fn collect_dir_win(
        &self,
        dir_path: &Path,
        rel_dir: &str,
        out: &mut Vec<String>,
    ) -> Result<(), PolicyError> {
        let mut entries: Vec<(String, PathBuf)> = Vec::new();
        for entry in fs::read_dir(dir_path)? {
            let entry = match entry {
                Ok(e) => e,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if name == "." || name == ".." || !valid_component(&name) {
                continue;
            }
            entries.push((name, entry.path()));
        }
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in entries {
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if is_reparse_or_symlink(&meta) {
                continue;
            }
            let rel = if rel_dir.is_empty() {
                name.clone()
            } else {
                format!("{rel_dir}/{name}")
            };
            if meta.is_dir() {
                if EXCLUDE_DIRS.contains(&name.as_str()) {
                    continue;
                }
                self.collect_dir_win(&path, &rel, out)?;
            } else if meta.is_file() && name.ends_with(".md") {
                out.push(rel);
            }
        }
        Ok(())
    }

    fn open_existing(&self, rel: &str) -> Result<File, PolicyError> {
        #[cfg(unix)]
        {
            match open_relative(self.root_fd.as_raw_fd(), rel) {
                Ok(file) => return Ok(file),
                Err(error) if error.kind() == PolicyErrorKind::Io => return Err(error),
                Err(_) => {}
            }
            // macOS stores NFD names while ids are NFC. Resolve components by normalized name.
            let Some(actual) = self.resolve_nfc(rel) else {
                return Err(not_found("file does not exist"));
            };
            open_relative(self.root_fd.as_raw_fd(), &actual)
        }
        #[cfg(windows)]
        {
            match open_relative_win(&self.root_path, rel) {
                Ok(file) => return Ok(file),
                Err(error) if error.kind() == PolicyErrorKind::Io => return Err(error),
                Err(_) => {}
            }
            let Some(actual) = self.resolve_nfc(rel) else {
                return Err(not_found("file does not exist"));
            };
            open_relative_win(&self.root_path, &actual)
        }
    }

    fn resolve_nfc(&self, rel: &str) -> Option<String> {
        let mut current = self.root_path.clone();
        let mut actual = String::new();
        for part in rel.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return None;
            }
            let want = nfc(part);
            let mut names: Vec<String> = fs::read_dir(&current)
                .ok()?
                .filter_map(|entry| entry.ok()?.file_name().to_str().map(str::to_string))
                .collect();
            names.sort();
            let name = names.into_iter().find(|name| nfc(name) == want)?;
            current.push(&name);
            if !actual.is_empty() {
                actual.push('/');
            }
            actual.push_str(&name);
        }
        Some(actual)
    }
}

fn ignored_prefixes(root: &Path) -> Result<Vec<String>, PolicyError> {
    match fs::read_to_string(root.join(".gitmarkignore")) {
        Ok(text) => Ok(text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| line.trim_matches('/').to_string())
            .filter(|line| !line.is_empty())
            .collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

pub fn nfc(value: &str) -> String {
    if value.is_ascii() {
        value.to_string()
    } else {
        value.nfc().collect()
    }
}

/// Whether a relative path lies under a GitMark-excluded directory.
pub fn excluded_path(value: &str) -> bool {
    value.split('/').any(|part| EXCLUDE_DIRS.contains(&part))
}

/// Whether discovery/refresh may index this relative path.
pub fn indexable_path(value: &str) -> bool {
    relative_path(value).is_some() && !excluded_path(value)
}

/// GitMark's readable relative Markdown path: traversal-free, POSIX separators only.
pub fn relative_path(value: &str) -> Option<&str> {
    if !value.ends_with(".md") {
        return None;
    }
    if value.starts_with('/') || value.contains('\\') || value.chars().any(|ch| (ch as u32) < 32) {
        return None;
    }
    for part in value.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return None;
        }
    }
    Some(value)
}

fn valid_component(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('\\')
        && !name.chars().any(|ch| (ch as u32) < 32)
}

#[cfg(unix)]
fn list_dir(dir_fd: RawFd) -> Result<Vec<Vec<u8>>, PolicyError> {
    let owned = dup_fd(dir_fd)?;
    let raw = owned.as_raw_fd();
    std::mem::forget(owned);
    let dir = unsafe { libc::fdopendir(raw) };
    if dir.is_null() {
        let error = std::io::Error::last_os_error();
        unsafe {
            libc::close(raw);
        }
        return Err(error.into());
    }
    // dup() shares the directory offset; rewind so repeated scans see entries again.
    unsafe {
        libc::rewinddir(dir);
    }
    let mut names = Vec::new();
    loop {
        let entry = unsafe { libc::readdir(dir) };
        if entry.is_null() {
            break;
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        names.push(name.to_bytes().to_vec());
    }
    let closed = unsafe { libc::closedir(dir) };
    if closed != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    names.sort();
    Ok(names)
}

#[cfg(unix)]
fn open_root(path: &Path) -> Result<OwnedFd, PolicyError> {
    let name =
        CString::new(path.as_os_str().as_bytes()).map_err(|_| invalid_path("NUL in root path"))?;
    let fd = unsafe {
        libc::open(
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn fd_identity(fd: RawFd) -> Result<(libc::dev_t, libc::ino_t), PolicyError> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let stat = unsafe { stat.assume_init() };
    if stat.st_mode & libc::S_IFMT != libc::S_IFDIR {
        return Err(invalid_path("root is not a directory"));
    }
    Ok((stat.st_dev, stat.st_ino))
}

#[cfg(unix)]
fn dup_fd(fd: RawFd) -> Result<OwnedFd, PolicyError> {
    let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if copy < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(copy) })
}

#[cfg(unix)]
fn open_relative(root_fd: RawFd, rel: &str) -> Result<File, PolicyError> {
    let mut dir = dup_fd(root_fd)?;
    let mut parts = rel.split('/').peekable();
    let mut part = parts.next().ok_or_else(|| invalid_path("empty path"))?;
    loop {
        let last = parts.peek().is_none();
        let name = CString::new(part).map_err(|_| invalid_path("NUL in path"))?;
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
            let error = std::io::Error::last_os_error();
            let code = error.raw_os_error();
            return Err(
                if error.kind() == std::io::ErrorKind::NotFound
                    || code == Some(libc::ELOOP)
                    || code == Some(libc::ENOTDIR)
                {
                    not_found("file does not exist or is a symlink")
                } else {
                    error.into()
                },
            );
        }
        if last {
            let file = unsafe { File::from_raw_fd(fd) };
            if !file.metadata()?.file_type().is_file() {
                return Err(not_found("path is not a regular file"));
            }
            return Ok(file);
        }
        dir = unsafe { OwnedFd::from_raw_fd(fd) };
        part = parts.next().ok_or_else(|| invalid_path("empty path"))?;
    }
}

#[cfg(windows)]
fn is_reparse_or_symlink(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    meta.file_type().is_symlink() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(windows)]
fn open_relative_win(root_path: &Path, rel: &str) -> Result<File, PolicyError> {
    let mut current = root_path.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if part.is_empty() || part == "." || part == ".." || part.contains('\\') {
            return Err(invalid_path("invalid path component"));
        }
        current.push(part);
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(not_found("file does not exist"));
            }
            Err(error) => return Err(error.into()),
        };
        if is_reparse_or_symlink(&meta) {
            return Err(not_found("file does not exist or is a symlink"));
        }
        let last = parts.peek().is_none();
        if last {
            if !meta.is_file() {
                return Err(not_found("path is not a regular file"));
            }
            let real =
                crate::canonical_path(&current).map_err(|_| not_found("file disappeared"))?;
            if !real.starts_with(root_path) || real == root_path {
                return Err(not_found("path escapes root"));
            }
            let file = File::open(&real).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    not_found("file does not exist")
                } else {
                    error.into()
                }
            })?;
            if !file.metadata()?.file_type().is_file() {
                return Err(not_found("path is not a regular file"));
            }
            return Ok(file);
        } else if !meta.is_dir() {
            return Err(not_found("parent component is not a directory"));
        }
    }
    Err(invalid_path("empty path"))
}

#[cfg(windows)]
mod win_id {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;

    #[repr(C)]
    struct FileTime {
        low: u32,
        high: u32,
    }

    #[repr(C)]
    struct ByHandleFileInformation {
        file_attributes: u32,
        creation_time: FileTime,
        last_access_time: FileTime,
        last_write_time: FileTime,
        volume_serial_number: u32,
        file_size_high: u32,
        file_size_low: u32,
        number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
        fn GetFileInformationByHandle(
            h_file: *mut c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
    const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

    pub fn handle_identity(handle: *mut c_void) -> std::io::Result<(u32, u64, u32)> {
        let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
        if unsafe { GetFileInformationByHandle(handle, info.as_mut_ptr()) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let info = unsafe { info.assume_init() };
        let index = ((info.file_index_high as u64) << 32) | (info.file_index_low as u64);
        Ok((info.volume_serial_number, index, info.file_attributes))
    }

    pub fn file_index(file: &std::fs::File) -> u64 {
        handle_identity(file.as_raw_handle())
            .map(|(_, index, _)| index)
            .unwrap_or(0)
    }

    pub fn path_identity(path: &Path, require_dir: bool) -> std::io::Result<(u32, u64)> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                0,
                FILE_SHARE_ALL,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let result = handle_identity(handle);
        unsafe {
            CloseHandle(handle);
        }
        let (vol, index, attrs) = result?;
        if require_dir && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "root is not a directory",
            ));
        }
        Ok((vol, index))
    }
}

#[cfg(windows)]
fn win_path_identity(path: &Path, require_dir: bool) -> Result<(u32, u64), PolicyError> {
    win_id::path_identity(path, require_dir).map_err(Into::into)
}

fn file_inode(file: &File, meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        let _ = file;
        meta.ino()
    }
    #[cfg(windows)]
    {
        let _ = meta;
        win_id::file_index(file)
    }
}

fn hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn mtime_ns(meta: &fs::Metadata) -> i64 {
    #[cfg(unix)]
    {
        meta.mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec())
    }
    #[cfg(not(unix))]
    {
        meta.modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .and_then(|duration| i64::try_from(duration.as_nanos()).ok())
            .unwrap_or(0)
    }
}

pub(crate) fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(feature = "semantic")]
pub(crate) fn may_encode(text: &str) -> bool {
    let normalized = text.replace("\r\n", "\n");
    if let Some(raw) = split_frontmatter(&normalized).0 {
        let (fm, diagnostic) = parse_frontmatter_metadata(raw);
        if diagnostic.is_some()
            || opt_out(&fm)
            || fm
                .get("stale_after")
                .and_then(parse_when)
                .is_some_and(|at| now_secs() >= at)
        {
            return false;
        }
    }
    !text.trim().is_empty()
        && !crate::host::sensitive(text)
        && !crate::host::opt_out(text)
        && !requests_forget(text)
        && !contains_secret(text)
}

pub(crate) fn stale(text: &str) -> bool {
    let normalized = text.contains("\r\n").then(|| text.replace("\r\n", "\n"));
    split_frontmatter(normalized.as_deref().unwrap_or(text))
        .0
        .and_then(|raw| {
            parse_frontmatter_metadata(raw)
                .0
                .get("stale_after")
                .and_then(parse_when)
        })
        .is_some_and(|at| now_secs() >= at)
}

fn analyze(rel: &str, text: &str) -> Analyzed {
    let normalized = text.contains("\r\n").then(|| text.replace("\r\n", "\n"));
    let indexed = normalized.as_deref().unwrap_or(text);
    let (raw, body, line_offset) = split_frontmatter(indexed);
    let (mapping, diagnostic) = match raw {
        Some(raw) => parse_frontmatter_metadata(raw),
        None => (MetaValue::Map(Vec::new()), None),
    };

    let title = match mapping.get("title") {
        Some(value) if yaml_truthy(value) => py_str(value),
        _ => title_of(body, rel),
    };
    let description = {
        let value = mapping
            .get("description")
            .filter(|value| yaml_truthy(value))
            .or_else(|| mapping.get("summary").filter(|value| yaml_truthy(value)));
        value.map(py_str).unwrap_or_default()
    };
    let node_type = mapping
        .get("node_type")
        .filter(|value| yaml_truthy(value))
        .or_else(|| mapping.get("type").filter(|value| yaml_truthy(value)))
        .map(|value| py_str(value).trim().to_string())
        .unwrap_or_default();
    let status = mapping
        .get("status")
        .filter(|value| yaml_truthy(value))
        .map(py_str)
        .filter(|value| !value.is_empty())
        .unwrap_or_default();
    let tags = as_list(mapping.get("tags"))
        .into_iter()
        .map(py_str)
        .collect();
    let aliases = as_list(mapping.get("aliases"))
        .into_iter()
        .map(py_str)
        .collect();
    let service = as_list(mapping.get("service"))
        .into_iter()
        .flat_map(|value| {
            py_str(value)
                .split(',')
                .map(|part| part.trim().to_string())
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
        })
        .collect();
    let generated_at = mapping
        .get("generated")
        .and_then(MetaValue::as_mapping)
        .and_then(|generated| {
            generated
                .iter()
                .find(|(key, _)| key == "at")
                .map(|(_, value)| value)
        });
    let updated = mapping
        .get("updated")
        .filter(|value| yaml_truthy(value))
        .or_else(|| generated_at.filter(|value| yaml_truthy(value)))
        .map(py_str)
        .unwrap_or_default();
    let stale_at = mapping.get("stale_after").and_then(parse_when);
    let trust = trust_tier(&mapping);
    let typed_links = frontmatter_links(&mapping);
    let stale = stale_at.is_some_and(|at| now_secs() >= at);

    Analyzed {
        document: Document {
            id: nfc(rel),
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
        status,
        service,
        updated,
        stale_at,
        typed_links,
        indexed_bytes: indexed.len(),
        diagnostic,
    }
}

/// Strict parse for the diagnostic, upstream mini-YAML fallback for metadata.
fn parse_frontmatter_metadata(raw: &str) -> (MetaValue, Option<String>) {
    match metadata::parse_mapping(raw) {
        Ok(mapping) => (mapping, None),
        Err(error) => (
            metadata::parse_frontmatter(raw),
            Some(format!("invalid_frontmatter: {error}")),
        ),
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

fn frontmatter_links(fm: &MetaValue) -> Vec<(String, String)> {
    let Some(links) = fm.get("links").and_then(MetaValue::as_mapping) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (link_type, targets) in links {
        let link_type = link_type.trim().to_string();
        if link_type.is_empty() {
            continue;
        }
        for target in as_list(Some(targets)) {
            let target = py_str(target).trim().to_string();
            if !target.is_empty() {
                out.push((link_type.clone(), target));
            }
        }
    }
    out
}

pub(crate) fn typed_edge(
    rel: &str,
    link_type: &str,
    target: &str,
    known: &HashSet<String>,
) -> Edge {
    let (dst, kind) = if let Some(dst) = resolve_link(rel, target, known) {
        (dst, "doc")
    } else if target.starts_with("http://") || target.starts_with("https://") {
        (target.to_string(), "url")
    } else {
        (target.to_string(), "code")
    };
    Edge {
        dst,
        link_type: link_type.to_string(),
        kind,
    }
}

pub(crate) fn markdown_links(body: &str) -> Vec<String> {
    let clean = strip_code(body);
    markdown_hrefs(&clean)
        .into_iter()
        .map(|href| href.split_whitespace().next().unwrap_or(&href).to_string())
        .collect()
}

pub(crate) fn markdown_edge(rel: &str, target: &str, known: &HashSet<String>) -> Option<Edge> {
    let dst = resolve_link(rel, target, known)?;
    if dst == rel {
        return None;
    }
    Some(Edge {
        dst,
        link_type: "relates_to".to_string(),
        kind: "doc",
    })
}

pub fn edges(
    rel: &str,
    typed_links: &[(String, String)],
    body: &str,
    known: &HashSet<String>,
) -> Vec<Edge> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (link_type, target) in typed_links {
        let edge = typed_edge(rel, link_type, target, known);
        if seen.insert((edge.dst.clone(), edge.link_type.clone())) {
            out.push(edge);
        }
    }
    for target in markdown_links(body) {
        if let Some(edge) = markdown_edge(rel, &target, known) {
            if !out.iter().any(|existing| existing.dst == edge.dst) {
                out.push(edge);
            }
        }
    }
    out
}

/// GitMark's area grouping used by `stat`, `map` and `health`.
pub fn area_of(rel: &str) -> String {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.first() == Some(&"docs") {
        if parts.len() > 3 && parts.get(1) == Some(&"services") {
            return format!("docs/services/{}", parts[2]);
        }
        return if parts.len() > 2 {
            format!("docs/{}", parts[1])
        } else {
            "docs".to_string()
        };
    }
    if parts.first() == Some(&"services") && parts.len() > 1 {
        return format!("services/{}", parts[1]);
    }
    if parts.len() == 1 {
        return "(root)".to_string();
    }
    parts[0].to_string()
}

fn resolve_link(src_rel: &str, href: &str, known: &HashSet<String>) -> Option<String> {
    let href = href.split('#').next().unwrap_or("").trim();
    let href = href.trim_matches(|ch| ch == '<' || ch == '>');
    let href = nfc(href);
    if href.is_empty()
        || !href.ends_with(".md")
        || href.starts_with("http")
        || href.starts_with("mailto:")
    {
        return None;
    }
    let src_dir = src_rel.rsplit_once('/').map_or("", |(dir, _)| dir);
    let candidates = if let Some(rooted) = href.strip_prefix('/') {
        vec![normalize_posix(rooted)]
    } else {
        vec![
            normalize_posix(&format!("{src_dir}/{href}")),
            href.trim_start_matches(['.', '/']).to_string(),
        ]
    };
    for candidate in candidates {
        if known.contains(&candidate) {
            return Some(candidate);
        }
    }
    let base = href.rsplit('/').next().unwrap_or(&href);
    let suffix = format!("/{base}");
    let mut hits = known
        .iter()
        .filter(|rel| rel.as_str() == base || rel.ends_with(&suffix));
    let first = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    Some(first.clone())
}

fn normalize_posix(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    parts.join("/")
}

fn strip_code(text: &str) -> String {
    let fenced = FENCE_RE.replace_all(text, " ");
    INLINE_CODE_RE.replace_all(&fenced, " ").into_owned()
}

fn markdown_hrefs(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for captures in LINK_RE.captures_iter(text) {
        let whole = captures.get(0).expect("link group 0");
        if whole.start() > 0 && text.as_bytes()[whole.start() - 1] == b'!' {
            continue;
        }
        if let Some(href) = captures.get(1) {
            out.push(href.as_str().trim().to_string());
        }
    }
    out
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

pub fn opt_out(fm: &MetaValue) -> bool {
    for key in OPT_OUT_KEYS {
        if fm.get(key).is_some_and(truthy_marker) {
            return true;
        }
    }
    for key in OFF_KEYS {
        if fm.get(key).is_some_and(falsy_marker) {
            return true;
        }
    }
    false
}

pub fn requests_forget(text: &str) -> bool {
    FORGET_RE.is_match(text)
}

pub fn contains_secret(text: &str) -> bool {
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

fn truthy_marker(value: &MetaValue) -> bool {
    matches!(value, MetaValue::Bool(true))
        || matches!(value, MetaValue::Int(1))
        || matches!(value, MetaValue::Float(number) if *number == 1.0)
}

fn falsy_marker(value: &MetaValue) -> bool {
    matches!(value, MetaValue::Bool(false))
        || matches!(value, MetaValue::Int(0))
        || matches!(value, MetaValue::Float(number) if *number == 0.0)
}

fn trust_tier(fm: &MetaValue) -> String {
    let Some(verified) = fm.get("verified") else {
        return "unverified".to_string();
    };
    if !yaml_truthy(verified) {
        return "unverified".to_string();
    }
    let evidence: Vec<&MetaValue> = match verified {
        MetaValue::Seq(items) => items.iter().collect(),
        other => vec![other],
    };
    for item in evidence {
        let by = match item {
            MetaValue::Map(entries) => entries
                .iter()
                .find(|(key, _)| key == "by")
                .map(|(_, value)| py_str(value))
                .unwrap_or_default(),
            other => py_str(other),
        };
        if by.starts_with("human:") {
            return "human".to_string();
        }
    }
    "machine".to_string()
}

fn parse_when(value: &MetaValue) -> Option<f64> {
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

static FRONTMATTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\A\u{FEFF}?---[ \t]*\r?\n(.*?)\r?\n---[ \t]*(?:\r?\n|\z)")
        .expect("frontmatter regex")
});

static H1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#\s+(.+)$").expect("h1 regex"));

static FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?```").expect("fence regex"));

static INLINE_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"`[^`]*`").expect("inline code regex"));

static LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[[^\]]*\]\(([^)]+)\)").expect("link regex"));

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
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Dir {
        path: PathBuf,
    }

    impl Dir {
        fn new(prefix: &str) -> Self {
            let base = crate::canonical_path(&std::env::temp_dir()).expect("temp dir");
            loop {
                let name = format!(
                    "{prefix}{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                );
                let path = base.join(name);
                match fs::create_dir(&path) {
                    Ok(()) => {
                        #[cfg(unix)]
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

    fn write(root: &Path, rel: &str, data: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        fs::write(path, data).expect("write fixture");
    }

    #[cfg(unix)]
    fn sha(data: &[u8]) -> String {
        hex(data)
    }

    #[test]
    fn readable_paths_are_relative_markdown_only() {
        for accepted in ["dir/note.md", "note.md", ".hidden/note.md", "café.md"] {
            assert!(relative_path(accepted).is_some(), "{accepted}");
        }
        for rejected in [
            "/abs/note.md",
            "../note.md",
            "dir/../note.md",
            "dir/./note.md",
            "dir//note.md",
            "dir/note.MD",
            "dir/note.txt",
            "dir\\note.md",
            "dir/\u{1}note.md",
        ] {
            assert!(relative_path(rejected).is_none(), "{rejected}");
        }
    }

    #[test]
    fn ordinary_markdown_without_frontmatter_is_indexable() {
        let analyzed = analyze("notes/plain.md", "# Plain title\n\nordinary body\n");
        assert_eq!(analyzed.document.title, "Plain title");
        assert_eq!(analyzed.document.body, "# Plain title\n\nordinary body\n");
        assert_eq!(analyzed.document.line_offset, 0);
        assert_eq!(analyzed.status, "");
        assert_eq!(analyzed.trust, "unverified");
        assert!(analyzed.typed_links.is_empty());
        assert_eq!(analyzed.diagnostic, None);
    }

    #[test]
    fn active_fixture_maps_metadata_without_gating() {
        let analyzed = analyze(
            "runbooks/active.md",
            include_str!("../tests/fixtures/active.md"),
        );
        assert_eq!(analyzed.trust, "human");
        assert!(analyzed.stale_at.is_some());
        assert_eq!(analyzed.status, "active");
        let document = analyzed.document;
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
    fn opt_out_forget_and_secret_are_metadata_not_read_gates() {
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
            let analyzed = analyze(rel, text);
            assert!(analyzed.document.body.contains("#") || !analyzed.document.body.is_empty());
            if rel == "duplicate.md" {
                // PyYAML/saphyr keep the last duplicate key; the document stays indexed.
                assert_eq!(analyzed.status, "archived");
                assert!(analyzed.diagnostic.is_none());
            }
        }
        assert!(opt_out(
            &metadata::parse_mapping("noindex: true").expect("yaml")
        ));
        assert!(!opt_out(
            &metadata::parse_mapping("noindex: \"yes\"").expect("yaml")
        ));
        assert!(requests_forget(include_str!("../tests/fixtures/forget.md")));
        assert!(contains_secret(include_str!("../tests/fixtures/secret.md")));
    }

    #[test]
    fn draft_and_archived_documents_remain_searchable_metadata() {
        for status in ["draft", "archived", "stable", "frozen"] {
            let text = format!("---\nstatus: {status}\n---\n# Body\n\ntext\n");
            let analyzed = analyze("note.md", &text);
            assert_eq!(analyzed.status, status);
            assert!(!analyzed.document.body.is_empty());
        }
    }

    #[test]
    fn quasi_yaml_uses_mini_fallback_with_diagnostic_and_body_stays_readable() {
        let text =
            "---\ntitle: a: b\nstatus: active\nnode_type: plan\n---\n# Body\n\nsearchable text\n";
        let analyzed = analyze("note.md", text);
        assert!(analyzed
            .diagnostic
            .as_deref()
            .is_some_and(|diagnostic| diagnostic.starts_with("invalid_frontmatter")));
        assert_eq!(analyzed.document.title, "a: b");
        assert_eq!(analyzed.status, "active");
        assert_eq!(analyzed.document.node_type, "plan");
        assert_eq!(analyzed.document.body, "# Body\n\nsearchable text\n");
    }

    #[test]
    fn quoted_unquoted_nested_and_tagged_yaml11_semantics() {
        let text = "---\ntitle: no\ndescription: \"yes\"\nstatus: \"no\"\ntags: [yes, \"yes\"]\nnode_type: !!str plan\nverified:\n  - by: \"human:alice\"\n  - by: machine:ingest\nstale_after: \"2099-01-01\"\n---\n# Heading\n";
        let analyzed = analyze("note.md", text);
        assert_eq!(analyzed.document.title, "Heading");
        assert_eq!(analyzed.document.description, "yes");
        assert_eq!(analyzed.status, "no");
        assert_eq!(analyzed.document.tags, vec!["True", "yes"]);
        assert_eq!(analyzed.document.node_type, "plan");
        assert_eq!(analyzed.trust, "human");
        assert!(analyzed.stale_at.is_some());
        assert!(analyzed.diagnostic.is_none());

        let quoted = analyze("note.md", "---\ntitle: \"no\"\n---\n# Heading\n");
        assert_eq!(quoted.document.title, "no");
        let spaced = analyze("note.md", "---\nstatus: \" active \"\n---\n# Heading\n");
        assert_eq!(spaced.status, " active ");
        let tagged = analyze("note.md", "---\ntitle: !!bool \"yes\"\n---\n# Heading\n");
        assert_eq!(tagged.document.title, "True");
        let tagged_str = analyze("note.md", "---\ntitle: !!str yes\n---\n# Heading\n");
        assert_eq!(tagged_str.document.title, "yes");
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
    fn trust_tiers_match_gitmark() {
        let fm = |raw: &str| -> MetaValue { metadata::parse_mapping(raw).expect("yaml") };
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
        let fm = |raw: &str| -> MetaValue { metadata::parse_mapping(raw).expect("yaml") };
        let at = |raw: &str| parse_when(fm(raw).get("stale_after").expect("value"));
        assert_eq!(at("stale_after: 2000-01-01"), Some(946684800.0));
        assert_eq!(at("stale_after: 2000-01-01T00:00:00Z"), Some(946684800.0));
        assert_eq!(
            at("stale_after: 2000-01-01 03:00:00+03:00"),
            Some(946684800.0)
        );
        assert_eq!(at("stale_after: 0"), None);
        assert_eq!(at("stale_after: tomorrow"), None);
    }

    #[test]
    fn titles_fall_back_to_h1_and_filename() {
        let text = "---\nstatus: active\n---\n# `Bold` *Title* #\nBody";
        let document = analyze("dir/note.md", text).document;
        assert_eq!(document.title, "Bold Title #");
        let text = "---\nstatus: active\n---\nNo heading";
        let document = analyze("dir/note.md", text).document;
        assert_eq!(document.title, "note.md");
    }

    #[test]
    #[cfg(unix)]
    fn scan_and_read_keep_path_correctness_without_hashes() {
        let root = Dir::new("kb-policy-");
        let active = include_str!("../tests/fixtures/active.md").as_bytes();
        let vendor = b"---\nstatus: active\n---\n# Vendor\n\nvendor-only text\n".to_vec();
        write(&root.path, "runbooks/active.md", active);
        write(&root.path, "vendor/skipped.md", &vendor);
        write(&root.path, "plain.md", b"ordinary note\n");
        write(&root.path, "notes/scratch.md", b"# Scratch\n");
        write(&root.path, ".gitmarkignore", b"notes\n");
        symlink(root.path.join("plain.md"), root.path.join("linked.md")).expect("file symlink");
        let root = Root::open(&root.path).expect("open root");
        let scan = root.scan(&BTreeMap::new()).expect("scan");
        let ids: Vec<&str> = scan.docs.iter().map(|doc| doc.id.as_str()).collect();
        assert_eq!(ids, vec!["plain.md", "runbooks/active.md"]);
        let plain = root.read_file("plain.md").expect("read ordinary markdown");
        assert_eq!(plain.revision, sha(b"ordinary note\n"));
        assert_eq!(plain.text, "ordinary note\n");
        assert!(root.read_file("vendor/skipped.md").is_ok());
        assert!(matches!(
            root.read_file("linked.md"),
            Err(PolicyError {
                kind: PolicyErrorKind::NotFound,
                ..
            })
        ));
        assert!(root.read_file("../plain.md").is_err());
        assert!(root.scan(&BTreeMap::new()).expect("rescan").docs.len() == 2);
    }

    #[test]
    #[cfg(unix)]
    fn replaced_parent_symlink_is_not_followed() {
        let dir = Dir::new("kb-policy-link-");
        write(&dir.path, "sub/note.md", b"# Note\n\nsaffron\n");
        let root = Root::open(&dir.path).expect("open root");
        fs::rename(dir.path.join("sub"), dir.path.join("sub-real")).expect("rename");
        symlink(dir.path.join("sub-real"), dir.path.join("sub")).expect("parent symlink");
        assert!(root.read_file("sub/note.md").is_err());
        let scan = root.scan(&BTreeMap::new()).expect("scan skips symlink dir");
        assert!(scan.docs.iter().all(|doc| doc.path != "sub/note.md"));
    }

    #[test]
    fn renamed_root_is_rejected() {
        let dir = Dir::new("kb-policy-root-");
        write(&dir.path, "note.md", b"# Note\n");
        let root = Root::open(&dir.path).expect("open root");
        root.verify().expect("initial verify");
        let name = dir.path.file_name().expect("name").to_string_lossy();
        let moved = dir.path.with_file_name(format!("{name}-moved"));
        fs::rename(&dir.path, &moved).expect("rename");
        fs::create_dir(&dir.path).expect("recreate");
        assert!(root.verify().is_err());
        assert!(root.read_file("note.md").is_err());
        fs::remove_dir_all(&moved).expect("remove moved");
    }

    #[test]
    fn git_visibility_and_gitmarkignore_filter_discovery() {
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let dir = Dir::new("kb-policy-git-");
        write(&dir.path, "docs/README.md", b"# Docs\n");
        write(&dir.path, "docs/x.md", b"# X\n");
        write(&dir.path, "vendor-ish/lib.md", b"# Vendored\n");
        write(&dir.path, "notes/scratch.md", b"# Scratch\n");
        write(&dir.path, ".gitignore", b"vendor-ish/\n");
        write(&dir.path, ".gitmarkignore", b"# local\nnotes\n");
        let init = Command::new("git")
            .args(["init", "-q"])
            .arg(&dir.path)
            .status();
        if init.map(|status| !status.success()).unwrap_or(true) {
            return;
        }
        let root = Root::open(&dir.path).expect("open root");
        let scan = root.scan(&BTreeMap::new()).expect("scan");
        let ids: Vec<&str> = scan.docs.iter().map(|doc| doc.id.as_str()).collect();
        assert_eq!(ids, vec!["docs/README.md", "docs/x.md"]);
    }

    #[test]
    fn nfc_reads_nfd_file_names() {
        let dir = Dir::new("kb-policy-nfc-");
        let nfd = "cafe\u{301}.md";
        write(&dir.path, nfd, b"# Cafe\n\nutf8\n");
        let root = Root::open(&dir.path).expect("open root");
        let scan = root.scan(&BTreeMap::new()).expect("scan");
        assert_eq!(scan.docs[0].id, "café.md");
        let reading = root.read_file("café.md").expect("read NFC id");
        assert_eq!(reading.text, "# Cafe\n\nutf8\n");
    }
}
