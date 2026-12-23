//! Runs one device: feeds its module, and carries out the module's actions.
//!
//! This is the only code in the core that touches sockets and clocks for a
//! device. Everything protocol-specific is in the module.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::value::Value;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::catalog::{ParamSpec, Params};
use crate::events::{Event, EventQueue};
use crate::http::HttpClients;
use crate::module::{
    Action, Bind, CommandError, CommandId, CommandResult, Connection, Cx, HttpResponse, Key, Level,
    Module, RequestId, SettingsUpdate, SseInput, TcpInput, WsInput,
};
use crate::udp::{Buffers, SharedUdp, RECV_BUFFER, SEND_BUFFER};
use crate::SettingsError;

pub type DeviceId = u64;

/// A module that never completes a command is a module bug, not a slow device;
/// modules enforce their own protocol timeouts well inside this.
const COMMAND_SAFETY_TIMEOUT: Duration = Duration::from_secs(30);

/// How long closing a session waits for its last messages to be written.
const FLUSH: Duration = Duration::from_secs(1);

/// Alive events are rate-limited so a device streaming telemetry does not flood
/// consumers with liveness.
const ALIVE_EVERY: Duration = Duration::from_secs(1);

pub(crate) enum SessionMsg {
    Command {
        name: String,
        params: Params,
        reply: oneshot::Sender<CommandResult>,
    },
    Close {
        done: oneshot::Sender<()>,
    },
    /// Merge these settings into the device's (`Core::update_settings`).
    Settings {
        settings: Params,
        reply: oneshot::Sender<Result<(), SettingsError>>,
    },
    /// Drop every connection and open them afresh (`Core::reconnect`).
    Reconnect {
        done: oneshot::Sender<()>,
    },
}

/// Builds a device's module from its settings.
pub(crate) type Build = Box<dyn Fn(Params) -> Result<Box<dyn Module>, String> + Send>;

/// What a session needs to take new settings: the spec's declarations, the
/// device's current settings (written here only), and how to build its
/// module afresh from new ones.
pub(crate) struct Reconfigure {
    pub(crate) declared: std::collections::BTreeMap<String, ParamSpec>,
    pub(crate) settings: Params,
    pub(crate) build: Build,
}

pub(crate) enum Inbound {
    Datagram {
        socket: Key,
        from: SocketAddr,
        data: Vec<u8>,
    },
    SocketError {
        socket: Key,
        message: String,
    },
    Http {
        /// The module the request was made for: a reply to one replaced
        /// by new settings is not its successor's.
        epoch: u64,
        id: RequestId,
        result: Result<HttpResponse, String>,
    },
    Sse {
        stream: Key,
        generation: u64,
        input: SseInput,
    },
    Tcp {
        socket: Key,
        generation: u64,
        input: TcpInput,
    },
    Ws {
        socket: Key,
        generation: u64,
        input: WsInput,
    },
    /// A file this session writes was closed, or failed.
    File {
        file: Key,
        generation: u64,
        input: crate::module::FileInput,
    },
    /// An ICMP echo request the module sent was answered or gave up.
    Echo {
        key: Key,
        generation: u64,
        result: crate::module::EchoResult,
    },
    /// A task the module handed off finished.
    Computed {
        key: Key,
        generation: u64,
        result: Result<Vec<u8>, String>,
    },
    /// A connection the device opened to a port this session listens on.
    Accepted {
        socket: Key,
        stream: tokio::net::TcpStream,
    },
    /// A connection any peer opened to a port this session serves.
    Client {
        socket: Key,
        peer: SocketAddr,
        stream: tokio::net::TcpStream,
    },
}

/// Connections one `TcpServe` port holds at once; more are closed on arrival,
/// so a misbehaving peer cannot exhaust descriptors.
const MAX_CLIENTS: usize = 64;

/// A port served by `TcpServe` and the connections accepted on it.
struct Server {
    task: JoinHandle<()>,
    clients: HashMap<SocketAddr, crate::tcp::Connection>,
}

/// What every session shares.
pub(crate) struct Services {
    pub(crate) events: Arc<EventQueue>,
    /// Local address every UDP socket binds to.
    pub(crate) bind_address: IpAddr,
    pub(crate) shared_udp: SharedUdp,
    pub(crate) shared_tcp: crate::tcp_listen::SharedTcp,
    pub(crate) http: HttpClients,
    /// Frames of every device's streams, outside the event queue.
    pub(crate) streams: Arc<crate::streams::Streams>,
    #[cfg(any(feature = "generic-midi", feature = "midi-show-control"))]
    pub(crate) advertiser: crate::advertise::Advertiser,
}

/// What any consumer can read about a device without asking it.
///
/// `state` is the last known state and is kept across disconnections, so a
/// consumer can still show a device's configuration while it is offline.
/// Whether it is current is `connection`'s answer, not the state's.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DeviceSnapshot {
    pub connection: Connection,
    pub state: Value,
    /// The device's most recent request-to-reply time in milliseconds, where
    /// its protocol answers requests; absent until one has been measured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
}

enum Socket {
    Own {
        socket: Arc<UdpSocket>,
        reader: JoinHandle<()>,
        /// Bound with `Bind::Network`: may join multicast groups, and a
        /// send that fails is logged, not the socket's end.
        network: bool,
    },
    Shared {
        port: u16,
    },
}

struct Pending {
    reply: oneshot::Sender<CommandResult>,
    deadline: Instant,
}

struct Stream {
    generation: u64,
    task: JoinHandle<()>,
}

pub(crate) struct Session {
    device: DeviceId,
    host: IpAddr,
    module: Box<dyn Module>,
    started: Instant,
    timers: HashMap<Key, Instant>,
    sockets: HashMap<Key, Socket>,
    #[cfg(any(feature = "generic-midi", feature = "midi-show-control"))]
    advertised: HashMap<Key, crate::advertise::Advertised>,
    streams: HashMap<Key, Stream>,
    tcp: HashMap<Key, crate::tcp::Connection>,
    /// SSH sessions shared by this device's tunneled streams.
    ssh: crate::ssh::Sessions,
    /// Files being written, by key.
    files: HashMap<Key, crate::files::Writer>,
    /// Files being read, by key, with the generation of the read.
    reads: HashMap<Key, u64>,
    /// Host files being sent over a connection, by file key, with their
    /// generation.
    sends: HashMap<Key, u64>,
    /// Tasks running off the session, by key, with their generation.
    computes: HashMap<Key, u64>,
    /// ICMP echo requests waiting for their reply, by key, with their
    /// generation.
    echoes: HashMap<Key, u64>,
    ws: HashMap<Key, crate::ws::Connection>,
    /// TCP ports this session listens on, by key.
    listening: HashMap<Key, u16>,
    /// TCP ports this session serves to any peer, by key.
    servers: HashMap<Key, Server>,
    next_generation: u64,
    pending: HashMap<CommandId, Pending>,
    next_command: CommandId,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound_rx: mpsc::Receiver<Inbound>,
    services: Arc<Services>,
    snapshot: Arc<Mutex<DeviceSnapshot>>,
    last_alive: Option<Instant>,
    /// Fires when one of this device's streams gains its first watcher or
    /// loses its last.
    stream_wake: Arc<tokio::sync::Notify>,
    /// Streams the module has been told are watched.
    watched: Vec<String>,
    /// How to take new settings; absent, they are refused.
    reconfigure: Option<Reconfigure>,
    /// Counts modules this session has run, for [`Inbound::Http`].
    epoch: u64,
}

