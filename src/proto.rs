//! Wire envelopes, parameter structs, selectors, auth types, and small
//! std-only helpers (UUIDv4, RFC 3339). Shapes match Warp's
//! `local_control::protocol`/`auth` so a real Warp app accepts these requests
//! and this client accepts its responses. Result payloads stay opaque JSON
//! (upstream's typed result structs are app-side rendering concerns).

#[cfg(unix)]
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::catalog::{ActionKind, PROTOCOL_VERSION};
use crate::discovery::InstanceId;

// ------------------------------------------------------------------ errors

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    LocalControlDisabled,
    UnauthorizedLocalClient,
    InsufficientPermissions,
    ProtocolVersionUnsupported,
    InvalidRequest,
    InvalidSelector,
    InvalidParams,
    NoInstance,
    AmbiguousInstance,
    AmbiguousTarget,
    StaleTarget,
    TargetStateConflict,
    MissingTarget,
    TransportUnavailable,
    BridgeUnavailable,
    UnsupportedAction,
    NotAllowlisted,
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalControlDisabled => "local_control_disabled",
            Self::UnauthorizedLocalClient => "unauthorized_local_client",
            Self::InsufficientPermissions => "insufficient_permissions",
            Self::ProtocolVersionUnsupported => "protocol_version_unsupported",
            Self::InvalidRequest => "invalid_request",
            Self::InvalidSelector => "invalid_selector",
            Self::InvalidParams => "invalid_params",
            Self::NoInstance => "no_instance",
            Self::AmbiguousInstance => "ambiguous_instance",
            Self::AmbiguousTarget => "ambiguous_target",
            Self::StaleTarget => "stale_target",
            Self::TargetStateConflict => "target_state_conflict",
            Self::MissingTarget => "missing_target",
            Self::TransportUnavailable => "transport_unavailable",
            Self::BridgeUnavailable => "bridge_unavailable",
            Self::UnsupportedAction => "unsupported_action",
            Self::NotAllowlisted => "not_allowlisted",
            Self::Internal => "internal",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlError {
    pub code: ErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<String>,
}

impl ControlError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), details: None }
    }
    pub fn with_details(code: ErrorCode, message: impl Into<String>, details: impl Into<String>) -> Self {
        Self { code, message: message.into(), details: Some(details.into()) }
    }
}

impl std::fmt::Display for ControlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for ControlError {}

