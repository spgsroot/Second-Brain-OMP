//! GitMark 0.3.1 ranking core: markdown sections, FTS5 channels, RRF fusion.
//!
//! SQL, weights, priors, snippet markers and stemming mirror the pinned upstream
//! snapshot (`tools/upstream/ontoship/gitmark.py`) so ranked order and metadata fields
//! stay compatible. The index is persistent; this module only owns search tables and
//! ranking, never the corpus scan.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};

use crate::model::Document;
use crate::policy::now_secs;

const RRF_K: f64 = 5.0;
const W_CHUNK: f64 = 1.0;
const W_DOC: f64 = 0.5;
const W_PHRASE: f64 = 0.6;
const W_FUZZY: f64 = 0.5;
const PRIOR_TYPED: f64 = 1.3;
const PRIOR_INDEX: f64 = 0.7;
const PRIOR_RETIRED: f64 = 0.6;
const PRIOR_STALE: f64 = 0.85;
const HUB_NAMES: [&str; 3] = ["changelog.md", "log.md", "history.md"];
const HISTORICAL_TYPES: [&str; 2] = ["plan", "report"];

const STOPWORDS_TEXT: &str = r"
и в во не что он на я с со как а то все она так его но да ты к у же вы за бы по только ее её мне
было вот от меня еще ещё нет о об из ему теперь когда ли если уже или ни быть был него до вас
опять уж вам ведь там потом себя ничего ей может они тут где есть надо ней для мы тебя их чем
была сам чтоб без чего раз тоже себе под будет ж тогда кто этот того потому этого какой какая
какие каким каких какую здесь этом один мой тем чтобы нее сейчас были куда зачем всех можно при
после над больше тот через эти нас про всего них много три эту эта это моя свою этой перед лучше
том нельзя такой им более всегда между почему нужно надо сколько чтобы ли как-то который которая
которые если именно сделать делать
a an the and or but if of to in on at by for with from as is are was were be been being do does
did how what where which who whom why when can could should would will shall may might must i we
you he she it they our your my me us this that these those there here into about than then so not
no have has had get got its it's any some all each just also
";

// Longest matching ending wins, so declaration order is irrelevant.
const RU_END: &[&str] = &[
    "ями",
    "ами",
    "иями",
    "ией",
    "иях",
    "ях",
    "ах",
    "ов",
    "ев",
    "ей",
    "ий",
    "ый",
    "ой",
    "ая",
    "яя",
    "ое",
    "ее",
    "ые",
    "ие",
    "ых",
    "их",
    "ого",
    "его",
    "ому",
    "ему",
    "ыми",
    "ими",
    "ом",
    "ем",
    "ам",
    "ям",
    "ую",
    "юю",
    "ть",
    "ться",
    "ется",
    "ются",
    "ет",
    "ют",
    "ит",
    "ят",
    "ил",
    "ила",
    "ило",
    "или",
    "ешь",
    "ишь",
    "ете",
    "ите",
    "ся",
    "ость",
    "ости",
    "остью",
    "ения",
    "ение",
    "ений",
    "ением",
    "ениям",
    "ированный",
    "ировать",
    "ирование",
    "ующий",
    "ующая",
    "ующие",
    "а",
    "я",
    "о",
    "е",
    "ы",
    "и",
    "у",
    "ю",
    "ь",
    "й",
];
const EN_END: &[&str] = &[
    "ations", "ation", "ings", "ing", "ments", "ment", "ness", "ies", "ied", "ers", "er", "es",
    "ed", "ly", "s",
];

static HEADING_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(#{1,6})\s+(.+?)\s*#*$").expect("heading regex"));
static WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_-]+").expect("word regex"));
static PATH_SEP_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[/_.\-]+").expect("path separator regex"));
static STOPWORDS: LazyLock<HashSet<&'static str>> =
    LazyLock::new(|| STOPWORDS_TEXT.split_whitespace().collect());

#[derive(Clone, Copy)]
pub(crate) enum Scope {
    All,
    Live,
    History,
}

pub(crate) struct SearchFilter<'a> {
    pub types: Option<&'a [String]>,
    pub statuses: Option<&'a [String]>,
    pub services: Option<&'a [String]>,
    pub scope: Scope,
}

impl<'a> SearchFilter<'a> {
    fn clause(&self) -> (String, Vec<String>) {
        let mut parts: Vec<String> = Vec::new();
        let mut values: Vec<String> = Vec::new();
        if let Some(types) = self.types.filter(|types| !types.is_empty()) {
            parts.push(format!("node_type IN ({})", placeholders(types.len())));
            values.extend(types.iter().cloned());
        }
        if let Some(statuses) = self.statuses.filter(|statuses| !statuses.is_empty()) {
            parts.push(format!("status IN ({})", placeholders(statuses.len())));
            values.extend(statuses.iter().cloned());
        }
        if let Some(services) = self.services.filter(|services| !services.is_empty()) {
            let any: Vec<String> = services
                .iter()
                .map(|_| "instr(',' || service || ',', ',' || ? || ',') > 0".to_string())
                .collect();
            parts.push(format!("({})", any.join(" OR ")));
            values.extend(services.iter().cloned());
        }
        match self.scope {
            Scope::All => {}
            Scope::Live => parts.push(format!(
                "node_type NOT IN ('{}','{}')",
                HISTORICAL_TYPES[0], HISTORICAL_TYPES[1]
            )),
            Scope::History => parts.push(format!(
                "node_type IN ('{}','{}')",
                HISTORICAL_TYPES[0], HISTORICAL_TYPES[1]
            )),
        }
        if parts.is_empty() {
            (String::new(), values)
        } else {
            (
                format!(
                    " AND path IN (SELECT id FROM documents WHERE {})",
                    parts.join(" AND ")
                ),
                values,
            )
        }
    }
}

