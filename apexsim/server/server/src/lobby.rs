use crate::data::*;
use crate::network::{LobbyPlayer, SessionSummary};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, warn};

/// Represents a player in the lobby (not in any session)
#[derive(Debug, Clone)]
pub struct LobbyPlayerState {
    pub player_id: PlayerId,
    pub player_name: String,
    pub connection_id: ConnectionId,
    pub selected_car: Option<CarConfigId>,
}

/// Session visibility settings
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionVisibility {
    Public,    // Anyone can see and join
    Private,   // Invite-only, not listed publicly
    Protected, // Listed but requires password
}

/// Extended session metadata for lobby
#[derive(Debug, Clone)]
pub struct LobbySessionInfo {
    pub session_id: SessionId,
    pub host_player_id: PlayerId,
    pub host_name: String,
    pub track_name: String,
    pub track_file: String,
    pub track_config_id: TrackConfigId,
    pub session_kind: SessionKind,
    pub conditions: SessionConditions,
    /// How much damage every car takes, for the session browser.
    pub damage: DamageLevel,
    /// The race distance in laps, for the session browser and a spectator's HUD.
    pub lap_limit: u8,
    /// A timed race's length in seconds (`lap_limit` is then 0).
    pub race_seconds: Option<u32>,
    /// A race weekend between phases, waiting for its host: listed
    /// `Finished`, it still takes drivers (`SessionSummary::weekend_waiting`).
    pub weekend_waiting: bool,
    /// A multi-class field's class names, the quickest first, for the
    /// session browser; empty for a field of one class.
    pub classes: Vec<String>,
    /// The race's pit-stop rule, for the session browser.
    pub pit_rule: PitRule,
    /// The race-control rules (start, penalties, safety car, reverse
    /// grid), for the session browser.
    pub race_rules: crate::data::RaceRules,
    pub max_players: u8,
    pub current_player_count: u8,
    pub spectator_count: u8,
    pub state: SessionState,
    pub visibility: SessionVisibility,
    pub password_hash: Option<String>,
    pub created_at: std::time::Instant,
    /// Run by the server (the dashboard's hosted sessions): it stays when
    /// its last player leaves, until the dashboard ends it.
    pub persistent: bool,
}

impl LobbySessionInfo {
    /// Nobody seated or watching, in a session that ends when that happens.
    fn is_empty(&self) -> bool {
        !self.persistent && self.current_player_count == 0 && self.spectator_count == 0
    }
}

/// Consolidated lobby state, guarded by a single lock so multi-map
/// operations are atomic with respect to readers.
#[derive(Default)]
struct LobbyState {
    /// Players currently in the lobby (not in any session)
    players: HashMap<PlayerId, LobbyPlayerState>,

    /// Active sessions visible to lobby
    sessions: HashMap<SessionId, LobbySessionInfo>,

    /// Players currently in sessions (for quick lookup)
    player_sessions: HashMap<PlayerId, SessionId>,

    /// Spectators in sessions (player_id -> session_id)
    spectators: HashMap<PlayerId, SessionId>,

    /// The livery each player picked with their car (`SelectCar`); absent
    /// means the car as authored.
    liveries: HashMap<PlayerId, u8>,
}

/// Manages the lobby state and player matchmaking
pub struct LobbyManager {
    state: Arc<RwLock<LobbyState>>,
}

