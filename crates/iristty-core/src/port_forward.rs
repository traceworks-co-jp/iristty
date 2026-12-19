use crate::ssh::IrisSshHandler;
use russh::{client, Channel};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{timeout, timeout_at, Instant};

const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTIONS: usize = 128;
static NEXT_RULE: AtomicU64 = AtomicU64::new(1);
type SshChannel = Channel<client::Msg>;
pub(crate) type SshConnection = Arc<AsyncMutex<client::Handle<IrisSshHandler>>>;
pub type ForwardEvents = Arc<dyn Fn(ForwardEvent) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ForwardKind {
    Local,
    Remote,
    Dynamic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ForwardConfig {
    pub kind: ForwardKind,
    pub bind_address: String,
    pub bind_port: u16,
    pub target_host: Option<String>,
    pub target_port: Option<u16>,
}

impl ForwardConfig {
    fn validate(&mut self) -> Result<(), ForwardError> {
        let address: IpAddr =
            self.bind_address.trim().parse().map_err(|_| {
                ForwardError::Invalid("bind address must be an IPv4 or IPv6 literal")
            })?;
        if self.kind != ForwardKind::Remote && !address.is_loopback() {
            return Err(ForwardError::Invalid(
                "local and dynamic binds must be loopback addresses",
            ));
        }
        self.bind_address = address.to_string();
        if self.kind == ForwardKind::Dynamic {
            if self.target_host.is_some() || self.target_port.is_some() {
                return Err(ForwardError::Invalid(
                    "SOCKS5 destinations come from the client",
                ));
            }
        } else {
            let host = self.target_host.as_deref().unwrap_or("").trim();
            if !valid_host(host) || self.target_port.unwrap_or(0) == 0 {
                return Err(ForwardError::Invalid(
                    "a destination host and nonzero port are required",
                ));
            }
            self.target_host = Some(host.to_string());
        }
        Ok(())
    }

    fn target(&self) -> Result<(&str, u16), ForwardError> {
        match (&self.target_host, self.target_port) {
            (Some(host), Some(port)) if port != 0 => Ok((host, port)),
            _ => Err(ForwardError::Invalid("missing destination")),
        }
    }
}

fn valid_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
        || (!host.is_empty()
            && host.len() <= 253
            && host
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_')))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ForwardStatus {
    Stopped,
    Running,
    Error,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwardRule {
    pub id: String,
    pub config: ForwardConfig,
    pub status: ForwardStatus,
    pub bound_port: Option<u16>,
    pub last_error: Option<String>,
}

pub enum ForwardAction {
    Started,
    Stopped,
    Error,
}

pub struct ForwardEvent {
    pub action: ForwardAction,
    pub rule_id: Option<String>,
    pub kind: ForwardKind,
    pub code: Option<&'static str>,
}

#[derive(Debug, Error)]
pub enum ForwardError {
    #[error("invalid port-forward rule: {0}")]
    Invalid(&'static str),
    #[error("SSH session is closing or closed")]
    Closed,
    #[error("port-forward rule not found")]
    Missing,
    #[error("stop the rule before deleting it")]
    Running,
    #[error("port-forward I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("SSH forwarding request failed: {0}")]
    Ssh(String),
    #[error("connection negotiation timed out")]
    Timeout,
    #[error("port-forward task failed: {0}")]
    Task(String),
    #[error("port-forward state lock poisoned")]
    Lock,
    #[error("SOCKS5 supports unauthenticated CONNECT only")]
    Socks,
    #[error("the rule already has 128 active connections")]
    Limit,
}

impl ForwardError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "INVALID_RULE",
            Self::Closed => "SESSION_CLOSED",
            Self::Missing => "RULE_NOT_FOUND",
            Self::Running => "RULE_RUNNING",
            Self::Io(_) => "IO_FAILED",
            Self::Ssh(_) => "SSH_REQUEST_FAILED",
            Self::Timeout => "NEGOTIATION_TIMEOUT",
            Self::Task(_) => "TASK_FAILED",
            Self::Lock => "STATE_LOCK_POISONED",
            Self::Socks => "SOCKS_REQUEST_REJECTED",
            Self::Limit => "CONNECTION_LIMIT",
        }
    }
}

#[derive(Clone)]
struct RemoteRoute {
    id: String,
    sender: mpsc::Sender<SshChannel>,
}

