//! Search packet assembly: excerpt selection, UTF-16 offsets and the JSON byte budget.
//!
//! Ported from `kb.ts` so the OMP adapter sees the same hit fields, offsets, warning
//! signalling and serialized size accounting while all selection happens in Rust.

use std::sync::LazyLock;

use regex::{Regex, RegexBuilder};
use serde::Serialize;

use crate::model::Hit;
use crate::{Error, Result};

pub const DEFAULT_BUDGET: usize = 2048;

#[derive(Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct KbHit {
    pub id: String,
    pub revision: String,
    pub heading: String,
    pub line: usize,
    pub offset: usize,
    pub trust: String,
    pub status: String,
    pub stale: bool,
    pub excerpt: bool,
    pub requires_read: bool,
    pub body: String,
}

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SearchPacket {
    pub results: Vec<KbHit>,
    pub bytes: usize,
    pub omitted: usize,
    pub generation: String,
    /// Wall clock used for query-time stale priors and stale flags.
    pub evaluated_at: f64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HitJson<'a> {
    id: &'a str,
    revision: &'a str,
    heading: &'a str,
    line: usize,
    offset: usize,
    trust: &'a str,
    status: &'a str,
    stale: bool,
    excerpt: bool,
    requires_read: bool,
    body: &'a str,
}

struct CountWriter(usize);

impl std::io::Write for CountWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0 += data.len();
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_len<T: Serialize>(value: &T) -> Result<usize> {
    let mut writer = CountWriter(0);
    serde_json::to_writer(&mut writer, value)?;
    Ok(writer.0)
}

fn hit_len(
    row: &Hit,
    offset: usize,
    excerpt: bool,
    requires_read: bool,
    body: &str,
) -> Result<usize> {
    json_len(&HitJson {
        id: &row.id,
        revision: &row.revision,
        heading: &row.heading,
        line: row.line.max(1),
        offset,
        trust: &row.trust,
        status: &row.status,
        stale: row.stale,
        excerpt,
        requires_read,
        body,
    })
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn line_start(text: &str, line: usize) -> usize {
    let mut at = 0;
    for _ in 1..line {
        match text[at..].find('\n') {
            Some(offset) => at += offset + 1,
            None => return text.len(),
        }
    }
    at
}

fn line_at(text: &str, index: usize) -> usize {
    if index == 0 || text.is_empty() {
        return 0;
    }
    let limit = index.saturating_sub(1).min(text.len() - 1);
    match text.as_bytes()[..=limit]
        .iter()
        .rposition(|byte| *byte == b'\n')
    {
        Some(position) => position + 1,
        None => 0,
    }
}

fn json_char_cost(ch: char) -> usize {
    match ch {
        '"' | '\\' => 2,
        '\u{08}' | '\u{09}' | '\u{0a}' | '\u{0c}' | '\u{0d}' => 2,
        ch if (ch as u32) < 0x20 => 6,
        ch if (ch as u32) < 0x80 => 1,
        _ => ch.len_utf8(),
    }
}

fn json_byte_cost(text: &str, start: usize, end: usize, limit: usize) -> usize {
    let end = end.min(text.len());
    if start >= end {
        return 0;
    }
    let mut total = 0;
    for ch in text[start..end].chars() {
        total += json_char_cost(ch);
        if total > limit {
            return total;
        }
    }
    total
}

fn retreat_by_json_bytes(text: &str, anchor: usize, budget: usize, floor: usize) -> usize {
    let mut at = anchor.min(text.len());
    let mut total = 0;
    for (position, ch) in text[..at].char_indices().rev() {
        if position < floor {
            break;
        }
        let cost = json_char_cost(ch);
        if total + cost > budget {
            break;
        }
        total += cost;
        at = position;
    }
    at
}

fn build_end(text: &str, from: usize, mut remaining: usize) -> usize {
    let mut end = from;
    for (offset, ch) in text[from..].char_indices() {
        let cost = json_char_cost(ch);
        if cost > remaining {
            break;
        }
        remaining -= cost;
        end = from + offset + ch.len_utf8();
    }
    end
}

static QUERY_WORD_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_-]{2,}").expect("query word regex"));
static HEADING_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^#{1,6}\s").expect("heading start regex"));
static PREV_END_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[.!?:;]\s*$").expect("sentence end regex"));
static LIST_ITEM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[-*+]\s+|^\d+[.)]\s+").expect("list item regex"));
static LIST_PREFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?:[-*+]\s+|\d+[.)]\s+|>\s*)").expect("list prefix regex"));
static HIGHLIGHT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)»(.*?)«").expect("highlight regex"));

