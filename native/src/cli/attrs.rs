//! `attrs`: keep `.gitattributes` merging README indexes with `merge=union`.

use std::fs;
use std::io;
use std::path::Path;

use crate::cli::util::{atomic_write_str, py_splitlines};

const UNION_LINES: &[&str] = &[
    "docs/**/README.md merge=union",
    "docs/**/index.md merge=union",
    "docs/README.md merge=union",
];
const HEADER: &str = "# gitmark: индексы базы знаний склеиваются при слиянии";

pub struct AttrsResult {
    pub missing: Vec<String>,
    pub written: bool,
}

pub fn execute(root: &Path, write: bool) -> io::Result<AttrsResult> {
    let path = root.join(".gitattributes");
    let text = if path.exists() {
        fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let have = py_splitlines(&text);
    let missing: Vec<String> = UNION_LINES
        .iter()
        .filter(|line| !have.iter().any(|present| present == *line))
        .map(|line| (*line).to_owned())
        .collect();
    let mut written = false;
    if write && !missing.is_empty() {
        let tail = if have.is_empty() || have.last().is_some_and(String::is_empty) {
            ""
        } else {
            "\n"
        };
        let content = format!("{text}{tail}{HEADER}\n{}\n", missing.join("\n"));
        atomic_write_str(&path, &content)?;
        written = true;
    }
    Ok(AttrsResult { missing, written })
}
