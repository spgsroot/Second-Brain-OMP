//! Style-aware YAML frontmatter parser shared by the CLI document layer and the
//! indexer's metadata layer.
//!
//! `serde_yaml` discards scalar style, so it cannot distinguish plain `yes`
//! (PyYAML 1.1 boolean) from quoted `"yes"` (string). This module parses YAML
//! events with `saphyr-parser`, resolves YAML 1.1 scalars only for plain,
//! untagged scalars, and honours explicit core tags. Quoted, literal and folded
//! scalars always stay strings.
//!
//! Reference backend: PyYAML 6.0.3 `safe_load` plus OntoShip `_plain`
//! (date/datetime isoformat, `+00:00` → `Z`). Benchmarks of the Python
//! implementation must declare whether PyYAML is installed, because without it
//! GitMark falls back to its own mini-YAML parser with different scalar rules.

use std::collections::HashMap;
use std::fmt;
use std::sync::LazyLock;

use chrono::{NaiveDate, NaiveTime};
use regex::Regex;
use saphyr_parser::{Event, Parser, ScalarStyle, Tag};

/// Ordered frontmatter value, matching Python `_plain` output.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Seq(Vec<Value>),
    Map(Vec<(String, Value)>),
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_mapping(&self) -> Option<&[(String, Value)]> {
        match self {
            Value::Map(entries) => Some(entries),
            _ => None,
        }
    }

    pub fn as_sequence(&self) -> Option<&[Value]> {
        match self {
            Value::Seq(items) => Some(items),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Str(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(value) => Some(*value),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(value) => Some(*value as f64),
            Value::Float(value) => Some(*value),
            _ => None,
        }
    }

    pub fn is_empty(&self) -> bool {
        match self {
            Value::Null => true,
            Value::Bool(_) => false,
            Value::Int(_) => false,
            Value::Float(_) => false,
            Value::Str(text) => text.is_empty(),
            Value::Seq(items) => items.is_empty(),
            Value::Map(entries) => entries.is_empty(),
        }
    }

    /// Python truthiness (method form used by the CLI).
    pub fn truthy(&self) -> bool {
        truthy(self)
    }

    /// Empty mapping constructor.
    pub fn map() -> Self {
        Value::Map(Vec::new())
    }

    /// Insert or replace a mapping entry, preserving first position.
    pub fn set(&mut self, key: &str, value: Value) {
        if let Value::Map(entries) = self {
            if let Some(entry) = entries.iter_mut().find(|(k, _)| k == key) {
                entry.1 = value;
            } else {
                entries.push((key.to_owned(), value));
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParseErrorKind {
    Syntax,
    Resource,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    message: String,
    kind: ParseErrorKind,
}

impl ParseError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ParseErrorKind::Syntax,
        }
    }

    fn resource(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ParseErrorKind::Resource,
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn kind(&self) -> ParseErrorKind {
        self.kind
    }

    /// Depth/node/alias budget errors must never be retried through another
    /// unbounded parser; they are resource limits, not permission checks.
    pub fn is_resource_limit(&self) -> bool {
        self.kind == ParseErrorKind::Resource
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ParseError {}

/// Parse one YAML document. Returns `Value::Null` for an empty document.
pub fn parse_document(raw: &str) -> Result<Value, ParseError> {
    let mut builder = Builder {
        source_len_chars: raw.chars().count(),
        source_ends_newline: raw.ends_with('\n'),
        ..Builder::default()
    };
    for event in Parser::new_from_str(raw) {
        let (event, span) = event.map_err(|error| {
            let message = format!("yaml: {error:?}");
            if message.contains("recursion limit exceeded") {
                ParseError::resource(message)
            } else {
                ParseError::new(message)
            }
        })?;
        builder.on_event(event, span)?;
    }
    let root = builder.root.unwrap_or(Raw::Null);
    finalize(root)
}

/// Parse frontmatter and require a top-level mapping.
pub fn parse_mapping(raw: &str) -> Result<Value, ParseError> {
    match parse_document(raw)? {
        Value::Map(entries) => Ok(Value::Map(entries)),
        _ => Err(ParseError::new("frontmatter is not a mapping")),
    }
}

/// Parse frontmatter exactly like pinned `parse_frontmatter`: strict
/// style-aware YAML when it yields a mapping, otherwise the pinned mini-YAML
/// fallback (also for valid non-mapping roots such as a top-level list).
/// Resource-limit errors are never retried through the fallback.
pub fn parse_frontmatter(raw: &str) -> Value {
    parse_frontmatter_checked(raw).0
}

/// Same as [`parse_frontmatter`], also returning the strict or fallback
/// diagnostic. Ordinary documents with a resource-limit frontmatter stay
/// readable: the value is an empty mapping and the diagnostic explains why.
pub fn parse_frontmatter_checked(raw: &str) -> (Value, Option<ParseError>) {
    match parse_document(raw) {
        Ok(Value::Map(entries)) => (Value::Map(entries), None),
        Ok(_) => match mini_yaml_checked(raw) {
            Ok(value) => (value, None),
            Err(error) => (Value::Map(Vec::new()), Some(error)),
        },
        Err(error) if error.is_resource_limit() => (Value::Map(Vec::new()), Some(error)),
        Err(strict_error) => match mini_yaml_checked(raw) {
            Ok(value) => (value, Some(strict_error)),
            Err(mini_error) => (Value::Map(Vec::new()), Some(mini_error)),
        },
    }
}

/// PyYAML 1.1 boolean word set for scalar resolution.
pub fn yaml11_bool(value: &str) -> Option<bool> {
    match value {
        "yes" | "Yes" | "YES" | "on" | "On" | "ON" | "true" | "True" | "TRUE" => Some(true),
        "no" | "No" | "NO" | "off" | "Off" | "OFF" | "false" | "False" | "FALSE" => Some(false),
        _ => None,
    }
}

/// Python truthiness.
pub fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Int(value) => *value != 0,
        Value::Float(value) => *value != 0.0,
        Value::Str(text) => !text.is_empty(),
        Value::Seq(items) => !items.is_empty(),
        Value::Map(entries) => !entries.is_empty(),
    }
}

/// Python `as_list`: `None`/empty string → empty, list unwraps, scalar wraps.
pub fn as_list(value: Option<&Value>) -> Vec<&Value> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Null => Vec::new(),
        Value::Str(text) if text.is_empty() => Vec::new(),
        Value::Seq(items) => items
            .iter()
            .filter(|item| {
                !matches!(item, Value::Null) && !matches!(item, Value::Str(s) if s.is_empty())
            })
            .collect(),
        other => vec![other],
    }
}

/// Python `str(value)`.
pub fn py_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Int(value) => value.to_string(),
        Value::Float(value) => py_float(*value),
        Value::Str(value) => value.clone(),
        Value::Seq(_) | Value::Map(_) => py_repr(value),
    }
}