pub(crate) struct RemoteRoutes {
    routes: Mutex<BTreeMap<(String, u16), RemoteRoute>>,
    events: ForwardEvents,
}

impl RemoteRoutes {
    pub(crate) fn new(events: ForwardEvents) -> Self {
        Self {
            routes: Mutex::new(BTreeMap::new()),
            events,
        }
    }

    fn lookup(&self, address: &str, port: u32) -> Result<Option<RemoteRoute>, ForwardError> {
        let Ok(port) = u16::try_from(port) else {
            return Ok(None);
        };
        let routes = self.routes.lock().map_err(|_| ForwardError::Lock)?;
        let normalized = match address.parse::<IpAddr>() {
            Ok(address) => address.to_string(),
            Err(_) => address.to_string(),
        };
        if let Some(route) = routes.get(&(normalized, port)) {
            return Ok(Some(route.clone()));
        }
        // Servers can normalize the listen address (for example via GatewayPorts).
        // Never guess a destination when several requested binds share a port.
        let mut candidates = routes.iter().filter(|((_, bound), _)| *bound == port);
        match (candidates.next(), candidates.next()) {
            (Some((_, route)), None) => Ok(Some(route.clone())),
            _ => Ok(None),
        }
    }

    pub(crate) async fn dispatch(
        &self,
        channel: SshChannel,
        address: &str,
        port: u32,
    ) -> Result<(), russh::Error> {
        let (route, rejected) = match self.lookup(address, port) {
            Ok(route) => (route, "UNREQUESTED_REMOTE_CHANNEL"),
            Err(_) => (None, "STATE_LOCK_POISONED"),
        };
        let (channel, id, code) = if let Some(route) = route {
            match route.sender.try_send(channel) {
                Ok(()) => return Ok(()),
                Err(error) => (error.into_inner(), Some(route.id), "CONNECTION_LIMIT"),
            }
        } else {
            (channel, None, rejected)
        };
        (self.events)(ForwardEvent {
            action: ForwardAction::Error,
            rule_id: id,
            kind: ForwardKind::Remote,
            code: Some(code),
        });
        match timeout(NEGOTIATION_TIMEOUT, channel.close()).await {
            Ok(result) => result,
            Err(_) => Err(russh::Error::ConnectionTimeout),
        }
    }
}

#[derive(Clone)]
struct RuleContext {
    view: Arc<Mutex<ForwardRule>>,
    id: String,
    kind: ForwardKind,
    events: ForwardEvents,
}

impl RuleContext {
    fn event(&self, action: ForwardAction, code: Option<&'static str>) {
        (self.events)(ForwardEvent {
            action,
            rule_id: Some(self.id.clone()),
            kind: self.kind,
            code,
        });
    }

    fn error(&self, error: &ForwardError, fatal: bool) {
        match self.view.lock() {
            Ok(mut view) => {
                view.last_error = Some(error.to_string());
                if fatal {
                    view.status = ForwardStatus::Error;
                    view.bound_port = None;
                }
            }
            Err(_) => self.event(ForwardAction::Error, Some("STATE_LOCK_POISONED")),
        }
        self.event(ForwardAction::Error, Some(error.code()));
    }
}

struct RuleEntry {
    context: RuleContext,
    worker: Option<JoinHandle<()>>,
    cancel: Option<watch::Sender<bool>>,
    remote_bind: Option<(String, u16)>,
}

struct SshRequestGuard {
    stop: watch::Sender<bool>,
    events: ForwardEvents,
    rule_id: String,
    kind: ForwardKind,
    pending: bool,
}

impl SshRequestGuard {
    fn new(stop: watch::Sender<bool>, context: &RuleContext) -> Self {
        Self {
            stop,
            events: Arc::clone(&context.events),
            rule_id: context.id.clone(),
            kind: context.kind,
            pending: true,
        }
    }
}

impl Drop for SshRequestGuard {
    fn drop(&mut self) {
        if self.pending {
            (self.events)(ForwardEvent {
                action: ForwardAction::Error,
                rule_id: Some(self.rule_id.clone()),
                kind: self.kind,
                code: Some("SSH_REQUEST_INTERRUPTED"),
            });
            self.stop.send_replace(true);
        }
    }
}

#[derive(Default)]
struct ForwardState {
    rules: BTreeMap<String, RuleEntry>,
    closed: bool,
}

