//! Blocking local-control client: broker credential exchange + loopback HTTP.
//!
//! Two-transport flow (identical to upstream `local_control::client`):
//! 1. Discovery gives instance metadata, a `127.0.0.1` endpoint, and an
//!    instance-derived broker socket filename. It never contains tokens.
//! 2. The client validates that authority, requests a short-lived credential
//!    scoped to one exact action over the owner-authenticated broker socket
//!    (Unix domain socket; fails closed elsewhere, as upstream does).
//! 3. The credential is presented as a bearer token only to that instance's
//!    loopback `POST /v1/control` endpoint, which revalidates everything.
//!
//! Nano cut: std `TcpStream` HTTP/1.1 instead of reqwest — the endpoint is
//! always loopback with `Connection: close`, so a ~60-line codec suffices
//! (including chunked responses).

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

use crate::catalog::ActionKind;
use crate::discovery::{discovery_dir, InstanceRecord};
use crate::proto::{
    Action, ControlError, ControlResponse, CredentialRequest, ErrorCode, ErrorResponseEnvelope,
    RequestEnvelope, ResponseEnvelope, ScopedCredential,
};

const IO_TIMEOUT: Duration = Duration::from_secs(10);

pub fn send_request(instance: &InstanceRecord, request: &RequestEnvelope) -> Result<ResponseEnvelope, ControlError> {
    send_request_in(instance, &discovery_dir(), request)
}

pub fn send_request_in(instance: &InstanceRecord, dir: &Path, request: &RequestEnvelope) -> Result<ResponseEnvelope, ControlError> {
    instance.validate_local_control_authority()?;
    let credential = request_credential_in(instance, dir, request.action.kind)?;
    let endpoint = instance.endpoint.as_ref().ok_or_else(|| {
        ControlError::new(ErrorCode::LocalControlDisabled, "local control endpoint is disabled for this instance")
    })?;
    send_with_bearer(endpoint, &credential.bearer_token, request)
}

/// Requests a credential for `action` and sends one authenticated request
/// using an already-obtained bearer token. Exposed for tests/mock servers;
/// the production path always goes through the broker above.
pub fn send_with_bearer(
    endpoint: &crate::discovery::ControlEndpoint,
    bearer_token: &str,
    request: &RequestEnvelope,
) -> Result<ResponseEnvelope, ControlError> {
    let body = serde_json::to_vec(request).map_err(|e| {
        ControlError::with_details(ErrorCode::InvalidRequest, "failed to serialize local-control request", e.to_string())
    })?;
    let (status, text) = http_post_bearer(endpoint, bearer_token, &body)?;
    if let Ok(envelope) = serde_json::from_str::<ResponseEnvelope>(&text) {
        if let ControlResponse::Error { error } = &envelope.response {
            return Err(error.clone());
        }
        return Ok(envelope);
    }
    if let Ok(envelope) = serde_json::from_str::<ErrorResponseEnvelope>(&text) {
        return Err(envelope.error);
    }
    Err(ControlError::with_details(
        ErrorCode::TransportUnavailable,
        format!("local-control request failed with HTTP {status}"),
        text,
    ))
}

pub fn probe_instance(instance: &InstanceRecord) -> Result<(), ControlError> {
    probe_instance_in(instance, &discovery_dir())
}

/// Authenticates an `app.ping` and verifies the live instance identity.
pub fn probe_instance_in(instance: &InstanceRecord, dir: &Path) -> Result<(), ControlError> {
    let response = send_request_in(instance, dir, &RequestEnvelope::new(Action::new(ActionKind::AppPing)))?;
    validate_probe_response(instance, response)
}

fn validate_probe_response(instance: &InstanceRecord, response: ResponseEnvelope) -> Result<(), ControlError> {
    let ControlResponse::Ok { data } = response.response else {
        return Err(ControlError::new(ErrorCode::TransportUnavailable, "local-control health probe returned an error response"));
    };
    if data.get("instance_id").and_then(serde_json::Value::as_str) != Some(instance.instance_id.0.as_str()) {
        return Err(ControlError::new(ErrorCode::TransportUnavailable, "local-control health probe returned a different instance identity"));
    }
    Ok(())
}

pub fn request_credential(instance: &InstanceRecord, action: ActionKind) -> Result<ScopedCredential, ControlError> {
    request_credential_in(instance, &discovery_dir(), action)
}

