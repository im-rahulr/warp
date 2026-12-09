//! Private filesystem registry for discovering running local Warp instances.
//! Nano port of Warp's `crates/local_control/src/discovery.rs` (client side
//! only: scanning, validation, stale pruning, selection). Publishing records
//! is the app's job and is not implemented here.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::catalog::{ActionMetadata, PROTOCOL_VERSION};
use crate::proto::{parse_rfc3339, new_uuid_v4, ControlError, ErrorCode};

const DISCOVERY_DIR_ENV: &str = "WARP_LOCAL_CONTROL_DISCOVERY_DIR";
const BROKER_SOCKET_SUFFIX: &str = ".broker.sock";
const TEMP_RECORD_SUFFIX: &str = ".json.tmp";
const ORPHAN_GRACE: Duration = Duration::from_secs(60);

/// Stable identifier for one running Warp instance.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstanceId(pub String);

impl InstanceId {
    pub fn new() -> Self {
        Self(format!("inst_{}", new_uuid_v4().replace('-', "")))
    }
}

impl Default for InstanceId {
    fn default() -> Self { Self::new() }
}

/// Exact loopback HTTP route used after a client obtains a broker credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlEndpoint {
    pub host: String,
    pub port: u16,
}

impl ControlEndpoint {
    pub fn localhost(port: u16) -> Self {
        Self { host: "127.0.0.1".to_owned(), port }
    }
    pub fn url(&self) -> String {
        format!("http://{}:{}/v1/control", self.host, self.port)
    }
}

/// Discovery reference to the owner-authenticated credential broker socket.
/// Only the instance-derived filename is published, never a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialBrokerReference {
    pub socket_path: PathBuf,
}

/// Filesystem-published routing metadata for a running Warp app process.
/// Endpoint and broker reference are present together or absent together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRecord {
    pub protocol_version: u32,
    pub instance_id: InstanceId,
    pub pid: u32,
    pub channel: String,
    pub app_id: String,
    pub app_version: Option<String>,
    /// RFC 3339 (upstream serializes chrono `DateTime<Utc>`).
    pub started_at: String,
    pub executable_path: Option<PathBuf>,
    pub endpoint: Option<ControlEndpoint>,
    pub credential_broker: Option<CredentialBrokerReference>,
    pub actions: Vec<ActionMetadata>,
}

pub fn broker_socket_filename(instance_id: &InstanceId) -> PathBuf {
    PathBuf::from(format!("{}{BROKER_SOCKET_SUFFIX}", instance_id.0))
}

impl InstanceRecord {
    /// Rejects records that could redirect a client away from the selected
    /// instance: enabled records must name exactly loopback and the broker
    /// filename derived from the instance ID.
    pub fn validate_local_control_authority(&self) -> Result<(), ControlError> {
        match (&self.endpoint, &self.credential_broker) {
            (None, None) => Ok(()),
            (Some(endpoint), Some(broker))
                if endpoint.host == "127.0.0.1"
                    && broker.socket_path == broker_socket_filename(&self.instance_id) =>
            {
                Ok(())
            }
            _ => Err(ControlError::new(
                ErrorCode::UnauthorizedLocalClient,
                "local-control discovery record contains unsafe or inconsistent endpoint authority",
            )),
        }
    }

    /// Resolves the validated broker filename inside the discovery directory.
    pub fn broker_socket_path_in(&self, dir: &Path) -> Result<PathBuf, ControlError> {
        self.validate_local_control_authority()?;
        let broker = self.credential_broker.as_ref().ok_or_else(|| {
            ControlError::new(
                ErrorCode::LocalControlDisabled,
                "local-control credential broker is disabled for this instance",
            )
        })?;
        Ok(dir.join(&broker.socket_path))
    }
}

/// Returns the private registry shared by app publishers and local clients.
pub fn discovery_dir() -> PathBuf {
    if let Some(path) = std::env::var_os(DISCOVERY_DIR_ENV) {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(path).join("warp").join("local-control");
    }
    // Upstream: $HOME/.warp/local-control ("." if HOME unset). Nano also
    // honors %USERPROFILE% so Windows gets a sane default.
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .unwrap_or_else(|| ".".into());
    PathBuf::from(home).join(".warp").join("local-control")
}