impl LobbyManager {
    pub fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(LobbyState::default())),
        }
    }

    /// Add a player to the lobby
    pub async fn add_player(&self, player: LobbyPlayerState) {
        let player_id = player.player_id;
        let player_name = player.player_name.clone();

        self.state.write().await.players.insert(player_id, player);
        debug!("Player {} added to lobby", player_name);
    }

    /// Remove a player from the lobby
    pub async fn remove_player(
        &self,
        player_id: PlayerId,
    ) -> (Option<LobbyPlayerState>, Option<SessionId>) {
        let mut state = self.state.write().await;
        let player = state.players.remove(&player_id);
        let mut empty_session_id = None;

        if let Some(ref p) = player {
            debug!("Player {} removed from lobby", p.player_name);

            // Also remove from any session
            if let Some(session_id) = state.player_sessions.remove(&player_id) {
                if let Some(session) = state.sessions.get_mut(&session_id) {
                    session.current_player_count = session.current_player_count.saturating_sub(1);
                    if session.is_empty() {
                        empty_session_id = Some(session_id);
                    }
                }
            }

            if let Some(session_id) = state.spectators.remove(&player_id) {
                if let Some(session) = state.sessions.get_mut(&session_id) {
                    session.spectator_count = session.spectator_count.saturating_sub(1);
                    if session.is_empty() {
                        empty_session_id = Some(session_id);
                    }
                }
            }
        }

        (player, empty_session_id)
    }

    /// A player whose connection was lost keeps their seat: they leave the
    /// lobby's player list (and stop spectating), but stay counted in their
    /// session, which `get_player_session` still answers, until they come
    /// back or the seat is given up (`leave_session`).
    pub async fn hold_seat(&self, player_id: PlayerId) {
        let mut state = self.state.write().await;
        state.players.remove(&player_id);
        if let Some(session_id) = state.spectators.remove(&player_id) {
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.spectator_count = session.spectator_count.saturating_sub(1);
            }
        }
    }

    /// Give up a player's seat (as driver) in their session, leaving any
    /// session they watch alone. Returns the session if nobody is left in it.
    pub async fn leave_seat(&self, player_id: PlayerId) -> Option<SessionId> {
        let mut state = self.state.write().await;
        let session_id = state.player_sessions.remove(&player_id)?;
        let session = state.sessions.get_mut(&session_id)?;
        session.current_player_count = session.current_player_count.saturating_sub(1);
        session.is_empty().then_some(session_id)
    }

    /// Stop watching a session, keeping any seat the player holds as a
    /// driver. Returns the session if nobody is left in it.
    pub async fn leave_spectating(&self, player_id: PlayerId) -> Option<SessionId> {
        let mut state = self.state.write().await;
        let session_id = state.spectators.remove(&player_id)?;
        let session = state.sessions.get_mut(&session_id)?;
        session.spectator_count = session.spectator_count.saturating_sub(1);
        session.is_empty().then_some(session_id)
    }

    /// Every player seated in a session, connected or holding their seat.
    pub async fn seated_players(&self) -> std::collections::HashSet<PlayerId> {
        self.state
            .read()
            .await
            .player_sessions
            .keys()
            .copied()
            .collect()
    }

    /// Update a player's selected car
    pub async fn set_player_car(&self, player_id: PlayerId, car_config_id: CarConfigId) {
        if let Some(player) = self.state.write().await.players.get_mut(&player_id) {
            player.selected_car = Some(car_config_id);
        }
    }

    /// Record the livery a player picked with their car.
    pub async fn set_player_livery(&self, player_id: PlayerId, livery: u8) {
        let mut state = self.state.write().await;
        if livery == 0 {
            state.liveries.remove(&player_id);
        } else {
            state.liveries.insert(player_id, livery);
        }
    }

    /// The livery a player picked, 0 when none.
    pub async fn get_player_livery(&self, player_id: PlayerId) -> u8 {
        self.state
            .read()
            .await
            .liveries
            .get(&player_id)
            .copied()
            .unwrap_or(0)
    }

    /// Get a player's selected car
    pub async fn get_player_car(&self, player_id: PlayerId) -> Option<CarConfigId> {
        self.state
            .read()
            .await
            .players
            .get(&player_id)
            .and_then(|p| p.selected_car)
    }

    /// Register a new session in the lobby
    pub async fn register_session(&self, session_info: LobbySessionInfo) {
        let session_id = session_info.session_id;
        let host_name = session_info.host_name.clone();

        self.state
            .write()
            .await
            .sessions
            .insert(session_id, session_info);
        debug!(
            "Session {} registered in lobby (host: {})",
            session_id, host_name
        );
    }

    /// Unregister a session from the lobby
    pub async fn unregister_session(&self, session_id: SessionId) {
        let mut state = self.state.write().await;
        if let Some(_session) = state.sessions.remove(&session_id) {
            debug!("Session {} unregistered from lobby", session_id);

            // Remove all players from this session
            state.player_sessions.retain(|_, sid| *sid != session_id);

            // Remove all spectators from this session
            state.spectators.retain(|_, sid| *sid != session_id);
        }
    }

    /// Record a session's state as the session reports it
    /// (`GameSession::take_state_change`, from the tick), for the listing.
    /// Player and spectator counts are kept by the joins and leaves.
    /// The session's state for the listing, whether it is a race weekend
    /// waiting for its host between phases, and the sky it runs under (a
    /// weekend day's own, `GameSession::begin_day`).
    pub async fn set_session_state(
        &self,
        session_id: SessionId,
        state: SessionState,
        weekend_waiting: bool,
        conditions: SessionConditions,
    ) {
        if let Some(session) = self.state.write().await.sessions.get_mut(&session_id) {
            session.state = state;
            session.weekend_waiting = weekend_waiting;
            session.conditions = conditions;
        }
    }

    /// Add a player to a session (as participant)
    pub async fn join_session(&self, player_id: PlayerId, session_id: SessionId) -> bool {
        let mut state = self.state.write().await;

        // Check if session exists and has space
        if let Some(session) = state.sessions.get(&session_id) {
            if session.current_player_count >= session.max_players {
                warn!("Session {} is full", session_id);
                return false;
            }

            // Whether a session under way or finished takes another driver
            // is the session's to say (`GameSession::refuses_drivers`, asked
            // by the join handler first): a race weekend between phases
            // does, though the listing says `Finished`.
        } else {
            warn!("Session {} does not exist", session_id);
            return false;
        }

        // Track player's session membership (but keep them in the players list)
        if state.players.contains_key(&player_id) {
            // A player is counted in one session, once: a seat in another
            // moves here (the join handler has given it up first), and a
            // join of the session they are in counts nothing more.
            let before = state.player_sessions.insert(player_id, session_id);
            if before == Some(session_id) {
                return true;
            }
            if let Some(old) = before.and_then(|old| state.sessions.get_mut(&old)) {
                old.current_player_count = old.current_player_count.saturating_sub(1);
            }

            // Update session player count
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.current_player_count = session.current_player_count.saturating_add(1);
            }

            debug!("Player {} joined session {}", player_id, session_id);
            true
        } else {
            warn!("Player {} not in lobby", player_id);
            false
        }
    }

    /// Add a player as spectator to a session
    pub async fn join_as_spectator(&self, player_id: PlayerId, session_id: SessionId) -> bool {
        let mut state = self.state.write().await;

        // Check if session exists
        if !state.sessions.contains_key(&session_id) {
            warn!("Session {} does not exist", session_id);
            return false;
        }

        // Keep player in lobby, but track them as a spectator
        if state.players.contains_key(&player_id) {
            // A spectator is counted once, in the one session they watch:
            // watching another moves them, watching the same again counts
            // nothing (a count that only grew would wrap, or panic the loop).
            let before = state.spectators.insert(player_id, session_id);
            if before == Some(session_id) {
                return true;
            }
            if let Some(old) = before.and_then(|old| state.sessions.get_mut(&old)) {
                old.spectator_count = old.spectator_count.saturating_sub(1);
            }

            // Update spectator count
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.spectator_count = session.spectator_count.saturating_add(1);
            }

            debug!(
                "Player {} joined session {} as spectator",
                player_id, session_id
            );
            true
        } else {
            warn!("Player {} not in lobby", player_id);
            false
        }
    }

    /// Remove a player from a session (back to lobby)
    pub async fn leave_session(
        &self,
        player_id: PlayerId,
        _connection_id: ConnectionId,
    ) -> Option<SessionId> {
        let mut state = self.state.write().await;
        let mut empty_session_id = None;

        // Check if player is in a session
        if let Some(session_id) = state.player_sessions.remove(&player_id) {
            // Update session player count
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.current_player_count = session.current_player_count.saturating_sub(1);
                if session.is_empty() {
                    empty_session_id = Some(session_id);
                }
            }

            debug!("Player {} left session {}", player_id, session_id);
        }

        // Check if player is spectating
        if let Some(session_id) = state.spectators.remove(&player_id) {
            // Update spectator count
            if let Some(session) = state.sessions.get_mut(&session_id) {
                session.spectator_count = session.spectator_count.saturating_sub(1);
                if session.is_empty() {
                    empty_session_id = Some(session_id);
                }
            }

            debug!("Spectator {} left session {}", player_id, session_id);
        }

        empty_session_id
        // Player remains in the lobby players list, just no longer in a session
    }

    /// Get all session IDs (for cleanup purposes)
    pub async fn get_all_session_ids(&self) -> Vec<SessionId> {
        self.state.read().await.sessions.keys().copied().collect()
    }

    /// Get all public sessions visible in lobby
    pub async fn get_available_sessions(&self) -> Vec<SessionSummary> {
        let state = self.state.read().await;

        state
            .sessions
            .values()
            .filter(|s| s.visibility == SessionVisibility::Public)
            .map(|s| SessionSummary {
                id: s.session_id,
                track_name: s.track_name.clone(),
                track_file: s.track_file.clone(),
                track_id: s.track_config_id,
                host_name: s.host_name.clone(),
                session_kind: s.session_kind,
                player_count: s.current_player_count,
                max_players: s.max_players,
                state: s.state,
                conditions: s.conditions,
                damage: s.damage,
                lap_limit: s.lap_limit,
                race_seconds: s.race_seconds,
                weekend_waiting: s.weekend_waiting,
                mandatory_stops: s.pit_rule.mandatory_stops,
                compound_change: s.pit_rule.compound_change,
                race_rules: s.race_rules,
                classes: s.classes.clone(),
            })
            .collect()
    }

    /// Get all players currently in the lobby
    pub async fn get_lobby_players(&self) -> Vec<LobbyPlayer> {
        let state = self.state.read().await;

        state
            .players
            .values()
            .map(|p| LobbyPlayer {
                id: p.player_id,
                name: p.player_name.clone(),
                selected_car: p.selected_car,
                in_session: state.player_sessions.get(&p.player_id).copied(),
            })
            .collect()
    }

    /// Check if a player is in a session
    pub async fn get_player_session(&self, player_id: PlayerId) -> Option<SessionId> {
        self.state
            .read()
            .await
            .player_sessions
            .get(&player_id)
            .copied()
    }

    /// Check if a player is spectating a session
    pub async fn is_spectator(&self, player_id: PlayerId) -> bool {
        self.state.read().await.spectators.contains_key(&player_id)
    }

    /// Get session a player is spectating
    pub async fn get_spectating_session(&self, player_id: PlayerId) -> Option<SessionId> {
        self.state.read().await.spectators.get(&player_id).copied()
    }

    /// Get all spectators for a given session
    pub async fn get_session_spectators(&self, session_id: SessionId) -> Vec<PlayerId> {
        self.state
            .read()
            .await
            .spectators
            .iter()
            .filter(|(_, sid)| **sid == session_id)
            .map(|(pid, _)| *pid)
            .collect()
    }

    /// Get number of players in lobby
    pub async fn get_lobby_count(&self) -> usize {
        self.state.read().await.players.len()
    }

    /// Get number of active sessions
    pub async fn get_session_count(&self) -> usize {
        self.state.read().await.sessions.len()
    }
}