pub struct PortForwardManager {
    connection: SshConnection,
    routes: Arc<RemoteRoutes>,
    session_stop: watch::Sender<bool>,
    state: AsyncMutex<ForwardState>,
}

impl PortForwardManager {
    pub(crate) fn new(
        connection: SshConnection,
        routes: Arc<RemoteRoutes>,
        session_stop: watch::Sender<bool>,
    ) -> Self {
        Self {
            connection,
            routes,
            session_stop,
            state: AsyncMutex::new(ForwardState::default()),
        }
    }

    fn ensure_open(&self, state: &ForwardState) -> Result<(), ForwardError> {
        if state.closed || *self.session_stop.borrow() {
            Err(ForwardError::Closed)
        } else {
            Ok(())
        }
    }

    pub async fn list(&self) -> Result<Vec<ForwardRule>, ForwardError> {
        let state = self.state.lock().await;
        self.ensure_open(&state)?;
        state
            .rules
            .values()
            .map(|entry| {
                entry
                    .context
                    .view
                    .lock()
                    .map(|view| view.clone())
                    .map_err(|_| ForwardError::Lock)
            })
            .collect()
    }

    pub async fn add(&self, mut config: ForwardConfig) -> Result<ForwardRule, ForwardError> {
        config.validate()?;
        let mut state = self.state.lock().await;
        self.ensure_open(&state)?;
        let id = format!("forward-{}", NEXT_RULE.fetch_add(1, Ordering::Relaxed));
        let rule = ForwardRule {
            id: id.clone(),
            config,
            status: ForwardStatus::Stopped,
            bound_port: None,
            last_error: None,
        };
        let context = RuleContext {
            view: Arc::new(Mutex::new(rule.clone())),
            id: id.clone(),
            kind: rule.config.kind,
            events: Arc::clone(&self.routes.events),
        };
        state.rules.insert(
            id,
            RuleEntry {
                context,
                worker: None,
                cancel: None,
                remote_bind: None,
            },
        );
        Ok(rule)
    }

    pub async fn start(&self, id: &str) -> Result<ForwardRule, ForwardError> {
        let mut state = self.state.lock().await;
        self.ensure_open(&state)?;
        let entry = state.rules.get_mut(id).ok_or(ForwardError::Missing)?;
        let view = entry
            .context
            .view
            .lock()
            .map_err(|_| ForwardError::Lock)?
            .clone();
        if view.status == ForwardStatus::Running {
            return Ok(view);
        }
        stop_worker(entry).await?;
        let started = self.start_listener(&view.config, &entry.context).await;
        let (ingress, port) = match started {
            Ok(value) => value,
            Err(error) => {
                entry.context.error(&error, true);
                return Err(error);
            }
        };
        if view.config.kind == ForwardKind::Remote {
            entry.remote_bind = Some((view.config.bind_address.clone(), port));
        }
        let updated = {
            let mut view = entry.context.view.lock().map_err(|_| ForwardError::Lock)?;
            view.status = ForwardStatus::Running;
            view.bound_port = Some(port);
            view.last_error = None;
            view.clone()
        };
        let (cancel, _) = watch::channel(false);
        entry.cancel = Some(cancel.clone());
        entry.context.event(ForwardAction::Started, None);
        entry.worker = Some(tokio::spawn(run_listener(
            ingress,
            view.config,
            Arc::clone(&self.connection),
            entry.context.clone(),
            cancel,
            self.session_stop.clone(),
        )));
        Ok(updated)
    }