fn lower_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for found in QUERY_WORD_RE.find_iter(&query.to_lowercase()) {
        let term = found.as_str().to_string();
        if !terms.contains(&term) {
            terms.push(term);
        }
    }
    terms.sort_by_key(|term| std::cmp::Reverse(utf16_len(term)));
    terms
}

/// Fallback locator used only when GitMark's native snippet cannot be mapped to source.
fn match_start(row: &Hit, query: &str) -> usize {
    let text = &row.text;
    let start = line_start(text, row.line);
    let terms = lower_terms(query);
    let mut best = 0;
    let mut best_at = start;
    let mut at = start;
    while at < text.len() {
        let end = text[at..]
            .find('\n')
            .map_or(text.len(), |offset| at + offset);
        let line = &text[at..end];
        if at > start && HEADING_START_RE.is_match(line) {
            break;
        }
        let lower = line.to_lowercase();
        let mut score = 0;
        let mut first: Option<usize> = None;
        for term in &terms {
            if let Some(found) = lower.find(term.as_str()) {
                score += utf16_len(term);
                first = Some(first.map_or(found, |current| current.min(found)));
            }
        }
        if score > best {
            best = score;
            best_at = at + first.unwrap_or(0);
        }
        at = end + 1;
    }
    if best > 0 {
        return best_at;
    }
    let heading = row.heading.trim().to_lowercase();
    if !heading.is_empty() {
        if let Some(found) = text[start..].to_lowercase().find(&heading) {
            return start + found;
        }
    }
    start
}

/// Regexes rebuilt from one snippet are reused within a packet only. A packet holds at
/// most a handful of hits, so this stays far below any global cache's memory and lifetime.
const SNIPPET_CACHE_LIMIT: usize = 8;

#[derive(Default)]
struct SnippetCache {
    entries: Vec<(String, Regex)>,
}

fn snippet_exec(
    text: &str,
    fragment: &str,
    from: usize,
    cache: &mut SnippetCache,
) -> Option<(usize, usize)> {
    if let Some((_, regex)) = cache.entries.iter().find(|(key, _)| key == fragment) {
        let found = regex.find_at(text, from)?;
        return Some((found.start(), found.end()));
    }
    let pattern = fragment
        .split_whitespace()
        .map(regex::escape)
        .collect::<Vec<_>>()
        .join(r"[\s\u{FEFF}]+");
    if pattern.is_empty() {
        return None;
    }
    let regex = RegexBuilder::new(&pattern)
        .case_insensitive(true)
        .unicode(true)
        .build()
        .ok()?;
    let found = regex
        .find_at(text, from)
        .map(|found| (found.start(), found.end()));
    if cache.entries.len() < SNIPPET_CACHE_LIMIT {
        cache.entries.push((fragment.to_string(), regex));
    }
    found
}

// Prefer SQLite's highlighted term inside its native snippet; the snippet itself can exceed budget.
fn native_match_start(row: &Hit, cache: &mut SnippetCache) -> Option<usize> {
    let text = &row.text;
    let section = line_start(text, row.line);
    for fragment in row.snippet.split('…') {
        let Some(captures) = HIGHLIGHT_RE.captures(fragment) else {
            continue;
        };
        let Some(highlighted) = captures.get(1) else {
            continue;
        };
        let highlighted = highlighted.as_str().trim();
        if highlighted.is_empty() {
            continue;
        }
        let plain = fragment.replace(['»', '«'], "");
        let plain = plain.trim();
        if !plain.is_empty() {
            if let Some((whole_start, whole_end)) = snippet_exec(text, plain, section, cache) {
                if let Some((local_start, _)) = snippet_exec(text, highlighted, whole_start, cache)
                {
                    if local_start < whole_end {
                        return Some(local_start);
                    }
                }
            }
        }
        if let Some((fallback, _)) = snippet_exec(text, highlighted, section, cache) {
            return Some(fallback);
        }
    }
    None
}

fn is_cyrillic_letter(ch: char) -> bool {
    ('А'..='я').contains(&ch) || ch == 'Ё' || ch == 'ё'
}

fn is_ascii_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_js_whitespace(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{FEFF}'
}

