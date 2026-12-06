//! GitMark Memory Bank CLI — Rust port of OntoShip `gitmark.py` 0.3.1.
//!
//! Upstream is pinned at commit `cb5de9a4bb6b30654e04777fa2461bf39f9433db`;
//! see `tools/upstream/ontoship/PROVENANCE.md`. Entry point is
//! [`run`]: pass `std::env::args().skip(1)` and exit with the returned code.

pub mod args;
pub mod attrs;
pub mod doc;
pub mod health;
pub mod json;
pub mod lint;
pub mod map;
mod map_template;
pub mod query;
pub mod search;
pub mod secrets;
pub mod serve;
pub mod stat;
pub mod toc;
pub mod util;

use std::path::{Path, PathBuf};

use crate::engine::Engine;
use crate::Result;

pub const VERSION: &str = "0.3.1";
pub const DB_REL: &str = ".gitmark/index.db";

use args::{Command, Parsed};

/// Run the CLI. `argv` excludes the program name (like `sys.argv[1:]`).
/// Expected failures print an upstream-style message and return an exit code;
/// `Err` is reserved for unexpected internal failures.
pub fn run(argv: &[String]) -> Result<i32> {
    let parsed = match args::parse(argv) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("gitmark: error: {message}");
            eprintln!("{}", args::USAGE);
            return Ok(2);
        }
    };
    let (root, command) = match parsed {
        Parsed::Help(text) => {
            print!("{text}");
            return Ok(0);
        }
        Parsed::Run { root, command } => (resolve_root(root)?, command),
    };

    match command {
        Command::Index { .. } => cmd_index(&root),
        Command::Search {
            query,
            k,
            json,
            types,
            statuses,
            services,
            scope,
        } => {
            let path = index_path(&root);
            if !path.exists() {
                eprintln!("Индекс не найден — запусти `gitmark index`");
                return Ok(1);
            }
            let mut engine = Engine::open(&root, &path)?;
            if !engine.ready() || engine.stale_schema() {
                eprintln!("Индекс старой версии — запусти `gitmark index`");
                return Ok(1);
            }
            let hits = search::execute(
                &mut engine,
                &query,
                k,
                types.as_deref(),
                statuses.as_deref(),
                services.as_deref(),
                scope.as_str(),
            )?;
            if json {
                println!("{}", search::to_json(&hits));
            } else {
                print!("{}", search::format_text(&hits));
            }
            Ok(0)
        }
        Command::Query {
            conds,
            fields,
            count_by,
            json,
        } => cmd_query(&root, &conds, &fields, count_by.as_deref(), json),
        Command::Map { out } => cmd_map(&root, out),
        Command::Serve { port } => {
            serve::run(&root, port)?;
            Ok(0)
        }
        Command::Stat => cmd_stat(&root),
        Command::Lint {
            paths,
            strict,
            json,
            baseline,
        } => cmd_lint(&root, &paths, strict, json, baseline.as_deref()),
        Command::Health { json } => cmd_health(&root, json),
        Command::Toc { write } => cmd_toc(&root, write),
        Command::Secrets { files } => cmd_secrets(&root, &files),
        Command::Attrs { write } => cmd_attrs(&root, write),
        Command::Version => {
            println!("gitmark {VERSION}");
            Ok(0)
        }
    }
}

fn resolve_root(root: Option<PathBuf>) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    match root {
        // Upstream: Path(a.root).resolve(). A supplied root is used exactly as
        // given (canonicalized) and never climbs to an enclosing git root.
        Some(path) => {
            let start = if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            };
            Ok(crate::canonical_path(&start)
                .unwrap_or_else(|_| std::path::absolute(&start).unwrap_or(start)))
        }
        None => Ok(doc::repo_root(&cwd)),
    }
}

fn index_path(root: &Path) -> PathBuf {
    root.join(DB_REL)
}

fn cmd_index(root: &Path) -> Result<i32> {
    let path = index_path(root);
    let mut engine = Engine::open(root, &path)?;
    let _ = engine.refresh()?;
    let stats = stat::Stats::from_value(&engine.index_stats()?);
    let diagnostics = stat::format_diagnostics(&stats);
    if !diagnostics.is_empty() {
        eprint!("{diagnostics}");
    }
    println!("{}", stat::format_index(&stats));
    Ok(0)
}