/// Python `repr(value)` subset used by nested `str()` output.
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Str(text) => {
            let escaped = text
                .replace('\\', "\\\\")
                .replace('\'', "\\'")
                .replace('\n', "\\n");
            format!("'{escaped}'")
        }
        Value::Seq(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Map(entries) => {
            let parts: Vec<String> = entries
                .iter()
                .map(|(key, value)| {
                    format!("{}: {}", py_repr(&Value::Str(key.clone())), py_repr(value))
                })
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        other => py_str(other),
    }
}

/// Python `repr(float)`/`str(float)` formatting.
pub fn py_float(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf".to_owned()
        } else {
            "inf".to_owned()
        };
    }
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }
    // Rust's `{:e}` is the shortest round-trip scientific representation;
    // reshape it using Python's fixed/scientific threshold.
    let scientific = format!("{value:e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("scientific form");
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches('-');
    let mut digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
    while digits.len() > 1 && digits.ends_with('0') {
        digits.pop();
    }
    let exponent: i32 = exponent.parse().expect("scientific exponent");
    let sign = if negative { "-" } else { "" };
    if (-4..=15).contains(&exponent) {
        let mut out = String::from(sign);
        if exponent >= 0 {
            let integer_len = exponent as usize + 1;
            if digits.len() <= integer_len {
                out.push_str(&digits);
                for _ in 0..integer_len - digits.len() {
                    out.push('0');
                }
                out.push_str(".0");
            } else {
                out.push_str(&digits[..integer_len]);
                out.push('.');
                out.push_str(&digits[integer_len..]);
            }
        } else {
            out.push_str("0.");
            for _ in 0..(-exponent - 1) {
                out.push('0');
            }
            out.push_str(&digits);
        }
        out
    } else {
        let mut out = String::from(sign);
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        out.push(if exponent < 0 { '-' } else { '+' });
        let absolute = exponent.unsigned_abs();
        if absolute < 10 {
            out.push('0');
        }
        out.push_str(&absolute.to_string());
        out
    }
}

/// Python `json.dumps` float spelling: NaN/Infinity stay unquoted.
pub fn json_float(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_owned()
        } else {
            "Infinity".to_owned()
        };
    }
    py_float(value)
}

// ── parser internals ────────────────────────────────────────────────────────

/// Resource budget for a single frontmatter document. This protects process
/// integrity (stack, memory, shared-worker responsiveness); it is not a
/// permission or role gate.
const MAX_NODES: usize = 100_000;

#[derive(Clone)]
enum Raw {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Merge,
    Seq(Vec<Raw>),
    Map(Vec<(Raw, Raw)>),
}

enum Frame {
    Seq {
        items: Vec<Raw>,
        anchor: usize,
    },
    Map {
        entries: Vec<(Raw, Raw)>,
        pending: Option<Raw>,
        anchor: usize,
    },
}

#[derive(Default)]
struct Builder {
    stack: Vec<Frame>,
    root: Option<Raw>,
    anchors: HashMap<usize, (Raw, usize)>,
    documents: usize,
    nodes: usize,
    source_len_chars: usize,
    source_ends_newline: bool,
}

impl Builder {
    fn charge(&mut self, count: usize) -> Result<(), ParseError> {
        self.nodes = self
            .nodes
            .checked_add(count)
            .ok_or_else(|| ParseError::resource("frontmatter node budget exhausted"))?;
        if self.nodes > MAX_NODES {
            return Err(ParseError::resource("frontmatter node budget exceeded"));
        }
        Ok(())
    }

    fn on_event(&mut self, event: Event<'_>, span: saphyr_parser::Span) -> Result<(), ParseError> {
        match event {
            Event::Nothing | Event::StreamStart | Event::StreamEnd | Event::DocumentEnd => Ok(()),
            Event::DocumentStart(_) => {
                if self.documents > 0 || self.root.is_some() {
                    return Err(ParseError::new("expected a single YAML document"));
                }
                self.documents = 1;
                Ok(())
            }
            Event::Scalar(text, style, anchor, tag) => {
                let is_key = self.is_key_position();
                let mut value = resolve_scalar(&text, style, tag.as_deref(), is_key)?;
                trim_final_block_newline(
                    &mut value,
                    style,
                    span,
                    self.source_len_chars,
                    self.source_ends_newline,
                );
                self.charge(1)?;
                self.remember_anchor(anchor, &value);
                self.insert(value)
            }
            Event::SequenceStart(anchor, tag) => {
                check_collection_tag(tag.as_deref(), "seq")?;
                self.charge(1)?;
                self.stack.push(Frame::Seq {
                    items: Vec::new(),
                    anchor,
                });
                Ok(())
            }
            Event::SequenceEnd => {
                let Some(Frame::Seq { items, anchor }) = self.stack.pop() else {
                    return Err(ParseError::new("unexpected sequence end"));
                };
                let value = Raw::Seq(items);
                self.remember_anchor(anchor, &value);
                self.insert(value)
            }
            Event::MappingStart(anchor, tag) => {
                check_collection_tag(tag.as_deref(), "map")?;
                self.charge(1)?;
                self.stack.push(Frame::Map {
                    entries: Vec::new(),
                    pending: None,
                    anchor,
                });
                Ok(())
            }
            Event::MappingEnd => {
                let Some(Frame::Map {
                    entries,
                    pending,
                    anchor,
                }) = self.stack.pop()
                else {
                    return Err(ParseError::new("unexpected mapping end"));
                };
                if pending.is_some() {
                    return Err(ParseError::new("mapping key without a value"));
                }
                let value = Raw::Map(entries);
                self.remember_anchor(anchor, &value);
                self.insert(value)
            }
            Event::Alias(anchor) => {
                let (value, size) = self
                    .anchors
                    .get(&anchor)
                    .cloned()
                    .ok_or_else(|| ParseError::new("unknown YAML alias"))?;
                self.charge(size)?;
                self.insert(value)
            }
        }
    }

    fn is_key_position(&self) -> bool {
        matches!(self.stack.last(), Some(Frame::Map { pending: None, .. }))
    }

    fn remember_anchor(&mut self, anchor: usize, value: &Raw) {
        if anchor > 0 {
            let size = raw_size(value);
            self.anchors.insert(anchor, (value.clone(), size));
        }
    }

    fn insert(&mut self, value: Raw) -> Result<(), ParseError> {
        match self.stack.last_mut() {
            None => {
                if self.root.is_some() {
                    return Err(ParseError::new("multiple YAML root nodes"));
                }
                self.root = Some(value);
                Ok(())
            }
            Some(Frame::Seq { items, .. }) => {
                items.push(value);
                Ok(())
            }
            Some(Frame::Map {
                pending, entries, ..
            }) => {
                if pending.is_none() {
                    if matches!(value, Raw::Seq(_) | Raw::Map(_)) {
                        return Err(ParseError::new("unhashable YAML mapping key"));
                    }
                    *pending = Some(value);
                } else {
                    let key = pending.take().expect("pending key");
                    entries.push((key, value));
                }
                Ok(())
            }
        }
    }
}