fn starts_with_ci(text: &str, position: usize, pattern: &str) -> Option<usize> {
    let mut at = position;
    for wanted in pattern.chars() {
        let ch = text[at..].chars().next()?;
        let mut lowered = ch.to_lowercase();
        if lowered.next()? != wanted || lowered.next().is_some() {
            return None;
        }
        at += ch.len_utf8();
    }
    Some(at)
}

fn word_boundary_before(text: &str, position: usize) -> bool {
    text[..position]
        .chars()
        .next_back()
        .is_none_or(|ch| !is_ascii_word(ch))
}

fn word_boundary_after(text: &str, position: usize) -> bool {
    text[position..]
        .chars()
        .next()
        .is_none_or(|ch| !is_ascii_word(ch))
}

fn skip_whitespace(text: &str, mut position: usize) -> (usize, bool) {
    let mut any = false;
    while let Some(ch) = text[position..].chars().next() {
        if !is_js_whitespace(ch) {
            break;
        }
        any = true;
        position += ch.len_utf8();
    }
    (position, any)
}

fn find_warning(text: &str, from: usize) -> Option<usize> {
    for (offset, _) in text[from..].char_indices() {
        let position = from + offset;
        if word_boundary_before(text, position) {
            if let Some(after_do) = starts_with_ci(text, position, "do") {
                let (after_space, any) = skip_whitespace(text, after_do);
                if any {
                    if let Some(end) = starts_with_ci(text, after_space, "not") {
                        if word_boundary_after(text, end) {
                            return Some(position);
                        }
                    }
                }
            }
            if let Some(after_don) = starts_with_ci(text, position, "don") {
                let mut at = after_don;
                if let Some(ch) = text[at..].chars().next() {
                    if ch == '\'' || ch == '’' {
                        at += ch.len_utf8();
                    }
                }
                if let Some(end) = starts_with_ci(text, at, "t") {
                    if word_boundary_after(text, end) {
                        return Some(position);
                    }
                }
            }
            if let Some(end) = starts_with_ci(text, position, "never") {
                if word_boundary_after(text, end) {
                    return Some(position);
                }
            }
        }
        if let Some(after_ne) = starts_with_ci(text, position, "не") {
            let previous = text[..position].chars().next_back();
            if previous.is_none_or(|ch| !is_cyrillic_letter(ch)) {
                let followed_by_space = text[after_ne..]
                    .chars()
                    .next()
                    .is_some_and(is_js_whitespace);
                if followed_by_space || starts_with_ci(text, after_ne, "льзя").is_some() {
                    return Some(position);
                }
            }
        }
    }
    None
}

fn has_warning(text: &str, start: usize, end: usize) -> bool {
    find_warning(text, start).is_some_and(|position| position < end)
}

fn take_last_chars(text: &str, count: usize) -> &str {
    let mut start = text.len();
    for _ in 0..count {
        match text[..start].char_indices().next_back() {
            Some((position, _)) => start = position,
            None => break,
        }
    }
    &text[start..]
}

struct Window {
    start: usize,
    anchor: usize,
    requires_read: bool,
}

fn excerpt_window(row: &Hit, query: &str, body_bytes: usize, cache: &mut SnippetCache) -> Window {
    let text = &row.text;
    let section = line_start(text, row.line);
    let native = native_match_start(row, cache);
    let anchor = native
        .unwrap_or_else(|| match_start(row, query))
        .max(section)
        .min(text.len());
    let line = section.max(line_at(text, anchor));
    let mut preferred = line;
    let mut warning = has_warning(text, line, anchor);
    if line > section {
        let previous_start = line_at(text, line - 1);
        let previous_end = line - 1;
        let previous_tail = take_last_chars(&text[previous_start..previous_end], 400).trim();
        let previous_head = text[previous_start..previous_end]
            .chars()
            .take(40)
            .collect::<String>();
        let previous_head = previous_head.trim();
        let previous_head = LIST_PREFIX_RE.replace(previous_head, "");
        let continues_sentence = !previous_tail.is_empty()
            && !PREV_END_RE.is_match(previous_tail)
            && !HEADING_START_RE.is_match(&previous_head)
            && !LIST_ITEM_RE.is_match(&previous_head);
        let previous_warning = has_warning(text, previous_start, previous_end);
        if previous_warning || continues_sentence {
            preferred = previous_start;
        }
        warning |= previous_warning;
    }
    let reserve_after = 160.min(body_bytes / 2);
    let max_prefix = body_bytes.saturating_sub(reserve_after);
    if json_byte_cost(text, preferred, anchor, max_prefix) <= max_prefix {
        return Window {
            start: preferred,
            anchor,
            requires_read: false,
        };
    }
    let mut start = retreat_by_json_bytes(text, anchor, max_prefix, section);
    if start > section && start < anchor {
        if let Some(space) = text[start..anchor].find(' ') {
            start += space + 1;
        }
    }
    Window {
        start: section.max(start.min(anchor)),
        anchor,
        requires_read: warning,
    }
}

