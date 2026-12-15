//! The authoritative game loop (420 Hz by default), decomposed by phase:
//!
//! - [`dispatch`]: inbound `TransportEvent` handling (per-message handlers)
//! - [`tick`]: session ticking + replay recording
//! - [`broadcast`]: telemetry fan-out and lobby-state broadcasts
//! - [`lifecycle`]: unified player-disconnect handling
//! - [`track_loads`]: a track's sidecars loaded off the loop before the
//!   first session on it is created
//! - [`showcase`]: rendered races played to clients in the menu
//!
//! Lock discipline: inbound events are drained without any lock (the TCP
//! receiver is taken out of the transport at startup). Each phase then takes
//! the state or transport lock briefly and on its own; a state write lock and
//! a transport write lock are never held at the same time, and the transport
//! is only ever read-locked from this loop.

mod broadcast;
pub(crate) mod dispatch;
mod lifecycle;
mod showcase;
mod tick;
mod track_loads;

use crate::data::{ConnectionId, PlayerId, PlayerInputData, SessionId};
use crate::metrics::ServerMetrics;
use crate::network::ServerMessage;
use crate::server::ServerState;
use crate::transport::{ConnectionInfo, TransportError, TransportEvent, TransportLayer};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::RwLock;
use tokio::time::{interval, Duration};
use tracing::{error, info, warn};

/// Shared handles every game-loop phase needs. All locks are taken briefly
/// inside the helpers/phases, never held across phases.
pub(crate) struct GameLoopCtx {
    pub(crate) state: Arc<RwLock<ServerState>>,
    pub(crate) transport: Arc<RwLock<TransportLayer>>,
    pub(crate) metrics: Arc<ServerMetrics>,
    pub(crate) tick_rate: u16,
    /// Telemetry is broadcast every N-th tick (1 = every tick). The sim and
    /// replay recording always run at the full tick rate.
    pub(crate) telemetry_divisor: u64,
}

/// A driver's newest input, held until the next replaces it: the loop
/// applies it on every tick until then. `seq` is the number the client gave
/// it (`PlayerInput.seq`), `None` from a client that does not number its
/// inputs; the tick hands it back with the car's snapshot
/// (`crate::own_car`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct HeldInput {
    pub(crate) input: PlayerInputData,
    pub(crate) seq: Option<u32>,
}

impl GameLoopCtx {
    /// Snapshot the connection info for a connection (short transport read lock).
    pub(crate) async fn connection(&self, connection_id: ConnectionId) -> Option<ConnectionInfo> {
        self.transport
            .read()
            .await
            .get_connection(connection_id)
            .await
    }

    /// Look up the connection currently associated with a player.
    pub(crate) async fn player_connection(&self, player_id: PlayerId) -> Option<ConnectionId> {
        self.transport
            .read()
            .await
            .get_player_connection(player_id)
            .await
    }

    /// Send a message to a connection (short transport read lock).
    pub(crate) async fn send(
        &self,
        connection_id: ConnectionId,
        msg: ServerMessage,
    ) -> Result<(), TransportError> {
        self.transport
            .read()
            .await
            .send_tcp(connection_id, msg)
            .await
    }

    /// Send an `Error` message to a connection, ignoring delivery failures.
    pub(crate) async fn send_error(&self, connection_id: ConnectionId, code: u16, message: &str) {
        let _ = self
            .send(
                connection_id,
                ServerMessage::Error {
                    code,
                    message: message.to_string(),
                },
            )
            .await;
    }

    /// Record which session a connection's player is in.
    pub(crate) async fn set_player_session(
        &self,
        connection_id: ConnectionId,
        session_id: Option<SessionId>,
    ) {
        self.transport
            .read()
            .await
            .set_player_session(connection_id, session_id)
            .await
    }
}