impl Session {
    pub(crate) fn new(
        device: DeviceId,
        host: IpAddr,
        module: Box<dyn Module>,
        services: Arc<Services>,
        snapshot: Arc<Mutex<DeviceSnapshot>>,
    ) -> Session {
        let (inbound_tx, inbound_rx) = mpsc::channel(4096);
        let stream_wake = services.streams.add_device(device);
        Session {
            device,
            host,
            module,
            started: Instant::now(),
            timers: HashMap::new(),
            sockets: HashMap::new(),
            #[cfg(any(feature = "generic-midi", feature = "midi-show-control"))]
            advertised: HashMap::new(),
            streams: HashMap::new(),
            tcp: HashMap::new(),
            ssh: crate::ssh::Sessions::default(),
            files: HashMap::new(),
            reads: HashMap::new(),
            sends: HashMap::new(),
            computes: HashMap::new(),
            echoes: HashMap::new(),
            ws: HashMap::new(),
            listening: HashMap::new(),
            servers: HashMap::new(),
            next_generation: 1,
            pending: HashMap::new(),
            next_command: 1,
            inbound_tx,
            inbound_rx,
            services,
            snapshot,
            last_alive: None,
            stream_wake,
            watched: Vec::new(),
            reconfigure: None,
            epoch: 0,
        }
    }

    /// Let the session take new settings.
    pub(crate) fn reconfigurable(mut self, reconfigure: Reconfigure) -> Session {
        self.reconfigure = Some(reconfigure);
        self
    }

    fn cx(&self) -> Cx {
        let unix_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        Cx::at_nanos(self.started.elapsed().as_millis() as u64, unix_ns)
    }

    /// Merge `delta` into the settings, validate them, and hand them to the
    /// module, or restart it with them.
    async fn update_settings(&mut self, delta: Params) -> Result<(), SettingsError> {
        let invalid = |message: String| SettingsError::InvalidSettings { message };
        let fixed = || invalid("this device's settings cannot be changed".into());
        let Some(reconfigure) = self.reconfigure.as_ref() else {
            return Err(fixed());
        };
        let mut merged = reconfigure.settings.clone();
        merged.extend(delta);
        let settings = crate::catalog::validate(&reconfigure.declared, &merged).map_err(invalid)?;
        let mut cx = self.cx();
        let update = self.module.update_settings(&mut cx, &settings);
        if update == SettingsUpdate::Applied {
            // Credentials the module reports from here on merge onto these.
            if let Some(r) = self.reconfigure.as_mut() {
                r.settings = settings.clone();
            }
        }
        self.apply(cx.take()).await;
        match update {
            SettingsUpdate::Applied => Ok(()),
            SettingsUpdate::Rejected(message) => Err(invalid(message)),
            SettingsUpdate::Restart => {
                let built = self
                    .reconfigure
                    .as_ref()
                    .map(|r| (r.build)(settings.clone()));
                match built {
                    Some(Ok(module)) => {
                        if let Some(r) = self.reconfigure.as_mut() {
                            r.settings = settings;
                        }
                        self.restart(module, "the device's settings changed; it is reconnecting")
                            .await;
                        Ok(())
                    }
                    Some(Err(message)) => Err(invalid(message)),
                    None => Err(fixed()),
                }
            }
        }
    }

    /// Replace the module: stop the old one as on closing, then start the
    /// new one under the same device, state and stream watchers. Commands in
    /// flight fail with `transport` and `reason`.
    async fn restart(&mut self, module: Box<dyn Module>, reason: &str) {
        self.teardown(CommandError::Transport {
            message: reason.into(),
        })
        .await;
        self.timers.clear();
        // What is queued came from the old module's sockets and files.
        while self.inbound_rx.try_recv().is_ok() {}
        self.epoch += 1;
        self.module = module;
        self.watched.clear();
        let mut cx = self.cx();
        self.module.start(&mut cx);
        self.apply(cx.take()).await;
        self.sync_watched().await;
    }

    /// Start again from the device's current settings, on fresh sockets and
    /// without waiting out a retry delay: for a host whose network changed or
    /// whose app came back from the background, where connections may be
    /// dead without either end having noticed.
    async fn reconnect(&mut self) {
        let mut cx = self.cx();
        if self.module.reconnect(&mut cx) {
            self.apply(cx.take()).await;
            return;
        }
        let built = self
            .reconfigure
            .as_ref()
            .map(|r| (r.build)(r.settings.clone()));
        if let Some(Ok(module)) = built {
            self.restart(module, "the device is reconnecting").await;
        }
    }

