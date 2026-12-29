//! GitMark-compatible knowledge base core: discovery, search index, ranking and packets.
//!
//! Search behaviour and metadata semantics are ported from the pinned upstream snapshot in
//! `tools/upstream/ontoship` (GitMark 0.3.1, commit cb5de9a4bb6b30654e04777fa2461bf39f9433db).

pub mod cli;
mod concepts;
pub mod engine;
pub mod host;
pub mod journal;
pub mod metadata;
pub mod model;
pub mod packet;
pub mod policy;
pub mod rank;
pub mod runtime;

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

/// Canonicalize a path and strip Windows verbatim `\\?\` prefixes so stored paths
/// match Node/Bun `realpathSync` and filesystem watcher events.
pub fn canonical_path(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let real = std::fs::canonicalize(path)?;
    Ok(strip_verbatim(real))
}

#[cfg(windows)]
pub fn strip_verbatim(path: std::path::PathBuf) -> std::path::PathBuf {
    if let Some(s) = path.to_str() {
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return std::path::PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return std::path::PathBuf::from(rest);
        }
    }
    path
}

#[cfg(not(windows))]
pub fn strip_verbatim(path: std::path::PathBuf) -> std::path::PathBuf {
    path
}
