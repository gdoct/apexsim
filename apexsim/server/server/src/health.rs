use crate::metrics::ServerMetrics;
use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Frame, SizeHint};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{body::Incoming, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::collections::HashMap;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::AsyncRead;
use tokio::net::TcpListener;

/// The server state the health port reads the replay folder from, when it
/// serves recordings (`[records] serve_replays`).
pub type RecordingsSource = Arc<RwLock<crate::server::ServerState>>;
use tokio::sync::RwLock;
use tracing::{debug, error, info, warn};

/// A response body: whole (`full`) or a recording streamed from disk.
type Body = UnsyncBoxBody<Bytes, std::io::Error>;

/// How long a connection has to send a request's headers, the first or the
/// next on a kept-alive connection: an idle or trickling peer is closed.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Connections the port serves at once from the network (the machine's own
/// are not counted), and from one address: past them a new one is closed
/// as it is accepted.
const MAX_CONNECTIONS: usize = 64;
const MAX_CONNECTIONS_PER_ADDRESS: usize = 8;

/// The longest a connection is served, a slow download included: a peer
/// that reads a recording a byte at a time gives its slot back.
const CONNECTION_LIFETIME: Duration = Duration::from_secs(600);

/// How long a `/recordings` listing is served again before the folder is
/// read anew.
const LISTING_TTL: Duration = Duration::from_secs(5);

/// A recording is sent in pieces of this many bytes, never read whole.
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

/// How long the game loop may go without a tick before `/health` says it
/// is not healthy (`HealthState::loop_ticked`). Far past any tick a
/// working loop takes, a debug build's first track load included.
const LOOP_STALL: Duration = Duration::from_secs(10);

fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into())
        .map_err(|never| -> std::io::Error { match never {} })
        .boxed_unsync()
}

fn text_response(status: StatusCode, body: &'static str) -> Response<Body> {
    Response::builder()
        .status(status)
        .body(full(body))
        .expect("static response construction cannot fail")
}

/// When the game loop last ticked, in milliseconds after `origin` (0 before
/// its first tick). A monotonic clock, read only here and in the server:
/// never in the simulation.
#[derive(Debug)]
struct LoopBeat {
    origin: Instant,
    last_ms: AtomicU64,
}

impl LoopBeat {
    fn new() -> Self {
        Self {
            origin: Instant::now(),
            last_ms: AtomicU64::new(0),
        }
    }

    /// Milliseconds after `origin` at `at`, 1 at the least (0 is "never").
    fn ms_at(&self, at: Instant) -> u64 {
        (at.saturating_duration_since(self.origin).as_millis() as u64).saturating_add(1)
    }

    fn beat(&self, at: Instant) {
        self.last_ms.store(self.ms_at(at), Ordering::Relaxed);
    }

    /// Ticked once, and not since `LOOP_STALL` before `now`.
    fn stalled(&self, now: Instant) -> bool {
        let last = self.last_ms.load(Ordering::Relaxed);
        last != 0 && self.ms_at(now).saturating_sub(last) > LOOP_STALL.as_millis() as u64
    }
}

#[derive(Clone)]
pub struct HealthState {
    pub is_ready: Arc<RwLock<bool>>,
    pub is_healthy: Arc<RwLock<bool>>,
    /// The game loop's last tick: `/health` is 503 once it is stale.
    loop_beat: Arc<LoopBeat>,
}

impl HealthState {
    pub fn new() -> Self {
        Self {
            is_ready: Arc::new(RwLock::new(false)),
            is_healthy: Arc::new(RwLock::new(true)),
            loop_beat: Arc::new(LoopBeat::new()),
        }
    }

    /// The game loop ticked now (`game_loop::run_game_loop`, every tick).
    pub fn loop_ticked(&self) {
        self.loop_beat.beat(Instant::now());
    }

