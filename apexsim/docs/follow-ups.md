# Follow-ups

What is left on features that are built: bugs, edge cases, rough edges and
the cleanup a feature left behind. What is built but has not been seen,
heard or felt yet is in [verification.md](verification.md); features not
started are in the [roadmap](roadmap.md); simulation and racing-rule gaps
are in [simulation-gaps.md](simulation-gaps.md). An item lives in exactly
one of the four.

Items are grouped into **packages** the same way as the roadmap: one
package is one go (same code, one check, one commit), it says what it is
for, what is in it and how it is checked, and it takes the priority of its
most urgent item. When an item is done, delete its bullet; when a package
has none left, delete the package. Git history keeps what was done.

- **P0**: blocks someone from playing a race start to finish. Fix before anything else.
- **P1**: core sim-racing experience. Players notice at once when it is wrong.
- **P2**: depth and polish.
- **P3**: nice to have.
- **P4**: unrefined.
- **P5**: cleanup.

## P0: playable end to end

None open.

## P1: core racing experience

### 31. Wheel forces at a standstill

Found at the wheel sitting of 2026-10-23 (ClubSport V2.5, base FF 100%,
game force 0.50, damping 0.25; paddle shifters, no H-shifter). Run files
are local, not in git, under `out/sit/2026-10-23/`.

- Standing still, the rim starts shaking violently. Block A, Caravan GT3
  at Monzarella, after a crash at the first chicane: the server recording
  (`a-monza-1/replays/.recording_3139369d-*.blocks`, car 10) has the car
  standing off the road at 952 m for 46 s, front 57 %, engine 20 %, every
  wheel's slip 0. Ruled out: the server's signals at a standstill are
  clean (a car at rest sends a steady jacking torque, -0.023 at 0.1 input,
  no lock-up or wheelspin), the torque is held down by the stiffness limit,
  the rim correction is off under 3 m/s, and the engine shake at 20 % is
  0.02. Left: the DirectInput damper, 0.3 of the base at a standstill (a
  belt base can buzz under a strong damper with nothing loading the rim),
  and the centring spring re-armed each time the feedback goes stale and
  comes back. The `Wheel forces over 5 s standing:` log line (constant,
  rim speed, the loudest vibration and its Hz, damper, centring share,
  arrivals) tells them apart: one stop at the wheel, then read it.
  Built blind on 2026-10-23 against the second suspect: the centring no
  longer re-arms on a stale frame or two (only after the feedback has been
  gone 1 s, `CentreRearmAfterSeconds`) and gives up on a rim that does not
  move under it for 0.4 s (`CentreGiveUpSeconds`: hands). If the rim still
  shakes, the damper is what is left.

**Check:** sit on the grid and in the pit box with hands off the rim for
30 s: the rim stays still or settles, no growing shake (the `Wheel forces
over 5 s standing:` log line says which force it is).

### 42. Wheel feel: the understeer cue's timing

Found at the wheel sitting of 2026-11-07 (ClubSport V2.5, SEN 910, the
Wheel tab at its defaults; run files local under `out/sit/2026-11-07/`).

- The understeer cue is late on the server's torque (block A, Monza, GT3,
  no added latency) but on time on the predicted car's (block B, 80 ms,
  whose torque reached the rim 78-84 ms before the server's, per the
  `Prediction (on): the steering torque felt ... before` lines). The tyre
  model is therefore left alone (`PNEUMATIC_TRAIL_ZERO_AT_SLIP` 1.4).
  What is left is delivery: the 60 Hz feedback messages, the round trip
  and the 12 ms pole. Levers: the predicted car's torque on a wheel even
  without latency, or feedback sent at a finer rate. Re-asked after the
  weight change in `a2-monza-retune` (a heavier corner can move where the
  fall is felt).

**Check:** `a2-monza-retune`'s understeer row.

## P2: depth

### 6. Circuit dressing

Prop-kit and `ats-dress` work on circuits and pieces that are built. Laid by
the same `ApexProps` code.

- Mandarina Bay: the F1 pit building (`building_pit_street`) placed, a
  quay rail along the water, a catch fence pass (its 19 corners are named
  and numbered now).