impl Default for LobbyManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[tokio::test]
    async fn test_lobby_add_remove_player() {
        let lobby = LobbyManager::new();
        let player_id = Uuid::new_v4();

        let player = LobbyPlayerState {
            player_id,
            player_name: "TestPlayer".to_string(),
            connection_id: Uuid::new_v4(),
            selected_car: None,
        };

        lobby.add_player(player).await;
        assert_eq!(lobby.get_lobby_count().await, 1);

        let removed = lobby.remove_player(player_id).await;
        assert!(removed.0.is_some());
        assert_eq!(lobby.get_lobby_count().await, 0);
    }

    #[tokio::test]
    async fn test_session_registration() {
        let lobby = LobbyManager::new();
        let session_id = Uuid::new_v4();

        let session_info = LobbySessionInfo {
            session_id,
            host_player_id: Uuid::new_v4(),
            host_name: "Host".to_string(),
            track_name: "Test Track".to_string(),
            track_file: "tracks/TestTrack.yaml".to_string(),
            track_config_id: Uuid::new_v4(),
            session_kind: SessionKind::Multiplayer,
            conditions: SessionConditions::DEFAULT,
            damage: DamageLevel::Full,
            lap_limit: 3,
            race_seconds: None,
            classes: Vec::new(),
            weekend_waiting: false,
            pit_rule: PitRule::default(),
            race_rules: Default::default(),
            max_players: 8,
            current_player_count: 0,
            spectator_count: 0,
            state: SessionState::Lobby,
            visibility: SessionVisibility::Public,
            password_hash: None,
            created_at: std::time::Instant::now(),
            persistent: false,
        };

        lobby.register_session(session_info).await;
        assert_eq!(lobby.get_session_count().await, 1);

        let sessions = lobby.get_available_sessions().await;
        assert_eq!(sessions.len(), 1);
        assert!(!sessions[0].weekend_waiting);

        // A weekend between phases is listed finished and waiting, under
        // the sky of the day it is on.
        let wet = SessionConditions {
            weather: Weather::HeavyRain,
            ..SessionConditions::DEFAULT
        };
        lobby
            .set_session_state(session_id, SessionState::Finished, true, wet)
            .await;
        let sessions = lobby.get_available_sessions().await;
        assert_eq!(sessions[0].state, SessionState::Finished);
        assert!(sessions[0].weekend_waiting);
        assert_eq!(sessions[0].conditions, wet);

        lobby.unregister_session(session_id).await;
        assert_eq!(lobby.get_session_count().await, 0);
    }

    #[tokio::test]
    async fn test_join_session() {
        let lobby = LobbyManager::new();
        let player_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();

        // Add player to lobby
        let player = LobbyPlayerState {
            player_id,
            player_name: "TestPlayer".to_string(),
            connection_id: Uuid::new_v4(),
            selected_car: None,
        };
        lobby.add_player(player).await;

        // Register session
        let session_info = LobbySessionInfo {
            session_id,
            host_player_id: Uuid::new_v4(),
            host_name: "Host".to_string(),
            track_name: "Test Track".to_string(),
            track_file: "tracks/TestTrack.yaml".to_string(),
            track_config_id: Uuid::new_v4(),
            session_kind: SessionKind::Multiplayer,
            conditions: SessionConditions::DEFAULT,
            damage: DamageLevel::Full,
            lap_limit: 3,
            race_seconds: None,
            classes: Vec::new(),
            weekend_waiting: false,
            pit_rule: PitRule::default(),
            race_rules: Default::default(),
            max_players: 8,
            current_player_count: 0,
            spectator_count: 0,
            state: SessionState::Lobby,
            visibility: SessionVisibility::Public,
            password_hash: None,
            created_at: std::time::Instant::now(),
            persistent: false,
        };
        lobby.register_session(session_info).await;

        // Join session
        let joined = lobby.join_session(player_id, session_id).await;
        assert!(joined);

        // Player is still in lobby (join_session keeps them in the players list)
        assert_eq!(lobby.get_lobby_count().await, 1);

        // Player should be in session
        let player_session = lobby.get_player_session(player_id).await;
        assert_eq!(player_session, Some(session_id));
    }

    #[tokio::test]
    async fn test_spectator_mode() {
        let lobby = LobbyManager::new();
        let player_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();

        // Add player to lobby
        let player = LobbyPlayerState {
            player_id,
            player_name: "Spectator".to_string(),
            connection_id: Uuid::new_v4(),
            selected_car: None,
        };
        lobby.add_player(player).await;

        // Register session
        let session_info = LobbySessionInfo {
            session_id,
            host_player_id: Uuid::new_v4(),
            host_name: "Host".to_string(),
            track_name: "Test Track".to_string(),
            track_file: "tracks/TestTrack.yaml".to_string(),
            track_config_id: Uuid::new_v4(),
            session_kind: SessionKind::Multiplayer,
            conditions: SessionConditions::DEFAULT,
            damage: DamageLevel::Full,
            lap_limit: 3,
            race_seconds: None,
            classes: Vec::new(),
            weekend_waiting: false,
            pit_rule: PitRule::default(),
            race_rules: Default::default(),
            max_players: 8,
            current_player_count: 2,
            spectator_count: 0,
            state: SessionState::Racing,
            visibility: SessionVisibility::Public,
            password_hash: None,
            created_at: std::time::Instant::now(),
            persistent: false,
        };
        lobby.register_session(session_info).await;

        // Join as spectator
        let joined = lobby.join_as_spectator(player_id, session_id).await;
        assert!(joined);

        // Should be spectating
        assert!(lobby.is_spectator(player_id).await);
        assert_eq!(
            lobby.get_spectating_session(player_id).await,
            Some(session_id)
        );
    }

    fn open_session(session_id: SessionId, max_players: u8) -> LobbySessionInfo {
        LobbySessionInfo {
            session_id,
            host_player_id: Uuid::new_v4(),
            host_name: "Host".to_string(),
            track_name: "Test Track".to_string(),
            track_file: "tracks/TestTrack.yaml".to_string(),
            track_config_id: Uuid::new_v4(),
            session_kind: SessionKind::Multiplayer,
            conditions: SessionConditions::DEFAULT,
            damage: DamageLevel::Full,
            lap_limit: 3,
            race_seconds: None,
            classes: Vec::new(),
            weekend_waiting: false,
            pit_rule: PitRule::default(),
            race_rules: Default::default(),
            max_players,
            current_player_count: 0,
            spectator_count: 0,
            state: SessionState::Lobby,
            visibility: SessionVisibility::Public,
            password_hash: None,
            created_at: std::time::Instant::now(),
            persistent: false,
        }
    }

    async fn lobby_player(lobby: &LobbyManager) -> PlayerId {
        let player_id = Uuid::new_v4();
        lobby
            .add_player(LobbyPlayerState {
                player_id,
                player_name: "P".to_string(),
                connection_id: Uuid::new_v4(),
                selected_car: None,
            })
            .await;
        player_id
    }

    async fn counts(lobby: &LobbyManager, session_id: SessionId) -> (u8, u8) {
        let state = lobby.state.read().await;
        let s = &state.sessions[&session_id];
        (s.current_player_count, s.spectator_count)
    }

    /// A spectator who asks to watch again and again is counted once: the
    /// count never grows past the people watching (a `u8` that only grew
    /// panicked the game loop on its 256th join in a debug build).
    #[tokio::test]
    async fn a_spectator_is_counted_once() {
        let lobby = LobbyManager::new();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        lobby.register_session(open_session(a, 8)).await;
        lobby.register_session(open_session(b, 8)).await;
        let watcher = lobby_player(&lobby).await;

        for _ in 0..300 {
            assert!(lobby.join_as_spectator(watcher, a).await);
        }
        assert_eq!(counts(&lobby, a).await, (0, 1));

        // Watching another moves the count with them.
        assert!(lobby.join_as_spectator(watcher, b).await);
        assert_eq!(counts(&lobby, a).await, (0, 0));
        assert_eq!(counts(&lobby, b).await, (0, 1));
        assert_eq!(lobby.leave_spectating(watcher).await, Some(b));
    }

    /// A driver is counted in one session, once.
    #[tokio::test]
    async fn a_driver_is_counted_once() {
        let lobby = LobbyManager::new();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        lobby.register_session(open_session(a, 8)).await;
        lobby.register_session(open_session(b, 8)).await;
        let driver = lobby_player(&lobby).await;

        assert!(lobby.join_session(driver, a).await);
        assert!(lobby.join_session(driver, a).await);
        assert_eq!(counts(&lobby, a).await, (1, 0));

        assert!(lobby.join_session(driver, b).await);
        assert_eq!(counts(&lobby, a).await, (0, 0));
        assert_eq!(counts(&lobby, b).await, (1, 0));
        assert_eq!(lobby.get_player_session(driver).await, Some(b));
    }
}