    /// The game loop has ticked, but not for `LOOP_STALL`: stuck on an
    /// await, or ended. Before its first tick it is not stalled (`/ready`
    /// says the server is up).
    pub fn loop_stalled(&self) -> bool {
        self.loop_beat.stalled(Instant::now())
    }

    pub async fn set_ready(&self, ready: bool) {
        *self.is_ready.write().await = ready;
    }

    pub async fn set_healthy(&self, healthy: bool) {
        *self.is_healthy.write().await = healthy;
    }
}

impl Default for HealthState {
    fn default() -> Self {
        Self::new()
    }
}

/// The replay folder and the car names to list it with.
async fn recordings_dir(
    source: &RecordingsSource,
) -> (
    std::path::PathBuf,
    std::collections::HashMap<crate::data::CarConfigId, String>,
) {
    let st = source.read().await;
    let names = st
        .car_configs
        .iter()
        .map(|(id, c)| (*id, c.name.clone()))
        .collect();
    (st.replay.dir().to_path_buf(), names)
}

/// The last `/recordings` listing and when it was made: the folder is read
/// at most once per `LISTING_TTL`, however often it is asked for. Behind an
/// async lock held while a listing is made, so requests arriving together
/// wait for the one read.
#[derive(Default)]
struct ListingCache(tokio::sync::Mutex<Option<(Instant, Bytes)>>);

impl ListingCache {
    async fn get(&self, source: &RecordingsSource) -> Bytes {
        let mut cached = self.0.lock().await;
        if let Some((made, body)) = cached.as_ref() {
            if made.elapsed() < LISTING_TTL {
                return body.clone();
            }
        }
        let (dir, names) = recordings_dir(source).await;
        let rows =
            tokio::task::spawn_blocking(move || crate::stream_recorder::history(&dir, &names))
                .await
                .unwrap_or_default();
        let body = Bytes::from(serde_json::json!({ "sessions": rows }).to_string());
        *cached = Some((Instant::now(), body.clone()));
        body
    }
}

/// A recording read from disk a piece at a time as the peer takes it, never
/// held whole: its length is known up front (`Content-Length`).
struct FileBody {
    file: tokio::fs::File,
    remaining: u64,
    buf: Vec<u8>,
}

impl hyper::body::Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, std::io::Error>>> {
        let this = self.get_mut();
        if this.remaining == 0 {
            return Poll::Ready(None);
        }
        let want = (this.buf.len() as u64).min(this.remaining) as usize;
        let mut read = tokio::io::ReadBuf::new(&mut this.buf[..want]);
        match Pin::new(&mut this.file).poll_read(cx, &mut read) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Ready(Ok(())) => {
                let filled = read.filled();
                if filled.is_empty() {
                    return Poll::Ready(Some(Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "the recording is shorter than when it was opened",
                    ))));
                }
                this.remaining -= filled.len() as u64;
                Poll::Ready(Some(Ok(Frame::data(Bytes::copy_from_slice(filled)))))
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining)
    }
}

/// `/recordings`: the finished sessions as JSON; `/recordings/<file>`: one's
/// stream, for a client's Replays screen.
async fn handle_recordings(
    path: &str,
    source: &RecordingsSource,
    listing: &ListingCache,
) -> Response<Body> {
    if path == "/recordings" {
        return Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", "application/json")
            .body(full(listing.get(source).await))
            .expect("recordings response construction cannot fail");
    }
    let name = path.trim_start_matches("/recordings/");
    if !crate::stream_recorder::is_served_stream(name) {
        return text_response(StatusCode::NOT_FOUND, "Not Found");
    }
    let dir = source.read().await.replay.dir().to_path_buf();
    let Ok(file) = tokio::fs::File::open(dir.join(name)).await else {
        return text_response(StatusCode::NOT_FOUND, "Not Found");
    };
    let len = match file.metadata().await {
        Ok(meta) if meta.is_file() => meta.len(),
        _ => return text_response(StatusCode::NOT_FOUND, "Not Found"),
    };
    let body = FileBody {
        file,
        remaining: len,
        buf: vec![0; STREAM_CHUNK_BYTES],
    };
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/octet-stream")
        .body(body.boxed_unsync())
        .expect("recording response construction cannot fail")
}

