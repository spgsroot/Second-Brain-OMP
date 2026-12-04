//! GitMark-compatible knowledge base core: discovery, search index, ranking and packets.
//!
//! Search behaviour and metadata semantics are ported from the pinned upstream snapshot in
//! `tools/upstream/ontoship` (GitMark 0.3.1, commit cb5de9a4bb6b30654e04777fa2461bf39f9433db).

pub mod cli;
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
