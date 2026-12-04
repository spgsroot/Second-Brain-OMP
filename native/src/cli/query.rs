//! `query`: structural questions over frontmatter, read straight from
//! Markdown (the index is not consulted), matching `cmd_query`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::cli::doc::{self, area_of, as_list, fm_links, py_str, Corpus, Fm};
use crate::cli::json::Json;
use crate::cli::util::csv;

static COND_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(!)?([\w.\-]+)(?:(!=|>=|<=|=|~|>|<)(.*)|(\?))?$").expect("condition regex")
});

pub struct QueryOutput {
    pub total: usize,
    pub matched: usize,
    pub rows: Vec<Vec<(String, Fm)>>,
    pub counts: Option<Vec<(String, usize)>>,
}

pub fn execute(
    root: &Path,
    conds: &[String],
    count_by: Option<&str>,
) -> Result<QueryOutput, String> {
    let corpus = Corpus::load(root);
    let mut rows: Vec<Vec<(String, Fm)>> = Vec::new();
    let mut total = 0usize;
    for doc in &corpus.docs {
        if doc.fm.is_none() {
            continue;
        }
        total += 1;
        let record = doc_record(doc);
        let mut keep = true;
        for cond in conds {
            if !match_cond(&record, cond)? {
                keep = false;
                break;
            }
        }
        if keep {
            rows.push(record);
        }
    }
    let matched = rows.len();
    let counts = count_by.map(|key| {
        let mut order: Vec<String> = Vec::new();
        let mut counts: HashMap<String, usize> = HashMap::new();
        for row in &rows {
            let values = get_path(row, key);
            let display: Vec<String> = if values.is_empty() {
                vec!["(нет)".to_owned()]
            } else {
                values.into_iter().map(py_str).collect()
            };
            for value in display {
                if let Some(count) = counts.get_mut(&value) {
                    *count += 1;
                } else {
                    order.push(value.clone());
                    counts.insert(value, 1);
                }
            }
        }
        let mut most: Vec<(String, usize)> = order
            .into_iter()
            .map(|value| {
                let count = counts[&value];
                (value, count)
            })
            .collect();
        most.sort_by_key(|item| std::cmp::Reverse(item.1));
        most
    });
    Ok(QueryOutput {
        total,
        matched,
        rows,
        counts,
    })
}

/// `doc_record`: frontmatter plus computed fields, in upstream key order.
pub fn doc_record(doc: &doc::Doc) -> Vec<(String, Fm)> {
    let mut record = match doc.fm.clone() {
        Some(Fm::Map(entries)) => entries,
        _ => Vec::new(),
    };
    set(&mut record, "path", Fm::Str(doc.rel.clone()));
    set(&mut record, "area", Fm::Str(area_of(&doc.rel)));
    set(&mut record, "type", Fm::Str(doc.meta.node_type.clone()));
    set(
        &mut record,
        "node_type",
        Fm::Str(doc.meta.node_type.clone()),
    );
    set(&mut record, "title", Fm::Str(doc.meta.title.clone()));
    set(&mut record, "trust", Fm::Str(doc.meta.trust.to_owned()));
    set(&mut record, "stale", Fm::Bool(doc.meta.stale));
    record
}

fn set(record: &mut Vec<(String, Fm)>, key: &str, value: Fm) {
    if let Some(entry) = record.iter_mut().find(|(k, _)| k == key) {
        entry.1 = value;
    } else {
        record.push((key.to_owned(), value));
    }
}

/// `_get_path`: dotted lookup through mappings and sequences.
pub fn get_path<'a>(record: &'a [(String, Fm)], key: &str) -> Vec<&'a Fm> {
    let mut parts = key.split('.');
    let first = parts.next().unwrap_or("");
    let Some((_, root_value)) = record.iter().find(|(k, _)| k == first) else {
        return Vec::new();
    };
    let mut values: Vec<&Fm> = match root_value {
        Fm::Seq(items) => items.iter().collect(),
        other => vec![other],
    };
    for part in parts {
        let mut next: Vec<&Fm> = Vec::new();
        for value in values {
            let items: Vec<&Fm> = match value {
                Fm::Seq(items) => items.iter().collect(),
                other => vec![other],
            };
            for item in items {
                if let Fm::Map(entries) = item {
                    if let Some((_, found)) = entries.iter().find(|(k, _)| k == part) {
                        match found {
                            Fm::Seq(items) => next.extend(items.iter()),
                            other => next.push(other),
                        }
                    }
                }
            }
        }
        values = next;
    }
    values
        .into_iter()
        .filter(|value| !is_empty_value(value))
        .collect()
}

