use crate::curbs::CurbQuery as _;
use crate::data::{GridSlot, SurfaceType, TrackConfig, TrackPoint, TrackSurface};
use crate::ground::GroundQuery as _;
use crate::track_bundle::TrackFiles;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use tracing::{debug, info, warn};

/// The track YAML as written, modelled once in the formats crate
/// (`apexsim-lib/formats/src/track.rs`) for the server and the track
/// editor both: a key added to the file goes there.
pub use apexsim_formats::track::{Checkpoint, SpawnPoint, TrackFile as TrackFileFormat, TrackNode};

use apexsim_formats::MAX_COORD_M;

/// The largest track file the loader reads, bytes. The largest real one
/// (the 24-hour Nordschleife) is under 1 MB.
pub const MAX_TRACK_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// The most nodes (and raceline points) a track file may have; the largest
/// real one has about 5 200.
pub const MAX_TRACK_NODES: usize = 100_000;
/// The most checkpoints, sectors or spawn points a track file may have.
/// Each is resolved against the whole centerline at load.
pub const MAX_TRACK_MARKERS: usize = 1_024;
/// The most points the interpolated centerline may have; the largest real
/// track makes about 30 000.
pub const MAX_CENTERLINE_POINTS: usize = 1_000_000;
/// The longest lap a track may have, metres (the longest real one is about
/// 25 km). Per-lap tables (`crate::race_control`) are sized from it.
pub const MAX_TRACK_LENGTH_M: f32 = 1_000_000.0;

/// How the sim finds the surface under a wheel (`apexsim-content/docs/road-mesh.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RoadContactMode {
    /// The nearest centerline point's height, sheared by the banking, with
    /// the curb bands for the track limits: every track, as before.
    Centerline,
    /// A track's baked `<Track>.road.msgpack` when it has one — the road
    /// the client draws, as triangles — and the centerline otherwise.
    Mesh,
}

impl std::str::FromStr for RoadContactMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "centerline" => Ok(RoadContactMode::Centerline),
            "mesh" => Ok(RoadContactMode::Mesh),
            other => Err(format!("unknown road_contact {other:?} (centerline|mesh)")),
        }
    }
}

#[derive(Debug)]
pub enum TrackLoadError {
    IoError(std::io::Error),
    ParseError(String),
    InvalidData(String),
}

impl From<std::io::Error> for TrackLoadError {
    fn from(err: std::io::Error) -> Self {
        TrackLoadError::IoError(err)
    }
}

impl std::fmt::Display for TrackLoadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TrackLoadError::IoError(e) => write!(f, "IO error: {}", e),
            TrackLoadError::ParseError(e) => write!(f, "Parse error: {}", e),
            TrackLoadError::InvalidData(e) => write!(f, "Invalid data: {}", e),
        }
    }
}

impl std::error::Error for TrackLoadError {}

pub struct TrackLoader;

impl TrackLoader {
    /// Load a track with its ground, curb and wall sidecars, driving on the
    /// centerline: the road mesh sidecar, if any, is left on disk. The
    /// server itself reads [`Self::load_catalog_entry`] at startup and
    /// [`Self::load_sidecars`] with its `[physics] road_contact` setting when
    /// a session first needs the track (`crate::track_content`).
    pub fn load_from_file<P: AsRef<Path>>(path: P) -> Result<TrackConfig, TrackLoadError> {
        Self::load_from_file_with(path, RoadContactMode::Centerline)
    }

    /// [`Self::load_from_file`], loading the `<Track>.road.msgpack` sidecar
    /// too when `road_contact` is [`RoadContactMode::Mesh`] (and it exists).
    pub fn load_from_file_with<P: AsRef<Path>>(
        path: P,
        road_contact: RoadContactMode,
    ) -> Result<TrackConfig, TrackLoadError> {
        let path_ref = path.as_ref();
        let mut config = Self::load_catalog_entry(path_ref)?;
        Self::load_sidecars(&mut config, path_ref, road_contact);
        Ok(config)
    }

    /// The track as the lobby needs it: the file parsed, the centerline
    /// interpolated, the grid on the centerline, and none of the baked
    /// sidecars (ground, curbs, walls, pit lane, road mesh), which are most
    /// of a track's bytes and only a session drives on.
    /// [`Self::load_sidecars`] completes it (`crate::track_content`).
    pub fn load_catalog_entry<P: AsRef<Path>>(path: P) -> Result<TrackConfig, TrackLoadError> {
        let path_ref = path.as_ref();
        let size = fs::metadata(path_ref)?.len();
        if size > MAX_TRACK_FILE_BYTES {
            return Err(TrackLoadError::InvalidData(format!(
                "track file is {size} bytes, more than {MAX_TRACK_FILE_BYTES}"
            )));
        }
        let content = fs::read_to_string(path_ref)?;
        Self::load_from_string(&content)
    }