pub fn request_credential_in(instance: &InstanceRecord, dir: &Path, action: ActionKind) -> Result<ScopedCredential, ControlError> {
    instance.validate_local_control_authority()?;
    let request = CredentialRequest::new(action);
    let text = request_credential_over_owner_ipc(instance, dir, &request)?;
    if let Ok(credential) = serde_json::from_str::<ScopedCredential>(&text) {
        return Ok(credential);
    }
    if let Ok(envelope) = serde_json::from_str::<ErrorResponseEnvelope>(&text) {
        return Err(envelope.error);
    }
    Err(ControlError::with_details(
        ErrorCode::TransportUnavailable,
        "local-control credential broker returned an invalid response",
        text,
    ))
}

#[cfg(unix)]
fn request_credential_over_owner_ipc(instance: &InstanceRecord, dir: &Path, request: &CredentialRequest) -> Result<String, ControlError> {
    use std::io::{Read as _, Write as _};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;

    let path = instance.broker_socket_path_in(dir)?;
    let mut stream = UnixStream::connect(&path).map_err(|e| {
        ControlError::with_details(
            ErrorCode::TransportUnavailable,
            "failed to connect to the owner-authenticated local-control credential broker",
            e.to_string(),
        )
    })?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok();
    let bytes = serde_json::to_vec(request).map_err(|e| {
        ControlError::with_details(ErrorCode::InvalidRequest, "failed to serialize local-control credential request", e.to_string())
    })?;
    stream.write_all(&bytes).map_err(|e| {
        ControlError::with_details(ErrorCode::TransportUnavailable, "failed to write local-control credential request", e.to_string())
    })?;
    stream.shutdown(Shutdown::Write).map_err(|e| {
        ControlError::with_details(ErrorCode::TransportUnavailable, "failed to finish local-control credential request", e.to_string())
    })?;
    let mut response = String::new();
    stream.read_to_string(&mut response).map_err(|e| {
        ControlError::with_details(ErrorCode::TransportUnavailable, "failed to read local-control credential response", e.to_string())
    })?;
    Ok(response)
}

#[cfg(not(unix))]
fn request_credential_over_owner_ipc(
    _instance: &InstanceRecord,
    _dir: &Path,
    _request: &CredentialRequest,
) -> Result<String, ControlError> {
    // Upstream fails closed here too: no owner-authenticated broker transport
    // (and on Windows, app records are not published at all yet).
    Err(ControlError::new(
        ErrorCode::LocalControlDisabled,
        "local control requires an owner-authenticated credential broker",
    ))
}

fn http_post_bearer(
    endpoint: &crate::discovery::ControlEndpoint,
    bearer_token: &str,
    body: &[u8],
) -> Result<(u16, String), ControlError> {
    let addr: SocketAddr = format!("{}:{}", endpoint.host, endpoint.port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
        .ok_or_else(|| ControlError::with_details(
            ErrorCode::TransportUnavailable,
            "failed to send local-control request",
            format!("could not resolve {}:{}", endpoint.host, endpoint.port),
        ))?;
    let mut stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT).map_err(|e| {
        ControlError::with_details(ErrorCode::TransportUnavailable, "failed to send local-control request", e.to_string())
    })?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok();
    let request = format!(
        "POST /v1/control HTTP/1.1\r\nHost: {}:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        endpoint.host, endpoint.port, bearer_token, body.len()
    );
    stream.write_all(request.as_bytes()).and_then(|_| stream.write_all(body)).map_err(|e| {
        ControlError::with_details(ErrorCode::TransportUnavailable, "failed to send local-control request", e.to_string())
    })?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| {
        ControlError::with_details(ErrorCode::TransportUnavailable, "failed to read local-control response", e.to_string())
    })?;
    Ok(parse_http_response(&raw))
}

/// Splits a raw HTTP/1.1 response into (status, body), decoding chunked
/// transfer encoding when present.
fn parse_http_response(raw: &[u8]) -> (u16, String) {
    let text = String::from_utf8_lossy(raw);
    let Some(split) = text.find("\r\n\r\n").map(|i| (i, i + 4)).or_else(|| text.find("\n\n").map(|i| (i, i + 2))) else {
        return (0, text.into_owned());
    };
    let (head_end, body_start) = split;
    let mut lines = text[..head_end].lines();
    let status = lines.next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok())
        .unwrap_or(0);
    let chunked = text[..head_end].to_ascii_lowercase().contains("transfer-encoding: chunked");
    let body = &text[body_start..];
    let body = if chunked { decode_chunked(body) } else { body.to_owned() };
    (status, body)
}

