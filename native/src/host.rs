//! Host configuration and capture hygiene. Neither is a read authorization layer.
use crate::Result;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Binding {
    pub project: String,
    #[serde(default)]
    pub worktrees: Vec<PathBuf>,
    pub state_dir: PathBuf,
    pub kb_root: PathBuf,
    #[serde(default)]
    pub conversation_memory: bool,
}

pub fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

fn home_dir() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .or({
            #[cfg(windows)]
            {
                std::env::var_os("USERPROFILE")
            }
            #[cfg(not(windows))]
            {
                None
            }
        })
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".into())
}

pub fn project_config(cwd: &Path) -> Result<PathBuf> {
    let home = home_dir()?;
    let path = crate::canonical_path(cwd)?;
    Ok(home.join(".config/omp/second-brain/projects").join(format!(
        "{}.json",
        digest(path.to_string_lossy().as_bytes())
    )))
}

pub fn load_binding(path: &Path) -> Result<Binding> {
    let binding: Binding = serde_json::from_slice(&fs::read(path)?)?;
    validate_binding(&binding)?;
    Ok(binding)
}

pub fn validate_binding(binding: &Binding) -> Result<()> {
    let project = binding.project.as_bytes();
    if project.is_empty()
        || project.len() > 80
        || !project[0].is_ascii_alphanumeric()
        || !project
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(c))
    {
        return Err("invalid project identifier".into());
    }
    if !binding.kb_root.is_absolute() || !binding.kb_root.is_dir() {
        return Err("kbRoot must be an existing absolute directory".into());
    }
    if !binding.state_dir.is_absolute() {
        return Err("stateDir must be an absolute directory path".into());
    }
    Ok(())
}

fn private_file(path: &Path, contents: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let created = file.metadata().ok();
    let written = (|| -> std::io::Result<()> {
        file.write_all(contents)?;
        file.sync_all()
    })();
    if let Err(error) = written {
        drop(file);
        remove_created(path, created.as_ref());
        return Err(error.into());
    }
    Ok(())
}

fn remove_created(path: &Path, created: Option<&std::fs::Metadata>) {
    let Some(_created) = created else { return };
    let Ok(current) = fs::symlink_metadata(path) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if _created.dev() != current.dev() || _created.ino() != current.ino() {
            return;
        }
    }
    #[cfg(not(unix))]
    {
        let _ = current;
    }
    let _ = fs::remove_file(path);
}

pub fn initialize(
    worktree: &Path,
    kb_root: &Path,
    capture: bool,
    extension: Option<&Path>,
) -> Result<PathBuf> {
    initialize_for_host(worktree, kb_root, capture, extension, false)
}

fn initialize_for_host(
    worktree: &Path,
    kb_root: &Path,
    capture: bool,
    extension: Option<&Path>,
    pi: bool,
) -> Result<PathBuf> {
    let worktree = crate::canonical_path(worktree)?;
    let kb_root = crate::canonical_path(kb_root)?;
    if !worktree.is_dir() || !kb_root.is_dir() {
        return Err("worktree and KB must be directories".into());
    }
    let config = project_config(&worktree)?;
    if config.exists() {
        return Err("project configuration already exists".into());
    }
    let key = config
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or("invalid configuration path")?;
    let home = home_dir()?;
    let state_dir = home.join(".local/share/omp-second-brain").join(key);
    let binding = Binding {
        project: format!("project-{}", &key[..16]),
        worktrees: vec![worktree.clone()],
        state_dir: state_dir.clone(),
        kb_root,
        conversation_memory: capture,
    };
    let loader = worktree
        .join(if pi { ".pi" } else { ".omp" })
        .join("extensions/second-brain.ts");
    let loader_content = extension
        .map(|p| -> Result<String> {
            let path = crate::canonical_path(p)?;
            if !path.is_file() {
                return Err("extension must be a file".into());
            }
            Ok(format!(
                "export {{ default }} from {};\n",
                serde_json::to_string(&path)?
            ))
        })
        .transpose()?;
    if let Some(content) = &loader_content {
        if loader.exists() && fs::read_to_string(&loader)? != *content {
            return Err("refusing to overwrite an unrelated project loader".into());
        }
    }
    fs::create_dir_all(config.parent().ok_or("configuration has no parent")?)?;
    fs::create_dir_all(&state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700))?;
    }
    let mut bytes = serde_json::to_vec_pretty(&binding)?;
    bytes.push(b'\n');
    private_file(&config, &bytes)?;
    if let Some(content) = loader_content {
        if !loader.exists() {
            let result = (|| -> Result<()> {
                fs::create_dir_all(loader.parent().ok_or("loader has no parent")?)?;
                private_file(&loader, content.as_bytes())
            })();
            if let Err(error) = result {
                // Only this call's newly created configuration is rolled back.
                let _ = fs::remove_file(&config);
                return Err(error);
            }
        }
    }
    Ok(config)
}

