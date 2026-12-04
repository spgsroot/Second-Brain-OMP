//! Ordered JSON value with Python `json.dumps` formatting.
//!
//! Output order is semantic for this CLI (upstream prints insertion order), so
//! `serde_json::Map` is not used for serialization: its key order depends on a
//! crate feature. Values are built explicitly; `compact` matches Python's
//! default separators, `pretty` matches `indent=` output.

use crate::metadata::json_float;

#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn str(value: impl Into<String>) -> Self {
        Self::Str(value.into())
    }

    pub fn obj() -> Self {
        Self::Obj(Vec::new())
    }

    pub fn push(&mut self, key: impl Into<String>, value: impl Into<Json>) {
        if let Self::Obj(entries) = self {
            entries.push((key.into(), value.into()));
        }
    }

    /// `json.dumps(..., ensure_ascii=False)` with default separators.
    pub fn compact(&self) -> String {
        let mut out = String::with_capacity(64);
        self.write_compact(&mut out);
        out
    }

    /// `json.dumps(..., ensure_ascii=False, indent=N)`.
    pub fn pretty(&self, indent: usize) -> String {
        let mut out = String::with_capacity(256);
        self.write_pretty(&mut out, indent, 0);
        out
    }

    fn write_compact(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Int(value) => out.push_str(&value.to_string()),
            Self::Float(value) => out.push_str(&json_float(*value)),
            Self::Str(value) => write_string(out, value),
            Self::Arr(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    item.write_compact(out);
                }
                out.push(']');
            }
            Self::Obj(entries) => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push_str(", ");
                    }
                    write_string(out, key);
                    out.push_str(": ");
                    value.write_compact(out);
                }
                out.push('}');
            }
        }
    }

    fn write_pretty(&self, out: &mut String, indent: usize, level: usize) {
        match self {
            Self::Arr(items) if !items.is_empty() => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    push_indent(out, indent, level + 1);
                    item.write_pretty(out, indent, level + 1);
                }
                out.push('\n');
                push_indent(out, indent, level);
                out.push(']');
            }
            Self::Obj(entries) if !entries.is_empty() => {
                out.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push('\n');
                    push_indent(out, indent, level + 1);
                    write_string(out, key);
                    out.push_str(": ");
                    value.write_pretty(out, indent, level + 1);
                }
                out.push('\n');
                push_indent(out, indent, level);
                out.push('}');
            }
            other => other.write_compact(out),
        }
    }
}

fn push_indent(out: &mut String, indent: usize, level: usize) {
    for _ in 0..indent * level {
        out.push(' ');
    }
}

fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

impl From<bool> for Json {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for Json {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<usize> for Json {
    fn from(value: usize) -> Self {
        Self::Int(value as i64)
    }
}

impl From<f64> for Json {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for Json {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<String> for Json {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_matches_python_separators() {
        let mut value = Json::obj();
        value.push("a", 1i64);
        value.push("b", Json::Arr(vec![Json::Null, Json::Bool(true)]));
        assert_eq!(value.compact(), r#"{"a": 1, "b": [null, true]}"#);
    }

    #[test]
    fn pretty_matches_python_indent() {
        let mut value = Json::obj();
        value.push("a", 1i64);
        value.push("b", Json::Arr(vec![Json::str("x"), Json::Arr(Vec::new())]));
        assert_eq!(
            value.pretty(2),
            "{\n  \"a\": 1,\n  \"b\": [\n    \"x\",\n    []\n  ]\n}"
        );
    }

    #[test]
    fn strings_are_escaped_not_ascii_folded() {
        let value = Json::str("й \"q\"\n</script>");
        assert_eq!(value.compact(), "\"й \\\"q\\\"\\n</script>\"");
    }
}
