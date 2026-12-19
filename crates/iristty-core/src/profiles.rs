//! Versioned, non-secret connection settings stored beside known_hosts.json.
//! Every mutation reads and replaces the complete document under one mutex.
//! The file is `{ "schemaVersion": 1, "profiles": [...] }`; each profile is a flat
//! SSH/Serial tagged union with backend-owned timestamps and generated IDs when omitted. Unknown schemas
//! and malformed files are reported, never reset. Confirmed fingerprints are
//! checked against known_hosts before an upsert.

use crate::serial::{SerialFlowControl, SerialParity};
use crate::ssh::confirmed_host_fingerprint;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

static NEXT_PROFILE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProfileEnvironment {
    Local,
    Development,
    Staging,
    Production,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ProfileAuthKind {
    Password,
    PrivateKey,
}

/// This allowlist deliberately has no password, passphrase, or private-key contents.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ProfileConnection {
    #[serde(rename_all = "camelCase")]
    Ssh {
        host: String,
        port: u16,
        username: String,
        auth_kind: ProfileAuthKind,
        private_key_path: Option<String>,
        trust_fingerprint_sha256: Option<String>,
        cols: u16,
        rows: u16,
    },
    #[serde(rename_all = "camelCase")]
    Serial {
        port_name: String,
        baud_rate: u32,
        data_bits: u8,
        parity: SerialParity,
        stop_bits: u8,
        flow_control: SerialFlowControl,
    },
}

