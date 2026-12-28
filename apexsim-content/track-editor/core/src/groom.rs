//! Deterministic clean-up and dressing of prop placement in a `.ats`
//! scene.
//!
//! The enrichment pass that populated the shipped scenes placed its props
//! against a flat world: tire walls ended up scattered 40–100 m into the
//! fields at road height, and buildings sit pinned to the road's elevation
//! even where the terrain has since fallen away. Grooming re-anchors all of
//! that against the same [`TerrainHeightfield`] the viewport and the bake
//! use, and then dresses the circuit with generated furniture:
//!
//! - **Tire walls and barriers** move to the outer edge of their station's
//!   prepared runoff (gravel / asphalt / sand / concrete patch when one is
//!   authored there, a fixed verge offset otherwise), aligned parallel to
//!   the track and seated on the blended ground.
//! - **Grandstands and buildings** are tested as the oriented slabs Unreal
//!   builds them as (30 m × 12 m and 15 m × 10 m, times scale) and pushed
//!   outward until every corner clears the road and the pit lane by 3 m;
//!   one that cannot be seated within 60 m is deleted and reported.
//! - **Everything else authored** keeps its position and yaw and is only
//!   re-seated vertically on the blended ground.
//! - **Distance boards** (`board_200m` / `board_100m` / `board_50m` signs)
//!   are laid on the outside of every braking corner's approach.
//! - **Armco** (`armco_generic` barriers) lines both sides of every
//!   straight the tire-wall pass leaves bare.
//! - **Tree belts** (`tree_generic`) fill the land 22–90 m out on both
//!   sides, thinned around buildings, grandstands and prepared runoff.
//!
//! Every generated pass *owns* the props it lays, recognised by their
//! `asset` key (the same convention as the enrichment's
//! `tire_wall_generic`): a pass deletes its own props and re-lays them from
//! scratch, and never touches authored props or another pass's output.
//! Layouts are keyed to cells on a station grid with hash-based jitter —
//! no RNG, no wall clock, no map-order dependence — so a re-groom lays
//! exactly the same props again.
//!
//! Grooming is idempotent: a second pass over a groomed scene changes
//! nothing, so it is safe to run over the whole track set at any time.
//! Every prop's height goes through one function, [`seat_z`], so a change
//! to the ground model reaches all of them.

use std::collections::BTreeMap;
use std::f32::consts::TAU;

use crate::ats::{AtsScene, Prop, PropKind, Side, SurfaceKind};
use crate::barriers;
use crate::circuit_style::{CircuitStyle, Flora, Ground, Rail, RoadSigns, TreeBelt};
use crate::dem::DemFile;
use crate::layout::{Layout, Wood};
use crate::props;
use crate::strip_layout::surface_height;
use crate::terrain::{self, TerrainHeightfield};
use crate::track_data::TrackFile;
use crate::track_path::{curvature_at, offset_point, CenterlinePath, PathSample};

/// Gap between the runoff's outer border and the wall placed behind it.
const WALL_GAP_M: f32 = 1.0;
/// Wall offset beyond the track edge when no runoff surface is authored.
const VERGE_OFFSET_M: f32 = 6.0;
/// Walls never move further out than this beyond the track edge, however
/// wide the authored surface is. The shipped scenes carry gravel wedges up
/// to 90 m deep; a wall at such a wedge's far edge reads as randomly
/// scattered, so past this cap the wall stands *in* the runoff instead.
const MAX_WALL_BEYOND_EDGE_M: f32 = 24.0;
/// Below these thresholds a prop counts as already in place and is left
/// byte-identical, which is what makes grooming idempotent.
const MIN_MOVE_M: f32 = 0.05;
const MIN_YAW_RAD: f32 = 1e-3;

/// A wall belongs at a corner. It survives grooming only when the course
/// bends at least this much (radius 250 m) somewhere within
/// [`CORNER_WINDOW_M`] of its station; the enrichment ringed entire
/// circuits with walls, and on the straights they read as clutter.
const CORNER_KAPPA: f32 = 1.0 / 250.0;
const CORNER_WINDOW_M: f32 = 60.0;

/// Corner walls are re-laid as continuous runs: anchors on one side within
/// …of one kit module per cell. The tire-wall module (`tires_4m`) is 4 m
/// long at scale 1, so 4 m cells give a continuous run, as the armco's
const WALL_SCALE: f32 = 1.0;

/// Free clearance between a prop's footprint and the road edge or the pit
/// lane's edge.
const PROP_CLEARANCE_M: f32 = 1.5;
/// Buildings this close to the pit lane are pit boxes: align them with the
/// lane so the pit complex reads as a row, not a scatter.
const PIT_BOX_ALIGN_RANGE_M: f32 = 40.0;

// ---- Boards and fences ----------------------------------------------------

/// A `board` snaps onto the nearest barrier or tire wall within this
/// distance; further than that it is groomed like a sign.
const BOARD_SNAP_RANGE_M: f32 = 40.0;
/// How far behind the barrier line (away from the road) a snapped board
/// stands, so its face clears the rail.
const BOARD_BEHIND_BARRIER_M: f32 = 0.4;
/// A `fence` panel stands this far behind where a wall would stand at its
/// station (the spectator fence runs behind the armco).
const FENCE_BEHIND_WALL_M: f32 = 1.5;

// ---- Distance boards ------------------------------------------------------

/// Asset keys of the three boards, with their distance before the corner
/// entry and the text painted on them.
pub const BOARDS: [(f32, &str, &str); 3] = [
    (200.0, "board_200m", "200"),
    (100.0, "board_100m", "100"),
    (50.0, "board_50m", "50"),
];
/// Station step of the curvature sweep that finds corner entries.
const CORNER_SWEEP_M: f32 = 5.0;
/// Corner runs closer than this along the course are one corner complex
/// (a chicane, an S, a double apex) with a single entry.
const CORNER_MERGE_GAP_M: f32 = 80.0;
/// A braking corner needs this much sub-threshold curvature before its
/// entry: boards belong on a straight, not between the bends of an S.
const BOARD_APPROACH_M: f32 = 150.0;
/// A bend in that approach gentler than this (a radius over 150 m) is a
/// kink taken flat out and leaves the approach clean: Zandvoort's run into
/// Hans Ernst and into the T9/T10 hairpin each has one.
const BOARD_APPROACH_KAPPA: f32 = 1.0 / 150.0;
/// Cornering speed model, `v = sqrt(a_lat / kappa)`: with a lateral grip
/// of ~12 m/s² a 250 m radius (the corner threshold) still allows 55 m/s,
/// so a corner whose tightest point holds the car under
/// [`BOARD_MAX_CORNER_SPEED_MPS`] (a radius of 75 m or less) after a
/// clean approach costs a real speed drop and gets boards. Faster sweeps
/// — Monza's Curva Grande, Spa's Eau Rouge/Raidillon and Blanchimont, whose
/// digitised radii are 80–105 m — do not.
const BOARD_A_LAT: f32 = 12.0;
const BOARD_MAX_CORNER_SPEED_MPS: f32 = 30.0;
/// Boards stand this far beyond the road edge.
const BOARD_LATERAL_M: f32 = 3.0;
/// Free gap a board keeps from any other prop's footprint.
const BOARD_PROP_CLEAR_M: f32 = 0.5;

// ---- Trees ----------------------------------------------------------------

/// Asset key the tree pass used before the prop kit had species; still
/// owned by the pass, so an old scene's belt is replaced rather than kept
/// alongside the new one.
pub const TREE_ASSET: &str = "tree_generic";
/// The species the belts are planted from, by the leaf type of the wood
/// the tree stands in ([`Wood::leaf`]). Without a dossier the pass plants
/// the mixed set, which is what the generic key used to resolve to.
/// A poplar is a broadleaf tree of rows and river banks: one in six of a
/// broadleaved wood, none in a mixed one or a spruce stand (R9: the
/// Nordschleife's mixed woods were a fifth poplar).
const BROADLEAF: [&str; 6] = [
    "broadleaf_m",
    "broadleaf_l",
    "broadleaf_s",
    "broadleaf_m",
    "bush_cluster",
    "poplar",
];
const NEEDLELEAF: [&str; 3] = ["conifer_m", "conifer_l", "conifer_m"];
const MIXED: [&str; 5] = [
    "broadleaf_m",
    "broadleaf_l",
    "conifer_m",
    "conifer_l",
    "bush_cluster",
];
/// A dossier `scrub` area (dune scrub, heath): bushes only, in every flora.
const SCRUB: [&str; 1] = ["bush_cluster"];
/// [`Flora::Subtropical`]: broadleaf only, no poplar or spruce (Shanghai's
/// reclaimed land, the Texas prairie's live oaks).
const SUBTROPICAL: [&str; 4] = ["broadleaf_m", "broadleaf_l", "broadleaf_s", "bush_cluster"];
/// [`Flora::Mediterranean`]: umbrella pines over broadleaf and scrub.
const MEDITERRANEAN: [&str; 5] = [
    "stone_pine_l",
    "stone_pine_l",
    "broadleaf_m",
    "broadleaf_s",
    "bush_cluster",
];
/// [`Flora::Australian`]: a city park of gums among elms and planes.
const AUSTRALIAN: [&str; 5] = [
    "eucalypt_l",
    "eucalypt_l",
    "broadleaf_l",
    "broadleaf_m",
    "bush_cluster",
];
/// [`Flora::Desert`]: the date palm the Gulf circuits plant along their
/// roads, an ornamental palm and scrub.
const DESERT: [&str; 4] = [
    "date_palm_l",
    "date_palm_l",
    "palm_ornamental",
    "bush_cluster",
];
/// [`Flora::Tropical`]: broadleaf with palms among it, two in five.
const TROPICAL: [&str; 5] = [
    "broadleaf_m",
    "broadleaf_l",
    "palm_oil",
    "palm_ornamental",
    "bush_cluster",
];

/// The near-view versions of the two commonest species, for the band a
/// driver actually looks into. Every species is a leaf-card tree now
/// (tools/generators/props/card_trees.py); the near ones carry more and
/// smaller cards, each bent along its length, at about twice the
/// triangles of the belt behind.
const NEAR_TREES: [(&str, &str); 2] = [
    ("broadleaf_m", "broadleaf_m_near"),
    ("conifer_m", "conifer_m_near"),
];

/// Ground cover along the verge: three crossed masked cards each, six
/// triangles, which is the cheapest thing in the kit and the one that
/// stops the grass reading as a flat green plane.
const SCATTER: [&str; 2] = ["grass_clump", "wildflower_clump"];

/// Every asset the tree pass may plant, so it recognises its own work.
fn is_tree_pass_asset(asset: &str) -> bool {
    asset == TREE_ASSET
        || BROADLEAF.contains(&asset)
        || NEEDLELEAF.contains(&asset)
        || MIXED.contains(&asset)
        || DESERT.contains(&asset)
        || TROPICAL.contains(&asset)
        || SUBTROPICAL.contains(&asset)
        || MEDITERRANEAN.contains(&asset)
        || AUSTRALIAN.contains(&asset)
        // Planted by the sets before date palms and the species split.
        || asset == "palm_oil"
        || NEAR_TREES.iter().any(|(_, near)| *near == asset)
        || SCATTER.contains(&asset)
}

/// Ground cover, as opposed to a tree. Both are `tree` kind — the
/// importer instances them the same way — but a grass tuft has none of a
/// tree's spacing rules: clumps are meant to sit on top of each other.
pub fn is_ground_cover(asset: &str) -> bool {
    SCATTER.contains(&asset)
}

/// The near-view version of a species, where the kit has one.
fn near_variant(asset: &str) -> &str {
    NEAR_TREES
        .iter()
        .find(|(base, _)| *base == asset)
        .map_or(asset, |(_, near)| *near)
}

/// The species for a tree, from the circuit's flora, the wood it stands
/// in and its own hash.
fn tree_asset(flora: Flora, leaf: Option<&str>, roll: f32) -> &'static str {
    let set: &[&'static str] = match (flora, leaf) {
        (_, Some("scrub")) => &SCRUB,
        (Flora::Desert, _) => &DESERT,
        // A Mediterranean pine wood is umbrella pines, not spruce.
        (Flora::Mediterranean, _) => &MEDITERRANEAN,
        (_, Some("needleleaved")) => &NEEDLELEAF,
        (Flora::Tropical, _) => &TROPICAL,
        (Flora::Subtropical, _) => &SUBTROPICAL,
        (Flora::Australian, _) => &AUSTRALIAN,
        (Flora::Temperate, Some("broadleaved")) => &BROADLEAF,
        (Flora::Temperate, _) => &MIXED,
    };
    set[((roll * set.len() as f32) as usize).min(set.len() - 1)]
}
/// Station cell size of the tree belts.
const TREE_CELL_M: f32 = 12.0;
// The belt's depth range and density are the circuit's
// (`circuit_style::TreeBelt`): 22-90 m, 3-6 trees a cell, a tenth of the
// cells empty everywhere but the Nordschleife.
/// Trees closer than this to the road are planted as the near set. It is
/// roughly the distance at which a card-foliage tree stops paying for
/// itself; past it the blobs read the same and cost a twentieth as much.
const TREE_NEAR_VIEW_M: f32 = 60.0;
/// Ground cover is scattered from the verge out to here.
const SCATTER_NEAR_M: f32 = 3.0;
const SCATTER_FAR_M: f32 = 40.0;
/// Clumps per station cell per side. They are six triangles each, so this
/// is a few thousand per circuit and still nothing next to one car.
const SCATTER_PER_CELL: u32 = 7;
const TREE_SCALE_MIN: f32 = 0.8;
const TREE_SCALE_MAX: f32 = 1.5;
/// No trees this close to a building's or grandstand's footprint.
const TREE_STAND_CLEAR_M: f32 = 40.0;
/// No tree this close to any other prop.
const TREE_PROP_CLEAR_M: f32 = 6.0;
/// No tree this close to the pit lane's edge.
const TREE_LANE_CLEAR_M: f32 = 6.0;
/// Spacing of the trees along a mapped tree row (R8), m.
const TREE_ROW_PITCH_M: f32 = 9.0;
/// A tree row runs up to a building or a stand's back: closer than the
/// belt's [`TREE_STAND_CLEAR_M`].
const TREE_ROW_STAND_CLEAR_M: f32 = 6.0;
/// A tree stays this far outside an authored runoff patch.
const TREE_RUNOFF_MARGIN_M: f32 = 2.0;

// ---- Armco on straights ---------------------------------------------------

/// Asset key every generated barrier carries; the barrier pass owns those.
pub const BARRIER_ASSET: &str = "armco_generic";
/// One barrier segment per cell: the stand-in (and Unreal's placeholder
/// cube, `PlaceholderPropSize`) is 4 m long at scale 1, so cells of 4 m
/// give a continuous rail.
const BARRIER_CELL_M: f32 = 4.0;
/// A cell is skipped when a tire wall, building, grandstand or the pit
/// lane is within this distance of the barrier's spot.
const BARRIER_CLEAR_M: f32 = 6.0;
/// Extra span either side of the pit lane on its own side of the track
/// where no barrier is laid, so a run never crosses the entry/exit tapers.
const BARRIER_PIT_MARGIN_M: f32 = 6.0;

/// Rough circumscribed footprint radius of a small prop stand-in at
/// scale 1 (see `scene::prop_pieces` for the shapes). The large kinds —
/// stands, buildings, walls, barriers — are oriented slabs instead
/// ([`footprint_half_extents`]); their radius only matters for the
/// "hugs the road" exemption in [`groom_props`].
fn prop_radius(kind: PropKind) -> f32 {
    match kind {
        PropKind::Building => 6.4,
        PropKind::Grandstand => 8.7,
        // The authored kit (docs/props.md): a ferris wheel's 45 m footprint,
        // a transporter, a 6 m garage module.
        PropKind::Attraction => 25.0,
        PropKind::Vehicle => 3.0,
        PropKind::Pit => 3.0,
        PropKind::Tree => 1.5,
        PropKind::Sign | PropKind::Board => 1.0,
        PropKind::Light => 0.7,
        PropKind::Cone => 0.3,
        PropKind::Misc | PropKind::TireWall | PropKind::Barrier | PropKind::Fence => 0.6,
        // Never pushed: a bridge stands on the road by design and a sky prop
        // is not on the ground at all.
        PropKind::Bridge | PropKind::Sky => 0.0,
    }
}

/// Oriented footprint of the large stand-ins as half-extents (along the
/// prop's local +X, i.e. its yaw, and across it), matching Unreal's
/// `PlaceholderPropSize`: a grandstand is 30 m × 12 m, a building
/// 15 m × 10 m, a wall or barrier 6 m / 4 m long, all times scale. A
/// grandstand's seating faces local +Y.
fn footprint_half_extents(prop: &Prop) -> Option<(f32, f32)> {
    let scale = prop.scale;
    match prop.kind {
        // A stand is laid from its length; the bays' depth is the family's.
        PropKind::Grandstand => Some((
            prop.length_m.unwrap_or(STAND_DEFAULT_LENGTH_M) * scale / 2.0,
            props::resolve(prop.kind, &prop.asset).map_or(6.0, |a| a.depth_m / 2.0) * scale,
        )),
        PropKind::Building | PropKind::TireWall | PropKind::Barrier => {
            let (half_len, half_wid) = match props::resolve(prop.kind, &prop.asset) {
                Some(a) => (a.length_m / 2.0, a.depth_m / 2.0),
                None => match prop.kind {
                    PropKind::Building => (7.5, 5.0),
                    PropKind::TireWall => (3.0, 0.5),
                    _ => (2.0, 0.3),
                },
            };
            Some((half_len * scale, half_wid * scale))
        }
        _ => None,
    }
}

/// Default stand length when the scene does not say (the importer's too).
const STAND_DEFAULT_LENGTH_M: f32 = 30.0;

/// Where a prop's footprint is centred. A stand or a building stands with
/// its pivot on its road-facing front and its depth behind it — that is
/// how `ats-dress` lays it, how the exporter writes its walls and how the
/// Unreal builder turns it — so its slab is centred half its depth back,
/// away from the nearest point of the course. The groomer modelled the
/// slab centred on the pivot, and so cleared barriers out of a strip of
/// ground *in front* of every stand and left the seating unguarded.
fn footprint_centre_of(path: &CenterlinePath, prop: &Prop) -> (f32, f32) {
    let front_pivot = matches!(prop.kind, PropKind::Grandstand | PropKind::Building)
        && !crate::ue_export::footprint_is_centred(prop.kind, &prop.asset);
    if !front_pivot {
        return (prop.x, prop.y);
    }
    let Some((_, half_depth)) = footprint_half_extents(prop) else {
        return (prop.x, prop.y);
    };
    let (sin_h, cos_h) = prop.yaw_rad.sin_cos();
    let normal = (-sin_h, cos_h);
    let (near, _, _) = nearest_cross_section(path, prop.x, prop.y);
    let toward = (prop.x - near.pos.0) * normal.0 + (prop.y - near.pos.1) * normal.1;
    let away = if toward >= 0.0 { 1.0 } else { -1.0 };
    (
        prop.x + away * normal.0 * half_depth,
        prop.y + away * normal.1 * half_depth,
    )
}

/// A prop's push-off radius: the circle round its authored footprint when
/// the kit knows the asset, else the kind's stand-in radius.
fn prop_radius_of(prop: &Prop) -> f32 {
    match props::resolve(prop.kind, &prop.asset) {
        Some(entry) if prop_radius(prop.kind) > 0.0 => entry.footprint_radius_m() * prop.scale,
        _ => prop_radius(prop.kind) * prop.scale,
    }
}

/// Free clearance every point of a building's footprint keeps from the
/// road edge and from the pit lane's edge. Pit garages belong right behind
/// the lane, so this stays small.
const FOOTPRINT_ROAD_CLEAR_M: f32 = 3.0;
/// A grandstand's front wall stays this far back from the road edge: a
/// 30 m-deep block 8 m from the asphalt reads as standing on the track.
const STAND_ROAD_CLEAR_M: f32 = 15.0;

fn footprint_road_clear_m(kind: PropKind) -> f32 {
    match kind {
        PropKind::Grandstand => STAND_ROAD_CLEAR_M,
        _ => FOOTPRINT_ROAD_CLEAR_M,
    }
}
const FOOTPRINT_LANE_CLEAR_M: f32 = 3.0;
/// How far a stand is pushed outward, in 1 m steps, before it is given
/// up and deleted.
const FOOTPRINT_MAX_PUSH_M: f32 = 60.0;

/// The nine probe points of an oriented footprint: corners, edge
/// midpoints and the centre.
fn footprint_samples(
    x: f32,
    y: f32,
    yaw: f32,
    (half_len, half_wid): (f32, f32),
) -> [(f32, f32); 9] {
    let (sin_h, cos_h) = yaw.sin_cos();
    let mut out = [(0.0, 0.0); 9];
    for (i, (a, b)) in [-1.0f32, 0.0, 1.0]
        .iter()
        .flat_map(|a| [-1.0f32, 0.0, 1.0].map(|b| (*a, b)))
        .enumerate()
    {
        let (lx, ly) = (a * half_len, b * half_wid);
        out[i] = (x + cos_h * lx - sin_h * ly, y + sin_h * lx + cos_h * ly);
    }
    out
}

/// The smallest road-edge clearance over a stand's or building's
/// footprint probes, against whichever section of the course is nearest
/// to each probe (so folded sections count). `None` for every other kind.
/// Negative means the footprint reaches inside the road's clearance band.
pub fn stand_road_clearance_m(path: &CenterlinePath, prop: &Prop) -> Option<f32> {
    if !matches!(prop.kind, PropKind::Grandstand | PropKind::Building) {
        return None;
    }
    let ext = footprint_half_extents(prop)?;
    let (cx, cy) = footprint_centre_of(path, prop);
    footprint_samples(cx, cy, prop.yaw_rad, ext)
        .iter()
        .map(|&(sx, sy)| {
            let (s, lat, _) = nearest_cross_section(path, sx, sy);
            lat.abs() - half_width_on(&s, lat)
        })
        .reduce(f32::min)
}

