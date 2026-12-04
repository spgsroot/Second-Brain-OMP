//! `health`: KB scorecard — typing, description, links, trust, stale, duplicates.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use crate::cli::doc::{
    code_path_exists, doc_edges, fm_links, md_links, resolve_link, Corpus, Doc, Fm,
};
use crate::cli::json::Json;
use crate::cli::util::py_round;

static WHITESPACE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s+").expect("whitespace regex"));

pub struct Health {
    pub docs: usize,
    pub indexes: usize,
    pub all_md: usize,
    pub typed_pct: i64,
    pub title_pct: i64,
    pub description_pct: i64,
    pub updated_pct: i64,
    pub typed_links_pct: i64,
    pub code_links_pct: i64,
    pub orphans: usize,
    pub broken_links: usize,
    pub stale: usize,
    pub trust: Vec<(String, usize)>,
    pub duplicate_groups: usize,
    pub duplicates: Vec<Vec<String>>,
    pub types: Vec<(String, usize)>,
    pub score: i64,
}

fn percentage(count: usize, total: usize) -> i64 {
    py_round(100.0 * count as f64 / total as f64)
}

fn counter_insert(counter: &mut Vec<(String, usize)>, key: &str) {
    match counter.iter_mut().find(|(name, _)| name == key) {
        Some((_, count)) => *count += 1,
        None => counter.push((key.to_owned(), 1)),
    }
}

pub fn execute(root: &Path) -> Health {
    let corpus = Corpus::load(root);
    let known = corpus.known();
    let scope: Vec<&Doc> = {
        let docs: Vec<&Doc> = corpus
            .docs
            .iter()
            .filter(|doc| doc.key.starts_with("docs/"))
            .collect();
        if docs.is_empty() {
            corpus.docs.iter().collect()
        } else {
            docs
        }
    };
    let content: Vec<&Doc> = scope
        .iter()
        .copied()
        .filter(|doc| {
            let name = doc.key.rsplit('/').next().unwrap_or(&doc.key);
            !matches!(name, "README.md" | "index.md" | "log.md")
        })
        .collect();
    let total = content.len().max(1);
    let typed: Vec<&Doc> = content
        .iter()
        .copied()
        .filter(|doc| !doc.meta.node_type.is_empty())
        .collect();
    let typed_count = typed.len();

    let mut linked_in: HashMap<String, usize> = HashMap::new();
    let mut edges_by_doc: HashMap<String, Vec<(String, String, String)>> = HashMap::new();
    for doc in &corpus.docs {
        let edges = doc_edges(doc, &known);
        for (destination, _, kind) in &edges {
            if kind == "doc" {
                *linked_in.entry(destination.clone()).or_insert(0) += 1;
            }
        }
        edges_by_doc.insert(doc.key.clone(), edges);
    }
    let orphans = content
        .iter()
        .filter(|doc| {
            edges_by_doc
                .get(&doc.key)
                .map(Vec::is_empty)
                .unwrap_or(true)
                && linked_in.get(&doc.key).copied().unwrap_or(0) == 0
        })
        .count();

    let mut broken_links = 0usize;
    for doc in &scope {
        for href in md_links(doc.body()) {
            let first = href.split_whitespace().next().unwrap_or("");
            let section = href.split('#').next().unwrap_or("");
            if section.ends_with(".md")
                && !href.starts_with("http")
                && resolve_link(&doc.key, first, &known).is_none()
                && !code_path_exists(root, &doc.key, first)
            {
                broken_links += 1;
            }
        }
    }

    let mut groups: HashMap<String, Vec<String>> = HashMap::new();
    let mut group_order: Vec<String> = Vec::new();
    for doc in &corpus.docs {
        let body = WHITESPACE_RE.replace_all(doc.body(), " ");
        let body = body.trim();
        if body.chars().count() > 200 {
            // Upstream hashes with SHA-1; SHA-256 is already linked and groups
            // duplicates identically. Only the grouping matters, never the digest.
            let mut hasher = Sha256::new();
            hasher.update(body.as_bytes());
            let mut digest = String::with_capacity(64);
            for byte in hasher.finalize() {
                let _ = write!(digest, "{byte:02x}");
            }
            match groups.get_mut(&digest) {
                Some(paths) => paths.push(doc.key.clone()),
                None => {
                    group_order.push(digest.clone());
                    groups.insert(digest, vec![doc.key.clone()]);
                }
            }
        }
    }
    let duplicates: Vec<Vec<String>> = group_order
        .into_iter()
        .filter_map(|digest| groups.remove(&digest))
        .filter(|paths| paths.len() > 1)
        .collect();

    let mut trust: Vec<(String, usize)> = Vec::new();
    for doc in &content {
        counter_insert(&mut trust, doc.meta.trust);
    }

    let mut type_counter: Vec<(String, usize)> = Vec::new();
    for doc in &typed {
        counter_insert(&mut type_counter, &doc.meta.node_type);
    }
    type_counter.sort_by_key(|item| std::cmp::Reverse(item.1));

    let title_count = content
        .iter()
        .filter(|doc| {
            doc.fm
                .as_ref()
                .and_then(|fm| fm.get("title"))
                .is_some_and(Fm::truthy)
        })
        .count();
    let description_count = content
        .iter()
        .filter(|doc| {
            let fm = doc.fm.as_ref();
            fm.and_then(|fm| fm.get("description"))
                .is_some_and(Fm::truthy)
                || fm.and_then(|fm| fm.get("summary")).is_some_and(Fm::truthy)
        })
        .count();
    let updated_count = content
        .iter()
        .filter(|doc| {
            let Some(fm) = doc.fm.as_ref() else {
                return false;
            };
            fm.get("updated").is_some_and(Fm::truthy)
                || matches!(fm.get("generated"), Some(Fm::Map(_)))
        })
        .count();
    let typed_links_count = content
        .iter()
        .filter(|doc| !fm_links(doc.fm.as_ref()).is_empty())
        .count();
    let code_links_count = content
        .iter()
        .filter(|doc| {
            edges_by_doc
                .get(&doc.key)
                .is_some_and(|edges| edges.iter().any(|(_, _, kind)| kind == "code"))
        })
        .count();
    let stale = content.iter().filter(|doc| doc.meta.stale).count();

    let typed_pct = percentage(typed_count, total);
    let title_pct = percentage(title_count, total);
    let description_pct = percentage(description_count, total);
    let updated_pct = percentage(updated_count, total);
    let typed_links_pct = percentage(typed_links_count, total);
    let code_links_pct = percentage(code_links_count, total);
    let orphan_pct = percentage(orphans, total);
    let broken_component = if broken_links == 0 {
        100
    } else {
        (100i64 - 5 * broken_links as i64).max(0)
    };
    let score = 0.30 * typed_pct as f64
        + 0.10 * title_pct as f64
        + 0.10 * description_pct as f64
        + 0.10 * updated_pct as f64
        + 0.15 * typed_links_pct as f64
        + 0.15 * (100 - orphan_pct) as f64
        + 0.10 * broken_component as f64;

    Health {
        docs: content.len(),
        indexes: scope.len() - content.len(),
        all_md: corpus.len(),
        typed_pct,
        title_pct,
        description_pct,
        updated_pct,
        typed_links_pct,
        code_links_pct,
        orphans,
        broken_links,
        stale,
        trust,
        duplicate_groups: duplicates.len(),
        duplicates,
        types: type_counter,
        score: py_round(score),
    }
}

