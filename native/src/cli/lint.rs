//! `lint`: ontology invariants I1–I9 plus the `--baseline` ratchet.
//!
//! The baseline path unpacks `git archive REF` into a scratch directory and
//! compares finding multisets, so pre-existing debt does not fail a branch and
//! a comparison that cannot run is exit 2, never "did not grow".

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::cli::doc::{
    as_list, code_path_exists, doc_edges, fm_links, in_kb, md_links, py_str, resolve_link, Corpus,
    Doc, Fm,
};
use crate::cli::json::Json;
use crate::cli::util::TempDir;

const NODE_TYPES: &[&str] = &[
    "service",
    "reference",
    "runbook",
    "gotcha",
    "decision",
    "plan",
    "guide",
    "report",
    "index",
    "memory",
];
const SERVICES: &[&str] = &["_platform"];
const STATUSES: &[&str] = &[
    "active",
    "draft",
    "deprecated",
    "archived",
    "stable",
    "frozen",
];
const LOAD_BEARING: &[&str] = &["service", "reference", "runbook", "plan", "decision"];
const BEARING_DIRS: &[&str] = &["reference", "ops", "plans", "decisions", "services"];
const CODE_DIRS: &[&str] = &["services", "apps", "packages", "libs", "modules"];
const LINK_KEYS: &[&str] = &[
    "documents",
    "depends_on",
    "supersedes",
    "relates_to",
    "implemented_by",
    "part_of",
];

static AGENTS_IMPORT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^@\.?/?AGENTS\.md\s*$").expect("agents import regex"));
static AGENTS_INDEX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\]\(\.?/?[\w.-]+(?:/[\w.-]+)*/(?:README|index)\.md\)").expect("agents index regex")
});

#[derive(Clone, Debug)]
pub struct Issue {
    pub level: &'static str,
    pub code: &'static str,
    pub path: String,
    pub msg: String,
}

pub struct LintResult {
    pub issues: Vec<Issue>,
    pub checked: usize,
}

impl LintResult {
    pub fn errors(&self) -> usize {
        self.issues
            .iter()
            .filter(|issue| issue.level == "ERR")
            .count()
    }

    pub fn warnings(&self) -> usize {
        self.issues
            .iter()
            .filter(|issue| issue.level == "WARN")
            .count()
    }
}

fn set_of(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn project_vocab(corpus: &Corpus) -> HashMap<String, BTreeSet<String>> {
    let mut vocab: HashMap<String, BTreeSet<String>> = HashMap::new();
    for doc in &corpus.docs {
        let name = doc.key.rsplit('/').next().unwrap_or(&doc.key);
        if name != "ontology.md" {
            continue;
        }
        let Some(Fm::Map(entries)) = doc.fm.as_ref() else {
            continue;
        };
        let Some(vocab_value) = entries
            .iter()
            .find(|(key, _)| key == "vocab")
            .map(|(_, value)| value)
        else {
            continue;
        };
        let Fm::Map(groups) = vocab_value else {
            continue;
        };
        for (key, values) in groups {
            let entry = vocab.entry(key.clone()).or_default();
            for value in as_list(Some(values)) {
                entry.insert(py_str(value));
            }
        }
    }
    vocab
}

fn services_vocab(root: &Path, vocab: &HashMap<String, BTreeSet<String>>) -> BTreeSet<String> {
    let mut services = set_of(SERVICES);
    if let Some(declared) = vocab.get("service").filter(|values| !values.is_empty()) {
        services.extend(declared.iter().cloned());
        return services;
    }
    let docs_root = root.join("docs");
    if docs_root.exists() {
        collect_dir_names(&docs_root, &mut services);
    }
    for top in CODE_DIRS {
        let dir = root.join(top);
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                    services.insert(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
    }
    services
}

fn collect_dir_names(dir: &Path, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            out.insert(entry.file_name().to_string_lossy().into_owned());
            collect_dir_names(&entry.path(), out);
        }
    }
}

pub fn execute(root: &Path, paths: Option<&[String]>) -> LintResult {
    execute_with(root, paths, false)
}

