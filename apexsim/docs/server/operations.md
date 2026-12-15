# Running the server

How to start, configure, secure, watch and deploy `apexsim-server`. The
command line and every `APEXSIM_*` environment variable are listed in
[server/server/CMDLINE.md](../../server/server/CMDLINE.md) (shipped in a release as
`Server\server.md`); this page covers the rest.

## Code

- `server/server/src/main.rs` (CLI, tracing, shutdown), `config.rs`
  (`ServerConfig`, defaults, `validate`, `apply_env_overrides`), `server.rs`
  (`run_server_from`), `health.rs` and `metrics.rs` (health port).
- `server/server/src/admin/` - the web dashboard (`mod.rs` auth and TLS, `api.rs`
  views, `hosted.rs` sessions the server runs, `schedule.rs`, `content.rs`
  switched-off content and uploads, `bans.rs`, `logbuf.rs`, `sampler.rs`,
  the page in `web/`).
- `server/sim/src/debug_hooks.rs` - `[debug]` stand-in driver and timed events.
- `server/Dockerfile`, `Dockerfile.content`, `docker-compose.yml`,
  `docker-entrypoint.sh`, `server.docker.toml`; `scripts/deploy_server.ps1`.

## Starting it

```bash
cd server/server && cargo run --release                     # ./server.toml
apexsim-server --config /etc/apexsim/server.toml --log-level debug
```

Paths in the config (`content`, `showcase`, `records`, TLS files) and the
`./replays` folder resolve against the working directory. A config file that
is absent means built-in defaults (logged); one that is present but does not
parse or validate stops the server. Validation covers the tick rate
(30-1000), bind addresses, that the content folders exist, the log level,
`heartbeat_timeout_ms > heartbeat_interval_ms`, non-zero divisors, TLS
paths when TLS is required, an `[admin] token` of at least 16 characters
when one is set, and the open-network rule: a `tcp_bind` or `udp_bind` that
is not loopback (`0.0.0.0` included) with `auth.mode = "dev"` or
`require_tls = false` is refused unless `[auth] allow_insecure_network =
true` (`APEXSIM_AUTH_ALLOW_INSECURE_NETWORK`) says the operator means it.
A loopback server needs no opt-in.

Three config files exist, for three places:

| File | Used by | Notes |
|---|---|---|
| `server/server/server.toml` | `cargo run` in `server/server/` | Development: 420 Hz, binds 0.0.0.0, TLS off, auth `dev` with `allow_insecure_network = true` (a LAN), content root `../../../apexsim-content` |
| `server.toml` (code root) | Copied into the release package's `Server\` | `server/server/server.toml` with release-relative paths (content root `./content`); keep the two in step |
| `server/server.docker.toml` | The Docker image | Paths under `/content` and `/data`; dashboard on 0.0.0.0; auth `dev`, TLS off and `allow_insecure_network = true`, to turn off once token auth and TLS are set |

All three run at 420 Hz.

## Ports

| Port | Key | What |
|---|---|---|
| 4938/tcp | `[network] tcp_bind` | Login, lobby, sessions, reliable messages |
| 4939/udp | `[network] udp_bind` | Telemetry out, input in, after the UDP handshake |
| 4940/tcp | `[network] health_bind` | `/health`, `/ready`, `/metrics`, `/showcase`, `/recordings` |
| 4941/tcp | `[admin] http_bind` | Dashboard over HTTP (empty: off) |
| 4942/tcp | `[admin] https_bind` | Dashboard over HTTPS (empty: off) |

The built-in defaults bind loopback; to host, bind 4938 and 4939 to
`0.0.0.0` and open 4938/tcp and 4939/udp.

## Configuration

Every section and its keys (defaults from `config.rs`):

