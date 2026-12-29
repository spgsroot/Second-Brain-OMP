//! Offline concept expansion for project memory. Never submit prompts or notes to a provider.
use crate::Result;
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

// Each member names the same concept. Only complete tokens trigger expansion;
// the normal FTS channels still handle inflections on the retrieval side.
const BUILTINS: &[&[&str]] = &[
    &["rollback", "revert", "откат", "откатить", "откатывать"],
    &["release", "релиз", "выпуск"],
    &[
        "deploy",
        "deployment",
        "деплой",
        "развернуть",
        "развертывание",
        "выкатить",
    ],
    &["outage", "downtime", "недоступность", "простой"],
    &["failure", "сбой", "отказ"],
    &["latency", "задержка", "задержки", "отклик"],
    &["performance", "быстродействие", "производительность"],
    &[
        "authentication",
        "login",
        "signin",
        "вход",
        "аутентификация",
    ],
    &["authorization", "permissions", "авторизация", "права"],
    &["backup", "backups", "бэкап", "бекап", "резервирование"],
    &["restore", "recovery", "восстановление", "восстановить"],
    &["database", "databases", "бд", "субд"],
    &["cache", "кеш", "кэш"],
    &["migration", "migrations", "миграция", "миграции"],
    &["retry", "retries", "повтор", "ретрай"],
    &["timeout", "таймаут", "таймауты"],
    &["tests", "testing", "тесты", "тестирование", "тестов"],
    &["dependency", "dependencies", "зависимости", "зависимость"],
    &["deadlock", "взаимоблокировка"],
];

#[derive(Default)]
pub(crate) struct Concepts {
    aliases: HashMap<String, BTreeSet<String>>,
    vectors: Vectors,
}

// Optional word2vec text vocabulary. No document embeddings are persisted,
// so retractions, authority checks and KB revisions stay in the normal index.
#[derive(Default)]
struct Vectors {
    indices: HashMap<String, usize>,
    words: Vec<String>,
    rows: Vec<Vec<f32>>,
}

fn normalize(row: &mut [f32]) -> bool {
    let norm = row.iter().map(|v| v * v).sum::<f32>().sqrt();
    if !norm.is_finite() || norm == 0.0 {
        return false;
    }
    for v in row {
        *v /= norm;
    }
    true
}

