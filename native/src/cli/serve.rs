//! `serve`: local static HTTP server for the generated map and docs.
//! Path resolution refuses traversal and symlink escapes outside the root.

use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

pub fn run(root: &Path, port: u16) -> crate::Result<()> {
    let docs = root.join("docs");
    let docroot = if docs.join("docs-map.html").exists() {
        docs
    } else {
        root.to_path_buf()
    };
    let docroot = fs::canonicalize(&docroot)?;
    let listener = std::net::TcpListener::bind(("127.0.0.1", port))?;
    println!("GitMark serve → http://127.0.0.1:{port}/docs-map.html  (Ctrl-C стоп)");
    #[cfg(unix)]
    {
        let interrupt = interrupt::Interrupt::install()?;
        loop {
            if interrupt.wait(&listener)? {
                println!("\nстоп");
                return Ok(());
            }
            if let Ok((stream, _)) = listener.accept() {
                let _ = handle_connection(stream, &docroot);
            }
        }
    }
    #[cfg(not(unix))]
    {
        for stream in listener.incoming() {
            if let Ok(stream) = stream {
                let _ = handle_connection(stream, &docroot);
            }
        }
        Ok(())
    }
}

/// Ctrl-C wakes `poll(2)` through a self-pipe, so serve prints the upstream
/// completion line and exits 0 instead of dying from SIGINT.
#[cfg(unix)]
mod interrupt {
    use std::os::unix::io::AsRawFd;
    use std::sync::atomic::{AtomicI32, Ordering};

    static WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    extern "C" fn handler(_signal: libc::c_int) {
        let fd = WRITE_FD.load(Ordering::Relaxed);
        if fd >= 0 {
            let byte = 1u8;
            // write(2) is async-signal-safe; the pipe is empty in practice.
            unsafe {
                libc::write(fd, &byte as *const u8 as *const libc::c_void, 1);
            }
        }
    }

    pub struct Interrupt {
        read_fd: i32,
        write_fd: i32,
    }

    impl Interrupt {
        pub fn install() -> std::io::Result<Self> {
            let mut fds = [0i32; 2];
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            WRITE_FD.store(fds[1], Ordering::Relaxed);
            let previous =
                unsafe { libc::signal(libc::SIGINT, handler as *const () as libc::sighandler_t) };
            if previous == libc::SIG_ERR {
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                WRITE_FD.store(-1, Ordering::Relaxed);
                return Err(std::io::Error::last_os_error());
            }
            Ok(Self {
                read_fd: fds[0],
                write_fd: fds[1],
            })
        }

        /// Block until a connection is pending (false) or SIGINT arrived (true).
        pub fn wait(&self, listener: &std::net::TcpListener) -> std::io::Result<bool> {
            let mut pollfds = [
                libc::pollfd {
                    fd: listener.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            loop {
                let ready = unsafe { libc::poll(pollfds.as_mut_ptr(), 2, -1) };
                if ready < 0 {
                    let error = std::io::Error::last_os_error();
                    if error.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if pollfds[1].revents & libc::POLLIN != 0 {
                    let mut drain = [0u8; 64];
                    unsafe {
                        libc::read(
                            self.read_fd,
                            drain.as_mut_ptr() as *mut libc::c_void,
                            drain.len(),
                        );
                    }
                    return Ok(true);
                }
                if pollfds[0].revents != 0 {
                    return Ok(false);
                }
            }
        }
    }

    impl Drop for Interrupt {
        fn drop(&mut self) {
            WRITE_FD.store(-1, Ordering::Relaxed);
            unsafe {
                libc::close(self.read_fd);
                libc::close(self.write_fd);
            }
        }
    }
}

fn handle_connection(mut stream: TcpStream, docroot: &Path) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut request = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        request.extend_from_slice(&chunk[..read]);
        if request.windows(4).any(|window| window == b"\r\n\r\n") || request.len() > 64 * 1024 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&request);
    let first_line = text.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let head = method == "HEAD";
    if method != "GET" && method != "HEAD" {
        return respond(
            &mut stream,
            "501 Unsupported method",
            "text/plain; charset=utf-8",
            b"unsupported method",
            false,
        );
    }
    if !target.starts_with('/') {
        return respond(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"bad request",
            head,
        );
    }
    let target = target.split('?').next().unwrap_or("/");
    let Some(decoded) = percent_decode(target) else {
        return respond(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"bad request",
            head,
        );
    };
    if decoded.contains('\0') {
        return respond(
            &mut stream,
            "400 Bad Request",
            "text/plain; charset=utf-8",
            b"bad request",
            head,
        );
    }
    let Some(relative) = safe_relative(&decoded) else {
        return respond(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
            head,
        );
    };
    let requested = docroot.join(&relative);
    let Ok(canonical) = fs::canonicalize(&requested) else {
        return respond(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
            head,
        );
    };
    if !canonical.starts_with(docroot) {
        return respond(
            &mut stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
            head,
        );
    }
    if canonical.is_dir() {
        let index = canonical.join("index.html");
        if index.is_file() {
            return serve_file(&mut stream, &index, docroot, head);
        }
        let listing = directory_listing(docroot, &canonical);
        return respond(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            listing.as_bytes(),
            head,
        );
    }
    serve_file(&mut stream, &canonical, docroot, head)
}

fn serve_file(stream: &mut TcpStream, path: &Path, docroot: &Path, head: bool) -> io::Result<()> {
    let Ok(canonical) = fs::canonicalize(path) else {
        return respond(
            stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
            head,
        );
    };
    if !canonical.starts_with(docroot) || !canonical.is_file() {
        return respond(
            stream,
            "404 Not Found",
            "text/plain; charset=utf-8",
            b"not found",
            head,
        );
    }
    let body = fs::read(&canonical)?;
    respond(stream, "200 OK", content_type(&canonical), &body, head)
}

fn respond(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head: bool,
) -> io::Result<()> {
    let header = format!(
        "HTTP/1.0 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head {
        stream.write_all(body)?;
    }
    stream.flush()
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
        .as_deref()
    {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("json") => "application/json",
        Some("md") => "text/markdown; charset=utf-8",
        Some("txt") => "text/plain; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("mp4") => "video/mp4",
        _ => "application/octet-stream",
    }
}

fn safe_relative(request_path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in Path::new(request_path.trim_start_matches('/')).components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_value(bytes[index + 1])?;
            let low = hex_value(bytes[index + 2])?;
            out.push(high * 16 + low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn directory_listing(docroot: &Path, dir: &Path) -> String {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                        format!("{name}/")
                    } else {
                        name
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    let relative = dir
        .strip_prefix(docroot)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut html =
        String::from("<!doctype html><meta charset=\"utf-8\"><h1>Directory listing</h1><ul>");
    if !relative.is_empty() {
        html.push_str("<li><a href=\"../\">../</a></li>");
    }
    for name in names {
        let href = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        html.push_str(&format!(
            "<li><a href=\"/{}\">{}</a></li>",
            percent_encode_path(&href),
            html_escape(&name)
        ));
    }
    html.push_str("</ul>");
    html
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}