/// Where a stand or building can stand with its whole footprint clear of
/// the road and the pit lane: its current spot when every probe already
/// is, otherwise pushed in 1 m steps along the outward normal of the road
/// section its deepest probe is nearest to — away from that section —
/// until it is. `None` when [`FOOTPRINT_MAX_PUSH_M`] is not enough.
#[allow(clippy::too_many_arguments)]
fn seat_footprint(
    path: &CenterlinePath,
    lane: Option<&CenterlinePath>,
    x: f32,
    y: f32,
    yaw: f32,
    ext: (f32, f32),
    road_clear_m: f32,
    centre_shift: (f32, f32),
) -> Option<(f32, f32)> {
    let (mut x, mut y) = (x, y);
    for _ in 0..=(FOOTPRINT_MAX_PUSH_M as usize) {
        let mut worst: Option<(f32, PathSample)> = None;
        let mut lane_blocked = false;
        for (sx, sy) in footprint_samples(x + centre_shift.0, y + centre_shift.1, yaw, ext) {
            let (s, lat, _) = nearest_cross_section(path, sx, sy);
            let gap = lat.abs() - half_width_on(&s, lat) - road_clear_m;
            if gap < 0.0 && worst.is_none_or(|(g, _)| gap < g) {
                worst = Some((gap, s));
            }
            if lane.is_some_and(|l| lane_edge_gap(l, sx, sy) < FOOTPRINT_LANE_CLEAR_M) {
                lane_blocked = true;
            }
        }
        if worst.is_none() && !lane_blocked {
            return Some((x, y));
        }
        // Only the lane in the way: it lies beside the road, so moving
        // away from the nearest road section walks past it.
        let section = worst
            .map(|(_, s)| s)
            .unwrap_or_else(|| nearest_cross_section(path, x, y).0);
        let (sin_h, cos_h) = section.heading_rad.sin_cos();
        let centre_lat = -sin_h * (x - section.pos.0) + cos_h * (y - section.pos.1);
        let (nx, ny) = if centre_lat >= 0.0 {
            (-sin_h, cos_h)
        } else {
            (sin_h, -cos_h)
        };
        x += nx;
        y += ny;
    }
    None
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct GroomReport {
    /// Props pushed clear of the road or pit lane (or squared up with it).
    pub pushed: usize,
    /// Props whose height alone was corrected.
    pub reseated: usize,
    /// Walls/barriers deleted for standing on a straight.
    pub removed: usize,
    /// Wall segments in the scene after grooming.
    pub walls: usize,
    /// The corner walls were re-laid (they didn't already match).
    pub walls_rebuilt: bool,
    /// Distance boards in the scene after grooming, and whether they were
    /// re-laid.
    pub boards: usize,
    pub boards_rebuilt: bool,
    /// Armco segments on straights after grooming, and whether re-laid.
    pub barriers: usize,
    pub barriers_rebuilt: bool,
    /// Belt trees after grooming, and whether re-laid.
    pub trees: usize,
    pub trees_rebuilt: bool,
    /// Advertising hoardings on the barriers, and whether re-laid.
    pub hoardings: usize,
    pub hoardings_rebuilt: bool,
    /// Prop count before grooming.
    pub total: usize,
    /// The pit lane was regenerated with a different shape.
    pub pit_rebuilt: bool,
    /// Ids of stands/buildings deleted because no spot within
    /// [`FOOTPRINT_MAX_PUSH_M`] of them clears the road and the pit lane.
    pub deleted: Vec<u64>,
    /// Props dropped for standing exactly where another of the same asset
    /// already stands ([`drop_duplicates`]).
    pub duplicates: usize,
}

impl GroomReport {
    pub fn changed(&self) -> bool {
        self.pushed > 0
            || self.reseated > 0
            || self.removed > 0
            || !self.deleted.is_empty()
            || self.walls_rebuilt
            || self.boards_rebuilt
            || self.barriers_rebuilt
            || self.trees_rebuilt
            || self.hoardings_rebuilt
            || self.pit_rebuilt
            || self.duplicates > 0
    }
}

/// Drop every prop that stands exactly where an earlier one of the same
/// kind and asset already stands, turned the same way: two coplanar
/// copies z-fight on screen and double a wall in the sidecar. They come
/// from two barrier runs ending at one point (each laying its end piece),
/// a stand entered twice by hand, a combined layout taking a prop from
/// both its circuits. Returns how many went.
pub fn drop_duplicates(scene: &mut AtsScene) -> usize {
    let mut seen = std::collections::BTreeSet::new();
    let before = scene.props.len();
    scene.props.retain(|p| seen.insert(spot_key(p)));
    before - scene.props.len()
}

/// Where a prop stands, as [`drop_duplicates`] compares two: kind, asset,
/// position to the centimetre and heading to the milliradian.
type SpotKey = (u8, String, i64, i64, i64, i64);

fn spot_key(p: &Prop) -> SpotKey {
    let q = |v: f32| (v * 100.0).round() as i64;
    (
        p.kind as u8,
        p.asset.clone(),
        q(p.x),
        q(p.y),
        q(p.z),
        (p.yaw_rad * 1000.0).round() as i64,
    )
}

/// Lateral distance from the centerline a prop's center needs on the side
/// `lat` falls on, to keep its footprint off the road.
fn prop_lat_clearance(sample: &PathSample, lat: f32, radius: f32) -> f32 {
    half_width_on(sample, lat) + PROP_CLEARANCE_M + radius
}

/// The road's half width on the side of the centerline `lat` falls on.
fn half_width_on(sample: &PathSample, lat: f32) -> f32 {
    if lat >= 0.0 {
        sample.width_left_m
    } else {
        sample.width_right_m
    }
}

fn side_half_width(sample: &PathSample, side: Side) -> f32 {
    match side {
        Side::Left => sample.width_left_m,
        Side::Right => sample.width_right_m,
    }
}

fn signed(side: Side, lat: f32) -> f32 {
    match side {
        Side::Left => lat,
        Side::Right => -lat,
    }
}

/// The one place a prop gets its height: the road-edge / terrain blend
/// every ground band uses, evaluated at the prop's own footprint. `sample`
/// and `lat` locate the prop against the course; `(x, y)` is where it
/// actually stands.
fn seat_z(terrain: &TerrainHeightfield, sample: &PathSample, lat: f32, x: f32, y: f32) -> f32 {
    let road = offset_point(sample, lat);
    surface_height(Some(terrain), sample, lat, (x, y, road.2))
}

fn owned_by_board_pass(prop: &Prop) -> bool {
    (prop.kind == PropKind::Sign && BOARDS.iter().any(|(_, asset, _)| *asset == prop.asset))
        || (prop.kind == PropKind::Board && GERMAN_SIGN_ASSETS.contains(&prop.asset.as_str()))
}

fn owned_by_tree_pass(prop: &Prop) -> bool {
    prop.kind == PropKind::Tree && is_tree_pass_asset(&prop.asset)
}

/// The advertising hoardings the barrier pass hangs behind its rails.
pub const HOARDING_ASSETS: [&str; 2] = ["hoarding_3m", "hoarding_6m"];

fn owned_by_hoarding_pass(prop: &Prop) -> bool {
    prop.kind == PropKind::Board && HOARDING_ASSETS.contains(&prop.asset.as_str())
}

fn owned_by_barrier_pass(prop: &Prop) -> bool {
    // `BARRIER_ASSET` is the legacy key the scenes carried before the
    // pass decided anything; it is still recognised so an old scene is
    // adopted rather than doubled.
    (prop.kind == PropKind::Barrier
        && (prop.asset == BARRIER_ASSET || barriers::is_barrier_asset(&prop.asset)))
        // The catch fence behind a concrete wall is laid with the wall.
        || (prop.kind == PropKind::Fence && prop.asset == barriers::CATCH_FENCE_ASSET)
}

/// The ground props are seated on: the same field the exporter bakes,
/// pit lane included, over the elevation model when there is one. Built
/// the way `ue_export::bake_all_with_dem` builds it, which is the point —
/// a prop is only in the right place if it is seated on the ground that
/// is drawn under it.
pub fn seating_terrain(
    path: &CenterlinePath,
    scene: &AtsScene,
    dem: Option<&DemFile>,
) -> Option<TerrainHeightfield> {
    let lane = scene
        .pit_lane
        .as_ref()
        .and_then(|pit| CenterlinePath::from_polyline(&pit.nodes, pit.width_m / 2.0));
    let extra: Vec<&CenterlinePath> = lane.iter().collect();
    TerrainHeightfield::from_paths_with_dem(path, &extra, dem).map(|t| {
        t.with_water(&scene.water)
            .with_under_roads(&under_road_paths(scene))
    })
}

/// The centerlines of the scene's public roads under the course
/// (`AtsScene::under_roads`), for [`TerrainHeightfield::with_under_roads`].
pub fn under_road_paths(scene: &AtsScene) -> Vec<CenterlinePath> {
    scene
        .under_roads
        .iter()
        .filter_map(|r| CenterlinePath::from_polyline(&r.nodes, r.width_m / 2.0))
        .collect()
}

/// Groom the whole scene: the pit lane is rebuilt first (entry, pit road,
/// exit — [`crate::pit::generate_pit_lane`]) so that prop grooming can keep
/// props clear of the *final* lane, then every prop is placed by
/// [`groom_props`].
pub fn groom_scene(track: &TrackFile, scene: &mut AtsScene) -> Option<GroomReport> {
    groom_scene_with(track, scene, None)
}

/// Groom against the circuit's real-world dossier where it has one
/// ([`crate::layout`]): the pit lane [`crate::dress`] laid from it is kept
/// as it is, and the tree belts are planted only inside the woods that are
/// really there.
pub fn groom_scene_with(
    track: &TrackFile,
    scene: &mut AtsScene,
    layout: Option<&Layout>,
) -> Option<GroomReport> {
    groom_scene_with_dem(track, scene, layout, None)
}

/// [`groom_scene_with`] over the real land.
///
/// Every stage that seats a prop has to seat it on the ground the client
/// will draw, or the two disagree wherever they differ. Once the exporter
/// drew the elevation model and grooming still used the centerline
/// blanket, everything more than a few tens of metres from the road —
/// the villages, the car parks, the woodland on the slopes — would have
/// been placed at the blanket's height and rendered floating over, or
/// buried in, the real hillside.
pub fn groom_scene_with_dem(
    track: &TrackFile,
    scene: &mut AtsScene,
    layout: Option<&Layout>,
    dem: Option<&DemFile>,
) -> Option<GroomReport> {
    let mut report = groom_passes(track, scene, layout, dem)?;
    report.duplicates = drop_duplicates(scene);
    Some(report)
}

/// Every grooming pass of [`groom_scene_with_dem`], in order.
fn groom_passes(
    track: &TrackFile,
    scene: &mut AtsScene,
    layout: Option<&Layout>,
    dem: Option<&DemFile>,
) -> Option<GroomReport> {
    let path = CenterlinePath::from_track(track)?;
    // A circuit without a pit lane gets none generated either.
    if !CircuitStyle::for_scene(scene).pit_lane {
        let rebuilt = scene.pit_lane.take().is_some();
        let mut report = groom_props_with_dem(track, scene, layout, dem)?;
        report.pit_rebuilt = rebuilt;
        return Some(report);
    }
    // The circuit's own pit lane is a fact, not a shape to regenerate.
    if scene.pit_lane.as_ref().is_some_and(|pit| pit.authored) {
        let mut report = groom_props_with_dem(track, scene, layout, dem)?;
        report.pit_rebuilt = false;
        return Some(report);
    }
    let pit_rebuilt = match crate::pit::generate_pit_lane(&path, scene.pit_lane.as_ref()) {
        Some(pit) => {
            let rebuilt = scene.pit_lane.as_ref() != Some(&pit);
            scene.pit_lane = Some(pit);
            rebuilt
        }
        None => false,
    };

    let mut report = groom_props_with_dem(track, scene, layout, dem)?;
    report.pit_rebuilt = pit_rebuilt;
    Some(report)
}

/// Groom every prop in `scene` against `track`'s geometry. Returns `None`
/// for a degenerate track the centerline sampler rejects.
///
/// Passes run in dependency order — authored props, tire walls, boards,
/// armco, trees — each seeing everything laid before it, so a later pass
/// keeps clear of an earlier one and re-grooming reproduces the same
/// decisions.
pub fn groom_props(track: &TrackFile, scene: &mut AtsScene) -> Option<GroomReport> {
    groom_props_with(track, scene, None)
}

pub fn groom_props_with(
    track: &TrackFile,
    scene: &mut AtsScene,
    layout: Option<&Layout>,
) -> Option<GroomReport> {
    groom_props_with_dem(track, scene, layout, None)
}

/// [`groom_props_with`] over the real land; see [`groom_scene_with_dem`].
pub fn groom_props_with_dem(
    track: &TrackFile,
    scene: &mut AtsScene,
    layout: Option<&Layout>,
    dem: Option<&DemFile>,
) -> Option<GroomReport> {
    let path = CenterlinePath::from_track(track)?;
    let terrain = seating_terrain(&path, scene, dem)?;
    let dressed = layout.is_some();
    let style = CircuitStyle::for_scene(scene);

    let mut report = GroomReport {
        total: scene.props.len(),
        ..Default::default()
    };

    // The surfaces are read while the props are mutated; snapshot them.
    let surfaces = scene.surfaces.clone();
    let lane = scene
        .pit_lane
        .as_ref()
        .and_then(|p| CenterlinePath::from_polyline(&p.nodes, p.width_m / 2.0));

    let mut kept = Vec::with_capacity(scene.props.len());
    let mut original_walls: Vec<Prop> = Vec::new();
    let mut original_boards: Vec<Prop> = Vec::new();
    let mut original_barriers: Vec<Prop> = Vec::new();
    let mut original_trees: Vec<Prop> = Vec::new();
    let mut original_hoardings: Vec<Prop> = Vec::new();
    let mut original_tags: Vec<Prop> = Vec::new();
    for mut prop in std::mem::take(&mut scene.props) {
        // Generated furniture is owned by its pass: set aside, re-laid
        // below, and adopted back unchanged when the layout still matches.
        if owned_by_board_pass(&prop) {
            original_boards.push(prop);
            continue;
        }
        if owned_by_hoarding_pass(&prop) {
            original_hoardings.push(prop);
            continue;
        }
        if owned_by_rail_tag_pass(&prop) {
            original_tags.push(prop);
            continue;
        }
        if owned_by_barrier_pass(&prop) {
            original_barriers.push(prop);
            continue;
        }
        if owned_by_tree_pass(&prop) {
            original_trees.push(prop);
            continue;
        }

        match prop.kind {
            // A sausage kerb the dressing pass laid behind a curb is a
            // piece, not a wall run: it stays where that pass put it.
            PropKind::Barrier if crate::dress::always_dress_owned(&prop) => kept.push(prop),
            PropKind::TireWall | PropKind::Barrier => {
                // Walls are not groomed one by one: sparse dashes at a
                // uniform offset read as a phantom second circuit. They are
                // collected here and re-laid as continuous runs below.
                original_walls.push(prop);
            }
            // The exporter lays the pit complex from the pit lane's box
            // layout, so an authored pit module is left exactly where it
            // is; a sky prop's z is its altitude and never gets seated.
            PropKind::Pit | PropKind::Sky => kept.push(prop),
            // A screen the dressing pass stood on the pit building's roof
            // is above the garages on purpose: not pushed off the lane's
            // margin, not seated on the ground.
            _ if crate::dress::on_the_pit_roof(&prop) => kept.push(prop),
            PropKind::Bridge => {
                // A bridge spans the road on purpose: never pushed, its
                // pivot is the road centre, so it takes the road's height
                // at its station (banking included) rather than the ground.
                let (sample, lat, _) = nearest_cross_section(&path, prop.x, prop.y);
                let z = offset_point(&sample, lat).2;
                if (z - prop.z).abs() > MIN_MOVE_M {
                    prop.z = z;
                    report.reseated += 1;
                }
                kept.push(prop);
            }
            PropKind::Fence => {
                // Laid like a wall segment at its own station — the runoff
                // edge or the verge — but behind it, where the spectator
                // fence runs.
                let (sample, lat, along) = nearest_cross_section(&path, prop.x, prop.y);
                let side = if lat >= 0.0 { Side::Left } else { Side::Right };
                let station = path.sample_at(sample.station_m + along);
                let beyond = wall_offset(&path, &surfaces, &station, side) + FENCE_BEHIND_WALL_M;
                let target_lat = signed(side, side_half_width(&station, side) + beyond);
                let pos = offset_point(&station, target_lat);
                let z = seat_z(&terrain, &station, target_lat, pos.0, pos.1);
                if (pos.0 - prop.x).hypot(pos.1 - prop.y) > MIN_MOVE_M
                    || yaw_distance(station.heading_rad, prop.yaw_rad) > MIN_YAW_RAD
                {
                    (prop.x, prop.y, prop.yaw_rad) = (pos.0, pos.1, station.heading_rad);
                    prop.z = z;
                    report.pushed += 1;
                } else if (z - prop.z).abs() > MIN_MOVE_M {
                    prop.z = z;
                    report.reseated += 1;
                }
                kept.push(prop);
            }
            _ if (dressed && crate::dress::dressed_prop(&prop))
                || crate::dress::always_dress_owned(&prop) =>
            {
                // The dossier put this stand, building or landmark where
                // the real one is. Seat it on the ground and leave it
                // alone: a push would trade a fact for a guess.
                let (sample, lat, _) = nearest_cross_section(&path, prop.x, prop.y);
                // A prop on a bridge deck stands at the road's height, not on
                // the river bed under it.
                let on_deck = terrain.in_water(prop.x, prop.y) && !stands_in_water(&terrain, &prop);
                let base = if on_deck {
                    offset_point(&sample, lat).2
                } else {
                    seat_z(&terrain, &sample, lat, prop.x, prop.y)
                };
                let z = base + crate::dress::fixed_lift_m(&prop.asset);
                if (z - prop.z).abs() > MIN_MOVE_M {
                    prop.z = z;
                    report.reseated += 1;
                }
                kept.push(prop);
            }
            _ => {
                let radius = prop_radius_of(&prop);
                let (mut x, mut y, mut yaw) = (prop.x, prop.y, prop.yaw_rad);

                if let Some(ext) = footprint_half_extents(&prop) {
                    // The whole slab has to clear the road — a 78 m stand
                    // whose centre is 20 m out still has a corner on the
                    // asphalt. Where the circuit folds, another section may
                    // be the one it fouls. A building or grandstand near
                    // the lane is pit furniture and is squared up with the
                    // lane first, since the yaw decides where its corners
                    // land; the two interact (a push can carry a stand
                    // into alignment range, or to a spot where the lane
                    // heads a little differently), so they are iterated to
                    // a fixed point here rather than left for the next run.
                    let mut seated = false;
                    for _ in 0..4 {
                        let yaw_now = match &lane {
                            Some(lane) => {
                                let (ls, llat, _) = nearest_cross_section(lane, x, y);
                                if llat.abs() < PIT_BOX_ALIGN_RANGE_M {
                                    ls.heading_rad
                                } else {
                                    yaw
                                }
                            }
                            None => yaw,
                        };
                        let centre_shift = {
                            let probe = Prop {
                                x,
                                y,
                                yaw_rad: yaw_now,
                                ..prop.clone()
                            };
                            let (cx, cy) = footprint_centre_of(&path, &probe);
                            (cx - x, cy - y)
                        };
                        let Some((nx, ny)) = seat_footprint(
                            &path,
                            lane.as_ref(),
                            x,
                            y,
                            yaw_now,
                            ext,
                            footprint_road_clear_m(prop.kind),
                            centre_shift,
                        ) else {
                            break;
                        };
                        let settled =
                            (nx, ny) == (x, y) && yaw_distance(yaw_now, yaw) < MIN_YAW_RAD;
                        (x, y, yaw) = (nx, ny, yaw_now);
                        if settled {
                            seated = true;
                            break;
                        }
                    }
                    if !seated {
                        report.deleted.push(prop.id);
                        continue;
                    }
                } else if radius >= 1.0 {
                    // Road clearance for the small kinds: the enrichment
                    // ringed props at a fixed offset from *their* section,
                    // and where the circuit folds that lands them on another
                    // one. Small furniture (cones, lights) may legitimately
                    // hug the road and is exempt.
                    //
                    // The road check and the pit-lane check each move the
                    // point clear of *their own* line, but a point cleared
                    // of the road can still land inside the lane's margin
                    // (or the reverse) -- and where a prop starts far from
                    // both (a floodlight mapped on the track itself), the
                    // nearest road section after the first move is not the
                    // one the original position was checked against, so
                    // one pass of each undersells the true clearance
                    // needed. Iterated to a fixed point for the same reason
                    // the footprint push above is: so a mis-seated prop
                    // (any distance out) settles in one groom, not a slow
                    // walk across several runs.
                    for _ in 0..4 {
                        let (before_x, before_y) = (x, y);
                        let (sample, lat, _) = nearest_cross_section(&path, x, y);
                        let needed = prop_lat_clearance(&sample, lat, radius);
                        if lat.abs() < needed {
                            let p = offset_point(&sample, needed.copysign(lat));
                            (x, y) = (p.0, p.1);
                        }

                        // Pit-lane clearance: of the two sides of the lane, take
                        // the one that also keeps the prop off the road — a prop
                        // squeezed into the road/lane gap belongs behind the
                        // lane, not between.
                        if let Some(lane) = &lane {
                            let (ls, llat, _) = nearest_cross_section(lane, x, y);
                            let needed_l = ls.width_left_m + PROP_CLEARANCE_M + radius;
                            if llat.abs() < needed_l {
                                let candidate = |lat_l: f32| {
                                    let p = offset_point(&ls, lat_l);
                                    let (rs, rlat, _) = nearest_cross_section(&path, p.0, p.1);
                                    let clear = rlat.abs() - prop_lat_clearance(&rs, rlat, radius);
                                    (p, clear)
                                };
                                let (a, b) = (candidate(needed_l), candidate(-needed_l));
                                let p = if a.1 >= b.1 { a.0 } else { b.0 };
                                (x, y) = (p.0, p.1);
                            }
                        }
                        if (x - before_x).hypot(y - before_y) <= MIN_MOVE_M {
                            break;
                        }
                    }
                }

                // Seat on the ground that is actually there: the same
                // road-edge / terrain blend every ground band uses.
                let (fs, flat, _) = nearest_cross_section(&path, x, y);
                let z = seat_z(&terrain, &fs, flat, x, y);

                if (x - prop.x).hypot(y - prop.y) > MIN_MOVE_M
                    || yaw_distance(yaw, prop.yaw_rad) > MIN_YAW_RAD
                {
                    (prop.x, prop.y, prop.yaw_rad) = (x, y, yaw);
                    prop.z = z;
                    report.pushed += 1;
                } else if (z - prop.z).abs() > MIN_MOVE_M {
                    prop.z = z;
                    report.reseated += 1;
                }
                kept.push(prop);
            }
        }
    }

    // One pass decides the whole barrier line: see `lay_all_barriers`.
    let (new_walls, new_rails) = lay_all_barriers(
        &path,
        &terrain,
        &surfaces,
        lane.as_ref(),
        layout,
        &kept,
        &style,
    );
    // Two runs ending at one point each lay their end piece there: one is
    // kept, so a second groom lays the same line again.
    let mut laid = std::collections::BTreeSet::new();
    let new_walls: Vec<Prop> = new_walls
        .into_iter()
        .filter(|p| laid.insert(spot_key(p)))
        .collect();
    let new_rails: Vec<Prop> = new_rails
        .into_iter()
        .filter(|p| laid.insert(spot_key(p)))
        .collect();
    report.removed = 0;
    report.walls = new_walls.len();
    let mut props = kept;
    props.extend(adopt(
        "groom wall",
        scene,
        original_walls,
        new_walls,
        &mut report.walls_rebuilt,
    ));

    let corners = braking_corners(&path);
    // German signs stand behind the rails, so they wait for them (below).
    if style.signs == RoadSigns::BrakingBoards {
        let boards = lay_distance_boards(&path, &terrain, &corners, lane.as_ref(), &props);
        report.boards = boards.len();
        props.extend(adopt(
            "groom board",
            scene,
            std::mem::take(&mut original_boards),
            boards,
            &mut report.boards_rebuilt,
        ));
    }

    report.barriers = new_rails.len();
    props.extend(adopt(
        "groom barrier",
        scene,
        original_barriers,
        new_rails,
        &mut report.barriers_rebuilt,
    ));

    if style.signs == RoadSigns::German {
        let boards = lay_german_signs(&path, &terrain, lane.as_ref(), &props, &style);
        report.boards = boards.len();
        props.extend(adopt(
            "groom board",
            scene,
            std::mem::take(&mut original_boards),
            boards,
            &mut report.boards_rebuilt,
        ));
    }

    // The crowd's tags are painted on the rails themselves.
    let tags = lay_rail_tags(&path, &props, &scene.decals);
    report.boards += tags.len();
    props.extend(adopt(
        "groom rail tag",
        scene,
        original_tags,
        tags,
        &mut report.boards_rebuilt,
    ));

    // Boards go on the barriers, so they wait until every wall and armco
    // segment is in its final place.
    report.pushed += snap_boards_to_barriers(&path, &terrain, &mut props);

    // So do the hoardings: hung on the rails, brand by brand.
    let hoardings = if style.hoardings {
        lay_hoardings(&path, &terrain, &corners, &props, style.city_buildings)
    } else {
        Vec::new()
    };
    report.hoardings = hoardings.len();
    props.extend(adopt(
        "groom hoarding",
        scene,
        original_hoardings,
        hoardings,
        &mut report.hoardings_rebuilt,
    ));

    // The belt grows in the mapped woods, and bushes in the mapped scrub
    // (R8: Zandvoort's 49 dune-scrub areas were bare).
    let woods: Vec<Wood> = layout.map_or_else(Vec::new, |l| {
        l.woods
            .iter()
            .cloned()
            .chain(l.areas.iter().filter(|a| a.kind == "scrub").map(|a| Wood {
                leaf: "scrub".to_string(),
                ring: a.ring.clone(),
            }))
            .collect()
    });
    // Where the dossier maps woods the belt grows only inside them, and
    // there as a closed stand out to the far forest.
    let belt = if layout.is_some_and(|l| !l.woods.is_empty()) {
        style.trees.in_woods()
    } else {
        style.trees
    };
    let mut trees = lay_tree_belts(
        &path,
        &terrain,
        &surfaces,
        lane.as_ref(),
        &props,
        tree_density(track),
        &woods,
        &belt,
        style.flora,
    );
    // And a tree every few metres along the mapped tree rows.
    if let Some(l) = layout {
        trees.extend(lay_tree_rows(
            &path,
            &terrain,
            lane.as_ref(),
            &props,
            &trees,
            &l.tree_rows,
            &style.trees,
            style.flora,
        ));
    }
    // Green clumps and wildflowers on a desert floor would undo it.
    let cover_density = match style.ground {
        Ground::Grass if style.ground_cover => tree_density(track),
        Ground::Grass => 0.0,
        Ground::Sand | Ground::Paved => 0.0,
    };
    trees.extend(lay_ground_cover(
        &path,
        &terrain,
        &surfaces,
        lane.as_ref(),
        cover_density,
    ));
    // Nothing grows in the bay.
    if terrain.has_water() {
        trees.retain(|p| !stands_in_water(&terrain, p));
    }
    // Nor on a road under the lap.
    trees.retain(|p| !stands_on_under_road(&terrain, p));
    report.trees = trees.len();
    props.extend(adopt(
        "groom tree",
        scene,
        original_trees,
        trees,
        &mut report.trees_rebuilt,
    ));

    scene.props = props;
    Some(report)
}

/// How far from a road's edge a prop in the water still counts as being
/// on the bridge that carries it, metres.
const BRIDGE_DECK_REACH_M: f32 = 6.0;

/// True for a prop that stands in water and is not carried by a bridge.
pub(crate) fn stands_in_water(terrain: &TerrainHeightfield, prop: &Prop) -> bool {
    if matches!(prop.kind, PropKind::Bridge | PropKind::Sky)
        || prop.asset == "bridge_double_helix"
        || !terrain.in_water(prop.x, prop.y)
    {
        return false;
    }
    !terrain
        .nearest_track_point(prop.x, prop.y, BRIDGE_DECK_REACH_M + 20.0)
        .is_some_and(|(_, lat, half)| lat.abs() - half <= BRIDGE_DECK_REACH_M)
}

/// How far past a road under the lap's edge a prop still stands on it,
/// metres.
const UNDER_ROAD_PROP_CLEAR_M: f32 = 1.5;

/// True for a prop that stands on a public road under the lap
/// (`AtsScene::under_roads`) rather than on the lap's bridge over it. A
/// bridge, a barrier and a sky prop are the lap's.
pub(crate) fn stands_on_under_road(terrain: &TerrainHeightfield, prop: &Prop) -> bool {
    !matches!(
        prop.kind,
        PropKind::Bridge | PropKind::Sky | PropKind::Barrier
    ) && terrain
        .under_road_at(prop.x, prop.y, UNDER_ROAD_PROP_CLEAR_M)
        .is_some_and(|road_z| prop.z - road_z < terrain::OVERHEAD_M)
}

/// Snap every `board` prop onto the nearest barrier or tire wall within
/// [`BOARD_SNAP_RANGE_M`]: same station as the board, the barrier's
/// lateral plus [`BOARD_BEHIND_BARRIER_M`] further out, facing along the
/// course (the importer turns the face to the road). A board with no
/// barrier in reach keeps the place the generic pass gave it. Returns how
/// many boards moved.
fn snap_boards_to_barriers(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    props: &mut [Prop],
) -> usize {
    let rails: Vec<(f32, f32)> = props
        .iter()
        .filter(|p| {
            matches!(p.kind, PropKind::Barrier | PropKind::TireWall)
                && !crate::dress::always_dress_owned(p)
        })
        .map(|p| (p.x, p.y))
        .collect();
    let mut moved = 0;
    // A board the dressing pass laid — a corner's name — stays where that
    // pass put it. Snapped like a hoarding it lands on the nearest barrier
    // module, and where two barrier kinds meet the nearest module is a
    // different one each time the line is re-laid, so the board walked a
    // tenth of a metre back and forth on every groom.
    for board in props.iter_mut().filter(|p| {
        p.kind == PropKind::Board
            && !crate::dress::always_dress_owned(p)
            && !owned_by_hoarding_pass(p)
            // The German signs are laid behind their rail already, and a
            // tag is painted on its rail.
            && !GERMAN_SIGN_ASSETS.contains(&p.asset.as_str())
            && !owned_by_rail_tag_pass(p)
    }) {
        let Some((rx, ry)) = rails
            .iter()
            .copied()
            .filter(|(rx, ry)| (rx - board.x).hypot(ry - board.y) <= BOARD_SNAP_RANGE_M)
            .min_by(|a, b| {
                let da = (a.0 - board.x).hypot(a.1 - board.y);
                let db = (b.0 - board.x).hypot(b.1 - board.y);
                da.total_cmp(&db)
            })
        else {
            continue;
        };
        let (_, rail_lat, _) = nearest_cross_section(path, rx, ry);
        let (sample, _, along) = nearest_cross_section(path, board.x, board.y);
        let station = path.sample_at(sample.station_m + along);
        let lat = rail_lat + BOARD_BEHIND_BARRIER_M.copysign(rail_lat);
        let pos = offset_point(&station, lat);
        let z = seat_z(terrain, &station, lat, pos.0, pos.1);
        if (pos.0 - board.x).hypot(pos.1 - board.y) > MIN_MOVE_M
            || yaw_distance(station.heading_rad, board.yaw_rad) > MIN_YAW_RAD
            || (z - board.z).abs() > MIN_MOVE_M
        {
            (board.x, board.y, board.z, board.yaw_rad) = (pos.0, pos.1, z, station.heading_rad);
            moved += 1;
        }
    }
    moved
}

// ---- Hoardings ------------------------------------------------------------

/// A hoarding hangs this far behind the rail it is on.
const HOARDING_BEHIND_RAIL_M: f32 = 0.4;
/// The braking zone a hoarding run covers before a corner's entry, and
/// how far past the entry it carries on round the outside.
const HOARDING_BRAKING_M: f32 = 160.0;
const HOARDING_PAST_ENTRY_M: f32 = 30.0;
/// Both sides of the pit straight carry hoardings: this far before the
/// line and this far after it.
const HOARDING_BEFORE_LINE_M: f32 = 250.0;
const HOARDING_AFTER_LINE_M: f32 = 150.0;
/// One sponsor takes a stretch this long before the next.
const HOARDING_BRAND_RUN_M: f32 = 36.0;
/// A city circuit changes brand every this many metres, and a board is this
/// wide.
const STREET_BRAND_RUN_M: f32 = 15.0;
const HOARDING_MODULE_M: f32 = 3.0;
/// A rail with a grandstand this close behind it carries hoardings.
const HOARDING_STAND_RANGE_M: f32 = 20.0;

/// The advertising on the barriers: `board/hoarding_3m` hung behind every
/// rail module wherever a circuit actually sells the space — the whole of
/// the pit straight, the braking zone into every corner and round its
/// outside, and every rail with a grandstand behind it — with one brand per
/// [`HOARDING_BRAND_RUN_M`] stretch so the boards read as sponsor runs
/// rather than a lottery.
///
/// The kit has carried `hoarding_3m` and `hoarding_6m` and eight brands
/// since the board kind existed, and no pass ever laid one: every circuit
/// raced past bare armco. Hung on the laid rails rather than laid from
/// the road, so a hoarding is exactly where the rail is — it shares the
/// rail's station and offset and sits [`HOARDING_BEHIND_RAIL_M`] behind
/// its face — and never on a Tecpro block or a tyre wall, which absorb a
/// car and carry no boards.
fn lay_hoardings(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    corners: &[BrakingCorner],
    props: &[Prop],
    street: bool,
) -> Vec<Prop> {
    let total = path.total_length_m();
    let closed = path.is_closed();
    // A street circuit sells every metre of its barrier: a board behind
    // every Tecpro run, one brand per short stretch.
    let brand_run = if street {
        STREET_BRAND_RUN_M
    } else {
        HOARDING_BRAND_RUN_M
    };
    let mut last_board: [f32; 2] = [f32::NEG_INFINITY; 2];
    let along = |from: f32, to: f32, station: f32| -> bool {
        let d = station - from;
        let d = if closed { d.rem_euclid(total) } else { d };
        (0.0..=to - from).contains(&d)
    };
    let sold = |station: f32, side: Side, fence: bool| -> bool {
        if fence {
            return true;
        }
        if along(
            total - HOARDING_BEFORE_LINE_M,
            total + HOARDING_AFTER_LINE_M,
            station,
        ) {
            return true;
        }
        corners.iter().any(|c| {
            c.outside() == side
                && along(
                    c.entry_m() - HOARDING_BRAKING_M,
                    c.entry_m() + HOARDING_PAST_ENTRY_M,
                    station,
                )
        })
    };

    // A fence means people behind it, but a campsite or a farm track's
    // worth of people is not a crowd; the space in front of a grandstand
    // is what sells.
    let stands: Vec<Slab> = props
        .iter()
        .filter(|p| p.kind == PropKind::Grandstand)
        .map(|p| Slab::of(path, p))
        .collect();
    let mut out = Vec::new();
    for rail in props.iter().filter(|p| p.kind == PropKind::Barrier) {
        let carries = matches!(
            rail.asset.as_str(),
            "armco_4m"
                | "armco_4m_fence"
                | "concrete_4m_rail"
                | "vangrail_4m"
                | "vangrail_4m_triple"
                | "vangrail_4m_fence"
        ) || (street && rail.asset == "tecpro_2m");
        if !carries {
            continue;
        }
        let fence = stands
            .iter()
            .any(|s| s.gap(rail.x, rail.y) <= HOARDING_STAND_RANGE_M);
        let Some((station, lat, _)) = terrain.nearest_track_point(rail.x, rail.y, NEAR_LEG_M)
        else {
            continue;
        };
        let side = if lat >= 0.0 { Side::Left } else { Side::Right };
        if !street && !sold(station, side, fence) {
            continue;
        }
        // Boards are 3 m wide, Tecpro blocks 2 m: one board per 3 m of rail.
        if street {
            let slot = matches!(side, Side::Left) as usize;
            if station >= last_board[slot] && station - last_board[slot] < HOARDING_MODULE_M {
                continue;
            }
            last_board[slot] = station;
        }
        // Behind the rail: along the rail's own normal, away from the road.
        let (sin, cos) = rail.yaw_rad.sin_cos();
        let away = signed(side, 1.0);
        let behind = HOARDING_BEHIND_RAIL_M + 0.15;
        let (x, y) = (rail.x - sin * away * behind, rail.y + cos * away * behind);
        let sample = path.sample_at(station);
        let seat_lat = lat + away * behind;
        let stretch = (station / brand_run).floor() as u64;
        let pick = hash01(&[stretch, matches!(side, Side::Left) as u64], 0x4041);
        let brand = crate::dress::KIT_BRANDS[(pick * crate::dress::KIT_BRANDS.len() as f32)
            as usize
            % crate::dress::KIT_BRANDS.len()];
        out.push(Prop {
            id: 0,
            kind: PropKind::Board,
            asset: "hoarding_3m".to_string(),
            x,
            y,
            z: seat_z(terrain, &sample, seat_lat, x, y),
            yaw_rad: rail.yaw_rad,
            pitch_rad: 0.0,
            scale: 1.0,
            text: Some(brand.to_string()),
            length_m: None,
            source: None,
        });
    }
    out
}

/// Keep `original` (ids and all) when `fresh` reproduces it within the
/// placement tolerances — the signal that a groomed scene needs no
/// rewrite — otherwise hand out ids for `fresh` and flag the rebuild.
fn adopt(
    pass: &str,
    scene: &mut AtsScene,
    original: Vec<Prop>,
    fresh: Vec<Prop>,
    rebuilt: &mut bool,
) -> Vec<Prop> {
    let stamp = |mut prop: Prop| {
        prop.source = Some(pass.to_string());
        prop
    };
    if props_match(&original, &fresh) {
        // Kept as they were, bar the stamp a scene from before it lacks.
        original.into_iter().map(stamp).collect()
    } else {
        *rebuilt = true;
        fresh
            .into_iter()
            .map(|prop| {
                stamp(Prop {
                    id: scene.alloc_id(),
                    ..prop
                })
            })
            .collect()
    }
}

/// Whether freshly laid props already match the existing ones, ids aside.
fn props_match(old: &[Prop], new: &[Prop]) -> bool {
    if old.len() != new.len() {
        return false;
    }
    let key = |p: &Prop| (p.x, p.y);
    let mut old_sorted: Vec<&Prop> = old.iter().collect();
    let mut new_sorted: Vec<&Prop> = new.iter().collect();
    old_sorted.sort_by(|a, b| key(a).partial_cmp(&key(b)).expect("finite prop positions"));
    new_sorted.sort_by(|a, b| key(a).partial_cmp(&key(b)).expect("finite prop positions"));
    old_sorted.iter().zip(&new_sorted).all(|(a, b)| {
        (a.x - b.x).abs() < MIN_MOVE_M
            && (a.y - b.y).abs() < MIN_MOVE_M
            && (a.z - b.z).abs() < MIN_MOVE_M
            && yaw_distance(a.yaw_rad, b.yaw_rad) < MIN_YAW_RAD
            && (a.pitch_rad - b.pitch_rad).abs() < MIN_YAW_RAD
            && a.scale == b.scale
            && a.kind == b.kind
            && a.asset == b.asset
            && a.text == b.text
    })
}

// ---- Corner analysis and distance boards ---------------------------------

/// A stretch of the course bending at or beyond [`CORNER_KAPPA`], after
/// nearby runs have been merged into one complex. `end_m` may exceed the
/// lap length when the run wraps through start/finish.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CornerRun {
    pub start_m: f32,
    pub end_m: f32,
    /// Signed curvature at the entry station (positive turns left).
    pub entry_kappa: f32,
    /// Largest unsigned curvature anywhere in the run.
    pub peak_kappa: f32,
}

