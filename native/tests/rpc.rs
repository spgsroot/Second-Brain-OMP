use std::fs;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Dir {
    path: PathBuf,
}

impl Dir {
    fn new(prefix: &str) -> Self {
        let base = brain_kb_worker::canonical_path(&std::env::temp_dir()).expect("temp dir");
        loop {
            let name = format!(
                "{prefix}{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = base.join(name);
            match fs::create_dir(&path) {
                Ok(()) => {
                    #[cfg(unix)]
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                        .expect("private dir");
                    return Self { path };
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("create dir: {error}"),
            }
        }
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent");
    }
    fs::write(path, text).expect("write fixture");
}

fn note(frontmatter: &str, body: &str) -> String {
    format!("---\n{frontmatter}\n---\n{body}\n")
}

struct Rpc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    exited: bool,
}

impl Rpc {
    fn start() -> Self {
        Self::with_args(&[])
    }

    fn with_args(args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_brain-kb-worker"))
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn worker");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = BufReader::new(child.stdout.take().expect("stdout"));
        Self {
            child,
            stdin,
            stdout,
            exited: false,
        }
    }

    fn raw(&mut self, bytes: &[u8]) -> Value {
        self.stdin.write_all(bytes).expect("write raw");
        self.stdin.flush().expect("flush raw");
        self.read()
    }

    fn request(&mut self, value: Value) -> Value {
        self.raw(format!("{}\n", serde_json::to_string(&value).expect("json")).as_bytes())
    }

    fn read(&mut self) -> Value {
        let mut line = String::new();
        self.stdout.read_line(&mut line).expect("read reply");
        assert!(!line.is_empty(), "worker closed stdout");
        serde_json::from_str(&line).expect("json reply")
    }

