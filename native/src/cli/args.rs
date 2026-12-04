//! Argument parsing for the GitMark CLI. Mirrors the argparse surface of
//! OntoShip 0.3.1 without pulling in an argument-parsing dependency.

use std::path::PathBuf;

pub const USAGE: &str =
    "usage: gitmark [-h] [--root ROOT] {index,search,query,map,serve,stat,lint,health,toc,secrets,attrs,version} ...";

const HELP: &str = "\
usage: gitmark [-h] [--root ROOT] COMMAND ...

GitMark Memory Bank — md+git knowledge base CLI

commands:
  index                 построить индекс
  search QUERY          искать (-k, --json, --type, --status, --service, --scope)
  query COND...         структурный запрос по frontmatter (--fields, --count-by, --json)
  map                   HTML обзор+граф (-o OUT)
  serve                 локальный http (-p PORT)
  stat                  статистика
  lint                  проверить онтологию I1-I9 (paths, --strict, --json, --baseline REF)
  health                скоркард БЗ (--json)
  toc                   собрать блоки gitmark:toc (--write)
  secrets               токены/ключи/пароли (files)
  attrs                 .gitattributes merge=union (--write)
  version               версия

options:
  -h, --help            показать помощь
  --root ROOT           корень репо (по умолчанию — авто по .git)
";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    All,
    Live,
    History,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Scope::All => "all",
            Scope::Live => "live",
            Scope::History => "history",
        }
    }
}

#[derive(Debug)]
pub enum Command {
    Index {
        force: bool,
    },
    Search {
        query: String,
        k: i64,
        json: bool,
        types: Option<Vec<String>>,
        statuses: Option<Vec<String>>,
        services: Option<Vec<String>>,
        scope: Scope,
    },
    Query {
        conds: Vec<String>,
        fields: String,
        count_by: Option<String>,
        json: bool,
    },
    Map {
        out: Option<PathBuf>,
    },
    Serve {
        port: u16,
    },
    Stat,
    Lint {
        paths: Vec<String>,
        strict: bool,
        json: bool,
        baseline: Option<String>,
    },
    Health {
        json: bool,
    },
    Toc {
        write: bool,
    },
    Secrets {
        files: Vec<String>,
    },
    Attrs {
        write: bool,
    },
    Version,
}

pub enum Parsed {
    Help(String),
    Run {
        root: Option<PathBuf>,
        command: Command,
    },
}

/// Argparse treats a dash-prefixed token containing whitespace as a positional
/// (`_parse_optional` returns None when `" " in arg_string`).
fn looks_like_option(arg: &str) -> bool {
    arg.starts_with('-') && arg != "-" && !arg.chars().any(char::is_whitespace)
}

/// Resolve one long option through argparse-style unambiguous abbreviation.
/// Returns the canonical option including an attached `=value` suffix.
fn resolve_long(arg: &str, options: &[&'static str]) -> Result<Option<String>, String> {
    if !arg.starts_with("--") {
        return Ok(None);
    }
    let (name, value) = match arg.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (arg, None),
    };
    if options.contains(&name) {
        return Ok(Some(arg.to_owned()));
    }
    let matches: Vec<&str> = options
        .iter()
        .copied()
        .filter(|option| option.starts_with(name))
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(match value {
            Some(value) => format!("{}={value}", matches[0]),
            None => matches[0].to_owned(),
        })),
        _ => Err(format!(
            "ambiguous option: {name} could match {}",
            matches.join(", ")
        )),
    }
}