static COUNTING_TOKENS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:расход|бюджет|количество|число|лимит|подсч[её]т|экономия)\s+токенов|токены\s+в\s+промпте|\btokens?[ _-]?(?:budget|usage|count|bucket|limit)\b|\b(?:count|input|output)\s+tokens?\b").expect("token counting prose")
});
static TOKEN_STATUS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^\p{L}\p{N}_])(?:список\s+токенов\s+(?:ист[её]к|обновл[её]н)|токены\s+(?:истекли|отозваны|обновлены)|tokens\s+(?:(?:have|were)\s+)?(?:expired|revoked|rotated))\s*[.!?]?\s*$").expect("token status prose")
});
static CREDENTIAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:bearer|basic)\s+[\w.+/=-]{8,}|(?:sk-|gh[pousr]_|glpat-|xox[baprs]-|AKIA|AIza|eyJ)[\w.-]{8,}|-----BEGIN [A-Z ]*PRIVATE KEY|://[^\s/]+:[^\s/]+@|(?:^|[^\p{L}\p{N}_])(?:[\p{L}\p{N}]+[_-])*(?:пароль|секрет|password|passwd|passphrase|pwd|secret(?:[ _-]?(?:key|access[ _-]?key))?|client[ _-]?secret|private[ _-]?key|api[ _-]?key|access[ _-]?key)\s*[:=]\s*\S+|(?:^|[^\p{L}\p{N}_])(?:password|passwd|passphrase|pwd|secret|пароль|секрет)\s+(?:is|was)\s+\S+").expect("credential pattern")
});
static TOKEN_ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|[^\p{L}\p{N}_])(?:[\p{L}\p{N}]+[_-])*tokens?\s*[:=]\s*\S+|токен\p{L}*\s*[:=]\s*\S+").expect("token assignment")
});
static EMAIL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{L}\p{N}._%+-]+@[\p{L}\p{N}.-]+\.[\p{L}]{2,}").expect("email pattern")
});
static ISO_DATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)?\b",
    )
    .expect("iso date")
});
static GITHUB_RUN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\bGitHub Actions run \d{1,20}\b").expect("github run id"));
static OPT_OUT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)не\s+(?:запомина(?:й(?:те)?|ть)|(?:сохраня(?:й(?:те)?|ть)|записыва(?:й(?:те)?|ть))\s+(?:(?:это|его|эту информацию)\s+)?в\s+(?:проектную\s+)?память)|\b(?:do\s+not|don['’]t)\s+(?:remember|memorize|(?:save|store|write|keep)\s+(?:(?:this|that|it)\s+)?(?:to|in|into)\s+(?:(?:project|your|the)\s+)?memory)\b").expect("opt-out pattern")
});

fn phone_like(text: &str) -> bool {
    let dates = ISO_DATE.replace_all(text, " ");
    let prose = GITHUB_RUN.replace_all(&dates, " ");
    let chars: Vec<char> = prose.chars().collect();
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut index = 0;
    while index < chars.len() {
        let first = chars[index];
        if !first.is_ascii_digit() && first != '+' {
            index += 1;
            continue;
        }
        if first == '+' && !chars.get(index + 1).is_some_and(|ch| ch.is_ascii_digit()) {
            index += 1;
            continue;
        }
        let start = index;
        if first == '+' {
            index += 1;
        }
        let mut digits = 0;
        while let Some(&ch) = chars.get(index) {
            if !(ch.is_ascii_digit()
                || ch == ' '
                || ch == '('
                || ch == ')'
                || ch == '.'
                || ch == '-')
            {
                break;
            }
            if ch.is_ascii_digit() {
                digits += 1;
            }
            index += 1;
        }
        let before = start == 0 || !word(chars[start - 1]);
        let after = index == chars.len() || !word(chars[index]);
        if digits >= 10 && before && after {
            return true;
        }
        if index == start {
            index += 1;
        }
    }
    false
}

pub fn sensitive(text: &str) -> bool {
    let counted = COUNTING_TOKENS.replace_all(text, " ");
    let prose = TOKEN_STATUS.replace_all(&counted, " ");
    CREDENTIAL.is_match(&prose)
        || TOKEN_ASSIGNMENT.is_match(&prose)
        || (text.contains('@') && EMAIL.is_match(text))
        || phone_like(text)
}