fn execute_with(root: &Path, paths: Option<&[String]>, force_filesystem: bool) -> LintResult {
    let corpus = if force_filesystem {
        Corpus::load_no_git(root)
    } else {
        Corpus::load(root)
    };
    let known = corpus.known();
    let vocab = project_vocab(&corpus);
    let node_types: BTreeSet<String> = set_of(NODE_TYPES)
        .into_iter()
        .chain(vocab.get("node_type").cloned().unwrap_or_default())
        .collect();
    let statuses: BTreeSet<String> = set_of(STATUSES)
        .into_iter()
        .chain(vocab.get("status").cloned().unwrap_or_default())
        .collect();
    let link_keys: BTreeSet<String> = set_of(LINK_KEYS)
        .into_iter()
        .chain(vocab.get("link").cloned().unwrap_or_default())
        .collect();
    let services = services_vocab(root, &vocab);
    let by_key: HashMap<&str, &Doc> = corpus
        .docs
        .iter()
        .map(|doc| (doc.key.as_str(), doc))
        .collect();
    let selected: Option<BTreeSet<&str>> =
        paths.map(|paths| paths.iter().map(String::as_str).collect());
    let mut issues: Vec<Issue> = Vec::new();
    let mut out_links: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut in_links: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut edges_by_doc: HashMap<String, Vec<(String, String, String)>> = HashMap::new();

    for doc in &corpus.docs {
        let rel = &doc.key;
        let edges = doc_edges(doc, &known);
        let mut outs = BTreeSet::new();
        for (dst, _, kind) in &edges {
            if kind == "doc" {
                outs.insert(dst.clone());
                in_links.entry(dst.clone()).or_default().insert(rel.clone());
            }
        }
        out_links.insert(rel.clone(), outs);
        edges_by_doc.insert(rel.clone(), edges);
        if !in_kb(rel) {
            continue;
        }
        for href in md_links(doc.body()) {
            let first = href.split_whitespace().next().unwrap_or("");
            let section = first.split('#').next().unwrap_or("");
            if section.ends_with(".md")
                && !first.starts_with("http")
                && !first.starts_with("mailto:")
                && resolve_link(rel, first, &known).is_none()
                && !code_path_exists(root, rel, first)
            {
                issues.push(issue("ERR", "I4", rel, format!("битая ссылка → {first}")));
            }
        }
    }

    // I5 — every docs/ directory needs a README (or index.md).
    let mut docs_dirs: BTreeSet<String> = BTreeSet::new();
    for doc in &corpus.docs {
        if !doc.key.starts_with("docs/") {
            continue;
        }
        if let Some((parent, _)) = doc.key.rsplit_once('/') {
            docs_dirs.insert(parent.to_owned());
        }
    }
    for dir in docs_dirs {
        let path = root.join(&dir);
        if !path.join("README.md").exists() && !path.join("index.md").exists() {
            issues.push(issue(
                "WARN",
                "I5",
                &format!("{dir}/"),
                "нет README.md (индекс папки)",
            ));
        }
    }

    for doc in &corpus.docs {
        let rel = &doc.key;
        if selected
            .as_ref()
            .is_some_and(|set| !set.contains(rel.as_str()))
        {
            continue;
        }
        if !rel.starts_with("docs/") {
            continue;
        }
        let fm = doc.fm.as_ref();
        let node_type = doc.meta.node_type.as_str();
        let fm_empty = fm.map(|value| !value.truthy()).unwrap_or(true);
        if fm_empty || node_type.is_empty() {
            let parts: BTreeSet<&str> = rel
                .split('/')
                .skip(1)
                .take(rel.split('/').count().saturating_sub(2))
                .collect();
            let name = rel.rsplit('/').next().unwrap_or(rel);
            if parts.iter().any(|part| BEARING_DIRS.contains(part))
                && !matches!(name, "README.md" | "index.md" | "log.md")
            {
                issues.push(issue("ERR", "I1", rel, "нет frontmatter с node_type"));
            }
            continue;
        }
        if !node_types.contains(node_type) {
            issues.push(issue(
                "ERR",
                "I2",
                rel,
                format!("node_type='{node_type}' вне словаря"),
            ));
        }
        for service in &doc.meta.service {
            if !services.contains(service) && !service.starts_with('_') {
                issues.push(issue(
                    "WARN",
                    "I2",
                    rel,
                    format!("service='{service}' вне словаря"),
                ));
            }
        }
        let status = doc.meta.status.as_str();
        if !status.is_empty() && !statuses.contains(status) {
            issues.push(issue(
                "WARN",
                "I2",
                rel,
                format!("status='{status}' вне словаря"),
            ));
        }
        for (link_type, _) in fm_links(fm) {
            if !link_keys.contains(&link_type) {
                issues.push(issue(
                    "WARN",
                    "I2",
                    rel,
                    format!("тип связи '{link_type}' вне словаря"),
                ));
            }
        }
        let outs_empty = out_links.get(rel).map(BTreeSet::is_empty).unwrap_or(true);
        let ins_empty = in_links.get(rel).map(BTreeSet::is_empty).unwrap_or(true);
        if LOAD_BEARING.contains(&node_type) && outs_empty && ins_empty && fm_links(fm).is_empty() {
            issues.push(issue(
                "WARN",
                "I3",
                rel,
                "сирота — нет связей (ни in, ни out)",
            ));
        }
        if let Some(edges) = edges_by_doc.get(rel) {
            for (dst, link_type, kind) in edges {
                if link_type == "supersedes" && kind == "doc" {
                    let target_status = by_key
                        .get(dst.as_str())
                        .map(|target| target.meta.status.as_str())
                        .unwrap_or("");
                    if !matches!(target_status, "deprecated" | "archived") {
                        issues.push(issue(
                            "WARN",
                            "I6",
                            rel,
                            format!("supersedes {dst}, но он не deprecated/archived"),
                        ));
                    }
                }
                if kind == "code" {
                    if dst.ends_with(".md") && !code_path_exists(root, rel, dst) {
                        issues.push(issue(
                            "ERR",
                            "I4",
                            rel,
                            format!("links.{link_type} → {dst} — нет такого дока"),
                        ));
                    } else if !code_path_exists(root, rel, dst) {
                        issues.push(issue(
                            "WARN",
                            "I7",
                            rel,
                            format!("links.{link_type} → {dst} — путь не существует"),
                        ));
                    }
                }
            }
        }
        if doc.meta.stale {
            let when = fm
                .and_then(|value| value.get("stale_after"))
                .map(py_str)
                .unwrap_or_else(|| "None".to_owned());
            issues.push(issue(
                "WARN",
                "I8",
                rel,
                format!("stale_after={when} прошёл — перепроверь"),
            ));
        }
    }

    if selected.is_none() {
        issues.extend(lint_entry(root));
    }
    LintResult {
        issues,
        checked: corpus.len(),
    }
}