pub fn render_json(health: &Health) -> String {
    let mut root = Json::obj();
    root.push("docs", health.docs);
    root.push("indexes", health.indexes);
    root.push("all_md", health.all_md);
    root.push("typed_pct", health.typed_pct);
    root.push("title_pct", health.title_pct);
    root.push("description_pct", health.description_pct);
    root.push("updated_pct", health.updated_pct);
    root.push("typed_links_pct", health.typed_links_pct);
    root.push("code_links_pct", health.code_links_pct);
    root.push("orphans", health.orphans);
    root.push("broken_links", health.broken_links);
    root.push("stale", health.stale);
    root.push(
        "trust",
        Json::Obj(
            health
                .trust
                .iter()
                .map(|(name, count)| (name.clone(), Json::Int(*count as i64)))
                .collect(),
        ),
    );
    root.push("duplicate_groups", health.duplicate_groups);
    root.push(
        "duplicates",
        Json::Arr(
            health
                .duplicates
                .iter()
                .take(10)
                .map(|group| Json::Arr(group.iter().map(Json::str).collect()))
                .collect(),
        ),
    );
    root.push(
        "types",
        Json::Arr(
            health
                .types
                .iter()
                .map(|(name, count)| Json::Arr(vec![Json::str(name), Json::Int(*count as i64)]))
                .collect(),
        ),
    );
    root.push("score", health.score);
    root.pretty(1)
}

pub fn render_text(health: &Health) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "GitMark health · {}/100 · {} доков (+{} индексов)\n",
        health.score, health.docs, health.indexes
    ));
    out.push_str(&format!(
        "  типизировано {}% · title {}% · description {}% · updated {}%\n",
        health.typed_pct, health.title_pct, health.description_pct, health.updated_pct
    ));
    out.push_str(&format!(
        "  типизир. связи {}% · связь с кодом {}% · сирот {} · битых ссылок {}\n",
        health.typed_links_pct, health.code_links_pct, health.orphans, health.broken_links
    ));
    out.push_str(&format!(
        "  trust {} · stale {} · дублей {}\n",
        python_dict_repr(&health.trust),
        health.stale,
        health.duplicate_groups
    ));
    for group in health.duplicates.iter().take(5) {
        out.push_str(&format!("    дубль: {}\n", group.join(" = ")));
    }
    let types = if health.types.is_empty() {
        "—".to_owned()
    } else {
        health
            .types
            .iter()
            .map(|(name, count)| format!("{name}:{count}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    out.push_str(&format!("  типы: {types}\n"));
    out
}

fn python_dict_repr(entries: &[(String, usize)]) -> String {
    let body: Vec<String> = entries
        .iter()
        .map(|(key, value)| format!("'{key}': {value}"))
        .collect();
    format!("{{{}}}", body.join(", "))
}