impl CornerRun {
    fn covers(&self, path: &CenterlinePath, station_m: f32) -> bool {
        let len = self.end_m - self.start_m;
        let along = if path.is_closed() {
            (station_m - self.start_m).rem_euclid(path.total_length_m())
        } else {
            station_m - self.start_m
        };
        (0.0..=len).contains(&along)
    }
}

/// A corner the driver has to brake for, with the stations of its boards.
#[derive(Debug, Clone, PartialEq)]
pub struct BrakingCorner {
    pub run: CornerRun,
    /// Cornering speed the model allows at the run's tightest point, m/s.
    pub corner_speed_mps: f32,
    /// Board asset key and station, for every board that could be placed.
    pub boards: Vec<(&'static str, f32)>,
}

impl BrakingCorner {
    pub fn entry_m(&self) -> f32 {
        self.run.start_m
    }

    /// The side of the road the boards stand on: the outside of the bend.
    pub fn outside(&self) -> Side {
        if self.run.entry_kappa > 0.0 {
            Side::Right
        } else {
            Side::Left
        }
    }
}

/// Every corner run on the course, in station order: a sweep at
/// [`CORNER_SWEEP_M`] over the curvature, contiguous over-threshold
/// stations grouped, runs within [`CORNER_MERGE_GAP_M`] merged (wrapping
/// through start/finish on closed loops).
pub fn corner_runs(path: &CenterlinePath) -> Vec<CornerRun> {
    let total = path.total_length_m();
    let steps = (total / CORNER_SWEEP_M).floor().max(1.0) as usize;
    let kappa: Vec<f32> = (0..steps)
        .map(|i| curvature_at(path, i as f32 * CORNER_SWEEP_M))
        .collect();

    let mut runs: Vec<CornerRun> = Vec::new();
    let mut i = 0;
    while i < steps {
        if kappa[i].abs() < CORNER_KAPPA {
            i += 1;
            continue;
        }
        let start = i;
        let mut peak = 0.0f32;
        while i < steps && kappa[i].abs() >= CORNER_KAPPA {
            peak = peak.max(kappa[i].abs());
            i += 1;
        }
        runs.push(CornerRun {
            start_m: start as f32 * CORNER_SWEEP_M,
            end_m: (i - 1) as f32 * CORNER_SWEEP_M,
            entry_kappa: kappa[start],
            peak_kappa: peak,
        });
    }

    // Fuse neighbours into complexes.
    let mut merged: Vec<CornerRun> = Vec::new();
    for run in runs {
        match merged.last_mut() {
            Some(prev) if run.start_m - prev.end_m < CORNER_MERGE_GAP_M => {
                prev.end_m = run.end_m;
                prev.peak_kappa = prev.peak_kappa.max(run.peak_kappa);
            }
            _ => merged.push(run),
        }
    }
    // …and across start/finish: the last run continues into the first.
    if path.is_closed() && merged.len() >= 2 {
        let first = merged[0];
        let last = merged.last().unwrap();
        if first.start_m + total - last.end_m < CORNER_MERGE_GAP_M {
            let last = merged.last_mut().unwrap();
            last.end_m = first.end_m + total;
            last.peak_kappa = last.peak_kappa.max(first.peak_kappa);
            merged.remove(0);
        }
    }
    merged
}

/// The corners that get distance boards: a clean [`BOARD_APPROACH_M`]
/// (nothing tighter than [`BOARD_APPROACH_KAPPA`]) before the entry and a tightest point slower than
/// [`BOARD_MAX_CORNER_SPEED_MPS`] under the `v = sqrt(a_lat / kappa)`
/// model. Board stations that would land inside another corner run are
/// left out.
pub fn braking_corners(path: &CenterlinePath) -> Vec<BrakingCorner> {
    let runs = corner_runs(path);
    let total = path.total_length_m();
    let station = |s: f32| {
        if path.is_closed() {
            Some(s.rem_euclid(total))
        } else {
            (s >= 0.0).then_some(s)
        }
    };

    runs.iter()
        .filter_map(|run| {
            let approach_steps = (BOARD_APPROACH_M / CORNER_SWEEP_M) as i32;
            let clean_approach = (1..=approach_steps).all(|i| {
                match station(run.start_m - i as f32 * CORNER_SWEEP_M) {
                    Some(s) => curvature_at(path, s).abs() < BOARD_APPROACH_KAPPA,
                    None => false,
                }
            });
            if !clean_approach {
                return None;
            }
            let corner_speed_mps = (BOARD_A_LAT / run.peak_kappa).sqrt();
            if corner_speed_mps > BOARD_MAX_CORNER_SPEED_MPS {
                return None;
            }
            let boards = BOARDS
                .iter()
                .filter_map(|(distance, asset, _)| {
                    let s = station(run.start_m - distance)?;
                    (!runs.iter().any(|other| other.covers(path, s))).then_some((*asset, s))
                })
                .collect();
            Some(BrakingCorner {
                run: *run,
                corner_speed_mps,
                boards,
            })
        })
        .collect()
}

/// Lay the 200/100/50 boards of every braking corner on the outside of the
/// bend, [`BOARD_LATERAL_M`] beyond the road edge, facing along the course
/// (the board's local +X is the travel direction; the Unreal side puts the
/// readable face on −X so an approaching driver reads it). A board that
/// would overlap the pit lane or any prop already placed is skipped.
fn lay_distance_boards(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    corners: &[BrakingCorner],
    lane: Option<&CenterlinePath>,
    others: &[Prop],
) -> Vec<Prop> {
    let radius = prop_radius(PropKind::Sign);
    let slabs: Vec<Slab> = others.iter().map(|p| Slab::of(path, p)).collect();
    let mut boards = Vec::new();
    for corner in corners {
        let side = corner.outside();
        for (asset, station) in &corner.boards {
            let sample = path.sample_at(*station);
            let lat = signed(side, side_half_width(&sample, side) + BOARD_LATERAL_M);
            let pos = offset_point(&sample, lat);
            if lane
                .is_some_and(|lane| lane_edge_gap(lane, pos.0, pos.1) < PROP_CLEARANCE_M + radius)
            {
                continue;
            }
            if slabs
                .iter()
                .map(|p| p.gap(pos.0, pos.1))
                .chain(boards.iter().map(|p| footprint_gap(path, p, pos.0, pos.1)))
                .any(|gap| gap < radius + BOARD_PROP_CLEAR_M)
            {
                continue;
            }
            let text = BOARDS
                .iter()
                .find(|(_, a, _)| a == asset)
                .map(|(_, _, text)| text.to_string());
            boards.push(Prop {
                id: 0,
                kind: PropKind::Sign,
                asset: asset.to_string(),
                x: pos.0,
                y: pos.1,
                z: seat_z(terrain, &sample, lat, pos.0, pos.1),
                yaw_rad: sample.heading_rad,
                pitch_rad: 0.0,
                scale: 1.0,
                text,
                length_m: None,
                source: None,
            });
        }
    }
    boards
}

// ---- German roadside signs (the Nordschleife) ------------------------------

/// Every sign the German pass lays. It owns them by asset, like the
/// distance boards it stands in for.
pub const GERMAN_SIGN_ASSETS: [&str; 11] = [
    "chevron_left",
    "chevron_right",
    "km_marker",
    "de_curve_left",
    "de_curve_right",
    "de_danger",
    "de_overtake_left",
    "de_descent",
    "de_climb",
    "de_double_curve_left",
    "de_double_curve_right",
];
/// A corner tighter than this (peak radius, metres) gets red-white
/// chevron boards round its outside.
const CHEVRON_RADIUS_M: f32 = 160.0;
/// Chevrons go where the curvature is within this share of the corner's
/// peak, one every [`CHEVRON_STEP_M`], at most [`CHEVRON_MAX`] a corner.
const CHEVRON_CORE_SHARE: f32 = 0.6;
const CHEVRON_STEP_M: f32 = 15.0;
const CHEVRON_MAX: usize = 6;
/// Bend warning (Zeichen 103/105) this far before a corner tighter than
/// [`WARNING_RADIUS_M`]; the danger sign (Zeichen 101) before the
/// tightest, further back so the two do not share a post.
const WARNING_RADIUS_M: f32 = 90.0;
const WARNING_BEFORE_M: f32 = 130.0;
const DANGER_RADIUS_M: f32 = 40.0;
const DANGER_BEFORE_M: f32 = 230.0;
/// A kilometre board every kilometre, an "overtake on the left" board
/// every few.
const KM_STEP_M: f32 = 1000.0;
const OVERTAKE_FIRST_M: f32 = 1500.0;
const OVERTAKE_EVERY_M: f32 = 3000.0;
/// How far past the barrier minimum a sign is first put; the board snap
/// then stands it just behind the nearest rail.
const SIGN_PAST_BARRIER_M: f32 = 0.8;
/// A bend whose core turns both ways, each way tighter than this radius,
/// gets the double-bend sign (Zeichen 105) in place of the single one.
const DOUBLE_CURVE_RADIUS_M: f32 = 130.0;
/// A hill steeper than this (over [`GRADE_CHORD_M`] of road) for at least
/// [`GRADE_MIN_RUN_M`] gets its gradient sign (Zeichen 108 / 110, the
/// steepest grade on its plate) [`GRADE_BEFORE_M`] before it; hills of one
/// sense less than [`GRADE_MERGE_M`] apart are one hill.
const GRADE_SIGN_MIN: f32 = 0.08;
const GRADE_CHORD_M: f32 = 100.0;
const GRADE_STEP_M: f32 = 10.0;
const GRADE_MIN_RUN_M: f32 = 120.0;
const GRADE_MERGE_M: f32 = 150.0;
const GRADE_BEFORE_M: f32 = 60.0;
/// The plates the kit has (`grade5` .. `grade25`).
const GRADE_PLATES: std::ops::RangeInclusive<i32> = 5..=25;

/// The Nordschleife's roadside signs in place of braking boards:
/// chevrons round the outside of every tight corner (pointing the way it
/// turns), a bend warning and, before the tightest, a danger sign on the
/// right; a kilometre board every kilometre and the Touristenfahrten
/// overtaking board every three, also on the right. All of them face up
/// the course (the importer turns these `board` signs to the oncoming
/// driver) and stand behind the rail once `snap_boards_to_barriers` has
/// run.
fn lay_german_signs(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    lane: Option<&CenterlinePath>,
    others: &[Prop],
    style: &CircuitStyle,
) -> Vec<Prop> {
    let total = path.total_length_m();
    let radius = prop_radius(PropKind::Board);
    // A spectator bank is a low mound behind the sign's line: the sign
    // stands in front of it.
    let slabs: Vec<Slab> = others
        .iter()
        .filter(|p| {
            !matches!(
                p.kind,
                PropKind::Barrier | PropKind::TireWall | PropKind::Tree
            ) && p.asset != "spectator_bank_10m"
        })
        .map(|p| Slab::of(path, p))
        .collect();
    let rails: Vec<(f32, f32)> = others
        .iter()
        .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
        .map(|p| (p.x, p.y))
        .collect();
    let mut out: Vec<Prop> = Vec::new();
    let place =
        |out: &mut Vec<Prop>, asset: &str, station: f32, side: Side, text: Option<String>| {
            let station = station.rem_euclid(total);
            let sample = path.sample_at(station);
            let corner = tightest_radius(path, station) < barriers::STRAIGHT_RADIUS_M;
            let past = if corner {
                style.corner_barrier_min_m
            } else {
                style.straight_barrier_min_m
            } + SIGN_PAST_BARRIER_M;
            let mut lat = signed(side, side_half_width(&sample, side) + past);
            let mut pos = offset_point(&sample, lat);
            // Just behind the nearest rail on its side, where there is one.
            if let Some((rx, ry)) = rails
                .iter()
                .copied()
                .filter(|(rx, ry)| (rx - pos.0).hypot(ry - pos.1) <= BOARD_SNAP_RANGE_M)
                .min_by(|a, b| {
                    (a.0 - pos.0)
                        .hypot(a.1 - pos.1)
                        .total_cmp(&(b.0 - pos.0).hypot(b.1 - pos.1))
                })
            {
                let (_, rail_lat, _) = nearest_cross_section(path, rx, ry);
                if rail_lat.signum() == lat.signum() {
                    lat = rail_lat + BOARD_BEHIND_BARRIER_M.copysign(rail_lat);
                    pos = offset_point(&sample, lat);
                }
            }
            // Where the course folds back, a sign for one leg must not stand
            // on the other.
            let (ns, nlat, _) = nearest_cross_section(path, pos.0, pos.1);
            if nlat.abs() < half_width_on(&ns, nlat) + 1.0 {
                return;
            }
            if lane
                .is_some_and(|lane| lane_edge_gap(lane, pos.0, pos.1) < PROP_CLEARANCE_M + radius)
            {
                return;
            }
            if slabs
                .iter()
                .any(|p| p.gap(pos.0, pos.1) < radius + BOARD_PROP_CLEAR_M)
                || out
                    .iter()
                    .any(|p| (p.x - pos.0).hypot(p.y - pos.1) < 2.0 * radius + 0.5)
            {
                return;
            }
            out.push(Prop {
                id: 0,
                kind: PropKind::Board,
                asset: asset.to_string(),
                x: pos.0,
                y: pos.1,
                z: seat_z(terrain, &sample, lat, pos.0, pos.1),
                yaw_rad: sample.heading_rad,
                pitch_rad: 0.0,
                scale: 1.0,
                text,
                length_m: None,
                source: None,
            });
        };

    for run in corner_runs(path) {
        if run.peak_kappa < 1.0 / CHEVRON_RADIUS_M {
            continue;
        }
        // The core of the corner: where it turns hardest.
        let steps = ((run.end_m - run.start_m) / 5.0).ceil().max(1.0) as usize;
        let core: Vec<f32> = (0..=steps)
            .map(|i| run.start_m + (run.end_m - run.start_m) * i as f32 / steps as f32)
            .filter(|&s| curvature_at(path, s).abs() >= CHEVRON_CORE_SHARE * run.peak_kappa)
            .collect();
        if let (Some(&first), Some(&last)) = (core.first(), core.last()) {
            let n = (((last - first) / CHEVRON_STEP_M).floor() as usize + 1).clamp(1, CHEVRON_MAX);
            for i in 0..n {
                let s = if n == 1 {
                    (first + last) / 2.0
                } else {
                    first + (last - first) * i as f32 / (n - 1) as f32
                };
                let (asset, outside) = if curvature_at(path, s) > 0.0 {
                    ("chevron_left", Side::Right)
                } else {
                    ("chevron_right", Side::Left)
                };
                place(&mut out, asset, s, outside, None);
            }
        }
        let peak_radius = 1.0 / run.peak_kappa;
        if peak_radius < WARNING_RADIUS_M {
            // A complex that turns hard both ways is a double bend, named
            // by the way it turns first.
            let first_hard = (0..=steps)
                .map(|i| {
                    curvature_at(
                        path,
                        run.start_m + (run.end_m - run.start_m) * i as f32 / steps as f32,
                    )
                })
                .filter(|k| k.abs() >= 1.0 / DOUBLE_CURVE_RADIUS_M)
                .fold((None, false), |(first, both), k| match first {
                    None => (Some(k.signum()), false),
                    Some(f) => (Some(f), both || k.signum() != f),
                });
            let asset = match first_hard {
                (Some(f), true) if f > 0.0 => "de_double_curve_left",
                (Some(_), true) => "de_double_curve_right",
                _ if run.entry_kappa > 0.0 => "de_curve_left",
                _ => "de_curve_right",
            };
            place(
                &mut out,
                asset,
                run.start_m - WARNING_BEFORE_M,
                Side::Right,
                None,
            );
        }
        if peak_radius < DANGER_RADIUS_M {
            place(
                &mut out,
                "de_danger",
                run.start_m - DANGER_BEFORE_M,
                Side::Right,
                None,
            );
        }
    }
    let km = (total / KM_STEP_M).floor() as usize;
    for k in 1..=km {
        place(
            &mut out,
            "km_marker",
            k as f32 * KM_STEP_M,
            Side::Right,
            Some(format!("km{k}")),
        );
    }
    let mut s = OVERTAKE_FIRST_M;
    while s < total - OVERTAKE_FIRST_M / 2.0 {
        place(&mut out, "de_overtake_left", s, Side::Right, None);
        s += OVERTAKE_EVERY_M;
    }
    for hill in grade_runs(path) {
        let asset = if hill.grade < 0.0 {
            "de_descent"
        } else {
            "de_climb"
        };
        let percent = (hill.grade.abs() * 100.0).round() as i32;
        let percent = percent.clamp(*GRADE_PLATES.start(), *GRADE_PLATES.end());
        place(
            &mut out,
            asset,
            hill.start_m - GRADE_BEFORE_M,
            Side::Right,
            Some(format!("grade{percent}")),
        );
    }
    out
}

/// One hill: where it starts and ends along the lap and its steepest
/// grade over [`GRADE_CHORD_M`] (negative going down).
#[derive(Debug, Clone, Copy, PartialEq)]
struct GradeRun {
    start_m: f32,
    end_m: f32,
    grade: f32,
}

/// The hills steep enough for a sign, from the centerline's own heights.
fn grade_runs(path: &CenterlinePath) -> Vec<GradeRun> {
    let total = path.total_length_m();
    let steps = (total / GRADE_STEP_M).floor().max(1.0) as usize;
    let z = |s: f32| path.sample_at(s.rem_euclid(total)).pos.2;
    let grade = |s: f32| (z(s + GRADE_CHORD_M / 2.0) - z(s - GRADE_CHORD_M / 2.0)) / GRADE_CHORD_M;
    let mut runs: Vec<GradeRun> = Vec::new();
    let mut open: Option<GradeRun> = None;
    for i in 0..=steps {
        let s = i as f32 * GRADE_STEP_M;
        let g = if i < steps { grade(s) } else { 0.0 };
        let steep = g.abs() >= GRADE_SIGN_MIN;
        match open.as_mut() {
            Some(run) if steep && run.grade.signum() == g.signum() => {
                run.end_m = s;
                if g.abs() > run.grade.abs() {
                    run.grade = g;
                }
            }
            _ => {
                if let Some(run) = open.take() {
                    runs.push(run);
                }
                if steep {
                    open = Some(GradeRun {
                        start_m: s,
                        end_m: s,
                        grade: g,
                    });
                }
            }
        }
    }
    let mut merged: Vec<GradeRun> = Vec::new();
    for run in runs {
        match merged.last_mut() {
            Some(prev)
                if prev.grade.signum() == run.grade.signum()
                    && run.start_m - prev.end_m < GRADE_MERGE_M =>
            {
                prev.end_m = run.end_m;
                if run.grade.abs() > prev.grade.abs() {
                    prev.grade = run.grade;
                }
            }
            _ => merged.push(run),
        }
    }
    merged.retain(|run| run.end_m - run.start_m >= GRADE_MIN_RUN_M);
    merged
}

// ---- Graffiti on the rails ----------------------------------------------------

/// The tags the crowd paints on the guard rail (`board/rail_tag_*`). The
/// rail pass owns them by asset.
pub const RAIL_TAG_ASSETS: [&str; 6] = [
    "rail_tag_kalle",
    "rail_tag_eifel",
    "rail_tag_vollgas",
    "rail_tag_hup",
    "rail_tag_moppel",
    "rail_tag_hearts",
];
/// The rail modules a tag fits (the double rail: beams at 0.40 and 0.85 m).
const RAIL_TAGGED_RAILS: [&str; 2] = ["vangrail_4m", "vangrail_4m_fence"];
/// A rail module within this of a stretch of road graffiti is in the
/// crowd's reach, and this share of those get a tag.
const RAIL_TAG_REACH_M: f32 = 40.0;
const RAIL_TAG_SHARE: f32 = 0.15;

fn owned_by_rail_tag_pass(prop: &Prop) -> bool {
    prop.kind == PropKind::Board && RAIL_TAG_ASSETS.contains(&prop.asset.as_str())
}

/// A deterministic value in 0..1 from a position (no RNG near the pass).
fn position_roll(x: f32, y: f32, salt: u32) -> f32 {
    let mut h = (x * 100.0).round() as i32 as u32;
    h = h.wrapping_mul(2_654_435_761) ^ ((y * 100.0).round() as i32 as u32);
    h = h.wrapping_mul(2_246_822_519) ^ salt.wrapping_mul(0x9E37_79B9);
    h ^= h >> 15;
    h = h.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 13;
    (h % 10_000) as f32 / 10_000.0
}

/// Tags on the double rail where the crowd paints the road: a share of
/// the modules within [`RAIL_TAG_REACH_M`] of the scene's road graffiti
/// (the `graffiti/` decals but the skid marks), each on its module's own
/// pivot and yaw so it wraps the beams.
fn lay_rail_tags(path: &CenterlinePath, props: &[Prop], decals: &[crate::ats::Decal]) -> Vec<Prop> {
    let total = path.total_length_m();
    let spans: Vec<(f32, f32)> = decals
        .iter()
        .filter(|d| d.image.starts_with("graffiti/") && !d.image.starts_with("graffiti/skid_"))
        .map(|d| {
            (
                d.start_m - RAIL_TAG_REACH_M,
                d.length_m + 2.0 * RAIL_TAG_REACH_M,
            )
        })
        .collect();
    if spans.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for rail in props
        .iter()
        .filter(|p| p.kind == PropKind::Barrier && RAIL_TAGGED_RAILS.contains(&p.asset.as_str()))
    {
        let (sample, _, along) = nearest_cross_section(path, rail.x, rail.y);
        let station = sample.station_m + along;
        let near = spans
            .iter()
            .any(|(from, len)| (station - from).rem_euclid(total) <= *len);
        if !near || position_roll(rail.x, rail.y, 61) >= RAIL_TAG_SHARE {
            continue;
        }
        let pick = (position_roll(rail.x, rail.y, 62) * RAIL_TAG_ASSETS.len() as f32) as usize;
        out.push(Prop {
            id: 0,
            kind: PropKind::Board,
            asset: RAIL_TAG_ASSETS[pick % RAIL_TAG_ASSETS.len()].to_string(),
            text: None,
            length_m: None,
            ..rail.clone()
        });
    }
    out
}

// ---- Armco on straights ---------------------------------------------------

/// The station span of the pit lane along the course and which side it
/// lies on, so the barrier pass can leave that whole stretch of that side
/// alone.
struct LaneSpan {
    side: Side,
    start_m: f32,
    len_m: f32,
}

impl LaneSpan {
    fn of(path: &CenterlinePath, lane: &CenterlinePath) -> Self {
        let samples = lane.samples();
        let first = samples.first().expect("lane has samples");
        let last = samples.last().expect("lane has samples");
        let mid = samples[samples.len() / 2];
        let (s0, _, a0) = nearest_cross_section(path, first.pos.0, first.pos.1);
        let (s1, _, a1) = nearest_cross_section(path, last.pos.0, last.pos.1);
        let (_, mid_lat, _) = nearest_cross_section(path, mid.pos.0, mid.pos.1);
        let start_m = s0.station_m + a0;
        let end_m = s1.station_m + a1;
        let len_m = if path.is_closed() {
            (end_m - start_m).rem_euclid(path.total_length_m())
        } else {
            (end_m - start_m).max(0.0)
        };
        LaneSpan {
            side: if mid_lat >= 0.0 {
                Side::Left
            } else {
                Side::Right
            },
            start_m,
            len_m,
        }
    }

