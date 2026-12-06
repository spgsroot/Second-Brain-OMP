//! Document discovery, frontmatter parsing and link resolution.
//!
//! Ported from OntoShip `skills/kb-search/gitmark.py` 0.3.1, pinned at commit
//! `cb5de9a4bb6b30654e04777fa2461bf39f9433db` (MIT; see
//! `tools/upstream/ontoship/PROVENANCE.md`). Discovery, metadata and the mini
//! YAML fallback must stay behaviour-compatible with that file.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeZone, Utc};
use regex::Regex;
use unicode_normalization::UnicodeNormalization;

pub const EXCLUDE_DIRS: &[&str] = &[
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
pub const IGNORE_FILE: &str = ".gitmarkignore";

static FM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)\A\x{FEFF}?---[ \t]*\r?\n(.*?)\r?\n---[ \t]*(?:\r?\n|\z)")
        .expect("frontmatter regex")
});
static H1_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^#\s+(.+)$").expect("h1 regex"));
static LINK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(!?)\[[^\]]*\]\(([^)]+)\)").expect("link regex"));
static INLINE_CODE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("`[^`]*`").expect("inline code regex"));
static FENCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)```.*?```").expect("fence regex"));

/// A YAML value with order-preserving mappings, the subset `gitmark.py` needs.
/// The parser lives in `crate::metadata`; re-exported for existing CLI modules.
pub use crate::metadata::{as_list, mini_yaml, py_repr, py_str, truthy, yaml11_bool, Value as Fm};

pub fn nfc(text: &str) -> String {
    text.nfc().collect()
}

// ── discovery ───────────────────────────────────────────────────────────────

/// `repo_root`: nearest ancestor with a `.git` entry, else the start itself.
pub fn repo_root(start: &Path) -> PathBuf {
    let resolved = crate::canonical_path(start)
        .unwrap_or_else(|_| std::path::absolute(start).unwrap_or_else(|_| start.to_path_buf()));
    let mut current = resolved.as_path();
    loop {
        if current.join(".git").exists() {
            return current.to_path_buf();
        }
        match current.parent() {
            Some(parent) => current = parent,
            None => return resolved,
        }
    }
}

fn no_git_requested() -> bool {
    std::env::var_os("GITMARK_NO_GIT").is_some_and(|value| !value.is_empty())
}

fn ignored_prefixes(root: &Path) -> Vec<String> {
    let path = root.join(IGNORE_FILE);
    let Ok(bytes) = fs::read(&path) else {
        return Vec::new();
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| line.trim_matches('/').to_owned())
        .collect()
}

fn git_md(root: &Path) -> Option<Vec<String>> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-co", "--exclude-standard", "-z", "--", "*.md"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|chunk| !chunk.is_empty())
            .map(|chunk| String::from_utf8_lossy(chunk).into_owned())
            .collect(),
    )
}

fn walk_md(root: &Path, dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            if EXCLUDE_DIRS.contains(&name.as_str()) {
                continue;
            }
            walk_md(root, &entry.path(), out);
        } else if name.ends_with(".md") && file_type.is_file() {
            // Intentional scope-safety difference from upstream: the engine
            // rejects symlinked components, and a connected store must not
            // expose files outside its root through discovery.
            if let Some(rel) = crate::cli::util::relative_posix(root, &entry.path()) {
                out.push(rel);
            }
        }
    }
}

/// `iter_md`: Markdown files visible to git (else filesystem walk), minus
/// EXCLUDE_DIRS and `.gitmarkignore` prefixes.
pub fn iter_md(root: &Path) -> Vec<String> {
    iter_md_with(root, no_git_requested())
}

/// `iter_md` with the `GITMARK_NO_GIT` decision supplied by the caller, so
/// scratch-tree linting does not mutate process-global environment state.
pub fn iter_md_with(root: &Path, force_filesystem: bool) -> Vec<String> {
    let skip = ignored_prefixes(root);
    let mut rels = match git_md(root) {
        Some(rels) if !force_filesystem => rels,
        _ => {
            let mut rels = Vec::new();
            walk_md(root, root, &mut rels);
            rels
        }
    };
    rels.sort();
    let rels: BTreeSet<String> = rels.into_iter().collect();
    let mut out = Vec::with_capacity(rels.len());
    for rel in rels {
        let parts: Vec<&str> = rel.split('/').collect();
        if parts[..parts.len().saturating_sub(1)]
            .iter()
            .any(|part| EXCLUDE_DIRS.contains(part))
        {
            continue;
        }
        if skip
            .iter()
            .any(|prefix| rel == *prefix || rel.starts_with(&format!("{prefix}/")))
        {
            continue;
        }
        if regular_file_without_symlinks(root, &rel) {
            out.push(rel);
        }
    }
    out
}