// --------------------------------------------------------------- selectors

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WindowSelector(pub String);
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TabSelector(pub String);
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PaneSelector(pub String);
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SessionSelector(pub String);

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct TargetSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab: Option<TabTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane: Option<PaneTarget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WindowTarget {
    Active,
    Id { id: WindowSelector },
    Index { index: u32 },
    Title { title: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TabTarget {
    Active,
    Id { id: TabSelector },
    Index { index: u32 },
    Title { title: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PaneTarget {
    Active,
    Id { id: PaneSelector },
    Index { index: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionTarget {
    Active,
    Id { id: SessionSelector },
}

// ------------------------------------------------------------------ params

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left, Right, Up, Down, Previous, Next,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabType {
    Terminal, Agent, CloudAgent, Default,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabActivationMode {
    Target, Previous, Next, Last,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabCloseMode {
    Target, Active, Others, RightOf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmptyParams {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionNameParams { pub action: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BindingNameParams { pub binding_name: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BooleanValueParams { pub value: bool }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColorValueParams { pub color: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectionParams { pub direction: Direction }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileOpenParams {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
    #[serde(default)]
    pub new_tab: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyParams { pub key: String }

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyValueParams { pub key: String, pub value: serde_json::Value }

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageQueryParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenameParams { pub title: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResizeParams {
    pub direction: Direction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabActivateParams { pub mode: TabActivationMode }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabCloseParams { pub mode: TabCloseMode }

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TabCreateParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_type: Option<TabType>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TextParams { pub text: String }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeNameParams { pub theme_name: String }

pub type SettingListParams = NamespaceParams;

// --------------------------------------------------------------- envelopes

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    pub protocol_version: u32,
    /// UUIDv4 text. Upstream uses the `uuid` crate; the wire shape is identical.
    pub request_id: String,
    #[serde(default)]
    pub target: TargetSelector,
    pub action: Action,
}

impl RequestEnvelope {
    pub fn new(action: Action) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: new_uuid_v4(),
            target: TargetSelector::default(),
            action,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Action {
    pub kind: ActionKind,
    #[serde(default)]
    pub params: serde_json::Value,
}

impl Action {
    pub fn new(kind: ActionKind) -> Self {
        Self { kind, params: serde_json::Value::Object(Default::default()) }
    }
    pub fn with_params<T: Serialize>(kind: ActionKind, params: T) -> Result<Self, ControlError> {
        Ok(Self {
            kind,
            params: serde_json::to_value(params).map_err(|e| {
                ControlError::with_details(
                    ErrorCode::InvalidParams,
                    format!("failed to serialize {} parameters", kind.as_str()),
                    e.to_string(),
                )
            })?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    pub protocol_version: u32,
    pub request_id: String,
    pub response: ControlResponse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ControlResponse {
    Ok { data: serde_json::Value },
    Error { error: ControlError },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponseEnvelope {
    pub protocol_version: u32,
    pub error: ControlError,
}

// -------------------------------------------------------------------- auth

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialRequest {
    pub protocol_version: u32,
    pub request_id: String,
    pub action: ActionKind,
}

impl CredentialRequest {
    pub fn new(action: ActionKind) -> Self {
        Self { protocol_version: PROTOCOL_VERSION, request_id: new_uuid_v4(), action }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedCredential {
    pub bearer_token: String,
    pub grant: CredentialGrant,
}

impl ScopedCredential {
    pub fn authorization_value(&self) -> String {
        format!("Bearer {}", self.bearer_token)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialGrant {
    pub credential_id: String,
    pub instance_id: InstanceId,
    pub action: ActionKind,
    /// RFC 3339 timestamps (upstream: chrono `DateTime<Utc>`).
    pub issued_at: String,
    pub expires_at: String,
}

impl CredentialGrant {
    pub fn is_expired(&self) -> bool {
        match parse_rfc3339(&self.expires_at) {
            Some((secs, _)) => now_epoch() >= secs,
            None => true,
        }
    }
}

// ----------------------------------------------------------------- helpers

pub fn now_epoch() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Minimal RFC 3339 parser for chrono-serialized timestamps.
/// Returns (epoch seconds, fractional nanos); accepts `Z` or `±HH:MM`.
pub fn parse_rfc3339(s: &str) -> Option<(i64, u32)> {
    let (date, time) = s.split_once('T')?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: i64 = dp.next()?.parse().ok()?;
    let day: i64 = dp.next()?.parse().ok()?;
    if dp.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let (hms, offset_secs): (&str, i64) = if let Some(stripped) = time.strip_suffix('Z') {
        (stripped, 0)
    } else if let Some(pos) = time.rfind(['+', '-']) {
        let sign = if time.as_bytes()[pos] == b'-' { -1 } else { 1 };
        let (oh, om) = time[pos + 1..].split_once(':')?;
        let oh: i64 = oh.parse().ok()?;
        let om: i64 = om.parse().ok()?;
        (&time[..pos], sign * (oh * 3600 + om * 60))
    } else {
        return None;
    };
    let (hms, nanos) = match hms.split_once('.') {
        Some((base, frac)) => {
            let mut digits = frac.to_owned();
            while digits.len() < 9 { digits.push('0'); }
            (base, digits[..9].parse::<u32>().ok()?)
        }
        None => (hms, 0),
    };
    let mut tp = hms.split(':');
    let hour: i64 = tp.next()?.parse().ok()?;
    let min: i64 = tp.next()?.parse().ok()?;
    let sec: i64 = tp.next()?.parse().ok()?;
    if tp.next().is_some() || !(0..=23).contains(&hour) || !(0..=59).contains(&min) || !(0..=60).contains(&sec) {
        return None;
    }
    let secs = days_from_civil(year, month, day) * 86400 + hour * 3600 + min * 60 + sec - offset_secs;
    Some((secs, nanos))
}

fn fill_entropy(buf: &mut [u8]) {
    #[cfg(unix)]
    {
        use std::io::Read as _;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            if f.read_exact(buf).is_ok() {
                return;
            }
        }
    }
    // Fallback (non-Unix or no urandom): mix time, pid and a counter through
    // xorshift64*. Request ids need uniqueness, not secrecy.
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut state = (now_epoch() as u64)
        ^ ((std::process::id() as u64) << 32)
        ^ n.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if state == 0 { state = 0x2545_F491_4F6C_DD1D; }
    for byte in buf.iter_mut() {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        *byte = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
    }
}

pub fn new_uuid_v4() -> String {
    let mut b = [0u8; 16];
    fill_entropy(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_parses_chrono_shapes() {
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00Z"), Some((1767225600, 0)));
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00.5+00:00"), Some((1767225600, 500_000_000)));
        assert_eq!(parse_rfc3339("2026-01-01T01:00:00+01:00"), Some((1767225600, 0)));
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00-01:00"), Some((1767225600 + 3600, 0)));
        assert_eq!(parse_rfc3339("2026-01-01T00:00:00.123456789Z"), Some((1767225600, 123_456_789)));
        assert_eq!(parse_rfc3339("not-a-date"), None);
        assert_eq!(parse_rfc3339("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_rfc3339("2026-01-01 00:00:00Z"), None);
    }

    #[test]
    fn uuid_v4_shape() {
        let u = new_uuid_v4();
        assert_eq!(u.len(), 36);
        assert_eq!(&u[14..15], "4");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"));
        assert_ne!(new_uuid_v4(), new_uuid_v4());
    }

    #[test]
    fn envelope_roundtrip() {
        let req = RequestEnvelope::new(
            Action::with_params(ActionKind::TabCreate, TabCreateParams { tab_type: Some(TabType::Terminal) }).unwrap(),
        );
        let text = serde_json::to_string(&req).unwrap();
        let back: RequestEnvelope = serde_json::from_str(&text).unwrap();
        assert_eq!(back.action.kind, ActionKind::TabCreate);
        assert_eq!(back.protocol_version, PROTOCOL_VERSION);
        assert_eq!(back.target, TargetSelector::default());
        assert!(text.contains("\"tab_type\":\"terminal\""));
    }

    #[test]
    fn response_envelope_shapes() {
        let ok = r#"{"protocol_version":1,"request_id":"r1","response":{"status":"ok","data":{"x":1}}}"#;
        let env: ResponseEnvelope = serde_json::from_str(ok).unwrap();
        assert!(matches!(env.response, ControlResponse::Ok { .. }));
        let err = r#"{"protocol_version":1,"request_id":"r1","response":{"status":"error","error":{"code":"no_instance","message":"none"}}}"#;
        let env: ResponseEnvelope = serde_json::from_str(err).unwrap();
        match env.response { ControlResponse::Error { error } => assert_eq!(error.code, ErrorCode::NoInstance), _ => panic!("expected error") }
        assert_eq!(ControlError::new(ErrorCode::NoInstance, "none").to_string(), "no_instance: none");
    }

    #[test]
    fn target_selector_wire_shape() {
        let t = TargetSelector { window: Some(WindowTarget::Active), tab: Some(TabTarget::Id { id: TabSelector("t1".into()) }), pane: None, session: None };
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v["window"], serde_json::json!({"type":"active"}));
        assert_eq!(v["tab"], serde_json::json!({"type":"id","id":"t1"}));
        assert!(v.get("pane").is_none());
    }
}