fn issue(level: &'static str, code: &'static str, path: &str, msg: impl Into<String>) -> Issue {
    Issue {
        level,
        code,
        path: path.to_owned(),
        msg: msg.into(),
    }
}

/// I9 — entry point: AGENTS.md holds the rules and links the KB index;
/// CLAUDE.md only imports it.
fn lint_entry(root: &Path) -> Vec<Issue> {
    let agents = root.join("AGENTS.md");
    let claude = root.join("CLAUDE.md");
    let has_docs = root.join("docs").is_dir();
    let mut out = Vec::new();
    if !agents.exists() {
        if claude.exists() {
            out.push(issue(
                "WARN",
                "I9",
                "CLAUDE.md",
                "вход только в CLAUDE.md — перенеси правила в AGENTS.md, в CLAUDE.md оставь @AGENTS.md",
            ));
        } else if has_docs {
            out.push(issue(
                "WARN",
                "I9",
                "AGENTS.md",
                "нет точки входа AGENTS.md",
            ));
        }
        return out;
    }
    let text = fs::read(&agents)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    if has_docs && !AGENTS_INDEX_RE.is_match(&text) {
        out.push(issue(
            "WARN",
            "I9",
            "AGENTS.md",
            "нет ссылки на индекс базы знаний (docs/README.md или <папка>/README.md)",
        ));
    }
    if claude.exists() {
        let claude_text = fs::read(&claude)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if !AGENTS_IMPORT_RE.is_match(&claude_text) {
            out.push(issue(
                "WARN",
                "I9",
                "CLAUDE.md",
                "не подключает AGENTS.md строкой @AGENTS.md",
            ));
        }
    }
    out
}

pub struct BaselineResult {
    pub head: usize,
    pub base: usize,
    pub fresh: Vec<Issue>,
    pub grew: bool,
}