fn decode_chunked(body: &str) -> String {
    let mut out = String::new();
    let mut rest = body;
    loop {
        let Some(nl) = rest.find("\r\n").map(|i| (i, 2)).or_else(|| rest.find('\n').map(|i| (i, 1))) else { break };
        let (line_end, term_len) = nl;
        let size_str = rest[..line_end].split(';').next().unwrap_or("").trim();
        let Ok(size) = usize::from_str_radix(size_str, 16) else { break };
        if size == 0 { break; }
        let start = line_end + term_len;
        let end = (start + size).min(rest.len());
        out.push_str(&rest[start..end]);
        let advance = end + 2; // skip chunk data + CRLF (tolerates trailing data end)
        if advance >= rest.len() { break; }
        rest = &rest[advance.min(rest.len())..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::ActionKind;
    use crate::discovery::{ControlEndpoint, InstanceId};
    use crate::proto::TargetSelector;
    use std::net::TcpListener;
    use std::thread;

    struct MockInstance {
        port: u16,
        seen: std::sync::mpsc::Receiver<(String, String, String)>, // (request line, auth, body)
    }

    fn start_mock(response_body: String, status: u16) -> (MockInstance, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                stream.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read headers first, then the Content-Length body.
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
                let len: usize = head.lines()
                    .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").and_then(|v| v.trim().parse().ok()))
                    .unwrap_or(0);
                while buf.len() < head_end + len {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let line = head.lines().next().unwrap_or("").to_owned();
                let auth = head.lines().find(|l| l.to_ascii_lowercase().starts_with("authorization:")).unwrap_or("").to_owned();
                let body = String::from_utf8_lossy(&buf[head_end..(head_end + len).min(buf.len())]).into_owned();
                let _ = tx.send((line, auth, body));
                let resp = format!(
                    "HTTP/1.1 {} Mock\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status, response_body.len(), response_body
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (MockInstance { port, seen: rx }, handle)
    }

    fn request_for(kind: ActionKind) -> RequestEnvelope {
        let mut r = RequestEnvelope::new(Action::new(kind));
        r.target = TargetSelector::default();
        r
    }

    #[test]
    fn bearer_post_sends_envelope_and_parses_ok() {
        let ok = r#"{"protocol_version":1,"request_id":"r1","response":{"status":"ok","data":{"instance_id":"inst_x","protocol_version":1}}}"#;
        let (mock, handle) = start_mock(ok.to_owned(), 200);
        let endpoint = ControlEndpoint::localhost(mock.port);
        let resp = send_with_bearer(&endpoint, "tok123", &request_for(ActionKind::AppPing)).unwrap();
        assert!(matches!(resp.response, ControlResponse::Ok { .. }));
        let (line, auth, body) = mock.seen.recv_timeout(Duration::from_secs(5)).unwrap();
        handle.join().unwrap();
        assert_eq!(line, "POST /v1/control HTTP/1.1");
        assert!(auth.to_ascii_lowercase().contains("bearer tok123"), "auth header: {auth}");
        let parsed: RequestEnvelope = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed.action.kind, ActionKind::AppPing);
        assert_eq!(parsed.protocol_version, 1);
        let _ = InstanceId("inst_x".to_owned());
    }

    #[test]
    fn error_envelope_surfaces_as_control_error() {
        let err = r#"{"protocol_version":1,"request_id":"r1","response":{"status":"error","error":{"code":"no_instance","message":"gone"}}}"#;
        let (mock, handle) = start_mock(err.to_owned(), 200);
        let endpoint = ControlEndpoint::localhost(mock.port);
        let e = send_with_bearer(&endpoint, "t", &request_for(ActionKind::AppPing)).unwrap_err();
        handle.join().unwrap();
        assert_eq!(e.code, ErrorCode::NoInstance);
        assert_eq!(e.message, "gone");
    }

    #[test]
    fn garbage_body_is_transport_error_with_status() {
        let (mock, handle) = start_mock("hello".to_owned(), 500);
        let endpoint = ControlEndpoint::localhost(mock.port);
        let e = send_with_bearer(&endpoint, "t", &request_for(ActionKind::AppPing)).unwrap_err();
        handle.join().unwrap();
        assert_eq!(e.code, ErrorCode::TransportUnavailable);
        assert!(e.message.contains("HTTP 500"), "{}", e.message);
        assert_eq!(e.details.as_deref(), Some("hello"));
    }

    #[test]
    fn chunked_decoding() {
        assert_eq!(decode_chunked("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"), "hello world");
        assert_eq!(decode_chunked("0\r\n\r\n"), "");
    }
}