    fn close(mut self) {
        let reply = self.request(json!({ "id": 9_999, "cmd": "close" }));
        assert_eq!(reply["ok"], true);
        let status = self.child.wait().expect("worker exit");
        assert!(status.success(), "worker exit status");
        self.exited = true;
    }
}

impl Drop for Rpc {
    fn drop(&mut self) {
        if !self.exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn index_path(root: &Path) -> PathBuf {
    root.join(".gitmark/index.db")
}

#[test]
fn manual_turn_skips_recall_but_keeps_capture_and_consent() {
    let kb = Dir::new("manual-kb-");
    let state = Dir::new("manual-state-");
    let mut rpc = Rpc::with_args(&["--memory"]);
    let mut call = |mut request: Value| {
        request["id"] = json!(1);
        request["session"] = json!("manual-session");
        request["agent"] = json!("pi");
        request["agentKind"] = json!("pi-interactive");
        let reply = rpc.request(request);
        assert_eq!(reply["ok"], true, "{reply}");
        reply["result"].clone()
    };
    call(json!({"cmd":"runtime_open", "binding": {
        "project":"manual", "kbRoot":kb.path, "stateDir":state.path, "conversationMemory":true
    }}));
    let saved = call(
        json!({"cmd":"runtime_turn", "prompt":"Remember: Aurora requires backups", "autoRecall":false}),
    );
    assert_eq!(saved["automatic"]["saved"], true);
    let manual = call(json!({"cmd":"runtime_turn", "prompt":"Aurora", "autoRecall":false}));
    assert_eq!(manual["recent"], json!([]));
    let explicit = call(json!({"cmd":"pi_tool", "name":"brain_recall", "args":{"query":"Aurora"}}));
    assert_eq!(explicit[0]["quote"], "Aurora requires backups");
    let paused = call(json!({"cmd":"runtime_turn", "prompt":"не запоминай", "autoRecall":false}));
    assert_eq!(paused["paused"], true);
    let legacy = call(json!({"cmd":"runtime_turn", "prompt":"Aurora"}));
    assert_eq!(legacy["recent"], explicit);
    assert_eq!(legacy["capture"], false);
    rpc.close();
}

#[test]
fn new_index_search_packet_and_read_contract() {
    let root = Dir::new("kb-root-");
    let plain = "ordinary markdown with saffron\n";
    let active = note(
        "title: \"Certificate rotation\"\nstatus: active\nverified:\n  - by: human:alice\nstale_after: 2000-01-01",
        "# Certificate rotation\n\n## Step\nKeep the saffron certificate.",
    );
    let archived = note(
        "title: \"Archived\"\nstatus: archived",
        "# Archived\n\n## Step\nsaffron is old",
    );
    let vendor = note(
        "title: \"Vendor\"\nstatus: active",
        "# Vendor\n\nvendor-only saffron",
    );
    write(&root.path, "plain.md", plain);
    write(&root.path, "runbooks/active.md", &active);
    write(&root.path, "runbooks/archived.md", &archived);
    write(&root.path, "vendor/skipped.md", &vendor);
    let index = index_path(&root.path);

    let mut rpc = Rpc::start();
    let indexed = rpc.request(json!({
        "id": 1,
        "cmd": "index",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(indexed["ok"], true);
    assert_eq!(indexed["ready"], true);
    assert_eq!(indexed["files"], 3);
    assert_eq!(indexed["generation"].as_str().map(str::len), Some(64));
    assert!(indexed["trigram"].is_boolean());

    let found = rpc.request(json!({
        "id": 2,
        "cmd": "search",
        "query": "saffron certificate",
        "limit": 5,
    }));
    assert_eq!(found["ok"], true);
    let packet = &found["packet"];
    let rows = packet["results"].as_array().expect("results");
    assert!(!rows.is_empty());
    let row = &rows[0];
    for field in [
        "id",
        "revision",
        "heading",
        "line",
        "offset",
        "trust",
        "status",
        "stale",
        "excerpt",
        "requiresRead",
        "body",
    ] {
        assert!(row.get(field).is_some(), "missing {field}");
    }
    assert_eq!(row["id"], "runbooks/active.md");
    assert_eq!(row["status"], "active");
    assert_eq!(row["trust"], "human");
    assert_eq!(row["stale"], true);
    assert!(packet["bytes"].as_u64().unwrap() <= 2048);
    assert_eq!(packet["omitted"], 0);
    assert_eq!(packet["generation"], indexed["generation"]);

    let latest = rpc.request(json!({
        "id": 3,
        "cmd": "read",
        "path": "plain.md",
    }));
    assert_eq!(latest["ok"], true);
    assert_eq!(latest["source"]["id"], "plain.md");
    assert_eq!(latest["source"]["revision"], sha(plain.as_bytes()));
    assert_eq!(latest["source"]["text"], plain);
    let exact = rpc.request(json!({
        "id": 4,
        "cmd": "read",
        "path": "plain.md",
        "revision": latest["source"]["revision"],
    }));
    assert_eq!(exact["source"]["text"], plain);
    let stale_revision = rpc.request(json!({
        "id": 5,
        "cmd": "read",
        "path": "plain.md",
        "revision": "0".repeat(64),
    }));
    assert_eq!(stale_revision["ok"], false);
    assert_eq!(stale_revision["error"], "revision_unavailable");

    // Read access never depends on metadata or index membership.
    let archived_read = rpc.request(json!({
        "id": 6,
        "cmd": "read",
        "path": "runbooks/archived.md",
    }));
    assert_eq!(archived_read["ok"], true);
    let vendor_read = rpc.request(json!({
        "id": 7,
        "cmd": "read",
        "path": "vendor/skipped.md",
    }));
    assert_eq!(vendor_read["ok"], true);
    let vendor_search = rpc.request(json!({
        "id": 8,
        "cmd": "search",
        "query": "vendor-only",
        "limit": 5,
    }));
    assert_eq!(vendor_search["ok"], true);
    assert!(vendor_search["packet"]["results"]
        .as_array()
        .expect("results")
        .iter()
        .all(|row| row["id"] != "vendor/skipped.md"));

    rpc.close();
}

#[test]
fn open_without_index_is_explicit_and_existing_index_is_reused() {
    let root = Dir::new("kb-root-");
    let index = index_path(&root.path);
    write(&root.path, "a.md", "alpha saffron\n");
    let mut rpc = Rpc::start();
    let opened = rpc.request(json!({
        "id": 1,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(opened["ok"], true);
    assert_eq!(opened["ready"], false);
    assert_eq!(opened["generation"], Value::Null);
    let missing = rpc.request(json!({ "id": 2, "cmd": "search", "query": "saffron" }));
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"], "not_found");
    let indexed = rpc.request(json!({ "id": 3, "cmd": "index" }));
    assert_eq!(indexed["ok"], true);
    assert_eq!(indexed["files"], 1);
    assert_eq!(
        rpc.request(json!({ "id": 4, "cmd": "search", "query": "saffron" }))["ok"],
        true
    );
    rpc.close();

    // Another process opens the persisted index without rebuilding; refresh sees later files.
    write(&root.path, "b.md", "bravo saffron\n");
    let mut again = Rpc::start();
    let opened = again.request(json!({
        "id": 5,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(opened["ready"], true);
    let bravo = again.request(json!({ "id": 6, "cmd": "search", "query": "bravo" }));
    assert_eq!(bravo["ok"], true);
    assert!(bravo["packet"]["results"]
        .as_array()
        .expect("results")
        .is_empty());
    let refreshed = again.request(json!({ "id": 7, "cmd": "index" }));
    assert_eq!(refreshed["added"], 1);
    let bravo = again.request(json!({ "id": 8, "cmd": "search", "query": "bravo" }));
    assert!(!bravo["packet"]["results"]
        .as_array()
        .expect("results")
        .is_empty());
    again.close();
}

#[test]
fn malformed_input_uses_valid_error_codes_and_never_echoes_ids() {
    let mut rpc = Rpc::start();
    let broken = rpc.raw(b"not json\n");
    assert_eq!(broken["ok"], false);
    assert_eq!(broken["error"], "invalid_request");
    assert_eq!(broken["id"], Value::Null);

    let array = rpc.request(json!([1, 2]));
    assert_eq!(array["error"], "invalid_request");
    assert_eq!(array["id"], Value::Null);

    let bool_id = rpc.request(json!({ "id": true, "cmd": "close" }));
    assert_eq!(bool_id["error"], "invalid_request");
    assert_eq!(bool_id["id"], Value::Null);

    let string_id = rpc.request(json!({ "id": "private-text", "cmd": "close" }));
    assert_eq!(string_id["error"], "invalid_request");
    assert_eq!(string_id["id"], Value::Null);
    assert!(!string_id.to_string().contains("private-text"));

    let object_id = rpc.request(json!({ "id": { "secret": "do-not-leak" }, "cmd": "close" }));
    assert_eq!(object_id["id"], Value::Null);
    assert!(!object_id.to_string().contains("do-not-leak"));

    let unknown = rpc.request(json!({ "id": 1, "cmd": "unknown" }));
    assert_eq!(unknown["ok"], false);
    assert_eq!(unknown["error"], "invalid_input");
    assert_eq!(unknown["id"], 1);

    let no_id = rpc.request(json!({ "cmd": "close" }));
    assert_eq!(no_id["error"], "invalid_request");
    assert_eq!(no_id["id"], Value::Null);

    let before_open = rpc.request(json!({ "id": 2, "cmd": "search", "query": "x" }));
    assert_eq!(before_open["error"], "not_open");

    let invalid_utf8 = rpc.raw(b"\xff\n");
    assert_eq!(invalid_utf8["error"], "invalid_request");

    let closed = rpc.request(json!({ "id": 3, "cmd": "close" }));
    assert_eq!(closed["ok"], true);
}

#[test]
fn invalid_limits_queries_and_duplicate_open_are_rejected() {
    let root = Dir::new("kb-root-");
    let index = index_path(&root.path);
    write(&root.path, "note.md", "# Note\n\nsaffron\n");
    let mut rpc = Rpc::start();
    let indexed = rpc.request(json!({
        "id": 1,
        "cmd": "index",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(indexed["ok"], true);
    let twice = rpc.request(json!({
        "id": 2,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(twice["error"], "invalid_input");
    for limit in [json!(-1), json!(1.5), json!("5"), json!(true)] {
        let reply =
            rpc.request(json!({ "id": 3, "cmd": "search", "query": "saffron", "limit": limit }));
        assert_eq!(reply["error"], "invalid_input", "{limit}");
    }
    let too_long = rpc.request(json!({
        "id": 4,
        "cmd": "search",
        "query": "x".repeat(2049),
    }));
    assert_eq!(too_long["error"], "invalid_input");
    let empty = rpc.request(json!({ "id": 5, "cmd": "search", "query": "" }));
    assert_eq!(empty["ok"], true);
    assert!(empty["packet"]["results"]
        .as_array()
        .expect("results")
        .is_empty());
    rpc.close();
}

#[test]
#[cfg(unix)]
fn symlinked_root_is_rejected() {
    let root = Dir::new("kb-root-");
    let temp = Dir::new("brain-kb-");
    write(&root.path, "note.md", "# Note\n\nsaffron\n");
    let linked_root = Dir::new("kb-linked-");
    symlink(&root.path, linked_root.path.join("root")).expect("root symlink");
    let mut rpc = Rpc::start();
    let linked = rpc.request(json!({
        "id": 1,
        "cmd": "index",
        "root": linked_root.path.join("root").to_str().expect("root"),
        "index": temp.path.join("index.db").to_str().expect("index"),
    }));
    assert_eq!(linked["ok"], false);
    assert_eq!(linked["error"], "not_found");

    rpc.close();
}

#[test]
fn non_utf8_sources_are_skipped_by_index_and_read_returns_storage_error() {
    let root = Dir::new("kb-root-");
    let index = index_path(&root.path);
    write(&root.path, "note.md", "# Note\n\nsaffron\n");
    fs::write(root.path.join("broken.md"), b"# Broken\n\xff\n").expect("write bytes");
    let mut rpc = Rpc::start();
    let indexed = rpc.request(json!({
        "id": 1,
        "cmd": "index",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(indexed["ok"], true);
    assert_eq!(indexed["files"], 1);
    assert_eq!(indexed["skipped"][0]["id"], "broken.md");
    assert_eq!(indexed["skipped"][0]["reason"], "invalid_utf8");
    let read = rpc.request(json!({ "id": 2, "cmd": "read", "path": "broken.md" }));
    assert_eq!(read["ok"], false);
    assert_eq!(read["error"], "storage");
    rpc.close();
}

#[test]
fn renamed_root_is_refused_for_search_and_read() {
    let root = Dir::new("kb-root-");
    let index_dir = Dir::new("kb-root-index-");
    let index = index_dir.path.join("index.db");
    let text = note("status: active", "# Note\n\nsaffron");
    write(&root.path, "note.md", &text);
    let revision = sha(text.as_bytes());
    let mut rpc = Rpc::start();
    let opened = rpc.request(json!({
        "id": 1,
        "cmd": "index",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(opened["ok"], true);
    let read = rpc.request(json!({
        "id": 2,
        "cmd": "read",
        "path": "note.md",
        "revision": revision,
    }));
    assert_eq!(read["ok"], true);

    let name = root.path.file_name().expect("name").to_string_lossy();
    let moved = root.path.with_file_name(format!("{name}-moved"));
    fs::rename(&root.path, &moved).expect("rename root");
    fs::create_dir(&root.path).expect("recreate root");
    write(&root.path, "note.md", &text);

    let search = rpc.request(json!({ "id": 3, "cmd": "search", "query": "saffron" }));
    assert_eq!(search["ok"], false);
    assert_eq!(search["error"], "storage");
    let read = rpc.request(json!({
        "id": 4,
        "cmd": "read",
        "path": "note.md",
        "revision": revision,
    }));
    assert_eq!(read["ok"], false);
    assert_eq!(read["error"], "storage");

    rpc.close();
    fs::remove_dir_all(&moved).expect("remove moved root");
}

#[test]
fn parallel_processes_share_one_index_without_lost_updates() {
    let root = Dir::new("kb-root-");
    let index = index_path(&root.path);
    for number in 0..8 {
        write(
            &root.path,
            &format!("docs/{number}.md"),
            &format!("# Doc {number}\n\nshared query text {number}\n"),
        );
    }
    let root_arg = root.path.to_str().expect("root").to_string();
    let index_arg = index.to_str().expect("index").to_string();
    std::thread::scope(|scope| {
        for _ in 0..3 {
            let root_arg = root_arg.clone();
            let index_arg = index_arg.clone();
            scope.spawn(move || {
                let mut rpc = Rpc::start();
                let reply = rpc.request(json!({
                    "id": 1,
                    "cmd": "index",
                    "root": root_arg,
                    "index": index_arg,
                }));
                assert_eq!(reply["ok"], true, "{reply}");
                assert_eq!(reply["files"], 8, "{reply}");
                rpc.close();
            });
        }
    });

    let mut rpc = Rpc::start();
    let opened = rpc.request(json!({
        "id": 2,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "index": index.to_str().expect("index"),
    }));
    assert_eq!(opened["ready"], true);
    let packet = rpc.request(json!({
        "id": 3,
        "cmd": "search",
        "query": "shared query",
        "limit": 5,
    }));
    assert_eq!(packet["ok"], true);
    assert!(!packet["packet"]["results"]
        .as_array()
        .expect("results")
        .is_empty());
    let stats = rpc.request(json!({ "id": 4, "cmd": "index" }));
    assert_eq!(stats["files"], 8);
    rpc.close();
}