fn placeholders(count: usize) -> String {
    std::iter::repeat_n("?", count)
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) struct RankRow {
    pub path: String,
    pub line: usize,
    pub heading: String,
    pub snippet: String,
    pub score: f64,
    pub via: String,
    pub title: String,
    pub node_type: String,
    pub status: String,
    pub trust: String,
    pub stale: bool,
    pub revision: String,
    pub text: String,
}

struct Chunk {
    line: usize,
    heading: String,
    body: String,
}

/// Split markdown into `(line, heading, body)` sections. Fence lines toggle code mode;
/// headings inside fences do not split. Indented fences count, unindented closing too.
fn chunk_md(text: &str, line_offset: usize) -> Vec<Chunk> {
    let mut out = Vec::new();
    let mut cur_line = 1 + line_offset;
    let mut cur_heading = String::new();
    let mut cur_body: Vec<&str> = Vec::new();
    let mut in_fence = false;
    for (idx, ln) in text.split('\n').enumerate() {
        let i = idx + 1 + line_offset;
        if ln.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        let caps = if in_fence {
            None
        } else {
            HEADING_RE.captures(ln)
        };
        if let Some(caps) = caps {
            if !cur_body.is_empty() || !cur_heading.is_empty() {
                out.push(Chunk {
                    line: cur_line,
                    heading: cur_heading,
                    body: cur_body.join("\n"),
                });
            }
            cur_line = i;
            cur_heading = caps[2].trim().to_string();
            cur_body = vec![ln];
        } else {
            cur_body.push(ln);
        }
    }
    if cur_body.iter().any(|l| !l.trim().is_empty()) || !cur_heading.is_empty() {
        out.push(Chunk {
            line: cur_line,
            heading: cur_heading,
            body: cur_body.join("\n"),
        });
    }
    out
}

pub(crate) fn chunk_count(doc: &Document) -> usize {
    chunk_md(&doc.body, doc.line_offset).len()
}

fn has_cyrillic(w: &str) -> bool {
    w.chars().any(|c| ('а'..='я').contains(&c) || c == 'ё')
}

/// Light ru/en stemmer: cut one ending, keep a stem of at least 4 characters.
fn stem(w: &str) -> String {
    if w.chars().count() <= 4 {
        return w.to_string();
    }
    let endings = if has_cyrillic(w) { RU_END } else { EN_END };
    let mut stemmed = w;
    let mut best = 0;
    for e in endings {
        if let Some(rest) = w.strip_suffix(e) {
            let n = e.chars().count();
            if rest.chars().count() >= 4 && n > best {
                stemmed = rest;
                best = n;
            }
        }
    }
    stemmed.to_string()
}

/// Significant query terms: lowercased words, stopwords dropped (all kept if none are left).
fn query_terms(query: &str) -> Vec<String> {
    let words: Vec<String> = WORD_RE
        .find_iter(query)
        .map(|m| m.as_str().to_lowercase().trim_matches('-').to_string())
        .filter(|w| w.chars().count() >= 2)
        .collect();
    let significant: Vec<&String> = words
        .iter()
        .filter(|w| !STOPWORDS.contains(w.as_str()))
        .collect();
    let source: Vec<&String> = if significant.is_empty() {
        words.iter().collect()
    } else {
        significant
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for w in source {
        if seen.insert(w.clone()) {
            out.push(w.clone());
        }
    }
    out
}

/// 4-character windows of the significant terms; trigram FTS turns them into fuzzy phrases.
fn fuzzy_grams(terms: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for w in terms {
        let chars: Vec<char> = w.chars().collect();
        if chars.len() < 4 {
            continue;
        }
        for i in 0..=chars.len() - 4 {
            let win: String = chars[i..i + 4].iter().collect();
            if win.contains('"') || !seen.insert(win.clone()) {
                continue;
            }
            out.push(win);
        }
    }
    out
}

/// `re.split('[/_.-]+', rel_without_extension)` joined with spaces.
fn path_words(rel: &str) -> String {
    let base = rel.rsplit_once('.').map_or(rel, |(head, _)| head);
    PATH_SEP_RE.split(base).collect::<Vec<_>>().join(" ")
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn parse_line(s: &str) -> usize {
    s.trim()
        .parse::<i64>()
        .ok()
        .filter(|v| *v >= 1)
        .map_or(1, |v| v as usize)
}

fn is_hub(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    HUB_NAMES.contains(&name.as_str())
}

fn round5(value: f64) -> f64 {
    (value * 100_000.0).round() / 100_000.0
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Chunk,
    Doc,
    Phrase,
    Fuzzy,
}

impl Channel {
    fn name(self) -> &'static str {
        match self {
            Channel::Chunk => "chunk",
            Channel::Doc => "doc",
            Channel::Phrase => "phrase",
            Channel::Fuzzy => "fuzzy",
        }
    }
}

/// Row selected as a path's best chunk in one channel, resolved after fusion.
struct BestRef {
    rowid: i64,
    channel: Channel,
}

struct Best {
    line: usize,
    heading: String,
    snippet: String,
}

#[derive(Default)]
struct Meta {
    title: String,
    node_type: String,
    status: String,
    trust: String,
    stale_at: Option<f64>,
}

pub(crate) fn create_search_tables(conn: &Connection) -> rusqlite::Result<bool> {
    conn.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS fts USING fts5(path UNINDEXED, lineno UNINDEXED, \
             heading, body, tokenize='unicode61 remove_diacritics 2');\
         CREATE VIRTUAL TABLE IF NOT EXISTS dfts USING fts5(path UNINDEXED, title, meta, \
             tokenize='unicode61 remove_diacritics 2');",
    )?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='tri')",
        [],
        |row| row.get(0),
    )?;
    if exists {
        return Ok(true);
    }
    match conn.execute_batch(
        "CREATE VIRTUAL TABLE tri USING fts5(path UNINDEXED, lineno UNINDEXED, body, \
             tokenize='trigram');",
    ) {
        Ok(()) => Ok(true),
        Err(error) if error.to_string().to_lowercase().contains("tokenizer") => Ok(false),
        Err(error) => Err(error),
    }
}