async fn handle_health(
    req: Request<Incoming>,
    health_state: HealthState,
    metrics: Option<Arc<ServerMetrics>>,
    recordings: Option<RecordingsSource>,
    listing: Arc<ListingCache>,
) -> Result<Response<Body>, hyper::Error> {
    let path = req.uri().path();
    if path == "/recordings" || path.starts_with("/recordings/") {
        return Ok(match recordings {
            Some(source) => handle_recordings(path, &source, &listing).await,
            None => text_response(StatusCode::NOT_FOUND, "Not Found"),
        });
    }

    match path {
        "/health" => {
            // A game loop that stopped ticking answers no player: not OK,
            // whatever the flag says.
            let is_healthy = *health_state.is_healthy.read().await && !health_state.loop_stalled();
            if is_healthy {
                Ok(text_response(StatusCode::OK, "OK"))
            } else {
                Ok(text_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Service Unavailable",
                ))
            }
        }
        "/ready" => {
            let is_ready = *health_state.is_ready.read().await;
            if is_ready {
                Ok(text_response(StatusCode::OK, "Ready"))
            } else {
                Ok(text_response(StatusCode::SERVICE_UNAVAILABLE, "Not Ready"))
            }
        }
        "/metrics" => match metrics {
            Some(m) => Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "text/plain; version=0.0.4")
                .body(full(m.render_prometheus()))
                .expect("metrics response construction cannot fail")),
            None => Ok(text_response(StatusCode::NOT_FOUND, "Not Found")),
        },
        // The showcase channels and how many watch each (`crate::showcase`).
        "/showcase" => match metrics {
            Some(m) => Ok(Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "application/json")
                .body(full(m.render_showcases_json()))
                .expect("showcase response construction cannot fail")),
            None => Ok(text_response(StatusCode::NOT_FOUND, "Not Found")),
        },
        _ => Ok(text_response(StatusCode::NOT_FOUND, "Not Found")),
    }
}

pub async fn run_health_server(
    bind_addr: String,
    health_state: HealthState,
    metrics: Option<Arc<ServerMetrics>>,
) -> Result<(), std::io::Error> {
    debug!("Starting health check server on {}", bind_addr);
    let listener = TcpListener::bind(&bind_addr).await?;
    serve_health(listener, health_state, metrics, None).await
}

/// Serve health/readiness/metrics on an already-bound listener (lets the
/// caller learn the ephemeral port before serving starts).
pub async fn serve_health(
    listener: TcpListener,
    health_state: HealthState,
    metrics: Option<Arc<ServerMetrics>>,
    recordings: Option<RecordingsSource>,
) -> Result<(), std::io::Error> {
    info!(
        "Health check server listening on {}",
        listener.local_addr()?
    );

    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    let per_address: Arc<std::sync::Mutex<HashMap<IpAddr, usize>>> = Arc::default();
    let listing = Arc::new(ListingCache::default());
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(conn) => conn,
            Err(e) => {
                error!("Failed to accept health check connection: {}", e);
                // Out of descriptors, say: give them a moment to come back
                // rather than spin on the error.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // Past the caps the connection is closed as it came. The machine's
        // own probes (a container's health check) never queue behind the
        // network's connections.
        let slot = if peer.ip().is_loopback() {
            None
        } else {
            match Arc::clone(&slots).try_acquire_owned() {
                Ok(slot) => Some(slot),
                Err(_) => {
                    debug!(
                        "Health port at {} connections; closing one",
                        MAX_CONNECTIONS
                    );
                    continue;
                }
            }
        };
        let Some(address_slot) = AddressSlot::take(&per_address, peer.ip()) else {
            debug!(
                "Health port: {} has {} connections; closing one",
                peer.ip(),
                MAX_CONNECTIONS_PER_ADDRESS
            );
            continue;
        };

        let io = TokioIo::new(stream);
        let health_state = health_state.clone();
        let metrics = metrics.clone();
        let recordings = recordings.clone();
        let listing = Arc::clone(&listing);

        tokio::spawn(async move {
            let _slots = (slot, address_slot);
            let service = service_fn(move |req| {
                handle_health(
                    req,
                    health_state.clone(),
                    metrics.clone(),
                    recordings.clone(),
                    Arc::clone(&listing),
                )
            });

            let served = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(HEADER_READ_TIMEOUT)
                .serve_connection(io, service);
            match tokio::time::timeout(CONNECTION_LIFETIME, served).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) if err.is_timeout() => {
                    debug!("Health check connection timed out: {}", err);
                }
                Ok(Err(err)) => warn!("Error serving health check connection: {}", err),
                Err(_) => debug!(
                    "Health check connection closed after {:?}",
                    CONNECTION_LIFETIME
                ),
            }
        });
    }
}

