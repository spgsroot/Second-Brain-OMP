//! `secrets`: token/key/password shapes in the Markdown KB, values masked.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::cli::doc::{in_kb, iter_md};
use crate::cli::util::py_splitlines;

struct Pattern {
    name: &'static str,
    regex: Regex,
    group: usize,
}

static PATTERNS: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    vec![
        Pattern {
            name: "private-key",
            regex: Regex::new(r"-----BEGIN [A-Z ]*PRIVATE KEY-----").expect("private key regex"),
            group: 0,
        },
        Pattern {
            name: "openai-key",
            regex: Regex::new(r"\bsk-(?:proj-|ant-)?[A-Za-z0-9_-]{20,}").expect("openai regex"),
            group: 0,
        },
        Pattern {
            name: "github-token",
            regex: Regex::new(r"\bgh[pousr]_[A-Za-z0-9]{30,}").expect("github regex"),
            group: 0,
        },
        Pattern {
            name: "gitlab-token",
            regex: Regex::new(r"\bglpat-[A-Za-z0-9_-]{20,}").expect("gitlab regex"),
            group: 0,
        },
        Pattern {
            name: "slack-token",
            regex: Regex::new(r"\bxox[abprs]-[A-Za-z0-9-]{10,}").expect("slack regex"),
            group: 0,
        },
        Pattern {
            name: "aws-key",
            regex: Regex::new(r"\bAKIA[0-9A-Z]{16}\b").expect("aws regex"),
            group: 0,
        },
        Pattern {
            name: "bearer",
            regex: Regex::new(r"(?i)\bbearer\s+[A-Za-z0-9._~+/=-]{24,}").expect("bearer regex"),
            group: 0,
        },
        Pattern {
            name: "assigned-secret",
            regex: Regex::new(
                r#"(?i)\b(?:password|passwd|secret|token|api[_-]?key)\s*[:=]\s*['"]?([^\s'"<>`]{8,})"#,
            )
            .expect("assigned secret regex"),
            group: 1,
        },
        Pattern {
            name: "url-credentials",
            regex: Regex::new(r"\b[a-z][a-z0-9+.-]*://[^/\s:@]+:[^/\s:@]{4,}@")
                .expect("url credentials regex"),
            group: 0,
        },
    ]
});

static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:\$\{?[A-Z_]+\}?|<[^>]*>|x{4,}|\*{4,}|\.{3,}|your[_-].*|changeme|example.*|placeholder.*)$",
    )
    .expect("placeholder regex")
});

pub struct SecretsResult {
    pub checked: usize,
    /// `(path, line, kind, masked value)`
    pub found: Vec<(String, usize, &'static str, String)>,
}

pub fn execute(root: &Path, files: &[String]) -> io::Result<SecretsResult> {
    let targets: Vec<(String, PathBuf)> = if files.is_empty() {
        iter_md(root)
            .into_iter()
            .filter(|rel| in_kb(rel))
            .map(|rel| {
                let path = root.join(&rel);
                (rel, path)
            })
            .collect()
    } else {
        files
            .iter()
            .map(|rel| {
                let path = Path::new(rel);
                let path = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    root.join(path)
                };
                (rel.clone(), path)
            })
            .collect()
    };
    let mut found = Vec::new();
    for (rel, path) in &targets {
        let Ok(bytes) = fs::read(path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for (line_number, line) in py_splitlines(&text).iter().enumerate() {
            for pattern in PATTERNS.iter() {
                for captures in pattern.regex.captures_iter(line) {
                    let Some(value) = captures.get(pattern.group) else {
                        continue;
                    };
                    let value = value.as_str();
                    if PLACEHOLDER_RE.is_match(value.trim()) {
                        continue;
                    }
                    found.push((rel.clone(), line_number + 1, pattern.name, mask(value)));
                }
            }
        }
    }
    Ok(SecretsResult {
        checked: targets.len(),
        found,
    })
}

fn mask(value: &str) -> String {
    let length = value.chars().count();
    if length > 8 {
        let prefix: String = value.chars().take(4).collect();
        format!("{prefix}…{length}")
    } else {
        "…".to_owned()
    }
}