/// Expand unambiguous long-option abbreviations before normal parsing. After
/// `--` nothing is expanded, matching argparse.
fn expand_long_options(args: &[String], options: &[&'static str]) -> Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(args.len());
    let mut literal = false;
    for arg in args {
        if literal {
            out.push(arg.clone());
            continue;
        }
        if arg == "--" {
            literal = true;
            out.push(arg.clone());
            continue;
        }
        match resolve_long(arg, options)? {
            Some(resolved) => out.push(resolved),
            None => out.push(arg.clone()),
        }
    }
    Ok(out)
}

pub fn parse(argv: &[String]) -> Result<Parsed, String> {
    let mut index = 0usize;
    let mut root: Option<PathBuf> = None;
    while index < argv.len() {
        let arg = &argv[index];
        if arg == "-h" {
            return Ok(Parsed::Help(HELP.to_owned()));
        }
        match resolve_long(arg, &["--root", "--help"])? {
            Some(resolved) if resolved == "--help" => {
                return Ok(Parsed::Help(HELP.to_owned()));
            }
            Some(resolved) if resolved == "--root" => {
                index += 1;
                let value = argv
                    .get(index)
                    .ok_or_else(|| "argument --root: expected one argument".to_owned())?;
                root = Some(PathBuf::from(value));
            }
            Some(resolved) if resolved.starts_with("--root=") => {
                root = Some(PathBuf::from(&resolved["--root=".len()..]));
            }
            _ => break,
        }
        index += 1;
    }
    let command_name = argv
        .get(index)
        .ok_or_else(|| "the following arguments are required: cmd".to_owned())?;
    let rest = &argv[index + 1..];
    let parsed = match command_name.as_str() {
        "index" => parse_index(rest),
        "search" => parse_search(rest),
        "query" => parse_query(rest),
        "map" => parse_map(rest),
        "serve" => parse_serve(rest),
        "stat" => parse_bare(rest, Command::Stat),
        "lint" => parse_lint(rest),
        "health" => parse_health(rest),
        "toc" => parse_toc(rest),
        "secrets" => parse_secrets(rest),
        "attrs" => parse_attrs(rest),
        "version" => parse_bare(rest, Command::Version),
        other => {
            return Err(format!(
                "argument cmd: invalid choice: '{other}' (choose from index, search, query, map, serve, stat, lint, health, toc, secrets, attrs, version)"
            ));
        }
    };
    let command = match parsed {
        Ok(command) => command,
        Err(message) => match message.strip_prefix("help:") {
            Some(name) => return Ok(Parsed::Help(sub_help(name))),
            None => return Err(message),
        },
    };
    Ok(Parsed::Run { root, command })
}

fn parse_bare(args: &[String], command: Command) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--help"])?;
    if let Some(argument) = expanded.first() {
        match argument.as_str() {
            "-h" | "--help" => return Err("help:bare".to_owned()),
            other => return Err(format!("unrecognized arguments: {other}")),
        }
    }
    Ok(command)
}

fn sub_help(name: &str) -> String {
    if name == "bare" {
        return "usage: gitmark [-h] [--root ROOT] COMMAND ...\n".to_owned();
    }
    format!("usage: gitmark {name} [-h]\n")
}

fn parse_index(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--force", "--help"])?;
    let mut force = false;
    let mut index = 0usize;
    while index < expanded.len() {
        match expanded[index].as_str() {
            "--force" => force = true,
            "-h" | "--help" => return Err("help:index".to_owned()),
            other => return Err(format!("unrecognized arguments: {other}")),
        }
        index += 1;
    }
    Ok(Command::Index { force })
}

fn csv_arg(value: &str) -> Option<Vec<String>> {
    let items: Vec<String> = value
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    if items.is_empty() {
        None
    } else {
        Some(items)
    }
}