/// A future run inside a panic boundary, the async form of the tick's
/// `catch_unwind`: a panic while it is polled ends it with `Err` instead of
/// unwinding through the game loop. tokio's locks do not poison, so a guard
/// dropped by the unwind leaves its lock usable.
struct CatchUnwind<F: Future>(Pin<Box<F>>);

impl<F: Future> Future for CatchUnwind<F> {
    type Output = std::thread::Result<F::Output>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = self.get_mut().0.as_mut();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(out)) => Poll::Ready(Ok(out)),
            Err(panic) => Poll::Ready(Err(panic)),
        }
    }
}

/// A caught panic's message.
fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string())
}

/// Window over which the achieved tick rate is checked.
const RATE_WINDOW_SECONDS: u64 = 5;

/// Below this share of the configured rate the loop warns that the
/// simulation is falling behind real time.
const MIN_RATE_FRACTION: f64 = 0.9;

/// Run the fixed-rate game loop until the runtime shuts down.
pub(crate) async fn run_game_loop(
    state: Arc<RwLock<ServerState>>,
    transport: Arc<RwLock<TransportLayer>>,
    tick_rate: u16,
    metrics: Arc<ServerMetrics>,
    health: crate::health::HealthState,
) {
    // Take the inbound event receiver (TCP + handshake-bound UDP) out of the
    // transport once, so draining messages requires no transport lock at all.
    let mut inbound_events = transport
        .write()
        .await
        .take_event_receiver()
        .expect("event receiver already taken: only one game loop may run per transport");
    // What `HeartbeatAck` echoes as the server's tick.
    let server_tick = transport.read().await.server_tick_handle();

    let telemetry_divisor = state.read().await.config.network.telemetry_divisor.max(1) as u64;

    let ctx = GameLoopCtx {
        state,
        transport,
        metrics,
        tick_rate,
        telemetry_divisor,
    };

    // The ticker below sleeps between ticks, and on Windows a sleep is only
    // as fine as the process's timer resolution: 15.6 ms by default, which
    // held a 240 Hz loop to 64 ticks a second (see timer_resolution.rs).
    let _timer_resolution = crate::timer_resolution::HighResolutionTimer::acquire();

    let tick_duration = Duration::from_micros((1_000_000.0 / tick_rate as f64) as u64);
    ctx.metrics.set_tick_budget(tick_duration);
    let mut ticker = interval(tick_duration);
    // Skip missed ticks instead of bursting to catch up: the sim advances a
    // fixed dt per tick, so bursting only amplifies a stall.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut tick_count = 0u64;
    let mut player_inputs: HashMap<PlayerId, HeldInput> = HashMap::new();
    let mut lobby_state_cache = broadcast::LobbyStateCache::default();
    let mut track_loads = track_loads::TrackLoads::new();

    // Skipped ticks never show up as overruns (each tick's own work is
    // tiny), yet every one is simulation time lost against the wall clock.
    // So the rate actually achieved is checked over a window.
    let rate_window_ticks = tick_rate as u64 * RATE_WINDOW_SECONDS;
    let mut rate_window_start = std::time::Instant::now();
    // `[debug] tick_jitter_seconds`: how evenly single ticks come, logged a
    // window at a time (`crate::tick_jitter`).
    let jitter_window_ticks =
        ctx.state.read().await.config.debug.tick_jitter_seconds as u64 * tick_rate as u64;
    let mut jitter = crate::tick_jitter::TickJitter::new(tick_duration);
    let mut last_tick_start: Option<std::time::Instant> = None;

    loop {
        ticker.tick().await;
        let tick_start = std::time::Instant::now();
        // `/health` answers 503 when this goes stale: a loop stuck on an
        // await is as dead to the players as one that ended.
        health.loop_ticked();
        tick_count += 1;
        if jitter_window_ticks > 0 {
            if let Some(last) = last_tick_start {
                jitter.record(tick_start - last);
            }
            last_tick_start = Some(tick_start);
            if jitter.len() as u64 >= jitter_window_ticks {
                if let Some(summary) = jitter.take() {
                    info!("{}", summary.line(tick_duration));
                }
            }
        }
        server_tick.store(tick_count as u32, std::sync::atomic::Ordering::Relaxed);

        if tick_count.is_multiple_of(rate_window_ticks) {
            let achieved = rate_window_ticks as f64 / rate_window_start.elapsed().as_secs_f64();
            if achieved < MIN_RATE_FRACTION * tick_rate as f64 {
                warn!(
                    "Game loop ran at {:.0} Hz of {} Hz over the last {} s: the simulation is \
                     running slower than real time",
                    achieved, tick_rate, RATE_WINDOW_SECONDS
                );
            }
            rate_window_start = tick_start;
        }

        // Drain inbound events fast (lock-free), then dispatch each one with
        // short per-handler locks. `try_recv` is non-blocking, unlike an
        // async timeout: on Windows, waits shorter than the default ~15.6ms
        // system timer resolution get rounded up to it, so even a
        // microsecond-scale `tokio::time::timeout` here would stall every
        // tick by ~15ms whenever the channel is empty (the common case).
        // A create on a track whose sidecars are still on disk is held while
        // they load off the loop, with whatever its connection sends after
        // it (`track_loads`); the held events come back here, in order.
        let mut drained = track_loads.release_loaded();
        while let Ok(event) = inbound_events.try_recv() {
            drained.push(event);
        }
        for event in drained {
            if let Some(event) = track_loads.admit(&ctx, event).await {
                // Panic boundary, as around each session's tick: a handler
                // that panics loses its one message, never the loop.
                let connection_id = match &event {
                    TransportEvent::Message(connection_id, _) => *connection_id,
                    TransportEvent::Disconnected { connection_id, .. } => *connection_id,
                };
                let handled = CatchUnwind(Box::pin(dispatch::handle_event(
                    &ctx,
                    event,
                    &mut player_inputs,
                )))
                .await;
                if let Err(panic) = handled {
                    error!(
                        "Handling a message from connection {} panicked: {}; message dropped",
                        connection_id,
                        panic_message(&*panic)
                    );
                }
            }
        }

        // Cleanup stale connections every second and handle their players.
        if tick_count.is_multiple_of(tick_rate as u64) {
            lifecycle::cleanup_stale_connections(&ctx).await;
            showcase::refresh_status(&ctx).await;
        }

        // Broadcast lobby state every 2 seconds.
        if tick_count.is_multiple_of(tick_rate as u64 * 2) {
            if let Err(e) = broadcast::broadcast_lobby_state(&ctx, &mut lobby_state_cache).await {
                warn!("Failed to broadcast lobby state: {:?}", e);
            }
        }

        // Advance all sessions; telemetry is computed and serialized once per
        // session here and fanned out below. Roster updates (car index →
        // player mapping for compact telemetry) go out reliably over TCP.
        let output = tick::tick_sessions(&ctx, &player_inputs, tick_count).await;
        broadcast::broadcast_rosters(&ctx, output.rosters).await;
        broadcast::broadcast_road(&ctx, output.road).await;
        broadcast::deliver_lap_timing(&ctx, output.lap_timing).await;
        broadcast::broadcast_telemetry(&ctx, output.telemetry, tick_count).await;
        showcase::fan_out(&ctx, output.streams).await;

        // Showcase channels: no physics, a cursor through a file per channel.
        showcase::advance(&ctx).await;

        // Cleanup timed-out finished sessions and refresh gauges.
        tick::cleanup_finished_sessions(&ctx, tick_count).await;

        let elapsed = tick_start.elapsed();
        ctx.metrics.observe_tick(elapsed);
        if elapsed > tick_duration {
            warn!(
                "Tick {} overran budget: {:?} > {:?}",
                tick_count, elapsed, tick_duration
            );
        }
    }
}