fn check_collection_tag(tag: Option<&Tag>, expected: &str) -> Result<(), ParseError> {
    let Some(tag) = tag else {
        return Ok(());
    };
    if !tag.is_yaml_core_schema() {
        return Err(ParseError::new(format!("unsupported YAML tag {tag}")));
    }
    if tag.suffix != expected {
        return Err(ParseError::new(format!(
            "tag !!{} does not match a {} node",
            tag.suffix, expected
        )));
    }
    Ok(())
}

fn resolve_scalar(
    text: &str,
    style: ScalarStyle,
    tag: Option<&Tag>,
    is_key: bool,
) -> Result<Raw, ParseError> {
    if let Some(tag) = tag {
        if !tag.is_yaml_core_schema() {
            return Err(ParseError::new(format!("unsupported YAML tag {tag}")));
        }
        return match tag.suffix.as_str() {
            "str" => Ok(Raw::Str(text.to_owned())),
            "bool" => parse_bool(text)
                .map(Raw::Bool)
                .ok_or_else(|| ParseError::new(format!("invalid boolean {text:?}"))),
            "int" => parse_int(text)
                .map(Raw::Int)
                .ok_or_else(|| ParseError::new(format!("invalid integer {text:?}"))),
            "float" => parse_float(text)
                .map(Raw::Float)
                .ok_or_else(|| ParseError::new(format!("invalid float {text:?}"))),
            "null" => Ok(Raw::Null),
            "timestamp" => parse_timestamp_text(text)
                .map(Raw::Str)
                .ok_or_else(|| ParseError::new(format!("invalid timestamp {text:?}"))),
            "merge" if is_key => Ok(Raw::Merge),
            "merge" => Err(ParseError::new("merge tag is only valid on a mapping key")),
            "seq" | "map" => Err(ParseError::new(format!(
                "tag !!{} requires a collection node",
                tag.suffix
            ))),
            other => Err(ParseError::new(format!("unsupported YAML tag !!{other}"))),
        };
    }
    if style != ScalarStyle::Plain {
        return Ok(Raw::Str(text.to_owned()));
    }
    resolve_plain(text, is_key)
}

fn resolve_plain(text: &str, is_key: bool) -> Result<Raw, ParseError> {
    if text == "<<" {
        return if is_key {
            Ok(Raw::Merge)
        } else {
            Err(ParseError::new("merge tag is only valid on a mapping key"))
        };
    }
    if text.is_empty() || matches!(text, "~" | "null" | "Null" | "NULL") {
        return Ok(Raw::Null);
    }
    if let Some(value) = yaml11_bool(text) {
        return Ok(Raw::Bool(value));
    }
    if INT_RE.is_match(text) {
        return parse_int(text)
            .map(Raw::Int)
            .ok_or_else(|| ParseError::new(format!("integer out of range {text:?}")));
    }
    if FLOAT_RE.is_match(text) {
        return parse_float(text)
            .map(Raw::Float)
            .ok_or_else(|| ParseError::new(format!("invalid float {text:?}")));
    }
    if TIMESTAMP_RE.is_match(text) || DATE_RE.is_match(text) {
        return parse_timestamp_text(text)
            .map(Raw::Str)
            .ok_or_else(|| ParseError::new(format!("invalid timestamp {text:?}")));
    }
    Ok(Raw::Str(text.to_owned()))
}

static INT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[-+]?0b[0-1_]+|[-+]?0[0-7_]+|[-+]?(?:0|[1-9][0-9_]*)|[-+]?0x[0-9a-fA-F_]+|[-+]?[1-9][0-9_]*(?::[0-5]?[0-9])+)$",
    )
    .expect("integer regex")
});

static FLOAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:[-+]?(?:[0-9][0-9_]*)\.[0-9_]*(?:[eE][-+][0-9]+)?|\.[0-9][0-9_]*(?:[eE][-+][0-9]+)?|[-+]?[0-9][0-9_]*(?::[0-5]?[0-9])+\.[0-9_]*|[-+]?\.(?:inf|Inf|INF)|\.(?:nan|NaN|NAN))$",
    )
    .expect("float regex")
});

static DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^([0-9]{4})-([0-9]{2})-([0-9]{2})$").expect("date regex"));

static TIMESTAMP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^([0-9]{4})-([0-9]{1,2})-([0-9]{1,2})(?:[Tt]|[ \t]+)([0-9]{1,2}):([0-9]{2}):([0-9]{2})(?:\.([0-9]*))?(?:[ \t]*(Z|([-+])([0-9]{1,2})(?::([0-9]{2}))?))?$",
    )
    .expect("timestamp regex")
});

fn parse_bool(text: &str) -> Option<bool> {
    // Explicit !!bool is case-insensitive in PyYAML (`construct_yaml_bool`
    // lowercases); the implicit resolver only accepts the exact word set.
    match text.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Some(true),
        "no" | "false" | "off" => Some(false),
        _ => None,
    }
}

fn parse_int(text: &str) -> Option<i64> {
    let cleaned = text.replace('_', "");
    let (sign, digits) = match cleaned.as_bytes().first() {
        Some(b'+') => (1i64, &cleaned[1..]),
        Some(b'-') => (-1i64, &cleaned[1..]),
        _ => (1i64, cleaned.as_str()),
    };
    if digits.is_empty() {
        return None;
    }
    let value = if digits == "0" {
        0
    } else if let Some(hex) = digits.strip_prefix("0x") {
        i64::from_str_radix(hex, 16).ok()?
    } else if let Some(binary) = digits.strip_prefix("0b") {
        i64::from_str_radix(binary, 2).ok()?
    } else if digits.starts_with('0') {
        i64::from_str_radix(digits, 8).ok()?
    } else if digits.contains(':') {
        let mut value: i64 = 0;
        for part in digits.split(':') {
            value = value
                .checked_mul(60)?
                .checked_add(part.parse::<i64>().ok()?)?;
        }
        value
    } else {
        digits.parse::<i64>().ok()?
    };
    value.checked_mul(sign)
}

fn parse_float(text: &str) -> Option<f64> {
    let cleaned = text.replace('_', "");
    let lower = cleaned.to_ascii_lowercase();
    let (sign, body) = match lower.as_bytes().first() {
        Some(b'+') => (1.0f64, &lower[1..]),
        Some(b'-') => (-1.0f64, &lower[1..]),
        _ => (1.0f64, lower.as_str()),
    };
    if body == ".inf" {
        return Some(sign * f64::INFINITY);
    }
    if body == ".nan" {
        return Some(f64::NAN);
    }
    if body.contains(':') {
        let mut value = 0.0f64;
        for part in body.split(':') {
            value = value * 60.0 + part.parse::<f64>().ok()?;
        }
        return Some(sign * value);
    }
    cleaned.parse::<f64>().ok()
}