/// Engine root policy rejects symlinked path components. CLI discovery mirrors
/// that on purpose: it protects the connected-store scope (no files outside the
/// root through `map`, `query`, `lint` or `secrets`), not a permission/role gate.
fn regular_file_without_symlinks(root: &Path, rel: &str) -> bool {
    let mut path = root.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for (index, part) in parts.iter().enumerate() {
        path.push(part);
        let Ok(meta) = fs::symlink_metadata(&path) else {
            return false;
        };
        if meta.file_type().is_symlink() {
            return false;
        }
        if index + 1 == parts.len() {
            return meta.file_type().is_file();
        }
        if !meta.file_type().is_dir() {
            return false;
        }
    }
    false
}

// ── frontmatter ─────────────────────────────────────────────────────────────

pub struct SplitFrontmatter<'a> {
    pub raw: &'a str,
    pub body: &'a str,
    pub offset: usize,
}

/// `split_frontmatter`: raw YAML between `---` fences, body after it, and the
/// number of newlines the whole frontmatter block occupies.
pub fn split_frontmatter(text: &str) -> Option<SplitFrontmatter<'_>> {
    let captures = FM_RE.captures(text)?;
    let whole = captures.get(0)?;
    Some(SplitFrontmatter {
        raw: captures.get(1).map(|m| m.as_str()).unwrap_or(""),
        body: &text[whole.end()..],
        offset: whole.as_str().matches('\n').count(),
    })
}

/// `parse_frontmatter`: YAML mapping, or the mini parser for almost-YAML.
pub fn parse_frontmatter(text: &str) -> Option<Fm> {
    let split = split_frontmatter(text)?;
    Some(parsed_mapping(split.raw))
}

/// Parse raw frontmatter through the shared strict-then-mini entry point.
fn parsed_mapping(raw: &str) -> Fm {
    crate::metadata::parse_frontmatter(raw)
}

pub fn node_type_of(fm: Option<&Fm>) -> Option<String> {
    let fm = fm?;
    let value = match fm.get("node_type") {
        Some(value) if value.truthy() => value,
        _ => fm.get("type").filter(|value| value.truthy())?,
    };
    Some(py_str(value).trim().to_owned())
}

/// OKF §5.3 trust tier: no verified → unverified; machine only → machine;
/// any `human:` verifier → human.
pub fn trust_tier(fm: Option<&Fm>) -> &'static str {
    let Some(fm) = fm else {
        return "unverified";
    };
    let Some(verified) = fm.get("verified").filter(|value| value.truthy()) else {
        return "unverified";
    };
    let events = as_list(Some(verified));
    for event in events {
        let by = match event {
            Fm::Map(_) => event.get("by").map(py_str).unwrap_or_default(),
            other => py_str(other),
        };
        if by.starts_with("human:") {
            return "human";
        }
    }
    "machine"
}

fn parse_when(value: &Fm) -> Option<DateTime<Utc>> {
    if !value.truthy() {
        return None;
    }
    let text = py_str(value).trim().replace('Z', "+00:00");
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&text) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%:z"] {
        if let Ok(parsed) = DateTime::parse_from_str(&text, format) {
            return Some(parsed.with_timezone(&Utc));
        }
    }
    for format in [
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M",
    ] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(&text, format) {
            return Some(Utc.from_utc_datetime(&parsed));
        }
    }
    if let Ok(parsed) = NaiveDate::parse_from_str(&text, "%Y-%m-%d") {
        return Some(Utc.from_utc_datetime(&parsed.and_hms_opt(0, 0, 0)?));
    }
    let short: String = text.chars().take(10).collect();
    NaiveDate::parse_from_str(&short, "%Y-%m-%d")
        .ok()
        .map(|date| Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).expect("midnight")))
}

pub fn is_stale(fm: Option<&Fm>) -> bool {
    let Some(fm) = fm else {
        return false;
    };
    let Some(value) = fm.get("stale_after") else {
        return false;
    };
    let Some(when) = parse_when(value) else {
        return false;
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| {
            DateTime::<Utc>::from_timestamp(
                i64::try_from(elapsed.as_secs()).ok()?,
                elapsed.subsec_nanos(),
            )
        });
    now.is_some_and(|now| now >= when)
}