/// Insert one document's sections and document-level FTS row. The caller owns `documents`.
pub(crate) fn insert_doc_fts(
    conn: &Connection,
    doc: &Document,
    doc_rowid: i64,
    has_trigram: bool,
) -> rusqlite::Result<usize> {
    let chunks = chunk_md(&doc.body, doc.line_offset);
    {
        let mut fts =
            conn.prepare_cached("INSERT INTO fts(path,lineno,heading,body) VALUES(?,?,?,?)")?;
        let mut tri = if has_trigram {
            Some(conn.prepare_cached("INSERT INTO tri(rowid,path,lineno,body) VALUES(?,?,?,?)")?)
        } else {
            None
        };
        let mut map = conn.prepare_cached("INSERT INTO doc_chunks(doc_id,rowid) VALUES(?,?)")?;
        for chunk in &chunks {
            let lineno = chunk.line.to_string();
            fts.execute(params![doc.id, lineno, chunk.heading, chunk.body])?;
            let rowid = conn.last_insert_rowid();
            map.execute(params![doc.id, rowid])?;
            if let Some(tri) = tri.as_mut() {
                tri.execute(params![
                    rowid,
                    doc.id,
                    lineno,
                    format!("{}\n{}", chunk.heading, chunk.body)
                ])?;
            }
        }
    }
    let meta = format!(
        "{} {} {} {}",
        doc.description,
        doc.tags.join(" "),
        doc.aliases.join(" "),
        path_words(&doc.id)
    );
    conn.execute(
        "INSERT INTO dfts(rowid,path,title,meta) VALUES(?,?,?,?)",
        params![doc_rowid, doc.id, doc.title, meta],
    )?;
    Ok(chunks.len())
}

pub(crate) fn delete_doc_fts(
    conn: &Connection,
    path: &str,
    doc_rowid: i64,
    has_trigram: bool,
) -> rusqlite::Result<()> {
    if has_trigram {
        conn.execute(
            "DELETE FROM tri WHERE rowid IN (SELECT rowid FROM doc_chunks WHERE doc_id=?)",
            [path],
        )?;
    }
    conn.execute(
        "DELETE FROM fts WHERE rowid IN (SELECT rowid FROM doc_chunks WHERE doc_id=?)",
        [path],
    )?;
    conn.execute("DELETE FROM doc_chunks WHERE doc_id=?", [path])?;
    conn.execute("DELETE FROM dfts WHERE rowid=?", [doc_rowid])?;
    Ok(())
}

/// File ids for FTS rowids. Every search table row is mapped by `doc_chunks`
/// (and `documents` for the document table) when it is indexed.
fn rowid_paths(
    conn: &Connection,
    table: &str,
    column: &str,
    rowids: &[i64],
) -> rusqlite::Result<HashMap<i64, String>> {
    let mut out = HashMap::with_capacity(rowids.len());
    for batch in rowids.chunks(500) {
        let sql = format!(
            "SELECT rowid,{column} FROM {table} WHERE rowid IN ({})",
            placeholders(batch.len())
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params_from_iter(batch.iter()))?;
        while let Some(row) = rows.next()? {
            out.insert(row.get(0)?, row.get(1)?);
        }
    }
    Ok(out)
}

/// The candidate cut for one channel: all rowids whose `bm25` is at or above the
/// `n`th best score. FTS5 streams unsorted matches in rowid order, so ranking here
/// avoids a SQL sorter that would read the UNINDEXED path column of every hit.
fn score_rows(
    conn: &Connection,
    table: &str,
    score: &str,
    match_query: &str,
    filter: Option<&SearchFilter>,
    n: i64,
) -> rusqlite::Result<Vec<(i64, f64)>> {
    if n <= 0 {
        return Ok(Vec::new());
    }
    let (clause, filter_values) =
        filter.map_or_else(|| (String::new(), Vec::new()), |filter| filter.clause());
    let sql = format!("SELECT rowid,{score} FROM {table} WHERE {table} MATCH ?{clause}");
    let mut values: Vec<Value> = Vec::with_capacity(filter_values.len() + 1);
    values.push(Value::Text(match_query.to_string()));
    values.extend(filter_values.into_iter().map(Value::Text));
    let mut stmt = conn.prepare_cached(&sql)?;
    let mut rows = stmt.query(params_from_iter(values.iter()))?;
    let mut hits: Vec<(i64, f64)> = Vec::new();
    while let Some(row) = rows.next()? {
        hits.push((row.get(0)?, row.get(1)?));
    }
    let cut = n as usize;
    if hits.len() > cut {
        hits.select_nth_unstable_by(cut - 1, |a, b| {
            a.1.partial_cmp(&b.1).unwrap_or(Ordering::Equal)
        });
        let boundary = hits[cut - 1].1;
        hits.retain(|(_, score)| score.partial_cmp(&boundary) != Some(Ordering::Greater));
    }
    Ok(hits)
}