    async fn start_listener(
        &self,
        config: &ForwardConfig,
        context: &RuleContext,
    ) -> Result<(Ingress, u16), ForwardError> {
        if config.kind != ForwardKind::Remote {
            let address: IpAddr = config
                .bind_address
                .parse()
                .map_err(|_| ForwardError::Invalid("invalid bind address"))?;
            let listener = TcpListener::bind(SocketAddr::new(address, config.bind_port)).await?;
            let port = listener.local_addr()?.port();
            return Ok((Ingress::Local(listener), port));
        }
        let mut request = SshRequestGuard::new(self.session_stop.clone(), context);
        let response = timeout(NEGOTIATION_TIMEOUT, async {
            self.connection
                .lock()
                .await
                .tcpip_forward(config.bind_address.clone(), u32::from(config.bind_port))
                .await
        })
        .await;
        let allocated = match response {
            Ok(Ok(port)) => port,
            Ok(Err(russh::Error::RequestDenied)) => {
                request.pending = false;
                return Err(ForwardError::Ssh(
                    "server denied the remote listener".into(),
                ));
            }
            Ok(Err(error)) => return Err(ForwardError::Ssh(error.to_string())),
            Err(_) => {
                // A late reply could leave an unknown remote listener: fail closed.
                self.session_stop.send_replace(true);
                return Err(ForwardError::Timeout);
            }
        };
        let port = if config.bind_port == 0 {
            match u16::try_from(allocated) {
                Ok(port) if port != 0 => port,
                _ => {
                    self.session_stop.send_replace(true);
                    return Err(ForwardError::Ssh(
                        "server returned an invalid allocated port".into(),
                    ));
                }
            }
        } else {
            config.bind_port
        };
        let (sender, receiver) = mpsc::channel(MAX_CONNECTIONS);
        {
            let mut routes = self.routes.routes.lock().map_err(|_| ForwardError::Lock)?;
            let key = (config.bind_address.clone(), port);
            if routes.contains_key(&key) {
                return Err(ForwardError::Ssh(
                    "server returned an already registered bind".into(),
                ));
            }
            routes.insert(
                key,
                RemoteRoute {
                    id: context.id.clone(),
                    sender,
                },
            );
        }
        request.pending = false;
        Ok((Ingress::Remote(receiver), port))
    }

    pub async fn stop(&self, id: &str) -> Result<ForwardRule, ForwardError> {
        let mut state = self.state.lock().await;
        self.ensure_open(&state)?;
        let entry = state.rules.get_mut(id).ok_or(ForwardError::Missing)?;
        if let Some((address, port)) = &entry.remote_bind {
            let mut request = SshRequestGuard::new(self.session_stop.clone(), &entry.context);
            let response = timeout(NEGOTIATION_TIMEOUT, async {
                self.connection
                    .lock()
                    .await
                    .cancel_tcpip_forward(address.clone(), u32::from(*port))
                    .await
            })
            .await;
            let result = match response {
                Ok(Ok(())) => {
                    request.pending = false;
                    Ok(())
                }
                Ok(Err(russh::Error::RequestDenied)) => {
                    request.pending = false;
                    Err(ForwardError::Ssh(
                        "server denied listener cancellation".into(),
                    ))
                }
                Ok(Err(error)) => Err(ForwardError::Ssh(error.to_string())),
                Err(_) => {
                    self.session_stop.send_replace(true);
                    Err(ForwardError::Timeout)
                }
            };
            if let Err(error) = result {
                entry.context.error(&error, false);
                return Err(error);
            }
            self.routes
                .routes
                .lock()
                .map_err(|_| ForwardError::Lock)?
                .remove(&(address.clone(), *port));
            entry.remote_bind = None;
        }
        stop_worker(entry).await?;
        let mut view = entry.context.view.lock().map_err(|_| ForwardError::Lock)?;
        view.status = ForwardStatus::Stopped;
        view.bound_port = None;
        view.last_error = None;
        Ok(view.clone())
    }

    pub async fn delete(&self, id: &str) -> Result<(), ForwardError> {
        let mut state = self.state.lock().await;
        self.ensure_open(&state)?;
        let entry = state.rules.get(id).ok_or(ForwardError::Missing)?;
        if entry.worker.is_some() {
            return Err(ForwardError::Running);
        }
        state.rules.remove(id);
        Ok(())
    }