    pub(crate) async fn run(mut self, mut messages: mpsc::Receiver<SessionMsg>) {
        let mut cx = self.cx();
        self.module.start(&mut cx);
        self.apply(cx.take()).await;

        loop {
            let wake = self.next_wake();
            tokio::select! {
                msg = messages.recv() => match msg {
                    Some(SessionMsg::Command { name, params, reply }) => {
                        let id = self.next_command;
                        self.next_command += 1;
                        self.pending.insert(id, Pending {
                            reply,
                            deadline: Instant::now() + COMMAND_SAFETY_TIMEOUT,
                        });
                        let mut cx = self.cx();
                        self.module.command(&mut cx, id, &name, &params);
                        self.apply(cx.take()).await;
                    }
                    Some(SessionMsg::Settings { settings, reply }) => {
                        let result = self.update_settings(settings).await;
                        let _ = reply.send(result);
                    }
                    Some(SessionMsg::Reconnect { done }) => {
                        self.reconnect().await;
                        let _ = done.send(());
                    }
                    Some(SessionMsg::Close { done }) => {
                        self.shutdown().await;
                        let _ = done.send(());
                        return;
                    }
                    None => {
                        self.shutdown().await;
                        return;
                    }
                },
                Some(inbound) = self.inbound_rx.recv() => {
                    let mut cx = self.cx();
                    match inbound {
                        Inbound::Datagram { socket, from, data } => {
                            self.module.datagram(&mut cx, socket, from, &data);
                        }
                        Inbound::SocketError { socket, message } => {
                            self.drop_socket(socket);
                            self.module.socket_error(&mut cx, socket, &message);
                        }
                        Inbound::Http { epoch, id, result } => {
                            if epoch != self.epoch {
                                continue;
                            }
                            self.module.http_response(&mut cx, id, result);
                        }
                        Inbound::Sse { stream, generation, input } => {
                            // Inputs from a stream since replaced or closed are
                            // not this stream's.
                            let current = self.streams.get(stream).map(|s| s.generation);
                            if current != Some(generation) {
                                continue;
                            }
                            if matches!(input, SseInput::Closed { .. }) {
                                self.streams.remove(stream);
                            }
                            self.module.sse(&mut cx, stream, input);
                        }
                        Inbound::Tcp { socket, generation, input } => {
                            let current = self.tcp.get(socket).map(|c| c.generation);
                            if current != Some(generation) {
                                // One of the connections a served port holds?
                                let Some(server) = self.servers.get_mut(socket) else {
                                    continue;
                                };
                                let Some(peer) = server
                                    .clients
                                    .iter()
                                    .find(|(_, c)| c.generation == generation)
                                    .map(|(peer, _)| *peer)
                                else {
                                    continue;
                                };
                                if matches!(input, TcpInput::Closed { .. }) {
                                    server.clients.remove(&peer);
                                }
                                self.module.tcp_client(&mut cx, socket, peer, input);
                                self.apply(cx.take()).await;
                                continue;
                            }
                            if matches!(input, TcpInput::Closed { .. }) {
                                self.tcp.remove(socket);
                            }
                            self.module.tcp(&mut cx, socket, input);
                        }
                        Inbound::File { file, generation, input } => {
                            if self.reads.get(file) == Some(&generation) {
                                self.reads.remove(file);
                            } else if self.sends.get(file) == Some(&generation) {
                                // Opened and Progress are followed by Closed or Failed.
                                if !matches!(
                                    input,
                                    crate::module::FileInput::Opened { .. }
                                        | crate::module::FileInput::Progress { .. }
                                ) {
                                    self.sends.remove(file);
                                }
                            } else if self.files.get(file).map(|w| w.generation) == Some(generation) {
                                // Opened is followed by Closed or Failed.
                                if !matches!(input, crate::module::FileInput::Opened { .. }) {
                                    self.files.remove(file);
                                }
                            } else {
                                continue;
                            }
                            self.module.file(&mut cx, file, input);
                        }
                        Inbound::Echo { key, generation, result } => {
                            if self.echoes.get(key) != Some(&generation) {
                                continue;
                            }
                            self.echoes.remove(key);
                            self.module.icmp(&mut cx, key, result);
                        }
                        Inbound::Computed { key, generation, result } => {
                            if self.computes.get(key) != Some(&generation) {
                                continue;
                            }
                            self.computes.remove(key);
                            self.module.computed(&mut cx, key, result);
                        }
                        Inbound::Accepted { socket, stream } => {
                            // The newest connection from the device replaces
                            // any before it.
                            self.close_tcp(socket);
                            let generation = self.next_generation;
                            self.next_generation += 1;
                            let connection = crate::tcp::adopt(
                                socket,
                                generation,
                                stream,
                                self.inbound_tx.clone(),
                            );
                            self.tcp.insert(socket, connection);
                        }
                        Inbound::Client { socket, peer, stream } => {
                            let generation = self.next_generation;
                            let Some(server) = self.servers.get_mut(socket) else {
                                continue;
                            };
                            if server.clients.len() >= MAX_CLIENTS {
                                cx.log(
                                    Level::Warning,
                                    format!(
                                        "connection from {peer} refused: \
                                         {MAX_CLIENTS} connections already open"
                                    ),
                                );
                            } else {
                                self.next_generation += 1;
                                let connection = crate::tcp::adopt(
                                    socket,
                                    generation,
                                    stream,
                                    self.inbound_tx.clone(),
                                );
                                // A peer reusing an address replaces its old
                                // connection.
                                if let Some(old) = server.clients.insert(peer, connection) {
                                    old.task.abort();
                                }
                            }
                        }
                        Inbound::Ws { socket, generation, input } => {
                            let current = self.ws.get(socket).map(|c| c.generation);
                            if current != Some(generation) {
                                continue;
                            }
                            if matches!(input, WsInput::Closed { .. }) {
                                self.ws.remove(socket);
                            }
                            self.module.ws(&mut cx, socket, input);
                        }
                    }
                    self.apply(cx.take()).await;
                }
                _ = sleep_until(wake) => self.fire_due().await,
                _ = self.stream_wake.notified() => self.sync_watched().await,
            }
        }
    }

    /// Tell the module which streams gained their first watcher or lost
    /// their last since it was last told.
    async fn sync_watched(&mut self) {
        let now = self.services.streams.watched(self.device);
        let stopped: Vec<String> = self
            .watched
            .iter()
            .filter(|s| !now.contains(s))
            .cloned()
            .collect();
        let started: Vec<String> = now
            .iter()
            .filter(|s| !self.watched.contains(s))
            .cloned()
            .collect();
        self.watched = now;
        for (stream, watching) in stopped
            .into_iter()
            .map(|s| (s, false))
            .chain(started.into_iter().map(|s| (s, true)))
        {
            let mut cx = self.cx();
            self.module.stream_watch(&mut cx, &stream, watching);
            self.apply(cx.take()).await;
        }
    }

    fn next_wake(&self) -> Option<Instant> {
        let timer = self.timers.values().min().copied();
        let deadline = self.pending.values().map(|p| p.deadline).min();
        match (timer, deadline) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    async fn fire_due(&mut self) {
        let now = Instant::now();

        let expired: Vec<CommandId> = self
            .pending
            .iter()
            .filter(|(_, p)| p.deadline <= now)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some(p) = self.pending.remove(&id) {
                let _ = p.reply.send(Err(CommandError::Timeout));
            }
        }

        // Earliest first, one at a time: a timer callback may reschedule or
        // cancel another that is also due.
        loop {
            let due = self
                .timers
                .iter()
                .filter(|(_, at)| **at <= now)
                .min_by_key(|(_, at)| **at)
                .map(|(key, _)| *key);
            let Some(key) = due else { break };
            self.timers.remove(key);
            let mut cx = self.cx();
            self.module.timer(&mut cx, key);
            self.apply(cx.take()).await;
        }
    }