    pub fn load_from_string(content: &str) -> Result<TrackConfig, TrackLoadError> {
        if content.len() as u64 > MAX_TRACK_FILE_BYTES {
            return Err(TrackLoadError::InvalidData(format!(
                "track file is {} bytes, more than {MAX_TRACK_FILE_BYTES}",
                content.len()
            )));
        }
        let track_file: TrackFileFormat = if content.trim_start().starts_with('{') {
            serde_json::from_str(content)
                .map_err(|e| TrackLoadError::ParseError(format!("JSON parse error: {}", e)))?
        } else {
            serde_yaml::from_str(content)
                .map_err(|e| TrackLoadError::ParseError(format!("YAML parse error: {}", e)))?
        };

        Self::validate(&track_file)?;
        let mut config = Self::build_track_config(track_file)?;
        config.content_crc = crate::content_crc::content_crc(content.as_bytes());
        Ok(config)
    }

    /// Load the baked sidecars beside the track file into a track from
    /// [`Self::load_catalog_entry`], and seat the grid on the road mesh when
    /// there is one. Each is optional: a missing or broken sidecar is
    /// logged and the track drives without it.
    pub fn load_sidecars(
        config: &mut TrackConfig,
        track_path: &Path,
        road_contact: RoadContactMode,
    ) {
        let files = TrackFiles::read_sidecars(track_path, road_contact);
        Self::load_sidecars_from(config, &files, track_path, road_contact);
    }

    /// [`Self::load_sidecars`] from the sidecars' bytes, read once
    /// (`crate::track_content` keeps them for the track's bundle) or out of
    /// a bundle (the physics library's `apx_track_load_bundle`). `track_path`
    /// only names them in the log.
    pub fn load_sidecars_from(
        config: &mut TrackConfig,
        files: &TrackFiles,
        track_path: &Path,
        road_contact: RoadContactMode,
    ) {
        let name = config.name.clone();
        config.ground = Self::load_ground_heightfield(&name, track_path, files.ground.as_deref());
        config.curbs = Self::load_curb_bands(&name, track_path, files.curbs.as_deref());
        config.walls = Self::load_walls(&name, track_path, files.walls.as_deref());
        config.pit_lane = Self::load_pit_lane(&name, track_path, files.pit.as_deref());
        config.road_mesh =
            Self::load_road_mesh(&name, track_path, road_contact, files.road.as_deref())
                .map(std::sync::Arc::new);

        // The grid is seated on the road the cars will drive on: the mesh
        // when there is one (a slot on a bridge lands on the deck), the
        // centerline formula otherwise.
        if let Some(mesh) = config.road_mesh.as_deref() {
            for slot in &mut config.start_positions {
                slot.z = crate::physics::seat_height_on(mesh, slot.x, slot.y, slot.z);
            }
        }
    }

    fn validate(track: &TrackFileFormat) -> Result<(), TrackLoadError> {
        if track.nodes.len() < 2 {
            return Err(TrackLoadError::InvalidData(
                "Track must have at least 2 nodes".to_string(),
            ));
        }

        // Bounds far past any real track, so a hostile file is refused
        // before it is expanded and scanned.
        if track.nodes.len() > MAX_TRACK_NODES || track.raceline.len() > MAX_TRACK_NODES {
            return Err(TrackLoadError::InvalidData(format!(
                "{} nodes and {} raceline points, more than {MAX_TRACK_NODES}",
                track.nodes.len(),
                track.raceline.len()
            )));
        }
        if track.checkpoints.len() > MAX_TRACK_MARKERS
            || track.sectors.len() > MAX_TRACK_MARKERS
            || track.spawn_points.len() > MAX_TRACK_MARKERS
        {
            return Err(TrackLoadError::InvalidData(format!(
                "{} checkpoints, {} sectors and {} spawn points, more than {MAX_TRACK_MARKERS} of one",
                track.checkpoints.len(),
                track.sectors.len(),
                track.spawn_points.len()
            )));
        }
        // Every position finite and within the world (this also refuses
        // NaN), every width given too.
        let in_world = |v: f32| v.abs() <= MAX_COORD_M;
        let node_in_world = |n: &TrackNode| {
            in_world(n.x)
                && in_world(n.y)
                && in_world(n.z)
                && [n.width, n.width_left, n.width_right]
                    .into_iter()
                    .all(|w| w.is_none_or(in_world))
        };
        if let Some(i) = track.nodes.iter().position(|n| !node_in_world(n)) {
            return Err(TrackLoadError::InvalidData(format!(
                "node {i} is not within {MAX_COORD_M} m of the origin"
            )));
        }
        if let Some(i) = track
            .raceline
            .iter()
            .position(|p| !(in_world(p.x) && in_world(p.y) && in_world(p.z)))
        {
            return Err(TrackLoadError::InvalidData(format!(
                "raceline point {i} is not within {MAX_COORD_M} m of the origin"
            )));
        }
        if let Some(i) = track
            .spawn_points
            .iter()
            .position(|p| !(in_world(p.offset_x) && in_world(p.offset_y)))
        {
            return Err(TrackLoadError::InvalidData(format!(
                "spawn point {i} is offset more than {MAX_COORD_M} m"
            )));
        }

        if track.default_width <= 0.0 && track.nodes.iter().all(|n| n.width.is_none()) {
            return Err(TrackLoadError::InvalidData(
                "Track must have a default_width or per-node width values".to_string(),
            ));
        }

        for checkpoint in &track.checkpoints {
            if checkpoint.index_start >= track.nodes.len()
                || checkpoint.index_end >= track.nodes.len()
            {
                return Err(TrackLoadError::InvalidData(format!(
                    "Checkpoint indices out of bounds: start={}, end={}, nodes={}",
                    checkpoint.index_start,
                    checkpoint.index_end,
                    track.nodes.len()
                )));
            }
        }

        Ok(())
    }