    pub(crate) async fn shutdown(&self) -> Result<(), ForwardError> {
        let mut state = self.state.lock().await;
        state.closed = true;
        let mut failure = None;
        match self.routes.routes.lock() {
            Ok(mut routes) => routes.clear(),
            Err(_) => failure = Some(ForwardError::Lock),
        }
        for entry in state.rules.values_mut() {
            // Disconnecting SSH releases remote listeners; do not wait for global replies.
            if let Err(error) = stop_worker(entry).await {
                entry.context.error(&error, true);
                failure = Some(error);
            }
        }
        state.rules.clear();
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

async fn stop_worker(entry: &mut RuleEntry) -> Result<(), ForwardError> {
    if let Some(cancel) = entry.cancel.take() {
        cancel.send_replace(true);
    }
    if let Some(worker) = entry.worker.take() {
        worker
            .await
            .map_err(|error| ForwardError::Task(error.to_string()))?;
    }
    Ok(())
}

enum Ingress {
    Local(TcpListener),
    Remote(mpsc::Receiver<SshChannel>),
}

enum Incoming {
    Local(TcpStream, SocketAddr),
    Remote(SshChannel),
}

impl Ingress {
    async fn accept(&mut self) -> Result<Incoming, ForwardError> {
        match self {
            Self::Local(listener) => {
                let (stream, peer) = listener.accept().await?;
                Ok(Incoming::Local(stream, peer))
            }
            Self::Remote(receiver) => receiver
                .recv()
                .await
                .map(Incoming::Remote)
                .ok_or(ForwardError::Closed),
        }
    }
}

async fn run_listener(
    mut ingress: Ingress,
    config: ForwardConfig,
    connection: SshConnection,
    context: RuleContext,
    cancel: watch::Sender<bool>,
    session_stop: watch::Sender<bool>,
) {
    let mut stop = cancel.subscribe();
    let mut tasks = JoinSet::new();
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            completed = tasks.join_next(), if !tasks.is_empty() => {
                report_connection(completed, &context, *stop.borrow());
            }
            accepted = ingress.accept() => match accepted {
                Ok(incoming) => {
                    if tasks.len() >= MAX_CONNECTIONS {
                        context.error(&ForwardError::Limit, false);
                        if let Incoming::Remote(channel) = incoming {
                            if let Err(error) = close_channel(&channel).await { context.error(&error, false); }
                        }
                    } else {
                        tasks.spawn(forward_connection(incoming, config.clone(), Arc::clone(&connection), stop.clone(), context.clone(), session_stop.clone()));
                    }
                }
                Err(error) => {
                    context.error(&error, true);
                    break;
                }
            }
        }
    }
    cancel.send_replace(true);
    if let Ingress::Remote(receiver) = &mut ingress {
        receiver.close();
        while let Ok(channel) = receiver.try_recv() {
            tasks.spawn(async move { close_channel(&channel).await });
        }
    }
    // Drop the bound socket before joining clients, allowing immediate rebind after stop.
    drop(ingress);
    while let Some(completed) = tasks.join_next().await {
        report_connection(Some(completed), &context, true);
    }
    context.event(ForwardAction::Stopped, None);
}

fn report_connection(
    completed: Option<Result<Result<(), ForwardError>, tokio::task::JoinError>>,
    context: &RuleContext,
    stopping: bool,
) {
    match completed {
        Some(Ok(Err(ForwardError::Closed))) if stopping => {}
        Some(Ok(Err(error))) => context.error(&error, false),
        Some(Err(error)) => context.error(&ForwardError::Task(error.to_string()), false),
        _ => {}
    }
}

async fn close_channel(channel: &SshChannel) -> Result<(), ForwardError> {
    timeout(NEGOTIATION_TIMEOUT, channel.close())
        .await
        .map_err(|_| ForwardError::Timeout)?
        .map_err(|error| ForwardError::Ssh(error.to_string()))
}