fn parse_search(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(
        args,
        &[
            "--json",
            "--type",
            "--status",
            "--service",
            "--scope",
            "--help",
        ],
    )?;
    let args = expanded.as_slice();
    let mut query: Option<String> = None;
    let mut k = 8i64;
    let mut json = false;
    let mut types = None;
    let mut statuses = None;
    let mut services = None;
    let mut scope = Scope::All;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            for extra in &args[index + 1..] {
                if query.is_some() {
                    return Err(format!("unrecognized arguments: {extra}"));
                }
                query = Some(extra.to_owned());
            }
            break;
        }
        let take_value = |name: &str, index: &mut usize| -> Result<String, String> {
            *index += 1;
            args.get(*index)
                .cloned()
                .ok_or_else(|| format!("argument {name}: expected one argument"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Err("help:search".to_owned()),
            "-k" => {
                let value = take_value("-k", &mut index)?;
                k = value
                    .parse()
                    .map_err(|_| format!("argument -k: invalid int value: '{value}'"))?;
            }
            _ if arg.starts_with("-k") => {
                let value = &arg[2..];
                k = value
                    .parse()
                    .map_err(|_| format!("argument -k: invalid int value: '{value}'"))?;
            }
            "--json" => json = true,
            "--type" => {
                let value = take_value("--type", &mut index)?;
                types = csv_arg(&value);
            }
            _ if arg.starts_with("--type=") => types = csv_arg(&arg["--type=".len()..]),
            "--status" => {
                let value = take_value("--status", &mut index)?;
                statuses = csv_arg(&value);
            }
            _ if arg.starts_with("--status=") => statuses = csv_arg(&arg["--status=".len()..]),
            "--service" => {
                let value = take_value("--service", &mut index)?;
                services = csv_arg(&value);
            }
            _ if arg.starts_with("--service=") => services = csv_arg(&arg["--service=".len()..]),
            "--scope" => {
                let value = take_value("--scope", &mut index)?;
                scope = parse_scope(&value)?;
            }
            _ if arg.starts_with("--scope=") => scope = parse_scope(&arg["--scope=".len()..])?,
            other if looks_like_option(other) => {
                return Err(format!("unrecognized arguments: {other}"));
            }
            other => {
                if query.is_some() {
                    return Err(format!("unrecognized arguments: {other}"));
                }
                query = Some(other.to_owned());
            }
        }
        index += 1;
    }
    let query = query.ok_or_else(|| "the following arguments are required: query".to_owned())?;
    Ok(Command::Search {
        query,
        k,
        json,
        types,
        statuses,
        services,
        scope,
    })
}

fn parse_scope(value: &str) -> Result<Scope, String> {
    match value {
        "all" => Ok(Scope::All),
        "live" => Ok(Scope::Live),
        "history" => Ok(Scope::History),
        other => Err(format!(
            "argument --scope: invalid choice: '{other}' (choose from all, live, history)"
        )),
    }
}

fn parse_query(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--json", "--fields", "--count-by", "--help"])?;
    let args = expanded.as_slice();
    let mut conds = Vec::new();
    let mut fields = "path,type,title,status".to_owned();
    let mut count_by = None;
    let mut json = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            conds.extend(args[index + 1..].iter().cloned());
            break;
        }
        match arg.as_str() {
            "-h" | "--help" => return Err("help:query".to_owned()),
            "--json" => json = true,
            "--fields" => {
                index += 1;
                fields = args
                    .get(index)
                    .cloned()
                    .ok_or_else(|| "argument --fields: expected one argument".to_owned())?;
            }
            _ if arg.starts_with("--fields=") => fields = arg["--fields=".len()..].to_owned(),
            "--count-by" => {
                index += 1;
                count_by = Some(
                    args.get(index)
                        .cloned()
                        .ok_or_else(|| "argument --count-by: expected one argument".to_owned())?,
                );
            }
            _ if arg.starts_with("--count-by=") => {
                count_by = Some(arg["--count-by=".len()..].to_owned());
            }
            other if looks_like_option(other) => {
                return Err(format!("unrecognized arguments: {other}"));
            }
            other => conds.push(other.to_owned()),
        }
        index += 1;
    }
    Ok(Command::Query {
        conds,
        fields,
        count_by,
        json,
    })
}

fn parse_map(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--out", "--help"])?;
    let args = expanded.as_slice();
    let mut out = None;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-h" | "--help" => return Err("help:map".to_owned()),
            "-o" | "--out" => {
                index += 1;
                out = Some(PathBuf::from(args.get(index).ok_or_else(|| {
                    "argument -o/--out: expected one argument".to_owned()
                })?));
            }
            _ if arg.starts_with("-o") && arg.len() > 2 => {
                out = Some(PathBuf::from(&arg[2..]));
            }
            _ if arg.starts_with("--out=") => out = Some(PathBuf::from(&arg["--out=".len()..])),
            other => return Err(format!("unrecognized arguments: {other}")),
        }
        index += 1;
    }
    Ok(Command::Map { out })
}