/// Exact channel cut: rows ordered by `(bm25, path)` with the score-only query above,
/// paths resolved for the surviving rowids, then equal scores ordered by path (and
/// rowid, the FTS scan order) before the final `n` rows are taken.
fn ranked_paths(
    conn: &Connection,
    table: &str,
    score: &str,
    match_query: &str,
    filter: Option<&SearchFilter>,
    n: i64,
) -> rusqlite::Result<Vec<(String, i64)>> {
    let hits = score_rows(conn, table, score, match_query, filter, n)?;
    let (path_table, path_column) = if table == "dfts" {
        ("documents", "id")
    } else {
        ("doc_chunks", "doc_id")
    };
    let rowids: Vec<i64> = hits.iter().map(|(rowid, _)| *rowid).collect();
    let mut paths = rowid_paths(conn, path_table, path_column, &rowids)?;
    let mut rows: Vec<(String, i64, f64)> = hits
        .into_iter()
        .filter_map(|(rowid, score)| paths.remove(&rowid).map(|path| (path, rowid, score)))
        .collect();
    rows.sort_by(|a, b| {
        a.2.partial_cmp(&b.2)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.1.cmp(&b.1))
    });
    rows.truncate(n as usize);
    Ok(rows
        .into_iter()
        .map(|(path, rowid, _)| (path, rowid))
        .collect())
}

/// Chunk text by rowid. FTS5's content table stores the declared columns in order
/// (`path,lineno,body`), so `c2` is the text the trigram index ranked.
fn tri_bodies(conn: &Connection, rowids: &[i64]) -> rusqlite::Result<HashMap<i64, String>> {
    let mut out = HashMap::with_capacity(rowids.len());
    for batch in rowids.chunks(500) {
        let sql = format!(
            "SELECT id,c2 FROM tri_content WHERE id IN ({})",
            placeholders(batch.len())
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params_from_iter(batch.iter()))?;
        while let Some(row) = rows.next()? {
            out.insert(row.get(0)?, row.get(1)?);
        }
    }
    Ok(out)
}

fn chunk_rows(
    conn: &Connection,
    match_query: &str,
    filter: Option<&SearchFilter>,
    n: i64,
) -> rusqlite::Result<Vec<(String, i64)>> {
    ranked_paths(conn, "fts", "bm25(fts,0,0,2.0,1.0)", match_query, filter, n)
}

fn doc_rows(
    conn: &Connection,
    match_query: &str,
    filter: Option<&SearchFilter>,
    n: i64,
) -> rusqlite::Result<Vec<(String, usize)>> {
    let hits = ranked_paths(conn, "dfts", "bm25(dfts,0,3.0,1.5)", match_query, filter, n)?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (path, _) in hits {
        if seen.insert(path.clone()) {
            let rank = out.len() + 1;
            out.push((path, rank));
        }
    }
    Ok(out)
}

fn phrase_rows(
    conn: &Connection,
    match_query: &str,
    filter: Option<&SearchFilter>,
    n: i64,
) -> rusqlite::Result<Vec<(String, i64)>> {
    ranked_paths(conn, "tri", "bm25(tri)", match_query, filter, n)
}

fn fuzzy_rows(
    conn: &Connection,
    match_query: &str,
    n: i64,
    grams: &[String],
    need: usize,
    filter: Option<&SearchFilter>,
) -> rusqlite::Result<Vec<(String, i64)>> {
    let hits = ranked_paths(conn, "tri", "bm25(tri)", match_query, filter, n)?;
    let rowids: Vec<i64> = hits.iter().map(|(_, rowid)| *rowid).collect();
    let bodies = tri_bodies(conn, &rowids)?;
    let mut out = Vec::new();
    for (path, rowid) in hits {
        let body = bodies.get(&rowid).map(String::as_str).unwrap_or_default();
        let lower = body.to_lowercase();
        let mut found = 0;
        for gram in grams {
            if lower.contains(gram.as_str()) {
                found += 1;
                if found >= need {
                    break;
                }
            }
        }
        if found >= need {
            out.push((path, rowid));
        }
    }
    Ok(out)
}

/// One rank per path per channel, in result order; first channel hit is the best chunk.
fn take(
    hits: Vec<(String, i64)>,
    channel: Channel,
    best: &mut HashMap<String, BestRef>,
) -> Vec<(String, usize)> {
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for (path, rowid) in hits {
        if !seen.insert(path.clone()) {
            continue;
        }
        if !best.contains_key(&path) {
            best.insert(path.clone(), BestRef { rowid, channel });
        }
        let rank = rows.len() + 1;
        rows.push((path, rank));
    }
    rows
}

