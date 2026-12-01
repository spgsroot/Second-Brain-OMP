mod model;
mod policy;
mod rank;

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::ExitCode;

use serde::Serialize;
use serde_json::{json, Map, Value};

const MAX_QUERY: usize = 2048;
const LIMIT: usize = 5;
const MAX_LINE: usize = 16 * 1024 * 1024;

struct Session {
    corpus: policy::Corpus,
    index: Option<rank::Index>,
    index_failed: bool,
}

impl Session {
    fn new(corpus: policy::Corpus) -> Self {
        Self {
            corpus,
            index: None,
            index_failed: false,
        }
    }
}

#[derive(Debug)]
enum Fail {
    Denied,
    Unavailable,
}

impl Fail {
    fn code(&self) -> &'static str {
        match self {
            Fail::Denied => "denied",
            Fail::Unavailable => "unavailable",
        }
    }
}

struct Reply {
    value: Value,
    stop: bool,
}

#[derive(Serialize)]
struct SearchRow {
    id: String,
    revision: String,
    heading: String,
    line: usize,
    snippet: String,
    trust: String,
    status: &'static str,
    stale: bool,
    text: String,
}

fn main() -> ExitCode {
    std::panic::set_hook(Box::new(|_| {}));
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(()) => ExitCode::FAILURE,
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
                write_reply(&mut writer, &error_reply(&Value::Null, Fail::Unavailable))?;
                continue;
            }
            LineRead::Line => {}
        }
        let line = match std::str::from_utf8(&buffer) {
            Ok(line) => line,
            Err(_) => {
                write_reply(&mut writer, &error_reply(&Value::Null, Fail::Unavailable))?;
                continue;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_) => {
                write_reply(&mut writer, &error_reply(&Value::Null, Fail::Unavailable))?;
                continue;
            }
        };
        let Some(object) = parsed.as_object() else {
            write_reply(&mut writer, &error_reply(&Value::Null, Fail::Denied))?;
            continue;
        };
        let request_id = object.get("id").cloned().unwrap_or(Value::Null);
        if !is_request_id(&request_id) {
            // Never reflect a malformed id: it may carry caller text.
            write_reply(&mut writer, &error_reply(&Value::Null, Fail::Denied))?;
            continue;
        }

        let outcome = catch_unwind(AssertUnwindSafe(|| {
            handle(object, &request_id, &mut session)
        }))
        .unwrap_or(Err(Fail::Unavailable));
        match outcome {
            Ok(reply) => {
                write_reply(&mut writer, &reply.value)?;
                if reply.stop {
                    if let Some(session) = session.take() {
                        session.corpus.cleanup();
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
        .ok_or(Fail::Denied)?;
    match command {
        "open" => {
            if session.is_some() {
                return Err(Fail::Denied);
            }
            let root = object.get("root").ok_or(Fail::Denied)?;
            let files = object.get("files").ok_or(Fail::Denied)?;
            let temp = object.get("temp").ok_or(Fail::Denied)?;
            let corpus = policy::open(root, files, temp).map_err(|_| Fail::Denied)?;
            let generation = corpus.generation().to_string();
            let temp_arg = corpus.temp_arg().to_string();
            *session = Some(Session::new(corpus));
            Ok(Reply {
                value: json!({
                    "id": request_id,
                    "ok": true,
                    "ready": true,
                    "temp": temp_arg,
                    "generation": generation,
                }),
                stop: false,
            })
        }
        "search" => {
            let query = object
                .get("query")
                .and_then(Value::as_str)
                .ok_or(Fail::Denied)?;
            if query.trim().is_empty() || query.chars().count() > MAX_QUERY {
                return Err(Fail::Denied);
            }
            let limit = limit(object.get("limit"))?;
            let session = session.as_mut().ok_or(Fail::Denied)?;
            let rows = search(session, query, limit)?;
            Ok(Reply {
                value: json!({ "id": request_id, "ok": true, "rows": rows }),
                stop: false,
            })
        }
        "read" => {
            let path = object
                .get("path")
                .and_then(Value::as_str)
                .ok_or(Fail::Denied)?;
            let revision = object
                .get("revision")
                .and_then(Value::as_str)
                .ok_or(Fail::Denied)?;
            let session = session.as_ref().ok_or(Fail::Denied)?;
            let entry = session.corpus.entry(path).ok_or(Fail::Denied)?;
            if entry.revision != revision {
                return Err(Fail::Denied);
            }
            let text = session
                .corpus
                .read_verified(path)
                .map_err(|_| Fail::Denied)?;
            Ok(Reply {
                value: json!({
                    "id": request_id,
                    "ok": true,
                    "source": { "id": path, "revision": revision, "text": text },
                }),
                stop: false,
            })
        }
        "close" => Ok(Reply {
            value: json!({ "id": request_id, "ok": true }),
            stop: true,
        }),
        _ => Err(Fail::Denied),
    }
}

fn search(session: &mut Session, query: &str, limit: usize) -> Result<Vec<SearchRow>, Fail> {
    session.corpus.verify_root().map_err(|_| Fail::Denied)?;
    ensure_index(session)?;
    session.corpus.verify_all().map_err(|_| Fail::Denied)?;
    let rows = {
        let index = session.index.as_ref().ok_or(Fail::Denied)?;
        match catch_unwind(AssertUnwindSafe(|| index.search(query, limit))) {
            Ok(Ok(rows)) => rows,
            _ => return Err(Fail::Denied),
        }
    };
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if !seen.insert(row.id.clone()) || !session.corpus.contains(&row.id) {
            return Err(Fail::Denied);
        }
        // Every hit is re-read, so ranking can never vouch for changed bytes.
        let text = session
            .corpus
            .read_verified(&row.id)
            .map_err(|_| Fail::Denied)?;
        let entry = session.corpus.entry(&row.id).ok_or(Fail::Denied)?;
        out.push(SearchRow {
            id: row.id,
            revision: entry.revision.clone(),
            heading: row.heading,
            line: row.line.max(1),
            snippet: row.snippet,
            trust: entry.trust.clone(),
            status: "active",
            stale: entry.stale_now(),
            text,
        });
    }
    session.corpus.verify_root().map_err(|_| Fail::Denied)?;
    Ok(out)
}

fn ensure_index(session: &mut Session) -> Result<(), Fail> {
    if session.index.is_some() {
        return Ok(());
    }
    if session.index_failed {
        return Err(Fail::Denied);
    }
    session.corpus.refresh_stale();
    let built = catch_unwind(AssertUnwindSafe(|| {
        rank::Index::build(session.corpus.documents())
    }));
    match built {
        Ok(Ok(index)) => {
            session.index = Some(index);
            Ok(())
        }
        _ => {
            session.index_failed = true;
            Err(Fail::Denied)
        }
    }
}

fn limit(value: Option<&Value>) -> Result<usize, Fail> {
    match value {
        None => Ok(LIMIT),
        Some(Value::Number(number)) => {
            if let Some(value) = number.as_i64() {
                Ok(value.clamp(1, LIMIT as i64) as usize)
            } else if let Some(value) = number.as_u64() {
                Ok(value.clamp(1, LIMIT as u64) as usize)
            } else {
                Err(Fail::Denied)
            }
        }
        Some(_) => Err(Fail::Denied),
    }
}

fn is_request_id(value: &Value) -> bool {
    matches!(value, Value::Number(number) if number.is_i64() || number.is_u64())
}

fn error_reply(id: &Value, fail: Fail) -> Value {
    json!({ "id": id, "ok": false, "error": fail.code() })
}

fn write_reply(writer: &mut impl Write, value: &Value) -> Result<(), ()> {
    let line = serde_json::to_string(value).map_err(|_| ())?;
    writer.write_all(line.as_bytes()).map_err(|_| ())?;
    writer.write_all(b"\n").map_err(|_| ())?;
    writer.flush().map_err(|_| ())?;
    Ok(())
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
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::io::Cursor;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let base = fs::canonicalize(std::env::temp_dir()).expect("temp dir");
            loop {
                let path = base.join(format!(
                    "{prefix}{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match fs::create_dir(&path) {
                    Ok(()) => {
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                            .expect("private dir");
                        return Self(path);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create dir: {error}"),
                }
            }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha(data: &[u8]) -> String {
        format!("{:x}", Sha256::digest(data))
    }

    #[test]
    fn read_survives_latched_index_failure() {
        let root = TempDir::new("kb-root-");
        let temp = TempDir::new("brain-kb-");
        let text = "---\nstatus: active\n---\n# Note\n\nsaffron step\n";
        fs::write(root.0.join("note.md"), text).expect("write note");
        let revision = sha(text.as_bytes());
        let mut files = Map::new();
        files.insert("note.md".to_string(), Value::String(revision.clone()));
        let root_arg = Value::String(root.0.to_str().expect("root").to_string());
        let temp_arg = Value::String(temp.0.to_str().expect("temp").to_string());
        let corpus = policy::open(&root_arg, &Value::Object(files), &temp_arg).expect("open");
        let mut session = Some(Session {
            corpus,
            index: None,
            index_failed: true,
        });

        let read_request = json!({
            "id": 1,
            "cmd": "read",
            "path": "note.md",
            "revision": revision,
        });
        let read = handle(
            read_request.as_object().expect("object"),
            &json!(1),
            &mut session,
        )
        .expect("read does not need the index");
        assert_eq!(read.value["ok"], true);
        assert_eq!(read.value["source"]["text"], text);

        let search_request = json!({
            "id": 2,
            "cmd": "search",
            "query": "saffron",
            "limit": 5,
        });
        assert!(matches!(
            handle(
                search_request.as_object().expect("object"),
                &json!(2),
                &mut session
            ),
            Err(Fail::Denied)
        ));
        assert!(session.as_ref().expect("session").index_failed);

        let again = handle(
            read_request.as_object().expect("object"),
            &json!(3),
            &mut session,
        )
        .expect("read still works after the latched index failure");
        assert_eq!(again.value["source"]["text"], text);
    }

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
    fn limits_are_clamped_but_not_retyped() {
        assert_eq!(limit(None).ok(), Some(5));
        assert_eq!(limit(Some(&json!(0))).ok(), Some(1));
        assert_eq!(limit(Some(&json!(-3))).ok(), Some(1));
        assert_eq!(limit(Some(&json!(99))).ok(), Some(5));
        assert!(limit(Some(&json!(1.0))).is_err());
        assert!(limit(Some(&json!(true))).is_err());
        assert!(limit(Some(&json!("5"))).is_err());
    }
}
