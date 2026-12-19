use crate::port_forward::{ForwardEvents, PortForwardManager, RemoteRoutes};
use crate::pty::TerminalDimensions;
use crate::session::{SessionTransport, TransportError};
use crate::sftp_manager::SftpManager;
use async_trait::async_trait;
use russh::client::{self, Config, Handle};
use russh::{ChannelMsg, Disconnect};
use russh_keys::key::{KeyPair, PublicKey};
use russh_keys::load_secret_key;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use zeroize::Zeroizing;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownHostEntry {
    pub algorithm: String,
    pub fingerprint_sha256: String,
    pub added_unix_sec: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct KnownHostsStore {
    hosts: BTreeMap<String, KnownHostEntry>,
}

impl KnownHostsStore {
    fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> Result<(), TransportError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| TransportError::Io(format!("failed to create data dir: {e}")))?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| TransportError::Io(format!("failed to serialize known_hosts: {e}")))?;
        std::fs::write(path, json)
            .map_err(|e| TransportError::Io(format!("failed to write known_hosts: {e}")))
    }
}

/// Read a previously confirmed host key without treating a corrupt trust store as empty.
pub fn confirmed_host_fingerprint(
    path: &Path,
    host: &str,
    port: u16,
) -> Result<Option<String>, TransportError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(TransportError::Io(format!(
                "failed to read known_hosts: {err}"
            )))
        }
    };
    let store: KnownHostsStore = serde_json::from_slice(&bytes)
        .map_err(|err| TransportError::Io(format!("failed to parse known_hosts: {err}")))?;
    Ok(store
        .hosts
        .get(&format!("{}:{port}", host.trim()))
        .map(|entry| entry.fingerprint_sha256.clone()))
}

pub enum SshAuthMethod {
    Password(Zeroizing<String>),
    PrivateKeyFile {
        key_path: PathBuf,
        passphrase: Option<Zeroizing<String>>,
    },
}

pub struct SshConnectRequest {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub environment: Option<String>,
    pub auth: SshAuthMethod,
    pub dims: TerminalDimensions,
    pub known_hosts_path: PathBuf,
    /// 初回確認モーダルでユーザーが明示承認したフィンガープリントのみ受け入れる
    pub trust_fingerprint_sha256: Option<String>,
}

#[derive(Debug)]
enum HostKeyVerifyState {
    Trusted,
    Untrusted {
        algorithm: String,
        fingerprint_sha256: String,
    },
    Mismatch {
        expected: String,
        actual: String,
    },
}

pub(crate) struct IrisSshHandler {
    host_port: String,
    known_hosts_path: PathBuf,
    trust_fingerprint: Option<String>,
    verify_result: Arc<Mutex<Option<HostKeyVerifyState>>>,
    remote_routes: Arc<RemoteRoutes>,
    stop: watch::Sender<bool>,
}

#[async_trait]
impl client::Handler for IrisSshHandler {
    type Error = russh::Error;

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        self.stop.send_replace(true);
        match reason {
            client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            client::DisconnectReason::Error(error) => Err(error),
        }
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        self.remote_routes
            .dispatch(channel, connected_address, connected_port)
            .await
    }

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> Result<bool, Self::Error> {
        let algorithm = server_public_key.name().to_string();
        let fingerprint = format!("SHA256:{}", server_public_key.fingerprint());
        let mut store = KnownHostsStore::load(&self.known_hosts_path);

        let decision = match store.hosts.get(&self.host_port) {
            Some(existing) => {
                if existing.fingerprint_sha256 == fingerprint {
                    HostKeyVerifyState::Trusted
                } else {
                    HostKeyVerifyState::Mismatch {
                        expected: existing.fingerprint_sha256.clone(),
                        actual: fingerprint,
                    }
                }
            }
            None => {
                if self.trust_fingerprint.as_deref() == Some(fingerprint.as_str()) {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    store.hosts.insert(
                        self.host_port.clone(),
                        KnownHostEntry {
                            algorithm: algorithm.clone(),
                            fingerprint_sha256: fingerprint.clone(),
                            added_unix_sec: now,
                        },
                    );
                    if store.save(&self.known_hosts_path).is_err() {
                        HostKeyVerifyState::Untrusted {
                            algorithm,
                            fingerprint_sha256: fingerprint,
                        }
                    } else {
                        HostKeyVerifyState::Trusted
                    }
                } else {
                    HostKeyVerifyState::Untrusted {
                        algorithm,
                        fingerprint_sha256: fingerprint,
                    }
                }
            }
        };

        let accepted = matches!(decision, HostKeyVerifyState::Trusted);
        if let Ok(mut slot) = self.verify_result.lock() {
            *slot = Some(decision);
        }
        Ok(accepted)
    }
}

enum SshCommand {
    Data(Vec<u8>),
    Resize(TerminalDimensions),
}

type ShutdownCompletion = Arc<(Mutex<Option<Result<(), String>>>, Condvar)>;

