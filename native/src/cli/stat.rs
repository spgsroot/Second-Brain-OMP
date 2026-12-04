//! `stat` and the index summary shared with `index`.

use serde_json::Value;

#[derive(Clone, Debug)]
pub struct Diagnostic {
    pub path: String,
    pub diagnostic: String,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub indexed: bool,
    pub stale_schema: bool,
    pub files: i64,
    pub bytes: i64,
    pub chunks: i64,
    pub links: i64,
    pub typed_links: i64,
    pub areas: i64,
    pub trigram: bool,
    pub types: Vec<(String, i64)>,
    pub diagnostic_count: i64,
    pub diagnostics: Vec<Diagnostic>,
}

impl Stats {
    /// Read the JSON contract of `Engine::index_stats`.
    pub fn from_value(value: &Value) -> Self {
        let object = value.as_object();
        let get = |key: &str| object.and_then(|map| map.get(key));
        let integer = |key: &str| get(key).and_then(Value::as_i64).unwrap_or(0);
        let types = get("types")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let pair = item.as_array()?;
                        let name = pair.first()?.as_str()?.to_owned();
                        let count = pair.get(1)?.as_i64()?;
                        Some((name, count))
                    })
                    .collect()
            })
            .unwrap_or_default();
        let diagnostics: Vec<Diagnostic> = get("diagnostics")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        Some(Diagnostic {
                            path: item.get("path")?.as_str()?.to_owned(),
                            diagnostic: item.get("diagnostic")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let diagnostic_count = get("diagnosticCount")
            .and_then(Value::as_i64)
            .unwrap_or(diagnostics.len() as i64);
        Self {
            indexed: get("indexed").and_then(Value::as_bool).unwrap_or(false),
            stale_schema: get("stale_schema")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            files: integer("files"),
            bytes: integer("bytes"),
            chunks: integer("chunks"),
            links: integer("links"),
            typed_links: integer("typed_links"),
            areas: integer("areas"),
            trigram: get("trigram").and_then(Value::as_bool).unwrap_or(false),
            types,
            diagnostic_count,
            diagnostics,
        }
    }
}

/// Malformed-frontmatter diagnostics for stderr; stdout summaries stay
/// upstream-compatible. The engine exposes at most 100 detailed entries.
pub fn format_diagnostics(stats: &Stats) -> String {
    let mut out = String::new();
    for diagnostic in &stats.diagnostics {
        out.push_str(&format!(
            "frontmatter: {}: {}\n",
            diagnostic.path, diagnostic.diagnostic
        ));
    }
    if stats.diagnostic_count > stats.diagnostics.len() as i64 {
        out.push_str(&format!(
            "frontmatter: {} documents with diagnostics (first {} shown)\n",
            stats.diagnostic_count,
            stats.diagnostics.len()
        ));
    }
    out
}

/// `✓ index: N файлов · N чанков · N ссылок · trigram=on|OFF → .gitmark/index.db`
pub fn format_index(stats: &Stats) -> String {
    format!(
        "✓ index: {} файлов · {} чанков · {} ссылок · trigram={} → {}",
        stats.files,
        stats.chunks,
        stats.links,
        if stats.trigram { "on" } else { "OFF" },
        crate::cli::DB_REL
    )
}

/// `GitMark · …` two-line stat block.
pub fn format_stat(stats: &Stats) -> String {
    let types = if stats.types.is_empty() {
        "—".to_owned()
    } else {
        stats
            .types
            .iter()
            .map(|(name, count)| format!("{name}:{count}"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    format!(
        "GitMark · {} файлов · {} папок · {} чанков · {} ссылок ({} типизир.) · {} KB · trigram={}\n  типы: {}",
        stats.files,
        stats.areas,
        stats.chunks,
        stats.links,
        stats.typed_links,
        stats.bytes / 1024,
        if stats.trigram { "on" } else { "off" },
        types
    )
}
