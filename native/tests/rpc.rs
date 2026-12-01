use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Dir {
    path: PathBuf,
}

impl Dir {
    fn new(prefix: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("temp dir");
        loop {
            let name = format!(
                "{prefix}{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = base.join(name);
            match fs::create_dir(&path) {
                Ok(()) => {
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

fn note(frontmatter: &str, body: &str) -> String {
    format!("---\n{frontmatter}\n---\n{body}\n")
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("parent");
    }
    fs::write(path, text).expect("write fixture");
}

fn files(entries: &[(&str, &str)]) -> Map<String, Value> {
    entries
        .iter()
        .map(|(rel, text)| ((*rel).to_string(), json!(sha(text.as_bytes()))))
        .collect()
}

struct Rpc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    exited: bool,
}

impl Rpc {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_brain-kb-worker"))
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

#[test]
fn protocol_search_read_generation_and_close() {
    let root = Dir::new("kb-root-");
    let temp = Dir::new("brain-kb-");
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
    write(&root.path, "runbooks/active.md", &active);
    write(&root.path, "runbooks/archived.md", &archived);
    write(&root.path, "vendor/skipped.md", &vendor);
    let approved = files(&[
        ("runbooks/active.md", &active),
        ("runbooks/archived.md", &archived),
        ("vendor/skipped.md", &vendor),
    ]);
    let revision = sha(active.as_bytes());
    let genesis = {
        let mut hasher = Sha256::new();
        for (rel, text) in [
            ("runbooks/active.md", &active),
            ("vendor/skipped.md", &vendor),
        ] {
            hasher.update(rel.as_bytes());
            hasher.update(b"\0");
            hasher.update(sha(text.as_bytes()).as_bytes());
            hasher.update(b"\n");
        }
        format!("{:x}", hasher.finalize())
    };

    let mut rpc = Rpc::start();
    let opened = rpc.request(json!({
        "id": 1,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": approved,
        "temp": temp.path.to_str().expect("temp"),
    }));
    assert_eq!(opened["ok"], true);
    assert_eq!(opened["ready"], true);
    assert_eq!(opened["temp"], temp.path.to_str().expect("temp"));
    assert_eq!(opened["generation"], genesis);
    assert_eq!(fs::read_dir(&temp.path).expect("temp dir").count(), 0);

    // Reading does not depend on the lazy index or its state.
    let read = rpc.request(json!({
        "id": 2,
        "cmd": "read",
        "path": "runbooks/active.md",
        "revision": revision,
    }));
    assert_eq!(read["ok"], true);
    assert_eq!(read["source"]["id"], "runbooks/active.md");
    assert_eq!(read["source"]["revision"], revision);
    assert_eq!(read["source"]["text"], active);
    let missing = rpc.request(json!({
        "id": 3,
        "cmd": "read",
        "path": "runbooks/archived.md",
        "revision": sha(archived.as_bytes()),
    }));
    assert_eq!(missing["ok"], false);
    assert_eq!(missing["error"], "denied");
    // Eligible but excluded from GitMark discovery: readable, never searchable.
    let vendor_read = rpc.request(json!({
        "id": 21,
        "cmd": "read",
        "path": "vendor/skipped.md",
        "revision": sha(vendor.as_bytes()),
    }));
    assert_eq!(vendor_read["ok"], true);
    let vendor_search = rpc.request(json!({
        "id": 22,
        "cmd": "search",
        "query": "vendor-only",
        "limit": 5,
    }));
    assert_eq!(vendor_search["ok"], true);
    assert_eq!(vendor_search["rows"].as_array().expect("rows").len(), 0);

    let found = rpc.request(json!({
        "id": 4,
        "cmd": "search",
        "query": "saffron certificate",
        "limit": 5,
    }));
    assert_eq!(found["ok"], true);
    let rows = found["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["id"], "runbooks/active.md");
    assert_eq!(row["revision"], revision);
    assert_eq!(row["status"], "active");
    assert_eq!(row["trust"], "human");
    assert_eq!(row["stale"], true);
    assert!(row["snippet"].is_string());
    assert!(row["heading"].is_string());
    assert!(row["line"].as_u64().expect("line") >= 1);
    assert!(row["text"].as_str().expect("text").contains("saffron"));
    let read_after_index = rpc.request(json!({
        "id": 41,
        "cmd": "read",
        "path": "runbooks/active.md",
        "revision": revision,
    }));
    assert_eq!(read_after_index["ok"], true);
    assert_eq!(read_after_index["source"]["text"], active);

    // A changed eligible revision invalidates ranking and reads until restored.
    write(
        &root.path,
        "runbooks/active.md",
        &note("status: active", "# Changed\n\nsaffron changed"),
    );
    let changed = rpc.request(json!({
        "id": 5,
        "cmd": "search",
        "query": "saffron certificate",
    }));
    assert_eq!(changed["ok"], false);
    assert_eq!(changed["error"], "denied");
    let stale_read = rpc.request(json!({
        "id": 6,
        "cmd": "read",
        "path": "runbooks/active.md",
        "revision": revision,
    }));
    assert_eq!(stale_read["ok"], false);
    write(&root.path, "runbooks/active.md", &active);
    let restored = rpc.request(json!({
        "id": 7,
        "cmd": "search",
        "query": "saffron certificate",
    }));
    assert_eq!(restored["ok"], true);
    assert_eq!(restored["rows"].as_array().expect("rows").len(), 1);

    let temp_path = temp.path.clone();
    rpc.close();
    assert!(!temp_path.exists(), "close removes the projection");
}

#[test]
fn malformed_input_and_invalid_requests_fail_closed() {
    let mut rpc = Rpc::start();
    let broken = rpc.raw(b"not json\n");
    assert_eq!(broken["ok"], false);
    assert_eq!(broken["error"], "unavailable");
    assert_eq!(broken["id"], Value::Null);

    let array = rpc.request(json!([1, 2]));
    assert_eq!(array["ok"], false);
    assert_eq!(array["error"], "denied");
    assert_eq!(array["id"], Value::Null);

    let bool_id = rpc.request(json!({ "id": true, "cmd": "close" }));
    assert_eq!(bool_id["ok"], false);
    assert_eq!(bool_id["error"], "denied");
    assert_eq!(bool_id["id"], Value::Null);

    let string_id = rpc.request(json!({ "id": "private-text", "cmd": "close" }));
    assert_eq!(string_id["ok"], false);
    assert_eq!(string_id["id"], Value::Null);
    assert!(!string_id.to_string().contains("private-text"));

    let object_id = rpc.request(json!({ "id": { "secret": "do-not-leak" }, "cmd": "close" }));
    assert_eq!(object_id["ok"], false);
    assert_eq!(object_id["id"], Value::Null);
    assert!(!object_id.to_string().contains("do-not-leak"));

    let unknown = rpc.request(json!({ "id": 1, "cmd": "unknown" }));
    assert_eq!(unknown["ok"], false);
    assert_eq!(unknown["error"], "denied");
    assert_eq!(unknown["id"], 1);

    let no_id = rpc.request(json!({ "cmd": "close" }));
    assert_eq!(no_id["ok"], false);
    assert_eq!(no_id["error"], "denied");
    assert_eq!(no_id["id"], Value::Null);

    let before_open = rpc.request(json!({ "id": 2, "cmd": "search", "query": "x" }));
    assert_eq!(before_open["ok"], false);
    assert_eq!(before_open["error"], "denied");

    let invalid_utf8 = rpc.raw(b"\xff\n");
    assert_eq!(invalid_utf8["ok"], false);
    assert_eq!(invalid_utf8["error"], "unavailable");

    let closed = rpc.request(json!({ "id": 3, "cmd": "close" }));
    assert_eq!(closed["ok"], true);
}

#[test]
fn open_rejects_symlinks_and_bad_hashes() {
    let root = Dir::new("kb-root-");
    let temp = Dir::new("brain-kb-");
    let text = note("status: active", "# Note\n\nsaffron");
    write(&root.path, "note.md", &text);
    symlink(root.path.join("note.md"), root.path.join("linked.md")).expect("symlink");

    let mut rpc = Rpc::start();
    let bad_hash = rpc.request(json!({
        "id": 1,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": { "note.md": sha(b"other") },
        "temp": temp.path.to_str().expect("temp"),
    }));
    assert_eq!(bad_hash["ok"], false);
    assert_eq!(bad_hash["error"], "denied");

    let linked = rpc.request(json!({
        "id": 2,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": { "linked.md": sha(text.as_bytes()) },
        "temp": temp.path.to_str().expect("temp"),
    }));
    assert_eq!(linked["ok"], false);
    assert_eq!(linked["error"], "denied");

    let opened = rpc.request(json!({
        "id": 3,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": { "note.md": sha(text.as_bytes()) },
        "temp": temp.path.to_str().expect("temp"),
    }));
    assert_eq!(opened["ok"], true);
    let twice = rpc.request(json!({
        "id": 4,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": { "note.md": sha(text.as_bytes()) },
        "temp": temp.path.to_str().expect("temp"),
    }));
    assert_eq!(twice["ok"], false);
    assert_eq!(twice["error"], "denied");
}

#[test]
fn open_rejects_non_utf8_approved_bytes() {
    let root = Dir::new("kb-root-");
    let temp = Dir::new("brain-kb-");
    let data = b"---\nstatus: active\n---\n# Note\n\xff\n";
    fs::write(root.path.join("note.md"), data).expect("write bytes");
    let mut rpc = Rpc::start();
    let reply = rpc.request(json!({
        "id": 1,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": { "note.md": sha(data) },
        "temp": temp.path.to_str().expect("temp"),
    }));
    assert_eq!(reply["ok"], false);
    assert_eq!(reply["error"], "denied");
}

#[test]
fn close_never_deletes_foreign_temp_contents() {
    let root = Dir::new("kb-root-");
    let temp = Dir::new("brain-kb-");
    let text = note("status: active", "# Note\n\nsaffron");
    write(&root.path, "note.md", &text);
    let mut rpc = Rpc::start();
    let opened = rpc.request(json!({
        "id": 1,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": { "note.md": sha(text.as_bytes()) },
        "temp": temp.path.to_str().expect("temp"),
    }));
    assert_eq!(opened["ok"], true);

    fs::write(temp.path.join("foreign.txt"), "keep me").expect("foreign file");
    let temp_path = temp.path.clone();
    rpc.close();
    assert!(
        temp_path.join("foreign.txt").exists(),
        "worker must not delete foreign files"
    );
}

#[test]
fn renamed_root_is_refused_for_search_and_read() {
    let root = Dir::new("kb-root-");
    let temp = Dir::new("brain-kb-");
    let text = note("status: active", "# Note\n\nsaffron");
    write(&root.path, "note.md", &text);
    let revision = sha(text.as_bytes());
    let mut rpc = Rpc::start();
    let opened = rpc.request(json!({
        "id": 1,
        "cmd": "open",
        "root": root.path.to_str().expect("root"),
        "files": { "note.md": revision },
        "temp": temp.path.to_str().expect("temp"),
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
    assert_eq!(search["error"], "denied");
    let read = rpc.request(json!({
        "id": 4,
        "cmd": "read",
        "path": "note.md",
        "revision": revision,
    }));
    assert_eq!(read["ok"], false);
    assert_eq!(read["error"], "denied");

    rpc.close();
    fs::remove_dir_all(&moved).expect("remove moved root");
}