    fn build_track_config(track_file: TrackFileFormat) -> Result<TrackConfig, TrackLoadError> {
        let default_width = if track_file.default_width > 0.0 {
            track_file.default_width
        } else {
            12.0
        };

        let centerline_points = SplineInterpolator::interpolate_spline(
            &track_file.nodes,
            track_file.closed_loop,
            default_width,
        )?;
        let lap_m = centerline_points
            .last()
            .map_or(0.0, |p| p.distance_from_start_m);
        if !lap_m.is_finite() || lap_m > MAX_TRACK_LENGTH_M {
            return Err(TrackLoadError::InvalidData(format!(
                "the centerline is {lap_m} m long, more than {MAX_TRACK_LENGTH_M}"
            )));
        }

        let metadata = track_file.metadata.clone().unwrap_or_default();
        let road_profile = track_file.has_road_profile();

        let start_positions = Self::generate_start_positions(&track_file, &centerline_points);

        // Use track_id from file if provided, otherwise generate new UUID
        let track_id = if let Some(track_id_str) = &track_file.track_id {
            uuid::Uuid::parse_str(track_id_str).map_err(|e| {
                TrackLoadError::InvalidData(format!("Invalid track_id format: {}", e))
            })?
        } else {
            uuid::Uuid::new_v4()
        };

        // Convert raceline points to the data structure
        let raceline: Vec<crate::data::RacelinePoint> = track_file
            .raceline
            .into_iter()
            .map(|rl| crate::data::RacelinePoint {
                x: rl.x,
                y: rl.y,
                z: rl.z,
            })
            .collect();

        // Convert checkpoint node indices to centerline distances. The file
        // stores checkpoints as raw node indices; the centerline density is
        // adaptive (interpolated), so indices cannot be used directly —
        // resolve each checkpoint node to its nearest centerline point and
        // keep the distance along the track.
        let mut checkpoints: Vec<f32> = track_file
            .checkpoints
            .iter()
            .filter_map(|cp| {
                let node = track_file.nodes.get(cp.index_start)?;
                centerline_points
                    .iter()
                    .min_by(|a, b| {
                        let da = (a.x - node.x).powi(2) + (a.y - node.y).powi(2);
                        let db = (b.x - node.x).powi(2) + (b.y - node.y).powi(2);
                        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|p| p.distance_from_start_m)
            })
            .collect();
        checkpoints.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        checkpoints.dedup();

        // Sector boundaries resolve the same way: a node index in the file
        // becomes a station along the interpolated centerline.
        let track_length = centerline_points
            .last()
            .map(|p| p.distance_from_start_m)
            .unwrap_or(0.0);
        let sector_stations: Vec<f32> = track_file
            .sectors
            .iter()
            .filter_map(|idx| {
                let node = track_file.nodes.get(*idx)?;
                centerline_points
                    .iter()
                    .min_by(|a, b| {
                        let da = (a.x - node.x).powi(2) + (a.y - node.y).powi(2);
                        let db = (b.x - node.x).powi(2) + (b.y - node.y).powi(2);
                        da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .map(|p| p.distance_from_start_m)
            })
            .collect();
        let sectors = crate::laps::sectors_from_stations(sector_stations, track_length);

        let mut config = TrackConfig {
            id: track_id,
            name: track_file
                .display_name
                .clone()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or_else(|| track_file.name.clone()),
            centerline: centerline_points,
            width_m: default_width,
            source_path: None,
            content_crc: 0,
            start_positions,
            track_surface: TrackSurface {
                base_grip: 1.0,
                curb_grip: 0.85,
                off_track_grip: crate::data::OFF_TRACK_GRIP,
                off_track_rolling_resistance: crate::data::OFF_TRACK_ROLLING_RESISTANCE,
                ..TrackSurface::default()
            },
            pit_lane: None,
            raceline,
            drs_zones: track_file
                .drs_zones
                .iter()
                .copied()
                .filter(|z| {
                    z.detection_m.is_finite() && z.start_m.is_finite() && z.end_m.is_finite()
                })
                .collect(),
            raceline_distances: Vec::new(),
            checkpoints,
            sectors,
            metadata,
            ground: None,
            curbs: None,
            walls: None,
            road_state: None,
            road_mesh: None,
            road_profile,
        };
        config.rebuild_raceline_distances();
        Ok(config)
    }

    /// Load the baked road mesh the track editor writes next to the track
    /// file, when the server drives on meshes and the track has one.
    /// Missing is normal (the sidecar is generated, not authored), and so
    /// is a server that has not opted in: either way the track drives on
    /// the centerline.
    fn load_road_mesh(
        track_name: &str,
        track_path: &Path,
        road_contact: RoadContactMode,
        bytes: Option<&[u8]>,
    ) -> Option<crate::road_mesh::RoadMesh> {
        let sidecar = crate::road_mesh::RoadMesh::sidecar_path(track_path);
        if road_contact == RoadContactMode::Centerline {
            if sidecar.exists() {
                info!(
                    "Road mesh for {} present ({}) but physics.road_contact = \"centerline\"; driving on the centerline",
                    track_name,
                    sidecar.display()
                );
            }
            return None;
        }
        let Some(bytes) = bytes else {
            info!(
                "No road mesh for {} ({}); driving on the centerline",
                track_name,
                sidecar.display()
            );
            return None;
        };
        match crate::road_mesh::RoadMesh::from_bytes(bytes) {
            Ok(mesh) => {
                info!(
                    "Loaded road mesh for {}: {} triangles, {} vertices, {} surfaces, from {}{}",
                    track_name,
                    mesh.triangle_count(),
                    mesh.vertex_count(),
                    mesh.surfaces().len(),
                    mesh.source(),
                    if mesh.dropped_count() > 0 {
                        format!(" ({} without footprint dropped)", mesh.dropped_count())
                    } else {
                        String::new()
                    }
                );
                Some(mesh)
            }
            Err(e) => {
                warn!(
                    "Ignoring road mesh {} for {}: {}; driving on the centerline",
                    sidecar.display(),
                    track_name,
                    e
                );
                None
            }
        }
    }

    /// Load the baked ground heightfield the track editor writes next to the
    /// track file, if present. Missing is normal (the sidecar is generated,
    /// not committed); a present-but-broken file is a warning, and the track
    /// falls back to centerline elevation everywhere.
    fn load_ground_heightfield(
        track_name: &str,
        track_path: &Path,
        bytes: Option<&[u8]>,
    ) -> Option<crate::ground::GroundHeightfield> {
        let sidecar = crate::ground::GroundHeightfield::sidecar_path(track_path);
        let Some(bytes) = bytes else {
            debug!(
                "No ground heightfield for {} ({}); off-track elevation follows the centerline",
                track_name,
                sidecar.display()
            );
            return None;
        };
        match crate::ground::GroundHeightfield::from_bytes(bytes) {
            Ok(field) => {
                info!(
                    "Loaded ground heightfield for {}: {}x{} cells of {} m",
                    track_name, field.cols, field.rows, field.cell_m
                );
                Some(field)
            }
            Err(e) => {
                warn!(
                    "Ignoring ground heightfield {} for {}: {}",
                    sidecar.display(),
                    track_name,
                    e
                );
                None
            }
        }
    }

    /// Load the baked curb bands the track editor writes next to the track
    /// file, if present. Missing is normal (the sidecar is generated, not
    /// committed); a present-but-broken file is a warning, and the road edge
    /// is the track limit as it was before curbs were baked at all.
    fn load_curb_bands(
        track_name: &str,
        track_path: &Path,
        bytes: Option<&[u8]>,
    ) -> Option<crate::curbs::CurbBands> {
        let sidecar = crate::curbs::CurbBands::sidecar_path(track_path);
        let Some(bytes) = bytes else {
            debug!(
                "No curb bands for {} ({}); the road edge is the track limit",
                track_name,
                sidecar.display()
            );
            return None;
        };
        match crate::curbs::CurbBands::from_bytes(bytes) {
            Ok(bands) => {
                info!(
                    "Loaded curb bands for {}: {} stations of {} m",
                    track_name,
                    bands.len(),
                    bands.step_m
                );
                Some(bands)
            }
            Err(e) => {
                warn!(
                    "Ignoring curb bands {} for {}: {}",
                    sidecar.display(),
                    track_name,
                    e
                );
                None
            }
        }
    }

    /// Load the baked walls the track editor writes next to the track file,
    /// if present. Missing is normal (the sidecar is generated, not
    /// committed) and means nothing stops a car off the road, as before; a
    /// present-but-broken file is a warning.
    fn load_walls(
        track_name: &str,
        track_path: &Path,
        bytes: Option<&[u8]>,
    ) -> Option<crate::walls::Walls> {
        let sidecar = crate::walls::Walls::sidecar_path(track_path);
        let Some(bytes) = bytes else {
            debug!(
                "No walls for {} ({}); nothing stops a car off the road",
                track_name,
                sidecar.display()
            );
            return None;
        };
        match crate::walls::Walls::from_bytes(bytes) {
            Ok(walls) => {
                info!("Loaded walls for {}: {} segments", track_name, walls.len());
                Some(walls)
            }
            Err(e) => {
                warn!(
                    "Ignoring walls {} for {}: {}",
                    sidecar.display(),
                    track_name,
                    e
                );
                None
            }
        }
    }

    /// Load the pit lane the track editor writes next to the track file,
    /// if present. Missing is normal (a circuit without a pit lane, or not
    /// yet baked) and means no pit stops; a present-but-broken file is a
    /// warning.
    fn load_pit_lane(
        track_name: &str,
        track_path: &Path,
        bytes: Option<&[u8]>,
    ) -> Option<crate::pit::PitLane> {
        let sidecar = crate::pit::PitLane::sidecar_path(track_path);
        let Some(bytes) = bytes else {
            debug!("No pit lane for {} ({})", track_name, sidecar.display());
            return None;
        };
        match crate::pit::PitLane::from_bytes(bytes) {
            Ok(lane) => {
                info!(
                    "Loaded the pit lane for {}: {:.0} m, {} boxes",
                    track_name,
                    lane.length_m,
                    lane.boxes.len()
                );
                Some(lane)
            }
            Err(e) => {
                warn!(
                    "Ignoring pit lane {} for {}: {}",
                    sidecar.display(),
                    track_name,
                    e
                );
                None
            }
        }
    }

    /// Elevation of the road surface at a world position: the nearest
    /// centerline point's height plus the banking shear at that lateral
    /// offset (the same formula the track editor bakes the ribbon with, and
    /// that physics uses at runtime). Load-time only, so a full scan is fine.
    fn road_surface_z(centerline: &[TrackPoint], x: f32, y: f32) -> f32 {
        let Some(nearest) = centerline.iter().min_by(|a, b| {
            let da = (a.x - x).powi(2) + (a.y - y).powi(2);
            let db = (b.x - x).powi(2) + (b.y - y).powi(2);
            da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
        }) else {
            return 0.0;
        };
        let dx = x - nearest.x;
        let dy = y - nearest.y;
        // Positive = right of the centerline, matching physics.
        let lateral_right = dx * nearest.heading_rad.sin() - dy * nearest.heading_rad.cos();
        nearest.z - lateral_right * nearest.banking_rad.sin()
    }

    fn generate_start_positions(
        track_file: &TrackFileFormat,
        centerline: &[TrackPoint],
    ) -> Vec<GridSlot> {
        if !track_file.spawn_points.is_empty() {
            track_file
                .spawn_points
                .iter()
                .enumerate()
                .filter_map(|(idx, spawn)| {
                    if spawn.position < centerline.len() {
                        let point = &centerline[spawn.position];
                        let x = point.x + spawn.offset_x;
                        let y = point.y + spawn.offset_y;
                        Some(GridSlot {
                            position: idx as u8 + 1,
                            x,
                            y,
                            z: Self::road_surface_z(centerline, x, y),
                            yaw_rad: point.heading_rad,
                        })
                    } else {
                        None
                    }
                })
                .collect()
        } else {
            if centerline.is_empty() {
                return vec![];
            }

            // Rows of two 8 m apart, the second car of each row staggered
            // half a row back, the columns 4 m apart. The exporter's
            // fallback grid (`ue_export::grid_slot_frames`) is the same
            // layout, so the painted boxes are where the cars sit.
            let start_point = &centerline[0];
            let grid_spacing = 8.0;
            let stagger = 4.0;
            let lateral_spacing = 4.0;

            (0..16)
                .map(|i| {
                    let row = i / 2;
                    let column = i % 2;
                    let offset_forward = -((row as f32) * grid_spacing + (column as f32) * stagger);
                    let offset_lateral = (column as f32 - 0.5) * lateral_spacing;

                    let cos_h = start_point.heading_rad.cos();
                    let sin_h = start_point.heading_rad.sin();
                    let x = start_point.x + offset_forward * cos_h - offset_lateral * sin_h;
                    let y = start_point.y + offset_forward * sin_h + offset_lateral * cos_h;

                    // The back of the grid is 60 m down the road: seat every
                    // slot on the asphalt under it, not on the start line's
                    // elevation, or the rear rows float (or sink) until the
                    // first physics tick snaps them.
                    GridSlot {
                        position: i + 1,
                        x,
                        y,
                        z: Self::road_surface_z(centerline, x, y),
                        yaw_rad: start_point.heading_rad,
                    }
                })
                .collect()
        }
    }
}

pub struct SplineInterpolator;

impl SplineInterpolator {
    pub fn interpolate_spline(
        nodes: &[TrackNode],
        closed_loop: bool,
        default_width: f32,
    ) -> Result<Vec<TrackPoint>, TrackLoadError> {
        if nodes.len() < 2 {
            return Err(TrackLoadError::InvalidData(
                "Need at least 2 nodes for interpolation".to_string(),
            ));
        }

        let mut track_points = Vec::new();
        // Target arc-length spacing between interpolated points. Density
        // adapts to segment length instead of a fixed 20 points/segment,
        // which oversampled long straights ~10x (Monza: ~46k points → ~7k)
        // and inflated every nearest-point query proportionally.
        const TARGET_POINT_SPACING_M: f32 = 1.0;
        const MIN_POINTS_PER_SEGMENT: usize = 2;
        const MAX_POINTS_PER_SEGMENT: usize = 50;

        for i in 0..nodes.len() {
            let p0_idx = if i == 0 && closed_loop {
                nodes.len() - 1
            } else if i == 0 {
                0
            } else {
                i - 1
            };

            let p1_idx = i;
            let p2_idx = (i + 1) % nodes.len();
            let p3_idx = if closed_loop {
                (i + 2) % nodes.len()
            } else {
                (i + 2).min(nodes.len() - 1)
            };

            if i == nodes.len() - 1 && !closed_loop {
                break;
            }

            let p0 = &nodes[p0_idx];
            let p1 = &nodes[p1_idx];
            let p2 = &nodes[p2_idx];
            let p3 = &nodes[p3_idx];

            let chord_len = ((p2.x - p1.x).powi(2) + (p2.y - p1.y).powi(2)).sqrt();
            let points_per_segment = ((chord_len / TARGET_POINT_SPACING_M).ceil() as usize)
                .clamp(MIN_POINTS_PER_SEGMENT, MAX_POINTS_PER_SEGMENT);
            if track_points.len() + points_per_segment > MAX_CENTERLINE_POINTS {
                return Err(TrackLoadError::InvalidData(format!(
                    "the centerline would have more than {MAX_CENTERLINE_POINTS} points"
                )));
            }

            // The road's *shape* is interpolated across the segment rather
            // than held at its start node, so the track limits follow the
            // same smooth edge the client draws. Holding it made width and
            // banking a staircase with one tread per node. The surface kind
            // and its grip are material properties and stay steps.
            let (wl_a, wr_a) = Self::node_half_widths(p1, default_width);
            let (wl_b, wr_b) = Self::node_half_widths(p2, default_width);
            let banking_a = p1.banking.unwrap_or(0.0);
            let banking_b = p2.banking.unwrap_or(0.0);
            let friction = p1.friction.unwrap_or(1.0);
            let surface_type = Self::parse_surface_type(p1.surface_type.as_deref());

            for j in 0..points_per_segment {
                let t = j as f32 / points_per_segment as f32;
                let point = Self::catmull_rom_point(p0, p1, p2, p3, t);

                track_points.push(TrackPoint {
                    x: point.0,
                    y: point.1,
                    z: point.2,
                    distance_from_start_m: 0.0,
                    width_left_m: wl_a + (wl_b - wl_a) * t,
                    width_right_m: wr_a + (wr_b - wr_a) * t,
                    banking_rad: banking_a + (banking_b - banking_a) * t,
                    camber_rad: 0.0,
                    slope_rad: 0.0,
                    heading_rad: 0.0,
                    surface_type,
                    grip_modifier: friction,
                });
            }
        }

        Self::compute_derived_properties(&mut track_points, closed_loop);

        Ok(track_points)
    }

    /// A node's half-widths, falling back through `width` to the track's
    /// default the same way the file format does.
    fn node_half_widths(node: &TrackNode, default_width: f32) -> (f32, f32) {
        if let (Some(wl), Some(wr)) = (node.width_left, node.width_right) {
            (wl, wr)
        } else if let Some(w) = node.width {
            (w / 2.0, w / 2.0)
        } else {
            (default_width / 2.0, default_width / 2.0)
        }
    }

    fn catmull_rom_point(
        p0: &TrackNode,
        p1: &TrackNode,
        p2: &TrackNode,
        p3: &TrackNode,
        t: f32,
    ) -> (f32, f32, f32) {
        let t2 = t * t;
        let t3 = t2 * t;

        let x = 0.5
            * ((2.0 * p1.x)
                + (-p0.x + p2.x) * t
                + (2.0 * p0.x - 5.0 * p1.x + 4.0 * p2.x - p3.x) * t2
                + (-p0.x + 3.0 * p1.x - 3.0 * p2.x + p3.x) * t3);

        let y = 0.5
            * ((2.0 * p1.y)
                + (-p0.y + p2.y) * t
                + (2.0 * p0.y - 5.0 * p1.y + 4.0 * p2.y - p3.y) * t2
                + (-p0.y + 3.0 * p1.y - 3.0 * p2.y + p3.y) * t3);

        let z = 0.5
            * ((2.0 * p1.z)
                + (-p0.z + p2.z) * t
                + (2.0 * p0.z - 5.0 * p1.z + 4.0 * p2.z - p3.z) * t2
                + (-p0.z + 3.0 * p1.z - 3.0 * p2.z + p3.z) * t3);

        (x, y, z)
    }

    fn compute_derived_properties(points: &mut [TrackPoint], closed_loop: bool) {
        if points.is_empty() {
            return;
        }

        let mut cumulative_distance = 0.0;
        points[0].distance_from_start_m = 0.0;

        for i in 1..points.len() {
            let dx = points[i].x - points[i - 1].x;
            let dy = points[i].y - points[i - 1].y;
            let dz = points[i].z - points[i - 1].z;
            let segment_length = (dx * dx + dy * dy + dz * dz).sqrt();
            cumulative_distance += segment_length;
            points[i].distance_from_start_m = cumulative_distance;
        }

        for i in 0..points.len() {
            let next_idx = if i == points.len() - 1 {
                if closed_loop {
                    0
                } else {
                    i
                }
            } else {
                i + 1
            };

            if next_idx != i {
                let dx = points[next_idx].x - points[i].x;
                let dy = points[next_idx].y - points[i].y;
                let dz = points[next_idx].z - points[i].z;
                let dist_2d = (dx * dx + dy * dy).sqrt();

                points[i].heading_rad = dy.atan2(dx);

                if dist_2d > 0.001 {
                    points[i].slope_rad = dz.atan2(dist_2d);
                }
            } else if i > 0 {
                points[i].heading_rad = points[i - 1].heading_rad;
                points[i].slope_rad = points[i - 1].slope_rad;
            }
        }
    }

    fn parse_surface_type(s: Option<&str>) -> SurfaceType {
        match s {
            Some("Asphalt") | Some("asphalt") => SurfaceType::Asphalt,
            Some("Curb") | Some("curb") => SurfaceType::Curb,
            Some("Grass") | Some("grass") => SurfaceType::Grass,
            Some("Gravel") | Some("gravel") => SurfaceType::Gravel,
            Some("Wet") | Some("wet") => SurfaceType::Wet,
            Some("Sand") | Some("sand") => SurfaceType::Sand,
            Some("Concrete") | Some("concrete") => SurfaceType::Concrete,
            _ => SurfaceType::Asphalt,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_load_simple_track_json() {
        let json = r#"{
            "name": "Test Track",
            "default_width": 10.0,
            "closed_loop": true,
            "nodes": [
                {"x": 0.0, "y": 0.0, "z": 0.0},
                {"x": 100.0, "y": 0.0, "z": 0.0},
                {"x": 100.0, "y": 100.0, "z": 0.0},
                {"x": 0.0, "y": 100.0, "z": 0.0}
            ]
        }"#;

        let track = TrackLoader::load_from_string(json).unwrap();
        assert_eq!(track.name, "Test Track");
        assert!(track.centerline.len() > 4);
        assert_eq!(track.width_m, 10.0);
    }

    #[test]
    fn test_load_simple_track_yaml() {
        let yaml = r#"
name: "Test Track"
default_width: 10.0
closed_loop: true
nodes:
  - x: 0.0
    y: 0.0
    z: 0.0
  - x: 100.0
    y: 0.0
    z: 0.0
  - x: 100.0
    y: 100.0
    z: 0.0
  - x: 0.0
    y: 100.0
    z: 0.0
"#;

        let track = TrackLoader::load_from_string(yaml).unwrap();
        assert_eq!(track.name, "Test Track");
        assert!(track.centerline.len() > 4);
    }

    #[test]
    fn test_track_with_banking_and_friction() {
        let json = r#"{
            "name": "Banked Track",
            "default_width": 12.0,
            "closed_loop": false,
            "nodes": [
                {"x": 0.0, "y": 0.0, "z": 0.0, "banking": 0.0, "friction": 1.0},
                {"x": 100.0, "y": 0.0, "z": 5.0, "banking": 0.1, "friction": 0.9}
            ]
        }"#;

        let track = TrackLoader::load_from_string(json).unwrap();
        assert!(track.centerline.len() >= 2);
    }

    #[test]
    fn test_invalid_track_too_few_nodes() {
        let json = r#"{
            "name": "Invalid",
            "default_width": 10.0,
            "nodes": [
                {"x": 0.0, "y": 0.0, "z": 0.0}
            ]
        }"#;

        let result = TrackLoader::load_from_string(json);
        assert!(result.is_err());
    }

    #[test]
    fn test_catmull_rom_interpolation() {
        let nodes = vec![
            TrackNode {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                width: None,
                width_left: None,
                width_right: None,
                banking: None,
                friction: None,
                surface_type: None,
            },
            TrackNode {
                x: 10.0,
                y: 0.0,
                z: 0.0,
                width: None,
                width_left: None,
                width_right: None,
                banking: None,
                friction: None,
                surface_type: None,
            },
            TrackNode {
                x: 20.0,
                y: 10.0,
                z: 0.0,
                width: None,
                width_left: None,
                width_right: None,
                banking: None,
                friction: None,
                surface_type: None,
            },
        ];

        let points = SplineInterpolator::interpolate_spline(&nodes, false, 10.0).unwrap();
        assert!(points.len() > 3);
        assert!(points[0].distance_from_start_m == 0.0);
        assert!(points.last().unwrap().distance_from_start_m > 0.0);
    }

    #[test]
    fn test_heading_calculation() {
        let nodes = vec![
            TrackNode {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                width: None,
                width_left: None,
                width_right: None,
                banking: None,
                friction: None,
                surface_type: None,
            },
            TrackNode {
                x: 10.0,
                y: 0.0,
                z: 0.0,
                width: None,
                width_left: None,
                width_right: None,
                banking: None,
                friction: None,
                surface_type: None,
            },
        ];

        let points = SplineInterpolator::interpolate_spline(&nodes, false, 10.0).unwrap();
        assert!(points[0].heading_rad.abs() < 0.1);
    }

    /// The grid stretches 60 m back down the road; every slot has to sit on
    /// the asphalt under it, not at the start line's elevation. Spa's start
    /// straight climbs about a metre over the grid, which used to leave the
    /// back rows hanging in the air until the first physics tick.
    #[test]
    fn grid_slots_sit_on_the_road_under_them() {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../apexsim-content/tracks/default/SpaFrankenchamps/SpaFrankenchamps.yaml"
        ));
        if !path.exists() {
            eprintln!("skipping: {} not present", path.display());
            return;
        }
        let track = TrackLoader::load_from_file(path).expect("Spa loads");
        assert_eq!(track.start_positions.len(), 16);
        let mut spread = 0.0f32;
        for slot in &track.start_positions {
            let nearest = track
                .centerline
                .iter()
                .min_by(|a, b| {
                    let da = (a.x - slot.x).powi(2) + (a.y - slot.y).powi(2);
                    let db = (b.x - slot.x).powi(2) + (b.y - slot.y).powi(2);
                    da.partial_cmp(&db).unwrap()
                })
                .unwrap();
            assert!(
                (slot.z - nearest.z).abs() < 0.1,
                "slot {} z {} vs road {}",
                slot.position,
                slot.z,
                nearest.z
            );
            spread = spread.max((slot.z - track.start_positions[0].z).abs());
        }
        assert!(
            spread > 0.3,
            "expected the grid to follow the climb, spread {spread}"
        );
    }