fn full_hit(row: &Hit) -> KbHit {
    KbHit {
        id: row.id.clone(),
        revision: row.revision.clone(),
        heading: row.heading.clone(),
        line: row.line.max(1),
        offset: 0,
        trust: row.trust.clone(),
        status: row.status.clone(),
        stale: row.stale,
        excerpt: false,
        requires_read: false,
        body: row.text.clone(),
    }
}

fn excerpt(
    row: &Hit,
    query: &str,
    budget: usize,
    text_utf16_len: usize,
    cache: &mut SnippetCache,
) -> Result<Option<KbHit>> {
    let mut item = KbHit {
        id: row.id.clone(),
        revision: row.revision.clone(),
        heading: row.heading.clone(),
        line: row.line.max(1),
        offset: text_utf16_len,
        trust: row.trust.clone(),
        status: row.status.clone(),
        stale: row.stale,
        excerpt: true,
        requires_read: false,
        body: String::new(),
    };
    // Reserve the widest offset so later setting the real offset cannot exceed the budget.
    let Some(left) = budget.checked_sub(json_len(&item)?) else {
        return Ok(None);
    };
    if left == 0 {
        return Ok(None);
    }
    let window = excerpt_window(row, query, left, cache);
    let mut start = window.start;
    let mut requires_read = window.requires_read;
    let mut end = build_end(&row.text, start, left);
    // A window that stops before the native match is useless; move to the match or omit the hit.
    if end <= window.anchor && start < window.anchor {
        start = window.anchor;
        requires_read = true;
        end = build_end(&row.text, start, left);
    }
    if end <= window.anchor {
        return Ok(None);
    }
    item.offset = utf16_len(&row.text[..start]);
    item.requires_read = requires_read;
    item.body = row.text[start..end].to_string();
    if json_len(&item)? <= budget {
        Ok(Some(item))
    } else {
        Ok(None)
    }
}