fn chunk_best(
    stmt: &mut rusqlite::Statement<'_>,
    match_query: &str,
    rowid: i64,
) -> rusqlite::Result<Option<Best>> {
    let row: Option<(String, String, Option<String>)> = stmt
        .query_row(params![match_query, rowid], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    Ok(row.map(|(line, heading, snippet)| Best {
        line: parse_line(&line),
        heading,
        snippet: collapse(snippet.as_deref().unwrap_or("")),
    }))
}

fn tri_best(
    stmt: &mut rusqlite::Statement<'_>,
    match_query: &str,
    rowid: i64,
) -> rusqlite::Result<Option<Best>> {
    let row: Option<(String, Option<String>)> = stmt
        .query_row(params![match_query, rowid], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?;
    Ok(row.map(|(line, snippet)| Best {
        line: parse_line(&line),
        heading: String::new(),
        snippet: collapse(snippet.as_deref().unwrap_or("")),
    }))
}

fn first_chunk(stmt: &mut rusqlite::Statement<'_>, id: &str) -> rusqlite::Result<Best> {
    let row: Option<(String, String, String)> = stmt
        .query_row(params![id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .optional()?;
    Ok(match row {
        Some((line, heading, snippet)) => Best {
            line: parse_line(&line),
            heading,
            snippet: collapse(&snippet),
        },
        None => Best {
            line: 1,
            heading: String::new(),
            snippet: String::new(),
        },
    })
}

fn fuse(
    fused: &mut Vec<(String, f64)>,
    at: &mut HashMap<String, usize>,
    via: &mut HashMap<String, Vec<&'static str>>,
    rows: &[(String, usize)],
    weight: f64,
    channel: Channel,
) {
    for (path, rank) in rows {
        let add = weight / (RRF_K + *rank as f64);
        let index = match at.get(path) {
            Some(&index) => index,
            None => {
                at.insert(path.clone(), fused.len());
                fused.push((path.clone(), 0.0));
                fused.len() - 1
            }
        };
        fused[index].1 += add;
        let channels = via.entry(path.clone()).or_default();
        if !channels.contains(&channel.name()) {
            channels.push(channel.name());
        }
    }
}

fn load_meta(conn: &Connection, paths: &[&str]) -> rusqlite::Result<HashMap<String, Meta>> {
    let mut out = HashMap::with_capacity(paths.len());
    for batch in paths.chunks(500) {
        let sql = format!(
            "SELECT id,title,node_type,status,trust,stale_at FROM documents WHERE id IN ({})",
            placeholders(batch.len())
        );
        let values: Vec<Value> = batch
            .iter()
            .map(|path| Value::Text(path.to_string()))
            .collect();
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params_from_iter(values.iter()))?;
        while let Some(row) = rows.next()? {
            out.insert(
                row.get(0)?,
                Meta {
                    title: row.get(1)?,
                    node_type: row.get(2)?,
                    status: row.get(3)?,
                    trust: row.get(4)?,
                    stale_at: row.get(5)?,
                },
            );
        }
    }
    Ok(out)
}

fn load_texts(
    conn: &Connection,
    paths: &[&str],
) -> rusqlite::Result<HashMap<String, (String, String)>> {
    let mut out = HashMap::with_capacity(paths.len());
    for batch in paths.chunks(500) {
        let sql = format!(
            "SELECT id,revision,text FROM documents WHERE id IN ({})",
            placeholders(batch.len())
        );
        let values: Vec<Value> = batch
            .iter()
            .map(|path| Value::Text(path.to_string()))
            .collect();
        let mut stmt = conn.prepare_cached(&sql)?;
        let mut rows = stmt.query(params_from_iter(values.iter()))?;
        while let Some(row) = rows.next()? {
            out.insert(row.get(0)?, (row.get(1)?, row.get(2)?));
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) fn search(
    conn: &Connection,
    has_trigram: bool,
    query: &str,
    limit: usize,
    filter: Option<&SearchFilter>,
    need_text: bool,
) -> rusqlite::Result<Vec<RankRow>> {
    search_at(
        conn,
        has_trigram,
        query,
        limit,
        filter,
        need_text,
        now_secs(),
    )
}

/// Every fused file for the CLI's negative-k contract: candidate limit exactly 60 per
/// channel (Python `N = max(60, k*8)` with negative k), no final truncation.
pub(crate) fn search_all(
    conn: &Connection,
    has_trigram: bool,
    query: &str,
    filter: Option<&SearchFilter>,
) -> rusqlite::Result<Vec<RankRow>> {
    search_inner(conn, has_trigram, query, None, filter, false, now_secs())
}

fn search_inner(
    conn: &Connection,
    has_trigram: bool,
    query: &str,
    limit: Option<usize>,
    filter: Option<&SearchFilter>,
    need_text: bool,
    now: f64,
) -> rusqlite::Result<Vec<RankRow>> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let candidates = limit.map_or(60, |limit| limit.saturating_mul(8).max(60));
    let n = i64::try_from(candidates).unwrap_or(i64::MAX);
    let mut best: HashMap<String, BestRef> = HashMap::new();
    let mut fused: Vec<(String, f64)> = Vec::new();
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut via: HashMap<String, Vec<&'static str>> = HashMap::new();

    let terms = query_terms(query);
    let mut bm_q = None;
    if !terms.is_empty() {
        let match_query = terms
            .iter()
            .map(|term| format!("\"{}\"*", stem(term)))
            .collect::<Vec<_>>()
            .join(" OR ");
        let rows = take(
            chunk_rows(conn, &match_query, filter, n)?,
            Channel::Chunk,
            &mut best,
        );
        fuse(
            &mut fused,
            &mut at,
            &mut via,
            &rows,
            W_CHUNK,
            Channel::Chunk,
        );
        let rows = doc_rows(conn, &match_query, filter, n)?;
        fuse(&mut fused, &mut at, &mut via, &rows, W_DOC, Channel::Doc);
        bm_q = Some(match_query);
    }

    let mut phrase_q = None;
    if has_trigram && query.trim().chars().count() >= 3 {
        let match_query = format!("\"{}\"", query.replace('"', " ").trim());
        let rows = take(
            phrase_rows(conn, &match_query, filter, n)?,
            Channel::Phrase,
            &mut best,
        );
        fuse(
            &mut fused,
            &mut at,
            &mut via,
            &rows,
            W_PHRASE,
            Channel::Phrase,
        );
        phrase_q = Some(match_query);
    }

    let mut fuzzy_q = None;
    if has_trigram {
        let grams = fuzzy_grams(&terms);
        if !grams.is_empty() {
            let need = grams.len().div_ceil(5).max(1);
            let match_query = grams
                .iter()
                .map(|gram| format!("\"{}\"", gram))
                .collect::<Vec<_>>()
                .join(" OR ");
            let rows = take(
                fuzzy_rows(
                    conn,
                    &match_query,
                    n.saturating_mul(2),
                    &grams,
                    need,
                    filter,
                )?,
                Channel::Fuzzy,
                &mut best,
            );
            fuse(
                &mut fused,
                &mut at,
                &mut via,
                &rows,
                W_FUZZY,
                Channel::Fuzzy,
            );
            fuzzy_q = Some(match_query);
        }
    }

    if fused.is_empty() {
        return Ok(Vec::new());
    }

    let paths: Vec<&str> = fused.iter().map(|(path, _)| path.as_str()).collect();
    let mut metas = load_meta(conn, &paths)?;
    let default_meta = Meta::default();
    for (path, score) in fused.iter_mut() {
        let meta = metas.get(path.as_str()).unwrap_or(&default_meta);
        let mut factor = if meta.node_type.is_empty() {
            1.0
        } else {
            PRIOR_TYPED
        };
        if meta.node_type == "index" || is_hub(path) {
            factor *= PRIOR_INDEX;
        }
        if matches!(
            meta.status.as_str(),
            "deprecated" | "archived" | "superseded"
        ) {
            factor *= PRIOR_RETIRED;
        }
        if meta.stale_at.is_some_and(|at| now >= at) {
            factor *= PRIOR_STALE;
        }
        *score *= factor;
    }

    // Stable score sort: equal scores keep deterministic channel/rank order.
    let mut order: Vec<usize> = (0..fused.len()).collect();
    order.sort_by(|&a, &b| fused[b].1.total_cmp(&fused[a].1));

    let mut chunk_stmt = conn.prepare_cached(
        "SELECT lineno,heading,snippet(fts,3,'»','«','…',14) FROM fts \
         WHERE fts MATCH ? AND rowid = ?",
    )?;
    let mut tri_stmt = conn.prepare_cached(
        "SELECT lineno,snippet(tri,2,'»','«','…',14) FROM tri \
         WHERE tri MATCH ? AND rowid = ?",
    )?;
    let mut fallback = conn.prepare_cached(
        "SELECT lineno,heading,substr(body,1,240) FROM fts WHERE path=? \
             ORDER BY CAST(lineno AS INT) LIMIT 1",
    )?;
    let take = limit.unwrap_or(usize::MAX);
    let winner_ids: Vec<&str> = order
        .iter()
        .take(take)
        .map(|index| fused[*index].0.as_str())
        .collect();
    let mut texts = if need_text {
        load_texts(conn, &winner_ids)?
    } else {
        HashMap::new()
    };
    let mut out = Vec::with_capacity(take.min(fused.len()));
    for index in order.into_iter().take(take) {
        let id = std::mem::take(&mut fused[index].0);
        let resolved = match best.remove(&id) {
            Some(chosen) => {
                let match_query = match chosen.channel {
                    Channel::Chunk => bm_q.as_deref(),
                    Channel::Phrase => phrase_q.as_deref(),
                    Channel::Fuzzy => fuzzy_q.as_deref(),
                    Channel::Doc => None,
                };
                match (chosen.channel, match_query) {
                    (Channel::Chunk, Some(match_query)) => {
                        chunk_best(&mut chunk_stmt, match_query, chosen.rowid)?
                    }
                    (Channel::Phrase | Channel::Fuzzy, Some(match_query)) => {
                        tri_best(&mut tri_stmt, match_query, chosen.rowid)?
                    }
                    _ => None,
                }
            }
            None => None,
        };
        let hit = match resolved {
            Some(hit) => hit,
            None => first_chunk(&mut fallback, &id)?,
        };
        let meta = metas.remove(&id).unwrap_or_default();
        let (revision, text): (String, String) = texts.remove(&id).unwrap_or_default();
        let channels = via
            .get(&id)
            .map(|channels| channels.join("+"))
            .unwrap_or_default();
        out.push(RankRow {
            path: id,
            line: hit.line.max(1),
            heading: hit.heading,
            snippet: hit.snippet,
            score: round5(fused[index].1),
            via: channels,
            title: meta.title,
            node_type: meta.node_type,
            status: meta.status,
            trust: meta.trust,
            stale: meta.stale_at.is_some_and(|at| now >= at),
            revision,
            text,
        });
    }
    Ok(out)
}

pub(crate) fn search_at(
    conn: &Connection,
    has_trigram: bool,
    query: &str,
    limit: usize,
    filter: Option<&SearchFilter>,
    need_text: bool,
    now: f64,
) -> rusqlite::Result<Vec<RankRow>> {
    search_inner(
        conn,
        has_trigram,
        query,
        Some(limit),
        filter,
        need_text,
        now,
    )
}

/// In-memory index used only by ranking tests.
#[cfg(test)]
fn test_index(docs: &[Document]) -> (Connection, bool) {
    let conn = Connection::open_in_memory().expect("memory database");
    conn.execute_batch(
        "CREATE TABLE documents(rowid INTEGER PRIMARY KEY, id TEXT UNIQUE, title TEXT, \
             node_type TEXT, status TEXT, trust TEXT, stale_at REAL, revision TEXT, text TEXT, \
             service TEXT NOT NULL DEFAULT '');\
         CREATE TABLE doc_chunks(doc_id TEXT NOT NULL, rowid INTEGER PRIMARY KEY);\
         CREATE INDEX doc_chunks_doc ON doc_chunks(doc_id);\
         CREATE TABLE meta(k TEXT PRIMARY KEY, v TEXT NOT NULL);",
    )
    .expect("schema");
    let has_trigram = create_search_tables(&conn).expect("search tables");
    let mut order: Vec<&Document> = docs.iter().collect();
    order.sort_by(|a, b| a.id.cmp(&b.id));
    for doc in order {
        conn.execute(
            "INSERT INTO documents(id,title,node_type,status,trust,stale_at,revision,text) \
             VALUES(?,?,?,?,?,?,?,?)",
            params![
                doc.id,
                doc.title,
                doc.node_type,
                "",
                "unverified",
                doc.stale.then_some(0.0),
                "r",
                doc.body
            ],
        )
        .expect("document");
        let rowid = conn.last_insert_rowid();
        insert_doc_fts(&conn, doc, rowid, has_trigram).expect("fts");
    }
    (conn, has_trigram)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Ranked;

    fn doc(id: &str, body: &str) -> Document {
        Document {
            id: id.into(),
            title: String::new(),
            description: String::new(),
            aliases: Vec::new(),
            tags: Vec::new(),
            node_type: String::new(),
            stale: false,
            body: body.into(),
            line_offset: 0,
        }
    }

    fn ranked(docs: &[Document], query: &str, limit: usize) -> Vec<Ranked> {
        let (conn, has_trigram) = test_index(docs);
        search(&conn, has_trigram, query, limit, None, true)
            .expect("search")
            .into_iter()
            .map(|row| Ranked {
                id: row.path,
                heading: row.heading,
                line: row.line,
                snippet: row.snippet,
            })
            .collect()
    }

    #[test]
    fn chunks_follow_fences_and_line_offsets() {
        let text = "intro\n# A\ntext\n```\n# not heading\n```\n## B\nend\n";
        let chunks = chunk_md(text, 3);
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].line, 4);
        assert_eq!(chunks[0].heading, "");
        assert_eq!(chunks[0].body, "intro");
        assert_eq!(chunks[1].line, 5);
        assert_eq!(chunks[1].heading, "A");
        assert!(chunks[1].body.contains("# not heading"));
        assert_eq!(chunks[2].line, 10);
        assert_eq!(chunks[2].heading, "B");
        assert_eq!(chunks[2].body, "## B\nend\n");
    }

    #[test]
    fn chunks_keep_leading_blank_section() {
        let chunks = chunk_md("\n# H\nbody", 0);
        assert_eq!(chunks.len(), 2);
        assert_eq!(
            (
                chunks[0].line,
                chunks[0].heading.as_str(),
                chunks[0].body.as_str()
            ),
            (1, "", "")
        );
        assert_eq!((chunks[1].line, chunks[1].heading.as_str()), (2, "H"));
        assert!(chunk_md("", 0).is_empty());
        assert!(chunk_md("\n\n", 0).is_empty());
    }

    #[test]
    fn stems_russian_and_english() {
        assert_eq!(stem("деплоймента"), "деплоймент");
        assert_eq!(stem("деплойменты"), "деплоймент");
        assert_eq!(stem("deployments"), "deploy");
        assert_eq!(stem("firecracker"), "firecrack");
        assert_eq!(stem("test"), "test");
        assert_eq!(stem("ость"), "ость");
    }

    #[test]
    fn query_terms_drop_stopwords_but_keep_all_when_needed() {
        assert_eq!(query_terms("Где деплоймент?"), vec!["деплоймент"]);
        assert_eq!(
            query_terms("как это сделать"),
            vec!["как", "это", "сделать"]
        );
        assert!(query_terms("?!.,").is_empty());
        assert_eq!(query_terms("Deploy deploy DEPLOY"), vec!["deploy"]);
    }

    #[test]
    fn path_words_split_like_gitmark() {
        assert_eq!(
            path_words("docs/ops/deploy_notes-v2.md"),
            "docs ops deploy notes v2"
        );
        assert_eq!(path_words("README.md"), "README");
        assert_eq!(path_words("a--b.md"), "a b");
    }

    #[test]
    fn snippet_and_section_line() {
        let mut docs = vec![doc(
            "docs/section.md",
            "intro\n\n# Section\n\nneedle here\n",
        )];
        docs[0].line_offset = 3;
        let hits = ranked(&docs, "needle", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "docs/section.md");
        assert_eq!(hits[0].heading, "Section");
        assert_eq!(hits[0].line, 6);
        assert!(hits[0].snippet.contains("needle"), "{}", hits[0].snippet);
    }

    #[test]
    fn identical_docs_rank_in_insertion_order() {
        let docs = vec![
            doc("b/two.md", "same words here\n"),
            doc("a/one.md", "same words here\n"),
        ];
        let hits = ranked(&docs, "same words", 5);
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["a/one.md", "b/two.md"]);
    }

    #[test]
    fn typed_and_stale_priors_reorder_ties() {
        let mut typed = doc("docs/plain.md", "shared body words\n");
        typed.node_type = "runbook".into();
        let mut stale = doc("docs/alpha.md", "shared body words\n");
        stale.stale = true;
        let fresh = doc("docs/beta.md", "shared body words\n");
        let hits = ranked(&[fresh, stale, typed], "shared body", 5);
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["docs/plain.md", "docs/beta.md", "docs/alpha.md"]);
    }

    #[test]
    fn fuzzy_finds_typo() {
        let hit = ranked(
            &[doc("ops/firecracker.md", "firecracker runs in prod\n")],
            "firecraker",
            5,
        );
        assert_eq!(hit.len(), 1, "fuzzy channel should hit");
        assert_eq!(hit[0].id, "ops/firecracker.md");
        assert_eq!(hit[0].line, 1);
        assert_eq!(hit[0].heading, "");
        assert!(!hit[0].snippet.is_empty());
    }

    #[test]
    fn doc_channel_only_hit_uses_first_chunk() {
        let mut d = doc("docs/meta.md", "plain body without headings\n");
        d.title = "Zebra Protocol".into();
        let hits = ranked(&[d], "zebra", 5);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "docs/meta.md");
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].heading, "");
        assert_eq!(hits[0].snippet, "plain body without headings");
    }

    #[test]
    fn russian_prefix_morphology_matches() {
        let hits = ranked(
            &[doc("ops/deploy.md", "# Деплой\n\nДеплоймент идёт в прод\n")],
            "деплойменты",
            5,
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].heading, "Деплой");
        assert_eq!(hits[0].line, 1);
    }

    #[test]
    fn empty_and_punctuation_queries_return_nothing() {
        let hits = ranked(&[doc("a.md", "text here\n")], "", 5);
        assert!(hits.is_empty());
        assert!(ranked(&[doc("a.md", "text here\n")], "?!.,", 5).is_empty());
        assert!(ranked(&[doc("a.md", "text here\n")], "text", 0).is_empty());
        assert!(ranked(&[], "text", 5).is_empty());
    }

    #[test]
    fn retired_status_gets_prior() {
        let active = doc("a.md", "billing gateway\n");
        let mut retired = doc("b.md", "billing gateway\n");
        retired.id = "b.md".into();
        let (conn, tri) = test_index(&[active, retired]);
        conn.execute("UPDATE documents SET status='archived' WHERE id='b.md'", [])
            .expect("status");
        let rows = search(&conn, tri, "billing gateway", 5, None, true).expect("search");
        let ids: Vec<&str> = rows.iter().map(|row| row.path.as_str()).collect();
        assert_eq!(ids, vec!["a.md", "b.md"]);
        assert!(rows[0].score > rows[1].score);
    }

    #[test]
    fn stale_boundary_uses_injected_evaluation_time() {
        let mut d = doc("stale.md", "needle body\n");
        d.stale = false;
        let (conn, tri) = test_index(&[d]);
        conn.execute(
            "UPDATE documents SET stale_at=150.0 WHERE id='stale.md'",
            [],
        )
        .expect("stale_at");
        let before = search_at(&conn, tri, "needle", 5, None, true, 149.0).expect("before");
        let at = search_at(&conn, tri, "needle", 5, None, true, 150.0).expect("at");
        assert!(!before[0].stale);
        assert!(at[0].stale);
        assert!(before[0].score > at[0].score);
    }

    #[test]
    fn tied_sections_past_the_channel_cut_keep_the_first_section() {
        let mut body = String::new();
        for i in 0..70 {
            body.push_str(&format!("# S{i}\nshared words here\n"));
        }
        let docs = vec![doc("tied.md", &body)];
        let first = ranked(&docs, "shared words", 5);
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].line, first[0].heading.as_str()), (1, "S0"));
        let again = ranked(&docs, "shared words", 5);
        assert_eq!(
            (
                first[0].id.as_str(),
                first[0].heading.as_str(),
                first[0].line,
                first[0].snippet.as_str()
            ),
            (
                again[0].id.as_str(),
                again[0].heading.as_str(),
                again[0].line,
                again[0].snippet.as_str()
            )
        );
        let (conn, tri) = test_index(&docs);
        assert_eq!(
            search_all(&conn, tri, "shared words", None)
                .expect("all")
                .len(),
            1
        );
    }

    #[test]
    fn equal_scores_cut_at_the_candidate_limit_by_path() {
        let mut docs: Vec<Document> = (0..70)
            .map(|i| {
                let mut d = doc(&format!("d{i:03}.md"), "shared words here\n");
                d.title = "shared words".into();
                d
            })
            .collect();
        docs.reverse(); // insertion order must not decide equal-score order
        let (conn, tri) = test_index(&docs);
        let rows = search(&conn, tri, "sh", 1, None, true).expect("search");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "d000.md");
        // A two-character query has no phrase or fuzzy channel, so every channel
        // cut is 60 and the union must stay at that cut even though 70 docs tie.
        let all = search_all(&conn, tri, "sh", None).expect("all");
        assert_eq!(all.len(), 60, "per-channel candidate cut stays at 60");
        let ids: Vec<&str> = all.iter().map(|row| row.path.as_str()).collect();
        assert!(ids.iter().all(|id| *id < "d060.md"));
    }

    #[test]
    fn filters_run_before_the_candidate_limit() {
        let mut docs: Vec<Document> = Vec::new();
        for i in 0..70 {
            let mut plan = doc(&format!("a{i:03}.md"), "shared words here\n");
            plan.title = "shared words".into();
            plan.node_type = "plan".into();
            docs.push(plan);
            let mut runbook = doc(&format!("z{i:03}.md"), "shared words here\n");
            runbook.title = "shared words".into();
            runbook.node_type = "runbook".into();
            docs.push(runbook);
        }
        let (conn, tri) = test_index(&docs);
        conn.execute("UPDATE documents SET service='ops' WHERE id='z000.md'", [])
            .expect("service");

        let types = ["runbook".to_string()];
        let runbook = SearchFilter {
            types: Some(&types),
            statuses: None,
            services: None,
            scope: Scope::All,
        };
        let rows = search(&conn, tri, "shared words", 1, Some(&runbook), true).expect("typed");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "z000.md");

        let services = ["ops".to_string()];
        let service = SearchFilter {
            types: None,
            statuses: None,
            services: Some(&services),
            scope: Scope::All,
        };
        let rows = search(&conn, tri, "shared words", 1, Some(&service), true).expect("service");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "z000.md");

        let history = SearchFilter {
            types: None,
            statuses: None,
            services: None,
            scope: Scope::History,
        };
        let rows = search(&conn, tri, "shared words", 1, Some(&history), true).expect("history");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, "a000.md");
    }

    #[test]
    fn search_all_returns_every_fused_file_beyond_positive_k() {
        let mut docs: Vec<Document> = (0..60)
            .map(|i| doc(&format!("body/{i:02}.md"), "shared words here\n"))
            .collect();
        docs.extend((0..10).map(|i| {
            let mut d = doc(&format!("title/{i:02}.md"), "unrelated body\n");
            d.title = "shared words".into();
            d
        }));
        let (conn, tri) = test_index(&docs);
        let all = search_all(&conn, tri, "shared words", None).expect("all");
        assert_eq!(all.len(), 70);
        let top = search(&conn, tri, "shared words", 1, None, true).expect("search");
        assert_eq!(top.len(), 1);
        assert!(top[0].path.starts_with("body/"));
    }
}