    #[test]
    fn tracks_past_the_size_bounds_are_refused() {
        let track = |nodes: &str| {
            format!("{{\"name\": \"Far\", \"default_width\": 10.0, \"nodes\": [{nodes}]}}")
        };
        // A node at 1e12 m.
        let far = track(r#"{"x": 0.0, "y": 0.0}, {"x": 1.0e12, "y": 0.0}"#);
        assert!(matches!(
            TrackLoader::load_from_string(&far),
            Err(TrackLoadError::InvalidData(_))
        ));
        // A width of 1e12 m.
        let wide = track(r#"{"x": 0.0, "y": 0.0, "width": 1.0e12}, {"x": 100.0, "y": 0.0}"#);
        assert!(TrackLoader::load_from_string(&wide).is_err());
        // More nodes than any track could have.
        let many = vec![r#"{"x": 0.0, "y": 0.0}"#; MAX_TRACK_NODES + 1].join(", ");
        assert!(matches!(
            TrackLoader::load_from_string(&track(&many)),
            Err(TrackLoadError::InvalidData(_))
        ));
        // Within the bounds: loads.
        let near = track(r#"{"x": 0.0, "y": 0.0}, {"x": 90000.0, "y": 0.0}"#);
        assert!(TrackLoader::load_from_string(&near).is_ok());
    }

    #[test]
    fn content_crc_is_the_source_text_checksum() {
        let yaml = concat!(
            "name: Crc Track\n",
            "track_id: 6f1b5a2e-4c3d-4e2f-9a1b-0c2d3e4f5a6b\n",
            "default_width: 12.0\n",
            "nodes:\n",
            "  - {x: 0.0, y: 0.0}\n",
            "  - {x: 100.0, y: 0.0}\n",
            "  - {x: 100.0, y: 50.0}\n",
            "  - {x: 0.0, y: 50.0}\n",
        );
        let track = TrackLoader::load_from_string(yaml).unwrap();
        assert_eq!(
            track.content_crc,
            crate::content_crc::content_crc(yaml.as_bytes())
        );
        assert_ne!(track.content_crc, 0);
        // Same file checked out with CRLF line endings: same checksum.
        let crlf = yaml.replace('\n', "\r\n");
        assert_eq!(
            TrackLoader::load_from_string(&crlf).unwrap().content_crc,
            track.content_crc
        );
        assert_eq!(TrackConfig::default().content_crc, 0);
    }
}