pub fn opt_out(text: &str) -> bool {
    OPT_OUT.is_match(text)
}

pub fn safe_note(text: &str) -> bool {
    !text.trim().is_empty()
        && !text.chars().any(|c| c.is_control() || c == '<' || c == '>')
        && !sensitive(text)
        && !opt_out(text)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub source: String,
    pub receipt: String,
    pub call_id: String,
    pub terminal: bool,
    pub external_id: String,
}

static CALL_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.:-]{1,256}$").expect("call id"));
static SOURCE_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^([^:\n]+\.(?:[cm]?[jt]sx?|py|rs|go|java|cpp|hpp|c|h|sh|toml))(?::[\w,+:-]+)?$",
    )
    .expect("source path")
});
static TEST_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:bun test|cargo test|pytest)(?: [\w./-]+)*$").expect("test command")
});
static CARGO_CHECK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^cargo (?:build|check|clippy)(?: [\w./-]+)*$").expect("cargo verification command")
});
static RUST_DIAGNOSTIC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^error\[(E[0-9]{4})\]:").expect("rustc diagnostic code"));
static CARGO_FINISHED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*Finished (?:`(?:dev|release)`|dev|release) profile\b")
        .expect("cargo completion")
});
static TEST_FAILED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[1-9]\d* (?:fail|failed|errors?)\b").expect("test failures")
});
static TEST_PASSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b[1-9]\d* (?:pass|passed)\b").expect("test passes"));
static CI_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^gh run view (\d{1,20}) --json databaseId,status,conclusion$").expect("CI command")
});
static TOOL_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:\r?\n+\[(?:took \d+(?:\.\d+)?(?:ms|s)|next call: set -e off)\])+$")
        .expect("tool timing suffix")
});
static DATABASE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""databaseId"\s*:\s*\d+"#).expect("database id"));

fn observable_path(input: &Value, cwd: &Path) -> Option<String> {
    let captures = SOURCE_PATH.captures(input.get("path")?.as_str()?)?;
    let path = Path::new(captures.get(1)?.as_str());
    let root = fs::canonicalize(cwd).ok()?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    // Resolve the actual operand, never a lexical simplification across a link.
    if absolute.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let canonical = fs::canonicalize(&absolute).ok()?;
    if canonical != absolute || !canonical.is_file() {
        return None;
    }
    let relative = canonical.strip_prefix(&root).ok()?;
    if relative.components().any(|c| {
        let name = c.as_os_str().to_string_lossy();
        name.starts_with('.') || name == "node_modules" || name == "target"
    }) {
        return None;
    }
    let name = relative.to_str()?;
    (name.len() <= 160 && safe_note(name)).then(|| name.to_owned())
}