    async fn apply(&mut self, actions: Vec<Action>) {
        // Replies go last: a caller answered reads a snapshot that already
        // holds the state and connection the same step reported, even when
        // the module completed the command first (a refused login fails the
        // command, then reports the device unauthorized).
        let mut replies = Vec::new();
        for action in actions {
            match action {
                Action::UdpOpen { socket, bind } => match self.open_socket(socket, bind).await {
                    Ok(()) => {
                        let mut cx = self.cx();
                        self.module.socket_open(&mut cx, socket);
                        Box::pin(self.apply(cx.take())).await;
                    }
                    Err(message) => {
                        let _ = self
                            .inbound_tx
                            .try_send(Inbound::SocketError { socket, message });
                    }
                },
                Action::UdpSend { socket, to, data } => self.send(socket, to, data).await,
                Action::UdpClose { socket } => self.drop_socket(socket),
                Action::UdpJoin { socket, group } => self.multicast(socket, group, true),
                Action::UdpLeave { socket, group } => self.multicast(socket, group, false),
                Action::UdpMulticast { socket, to, data } => {
                    self.send_multicast(socket, to, &data).await
                }
                #[cfg(any(feature = "generic-midi", feature = "midi-show-control"))]
                Action::Advertise {
                    key,
                    service,
                    name,
                    host,
                    port,
                } => {
                    self.advertised.remove(key);
                    let bind = self.services.bind_address;
                    let advertiser = &self.services.advertiser;
                    match advertiser.advertise(bind, service, &name, &host, port) {
                        Ok(Some(service)) => {
                            self.advertised.insert(key, service);
                        }
                        Ok(None) => {}
                        Err(e) => self.services.events.push(Event::Log {
                            device: self.device,
                            level: Level::Warning,
                            message: format!(
                                "cannot advertise '{name}' over mDNS ({e}); it can still be \
                                 reached by address"
                            ),
                        }),
                    }
                }
                #[cfg(any(feature = "generic-midi", feature = "midi-show-control"))]
                Action::Withdraw { key } => {
                    self.advertised.remove(key);
                }
                #[cfg(not(any(feature = "generic-midi", feature = "midi-show-control")))]
                Action::Advertise { .. } | Action::Withdraw { .. } => {}
                Action::TcpOpen { socket, to } => {
                    self.close_tcp(socket);
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    let connection =
                        crate::tcp::spawn(socket, generation, to, self.inbound_tx.clone());
                    self.tcp.insert(socket, connection);
                }
                Action::TcpSend { socket, data } => {
                    if let Some(c) = self.tcp.get(socket) {
                        let _ = c.writer.send(crate::tcp::Outgoing::Data(data));
                    }
                }
                Action::TcpSendFile { socket, file, path } => {
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    self.sends.insert(file, generation);
                    let item = crate::tcp::Outgoing::File {
                        file,
                        generation,
                        path: path.into(),
                    };
                    let sent = self.tcp.get(socket).map(|c| c.writer.send(item).is_ok());
                    if sent != Some(true) {
                        let input = crate::module::FileInput::Failed {
                            message: "the connection is not open".into(),
                        };
                        let _ = self.inbound_tx.try_send(Inbound::File {
                            file,
                            generation,
                            input,
                        });
                    }
                }
                Action::TcpOpenTls { socket, target } => {
                    self.close_tcp(socket);
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    let connection =
                        crate::tcp::spawn_tls(socket, generation, target, self.inbound_tx.clone());
                    self.tcp.insert(socket, connection);
                }
                Action::TcpOpenSsh { socket, tunnel } => {
                    self.close_tcp(socket);
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    let connection = crate::ssh::spawn(
                        socket,
                        generation,
                        tunnel,
                        self.ssh.clone(),
                        self.inbound_tx.clone(),
                    );
                    self.tcp.insert(socket, connection);
                }
                Action::TcpClose { socket } => self.close_tcp(socket),
                Action::FileOpen { file, path } => {
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    let writer = crate::files::open(
                        file,
                        generation,
                        path.into(),
                        crate::files::Mode::Create,
                        self.inbound_tx.clone(),
                    );
                    // A file reopened under the same key replaces the old one;
                    // the old writer stops when its queue is dropped.
                    self.files.insert(file, writer);
                }
                Action::FileAppend { file, path } => {
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    let writer = crate::files::open(
                        file,
                        generation,
                        path.into(),
                        crate::files::Mode::Append,
                        self.inbound_tx.clone(),
                    );
                    self.files.insert(file, writer);
                }
                Action::FileWrite { file, data } => {
                    if let Some(w) = self.files.get(file) {
                        w.write(data);
                    }
                }
                Action::FileClose { file } => {
                    if let Some(w) = self.files.get(file) {
                        w.close();
                    }
                }
                Action::FileRead { file, path } => {
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    self.reads.insert(file, generation);
                    crate::files::read(file, generation, path.into(), self.inbound_tx.clone());
                }
                Action::Compute { key, task } => {
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    self.computes.insert(key, generation);
                    let inbound = self.inbound_tx.clone();
                    tokio::spawn(async move {
                        let result = tokio::task::spawn_blocking(move || task.run())
                            .await
                            .unwrap_or_else(|e| Err(format!("the task failed: {e}")));
                        let _ = inbound
                            .send(Inbound::Computed {
                                key,
                                generation,
                                result,
                            })
                            .await;
                    });
                }
                Action::IcmpEcho { key, request } => {
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    self.echoes.insert(key, generation);
                    let inbound = self.inbound_tx.clone();
                    tokio::spawn(async move {
                        let result = crate::icmp::echo(request).await;
                        let _ = inbound
                            .send(Inbound::Echo {
                                key,
                                generation,
                                result,
                            })
                            .await;
                    });
                }
                Action::TcpListen { socket, port } => {
                    let result = self.services.shared_tcp.register(
                        self.services.bind_address,
                        port,
                        self.host,
                        socket,
                        self.inbound_tx.clone(),
                    );
                    match result {
                        Ok(()) => {
                            self.listening.insert(socket, port);
                        }
                        Err(message) => {
                            let mut cx = self.cx();
                            self.module.socket_error(&mut cx, socket, &message);
                            Box::pin(self.apply(cx.take())).await;
                        }
                    }
                }
                Action::TcpServe {
                    socket,
                    address,
                    port,
                } => {
                    self.close_tcp(socket);
                    let address = address.unwrap_or(self.services.bind_address);
                    match serve(socket, address, port, self.inbound_tx.clone()) {
                        Ok(task) => {
                            self.servers.insert(
                                socket,
                                Server {
                                    task,
                                    clients: HashMap::new(),
                                },
                            );
                            let mut cx = self.cx();
                            self.module.socket_open(&mut cx, socket);
                            Box::pin(self.apply(cx.take())).await;
                        }
                        Err(message) => {
                            let mut cx = self.cx();
                            self.module.socket_error(&mut cx, socket, &message);
                            Box::pin(self.apply(cx.take())).await;
                        }
                    }
                }
                Action::TcpClientSend { socket, peer, data } => {
                    if let Some(c) = self.servers.get(socket).and_then(|s| s.clients.get(&peer)) {
                        let _ = c.writer.send(crate::tcp::Outgoing::Data(data));
                    }
                }
                Action::TcpClientShutdown { socket, peer } => {
                    if let Some(c) = self.servers.get(socket).and_then(|s| s.clients.get(&peer)) {
                        let _ = c.writer.send(crate::tcp::Outgoing::Shutdown);
                    }
                }
                Action::TcpClientClose { socket, peer } => {
                    if let Some(c) = self
                        .servers
                        .get_mut(socket)
                        .and_then(|s| s.clients.remove(&peer))
                    {
                        c.task.abort();
                    }
                }
                Action::WsOpen { socket, request } => {
                    self.close_ws(socket);
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    let connection =
                        crate::ws::spawn(socket, generation, request, self.inbound_tx.clone());
                    self.ws.insert(socket, connection);
                }
                Action::WsSend { socket, text } => {
                    if let Some(c) = self.ws.get(socket) {
                        let _ = c.writer.send(crate::ws::Outgoing::Text(text));
                    }
                }
                Action::WsSendBinary { socket, data } => {
                    if let Some(c) = self.ws.get(socket) {
                        let _ = c.writer.send(crate::ws::Outgoing::Binary(data));
                    }
                }
                Action::WsPing { socket, data } => {
                    if let Some(c) = self.ws.get(socket) {
                        let _ = c.writer.send(crate::ws::Outgoing::Ping(data));
                    }
                }
                Action::WsClose { socket } => self.close_ws(socket),
                Action::Http { id, request } => {
                    self.services.http.spawn_request(
                        self.epoch,
                        id,
                        &request,
                        self.inbound_tx.clone(),
                    );
                }
                Action::HttpSave { id, request, to } => {
                    self.services.http.spawn_save(
                        self.epoch,
                        id,
                        &request,
                        to,
                        self.inbound_tx.clone(),
                    );
                }
                Action::SseOpen { stream, request } => {
                    self.close_stream(stream);
                    let generation = self.next_generation;
                    self.next_generation += 1;
                    let task = self.services.http.spawn_stream(
                        stream,
                        generation,
                        &request,
                        self.inbound_tx.clone(),
                    );
                    self.streams.insert(stream, Stream { generation, task });
                }
                Action::SseClose { stream } => self.close_stream(stream),
                Action::SetTimer { key, after } => {
                    self.timers
                        .insert(key, Instant::now() + Duration::from_millis(after));
                }
                Action::CancelTimer { key } => {
                    self.timers.remove(key);
                }
                Action::Complete { id, result } => {
                    if let Some(p) = self.pending.remove(&id) {
                        replies.push((p.reply, result));
                    }
                }
                Action::State(patch) => {
                    {
                        let mut snap = self.snapshot.lock().unwrap();
                        merge_patch(&mut snap.state, &patch);
                    }
                    self.services.events.push(Event::State {
                        device: self.device,
                        patch,
                    });
                }
                Action::Message {
                    address,
                    types,
                    args,
                    source,
                } => {
                    self.services.events.push(Event::Message {
                        device: self.device,
                        address,
                        types,
                        args,
                        source: source.to_string(),
                    });
                }
                Action::Connection(connection) => {
                    let changed = {
                        let mut snap = self.snapshot.lock().unwrap();
                        let changed = snap.connection != connection;
                        snap.connection = connection.clone();
                        changed
                    };
                    if changed {
                        self.services.events.push(Event::Connection {
                            device: self.device,
                            connection,
                        });
                    }
                }
                Action::Alive => {
                    let now = Instant::now();
                    if self.last_alive.is_none_or(|t| now - t >= ALIVE_EVERY) {
                        self.last_alive = Some(now);
                        let latency_ms = self.snapshot.lock().unwrap().latency_ms;
                        self.services.events.push(Event::Alive {
                            device: self.device,
                            latency_ms,
                        });
                    }
                }
                Action::RoundTrip(millis) => {
                    self.snapshot.lock().unwrap().latency_ms = Some(millis);
                }
                Action::Credentials(settings) => {
                    if let Some(reconfigure) = self.reconfigure.as_mut() {
                        reconfigure.settings.extend(settings.clone());
                    }
                    self.services.events.push(Event::Credentials {
                        device: self.device,
                        settings,
                    });
                }
                Action::Log { level, message } => {
                    self.services.events.push(Event::Log {
                        device: self.device,
                        level,
                        message,
                    });
                }
                Action::Frame {
                    stream,
                    format,
                    data,
                } => {
                    self.services
                        .streams
                        .publish(self.device, stream, format, data);
                }
            }
        }
        for (reply, result) in replies {
            let _ = reply.send(result);
        }
    }

