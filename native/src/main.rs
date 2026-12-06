use std::io::{self, BufRead, BufReader, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use brain_kb_worker::engine::{Engine, EngineError, DEFAULT_DB_REL, MAX_QUERY};
use brain_kb_worker::Error as CrateError;
use serde_json::{json, Map, Value};

const DEFAULT_LIMIT: usize = 5;
const MAX_LINE: usize = brain_kb_worker::runtime::FRAME_LIMIT;

struct Session {
    engine: Option<Engine>,
    index: PathBuf,
}

impl Session {
    fn cleanup(&mut self) {
        self.engine.take();
    }

    fn shutdown(mut self) {
        self.cleanup();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[derive(Debug)]
struct Fail(&'static str);

impl Fail {
    fn new(code: &'static str) -> Self {
        Self(code)
    }

    fn invalid() -> Self {
        Self("invalid_input")
    }

    fn request() -> Self {
        Self("invalid_request")
    }

    fn storage() -> Self {
        Self("storage")
    }

    fn unavailable() -> Self {
        Self("unavailable")
    }
}

struct Reply {
    value: Value,
    stop: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("--memory") => brain_kb_worker::runtime::run(),
        Some("--host") => brain_kb_worker::host::run_cli(&args[1..]),
        Some(_) => Err("unknown worker argument".into()),
        None => run().map_err(|()| -> CrateError { "search worker failed".into() }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), ()> {
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut writer = stdout.lock();
    let mut session: Option<Session> = None;
    let mut buffer = Vec::new();

    loop {
        match read_limited(&mut reader, &mut buffer, MAX_LINE).map_err(|_| ())? {
            LineRead::Eof => break,
            LineRead::TooLong => {
                write_reply(&mut writer, &error_reply(&Value::Null, Fail::request()))?;
                continue;
            }
            LineRead::Line => {}
        }
        let line = match std::str::from_utf8(&buffer) {
            Ok(line) => line,
            Err(_) => {
                write_reply(&mut writer, &error_reply(&Value::Null, Fail::request()))?;
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_) => {
                write_reply(&mut writer, &error_reply(&Value::Null, Fail::request()))?;
                continue;
            }
        };
        let Some(object) = parsed.as_object() else {
            write_reply(&mut writer, &error_reply(&Value::Null, Fail::request()))?;
            continue;
        };
        let request_id = object.get("id").cloned().unwrap_or(Value::Null);
        if !is_request_id(&request_id) {
            // Never reflect a malformed id: it may carry caller text.
            write_reply(&mut writer, &error_reply(&Value::Null, Fail::request()))?;
            continue;
        }

        let outcome = catch_unwind(AssertUnwindSafe(|| {
            handle(object, &request_id, &mut session)
        }))
        .unwrap_or(Err(Fail::unavailable()));
        match outcome {
            Ok(reply) => {
                write_reply(&mut writer, &reply.value)?;
                if reply.stop {
                    if let Some(session) = session.take() {
                        session.shutdown();
                    }
                    break;
                }
            }
            Err(fail) => write_reply(&mut writer, &error_reply(&request_id, fail))?,
        }
    }
    Ok(())
}

fn handle(
    object: &Map<String, Value>,
    request_id: &Value,
    session: &mut Option<Session>,
) -> Result<Reply, Fail> {
    let command = object
        .get("cmd")
        .and_then(Value::as_str)
        .ok_or_else(Fail::invalid)?;
    match command {
        "open" => open(object, request_id, session),
        "index" => index(object, request_id, session),
        "search" => search(object, request_id, session),
        "read" => read(object, request_id, session),
        "close" => Ok(Reply {
            value: json!({ "id": request_id, "ok": true }),
            stop: true,
        }),
        _ => Err(Fail::invalid()),
    }
}

fn open(
    object: &Map<String, Value>,
    request_id: &Value,
    session: &mut Option<Session>,
) -> Result<Reply, Fail> {
    if session.is_some() {
        return Err(Fail::invalid());
    }
    let root = root_arg(object)?;
    if object.contains_key("files") || object.contains_key("temp") {
        return Err(Fail::invalid());
    }
    let index = index_arg(root, object)?;
    let engine = Engine::open(root, &index).map_err(fail_from)?;
    let ready = engine.ready();
    let generation = engine.generation().map_err(fail_from)?;
    let stale_schema = engine.stale_schema();
    *session = Some(Session {
        engine: Some(engine),
        index,
    });
    Ok(Reply {
        value: json!({
            "id": request_id,
            "ok": true,
            "ready": ready,
            "stale_schema": stale_schema,
            "generation": generation,
        }),
        stop: false,
    })
}

fn index(
    object: &Map<String, Value>,
    request_id: &Value,
    session: &mut Option<Session>,
) -> Result<Reply, Fail> {
    if let Some(session) = session.as_mut() {
        if let Some(root) = object.get("root") {
            let root = root.as_str().ok_or_else(Fail::invalid)?;
            let provided =
                brain_kb_worker::canonical_path(Path::new(root)).map_err(|_| Fail::storage())?;
            let current = session
                .engine
                .as_ref()
                .ok_or_else(|| Fail::new("not_open"))?
                .root();
            if provided != current {
                return Err(Fail::invalid());
            }
        }
        if object.contains_key("index") {
            let index = object
                .get("index")
                .and_then(Value::as_str)
                .ok_or_else(Fail::invalid)?;
            if Path::new(index) != session.index {
                return Err(Fail::invalid());
            }
        }
        let engine = session
            .engine
            .as_mut()
            .ok_or_else(|| Fail::new("not_open"))?;
        let stats = engine.refresh().map_err(fail_from)?;
        return Ok(Reply {
            value: stats_reply(request_id, stats),
            stop: false,
        });
    }
    let root = root_arg(object)?;
    let index = index_arg(root, object)?;
    let mut engine = Engine::open(root, &index).map_err(fail_from)?;
    let stats = engine.refresh().map_err(fail_from)?;
    *session = Some(Session {
        engine: Some(engine),
        index,
    });
    Ok(Reply {
        value: stats_reply(request_id, stats),
        stop: false,
    })
}

fn stats_reply(request_id: &Value, stats: Value) -> Value {
    let mut map = match stats {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    map.insert("id".to_string(), request_id.clone());
    map.insert("ok".to_string(), Value::Bool(true));
    map.insert("ready".to_string(), Value::Bool(true));
    Value::Object(map)
}

fn search(
    object: &Map<String, Value>,
    request_id: &Value,
    session: &mut Option<Session>,
) -> Result<Reply, Fail> {
    let query = object
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(Fail::invalid)?;
    if query.chars().count() > MAX_QUERY {
        return Err(Fail::invalid());
    }
    let limit = limit(object.get("limit"))?;
    let session = session.as_mut().ok_or_else(|| Fail::new("not_open"))?;
    let engine = session
        .engine
        .as_mut()
        .ok_or_else(|| Fail::new("not_open"))?;
    let packet = engine.search(query, limit).map_err(fail_from)?;
    Ok(Reply {
        value: json!({ "id": request_id, "ok": true, "packet": packet }),
        stop: false,
    })
}

fn read(
    object: &Map<String, Value>,
    request_id: &Value,
    session: &mut Option<Session>,
) -> Result<Reply, Fail> {
    let path = object
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(Fail::invalid)?;
    let revision = match object.get("revision") {
        None | Some(Value::Null) => None,
        Some(Value::String(revision)) => Some(revision.as_str()),
        Some(_) => return Err(Fail::invalid()),
    };
    let session = session.as_ref().ok_or_else(|| Fail::new("not_open"))?;
    let engine = session
        .engine
        .as_ref()
        .ok_or_else(|| Fail::new("not_open"))?;
    let source = engine.read(path, revision).map_err(fail_from)?;
    Ok(Reply {
        value: json!({ "id": request_id, "ok": true, "source": source }),
        stop: false,
    })
}

fn root_arg(object: &Map<String, Value>) -> Result<&Path, Fail> {
    let root = object
        .get("root")
        .and_then(Value::as_str)
        .ok_or_else(Fail::invalid)?;
    let path = Path::new(root);
    if !path.is_absolute() {
        return Err(Fail::invalid());
    }
    Ok(path)
}

fn index_arg(root: &Path, object: &Map<String, Value>) -> Result<PathBuf, Fail> {
    match object.get("index") {
        None => Ok(root.join(DEFAULT_DB_REL)),
        Some(Value::String(index)) => {
            let path = PathBuf::from(index);
            if !path.is_absolute() {
                return Err(Fail::invalid());
            }
            Ok(path)
        }
        Some(_) => Err(Fail::invalid()),
    }
}

fn limit(value: Option<&Value>) -> Result<usize, Fail> {
    match value {
        None => Ok(DEFAULT_LIMIT),
        Some(Value::Number(number)) => {
            if let Some(value) = number.as_i64() {
                usize::try_from(value).map_err(|_| Fail::invalid())
            } else if let Some(value) = number.as_u64() {
                usize::try_from(value).map_err(|_| Fail::invalid())
            } else {
                Err(Fail::invalid())
            }
        }
        Some(_) => Err(Fail::invalid()),
    }
}

fn fail_from(error: CrateError) -> Fail {
    match error.downcast::<EngineError>() {
        Ok(error) => Fail::new(error.code()),
        Err(_) => Fail::storage(),
    }
}

fn is_request_id(value: &Value) -> bool {
    matches!(value, Value::Number(number) if number.is_i64() || number.is_u64())
}

fn error_reply(id: &Value, fail: Fail) -> Value {
    json!({ "id": id, "ok": false, "error": fail.0 })
}

fn write_reply(writer: &mut impl Write, value: &Value) -> Result<(), ()> {
    brain_kb_worker::runtime::write_frame(writer, value).map_err(|_| ())
}

enum LineRead {
    Eof,
    Line,
    TooLong,
}

fn read_limited<R: BufRead>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    limit: usize,
) -> io::Result<LineRead> {
    buffer.clear();
    let mut overlong = false;
    let mut any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if !any {
                LineRead::Eof
            } else if overlong {
                LineRead::TooLong
            } else {
                LineRead::Line
            });
        }
        any = true;
        let newline = available.iter().position(|byte| *byte == b'\n');
        let chunk = newline.unwrap_or(available.len());
        if !overlong {
            if buffer.len() + chunk > limit {
                overlong = true;
            } else {
                buffer.extend_from_slice(&available[..chunk]);
            }
        }
        let done = newline.is_some();
        reader.consume(if done { chunk + 1 } else { chunk });
        if done {
            return Ok(if overlong {
                LineRead::TooLong
            } else {
                LineRead::Line
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn lines(input: &[u8], limit: usize) -> Vec<Result<String, bool>> {
        let mut reader = Cursor::new(input);
        let mut buffer = Vec::new();
        let mut out = Vec::new();
        loop {
            match read_limited(&mut reader, &mut buffer, limit).expect("read") {
                LineRead::Eof => break,
                LineRead::TooLong => out.push(Err(true)),
                LineRead::Line => {
                    out.push(Ok(String::from_utf8(buffer.clone()).expect("utf8")));
                }
            }
        }
        out
    }

    #[test]
    fn lines_are_bounded_and_trailing_data_is_kept() {
        assert_eq!(
            lines(b"a\nb\n", 5),
            vec![Ok("a".to_string()), Ok("b".to_string())]
        );
        assert_eq!(lines(b"abc", 5), vec![Ok("abc".to_string())]);
        assert_eq!(
            lines(b"123456\nx\n", 5),
            vec![Err(true), Ok("x".to_string())]
        );
        assert_eq!(lines(b"12345\n", 5), vec![Ok("12345".to_string())]);
        assert_eq!(lines(b"123456\n", 5), vec![Err(true)]);
    }

    #[test]
    fn request_ids_are_json_integers_only() {
        assert!(is_request_id(&json!(1)));
        assert!(is_request_id(&json!(-1)));
        assert!(!is_request_id(&json!(1.0)));
        assert!(!is_request_id(&json!(true)));
        assert!(!is_request_id(&json!("1")));
        assert!(!is_request_id(&Value::Null));
    }

    #[test]
    fn limits_are_not_clamped_to_five() {
        assert_eq!(limit(None).ok(), Some(5));
        assert_eq!(limit(Some(&json!(0))).ok(), Some(0));
        assert_eq!(limit(Some(&json!(99))).ok(), Some(99));
        assert!(limit(Some(&json!(-3))).is_err());
        assert!(limit(Some(&json!(1.0))).is_err());
        assert!(limit(Some(&json!(true))).is_err());
        assert!(limit(Some(&json!("5"))).is_err());
    }
}