async fn forward_connection(
    incoming: Incoming,
    config: ForwardConfig,
    connection: SshConnection,
    mut stop: watch::Receiver<bool>,
    context: RuleContext,
    session_stop: watch::Sender<bool>,
) -> Result<(), ForwardError> {
    let deadline = Instant::now() + NEGOTIATION_TIMEOUT;
    if *stop.borrow() {
        if let Incoming::Remote(channel) = incoming {
            close_channel(&channel).await?;
        }
        return Err(ForwardError::Closed);
    }
    let (mut socket, mut channel) = match incoming {
        Incoming::Local(mut socket, peer) => {
            let (host, port) = if config.kind == ForwardKind::Dynamic {
                tokio::select! {
                    _ = stop.changed() => return Err(ForwardError::Closed),
                    result = timeout_at(deadline, socks_request(&mut socket)) =>
                        result.map_err(|_| ForwardError::Timeout)??,
                }
            } else {
                let (host, port) = config.target()?;
                (host.to_string(), port)
            };
            if *stop.borrow() {
                return Err(ForwardError::Closed);
            }
            let mut request = SshRequestGuard::new(session_stop, &context);
            request.pending = false;
            let result = timeout_at(deadline, async {
                let connection = connection.lock().await;
                request.pending = true;
                let result = connection
                    .channel_open_direct_tcpip(
                        host,
                        u32::from(port),
                        peer.ip().to_string(),
                        u32::from(peer.port()),
                    )
                    .await;
                request.pending = false;
                result
            })
            .await
            .map_err(|_| ForwardError::Timeout)
            .and_then(|result| result.map_err(|error| ForwardError::Ssh(error.to_string())));
            // russh cannot cancel an in-flight open; close SSH rather than orphan a late channel.
            drop(request);
            let channel = match result {
                Ok(channel) => channel,
                Err(error) => {
                    if config.kind == ForwardKind::Dynamic {
                        socks_reply(&mut socket, 1).await?;
                    }
                    return Err(error);
                }
            };
            if config.kind == ForwardKind::Dynamic {
                if let Err(error) = socks_reply(&mut socket, 0).await {
                    close_channel(&channel).await?;
                    return Err(error);
                }
            }
            (socket, channel)
        }
        Incoming::Remote(channel) => {
            let (host, port) = config.target()?;
            let connected = tokio::select! {
                _ = stop.changed() => Err(ForwardError::Closed),
                result = timeout_at(deadline, TcpStream::connect((host, port))) =>
                    result.map_err(|_| ForwardError::Timeout).and_then(|result| result.map_err(ForwardError::Io)),
            };
            match connected {
                Ok(socket) => (socket, channel),
                Err(error) => {
                    close_channel(&channel).await?;
                    return Err(error);
                }
            }
        }
    };
    let result = if *stop.borrow() {
        Err(ForwardError::Closed)
    } else {
        let mut writer = channel.make_writer();
        let mut reader = channel.make_reader();
        let (mut tcp_reader, mut tcp_writer) = socket.split();
        let copy = async {
            tokio::try_join!(
                async {
                    tokio::io::copy(&mut tcp_reader, &mut writer).await?;
                    writer.shutdown().await
                },
                async {
                    tokio::io::copy(&mut reader, &mut tcp_writer).await?;
                    tcp_writer.shutdown().await
                },
            )?;
            Ok::<(), std::io::Error>(())
        };
        tokio::select! {
            _ = stop.changed() => Err(ForwardError::Closed),
            result = copy => result.map_err(ForwardError::Io),
        }
    };
    close_channel(&channel).await?;
    result
}

async fn socks_reply(socket: &mut TcpStream, code: u8) -> Result<(), ForwardError> {
    socket.write_all(&[5, code, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    Ok(())
}

async fn socks_request(socket: &mut TcpStream) -> Result<(String, u16), ForwardError> {
    let mut greeting = [0; 2];
    socket.read_exact(&mut greeting).await?;
    let mut methods = vec![0; usize::from(greeting[1])];
    socket.read_exact(&mut methods).await?;
    if greeting[0] != 5 || !methods.contains(&0) {
        socket.write_all(&[5, 255]).await?;
        return Err(ForwardError::Socks);
    }
    socket.write_all(&[5, 0]).await?;
    let mut request = [0; 4];
    socket.read_exact(&mut request).await?;
    if request[0] != 5 || request[2] != 0 || request[1] != 1 {
        socks_reply(socket, if request[1] == 1 { 1 } else { 7 }).await?;
        return Err(ForwardError::Socks);
    }
    let host = match request[3] {
        1 => {
            let mut bytes = [0; 4];
            socket.read_exact(&mut bytes).await?;
            std::net::Ipv4Addr::from(bytes).to_string()
        }
        4 => {
            let mut bytes = [0; 16];
            socket.read_exact(&mut bytes).await?;
            std::net::Ipv6Addr::from(bytes).to_string()
        }
        3 => {
            let length = socket.read_u8().await?;
            let mut bytes = vec![0; usize::from(length)];
            socket.read_exact(&mut bytes).await?;
            match String::from_utf8(bytes) {
                Ok(host) if valid_host(&host) => host,
                _ => {
                    socks_reply(socket, 8).await?;
                    return Err(ForwardError::Socks);
                }
            }
        }
        _ => {
            socks_reply(socket, 8).await?;
            return Err(ForwardError::Socks);
        }
    };
    let port = socket.read_u16().await?;
    if port == 0 {
        socks_reply(socket, 1).await?;
        return Err(ForwardError::Socks);
    }
    Ok((host, port))
}

#[cfg(test)]
mod tests;
