//! `search`: raw ranked hits from the shared engine, formatted like
//! `cmd_search` (one row per file, best section first).

use crate::cli::json::Json;
use crate::engine::Engine;

#[derive(Debug, serde::Deserialize)]
pub struct Hit {
    pub path: String,
    pub line: i64,
    pub heading: String,
    pub snippet: String,
    pub score: f64,
    pub via: String,
    pub title: String,
    pub node_type: String,
    pub status: String,
    pub trust: String,
    pub stale: bool,
}

pub fn execute(
    engine: &mut Engine,
    query: &str,
    k: i64,
    types: Option<&[String]>,
    statuses: Option<&[String]>,
    services: Option<&[String]>,
    scope: &str,
) -> crate::Result<Vec<Hit>> {
    // Python slices the fused list (`sorted[:k]`), so k=0 is empty and a
    // negative k drops |k| results from the tail. `search_raw_all` supplies the
    // untruncated fused list with upstream's per-channel candidate limit.
    let values = if k == 0 {
        Vec::new()
    } else if k < 0 {
        let mut values = engine.search_raw_all(query, types, statuses, services, scope)?;
        let drop = usize::try_from(k.unsigned_abs()).unwrap_or(usize::MAX);
        if drop >= values.len() {
            values.clear();
        } else {
            values.truncate(values.len() - drop);
        }
        values
    } else {
        engine.search_raw(query, k as usize, types, statuses, services, scope)?
    };
    let mut hits = Vec::with_capacity(values.len());
    for value in values {
        hits.push(serde_json::from_value(value)?);
    }
    Ok(hits)
}

pub fn format_text(hits: &[Hit]) -> String {
    if hits.is_empty() {
        return "ничего не найдено\n".to_owned();
    }
    let mut out = String::new();
    for hit in hits {
        let head = if hit.heading.is_empty() {
            String::new()
        } else {
            format!(" › {}", hit.heading)
        };
        let mut labels: Vec<&str> = Vec::new();
        if !hit.node_type.is_empty() {
            labels.push(&hit.node_type);
        }
        if !hit.status.is_empty() {
            labels.push(&hit.status);
        }
        if hit.stale {
            labels.push("stale");
        }
        if hit.trust == "human" {
            labels.push("✓human");
        }
        let tags = if labels.is_empty() {
            String::new()
        } else {
            format!(" \x1b[36m{}\x1b[0m", labels.join(" "))
        };
        let snippet: String = hit.snippet.chars().take(200).collect();
        out.push_str(&format!(
            "\x1b[32m{}:{}\x1b[0m{}{}  \x1b[90m[{}]\x1b[0m\n   {}\n",
            hit.path, hit.line, head, tags, hit.via, snippet
        ));
    }
    out
}

pub fn to_json(hits: &[Hit]) -> String {
    let rows: Vec<Json> = hits.iter().map(hit_to_json).collect();
    Json::Arr(rows).pretty(2)
}

fn hit_to_json(hit: &Hit) -> Json {
    let mut row = Json::obj();
    row.push("path", hit.path.clone());
    row.push("line", hit.line);
    row.push("heading", hit.heading.clone());
    row.push("snippet", hit.snippet.clone());
    row.push("score", hit.score);
    row.push("via", hit.via.clone());
    row.push("title", hit.title.clone());
    row.push("node_type", hit.node_type.clone());
    row.push("status", hit.status.clone());
    row.push("trust", hit.trust.clone());
    row.push("stale", hit.stale);
    row
}