/// PyYAML timestamp → `_plain` ISO string.
fn parse_timestamp_text(text: &str) -> Option<String> {
    let text = text.trim();
    if let Some(captures) = DATE_RE.captures(text) {
        let year: i32 = captures.get(1)?.as_str().parse().ok()?;
        let month: u32 = captures.get(2)?.as_str().parse().ok()?;
        let day: u32 = captures.get(3)?.as_str().parse().ok()?;
        NaiveDate::from_ymd_opt(year, month, day)?;
        return Some(format!("{year:04}-{month:02}-{day:02}"));
    }
    let captures = TIMESTAMP_RE.captures(text)?;
    let year: i32 = captures.get(1)?.as_str().parse().ok()?;
    let month: u32 = captures.get(2)?.as_str().parse().ok()?;
    let day: u32 = captures.get(3)?.as_str().parse().ok()?;
    let hour: u32 = captures.get(4)?.as_str().parse().ok()?;
    let minute: u32 = captures.get(5)?.as_str().parse().ok()?;
    let second: u32 = captures.get(6)?.as_str().parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)?;
    NaiveTime::from_hms_opt(hour, minute, second)?;
    let mut fraction = captures.get(7).map(|m| m.as_str()).unwrap_or("");
    let micro: u32 = if fraction.is_empty() {
        0
    } else {
        if fraction.len() > 6 {
            fraction = &fraction[..6];
        }
        let padded = format!("{fraction:0<6}");
        padded.parse().ok()?
    };
    let mut out = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
    if micro > 0 {
        out.push_str(&format!(".{micro:06}"));
    }
    if let Some(zone) = captures.get(8) {
        let zone = zone.as_str();
        if zone == "Z" {
            out.push('Z');
        } else {
            let sign = captures.get(9).map(|m| m.as_str()).unwrap_or("+");
            let hours: i32 = captures
                .get(10)
                .map(|m| m.as_str())
                .unwrap_or("0")
                .parse()
                .ok()?;
            let minutes: i32 = captures
                .get(11)
                .map(|m| m.as_str())
                .unwrap_or("0")
                .parse()
                .ok()?;
            if hours == 0 && minutes == 0 {
                out.push('Z');
            } else {
                out.push_str(&format!("{sign}{hours:02}:{minutes:02}"));
            }
        }
    }
    Some(out)
}

fn trim_final_block_newline(
    value: &mut Raw,
    style: ScalarStyle,
    span: saphyr_parser::Span,
    source_len_chars: usize,
    source_ends_newline: bool,
) {
    if source_ends_newline || !matches!(style, ScalarStyle::Literal | ScalarStyle::Folded) {
        return;
    }
    if span.end.index() != source_len_chars {
        return;
    }
    if let Raw::Str(text) = value {
        if text.ends_with('\n') {
            text.pop();
        }
    }
}

fn raw_size(raw: &Raw) -> usize {
    match raw {
        Raw::Seq(items) => 1 + items.iter().map(raw_size).sum::<usize>(),
        Raw::Map(entries) => {
            1 + entries
                .iter()
                .map(|(key, value)| raw_size(key) + raw_size(value))
                .sum::<usize>()
        }
        Raw::Null | Raw::Bool(_) | Raw::Int(_) | Raw::Float(_) | Raw::Str(_) | Raw::Merge => 1,
    }
}

fn finalize(raw: Raw) -> Result<Value, ParseError> {
    match raw {
        Raw::Null => Ok(Value::Null),
        Raw::Bool(value) => Ok(Value::Bool(value)),
        Raw::Int(value) => Ok(Value::Int(value)),
        Raw::Float(value) => Ok(Value::Float(value)),
        Raw::Str(value) => Ok(Value::Str(value)),
        Raw::Merge => Err(ParseError::new("merge marker outside a mapping key")),
        Raw::Seq(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(finalize(item)?);
            }
            Ok(Value::Seq(out))
        }
        Raw::Map(entries) => {
            let merged = expand_merges(entries)?;
            let mut out: Vec<(String, Value)> = Vec::new();
            for (key, value) in merged {
                let key = key_string(&key)?;
                let value = finalize(value)?;
                set_string_entry(&mut out, key, value);
            }
            Ok(Value::Map(out))
        }
    }
}

fn expand_merges(entries: Vec<(Raw, Raw)>) -> Result<Vec<(Raw, Raw)>, ParseError> {
    // PyYAML collects merge entries, deletes the merge keys, then builds
    // `merge + explicit`: merged keys come first in output order and explicit
    // keys always win, regardless of where `<<` appeared.
    let mut merged: Vec<(Raw, Raw)> = Vec::new();
    let mut explicit: Vec<(Raw, Raw)> = Vec::new();
    for (key, value) in entries {
        if matches!(key, Raw::Merge) {
            match value {
                Raw::Map(source) => merged.extend(expand_merges(source)?),
                Raw::Seq(items) => {
                    // PyYAML reverses merge sequences so the first mapping wins.
                    for item in items.into_iter().rev() {
                        match item {
                            Raw::Map(source) => merged.extend(expand_merges(source)?),
                            _ => {
                                return Err(ParseError::new("merge sequence must contain mappings"))
                            }
                        }
                    }
                }
                _ => return Err(ParseError::new("merge value must be a mapping")),
            }
        } else {
            explicit.push((key, value));
        }
    }
    let mut out: Vec<(Raw, Raw)> = Vec::new();
    for (key, value) in merged {
        insert_raw_entry(&mut out, key, value);
    }
    for (key, value) in explicit {
        insert_raw_entry(&mut out, key, value);
    }
    Ok(out)
}

fn insert_raw_entry(entries: &mut Vec<(Raw, Raw)>, key: Raw, value: Raw) {
    if let Some(position) = entries
        .iter()
        .position(|(existing, _)| python_eq(existing, &key))
    {
        entries[position].1 = value;
    } else {
        entries.push((key, value));
    }
}

fn python_eq(left: &Raw, right: &Raw) -> bool {
    match (left, right) {
        (Raw::Null, Raw::Null) => true,
        (Raw::Bool(a), Raw::Bool(b)) => a == b,
        (Raw::Int(a), Raw::Int(b)) => a == b,
        (Raw::Float(a), Raw::Float(b)) => a == b,
        (Raw::Str(a), Raw::Str(b)) => a == b,
        (Raw::Bool(boolean), Raw::Int(integer)) | (Raw::Int(integer), Raw::Bool(boolean)) => {
            *integer == i64::from(*boolean)
        }
        (Raw::Bool(boolean), Raw::Float(float)) | (Raw::Float(float), Raw::Bool(boolean)) => {
            f64::from(u8::from(*boolean)) == *float
        }
        (Raw::Int(integer), Raw::Float(float)) | (Raw::Float(float), Raw::Int(integer)) => {
            *integer as f64 == *float
        }
        _ => false,
    }
}

