//! The host's web UI on a local port: `http://127.0.0.1:<port>/x` is the
//! host's `/admin/x`, reached over the paired HTTPS connection.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use gamestream::Identity;

use super::HostManager;

const MAX_HEAD: usize = 64 * 1024;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(130);

/// Starts relaying to `uuid`'s web UI; returns the local port
pub fn start(manager: Arc<HostManager>, identity: Arc<Identity>, uuid: String) -> std::io::Result<u16> {
    // ponytail: any local process can use the port while it's open; add a secret cookie if that matters
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let (manager, identity, uuid) = (manager.clone(), identity.clone(), uuid.clone());
            std::thread::spawn(move || {
                if let Err(e) = relay(conn, &manager, identity, &uuid) {
                    log::debug!("web UI relay: {e}");
                }
            });
        }
    });
    Ok(port)
}

fn relay(mut browser: TcpStream, manager: &HostManager, identity: Arc<Identity>, uuid: &str) -> Result<(), String> {
    browser.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut buf = Vec::new();
    let head_len = loop {
        let mut chunk = [0u8; 8192];
        let n = browser.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        let mut headers = [httparse::EMPTY_HEADER; 64];
        match httparse::Request::new(&mut headers).parse(&buf) {
            Ok(httparse::Status::Complete(len)) => break len,
            Ok(httparse::Status::Partial) if buf.len() < MAX_HEAD => continue,
            _ => return respond_error(&mut browser, "400 Bad Request"),
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    req.parse(&buf[..head_len]).map_err(|e| e.to_string())?;
    let (method, path) = (req.method.unwrap_or("GET").to_string(), req.path.unwrap_or("/").to_string());
    let headers: Vec<(String, String)> = req.headers.iter().map(|h| (h.name.to_string(), String::from_utf8_lossy(h.value).into_owned())).collect();
    let content_length = headers.iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buf.len() < head_len + content_length {
        let mut chunk = [0u8; 65536];
        let n = browser.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    let Some(http) = manager.host(uuid).and_then(|h| h.http(identity)) else {
        return respond_error(&mut browser, "502 Bad Gateway");
    };
    // One request per connection: the browser's keep-alive ends here
    let mut out = format!("{method} /admin{path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", http.host_header(http.https_port()));
    for (name, value) in &headers {
        // The host's CSRF check only applies to requests that carry an origin; this relay is the only client
        const DROPPED: [&str; 6] = ["host", "connection", "keep-alive", "origin", "referer", "cookie"];
        if !DROPPED.iter().any(|d| name.eq_ignore_ascii_case(d)) {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    out.push_str("\r\n");
    let mut host = match http.connect_https() {
        Ok(tls) => tls,
        Err(e) => {
            log::warn!("web UI relay: {e}");
            return respond_error(&mut browser, "502 Bad Gateway");
        }
    };
    host.sock.set_read_timeout(Some(RESPONSE_TIMEOUT)).ok();
    host.write_all(out.as_bytes()).and_then(|_| host.write_all(&buf[head_len..head_len + content_length])).and_then(|_| host.flush()).map_err(|e| e.to_string())?;

    // The status line goes through as is, then "Connection: close" so the browser doesn't reuse this socket
    let mut status_line = Vec::new();
    let mut byte = [0u8; 1];
    while !status_line.ends_with(b"\r\n") {
        match host.read(&mut byte) {
            Ok(1) => status_line.push(byte[0]),
            _ => return respond_error(&mut browser, "502 Bad Gateway"),
        }
    }
    browser.write_all(&status_line).and_then(|_| browser.write_all(b"Connection: close\r\n")).map_err(|e| e.to_string())?;
    // rustls reports a missing close_notify as an error once everything has arrived
    let _ = std::io::copy(&mut host, &mut browser);
    let _ = browser.shutdown(std::net::Shutdown::Both);
    Ok(())
}

fn respond_error(browser: &mut TcpStream, status: &str) -> Result<(), String> {
    browser.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).map_err(|e| e.to_string())
}