impl ProfileConnection {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Ssh { .. } => "ssh",
            Self::Serial { .. } => "serial",
        }
    }

    fn validate(&self) -> Result<(), ProfileError> {
        let valid = match self {
            Self::Ssh {
                host,
                port,
                username,
                private_key_path,
                trust_fingerprint_sha256,
                cols,
                rows,
                ..
            } => {
                !host.trim().is_empty()
                    && *port > 0
                    && !username.trim().is_empty()
                    && *cols > 0
                    && *rows > 0
                    && private_key_path
                        .as_ref()
                        .is_none_or(|path| !path.trim().is_empty())
                    && trust_fingerprint_sha256
                        .as_ref()
                        .is_none_or(|fingerprint| !fingerprint.trim().is_empty())
            }
            Self::Serial {
                port_name,
                baud_rate,
                data_bits,
                stop_bits,
                ..
            } => {
                !port_name.trim().is_empty()
                    && *baud_rate > 0
                    && (5..=8).contains(data_bits)
                    && (1..=2).contains(stop_bits)
            }
        };
        if valid {
            Ok(())
        } else {
            Err(ProfileError::Invalid(
                "invalid connection settings".to_string(),
            ))
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProfile {
    pub id: String,
    pub name: String,
    pub environment: ProfileEnvironment,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_used_at_ms: Option<u64>,
    #[serde(flatten)]
    pub connection: ProfileConnection,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProfileInput {
    pub id: Option<String>,
    pub name: String,
    pub environment: ProfileEnvironment,
    #[serde(flatten)]
    pub connection: ProfileConnection,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProfilesDocument {
    schema_version: u32,
    profiles: Vec<ConnectionProfile>,
}

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("failed to load connection profiles: {0}")]
    Load(String),
    #[error("failed to save connection profiles: {0}")]
    Save(String),
    #[error("invalid connection profile: {0}")]
    Invalid(String),
    #[error("connection profile not found")]
    NotFound,
    #[error("connection profile store lock poisoned")]
    Lock,
}

pub struct ConnectionProfileStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl ConnectionProfileStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join("profiles.json"),
            lock: Mutex::new(()),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, ()>, ProfileError> {
        self.lock.lock().map_err(|_| ProfileError::Lock)
    }

    pub fn list(&self) -> Result<Vec<ConnectionProfile>, ProfileError> {
        let _guard = self.lock()?;
        self.read()
    }

    pub fn upsert(&self, input: ConnectionProfileInput) -> Result<ConnectionProfile, ProfileError> {
        let _guard = self.lock()?;
        input.connection.validate()?;
        if let ProfileConnection::Ssh {
            host,
            port,
            trust_fingerprint_sha256: Some(fingerprint),
            ..
        } = &input.connection
        {
            let confirmed = confirmed_host_fingerprint(
                &self.path.with_file_name("known_hosts.json"),
                host,
                *port,
            )
            .map_err(|err| ProfileError::Invalid(err.to_string()))?;
            if confirmed.as_ref() != Some(fingerprint) {
                return Err(ProfileError::Invalid(
                    "only a fingerprint already confirmed in known_hosts may be saved".to_string(),
                ));
            }
        }
        if input.name.trim().is_empty() || input.id.as_ref().is_some_and(|id| id.trim().is_empty())
        {
            return Err(ProfileError::Invalid(
                "id and name must not be empty".to_string(),
            ));
        }
        let mut profiles = self.read()?;
        let now = now_ms()?;
        let id = match input.id {
            Some(id) => id,
            None => format!(
                "profile-{:x}-{:x}-{:x}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|err| ProfileError::Invalid(err.to_string()))?
                    .as_nanos(),
                std::process::id(),
                NEXT_PROFILE_ID.fetch_add(1, Ordering::Relaxed)
            ),
        };
        let previous = profiles.iter().position(|profile| profile.id == id);
        let profile = ConnectionProfile {
            id,
            name: input.name.trim().to_string(),
            environment: input.environment,
            created_at_ms: previous.map_or(now, |index| profiles[index].created_at_ms),
            updated_at_ms: previous.map_or(now, |index| now.max(profiles[index].updated_at_ms)),
            last_used_at_ms: previous.and_then(|index| profiles[index].last_used_at_ms),
            connection: input.connection,
        };
        match previous {
            Some(index) => profiles[index] = profile.clone(),
            None => profiles.push(profile.clone()),
        }
        self.write(&profiles)?;
        Ok(profile)
    }

    pub fn delete(&self, id: &str) -> Result<(), ProfileError> {
        let _guard = self.lock()?;
        let mut profiles = self.read()?;
        let index = profiles
            .iter()
            .position(|profile| profile.id == id)
            .ok_or(ProfileError::NotFound)?;
        profiles.remove(index);
        self.write(&profiles)
    }

    /// Record a user-initiated connection attempt, independently of connection success.
    pub fn touch(&self, id: &str) -> Result<ConnectionProfile, ProfileError> {
        let _guard = self.lock()?;
        let mut profiles = self.read()?;
        let profile = profiles
            .iter_mut()
            .find(|profile| profile.id == id)
            .ok_or(ProfileError::NotFound)?;
        let now = now_ms()?.max(profile.updated_at_ms);
        profile.last_used_at_ms = Some(now);
        profile.updated_at_ms = now;
        let result = profile.clone();
        self.write(&profiles)?;
        Ok(result)
    }

    fn read(&self) -> Result<Vec<ConnectionProfile>, ProfileError> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => return Err(ProfileError::Load(err.to_string())),
        };
        let document: ProfilesDocument =
            serde_json::from_slice(&bytes).map_err(|err| ProfileError::Load(err.to_string()))?;
        if document.schema_version != 1 {
            return Err(ProfileError::Load(format!(
                "unsupported schemaVersion {}; expected 1",
                document.schema_version
            )));
        }
        let mut ids = HashSet::new();
        for profile in &document.profiles {
            if profile.id.trim().is_empty()
                || profile.name.trim().is_empty()
                || !ids.insert(&profile.id)
                || profile.created_at_ms > profile.updated_at_ms
                || profile
                    .last_used_at_ms
                    .is_some_and(|last_used| last_used > profile.updated_at_ms)
            {
                return Err(ProfileError::Load("invalid profile metadata".to_string()));
            }
            profile
                .connection
                .validate()
                .map_err(|err| ProfileError::Load(err.to_string()))?;
        }
        Ok(document.profiles)
    }

    fn write(&self, profiles: &[ConnectionProfile]) -> Result<(), ProfileError> {
        let document = ProfilesDocument {
            schema_version: 1,
            profiles: profiles.to_vec(),
        };
        let bytes = serde_json::to_vec_pretty(&document)
            .map_err(|err| ProfileError::Save(err.to_string()))?;
        let parent = self
            .path
            .parent()
            .ok_or_else(|| ProfileError::Save("missing data directory".to_string()))?;
        fs::create_dir_all(parent).map_err(|err| ProfileError::Save(err.to_string()))?;
        let temporary = self.path.with_file_name("profiles.json.tmp");
        let result = (|| -> io::Result<()> {
            let mut file = File::create(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&temporary, &self.path)
        })();
        if let Err(err) = result {
            return match fs::remove_file(&temporary) {
                Ok(()) => Err(ProfileError::Save(err.to_string())),
                Err(cleanup) if cleanup.kind() == io::ErrorKind::NotFound => {
                    Err(ProfileError::Save(err.to_string()))
                }
                Err(cleanup) => Err(ProfileError::Save(format!(
                    "{err}; could not remove temporary file: {cleanup}"
                ))),
            };
        }
        Ok(())
    }
}

