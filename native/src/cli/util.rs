//! Small platform helpers shared by the GitMark CLI port: atomic writes, CSV,
//! Python-compatible line splitting and rounding, temp dirs.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `_csv`: comma-separated values; an absent or empty value yields `None`.
pub fn csv(value: Option<&str>) -> Option<Vec<String>> {
    let value = value?;
    if value.is_empty() {
        return None;
    }
    let items: Vec<String> = value
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

/// Write via a sibling temp file and rename, so a crash never leaves a
/// half-written Markdown or index file in place.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::create_dir_all(parent)?;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "out".to_owned());
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = path.with_file_name(format!(
        ".{name}.gitmark-tmp-{}-{nanos}-{unique}",
        std::process::id()
    ));
    let existing_permissions = fs::metadata(path).ok().map(|meta| meta.permissions());
    fs::write(&tmp, bytes)?;
    if let Some(permissions) = existing_permissions {
        let _ = fs::set_permissions(&tmp, permissions);
    }
    match fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(error)
        }
    }
}

pub fn atomic_write_str(path: &Path, text: &str) -> io::Result<()> {
    atomic_write(path, text.as_bytes())
}

/// `str.splitlines()`: Python splits on more boundaries than `str::lines`
/// and drops a trailing empty line.
pub fn py_splitlines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    static BREAK_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:\r\n|[\r\n\v\f\x1c-\x1e\x85\u{2028}\u{2029}])").expect("line break regex")
    });
    let mut out: Vec<String> = BREAK_RE.split(text).map(str::to_owned).collect();
    if text.chars().last().is_some_and(|c| {
        matches!(
            c,
            '\r' | '\n' | '\u{0b}' | '\u{0c}' | '\u{1c}'
                ..='\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
        )
    }) {
        out.pop();
    }
    out
}

/// Python `round()` for floats: ties to even.
pub fn py_round(value: f64) -> i64 {
    if !value.is_finite() {
        return 0;
    }
    value.round_ties_even() as i64
}

/// Python `repr(float)`-ish formatting used by `str()` and `json.dumps`.
pub use crate::metadata::py_float;

/// Relative POSIX path of `path` under `root`; `None` when it escapes.
pub fn relative_posix(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => return None,
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Recursive `rm -rf` for a scratch directory; errors are deliberately ignored.
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(prefix: &str) -> io::Result<Self> {
        let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path =
            std::env::temp_dir().join(format!("{prefix}{}-{nanos}-{unique}", std::process::id()));
        fs::create_dir(&path)?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_matches_python() {
        assert_eq!(csv(None), None);
        assert_eq!(csv(Some("")), None);
        assert_eq!(csv(Some(" , ")), None);
        assert_eq!(
            csv(Some("a, b,,c")),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
    }

    #[test]
    fn splitlines_matches_python() {
        assert_eq!(py_splitlines("a\nb\n"), vec!["a", "b"]);
        assert_eq!(py_splitlines("a\r\nb"), vec!["a", "b"]);
        assert_eq!(py_splitlines("a\rb"), vec!["a", "b"]);
        assert_eq!(py_splitlines(""), Vec::<String>::new());
        assert_eq!(py_splitlines("a\n\nb"), vec!["a", "", "b"]);
    }

    #[test]
    fn rounding_is_ties_even() {
        assert_eq!(py_round(2.5), 2);
        assert_eq!(py_round(3.5), 4);
        assert_eq!(py_round(2.4), 2);
    }
}