fn cmd_stat(root: &Path) -> Result<i32> {
    let path = index_path(root);
    if !path.exists() {
        println!("индекс не построен — `gitmark index`");
        return Ok(0);
    }
    let engine = Engine::open(root, &path)?;
    let stats = stat::Stats::from_value(&engine.index_stats()?);
    if !stats.indexed {
        println!("индекс не построен — `gitmark index`");
        return Ok(0);
    }
    let diagnostics = stat::format_diagnostics(&stats);
    if !diagnostics.is_empty() {
        eprint!("{diagnostics}");
    }
    println!("{}", stat::format_stat(&stats));
    Ok(0)
}

pub(crate) fn cmd_query(
    root: &Path,
    conds: &[String],
    fields: &str,
    count_by: Option<&str>,
    as_json: bool,
) -> Result<i32> {
    let output = match query::execute(root, conds, count_by) {
        Ok(output) => output,
        Err(message) => {
            eprintln!("{message}");
            return Ok(1);
        }
    };
    if as_json {
        println!("{}", query::render_json(&output));
    } else {
        print!("{}", query::render_text(&output, fields));
    }
    Ok(0)
}

fn cmd_map(root: &Path, out: Option<PathBuf>) -> Result<i32> {
    let out = out.unwrap_or_else(|| root.join("docs").join("docs-map.html"));
    let result = map::execute(root, &out)?;
    println!("{}", map::format(&result));
    Ok(0)
}

fn cmd_lint(
    root: &Path,
    paths: &[String],
    strict: bool,
    as_json: bool,
    baseline: Option<&str>,
) -> Result<i32> {
    if let Some(reference) = baseline {
        let compared = match lint::baseline(root, reference) {
            Ok(compared) => compared,
            Err(message) => {
                eprintln!("\x1b[31mне смог сравнить\x1b[0m — {message}");
                return Ok(2);
            }
        };
        print!("{}", lint::format_baseline(&compared, reference));
        return Ok(if compared.grew { 1 } else { 0 });
    }
    let selected = if paths.is_empty() { None } else { Some(paths) };
    let result = lint::execute(root, selected);
    if as_json {
        println!("{}", lint::render_json(&result));
    } else {
        print!("{}", lint::render_text(&result));
    }
    if strict && result.errors() > 0 {
        return Ok(1);
    }
    Ok(0)
}

fn cmd_health(root: &Path, as_json: bool) -> Result<i32> {
    let health = health::execute(root);
    if as_json {
        println!("{}", health::render_json(&health));
    } else {
        print!("{}", health::render_text(&health));
    }
    Ok(0)
}

fn cmd_toc(root: &Path, write: bool) -> Result<i32> {
    let result = toc::execute(root, write)?;
    for rel in &result.stale {
        println!(
            "{}: {}",
            if write {
                "✓ собран"
            } else {
                "разошёлся"
            },
            rel
        );
    }
    println!(
        "индексов с блоком gitmark:toc: {} · {}: {}",
        result.checked,
        if write {
            "обновлено"
        } else {
            "разошлось"
        },
        result.stale.len()
    );
    Ok(if !write && !result.stale.is_empty() {
        1
    } else {
        0
    })
}

fn cmd_secrets(root: &Path, files: &[String]) -> Result<i32> {
    let result = secrets::execute(root, files)?;
    for (rel, line, name, masked) in &result.found {
        println!("\x1b[31m{rel}:{line}\x1b[0m {name} {masked}");
    }
    if result.found.is_empty() {
        println!("✓ чисто ({} файлов)", result.checked);
    } else {
        println!(
            "найдено: {} ({} файлов)",
            result.found.len(),
            result.checked
        );
    }
    Ok(if result.found.is_empty() { 0 } else { 1 })
}

fn cmd_attrs(root: &Path, write: bool) -> Result<i32> {
    let result = attrs::execute(root, write)?;
    if result.missing.is_empty() {
        println!("✓ .gitattributes: индексы склеиваются (merge=union)");
        return Ok(0);
    }
    if write {
        println!(
            "✓ дописано в .gitattributes:\n  {}",
            result.missing.join("\n  ")
        );
    } else {
        println!(
            "нет в .gitattributes (gitmark attrs --write):\n  {}",
            result.missing.join("\n  ")
        );
    }
    Ok(if write { 0 } else { 1 })
}
