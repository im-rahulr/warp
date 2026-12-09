//! End-to-end mock Warp instance test (Unix only, like upstream's broker):
//! a fake discovery record + credential-broker Unix socket + loopback
//! `/v1/control` HTTP server, driven by the real `warp` binary.
//!
//! Flow under test (the real two-transport protocol):
//! binary -> list_instances probe (`app.ping` via broker token + HTTP)
//!        -> select instance -> broker token -> HTTP action request.

#![cfg(unix)]

use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

const INSTANCE_ID: &str = "inst_mock1";
const TOKEN: &str = "mock-token";

struct Mock {
    dir: PathBuf,
    http_requests: Receiver<String>,
    broker_requests: Receiver<String>,
}

fn temp_dir(test: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("warp-nano-mock-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_http_request(stream: &mut TcpStream) -> String {
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut header_end = None;
    while header_end.is_none() {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                header_end = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4);
            }
        }
    }
    let head_end = header_end.unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let len: usize = head
        .lines()
        .find_map(|l| {
            l.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse().ok())
        })
        .unwrap_or(0);
    while buf.len() < head_end + len {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    let body = String::from_utf8_lossy(&buf[head_end..(head_end + len).min(buf.len())]).into_owned();
    format!("{head}\n---BODY---\n{body}")
}

/// Spawns broker + HTTP mocks expecting exactly `conns` authenticated
/// round-trips, and publishes a discovery record for a fake instance whose
/// pid is this test process (alive, so it is never pruned as stale).
fn setup(test: &str, conns: usize, http_instance_id: &str) -> Mock {
    let dir = temp_dir(test);
    let http = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = http.local_addr().unwrap().port();
    let broker = UnixListener::bind(dir.join(format!("{INSTANCE_ID}.broker.sock"))).unwrap();

    let (http_tx, http_rx) = channel::<String>();
    let (broker_tx, broker_rx) = channel::<String>();

    let credential = format!(
        r#"{{"bearer_token":"{TOKEN}","grant":{{"credential_id":"cred_1","instance_id":"{INSTANCE_ID}","action":"app.ping","issued_at":"2026-01-01T00:00:00Z","expires_at":"2999-01-01T00:00:00Z"}}}}"#
    );
    std::thread::spawn(move || {
        for _ in 0..conns {
            let Ok((mut stream, _)) = broker.accept() else { break };
            stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
            let mut req = String::new();
            let _ = stream.read_to_string(&mut req); // client half-closes after writing
            let _ = broker_tx.send(req);
            let _ = stream.write_all(credential.as_bytes());
        }
    });

    let http_instance_id = http_instance_id.to_owned();
    std::thread::spawn(move || {
        for _ in 0..conns {
            let Ok((mut stream, _)) = http.accept() else { break };
            let request = read_http_request(&mut stream);
            let _ = http_tx.send(request);
            let body = format!(
                r#"{{"protocol_version":1,"request_id":"r1","response":{{"status":"ok","data":{{"instance_id":"{http_instance_id}","protocol_version":1,"channel":"warp-oss","app_id":"dev.warp.WarpOss"}}}}}}"#
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let record = format!(
        r#"{{"protocol_version":1,"instance_id":"{INSTANCE_ID}","pid":{},"channel":"warp-oss","app_id":"dev.warp.WarpOss","app_version":"0.1.0","started_at":"2026-01-01T00:00:00Z","executable_path":null,"endpoint":{{"host":"127.0.0.1","port":{port}}},"credential_broker":{{"socket_path":"{INSTANCE_ID}.broker.sock"}},"actions":[]}}"#,
        std::process::id()
    );
    std::fs::write(dir.join(format!("{INSTANCE_ID}.json")), record).unwrap();

    Mock { dir, http_requests: http_rx, broker_requests: broker_rx }
}

fn run_binary(mock: &Mock, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_warp"))
        .args(args)
        .env("WARP_LOCAL_CONTROL_DISCOVERY_DIR", &mock.dir)
        .env("WARP_CHANNEL", "warp-oss")
        .env_remove("WARP_OUTPUT_FORMAT")
        .output()
        .expect("spawn warp binary")
}

fn drain(rx: &Receiver<String>, n: usize) -> Vec<String> {
    let mut out = Vec::new();
    for _ in 0..n {
        out.push(rx.recv_timeout(Duration::from_secs(15)).expect("mock request timed out"));
    }
    out
}

#[test]
fn app_ping_full_flow() {
    // Two round-trips: discovery probe during selection, then the real ping.
    let mock = setup("ping", 2, INSTANCE_ID);
    let out = run_binary(&mock, &["--warpctrl", "app", "ping"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("Warp instance {INSTANCE_ID} is reachable (protocol version 1)")
    );

    let broker_reqs = drain(&mock.broker_requests, 2);
    for req in &broker_reqs {
        assert!(req.contains(r#""action":"app.ping""#), "broker request: {req}");
        assert!(req.contains(r#""protocol_version":1"#), "broker request: {req}");
    }
    let http_reqs = drain(&mock.http_requests, 2);
    for req in &http_reqs {
        assert!(req.contains("POST /v1/control HTTP/1.1"), "request line in: {req}");
        assert!(req.contains(&format!("Authorization: Bearer {TOKEN}")), "auth in: {req}");
        assert!(req.contains(r#""kind":"app.ping""#), "action kind in: {req}");
    }
    let _ = std::fs::remove_dir_all(&mock.dir);
}

#[test]
fn instance_list_full_flow() {
    // One round-trip: the listing probe.
    let mock = setup("list", 1, INSTANCE_ID);
    let out = run_binary(&mock, &["--warpctrl", "instance", "list"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(text.contains(INSTANCE_ID), "list output: {text}");
    assert!(text.contains("channel warp-oss"), "list output: {text}");
    assert!(text.contains("protocol 1"), "list output: {text}");
    let _ = drain(&mock.http_requests, 1);
    let _ = std::fs::remove_dir_all(&mock.dir);
}

#[test]
fn wrong_identity_probe_is_filtered_out() {
    let mock = setup("wrong-id", 1, "inst_someone_else");
    let out = run_binary(&mock, &["--warpctrl", "instance", "list"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "No running Warp instances with local control were found."
    );
    let _ = drain(&mock.http_requests, 1);
    let _ = std::fs::remove_dir_all(&mock.dir);
}