pub fn baseline(root: &Path, reference: &str) -> Result<BaselineResult, String> {
    let head = execute(root, None);
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["archive", "--format=tar", reference])
        .output()
        .map_err(|error| format!("git archive {reference}: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git archive {reference}: {}", stderr.trim()));
    }
    let scratch = TempDir::new("gitmark-base-")
        .map_err(|error| format!("git archive {reference}: {error}"))?;
    extract_tar(&output.stdout, scratch.path())
        .map_err(|error| format!("git archive {reference}: {error}"))?;
    let base = execute_with(scratch.path(), None, true);

    let mut remaining: HashMap<(String, String, String), usize> = HashMap::new();
    for issue in &head.issues {
        *remaining
            .entry((issue.code.to_owned(), issue.path.clone(), issue.msg.clone()))
            .or_insert(0) += 1;
    }
    for issue in &base.issues {
        remaining
            .entry((issue.code.to_owned(), issue.path.clone(), issue.msg.clone()))
            .and_modify(|count| *count = count.saturating_sub(1));
    }
    let mut fresh = Vec::new();
    for issue in &head.issues {
        let key = (issue.code.to_owned(), issue.path.clone(), issue.msg.clone());
        if let Some(count) = remaining.get_mut(&key) {
            if *count > 0 {
                *count -= 1;
                fresh.push(issue.clone());
            }
        }
    }
    Ok(BaselineResult {
        head: head.issues.len(),
        base: base.issues.len(),
        fresh,
        grew: head.issues.len() > base.issues.len(),
    })
}