fn key_string(raw: &Raw) -> Result<String, ParseError> {
    match raw {
        Raw::Null => Ok("None".to_owned()),
        Raw::Bool(true) => Ok("True".to_owned()),
        Raw::Bool(false) => Ok("False".to_owned()),
        Raw::Int(value) => Ok(value.to_string()),
        Raw::Float(value) => Ok(py_float(*value)),
        Raw::Str(value) => Ok(value.clone()),
        Raw::Merge | Raw::Seq(_) | Raw::Map(_) => {
            Err(ParseError::new("unsupported complex YAML mapping key"))
        }
    }
}

fn set_string_entry(entries: &mut Vec<(String, Value)>, key: String, value: Value) {
    if let Some(position) = entries.iter().position(|(existing, _)| *existing == key) {
        entries[position].1 = value;
    } else {
        entries.push((key, value));
    }
}

// ── pinned mini-YAML fallback ───────────────────────────────────────────────

static MINI_KV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^([^\s'"\[\{#-][^:]*?|"[^"]*"|'[^']*'):(?:\s+(.*)|\s*)$"#)
        .expect("mini yaml key regex")
});
static MINI_INT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-?\d+$").expect("mini integer regex"));

fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (index, ch) in line.char_indices() {
        match quote {
            Some(current) => {
                if ch == current {
                    quote = None;
                }
            }
            None => match ch {
                '\'' | '"' => quote = Some(ch),
                '#' if index == 0
                    || line[..index]
                        .chars()
                        .next_back()
                        .is_some_and(|prev| prev == ' ' || prev == '\t') =>
                {
                    return &line[..index];
                }
                _ => {}
            },
        }
    }
    line
}

fn split_top(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let (mut depth, mut quote) = (0i32, None::<char>);
    let mut current = String::new();
    for ch in text.chars() {
        if let Some(active) = quote {
            if ch == active {
                quote = None;
            }
        } else {
            match ch {
                '\'' | '"' => quote = Some(ch),
                '[' | '{' => depth += 1,
                ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    out.push(std::mem::take(&mut current));
                    continue;
                }
                _ => {}
            }
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        out.push(current);
    }
    out.into_iter().map(|part| part.trim().to_owned()).collect()
}

const MAX_MINI_DEPTH: usize = 128;
const MAX_MINI_NODES: usize = MAX_NODES;

fn charge_mini(nodes: &mut usize, count: usize) -> Result<(), ParseError> {
    *nodes = nodes
        .checked_add(count)
        .ok_or_else(|| ParseError::resource("mini-YAML node budget exhausted"))?;
    if *nodes > MAX_MINI_NODES {
        return Err(ParseError::resource("mini-YAML node budget exceeded"));
    }
    Ok(())
}

fn parse_scalar_checked(text: &str, depth: usize, nodes: &mut usize) -> Result<Value, ParseError> {
    if depth > MAX_MINI_DEPTH {
        return Err(ParseError::resource("mini-YAML nesting depth exceeded"));
    }
    charge_mini(nodes, 1)?;
    let text = text.trim();
    if text.is_empty() {
        return Ok(Value::Null);
    }
    let bytes = text.as_bytes();
    if bytes.first() == Some(&b'[') && bytes.last() == Some(&b']') {
        let parts = split_top(&text[1..text.len() - 1]);
        let mut items = Vec::with_capacity(parts.len());
        for part in parts {
            items.push(parse_scalar_checked(&part, depth + 1, nodes)?);
        }
        return Ok(Value::Seq(items));
    }
    if bytes.first() == Some(&b'{') && bytes.last() == Some(&b'}') {
        let mut map = Vec::new();
        for part in split_top(&text[1..text.len() - 1]) {
            if let Some(captures) = MINI_KV_RE.captures(&part) {
                let key = captures
                    .get(1)
                    .map(|m| m.as_str().trim_matches(['\'', '"']).to_owned())
                    .unwrap_or_default();
                let value = captures.get(2).map(|m| m.as_str()).unwrap_or("");
                map.push((key, parse_scalar_checked(value, depth + 1, nodes)?));
            }
        }
        return Ok(Value::Map(map));
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() > 1
        && chars[0] == chars[chars.len() - 1]
        && (chars[0] == '\'' || chars[0] == '"')
    {
        return Ok(Value::Str(chars[1..chars.len() - 1].iter().collect()));
    }
    match text.to_ascii_lowercase().as_str() {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        "null" | "~" => return Ok(Value::Null),
        _ => {}
    }
    if MINI_INT_RE.is_match(text) {
        if let Ok(value) = text.parse::<i64>() {
            return Ok(Value::Int(value));
        }
    }
    Ok(Value::Str(text.to_owned()))
}

fn indent_of(line: &str) -> i64 {
    line.chars()
        .take_while(|ch| *ch == ' ' || *ch == '\t')
        .count() as i64
}

fn child_mut<'a>(root: &'a mut Value, path: &[usize]) -> &'a mut Value {
    let mut node = root;
    for index in path {
        node = match node {
            Value::Map(entries) => &mut entries[*index].1,
            Value::Seq(items) => &mut items[*index],
            _ => unreachable!("mini yaml path points outside container"),
        };
    }
    node
}

fn map_child(root: &mut Value, path: &[usize], key: &str, value: Value) -> Vec<usize> {
    let container = child_mut(root, path);
    let Value::Map(entries) = container else {
        unreachable!("map_child on non-map");
    };
    let index = if let Some(index) = entries.iter().position(|(k, _)| k == key) {
        entries[index].1 = value;
        index
    } else {
        entries.push((key.to_owned(), value));
        entries.len() - 1
    };
    let mut child = path.to_vec();
    child.push(index);
    child
}

fn seq_child(root: &mut Value, path: &[usize], value: Value) -> Vec<usize> {
    let container = child_mut(root, path);
    let Value::Seq(items) = container else {
        unreachable!("seq_child on non-seq");
    };
    items.push(value);
    let mut child = path.to_vec();
    child.push(items.len() - 1);
    child
}

struct StackEntry {
    indent: i64,
    path: Vec<usize>,
    is_list: bool,
}

struct PendingBlock {
    indent: i64,
    path: Vec<usize>,
    key: String,
    style: char,
    lines: Vec<String>,
}