fn parse_serve(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--port", "--help"])?;
    let args = expanded.as_slice();
    let mut port = 8799u16;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        match arg.as_str() {
            "-h" | "--help" => return Err("help:serve".to_owned()),
            "-p" | "--port" => {
                index += 1;
                let value = args
                    .get(index)
                    .ok_or_else(|| "argument -p/--port: expected one argument".to_owned())?;
                port = parse_port(value)?;
            }
            _ if arg.starts_with("-p") && arg.len() > 2 => port = parse_port(&arg[2..])?,
            _ if arg.starts_with("--port=") => port = parse_port(&arg["--port=".len()..])?,
            other => return Err(format!("unrecognized arguments: {other}")),
        }
        index += 1;
    }
    Ok(Command::Serve { port })
}

fn parse_port(value: &str) -> Result<u16, String> {
    value
        .parse::<u16>()
        .map_err(|_| format!("argument -p/--port: invalid int value: '{value}'"))
}

fn parse_lint(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--strict", "--json", "--baseline", "--help"])?;
    let args = expanded.as_slice();
    let mut paths = Vec::new();
    let mut strict = false;
    let mut json = false;
    let mut baseline = None;
    let mut index = 0usize;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            paths.extend(args[index + 1..].iter().cloned());
            break;
        }
        match arg.as_str() {
            "-h" | "--help" => return Err("help:lint".to_owned()),
            "--strict" => strict = true,
            "--json" => json = true,
            "--baseline" => {
                index += 1;
                baseline = Some(
                    args.get(index)
                        .cloned()
                        .ok_or_else(|| "argument --baseline: expected one argument".to_owned())?,
                );
            }
            _ if arg.starts_with("--baseline=") => {
                baseline = Some(arg["--baseline=".len()..].to_owned());
            }
            other if looks_like_option(other) => {
                return Err(format!("unrecognized arguments: {other}"));
            }
            other => paths.push(other.to_owned()),
        }
        index += 1;
    }
    Ok(Command::Lint {
        paths,
        strict,
        json,
        baseline,
    })
}

fn parse_health(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--json", "--help"])?;
    let mut json = false;
    let mut index = 0usize;
    while index < expanded.len() {
        match expanded[index].as_str() {
            "-h" | "--help" => return Err("help:health".to_owned()),
            "--json" => json = true,
            other => return Err(format!("unrecognized arguments: {other}")),
        }
        index += 1;
    }
    Ok(Command::Health { json })
}

fn parse_toc(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--write", "--help"])?;
    let mut write = false;
    let mut index = 0usize;
    while index < expanded.len() {
        match expanded[index].as_str() {
            "-h" | "--help" => return Err("help:toc".to_owned()),
            "--write" => write = true,
            other => return Err(format!("unrecognized arguments: {other}")),
        }
        index += 1;
    }
    Ok(Command::Toc { write })
}

fn parse_secrets(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--help"])?;
    let mut files = Vec::new();
    let mut literal = false;
    for arg in expanded {
        if literal {
            files.push(arg);
            continue;
        }
        if arg == "--" {
            literal = true;
            continue;
        }
        match arg.as_str() {
            "-h" | "--help" => return Err("help:secrets".to_owned()),
            other if looks_like_option(other) => {
                return Err(format!("unrecognized arguments: {other}"));
            }
            other => files.push(other.to_owned()),
        }
    }
    Ok(Command::Secrets { files })
}

fn parse_attrs(args: &[String]) -> Result<Command, String> {
    let expanded = expand_long_options(args, &["--write", "--help"])?;
    let mut write = false;
    let mut index = 0usize;
    while index < expanded.len() {
        match expanded[index].as_str() {
            "-h" | "--help" => return Err("help:attrs".to_owned()),
            "--write" => write = true,
            other => return Err(format!("unrecognized arguments: {other}")),
        }
        index += 1;
    }
    Ok(Command::Attrs { write })
}