    fn covers(&self, path: &CenterlinePath, side: Side, station_m: f32) -> bool {
        if side != self.side {
            return false;
        }
        let from = self.start_m - BARRIER_PIT_MARGIN_M;
        let along = if path.is_closed() {
            (station_m - from).rem_euclid(path.total_length_m())
        } else {
            station_m - from
        };
        (0.0..=self.len_m + 2.0 * BARRIER_PIT_MARGIN_M).contains(&along)
    }
}

// ---- The barrier line -----------------------------------------------------

// Closest a corner's and a straight's barrier stand to the road edge are
// the circuit's (`CircuitStyle::corner_barrier_min_m` /
// `straight_barrier_min_m`): 14 m and 7 m by default. The corner figure is
// below the Tecpro decision's `SHORT_RUNOFF_M` on purpose, so a tight
// corner with nothing authored still reads as short of room and gets an
// absorbing barrier; the straight one is where the old armco pass put it,
// which the AI was always comfortable beside. The Nordschleife's rails
// stand 3-4.5 m off its road, as they really do.

/// How fast the barrier line may move toward or away from the road, in
/// metres of lateral per metre of course. A straight's 7 m rail funnels
/// out to a corner's 14 m over 28 m rather than stepping, and the modules
/// laid along the line stay end to end: the physics joins two ends only
/// when they sit within a metre and 35° of each other, and a 0.25 grade
/// meeting its mirror image at a kink turns the line through 28°.
const BARRIER_GRADE: f32 = 0.25;
/// The barrier line is sampled at this station step, metres.
const BARRIER_LINE_STEP_M: f32 = 1.0;
/// Closest the line in front of a grandstand comes to the road edge: a
/// stand hard against the road gets a wall at the verge, not no wall.
const STAND_FRONT_BARRIER_MIN_M: f32 = 2.0;
/// Gap kept between a barrier and the front of the stand behind it.
const STAND_FRONT_GAP_M: f32 = 1.5;
/// How far out from the road edge a stand is looked for.
const STAND_PROBE_MAX_M: f32 = 40.0;
/// Where the pit lane runs beside the track the barrier goes behind the
/// lane, this far past its far edge.
const BEHIND_LANE_M: f32 = 2.0;
/// A run this short is not worth a module.
const MIN_RUN_M: f32 = 2.0;
/// A barrier stands at least this far off the verge of any *other* leg of
/// the course it comes near.
const OTHER_LEG_CLEAR_M: f32 = 2.5;
/// A cross-section this far along the course from the one a point was
/// laid out from is another leg, not the same bend seen twice.
const OTHER_LEG_STATION_M: f32 = 60.0;
/// How far a barrier point looks for the nearest leg of the course.
const NEAR_LEG_M: f32 = 60.0;
/// Ground this much above the lower road beside an underpass is the
/// embankment its abutment wall holds up; the wall stands there, not a
/// barrier.
const UNDERPASS_STEP_M: f32 = 1.5;

/// Lay the whole barrier line, deciding what each 4 m cell gets.
///
/// This replaced two passes that between them never made a decision. One
/// hard-coded `armco_generic` along the straights; the other re-laid
/// corner walls by copying whichever asset the old procedural enrichment
/// had left within 40 m, which meant a corner with no legacy prop near it
/// got no barrier at all and every corner that did got the same tyre
/// wall. Walking every cell instead makes the coverage complete by
/// construction, and [`crate::barriers::decide`] gives each cell a kind
/// on the evidence: the circuit's own mapped barriers where the dossier
/// has them, and the shape of the road and its run-off everywhere else.
///
/// The line itself is laid as a **polyline**, not as one lateral per
/// cell. The first version chose a lateral offset per 4 m cell and put a
/// module at each cell's centre at that offset; wherever the offset
/// changed — 7 m to 14 m sixty metres before every corner, 7 m to 24 m
/// where authored run-off began — the neighbouring modules sat metres
/// apart sideways, and on the outside of a tight bend modules spaced 4 m
/// along the centerline stood 4·(R+L)/R apart on the line. Both are
/// exactly the gaps a car finds, and the physics joins ends only within
/// 4.5 m. So the offset is first smoothed along the lap
/// ([`BARRIER_GRADE`]), then the line is sampled every metre and the
/// modules are laid **end to end along it** by arc length, each yawed to
/// the line. The ends meet whatever the road does.
///
/// A grandstand used to swallow the barrier in front of it: the stand's
/// front stands 3 m from the road, the line 7–14 m out landed inside the
/// seating and was dropped, and most stands at Melbourne and Zandvoort
/// had nothing between them and the track. The line now funnels in to
/// [`STAND_FRONT_GAP_M`] before a stand's front instead. And where the
/// pit lane runs beside the track, the line goes behind the lane rather
/// than leaving the whole stretch open: the bake's pit walls cover the
/// box span, this covers the tapers and the far side.
///
/// Returns the run split by prop kind, because the two are adopted
/// separately: tyres and Tecpro are laid as [`PropKind::TireWall`] (the
/// exporter bakes either as an absorbing wall) and everything else as
/// [`PropKind::Barrier`].
fn lay_all_barriers(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    surfaces: &[crate::ats::Surface],
    lane: Option<&CenterlinePath>,
    layout: Option<&Layout>,
    others: &[Prop],
    style: &CircuitStyle,
) -> (Vec<Prop>, Vec<Prop>) {
    let lane_span = lane.map(|l| LaneSpan::of(path, l));
    let total = path.total_length_m();
    let stations = (total / BARRIER_LINE_STEP_M).floor().max(1.0) as usize;
    let closed = path.is_closed();
    let mapped: Vec<(&crate::layout::Line, barriers::MappedKind)> = layout
        .map(|l| {
            l.barriers
                .iter()
                .filter_map(|line| {
                    barriers::MappedKind::from_dossier(&line.kind).map(|kind| (line, kind))
                })
                .collect()
        })
        .unwrap_or_default();

    // Whether a barrier piece may stand at a point. Every piece is tested,
    // not just the station it belongs to: a Tecpro block sits up to a
    // metre from its station and an end cap a metre past the run, and at
    // Albert Park's pit entry exactly those pieces — caps that closed a
    // run *because* the next cell was the pit lane's — stood in the mouth
    // of the lane where cars run wide at the last corner.
    let slabs: Vec<Slab> = others.iter().map(|p| Slab::of(path, p)).collect();
    let stands: Vec<Slab> = slabs
        .iter()
        .copied()
        .filter(|p| p.kind == PropKind::Grandstand)
        .collect();
    // On a city circuit the wall is the street line and the buildings stand
    // right behind it: only a module inside a footprint is dropped.
    let building_clear = if style.city_buildings {
        0.3
    } else {
        BARRIER_CLEAR_M
    };
    let placeable = |x: f32, y: f32, road_z: f32| -> bool {
        if let (Some(lane), Some(span)) = (lane, lane_span.as_ref()) {
            let gap = lane_edge_gap(lane, x, y);
            // Behind the lane — on its far side from the track — the line
            // stands close to it by design; anywhere else it keeps clear
            // of the entry and exit.
            let (_, lane_lat, _) = nearest_cross_section(lane, x, y);
            let behind = signed(span.side, lane_lat) > 0.0;
            if gap < BARRIER_CLEAR_M && !(behind && gap >= BEHIND_LANE_M - 0.5) {
                return false;
            }
        }
        // Clear of every part of the course, not only the one it was laid
        // for: where the circuit folds back near itself, a barrier laid
        // out from one section can land on another. The line is held to
        // the middle of the strip between two legs (below), so here it
        // only has to be off the other leg's verge.
        if terrain
            .nearest_track_point(x, y, NEAR_LEG_M)
            .is_some_and(|(_, lat, half)| lat.abs() - half < OTHER_LEG_CLEAR_M)
        {
            return false;
        }
        // At an underpass the bake writes the abutment walls, but only
        // where the ground actually steps up behind the wall line — near
        // the crossing. The lower road used to get no barrier anywhere
        // within the underpass's reach (250 m either way at Suzuka's
        // crossover), which left the approach open on both sides.
        // Over a public road (`AtsScene::under_roads`) the course's own
        // barrier runs on across the bridge where the bridge carries it
        // (the deck there has no parapets of its own); a line further out
        // stops at the slot.
        let at_underpass =
            terrain
                .wall_relation_with_road(x, y)
                .is_some_and(|(past_wall, lower_z, lower)| {
                    if (road_z - lower_z).abs() <= terrain::OVERHEAD_M {
                        let embanked = terrain.ground_height_at(x, y) - lower_z >= UNDERPASS_STEP_M;
                        past_wall < 0.0 || (past_wall < BARRIER_CLEAR_M && embanked)
                    } else {
                        past_wall < BARRIER_CLEAR_M
                            && !(terrain.is_under_road(lower) && terrain.within_deck_reach(x, y))
                    }
                });
        // In the water only a bridge's own edge takes a wall.
        if terrain.has_water()
            && terrain.in_water(x, y)
            && terrain
                .nearest_track_point(x, y, BRIDGE_DECK_REACH_M + 20.0)
                .is_none_or(|(_, lat, half)| lat.abs() - half > BRIDGE_DECK_REACH_M)
        {
            return false;
        }
        !at_underpass && !barrier_blocked(&slabs, x, y, building_clear)
    };

    let mut walls = Vec::new();
    let mut rails = Vec::new();

    for side in Side::ALL {
        // 1. What offset every station wants, before smoothing: past the
        //    authored run-off as ever, but never closer to the road than a
        //    car can reasonably get.
        //
        //    The old passes laid a wall at a corner only where the 2026-09
        //    enrichment had left a prop, so most corners had nothing to
        //    hit and nobody noticed that `wall_offset` falls back to the
        //    verge — 6 m — wherever a scene authors no run-off. Laying the
        //    line at every corner made that distance real: the AI runs
        //    wide on the outside and cuts the apex on the inside, and at
        //    6 m it found a barrier both ways. The all-circuit AI survey
        //    went from 2 100 to 7 500 car-seconds off the road, and at
        //    Zandvoort from twenty seconds to twenty minutes, most of it
        //    pinned against a rail. Real circuits give a corner run-off
        //    on both sides; so does this.
        let mut want = vec![0.0f32; stations];
        // An upper limit where a stand stands close: the line stops short
        // of its front.
        let mut limit = vec![f32::INFINITY; stations];
        let mut samples: Vec<PathSample> = Vec::with_capacity(stations);
        for (i, want_here) in want.iter_mut().enumerate() {
            let station = i as f32 * BARRIER_LINE_STEP_M;
            let sample = path.sample_at(station);
            let half = side_half_width(&sample, side);
            let radius = tightest_radius(path, station);
            let authored = wall_offset_or(
                path,
                surfaces,
                &sample,
                side,
                VERGE_OFFSET_M.min(style.straight_barrier_min_m),
            );
            let mut offset = if radius < barriers::STRAIGHT_RADIUS_M {
                authored.max(style.corner_barrier_min_m)
            } else {
                authored.max(style.straight_barrier_min_m)
            };
            // Beside the pit lane the line goes behind the lane.
            if let (Some(lane), Some(span)) = (lane, lane_span.as_ref()) {
                if span.covers(path, side, station) {
                    let edge = offset_point(&sample, signed(side, half));
                    let (lane_sample, _, _) = nearest_cross_section(lane, edge.0, edge.1);
                    if let Some((_, lane_lat, _)) = terrain.nearest_track_point(
                        lane_sample.pos.0,
                        lane_sample.pos.1,
                        NEAR_LEG_M,
                    ) {
                        let far = lane_lat.abs() + lane_sample.width_left_m + BEHIND_LANE_M;
                        offset = offset.max(far - half);
                    }
                }
            }
            // Where another leg of the course runs close, the strip
            // between the two is shared: each line stops at the middle of
            // it. The old rule dropped every cell whose point came within
            // 6 m of the other leg, which at Zandvoort's Scheivlak opened
            // 20 m of the outside with the other leg 36 m away.
            {
                let probe = offset_point(&sample, signed(side, half + offset));
                if let Some((near_station, near_lat, near_half)) =
                    terrain.nearest_track_point(probe.0, probe.1, NEAR_LEG_M)
                {
                    let apart = (near_station - station).abs();
                    let apart = if closed {
                        apart.min(total - apart)
                    } else {
                        apart
                    };
                    if apart > OTHER_LEG_STATION_M {
                        let strip = offset + (near_lat.abs() - near_half);
                        limit[i] = limit[i].min((strip / 2.0 - 0.5).max(STAND_FRONT_BARRIER_MIN_M));
                    }
                }
            }
            // A stand in front of which the line would land: come in to
            // its front instead. Probed inward from the wanted offset.
            let blocked_by_stand = |off: f32| {
                let p = offset_point(&sample, signed(side, half + off));
                stands.iter().any(|s| s.gap(p.0, p.1) < STAND_FRONT_GAP_M)
            };
            // Probed outward, not from the wanted offset: the smoothing
            // below can carry the line further out than this station
            // wants, into a stand the wanted offset stood clear of.
            let mut off = STAND_FRONT_BARRIER_MIN_M;
            while off <= STAND_PROBE_MAX_M {
                if blocked_by_stand(off) {
                    limit[i] = (off - 0.5).max(STAND_FRONT_BARRIER_MIN_M);
                    break;
                }
                off += 0.5;
            }
            *want_here = offset;
            samples.push(sample);
        }

        // 2. Smooth: the line may only move at `BARRIER_GRADE`. Widening
        //    ramps outward (a run-off's edge reaches back along the road
        //    before it), the stand limit ramps inward.
        let offset = smooth_offsets(&want, &limit, closed);

        // 3. The line, and where it may stand.
        let mut line: Vec<Option<(f32, f32, f32)>> = Vec::with_capacity(stations);
        for (i, sample) in samples.iter().enumerate() {
            let lat = signed(side, side_half_width(sample, side) + offset[i]);
            let p = offset_point(sample, lat);
            line.push(placeable(p.0, p.1, sample.pos.2).then_some(p));
        }
        // A point that runs backwards along the course (the line folded
        // inside a bend tighter than its offset) is no place to stand.
        for i in 0..stations {
            let next = (i + 1) % stations;
            if !closed && next == 0 {
                break;
            }
            if let (Some(a), Some(b)) = (line[i], line[next]) {
                let (sin_h, cos_h) = samples[i].heading_rad.sin_cos();
                if (b.0 - a.0) * cos_h + (b.1 - a.1) * sin_h <= 0.0 {
                    line[next] = None;
                }
            }
        }

        // 4. What kind each 4 m cell gets.
        let cells = (total / BARRIER_CELL_M).ceil() as usize;
        let kinds: Vec<barriers::BarrierKind> = (0..cells)
            .map(|cell| {
                let center = ((cell as f32 + 0.5) * BARRIER_CELL_M).min(total - 0.01);
                let i = ((center / BARRIER_LINE_STEP_M) as usize).min(stations - 1);
                let sample = &samples[i];
                let lat = signed(side, side_half_width(sample, side) + offset[i]);
                let pos = offset_point(sample, lat);
                // Positive curvature is a left-hand bend, so the outside
                // of it is the right-hand side and the other way about.
                let bend = signed_curvature(path, center);
                let outside_of_bend = match side {
                    Side::Left => bend < 0.0,
                    Side::Right => bend > 0.0,
                };
                barriers::decide(&barriers::Cell {
                    corner_radius_m: tightest_radius(path, center),
                    runoff_m: offset[i],
                    spectators_m: spectator_gap(&slabs, pos.0, pos.1),
                    mapped: nearest_mapped(&mapped, pos.0, pos.1),
                    beside_pit_lane: lane.is_some_and(|lane| {
                        lane_edge_gap(lane, pos.0, pos.1) < barriers::PIT_LANE_WALL_M
                    }),
                    outside_of_bend,
                })
            })
            .collect();
        let kind_at = |station: f32| {
            let cell = ((station.rem_euclid(total) / BARRIER_CELL_M) as usize).min(cells - 1);
            style.rail.barrier(kinds[cell])
        };

        // 5. Walk each run of the line and lay modules end to end.
        let runs = line_runs(&line, closed);
        for run in runs {
            let ring = closed && run.len() == stations;
            let mut pts: Vec<(usize, (f32, f32, f32))> = run
                .iter()
                .map(|&i| (i, line[i].expect("run indices are placeable")))
                .collect();
            if ring {
                // The loop closes on itself: the last segment runs back
                // to the first point.
                pts.push(pts[0]);
            }
            if pts.len() < 2 {
                continue;
            }
            // Cumulative arc length along the run.
            let mut arc = Vec::with_capacity(pts.len());
            let mut acc = 0.0f32;
            arc.push(0.0);
            for w in pts.windows(2) {
                acc += planar_distance(w[0].1, w[1].1);
                arc.push(acc);
            }
            let run_len = acc;
            if run_len < MIN_RUN_M {
                continue;
            }
            // Where along the run an arc length falls: station index and
            // the interpolated point and course there.
            let at_arc = |s: f32| -> (usize, (f32, f32, f32), f32) {
                let s = s.clamp(0.0, run_len);
                let j = match arc.binary_search_by(|a| a.total_cmp(&s)) {
                    Ok(j) => j.min(pts.len() - 2),
                    Err(j) => j.saturating_sub(1).min(pts.len() - 2),
                };
                let seg = (arc[j + 1] - arc[j]).max(1e-3);
                let t = ((s - arc[j]) / seg).clamp(0.0, 1.0);
                let (a, b) = (pts[j].1, pts[j + 1].1);
                let p = (
                    a.0 + (b.0 - a.0) * t,
                    a.1 + (b.1 - a.1) * t,
                    a.2 + (b.2 - a.2) * t,
                );
                let yaw = (b.1 - a.1).atan2(b.0 - a.0);
                let idx = if t < 0.5 { pts[j].0 } else { pts[j + 1].0 };
                (idx, p, yaw)
            };
            let lay = |walls: &mut Vec<Prop>,
                       rails: &mut Vec<Prop>,
                       prop_kind: PropKind,
                       asset: &'static str,
                       idx: usize,
                       p: (f32, f32, f32),
                       yaw: f32,
                       half_m: f32| {
                let sample = &samples[idx];
                // The circuit's own rail (German guard rail at the
                // Nordschleife) in place of the kit's armco.
                let asset = match style.rail {
                    Rail::Armco => asset,
                    rail => rail.asset(asset, tightest_radius(path, sample.station_m)),
                };
                let lat = signed(side, side_half_width(sample, side) + offset[idx]);
                // A module follows the grade between its two ends, so the
                // run on a slope joins end to end instead of stepping.
                let (sin_y, cos_y) = yaw.sin_cos();
                let pitch = if half_m > 0.0 {
                    let end = |k: f32| {
                        let (x, y) = (p.0 + k * half_m * cos_y, p.1 + k * half_m * sin_y);
                        seat_z(terrain, sample, lat, x, y)
                    };
                    (end(1.0) - end(-1.0)).atan2(2.0 * half_m)
                } else {
                    0.0
                };
                let prop = Prop {
                    id: 0,
                    kind: prop_kind,
                    asset: asset.to_string(),
                    x: p.0,
                    y: p.1,
                    z: seat_z(terrain, sample, lat, p.0, p.1),
                    yaw_rad: yaw,
                    pitch_rad: pitch,
                    scale: WALL_SCALE,
                    text: None,
                    length_m: None,
                    source: None,
                };
                match prop_kind {
                    PropKind::TireWall => walls.push(prop),
                    _ => rails.push(prop),
                }
            };

            let mut s = 0.0f32;
            let mut previous: Option<barriers::BarrierKind> = None;
            loop {
                let (idx, _, _) = at_arc(s);
                let kind = kind_at(idx as f32 * BARRIER_LINE_STEP_M);
                let module = kind.module_m();
                let remaining = run_len - s;
                if remaining < module * 0.5 {
                    break;
                }
                // The last module of a run is laid flush with the run's
                // end, overlapping its neighbour a little, so the run
                // reaches all the way rather than stopping short.
                let centre = if remaining < module {
                    run_len - module / 2.0
                } else {
                    s + module / 2.0
                };
                let (idx, p, yaw) = at_arc(centre);
                let (prop_kind, asset) = kind.asset();
                if placeable(p.0, p.1, samples[idx].pos.2) {
                    lay(
                        &mut walls,
                        &mut rails,
                        prop_kind,
                        asset,
                        idx,
                        p,
                        yaw,
                        module / 2.0,
                    );
                }
                // The catch fence behind the wall, outward of the line.
                if let Some((fence_kind, fence_asset, back_m)) = kind.catch_fence() {
                    let (sin_y, cos_y) = yaw.sin_cos();
                    let out = match side {
                        Side::Left => 1.0,
                        Side::Right => -1.0,
                    };
                    let f = (p.0 - out * back_m * sin_y, p.1 + out * back_m * cos_y, p.2);
                    if placeable(f.0, f.1, samples[idx].pos.2) {
                        lay(
                            &mut walls,
                            &mut rails,
                            fence_kind,
                            fence_asset,
                            idx,
                            f,
                            yaw,
                            module / 2.0,
                        );
                    }
                }
                // Two kinds butting together each get the terminal that
                // belongs to them.
                if let Some(prev) = previous {
                    if prev != kind {
                        for (cap_of, at) in [(prev, s + 1.0), (kind, s - 1.0)] {
                            if let Some((cap_kind, cap_asset)) = cap_of.end_cap() {
                                let (idx, p, yaw) = at_arc(at);
                                if placeable(p.0, p.1, samples[idx].pos.2) {
                                    lay(
                                        &mut walls, &mut rails, cap_kind, cap_asset, idx, p, yaw,
                                        0.0,
                                    );
                                }
                            }
                        }
                    }
                }
                previous = Some(kind);
                s += module;
            }

            // Close the ends of an open run: a metre past each end, along
            // the run's own direction.
            if !ring {
                let ends = [
                    (
                        0.0f32,
                        -1.0f32,
                        kind_at(pts[0].0 as f32 * BARRIER_LINE_STEP_M),
                    ),
                    (
                        run_len,
                        1.0,
                        kind_at(pts[pts.len() - 1].0 as f32 * BARRIER_LINE_STEP_M),
                    ),
                ];
                for (at, direction, kind) in ends {
                    let Some((cap_kind, cap_asset)) = kind.end_cap() else {
                        continue;
                    };
                    let (idx, p, yaw) = at_arc(at);
                    let (sin_y, cos_y) = yaw.sin_cos();
                    let cap = (p.0 + direction * cos_y, p.1 + direction * sin_y, p.2);
                    if placeable(cap.0, cap.1, samples[idx].pos.2) {
                        lay(
                            &mut walls, &mut rails, cap_kind, cap_asset, idx, cap, yaw, 0.0,
                        );
                    }
                }
            }
        }
    }
    (walls, rails)
}

/// The barrier line's offset from the road edge at every station, from
/// what each station wants and the most it may have, holding the change
/// to [`BARRIER_GRADE`] per metre of course.
///
/// The wanted offsets are *dilated*: every station reaches at least what
/// any other wants less the grade times the distance, so a run-off's
/// outer edge is reached by a ramp starting before it. The limits are
/// *eroded* the same way, so a stand's front is approached by a ramp
/// too. The result is the smaller of the two, which changes no faster
/// than either.
fn smooth_offsets(want: &[f32], limit: &[f32], closed: bool) -> Vec<f32> {
    let n = want.len();
    if n == 0 {
        return Vec::new();
    }
    let grade = BARRIER_GRADE * BARRIER_LINE_STEP_M;
    // Two sweeps each way (twice, so a closed loop settles across the seam).
    let mut wide = want.to_vec();
    let mut narrow = limit.to_vec();
    let passes = if closed { 2 } else { 1 };
    for _ in 0..passes {
        for i in 1..n {
            wide[i] = wide[i].max(wide[i - 1] - grade);
            narrow[i] = narrow[i].min(narrow[i - 1] + grade);
        }
        if closed {
            wide[0] = wide[0].max(wide[n - 1] - grade);
            narrow[0] = narrow[0].min(narrow[n - 1] + grade);
        }
        for i in (0..n - 1).rev() {
            wide[i] = wide[i].max(wide[i + 1] - grade);
            narrow[i] = narrow[i].min(narrow[i + 1] + grade);
        }
        if closed {
            wide[n - 1] = wide[n - 1].max(wide[0] - grade);
            narrow[n - 1] = narrow[n - 1].min(narrow[0] + grade);
        }
    }
    wide.iter()
        .zip(&narrow)
        .map(|(w, l)| w.min(*l).max(STAND_FRONT_BARRIER_MIN_M))
        .collect()
}

/// Maximal runs of consecutive placeable stations, as index lists. On a
/// closed loop a run may wrap through the seam; a loop with no gap at all
/// is one run of every station.
fn line_runs(line: &[Option<(f32, f32, f32)>], closed: bool) -> Vec<Vec<usize>> {
    let n = line.len();
    let mut runs: Vec<Vec<usize>> = Vec::new();
    if n == 0 {
        return runs;
    }
    // Start scanning just after a gap so no run is split by the seam.
    let start = if closed {
        (0..n)
            .find(|&i| line[i].is_none())
            .map_or(0, |i| (i + 1) % n)
    } else {
        0
    };
    let mut current: Vec<usize> = Vec::new();
    for k in 0..n {
        let i = (start + k) % n;
        if line[i].is_some() {
            current.push(i);
        } else if !current.is_empty() {
            runs.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        runs.push(current);
    }
    runs
}

fn planar_distance(a: (f32, f32, f32), b: (f32, f32, f32)) -> f32 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// Something already standing where a barrier would go.
fn barrier_blocked(slabs: &[Slab], x: f32, y: f32, building_clear: f32) -> bool {
    slabs.iter().any(|p| {
        let clear = match p.kind {
            // A grandstand stands *behind* the barrier that separates it
            // from the road — that is what the barrier is for — so only a
            // rail that would land inside the seating is dropped.
            PropKind::Grandstand => 0.5,
            PropKind::Building | PropKind::Attraction => building_clear,
            PropKind::Pit => BARRIER_CLEAR_M,
            // Nothing else takes a module out of the line. A board stands
            // on the barrier line by design, a bridge's footings are off
            // the verge either side, and a lamp post, a marshal post or a
            // clump of grass in the way is a small thing to have inside
            // the rail — where every dropped module used to be a 4 m hole
            // a car could leave the circuit through.
            _ => return false,
        };
        p.gap(x, y) < clear
    })
}

/// How close the nearest thing with people in or around it is.
fn spectator_gap(slabs: &[Slab], x: f32, y: f32) -> f32 {
    slabs
        .iter()
        .filter(|p| {
            matches!(
                p.kind,
                PropKind::Grandstand | PropKind::Building | PropKind::Attraction
            )
        })
        .map(|p| p.gap(x, y))
        .fold(f32::MAX, f32::min)
}

/// The nearest mapped barrier run to a point, and what the map calls it.
fn nearest_mapped(
    mapped: &[(&crate::layout::Line, barriers::MappedKind)],
    x: f32,
    y: f32,
) -> Option<(f32, barriers::MappedKind)> {
    mapped
        .iter()
        .map(|(line, kind)| (line.distance_to(x, y), *kind))
        .min_by(|a, b| a.0.total_cmp(&b.0))
}

/// Which way the course bends around a station, averaged over the corner
/// window so that one noisy sample cannot flip a whole run of cells from
/// one side of the road to the other. Positive is a left-hand bend.
fn signed_curvature(path: &CenterlinePath, station_m: f32) -> f32 {
    let steps = (2.0 * CORNER_WINDOW_M / 10.0) as i32;
    let sum: f32 = (0..=steps)
        .map(|i| {
            let s = station_m - CORNER_WINDOW_M + i as f32 * 10.0;
            curvature_at(path, s)
        })
        .sum();
    sum / (steps + 1) as f32
}

/// The tightest radius the course reaches within [`CORNER_WINDOW_M`] of a
/// station: how hard the corner here is, in the terms the barrier
/// decision is stated in. `f32::MAX` on a straight.
fn tightest_radius(path: &CenterlinePath, station_m: f32) -> f32 {
    let steps = (2.0 * CORNER_WINDOW_M / 10.0) as i32;
    (0..=steps)
        .map(|i| {
            let s = station_m - CORNER_WINDOW_M + i as f32 * 10.0;
            let k = curvature_at(path, s).abs();
            if k < 1e-6 {
                f32::MAX
            } else {
                1.0 / k
            }
        })
        .fold(f32::MAX, f32::min)
}

/// Grass and wildflower clumps along the verge.
///
/// The ground a driver spends the lap looking at was a flat colour with a
/// noise pattern over it and nothing standing on it at all — no scatter,
/// no foliage, nothing. These are three crossed masked cards each, six
/// triangles, laid from the verge out to 40 m on the same deterministic
/// hash the belts use. They are planted on grass only: a clump on the
/// gravel or the asphalt run-off would be worse than none.
fn lay_ground_cover(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    surfaces: &[crate::ats::Surface],
    lane: Option<&CenterlinePath>,
    density: f32,
) -> Vec<Prop> {
    if density <= 0.0 {
        return Vec::new();
    }
    let cells = (path.total_length_m() / TREE_CELL_M).floor() as i64;
    let mut out = Vec::new();
    for idx in 0..cells {
        for side in Side::ALL {
            let side_key = match side {
                Side::Left => 0u64,
                Side::Right => 1,
            };
            let count = ((SCATTER_PER_CELL as f32) * density).round() as u32;
            for k in 0..count {
                let seed = [idx as u64, side_key, k as u64, 7];
                let station = idx as f32 * TREE_CELL_M + hash01(&seed, 1) * TREE_CELL_M;
                let sample = path.sample_at(station);
                let beyond = SCATTER_NEAR_M + hash01(&seed, 2) * (SCATTER_FAR_M - SCATTER_NEAR_M);

                // Prepared run-off is asphalt, gravel or astroturf; grass
                // is what is left, and grass is what this is for.
                let on_runoff = surfaces
                    .iter()
                    .filter(|s| s.side == side && is_prepared_runoff(s.kind))
                    .filter_map(|s| {
                        span_progress(path, s.start_m, s.end_m, station)
                            .map(|t| s.inner_m + s.width_at(t))
                    })
                    .any(|outer| beyond < outer);
                if on_runoff {
                    continue;
                }

                let lat = signed(side, side_half_width(&sample, side) + beyond);
                let pos = offset_point(&sample, lat);
                let (ns, nlat, _) = nearest_cross_section(path, pos.0, pos.1);
                if nlat.abs() < half_width_on(&ns, nlat) + SCATTER_NEAR_M - 0.5 {
                    continue;
                }
                if lane.is_some_and(|lane| lane_edge_gap(lane, pos.0, pos.1) < SCATTER_NEAR_M) {
                    continue;
                }
                let asset =
                    SCATTER[(hash01(&seed, 5) * SCATTER.len() as f32) as usize % SCATTER.len()];
                out.push(Prop {
                    id: 0,
                    kind: PropKind::Tree,
                    asset: asset.to_string(),
                    x: pos.0,
                    y: pos.1,
                    z: seat_z(terrain, &ns, nlat, pos.0, pos.1),
                    yaw_rad: hash01(&seed, 3) * TAU,
                    pitch_rad: 0.0,
                    scale: 0.8 + hash01(&seed, 4) * 0.7,
                    text: None,
                    length_m: None,
                    source: None,
                });
            }
        }
    }
    out
}

// ---- Trees ----------------------------------------------------------------

/// Belt density multiplier from the track's environment: desert circuits
/// get half the trees.
fn tree_density(track: &TrackFile) -> f32 {
    let desert = track
        .metadata
        .as_ref()
        .and_then(|m| m.environment_type.as_deref())
        .is_some_and(|env| env.trim().eq_ignore_ascii_case("desert"));
    if desert {
        0.5
    } else {
        1.0
    }
}

/// Plant tree belts on both sides of the course.
///
/// Every [`TREE_CELL_M`] cell and side draws its tree count from a hash
/// of the cell (some cells stay empty), and every tree hashes its own
/// station within the cell, its depth into the belt, scale and yaw. A tree
/// is dropped when it lands on or too near the road (also where the
/// circuit folds back on itself), the pit lane, an authored runoff patch,
/// a building or grandstand, or any other prop — including trees planted
/// before it, in cell order.
#[allow(clippy::too_many_arguments)]
fn lay_tree_belts(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    surfaces: &[crate::ats::Surface],
    lane: Option<&CenterlinePath>,
    others: &[Prop],
    density: f32,
    woods: &[Wood],
    belt: &TreeBelt,
    flora: Flora,
) -> Vec<Prop> {
    const GRID_M: f32 = TREE_PROP_CLEAR_M;
    let grid_key = |x: f32, y: f32| ((x / GRID_M).floor() as i64, (y / GRID_M).floor() as i64);
    let slabs: Vec<Slab> = others.iter().map(|p| Slab::of(path, p)).collect();

    let cells = (path.total_length_m() / TREE_CELL_M).floor() as i64;
    let mut trees: Vec<Prop> = Vec::new();
    let mut planted: BTreeMap<(i64, i64), Vec<(f32, f32)>> = BTreeMap::new();

    for idx in 0..cells {
        for side in Side::ALL {
            let side_key = match side {
                Side::Left => 0,
                Side::Right => 1,
            };
            let cell = [idx as u64, side_key];
            let roll = hash01(&cell, 0);
            if roll < belt.empty_share {
                continue;
            }
            let span = (belt.max_per_cell - belt.min_per_cell + 1) as f32;
            let spread = (roll - belt.empty_share) / (1.0 - belt.empty_share);
            let count = belt.min_per_cell + ((spread * span) as u32).min(span as u32 - 1);
            let count =
                ((count as f32 * density).round() as u32).max(if density > 0.0 { 1 } else { 0 });

            for k in 0..count {
                let tree = [idx as u64, side_key, k as u64];
                let station = idx as f32 * TREE_CELL_M + hash01(&tree, 1) * TREE_CELL_M;
                let sample = path.sample_at(station);
                let beyond = belt.near_m + hash01(&tree, 2) * (belt.far_m - belt.near_m);

                // Authored runoff on this side at this station: the belt
                // starts beyond it.
                let inside_runoff = surfaces
                    .iter()
                    .filter(|s| s.side == side && is_prepared_runoff(s.kind))
                    .filter_map(|s| {
                        span_progress(path, s.start_m, s.end_m, station)
                            .map(|t| s.inner_m + s.width_at(t))
                    })
                    .any(|outer| beyond < outer + TREE_RUNOFF_MARGIN_M);
                if inside_runoff {
                    continue;
                }

                let lat = signed(side, side_half_width(&sample, side) + beyond);
                let pos = offset_point(&sample, lat);

                // The nearest section of the course — which, where the
                // circuit folds, may not be the one that planted it — must
                // still be a belt's distance away.
                let (ns, nlat, _) = nearest_cross_section(path, pos.0, pos.1);
                if nlat.abs() < half_width_on(&ns, nlat) + belt.near_m - 0.5 {
                    continue;
                }
                if lane.is_some_and(|lane| lane_edge_gap(lane, pos.0, pos.1) < TREE_LANE_CLEAR_M) {
                    continue;
                }
                let blocked = slabs.iter().any(|p| {
                    let clear = match p.kind {
                        PropKind::Building
                        | PropKind::Grandstand
                        | PropKind::Pit
                        | PropKind::Attraction => TREE_STAND_CLEAR_M,
                        PropKind::Sky => return false,
                        _ => TREE_PROP_CLEAR_M,
                    };
                    p.gap(pos.0, pos.1) < clear
                });
                if blocked {
                    continue;
                }
                let (gx, gy) = grid_key(pos.0, pos.1);
                let crowded = (gx - 1..=gx + 1).any(|cx| {
                    (gy - 1..=gy + 1).any(|cy| {
                        planted.get(&(cx, cy)).is_some_and(|near| {
                            near.iter()
                                .any(|(tx, ty)| (tx - pos.0).hypot(ty - pos.1) < TREE_PROP_CLEAR_M)
                        })
                    })
                });
                if crowded {
                    continue;
                }

                // With a dossier the belt is the real woodland and
                // nothing else: the dunes at Zandvoort stay bare, the
                // Ardennes stay dense, and both are right for once.
                let leaf = if woods.is_empty() {
                    None
                } else {
                    match woods.iter().find(|w| w.contains(pos.0, pos.1)) {
                        Some(wood) => Some(wood.leaf.as_str()),
                        None => continue,
                    }
                };

                planted.entry((gx, gy)).or_default().push((pos.0, pos.1));
                // Within the near band the species is the detailed one;
                // behind it, the blob.
                let species = tree_asset(flora, leaf, hash01(&tree, 5));
                let asset = if beyond <= TREE_NEAR_VIEW_M {
                    near_variant(species)
                } else {
                    species
                };
                trees.push(Prop {
                    id: 0,
                    kind: PropKind::Tree,
                    asset: asset.to_string(),
                    x: pos.0,
                    y: pos.1,
                    z: seat_z(terrain, &ns, nlat, pos.0, pos.1),
                    yaw_rad: hash01(&tree, 3) * TAU,
                    pitch_rad: 0.0,
                    scale: TREE_SCALE_MIN + hash01(&tree, 4) * (TREE_SCALE_MAX - TREE_SCALE_MIN),
                    text: None,
                    length_m: None,
                    source: None,
                });
            }
        }
    }
    trees
}

/// A tree every [`TREE_ROW_PITCH_M`] (jittered) along each of the
/// dossier's tree rows, broadleaf as rows mostly are: kept a belt's near
/// distance off the road, clear of the pit lane, of buildings and stands
/// by [`TREE_ROW_STAND_CLEAR_M`] and of the trees already planted.
#[allow(clippy::too_many_arguments)]
fn lay_tree_rows(
    path: &CenterlinePath,
    terrain: &TerrainHeightfield,
    lane: Option<&CenterlinePath>,
    others: &[Prop],
    planted: &[Prop],
    rows: &[crate::layout::Line],
    belt: &TreeBelt,
    flora: Flora,
) -> Vec<Prop> {
    let slabs: Vec<Slab> = others.iter().map(|p| Slab::of(path, p)).collect();
    let mut trees: Vec<Prop> = Vec::new();
    for (ri, row) in rows.iter().enumerate() {
        let mut k = 0u64;
        for seg in row.line.windows(2) {
            let (a, b) = (seg[0], seg[1]);
            let len = (b[0] - a[0]).hypot(b[1] - a[1]);
            if len < 1e-3 {
                continue;
            }
            let (ux, uy) = ((b[0] - a[0]) / len, (b[1] - a[1]) / len);
            let mut d = TREE_ROW_PITCH_M * 0.5;
            while d < len {
                let key = [ri as u64, k];
                k += 1;
                let along = d + (hash01(&key, 1) - 0.5) * 2.0;
                let side = (hash01(&key, 2) - 0.5) * 1.2;
                d += TREE_ROW_PITCH_M;
                let pos = (a[0] + ux * along - uy * side, a[1] + uy * along + ux * side);
                let (ns, nlat, _) = nearest_cross_section(path, pos.0, pos.1);
                if nlat.abs() < half_width_on(&ns, nlat) + belt.near_m - 0.5 {
                    continue;
                }
                if lane.is_some_and(|lane| lane_edge_gap(lane, pos.0, pos.1) < TREE_LANE_CLEAR_M) {
                    continue;
                }
                let blocked = slabs.iter().any(|p| {
                    let clear = match p.kind {
                        PropKind::Building
                        | PropKind::Grandstand
                        | PropKind::Pit
                        | PropKind::Attraction => TREE_ROW_STAND_CLEAR_M,
                        PropKind::Sky => return false,
                        _ => TREE_PROP_CLEAR_M,
                    };
                    p.gap(pos.0, pos.1) < clear
                });
                let crowded = planted
                    .iter()
                    .chain(&trees)
                    .any(|t| (t.x - pos.0).hypot(t.y - pos.1) < TREE_ROW_PITCH_M * 0.5);
                if blocked || crowded {
                    continue;
                }
                let species = tree_asset(flora, Some("broadleaved"), hash01(&key, 5));
                let asset = if nlat.abs() - half_width_on(&ns, nlat) <= TREE_NEAR_VIEW_M {
                    near_variant(species)
                } else {
                    species
                };
                trees.push(Prop {
                    id: 0,
                    kind: PropKind::Tree,
                    asset: asset.to_string(),
                    x: pos.0,
                    y: pos.1,
                    z: seat_z(terrain, &ns, nlat, pos.0, pos.1),
                    yaw_rad: hash01(&key, 3) * TAU,
                    pitch_rad: 0.0,
                    scale: TREE_SCALE_MIN + hash01(&key, 4) * (TREE_SCALE_MAX - TREE_SCALE_MIN),
                    text: None,
                    length_m: None,
                    source: None,
                });
            }
        }
    }
    trees
}

fn is_prepared_runoff(kind: SurfaceKind) -> bool {
    matches!(
        kind,
        SurfaceKind::Gravel
            | SurfaceKind::AsphaltRunoff
            | SurfaceKind::Sand
            | SurfaceKind::Concrete
    )
}

/// Deterministic jitter in `[0, 1)` from integer keys and a salt
/// (FNV-1a over the words, then a splitmix finaliser so neighbouring cells
/// don't correlate).
fn hash01(keys: &[u64], salt: u64) -> f32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for word in keys.iter().chain(std::iter::once(&salt)) {
        for byte in word.to_le_bytes() {
            h ^= byte as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^= h >> 31;
    (h >> 40) as f32 / (1u64 << 24) as f32
}

/// A prop's footprint resolved once — centre, orientation, extents — for
/// the passes that test thousands of points against it: resolving the
/// front-pivot centre needs the nearest cross-section, which is a walk
/// over every sample of the course.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Slab {
    kind: PropKind,
    cx: f32,
    cy: f32,
    yaw: f32,
    /// Half length along the yaw and half width across it; a disc when
    /// `None`, of `radius`.
    extents: Option<(f32, f32)>,
    radius: f32,
}

impl Slab {
    pub(crate) fn of(path: &CenterlinePath, prop: &Prop) -> Slab {
        let (cx, cy) = footprint_centre_of(path, prop);
        Slab {
            kind: prop.kind,
            cx,
            cy,
            yaw: prop.yaw_rad,
            extents: footprint_half_extents(prop),
            radius: prop_radius_of(prop),
        }
    }

    /// Planar distance from a point to the footprint's edge (negative
    /// inside).
    pub(crate) fn gap(&self, x: f32, y: f32) -> f32 {
        match self.extents {
            Some((half_len, half_thick)) => {
                let (sin_h, cos_h) = self.yaw.sin_cos();
                let (dx, dy) = (x - self.cx, y - self.cy);
                let along = (cos_h * dx + sin_h * dy).abs() - half_len;
                let across = (-sin_h * dx + cos_h * dy).abs() - half_thick;
                if along > 0.0 || across > 0.0 {
                    along.max(0.0).hypot(across.max(0.0))
                } else {
                    along.max(across)
                }
            }
            None => (x - self.cx).hypot(y - self.cy) - self.radius,
        }
    }
}

/// Planar distance from a point to the edge of a prop's footprint
/// (negative inside). Stands, buildings, walls and barriers are oriented
/// slabs ([`footprint_half_extents`]) — a 78 m grandstand or a 12 m wall
/// segment is nothing like a disc — everything else a disc of
/// [`prop_radius`].
fn footprint_gap(path: &CenterlinePath, prop: &Prop, x: f32, y: f32) -> f32 {
    Slab::of(path, prop).gap(x, y)
}

/// Planar distance from a point to the pit lane's edge (negative inside
/// the lane). The lane is an open path: past either end the lateral
/// offset from the end sample is meaningless — the exit taper's heading
/// line runs across the road and would mark a strip on the *far* side of
/// the track as "beside the lane" — so beyond the ends the straight-line
/// distance to the end is used instead.
fn lane_edge_gap(lane: &CenterlinePath, x: f32, y: f32) -> f32 {
    let (sample, lat, along) = nearest_cross_section(lane, x, y);
    let samples = lane.samples();
    let at_start = sample.station_m <= samples[0].station_m && along < 0.0;
    let at_end = sample.station_m >= samples[samples.len() - 1].station_m && along > 0.0;
    let distance = if at_start || at_end {
        (x - sample.pos.0).hypot(y - sample.pos.1)
    } else {
        lat.abs()
    };
    distance - sample.width_left_m
}

/// The nearest sampled cross-section to a point, with the point's signed
/// lateral offset from it (positive = left of the course) and its
/// along-course offset from the sample (refining the station beyond the
/// ~2 m sample spacing, which matters for the wall-run station grid).
fn nearest_cross_section(path: &CenterlinePath, x: f32, y: f32) -> (PathSample, f32, f32) {
    let sample = *path
        .samples()
        .iter()
        .min_by(|a, b| {
            let da = (a.pos.0 - x).powi(2) + (a.pos.1 - y).powi(2);
            let db = (b.pos.0 - x).powi(2) + (b.pos.1 - y).powi(2);
            da.partial_cmp(&db).expect("finite sample distances")
        })
        .expect("CenterlinePath always has samples");
    let (sin_h, cos_h) = sample.heading_rad.sin_cos();
    let (dx, dy) = (x - sample.pos.0, y - sample.pos.1);
    // Left normal is the heading rotated +90°: (-sin, cos).
    let lat = -sin_h * dx + cos_h * dy;
    let along = cos_h * dx + sin_h * dy;
    (sample, lat, along)
}

/// How far beyond the track edge a wall belongs at this cross-section: past
/// the widest prepared runoff authored there, or on the verge when the only
/// thing beside the track is grass.
fn wall_offset(
    path: &CenterlinePath,
    surfaces: &[crate::ats::Surface],
    sample: &PathSample,
    side: Side,
) -> f32 {
    wall_offset_or(path, surfaces, sample, side, VERGE_OFFSET_M)
}

/// [`wall_offset`] with the verge a circuit wants where nothing is
/// authored: the Nordschleife's rail stands on a narrow verge, not 6 m
/// out.
fn wall_offset_or(
    path: &CenterlinePath,
    surfaces: &[crate::ats::Surface],
    sample: &PathSample,
    side: Side,
    verge_m: f32,
) -> f32 {
    let runoff_outer = surfaces
        .iter()
        .filter(|s| s.side == side && is_prepared_runoff(s.kind))
        .filter_map(|s| {
            span_progress(path, s.start_m, s.end_m, sample.station_m)
                .map(|t| s.inner_m + s.width_at(t))
        })
        .fold(None::<f32>, |acc, outer| {
            Some(acc.map_or(outer, |a| a.max(outer)))
        });

    match runoff_outer {
        Some(outer) => (outer + WALL_GAP_M).min(MAX_WALL_BEYOND_EDGE_M),
        None => verge_m,
    }
}

/// Progress (0..=1) of `station` through the span, or `None` when the span
/// does not cover it. Wraps through start/finish on closed loops; a
/// zero-length span on a closed loop means the full lap, matching the mesh
/// builders.
fn span_progress(path: &CenterlinePath, start_m: f32, end_m: f32, station: f32) -> Option<f32> {
    let total = path.total_length_m();
    if path.is_closed() {
        let mut span = (end_m - start_m).rem_euclid(total);
        if span <= f32::EPSILON {
            span = total;
        }
        let along = (station - start_m).rem_euclid(total);
        (along <= span).then_some(along / span)
    } else {
        let span = end_m - start_m;
        if span <= 0.0 {
            return None;
        }
        let along = station - start_m;
        (0.0..=span).contains(&along).then_some(along / span)
    }
}

fn yaw_distance(a: f32, b: f32) -> f32 {
    use std::f32::consts::PI;
    ((a - b + PI).rem_euclid(TAU) - PI).abs()
}

#[cfg(test)]
mod tests {

    /// Two copies of a prop on one spot (two barrier runs' end pieces, a
    /// stand entered twice) are one prop after grooming; a neighbour turned
    /// or moved is kept.
    #[test]
    fn a_prop_twice_on_one_spot_is_kept_once() {
        let mut scene = AtsScene::new_for_track(&track(), "Groom.yaml");
        let prop = |id: u64, x: f32, yaw: f32| Prop {
            id,
            kind: PropKind::Barrier,
            asset: "armco_end".to_string(),
            x,
            y: 5.0,
            z: 1.0,
            yaw_rad: yaw,
            pitch_rad: 0.0,
            scale: 1.0,
            text: None,
            length_m: None,
            source: None,
        };
        scene.props = vec![
            prop(1, 0.0, 0.5),
            prop(2, 0.0, 0.5),
            prop(3, 0.0, 0.6),
            prop(4, 0.3, 0.5),
        ];
        assert_eq!(drop_duplicates(&mut scene), 1);
        let ids: Vec<u64> = scene.props.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![1, 3, 4]);
    }
    use super::*;
    use crate::ats::{Prop, Surface};
    use crate::track_data::TrackNode;

    #[test]
    fn the_flora_picks_the_species() {
        let rolls = (0..100).map(|i| i as f32 / 100.0);
        let planted = |flora, leaf| {
            rolls
                .clone()
                .map(|r| tree_asset(flora, leaf, r))
                .collect::<Vec<_>>()
        };
        // No spruce or poplar in a desert, whatever the wood is mapped as.
        for leaf in [None, Some("mixed"), Some("needleleaved")] {
            let desert = planted(Flora::Desert, leaf);
            assert!(desert.iter().all(|a| DESERT.contains(a)), "{desert:?}");
            assert!(desert.iter().any(|a| a.starts_with("palm_")));
        }
        let tropical = planted(Flora::Tropical, None);
        assert!(tropical.iter().any(|a| a.starts_with("palm_")));
        assert!(!tropical.iter().any(|a| NEEDLELEAF.contains(a)));
        assert!(planted(Flora::Tropical, Some("needleleaved"))
            .iter()
            .all(|a| NEEDLELEAF.contains(a)));
        assert!(!planted(Flora::Temperate, None)
            .iter()
            .any(|a| a.starts_with("palm_")));
        // Poplars only in broadleaved woods; the warm floras keep their own
        // trees, and a spruce stand stays spruce in all of them.
        assert!(!planted(Flora::Temperate, Some("mixed")).contains(&"poplar"));
        assert!(!planted(Flora::Temperate, Some("needleleaved")).contains(&"poplar"));
        assert!(planted(Flora::Mediterranean, None).contains(&"stone_pine_l"));
        assert!(planted(Flora::Australian, Some("broadleaved")).contains(&"eucalypt_l"));
        assert!(!planted(Flora::Subtropical, None)
            .iter()
            .any(|a| NEEDLELEAF.contains(a)));
        assert!(planted(Flora::Desert, None).contains(&"date_palm_l"));
        // Scrub is bushes, whatever the climate.
        for flora in [Flora::Temperate, Flora::Desert, Flora::Mediterranean] {
            assert!(planted(flora, Some("scrub"))
                .iter()
                .all(|a| *a == "bush_cluster"));
        }
        // The pass owns what it plants, and the kit has it.
        for asset in DESERT
            .iter()
            .chain(&TROPICAL)
            .chain(&SUBTROPICAL)
            .chain(&MEDITERRANEAN)
            .chain(&AUSTRALIAN)
            .chain(&BROADLEAF)
            .chain(&MIXED)
        {
            assert!(is_tree_pass_asset(asset), "{asset}");
            assert!(props::resolve(PropKind::Tree, asset).is_some(), "{asset}");
        }
    }

    fn node(x: f32, y: f32, z: f32) -> TrackNode {
        TrackNode {
            x,
            y,
            z,
            width: None,
            width_left: None,
            width_right: None,
            banking: None,
            friction: None,
            surface_type: None,
        }
    }

    /// A flat stadium run counter-clockwise: an 800 m straight along
    /// y = 0, a 70 m radius hairpin, the return straight along y = 140 and
    /// a second hairpin back to the line. Nodes are dense (25 m on the
    /// straights, 10° on the arcs) so the Catmull-Rom spline neither
    /// wiggles at the nodes nor rounds the corners off — the curvature
    /// sweep sees clean straights and two unambiguous corners.
    fn track() -> TrackFile {
        const R: f32 = 70.0;
        let mut nodes = Vec::new();
        for i in 0..=32 {
            nodes.push(node(i as f32 * 25.0, 0.0, 0.0));
        }
        for deg in (-80..=80).step_by(10) {
            let (sin, cos) = (deg as f32).to_radians().sin_cos();
            nodes.push(node(800.0 + R * cos, R + R * sin, 0.0));
        }
        for i in (0..=32).rev() {
            nodes.push(node(i as f32 * 25.0, 2.0 * R, 0.0));
        }
        for deg in (100..=260).step_by(10) {
            let (sin, cos) = (deg as f32).to_radians().sin_cos();
            nodes.push(node(R * cos, R + R * sin, 0.0));
        }
        TrackFile {
            name: "Groom".to_string(),
            display_name: None,
            track_id: None,
            nodes,
            checkpoints: vec![],
            sectors: vec![],
            spawn_points: vec![],
            default_width: 12.0,
            closed_loop: true,
            raceline: vec![],
            drs_zones: vec![],
            metadata: None,
        }
    }

    fn prop(kind: PropKind, x: f32, y: f32, z: f32) -> Prop {
        Prop {
            id: 0,
            kind,
            asset: "test".to_string(),
            x,
            y,
            z,
            yaw_rad: 1.0,
            pitch_rad: 0.0,
            scale: 1.0,
            text: None,
            length_m: None,
            source: None,
        }
    }

    fn scene_with(track: &TrackFile, props: Vec<Prop>) -> AtsScene {
        let mut scene = AtsScene::new_for_track(track, "Groom.yaml");
        for (i, mut p) in props.into_iter().enumerate() {
            p.id = scene.next_id + i as u64;
            scene.props.push(p);
        }
        scene.next_id += scene.props.len() as u64;
        scene
    }

    fn of_kind(scene: &AtsScene, kind: PropKind) -> Vec<&Prop> {
        scene.props.iter().filter(|p| p.kind == kind).collect()
    }

    #[test]
    fn a_steep_hill_gets_its_gradient_sign() {
        // The stadium, but the first straight climbs 10 % from x = 200 to
        // x = 500 and the return straight comes back down.
        let mut track = track();
        let lift = |x: f32| ((x - 200.0).clamp(0.0, 300.0)) * 0.10;
        for node in &mut track.nodes {
            node.z = lift(node.x.clamp(0.0, 800.0));
        }
        let path = CenterlinePath::from_track(&track).unwrap();
        let hills = grade_runs(&path);
        let climb = hills.iter().find(|h| h.grade > 0.0).expect("no climb");
        assert!((climb.grade - 0.10).abs() < 0.015, "{climb:?}");
        assert!(climb.start_m > 120.0 && climb.start_m < 260.0, "{climb:?}");
        assert!(hills.iter().any(|h| h.grade < 0.0), "no descent: {hills:?}");
        // Laid as Zeichen 110 with the grade on its plate.
        let signs = lay_german_signs(
            &path,
            &seating_terrain(
                &path,
                &AtsScene::new_for_track(&track, "Mordschleife.yaml"),
                None,
            )
            .unwrap(),
            None,
            &[],
            &CircuitStyle::NORDSCHLEIFE,
        );
        let up: Vec<&Prop> = signs.iter().filter(|p| p.asset == "de_climb").collect();
        assert_eq!(up.len(), 1, "{signs:?}");
        assert_eq!(up[0].text.as_deref(), Some("grade10"));
        // A flat lap has none.
        let flat = CenterlinePath::from_track(&self::track()).unwrap();
        assert!(grade_runs(&flat).is_empty());
    }

    #[test]
    fn the_crowd_tags_the_double_rail_where_it_paints_the_road() {
        let track = track();
        let path = CenterlinePath::from_track(&track).unwrap();
        // A double rail down the whole first straight, 4 m modules.
        let rails: Vec<Prop> = (0..200)
            .map(|i| Prop {
                asset: "vangrail_4m".to_string(),
                yaw_rad: 0.0,
                ..prop(PropKind::Barrier, i as f32 * 4.0 + 2.0, -10.0, 0.0)
            })
            .collect();
        let decal = |image: &str, start_m: f32| crate::ats::Decal {
            id: 0,
            image: image.to_string(),
            start_m,
            length_m: 16.0,
            lat_m: 0.0,
            width_m: 6.0,
            reversed: false,
        };
        // Graffiti from 300 m to 316 m; skid marks at 600 m do not count.
        let decals = [
            decal("graffiti/vollgas", 300.0),
            decal("graffiti/skid_long", 600.0),
        ];
        let tags = lay_rail_tags(&path, &rails, &decals);
        assert!(!tags.is_empty());
        for tag in &tags {
            assert!(RAIL_TAG_ASSETS.contains(&tag.asset.as_str()));
            assert_eq!(tag.kind, PropKind::Board);
            assert!(
                (300.0 - RAIL_TAG_REACH_M - 4.0..=316.0 + RAIL_TAG_REACH_M + 4.0).contains(&tag.x),
                "a tag at {} is out of the crowd's reach",
                tag.x
            );
            // On its module's own pivot, so it wraps the beams.
            assert!(rails
                .iter()
                .any(|r| (r.x, r.y, r.yaw_rad) == (tag.x, tag.y, tag.yaw_rad)));
        }
        // The same rails, the same tags.
        assert_eq!(tags, lay_rail_tags(&path, &rails, &decals));
        // No road graffiti, no tags.
        assert!(lay_rail_tags(&path, &rails, &decals[1..]).is_empty());
    }

    #[test]
    fn no_absorbing_barrier_down_a_straight() {
        // The straights get a rail, not a tyre wall: absorbing barriers
        // belong where a car can arrive at one, and the old enrichment
        // ringed whole circuits with them.
        let track = track();
        let mut scene = scene_with(&track, vec![prop(PropKind::TireWall, 350.0, 40.0, 0.0)]);
        groom_props(&track, &mut scene).unwrap();
        let path = CenterlinePath::from_track(&track).unwrap();
        for wall in of_kind(&scene, PropKind::TireWall) {
            let (sample, _, _) = nearest_cross_section(&path, wall.x, wall.y);
            let radius = tightest_radius(&path, sample.station_m);
            assert!(
                radius < barriers::STRAIGHT_RADIUS_M,
                "absorbing barrier at station {} where the radius is {radius} m",
                sample.station_m
            );
        }
    }

    #[test]
    fn the_barrier_line_follows_the_runoff_edge() {
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        let gravel_id = scene.alloc_id();
        scene.surfaces.push(Surface {
            id: gravel_id,
            kind: SurfaceKind::Gravel,
            side: Side::Right,
            start_m: 0.0,
            end_m: 0.0, // full lap
            inner_m: 1.0,
            width_m: 14.0,
            end_width_m: None,
            paint: None,
        });

        let report = groom_props(&track, &mut scene).unwrap();
        assert!(report.walls_rebuilt || report.barriers_rebuilt);

        // Half width 6 + gravel (1 + 14) + gap 1 = 22 m right of the
        // course, parallel to it.
        let path = CenterlinePath::from_track(&track).unwrap();
        let mut checked = 0;
        for barrier in scene
            .props
            .iter()
            .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
        {
            let (sample, lat, _) = nearest_cross_section(&path, barrier.x, barrier.y);
            if lat > 0.0 {
                continue; // the gravel is on the right
            }
            assert!((lat + 22.0).abs() < 2.5, "barrier sits at lateral {lat} m");
            assert!(
                yaw_distance(barrier.yaw_rad, sample.heading_rad) < 0.3,
                "yaw {} vs course {}",
                barrier.yaw_rad,
                sample.heading_rad
            );
            checked += 1;
        }
        assert!(checked > 10, "only {checked} barriers on the gravel side");
    }

    #[test]
    fn without_runoff_the_barrier_line_keeps_its_distance() {
        // With nothing authored beside the road, a straight's rail stands
        // where the old armco did and a corner's barrier leaves the run-off
        // a car needs: closer than that, the AI found a barrier every time
        // it ran wide or cut an apex.
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        groom_props(&track, &mut scene).unwrap();
        let path = CenterlinePath::from_track(&track).unwrap();
        let mut checked = 0;
        for barrier in scene
            .props
            .iter()
            .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
        {
            let (sample, lat, _) = nearest_cross_section(&path, barrier.x, barrier.y);
            let beyond = lat.abs() - half_width_on(&sample, lat);
            // Nothing anywhere closer than a straight's rail.
            assert!(
                beyond >= CircuitStyle::DEFAULT.straight_barrier_min_m - 2.5,
                "barrier {beyond:.1} m past the edge at station {:.0}",
                sample.station_m
            );
            // And well inside a corner, the corner's run-off. The decision
            // is taken per 4 m cell, so a module at the exact point where a
            // straight turns into a corner belongs to whichever cell laid
            // it; only a barrier with corner on both sides of it is judged
            // by the corner's rule.
            let corner_here = |s: f32| tightest_radius(&path, s) < barriers::STRAIGHT_RADIUS_M;
            let deep_in_corner = corner_here(sample.station_m - 2.0 * BARRIER_CELL_M)
                && corner_here(sample.station_m + 2.0 * BARRIER_CELL_M);
            if deep_in_corner {
                assert!(
                    beyond >= CircuitStyle::DEFAULT.corner_barrier_min_m - 2.5,
                    "corner barrier only {beyond:.1} m past the edge at station {:.0}",
                    sample.station_m
                );
            }
            checked += 1;
        }
        assert!(checked > 50, "only {checked} barriers laid");
    }

    #[test]
    fn the_barrier_line_covers_the_lap_on_both_sides() {
        // The defect this replaced: a corner only got a wall when the old
        // enrichment happened to have left a prop within 40 m of it, so
        // coverage was wherever the scatter had been, not wherever a car
        // can leave the road.
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        groom_props(&track, &mut scene).unwrap();
        let path = CenterlinePath::from_track(&track).unwrap();
        let total = path.total_length_m();

        let mut covered_left = vec![false; (total / BARRIER_CELL_M) as usize + 1];
        let mut covered_right = covered_left.clone();
        for barrier in scene
            .props
            .iter()
            .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
        {
            let (sample, lat, _) = nearest_cross_section(&path, barrier.x, barrier.y);
            let cell = (sample.station_m / BARRIER_CELL_M) as usize;
            let side = if lat > 0.0 {
                &mut covered_left
            } else {
                &mut covered_right
            };
            if let Some(slot) = side.get_mut(cell) {
                *slot = true;
            }
        }
        let left = covered_left.iter().filter(|c| **c).count();
        let right = covered_right.iter().filter(|c| **c).count();
        let cells = covered_left.len();
        // The pit lane takes the left of the bottom straight, so the left
        // is guarded less than the right; both must still be most of the
        // lap rather than a scatter.
        assert!(
            right * 10 >= cells * 9,
            "only {right}/{cells} cells guarded on the right"
        );
        assert!(
            left * 10 >= cells * 9,
            "only {left}/{cells} cells guarded on the left"
        );
    }

    /// A barrier module as the line segment the sim will see, and whether
    /// a ray from `from` along `dir` crosses it within `reach`.
    fn module_segment(p: &Prop) -> ((f32, f32), (f32, f32)) {
        let length = props::resolve(p.kind, &p.asset).map_or(4.0, |a| a.length_m) * p.scale;
        let (sin, cos) = p.yaw_rad.sin_cos();
        let (hx, hy) = (cos * length / 2.0, sin * length / 2.0);
        ((p.x - hx, p.y - hy), (p.x + hx, p.y + hy))
    }

    fn ray_crosses(
        from: (f32, f32),
        dir: (f32, f32),
        seg: ((f32, f32), (f32, f32)),
        reach: f32,
    ) -> bool {
        let (a, b) = seg;
        let (ex, ey) = (b.0 - a.0, b.1 - a.1);
        let denom = dir.0 * ey - dir.1 * ex;
        if denom.abs() < 1e-9 {
            return false;
        }
        let (wx, wy) = (a.0 - from.0, a.1 - from.1);
        let t = (wx * ey - wy * ex) / denom;
        let u = (wx * dir.1 - wy * dir.0) / denom;
        (0.0..=reach).contains(&t) && (0.0..=1.0).contains(&u)
    }

    /// Stations of the lap, per side, from which a ray straight out from
    /// the road edge meets no barrier module within `reach`.
    fn openings(scene: &AtsScene, path: &CenterlinePath, reach: f32) -> Vec<(f32, Side)> {
        let segments: Vec<_> = scene
            .props
            .iter()
            .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
            .map(module_segment)
            .collect();
        let mut out = Vec::new();
        let mut station = 0.0f32;
        while station < path.total_length_m() {
            let sample = path.sample_at(station);
            let (sin, cos) = sample.heading_rad.sin_cos();
            for side in Side::ALL {
                let sign = signed(side, 1.0);
                let dir = (-sin * sign, cos * sign);
                let edge = offset_point(&sample, signed(side, side_half_width(&sample, side)));
                if !segments
                    .iter()
                    .any(|s| ray_crosses((edge.0, edge.1), dir, *s, reach))
                {
                    out.push((station, side));
                }
            }
            station += 2.0;
        }
        out
    }

    /// The gaps that replaced the coverage problem: one lateral per 4 m
    /// cell meant neighbouring modules sat metres apart sideways wherever
    /// the offset stepped (7 m to 14 m before every corner), and on the
    /// outside of a bend 4 m of centerline is more than 4 m of line. Laid
    /// end to end along the smoothed line, the modules leave no way out:
    /// every ray from the road edge meets one, on both sides, except
    /// across the pit lane (its own wall is the bake's).
    #[test]
    fn the_barrier_line_has_no_openings() {
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        groom_scene(&track, &mut scene).unwrap();
        let path = CenterlinePath::from_track(&track).unwrap();
        let lane = scene
            .pit_lane
            .as_ref()
            .and_then(|pit| CenterlinePath::from_polyline(&pit.nodes, pit.width_m / 2.0))
            .expect("the groomed stadium has a pit lane");
        let open: Vec<_> = openings(&scene, &path, 45.0)
            .into_iter()
            .filter(|(station, side)| {
                let sample = path.sample_at(*station);
                let edge = offset_point(&sample, signed(*side, side_half_width(&sample, *side)));
                lane_edge_gap(&lane, edge.0, edge.1) > 20.0
            })
            .collect();
        assert!(open.is_empty(), "openings in the barrier line: {open:?}");

        // And end to end: along each side, every module's end is within a
        // metre of the next one's start, with a cap where a run ends.
        for side in Side::ALL {
            let mut modules: Vec<(f32, &Prop)> = scene
                .props
                .iter()
                .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
                .filter(|p| !p.asset.ends_with("_end") && !p.asset.ends_with("_corner"))
                .filter_map(|p| {
                    let (sample, lat, along) = nearest_cross_section(&path, p.x, p.y);
                    (signed(side, lat) > 0.0).then_some((sample.station_m + along, p))
                })
                .collect();
            modules.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut loose = 0;
            for w in modules.windows(2) {
                let (_, a) = w[0];
                let (_, b) = w[1];
                let (_, a_end) = module_segment(a);
                let (b_start, _) = module_segment(b);
                let gap = (a_end.0 - b_start.0).hypot(a_end.1 - b_start.1);
                let alt = (a.x - b.x).hypot(a.y - b.y);
                // Either end to end, or overlapping (a flush last module).
                if gap > 1.0 && alt > 1.0 && alt < 12.0 {
                    loose += 1;
                }
            }
            assert!(loose <= 2, "{loose} loose module joints on the {side:?}");
        }
    }

    /// A stand hard against the road used to swallow the rail in front of
    /// it: the line at 7-14 m landed inside the seating and was dropped,
    /// so most of Melbourne's and Zandvoort's stands had nothing between
    /// them and the track. The line funnels in to the stand's front now.
    /// A mapped tree row is planted along its line, a tree every
    /// TREE_ROW_PITCH_M or so, off the road (R8).
    #[test]
    fn a_tree_row_is_planted_along_its_line() {
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        let mut layout = crate::layout::Layout::default();
        // A wood far from the row, so the belt grows only there.
        layout.woods = vec![Wood {
            leaf: "broadleaved".to_string(),
            ring: vec![
                [300.0, 600.0],
                [400.0, 600.0],
                [400.0, 700.0],
                [300.0, 700.0],
            ],
        }];
        layout.tree_rows = vec![crate::layout::Line {
            kind: "tree_row".to_string(),
            name: None,
            line: vec![[100.0, -80.0], [400.0, -80.0]],
            closed: false,
            bridge: false,
            tunnel: false,
        }];
        groom_props_with(&track, &mut scene, Some(&layout)).unwrap();
        let row: Vec<_> = scene
            .props
            .iter()
            .filter(|p| p.kind == PropKind::Tree && (p.y + 80.0).abs() < 2.0)
            .collect();
        assert!(row.len() >= 25, "{} trees along the 300 m row", row.len());
    }

    #[test]
    fn a_grandstand_keeps_a_barrier_in_front_of_it() {
        let track = track();
        let path = CenterlinePath::from_track(&track).unwrap();
        // A stand along the top straight on the right, its front 4 m off
        // the road edge (pivot on the front, depth behind it).
        let sample = path.sample_at(200.0);
        let front = offset_point(&sample, -(sample.width_right_m + 4.0));
        let mut stand = prop(PropKind::Grandstand, front.0, front.1, 0.0);
        stand.asset = "bay_10m_large".to_string();
        stand.yaw_rad = sample.heading_rad;
        stand.length_m = Some(40.0);
        let mut scene = scene_with(&track, vec![stand]);
        // Groomed against a (bare) dossier, so the stand counts as dressed
        // — real stands are — and stays where it was put.
        let layout = crate::layout::Layout::default();
        groom_props_with(&track, &mut scene, Some(&layout)).unwrap();
        let stand = scene.props[0].clone();
        assert_eq!(stand.kind, PropKind::Grandstand);
        assert!(
            (stand.y - front.1).abs() < 0.1,
            "the dressed stand was moved"
        );

        let segments: Vec<_> = scene
            .props
            .iter()
            .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
            .map(module_segment)
            .collect();
        for station in [185.0f32, 200.0, 215.0] {
            let sample = path.sample_at(station);
            let (sin, cos) = sample.heading_rad.sin_cos();
            let edge = offset_point(&sample, -sample.width_right_m);
            // Straight out toward the stand: a rail within the 4 m apron.
            let guarded = segments
                .iter()
                .any(|s| ray_crosses((edge.0, edge.1), (sin, -cos), *s, 4.0));
            assert!(
                guarded,
                "no barrier between the road and the stand at {station} m"
            );
        }
    }

    /// The kit had hoardings and brands for months and nothing laid one.
    /// They hang behind the rails of the pit straight and the braking
    /// zones, carry a brand the kit has, and the pass owns them: a second
    /// groom adopts them back unchanged.
    #[test]
    fn hoardings_hang_behind_the_rails_with_a_brand() {
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        groom_scene(&track, &mut scene).unwrap();
        let path = CenterlinePath::from_track(&track).unwrap();
        let hoardings: Vec<&Prop> = scene
            .props
            .iter()
            .filter(|p| p.kind == PropKind::Board && p.asset == "hoarding_3m")
            .collect();
        assert!(hoardings.len() > 40, "only {} hoardings", hoardings.len());
        let rails: Vec<&Prop> = scene
            .props
            .iter()
            // Down the pit straight the rail is the concrete between the
            // road and the lane.
            .filter(|p| {
                p.kind == PropKind::Barrier
                    && (p.asset.starts_with("armco_4m") || p.asset == "concrete_4m_rail")
            })
            .collect();
        let total = path.total_length_m();
        let mut on_pit_straight = 0;
        for h in &hoardings {
            let brand = h.text.as_deref().expect("a hoarding carries a brand");
            assert!(
                crate::dress::KIT_BRANDS.contains(&brand),
                "unknown brand {brand}"
            );
            let nearest = rails
                .iter()
                .map(|r| (r.x - h.x).hypot(r.y - h.y))
                .fold(f32::MAX, f32::min);
            assert!(
                (0.3..=1.0).contains(&nearest),
                "hoarding {nearest} m from the nearest rail"
            );
            let (sample, _, along) = nearest_cross_section(&path, h.x, h.y);
            let station = sample.station_m + along;
            if station > total - HOARDING_BEFORE_LINE_M || station < HOARDING_AFTER_LINE_M {
                on_pit_straight += 1;
            }
        }
        assert!(
            on_pit_straight > 20,
            "{on_pit_straight} on the pit straight"
        );
        // Not everywhere: a rail down the back straight, away from any
        // corner, stand or the line, stays bare.
        assert!(
            hoardings.len() * 2 < rails.len(),
            "{} hoardings on {} rails",
            hoardings.len(),
            rails.len()
        );

        let before = scene.props.clone();
        let second = groom_scene(&track, &mut scene).unwrap();
        assert!(!second.hoardings_rebuilt, "{second:?}");
        assert_eq!(scene.props, before);
    }

    #[test]
    fn offsets_are_smoothed_at_the_grade() {
        let mut want = vec![7.0f32; 400];
        for w in want.iter_mut().skip(200).take(40) {
            *w = 24.0;
        }
        let limit = vec![f32::INFINITY; 400];
        let off = smooth_offsets(&want, &limit, true);
        for w in off.windows(2) {
            assert!((w[1] - w[0]).abs() <= BARRIER_GRADE * BARRIER_LINE_STEP_M + 1e-4);
        }
        assert!(
            off.iter().zip(&want).all(|(o, w)| *o >= *w - 1e-4),
            "never inside what was wanted"
        );
        assert_eq!(off[220], 24.0);
        assert_eq!(off[0], 7.0);

        // A limit is approached at the grade too, and wins.
        let mut limit = vec![f32::INFINITY; 400];
        for l in limit.iter_mut().skip(200).take(40) {
            *l = 3.0;
        }
        let off = smooth_offsets(&want, &limit, true);
        assert_eq!(off[220], 3.0);
        for w in off.windows(2) {
            assert!((w[1] - w[0]).abs() <= BARRIER_GRADE * BARRIER_LINE_STEP_M + 1e-4);
        }
    }

    #[test]
    fn every_barrier_asset_is_one_the_kit_has() {
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        groom_props(&track, &mut scene).unwrap();
        let known: Vec<&str> = [
            barriers::BarrierKind::Armco,
            barriers::BarrierKind::ArmcoFence,
            barriers::BarrierKind::Tecpro,
            barriers::BarrierKind::Tyres,
            barriers::BarrierKind::Concrete,
        ]
        .iter()
        .flat_map(|k| {
            let (_, asset) = k.asset();
            let (_, cap) = k.end_cap().unwrap();
            [asset, cap]
        })
        .collect();
        for barrier in scene
            .props
            .iter()
            .filter(|p| matches!(p.kind, PropKind::Barrier | PropKind::TireWall))
        {
            assert!(
                known.contains(&barrier.asset.as_str()),
                "unknown barrier asset {}",
                barrier.asset
            );
            assert!(
                crate::props::KIT.iter().any(|a| a.asset == barrier.asset),
                "{} is not in the prop kit",
                barrier.asset
            );
        }
    }

    #[test]
    fn a_mapped_tyre_wall_is_laid_where_the_map_puts_it() {
        // The dossier's own barrier lines win over the geometry rule.
        let track = track();
        let path = CenterlinePath::from_track(&track).unwrap();
        let mut layout = crate::layout::Layout {
            source_track: "Groom.yaml".to_string(),
            ..Default::default()
        };
        // A run down the middle of the bottom straight's right verge,
        // where the geometry alone would have chosen a plain rail.
        let line: Vec<[f32; 2]> = (0..20)
            .map(|i| {
                let station = 300.0 + i as f32 * 5.0;
                let sample = path.sample_at(station);
                let lat = -(side_half_width(&sample, Side::Right) + VERGE_OFFSET_M);
                let p = offset_point(&sample, lat);
                [p.0, p.1]
            })
            .collect();
        layout.barriers.push(crate::layout::Line {
            kind: "tyres".to_string(),
            name: None,
            line,
            closed: false,
            bridge: false,
            tunnel: false,
        });

        let mut scene = scene_with(&track, vec![]);
        groom_scene_with(&track, &mut scene, Some(&layout)).unwrap();
        let mut found = 0;
        for wall in of_kind(&scene, PropKind::TireWall) {
            let (sample, lat, _) = nearest_cross_section(&path, wall.x, wall.y);
            if lat < 0.0 && (300.0..=400.0).contains(&sample.station_m) {
                assert_eq!(wall.asset, "tires_4m");
                found += 1;
            }
        }
        assert!(found > 5, "only {found} mapped tyre modules laid");
    }

    #[test]
    fn buildings_keep_their_footprint_and_get_reseated() {
        let track = track();
        // 60 m out on a flat track, "floating" 10 m above the terrain.
        let mut scene = scene_with(&track, vec![prop(PropKind::Building, 350.0, 60.0, 10.0)]);
        let report = groom_props(&track, &mut scene).unwrap();
        assert_eq!(report.removed, 0);
        assert_eq!(report.reseated, 1);

        let building = &scene.props[0];
        assert_eq!(building.kind, PropKind::Building);
        assert_eq!((building.x, building.y), (350.0, 60.0));
        assert!(
            building.z < 2.0,
            "building still floats at z = {}",
            building.z
        );
    }

    #[test]
    fn props_on_the_road_are_pushed_clear() {
        let track = track();
        // A building dead on the bottom straight.
        let mut scene = scene_with(&track, vec![prop(PropKind::Building, 350.0, 0.0, 0.0)]);
        let report = groom_props(&track, &mut scene).unwrap();
        assert_eq!(report.pushed, 1);

        let path = CenterlinePath::from_track(&track).unwrap();
        let b = &scene.props[0];
        assert_eq!(b.kind, PropKind::Building);
        let (s, lat, _) = nearest_cross_section(&path, b.x, b.y);
        let needed = prop_lat_clearance(&s, lat, prop_radius(PropKind::Building));
        assert!(lat.abs() >= needed - 0.1, "building at lateral {lat} m");
    }

    #[test]
    fn a_grandstand_is_pushed_until_its_whole_footprint_clears_the_road() {
        let track = track();
        let path = CenterlinePath::from_track(&track).unwrap();
        // A 60 m × 24 m stand (scale 2) lying along the bottom straight
        // with its centre 5 m left of the centerline: on the asphalt.
        let mut stand = prop(PropKind::Grandstand, 350.0, 5.0, 0.0);
        stand.scale = 2.0;
        stand.yaw_rad = 0.0;
        let mut scene = scene_with(&track, vec![stand]);
        let report = groom_props(&track, &mut scene).unwrap();
        assert_eq!(report.pushed, 1);
        assert!(report.deleted.is_empty());

        let stand = &scene.props[0];
        assert_eq!(stand.kind, PropKind::Grandstand);
        let clearance = stand_road_clearance_m(&path, stand).unwrap();
        assert!(
            clearance >= STAND_ROAD_CLEAR_M - 0.01,
            "footprint clears the road by only {clearance} m"
        );
        // Pushed straight out along the normal, not slid along the course.
        assert!(
            (stand.x - 350.0).abs() < 0.5,
            "stand slid to x = {}",
            stand.x
        );
        // The pivot is the stand's front; the depth is behind it.
        assert!(stand.y > 6.0 + STAND_ROAD_CLEAR_M - 1.0);
        // And it is stable: the second pass leaves it alone.
        let second = groom_props(&track, &mut scene).unwrap();
        assert!(!second.changed(), "{second:?}");
    }

    #[test]
    fn props_are_pushed_clear_of_the_pit_lane_and_aligned() {
        let track = track();
        // groom_scene builds the pit lane first (interior = left side of the
        // bottom straight); this building sits right where the lane runs.
        let mut scene = scene_with(&track, vec![prop(PropKind::Building, 100.0, 15.0, 0.0)]);
        groom_scene(&track, &mut scene).unwrap();

        let pit = scene.pit_lane.clone().expect("pit lane generated");
        let lane = CenterlinePath::from_polyline(&pit.nodes, pit.width_m / 2.0).unwrap();
        let b = &scene.props[0];
        assert_eq!(b.kind, PropKind::Building);
        let (ls, llat, _) = nearest_cross_section(&lane, b.x, b.y);
        // The pivot is the building's front, and its block stands behind
        // it, away from the lane.
        let needed = ls.width_left_m + FOOTPRINT_LANE_CLEAR_M;
        assert!(
            llat.abs() >= needed - 0.1,
            "building at lane lateral {llat} m"
        );
        // Pit furniture squares up with the lane.
        assert!(
            yaw_distance(b.yaw_rad, ls.heading_rad) < 0.3,
            "yaw {} vs lane {}",
            b.yaw_rad,
            ls.heading_rad
        );
    }

    /// A flat-out kink in the approach (a radius around 200 m, 100 m
    /// before the entry) leaves it clean: the hairpin still gets its
    /// boards (Zandvoort's Hans Ernst).
    #[test]
    fn a_kink_in_the_approach_keeps_a_corners_boards() {
        let mut track = track();
        // A 2.5 m sideways bump over x 600..700 on the first straight.
        track
            .nodes
            .retain(|n| !(n.y == 0.0 && n.x > 600.0 && n.x < 700.0));
        let at = track
            .nodes
            .iter()
            .position(|n| n.y == 0.0 && n.x == 700.0)
            .unwrap();
        for i in (1..20).rev() {
            let x = 600.0 + i as f32 * 5.0;
            let y = 1.25 * (1.0 - (std::f32::consts::TAU * (x - 600.0) / 100.0).cos());
            track.nodes.insert(at, node(x, y, 0.0));
        }
        let path = CenterlinePath::from_track(&track).unwrap();
        let peak = (600..700)
            .step_by(5)
            .map(|x| curvature_at(&path, x as f32).abs())
            .fold(0.0, f32::max);
        assert!(
            peak > CORNER_KAPPA && peak < BOARD_APPROACH_KAPPA,
            "kink radius {}",
            1.0 / peak
        );
        let corners = braking_corners(&path);
        assert!(
            corners
                .iter()
                .any(|c| (c.entry_m() - 800.0).abs() < 40.0 && c.boards.len() >= 2),
            "{corners:?}"
        );
    }

    #[test]
    fn both_hairpins_are_braking_corners_with_boards_on_the_outside() {
        let track = track();
        let path = CenterlinePath::from_track(&track).unwrap();
        let corners = braking_corners(&path);
        assert_eq!(corners.len(), 2, "{corners:?}");
        // The course runs +X along y = 0 and turns left (CCW) at x = 800:
        // the outside of each bend is the right-hand side.
        for corner in &corners {
            assert!(corner.run.entry_kappa > 0.0);
            assert_eq!(corner.outside(), Side::Right);
            assert_eq!(corner.boards.len(), 3);
            for (i, (asset, station)) in corner.boards.iter().enumerate() {
                assert_eq!(*asset, BOARDS[i].1);
                let expected = (corner.entry_m() - BOARDS[i].0).rem_euclid(path.total_length_m());
                assert!((station - expected).abs() < 1e-3);
            }
        }

        let mut scene = scene_with(&track, vec![]);
        let report = groom_props(&track, &mut scene).unwrap();
        assert_eq!(report.boards, 6);
        let boards = of_kind(&scene, PropKind::Sign);
        assert_eq!(boards.len(), 6);
        for board in boards {
            let (sample, lat, _) = nearest_cross_section(&path, board.x, board.y);
            assert!(
                (lat + sample.width_right_m + BOARD_LATERAL_M).abs() < 0.5,
                "board {} at lateral {lat}",
                board.asset
            );
            assert!(yaw_distance(board.yaw_rad, sample.heading_rad) < 0.05);
            assert_eq!(board.scale, 1.0);
            let text = board.text.as_deref().unwrap();
            assert!(board.asset == format!("board_{text}m"), "{board:?}");
        }
    }

    #[test]
    fn tree_belts_keep_their_distance() {
        let track = track();
        let mut scene = scene_with(&track, vec![prop(PropKind::Grandstand, 350.0, 60.0, 0.0)]);
        groom_scene(&track, &mut scene).unwrap();
        let path = CenterlinePath::from_track(&track).unwrap();
        let stand = scene.props[0].clone();
        assert_eq!(stand.kind, PropKind::Grandstand);

        // Ground cover is `tree` kind too, and is meant to sit close
        // together, so the spacing rule below is about trees only.
        let trees: Vec<&Prop> = of_kind(&scene, PropKind::Tree)
            .into_iter()
            .filter(|t| !is_ground_cover(&t.asset))
            .collect();
        assert!(trees.len() > 200, "only {} trees", trees.len());
        for (i, t) in trees.iter().enumerate() {
            assert!(
                is_tree_pass_asset(&t.asset),
                "tree {i} planted as {}",
                t.asset
            );
            assert!((TREE_SCALE_MIN..=TREE_SCALE_MAX).contains(&t.scale));
            let (sample, lat, _) = nearest_cross_section(&path, t.x, t.y);
            let beyond = lat.abs() - half_width_on(&sample, lat);
            assert!(
                (CircuitStyle::DEFAULT.trees.near_m - 1.0
                    ..=CircuitStyle::DEFAULT.trees.far_m + 1.0)
                    .contains(&beyond),
                "tree {beyond} m beyond the edge"
            );
            assert!(
                footprint_gap(&path, &stand, t.x, t.y) >= TREE_STAND_CLEAR_M - 0.1,
                "tree {} m from the grandstand",
                footprint_gap(&path, &stand, t.x, t.y)
            );
            for other in &trees[i + 1..] {
                assert!(
                    (t.x - other.x).hypot(t.y - other.y) >= TREE_PROP_CLEAR_M - 1e-3,
                    "trees {} and {} crowd each other",
                    t.id,
                    other.id
                );
            }
        }
    }

    #[test]
    fn desert_tracks_get_half_the_trees() {
        let mut track = track();
        let mut scene = scene_with(&track, vec![]);
        let full = groom_props(&track, &mut scene).unwrap().trees;

        track.metadata = Some(crate::track_data::TrackMetadata {
            environment_type: Some("desert".to_string()),
            ..Default::default()
        });
        let mut scene = scene_with(&track, vec![]);
        let half = groom_props(&track, &mut scene).unwrap().trees;
        assert!(
            half > full / 3 && half < full * 2 / 3,
            "desert {half} vs full {full}"
        );
    }

    #[test]
    fn generated_props_are_relaid_not_duplicated() {
        let track = track();
        let mut scene = scene_with(&track, vec![]);
        let first = groom_props(&track, &mut scene).unwrap();
        // Nudge one tree and one barrier: their passes must lay them back
        // in place without growing the scene.
        let tree = scene
            .props
            .iter()
            .position(|p| p.kind == PropKind::Tree)
            .unwrap();
        scene.props[tree].x += 3.0;
        let barrier = scene
            .props
            .iter()
            .position(|p| p.kind == PropKind::Barrier)
            .unwrap();
        scene.props.remove(barrier);
        let second = groom_props(&track, &mut scene).unwrap();
        assert!(second.trees_rebuilt && second.barriers_rebuilt);
        assert!(!second.boards_rebuilt && !second.walls_rebuilt);
        assert_eq!(second.trees, first.trees);
        assert_eq!(second.barriers, first.barriers);
        assert!(scene.validate().is_ok());
    }

    /// The Nordschleife's style: German guard rail close to the road,
    /// chevrons round the hairpins and kilometre boards instead of braking
    /// boards and hoardings, a denser forest nearer the road, and a
    /// second groom that changes nothing.
    #[test]
    fn the_nordschleife_is_groomed_in_its_own_style() {
        let track = track();
        let mut scene = AtsScene::new_for_track(&track, "Mordschleife.yaml");
        groom_scene(&track, &mut scene).unwrap();

        let rails: Vec<&Prop> = of_kind(&scene, PropKind::Barrier);
        assert!(!rails.is_empty());
        assert!(
            rails.iter().all(|p| !p.asset.starts_with("armco")),
            "armco laid in the vangrail style"
        );
        assert!(rails.iter().any(|p| p.asset == "vangrail_4m"));
        assert!(rails.iter().any(|p| p.asset == "vangrail_4m_triple"));
        assert!(
            !rails.iter().any(|p| p.asset.starts_with("tecpro")),
            "Tecpro in the vangrail style"
        );
        // Close to the road: 6 m half width, the rail 3 m past the edge on
        // the straights.
        let path = CenterlinePath::from_track(&track).unwrap();
        let (_, lat, _) = nearest_cross_section(&path, 400.0, -9.0);
        let nearest_rail = rails
            .iter()
            .map(|p| nearest_cross_section(&path, p.x, p.y).1.abs())
            .fold(f32::MAX, f32::min);
        assert!(nearest_rail < 10.0, "nearest rail {nearest_rail} m ({lat})");

        let boards = of_kind(&scene, PropKind::Board);
        assert!(
            boards.iter().any(|p| p.asset.starts_with("chevron_")),
            "no chevrons"
        );
        let km: Vec<_> = boards.iter().filter(|p| p.asset == "km_marker").collect();
        assert_eq!(km.len(), (path.total_length_m() / 1000.0).floor() as usize);
        assert_eq!(km[0].text.as_deref(), Some("km1"));
        assert!(!boards.iter().any(|p| p.asset.starts_with("hoarding")));
        assert!(of_kind(&scene, PropKind::Sign)
            .iter()
            .all(|p| !BOARDS.iter().any(|(_, a, _)| *a == p.asset)));
        // Every chevron points the way its corner turns: this track turns
        // left only, so every chevron is a left one, on the right.
        assert!(boards
            .iter()
            .filter(|p| p.asset.starts_with("chevron_"))
            .all(|p| p.asset == "chevron_left"));

        let mut plain = AtsScene::new_for_track(&track, "Groom.yaml");
        groom_scene(&track, &mut plain).unwrap();
        let trees = |s: &AtsScene| s.props.iter().filter(|p| p.kind == PropKind::Tree).count();
        assert!(
            trees(&scene) > trees(&plain),
            "{} vs {}",
            trees(&scene),
            trees(&plain)
        );

        assert!(scene.pit_lane.is_none(), "a pit lane was generated");

        let first = scene.clone();
        let second = groom_scene(&track, &mut scene).unwrap();
        assert!(!second.changed(), "second pass changed: {second:?}");
        assert_eq!(scene, first);
        assert!(scene.validate().is_ok());
    }

    #[test]
    fn grooming_is_idempotent() {
        let track = track();
        let mut scene = scene_with(
            &track,
            vec![
                prop(PropKind::TireWall, 350.0, 40.0, 0.0), // removed (straight)
                prop(PropKind::TireWall, 900.0, 100.0, 0.0), // pulled in (corner)
                prop(PropKind::Building, 350.0, 60.0, 10.0),
                prop(PropKind::Tree, 350.0, -40.0, 3.0),
            ],
        );
        assert!(groom_scene(&track, &mut scene).unwrap().changed());
        let after_first = scene.clone();
        let second = groom_scene(&track, &mut scene).unwrap();
        assert!(!second.changed(), "second pass changed: {second:?}");
        assert_eq!(scene, after_first);
        assert!(scene.validate().is_ok());
    }

    #[test]
    fn boards_snap_onto_the_nearest_barrier_run() {
        let track = track();
        // Mid-straight, where the armco pass lays a rail 7 m off the edge
        // (6 m half width): the board starts 20 m out and comes in behind it.
        let mut scene = scene_with(&track, vec![prop(PropKind::Board, 400.0, 20.0, 0.0)]);
        groom_props(&track, &mut scene).unwrap();
        let board = of_kind(&scene, PropKind::Board)[0];
        let rail = scene
            .props
            .iter()
            .filter(|p| p.kind == PropKind::Barrier)
            .min_by(|a, b| {
                (a.x - board.x)
                    .hypot(a.y - board.y)
                    .total_cmp(&(b.x - board.x).hypot(b.y - board.y))
            })
            .expect("armco was laid");
        assert!(
            (board.y - (rail.y + BOARD_BEHIND_BARRIER_M)).abs() < 0.05,
            "board y {} vs rail y {}",
            board.y,
            rail.y
        );
        assert!(
            (board.x - 400.0).abs() < 0.5,
            "board keeps its station: {}",
            board.x
        );
        assert!(yaw_distance(board.yaw_rad, 0.0) < 1e-3);

        let before = scene.clone();
        let again = groom_props(&track, &mut scene).unwrap();
        assert_eq!(scene, before);
        assert!(!again.changed(), "{again:?}");
    }

    #[test]
    fn fences_stand_behind_the_wall_line() {
        let track = track();
        let mut scene = scene_with(&track, vec![prop(PropKind::Fence, 400.0, 30.0, 5.0)]);
        groom_props(&track, &mut scene).unwrap();
        let fence = of_kind(&scene, PropKind::Fence)[0];
        // No runoff authored: the wall line is the verge offset.
        let expected = 6.0 + VERGE_OFFSET_M + FENCE_BEHIND_WALL_M;
        assert!(
            (fence.y - expected).abs() < 0.05,
            "fence y {} vs {expected}",
            fence.y
        );
        assert!(
            fence.z.abs() < 0.5,
            "seated on the flat ground: {}",
            fence.z
        );
        let before = scene.clone();
        assert!(!groom_props(&track, &mut scene).unwrap().changed());
        assert_eq!(scene, before);
    }

    #[test]
    fn bridges_pits_and_sky_props_are_never_pushed() {
        let track = track();
        let mut bridge = prop(PropKind::Bridge, 400.0, 0.0, 3.0);
        bridge.yaw_rad = 0.0;
        let blimp = prop(PropKind::Sky, 400.0, 0.0, 150.0);
        let garage = prop(PropKind::Pit, 400.0, 2.0, 0.0);
        let mut scene = scene_with(&track, vec![bridge, blimp, garage]);
        let report = groom_props(&track, &mut scene).unwrap();
        assert_eq!(report.pushed, 0);
        assert!(report.deleted.is_empty());
        let bridge = of_kind(&scene, PropKind::Bridge)[0];
        assert_eq!(
            (bridge.x, bridge.y),
            (400.0, 0.0),
            "bridge stays on the road"
        );
        assert!(
            bridge.z.abs() < 0.05,
            "bridge takes the road height: {}",
            bridge.z
        );
        let blimp = of_kind(&scene, PropKind::Sky)[0];
        assert_eq!(
            (blimp.x, blimp.y, blimp.z),
            (400.0, 0.0, 150.0),
            "altitude kept"
        );
        let garage = of_kind(&scene, PropKind::Pit)[0];
        assert_eq!(
            (garage.x, garage.y, garage.z),
            (400.0, 2.0, 0.0),
            "pit left alone"
        );
    }

    #[test]
    fn attractions_are_pushed_clear_by_their_footprint() {
        let track = track();
        let mut scene = scene_with(&track, vec![prop(PropKind::Attraction, 400.0, 10.0, 0.0)]);
        groom_props(&track, &mut scene).unwrap();
        let wheel = of_kind(&scene, PropKind::Attraction)[0];
        let path = CenterlinePath::from_track(&track).unwrap();
        let (s, lat, _) = nearest_cross_section(&path, wheel.x, wheel.y);
        let needed = prop_lat_clearance(&s, lat, prop_radius(PropKind::Attraction));
        assert!(lat.abs() >= needed - 0.05, "lat {lat} < needed {needed}");
    }
}
