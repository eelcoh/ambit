//! A minimal client for Firecracker's API socket: one HTTP/1.1 request per connection.
//!
//! Request bodies can hold the guest's settings (`PUT /mmds`), so they are never logged or
//! written anywhere: an error names only the method, the path and Firecracker's answer.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

const MAX_RESPONSE: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);

pub struct Api<'a> {
    socket: &'a Path,
}

impl<'a> Api<'a> {
    pub fn new(socket: &'a Path) -> Self {
        Self { socket }
    }

    /// `PUT path` with a JSON body; Ok when Firecracker answers 2xx.
    pub fn put(&self, path: &str, body: &Value) -> Result<(), String> {
        self.call("PUT", path, &body.to_string())
    }

    fn call(&self, method: &str, path: &str, body: &str) -> Result<(), String> {
        let fail = |what: String| format!("Firecracker API {method} {path}: {what}");
        let mut stream = UnixStream::connect(self.socket).map_err(|e| fail(e.to_string()))?;
        stream
            .set_read_timeout(Some(TIMEOUT))
            .and_then(|()| stream.set_write_timeout(Some(TIMEOUT)))
            .map_err(|e| fail(e.to_string()))?;
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(request.as_bytes())
            .map_err(|e| fail(e.to_string()))?;
        let response = read_response(&mut stream).map_err(fail)?;
        let (status, message) = parse_response(&response).map_err(fail)?;
        if (200..300).contains(&status) {
            Ok(())
        } else {
            Err(fail(format!("{status} {message}")))
        }
    }
}

/// Reads one response: the head, then `Content-Length` bytes of body. Firecracker keeps the
/// connection open after answering, so reading to the end would wait for the timeout.
fn read_response(stream: &mut impl Read) -> Result<Vec<u8>, String> {
    let mut response = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = find(&response, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&response[..end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|n| n.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if length > MAX_RESPONSE {
                return Err("response too large".into());
            }
            if response.len() >= end + 4 + length {
                response.truncate(end + 4 + length);
                return Ok(response);
            }
        }
        if response.len() > MAX_RESPONSE {
            return Err("response too large".into());
        }
        let n = stream.read(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(response);
        }
        response.extend_from_slice(&chunk[..n]);
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The status code, and Firecracker's `fault_message` (or the body) for an error.
fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text
        .split_once("\r\n\r\n")
        .ok_or("no complete HTTP response")?;
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or("no HTTP status")?;
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["fault_message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.trim().chars().take(200).collect());
    Ok((status, message))
}

/// Waits until Firecracker has created its API socket.
pub fn wait_for_socket(socket: &Path, timeout: Duration) -> Result<(), String> {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if UnixStream::connect(socket).is_ok() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(format!(
        "Firecracker API socket {}: not ready",
        socket.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::thread;

    #[test]
    fn responses_parse() {
        assert_eq!(
            parse_response(b"HTTP/1.1 204 No Content\r\nServer: Firecracker API\r\n\r\n"),
            Ok((204, String::new()))
        );
        assert_eq!(
            parse_response(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 27\r\n\r\n{\"fault_message\":\"nope\"}"
            ),
            Ok((400, "nope".into()))
        );
        assert!(parse_response(b"HTTP/1.1 204").is_err());
    }

    #[test]
    fn a_put_sends_json_and_an_error_never_echoes_the_body() {
        let dir = std::env::temp_dir().join(format!("punk-runtime-fc-api-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let socket = dir.join("api.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).unwrap();
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            let mut held = Vec::new();
            for answer in [
                "HTTP/1.1 204 No Content\r\n\r\n",
                "HTTP/1.1 400 Bad Request\r\nContent-Length: 28\r\n\r\n{\"fault_message\":\"bad mmds\"}",
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                requests.push(String::from_utf8_lossy(&buf[..n]).into_owned());
                stream.write_all(answer.as_bytes()).unwrap();
                // Firecracker keeps the connection open after answering.
                held.push(stream);
            }
            (requests, held)
        });
        let api = Api::new(&socket);
        api.put("/machine-config", &serde_json::json!({"vcpu_count": 1}))
            .unwrap();
        let err = api
            .put("/mmds", &serde_json::json!({"secret": "marker-7f3a"}))
            .unwrap_err();
        assert_eq!(err, "Firecracker API PUT /mmds: 400 bad mmds");
        let (requests, _held) = server.join().unwrap();
        assert!(requests[0].starts_with("PUT /machine-config HTTP/1.1\r\n"));
        assert!(requests[0].ends_with("{\"vcpu_count\":1}"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
