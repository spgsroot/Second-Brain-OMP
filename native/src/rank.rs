//! GitMark 0.3.1 ranking core: markdown sections, FTS5 channels, RRF fusion.
//!
//! The SQL strings, weights, priors, snippet markers and stemming rules mirror the
//! Python implementation so the native index ranks queries identically.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use rusqlite::{params, Connection, OptionalExtension};

use crate::model::{Document, Ranked};

const RRF_K: f64 = 5.0;
const W_CHUNK: f64 = 1.0;
const W_DOC: f64 = 0.5;
const W_PHRASE: f64 = 0.6;
const W_FUZZY: f64 = 0.5;
const PRIOR_TYPED: f64 = 1.3;
const PRIOR_INDEX: f64 = 0.7;
const PRIOR_STALE: f64 = 0.85;
const HUB_NAMES: [&str; 3] = ["changelog.md", "log.md", "history.md"];

// Ranking queries return only what fusion needs; snippets are computed per winner.
const CHUNK_RANK_SQL: &str = "SELECT path,rowid FROM fts \
     WHERE fts MATCH ? ORDER BY bm25(fts,0,0,2.0,1.0), rowid LIMIT ?";
const DOC_SQL: &str = "SELECT path FROM dfts WHERE dfts MATCH ? \
     ORDER BY bm25(dfts,0,3.0,1.5), rowid LIMIT ?";
const PHRASE_RANK_SQL: &str = "SELECT path,rowid FROM tri \
     WHERE tri MATCH ? ORDER BY bm25(tri), rowid LIMIT ?";
const FUZZY_RANK_SQL: &str = "SELECT path,rowid,body FROM tri \
     WHERE tri MATCH ? ORDER BY bm25(tri), rowid LIMIT ?";
const CHUNK_SNIPPET_SQL: &str = "SELECT lineno,heading,snippet(fts,3,'»','«','…',14) FROM fts \
     WHERE fts MATCH ? AND rowid = ?";
const TRI_SNIPPET_SQL: &str = "SELECT lineno,snippet(tri,2,'»','«','…',14) FROM tri \
     WHERE tri MATCH ? AND rowid = ?";
const FIRST_CHUNK_SQL: &str = "SELECT lineno,heading,substr(body,1,240) FROM fts WHERE path=? \
     ORDER BY CAST(lineno AS INT) LIMIT 1";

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Chunk,
    Phrase,
    Fuzzy,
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

fn query_rank_rows(conn: &Connection, sql: &str, mq: &str, n: usize) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare_cached(sql) else {
        return out;
    };
    let Ok(mut rows) = stmt.query(params![mq, n as i64]) else {
        return out;
    };
    while let Ok(Some(row)) = rows.next() {
        let Ok(path) = row.get::<_, String>(0) else {
            break;
        };
        let Ok(rowid) = row.get::<_, i64>(1) else {
            break;
        };
        out.push((path, rowid));
    }
    out
}

fn query_docs(conn: &Connection, mq: &str, n: usize) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare_cached(DOC_SQL) else {
        return out;
    };
    let Ok(mut rows) = stmt.query(params![mq, n as i64]) else {
        return out;
    };
    let mut seen = HashSet::new();
    while let Ok(Some(row)) = rows.next() {
        let Ok(path) = row.get::<_, String>(0) else {
            break;
        };
        if seen.insert(path.clone()) {
            let rank = out.len() + 1;
            out.push((path, rank));
        }
    }
    out
}