/// Pinned `_mini_yaml`: the stdlib-only parser used when PyYAML is absent or
/// rejects the document. It intentionally mirrors the Python algorithm, with a
/// resource budget so hostile nesting cannot abort the process.
fn mini_yaml_checked(raw: &str) -> Result<Value, ParseError> {
    let mut root = Value::map();
    let mut nodes = 0usize;
    charge_mini(&mut nodes, 1)?;
    let mut stack: Vec<StackEntry> = vec![StackEntry {
        indent: -1,
        path: Vec::new(),
        is_list: false,
    }];
    let mut pending: Option<(i64, Vec<usize>, String)> = None;
    let mut block: Option<PendingBlock> = None;

    for line in raw.split('\n') {
        if let Some(pending_block) = block.as_mut() {
            let ind = indent_of(line);
            if line.trim().is_empty() || ind > pending_block.indent {
                charge_mini(&mut nodes, 1)?;
                pending_block.lines.push(line.trim().to_owned());
                continue;
            }
            let separator = if pending_block.style == '|' {
                "\n"
            } else {
                " "
            };
            let text = pending_block.lines.join(separator).trim().to_owned();
            charge_mini(&mut nodes, 1)?;
            child_mut(&mut root, &pending_block.path).set(&pending_block.key, Value::Str(text));
            block = None;
        }

        let line = strip_comment(line).trim_end();
        if line.trim().is_empty() {
            continue;
        }
        charge_mini(&mut nodes, 1)?;
        let indent = indent_of(line);
        let stripped = line.trim();
        let is_item = stripped == "-" || stripped.starts_with("- ");
        if let Some((pending_indent, pending_path, pending_key)) = pending.take() {
            if indent > pending_indent || (is_item && indent == pending_indent) {
                charge_mini(&mut nodes, 1)?;
                let container = if is_item {
                    Value::Seq(Vec::new())
                } else {
                    Value::map()
                };
                let path = map_child(&mut root, &pending_path, &pending_key, container);
                stack.push(StackEntry {
                    indent,
                    path,
                    is_list: is_item,
                });
            }
        }
        while stack.len() > 1 {
            let top = stack.last().expect("stack head");
            if indent < top.indent || (indent == top.indent && top.is_list != is_item) {
                stack.pop();
            } else {
                break;
            }
        }
        let top = stack.last().expect("stack head");
        let container_path = top.path.clone();
        let container_is_list = top.is_list;

        if is_item && container_is_list {
            let value_text = stripped[1..].trim();
            let matches_key = !value_text.is_empty()
                && !matches!(value_text.as_bytes()[0], b'[' | b'{' | b'\'' | b'"')
                && MINI_KV_RE.is_match(value_text);
            if let Some(captures) = MINI_KV_RE.captures(value_text).filter(|_| matches_key) {
                charge_mini(&mut nodes, 1)?;
                let map = Value::map();
                let map_path = seq_child(&mut root, &container_path, map);
                stack.push(StackEntry {
                    indent: indent + 2,
                    path: map_path.clone(),
                    is_list: false,
                });
                let key = captures
                    .get(1)
                    .map(|m| m.as_str().trim_matches(['\'', '"']).to_owned())
                    .unwrap_or_default();
                let value = captures.get(2).map(|m| m.as_str()).unwrap_or("");
                if value.is_empty() {
                    child_mut(&mut root, &map_path).set(&key, Value::Null);
                    pending = Some((indent + 2, map_path, key));
                } else {
                    let scalar = parse_scalar_checked(value, 0, &mut nodes)?;
                    child_mut(&mut root, &map_path).set(&key, scalar);
                }
            } else {
                let scalar = parse_scalar_checked(value_text, 0, &mut nodes)?;
                seq_child(&mut root, &container_path, scalar);
            }
            continue;
        }

        if container_is_list {
            continue;
        }
        let Some(captures) = MINI_KV_RE.captures(stripped) else {
            continue;
        };
        let key = captures
            .get(1)
            .map(|m| m.as_str().trim_matches(['\'', '"']).to_owned())
            .unwrap_or_default();
        let value = captures.get(2).map(|m| m.as_str()).unwrap_or("").trim();
        if matches!(value, "|" | ">" | "|-" | ">-" | "|+" | ">+") {
            let style = value.chars().next().unwrap_or('|');
            child_mut(&mut root, &container_path).set(&key, Value::Str(String::new()));
            block = Some(PendingBlock {
                indent,
                path: container_path,
                key,
                style,
                lines: Vec::new(),
            });
        } else if value.is_empty() {
            child_mut(&mut root, &container_path).set(&key, Value::Null);
            pending = Some((indent, container_path, key));
        } else {
            let scalar = parse_scalar_checked(value, 0, &mut nodes)?;
            child_mut(&mut root, &container_path).set(&key, scalar);
        }
    }

    if let Some(block) = block {
        let separator = if block.style == '|' { "\n" } else { " " };
        let text = block.lines.join(separator).trim().to_owned();
        charge_mini(&mut nodes, 1)?;
        child_mut(&mut root, &block.path).set(&block.key, Value::Str(text));
    }
    Ok(root)
}