fn tar_text(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn tar_size(bytes: &[u8]) -> Result<usize, String> {
    if bytes.first().is_some_and(|byte| byte & 0x80 != 0) {
        let mut value: u64 = 0;
        for (index, byte) in bytes.iter().enumerate() {
            let byte = if index == 0 { byte & 0x7f } else { *byte };
            value = value
                .checked_mul(256)
                .and_then(|value| value.checked_add(byte as u64))
                .ok_or_else(|| "размер tar переполнен".to_owned())?;
        }
        return usize::try_from(value).map_err(|_| "размер tar переполнен".to_owned());
    }
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim_matches(|ch: char| ch == ' ' || ch == '\0');
    if text.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(text, 8).map_err(|_| format!("неверный размер tar: {text}"))
}

fn pax_path(data: &[u8]) -> Result<Option<String>, String> {
    let mut index = 0usize;
    while index < data.len() {
        let Some(space) = data[index..].iter().position(|byte| *byte == b' ') else {
            break;
        };
        let length_text = std::str::from_utf8(&data[index..index + space])
            .map_err(|_| "неверный pax-заголовок".to_owned())?;
        let length: usize = length_text
            .trim()
            .parse()
            .map_err(|_| "неверная длина pax-заголовка".to_owned())?;
        if length == 0 || index + length > data.len() {
            break;
        }
        let record = &data[index + space + 1..index + length];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Some(equal) = record.iter().position(|byte| *byte == b'=') {
            let key = &record[..equal];
            if key == b"path" {
                return Ok(Some(
                    String::from_utf8_lossy(&record[equal + 1..]).into_owned(),
                ));
            }
        }
        index += length;
    }
    Ok(None)
}

fn safe_join(dest: &Path, name: &str) -> Option<PathBuf> {
    let mut out = dest.to_path_buf();
    let mut pushed = false;
    for component in Path::new(name).components() {
        match component {
            Component::Normal(part) => {
                out.push(part);
                pushed = true;
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    pushed.then_some(out)
}

fn extract_tar(bytes: &[u8], dest: &Path) -> Result<(), String> {
    let mut offset = 0usize;
    let mut pax_override: Option<String> = None;
    let mut gnu_long: Option<String> = None;
    while offset + 512 <= bytes.len() {
        let header = &bytes[offset..offset + 512];
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let mut name = tar_text(&header[0..100]);
        let size = tar_size(&header[124..136])?;
        let typeflag = header[156];
        let prefix = tar_text(&header[345..500]);
        if !prefix.is_empty() {
            name = format!("{prefix}/{name}");
        }
        let data_start = offset + 512;
        let data_end = data_start
            .checked_add(size)
            .ok_or_else(|| "размер tar переполнен".to_owned())?;
        if data_end > bytes.len() {
            return Err("оборванный tar-архив".to_owned());
        }
        let data = &bytes[data_start..data_end];
        offset = data_start + size.div_ceil(512) * 512;
        match typeflag {
            b'x' => {
                pax_override = pax_path(data)?;
                continue;
            }
            b'g' | b'K' => continue,
            b'L' => {
                gnu_long = Some(tar_text(data));
                continue;
            }
            _ => {}
        }
        let final_name = gnu_long
            .take()
            .or_else(|| pax_override.take())
            .unwrap_or(name);
        let Some(path) = safe_join(dest, &final_name) else {
            continue;
        };
        if typeflag == b'5' {
            fs::create_dir_all(&path).map_err(|error| error.to_string())?;
        } else if matches!(typeflag, b'0' | 0 | b'7') {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            fs::write(&path, data).map_err(|error| error.to_string())?;
        } else if typeflag == b'2' {
            let linkname = tar_text(&header[157..257]);
            if let Some(relative) = safe_link_name(dest, &path, &linkname) {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                }
                #[cfg(unix)]
                std::os::unix::fs::symlink(&relative, &path).map_err(|error| error.to_string())?;
                #[cfg(not(unix))]
                let _ = relative;
            }
        } else if typeflag == b'1' {
            let linkname = tar_text(&header[157..257]);
            if let (Some(source), Some(parent)) = (safe_join(dest, &linkname), path.parent()) {
                if source.exists() {
                    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
                    fs::hard_link(&source, &path).map_err(|error| error.to_string())?;
                }
            }
        }
    }
    Ok(())
}

/// A safe relative symlink target: it must stay inside the extraction root.
fn safe_link_name(dest: &Path, path: &Path, linkname: &str) -> Option<PathBuf> {
    let link = Path::new(linkname);
    if link.is_absolute() {
        return None;
    }
    let relative = path.strip_prefix(dest).ok()?;
    let mut depth = relative
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter(|component| matches!(component, Component::Normal(_)))
                .count() as isize
        })
        .unwrap_or(0);
    for component in link.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(link.to_path_buf())
}

pub fn render_text(result: &LintResult) -> String {
    let mut out = String::new();
    let mut sorted: Vec<&Issue> = result.issues.iter().collect();
    sorted.sort_by(|a, b| {
        let level = |value: &str| if value == "ERR" { 0u8 } else { 1u8 };
        (level(a.level), a.code, a.path.as_str()).cmp(&(level(b.level), b.code, b.path.as_str()))
    });
    let mut codes: BTreeMap<&str, usize> = BTreeMap::new();
    for issue in &sorted {
        *codes.entry(issue.code).or_insert(0) += 1;
        let color = if issue.level == "ERR" {
            "\x1b[31m"
        } else {
            "\x1b[33m"
        };
        out.push_str(&format!(
            "{color}{}\x1b[0m \x1b[90m{}\x1b[0m {} — {}\n",
            issue.level, issue.code, issue.path, issue.msg
        ));
    }
    let errors = result.errors();
    let warnings = result.warnings();
    let summary = if codes.is_empty() {
        "—".to_owned()
    } else {
        codes
            .iter()
            .map(|(code, count)| format!("{code}×{count}"))
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let mark = if errors == 0 && warnings == 0 {
        "\x1b[32m✓ чисто\x1b[0m".to_owned()
    } else {
        format!("\x1b[31m{errors} ERR\x1b[0m · \x1b[33m{warnings} WARN\x1b[0m")
    };
    out.push_str(&format!(
        "\n{mark}  ({} файлов · {summary})\n",
        result.checked
    ));
    out
}

pub fn render_json(result: &LintResult) -> String {
    let issues: Vec<Json> = result
        .issues
        .iter()
        .map(|issue| {
            let mut row = Json::obj();
            row.push("level", issue.level);
            row.push("code", issue.code);
            row.push("path", issue.path.clone());
            row.push("msg", issue.msg.clone());
            row
        })
        .collect();
    let mut root = Json::obj();
    root.push("errors", result.errors());
    root.push("warnings", result.warnings());
    root.push("checked", result.checked);
    root.push("issues", Json::Arr(issues));
    root.pretty(1)
}

pub fn format_baseline(compared: &BaselineResult, reference: &str) -> String {
    let mut out = String::new();
    for issue in &compared.fresh {
        let color = if issue.level == "ERR" {
            "\x1b[31m"
        } else {
            "\x1b[33m"
        };
        out.push_str(&format!(
            "{color}{}\x1b[0m \x1b[90m{}\x1b[0m {} — {}\n",
            issue.level, issue.code, issue.path, issue.msg
        ));
    }
    let verdict = if compared.grew {
        "\x1b[31mвыросло\x1b[0m"
    } else {
        "\x1b[32mне выросло\x1b[0m"
    };
    out.push_str(&format!(
        "\n{verdict}: {reference} {} → сейчас {} · новых {}\n",
        compared.base,
        compared.head,
        compared.fresh.len()
    ));
    out
}