fn query_fuzzy(
    conn: &Connection,
    mq: &str,
    n: usize,
    grams: &[String],
    need: usize,
) -> Vec<(String, i64)> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare_cached(FUZZY_RANK_SQL) else {
        return out;
    };
    let Ok(mut rows) = stmt.query(params![mq, n as i64]) else {
        return out;
    };
    while let Ok(Some(row)) = rows.next() {
        let Ok(path) = row.get::<_, String>(0) else {
            break;
        };
        let Ok(rowid) = row.get::<_, i64>(1) else {
            break;
        };
        let body = row.get::<_, String>(2).unwrap_or_default();
        let lower = body.to_lowercase();
        let mut found = 0;
        for g in grams {
            if lower.contains(g.as_str()) {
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
    out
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
    mq: &str,
    rowid: i64,
) -> rusqlite::Result<Option<Best>> {
    let row: Option<(String, String, Option<String>)> = stmt
        .query_row(params![mq, rowid], |row| {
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
    mq: &str,
    rowid: i64,
) -> rusqlite::Result<Option<Best>> {
    let row: Option<(String, Option<String>)> = stmt
        .query_row(params![mq, rowid], |row| Ok((row.get(0)?, row.get(1)?)))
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
    rows: &[(String, usize)],
    weight: f64,
) {
    for (path, rank) in rows {
        let add = weight / (RRF_K + *rank as f64);
        if let Some(&i) = at.get(path) {
            fused[i].1 += add;
        } else {
            at.insert(path.clone(), fused.len());
            fused.push((path.clone(), add));
        }
    }
}

pub struct Index {
    conn: Connection,
    has_trigram: bool,
    doc_meta: HashMap<String, (String, bool)>,
}

impl Index {
    pub fn build(docs: &[Document]) -> rusqlite::Result<Index> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE VIRTUAL TABLE fts USING fts5(path UNINDEXED, lineno UNINDEXED, heading, body, \
                 tokenize='unicode61 remove_diacritics 2');\
             CREATE VIRTUAL TABLE dfts USING fts5(path UNINDEXED, title, meta, \
                 tokenize='unicode61 remove_diacritics 2');",
        )?;
        let has_trigram = conn
            .execute_batch(
                "CREATE VIRTUAL TABLE tri USING fts5(path UNINDEXED, lineno UNINDEXED, body, \
                     tokenize='trigram');",
            )
            .is_ok();

        let mut order: Vec<&Document> = docs.iter().collect();
        order.sort_by(|a, b| a.id.cmp(&b.id));
        let mut doc_meta = HashMap::with_capacity(order.len());
        {
            let mut fts = conn.prepare("INSERT INTO fts VALUES(?,?,?,?)")?;
            let mut dfts = conn.prepare("INSERT INTO dfts VALUES(?,?,?)")?;
            let mut tri = if has_trigram {
                Some(conn.prepare("INSERT INTO tri VALUES(?,?,?)")?)
            } else {
                None
            };
            for d in order {
                for c in chunk_md(&d.body, d.line_offset) {
                    let lineno = c.line.to_string();
                    fts.execute(params![d.id, lineno, c.heading, c.body])?;
                    if let Some(tri) = tri.as_mut() {
                        tri.execute(params![d.id, lineno, format!("{}\n{}", c.heading, c.body)])?;
                    }
                }
                let meta = format!(
                    "{} {} {} {}",
                    d.description,
                    d.tags.join(" "),
                    d.aliases.join(" "),
                    path_words(&d.id)
                );
                dfts.execute(params![d.id, d.title, meta])?;
                doc_meta.insert(d.id.clone(), (d.node_type.clone(), d.stale));
            }
        }
        Ok(Index {
            conn,
            has_trigram,
            doc_meta,
        })
    }

    pub fn search(&self, query: &str, limit: usize) -> rusqlite::Result<Vec<Ranked>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let n = limit.saturating_mul(8).max(60).min(i64::MAX as usize);
        let mut best: HashMap<String, BestRef> = HashMap::new();
        let mut fused: Vec<(String, f64)> = Vec::new();
        let mut at: HashMap<String, usize> = HashMap::new();

        let terms = query_terms(query);
        let mut bm_q = None;
        if !terms.is_empty() {
            let mq = terms
                .iter()
                .map(|t| format!("\"{}\"*", stem(t)))
                .collect::<Vec<_>>()
                .join(" OR ");
            let rows = take(
                query_rank_rows(&self.conn, CHUNK_RANK_SQL, &mq, n),
                Channel::Chunk,
                &mut best,
            );
            fuse(&mut fused, &mut at, &rows, W_CHUNK);
            let rows = query_docs(&self.conn, &mq, n);
            fuse(&mut fused, &mut at, &rows, W_DOC);
            bm_q = Some(mq);
        }

        let mut phrase_q = None;
        if self.has_trigram && query.trim().chars().count() >= 3 {
            let mq = format!("\"{}\"", query.replace('"', " ").trim());
            let rows = take(
                query_rank_rows(&self.conn, PHRASE_RANK_SQL, &mq, n),
                Channel::Phrase,
                &mut best,
            );
            fuse(&mut fused, &mut at, &rows, W_PHRASE);
            phrase_q = Some(mq);
        }

        let mut fuzzy_q = None;
        if self.has_trigram {
            let grams = fuzzy_grams(&terms);
            if !grams.is_empty() {
                let need = grams.len().div_ceil(5).max(1);
                let mq = grams
                    .iter()
                    .map(|g| format!("\"{}\"", g))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let rows = take(
                    query_fuzzy(&self.conn, &mq, n.saturating_mul(2), &grams, need),
                    Channel::Fuzzy,
                    &mut best,
                );
                fuse(&mut fused, &mut at, &rows, W_FUZZY);
                fuzzy_q = Some(mq);
            }
        }

        if fused.is_empty() {
            return Ok(Vec::new());
        }

        // Document supplies node_type and stale; status/trust have no input here.
        for entry in fused.iter_mut() {
            let (node_type, stale) = match self.doc_meta.get(&entry.0) {
                Some((node_type, stale)) => (node_type.as_str(), *stale),
                None => ("", false),
            };
            let mut factor = if node_type.is_empty() {
                1.0
            } else {
                PRIOR_TYPED
            };
            if node_type == "index" || is_hub(&entry.0) {
                factor *= PRIOR_INDEX;
            }
            if stale {
                factor *= PRIOR_STALE;
            }
            entry.1 *= factor;
        }

        let mut order: Vec<usize> = (0..fused.len()).collect();
        order.sort_by(|&a, &b| fused[b].1.total_cmp(&fused[a].1));

        let mut chunk_stmt = self.conn.prepare_cached(CHUNK_SNIPPET_SQL)?;
        let mut tri_stmt = self.conn.prepare_cached(TRI_SNIPPET_SQL)?;
        let mut fallback = self.conn.prepare_cached(FIRST_CHUNK_SQL)?;
        let mut out = Vec::with_capacity(limit.min(fused.len()));
        for idx in order.into_iter().take(limit) {
            let id = fused[idx].0.clone();
            let resolved = match best.remove(&id) {
                Some(b) => {
                    let mq = match b.channel {
                        Channel::Chunk => bm_q.as_deref(),
                        Channel::Phrase => phrase_q.as_deref(),
                        Channel::Fuzzy => fuzzy_q.as_deref(),
                    };
                    match (b.channel, mq) {
                        (Channel::Chunk, Some(mq)) => chunk_best(&mut chunk_stmt, mq, b.rowid)?,
                        (Channel::Phrase | Channel::Fuzzy, Some(mq)) => {
                            tri_best(&mut tri_stmt, mq, b.rowid)?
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
            out.push(Ranked {
                id,
                heading: hit.heading,
                line: hit.line,
                snippet: hit.snippet,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let docs = vec![doc(
            "docs/section.md",
            "intro\n\n# Section\n\nneedle here\n",
        )];
        let mut docs = docs;
        docs[0].line_offset = 3;
        let index = Index::build(&docs).unwrap();
        let hits = index.search("needle", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "docs/section.md");
        assert_eq!(hits[0].heading, "Section");
        assert_eq!(hits[0].line, 6);
        assert!(hits[0].snippet.contains("»needle«"), "{}", hits[0].snippet);
    }

    #[test]
    fn identical_docs_rank_in_insertion_order() {
        let docs = vec![
            doc("b/two.md", "same words here\n"),
            doc("a/one.md", "same words here\n"),
        ];
        let index = Index::build(&docs).unwrap();
        let hits = index.search("same words", 5).unwrap();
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
        let index = Index::build(&[fresh, stale, typed]).unwrap();
        let hits = index.search("shared body", 5).unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["docs/plain.md", "docs/beta.md", "docs/alpha.md"]);
    }

    #[test]
    fn fuzzy_finds_typo() {
        let docs = vec![doc("ops/firecracker.md", "firecracker runs in prod\n")];
        let index = Index::build(&docs).unwrap();
        let hits = index.search("firecraker", 5).unwrap();
        assert_eq!(hits.len(), 1, "fuzzy channel should hit");
        assert_eq!(hits[0].id, "ops/firecracker.md");
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].heading, "");
        assert!(!hits[0].snippet.is_empty());
    }

    #[test]
    fn doc_channel_only_hit_uses_first_chunk() {
        let mut d = doc("docs/meta.md", "plain body without headings\n");
        d.title = "Zebra Protocol".into();
        let index = Index::build(&[d]).unwrap();
        let hits = index.search("zebra", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, "docs/meta.md");
        assert_eq!(hits[0].line, 1);
        assert_eq!(hits[0].heading, "");
        assert_eq!(hits[0].snippet, "plain body without headings");
    }

    #[test]
    fn russian_prefix_morphology_matches() {
        let docs = vec![doc("ops/deploy.md", "# Деплой\n\nДеплоймент идёт в прод\n")];
        let index = Index::build(&docs).unwrap();
        let hits = index.search("деплойменты", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].heading, "Деплой");
        assert_eq!(hits[0].line, 1);
    }

    #[test]
    fn empty_and_punctuation_queries_return_nothing() {
        let docs = vec![doc("a.md", "text here\n")];
        let index = Index::build(&docs).unwrap();
        assert!(index.search("", 5).unwrap().is_empty());
        assert!(index.search("?!.,", 5).unwrap().is_empty());
        assert!(index.search("text", 0).unwrap().is_empty());
        assert!(Index::build(&[])
            .unwrap()
            .search("text", 5)
            .unwrap()
            .is_empty());
    }
}
