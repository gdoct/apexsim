use crate::config::{AuthMode, AuthSettings};
use crate::data::*;
use crate::network::{
    AuthSuccessData, ClientMessage, MessagePriority, ServerMessage, PROTOCOL_VERSION,
};
use crate::udp_seal;
use bytes::Bytes;
use rustls::pki_types::CertificateDer;
use rustls::ServerConfig as TlsConfig;
use std::collections::HashMap;
use std::fs::File;
use std::io::BufReader;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::sync::RwLock;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

// Channel capacity constants
const TCP_INBOUND_CHANNEL_SIZE: usize = 1000;
const UDP_OUTBOUND_CHANNEL_SIZE: usize = 2000;
const PER_CLIENT_TCP_CHANNEL_SIZE: usize = 256;
/// Slots of a connection's queue a droppable frame leaves free: telemetry
/// never fills the queue, so a burst of critical frames (a session join's
/// racing line, roster and timing) always finds room behind it. A critical
/// frame that still finds the queue full means the peer is not reading, and
/// the connection is closed (`queue_frame`).
const DROPPABLE_HEADROOM: usize = 128;

/// A frame's largest body once logged in (a livery chunk is 256 KiB).
const MAX_FRAME_BYTES: usize = 1_000_000;
/// A frame's largest body before `Authenticate` has been accepted: ample
/// for a real `Authenticate` (token, name, resume token, driver key).
const MAX_PRE_AUTH_FRAME_BYTES: usize = 16 * 1024;
/// A new connection has this long, from its accept, to finish the TLS
/// handshake and send an `Authenticate` that is accepted.
const AUTH_DEADLINE: Duration = Duration::from_secs(10);
/// TCP connections open at once, logged in or not.
const MAX_TCP_CONNECTIONS: usize = 1024;
/// TCP connections open at once from one IP address. Generous for players
/// behind one NAT; small next to the descriptors a server has.
const MAX_TCP_CONNECTIONS_PER_ADDRESS: usize = 32;
/// Pause after a failed `accept` (out of descriptors, most often), so the
/// acceptor does not spin while the ones in use close.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);
/// How long a closing connection's writer may take to put its last queued
/// frames (an `AuthFailure`, a kick's notice) on the wire before it is
/// stopped: a peer that does not read must not hold the socket open.
const WRITER_GRACE: Duration = Duration::from_secs(2);
/// Failed `Authenticate`s (a wrong token) from one IP address before that
/// address is refused for `LOGIN_LOCKOUT`.
const MAX_FAILED_LOGINS: u32 = 5;
/// How long an address that failed `MAX_FAILED_LOGINS` times is refused; a
/// failure this long after the last one starts the count again.
const LOGIN_LOCKOUT: Duration = Duration::from_secs(60);
/// The longest player name kept, in characters (`sanitize_player_name`).
pub(crate) const MAX_PLAYER_NAME_CHARS: usize = 32;
/// The name a player gets whose own is empty once cleaned.
pub(crate) const FALLBACK_PLAYER_NAME: &str = "Driver";

// Per-connection rate limits (see SPEC §6). PlayerInput is high-frequency;
// everything else is lobby/control traffic and should be rare.
const INPUT_RATE_PER_SEC: f32 = 300.0;
const INPUT_RATE_BURST: f32 = 60.0;
const CONTROL_RATE_PER_SEC: f32 = 10.0;
const CONTROL_RATE_BURST: f32 = 20.0;
/// Own liveries (`UploadLivery`, `RequestLivery`): chunks of 256 KiB, so a
/// slower rate than control traffic, but a bucket of their own so a livery
/// never starves a session's control messages or the other way round.
const LIVERY_RATE_PER_SEC: f32 = 4.0;
const LIVERY_RATE_BURST: f32 = 8.0;
/// Handshakes over UDP from one address that no key vouches for yet: their
/// payload is decoded before the seal is checked (the token in it names the
/// key), so they get a small bucket of their own.
const UDP_HANDSHAKE_RATE_PER_SEC: f32 = 10.0;
const UDP_HANDSHAKE_RATE_BURST: f32 = 20.0;
/// Disconnect a connection after this many rate-limit/protocol violations.
const MAX_VIOLATIONS: u32 = 200;
/// What a protocol violation (a message before login, a second
/// `Authenticate`, a frame that does not decode) adds to the count.
const PROTOCOL_VIOLATION: u32 = 10;

/// A player name as the server keeps it: control and invisible formatting
/// characters dropped (no forged log lines, no reversed text), trimmed, and
/// cut to `MAX_PLAYER_NAME_CHARS` characters; `FALLBACK_PLAYER_NAME` when
/// nothing is left.
pub(crate) fn sanitize_player_name(name: &str) -> String {
    let is_invisible = |c: char| {
        c.is_control()
            || matches!(c,
                '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{2069}'
                | '\u{FEFF}')
    };
    let cleaned: String = name.chars().filter(|c| !is_invisible(*c)).collect();
    let capped: String = cleaned.trim().chars().take(MAX_PLAYER_NAME_CHARS).collect();
    let capped = capped.trim_end();
    if capped.is_empty() {
        FALLBACK_PLAYER_NAME.to_string()
    } else {
        capped.to_string()
    }
}

/// Why a frame could not be read.
enum FrameError {
    /// The length prefix is above the limit in force; the body is not read.
    TooLarge(usize),
    Io(std::io::Error),
}

/// Reads one length-prefixed frame, refusing a body above `max_len` before
/// anything is allocated for it.
async fn read_frame<R>(reader: &mut R, max_len: usize) -> Result<Vec<u8>, FrameError>
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    reader
        .read_exact(&mut len_buf)
        .await
        .map_err(FrameError::Io)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_len {
        return Err(FrameError::TooLarge(len));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(FrameError::Io)?;
    Ok(buf)
}

/// What became of a frame offered to a connection's queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Queued {
    Sent,
    /// A droppable frame left out: the queue is past its headroom.
    Dropped,
    /// A critical frame found the queue full: the peer is not reading and
    /// the connection is to be closed.
    Full,
    /// The connection's writer is gone.
    Closed,
}

/// Puts a frame on a connection's queue without waiting: the game loop
/// never awaits a peer. A droppable frame only goes in while
/// `DROPPABLE_HEADROOM` slots are free.
fn queue_frame(
    tx: &mpsc::Sender<OutboundFrame>,
    frame: OutboundFrame,
    priority: MessagePriority,
) -> Queued {
    if priority == MessagePriority::Droppable && tx.capacity() < DROPPABLE_HEADROOM {
        return if tx.is_closed() {
            Queued::Closed
        } else {
            Queued::Dropped
        };
    }
    match tx.try_send(frame) {
        Ok(()) => Queued::Sent,
        Err(mpsc::error::TrySendError::Full(_)) => match priority {
            MessagePriority::Critical => Queued::Full,
            MessagePriority::Droppable => Queued::Dropped,
        },
        Err(mpsc::error::TrySendError::Closed(_)) => Queued::Closed,
    }
}

/// Open TCP connections, in all and per IP address, against
/// `MAX_TCP_CONNECTIONS` and `MAX_TCP_CONNECTIONS_PER_ADDRESS`.
#[derive(Default)]
struct ConnectionSlots {
    counts: std::sync::Mutex<SlotCounts>,
}

#[derive(Default)]
struct SlotCounts {
    total: usize,
    per_ip: HashMap<IpAddr, usize>,
}

impl ConnectionSlots {
    /// A slot for a new connection from `ip`, held until it is dropped;
    /// `None` when either limit is reached.
    fn claim(
        self: &Arc<Self>,
        ip: IpAddr,
        max_total: usize,
        max_per_ip: usize,
    ) -> Option<ConnectionSlot> {
        let mut guard = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let counts = &mut *guard;
        let of_ip = counts.per_ip.get(&ip).copied().unwrap_or(0);
        if counts.total >= max_total || of_ip >= max_per_ip {
            return None;
        }
        counts.total += 1;
        counts.per_ip.insert(ip, of_ip + 1);
        Some(ConnectionSlot {
            slots: Arc::clone(self),
            ip,
        })
    }
}

/// One open connection's place in `ConnectionSlots`, given back on drop.
struct ConnectionSlot {
    slots: Arc<ConnectionSlots>,
    ip: IpAddr,
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        let mut guard = self.slots.counts.lock().unwrap_or_else(|e| e.into_inner());
        let counts = &mut *guard;
        counts.total = counts.total.saturating_sub(1);
        let left = match counts.per_ip.get_mut(&self.ip) {
            Some(n) => {
                *n = n.saturating_sub(1);
                *n
            }
            None => 0,
        };
        if left == 0 {
            counts.per_ip.remove(&self.ip);
        }
    }
}

/// Failed logins per IP address: `MAX_FAILED_LOGINS` within
/// `LOGIN_LOCKOUT` of each other lock the address out for `LOGIN_LOCKOUT`.
#[derive(Default)]
struct LoginFailures {
    /// Failures in the current run and the time of the last one.
    by_ip: std::sync::Mutex<HashMap<IpAddr, (u32, Instant)>>,
}

impl LoginFailures {
    fn locked(&self, ip: IpAddr, now: Instant) -> bool {
        self.by_ip
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&ip)
            .is_some_and(|(count, last)| {
                *count >= MAX_FAILED_LOGINS && now.duration_since(*last) < LOGIN_LOCKOUT
            })
    }

    fn record_failure(&self, ip: IpAddr, now: Instant) {
        let mut by_ip = self.by_ip.lock().unwrap_or_else(|e| e.into_inner());
        if by_ip.len() >= 4096 {
            by_ip.retain(|_, (_, last)| now.duration_since(*last) < LOGIN_LOCKOUT);
        }
        let entry = by_ip.entry(ip).or_insert((0, now));
        if now.duration_since(entry.1) >= LOGIN_LOCKOUT {
            entry.0 = 0;
        }
        entry.0 = entry.0.saturating_add(1);
        entry.1 = now;
    }

    fn clear(&self, ip: IpAddr) {
        self.by_ip
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ip);
    }
}

