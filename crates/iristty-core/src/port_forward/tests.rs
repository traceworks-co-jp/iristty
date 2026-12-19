use super::*;
use crate::pty::TerminalDimensions;
use crate::session::SessionTransport;
use crate::ssh::{SshAuthMethod, SshConnectRequest, SshSessionHandle};
use async_trait::async_trait;
use russh::{server, ChannelId};
use russh_keys::key::KeyPair;
use zeroize::Zeroizing;

#[derive(Default)]
struct TestServer {
    ready: Option<tokio::sync::oneshot::Sender<server::Handle>>,
    channels: Vec<Channel<server::Msg>>,
    tasks: JoinSet<()>,
    listeners: BTreeMap<u32, JoinHandle<()>>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        for task in self.listeners.values() {
            task.abort();
        }
    }
}

#[async_trait]
impl server::Handler for TestServer {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, _: &str) -> Result<server::Auth, Self::Error> {
        Ok(server::Auth::Accept)
    }

    async fn auth_succeeded(&mut self, session: &mut server::Session) -> Result<(), Self::Error> {
        if let Some(ready) = self.ready.take() {
            assert!(ready.send(session.handle()).is_ok());
        }
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<server::Msg>,
        _: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        self.channels.push(channel);
        Ok(true)
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel);
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        _: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        let host = if host == "late.test" {
            tokio::time::sleep(Duration::from_secs(11)).await;
            "127.0.0.1"
        } else {
            host
        };
        let Ok(mut socket) = TcpStream::connect((host, port as u16)).await else {
            return Ok(false);
        };
        self.tasks.spawn(async move {
            let mut stream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
        });
        Ok(true)
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        if address == "192.0.2.1" {
            return Ok(false);
        }
        let bind = if address == "192.0.2.2" {
            tokio::time::sleep(Duration::from_secs(11)).await;
            "127.0.0.1"
        } else {
            address
        };
        let listener = TcpListener::bind((bind, *port as u16)).await?;
        *port = u32::from(listener.local_addr()?.port());
        let allocated = *port;
        let address = address.to_string();
        let handle = session.handle();
        self.listeners.insert(
            allocated,
            tokio::spawn(async move {
                let mut clients = JoinSet::new();
                loop {
                    let (mut socket, peer) = listener.accept().await.unwrap();
                    let channel = handle
                        .channel_open_forwarded_tcpip(
                            address.clone(),
                            allocated,
                            peer.ip().to_string(),
                            u32::from(peer.port()),
                        )
                        .await
                        .unwrap();
                    clients.spawn(async move {
                        let mut stream = channel.into_stream();
                        let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
                    });
                }
            }),
        );
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        _: &str,
        port: u32,
        _: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        if let Some(task) = self.listeners.remove(&port) {
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

struct Fixture {
    ssh: Arc<SshSessionHandle>,
    server: JoinHandle<()>,
    known_hosts: std::path::PathBuf,
    events: Arc<Mutex<Vec<ForwardEvent>>>,
    server_stop: server::Handle,
    closed: tokio::sync::oneshot::Receiver<Option<String>>,
}

impl Fixture {
    async fn new() -> Self {
        let key = KeyPair::generate_ed25519();
        let fingerprint = format!("SHA256:{}", key.clone_public_key().unwrap().fingerprint());
        let config = Arc::new(server::Config {
            keys: vec![key],
            ..Default::default()
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (ready, server_ready) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let handler = TestServer {
                ready: Some(ready),
                channels: Vec::new(),
                tasks: JoinSet::new(),
                listeners: BTreeMap::new(),
            };
            let result = server::run_stream(config, socket, handler)
                .await
                .unwrap()
                .await;
            match result {
                Ok(()) => {}
                Err(russh::Error::IO(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::BrokenPipe
                    ) => {}
                Err(error) => panic!("test SSH server failed: {error}"),
            }
        });
        let known_hosts = std::env::temp_dir().join(format!(
            "iristty-forward-{}-{}.json",
            std::process::id(),
            NEXT_RULE.fetch_add(1, Ordering::Relaxed),
        ));
        let events = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::clone(&events);
        let (closed_tx, closed) = tokio::sync::oneshot::channel();
        let ssh = SshSessionHandle::connect_and_spawn(
            SshConnectRequest {
                host: "127.0.0.1".into(),
                port,
                username: "test".into(),
                environment: None,
                auth: SshAuthMethod::Password(Zeroizing::new("test".into())),
                dims: TerminalDimensions::default(),
                known_hosts_path: known_hosts.clone(),
                trust_fingerprint_sha256: Some(fingerprint),
            },
            |_| true,
            move |reason| {
                assert!(closed_tx.send(reason).is_ok());
            },
            Arc::new(move |event| output.lock().unwrap().push(event)),
        )
        .await
        .unwrap();
        Self {
            ssh: Arc::new(ssh),
            server,
            known_hosts,
            events,
            server_stop: server_ready.await.unwrap(),
            closed,
        }
    }

    async fn close(self) {
        let ssh = Arc::clone(&self.ssh);
        timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || ssh.shutdown_and_wait()),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        timeout(Duration::from_secs(5), self.server)
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(5), self.closed)
            .await
            .unwrap()
            .unwrap();
        std::fs::remove_file(self.known_hosts).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_disconnect_stops_forwarding_before_closed_notification() {
    let mut fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let rule = manager.add(config(ForwardKind::Dynamic, 0)).await.unwrap();
    let port = manager.start(&rule.id).await.unwrap().bound_port.unwrap();
    fixture
        .server_stop
        .disconnect(
            russh::Disconnect::ByApplication,
            "test disconnect".into(),
            "en".into(),
        )
        .await
        .unwrap();
    timeout(Duration::from_secs(5), &mut fixture.closed)
        .await
        .unwrap()
        .unwrap();
    let rebound = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    drop(rebound);
    assert!(matches!(manager.list().await, Err(ForwardError::Closed)));
    timeout(Duration::from_secs(5), fixture.server)
        .await
        .unwrap()
        .unwrap();
    std::fs::remove_file(fixture.known_hosts).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socks_connection_limit_is_128_and_stop_cancels_idle_negotiations() {
    let fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let rule = manager.add(config(ForwardKind::Dynamic, 0)).await.unwrap();
    let port = manager.start(&rule.id).await.unwrap().bound_port.unwrap();
    let mut clients = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        clients.push(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
    }
    let mut excess = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut byte = [0];
    let rejected = timeout(Duration::from_secs(2), excess.read(&mut byte))
        .await
        .unwrap();
    assert!(matches!(rejected, Ok(0) | Err(_)));
    assert!(fixture
        .events
        .lock()
        .unwrap()
        .iter()
        .any(|event| event.code == Some("CONNECTION_LIMIT")));
    timeout(Duration::from_secs(2), manager.stop(&rule.id))
        .await
        .unwrap()
        .unwrap();
    fixture.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn immediate_stop_cannot_lose_cancellation_before_listener_task_starts() {
    let fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let rule = manager.add(config(ForwardKind::Dynamic, 0)).await.unwrap();
    for _ in 0..8 {
        manager.start(&rule.id).await.unwrap();
        timeout(Duration::from_secs(2), manager.stop(&rule.id))
            .await
            .unwrap()
            .unwrap();
    }
    fixture.close().await;
}

fn config(kind: ForwardKind, target_port: u16) -> ForwardConfig {
    ForwardConfig {
        kind,
        bind_address: "127.0.0.1".into(),
        bind_port: 0,
        target_host: (kind != ForwardKind::Dynamic).then(|| "127.0.0.1".into()),
        target_port: (kind != ForwardKind::Dynamic).then_some(target_port),
    }
}

async fn echo_server() -> (u16, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let task = tokio::spawn(async move {
        let mut clients = JoinSet::new();
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            clients.spawn(async move {
                let (mut reader, mut writer) = socket.split();
                let _ = tokio::io::copy(&mut reader, &mut writer).await;
            });
        }
    });
    (port, task)
}

async fn exchange(mut socket: TcpStream) {
    socket.write_all(b"forwarded bytes").await.unwrap();
    socket.shutdown().await.unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(3), socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response, b"forwarded bytes");
}

#[test]
fn validates_bind_scope_and_destination_without_accepting_credentials() {
    let mut local = config(ForwardKind::Local, 80);
    for address in ["0.0.0.0", "192.0.2.1", "::", "localhost"] {
        local.bind_address = address.into();
        assert!(local.validate().is_err(), "{address}");
    }
    local.bind_address = "::1".into();
    local.validate().unwrap();
    local.target_host = Some("user:password@example.org/path".into());
    assert!(local.validate().is_err());
    let mut remote = config(ForwardKind::Remote, 80);
    remote.bind_address = "0.0.0.0".into();
    remote.validate().unwrap();
    let mut dynamic = config(ForwardKind::Dynamic, 0);
    dynamic.target_host = Some("ignored".into());
    assert!(dynamic.validate().is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_remote_and_socks_relay_half_closed_streams_and_release_listeners() {
    let fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let (target, echo) = echo_server().await;
    for kind in [
        ForwardKind::Local,
        ForwardKind::Remote,
        ForwardKind::Dynamic,
    ] {
        let rule = manager.add(config(kind, target)).await.unwrap();
        let active = manager.start(&rule.id).await.unwrap();
        let port = active.bound_port.unwrap();
        assert_eq!(
            manager.start(&rule.id).await.unwrap().bound_port,
            Some(port)
        );
        let mut socket = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        if kind == ForwardKind::Dynamic {
            socket.write_all(&[5, 1, 0]).await.unwrap();
            let mut method = [0; 2];
            socket.read_exact(&mut method).await.unwrap();
            assert_eq!(method, [5, 0]);
            let mut request = vec![5, 1, 0, 3, 9];
            request.extend_from_slice(b"localhost");
            request.extend_from_slice(&target.to_be_bytes());
            socket.write_all(&request).await.unwrap();
            let mut reply = [0; 10];
            socket.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply[1], 0);
        }
        exchange(socket).await;
        assert!(manager.delete(&rule.id).await.is_err());
        manager.stop(&rule.id).await.unwrap();
        let rebound = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        drop(rebound);
        manager.delete(&rule.id).await.unwrap();
    }
    let events = fixture.events.lock().unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.action, ForwardAction::Started))
            .count(),
        3
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.action, ForwardAction::Stopped))
            .count(),
        3
    );
    drop(events);
    assert!(manager.list().await.unwrap().is_empty());
    echo.abort();
    assert!(echo.await.unwrap_err().is_cancelled());
    fixture.close().await;
    assert!(matches!(
        manager.add(config(ForwardKind::Dynamic, 0)).await,
        Err(ForwardError::Closed)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_stops_active_and_unnegotiated_clients_before_completion() {
    let fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let (target, echo) = echo_server().await;
    let mut ports = Vec::new();
    let mut clients = Vec::new();
    for kind in [
        ForwardKind::Local,
        ForwardKind::Remote,
        ForwardKind::Dynamic,
    ] {
        let rule = manager.add(config(kind, target)).await.unwrap();
        let port = manager.start(&rule.id).await.unwrap().bound_port.unwrap();
        clients.push(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        ports.push(port);
    }
    fixture
        .ssh
        .write_bytes(vec![b'x'; 8 * 1024 * 1024])
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    fixture.close().await;
    for mut socket in clients {
        let mut byte = [0];
        let result = timeout(Duration::from_secs(2), socket.read(&mut byte))
            .await
            .unwrap();
        assert!(matches!(result, Ok(0) | Err(_)));
    }
    for port in ports {
        let rebound = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        drop(rebound);
    }
    echo.abort();
    assert!(echo.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn socks_rejects_auth_udp_and_unknown_address_types() {
    for (greeting, request, expected) in [
        (vec![5, 1, 2], vec![], vec![5, 255]),
        (
            vec![5, 1, 0],
            vec![5, 3, 0, 1],
            vec![5, 7, 0, 1, 0, 0, 0, 0, 0, 0],
        ),
        (
            vec![5, 1, 0],
            vec![5, 1, 0, 9],
            vec![5, 8, 0, 1, 0, 0, 0, 0, 0, 0],
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        let server = tokio::spawn(async move { socks_request(&mut socket).await });
        client.write_all(&greeting).await.unwrap();
        if !request.is_empty() {
            let mut reply = [0; 2];
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(reply, [5, 0]);
            client.write_all(&request).await.unwrap();
        }
        let mut reply = vec![0; expected.len()];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, expected);
        assert!(matches!(server.await.unwrap(), Err(ForwardError::Socks)));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bind_conflicts_and_remote_denial_are_retryable_without_false_running_state() {
    let fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut local = config(ForwardKind::Local, 80);
    local.bind_port = occupied.local_addr().unwrap().port();
    let rule = manager.add(local).await.unwrap();
    assert!(manager.start(&rule.id).await.is_err());
    assert_eq!(
        manager.list().await.unwrap()[0].status,
        ForwardStatus::Error
    );
    drop(occupied);
    assert_eq!(
        manager.start(&rule.id).await.unwrap().status,
        ForwardStatus::Running
    );
    manager.stop(&rule.id).await.unwrap();
    let mut remote = config(ForwardKind::Remote, 80);
    remote.bind_address = "192.0.2.1".into();
    let rule = manager.add(remote).await.unwrap();
    assert!(manager.start(&rule.id).await.is_err());
    assert!(!*manager.session_stop.borrow());
    fixture.close().await;
}

#[test]
fn remote_routes_allow_server_normalization_but_reject_ambiguous_destinations() {
    let routes = RemoteRoutes::new(Arc::new(|_| {}));
    let (sender, _receiver) = mpsc::channel(1);
    routes.routes.lock().unwrap().insert(
        ("127.0.0.1".into(), 9000),
        RemoteRoute {
            id: "first".into(),
            sender: sender.clone(),
        },
    );
    assert_eq!(
        routes.lookup("localhost", 9000).unwrap().unwrap().id,
        "first"
    );
    assert!(routes.lookup("localhost", 9001).unwrap().is_none());
    routes.routes.lock().unwrap().insert(
        ("::1".into(), 9000),
        RemoteRoute {
            id: "second".into(),
            sender,
        },
    );
    assert!(routes.lookup("localhost", 9000).unwrap().is_none());
    assert_eq!(
        routes.lookup("0:0:0:0:0:0:0:1", 9000).unwrap().unwrap().id,
        "second"
    );
}

#[tokio::test]
async fn socks_parses_ipv4_ipv6_and_preserves_pipelined_application_bytes() {
    for (address, host) in [
        (vec![1, 127, 0, 0, 1], "127.0.0.1"),
        (
            [vec![4], std::net::Ipv6Addr::LOCALHOST.octets().to_vec()].concat(),
            "::1",
        ),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut socket, _) = listener.accept().await.unwrap();
        let parser = tokio::spawn(async move {
            let destination = socks_request(&mut socket).await.unwrap();
            let mut payload = [0; 7];
            socket.read_exact(&mut payload).await.unwrap();
            (destination, payload)
        });
        let mut wire = vec![5, 1, 0, 5, 1, 0];
        wire.extend(address);
        wire.extend(443u16.to_be_bytes());
        wire.extend(b"payload");
        client.write_all(&wire).await.unwrap();
        let ((actual_host, port), payload) = parser.await.unwrap();
        assert_eq!((actual_host.as_str(), port), (host, 443));
        assert_eq!(&payload, b"payload");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_open_timeout_disconnects_ssh_and_cannot_leave_a_late_channel() {
    let fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_port = destination.local_addr().unwrap().port();
    let peer_closed = tokio::spawn(async move {
        let (mut peer, _) = destination.accept().await.unwrap();
        let mut byte = [0];
        let result = peer.read(&mut byte).await;
        assert!(matches!(result, Ok(0) | Err(_)));
    });
    let mut local = config(ForwardKind::Local, target_port);
    local.target_host = Some("late.test".into());
    let rule = manager.add(local).await.unwrap();
    let port = manager.start(&rule.id).await.unwrap().bound_port.unwrap();
    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let started = Instant::now();
    let mut byte = [0];
    let result = timeout(Duration::from_secs(15), client.read(&mut byte))
        .await
        .unwrap();
    assert!(matches!(result, Ok(0) | Err(_)));
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(matches!(manager.list().await, Err(ForwardError::Closed)));
    fixture.close().await;
    timeout(Duration::from_secs(5), peer_closed)
        .await
        .unwrap()
        .unwrap();
    let rebound = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    drop(rebound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_timeout_disconnects_ssh_and_cannot_leave_a_late_listener() {
    let fixture = Fixture::new().await;
    let manager = fixture.ssh.port_forwards().unwrap();
    let reservation = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = reservation.local_addr().unwrap().port();
    drop(reservation);
    let mut remote = config(ForwardKind::Remote, 80);
    remote.bind_address = "192.0.2.2".into();
    remote.bind_port = port;
    let rule = manager.add(remote).await.unwrap();
    let started = Instant::now();
    assert!(matches!(
        manager.start(&rule.id).await,
        Err(ForwardError::Timeout)
    ));
    assert!(started.elapsed() >= Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(15));
    assert!(matches!(manager.list().await, Err(ForwardError::Closed)));
    fixture.close().await;
    let rebound = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
    drop(rebound);
}
