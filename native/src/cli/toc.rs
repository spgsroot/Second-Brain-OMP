//! `toc`: rebuild generated `<!-- gitmark:toc -->` blocks in folder indexes.

use std::fs;
use std::io;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::cli::doc::{Corpus, Doc};
use crate::cli::util::atomic_write_str;

pub const TOC_OPEN: &str = "<!-- gitmark:toc -->";
pub const TOC_CLOSE: &str = "<!-- /gitmark:toc -->";
const INDEX_NAMES: &[&str] = &["README.md", "index.md"];

static TOC_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?s){}.*?{}",
        regex::escape(TOC_OPEN),
        regex::escape(TOC_CLOSE)
    ))
    .expect("toc regex")
});

pub struct TocResult {
    pub checked: usize,
    pub stale: Vec<String>,
    pub written: bool,
}

pub fn execute(root: &Path, write: bool) -> io::Result<TocResult> {
    let corpus = Corpus::load(root);
    let mut entries: Vec<&Doc> = corpus.docs.iter().collect();
    entries.sort_by(|a, b| a.key.cmp(&b.key));
    let mut stale = Vec::new();
    let mut checked = 0usize;
    for doc in &entries {
        let name = doc.key.rsplit('/').next().unwrap_or(&doc.key);
        if !INDEX_NAMES.contains(&name) {
            continue;
        }
        let path = root.join(&doc.key);
        let text = fs::read_to_string(&path)?;
        if !text.contains(TOC_OPEN) {
            continue;
        }
        checked += 1;
        let folder = path.parent().unwrap_or(root);
        let block = toc_block(root, folder, &entries);
        let new_text = TOC_RE.replacen(&text, 1, block.as_str());
        if new_text.as_ref() != text {
            stale.push(doc.key.clone());
            if write {
                atomic_write_str(&path, new_text.as_ref())?;
            }
        }
    }
    Ok(TocResult {
        checked,
        stale,
        written: write,
    })
}

fn toc_block(root: &Path, folder: &Path, entries: &[&Doc]) -> String {
    let mut lines = vec![TOC_OPEN.to_owned()];
    lines.extend(toc_lines(root, folder, entries));
    lines.push(TOC_CLOSE.to_owned());
    lines.join("\n")
}

/// One row per direct document and per subfolder index in `folder`.
fn toc_lines(root: &Path, folder: &Path, entries: &[&Doc]) -> Vec<String> {
    let mut rows: Vec<(String, &Doc)> = Vec::new();
    for doc in entries {
        let path = root.join(&doc.key);
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
        let Some(name) = name else {
            continue;
        };
        if path.parent() == Some(folder) && !INDEX_NAMES.contains(&name.as_str()) {
            rows.push((name, doc));
        } else if path.parent().and_then(Path::parent) == Some(folder)
            && INDEX_NAMES.contains(&name.as_str())
        {
            let parent_name = path
                .parent()
                .and_then(Path::file_name)
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            rows.push((format!("{parent_name}/{name}"), doc));
        }
    }
    rows.into_iter()
        .map(|(href, doc)| {
            let description = doc.meta.description.trim().replace('\n', " ");
            format!(
                "- [{}]({}){}",
                doc.meta.title,
                href,
                if description.is_empty() {
                    String::new()
                } else {
                    format!(" — {description}")
                }
            )
        })
        .collect()
}
