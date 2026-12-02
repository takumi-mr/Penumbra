//! The API-socket client against a fake Firecracker (no VM, no hypervisor).
//! Uses Unix sockets and threads, so not run under Miri.

#![cfg(unix)]

use penumbra_microvm::VmmError;
use penumbra_vmm_firecracker::api::request;
use serde_json::json;
use std::io::{Read, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// A fake API server: answers one connection with `reply`, then either keeps the connection open
/// (as Firecracker does) or closes it. It returns the request it received.
fn serve_once(reply: Vec<u8>, keep_open: bool) -> (PathBuf, std::thread::JoinHandle<String>) {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "fc-api-test-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind");
    let handle = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().expect("accept");
        let mut received = Vec::new();
        let mut buf = [0u8; 1024];
        // Read until the head and the announced body have arrived.
        loop {
            let n = conn.read(&mut buf).expect("read");
            received.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&received).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let want = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Content-Length: "))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if body.len() >= want {
                    break;
                }
            }
        }
        conn.write_all(&reply).expect("reply");
        if keep_open {
            // Hold the connection open for longer than the test waits.
            std::thread::sleep(Duration::from_secs(3));
        }
        String::from_utf8_lossy(&received).into_owned()
    });
    (path, handle)
}

fn reply(status_line: &str, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status_line}\r\nServer: Firecracker\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[test]
#[cfg_attr(miri, ignore = "Miri does not support Unix domain sockets")]
fn a_reply_on_a_connection_that_stays_open_is_read_without_waiting() {
    // The bug this guards: reading to the end of the stream blocked until the timeout, because
    // Firecracker does not close the connection after replying.
    let (path, server) = serve_once(reply("204 No Content", ""), true);
    let started = Instant::now();
    request(
        &path,
        "PUT",
        "/actions",
        Some(&json!({"action_type": "InstanceStart"})),
    )
    .expect("204 is success");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    let sent = server.join().expect("server");
    assert!(sent.starts_with("PUT /actions HTTP/1.1\r\n"), "{sent}");
    assert!(sent.contains("Content-Type: application/json"));
    assert!(
        sent.ends_with(r#"{"action_type":"InstanceStart"}"#),
        "{sent}"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
#[cfg_attr(miri, ignore = "Miri does not support Unix domain sockets")]
fn an_error_reply_carries_the_vmm_fault_message() {
    let body = r#"{"fault_message":"Invalid request: kernel not found"}"#;
    let (path, server) = serve_once(reply("400 Bad Request", body), false);
    let err = request(&path, "PUT", "/boot-source", Some(&json!({}))).expect_err("400");
    assert_eq!(
        err,
        VmmError::Api {
            status: 400,
            message: "Invalid request: kernel not found".into()
        }
    );
    server.join().expect("server");
    let _ = std::fs::remove_file(path);
}

#[test]
#[cfg_attr(miri, ignore = "Miri does not support Unix domain sockets")]
fn a_non_json_error_body_is_returned_as_text() {
    let (path, server) = serve_once(reply("500 Internal Server Error", "boom"), false);
    let err = request(&path, "GET", "/", None).expect_err("500");
    assert_eq!(
        err,
        VmmError::Api {
            status: 500,
            message: "boom".into()
        }
    );
    server.join().expect("server");
    let _ = std::fs::remove_file(path);
}

#[test]
#[cfg_attr(miri, ignore = "Miri does not support Unix domain sockets")]
fn replies_that_are_not_http_are_io_errors_not_panics() {
    for (name, bytes) in [
        ("no status", b"garbage\r\n\r\n".to_vec()),
        (
            "bad length",
            b"HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n".to_vec(),
        ),
        (
            "body too long",
            b"HTTP/1.1 200 OK\r\nContent-Length: 99999999\r\n\r\n".to_vec(),
        ),
    ] {
        let (path, server) = serve_once(bytes, false);
        let err = request(&path, "GET", "/", None).expect_err(name);
        assert!(matches!(err, VmmError::Io(_)), "{name}: {err:?}");
        server.join().expect("server");
        let _ = std::fs::remove_file(path);
    }
}

#[test]
#[cfg_attr(miri, ignore = "Miri does not support Unix domain sockets")]
fn a_peer_that_closes_before_replying_is_an_io_error() {
    // The server closes without answering: the client must not hang or panic.
    static N: AtomicU64 = AtomicU64::new(1000);
    let path = std::env::temp_dir().join(format!(
        "fc-api-test-{}-{}.sock",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).expect("bind");
    let server = std::thread::spawn(move || {
        let (conn, _) = listener.accept().expect("accept");
        drop(conn);
    });
    let err = request(&path, "GET", "/", None).expect_err("closed");
    assert!(matches!(err, VmmError::Io(_)), "{err:?}");
    server.join().expect("server");
    let _ = std::fs::remove_file(path);
}

#[test]
#[cfg_attr(miri, ignore = "Miri does not support Unix domain sockets")]
fn a_missing_socket_is_an_io_error() {
    let err = request(
        &PathBuf::from("/definitely/not/here.sock"),
        "GET",
        "/",
        None,
    )
    .expect_err("no socket");
    assert!(matches!(err, VmmError::Io(_)), "{err:?}");
}