/// The adapter calls this only from host tool_result events, never model arguments.
pub fn observe(event: &Value, cwd: &Path, session: &str) -> Option<Observation> {
    let tool = event.get("toolName")?.as_str()?;
    let call_id = event.get("toolCallId")?.as_str()?;
    if !matches!(tool, "bash" | "read" | "edit" | "write") || !CALL_ID.is_match(call_id) {
        return None;
    }
    let body = event
        .get("content")?
        .as_array()?
        .iter()
        .filter_map(|p| {
            (p.get("type")?.as_str()? == "text")
                .then(|| p.get("text")?.as_str())
                .flatten()
        })
        .collect::<Vec<_>>()
        .join("\n");
    if body.is_empty() || body.len() > 256_000 {
        return None;
    }
    let input = event.get("input")?;
    let is_error = event
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut terminal = false;
    let mut external_id = String::new();
    let source = if tool == "read" {
        if is_error || sensitive(&body) {
            return None;
        }
        let name = observable_path(input, cwd)?;
        format!("Read {name}; result sha256 {}", digest(body.as_bytes()))
    } else if matches!(tool, "edit" | "write") {
        // A successful tool event proves an operation, not that a defect is fixed.
        if is_error || sensitive(&body) {
            return None;
        }
        let name = observable_path(input, cwd)?;
        terminal = true;
        let action = if tool == "edit" { "Edited" } else { "Wrote" };
        format!("{action} source file: {name}")
    } else {
        let command = input.get("command")?.as_str()?.trim();
        if command.len() > 160 {
            return None;
        }
        let tests = TEST_COMMAND.is_match(command);
        let verification = CARGO_CHECK.is_match(command);
        if tests || verification {
            // The grammar excludes shell syntax. Reject absolute or escaping
            // operands so an external manifest is not attributed to this project.
            let root = fs::canonicalize(cwd).ok()?;
            let skip = if command.starts_with("pytest") { 1 } else { 2 };
            let out_of_scope = command.split_whitespace().skip(skip).any(|word| {
                let mut path = root.clone();
                Path::new(word)
                    .components()
                    .any(|component| match component {
                        Component::CurDir => false,
                        Component::Normal(part) => {
                            path.push(part);
                            // An operand can also be a flag or a test name, not a file.
                            match fs::symlink_metadata(&path) {
                                Ok(meta) => meta.is_symlink(),
                                Err(e) => e.kind() != std::io::ErrorKind::NotFound,
                            }
                        }
                        _ => true,
                    })
            });
            if out_of_scope || !safe_note(command) || sensitive(&body) {
                return None;
            }
            let code = (is_error && command.starts_with("cargo "))
                .then(|| RUST_DIAGNOSTIC.captures(&body).and_then(|m| m.get(1)))
                .flatten();
            let failed = is_error && (code.is_some() || (tests && TEST_FAILED.is_match(&body)));
            let passed = !is_error
                && if tests {
                    !TEST_FAILED.is_match(&body) && TEST_PASSED.is_match(&body)
                } else {
                    CARGO_FINISHED.is_match(&body)
                };
            if !failed && !passed {
                return None;
            }
            terminal = true;
            // Only the host may attach the revision of an immutable checkout.
            // Never infer it from a command, its output or a later HEAD.
            let revision = event
                .get("revision")
                .and_then(Value::as_str)
                .filter(|s| matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit()))
                .map(|s| format!(" [revision:{}]", s.to_ascii_lowercase()))
                .unwrap_or_default();
            let kind = if tests { "Tests" } else { "Verification" };
            let diagnostic = code
                .map(|code| format!(" [diagnostic:{}]", code.as_str()))
                .unwrap_or_default();
            format!(
                "{kind} {}: {command}{diagnostic}{revision}",
                if failed { "failed" } else { "passed" }
            )
        } else {
            if is_error {
                return None;
            }
            let captures = CI_COMMAND.captures(command)?;
            let expected_id = captures.get(1)?.as_str();
            let scrubbed = DATABASE_ID.replace_all(&body, "\"databaseId\":0");
            if sensitive(&scrubbed) {
                return None;
            }
            let json_body = TOOL_SUFFIX.replace(body.trim_end(), "");
            let row: Value = serde_json::from_str(&json_body).ok()?;
            let object = row.as_object()?;
            if object
                .keys()
                .any(|k| !matches!(k.as_str(), "databaseId" | "status" | "conclusion"))
            {
                return None;
            }
            if row.get("databaseId")?.as_u64()?.to_string() != expected_id {
                return None;
            }
            let status = row.get("status")?.as_str()?;
            if !matches!(
                status,
                "queued" | "in_progress" | "pending" | "requested" | "waiting" | "completed"
            ) {
                return None;
            }
            terminal = status == "completed";
            let conclusion = row.get("conclusion")?;
            if terminal {
                if !matches!(
                    conclusion.as_str()?,
                    "success"
                        | "failure"
                        | "cancelled"
                        | "timed_out"
                        | "skipped"
                        | "neutral"
                        | "action_required"
                        | "stale"
                        | "startup_failure"
                ) {
                    return None;
                }
            } else if !conclusion.is_null() && conclusion.as_str() != Some("") {
                return None;
            }
            external_id = expected_id.to_owned();
            format!(
                "GitHub Actions run {expected_id}: {status}{}",
                if terminal {
                    format!(" ({})", conclusion.as_str()?)
                } else {
                    String::new()
                }
            )
        }
    };
    let receipt = digest(serde_json::to_vec(&json!([session, call_id, tool, source])).ok()?);
    Some(Observation {
        source,
        receipt,
        call_id: call_id.to_owned(),
        terminal,
        external_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_hygiene_does_not_confuse_token_discussion_with_credentials() {
        for text in [
            "Сократи расход токенов",
            "Tokens were revoked.",
            "The token budget is lower",
            "token_count: 42",
            "The password policy requires 12 characters",
            "The secret rotation plan is ready",
            "Релиз откатили 2026-12-01",
        ] {
            assert!(safe_note(text), "{text}");
        }
        for text in [
            "token: fixture-123456",
            "NPM_TOKEN=fixture-123456",
            "GITHUB_TOKEN=fixture-123456",
            "PRIVATE_KEY=fixture-123456",
            "SECRET_KEY=fixture-123456",
            "CLIENT_SECRET=fixture-123456",
            "ACCESS_KEY=fixture-123456",
            "pwd=fixture-123456",
            "password: fixture-123456",
            "пароль: пример-для-теста",
            "секрет=пример-для-теста",
            "The password is hunter2",
            "phone +1 (555) 123-4567",
            "Authorization: Bearer abcdefghijkl",
            "https://user:fixture@example.invalid/path",
        ] {
            assert!(sensitive(text), "{text}");
        }
        assert!(!opt_out("don't save the draft yet"));
        assert!(opt_out("don't save this to memory"));
        assert!(opt_out("не сохраняй это в память"));
    }

    fn bash(command: &str, body: &str, error: bool) -> Option<Observation> {
        observe(
            &json!({"toolName":"bash","toolCallId":"call-1","input":{"command":command},"content":[{"type":"text","text":body}],"isError":error}),
            Path::new("."),
            "session",
        )
    }

    #[test]
    fn observations_distinguish_terminal_failures_and_untrusted_output() {
        let failed = bash("bun test parser.test.ts", "1 pass, 1 fail", true).unwrap();
        assert_eq!(failed.source, "Tests failed: bun test parser.test.ts");
        assert!(failed.terminal);
        assert!(bash("bun test parser.test.ts", "1 pass, 0 fail", true).is_none());
        assert!(bash("bun test | cat", "1 pass", false).is_none());
        assert!(bash("bun test ../other/fixture.test.ts", "1 pass", false).is_none());
        assert!(bash("bun test /other/fixture.test.ts", "1 pass", false).is_none());
        assert!(bash("bun test", "1 pass, 1 fail", false).is_none());
        let diagnostic = "error[E0308]: types disagree\nraw compiler detail";
        assert_eq!(
            bash("cargo check", diagnostic, true).unwrap().source,
            "Verification failed: cargo check [diagnostic:E0308]"
        );
        assert!(bash("cargo check", diagnostic, false).is_none());
        let command = "gh run view 12345678901 --json databaseId,status,conclusion";
        let body = r#"{"databaseId":12345678901,"status":"completed","conclusion":"failure"}"#;
        assert!(bash(command, body, false).unwrap().terminal);
        assert!(bash(
            command,
            &format!("{body}\n\n[took 1.2s]\n[next call: set -e off]"),
            false
        )
        .is_some());
        assert!(bash(command, &format!("{body}\nadditional diagnostic"), false).is_none());
        assert!(bash(
            command,
            r#"{"databaseId":42,"status":"completed","conclusion":"success"}"#,
            false
        )
        .is_none());
        assert!(
            !bash(
                command,
                r#"{"databaseId":12345678901,"status":"in_progress","conclusion":""}"#,
                false
            )
            .unwrap()
            .terminal
        );
    }
}

pub fn run_cli(args: &[String]) -> Result<()> {
    let command = args.first().map(String::as_str).unwrap_or("");
    match command {
        "init" => {
            if args.len() < 3 {
                return Err(
                    "init WORKTREE KB_ROOT [--memory] [--pi-extension FILE | --extension FILE]"
                        .into(),
                );
            }
            let mut capture = false;
            let mut extension = None;
            let mut pi = false;
            let mut index = 3;
            while index < args.len() {
                match args[index].as_str() {
                    "--memory" => capture = true,
                    "--extension" | "--pi-extension" => {
                        if extension.is_some() {
                            return Err("choose one extension loader".into());
                        }
                        pi = args[index] == "--pi-extension";
                        index += 1;
                        extension =
                            Some(Path::new(args.get(index).ok_or("missing extension path")?));
                    }
                    _ => return Err(format!("unexpected setup argument: {}", args[index]).into()),
                }
                index += 1;
            }
            println!(
                "{}",
                initialize_for_host(
                    Path::new(&args[1]),
                    Path::new(&args[2]),
                    capture,
                    extension,
                    pi
                )?
                .display()
            );
        }
        "config-path" if args.len() == 2 => {
            println!("{}", project_config(Path::new(&args[1]))?.display())
        }
        "config" if args.len() == 2 => println!(
            "{}",
            serde_json::to_string(&load_binding(Path::new(&args[1]))?)?
        ),
        _ => return Err("use init, config-path or config".into()),
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod cleanup_tests {
    use super::remove_created;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn incomplete_file_cleanup_checks_inode() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("brain-host-{stamp}"));
        fs::create_dir(&dir).unwrap();
        let first = dir.join("first");
        let second = dir.join("second");
        fs::write(&first, "first").unwrap();
        fs::write(&second, "second").unwrap();
        let first_meta = fs::metadata(&first).unwrap();
        remove_created(&second, Some(&first_meta));
        assert!(second.exists());
        remove_created(&first, Some(&first_meta));
        assert!(!first.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