/// Pinned fallback value; a resource-limit failure yields an empty mapping so
/// callers that only need metadata never see a process abort.
pub fn mini_yaml(raw: &str) -> Value {
    mini_yaml_checked(raw).unwrap_or_else(|_| Value::Map(Vec::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_value<'a>(value: &'a Value, key: &str) -> &'a Value {
        value
            .get(key)
            .unwrap_or_else(|| panic!("missing key {key}"))
    }

    #[test]
    fn plain_scalars_resolve_and_quoted_scalars_stay_strings() {
        let value =
            parse_mapping("a: yes\nb: \"yes\"\nc: 'on'\nd: [no, \"off\", {e: ON, f: \"Off\"}]\n")
                .expect("yaml");
        assert_eq!(map_value(&value, "a"), &Value::Bool(true));
        assert_eq!(map_value(&value, "b"), &Value::Str("yes".to_owned()));
        assert_eq!(map_value(&value, "c"), &Value::Str("on".to_owned()));
        assert_eq!(
            map_value(&value, "d"),
            &Value::Seq(vec![
                Value::Bool(false),
                Value::Str("off".to_owned()),
                Value::Map(vec![
                    ("e".to_owned(), Value::Bool(true)),
                    ("f".to_owned(), Value::Str("Off".to_owned())),
                ]),
            ])
        );
    }

    #[test]
    fn mapping_keys_use_python_equality_then_stringify() {
        // PyYAML 6.0.3: {True: 'five', 'no': 2, None: 'four'} because 1 == True.
        let value =
            parse_mapping("yes: 1\n\"no\": 2\n1: three\n~: four\ntrue: five\n").expect("yaml");
        assert_eq!(
            value,
            Value::Map(vec![
                ("True".to_owned(), Value::Str("five".to_owned())),
                ("no".to_owned(), Value::Int(2)),
                ("None".to_owned(), Value::Str("four".to_owned())),
            ])
        );

        let quoted = parse_mapping("\"yes\": 1\n").expect("yaml");
        assert_eq!(quoted, Value::Map(vec![("yes".to_owned(), Value::Int(1))]));
    }

    #[test]
    fn explicit_core_tags_are_honoured() {
        let value = parse_mapping(
            "a: !!str yes\nb: !!bool \"yes\"\nc: !!int \"012\"\nd: !!float \"1.5\"\ne: !!null \"\"\nf: !!seq [yes]\ng: !!map {x: no}\nh: !!timestamp \"2026-01-01\"\n",
        )
        .expect("yaml");
        assert_eq!(map_value(&value, "a"), &Value::Str("yes".to_owned()));
        assert_eq!(map_value(&value, "b"), &Value::Bool(true));
        assert_eq!(map_value(&value, "c"), &Value::Int(10));
        assert_eq!(map_value(&value, "d"), &Value::Float(1.5));
        assert_eq!(map_value(&value, "e"), &Value::Null);
        assert_eq!(map_value(&value, "f"), &Value::Seq(vec![Value::Bool(true)]));
        assert_eq!(
            map_value(&value, "g"),
            &Value::Map(vec![("x".to_owned(), Value::Bool(false))])
        );
        assert_eq!(map_value(&value, "h"), &Value::Str("2026-01-01".to_owned()));
    }

    #[test]
    fn invalid_tags_and_tag_node_mismatches_error() {
        assert!(parse_mapping("a: !!bool \"maybe\"\n").is_err());
        assert!(parse_mapping("a: !custom yes\n").is_err());
        assert!(parse_mapping("a: !!seq scalar\n").is_err());
        assert!(parse_mapping("a: !!map [1]\n").is_err());
        assert!(parse_mapping("a: !!int \"1e3\"\n").is_err());
        assert!(parse_mapping("a: <<\n").is_err());
    }

    #[test]
    fn numbers_nulls_and_timestamps_match_pyyaml() {
        let value = parse_mapping(
            "a: 012\nb: 0b101\nc: 0x1f\nd: 1_000\ne: 1e3\nf: 1.5\ng: 1:30\nh: 2026-01-01\ni: \"2026-01-01 10:00:00\"\nj: 2026-01-01 10:00:00\nk: 2026-01-01T10:00:00Z\nl: 2026-01-01T10:00:00+03:00\nm: ~\nn: \"\"\no: |\n  yes\np: >\n  no\n",
        )
        .expect("yaml");
        assert_eq!(map_value(&value, "a"), &Value::Int(10));
        assert_eq!(map_value(&value, "b"), &Value::Int(5));
        assert_eq!(map_value(&value, "c"), &Value::Int(31));
        assert_eq!(map_value(&value, "d"), &Value::Int(1000));
        assert_eq!(map_value(&value, "e"), &Value::Str("1e3".to_owned()));
        assert_eq!(map_value(&value, "f"), &Value::Float(1.5));
        assert_eq!(map_value(&value, "g"), &Value::Int(90));
        assert_eq!(map_value(&value, "h"), &Value::Str("2026-01-01".to_owned()));
        assert_eq!(
            map_value(&value, "i"),
            &Value::Str("2026-01-01 10:00:00".to_owned())
        );
        assert_eq!(
            map_value(&value, "j"),
            &Value::Str("2026-01-01T10:00:00".to_owned())
        );
        assert_eq!(
            map_value(&value, "k"),
            &Value::Str("2026-01-01T10:00:00Z".to_owned())
        );
        assert_eq!(
            map_value(&value, "l"),
            &Value::Str("2026-01-01T10:00:00+03:00".to_owned())
        );
        assert_eq!(map_value(&value, "m"), &Value::Null);
        assert_eq!(map_value(&value, "n"), &Value::Str(String::new()));
        assert_eq!(map_value(&value, "o"), &Value::Str("yes\n".to_owned()));
        assert_eq!(map_value(&value, "p"), &Value::Str("no\n".to_owned()));
    }

    #[test]
    fn anchors_aliases_and_merge_keys_match_pyyaml() {
        let value =
            parse_mapping("base: &b {x: 1, y: yes}\nother: *b\nmerged:\n  <<: *b\n  z: 3\n")
                .expect("yaml");
        let base = map_value(&value, "base").clone();
        assert_eq!(map_value(&value, "other"), &base);
        assert_eq!(
            map_value(&value, "merged"),
            &Value::Map(vec![
                ("x".to_owned(), Value::Int(1)),
                ("y".to_owned(), Value::Bool(true)),
                ("z".to_owned(), Value::Int(3)),
            ])
        );
        assert!(parse_mapping("a: &x {b: 1}\nc: *missing\n").is_err());
    }

    #[test]
    fn merge_sequence_precedence_matches_pyyaml() {
        // PyYAML 6.0.3: first mapping in a merge sequence wins for duplicate keys.
        let value =
            parse_mapping("a: &a {x: 1, y: 1}\nb: &b {x: 2, z: 2}\nm:\n  <<: [*a, *b]\n  y: 9\n")
                .expect("yaml");
        assert_eq!(
            map_value(&value, "m"),
            &Value::Map(vec![
                ("x".to_owned(), Value::Int(1)),
                ("z".to_owned(), Value::Int(2)),
                ("y".to_owned(), Value::Int(9)),
            ])
        );
    }

    #[test]
    fn explicit_bool_tags_are_case_insensitive() {
        assert_eq!(
            map_value(
                &parse_mapping("a: !!bool \"YeS\"\nb: !!bool FALSE\n").expect("yaml"),
                "a"
            ),
            &Value::Bool(true)
        );
        assert_eq!(
            map_value(
                &parse_mapping("a: !!bool \"YeS\"\nb: !!bool FALSE\n").expect("yaml"),
                "b"
            ),
            &Value::Bool(false)
        );
    }

    #[test]
    fn duplicate_keys_last_value_wins() {
        assert_eq!(
            parse_mapping("a: 1\na: 2\n").expect("yaml"),
            Value::Map(vec![("a".to_owned(), Value::Int(2))])
        );
    }

    #[test]
    fn non_mapping_and_multiple_documents_error() {
        assert!(parse_mapping("- a\n- b\n").is_err());
        assert!(parse_mapping("a: 1\n---\nb: 2\n").is_err());
        assert_eq!(parse_document("").expect("empty"), Value::Null);
        assert_eq!(
            parse_document("- a\n- b\n").expect("sequence"),
            Value::Seq(vec![Value::Str("a".to_owned()), Value::Str("b".to_owned())])
        );
    }

    #[test]
    fn block_scalars_keep_pyyaml_chomping() {
        assert_eq!(
            map_value(&parse_mapping("a: |\n  x\nb: 2\n").expect("yaml"), "a"),
            &Value::Str("x\n".to_owned())
        );
        assert_eq!(
            map_value(&parse_mapping("a: |\n  x").expect("yaml"), "a"),
            &Value::Str("x".to_owned())
        );
        assert_eq!(
            map_value(&parse_mapping("a: >\n  x\n  y\n").expect("yaml"), "a"),
            &Value::Str("x y\n".to_owned())
        );
    }

    #[test]
    fn parse_frontmatter_falls_back_exactly_like_pinned_mini_yaml() {
        // PyYAML 6.0.3 rejects these, so pinned gitmark.py uses `_mini_yaml`.
        assert_eq!(
            parse_frontmatter("title: a: b\nnode_type: plan"),
            Value::Map(vec![
                ("title".to_owned(), Value::Str("a: b".to_owned())),
                ("node_type".to_owned(), Value::Str("plan".to_owned())),
            ])
        );
        assert_eq!(
            parse_frontmatter("a: b: c\nlist:\n  - x\n  - y: z"),
            Value::Map(vec![
                ("a".to_owned(), Value::Str("b: c".to_owned())),
                (
                    "list".to_owned(),
                    Value::Seq(vec![
                        Value::Str("x".to_owned()),
                        Value::Map(vec![("y".to_owned(), Value::Str("z".to_owned()))]),
                    ])
                ),
            ])
        );
        assert_eq!(
            parse_frontmatter("a:\n  b:\n    - k: v\n      l: w\n  c: [1, 2, {d: e}]\n"),
            Value::Map(vec![(
                "a".to_owned(),
                Value::Map(vec![
                    (
                        "b".to_owned(),
                        Value::Seq(vec![Value::Map(vec![
                            ("k".to_owned(), Value::Str("v".to_owned())),
                            ("l".to_owned(), Value::Str("w".to_owned())),
                        ])])
                    ),
                    (
                        "c".to_owned(),
                        Value::Seq(vec![
                            Value::Int(1),
                            Value::Int(2),
                            Value::Map(vec![("d".to_owned(), Value::Str("e".to_owned()))]),
                        ])
                    ),
                ])
            )])
        );
        // Valid non-mapping roots also go through mini-YAML upstream.
        assert_eq!(parse_frontmatter("- a\n- b"), Value::Map(Vec::new()));
        assert_eq!(parse_frontmatter("just text"), Value::Map(Vec::new()));
        assert_eq!(parse_frontmatter(""), Value::Map(Vec::new()));

        // Strict entry points still report diagnostics.
        assert!(parse_mapping("title: a: b").is_err());
        assert!(parse_mapping("- a\n- b").is_err());

        // A valid strict mapping keeps scalar styles.
        assert_eq!(
            parse_frontmatter("q: \"yes\"\np: yes"),
            Value::Map(vec![
                ("q".to_owned(), Value::Str("yes".to_owned())),
                ("p".to_owned(), Value::Bool(true)),
            ])
        );
    }

    #[test]
    fn explicit_keys_override_merges_and_merged_keys_come_first() {
        // PyYAML builds `merge + explicit`: merged positions first, values from
        // explicit keys regardless of where `<<` appears.
        assert_eq!(
            parse_mapping("title: Explicit\n<<: {title: Merged, other: x}\n").expect("yaml"),
            Value::Map(vec![
                ("title".to_owned(), Value::Str("Explicit".to_owned())),
                ("other".to_owned(), Value::Str("x".to_owned())),
            ])
        );
        assert_eq!(
            parse_mapping("a: 1\n<<: {b: 2}\nc: 3\n").expect("yaml"),
            Value::Map(vec![
                ("b".to_owned(), Value::Int(2)),
                ("a".to_owned(), Value::Int(1)),
                ("c".to_owned(), Value::Int(3)),
            ])
        );
        assert_eq!(
            parse_mapping("outer:\n  z: 1\n  <<: {x: 2, y: 3}\n").expect("yaml"),
            Value::Map(vec![(
                "outer".to_owned(),
                Value::Map(vec![
                    ("x".to_owned(), Value::Int(2)),
                    ("y".to_owned(), Value::Int(3)),
                    ("z".to_owned(), Value::Int(1)),
                ])
            )])
        );
        assert_eq!(
            parse_mapping("<<: {title: Merged}\ntitle: Explicit\n").expect("yaml"),
            Value::Map(vec![(
                "title".to_owned(),
                Value::Str("Explicit".to_owned())
            )])
        );
    }

    #[test]
    fn deep_flow_and_alias_bombs_are_resource_diagnostics() {
        let deep = format!("a: {}{}", "[".repeat(5_000), "]".repeat(5_000));
        let (value, error) = parse_frontmatter_checked(&deep);
        assert!(value.as_mapping().expect("mapping").is_empty());
        let error = error.expect("diagnostic");
        assert!(error.is_resource_limit(), "{error}");
        assert!(parse_mapping(&deep)
            .expect_err("strict depth error")
            .is_resource_limit());

        // Strict syntax error first, then the fallback must stop at its own
        // depth cap instead of recursing until a stack overflow.
        let fallback_deep = format!("title: a: b\ndeep: {}{}", "[".repeat(500), "]".repeat(500));
        let (value, error) = parse_frontmatter_checked(&fallback_deep);
        assert!(value.as_mapping().expect("mapping").is_empty());
        assert!(error.expect("diagnostic").is_resource_limit());

        let mut bomb = String::from("a0: &a0 [x]\n");
        for level in 1..=30 {
            bomb.push_str(&format!(
                "a{level}: &a{level} [*a{}, *a{}]\n",
                level - 1,
                level - 1
            ));
        }
        let (value, error) = parse_frontmatter_checked(&bomb);
        assert!(value.as_mapping().expect("mapping").is_empty());
        assert!(error.expect("diagnostic").is_resource_limit());
    }

    #[test]
    fn py_float_matches_python_repr_and_json_specials() {
        assert_eq!(py_float(1.0), "1.0");
        assert_eq!(py_float(0.0), "0.0");
        assert_eq!(py_float(-0.0), "-0.0");
        assert_eq!(py_float(1.5), "1.5");
        assert_eq!(py_float(123.456), "123.456");
        assert_eq!(py_float(1e15), "1000000000000000.0");
        assert_eq!(py_float(1e16), "1e+16");
        assert_eq!(py_float(1.5e20), "1.5e+20");
        assert_eq!(py_float(1e-4), "0.0001");
        assert_eq!(py_float(1e-5), "1e-05");
        assert_eq!(py_float(-123.456), "-123.456");
        assert_eq!(py_float(9999999999999998.0), "9999999999999998.0");
        assert_eq!(py_float(f64::NAN), "nan");
        assert_eq!(py_float(f64::INFINITY), "inf");
        assert_eq!(py_float(f64::NEG_INFINITY), "-inf");
        assert_eq!(json_float(f64::NAN), "NaN");
        assert_eq!(json_float(f64::INFINITY), "Infinity");
        assert_eq!(json_float(f64::NEG_INFINITY), "-Infinity");
        assert_eq!(json_float(1.5e20), "1.5e+20");
    }

    #[test]
    fn python_helpers_match_python_strings() {
        assert_eq!(py_str(&Value::Bool(false)), "False");
        assert_eq!(py_str(&Value::Null), "None");
        assert_eq!(
            py_str(&Value::Seq(vec![Value::Bool(true), Value::Int(2)])),
            "[True, 2]"
        );
        assert_eq!(yaml11_bool("TRUE"), Some(true));
        assert_eq!(yaml11_bool("y"), None);
        assert!(!truthy(&Value::Str(String::new())));
        assert!(!truthy(&Value::Bool(false)));
        assert!(truthy(&Value::Str("no".to_owned())));
    }
}