/// Compatible live instances from `channel` that pass an authenticated
/// `app.ping` probe (broker credential + instance-id check).
pub fn list_instances(channel: &str) -> Vec<InstanceRecord> {
    let dir = discovery_dir();
    list_instances_from_dir(&dir, channel)
        .into_iter()
        .filter(|record| {
            if crate::client::probe_instance_in(record, &dir).is_ok() {
                return true;
            }
            if !is_pid_alive(record.pid) {
                remove_instance_artifacts(&dir, &record.instance_id);
            }
            false
        })
        .collect()
}

/// Parses structurally valid same-channel records and prunes dead PIDs.
/// Does not contact endpoints; use [`list_instances`] for invokable records.
pub fn list_instances_from_dir(dir: &Path, channel: &str) -> Vec<InstanceRecord> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut records = Vec::new();
    let mut retained: HashSet<PathBuf> = HashSet::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let contents = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(_) => { remove_malformed(dir, &path); continue; }
        };
        let record: InstanceRecord = match serde_json::from_str(&contents) {
            Ok(r) => r,
            Err(_) => { remove_malformed(dir, &path); continue; }
        };
        if !is_pid_alive(record.pid) {
            remove_instance_artifacts(dir, &record.instance_id);
            continue;
        }
        if record.credential_broker.is_some() {
            retained.insert(broker_socket_filename(&record.instance_id));
        }
        if record.protocol_version != PROTOCOL_VERSION { continue; }
        if record.channel != channel { continue; }
        if record.validate_local_control_authority().is_err() { continue; }
        records.push(record);
    }
    sweep_orphans(dir, &retained);
    records.sort_by_key(|r| parse_rfc3339(&r.started_at).unwrap_or((0, 0)));
    records
}

fn remove_malformed(dir: &Path, path: &Path) {
    let _ = fs::remove_file(path);
    if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
        let _ = fs::remove_file(dir.join(format!("{id}{BROKER_SOCKET_SUFFIX}")));
    }
}

fn remove_instance_artifacts(dir: &Path, instance_id: &InstanceId) {
    let _ = fs::remove_file(record_path(dir, instance_id));
    let _ = fs::remove_file(dir.join(broker_socket_filename(instance_id)));
}

fn sweep_orphans(dir: &Path, retained: &HashSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let orphan_socket = name.ends_with(BROKER_SOCKET_SUFFIX) && !retained.contains(Path::new(name));
        let stale_temp = name.ends_with(TEMP_RECORD_SUFFIX);
        if !orphan_socket && !stale_temp { continue; }
        let old = entry.metadata().ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.elapsed().ok())
            .map(|age| age >= ORPHAN_GRACE)
            .unwrap_or(false);
        if old {
            let _ = fs::remove_file(path);
        }
    }
}

fn record_path(dir: &Path, id: &InstanceId) -> PathBuf {
    dir.join(format!("{}.json", id.0))
}

#[cfg(unix)]
pub fn is_pid_alive(pid: u32) -> bool {
    // /proc check is Linux-only and free; otherwise `kill -0` (present on
    // macOS as /bin/kill and in coreutils on Linux). Both signal 0 = liveness.
    if Path::new(&format!("/proc/{pid}")).exists() {
        return true;
    }
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[cfg(windows)]
pub fn is_pid_alive(pid: u32) -> bool {
    // Same approach as upstream (which used the `command` crate).
    Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
        .output()
        .map(|o| !String::from_utf8_lossy(&o.stdout).contains("No tasks"))
        .unwrap_or(true)
}

#[cfg(not(any(unix, windows)))]
pub fn is_pid_alive(_pid: u32) -> bool { false }

// -------------------------------------------------------------- selection

/// CLI-level selector for choosing one discovered Warp instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstanceSelector {
    Active,
    Id(InstanceId),
    Pid(u32),
}