/// Minimal token bucket: refills continuously, allows short bursts.
struct TokenBucket {
    tokens: f32,
    burst: f32,
    rate_per_sec: f32,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(rate_per_sec: f32, burst: f32) -> Self {
        Self {
            tokens: burst,
            burst,
            rate_per_sec,
            last_refill: Instant::now(),
        }
    }

    fn try_take(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f32();
        self.last_refill = now;
        self.tokens = (self.tokens + elapsed * self.rate_per_sec).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Metrics for tracking dropped messages
#[derive(Debug, Default, Clone)]
pub struct TransportMetrics {
    pub tcp_messages_dropped: Arc<AtomicU64>,
    pub udp_messages_dropped: Arc<AtomicU64>,
    pub clients_disconnected_backpressure: Arc<AtomicU64>,
    /// Inbound datagrams refused: by the seal (`crate::udp_seal`): bare,
    /// forged, tampered or replayed; or sealed but carrying a message UDP
    /// does not take (anything but `PlayerInput` and `UdpHandshake`).
    pub udp_datagrams_rejected: Arc<AtomicU64>,
}

impl TransportMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tcp_dropped(&self) -> u64 {
        self.tcp_messages_dropped.load(Ordering::Relaxed)
    }

    pub fn udp_dropped(&self) -> u64 {
        self.udp_messages_dropped.load(Ordering::Relaxed)
    }

    pub fn udp_rejected(&self) -> u64 {
        self.udp_datagrams_rejected.load(Ordering::Relaxed)
    }

    pub fn clients_disconnected(&self) -> u64 {
        self.clients_disconnected_backpressure
            .load(Ordering::Relaxed)
    }
}

/// One connected client as the admin dashboard lists them.
#[derive(Debug, Clone)]
pub struct ConnectionSnapshot {
    pub player_id: PlayerId,
    pub name: String,
    pub address: SocketAddr,
    pub connected_for: Duration,
    pub since_heartbeat: Duration,
    pub in_session: Option<SessionId>,
    pub udp_bound: bool,
    /// The client's own measure of its round trip; `None` from a client
    /// that does not report one, and before its first.
    pub ping_ms: Option<u32>,
    /// The driver profile's id the connection drives under: sent, and
    /// proved by its key where it has one (`crate::driver_keys`).
    pub driver_id: Option<DriverId>,
}

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Serialization error: {0}")]
    Serialization(#[from] rmp_serde::encode::Error),
    #[error("Deserialization error: {0}")]
    Deserialization(#[from] rmp_serde::decode::Error),
    #[error("TLS error: {0}")]
    Tls(#[from] rustls::Error),
    #[error("Connection not found")]
    ConnectionNotFound,
    #[error("Invalid message")]
    InvalidMessage,
    #[error("Queue full - client too slow")]
    QueueFull,
}

/// Outbound frame for a per-connection writer task. `Message` is serialized
/// by the writer; `Serialized` carries pre-encoded bytes so a broadcast can
/// serialize once and fan out cheap `Bytes` clones.
/// A frame is moved once, into the writer's channel; boxing the message
/// would cost an allocation per send to spare the smaller variant.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum OutboundFrame {
    Message(ServerMessage),
    Serialized {
        data: Bytes,
        priority: MessagePriority,
    },
}

/// Inbound event delivered from the transport layer to the game loop.
#[derive(Debug)]
pub enum TransportEvent {
    /// A client message received on an established connection.
    /// Boxed: a `CreateSession` is far larger than the other events.
    Message(ConnectionId, Box<ClientMessage>),
    /// The connection was torn down (stream closed). Carries everything the
    /// game loop needs, captured before the connection maps were cleaned up.
    Disconnected {
        connection_id: ConnectionId,
        player_id: PlayerId,
        session_id: Option<SessionId>,
        /// The player keeps their seat in `session_id` to come back to: the
        /// connection was lost, not ended by the server (a kick).
        keep_seat: bool,
    },
}

/// The `[auth]` policy, swapped in place when the dashboard saves a new one
/// (`TransportLayer::set_auth`); read at each `Authenticate`.
type SharedAuth = Arc<std::sync::RwLock<AuthSettings>>;

#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    pub player_id: PlayerId,
    pub player_name: String,
    /// The driver profile's id the client sent (`Authenticate.driver_id`).
    pub driver_id: Option<crate::data::DriverId>,
    pub connected_at: Instant,
    pub last_heartbeat: Instant,
    /// The round trip the client last reported in a `Heartbeat`, ms.
    pub ping_ms: Option<u32>,
    pub tcp_addr: SocketAddr,
    pub tcp_tx: mpsc::Sender<OutboundFrame>,
    pub in_session: Option<SessionId>,
    /// Token issued in `AuthSuccess`; presenting it in a `UdpHandshake`
    /// binds the sender's UDP address to this connection.
    pub udp_token: String,
    /// The seal every datagram from this client must carry
    /// (`crate::udp_seal`): its key, issued as `AuthSuccess.udp_key`, and
    /// the last sequence number accepted.
    pub udp_seal: Arc<udp_seal::Inbound>,
    /// Bound UDP address, set by a completed `UdpHandshake`. Telemetry is
    /// sent here when present (TCP fallback otherwise).
    pub udp_addr: Option<SocketAddr>,
    /// Signalled to drop the connection from the server's side (the admin
    /// dashboard's kick, a critical frame that found the queue full, a
    /// heartbeat timeout); the reader loop ends, the usual disconnect
    /// cleanup runs and the writer is stopped.
    pub kick: Arc<tokio::sync::Notify>,
    /// Set with `kick` when the server drops the player for good (the
    /// dashboard's kick): the disconnect then gives up their seat instead of
    /// holding it for a reconnect.
    pub release_seat: Arc<AtomicBool>,
}

/// Shared connection registry: every map needed to resolve a connection from
/// a TCP address, player ID, UDP token or UDP address. Cheap to clone (Arcs).
#[derive(Clone)]
struct ConnRegistry {
    connections: Arc<RwLock<HashMap<ConnectionId, ConnectionInfo>>>,
    player_to_connection: Arc<RwLock<HashMap<PlayerId, ConnectionId>>>,
    addr_to_connection: Arc<RwLock<HashMap<SocketAddr, ConnectionId>>>,
    udp_token_to_connection: Arc<RwLock<HashMap<String, ConnectionId>>>,
    udp_addr_to_connection: Arc<RwLock<HashMap<SocketAddr, ConnectionId>>>,
    /// `AuthSuccess.resume_token` -> the player it was issued to. Presented
    /// again in `Authenticate`, it gives a new connection the old player id.
    /// Pruned to the connected players and those holding a seat
    /// ([`TransportLayer::prune_resume_tokens`]).
    resume_tokens: Arc<RwLock<HashMap<String, PlayerId>>>,
    /// Addresses and names refused at `Authenticate` (`crate::admin::bans`).
    bans: crate::admin::bans::BanList,
    /// Each driver id's key (`crate::driver_keys`).
    driver_keys: crate::driver_keys::DriverKeys,
    /// The game loop's tick count (wrapping), stored by the loop every tick
    /// and echoed in `HeartbeatAck`.
    server_tick: Arc<std::sync::atomic::AtomicU32>,
    /// Failed `Authenticate`s per address, for the lockout.
    login_failures: Arc<LoginFailures>,
}

impl ConnRegistry {
    fn new() -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
            player_to_connection: Arc::new(RwLock::new(HashMap::new())),
            addr_to_connection: Arc::new(RwLock::new(HashMap::new())),
            udp_token_to_connection: Arc::new(RwLock::new(HashMap::new())),
            udp_addr_to_connection: Arc::new(RwLock::new(HashMap::new())),
            resume_tokens: Arc::new(RwLock::new(HashMap::new())),
            bans: crate::admin::bans::BanList::default(),
            driver_keys: crate::driver_keys::DriverKeys::default(),
            server_tick: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            login_failures: Arc::new(LoginFailures::default()),
        }
    }

    /// Remove a connection from every map. Returns the removed info.
    async fn remove_connection(&self, connection_id: ConnectionId) -> Option<ConnectionInfo> {
        let conn = self.connections.write().await.remove(&connection_id)?;
        self.addr_to_connection.write().await.remove(&conn.tcp_addr);
        // A resumed player may already be mapped to their new connection.
        {
            let mut players = self.player_to_connection.write().await;
            if players.get(&conn.player_id) == Some(&connection_id) {
                players.remove(&conn.player_id);
            }
        }
        self.udp_token_to_connection
            .write()
            .await
            .remove(&conn.udp_token);
        if let Some(udp_addr) = conn.udp_addr {
            self.udp_addr_to_connection.write().await.remove(&udp_addr);
        }
        Some(conn)
    }
}

pub struct TransportLayer {
    // Connection tracking
    registry: ConnRegistry,

    // Network sockets
    tcp_listener: Option<TcpListener>,
    udp_socket: Arc<UdpSocket>,
    tls_acceptor: Option<TlsAcceptor>,
    tcp_local_addr: SocketAddr,
    udp_local_addr: SocketAddr,

    // Channels for communication (bounded). `event_rx` can be taken out of
    // the transport (see `take_event_receiver`) so the game loop can drain
    // inbound events without holding any transport lock. Both TCP reads and
    // handshake-bound UDP packets feed this channel.
    event_rx: Option<mpsc::Receiver<TransportEvent>>,
    event_tx: mpsc::Sender<TransportEvent>,

    // Outbound UDP queue (TCP uses per-connection channels). Carries
    // pre-serialized bytes so a broadcast can serialize once and fan out.
    udp_out_tx: mpsc::Sender<(SocketAddr, Bytes)>,
    udp_out_rx: mpsc::Receiver<(SocketAddr, Bytes)>,

