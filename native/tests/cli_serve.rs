//! `serve` SIGINT completion behaviour (Unix), spawned as the real gitmark bin.

mod cli_support;

#[cfg(unix)]
#[test]
fn sigint_prints_stop_line_and_exits_zero() {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let repo = cli_support::TempRepo::new();
    repo.write("README.md", "# Root\n");
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("free port");
        listener.local_addr().expect("addr").port()
    };
    let exe = env!("CARGO_BIN_EXE_gitmark");
    let mut child = Command::new(exe)
        .arg("--root")
        .arg(repo.root())
        .args(["serve", "-p", &port.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn gitmark serve");

    let stdout = child.stdout.take().expect("stdout");
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read = reader.read_line(&mut line);
        let _ = sender.send((read, line, reader));
    });
    let (read, line, reader) = match receiver.recv_timeout(Duration::from_secs(5)) {
        Ok(value) => value,
        Err(_) => {
            let _ = child.kill();
            panic!("serve did not print its startup line");
        }
    };
    assert!(read.is_ok(), "startup read failed: {read:?}");
    assert!(
        line.contains("GitMark serve"),
        "unexpected startup line: {line:?}"
    );

    let request = |method: &str, path: &str| -> String {
        use std::io::Write;
        let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect serve");
        write!(stream, "{method} {path} HTTP/1.0\r\nHost: test\r\n\r\n").expect("write request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("read response");
        response
    };
    let ok = request("GET", "/README.md");
    assert!(ok.starts_with("HTTP/1.0 200 OK"), "GET response: {ok:?}");
    assert!(ok.contains("# Root"));
    let traversal = request("GET", "/%2e%2e/%2e%2e/etc/passwd");
    assert!(
        traversal.starts_with("HTTP/1.0 404 Not Found"),
        "traversal response: {traversal:?}"
    );
    let head = request("HEAD", "/README.md");
    assert!(
        head.starts_with("HTTP/1.0 200 OK"),
        "HEAD response: {head:?}"
    );
    assert!(!head.contains("# Root"), "HEAD must not send a body");

    let killed = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    assert_eq!(killed, 0, "kill(SIGINT) failed");
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("serve did not exit after SIGINT");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(status.success(), "serve exit after SIGINT: {status:?}");

    let mut rest = String::new();
    reader
        .take(4096)
        .read_to_string(&mut rest)
        .expect("read tail");
    assert!(
        rest.contains("\nстоп"),
        "missing completion line, tail: {rest:?}"
    );
}