- `[server]` - `tick_rate_hz` (420), `max_sessions` (8; a create beyond it is
  refused), `session_timeout_seconds` (300: how long a finished session
  lingers before removal), `reconnect_grace_seconds` (60: how long a session
  whose drivers have all lost their connection waits for one to come back,
  [sessions.md](sessions.md#reconnecting)).
- `[network]` - the three binds, `tls_cert_path` / `tls_key_path`,
  `require_tls` (true), `heartbeat_timeout_ms` (5000), `heartbeat_interval_ms`
  (1000; only validated against the timeout, the server sends nothing on it),
  `telemetry_divisor` (7: telemetry every 7th tick, 60 Hz at 420 Hz).
- `[content]` - `root` (`APEXSIM_CONTENT`; empty is the sibling checkout
  `../../../apexsim-content`, as seen from `server/server/`), whose `cars/` and `tracks/`
  the server reads; `cars_dir`, `tracks_dir` (`APEXSIM_CONTENT_CARS_DIR` /
  `_TRACKS_DIR`) name either folder elsewhere and win over the root. Each is
  read as `default/` then `custom/`; `skip_imported_tracks` (false; the debug test servers set it).
- `[logging]` - `level`, `console_enabled`, `file_enabled` (JSON lines,
  daily rotation, async writer), `file_dir` (`./logs`). `RUST_LOG` wins over
  `--log-level`, which wins over the file.
- `[auth]` - `mode = "dev"` accepts any token (logged as a warning); `mode =
  "token"` accepts only one of `tokens`. `allow_insecure_network` (false):
  the opt-in a non-loopback game port needs with dev auth or without
  `require_tls` (above); every shipped config sets it, for a LAN.
- `[records]` - `enabled`, `dir` (`./records`), `replay_dir` (`./replays`,
  `APEXSIM_REPLAY_DIR`): lap records, ghosts and the
  stored qualifying results ([sessions.md](sessions.md)); `serve_replays`
  (true): the health port hands out the replay folder's recordings and the
  lobby says so (`LobbyState.recordings_port`), for the session browser's
  Recorded list. A `health_bind` on loopback keeps them to this machine.
  `keep_replays` (0: no limit) and `keep_replays_mb` (0: no limit): how many
  finished replays the folder keeps and how many MB they may take. Each
  replay written deletes the oldest beyond either (by modification time,
  the `.apxs` and its `.meta.json` together, and a `.bin` from before
  streams), never the newest one (`stream_recorder::prune`). A 16-car hour
  is about 24 MB ([../game/spectator.md](../game/spectator.md#the-stream-format)).
  `results` (true): each finished race's classification as
  `results/<session>_<unix>.json` and `.csv` under `dir` (`results.rs`,
  `GameSession::classification`): place, driver, car, status, laps, best
  lap, race time, the gap or laps down, the pit rule's penalty, the car's
  class and its place in it (the Discord line carries the class place in
  a multi-class race).
  `webhook_url` (empty: off) also POSTs each result to an `http://` or
  `https://` endpoint (`webhook.rs`, checked against the built-in Mozilla
  roots, 10 s timeout, never retried, at most 64 KB of the reply read);
  `webhook_format` is `json` (the result as written) or `discord` (a
  `{"content": ...}` message: track, distance, a line a car, cut to 2000
  characters, with `allowed_mentions: {"parse": []}` so no name pings
  anyone, and Discord's markdown characters in names escaped). A CSV cell
  of free text (a name, a class) that starts with `=`, `+`, `-`, `@`, a tab
  or a carriage return is written with a leading `'`, so a spreadsheet
  shows it rather than running it (`results::csv_cell`; the events' sheets
  and the dashboard's History export do the same).
- `[physics]` - `road_contact = "mesh"` (default) or `"centerline"`
  ([apexsim-content/docs/road-mesh.md](../../../apexsim-content/docs/road-mesh.md)).
- `[showcase]` - `enabled`, `dir` (`./showcase`), `list` (`./showcase.yml`,
  rendered into `dir` at startup), `playlist`, `mode` (`loop` | `rotate`),
  `stream_divisor` ([../game/spectator.md](../game/spectator.md)).
- `[admin]` - below.
- `[[balance]]` - balance of performance, one table a car (`balance.rs`):
  `car` (its car.toml `name`, case ignored, or its id), `ballast_kg` (0,
  -200 to 300), `power` (1.0, 0.5-1.5: the torque curve scaled, as the
  setup's torque map does) and `downforce` (1.0, 0.5-1.5: both lift
  coefficients, drag left alone). Applied once to the cars as loaded, so
  every session, the AI's plans, the racing line and the setups see the
  balanced car; a car no table names is untouched, and a table naming no
  car is logged. Out-of-range values fail the config check. A driver's
  `SessionJoined.Physics` names their car's figures (`balance`), so a
  predicting client steps the balanced car too.
- `[debug]` - below.

An `[ai]` table left in an older server.toml is ignored: the AI's driving
comes from each driver's skill ([ai.md](ai.md)).

Environment overrides use the `APEXSIM_` prefix (`APEXSIM_NETWORK_TCP_PORT=9100`,
`APEXSIM_SERVER_TICK_RATE_HZ=120`, `APEXSIM_PHYSICS_ROAD_CONTACT=centerline`...);
a `_PORT` variable replaces only the port of its bind. Each applied override
is logged (a `TOKEN` variable by name only, never its value); one that does
not parse is logged and ignored. The full list is in
CMDLINE.md.

## TLS and authentication

- `require_tls = true` (the built-in default) refuses to start without a
  loadable certificate and key. With `require_tls = false`, empty paths mean
  plaintext (logged as info) and set-but-unusable paths fall back to
  plaintext with a warning. Every shipped config file sets it false.
- The game speaks TLS 1.2/1.3 on the TCP port (`FApexTcpConnection`,
  settings.yml `server.tls`, default `auto`: TLS first, plaintext only when
  the server drops the hello unanswered; see
  [../game/client.md](../game/client.md#startup-settings-settingsyml)), so a
  server with TLS on is joined as it is. **UDP is never encrypted**: telemetry
  and input travel in the clear. Every datagram a client sends is sealed
  with a per-connection key that `AuthSuccess` delivered over the (TLS) TCP
  connection and a rising sequence number
  ([protocol.md](protocol.md#transport)), so a forged source address, a
  tampered input or a replay is dropped and counted in
  `apexsim_udp_datagrams_rejected`.
- The server does not make a certificate for the game port (only the
  dashboard makes itself a self-signed one). Make one with
  `openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout certs/server.key -out certs/server.crt -days 365 -subj "/CN=race.example.net" -addext "subjectAltName=DNS:race.example.net,IP:192.168.1.50"`
  (the names and addresses players will type as `host`; rustls reads a PKCS#8,
  PKCS#1 or SEC1 PEM key).

### Running a server players can join securely

1. Certificate. Either a real one for a DNS name (a public CA such as Let's
   Encrypt: players then need nothing but `host`, since the game checks the
   chain against the Windows root store and the host name), or a self-signed
   one as above.
2. `server.toml`: `tls_cert_path` / `tls_key_path` pointing at them and
   `require_tls = true` (the built-in default; every shipped config file
   sets it false for the local, no-certificate case). The server refuses to
   start when it cannot load them, so a broken path is never silently
   plaintext. Switch `[auth]` to `mode = "token"` for a public server.
3. Self-signed: give players the certificate's SHA-256 fingerprint,
   `openssl x509 -in certs/server.crt -noout -fingerprint -sha256`, for
   `server.tls_fingerprint` in their settings.yml (any spelling: colons or
   not, either case). A game that refuses the certificate logs the
   fingerprint it was shown with the line to add; compare it with yours
   rather than copying it blindly, since an attacker's would look the same.
4. Players who want TLS or nothing set `server.tls: on`. In `auto` the game
   falls back to plaintext against a server that does not speak TLS, which
   an attacker on the path can force by resetting the connection; a pin
   turns that off (a pinned server is TLS-only). A changed certificate
   (renewal) changes the fingerprint: hand out the new one.
5. `server.tls_verify: false` encrypts without checking anything: for a
   development box only.

The game logs which it got: `Connected to <host>:<port> over TLS (TLSv1.3,
<cipher>; <how the certificate was trusted>; SHA-256 ...)` or `Connected to
<host>:<port> in PLAINTEXT`.
- Token mode is a shared secret per server, not player accounts. Player
  identity is the name sent at login; records are keyed by it.
- The game port closes a connection that has not logged in within 10 s,
  keeps at most 1024 TCP connections open (32 per IP address), and locks an
  address out for 60 s after 5 wrong tokens. Players behind one NAT share
  the per-address limit and the lockout.
- Driver keys (`driver_keys.rs`): at most 30 new driver ids are bound to a
  key a minute across the server, and 100 000 in all; a proof past either
  limit drives without its id, as a taken one does. `drivers.json` is
  written off the connection's task, one write at a time; one that does not
  parse is logged and moved aside to `drivers.json.corrupt`.

## Health and metrics

On `health_bind`:

- `/health` - 200 `OK` while running; 503 once shutdown has begun, or when
  the game loop has not ticked for 10 s (stuck or ended). A game loop that
  ends exits the process (code 70) for its supervisor to restart. The port
  closes a connection that has not sent its headers within 5 s or has been
  open 10 minutes, serves 64 connections from the network at once and 8 per
  address (the machine's own are not capped by the 64), streams
  `/recordings/<file>` from disk, and lists `/recordings` at most every 5 s.
- `/ready` - 200 once content is loaded and the sockets are bound.
- `/metrics` - Prometheus text: `apexsim_connected_players`,
  `apexsim_active_sessions`, `apexsim_telemetry_messages_sent`,
  `apexsim_input_messages_received`, `apexsim_session_tick_panics`,
  `apexsim_tcp_messages_dropped`, `apexsim_udp_messages_dropped`,
  `apexsim_udp_datagrams_rejected` (inbound datagrams the seal refused),
  `apexsim_clients_disconnected_backpressure`, `apexsim_showcase_frames_sent`,
  `apexsim_showcase_viewers`, and the `apexsim_tick_duration_us` histogram.
- `/showcase` - JSON status of the showcase channels.
- `/recordings` - the finished sessions in the replay folder, newest first, at
  most 200, as the dashboard's history lists them (`stream_recorder::history`,
  with each one's `file` and `track_id`); `/recordings/<file>` is that
  stream. Only the recorder's own `replay_*.apxs` names are served
  (`is_served_stream`). Off with `[records] serve_replays = false`.

The loop also warns for every tick over budget and when the rate over 5 s
falls under 90% ([../architecture.md](../architecture.md#tick-timing-on-windows)).

## Admin dashboard

A web page for operators on `[admin] http_bind` / `https_bind` (default
`127.0.0.1:4941` / `:4942`), compiled into the binary from
`server/server/src/admin/web/`; nothing is served from disk.

- **Access**: everything under `/api` needs `[admin] token`, at least 16
  characters (empty: a random one each start, printed once on the console,
  stderr, and never into the log or the Logs view). The login page trades it
  for an HttpOnly, SameSite=Strict cookie lasting 12 h (`Secure` over
  HTTPS); scripts may send `Authorization: Bearer <token>`. Five wrong
  tokens from one address, at the login and as Bearer alike, lock it out
  for a minute (429); writes with a foreign `Origin` are refused.
  `redirect_http_to_https` sends plain HTTP to the HTTPS listener.
- **Host names**: a request whose `Host` is not a literal address,
  `localhost` (or a name under it), this machine's name (`COMPUTERNAME` /
  `HOSTNAME`) or one of `[admin] host_names` (`APEXSIM_ADMIN_HOST_NAMES`,
  comma separated) gets 421, so a page that rebinds its own name to the
  dashboard's address (DNS rebinding) reaches nothing. A dashboard reached
  by a DNS name needs that name in `host_names`.
- **HTTPS certificate**: `[admin] tls_cert_path` / `tls_key_path`, else the
  game port's when those files exist, else a self-signed one written beside
  `bans_file` as `admin-selfsigned.crt/.key` (the key at mode 600 on
  Unix).
- **Views** (`api.rs`): overview, live sessions and any car's telemetry,
  timing, sessions (host, start, stop, restart, broadcast; below), schedule
  (below), players (ping, mute, kick, ban, unban, and removing an AI car from its
  session), history (recorded sessions from `replays/`, each with its laps,
  fastest lap and every car's best and laps; CSV export), logs (a ring
  buffer of `log_buffer_lines`, fed by `admin::logbuf::LogBufferLayer`;
  filter, download), incidents (below), performance (1 s samples over 2
  minutes), config (below), content (below), events (below).
- **Hosted sessions** (`hosted.rs`): the Sessions view opens a session the
  server runs, from the same settings a player's create screen has (track,
  the car whose class the AI races in, player slots, AI cars and level,
  laps, a timed race or a weekend, weather, time of day, damage, the pit
  rule, and the race rules: the start, a formation lap, the penalties, the
  safety car and a reverse grid, `HostedSpec.race_rules` as
  `CreateSession.race_rules`). Its host is
  the server (`hosted::SERVER_HOST_ID`, which no connection has), its lobby
  host name the name given; players find it in the session list and join.
  It stays with nobody in it (`GameSession::hosted`,
  `LobbySessionInfo::persistent`) and only the dashboard moves it: START
  (into the countdown, or a weekend's first phase), NEXT PHASE (a weekend
  between phases waits for it), RESTART (ends it and opens it again with
  the same settings, in its lobby) and STOP. START and STOP work on a
  player's session too. STOP sends everyone in the session a `ServerNotice`
  with the reason and a `SessionLeft`. RESTART (`hosted::restart`) sends the
  notice and then seats them in the new session as a join would: each
  connected driver in their car (`handle_join_session`), each spectator
  watching (`handle_join_as_spectator`), with no `SessionLeft` in between;
  a driver whose seat was being held is not carried over (an event's
  session is refused: STOP it and the event opens it again). The client takes
  a `SessionJoined` for another session that it did not ask for as that
  move (`UApexNetSubsystem`: back to the lobby state, a spectator if seated
  at grid position 0). A broadcast sends a `ServerNotice` to everyone
  connected or to one session.
- **Schedule** (`schedule.rs`, kept in `[admin] schedule_file`): an entry is
  a hosted session's settings, a start time, how many minutes before it the
  session opens in the lobby, and once, daily or weekly. A task checks it
  every second: it opens the session at the open time, starts it at the
  start time and moves the entry on to its next time (a one-off is done),
  and while that session runs it moves a weekend on as each phase ends
  (unless the entry says to wait for NEXT PHASE). An occurrence more than 10
  minutes late to open (the server was down) is skipped and noted; one ended
  before its start counts as cancelled. Times are Unix seconds, so a daily
  entry keeps to UTC across a change of the clocks; the page shows them in
  the browser's time.
- **Events** (`crate::events`, [sessions.md](sessions.md#events-across-restarts)):
  a weekend kept across restarts, in `<records>/events/<id>.json`. The
  Events view lists them (name, track, phase, entries against the
  player slots, the session open for it and its state, the last error
  opening one) with OPEN, START, NEXT PHASE (while the session waits for
  it), CLOSE, OPEN / CLOSE ENTRIES and DELETE; a row unfolds its entry list
  (each with REMOVE), its schedule (each phase's start in the browser's
  local time, empty for one started by hand, how many minutes ahead it
  opens and the break between knockout rounds, SAVE SCHEDULE; an edit
  survives the list's repaint) and every finished phase's results (each
  phase's replays as REPLAY links, `/api/replays/<file>`; EXPORT JSON and
  EXPORT CSV for the weekend's sheets), and the
  form under it makes one from a name, the entry rule, a hosted session's
  settings and an optional schedule. A scheduled event's phase column says
  when it starts ("STARTS IN 12M 05S"). The API under it: `GET /api/events` and
  `/api/events/<id>` (the event, the session open for it, its state, mode,
  `awaits_advance`, its `schedule` and `next_start`); `POST /api/events` with `{ "name", "spec": <a hosted session's
  settings>, "entries_open", "schedule": { "practice_at", "qualifying_at",
  "race_at", "open_minutes", "round_break_s" } }` makes one (id the name's
  slug; the times Unix s, each optional); `/api/events/<id>/schedule` with
  a schedule replaces it; `GET /api/events/<id>/sheets.json` and
  `/sheets.csv` download the weekend's sheets (the event JSON also carries
  `replays`, each kept phase's recordings); under the events, the
  championships ([sessions.md](sessions.md#championships)): each with its
  rounds (each raced one with its fastest lap: who, the time, "+" when it
  scored), its standings (place, driver, points, wins, FL: the rounds whose
  fastest-lap points they scored, the place in each round) and its rounds,
  points table and fastest-lap rule to edit (SAVE, DELETE), and a form for
  a new one (name, event ids in round order, points, FASTEST LAP POINTS
  0-5, FASTEST LAP SCORES on a points finish or at any place); the API is
  `GET /api/championships` (each with `rounds` and `standings`), `POST
  /api/championships` with `{ "name", "events", "points",
  "fastest_lap_points", "fastest_lap_any_place" }`, `POST
  /api/championships/<id>` with any of `events`, `points` and the two
  fastest-lap keys (one left out keeps its value), and `DELETE
  /api/championships/<id>`;
  `POST /api/events/<id>/open` opens its session (and keeps it open across
  restarts), `/start` starts that session (its next phase), `/advance`
  moves it on between phases (recording the one finished), `/close` ends
  the session and stops reopening it, `/entries` with `{ "open": bool }`
  opens or closes the entry list, `/entries/<driver id>/remove` takes an
  entrant off; `DELETE /api/events/<id>` deletes the event and ends its
  session.
- **Incidents** (`api.rs`, [sessions](sessions.md#incidents)): a race's
  incident list for stewards, picked from the races running
  (`GET /api/sessions/<id>/incidents`, with each car's penalties as they
  stand) and the finished ones kept beside the results
  (`GET /api/incidents`, the newest 50, each matched to its replay: the same
  session's recording begun last before the list was written), filtered by
  kind. A row opens the jump into the replay: DOWNLOAD REPLAY
  (`GET /api/replays/<file>`, only the recorder's own `replay_*.apxs`) and
  the game's command line that plays it from three seconds before
  (`-ApexWatchReplay=<the downloaded file> -ApexWatchReplayAt=<s>`, which
  seeks once the replay has loaded, or `apexsim.watch seek <s>` in the
  console while watching it; [spectator](../game/spectator.md#replays)). The
  game has the same list on its results screen
  ([client](../game/client.md#session-results-uiapexsessionresultswidgetcpp)). In a running race CLEAR
  takes a penalty back (`POST /api/sessions/<id>/penalties/<car>/<index>/clear`,
  the index in the order given; 409 when there is none), and the row above
  the list gives one: a car, Time / Drive-through / Stop-go and the seconds
  (1-60), confirmed in a dialog (`POST
  /api/sessions/<id>/penalties/<car>/give` with `{"kind": "time" |
  "drive_through" | "stop_go", "seconds": n}`; 409 outside a race or for a
  car past the flag).
- **Content** (`content.rs`): every car and track can be switched off (kept
  in `[admin] content_file`): the lobby leaves it out, a select or create
  naming it is refused with `Error 403`, and the AI field is never dealt it
  (`GameSession::ai_excluded_cars`); a session already on it runs on.
  Uploads go one file per request into `custom/` and load at once: a
  `car.toml` to `cars/custom/<car name>/`, a track's YAML and its sidecars
  to `tracks/custom/<Stem>/` (sidecars first: the YAML puts it in the
  catalog, and a re-uploaded sidecar is read again by the next session on
  the track). A `car.toml` or track YAML is parsed from the uploaded bytes
  before anything is written, so one that does not load never reaches the
  disk; a `car.toml` is at most 1 MB and a track YAML 16 MB (a sidecar up
  to the 256 MB request limit). Uploads run one at a time and write with no
  state lock held, then add the car or track under the lock. An upload
  never takes a loaded car's or track's id unless it is the same custom file
  again, never writes over a file that holds another car or track, and a
  name Windows keeps for a device (`CON`, `NUL`, `COM1`...) is refused. Players need the same files to race on
  them (the client renders from its own content), and the content checksum
  tells them when theirs differ.
- **Config** edits the `server.toml` the process was started from:
  validated as at startup, `.bak` kept, atomic write, both at mode 600 on
  Unix (the file holds tokens). The keys in `config::FILE_ONLY_KEYS` (the
  content, records, replay, showcase and log folders, every TLS and state
  file path, `records.webhook_url` and `auth.allow_insecure_network`) are
  refused with 422 when a save changes them: they are edited in the file on
  the server's disk, so the dashboard's token cannot point the server's
  writes or requests elsewhere. The keys in
  `config::LIVE_KEYS` apply as it is saved (`[server]` max_sessions,
  session_timeout_seconds, reconnect_grace_seconds; `[auth]`, read at each
  `Authenticate`; `[logging] level`, unless `RUST_LOG` or `--log-level`
  set it; `[admin] log_buffer_lines`; `[debug]`, from the next session); an
  `APEXSIM_` variable still wins. The save answers which keys applied and
  which wait for a restart.
- **Restart** (RESTART SERVER on the Config view, `POST /api/server/restart`)
  stops the process and brings it back on the saved file, for the keys a
  save cannot apply. What happens is `[admin] restart`: `respawn` (the
  default) shuts this process down as a signal would (every player gets the
  shutdown notice and is dropped), then starts a copy of it with the same
  command line and environment, told through `APEXSIM_RESTART_WAIT` to wait
  (up to 30 s) for the game ports to come free; `exit`
  only shuts down, for a supervisor that starts it again (the Docker image
  sets it: `restart: unless-stopped` in the compose file); `off` refuses
  with 409 and hides the button. The page polls `/api/overview` until the
  API answers again and reloads. A copy started by `respawn` inherits the
  console and the standard streams, so a script that waits on the first
  process's output keeps waiting on the copy's.
- **Bans** match IP or name at `Authenticate` and persist in `bans_file`,
  written to a file beside it and renamed. A `bans_file` that is there but
  cannot be read or parsed stops the server at startup with the reason
  (fix or remove it): loading it as "no bans" would let everyone in and
  the next ban would write over it. A
  kick sends `Error 403` and closes the connection through the normal
  disconnect path (`TransportLayer::kick_player`).
- **Mute** (`POST /api/players/<id>/mute`, `/unmute`; the MUTE / UNMUTE
  button) stops a player's chat lines (`crate::chat::ChatGuard`): they get
  `Error 403` and nobody hears them. Kept for the server's life, across a
  reconnect, not on disk.

- **Ping** is the game's own measure of its heartbeat round trip,
  reported in the next `Heartbeat` (`ping_ms`); a client that does not
  report one shows none.

Tests: `server/server/tests/all/admin_test.rs` (`a_session_is_run_from_the_dashboard_alone`
is the end-to-end check). `cargo test --test all
admin_test::serve_demo_dashboard -- --ignored --nocapture` serves it on 19003/19004
(token `demo-dashboard-token`) over a live AI race.

## Docker

`server/Dockerfile` builds both binaries into a slim Debian image running as
user `apexsim`, working directory and volume `/data`, ports 4938-4942, a
`HEALTHCHECK` on `/health`. Both images are built from the folder that holds
the roots, each filtered by its own `<Dockerfile>.dockerignore`: the server
builds against `apexsim/server/sim` and `apexsim-lib/formats` (`docker build -f
apexsim/server/server/Dockerfile -t apexsim-server .`). Content is not baked in:
`Dockerfile.content` (`docker build -f
apexsim/server/server/Dockerfile.content -t apexsim-content .`) packs
`apexsim-content/cars`, `apexsim-content/tracks` (with the generated sidecars)
and `apexsim/showcase.yml`, and on start replaces the `/content` volume
with them; the server renders the showcases into `/data/showcase`, which
survives it. `docker-compose.yml` runs the content job, then the server.
`docker-entrypoint.sh` copies `/etc/apexsim/server.toml` (the image's, or the
deploy script's rendered one mounted over it) to `/data/server.toml` at mode
600 and records it in `/data/.server.toml.template`. While that template
stays the same, the copy keeps the dashboard's edits. When it changes, the
copy is made again and the previous one is kept as `/data/server.toml.bak`.
`docker-compose.yml` publishes 4938/tcp and 4939/udp on every interface and
the health port and dashboard on the host's 127.0.0.1 only (publish 4940 to
offer replays and showcases; reach the dashboard through an ssh tunnel),
with a 4 GB memory limit, 1024 pids, no capabilities and a capped log.
`server.docker.toml` has TLS off, auth `dev` and `allow_insecure_network =
true`: fine on a LAN, not on the internet. Once token auth and TLS are set,
turn the opt-in off (`APEXSIM_AUTH_ALLOW_INSECURE_NETWORK=false`).

`scripts/deploy_server.ps1` deploys both images to a remote Docker host over
ssh from `deploy/deploy.user.psd1` (gitignored; start from
`deploy/deploy.sample.psd1`), rendering `docker-compose.yml` and
`server.toml` into `build/deploy/`. `-Action deploy|status|logs|restart|stop`,
`-SkipBuild`, `-SkipServer`, `-SkipContent`, `-DryRun`. It uploads
`server.toml` to `RemoteDir/config/` and the certificate to
`RemoteDir/certs/`, both mode 700 before anything lands in them, and
refuses a `TlsFromHost` or a resolved `RemoteDir` that is not a plain
absolute path.

## Files the server writes

`[records] dir`: `lap_records.json`, `ghosts/*.msgpack`, `qualifying.json`,
`drivers.json` (each driver id's key, the first one seen; delete a line to
let a driver who lost their install take their id back with a new key),
`results/*.json` and `*.csv` (a finished race's classification),
`results/*.incidents.json` (its incident list,
[sessions](sessions.md#incidents)),
`events/<id>.json` (each event: its spec, entries, AI field, phase and results)
and, once a phase is kept, `events/<id>.sheets.json` and `.sheets.csv` (the
weekend's sheets), `championships/<id>.json` (each championship's rounds and
points table),
the watched hotlaps' `watch_levels.json` and `watch_ghosts/*.msgpack`,
and by default the dashboard's `bans.json`, `content.json` (switched-off
content) and `schedule.json` (a corrupt records file is logged and treated
as empty, except `bans.json`, which stops the startup, and `drivers.json`,
which is moved aside). A record's `ghost_file` is read and deleted only as
a plain file name inside `ghosts/`. `./replays/`: a replay (`.apxs` plus a `.meta.json`) per finished race,
streamed to `.recording_<session>.blocks` while racing, kept to `[records]
keep_replays` / `keep_replays_mb` when they are set. `[logging] file_dir` when file
logging is on.

## Shutdown

SIGINT or SIGTERM marks `/health` unhealthy, sends every client `Error 503
"Server is shutting down"`, waits 500 ms and exits.

## Debug hooks

`[debug]` (`APEXSIM_DEBUG_STAND_IN_DRIVER`, `APEXSIM_DEBUG_EVENTS`): never on
a server people race on. `stand_in_driver = true` has an AI drive every
human's car in every mode (race, practice, qualifying runs and shoot-outs
once the car is out of its garage), with the steering aid off whatever the
driver's profile says (`hand_cars_to_stand_in`, each tick); `events = "<s of green>:<host|all|car index>:<action>;..."`
fires `wear=P`, `puncture=FL`, `leak=FL:KPA`, `flatspot=FL:S`,
`heat=FL:C` (a tyre's tread and core at C °C; `front`, `rear` or `all` for
several),
`damage=<zone>:P`, `brakewear=P`, `pit`, `boost=S`, `gear=N[:S]` (the box put straight into gear N, protection or not; with S, the stand-in asks for gear N for S seconds instead, so a protected box refuses it: a missed downshift to order, or a refused one), `aids=off` or
`pitlane=manual` (the pit autopilot off) at a time
of green. Tests: `server/sim/tests/all/debug_hooks_test.rs`.
`tick_jitter_seconds = N` (`APEXSIM_DEBUG_TICK_JITTER_SECONDS`) logs one
line per N seconds of how evenly the game loop ticked (`tick_jitter.rs`):
the tick-to-tick interval's median, 99th percentile and longest, and its
spread against the tick's budget. Measure on an idle machine.

## Traps

- A plaintext server logs `Message too large ... 369295617 bytes` once per
  game connection in `server.tls: auto`: that is the game's TLS hello read as
  a frame length, before it reconnects in plaintext. Harmless.
- A self-signed certificate without a matching `tls_fingerprint` is refused
  by the game and it does not retry (the same certificate would fail again).
- The dashboard's Config view applies only `config::LIVE_KEYS`; a binding,
  the tick rate, TLS, content folders and the rest need a restart (the save
  says which; RESTART SERVER does it).
- A dashboard reached by a DNS name answers 421 until the name is in
  `[admin] host_names`.
- A server.toml that binds the game ports to `0.0.0.0` with dev auth or
  without TLS, and lacks `allow_insecure_network = true`, stops at startup
  (a Docker `/data/server.toml` from before the key is remade from the
  image's when the image's changes).
- A `respawn` restart whose copy cannot bind in 30 s starts anyway and
  fails on the taken port like any server: the old process is then gone and
  nothing listens. Something else holding the port is the only way there.
- A hosted session never ends by itself in its lobby: STOP it, or let the
  schedule start it. A finished one is removed after
  `session_timeout_seconds` as any is.