    // Shutdown channel (unbounded - low volume, critical)
    shutdown_tx: mpsc::UnboundedSender<()>,
    #[allow(dead_code)]
    shutdown_rx: Option<mpsc::UnboundedReceiver<()>>,

    heartbeat_timeout: Duration,

    // Token validation policy for `Authenticate`
    auth: SharedAuth,

    // Metrics
    pub metrics: TransportMetrics,
}

impl TransportLayer {
    pub async fn new(
        tcp_bind: &str,
        udp_bind: &str,
        tls_cert_path: &str,
        tls_key_path: &str,
        require_tls: bool,
        heartbeat_timeout_ms: u64,
        auth: AuthSettings,
    ) -> Result<Self, TransportError> {
        if auth.mode == AuthMode::Dev {
            warn!("Auth mode: dev — all tokens accepted. Do not use in production.");
        } else if auth.tokens.is_empty() {
            warn!("Auth mode: token, but no tokens configured — every client will be rejected");
        }
        // Setup TCP with TLS
        let tcp_listener = TcpListener::bind(tcp_bind).await?;
        let tcp_local_addr = tcp_listener.local_addr()?;
        debug!("TCP listener bound to {}", tcp_local_addr);

        // Setup UDP
        let udp_socket = Arc::new(UdpSocket::bind(udp_bind).await?);
        let udp_local_addr = udp_socket.local_addr()?;
        debug!("UDP socket bound to {}", udp_local_addr);

        // No certificate paths configured at all: TLS is deliberately off
        // (the development default). Only an announcement is warranted — the
        // warning below is for paths that are set but unusable.
        let tls_configured = !tls_cert_path.trim().is_empty() && !tls_key_path.trim().is_empty();
        if !tls_configured {
            if require_tls {
                error!("✗ FATAL: network.require_tls = true but no TLS certificate/key paths are configured");
                return Err(TransportError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "TLS is required but network.tls_cert_path/tls_key_path are empty",
                )));
            }
            info!("TLS disabled: no certificate configured, accepting plaintext connections");
        }

        // Load TLS configuration
        let tls_acceptor = match Self::load_tls_config(tls_cert_path, tls_key_path) {
            Ok(config) => {
                debug!("✓ TLS configuration loaded successfully");
                debug!("  Certificate: {}", tls_cert_path);
                debug!("  Private key: {}", tls_key_path);
                if require_tls {
                    debug!("  TLS mode: REQUIRED (enforcement: fail if unavailable)");
                } else {
                    debug!("  TLS mode: ENABLED (enforcement: optional, currently active)");
                }
                Some(TlsAcceptor::from(Arc::new(config)))
            }
            Err(e) => {
                if require_tls {
                    error!("✗ FATAL: TLS is required but failed to load");
                    error!("  Certificate path: {}", tls_cert_path);
                    error!("  Private key path: {}", tls_key_path);
                    error!("  Error: {}", e);
                    error!("  Set network.require_tls = false in config to allow plaintext connections");
                    return Err(e);
                } else if tls_configured {
                    warn!("⚠ TLS configuration failed to load: {}", e);
                    warn!("  Certificate path: {}", tls_cert_path);
                    warn!("  Private key path: {}", tls_key_path);
                    warn!("  TLS mode: OPTIONAL (accepting plaintext connections)");
                    warn!("  For production, set network.require_tls = true and provide valid certificates");
                    None
                } else {
                    // Already announced above: TLS is off by configuration.
                    None
                }
            }
        };

        // Create bounded channels
        let (event_tx, event_rx) = mpsc::channel(TCP_INBOUND_CHANNEL_SIZE);
        let (udp_out_tx, udp_out_rx) = mpsc::channel(UDP_OUTBOUND_CHANNEL_SIZE);
        let (shutdown_tx, shutdown_rx) = mpsc::unbounded_channel();

        Ok(Self {
            registry: ConnRegistry::new(),
            tcp_listener: Some(tcp_listener),
            udp_socket,
            tls_acceptor,
            tcp_local_addr,
            udp_local_addr,
            event_rx: Some(event_rx),
            event_tx,
            udp_out_tx,
            udp_out_rx,
            shutdown_tx,
            shutdown_rx: Some(shutdown_rx),
            heartbeat_timeout: Duration::from_millis(heartbeat_timeout_ms),
            auth: Arc::new(std::sync::RwLock::new(auth)),
            metrics: TransportMetrics::new(),
        })
    }

    fn load_tls_config(cert_path: &str, key_path: &str) -> Result<TlsConfig, TransportError> {
        // Load certificates
        let cert_file = File::open(cert_path)?;
        let mut cert_reader = BufReader::new(cert_file);
        let certs: Vec<CertificateDer> =
            rustls_pemfile::certs(&mut cert_reader).collect::<Result<Vec<_>, _>>()?;

        if certs.is_empty() {
            return Err(TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "No certificates found in cert file",
            )));
        }

        // Load private key
        let key_file = File::open(key_path)?;
        let mut key_reader = BufReader::new(key_file);
        let key = rustls_pemfile::private_key(&mut key_reader)?.ok_or_else(|| {
            TransportError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "No private key found in key file",
            ))
        })?;

        let config = TlsConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)?;

        Ok(config)
    }

    pub async fn start(&mut self) {
        // Spawn TCP acceptor
        if let Some(listener) = self.tcp_listener.take() {
            let event_tx = self.event_tx.clone();
            let tls_acceptor = self.tls_acceptor.clone();
            let registry = self.registry.clone();
            let auth = self.auth.clone();
            let udp_port = self.udp_local_addr.port();

            tokio::spawn(async move {
                Self::tcp_acceptor(listener, event_tx, tls_acceptor, registry, auth, udp_port)
                    .await;
            });
        }

        // Spawn UDP receiver (resolves handshakes and routes bound-address
        // messages into the shared event channel)
        let udp_socket = Arc::clone(&self.udp_socket);
        let registry = self.registry.clone();
        let event_tx = self.event_tx.clone();
        let udp_out_tx = self.udp_out_tx.clone();
        let metrics = self.metrics.clone();
        tokio::spawn(async move {
            Self::udp_receiver(udp_socket, registry, event_tx, udp_out_tx, metrics).await;
        });

        // Spawn UDP sender
        let udp_socket = Arc::clone(&self.udp_socket);
        let mut udp_out_rx = std::mem::replace(&mut self.udp_out_rx, mpsc::channel(1).1);
        let metrics = self.metrics.clone();
        tokio::spawn(async move {
            Self::udp_sender(udp_socket, &mut udp_out_rx, metrics).await;
        });
    }

    async fn tcp_acceptor(
        listener: TcpListener,
        event_tx: mpsc::Sender<TransportEvent>,
        tls_acceptor: Option<TlsAcceptor>,
        registry: ConnRegistry,
        auth: SharedAuth,
        udp_port: u16,
    ) {
        let slots = Arc::new(ConnectionSlots::default());
        let mut refused: u64 = 0;
        loop {
            match listener.accept().await {
                Ok((stream, addr)) => {
                    let Some(slot) = slots.claim(
                        addr.ip(),
                        MAX_TCP_CONNECTIONS,
                        MAX_TCP_CONNECTIONS_PER_ADDRESS,
                    ) else {
                        refused += 1;
                        if refused % 100 == 1 {
                            warn!(
                                "Refusing TCP connection from {}: connection limit reached ({} refused so far)",
                                addr, refused
                            );
                        }
                        drop(stream);
                        continue;
                    };
                    debug!("New TCP connection from {}", addr);
                    let event_tx = event_tx.clone();
                    let tls_acceptor = tls_acceptor.clone();
                    let registry = registry.clone();
                    let auth = auth.clone();

                    tokio::spawn(async move {
                        // Held for as long as the connection is open.
                        let _slot = slot;
                        if let Err(e) = Self::handle_tcp_connection(
                            stream,
                            addr,
                            event_tx,
                            tls_acceptor,
                            registry,
                            auth,
                            udp_port,
                        )
                        .await
                        {
                            error!("TCP connection error: {}", e);
                        }
                    });
                }
                Err(e) => {
                    error!("Failed to accept TCP connection: {}", e);
                    tokio::time::sleep(ACCEPT_ERROR_BACKOFF).await;
                }
            }
        }
    }

    async fn handle_tcp_connection(
        stream: TcpStream,
        addr: SocketAddr,
        event_tx: mpsc::Sender<TransportEvent>,
        tls_acceptor: Option<TlsAcceptor>,
        registry: ConnRegistry,
        auth: SharedAuth,
        udp_port: u16,
    ) -> Result<(), TransportError> {
        // Generate unique connection ID
        let connection_id = Uuid::new_v4();
        // The TLS handshake and the `Authenticate` both have to be done by
        // then: a connection that never logs in does not stay.
        let auth_deadline = tokio::time::Instant::now() + AUTH_DEADLINE;

        // Create per-connection send channel (BOUNDED)
        let (conn_tx, conn_rx) = mpsc::channel::<OutboundFrame>(PER_CLIENT_TCP_CHANNEL_SIZE);

        // Handle TLS if available
        if let Some(acceptor) = tls_acceptor {
            match tokio::time::timeout_at(auth_deadline, acceptor.accept(stream)).await {
                Err(_) => {
                    debug!("TLS handshake from {} timed out", addr);
                    Ok(())
                }
                Ok(Ok(tls_stream)) => {
                    debug!("TLS connection established for {}", addr);
                    Self::handle_stream(
                        tls_stream,
                        addr,
                        connection_id,
                        conn_tx,
                        conn_rx,
                        event_tx,
                        registry,
                        auth,
                        udp_port,
                        auth_deadline,
                    )
                    .await
                }
                Ok(Err(e)) => {
                    error!("TLS handshake failed for {}: {}", addr, e);
                    Err(TransportError::Io(std::io::Error::other(format!(
                        "TLS handshake failed: {}",
                        e
                    ))))
                }
            }
        } else {
            // Non-TLS connection
            Self::handle_stream(
                stream,
                addr,
                connection_id,
                conn_tx,
                conn_rx,
                event_tx,
                registry,
                auth,
                udp_port,
                auth_deadline,
            )
            .await
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_stream<S>(
        stream: S,
        addr: SocketAddr,
        connection_id: ConnectionId,
        conn_tx: mpsc::Sender<OutboundFrame>,
        mut conn_rx: mpsc::Receiver<OutboundFrame>,
        event_tx: mpsc::Sender<TransportEvent>,
        registry: ConnRegistry,
        auth: SharedAuth,
        udp_port: u16,
        auth_deadline: tokio::time::Instant,
    ) -> Result<(), TransportError>
    where
        S: AsyncReadExt + AsyncWriteExt + Unpin + Send + 'static,
    {
        // Split into reader and writer
        let (mut reader, mut writer) = tokio::io::split(stream);

        // Spawn writer task
        let writer_addr = addr;
        let mut writer_task = tokio::spawn(async move {
            while let Some(frame) = conn_rx.recv().await {
                // Message frames are serialized here; Serialized frames carry
                // pre-encoded bytes (same rmp_serde named encoding) already.
                let data: Bytes = match frame {
                    OutboundFrame::Message(msg) => match rmp_serde::to_vec_named(&msg) {
                        Ok(data) => Bytes::from(data),
                        Err(e) => {
                            error!("Failed to serialize message: {}", e);
                            break;
                        }
                    },
                    OutboundFrame::Serialized { data, .. } => data,
                };
                // Write length prefix (4 bytes) then data
                let len = data.len() as u32;
                if writer.write_all(&len.to_be_bytes()).await.is_err() {
                    break;
                }
                if writer.write_all(&data).await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
            debug!("Writer task closed for {}", writer_addr);
        });

        // Reader task (runs in this function)
        // Read with length-prefix framing
        let mut authenticated = false;
        let mut input_bucket = TokenBucket::new(INPUT_RATE_PER_SEC, INPUT_RATE_BURST);
        let mut control_bucket = TokenBucket::new(CONTROL_RATE_PER_SEC, CONTROL_RATE_BURST);
        let mut livery_bucket = TokenBucket::new(LIVERY_RATE_PER_SEC, LIVERY_RATE_BURST);
        let mut violations: u32 = 0;
        // Only the first frame that does not decode is logged at warn: a
        // peer sending garbage must not fill the log.
        let mut logged_undecodable = false;

        let kick = Arc::new(tokio::sync::Notify::new());
        let release_seat = Arc::new(AtomicBool::new(false));
        // A driver id sent with a key, waiting for `ProveDriverKey`: the id,
        // the key and the challenge it has to sign.
        let mut pending_key: Option<(crate::data::DriverId, String, String)> = None;
        loop {
            // One frame; or the server drops the connection (a kick, a full
            // queue, a heartbeat timeout); or it has not logged in in time.
            let max_len = if authenticated {
                MAX_FRAME_BYTES
            } else {
                MAX_PRE_AUTH_FRAME_BYTES
            };
            let read = tokio::select! {
                r = read_frame(&mut reader, max_len) => r,
                _ = kick.notified() => {
                    debug!("Connection {} dropped by the server", addr);
                    break;
                }
                _ = tokio::time::sleep_until(auth_deadline), if !authenticated => {
                    debug!(
                        "Connection {} did not authenticate within {:?}",
                        addr, AUTH_DEADLINE
                    );
                    break;
                }
            };
            let msg_buf = match read {
                Ok(buf) => buf,
                Err(FrameError::TooLarge(len)) => {
                    warn!(
                        "Message too large from {}: {} bytes (limit {})",
                        addr, len, max_len
                    );
                    break;
                }
                Err(FrameError::Io(e)) => {
                    if e.kind() != std::io::ErrorKind::UnexpectedEof {
                        debug!("Connection closed by {}: {}", addr, e);
                    } else {
                        debug!("Connection closed by client: {}", addr);
                    }
                    break;
                }
            };

            let mut msg = match rmp_serde::from_slice::<ClientMessage>(&msg_buf) {
                Ok(msg) => msg,
                Err(e) => {
                    // Counted like any protocol violation; the error is
                    // printed with `{:?}` so text from the frame cannot
                    // start a log line of its own.
                    violations += PROTOCOL_VIOLATION;
                    if !logged_undecodable {
                        logged_undecodable = true;
                        warn!(
                            "Failed to deserialize message from {}: {:?} (further ones from this connection are logged at debug)",
                            addr, e
                        );
                    } else {
                        debug!("Failed to deserialize message from {}: {:?}", addr, e);
                    }
                    if violations >= MAX_VIOLATIONS {
                        warn!(
                            "Disconnecting {} after {} protocol violations",
                            addr, violations
                        );
                        break;
                    }
                    continue;
                }
            };

            // Rate limiting: high-frequency input gets its own
            // (generous) bucket; control traffic a strict one.
            let bucket = match &msg {
                ClientMessage::PlayerInput { .. } | ClientMessage::Heartbeat { .. } => {
                    &mut input_bucket
                }
                ClientMessage::UploadLivery { .. } | ClientMessage::RequestLivery { .. } => {
                    &mut livery_bucket
                }
                _ => &mut control_bucket,
            };
            if !bucket.try_take() {
                violations += 1;
                if violations >= MAX_VIOLATIONS {
                    warn!(
                        "Disconnecting {} after {} rate-limit violations",
                        addr, violations
                    );
                    break;
                }
                if violations % 50 == 1 {
                    warn!("Rate limiting {} ({} violations)", addr, violations);
                }
                continue;
            }

            // Everything except Authenticate requires a
            // completed authentication first.
            if !authenticated && !matches!(&msg, ClientMessage::Authenticate { .. }) {
                violations += PROTOCOL_VIOLATION;
                warn!(
                    "Dropping pre-auth message from {}: {:?}",
                    addr,
                    std::mem::discriminant(&msg)
                );
                if violations >= MAX_VIOLATIONS {
                    break;
                }
                continue;
            }

            // One login per connection: a second `Authenticate` would make
            // a second player whose lobby entry nothing removes.
            if authenticated && matches!(&msg, ClientMessage::Authenticate { .. }) {
                violations += PROTOCOL_VIOLATION;
                warn!("Refusing a second Authenticate from {}", addr);
                let _ = conn_tx.try_send(OutboundFrame::Message(ServerMessage::Error {
                    code: 409,
                    message: "Already logged in on this connection".to_string(),
                }));
                if violations >= MAX_VIOLATIONS {
                    break;
                }
                continue;
            }

            // The name is cleaned once, here: the registry, the log and the
            // game loop (which gets this message) all see the same one.
            if let ClientMessage::Authenticate { player_name, .. } = &mut msg {
                *player_name = sanitize_player_name(player_name);
            }

            // Handle authentication - register connection
            if let ClientMessage::Authenticate {
                token,
                player_name,
                protocol_version,
                resume_token,
                driver_id,
                driver_key,
            } = &msg
            {
                if *protocol_version != PROTOCOL_VERSION {
                    warn!(
                        "Rejecting authentication from {} (protocol version {} != server {})",
                        addr, protocol_version, PROTOCOL_VERSION
                    );
                    let _ = conn_tx
                        .send(OutboundFrame::Message(ServerMessage::AuthFailure {
                            reason: format!(
                                "protocol version mismatch: server speaks v{}, client sent v{} — please update your client",
                                PROTOCOL_VERSION, protocol_version
                            ),
                        }))
                        .await;
                    break;
                }
                let now = Instant::now();
                if registry.login_failures.locked(addr.ip(), now) {
                    warn!(
                        "Rejecting authentication from {} (too many failed logins)",
                        addr
                    );
                    let _ = conn_tx
                        .send(OutboundFrame::Message(ServerMessage::AuthFailure {
                            reason: "too many failed logins from your address: try again later"
                                .to_string(),
                        }))
                        .await;
                    break;
                }
                let token_ok = {
                    let auth = auth.read().unwrap_or_else(|e| e.into_inner());
                    match auth.mode {
                        AuthMode::Dev => true,
                        // Every configured token is compared, each in
                        // constant time.
                        AuthMode::Token => {
                            !token.is_empty()
                                && auth
                                    .tokens
                                    .iter()
                                    .fold(false, |ok, t| crate::admin::secrets_equal(t, token) | ok)
                        }
                    }
                };
                if !token_ok {
                    registry.login_failures.record_failure(addr.ip(), now);
                    warn!("Rejecting authentication from {} (invalid token)", addr);
                    let _ = conn_tx
                        .send(OutboundFrame::Message(ServerMessage::AuthFailure {
                            reason: "invalid token".to_string(),
                        }))
                        .await;
                    break;
                }
                registry.login_failures.clear(addr.ip());
                if let Some(ban) = registry.bans.check(addr.ip(), player_name) {
                    warn!(
                        "Rejecting authentication from {} ({}): banned",
                        addr, player_name
                    );
                    let _ = conn_tx
                        .send(OutboundFrame::Message(ServerMessage::AuthFailure {
                            reason: format!("you are banned from this server: {}", ban.reason),
                        }))
                        .await;
                    break;
                }
                authenticated = true;
                // A known resume token is the same
                // player again: their id, and with
                // it their seat in a session.
                let resumed = match resume_token.as_deref() {
                    Some(t) if !t.is_empty() => registry
                        .resume_tokens
                        .read()
                        .await
                        .get(t)
                        .map(|pid| (*pid, t.to_string())),
                    _ => None,
                };
                let resuming = resumed.is_some();
                let (player_id, resume_token) =
                    resumed.unwrap_or_else(|| (Uuid::new_v4(), Uuid::new_v4().to_string()));
                registry
                    .resume_tokens
                    .write()
                    .await
                    .insert(resume_token.clone(), player_id);
                let udp_token = Uuid::new_v4().to_string();
                let udp_key = udp_seal::generate_key();
                // A driver id with a key counts once
                // its proof arrives; one without a
                // key only while no key has it here.
                let (driver_id, key_challenge) = match (*driver_id, driver_key) {
                    (Some(id), Some(key)) => {
                        let challenge = crate::driver_keys::challenge();
                        pending_key = Some((id, key.clone(), challenge.clone()));
                        (None, challenge)
                    }
                    (Some(id), None) if registry.driver_keys.key_of(id).is_some() => {
                        let _ = conn_tx.try_send(OutboundFrame::Message(
                            ServerMessage::ServerNotice {
                                message: "This driver's records here belong to its key, which your client did not send: racing without them".to_string(),
                            },
                        ));
                        (None, String::new())
                    }
                    (id, _) => (id, String::new()),
                };
                let conn_info = ConnectionInfo {
                    player_id,
                    player_name: player_name.clone(),
                    driver_id,
                    connected_at: Instant::now(),
                    last_heartbeat: Instant::now(),
                    ping_ms: None,
                    tcp_addr: addr,
                    tcp_tx: conn_tx.clone(),
                    in_session: None,
                    udp_token: udp_token.clone(),
                    udp_seal: Arc::new(udp_seal::Inbound::new(&udp_key)),
                    udp_addr: None,
                    kick: Arc::clone(&kick),
                    release_seat: Arc::clone(&release_seat),
                };

                registry
                    .connections
                    .write()
                    .await
                    .insert(connection_id, conn_info.clone());
                registry
                    .addr_to_connection
                    .write()
                    .await
                    .insert(addr, connection_id);
                // Also track player_id -> connection_id mapping for broadcast lookups
                let replaced = registry
                    .player_to_connection
                    .write()
                    .await
                    .insert(player_id, connection_id);
                // The player is back before the old
                // connection timed out: it is dropped
                // now, its seat kept for this one.
                if let Some(old) = replaced.filter(|c| *c != connection_id) {
                    if let Some(old_conn) = registry.connections.read().await.get(&old) {
                        old_conn.kick.notify_one();
                    }
                }
                registry
                    .udp_token_to_connection
                    .write()
                    .await
                    .insert(udp_token.clone(), connection_id);
                debug!(
                    "Player {} authenticated as {} (connection: {}, resumed: {})",
                    player_name, player_id, connection_id, resuming
                );

                // Send auth success response
                let response = ServerMessage::AuthSuccess(AuthSuccessData {
                    player_id,
                    server_version: 1,
                    protocol_version: PROTOCOL_VERSION,
                    udp_token,
                    udp_port,
                    udp_key,
                    resume_token,
                    key_challenge,
                });
                // Critical message: the queue holds at most a notice
                // here, so a full one means the client is gone.
                if conn_tx.try_send(OutboundFrame::Message(response)).is_err() {
                    warn!(
                        "Failed to send AuthSuccess to slow client {}, disconnecting",
                        addr
                    );
                    break;
                }
            } else if let ClientMessage::ProveDriverKey { signature } = &msg {
                // Checked here, in order: a join sent
                // after it sees the id.
                let notice = match pending_key.take() {
                    Some((id, key, challenge))
                        if crate::driver_keys::verify(&key, &challenge, id, signature) =>
                    {
                        match registry.driver_keys.bind(id, &key) {
                            crate::driver_keys::Binding::Taken => Some("This driver id belongs to another key on this server: racing without it"),
                            _ => {
                                if let Some(conn) = registry
                                    .connections
                                    .write()
                                    .await
                                    .get_mut(&connection_id)
                                {
                                    conn.driver_id = Some(id);
                                }
                                debug!("Driver {} proved its key ({})", id, addr);
                                None
                            }
                        }
                    }
                    Some(_) => Some(
                        "Your driver key's proof did not check out: racing without your driver id",
                    ),
                    None => None,
                };
                if let Some(message) = notice {
                    warn!("{}: {}", addr, message);
                    let _ = conn_tx.try_send(OutboundFrame::Message(ServerMessage::ServerNotice {
                        message: message.to_string(),
                    }));
                }
                continue;
            } else if let ClientMessage::Heartbeat { ping_ms, .. } = &msg {
                // Update last heartbeat time
                if let Some(conn) = registry.connections.write().await.get_mut(&connection_id) {
                    conn.last_heartbeat = Instant::now();
                    if ping_ms.is_some() {
                        conn.ping_ms = *ping_ms;
                    }
                }

                // Send heartbeat ack (droppable - can be skipped if queue full)
                let response = ServerMessage::HeartbeatAck {
                    server_tick: registry
                        .server_tick
                        .load(std::sync::atomic::Ordering::Relaxed),
                };
                let _ = conn_tx.try_send(OutboundFrame::Message(response));
            }

            if event_tx
                .send(TransportEvent::Message(connection_id, Box::new(msg)))
                .await
                .is_err()
            {
                error!("Failed to send message to handler");
                break;
            }
        }

        // Capture the connection info, clean up the maps immediately, then
        // notify the game loop with everything it needs to remove the player.
        // No sleep, no lookup race: the event carries the captured info.
        if let Some(conn) = registry.remove_connection(connection_id).await {
            debug!(
                "Connection cleaned up: {} (player: {}, session: {:?})",
                addr, conn.player_name, conn.in_session
            );
            let _ = event_tx
                .send(TransportEvent::Disconnected {
                    connection_id,
                    player_id: conn.player_id,
                    session_id: conn.in_session,
                    keep_seat: !conn.release_seat.load(Ordering::Relaxed),
                })
                .await;
        }

        // The writer puts what is still queued (an `AuthFailure`, a kick's
        // notice) on the wire, then stops; one stuck on a peer that does not
        // read is stopped after `WRITER_GRACE`, which closes the socket.
        drop(conn_tx);
        if tokio::time::timeout(WRITER_GRACE, &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }

        Ok(())
    }

    /// The seal a connection's datagrams must carry.
    async fn udp_seal_of(
        registry: &ConnRegistry,
        conn_id: ConnectionId,
    ) -> Option<Arc<udp_seal::Inbound>> {
        registry
            .connections
            .read()
            .await
            .get(&conn_id)
            .map(|c| Arc::clone(&c.udp_seal))
    }

    /// Receive UDP datagrams. Every inbound datagram must be sealed
    /// (`crate::udp_seal`); anything else is counted and dropped. A datagram
    /// from a bound address is checked under the bound connection's key
    /// before its payload is decoded. One from anywhere else (or under
    /// another key) can only be a `UdpHandshake`: its token names the
    /// connection whose key has to verify it, and once it does the sender's
    /// address is bound to that connection (and acked over UDP). UDP carries
    /// `PlayerInput` and the handshake only: any other message is dropped,
    /// so control traffic stays on TCP and its rate limit. Inputs are
    /// rate-limited per connection once their seal holds, so a forged source
    /// address cannot spend a player's allowance.
    async fn udp_receiver(
        socket: Arc<UdpSocket>,
        registry: ConnRegistry,
        event_tx: mpsc::Sender<TransportEvent>,
        udp_out_tx: mpsc::Sender<(SocketAddr, Bytes)>,
        metrics: TransportMetrics,
    ) {
        let mut buf = vec![0u8; 2048];
        // Per-connection rate limiting, mirroring the TCP input bucket.
        let mut input_buckets: HashMap<ConnectionId, TokenBucket> = HashMap::new();
        // Handshakes from addresses no key vouches for yet, charged before
        // the payload is decoded.
        let mut handshake_buckets: HashMap<SocketAddr, TokenBucket> = HashMap::new();
        loop {
            let (n, addr) = match socket.recv_from(&mut buf).await {
                Ok(received) => received,
                Err(e) => {
                    debug!("UDP receive error: {}", e);
                    continue;
                }
            };

            let (seq, tag, payload) = match udp_seal::split(&buf[..n]) {
                Ok(parts) => parts,
                Err(_) => {
                    metrics
                        .udp_datagrams_rejected
                        .fetch_add(1, Ordering::Relaxed);
                    debug!("Dropping unsealed UDP datagram from {}", addr);
                    continue;
                }
            };

            // A bound address: its connection's key decides, before
            // anything in the payload is decoded.
            let bound = registry
                .udp_addr_to_connection
                .read()
                .await
                .get(&addr)
                .copied();
            let mut sealed_by = None;
            if let Some(conn_id) = bound {
                if let Some(seal) = Self::udp_seal_of(&registry, conn_id).await {
                    match seal.accept(seq, tag, payload) {
                        Ok(()) => sealed_by = Some(conn_id),
                        // Under another key: perhaps a new connection's
                        // handshake from the same socket, tried below.
                        Err(udp_seal::Reject::BadTag) => {}
                        Err(why) => {
                            metrics
                                .udp_datagrams_rejected
                                .fetch_add(1, Ordering::Relaxed);
                            debug!(
                                "Dropping UDP datagram from {} for connection {}: {:?}",
                                addr, conn_id, why
                            );
                            continue;
                        }
                    }
                }
            }

            let (conn_id, msg) = match sealed_by {
                Some(conn_id) => match rmp_serde::from_slice::<ClientMessage>(payload) {
                    Ok(msg) => (conn_id, msg),
                    Err(e) => {
                        debug!("Failed to deserialize UDP message from {}: {:?}", addr, e);
                        continue;
                    }
                },
                None => {
                    if handshake_buckets.len() > 4096 {
                        handshake_buckets.clear();
                    }
                    let bucket = handshake_buckets.entry(addr).or_insert_with(|| {
                        TokenBucket::new(UDP_HANDSHAKE_RATE_PER_SEC, UDP_HANDSHAKE_RATE_BURST)
                    });
                    if !bucket.try_take() {
                        continue;
                    }
                    let token = match rmp_serde::from_slice::<ClientMessage>(payload) {
                        Ok(ClientMessage::UdpHandshake { token }) => token,
                        _ => {
                            metrics
                                .udp_datagrams_rejected
                                .fetch_add(1, Ordering::Relaxed);
                            debug!("Dropping UDP datagram from unbound address {}", addr);
                            continue;
                        }
                    };
                    let conn_id = registry
                        .udp_token_to_connection
                        .read()
                        .await
                        .get(&token)
                        .copied();
                    let Some(conn_id) = conn_id else {
                        debug!("UDP handshake from {} with unknown token", addr);
                        continue;
                    };
                    let Some(seal) = Self::udp_seal_of(&registry, conn_id).await else {
                        continue;
                    };
                    if let Err(why) = seal.accept(seq, tag, payload) {
                        metrics
                            .udp_datagrams_rejected
                            .fetch_add(1, Ordering::Relaxed);
                        debug!(
                            "Dropping UDP datagram from {} for connection {}: {:?}",
                            addr, conn_id, why
                        );
                        continue;
                    }
                    (conn_id, ClientMessage::UdpHandshake { token })
                }
            };

            if input_buckets.len() > 4096 {
                input_buckets.clear();
            }
            let bucket = input_buckets
                .entry(conn_id)
                .or_insert_with(|| TokenBucket::new(INPUT_RATE_PER_SEC, INPUT_RATE_BURST));
            if !bucket.try_take() {
                continue;
            }

            if let ClientMessage::UdpHandshake { token } = &msg {
                // From a bound address, a handshake must name that
                // address's own connection.
                let named = registry
                    .udp_token_to_connection
                    .read()
                    .await
                    .get(token)
                    .copied();
                if named != Some(conn_id) {
                    continue;
                }
                // Bind (or re-bind) the sender's address.
                let old_addr = {
                    let mut connections = registry.connections.write().await;
                    match connections.get_mut(&conn_id) {
                        Some(conn) => conn.udp_addr.replace(addr),
                        None => continue,
                    }
                };
                {
                    let mut udp_addrs = registry.udp_addr_to_connection.write().await;
                    if let Some(old) = old_addr {
                        if old != addr {
                            udp_addrs.remove(&old);
                        }
                    }
                    udp_addrs.insert(addr, conn_id);
                }
                debug!("UDP address {} bound to connection {}", addr, conn_id);
                match rmp_serde::to_vec_named(&ServerMessage::UdpHandshakeAck) {
                    Ok(ack) => {
                        let _ = udp_out_tx.try_send((addr, Bytes::from(ack)));
                    }
                    Err(e) => error!("Failed to serialize UdpHandshakeAck: {}", e),
                }
                continue;
            }

            if !matches!(msg, ClientMessage::PlayerInput { .. }) {
                metrics
                    .udp_datagrams_rejected
                    .fetch_add(1, Ordering::Relaxed);
                debug!(
                    "Dropping {:?} over UDP from {}: only input travels by UDP",
                    std::mem::discriminant(&msg),
                    addr
                );
                continue;
            }

            if event_tx
                .send(TransportEvent::Message(conn_id, Box::new(msg)))
                .await
                .is_err()
            {
                error!("UDP receiver event channel closed");
                return;
            }
        }
    }

    async fn udp_sender(
        socket: Arc<UdpSocket>,
        rx: &mut mpsc::Receiver<(SocketAddr, Bytes)>,
        _metrics: TransportMetrics,
    ) {
        while let Some((addr, data)) = rx.recv().await {
            if let Err(e) = socket.send_to(&data, addr).await {
                debug!("Failed to send UDP message to {}: {}", addr, e);
            }
        }
    }

    /// Receive the next inbound event (TCP or handshake-bound UDP). Returns
    /// `None` if the receiver was taken out via `take_event_receiver` (or the
    /// channel closed).
    pub async fn recv_event(&mut self) -> Option<TransportEvent> {
        match self.event_rx.as_mut() {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }

    /// Move the inbound event receiver out of the transport layer. Called
    /// once at game-loop startup so message draining needs no transport lock.
    pub fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<TransportEvent>> {
        self.event_rx.take()
    }

    /// The counter `HeartbeatAck.server_tick` reads: the game loop takes it
    /// once and stores its tick count in it every tick.
    pub fn server_tick_handle(&self) -> Arc<std::sync::atomic::AtomicU32> {
        self.registry.server_tick.clone()
    }

    pub async fn send_tcp(
        &self,
        connection_id: ConnectionId,
        msg: ServerMessage,
    ) -> Result<(), TransportError> {
        let priority = msg.priority();
        self.send_frame(connection_id, OutboundFrame::Message(msg), priority)
            .await
    }

    /// Send pre-serialized bytes (rmp_serde named encoding, no length prefix —
    /// the writer task adds it). Mirrors `send_tcp` priority semantics.
    pub async fn send_serialized(
        &self,
        connection_id: ConnectionId,
        data: Bytes,
        priority: MessagePriority,
    ) -> Result<(), TransportError> {
        self.send_frame(
            connection_id,
            OutboundFrame::Serialized { data, priority },
            priority,
        )
        .await
    }

    /// Queues a frame for one connection without waiting on the peer. A
    /// critical frame that finds the queue full closes the connection: the
    /// client is not reading, and the game loop must not stop for it.
    async fn send_frame(
        &self,
        connection_id: ConnectionId,
        frame: OutboundFrame,
        priority: MessagePriority,
    ) -> Result<(), TransportError> {
        // The queue and the kick, taken out so no lock is held past here.
        let (tx, kick) = {
            let connections = self.registry.connections.read().await;
            let Some(conn_info) = connections.get(&connection_id) else {
                return Err(TransportError::ConnectionNotFound);
            };
            (conn_info.tcp_tx.clone(), Arc::clone(&conn_info.kick))
        };
        match queue_frame(&tx, frame, priority) {
            Queued::Sent => Ok(()),
            Queued::Dropped => {
                self.metrics
                    .tcp_messages_dropped
                    .fetch_add(1, Ordering::Relaxed);
                let dropped = self.metrics.tcp_dropped();
                if dropped % 100 == 1 {
                    warn!("TCP queue full for connection {}, dropped droppable message (total dropped: {})",
                        connection_id, dropped);
                }
                Ok(()) // Not an error - dropping is expected behavior
            }
            Queued::Full => {
                warn!(
                    "Critical message could not be queued for connection {}: client is not reading, disconnecting",
                    connection_id
                );
                self.metrics
                    .clients_disconnected_backpressure
                    .fetch_add(1, Ordering::Relaxed);
                kick.notify_one();
                Err(TransportError::QueueFull)
            }
            Queued::Closed => Err(TransportError::ConnectionNotFound),
        }
    }

    /// Send a message over UDP (serialized with the named encoding). Prefer
    /// `send_udp_serialized` on hot paths so serialization happens once.
    pub async fn send_udp(
        &self,
        addr: SocketAddr,
        msg: ServerMessage,
    ) -> Result<(), TransportError> {
        let data = Bytes::from(rmp_serde::to_vec_named(&msg)?);
        self.send_udp_serialized(addr, data)
    }

    /// Send pre-serialized bytes over UDP. Always droppable: the queue never
    /// blocks the caller, and a full queue counts as a dropped message.
    pub fn send_udp_serialized(&self, addr: SocketAddr, data: Bytes) -> Result<(), TransportError> {
        match self.udp_out_tx.try_send((addr, data)) {
            Ok(_) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.metrics
                    .udp_messages_dropped
                    .fetch_add(1, Ordering::Relaxed);
                let dropped = self.metrics.udp_dropped();
                if dropped % 1000 == 1 {
                    warn!(
                        "UDP queue full for addr {}, dropped droppable message (total dropped: {})",
                        addr, dropped
                    );
                }
                Ok(()) // Not an error - dropping is expected behavior
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(TransportError::ConnectionNotFound),
        }
    }

    pub async fn get_connection(&self, connection_id: ConnectionId) -> Option<ConnectionInfo> {
        self.registry
            .connections
            .read()
            .await
            .get(&connection_id)
            .cloned()
    }

    pub async fn get_player_connection(&self, player_id: PlayerId) -> Option<ConnectionId> {
        self.registry
            .player_to_connection
            .read()
            .await
            .get(&player_id)
            .copied()
    }

    /// Resolve a player's connection and (if UDP-handshaken) UDP address in
    /// one pass, without cloning the full `ConnectionInfo`. Used by the
    /// telemetry fan-out to prefer UDP with a TCP fallback.
    pub async fn get_player_route(
        &self,
        player_id: PlayerId,
    ) -> Option<(ConnectionId, Option<SocketAddr>)> {
        let conn_id = self.get_player_connection(player_id).await?;
        let udp_addr = self
            .registry
            .connections
            .read()
            .await
            .get(&conn_id)
            .and_then(|c| c.udp_addr);
        Some((conn_id, udp_addr))
    }

    /// The ban list the authentication step consults.
    pub fn bans(&self) -> crate::admin::bans::BanList {
        self.registry.bans.clone()
    }

    /// The driver keys the authentication step binds and checks.
    pub fn driver_keys(&self) -> crate::driver_keys::DriverKeys {
        self.registry.driver_keys.clone()
    }

    /// Everyone connected, for the admin dashboard.
    pub async fn connection_snapshots(&self) -> Vec<ConnectionSnapshot> {
        let now = Instant::now();
        self.registry
            .connections
            .read()
            .await
            .values()
            .map(|c| ConnectionSnapshot {
                player_id: c.player_id,
                name: c.player_name.clone(),
                address: c.tcp_addr,
                connected_for: now.duration_since(c.connected_at),
                since_heartbeat: now.duration_since(c.last_heartbeat),
                in_session: c.in_session,
                udp_bound: c.udp_addr.is_some(),
                ping_ms: c.ping_ms,
                driver_id: c.driver_id,
            })
            .collect()
    }

    /// Put a new `[auth]` policy in force for every `Authenticate` from now
    /// on; players already in keep their connection.
    pub fn set_auth(&self, auth: AuthSettings) {
        *self.auth.write().unwrap_or_else(|e| e.into_inner()) = auth;
    }

    /// Tell a player why and drop their connection. The reader task ends and
    /// the ordinary disconnect path removes them from their session. False
    /// when nobody by that id is connected.
    pub async fn kick_player(&self, player_id: PlayerId, reason: &str) -> bool {
        let Some(conn_id) = self
            .registry
            .player_to_connection
            .read()
            .await
            .get(&player_id)
            .copied()
        else {
            return false;
        };
        let Some(conn) = self
            .registry
            .connections
            .read()
            .await
            .get(&conn_id)
            .cloned()
        else {
            return false;
        };
        let _ = conn
            .tcp_tx
            .try_send(OutboundFrame::Message(ServerMessage::Error {
                code: 403,
                message: format!("Removed from the server: {}", reason),
            }));
        // Removed for good: no seat held, and no way back in as this player.
        conn.release_seat.store(true, Ordering::Relaxed);
        self.registry
            .resume_tokens
            .write()
            .await
            .retain(|_, pid| *pid != player_id);
        // Give the writer task a moment to put the notice on the wire.
        tokio::time::sleep(Duration::from_millis(100)).await;
        conn.kick.notify_one();
        true
    }

    /// Forget the resume tokens of players who are neither connected nor
    /// `holds_seat`: there is nothing left for them to come back to.
    pub async fn prune_resume_tokens(&self, holds_seat: impl Fn(&PlayerId) -> bool) {
        let connected = self.registry.player_to_connection.read().await;
        self.registry
            .resume_tokens
            .write()
            .await
            .retain(|_, pid| connected.contains_key(pid) || holds_seat(pid));
    }

    pub async fn cleanup_stale_connections(
        &self,
    ) -> Vec<(ConnectionId, PlayerId, Option<SessionId>)> {
        let now = Instant::now();
        let timeout = self.heartbeat_timeout;
        // Use a much longer timeout for lobby players (30 seconds)
        // Only players in racing sessions need strict heartbeat enforcement
        let lobby_timeout = Duration::from_secs(30);

        let to_remove: Vec<ConnectionId> = {
            let connections = self.registry.connections.read().await;
            connections
                .iter()
                .filter_map(|(conn_id, info)| {
                    let elapsed = now.duration_since(info.last_heartbeat);

                    // Use different timeouts based on session state
                    let timeout_to_use = if info.in_session.is_some() {
                        // Strict timeout for players in racing sessions
                        timeout
                    } else {
                        // Lenient timeout for lobby players
                        lobby_timeout
                    };

                    if elapsed > timeout_to_use {
                        warn!(
                            "Connection {} timed out (player: {}, in_session: {}, elapsed: {:?})",
                            conn_id,
                            info.player_name,
                            info.in_session.is_some(),
                            elapsed
                        );
                        Some(*conn_id)
                    } else {
                        None
                    }
                })
                .collect()
        };

        let mut disconnected_players = Vec::new();
        for conn_id in to_remove {
            if let Some(info) = self.registry.remove_connection(conn_id).await {
                // Its reader and writer stop too: the connection is closed,
                // not only forgotten. Already out of the registry, it sends
                // no `Disconnected` of its own.
                info.kick.notify_one();
                disconnected_players.push((conn_id, info.player_id, info.in_session));
            }
        }

        disconnected_players
    }

    pub async fn update_heartbeat(&self, connection_id: ConnectionId) {
        if let Some(info) = self
            .registry
            .connections
            .write()
            .await
            .get_mut(&connection_id)
        {
            info.last_heartbeat = Instant::now();
        }
    }

    pub async fn set_player_session(
        &self,
        connection_id: ConnectionId,
        session_id: Option<SessionId>,
    ) {
        if let Some(info) = self
            .registry
            .connections
            .write()
            .await
            .get_mut(&connection_id)
        {
            info.in_session = session_id;
        }
    }

    /// Actual bound TCP address (useful when binding to port 0 in tests).
    pub fn tcp_local_addr(&self) -> SocketAddr {
        self.tcp_local_addr
    }

    /// Actual bound UDP address (useful when binding to port 0 in tests).
    pub fn udp_local_addr(&self) -> SocketAddr {
        self.udp_local_addr
    }

    pub async fn shutdown(&self) {
        info!("Initiating transport layer shutdown");

        // Send shutdown message to all connected clients
        let connections = self.registry.connections.read().await;
        for conn_info in connections.values() {
            debug!(
                "Sending shutdown notification to player: {}",
                conn_info.player_name
            );
            let _ = conn_info
                .tcp_tx
                .try_send(OutboundFrame::Message(ServerMessage::Error {
                    code: 503,
                    message: "Server is shutting down".to_string(),
                }));
        }
        drop(connections);

        // Signal shutdown to all tasks
        let _ = self.shutdown_tx.send(());

        // Give connections time to send shutdown messages. Only `&self` is
        // borrowed here, so callers can hold a read lock (never the write
        // lock) across this grace period.
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        debug!("Transport layer shutdown complete");
    }

    pub async fn broadcast_tcp(&self, msg: ServerMessage) {
        let priority = msg.priority();
        self.broadcast_frame(OutboundFrame::Message(msg), priority)
            .await
    }

    /// Broadcast pre-serialized bytes to every connection: serialize once,
    /// fan out cheap `Bytes` clones. Mirrors `broadcast_tcp` semantics.
    pub async fn broadcast_serialized(&self, data: Bytes, priority: MessagePriority) {
        self.broadcast_frame(OutboundFrame::Serialized { data, priority }, priority)
            .await
    }

    async fn broadcast_frame(&self, frame: OutboundFrame, priority: MessagePriority) {
        let mut dropped_count = 0;
        let mut failed_critical = 0;
        {
            // Nothing is awaited while the table is read: every frame is
            // queued without waiting on its peer.
            let connections = self.registry.connections.read().await;
            for conn_info in connections.values() {
                match queue_frame(&conn_info.tcp_tx, frame.clone(), priority) {
                    Queued::Sent | Queued::Closed => {}
                    Queued::Dropped => dropped_count += 1,
                    Queued::Full => {
                        failed_critical += 1;
                        conn_info.kick.notify_one();
                    }
                }
            }
        }

        if dropped_count > 0 {
            self.metrics
                .tcp_messages_dropped
                .fetch_add(dropped_count, Ordering::Relaxed);
            debug!(
                "Broadcast dropped {} droppable messages to slow clients",
                dropped_count
            );
        }

        if failed_critical > 0 {
            self.metrics
                .clients_disconnected_backpressure
                .fetch_add(failed_critical, Ordering::Relaxed);
            warn!(
                "Broadcast found {} clients not reading a critical message: disconnecting them",
                failed_critical
            );
        }
    }

    pub fn get_connection_count(&self) -> usize {
        // Use try_read for non-blocking synchronous access
        // Returns 0 if the lock is currently held for writing
        self.registry
            .connections
            .try_read()
            .map(|connections| connections.len())
            .unwrap_or(0)
    }

    pub async fn get_connection_count_async(&self) -> usize {
        self.registry.connections.read().await.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Helper to build a ConnectionInfo for tests
    fn test_connection_info(name: &str, addr: SocketAddr) -> ConnectionInfo {
        let (conn_tx, _) = mpsc::channel(PER_CLIENT_TCP_CHANNEL_SIZE);
        ConnectionInfo {
            player_id: Uuid::new_v4(),
            player_name: name.to_string(),
            driver_id: None,
            connected_at: Instant::now(),
            last_heartbeat: Instant::now(),
            ping_ms: None,
            tcp_addr: addr,
            tcp_tx: conn_tx,
            in_session: None,
            udp_token: Uuid::new_v4().to_string(),
            udp_seal: Arc::new(udp_seal::Inbound::new("test-key")),
            udp_addr: None,
            kick: Arc::new(tokio::sync::Notify::new()),
            release_seat: Arc::new(AtomicBool::new(false)),
        }
    }

    // Helper function to create a minimal TransportLayer for testing
    async fn create_test_transport_layer() -> TransportLayer {
        let (event_tx, event_rx) = mpsc::channel(TCP_INBOUND_CHANNEL_SIZE);
        let (udp_out_tx, udp_out_rx) = mpsc::channel(UDP_OUTBOUND_CHANNEL_SIZE);
        let (shutdown_tx, shutdown_rx) = mpsc::unbounded_channel();

        TransportLayer {
            registry: ConnRegistry::new(),
            tcp_listener: None,
            udp_socket: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
            tls_acceptor: None,
            tcp_local_addr: "127.0.0.1:0".parse().unwrap(),
            udp_local_addr: "127.0.0.1:0".parse().unwrap(),
            event_rx: Some(event_rx),
            event_tx,
            udp_out_tx,
            udp_out_rx,
            shutdown_tx,
            shutdown_rx: Some(shutdown_rx),
            heartbeat_timeout: Duration::from_secs(30),
            auth: Arc::new(std::sync::RwLock::new(AuthSettings::default())),
            metrics: TransportMetrics::new(),
        }
    }

    #[test]
    fn test_token_bucket_allows_burst_then_limits() {
        let mut bucket = TokenBucket::new(10.0, 5.0);
        // Full burst is available immediately
        for _ in 0..5 {
            assert!(bucket.try_take());
        }
        // Bucket is now empty; an immediate take must fail
        assert!(!bucket.try_take());
    }

    #[test]
    fn test_token_bucket_refills_over_time() {
        let mut bucket = TokenBucket::new(1000.0, 2.0);
        assert!(bucket.try_take());
        assert!(bucket.try_take());
        assert!(!bucket.try_take());
        // At 1000 tokens/sec, 10ms refills well over one token
        std::thread::sleep(Duration::from_millis(10));
        assert!(bucket.try_take());
    }

    #[test]
    fn test_unique_connection_ids() {
        // Test that Uuid::new_v4() generates unique IDs
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let id3 = Uuid::new_v4();

        // All IDs should be different
        assert_ne!(id1, id2);
        assert_ne!(id2, id3);
        assert_ne!(id1, id3);
    }

    #[tokio::test]
    async fn test_connection_count_empty() {
        let transport = create_test_transport_layer().await;

        // Test with no connections
        let sync_count = transport.get_connection_count();
        let async_count = transport.get_connection_count_async().await;

        assert_eq!(
            sync_count, 0,
            "Sync count should be 0 for empty connections"
        );
        assert_eq!(
            async_count, 0,
            "Async count should be 0 for empty connections"
        );
        assert_eq!(
            sync_count, async_count,
            "Sync and async counts should match"
        );
    }

    #[tokio::test]
    async fn test_connection_count_with_connections() {
        let transport = create_test_transport_layer().await;

        // Add some mock connections
        {
            let mut connections = transport.registry.connections.write().await;

            for i in 0..3 {
                let addr: SocketAddr = format!("127.0.0.1:{}", 8000 + i).parse().unwrap();
                let conn_id = Uuid::new_v4();
                connections.insert(conn_id, test_connection_info(&format!("Player{}", i), addr));
            }
        }

        // Test with 3 connections
        let sync_count = transport.get_connection_count();
        let async_count = transport.get_connection_count_async().await;

        assert_eq!(sync_count, 3, "Sync count should be 3 with 3 connections");
        assert_eq!(async_count, 3, "Async count should be 3 with 3 connections");
        assert_eq!(
            sync_count, async_count,
            "Sync and async counts should match"
        );
    }

    #[tokio::test]
    async fn test_connection_count_consistency() {
        let transport = create_test_transport_layer().await;

        // Test adding connections one by one and verifying counts match
        for expected_count in 0..=5 {
            let sync_count = transport.get_connection_count();
            let async_count = transport.get_connection_count_async().await;

            assert_eq!(
                sync_count, expected_count,
                "Sync count should be {} after adding {} connections",
                expected_count, expected_count
            );
            assert_eq!(
                async_count, expected_count,
                "Async count should be {} after adding {} connections",
                expected_count, expected_count
            );
            assert_eq!(
                sync_count, async_count,
                "Sync and async counts must always match (expected {})",
                expected_count
            );

            // Add one more connection for next iteration
            if expected_count < 5 {
                let mut connections = transport.registry.connections.write().await;
                let addr: SocketAddr = format!("127.0.0.1:{}", 9000 + expected_count)
                    .parse()
                    .unwrap();
                let conn_id = Uuid::new_v4();
                connections.insert(
                    conn_id,
                    test_connection_info(&format!("Player{}", expected_count), addr),
                );
            }
        }
    }

    #[test]
    fn test_connection_id_type_is_uuid() {
        // Verify that ConnectionId is indeed a Uuid type
        let conn_id: ConnectionId = Uuid::new_v4();

        // Should be able to convert to string
        let id_string = conn_id.to_string();
        assert!(!id_string.is_empty());

        // Should have standard UUID format (8-4-4-4-12 hex digits)
        assert_eq!(id_string.len(), 36); // UUID string length with dashes
    }

    #[test]
    fn player_names_are_cleaned_capped_and_never_empty() {
        // A newline would start a forged log line of its own.
        let forged = sanitize_player_name("Bob\n2026-01-01 INFO admin logged in");
        assert!(!forged.contains('\n'));
        // 32 characters cut after "logged ", then the trailing space goes.
        assert_eq!(forged, "Bob2026-01-01 INFO admin logged");
        assert_eq!(sanitize_player_name("  Ann\t\r\u{202E}ole  "), "Annole");
        assert_eq!(sanitize_player_name("Zoë Ångström"), "Zoë Ångström");
        let long = "x".repeat(200_000);
        assert_eq!(
            sanitize_player_name(&long).chars().count(),
            MAX_PLAYER_NAME_CHARS
        );
        assert_eq!(sanitize_player_name(""), FALLBACK_PLAYER_NAME);
        assert_eq!(sanitize_player_name(" \n\u{200B} "), FALLBACK_PLAYER_NAME);
        // Cut at the cap, a trailing space does not stay.
        let spaced = format!("{} tail", "a".repeat(MAX_PLAYER_NAME_CHARS - 1));
        assert_eq!(
            sanitize_player_name(&spaced),
            "a".repeat(MAX_PLAYER_NAME_CHARS - 1)
        );
    }

    #[test]
    fn failed_logins_lock_an_address_out_for_a_while() {
        let failures = LoginFailures::default();
        let ip: IpAddr = "10.0.0.1".parse().unwrap();
        let other: IpAddr = "10.0.0.2".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..MAX_FAILED_LOGINS {
            assert!(!failures.locked(ip, t0), "locked after {i} failures");
            failures.record_failure(ip, t0);
        }
        assert!(failures.locked(ip, t0));
        assert!(!failures.locked(other, t0));
        // The lockout runs out, and a failure after it starts a new count.
        let later = t0 + LOGIN_LOCKOUT + Duration::from_secs(1);
        assert!(!failures.locked(ip, later));
        failures.record_failure(ip, later);
        assert!(!failures.locked(ip, later));
        // A good login forgets the count.
        for _ in 0..MAX_FAILED_LOGINS {
            failures.record_failure(other, t0);
        }
        failures.clear(other);
        assert!(!failures.locked(other, t0));
    }

    #[test]
    fn connection_slots_cap_per_address_and_in_all_and_come_back() {
        let slots = Arc::new(ConnectionSlots::default());
        let a: IpAddr = "10.0.0.1".parse().unwrap();
        let b: IpAddr = "10.0.0.2".parse().unwrap();
        let first = slots.claim(a, 3, 2).expect("first from a");
        let _second = slots.claim(a, 3, 2).expect("second from a");
        assert!(slots.claim(a, 3, 2).is_none(), "per-address cap");
        let _third = slots.claim(b, 3, 2).expect("first from b");
        assert!(slots.claim(b, 3, 2).is_none(), "total cap");
        drop(first);
        assert!(
            slots.claim(a, 3, 2).is_some(),
            "a closed slot is free again"
        );
    }

    #[test]
    fn queue_frame_never_waits_and_keeps_room_for_critical_frames() {
        let frame = || OutboundFrame::Message(ServerMessage::HeartbeatAck { server_tick: 0 });
        let (tx, rx) = mpsc::channel(DROPPABLE_HEADROOM + 1);
        // Droppable frames stop once fewer than the headroom are free...
        assert_eq!(
            queue_frame(&tx, frame(), MessagePriority::Droppable),
            Queued::Sent
        );
        assert_eq!(
            queue_frame(&tx, frame(), MessagePriority::Droppable),
            Queued::Sent
        );
        assert_eq!(
            queue_frame(&tx, frame(), MessagePriority::Droppable),
            Queued::Dropped
        );
        // ...critical ones fill the rest, then find it full.
        for _ in 0..DROPPABLE_HEADROOM - 1 {
            assert_eq!(
                queue_frame(&tx, frame(), MessagePriority::Critical),
                Queued::Sent
            );
        }
        assert_eq!(
            queue_frame(&tx, frame(), MessagePriority::Critical),
            Queued::Full
        );
        drop(rx);
        assert_eq!(
            queue_frame(&tx, frame(), MessagePriority::Critical),
            Queued::Closed
        );
    }

    /// A client that does not read is disconnected when a critical frame
    /// finds its queue full; the send returns at once.
    #[tokio::test]
    async fn a_full_queue_on_a_critical_frame_kicks_the_connection() {
        let transport = create_test_transport_layer().await;
        let (tx, _rx) = mpsc::channel(1);
        let mut info = test_connection_info("Stuck", "127.0.0.1:9100".parse().unwrap());
        info.tcp_tx = tx;
        let kick = Arc::clone(&info.kick);
        let conn_id = Uuid::new_v4();
        transport
            .registry
            .connections
            .write()
            .await
            .insert(conn_id, info);
        let critical = || ServerMessage::Error {
            code: 500,
            message: "x".to_string(),
        };
        assert!(transport.send_tcp(conn_id, critical()).await.is_ok());
        let full = tokio::time::timeout(
            Duration::from_secs(1),
            transport.send_tcp(conn_id, critical()),
        )
        .await
        .expect("a send never waits on the peer");
        assert!(matches!(full, Err(TransportError::QueueFull)));
        assert_eq!(transport.metrics.clients_disconnected(), 1);
        tokio::time::timeout(Duration::from_secs(1), kick.notified())
            .await
            .expect("the connection was told to close");
        // A broadcast does the same, without waiting either.
        tokio::time::timeout(Duration::from_secs(1), transport.broadcast_tcp(critical()))
            .await
            .expect("a broadcast never waits on a peer");
        assert_eq!(transport.metrics.clients_disconnected(), 2);
    }

    /// A connection that timed out is told to close, not only forgotten.
    #[tokio::test]
    async fn a_timed_out_connection_is_told_to_close() {
        let transport = create_test_transport_layer().await;
        let mut info = test_connection_info("Silent", "127.0.0.1:9101".parse().unwrap());
        info.last_heartbeat = Instant::now()
            .checked_sub(Duration::from_secs(120))
            .expect("the clock runs past two minutes");
        let kick = Arc::clone(&info.kick);
        let conn_id = Uuid::new_v4();
        transport
            .registry
            .connections
            .write()
            .await
            .insert(conn_id, info);
        let gone = transport.cleanup_stale_connections().await;
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].0, conn_id);
        tokio::time::timeout(Duration::from_secs(1), kick.notified())
            .await
            .expect("the timed-out connection was told to close");
    }
}