impl Vectors {
    fn load(path: &Path) -> Result<Self> {
        if !path.is_absolute() || !path.is_file() {
            return Err("expected absolute vector file".into());
        }
        let mut reader = BufReader::new(std::fs::File::open(path)?);
        let mut line = String::new();
        reader.by_ref().take(128).read_line(&mut line)?;
        let header = line
            .split_whitespace()
            .map(str::parse::<usize>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let [count, dims] = header.as_slice() else {
            return Err("expected word count and dimensions".into());
        };
        if *count == 0 || !(2..=1024).contains(dims) {
            return Err("invalid vector dimensions".into());
        }
        let mut bank = Self::default();
        for _ in 0..(*count).min(50_000).min(16_000_000 / dims) {
            line.clear();
            let size = reader.by_ref().take(32768).read_line(&mut line)?;
            if size == 0 || size >= 32768 {
                return Err("invalid vector row length".into());
            }
            let mut parts = line.split_whitespace();
            let word = parts
                .next()
                .ok_or("missing word")?
                .to_lowercase()
                .replace('ё', "е");
            if !word.chars().all(char::is_alphanumeric)
                || !(3..=64).contains(&word.chars().count())
                || bank.indices.contains_key(&word)
            {
                continue;
            }
            let mut row = parts
                .map(str::parse::<f32>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if row.len() != *dims || !normalize(&mut row) {
                return Err("malformed vector".into());
            }
            bank.indices.insert(word.clone(), bank.rows.len());
            bank.words.push(word);
            bank.rows.push(row);
        }
        if bank.rows.is_empty() {
            return Err("no usable word vectors".into());
        }
        Ok(bank)
    }

    fn neighbors(&self, words: &[&str]) -> Vec<String> {
        let mut used = BTreeSet::new();
        let mut query = Vec::new();
        for &index in words
            .iter()
            .filter_map(|word| self.indices.get(*word))
            .filter(|&&i| used.insert(i))
            .take(12)
        {
            let row = &self.rows[index];
            query.resize(row.len(), 0.0);
            for (q, v) in query.iter_mut().zip(row) {
                *q += v;
            }
        }
        if !normalize(&mut query) {
            return Vec::new();
        }
        let mut best = Vec::new();
        for (i, row) in self.rows.iter().enumerate() {
            if used.contains(&i) {
                continue;
            }
            let score = row.iter().zip(&query).map(|(a, b)| a * b).sum::<f32>();
            if score >= 0.65 {
                let pos = best.partition_point(|&(s, _)| s >= score);
                if pos < 6 {
                    best.insert(pos, (score, i));
                    best.truncate(6);
                }
            }
        }
        best.into_iter()
            .map(|(_, i)| self.words[i].clone())
            .collect()
    }
}

impl Concepts {
    pub fn new(extra: Vec<Vec<String>>) -> Result<Self> {
        let mut map = Self::default();
        if extra.len() > 256 {
            return Err("too many concept groups".into());
        }
        for group in BUILTINS
            .iter()
            .map(|g| g.iter().map(|s| s.to_string()).collect())
            .chain(extra)
        {
            if !(2..=16).contains(&group.len()) {
                return Err("expected 2-16 words per concept".into());
            }
            let words: Vec<_> = group
                .iter()
                .map(|w| w.to_lowercase().replace('ё', "е"))
                .collect();
            for word in &words {
                if !(2..=64).contains(&word.chars().count())
                    || !word.chars().all(char::is_alphanumeric)
                {
                    return Err("concepts require single alphanumeric words".into());
                }
                map.aliases
                    .entry(word.clone())
                    .or_default()
                    .extend(words.iter().filter(|w| *w != word).cloned());
            }
        }
        Ok(map)
    }

    pub fn load_vectors(&mut self, path: &Path) -> Result<()> {
        self.vectors = Vectors::load(path)?;
        Ok(())
    }

    pub fn expand(&self, query: &str) -> String {
        let folded = query.to_lowercase().replace('ё', "е");
        let words: Vec<_> = folded
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .take(128)
            .collect();
        let mut seen = words.iter().map(|w| w.to_string()).collect::<BTreeSet<_>>();
        words
            .iter()
            .filter_map(|w| self.aliases.get(*w))
            .flatten()
            .cloned()
            .chain(self.vectors.neighbors(&words))
            .filter(|term| seen.insert(term.clone()))
            .take(16)
            .collect::<Vec<_>>()
            .join(" ")
    }
}

// A soft ordering rule, never an expiry. A durable user constraint has no clock.
pub(crate) fn episode_penalty(row: &crate::journal::Entry, days: i64, query: &str) -> bool {
    if row.request == "project-decisions" || row.kind != "memory" {
        return false;
    }
    let text = &row.summary;
    if query.split_whitespace().any(|s| {
        s.len() >= 3
            && (s.contains(['/', '_', '.']) || s.chars().skip(1).any(char::is_uppercase))
            && text.contains(s)
    }) {
        return false;
    }
    if row.external_id == "tool-observation" {
        return days >= 7;
    }
    (text.starts_with("Incident:") || text.starts_with("Инцидент:")) && days >= 90
}

/// Only fuse journal channels; Markdown has its own channel fusion in rank.rs.
pub(crate) fn automatic(
    query: &str,
    direct: &[crate::journal::Entry],
    extra: Vec<crate::journal::Entry>,
    rrf: bool,
) -> Vec<crate::journal::Entry> {
    use crate::journal::Entry;
    let same = |a: &Entry, b: &Entry| a.request == b.request && a.key == b.key;
    let mut ranked = combine(direct.to_vec(), extra.clone(), 30, same);
    ranked.retain(|row| row.kind == "memory");
    let ids: Vec<_> = query
        .split_whitespace()
        .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '_'))
        .filter(|s| {
            s.len() >= 3
                && (s.contains(['/', '_', '.'])
                    || s.chars()
                        .skip(1)
                        .any(|c| c.is_uppercase() || c.is_ascii_digit()))
        })
        .collect();
    let score = |row: &Entry| {
        let exact = ids.iter().any(|id| {
            row.summary
                .split(|c: char| !c.is_alphanumeric() && !"/._-".contains(c))
                .any(|token| token.trim_end_matches('.') == *id)
        });
        let contribution = |channel: &[Entry]| {
            channel
                .iter()
                .position(|r| same(r, row))
                .map_or(0, |p| 1_000_000 / (61 + p))
        };
        usize::from(exact) * 1_000_000
            + if rrf {
                contribution(direct) + contribution(&extra)
            } else {
                0
            }
    };
    ranked.sort_by_cached_key(|row| std::cmp::Reverse(score(row)));
    ranked
}

/// Keep the best literal hit first and reserve space for related results even
/// when the literal channel is full. Callers pass rows from one read snapshot.
pub(crate) fn combine<T>(
    direct: Vec<T>,
    related: Vec<T>,
    limit: usize,
    same: impl Fn(&T, &T) -> bool,
) -> Vec<T> {
    let mut result = Vec::new();
    let mut direct = direct.into_iter();
    let mut related = related.into_iter();
    while result.len() < limit {
        let channel = if result.len() % 2 == 0 {
            &mut direct
        } else {
            &mut related
        };
        let fresh = |row: &T| !result.iter().any(|old| same(old, row));
        let Some(row) = channel
            .find(fresh)
            .or_else(|| direct.find(fresh))
            .or_else(|| related.find(fresh))
        else {
            break;
        };
        result.push(row);
    }
    result
}