- The Nurburgring's routes are three circuits (`Nuerburgerring`,
  `Mordschleife`, `Nuerburgerring24` built by `combine_tracks.py`), not one
  track with selectable routes: the track format, the session and the lap
  timing know one lap per track. The Nordschleife alone from the GP pits
  (the VLN/NLS layout without the GP loop) is not built; it is a
  `COMBINED` entry with the GP's pit straight and the two connectors.
- `extract()` in `tools/osm_layout.py` takes a stand only from its
  grandstand tags: an outline tagged only `leisure=bleachers`, carrying
  just a name ("BMW Tribüne") or tagged `building=yes` (Silverstone's
  Stowe, Vale and Club stands, Le Mans's tribunes) comes out as a building
  or not at all, and a wrapping outline (Hockenheim's Südtribüne) as one
  block on its centroid's side. Every known case is entered by hand in
  `MANUAL_STANDS`; a rule here only matters on the next full extract, and
  only two circuits have one cached.
- Stadium grandstands: a scene names the stadium bays and cap that
  `LayoutGrandstand` lays; `grandstand/stair_tower` is built.
- Nordschleife: rock cuttings. OSM maps no cliff, bare rock or cutting
  along the lap, and the DEM is a surface model that reads the forest's
  canopy as a slope, so no rule can tell a cutting from a tree line; it
  needs a bare-earth terrain model (Rhineland-Palatinate's DGM1) or a
  surveyed list of the cuttings, then a rock-face kit piece.
- Nordschleife: the marshal posts are numbered in lap order from the
  line, not with the real post numbers (OSM maps one, "Posten 44", by the
  GP circuit); a real list goes in a dossier table.
- Nordschleife: the toll lanes stand on the grass: the entrance's access
  lanes and car park are not drawn (no dossier road is baked).
- Nordschleife: the OSM extract the dossier was fitted from is gone from
  `apexsim-content/.cache/osm/`, so the surveyed layers cannot be refitted; a fresh
  extract (the map API tiles in `apexsim-content/.cache/osm/nordschleife_tiles/` are
  newer than the cut) would change the woods and barriers, and so the
  walls: a refit is a groom and an AI survey of its own.
- The kit's venue blocks read flat from the road: the paddock blocks
  (`media_centre`, `hospitality_3f`, `control_tower`, `clubhouse`) have
  slab bands, fins and frames since `build_paddock.py`, but their
  `pit_wall` is still a plain colour, and the street circuits' `skyline_*`
  are untextured facades (Spa's Stand Endurance, the Norisring's towers
  in the R11 run of 2026-10-17). A baked `pit_wall` changes every GLB of
  the building kind that carries the slot at once.
- The vehicle kind's shared slots disagree between GLBs: `vehicle_tyre`,
  `bridge_dark` and `pit_glass` are baked in some and flat in others, and
  whichever GLB the import meets first sets them for all
  (`vehicle_paint_camper` was split off `vehicle_paint_a` for this). One
  definition per slot, re-exported through `build_vehicles.py`.
- Circuits without a layout dossier are dressed with what needs none
  (`dress::lay_far_field`: the far field, and marshal posts with their
  light panels evenly spaced, no named corners to stand at) when they have
  a DEM: Endianapolis, HermanosRodriQueso, MoscowMule. YasMarinara has
  neither, so it has no posts and race control's yellows show on the HUD
  alone there. Endianapolis keeps the stands of the generator before the dossiers: its
  eight `grandstand_corner` bays (2x scale) stand 116 m out from the
  centerline on the grass at the four turns, two straight sections with a
  gap at each (`r8-ims-corners`, 2026-10-25).
  Removing them from the calendar is the owner's option
  ([track-improvements.md](../../apexsim-content/docs/track-improvements.md#status)).
- `groom` and the walls sidecar place a `building/banked_oval_10m`
  module's footprint as a building's, behind its pivot, but the module is
  laid with the banking's line through its middle
  (`ue_export::footprint_is_centred`). Centring it (tried 2026-11-08)
  drops 67 barrier pieces of the lap where Monzarella's oval comes within
  30 m of it (the barrier pass keeps 6 m off a building), so it waits for
  a look at what the lap's barriers should do there.
- Found by the dressing audit, outside dressing:
  - AlbertParkour's centerline is the pre-2021 layout (the Lakeside
    chicane at 2520-2670 m), and Barcelunatic's takes the RACC chicane
    (4100-4210 m) and the tight pre-2021 T10; both are geometry, and the
    stands placed from 2026 maps are counted against them.
  - Bahrainless' line sits at the upstream end of the main grandstand;
    the FIA map puts the control line about 40% of the way from T15 to T1.
  - Nuerburgerring's start lights stand at the finish line; the start
    line is 263 m further on.
  - Gnocchi's dossier fit covers 35% of the centerline (OSM now maps only
    the short layout), under the 90% gate.

**Check:** each circuit by hand in the running game; the track-editor tests.

### 19. AI in imported cars

Since the traffic dodge is measured across the road (ai.md, Traffic) the
imported prototypes leave the road no more than the shipped classes: on
every circuit, seeds 1-3, 90 races each, off-road car-seconds
`AcFriendsFerrari499pLmh` 93.7 and `KsPorsche919Hybrid2016` 160.3 against
`fugazzi-sf26` 124.7 and `yotota-lmp2` 113.0, two thirds of it on the
Mordschleife and Laguna Seca, where the shipped cars go off as much
(contact 131.8 and 137.4 against 97.0 and 121.4). The imported F1s leave the road no more either (2026-10-24, every circuit,
seeds 1-3, 90 races each: off-road `RssFormulaHybrid2021` 102.3,
`KsFerrariSf70h` 67.8 against `fugazzi-sf26` 79.0, Laguna Seca and the
Mordschleife again the most), but they touch other cars more than twice
as much: contact 193.8 and 209.5 against 88.2 (the 919 137.9).

- Bring the imported F1s' contact to the shipped F1's. What it is
  (2026-10-25, `SURVEY_DBG` on eight circuits, AlbertParkour to
  Monzarella in the survey's order but the quiet ones, seeds 1-3, 24
  races a car): all of it is car against car, beside each other in the
  `Race` tactic (the traffic dodge, not a racecraft move), 3-6 m apart
  along the road. The field is no more bunched (within 10 m of a car
  6239 car-s against 5269), but beside one another the imports are closer
  across (within 2.3 m 7.9% of the time against 3.9%) and touch 4.5 times
  as often for the time beside (1.58 car-s of contact per 100 against
  0.35); the contacts start all race long, not on lap one. A trace
  (`SURVEY_TRACE`, AlbertParkour seed 1, car 8 at 33-36 s) shows the
  kind: a car run wide out of a corner at full lock swings back to its
  line across the car beside it, overshooting the dodge's room (2.95 m)
  to 2.1 m. It is the car's handling in the AI's hands, spread over the
  `[physics]` table: the shipped F1 with the RSS import's whole
  `[physics]` table touches 73.6 car-s (its own 15.6, the import 85.1),
  with only its mass, size, wheelbase, tracks, wheel radius, centre of
  gravity and weight split 52.2, and with any one of those 18-28 (the
  centre of gravity, 0.27 m against the shipped F1's default 0.45, and
  the weight split, 0.455 against 0.52, the most). Not the cause, each
  tried alone: ABS and the brakes, the steering lock, the tyres, the
  aero and grip, the engine and turbo lag, the hybrid, the suspension,
  dirty air (switched off, the imports still touched 10 times the
  shipped F1), the lock-up mistake on a car without ABS. Tried and kept
  out: keeping the dodge's room plus the drift across the road over
  0.5 s (or 1 s): imported contact 140 -> 97 (86) on the eight
  circuits, but the shipped classes over the whole calendar, seeds 1-3,
  contact 181 -> 250 and off-road 288 -> 415 (passes 1659 -> 2050, 163
  races in common). The next try is the steering's recovery to the line
  (the Stanley and yaw-damping gains are constants tuned on the shipped
  cars), judged by `SURVEY_DBG`'s tight-beside share. The yaw damping
  alone is not it (2026-10-25, eight circuits: Snorisring, Zandervoort,
  Monzarella, SpaFrankenchamps, Shiverstone, Bahrainless, Hungoverring,
  AlbertParkour; seeds 1-3; contact / off-road car-s for SF70H, RSS,
  shipped F1, GT3): at `YAW_DAMPING` 0.25 65.6/28.6, 67.4/11.4,
  24.1/0.9, 25.1/16.7; at 0.4 60.5/17.1, 54.7/30.4, 13.1/3.5,
  49.0/28.7 (the GT3 twice the contact); at 0.32 62.9/4.0, 47.4/12.1,
  9.9/24.4, 27.9/20.1. The imports stay 2-5 times the shipped F1 at
  every value: a survey of four cars over three seeds takes 12 minutes.
  Nor is the speed of the way back (2026-10-25, the same eight circuits
  and seeds, contact / off-road for SF70H, RSS, shipped F1, GT3): with the
  cross-track term's pull back to the line held to 4 m/s sideways,
  61.2/1.2, 94.3/3.1, 17.1/6.7, 52.2/24.3 against 57.0/28.6, 62.0/0.5,
  18.3/0.9, 22.6/15.1 without; a slower return keeps cars across each
  other longer.
  Alone they hold their plans as the shipped F1 does (2026-10-26,
  `lone_car_against_its_plan` at AlbertParkour, Monzarella and
  Hungoverring: no off-road, the same sliding, lap 1 0.6-1.5 s each), so
  it is traffic alone. In traffic (`SURVEY_DBG`, six circuits:
  AlbertParkour, Monzarella, Hungoverring, Shiverstone, Bahrainless,
  Snorisring; seed 1; two minutes a pass for the three F1s) they also pass
  twice as often (SF70H 47, RSS 42, shipped F1 23), are beside a car
  1.2-1.4 times as long, and touch for 1.5-1.6% of the time beside
  against 0.2%: a cheap loop to try a steering change on before the
  calendar.
  The dodge lane's speed is a lead (2026-10-26, that loop with posh-gt3rs,
  seeds 1-3; contact / off-road car-s for SF70H, RSS, shipped F1, GT3):
  `ai_driver::LANE_GRIP_SHARE` 0.9 (as built) 48.7/28.6, 52.2/0.5,
  13.0/0.9, 16.5/15.1; 0.85 34.3/2.8, 31.3/0.6, 11.4/1.0, 25.6/4.8; 0.8
  43.3/1.7, 28.3/1.9, 12.1/0.0, 26.2/8.8; passes unchanged. 0.85 takes a
  third off the imports' contact but the GT3's rises by half (its off-road
  falls by two thirds): kept out until a whole-calendar survey of the
  shipped classes says which way the GT3 goes, or the share is read off
  the car (a lane's speed planned on the lane's own radius and the car's
  envelope, not a share).
- The 918 Spyder import (`ks_porsche_918_spyder`, a 1709 kg road car)
  fails `car_stability_test::imported_cars_survive_a_full_lock_flick_with_the_steering_aid`
  (sliding 9 m/s after the flick at 80 m/s); an import from before the
  speed map and the second motor fails both stability tests, so it is the
  car's own figures, not those keys.
- The SF70H import (`ks_ferrari_sf70h`) fails the same flick test once its
  ERS delivery profile is carried (`[[hybrid.delivery_point]]`): sliding
  from 76 m/s it deploys 0.2-0.4 of its motor (the profile's 270 km/h
  share and its fourth-gear share) where it had all of it, and spins
  (sliding 37 m/s at the end); with the profile left out it passes. With any
  one of its throttle, speed or gear maps left out it still spins, so it is
  the drive the car is left with mid-slide, not one map. The 2021 RSS
  hybrid fails the test with or without its profile.

**Check:** `SURVEY_CARS=RssFormulaHybrid2021,KsFerrariSf70h,KsPorsche919Hybrid2016,fugazzi-sf26`
on seeds 1-3, totals against the commit before.

### 20. Race control on screen and its edges

The race-start rules and penalties ([server/sessions.md](server/sessions.md#race-start-formation-lap-rolling-start-false-starts),
[penalties](server/sessions.md#penalties))
are on the wire and run on the server, and the create screen offers them;
the client does not show all of them yet, and the server leaves a few edges.

- The AI lifts only for a confirmed yellow (`INCIDENT_CONFIRM_S`, 1.5 s),
  not for trouble it could see sooner. When the confirmation came in, the
  survey's off-road time rose 485 -> 654 car-seconds; on 2026-10-23 at
  2523c4a5 it is 275 (seed 1) and 294 (seed 2), so that loss is gone. Two
  tries at an AI-only early lift did not pay: 2026-10-20 (a lift for a car
  within 150 m) and 2026-10-23 (a second, unconfirmed flag board, the
  same sector logic from the first tick of trouble, read only by the AI's
  pace and passing; patch kept outside the repo): contact -10% on both
  seeds, but off +3% and +31%, the Nordschleife +50 car-seconds on each.
  Blind crests make a lift for a car out of sight cost more than it saves;
  a third try would start from line of sight on the Nordschleife
  (`SURVEY_TRACKS=Mordschleife SURVEY_EVENTS=1`).

**Check:** a formation lap and a rolling start on screen with a human in
the field, a jump start and a red-light exit served; `race_start_test`,
`penalty_test`.

### 41. The tread's surfaces up close

Found framing R2's close-ups (`r2-tread-race`, then `r2-tread-replay`:
photo mode orbiting each wheel's hub, `apexsim.photo wheel`): every tread
face reads as plain black at 50 mm in sunshine, after half a minute at
127-131 °C (the heat tint), with FS 43 on the front left (the glazed
patch) and a slow leak on the rear right (the bulge).

- The flat spot and the heat tint are carried and still do not read. The
  cooked class wheels (`SM_Wheel_*`) came in with Interchange's own
  material on `wheel_tyre`; a wheel now puts the tyre parent there when it
  takes such a mesh (`ApexWheels::AdoptTyreParent`, 2026-11-08). Left: the
  tread face reads uniformly black on the SF-26 in `r2-tread-replay`
  (2026-11-08, every wheel, every angle, while the sidewall's markings
  show): whether `M_ApexCarTyre` lights the tread from its face at all,
  checked in the editor on a car held still in a replay.
- The deflated rear right shows no bulge from 2.5 m; check the sag
  (`FApexCarWheelSet::SagCm`) reaches the drawn wheel in a replay.

**Check:** `r2-tread-replay` again: a glazed patch, a heat tint and
blisters readable on the tread faces, the bulge on the rear right.

### 43. Server hardening left from the security audit

What the fixes for the server security audit (SEC-01 to SEC-30) left open.
Checked by the server's integration tests and a probe against a test server.

- Driver keys: the proof message `"apexsim driver key v1:{challenge}:{driver_id}"`
  does not name the server, so a hostile server can relay another server's
  challenge; a v2 message naming the server is a wire and client change.
  Keys stay trust-on-first-use (the first key claims an id for good; an id
  without a key is a claim); the bind limits slow squatting, not stop it.
- Disk growth (SEC-25): results and incident files are never deleted,
  replays are unlimited by default (`keep_replays`, `keep_replays_mb` are 0),
  orphaned `.recording_*` files stay.
- Replays are written in place, not by rename; an event entry is saved
  synchronously under the state write lock on each join.
- Transport: the connection caps, the 10 s login deadline and the login
  lockout are constants in `transport.rs`, not config keys; players behind
  one NAT share the 32-connection limit and the lockout. A failed TLS
  handshake is logged at `error` every time. A client whose queue is backed
  up is dropped after about 128 critical frames in one burst: large critical
  replies have no flow control. The login deadline has no integration test.
- Dashboard: upload bodies are collected whole in memory (up to 256 MB a
  request), not streamed to disk; the lockout is per address, so behind a
  reverse proxy one bad client locks everyone out; a `drivers.json` write
  still queued when the process exits may be lost.
- Liveries are checked by their image headers only and served to other
  clients byte for byte; many logins can still cycle the 64 MiB store.
- `JoinAsSpectator` while driving in another session keeps that seat as a
  connected driver whose connection is elsewhere.
- Stream files: `StreamFile::open` reads a whole `.apxs` into memory with no
  size cap; `MAX_FILE_INFLATED` (1 GiB) would stop `apexsim-replay` on a
  replay many hours long: make the tools stream block by block.
- Sidecar files (`TrackFiles::read_sidecars`) have no byte cap; decoding is
  bounded by the grid limits.
- Deploy: `HealthBind` defaults to `BindAddress`, so `/metrics` is public
  with `/recordings`; split the replay routes from metrics. The rendered
  `build/deploy/server.toml` with its tokens stays on the operator's machine
  at the default file mode. `dtolnay/rust-toolchain` is pinned to a branch
  commit Dependabot does not update: re-pin it by hand now and then.
- An existing Docker `/data/server.toml` without
  `auth.allow_insecure_network` is remade from the image's changed template
  on the first start of the new image; its dashboard edits move to
  `server.toml.bak`.

## P3: nice to have

### 11. Content tooling

- **(bug, not reproduced)** On 2026-10-14, with most showcases stale, an
  unattended run (`-ApexWatch`, `-ApexWatchSession`) exited silently a few
  seconds after "Demo view ended", with nothing in the log and no crash
  report. On 2026-10-15 a `-ApexWatch` run against a server holding only
  stale showcases skipped them, played a local file, restarted on another
  track and kept running; with fresh showcases a 7-minute run was clean.
  If it comes back, the run's `-abslog` and the Windows event log are the
  places to look. `c3-watch-soak` (eleven minutes of `-ApexWatch`, a
  grab a minute) ran clean through four demo restarts on 2026-11-08.
- Loose packs (`.acp`): `content uninstall --pack` removes a pack's items
  as one, given its file, but nothing records which pack an item came from:
  the launcher has no "remove this pack" without the file, and an item
  replaced since by another pack goes too. A HUD pack's `layout.json` is
  not an item, so it is ignored.
- Shanghai's and Monza's surface models are checked against a bare-earth
  one (grandstands, the park's canopy); both still drive their invented z.
- Verification runs (`scripts/verify`): the tyre close-ups have their
  recipe pair: `r1-flatspot-race` races three laps with two lock-ups on
  the front left and finishes, so the client keeps its replay in
  `Saved/Replays/Recent`, then `r1-flatspot-replay` holds that replay in
  photo mode and orbits the car from 4 m (2026-10-25: the held car from
  four sides, sharp). The tread's face is still not framed: in orbit a
  look turns the view onto the car's middle, so a shot of the front
  left's rolling surface wants the free camera put low in front of the
  wheel (`apexsim.photo move` from a known pose). The stand-in pits at a
  0.6 flat spot, wear 70 or damage 25 (`pit::plan_stop`): keep the
  events under those.
- Imported pit lanes (`ac_import/pit.py`): Poznan's `drift` layout gets no
  pit lane: none of its 32 `AC_PIT` markers is within 20 m of its pit
  line's speed-limit stretch (the other four Poznan layouts, and Spa, Red
  Bull Ring, Laguna Seca, Zandvoort, Silverstone, Barcelona and Imola, pass
  both `PIT_CUSTOM=1` pit surveys).

**Check:** the track-editor tests; a fresh-clone `initialize_content.ps1`;
the launcher import with the network off.

### 12. Rendering

- The TV director cuts to trackside cameras whose lens is filled by foliage
  or armco (`g8-monza-gt3` #17, `g8-nordschleife-gt3` #11, #12, #14): the
  blocked-view trace does not see card foliage, and armco close to the lens
  is not inside it. Seen on the realism sheet ([game/realism.md](game/realism.md)).
- Runtime-built track meshes stay out of the distance-field scene, so
  software Lumen and DF shadows see the road and terrain less well than the
  kit props. The fast build makes no distance field. `-ApexTrackFullBuild`
  (editor builds only) builds every track mesh with the editor's full build
  and waits for it: at Spa all 419 got a distance field (the log line
  `Track full build: <mesh>, distance field yes, radius N m`; road and
  ground chunks are under 300 m, only the horizon tiles pass the engine's
  1 km `r.DistanceFields.MaxObjectBoundingRadius`). Yet
  `ShowFlag.VisualizeMeshDistanceFields` a minute into the race still shows
  no road or terrain, and the lit shots at Eau Rouge and the grid are alike
  with and without it (`g4-df-fast` / `g4-df-full`, 2026-10-24). The road
  and ground are open single-sided sheets, whose distance field is close to
  empty, so shipping baked levels would not change it either. What is left
  to try: the terrain as a heightfield Lumen takes in (the engine's
  `SupportsHeightfieldRepresentation` path, which landscapes use), or
  hardware ray-traced Lumen, which needs no distance field (a project
  setting and a long shader rebuild); judge either against `g4-df-fast`'s
  sheet.

- Puddles cover most of a low cell's width: since 2026-10-17 a puddle is
  drawn from the water over the cell's flat share and reads as standing
  water (`out/verify/g1-puddles-*`), and at Eau Rouge (low 1.0) and the
  0.71 cell at 6175 m it spans nearly the whole road in heavy and light
  rain alike. That is the server's model: 1.5-3 m half-wide plus 3 m for a
  full dip (`RoadState::bin_depth`) on a 12 m road. Judge the sheets; if
  it is too much, narrow the half-widths in `road_state.rs` (a sim change:
  AI survey).
- A D3D12 GPU crash (`Error_DMA_PageFault`, Aftermath "MMU Fault") in the
  menu backdrop at Albert Park, 2026-10-20, in the same second as the
  game's own showcase render finished on its thread (`Showcase render:
  ... done`) and the local files were scanned again. Not seen in the next
  two runs, one with the render and one without; the render thread touches
  no GPU state. Watch for it in a soak with `-gpucrashdebugging`.
  Seen again 2026-10-23 in a Development release package
  (`artifacts/release-n26`, D3D12 device removed, the active breadcrumb
  `Nanite::DrawGeometry` MainPass) 7 s after Snorisring was built for an
  auto race; the same run again and a Zandervoort run were clean. The
  Aftermath dump is `Game/ApexSim/Saved/Logs/D3D12.0.2026.10.23-09.26.51.nv-gpudmp`
  in that package.
  Seen a third time 2026-10-23 at the wheel sitting, in the editor build
  (`UnrealEditor.exe -game`, block A: auto race at Monzarella), 15 s after
  launch at frame 110 while the race loaded: a compute shader
  (`compute_02`) MMU fault at VA `0xFFFFFFFFFFFFF000`, then an assert
  `Distance >= 0` in `D3D12Adapter.cpp`; last breadcrumb `EndDrawingViewport`,
  frame 108. Run without `-gpucrashdebugging`, so no dump; client log in
  `out/sit/2026-10-23/a-monza-2/` (local). The run before it, the same
  block, was clean.
  Again 2026-10-25 in an editor-build verify run (`n22-wheel-leds`, the
  Norisring in the cockpit, 57 s in): D3D device removed, last breadcrumb
  `EndDrawingViewport`, frame 1641; the dump is
  `game-unreal/Saved/Logs/D3D12.0.2026.10.25-04.18.33.nv-gpudmp`. The same
  run again was clean, as were some sixty others that night.
  Twice more 2026-10-24/25 in `r12-tyre-sets` (the Norisring, hotlap
  qualifying), each about 6 s after `apexsim.hotlap.Out` moved the car
  from the garage to the track: DXGI_ERROR_DEVICE_HUNG, the active
  breadcrumbs `ShadowDepths` > `RenderVirtualShadowMaps(Nanite)` >
  `Nanite::DrawGeometry` MainPass, Aftermath a `compute_02` MMU fault at
  `0xFFFFFFFFFFFFF000` (the sitting crash's address), dump
  `D3D12.0.2026.10.25-18.52.52.nv-gpudmp`. The second came right after a
  20-minute run. A soak of five passes each with and without
  `r.Shadow.Virtual.Cache 0` was clean both ways (`soak.log`,
  2026-10-25 19:00-19:15), so the virtual shadow map cache is a suspect,
  not a finding. Run after a long one (2026-11-08, `-gpucrashdebugging`:
  `r2-silverstone-stint`, 11 minutes, then `r12-tyre-sets` three times,
  twice over) it was clean all eight times (`soak.log`), and so were an
  hour's race at the Snorisring (`g-gpu-hour-race`, 16 cars, chase view)
  and `r12-tyre-sets` twice right after it. It has not been seen since
  2026-10-25; a crash's dump is the next lead.

**Check:** the A/B is two screenshots.

### 32. The sky's environment on the client

- The run-off's and the pit lane's glaze (`Cell::verge_ice`,
  `RoadState::lane_ice`) is not on the wire: the client draws a frozen lane
  as packed snow, and a predicting client (`apx_track_road_rows`) grips it
  as unfrozen until the server corrects it. Send it with `SnowRows` /
  `LaneSnow` (a byte more a cell) when the client draws ice off the line.

**Check:** `-ApexAutoRace -ApexTimeOfDay=04:30
-ApexWeather=sunny` with a calm wind shows a mist that lifts after sunrise
at `-ApexTimeScale=30`.

### 36. Recorded sessions on the client

For: the client holding the smaller version 2 stream
([game/spectator.md](game/spectator.md), the file and Replays).

- A live stream's timeshift is kept inflated up to `LiveBufferCapBytes`
  (256 MB, about two hours of 16 cars); held as column blocks it would hold
  ten times as long, at the cost of unpacking a block on a seek. Not a
  small change: `UApexSpectatorSubsystem` keeps `LiveRecords` /
  `LiveTicks` record by record for its cursor, the cap's trim and every
  seek; held packed, each of those works on blocks (pack the tail as it
  ages past ten seconds, unpack on a seek back).
- The lossy cuts of [proposals/replay-size.md](proposals/replay-size.md)
  phase 3 (wheel slip at a lower rate or coarser, cm poses, a second-order
  delta), each measured, the slip judged by the road sound by ear.

**Check:** `ApexSim.Spectator.*` green; a server replay downloaded from the
Recorded list, a showcase rendered in the game and a client-recorded replay
all play.

### 37. Own liveries beyond the race

([cars.md](../../apexsim-content/docs/cars.md#liveries)) Another
player's own livery is painted on their car in a session only.

- A spectator stream, a showcase and a replay carry the roster's livery
  index, so a car in its driver's own livery shows the works there. The
  stream's roster row would need the hash and the replay the package.
- A race event refuses an own livery (`Error 403`, as `SetLivery`): its
  entrants race in the car's liveries.
- The livery editor draws its number onto `car_logo`, which the GT3s do
  not have (no flank wordmark), so the Number row is hidden there; a
  number drawn on a GT3's door panel instead would need a slot for it.

**Check:** a live spectator and a saved replay of a session with an own
livery show it.

## P4: Unrefined

### 13. Windshield wipers
- Add windshield wiper functionality to respond to rain and other weather conditions. This requires model updates, a key binding, and appropriate animation plus sound in first person view.

### 14. Improve sound system

- Enhance the sound system for better spatial audio, realistic engine sounds, and environmental effects. This may involve updating audio assets, adjusting sound cues, and integrating with the physics engine for dynamic audio responses.
- Improve sliding sound effects for better realism, including tire squeal and surface interaction audio.


### Top view
- If we use the top view with formula cars, somehow the image looks really cheap and lacks the visual fidelity seen in other camera angles. This needs to be further investigated and fixed.
- Looked at 2026-10-24 (`g6-top-view`: chase far, helicopter, tracking at
  Monzarella in the SF-26; `g6-grid-above`: the grid still from 35 and 15 m
  up, virtual shadow maps against cascades, contact shadows on): the cars
  are one runtime-built LOD (no LOD switch to blame), their materials hold
  up from above, and shadows work the same with either shadow method. At
  13:00 the sun is near overhead, so a formula car's shadow lies under its
  own floor and from above the car sits on the road with no dark edge: the
  likeliest "pasted on" look. Nothing was clearly broken in the shots;
  needs the person who saw it to name the view (a shot or a MARK), then
  try a contact shadow or AO term under the car (a floor-shadow decal or
  `bCastContactShadow` with a longer `r.ContactShadows` length).

## P5: Cleanup

### 99. Cleanup

Small and independent. Do one or two alongside whatever package touches
the same files.

- Racing line window: a repaint (`AApexRacingLineActor::AddDots`) clears
  and adds every dot of the lap. That is 753 at the Norisring, two or three
  times a second while the car is off the plan (r9-racing-line-replan's log),
  and about 7,000 on the Nordschleife. If it shows in a frame, recolour only
  the window's dots, for example a per-instance colour in custom data on one
  instanced mesh.

- Server tests under the whole suite's load (a debug build): a test that
  waits on the server now and then misses its timing and passes alone
  (`reconnect_test::a_resumed_driver_is_sent_nothing_of_the_race_until_they_rejoin`,
  `live_spectator_test::a_spectator_joining_mid_race_gets_the_roster_and_the_sectors`,
  `protocol_test::test_session_ticks_at_the_configured_rate`, 2026-11-08).
  The protocol tests' waits are 60 s (`TEST_TIMEOUT`); the lobby broadcast
  test asks again until it sees the session, for up to 5 s.

- Tick pacing: the game loop's tokio interval ticks on a 1 ms grid, so
  at 420 Hz single ticks run 1-4.5 ms apart round the 2.38 ms budget
  (verification, platforms). If a client shows it, pace the loop on a
  high-resolution waitable timer (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION`)
  or sleep short and spin the last fraction; measure with
  `[debug] tick_jitter_seconds`.

**Check:** server and client build and tests.