pub fn pack(
    rows: &[Hit],
    query: &str,
    generation: &str,
    evaluated_at: f64,
    budget: usize,
) -> Result<SearchPacket> {
    let mut trials = Vec::with_capacity(rows.len());
    for row in rows {
        let text_utf16_len = utf16_len(&row.text);
        let size = if row.text.len() > budget {
            budget.saturating_add(1)
        } else {
            hit_len(row, 0, false, false, &row.text)?
        };
        trials.push((row, text_utf16_len, size));
    }

    let mut available = budget;
    let mut large = rows.len();
    let mut sizes: Vec<usize> = trials.iter().map(|(_, _, size)| *size).collect();
    sizes.sort_unstable();
    for size in sizes {
        if large == 0 {
            break;
        }
        if size > available / large {
            break;
        }
        available -= size;
        large -= 1;
    }
    let share = available.checked_div(large).unwrap_or(budget);

    let mut results = Vec::new();
    let mut bytes = 0;
    let mut snippet_cache = SnippetCache::default();
    for (row, text_utf16_len, size) in trials {
        let item = if size <= share {
            full_hit(row)
        } else {
            match excerpt(row, query, share, text_utf16_len, &mut snippet_cache)? {
                Some(item) => item,
                None => continue,
            }
        };
        bytes += json_len(&item)?;
        if bytes > budget {
            return Err(Error::from("search packet exceeds byte budget"));
        }
        results.push(item);
    }
    Ok(SearchPacket {
        omitted: rows.len() - results.len(),
        results,
        bytes,
        generation: generation.to_string(),
        evaluated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(text: &str) -> Hit {
        Hit {
            id: "docs/note.md".into(),
            revision: "r".into(),
            heading: "".into(),
            line: 1,
            trust: "unverified".into(),
            status: "active".into(),
            stale: false,
            snippet: String::new(),
            text: text.into(),
        }
    }

    #[test]
    fn full_short_hit_is_whole_source() {
        let row = hit("# Note\n\nshort body\n");
        let packet = pack(&[row], "short", "g", 0.0, DEFAULT_BUDGET).expect("packet");
        assert_eq!(packet.results.len(), 1);
        assert!(!packet.results[0].excerpt);
        assert_eq!(packet.results[0].offset, 0);
        assert_eq!(packet.results[0].body, "# Note\n\nshort body\n");
        assert_eq!(packet.bytes, json_len(&packet.results[0]).expect("size"));
    }

    #[test]
    fn excerpt_offsets_are_utf16_and_body_is_exact_slice() {
        let prefix = "🚀 emoji before\n".repeat(300);
        let text = format!("{prefix}# Section\n\nneedle is here\n");
        let mut row = hit(&text);
        row.heading = "Section".into();
        row.line = 302;
        let packet = pack(&[row], "needle", "g", 0.0, 512).expect("packet");
        assert_eq!(packet.results.len(), 1);
        let item = &packet.results[0];
        assert!(item.excerpt);
        assert!(item.body.contains("needle"));
        assert_eq!(
            item.body,
            text[utf16_to_byte(&text, item.offset)
                ..utf16_to_byte(&text, item.offset) + item.body.len()]
                .to_string()
        );
        assert_eq!(
            item.offset,
            utf16_len(&text[..utf16_to_byte(&text, item.offset)])
        );
        assert!(item.offset > 300 * 2);
    }

    fn utf16_to_byte(text: &str, index: usize) -> usize {
        let mut units = 0;
        for (byte, ch) in text.char_indices() {
            if units >= index {
                return byte;
            }
            units += ch.len_utf16();
        }
        text.len()
    }

    #[test]
    fn warning_before_match_requires_read_when_it_cannot_fit() {
        let warning = format!("Never rotate without approval. {}", "filler ".repeat(400));
        let text = format!("{warning}\nneedle here\n");
        let packet = pack(&[hit(&text)], "needle", "g", 0.0, 400).expect("packet");
        let item = &packet.results[0];
        assert!(item.requires_read);
        assert!(item.body.contains("needle"));
    }

    #[test]
    fn warning_inside_window_does_not_require_read() {
        let text = "Never rotate without approval.\nneedle here\n";
        let packet = pack(&[hit(text)], "needle", "g", 0.0, DEFAULT_BUDGET).expect("packet");
        let item = &packet.results[0];
        assert!(!item.excerpt);
        assert!(!item.requires_read);
    }

    #[test]
    fn russian_and_english_warning_shapes() {
        assert!(find_warning("Не трогай это", 0).is_some());
        assert!(find_warning("нельзя", 0).is_some());
        assert!(find_warning("do not rotate", 0).is_some());
        assert!(find_warning("DON’T rotate", 0).is_some());
        assert!(find_warning("never rotate", 0).is_some());
        assert!(find_warning("донести", 0).is_none());
        assert!(find_warning("one not two", 0).is_none());
        assert!(find_warning("snever", 0).is_none());
    }

    #[test]
    fn packet_respects_budget_and_omits() {
        let rows: Vec<Hit> = (0..5)
            .map(|index| {
                let mut row = hit(&format!(
                    "needle document {index}\n{}",
                    "word ".repeat(1000)
                ));
                row.id = format!("docs/{index}.md");
                row
            })
            .collect();
        let packet = pack(&rows, "needle", "g", 0.0, DEFAULT_BUDGET).expect("packet");
        assert!(packet.bytes <= DEFAULT_BUDGET);
        assert_eq!(packet.omitted, rows.len() - packet.results.len());
        for item in &packet.results {
            assert!(!item.body.is_empty());
        }
    }

    #[test]
    fn json_escapes_are_counted_like_serde_json() {
        assert_eq!(json_char_cost('\u{0a}'), 2);
        assert_eq!(json_char_cost('\u{01}'), 6);
        assert_eq!(json_char_cost('é'), 2);
        assert_eq!(json_char_cost('🚀'), 4);
        let sample = "quote \" slash \\ tab\t nul\u{0} line\u{2028} emoji 🚀 é";
        let expected = json_len(&sample).expect("json length") - 2;
        let counted: usize = sample.chars().map(json_char_cost).sum();
        assert_eq!(counted, expected);
    }

    fn row_with(text: &str, snippet: &str, heading: &str, line: usize) -> Hit {
        let mut row = hit(text);
        row.snippet = snippet.into();
        row.heading = heading.into();
        row.line = line;
        row
    }

    #[test]
    fn snippet_mapping_keeps_earlier_case_insensitive_context() {
        let text = "# Section\n\nNEEDLE context HERE\n\nlater needle context here\n";
        let row = row_with(text, "# »NEEDLE« context HERE", "Section", 1);
        let earlier = text.find("NEEDLE").expect("uppercase occurrence");
        let later = text.find("needle").expect("lowercase occurrence");
        assert!(earlier < later);
        let mut cache = SnippetCache::default();
        assert_eq!(native_match_start(&row, &mut cache), Some(earlier));
        let lower = row_with(text, "# »needle« context HERE", "Section", 1);
        assert_eq!(native_match_start(&lower, &mut cache), Some(earlier));
    }

    #[test]
    fn snippet_mapping_collapses_whitespace_across_newlines_and_crlf() {
        let text = "##\r\nneedle\tvalue\r\nsecond line\n";
        let row = row_with(text, "## »needle« value", "", 1);
        let mut cache = SnippetCache::default();
        assert_eq!(
            native_match_start(&row, &mut cache),
            Some(text.find("needle").expect("needle"))
        );
        let spaced = "##   needle\nvalue";
        let row = row_with(spaced, "## »needle« value", "", 1);
        assert_eq!(
            native_match_start(&row, &mut cache),
            Some(spaced.find("needle").expect("needle"))
        );
    }

    #[test]
    fn snippet_mapping_handles_greek_case_and_combining_marks() {
        let prefix = "🚀 старт\n";
        let text = format!("{prefix}ΣΟΦΊΑ needle\n");
        let row = row_with(&text, "»σοφία« needle", "", 1);
        let mut cache = SnippetCache::default();
        assert_eq!(native_match_start(&row, &mut cache), Some(prefix.len()));
        let decomposed = format!("{prefix}σοφι\u{301}α needle\n");
        let row = row_with(&decomposed, "»σοφι\u{301}α« needle", "", 1);
        assert_eq!(native_match_start(&row, &mut cache), Some(prefix.len()));
        assert_eq!(utf16_len(&decomposed[..prefix.len()]), 9);
    }

    #[test]
    fn snippet_mapping_past_a_long_prefix_and_around_a_long_token() {
        let text = format!("{}# Section\n\nneedle\n", "filler ".repeat(20_000));
        let row = row_with(&text, "»needle«", "Section", 2);
        let mut cache = SnippetCache::default();
        assert_eq!(
            native_match_start(&row, &mut cache),
            Some(text.find("needle").expect("needle"))
        );
        let token = "ж".repeat(500);
        let text = format!("## Section\n\n{token} needle\n");
        let row = row_with(&text, "»needle«", "Section", 1);
        let packet = pack(&[row], "needle", "g", 0.0, 128).expect("packet");
        assert!(packet.bytes <= 128);
        assert_eq!(packet.results.len() + packet.omitted, 1);
        if let Some(item) = packet.results.first() {
            assert!(item.body.contains("needle"));
            assert!(json_len(item).expect("slot size") <= 128);
        }
    }

    #[test]
    fn snippet_mapping_escapes_regex_metacharacters() {
        let text = "## cost 1.5 * (x+y) \\ path\n";
        let row = row_with(text, "## »cost« 1.5 * (x+y) \\ path", "", 1);
        let mut cache = SnippetCache::default();
        assert_eq!(
            native_match_start(&row, &mut cache),
            Some(text.find("cost").expect("cost"))
        );
    }

    #[test]
    fn unmapped_snippet_falls_back_to_the_query_match() {
        let text = "# Section\n\nsomething else\n\nneedle target\n";
        let row = row_with(text, "»absent« … absent context", "Section", 1);
        let mut cache = SnippetCache::default();
        assert_eq!(native_match_start(&row, &mut cache), None);
        let window = excerpt_window(&row, "needle", 256, &mut cache);
        assert_eq!(window.anchor, text.find("needle").expect("needle"));
    }

    #[test]
    fn snippet_cache_is_bounded_and_repeated_fragments_agree() {
        let text = "## needle value\n";
        let mut cache = SnippetCache::default();
        let first = snippet_exec(text, "needle value", 0, &mut cache);
        let second = snippet_exec(text, "needle value", 0, &mut cache);
        assert_eq!(first, second);
        assert_eq!(cache.entries.len(), 1);
        for index in 0..20 {
            let absent = format!("absent{index}");
            assert!(snippet_exec(text, &absent, 0, &mut cache).is_none());
        }
        assert_eq!(cache.entries.len(), SNIPPET_CACHE_LIMIT);
    }
}