pub struct SshSessionHandle {
    host_label: String,
    environment: Option<String>,
    cmd_tx: Mutex<Option<mpsc::Sender<SshCommand>>>,
    stop: watch::Sender<bool>,
    completion: ShutdownCompletion,
    forwards: Arc<PortForwardManager>,
    sftp: Arc<SftpManager>,
}

impl SshSessionHandle {
    pub async fn connect_and_spawn<FOutput, FClosed>(
        req: SshConnectRequest,
        mut on_output: FOutput,
        on_closed: FClosed,
        forward_events: ForwardEvents,
    ) -> Result<Self, TransportError>
    where
        FOutput: FnMut(Vec<u8>) -> bool + Send + 'static,
        FClosed: FnOnce(Option<String>) + Send + 'static,
    {
        let host_port = format!("{}:{}", req.host.trim(), req.port);
        let verify_result = Arc::new(Mutex::new(None));
        let remote_routes = Arc::new(RemoteRoutes::new(forward_events));
        let (stop, mut stopped) = watch::channel(false);

        let config = Arc::new(Config {
            inactivity_timeout: Some(Duration::from_secs(3600)),
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 3,
            ..Default::default()
        });

        let handler = IrisSshHandler {
            host_port: host_port.clone(),
            known_hosts_path: req.known_hosts_path.clone(),
            trust_fingerprint: req.trust_fingerprint_sha256.clone(),
            verify_result: Arc::clone(&verify_result),
            remote_routes: Arc::clone(&remote_routes),
            stop: stop.clone(),
        };

        let connect_fut = client::connect(config, (req.host.as_str(), req.port), handler);
        let mut session: Handle<IrisSshHandler> =
            match tokio::time::timeout(Duration::from_secs(15), connect_fut).await {
                Ok(Ok(handle)) => handle,
                Ok(Err(err)) => {
                    if let Ok(mut guard) = verify_result.lock() {
                        if let Some(state) = guard.take() {
                            match state {
                                HostKeyVerifyState::Untrusted {
                                    algorithm,
                                    fingerprint_sha256,
                                } => {
                                    return Err(TransportError::HostKeyUntrusted {
                                        host_port,
                                        algorithm,
                                        fingerprint_sha256,
                                    });
                                }
                                HostKeyVerifyState::Mismatch { expected, actual } => {
                                    return Err(TransportError::HostKeyMismatch {
                                        host_port,
                                        expected,
                                        actual,
                                    });
                                }
                                HostKeyVerifyState::Trusted => {}
                            }
                        }
                    }
                    return Err(TransportError::Io(format!("SSH handshake failed: {err}")));
                }
                Err(_) => {
                    return Err(TransportError::Io(format!(
                        "connection timed out after 15s ({host_port})"
                    )));
                }
            };

        // 認証（Zeroizing によりスコープ終了時にパスワード/パスフレーズをメモリ消去）
        let authenticated = match req.auth {
            SshAuthMethod::Password(password) => session
                .authenticate_password(&req.username, password.as_str())
                .await
                .map_err(|e| TransportError::AuthFailed(e.to_string()))?,
            SshAuthMethod::PrivateKeyFile {
                key_path,
                passphrase,
            } => {
                let key_pair: KeyPair =
                    load_secret_key(&key_path, passphrase.as_ref().map(|p| p.as_str())).map_err(
                        |e| TransportError::AuthFailed(format!("failed to load key: {e}")),
                    )?;
                session
                    .authenticate_publickey(&req.username, Arc::new(key_pair))
                    .await
                    .map_err(|e| TransportError::AuthFailed(e.to_string()))?
            }
        };

        if !authenticated {
            let _ = session
                .disconnect(
                    Disconnect::AuthCancelledByUser,
                    "authentication rejected",
                    "en",
                )
                .await;
            return Err(TransportError::AuthFailed(
                "server rejected credentials".to_string(),
            ));
        }

        let mut channel = session
            .channel_open_session()
            .await
            .map_err(|e| TransportError::Io(format!("failed to open SSH channel: {e}")))?;

        channel
            .request_pty(
                false,
                "xterm-256color",
                u32::from(req.dims.cols),
                u32::from(req.dims.rows),
                0,
                0,
                &[],
            )
            .await
            .map_err(|e| TransportError::Io(format!("PTY allocation refused: {e}")))?;

        channel
            .request_shell(false)
            .await
            .map_err(|e| TransportError::Io(format!("shell request refused: {e}")))?;

        let (cmd_tx, mut cmd_rx) = mpsc::channel::<SshCommand>(256);
        let connection = Arc::new(AsyncMutex::new(session));
        let completion: ShutdownCompletion = Arc::new((Mutex::new(None), Condvar::new()));
        let worker_completion = Arc::clone(&completion);
        let forwards = Arc::new(PortForwardManager::new(
            Arc::clone(&connection),
            remote_routes,
            stop.clone(),
        ));
        let worker_forwards = Arc::clone(&forwards);
        let sftp = Arc::new(SftpManager::new(Arc::clone(&connection), stop.clone()));
        let worker_sftp = Arc::clone(&sftp);

        tokio::spawn(async move {
            let mut close_reason: Option<String> = None;

            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => break,
                    maybe_cmd = cmd_rx.recv() => {
                        match maybe_cmd {
                            Some(SshCommand::Data(bytes)) => {
                                let written = tokio::select! {
                                    biased;
                                    _ = stopped.changed() => break,
                                    result = channel.data(&bytes[..]) => result,
                                };
                                if let Err(e) = written {
                                    close_reason = Some(format!("SSH write error: {e}"));
                                    break;
                                }
                            }
                            Some(SshCommand::Resize(dims)) => {
                                let resized = tokio::select! {
                                    biased;
                                    _ = stopped.changed() => break,
                                    result = channel.window_change(u32::from(dims.cols), u32::from(dims.rows), 0, 0) => result,
                                };
                                if let Err(error) = resized {
                                    close_reason = Some(format!("SSH resize error: {error}"));
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    maybe_msg = channel.wait() => {
                        match maybe_msg {
                            Some(ChannelMsg::Data { ref data }) => {
                                if !on_output(data.to_vec()) {
                                    break;
                                }
                            }
                            Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                                if !on_output(data.to_vec()) {
                                    break;
                                }
                            }
                            Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }

            let mut shutdown_result = worker_forwards
                .shutdown()
                .await
                .map_err(|error| error.to_string());
            if let Err(error) = worker_sftp.shutdown().await {
                if shutdown_result.is_ok() {
                    shutdown_result = Err(error);
                }
            }
            let disconnected = tokio::time::timeout(Duration::from_secs(10), async {
                let mut session = connection.lock().await;
                if !session.is_closed() {
                    session
                        .disconnect(Disconnect::ByApplication, "session closed", "en")
                        .await?;
                }
                (&mut *session).await
            })
            .await;
            match disconnected {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    close_reason.get_or_insert_with(|| format!("SSH disconnect: {error}"));
                }
                Err(_) => {
                    shutdown_result = Err("timed out waiting for SSH disconnect".into());
                }
            }
            if let Err(error) = &shutdown_result {
                close_reason.get_or_insert_with(|| error.clone());
            }
            match worker_completion.0.lock() {
                Ok(mut result) => *result = Some(shutdown_result),
                Err(_) => {
                    close_reason = Some("SSH completion lock poisoned".into());
                }
            }
            worker_completion.1.notify_all();
            on_closed(close_reason);
        });

        Ok(Self {
            host_label: format!("{}@{}", req.username, host_port),
            environment: req.environment,
            cmd_tx: Mutex::new(Some(cmd_tx)),
            stop,
            completion,
            forwards,
            sftp,
        })
    }
}

impl SessionTransport for SshSessionHandle {
    fn host_label(&self) -> &str {
        &self.host_label
    }

    fn environment_tag(&self) -> Option<&str> {
        self.environment.as_deref()
    }

    fn write_bytes(&self, data: Vec<u8>) -> Result<(), TransportError> {
        let sender = {
            let guard = self
                .cmd_tx
                .lock()
                .map_err(|_| TransportError::Io("SSH command lock poisoned".to_string()))?;
            guard.as_ref().cloned().ok_or(TransportError::Closed)?
        };

        sender
            .try_send(SshCommand::Data(data))
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => {
                    TransportError::Io("SSH send buffer full; slow down paste".to_string())
                }
                mpsc::error::TrySendError::Closed(_) => TransportError::Closed,
            })
    }

    fn resize(&self, dims: TerminalDimensions) -> Result<(), TransportError> {
        let sender = {
            let guard = self
                .cmd_tx
                .lock()
                .map_err(|_| TransportError::Io("SSH command lock poisoned".to_string()))?;
            guard.as_ref().cloned().ok_or(TransportError::Closed)?
        };
        let _ = sender.try_send(SshCommand::Resize(dims));
        Ok(())
    }

    fn shutdown(&self) {
        self.stop.send_replace(true);
        if let Ok(mut guard) = self.cmd_tx.lock() {
            guard.take();
        }
    }

    fn shutdown_and_wait(&self) -> Result<(), TransportError> {
        self.shutdown();
        let result = self
            .completion
            .0
            .lock()
            .map_err(|_| TransportError::Io("SSH completion lock poisoned".into()))?;
        let (result, _) = self
            .completion
            .1
            .wait_timeout_while(result, Duration::from_secs(45), |result| result.is_none())
            .map_err(|_| TransportError::Io("SSH completion lock poisoned".into()))?;
        match result.as_ref() {
            Some(Ok(())) => Ok(()),
            Some(Err(error)) => Err(TransportError::Io(error.clone())),
            None => Err(TransportError::Io(
                "timed out waiting for SSH workers to stop".into(),
            )),
        }
    }

    fn port_forwards(&self) -> Option<Arc<PortForwardManager>> {
        Some(Arc::clone(&self.forwards))
    }

    fn sftp(&self) -> Option<Arc<SftpManager>> {
        Some(Arc::clone(&self.sftp))
    }
}

impl Drop for SshSessionHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}