/// One of an address's connections to the health port, given back when the
/// connection ends.
struct AddressSlot {
    counts: Arc<std::sync::Mutex<HashMap<IpAddr, usize>>>,
    ip: IpAddr,
}

impl AddressSlot {
    fn take(counts: &Arc<std::sync::Mutex<HashMap<IpAddr, usize>>>, ip: IpAddr) -> Option<Self> {
        let mut map = counts.lock().unwrap_or_else(|e| e.into_inner());
        let count = map.entry(ip).or_insert(0);
        if *count >= MAX_CONNECTIONS_PER_ADDRESS {
            return None;
        }
        *count += 1;
        Some(Self {
            counts: Arc::clone(counts),
            ip,
        })
    }
}

impl Drop for AddressSlot {
    fn drop(&mut self) {
        let mut map = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.ip);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_health_state_creation() {
        let state = HealthState::new();
        assert!(!*state.is_ready.read().await);
        assert!(*state.is_healthy.read().await);
    }

    #[tokio::test]
    async fn test_health_state_updates() {
        let state = HealthState::new();

        state.set_ready(true).await;
        assert!(*state.is_ready.read().await);

        state.set_healthy(false).await;
        assert!(!*state.is_healthy.read().await);
    }

    /// A loop that has not ticked yet is not stalled; one that ticked and
    /// then stopped is, once `LOOP_STALL` has gone by.
    #[test]
    fn a_loop_that_stops_ticking_is_stalled() {
        let beat = LoopBeat::new();
        let later = beat.origin + LOOP_STALL * 3;
        assert!(!beat.stalled(later), "never ticked: starting, not stalled");
        beat.beat(beat.origin);
        assert!(!beat.stalled(beat.origin + LOOP_STALL / 2));
        assert!(beat.stalled(beat.origin + LOOP_STALL * 2));
        beat.beat(beat.origin + LOOP_STALL * 2);
        assert!(!beat.stalled(beat.origin + LOOP_STALL * 2));
    }

    #[test]
    fn an_address_has_a_few_connections_at_most() {
        let counts: Arc<std::sync::Mutex<HashMap<IpAddr, usize>>> = Arc::default();
        let ip: IpAddr = [10, 0, 0, 1].into();
        let held: Vec<AddressSlot> = (0..MAX_CONNECTIONS_PER_ADDRESS)
            .map(|_| AddressSlot::take(&counts, ip).expect("within the cap"))
            .collect();
        assert!(AddressSlot::take(&counts, ip).is_none(), "past the cap");
        assert!(AddressSlot::take(&counts, [10, 0, 0, 2].into()).is_some());
        drop(held);
        assert!(AddressSlot::take(&counts, ip).is_some(), "given back");
        assert!(counts.lock().unwrap().is_empty(), "nothing left counted");
    }
}