/// Typed links from `links:` → `[(link_type, target), …]`.
pub fn fm_links(fm: Option<&Fm>) -> Vec<(String, String)> {
    let Some(fm) = fm else {
        return Vec::new();
    };
    let Some(Fm::Map(types)) = fm.get("links") else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (link_type, targets) in types {
        for target in as_list(Some(targets)) {
            let target = py_str(target).trim().to_owned();
            if !target.is_empty() {
                out.push((link_type.clone(), target));
            }
        }
    }
    out
}

// ── documents ───────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct Meta {
    pub node_type: String,
    pub title: String,
    pub description: String,
    pub tags: Vec<String>,
    pub aliases: Vec<String>,
    pub status: String,
    pub service: Vec<String>,
    pub updated: String,
    pub trust: &'static str,
    pub stale: bool,
}

#[derive(Clone, Debug)]
pub struct Doc {
    /// Path as discovered (may be NFD on macOS), used for link resolution.
    pub rel: String,
    /// NFC dictionary key, used for paths in index/output like upstream.
    pub key: String,
    /// Whole file with CRLF normalized to LF.
    pub text: String,
    body_start: usize,
    /// Number of lines occupied by the frontmatter block.
    pub offset: usize,
    /// `Some` when the file opens with `---` (or BOM+`---`), even a broken one.
    pub fm: Option<Fm>,
    pub meta: Meta,
}

impl Doc {
    /// Markdown without frontmatter.
    pub fn body(&self) -> &str {
        &self.text[self.body_start..]
    }

    pub fn size(&self) -> usize {
        self.text.len()
    }
}

#[derive(Default)]
pub struct Corpus {
    pub docs: Vec<Doc>,
}

impl Corpus {
    pub fn load(root: &Path) -> Self {
        Self::load_with(root, no_git_requested())
    }

    /// Load without consulting git even if the directory is a repository; used
    /// for `git archive` scratch trees during `lint --baseline`.
    pub fn load_no_git(root: &Path) -> Self {
        Self::load_with(root, true)
    }

    fn load_with(root: &Path, force_filesystem: bool) -> Self {
        let mut docs: Vec<Doc> = Vec::new();
        let mut positions: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for rel in iter_md_with(root, force_filesystem) {
            let Some(doc) = load_doc(root, &rel) else {
                continue;
            };
            match positions.get(&doc.key) {
                Some(index) => docs[*index] = doc,
                None => {
                    positions.insert(doc.key.clone(), docs.len());
                    docs.push(doc);
                }
            }
        }
        Self { docs }
    }

    pub fn known(&self) -> std::collections::HashSet<String> {
        self.docs.iter().map(|doc| doc.key.clone()).collect()
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }
}

fn decode(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(&error.into_bytes()).into_owned(),
    }
}

