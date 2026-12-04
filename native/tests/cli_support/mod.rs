//! Shared fixture helpers for the CLI integration tests.

// gate-allow: each integration-test crate uses a different subset of these shared fixtures.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// Run the real `gitmark` binary with a wall-clock timeout.
pub fn run_gitmark(args: &[&str], seconds: u64) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_gitmark"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn gitmark");
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if child.try_wait().expect("try_wait").is_some() {
            return child.wait_with_output().expect("collect output");
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("gitmark did not finish within {seconds}s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub struct TempRepo {
    pub root: PathBuf,
}

impl TempRepo {
    pub fn new() -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "gitmark-cli-test-{}-{nanos}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create fixture root");
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture dir");
        }
        fs::write(&path, text).expect("write fixture file");
        path
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    pub fn git_init(&self) {
        let status = Command::new("git")
            .arg("init")
            .arg("-q")
            .arg(&self.root)
            .status()
            .expect("git init");
        assert!(status.success(), "git init failed");
    }

    pub fn commit_all(&self, message: &str) -> bool {
        let add = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .args(["add", "-A"])
            .status()
            .expect("git add");
        if !add.success() {
            return false;
        }
        let commit = Command::new("git")
            .arg("-C")
            .arg(&self.root)
            .arg("-c")
            .arg("user.name=gitmark-test")
            .arg("-c")
            .arg("user.email=gitmark@example.invalid")
            .args(["commit", "-q", "-m", message])
            .status()
            .expect("git commit");
        commit.success()
    }
}

impl Drop for TempRepo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn find_issue<'a>(
    result: &'a brain_kb_worker::cli::lint::LintResult,
    code: &str,
    path: &str,
) -> Option<&'a brain_kb_worker::cli::lint::Issue> {
    result
        .issues
        .iter()
        .find(|issue| issue.code == code && issue.path == path)
}

pub fn issue_codes(result: &brain_kb_worker::cli::lint::LintResult) -> Vec<&'static str> {
    result.issues.iter().map(|issue| issue.code).collect()
}