fn now_ms() -> Result<u64, ProfileError> {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| ProfileError::Invalid(err.to_string()))?;
    u64::try_from(elapsed.as_millis()).map_err(|err| ProfileError::Invalid(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::sync::Arc;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "iristty-profiles-test-{}-{}",
                std::process::id(),
                NEXT_PROFILE_ID.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            fs::write(
                path.join("known_hosts.json"),
                serde_json::to_vec(&json!({
                    "hosts": {
                        "console.example.test:22": {
                            "algorithm": "ssh-ed25519",
                            "fingerprintSha256": "SHA256:confirmed",
                            "addedUnixSec": 1
                        }
                    }
                }))
                .unwrap(),
            )
            .unwrap();
            Self(path)
        }

        fn store(&self) -> ConnectionProfileStore {
            ConnectionProfileStore::new(&self.0)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn ssh_input() -> Value {
        json!({
            "name": "SSH console", "environment": "production", "kind": "ssh",
            "host": "console.example.test", "port": 22, "username": "operator",
            "authKind": "privateKey", "privateKeyPath": "keys/id_ed25519",
            "trustFingerprintSha256": "SHA256:confirmed", "cols": 120, "rows": 32
        })
    }

    fn serial_input() -> Value {
        json!({
            "name": "Serial console", "environment": "development", "kind": "serial",
            "portName": "COM99", "baudRate": 9600, "dataBits": 8, "parity": "none",
            "stopBits": 1, "flowControl": "none"
        })
    }

    #[test]
    fn both_kinds_round_trip_with_schema_and_server_owned_metadata() {
        let fixture = Fixture::new();
        let store = fixture.store();
        assert!(store.list().unwrap().is_empty());
        let ssh = store
            .upsert(serde_json::from_value(ssh_input()).unwrap())
            .unwrap();
        let serial = store
            .upsert(serde_json::from_value(serial_input()).unwrap())
            .unwrap();
        let loaded = fixture.store().list().unwrap();
        assert_eq!(
            serde_json::to_value(&loaded).unwrap(),
            serde_json::to_value([&ssh, &serial]).unwrap()
        );
        let document: Value = serde_json::from_slice(&fs::read(&store.path).unwrap()).unwrap();
        assert_eq!(document["schemaVersion"], 1);
        assert_eq!(document["profiles"][0]["kind"], "ssh");
        assert_eq!(document["profiles"][1]["portName"], "COM99");
        assert!(ssh.created_at_ms > 0);
        assert!(ssh.last_used_at_ms.is_none());
    }

    #[test]
    fn secrets_and_client_timestamps_are_never_persisted() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let mut input = ssh_input();
        input["password"] = json!("password-sentinel");
        input["passphrase"] = json!("passphrase-sentinel");
        input["privateKey"] = json!("key-contents-sentinel");
        input["createdAtMs"] = json!(1);
        store
            .upsert(serde_json::from_value(input).unwrap())
            .unwrap();
        let text = fs::read_to_string(&store.path).unwrap();
        for excluded in [
            "\"password\":",
            "\"passphrase\":",
            "\"privateKey\":",
            "password-sentinel",
            "passphrase-sentinel",
            "key-contents-sentinel",
        ] {
            assert!(!text.contains(excluded));
        }
        assert!(store.list().unwrap()[0].created_at_ms > 1);
        assert!(text.contains("keys/id_ed25519"));
        assert!(text.contains("SHA256:confirmed"));
    }

    #[test]
    fn atomic_replace_preserves_previous_document_on_failure_and_recovers_stale_temp() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let original = store
            .upsert(serde_json::from_value(ssh_input()).unwrap())
            .unwrap();
        let previous = fs::read(&store.path).unwrap();
        let temporary = store.path.with_file_name("profiles.json.tmp");
        fs::create_dir(&temporary).unwrap();
        assert!(store
            .upsert(serde_json::from_value(serial_input()).unwrap())
            .is_err());
        assert_eq!(fs::read(&store.path).unwrap(), previous);
        fs::remove_dir(&temporary).unwrap();
        fs::write(&temporary, b"interrupted write").unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        let mut update = ssh_input();
        update["id"] = json!(original.id);
        update["name"] = json!("Updated console");
        let updated = store
            .upsert(serde_json::from_value(update).unwrap())
            .unwrap();
        assert_eq!(updated.created_at_ms, original.created_at_ms);
        assert_eq!(store.list().unwrap()[0].name, "Updated console");
        assert!(!temporary.exists());
    }

    #[test]
    fn invalid_or_future_documents_are_not_silently_overwritten() {
        let fixture = Fixture::new();
        let store = fixture.store();
        for bytes in [
            b"invalid JSON".as_slice(),
            br#"{"schemaVersion":2,"profiles":[]}"#,
        ] {
            fs::write(&store.path, bytes).unwrap();
            assert!(matches!(store.list(), Err(ProfileError::Load(_))));
            assert!(store
                .upsert(serde_json::from_value(ssh_input()).unwrap())
                .is_err());
            assert_eq!(fs::read(&store.path).unwrap(), bytes);
        }
    }

    #[test]
    fn unconfirmed_fingerprint_is_rejected_without_changing_saved_profiles() {
        let fixture = Fixture::new();
        let store = fixture.store();
        store
            .upsert(serde_json::from_value(ssh_input()).unwrap())
            .unwrap();
        let previous = fs::read(&store.path).unwrap();
        let mut input = ssh_input();
        input["trustFingerprintSha256"] = json!("SHA256:unconfirmed");
        assert!(matches!(
            store.upsert(serde_json::from_value(input).unwrap()),
            Err(ProfileError::Invalid(_))
        ));
        assert_eq!(fs::read(&store.path).unwrap(), previous);
    }

    #[test]
    fn concurrent_upserts_touch_and_delete_do_not_lose_other_profiles() {
        let fixture = Fixture::new();
        let store = Arc::new(fixture.store());
        let workers: Vec<_> = (0..8)
            .map(|_| {
                let store = Arc::clone(&store);
                std::thread::spawn(move || {
                    store
                        .upsert(serde_json::from_value(serial_input()).unwrap())
                        .unwrap()
                })
            })
            .collect();
        let saved: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        assert_eq!(store.list().unwrap().len(), 8);
        let touched = store.touch(&saved[0].id).unwrap();
        assert!(touched.last_used_at_ms.unwrap() >= saved[0].updated_at_ms);
        assert_eq!(touched.created_at_ms, saved[0].created_at_ms);
        store.delete(&saved[0].id).unwrap();
        assert_eq!(store.list().unwrap().len(), 7);
        assert!(matches!(
            store.touch(&saved[0].id),
            Err(ProfileError::NotFound)
        ));
        assert!(matches!(
            store.delete(&saved[0].id),
            Err(ProfileError::NotFound)
        ));
    }
}