    /// Say what the OS granted for a shared port's buffers, since a short
    /// receive buffer drops telemetry silently.
    fn report_buffers(&self, port: u16, granted: Buffers) {
        let short = granted.receive < RECV_BUFFER;
        let mut message = format!(
            "shared UDP port {port}: receive buffer {} bytes granted of {RECV_BUFFER} requested, \
             send buffer {} of {SEND_BUFFER}",
            granted.receive, granted.send
        );
        if short {
            message.push_str(
                "; bursts of telemetry may be dropped. On Linux, raise net.core.rmem_max",
            );
        }
        self.services.events.push(Event::Log {
            device: self.device,
            level: if short { Level::Warning } else { Level::Info },
            message,
        });
    }

    async fn open_socket(&mut self, key: Key, bind: Bind) -> Result<(), String> {
        self.drop_socket(key);
        match bind {
            Bind::Ephemeral => {
                // An IPv4 socket cannot reach an IPv6 device: with no bind
                // address chosen, take the device's family.
                let address = match self.services.bind_address {
                    IpAddr::V4(a) if a.is_unspecified() && self.host.is_ipv6() => {
                        IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED)
                    }
                    a => a,
                };
                let socket = bind_ephemeral(address).map_err(|e| format!("bind: {e}"))?;
                let socket = Arc::new(socket);
                let reader = spawn_reader(
                    key,
                    socket.clone(),
                    Some(self.host),
                    self.inbound_tx.clone(),
                );
                self.sockets.insert(
                    key,
                    Socket::Own {
                        socket,
                        reader,
                        network: false,
                    },
                );
            }
            Bind::Any { address, port } => {
                let address = address.unwrap_or(self.services.bind_address);
                let socket = bind_any(address, port).map_err(|e| format!("bind :{port}: {e}"))?;
                let socket = Arc::new(socket);
                let reader = spawn_reader(key, socket.clone(), None, self.inbound_tx.clone());
                self.sockets.insert(
                    key,
                    Socket::Own {
                        socket,
                        reader,
                        network: false,
                    },
                );
            }
            Bind::Network { address, port } => {
                let address = address.unwrap_or(self.services.bind_address);
                let socket =
                    bind_network(address, port).map_err(|e| format!("bind :{port}: {e}"))?;
                let socket = Arc::new(socket);
                let reader = spawn_reader(key, socket.clone(), None, self.inbound_tx.clone());
                self.sockets.insert(
                    key,
                    Socket::Own {
                        socket,
                        reader,
                        network: true,
                    },
                );
            }
            Bind::Shared(port) => {
                let bound = self.services.shared_udp.register(
                    self.services.bind_address,
                    port,
                    self.host,
                    key,
                    self.device,
                    self.inbound_tx.clone(),
                )?;
                if let Some(buffers) = bound {
                    self.report_buffers(port, buffers);
                }
                self.sockets.insert(key, Socket::Shared { port });
            }
        }
        Ok(())
    }

    async fn send(&mut self, key: Key, to: SocketAddr, data: Vec<u8>) {
        let (result, network) = match self.sockets.get(&key) {
            Some(Socket::Own {
                socket, network, ..
            }) => (socket.send_to(&data, to).await.map(|_| ()), *network),
            Some(Socket::Shared { port }) => {
                (self.services.shared_udp.send(*port, to, &data).await, false)
            }
            None => return,
        };
        if let (Err(e), true) = (&result, network) {
            self.services.events.push(Event::Log {
                device: self.device,
                level: crate::module::Level::Debug,
                message: format!("send to {to} failed: {e}"),
            });
            return;
        }
        if let Err(e) = result {
            let mut cx = self.cx();
            cx.log(
                crate::module::Level::Debug,
                format!("send to {to} failed: {e}"),
            );
            self.module.socket_error(&mut cx, key, &e.to_string());
            self.drop_socket(key);
            Box::pin(self.apply(cx.take())).await;
        }
    }

    /// Join or leave a multicast group on a `Bind::Network` socket, on the
    /// interface it is bound to or on every IPv4 interface.
    fn multicast(&mut self, key: Key, group: std::net::Ipv4Addr, join: bool) {
        let Some(Socket::Own {
            socket,
            network: true,
            ..
        }) = self.sockets.get(&key)
        else {
            return;
        };
        let interfaces: Vec<std::net::Ipv4Addr> = match socket.local_addr() {
            Ok(SocketAddr::V4(local)) if !local.ip().is_unspecified() => vec![*local.ip()],
            _ => {
                let all: Vec<_> = crate::discovery::interfaces(self.services.bind_address)
                    .into_iter()
                    .map(|(ip, _)| ip)
                    .collect();
                // A host with no other interface still hears itself.
                if all.is_empty() {
                    vec![std::net::Ipv4Addr::UNSPECIFIED]
                } else {
                    all
                }
            }
        };
        let raw = socket2::SockRef::from(&**socket);
        for interface in interfaces {
            let result = if join {
                raw.join_multicast_v4(&group, &interface)
            } else {
                raw.leave_multicast_v4(&group, &interface)
            };
            if let Err(e) = result {
                self.services.events.push(Event::Log {
                    device: self.device,
                    level: crate::module::Level::Warning,
                    message: format!(
                        "cannot {} multicast group {group} on {interface}: {e}",
                        if join { "join" } else { "leave" }
                    ),
                });
            }
        }
    }

    /// Send to a multicast group out of every interface the core uses.
    async fn send_multicast(&mut self, key: Key, to: std::net::SocketAddrV4, data: &[u8]) {
        let Some(Socket::Own {
            socket,
            network: true,
            ..
        }) = self.sockets.get(&key)
        else {
            return;
        };
        // Link-local groups are sent with TTL 255 (RFC 6762 section 11).
        if to.ip().octets()[..3] == [224, 0, 0] {
            let _ = socket.set_multicast_ttl_v4(255);
        }
        for (interface, _) in crate::discovery::interfaces(self.services.bind_address) {
            let chosen = socket2::SockRef::from(&**socket).set_multicast_if_v4(&interface);
            let sent = match chosen {
                Ok(()) => socket.send_to(data, to).await.map(|_| ()),
                Err(e) => Err(e),
            };
            if let Err(e) = sent {
                self.services.events.push(Event::Log {
                    device: self.device,
                    level: Level::Debug,
                    message: format!("send to {to} on {interface} failed: {e}"),
                });
            }
        }
    }

    fn close_tcp(&mut self, key: Key) {
        if let Some(c) = self.tcp.remove(key) {
            c.task.abort();
        }
        if let Some(server) = self.servers.remove(key) {
            server.task.abort();
            for (_, c) in server.clients {
                c.task.abort();
            }
        }
    }

    /// Send a close frame and let the connection's task end by itself.
    fn close_ws(&mut self, key: Key) {
        if let Some(c) = self.ws.remove(key) {
            if c.writer.send(crate::ws::Outgoing::Close).is_err() {
                c.task.abort();
            }
        }
    }

    fn close_stream(&mut self, key: Key) {
        if let Some(stream) = self.streams.remove(key) {
            stream.task.abort();
        }
    }

    fn drop_socket(&mut self, key: Key) {
        match self.sockets.remove(key) {
            Some(Socket::Own { reader, .. }) => reader.abort(),
            Some(Socket::Shared { port }) => self.services.shared_udp.unregister(port, self.host),
            None => {}
        }
        // A TCP port listened on whose listener failed.
        if let Some(port) = self.listening.remove(key) {
            self.services.shared_tcp.unregister(port, self.host);
        }
    }

    async fn shutdown(&mut self) {
        self.teardown(CommandError::Closed).await;
        self.services.streams.remove_device(self.device);
        self.services.events.push(Event::Closed {
            device: self.device,
        });
    }

    /// Stop the module and release everything it holds, failing its pending
    /// commands with `error`.
    async fn teardown(&mut self, error: CommandError) {
        let mut cx = self.cx();
        self.module.stop(&mut cx);
        // What the module sends on stopping (a subscription canceled, a
        // QUIT) is waited for, within FLUSH, so a host that exits right after
        // closing does not cut it off.
        let mut flushing: Vec<futures_util::future::BoxFuture<'static, ()>> = Vec::new();
        // Sends only: a stopping module may cancel subscriptions, but nothing
        // else it asks for can matter any more.
        for action in cx.take() {
            match action {
                Action::UdpSend { socket, to, data } => self.send(socket, to, data).await,
                Action::TcpSend { socket, data } => {
                    if let Some(c) = self.tcp.get(socket) {
                        let _ = c.writer.send(crate::tcp::Outgoing::Data(data));
                    }
                }
                Action::WsSend { socket, text } => {
                    if let Some(c) = self.ws.get(socket) {
                        let _ = c.writer.send(crate::ws::Outgoing::Text(text));
                    }
                }
                Action::WsSendBinary { socket, data } => {
                    if let Some(c) = self.ws.get(socket) {
                        let _ = c.writer.send(crate::ws::Outgoing::Binary(data));
                    }
                }
                // Sent; the reply only says it arrived.
                Action::Http { id, request } => {
                    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
                    self.services
                        .http
                        .spawn_request(self.epoch, id, &request, tx);
                    flushing.push(Box::pin(async move {
                        let _ = rx.recv().await;
                    }));
                }
                _ => {}
            }
        }
        for (_, p) in self.pending.drain() {
            let _ = p.reply.send(Err(error.clone()));
        }
        let keys: Vec<Key> = self.sockets.keys().copied().collect();
        for key in keys {
            self.drop_socket(key);
        }
        // Each connection writes what the module queued, then closes.
        let mut aborts = Vec::new();
        for (_, c) in self.tcp.drain() {
            let crate::tcp::Connection { writer, task, .. } = c;
            drop(writer);
            aborts.push(task.abort_handle());
            flushing.push(Box::pin(async move {
                let _ = task.await;
            }));
        }
        if tokio::time::timeout(FLUSH, futures_util::future::join_all(flushing))
            .await
            .is_err()
        {
            for abort in aborts {
                abort.abort();
            }
        }
        let streams: Vec<Key> = self.streams.keys().copied().collect();
        for key in streams {
            self.close_stream(key);
        }
        let ws: Vec<Key> = self.ws.keys().copied().collect();
        for key in ws {
            self.close_ws(key);
        }
        let served: Vec<Key> = self.servers.keys().copied().collect();
        for key in served {
            self.close_tcp(key);
        }
        for (_, port) in self.listening.drain() {
            self.services.shared_tcp.unregister(port, self.host);
        }
        self.reads.clear();
        self.files.clear();
        self.computes.clear();
        self.echoes.clear();
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// A UDP socket on a fixed port for one session, with the large receive
/// buffer the shared ports have, since a listener's senders can burst too.
/// A session's own UDP socket on an ephemeral port. It may send to a
/// broadcast address: a display that is off is woken by a Wake-on-LAN
/// packet broadcast on its subnet (Samsung MDC), as no unicast reaches a
/// host whose address the network has forgotten.
fn bind_ephemeral(address: IpAddr) -> std::io::Result<UdpSocket> {
    let socket = std::net::UdpSocket::bind((address, 0))?;
    if address.is_ipv4() {
        socket.set_broadcast(true)?;
    }
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

fn bind_any(address: IpAddr, port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if address.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = socket.set_recv_buffer_size(RECV_BUFFER);
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(address, port).into())?;
    UdpSocket::from_std(socket.into())
}

/// A UDP socket on a protocol's fixed port, shared with other programs on
/// this host that listen there too, which may broadcast and join multicast
/// groups (`Bind::Network`).
fn bind_network(address: IpAddr, port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if address.is_ipv6() {
        Domain::IPV6
    } else {
        Domain::IPV4
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    // BSD and macOS deliver multicast to every socket on a port only with
    // SO_REUSEPORT; Linux takes SO_REUSEADDR for that.
    #[cfg(all(unix, not(any(target_os = "solaris", target_os = "illumos"))))]
    let _ = socket.set_reuse_port(true);
    let _ = socket.set_recv_buffer_size(RECV_BUFFER);
    if address.is_ipv4() {
        socket.set_broadcast(true)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::new(address, port).into())?;
    UdpSocket::from_std(socket.into())
}

/// Listen on a TCP port for one session, handing it every connection.
fn serve(
    key: Key,
    address: IpAddr,
    port: u16,
    inbound: mpsc::Sender<Inbound>,
) -> Result<JoinHandle<()>, String> {
    let listener = std::net::TcpListener::bind(SocketAddr::new(address, port))
        .and_then(|l| {
            l.set_nonblocking(true)?;
            tokio::net::TcpListener::from_std(l)
        })
        .map_err(|e| format!("listen :{port}: {e}"))?;
    Ok(tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, peer)) => {
                    let accepted = Inbound::Client {
                        socket: key,
                        peer,
                        stream,
                    };
                    if inbound.send(accepted).await.is_err() {
                        return;
                    }
                }
                // Out of descriptors and the like: wait rather than spin.
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    }))
}