fn is_empty_value(value: &Fm) -> bool {
    matches!(value, Fm::Null) || matches!(value, Fm::Str(text) if text.is_empty())
}

/// `match_cond`: `key=val`, `key!=val`, `key~sub`, `key>val`, `key<val`,
/// `key?`, `!key`, alternatives via `|`.
pub fn match_cond(record: &[(String, Fm)], cond: &str) -> Result<bool, String> {
    let cond = cond.trim();
    let Some(captures) = COND_RE.captures(cond) else {
        return Err(format!(
            "не понял условие: {cond:?} (ожидаю key=val, key!=val, key~sub, key>val, key<val, key?, !key)"
        ));
    };
    let negated = captures.get(1).is_some();
    let key = captures.get(2).map(|m| m.as_str()).unwrap_or("");
    let operator = captures.get(3).map(|m| m.as_str());
    let exists = captures.get(5).is_some();
    let values: Vec<String> = get_path(record, key)
        .into_iter()
        .map(|value| py_str(value).to_lowercase())
        .collect();
    if negated && operator.is_none() {
        return Ok(values.is_empty());
    }
    if exists || operator.is_none() {
        return Ok(!values.is_empty());
    }
    let raw = captures.get(4).map(|m| m.as_str()).unwrap_or("");
    let expected = raw.trim().trim_matches(['\'', '"']).to_lowercase();
    let alternatives: Vec<&str> = expected.split('|').map(str::trim).collect();
    let operator = operator.unwrap_or("=");
    match operator {
        "=" => Ok(values
            .iter()
            .any(|value| alternatives.iter().any(|alt| alt == value))),
        "!=" => Ok(!values
            .iter()
            .any(|value| alternatives.iter().any(|alt| alt == value))),
        "~" => Ok(values
            .iter()
            .any(|value| alternatives.iter().any(|alt| value.contains(alt)))),
        _ => {
            let cmp: fn(&str, &str) -> bool = match operator {
                ">" => |a, b| a > b,
                "<" => |a, b| a < b,
                ">=" => |a, b| a >= b,
                "<=" => |a, b| a <= b,
                _ => |_, _| false,
            };
            Ok(values.iter().any(|value| cmp(value, &expected)))
        }
    }
}

pub fn render_json(output: &QueryOutput) -> String {
    let mut root = Json::obj();
    root.push("total", output.total);
    root.push("matched", output.matched);
    let rows: Vec<Json> = output
        .rows
        .iter()
        .map(|row| {
            Json::Obj(
                row.iter()
                    .map(|(key, value)| (key.clone(), fm_to_json(value)))
                    .collect(),
            )
        })
        .collect();
    root.push("rows", Json::Arr(rows));
    if let Some(counts) = &output.counts {
        root.push(
            "counts",
            Json::Arr(
                counts
                    .iter()
                    .map(|(value, count)| {
                        Json::Arr(vec![Json::str(value), Json::Int(*count as i64)])
                    })
                    .collect(),
            ),
        );
    }
    root.pretty(1)
}

pub fn render_text(output: &QueryOutput, fields: &str) -> String {
    let mut out = String::new();
    if let Some(counts) = &output.counts {
        for (value, count) in counts {
            out.push_str(&format!("{count:>5}  {value}\n"));
        }
    } else {
        let fields = csv(Some(fields)).unwrap_or_default();
        for row in &output.rows {
            let cells: Vec<String> = fields
                .iter()
                .map(|field| {
                    let values = get_path(row, field);
                    if values.is_empty() {
                        "—".to_owned()
                    } else {
                        values
                            .into_iter()
                            .map(py_str)
                            .collect::<Vec<String>>()
                            .join(", ")
                    }
                })
                .collect();
            out.push_str(&cells.join("  "));
            out.push('\n');
        }
    }
    out.push_str(&format!(
        "\n{} из {} документов с frontmatter\n",
        output.matched, output.total
    ));
    out
}

fn fm_to_json(value: &Fm) -> Json {
    match value {
        Fm::Null => Json::Null,
        Fm::Bool(value) => Json::Bool(*value),
        Fm::Int(value) => Json::Int(*value),
        Fm::Float(value) => Json::Float(*value),
        Fm::Str(value) => Json::Str(value.clone()),
        Fm::Seq(items) => Json::Arr(items.iter().map(fm_to_json).collect()),
        Fm::Map(entries) => Json::Obj(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), fm_to_json(value)))
                .collect(),
        ),
    }
}

// `fm_links` and `as_list` are re-exported through `doc`; referenced here to
// keep the imports honest for downstream modules that use this file's helpers.
#[allow(dead_code)]
fn _keep_imports(fm: Option<&Fm>) -> usize {
    as_list(fm).len() + fm_links(fm).len()
}