pub fn select_instance(
    records: &[InstanceRecord],
    selector: &InstanceSelector,
) -> Result<InstanceRecord, ControlError> {
    match selector {
        InstanceSelector::Active => match records {
            [] => Err(ControlError::new(
                ErrorCode::NoInstance,
                "no local Warp control instances were discovered",
            )),
            [record] => Ok(record.clone()),
            _ => Err(ControlError::new(
                ErrorCode::AmbiguousInstance,
                "multiple local Warp control instances were discovered; pass --instance",
            )),
        },
        InstanceSelector::Id(id) => records
            .iter()
            .find(|r| &r.instance_id == id)
            .cloned()
            .ok_or_else(|| ControlError::new(
                ErrorCode::NoInstance,
                format!("no Warp instance with id {}", id.0),
            )),
        InstanceSelector::Pid(pid) => records
            .iter()
            .find(|r| r.pid == *pid)
            .cloned()
            .ok_or_else(|| ControlError::new(
                ErrorCode::NoInstance,
                format!("no Warp instance with pid {pid}"),
            )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{ActionKind, PROTOCOL_VERSION};

    pub fn record(id: &str, pid: u32) -> InstanceRecord {
        InstanceRecord {
            protocol_version: PROTOCOL_VERSION,
            instance_id: InstanceId(id.into()),
            pid,
            channel: "warp-oss".into(),
            app_id: "dev.warp.WarpOss".into(),
            app_version: Some("0.1.0".into()),
            started_at: "2026-01-01T00:00:00Z".into(),
            executable_path: None,
            endpoint: None,
            credential_broker: None,
            actions: ActionKind::implemented_metadata(),
        }
    }

    #[test]
    fn selection_rules() {
        let records = vec![record("inst_a", 111), record("inst_b", 222)];
        let e = select_instance(&records, &InstanceSelector::Active).unwrap_err();
        assert_eq!(e.code, ErrorCode::AmbiguousInstance);
        assert_eq!(select_instance(&records, &InstanceSelector::Pid(222)).unwrap().instance_id.0, "inst_b");
        assert_eq!(select_instance(&records, &InstanceSelector::Id(InstanceId("inst_a".into()))).unwrap().pid, 111);
        assert_eq!(
            select_instance(&records, &InstanceSelector::Id(InstanceId("nope".into()))).unwrap_err().code,
            ErrorCode::NoInstance
        );
        let one = vec![record("inst_a", 111)];
        assert_eq!(select_instance(&one, &InstanceSelector::Active).unwrap().pid, 111);
        assert_eq!(select_instance(&[], &InstanceSelector::Active).unwrap_err().code, ErrorCode::NoInstance);
    }

    #[test]
    fn authority_validation() {
        let mut rec = record("inst_x", 1);
        assert!(rec.validate_local_control_authority().is_ok()); // both None
        rec.endpoint = Some(ControlEndpoint::localhost(1234));
        assert!(rec.validate_local_control_authority().is_err()); // endpoint without broker
        rec.credential_broker = Some(CredentialBrokerReference {
            socket_path: broker_socket_filename(&InstanceId("inst_x".into())),
        });
        assert!(rec.validate_local_control_authority().is_ok());
        rec.endpoint = Some(ControlEndpoint { host: "0.0.0.0".into(), port: 1 });
        assert!(rec.validate_local_control_authority().is_err());
        rec.endpoint = Some(ControlEndpoint::localhost(1));
        rec.credential_broker = Some(CredentialBrokerReference { socket_path: PathBuf::from("../evil.sock") });
        assert!(rec.validate_local_control_authority().is_err());
        assert_eq!(ControlEndpoint::localhost(9).url(), "http://127.0.0.1:9/v1/control");
    }

    #[test]
    fn discovery_scan_filters_and_prunes() {
        let dir = std::env::temp_dir().join(format!("warp-nano-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let write = |id: &str, rec: &InstanceRecord| {
            fs::write(dir.join(format!("{id}.json")), serde_json::to_string(rec).unwrap()).unwrap();
        };
        write("inst_live", &record("inst_live", pid));
        write("inst_dead", &record("inst_dead", 999_999));
        let mut other = record("inst_other", pid);
        other.channel = "stable".into();
        write("inst_other", &other);
        fs::write(dir.join("inst_bad.json"), "{not json").unwrap();

        let found = list_instances_from_dir(&dir, "warp-oss");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance_id.0, "inst_live");
        assert_eq!(found[0].actions.len(), 84);
        assert!(!dir.join("inst_dead.json").exists(), "dead record pruned");
        assert!(!dir.join("inst_bad.json").exists(), "malformed record pruned");
        assert!(dir.join("inst_other.json").exists(), "other-channel record retained");
        assert_eq!(list_instances_from_dir(&dir, "stable").len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn record_json_roundtrip_matches_upstream_shape() {
        let rec = record("inst_abc", std::process::id());
        let text = serde_json::to_string(&rec).unwrap();
        let back: InstanceRecord = serde_json::from_str(&text).unwrap();
        assert_eq!(back, rec);
        assert!(text.contains("\"started_at\":\"2026-01-01T00:00:00Z\""));
        assert!(text.contains("\"endpoint\":null"));
    }
}