/// Reads an owned socket, passing on only datagrams from `host` when given:
/// anything else arriving on the port is not this device's.
fn spawn_reader(
    key: Key,
    socket: Arc<UdpSocket>,
    host: Option<IpAddr>,
    inbound: mpsc::Sender<Inbound>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 65_536];
        loop {
            match socket.recv_from(&mut buf).await {
                Ok((n, from)) => {
                    if host.is_some_and(|h| from.ip() != h) {
                        continue;
                    }
                    let msg = Inbound::Datagram {
                        socket: key,
                        from,
                        data: buf[..n].to_vec(),
                    };
                    if inbound.send(msg).await.is_err() {
                        return;
                    }
                }
                // Windows reports an ICMP port-unreachable from a previous
                // send as a receive error (WSAECONNRESET). It says nothing
                // about this socket, so it is not fatal.
                Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
                Err(e) => {
                    let _ = inbound
                        .send(Inbound::SocketError {
                            socket: key,
                            message: e.to_string(),
                        })
                        .await;
                    return;
                }
            }
        }
    })
}

/// RFC 7386 JSON merge patch.
pub(crate) fn merge_patch(target: &mut Value, patch: &Value) {
    match patch {
        Value::Object(patch_map) => {
            if !target.is_object() {
                *target = Value::Object(Default::default());
            }
            let map = target.as_object_mut().unwrap();
            for (k, v) in patch_map {
                if v.is_null() {
                    map.remove(k);
                } else {
                    merge_patch(map.entry(k.clone()).or_insert(Value::Null), v);
                }
            }
        }
        other => *target = other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::merge_patch;
    use crate::json;

    #[tokio::test]
    async fn an_ephemeral_ipv4_socket_may_broadcast() {
        let socket = super::bind_ephemeral("127.0.0.1".parse().unwrap()).unwrap();
        assert!(socket.broadcast().unwrap());
        assert_ne!(socket.local_addr().unwrap().port(), 0);
    }

    /// Two programs on one host can listen on a network protocol's port.
    #[tokio::test]
    async fn a_network_socket_shares_its_port_and_may_broadcast() {
        let first = super::bind_network("127.0.0.1".parse().unwrap(), 0).unwrap();
        let port = first.local_addr().unwrap().port();
        let second = super::bind_network("127.0.0.1".parse().unwrap(), port).unwrap();
        assert_eq!(second.local_addr().unwrap().port(), port);
        assert!(first.broadcast().unwrap());
    }

    type Computed = (String, Result<Vec<u8>, String>);

    /// Starts a task that waits to be let go, and answers commands at once.
    struct Slow {
        gate: std::sync::Arc<std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>>,
        results: std::sync::Arc<std::sync::Mutex<Vec<Computed>>>,
    }

    impl crate::module::Module for Slow {
        fn start(&mut self, cx: &mut crate::module::Cx) {
            let gate = self.gate.lock().unwrap().take().unwrap();
            cx.compute("slow", move || {
                gate.recv().map_err(|e| e.to_string())?;
                Ok(vec![1, 2, 3])
            });
            // A second task under another key, and one replaced by a newer.
            cx.compute("quick", || Ok(vec![9]));
            cx.compute("twice", || Ok(vec![1]));
            cx.compute("twice", || Ok(vec![2]));
        }

        fn command(
            &mut self,
            cx: &mut crate::module::Cx,
            id: crate::module::CommandId,
            _: &str,
            _: &crate::catalog::Params,
        ) {
            cx.complete(id, Ok(crate::module::Outcome::Ack));
        }

        fn computed(
            &mut self,
            _: &mut crate::module::Cx,
            key: crate::module::Key,
            result: Result<Vec<u8>, String>,
        ) {
            self.results.lock().unwrap().push((key.to_string(), result));
        }

        fn timer(&mut self, _: &mut crate::module::Cx, _: crate::module::Key) {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_task_runs_off_the_session_while_it_answers_commands() {
        use crate::events::EventQueue;
        use crate::session::{DeviceSnapshot, Services, Session, SessionMsg};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let events = Arc::new(EventQueue::new(16));
        let services = Arc::new(Services {
            events: events.clone(),
            bind_address: "127.0.0.1".parse().unwrap(),
            shared_udp: crate::udp::SharedUdp::new(events),
            shared_tcp: Default::default(),
            http: crate::http::HttpClients::new().unwrap(),
            streams: Default::default(),
            #[cfg(any(feature = "generic-midi", feature = "midi-show-control"))]
            advertiser: Default::default(),
        });
        let snapshot = Arc::new(Mutex::new(DeviceSnapshot {
            connection: crate::module::Connection::Connecting,
            state: crate::value::Value::Null,
            latency_ms: None,
        }));
        let (release, gate) = std::sync::mpsc::channel();
        let results = Arc::new(Mutex::new(Vec::new()));
        let module = Slow {
            gate: Arc::new(Mutex::new(Some(gate))),
            results: results.clone(),
        };
        let session = Session::new(
            9,
            "127.0.0.1".parse().unwrap(),
            Box::new(module),
            services,
            snapshot,
        );
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(session.run(rx));

        // The slow task is still waiting, yet a command is answered.
        let (reply, answer) = tokio::sync::oneshot::channel();
        tx.send(SessionMsg::Command {
            name: "x".into(),
            params: Default::default(),
            reply,
        })
        .await
        .ok()
        .unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("answered while the task runs")
            .unwrap();
        assert_eq!(answered, Ok(crate::module::Outcome::Ack));
        assert!(results.lock().unwrap().iter().all(|(k, _)| k != "slow"));

        release.send(()).unwrap();
        for _ in 0..500 {
            if results.lock().unwrap().len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut got = results.lock().unwrap().clone();
        got.sort();
        assert_eq!(
            got,
            [
                ("quick".to_string(), Ok(vec![9])),
                ("slow".to_string(), Ok(vec![1, 2, 3])),
                // Only the newer of two tasks under one key is reported.
                ("twice".to_string(), Ok(vec![2])),
            ]
        );

        let (done, finished) = tokio::sync::oneshot::channel();
        tx.send(SessionMsg::Close { done }).await.ok().unwrap();
        finished.await.unwrap();
        task.await.unwrap();
    }

    /// Fails every command, then reports the device unauthorized: the
    /// order a refused login takes.
    struct Refusing;

    impl crate::module::Module for Refusing {
        fn start(&mut self, _: &mut crate::module::Cx) {}

        fn command(
            &mut self,
            cx: &mut crate::module::Cx,
            id: crate::module::CommandId,
            _: &str,
            _: &crate::catalog::Params,
        ) {
            cx.complete(
                id,
                Err(crate::module::CommandError::Auth {
                    message: "refused".into(),
                }),
            );
            cx.connection(crate::module::Connection::Unauthorized {
                reason: "refused".into(),
            });
        }

        fn timer(&mut self, _: &mut crate::module::Cx, _: crate::module::Key) {}
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_comes_after_the_snapshot_holds_what_the_same_step_reported() {
        use crate::events::EventQueue;
        use crate::module::Connection;
        use crate::session::{DeviceSnapshot, Services, Session, SessionMsg};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        let events = Arc::new(EventQueue::new(16));
        let services = Arc::new(Services {
            events: events.clone(),
            bind_address: "127.0.0.1".parse().unwrap(),
            shared_udp: crate::udp::SharedUdp::new(events),
            shared_tcp: Default::default(),
            http: crate::http::HttpClients::new().unwrap(),
            streams: Default::default(),
            #[cfg(any(feature = "generic-midi", feature = "midi-show-control"))]
            advertiser: Default::default(),
        });
        let snapshot = Arc::new(Mutex::new(DeviceSnapshot {
            connection: Connection::Connecting,
            state: crate::value::Value::Null,
            latency_ms: None,
        }));
        let session = Session::new(
            9,
            "127.0.0.1".parse().unwrap(),
            Box::new(Refusing),
            services,
            snapshot.clone(),
        );
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        let task = tokio::spawn(session.run(rx));

        // Hold the snapshot, as a consumer reading it at that moment would:
        // the session cannot record the connection meanwhile.
        let (held_tx, held) = std::sync::mpsc::channel();
        let (release, gate) = std::sync::mpsc::channel::<()>();
        let holder = {
            let snapshot = snapshot.clone();
            std::thread::spawn(move || {
                let _guard = snapshot.lock().unwrap();
                held_tx.send(()).unwrap();
                let _ = gate.recv();
            })
        };
        held.recv().unwrap();

        let (reply, mut answer) = tokio::sync::oneshot::channel();
        tx.send(SessionMsg::Command {
            name: "x".into(),
            params: Default::default(),
            reply,
        })
        .await
        .ok()
        .unwrap();
        // No answer while the connection it goes with is unrecorded.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(answer.try_recv().is_err(), "answered before the snapshot");

        release.send(()).unwrap();
        holder.join().unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(5), answer)
            .await
            .expect("answered once the snapshot is free")
            .unwrap();
        assert!(matches!(
            answered,
            Err(crate::module::CommandError::Auth { .. })
        ));
        assert!(matches!(
            snapshot.lock().unwrap().connection,
            Connection::Unauthorized { .. }
        ));

        let (done, finished) = tokio::sync::oneshot::channel();
        tx.send(SessionMsg::Close { done }).await.ok().unwrap();
        finished.await.unwrap();
        task.await.unwrap();
    }

    #[test]
    fn merge_patch_follows_rfc_7386() {
        let mut v = json!({"a": {"b": 1, "c": 2}, "d": 3});
        merge_patch(&mut v, &json!({"a": {"b": null, "e": 4}, "d": [1]}));
        assert_eq!(v, json!({"a": {"c": 2, "e": 4}, "d": [1]}));
    }
}