pub fn load_doc(root: &Path, rel: &str) -> Option<Doc> {
    let path = root.join(rel);
    let bytes = fs::read(&path).ok()?;
    let mut text = decode(bytes);
    if text.contains("\r\n") {
        text = text.replace("\r\n", "\n");
    }
    let split = split_frontmatter(&text);
    let (raw, body_start, offset) = match &split {
        Some(parts) => (Some(parts.raw), text.len() - parts.body.len(), parts.offset),
        None => {
            let body_start = if text.starts_with('\u{feff}') {
                '\u{feff}'.len_utf8()
            } else {
                0
            };
            (None, body_start, 0)
        }
    };
    let fm = raw.and_then(parse_frontmatter_text);
    // Upstream sets `fm = parse_frontmatter(text) or {}` for metadata, but the
    // exposed field is `{}` whenever the text merely starts with `---`.
    let starts_with_fm =
        text.starts_with("---") || text.starts_with('\u{feff}') && text[3..].starts_with("---");
    let exposed = if starts_with_fm {
        Some(fm.clone().unwrap_or_else(Fm::map))
    } else {
        None
    };
    let fm_ref = fm.as_ref();
    let generated = fm_ref.and_then(|value| match value.get("generated") {
        Some(Fm::Map(entries)) => Some(Fm::Map(entries.clone())),
        _ => None,
    });
    let body = &text[body_start..];
    let node_type = node_type_of(fm_ref).unwrap_or_default();
    let title = match fm_ref
        .and_then(|value| value.get("title"))
        .filter(|value| value.truthy())
    {
        Some(value) => py_str(value),
        None => title_of(body, rel),
    };
    let description = fm_ref
        .and_then(|value| value.get("description"))
        .filter(|value| value.truthy())
        .or_else(|| {
            fm_ref
                .and_then(|value| value.get("summary"))
                .filter(|value| value.truthy())
        })
        .map(py_str)
        .unwrap_or_default();
    let tags = as_list(fm_ref.and_then(|value| value.get("tags")))
        .into_iter()
        .map(py_str)
        .collect();
    let aliases = as_list(fm_ref.and_then(|value| value.get("aliases")))
        .into_iter()
        .map(py_str)
        .collect();
    let status = fm_ref
        .and_then(|value| value.get("status"))
        .filter(|value| value.truthy())
        .map(py_str)
        .unwrap_or_default();
    let service = as_list(fm_ref.and_then(|value| value.get("service")))
        .into_iter()
        .flat_map(|value| {
            py_str(value)
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect();
    let updated = fm_ref
        .and_then(|value| value.get("updated"))
        .filter(|value| value.truthy())
        .or_else(|| {
            generated
                .as_ref()
                .and_then(|value| value.get("at"))
                .filter(|value| value.truthy())
        })
        .map(py_str)
        .unwrap_or_default();
    let trust = trust_tier(fm_ref);
    let stale = is_stale(fm_ref);
    Some(Doc {
        rel: rel.to_owned(),
        key: nfc(rel),
        text,
        body_start,
        offset,
        fm: exposed,
        meta: Meta {
            node_type,
            title,
            description,
            tags,
            aliases,
            status,
            service,
            updated,
            trust,
            stale,
        },
    })
}

fn parse_frontmatter_text(raw: &str) -> Option<Fm> {
    Some(parsed_mapping(raw))
}

pub fn area_of(rel: &str) -> String {
    let parts: Vec<&str> = rel.split('/').collect();
    if parts.first() == Some(&"docs") {
        if parts.len() > 3 && parts.get(1) == Some(&"services") {
            return format!("docs/services/{}", parts[2]);
        }
        return if parts.len() > 2 {
            format!("docs/{}", parts[1])
        } else {
            "docs".to_owned()
        };
    }
    if parts.first() == Some(&"services") && parts.len() > 1 {
        return format!("services/{}", parts[1]);
    }
    if parts.len() == 1 {
        "(root)".to_owned()
    } else {
        parts[0].to_owned()
    }
}

pub fn title_of(text: &str, rel: &str) -> String {
    if let Some(captures) = H1_RE.captures(text) {
        let title = captures
            .get(1)
            .map(|m| m.as_str())
            .unwrap_or("")
            .chars()
            .filter(|ch| *ch != '`' && *ch != '*')
            .collect::<String>();
        let title = title.trim();
        return title.chars().take(90).collect();
    }
    rel.rsplit('/').next().unwrap_or(rel).to_owned()
}

pub fn in_kb(rel: &str) -> bool {
    rel.starts_with("docs/") || !rel.contains('/')
}

pub fn strip_code(text: &str) -> String {
    let fenced = FENCE_RE.replace_all(text, " ");
    INLINE_CODE_RE.replace_all(&fenced, " ").into_owned()
}

/// Raw hrefs of markdown links, excluding images and code spans.
pub fn md_links(text: &str) -> Vec<String> {
    let text = strip_code(text);
    LINK_RE
        .captures_iter(&text)
        .filter(|captures| captures.get(1).map(|m| m.as_str()).unwrap_or("") != "!")
        .filter_map(|captures| captures.get(2).map(|m| m.as_str().to_owned()))
        .collect()
}

pub fn resolve_link(
    src_rel: &str,
    href: &str,
    known: &std::collections::HashSet<String>,
) -> Option<String> {
    let href = nfc(href.split('#').next().unwrap_or("").trim());
    let href = href.trim_matches(['<', '>']);
    if href.is_empty() || !href.ends_with(".md") {
        return None;
    }
    if href.starts_with("http") || href.starts_with("mailto:") {
        return None;
    }
    let src_nfc = nfc(src_rel);
    let src_dir = match src_nfc.rfind('/') {
        Some(index) => src_nfc[..index].to_owned(),
        None => ".".to_owned(),
    };
    let candidates: Vec<String> = if let Some(stripped) = href.strip_prefix('/') {
        vec![stripped.to_owned()]
    } else {
        let joined = if src_dir == "." {
            href.to_owned()
        } else {
            format!("{src_dir}/{href}")
        };
        vec![
            posix_normpath(&joined),
            href.trim_start_matches(['.', '/']).to_owned(),
        ]
    };
    for candidate in candidates {
        if known.contains(&candidate) {
            return Some(candidate);
        }
    }
    let base = href.rsplit('/').next().unwrap_or(href);
    let mut hit: Option<&String> = None;
    let mut count = 0usize;
    for rel in known {
        if rel == base || rel.ends_with(&format!("/{base}")) {
            count += 1;
            hit = Some(rel);
            if count > 1 {
                return None;
            }
        }
    }
    hit.cloned()
}

fn posix_normpath(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_owned()
    } else {
        joined
    }
}

pub fn code_path_exists(root: &Path, src_rel: &str, target: &str) -> bool {
    let target = target.split('#').next().unwrap_or("").trim();
    if target.is_empty() || target.contains("://") {
        return true;
    }
    let stripped = target.trim_start_matches('/');
    let base = if target.starts_with('/') {
        root.to_path_buf()
    } else {
        let parent = Path::new(src_rel).parent().unwrap_or_else(|| Path::new(""));
        root.join(parent)
    };
    base.join(stripped).exists() || root.join(stripped).exists()
}

/// `doc_edges` → `[(destination, link_type, kind)]`, kind is doc|code|url.
pub fn doc_edges(
    doc: &Doc,
    known: &std::collections::HashSet<String>,
) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for (link_type, target) in fm_links(doc.fm.as_ref()) {
        let (destination, kind) = match resolve_link(&doc.rel, &target, known) {
            Some(dst) => (dst, "doc"),
            None if target.starts_with("http://") || target.starts_with("https://") => {
                (target.clone(), "url")
            }
            None => (target.clone(), "code"),
        };
        if !seen.contains(&(destination.clone(), link_type.clone())) {
            seen.insert((destination.clone(), link_type.clone()));
            out.push((destination, link_type, kind.to_owned()));
        }
    }
    for href in md_links(doc.body()) {
        let first = href.split_whitespace().next().unwrap_or("");
        let Some(destination) = resolve_link(&doc.rel, first, known) else {
            continue;
        };
        if destination != doc.rel && !out.iter().any(|entry| entry.0 == destination) {
            out.push((destination, "relates_to".to_owned(), "doc".to_owned()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const OKF_DOC: &str = "---\nnode_type: service          # REQUIRED — comment must not leak into the value\ntitle: \"Billing: overview\"\nservice: [billing, api]\nlinks:\n  documents: [../../src/billing]\n  depends_on:\n    - ../reference/arch.md\ngenerated: { by: claude-code/opus-5-5, at: 2026-09-27T22:53:05Z }\nverified:\n  - { by: process:validate-format, at: 2026-09-28T09:01:00Z }\n  - by: human:alice\n    at: 2026-09-28T09:00:00Z\nstale_after: 2026-09-23T00:00:00Z\nnotes: |\n  line one\n  line two\n---\n# Billing\n";

    #[test]
    fn mini_parser_matches_yaml_parser() {
        let full = parse_frontmatter(OKF_DOC).expect("frontmatter");
        let split = split_frontmatter(OKF_DOC).expect("split");
        let mini = mini_yaml(split.raw);
        assert_eq!(full, mini);
    }

    #[test]
    fn frontmatter_fields() {
        let split = split_frontmatter(OKF_DOC).expect("split");
        let fm = mini_yaml(split.raw);
        assert_eq!(fm.get("node_type"), Some(&Fm::Str("service".into())));
        assert_eq!(fm.get("title"), Some(&Fm::Str("Billing: overview".into())));
        assert_eq!(
            fm_links(Some(&fm)),
            vec![
                ("documents".to_owned(), "../../src/billing".to_owned()),
                ("depends_on".to_owned(), "../reference/arch.md".to_owned())
            ]
        );
        assert_eq!(trust_tier(Some(&fm)), "human");
        assert!(is_stale(Some(&fm)));
        assert_eq!(fm.get("notes"), Some(&Fm::Str("line one\nline two".into())));
    }

    #[test]
    fn okf_aliases_and_tiers() {
        assert_eq!(
            node_type_of(Some(&Fm::Map(vec![(
                "type".into(),
                Fm::Str("Playbook".into())
            )]))),
            Some("Playbook".to_owned())
        );
        assert_eq!(trust_tier(None), "unverified");
        let fm = Fm::Map(vec![(
            "verified".into(),
            Fm::Map(vec![
                ("by".into(), Fm::Str("process:ci".into())),
                ("at".into(), Fm::Str("x".into())),
            ]),
        )]);
        assert_eq!(trust_tier(Some(&fm)), "machine");
    }

    #[test]
    fn not_quite_yaml_falls_back_to_mini() {
        assert_eq!(
            parse_frontmatter("---\ntitle: a: b\nnode_type: plan\n---\n"),
            Some(Fm::Map(vec![
                ("title".into(), Fm::Str("a: b".into())),
                ("node_type".into(), Fm::Str("plan".into())),
            ]))
        );
    }

    #[test]
    fn areas_match_upstream() {
        assert_eq!(area_of("docs/README.md"), "docs");
        assert_eq!(area_of("docs/reference/a.md"), "docs/reference");
        assert_eq!(area_of("docs/services/api/x/y.md"), "docs/services/api");
        assert_eq!(area_of("services/api/README.md"), "services/api");
        assert_eq!(area_of("README.md"), "(root)");
        assert_eq!(area_of("notes/x.md"), "notes");
    }

    #[test]
    fn link_resolution_from_root_and_relative() {
        let known: std::collections::HashSet<String> = [
            "docs/reference/arch.md".to_owned(),
            "docs/README.md".to_owned(),
            "docs/services/api/README.md".to_owned(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            resolve_link("docs/reference/arch2.md", "arch.md", &known).as_deref(),
            Some("docs/reference/arch.md")
        );
        assert_eq!(
            resolve_link(
                "docs/services/api/README.md",
                "/docs/reference/arch.md",
                &known
            )
            .as_deref(),
            Some("docs/reference/arch.md")
        );
        assert_eq!(
            resolve_link("docs/services/api/x.md", "../../reference/arch.md", &known).as_deref(),
            Some("docs/reference/arch.md")
        );
        assert_eq!(
            resolve_link("docs/reference/a.md", "https://x/y.md", &known),
            None
        );
        assert_eq!(
            resolve_link("docs/reference/a.md", "arch.md#frag", &known).as_deref(),
            Some("docs/reference/arch.md")
        );
    }

    #[test]
    fn split_frontmatter_handles_crlf_and_bom() {
        let text = "\u{feff}---\r\nnode_type: reference\r\n---\r\n# Body\r\n";
        let split = split_frontmatter(text).expect("CRLF frontmatter");
        assert_eq!(split.raw, "node_type: reference");
        assert_eq!(split.body, "# Body\r\n");
        assert_eq!(split.offset, 3);
        let fm = parse_frontmatter(text).expect("parsed");
        assert_eq!(fm.get("node_type"), Some(&Fm::Str("reference".into())));
        assert!(split_frontmatter("---\nnot closed").is_none());
    }

    #[test]
    fn yaml11_booleans_are_resolved_like_policy() {
        let text =
            "---\nstatus: no\ntags: [yes, off]\nenabled: on\non: true\nquoted: \"yes\"\n---\n";
        let fm = parse_frontmatter(text).expect("frontmatter");
        assert_eq!(fm.get("status"), Some(&Fm::Bool(false)));
        assert_eq!(fm.get("enabled"), Some(&Fm::Bool(true)));
        assert_eq!(
            fm.get("tags"),
            Some(&Fm::Seq(vec![Fm::Bool(true), Fm::Bool(false)]))
        );
        assert_eq!(fm.get("True"), Some(&Fm::Bool(true)));
        assert_eq!(fm.get("quoted"), Some(&Fm::Str("yes".to_owned())));
        assert_eq!(py_str(&Fm::Bool(false)), "False");
        assert!(!Fm::Bool(false).truthy());
        assert_eq!(yaml11_bool("OFF"), Some(false));
        assert_eq!(yaml11_bool("y"), None);
    }

    #[test]
    fn body_links_skip_images_and_code() {
        let text = "![img](a.md) [ok](b.md)\n`[no](c.md)`\n";
        assert_eq!(md_links(text), vec!["b.md"]);
    }
}
