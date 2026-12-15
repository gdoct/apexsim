//! 3D Physics Engine for Racing Simulation
//!
//! This module implements a realistic 3D vehicle physics simulation with:
//! - Full 3D position and orientation tracking
//! - Weight transfer (longitudinal and lateral)
//! - Pacejka-inspired tire model
//! - Suspension simulation with spring/damper dynamics
//! - Aerodynamic forces (drag and downforce)
//! - Track surface interaction (grip, elevation, banking)
//! - Engine and drivetrain simulation

use crate::curbs::CurbQuery as _;
use crate::data::*;
use crate::feedback::{ContactSurface, FeedbackTick};
use crate::ground::GroundQuery as _;
use crate::road_mesh::RoadMesh;
use crate::walls::{WallKind, WallSegmentKind as _, Walls};
use std::collections::HashMap;
use std::f32::consts::PI;
use tracing::debug;
/// Gravity constant (m/s²)
pub(crate) const GRAVITY: f32 = 9.81;

/// Air density at sea level (kg/m³)
pub const AIR_DENSITY: f32 = 1.225;

/// Minimum speed threshold for calculations (m/s)
const MIN_SPEED_THRESHOLD: f32 = 0.1;
/// The pit limiter brakes a car over the lane's limit by more than this, m/s,
/// harder the further over (full at `LIMITER_BRAKE_SPAN_MPS` more), never
/// past `LIMITER_BRAKE_MAX` of the pedal.
const LIMITER_BRAKE_FROM_MPS: f32 = 1.0;
const LIMITER_BRAKE_SPAN_MPS: f32 = 6.0;
const LIMITER_BRAKE_MAX: f32 = 0.6;

/// Height above track surface before considered airborne (m)
const AIRBORNE_HEIGHT_THRESHOLD_M: f32 = 0.05;

/// Minimum upward speed to keep airborne state (m/s)
const AIRBORNE_VERTICAL_SPEED_THRESHOLD_MPS: f32 = 0.1;

/// Extra lateral margin beyond track width where centerline elevation remains valid for airborne checks
const SURFACE_QUERY_LATERAL_MARGIN_M: f32 = 5.0;

/// Per-wheel physics state for intermediate calculations
#[derive(Debug, Clone, Copy, Default)]
pub struct WheelState {
    pub load_n: f32,                 // Vertical load on this wheel
    pub slip_ratio: f32,             // Longitudinal slip
    pub slip_angle_rad: f32,         // Lateral slip angle
    pub grip_force_x: f32,           // Longitudinal grip force
    pub grip_force_y: f32,           // Lateral grip force
    pub contact_z: f32,              // Ground contact elevation
    pub suspension_compression: f32, // Current compression (m)
    pub suspension_velocity_mps: f32,
    pub spring_force_n: f32,
    pub damper_force_n: f32,
    /// Road, curb or off track under this tyre (driver feedback only;
    /// tarmac run-off reads as road there — it is smooth).
    pub surface: ContactSurface,
    /// Past the curb band: off the track for the lap, whatever it is
    /// made of. What the track limits count.
    pub off_track: bool,
    /// Grip of the surface under this tyre, as a multiplier on the tyre's
    /// own coefficient: the class's figure for the track (weather-scaled),
    /// times the road mesh surface's friction where there is one.
    pub grip_modifier: f32,
    /// On the grass, gravel or sand (`RoadContact::Off`), and which: this
    /// tyre is held back by that ground's rolling resistance at its own
    /// patch (`OffGround::rolling_resistance`).
    pub soft_ground: Option<OffGround>,
}

/// A tyre's contact with the ground before the suspension is solved: where
/// it sits on the body, the height of the ground under it and what that
/// ground is.
#[derive(Debug, Clone, Copy)]
struct WheelContact {
    /// Body frame: +x forward of the CoG, +y left.
    local_x: f32,
    local_y: f32,
    contact_z: f32,
    contact: RoadContact,
    /// The ground under an `Off` tyre (grass elsewhere).
    ground: OffGround,
    grip_modifier: f32,
    /// Water on the road under this tyre (`crate::road_state`'s sample
    /// at the wheel), and the marbles lying there.
    water: f32,
    marbles: f32,
    /// The snow cover and the ice on the ground this tyre stands on: the
    /// racing surface's, the run-off's or the lane's, or the verge's.
    snow: f32,
    ice: f32,
}

/// The plane the body settles on over its four contact patches, in the
/// body frame: `z = z0 + a·x + b·y` with x forward and y left, so `a` is
/// the tangent of the pitch (nose up positive) and `b` that of the ground's
/// rise to the left (roll is `-atan(b)`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct ContactPlane {
    z0: f32,
    a: f32,
    b: f32,
}

impl ContactPlane {
    fn z_at(&self, x: f32, y: f32) -> f32 {
        self.z0 + self.a * x + self.b * y
    }

    /// The horizontal pull of gravity along the plane, per unit mass, in
    /// the body frame: `-g·∇z / (1 + |∇z|²)`, the in-plane component of
    /// gravity projected back onto the ground plane the car is integrated
    /// in (`g·sinθ·cosθ` down the fall line).
    fn gravity_pull(&self) -> (f32, f32) {
        let k = -GRAVITY / (1.0 + self.a * self.a + self.b * self.b);
        (k * self.a, k * self.b)
    }
}

/// Where a rigid body on four springs settles over its contact patches:
/// the plane through them that least-squares the spring deflections,
/// weighted by each corner's rate. For four points on one plane (a grade,
/// a bank, both) that is the plane itself and every corner is compressed
/// alike; a single raised patch (a curb, a bump) is shared out as the
/// chassis's roll and pitch plus a twist that loads that wheel and its
/// diagonal. Degenerate layouts (all weight on one line) fall back to a
/// level plane through the weighted mean height.
fn fit_contact_plane(points: &[(f32, f32, f32, f32); 4]) -> ContactPlane {
    let sw: f32 = points.iter().map(|p| p.3).sum();
    if sw <= 0.0 {
        let z = points.iter().map(|p| p.2).sum::<f32>() / 4.0;
        return ContactPlane {
            z0: z,
            a: 0.0,
            b: 0.0,
        };
    }
    let mean =
        |f: fn(&(f32, f32, f32, f32)) -> f32| points.iter().map(|p| p.3 * f(p)).sum::<f32>() / sw;
    let (xc, yc, zc) = (mean(|p| p.0), mean(|p| p.1), mean(|p| p.2));
    let (mut sxx, mut syy, mut sxy, mut sxz, mut syz) = (0.0f32, 0.0, 0.0, 0.0, 0.0);
    for &(x, y, z, w) in points {
        let (dx, dy, dz) = (x - xc, y - yc, z - zc);
        sxx += w * dx * dx;
        syy += w * dy * dy;
        sxy += w * dx * dy;
        sxz += w * dx * dz;
        syz += w * dy * dz;
    }
    let det = sxx * syy - sxy * sxy;
    let (a, b) = if det.abs() > 1e-9 * (sxx * syy).max(1e-12) {
        ((sxz * syy - syz * sxy) / det, (syz * sxx - sxz * sxy) / det)
    } else {
        (0.0, 0.0)
    };
    ContactPlane {
        z0: zc - a * xc - b * yc,
        a,
        b,
    }
}

/// Complete intermediate physics state for a vehicle
#[derive(Debug, Clone, Default)]
pub struct VehiclePhysicsState {
    pub front_left: WheelState,
    pub front_right: WheelState,
    pub rear_left: WheelState,
    pub rear_right: WheelState,

    // Forces in vehicle frame
    pub total_force_x: f32, // Forward (+) / Backward (-)
    pub total_force_y: f32, // Left (-) / Right (+)
    pub total_force_z: f32, // Up (+) / Down (-)

    // Moments
    pub yaw_moment: f32,
    pub pitch_moment: f32,
    pub roll_moment: f32,
}

/// Track context information at the car's current position
#[derive(Debug, Clone, Default)]
pub struct TrackContext {
    pub nearest_point: usize,
    pub elevation: f32,
    pub banking_rad: f32,
    pub slope_rad: f32,
    pub heading_rad: f32,
    pub lateral_offset: f32,
    pub is_on_track: bool,
    pub surface_type: SurfaceType,
    pub grip_modifier: f32,
    pub width_left: f32,
    pub width_right: f32,
}

/// Ground sample under a point: the centerline's frame (nearest point,
/// lateral, heading, widths) with the height, slope, banking and, when the
/// track has a road mesh, the surface class from the triangle under it.
#[derive(Debug, Clone, Copy)]
struct SurfaceQuerySample {
    nearest_point: usize,
    elevation: f32,
    banking_rad: f32,
    slope_rad: f32,
    heading_rad: f32,
    lateral_offset: f32,
    width_left: f32,
    width_right: f32,
    surface_type: SurfaceType,
    grip_modifier: f32,
    /// What the road mesh says is here; `None` on the centerline backend
    /// and wherever the mesh has nothing under the point.
    mesh: Option<MeshHit>,
    /// Past the road edge and on the pit lane's own strip
    /// (`TrackConfig::pit_lane`): how the centerline backend, which knows
    /// nothing beyond the road and its bands, tells the lane from the grass.
    on_pit_lane: bool,
}

/// The road mesh's verdict on a point: its contact class and the
/// surface's grip multiplier.
#[derive(Debug, Clone, Copy)]
struct MeshHit {
    contact: RoadContact,
    friction: f32,
    /// What an `Off` surface is (`RoadMesh::ground`).
    ground: OffGround,
}

/// Update car physics for one simulation tick - main 3D physics function
/// Fastest a damper shaft is allowed to move, m/s. A real damper rarely
/// sees 3; this only trims the geometric spikes described at its use.
const MAX_DAMPER_SPEED_MPS: f32 = 6.0;

pub fn update_car_3d(
    state: &mut CarState,
    config: &CarConfig,
    input: &PlayerInputData,
    track: &TrackConfig,
    dt: f32,
) {
    // An undrivable car stands where it stopped: no physics, and no motion
    // left on it for the telemetry, the HUD and the client's marshals to read.
    if !state.damage.is_drivable {
        state.vel_x = 0.0;
        state.vel_y = 0.0;
        state.vel_z = 0.0;
        state.speed_mps = 0.0;
        state.angular_vel_yaw = 0.0;
        return;
    }
    // A car in its box is being worked on, or a recovered one is waiting
    // out its hold: held where it stands (`crate::pit`, `crate::recovery`).
    if state.pit.servicing || state.recovery.is_some() {
        state.vel_x = 0.0;
        state.vel_y = 0.0;
        state.vel_z = 0.0;
        state.speed_mps = 0.0;
        state.angular_vel_yaw = 0.0;
        state.throttle_input = 0.0;
        state.brake_input = 1.0;
        return;
    }

    // Automatic gearbox: a manual shift from the driver always wins, the
    // box only fills in when none was sent this tick.
    let auto_gear = if state.auto_gearbox && input.gear.is_none() {
        auto_gear_selection(state, config, input, dt)
    } else {
        None
    };
    let mut auto_input = PlayerInputData {
        gear: input.gear.or(auto_gear),
        ..*input
    };
    // In reverse the automatic box drives on the brake pedal and brakes on
    // the throttle: the throttle always means forwards, the brake always
    // means stop or back up. Keyed on the gear driving this tick, since a
    // requested shift only lands at the end of it.
    if state.auto_gearbox && state.gear < 0 {
        std::mem::swap(&mut auto_input.throttle, &mut auto_input.brake);
    }
    // The pit limiter: between the lane's lines the throttle fades out over
    // the last metre per second below the limit and is gone above it. A car
    // that crosses the entry line too fast is braked down to the limit:
    // nothing else (there are no penalties) stops a driver who drives the
    // lane themselves from racing past the crews.
    if state.pit.limiter {
        if let Some(lane) = &track.pit_lane {
            let margin = lane.speed_limit_mps - state.speed_mps;
            auto_input.throttle *= margin.clamp(0.0, 1.0);
            let over = -margin - LIMITER_BRAKE_FROM_MPS;
            if over > 0.0 {
                auto_input.brake = auto_input
                    .brake
                    .max((over / LIMITER_BRAKE_SPAN_MPS).min(LIMITER_BRAKE_MAX));
            }
        }
    }
    // Race control's pace (a formation lap, `crate::race_start`): held to
    // it the way the pit limiter holds a car in the lane.
    if state.speed_cap_mps > 0.0 {
        let margin = state.speed_cap_mps - state.speed_mps;
        auto_input.throttle *= margin.clamp(0.0, 1.0);
        let over = -margin - LIMITER_BRAKE_FROM_MPS;
        if over > 0.0 {
            auto_input.brake = auto_input
                .brake
                .max((over / LIMITER_BRAKE_SPAN_MPS).min(LIMITER_BRAKE_MAX));
        }
    }
    let input = &auto_input;

    // The DRS flap: open while the driver holds the button where the rules
    // allow it (`crate::drs`), shut the moment the brake goes on.
    state.drs_open = state.drs_allowed && input.drs && input.brake < crate::drs::DRS_BRAKE_CLOSE;

    // Keep fuel capacity in sync with config (for moddable cars)
    state.fuel_capacity_liters = config.fuel.capacity_liters;
    state.fuel_liters = state.fuel_liters.min(state.fuel_capacity_liters);

    // A car nobody sent out on a set of tyres starts on warm ones: the
    // car's reference compound, or the tyre the rain or the snow calls for.
    if !state.tyres_fitted {
        let water = track.track_surface.water;
        let snow = crate::road_state::RoadState::line_snow_of(track);
        let compound = config
            .tire_config
            .weather_compound_in(water, snow)
            .unwrap_or(config.tire_config.reference_compound());
        let optimum = crate::tyre_thermal::optimum_c(
            &config.tire_config,
            config.tire_config.compound(compound),
        );
        crate::tyre_thermal::fit(state, &config.tire_config, optimum, compound, water);
        let warm = crate::brakes::start_temperature_c(
            config.brake_material,
            track.track_surface.air_temperature_c,
            false,
            true,
        );
        crate::brakes::fit(state, warm);
    }

    // 1. Get track context at current position (windowed search seeded by
    // the previous tick's cached index; cache updated for wheel queries)
    let track_ctx = get_track_context(state, track);
    state.nearest_centerline_idx = Some(track_ctx.nearest_point as u32);
    state.is_on_track = track_ctx.is_on_track;
    state.current_surface = track_ctx.surface_type;
    state.surface_grip_modifier = track_ctx.grip_modifier;
    state.lateral_offset_m = track_ctx.lateral_offset;

    // 2. Calculate static weight distribution. The fuel in the tank rides
    // on top of the car's dry mass, and where the tank sits moves the
    // centre of gravity as it drains.
    let (mass, front_share) = config.laden(state.fuel_liters);
    let total_weight = mass * GRAVITY;
    let (static_front_weight, static_rear_weight) =
        calculate_static_weight_distribution(front_share, total_weight);
    let (front_axle_x, rear_axle_x) = axle_positions_at(config, front_share);

    // 3. Calculate aerodynamic forces
    // Where the car rides (`crate::aero`): each axle's static height less
    // last tick's load change over its springs.
    let (ride_front, ride_rear) = if state.speed_mps > MIN_SPEED_THRESHOLD {
        crate::aero::ride_heights(
            config,
            state.weight_front_left_n + state.weight_front_right_n - static_front_weight,
            state.weight_rear_left_n + state.weight_rear_right_n - static_rear_weight,
        )
    } else {
        (
            config.aero.ride_height_front_m,
            config.aero.ride_height_rear_m,
        )
    };
    // The car's attitude to the air (`crate::aero::Posture`): running
    // sideways or rolled over costs a sensitive car downforce, and a floor
    // near its stall height at speed porpoises. The body slip is read from
    // the car's own velocity, the roll from last tick's cornering.
    let (cos_yaw0, sin_yaw0) = (state.yaw_rad.cos(), state.yaw_rad.sin());
    let v_long0 = state.vel_x * cos_yaw0 + state.vel_y * sin_yaw0;
    let v_lat0 = -state.vel_x * sin_yaw0 + state.vel_y * cos_yaw0;
    let body_slip_deg = if v_long0.abs() > 5.0 {
        (v_lat0 / v_long0.abs()).atan().to_degrees()
    } else {
        0.0
    };
    let roll_deg = crate::geometry::body_roll_rad(config, mass, state.g_forces.lateral_g * GRAVITY)
        .to_degrees();
    let (porpoise_phase, porpoise_amp, porpoise) = crate::aero::step_porpoising(
        &config.aero,
        state.porpoise_phase,
        state.porpoise_amp,
        0.5 * (ride_front + ride_rear),
        state.speed_mps,
        dt,
    );
    state.porpoise_phase = porpoise_phase;
    state.porpoise_amp = porpoise_amp;
    let posture = crate::aero::Posture {
        yaw_deg: body_slip_deg,
        roll_deg,
        porpoise,
    };
    // What telemetry shows of the ride height swings with the porpoising.
    let bounce = if crate::aero::PORPOISE_MAX_SWING > 0.0 {
        porpoise * crate::aero::PORPOISE_HEIGHT_SWING_M / crate::aero::PORPOISE_MAX_SWING
    } else {
        0.0
    };
    state.ride_height_front_m = (ride_front - bounce).max(0.0);
    state.ride_height_rear_m = (ride_rear - bounce).max(0.0);
    let air = calculate_aerodynamic_forces(
        state,
        config,
        &track.track_surface,
        ride_front,
        ride_rear,
        posture,
    );
    let (downforce_front, downforce_rear) = (air.downforce_front, air.downforce_rear);
    state.drag_force_n = air.drag;
    state.aero_load_share = air.load_share;
    let cooling_air_mps = air.cooling_air_mps;
    state.downforce_front_n = downforce_front;
    state.downforce_rear_n = downforce_rear;

    // 4. Calculate engine torque and RPM. A turbo's spool chases the
    // throttle first, so the torque this tick has the boost it has built.
    if let Some(turbo) = &config.engine.turbo {
        state.turbo_spool = turbo.spool_toward(state.turbo_spool, input.throttle, dt);
    }
    // The air it breathes, and the heat it can shed (`engine_heat`: past
    // its limit a hot engine protects itself).
    let breath = track.track_surface.air_density_ratio;
    let heat_limit = crate::engine_heat::power_factor(state.water_temp_c)
        * crate::damage::engine_power_factor(&state.felt_damage());
    let (engine_torque, engine_rpm, combustion_torque) =
        calculate_engine_output(state, config, input, breath, heat_limit, dt);
    state.engine_rpm = engine_rpm;
    // Revs the gearbox forces past the limit (a missed downshift) hurt it
    // (`crate::damage`). Top gear is left out: a tow down a hill spins it
    // past the limiter with nobody to blame.
    let top_gear = config
        .gear_ratios
        .iter()
        .skip(1)
        .filter(|&&g| g > 0.0)
        .count() as i8;
    let forced = if state.gear > 0 && state.gear < top_gear {
        geared_rpm(state, config) / config.max_engine_rpm.max(1.0)
    } else {
        0.0
    };
    let over_rev = crate::damage::over_rev_damage(forced, dt) * state.engine_damage_scale();
    state.damage.hurt_engine(over_rev);
    // What the dash and the HUD warn with: the over-rev itself, and whether
    // the next gear down would be one.
    state.over_rev_ratio = if forced > 1.0 { forced } else { 0.0 };
    state.downshift_risk = state.gear > 1
        && config
            .gear_ratios
            .get(state.gear as usize - 1)
            .is_some_and(|ratio| {
                let wheel_rpm = state.speed_mps / (2.0 * PI * config.wheel_radius_m) * 60.0;
                wheel_rpm * ratio.abs() * config.final_drive_ratio > config.max_engine_rpm
            });
    state.shift_refused_s = (state.shift_refused_s - dt).max(0.0);
    // And every revolution wears it a little, the top of the rev range most:
    // wear a pit stop's repair leaves in place.
    let wear = crate::damage::engine_wear(engine_rpm / config.max_engine_rpm.max(1.0), dt)
        * state.engine_damage_scale();
    state.damage.wear_engine(wear);

    // 4b. Hybrid system: electric motor assist + brake regeneration
    let lap_share = state.track_progress / crate::laps::track_length_m(track).max(1.0);
    let motor = crate::hybrid::update(state, config, input, engine_rpm, lap_share, dt);
    let motor_torque = motor.crank_torque_nm;

    // 5. Calculate wheel torques from drivetrain. A partially released
    // clutch transmits proportionally less torque.
    let clutch = input.clutch.unwrap_or(state.clutch_input).clamp(0.0, 1.0);
    let crank_torque = (engine_torque + motor_torque) * clutch;
    let (drive_torque_front, drive_torque_rear) =
        calculate_drive_torques(crank_torque, config, state.gear);
    // A front-axle motor (`[hybrid] axle = "front"`) drives the front
    // wheels directly, ahead of the clutch and the gearbox.
    let drive_torque_front = if motor.front_axle_torque_nm != 0.0 {
        drive_torque_front + motor.front_axle_torque_nm
    } else {
        drive_torque_front
    };

    // 6. Calculate brake forces. The pedal asks for a deceleration; the
    // hybrid's recovery takes its share of it off the driven axle's
    // hydraulics under brake-by-wire (`crate::hybrid`), or brakes on top
    // of them without it. Each corner's pads grip by their temperature,
    // their kind and their wear (`crate::brakes`).
    let brake_force = input.brake * config.max_brake_force_n;
    let (front_drive_share, rear_drive_share) = match config.drivetrain {
        Drivetrain::FWD => (1.0, 0.0),
        Drivetrain::RWD => (0.0, 1.0),
        Drivetrain::AWD => config.awd_shares(),
    };
    let regen_force_n = if state.speed_mps > 3.0 {
        motor.regen_w.max(0.0) / state.speed_mps
    } else {
        0.0
    };
    // The motor recovers through what it drives: the driven axles for a
    // crank motor, the front axle for a front one.
    let (front_motor_share, rear_motor_share) = match config.hybrid.axle {
        HybridAxle::Crank => (front_drive_share, rear_drive_share),
        HybridAxle::Front => (1.0, 0.0),
    };
    let regen_axle = [
        regen_force_n * front_motor_share,
        regen_force_n * rear_motor_share,
    ];
    let asked_axle = [
        brake_force * config.brake_bias_front,
        brake_force * (1.0 - config.brake_bias_front),
    ];
    let hydraulic_axle = if config.hybrid.brake_by_wire {
        let offset = crate::hybrid::bbw_offset_n(state, config, regen_axle, dt);
        [
            (asked_axle[0] - offset[0]).max(0.0),
            (asked_axle[1] - offset[1]).max(0.0),
        ]
    } else {
        asked_axle
    };
    let pad_grip: [f32; 4] = std::array::from_fn(|i| {
        config.brake_material.friction_of(
            config.brake_pads,
            state.brake_temp_c[i],
            state.brake_wear_pct[i],
        ) * crate::brakes::disc_friction(state.brake_disc_wear_pct[i])
    });
    // What the pads deliver at each wheel, and the whole braking force the
    // tyre is asked for (the motor's share on top).
    let pads_force: [f32; 4] = std::array::from_fn(|i| hydraulic_axle[i / 2] / 2.0 * pad_grip[i]);
    let mut brake_wheel: [f32; 4] =
        std::array::from_fn(|i| pads_force[i] + regen_axle[i / 2] / 2.0);
    // The handbrake: a cable to the rear callipers, on top of the pedal's
    // share, hard enough to lock the rear tyres (and out of ABS's reach: see
    // `rear_abs` below).
    if input.handbrake {
        let held = config.max_brake_force_n * HANDBRAKE_SHARE / 2.0;
        brake_wheel[2] += held;
        brake_wheel[3] += held;
    }

    // 7. Calculate weight transfer.
    // Deliberately uses the PREVIOUS tick's accelerations (g_forces are
    // written at the end of each tick): loads depend on forces which depend
    // on loads, so a same-tick solution would need fixed-point iteration.
    // At 420 Hz the one-tick (2.4 ms) lag is a stable, standard approximation.
    let longitudinal_accel = state.g_forces.longitudinal_g * GRAVITY;
    let lateral_accel = state.g_forces.lateral_g * GRAVITY;

    let (weight_transfer_long, weight_transfer_lat_front, weight_transfer_lat_rear) =
        calculate_weight_transfer(config, longitudinal_accel, lateral_accel, total_weight);

    let prev_fl_compression = state.suspension.front_left_travel_m;
    let prev_fr_compression = state.suspension.front_right_travel_m;
    let prev_rl_compression = state.suspension.rear_left_travel_m;
    let prev_rr_compression = state.suspension.rear_right_travel_m;

    // 8. Calculate individual wheel loads (below, once the ground's
    // curvature along the path is known: a crest unloads the car).
    let suspension_rest_length_m =
        (config.suspension.max_travel_m * 0.5).clamp(0.0, config.suspension.max_travel_m);
    let hub_z = state.pos_z + config.wheel_radius_m;

    let cos_yaw = state.yaw_rad.cos();
    let sin_yaw = state.yaw_rad.sin();

    // Per-wheel contact. Each tyre asks the ground under its own patch for
    // its height and what it is standing on: the road mesh's triangle when
    // the track drives on one, the centerline formula otherwise. The hub it
    // asks from rides on the body's attitude from the previous tick, so a
    // wheel on a bridge deck keeps finding the deck.
    let (prev_pitch_slope, prev_roll_slope) = (state.pitch_rad.tan(), -state.roll_rad.tan());
    // The road under each tyre (`crate::road_state`): the water, rubber
    // and marbles where the tyre is on the lap, against the road the
    // session's grip was baked for; a track without a road state grips as
    // baked.
    let road_under = |local_x: f32, local_y: f32| -> crate::road_state::RoadSample {
        match track.road_state.as_ref() {
            Some(road) => {
                let station = state.track_progress + local_x;
                // `lateral_offset` is positive to the right; +y is left.
                let lateral = track_ctx.lateral_offset - local_y;
                if state.pit.in_lane {
                    // The lane's own cover, at the car's place along it.
                    road.sample_in_lane(station, lateral, state.pit.lane_station_m + local_x)
                } else {
                    road.sample(station, lateral)
                }
            }
            None => crate::road_state::RoadSample::baked(
                track.track_surface.water,
                track.track_surface.baked_snow,
            ),
        }
    };
    let contact_under = |local_x: f32, local_y: f32| -> WheelContact {
        let world_x = state.pos_x + local_x * cos_yaw - local_y * sin_yaw;
        let world_y = state.pos_y + local_x * sin_yaw + local_y * cos_yaw;
        let hub_ref = hub_z + local_x * prev_pitch_slope + local_y * prev_roll_slope;
        let road = road_under(local_x, local_y);
        let water = road.water;
        let marbles = road.marbles;
        // Wheels sit within a couple meters of the car: the car's own
        // nearest index is an excellent hint.
        let sample = query_track_surface(
            track,
            world_x,
            world_y,
            Some(track_ctx.nearest_point),
            hub_ref,
        );
        match sample {
            Some(s) => {
                let ctx = track_context_of(track, &s);
                let (contact, ground) = surface_contact(track, &s);
                // Grass is not a uniform surface: each tyre finds its own
                // patch, so two wheels on it never grip alike.
                let patch = if contact == RoadContact::Off {
                    grass_grip_patch(world_x, world_y)
                } else {
                    1.0
                };
                // The road's state on the racing surface, the water alone
                // on asphalt nobody races on, the grass's own wetness.
                let (wet, snow, ice) = match contact {
                    RoadContact::Off => (road.off_grip, road.verge_snow, 0.0),
                    RoadContact::Curb => (road.grip * road.curb_grip, road.snow, road.ice),
                    RoadContact::Road => (road.grip, road.snow, road.ice),
                    RoadContact::Runoff | RoadContact::PitLane => {
                        (road.wet_grip, road.paved_snow, road.paved_ice)
                    }
                };
                WheelContact {
                    local_x,
                    local_y,
                    contact_z: s.elevation,
                    contact,
                    ground,
                    grip_modifier: ctx.grip_modifier * patch * wet,
                    water,
                    marbles,
                    snow,
                    ice,
                }
            }
            None => WheelContact {
                local_x,
                local_y,
                contact_z: track_ctx.elevation,
                contact: RoadContact::Road,
                ground: OffGround::Grass,
                grip_modifier: track_ctx.grip_modifier * road.grip,
                water,
                marbles,
                snow: road.snow,
                ice: road.ice,
            },
        }
    };
    // What the road under the car is worth against the road the session
    // was planned on: what the AI drives to on a drying line or in a puddle.
    let centre = road_under(0.0, 0.0);
    state.surface_grip_share = centre.grip;
    // And what the fitted tyre's bite on its snow and ice adds to it, with
    // the studs the set has left.
    let studs_lost = state.tires.each().iter().map(|t| t.studs_lost).sum::<f32>() / 4.0;
    state.snow_tyre_share = config
        .tire_config
        .compound(state.tyre_compound)
        .snow_factor_with(centre.snow, centre.ice, studs_lost);
    // Body frame: +y is LEFT, so the left wheels sit at +track/2.
    let contacts = [
        contact_under(front_axle_x, config.track_width_front_m / 2.0),
        contact_under(front_axle_x, -config.track_width_front_m / 2.0),
        contact_under(rear_axle_x, config.track_width_rear_m / 2.0),
        contact_under(rear_axle_x, -config.track_width_rear_m / 2.0),
    ];
    // What each tyre runs on, for telemetry.
    state.tyre_water = std::array::from_fn(|i| contacts[i].water);
    state.tyre_marbles = std::array::from_fn(|i| contacts[i].marbles);
    // Where each patch runs on the road, for the passes it lays
    // (`GameSession::update_road`): where it sampled the road just now.
    state.road_work.patch_ahead_m = std::array::from_fn(|i| contacts[i].local_x);
    state.road_work.patch_lateral_m =
        std::array::from_fn(|i| track_ctx.lateral_offset - contacts[i].local_y);

    // The body settles on the plane its four springs agree on: through the
    // contacts on a grade or a bank (every corner compressed alike, so a
    // 3% grade does not park one axle on its bump stop nor a banked road
    // load the lower wheels), twisted over a curb or a bump under one
    // wheel, which then carries more of the load with its diagonal.
    let spring_rates = [
        config.suspension.spring_rate_front_n_per_m,
        config.suspension.spring_rate_front_n_per_m,
        config.suspension.spring_rate_rear_n_per_m,
        config.suspension.spring_rate_rear_n_per_m,
    ];
    let plane = fit_contact_plane(&std::array::from_fn(|i| {
        let c = &contacts[i];
        (c.local_x, c.local_y, c.contact_z, spring_rates[i])
    }));

    // Airborne against the ground the body stands on.
    let lateral_query_limit =
        track_ctx.width_left.max(track_ctx.width_right) + SURFACE_QUERY_LATERAL_MARGIN_M;
    let can_query_surface = track_ctx.lateral_offset.abs() <= lateral_query_limit;
    let mut is_airborne = if can_query_surface {
        if state.pos_z <= plane.z0 {
            false
        } else if state.is_airborne {
            true
        } else {
            state.pos_z > plane.z0 + AIRBORNE_HEIGHT_THRESHOLD_M
                || state.vel_z > AIRBORNE_VERTICAL_SPEED_THRESHOLD_MPS
        }
    } else {
        false
    };
    state.is_airborne = is_airborne;

    // The road's curvature along the path: how fast the ground's gradient
    // under the body changes as the car moves, dotted with the way it moves,
    // is the vertical acceleration the body is given (`vertical_accel_mps2`,
    // positive into the road: a dip loads the car, a crest unloads it, a car
    // at a crest's speed leaves the ground). The gradient is the contact
    // plane's, in the world frame, so it is the surface's own whichever
    // backend found it and however the car points: a crest taken
    // diagonally or a car sliding across one counts, a banked turn (a cone,
    // its gradient turning with the car) loads the car by its lateral
    // acceleration times the bank's slope, and a car yawing on a plain grade
    // is given nothing. The gradient is filtered first and the acceleration
    // after, so a one-tick step where the road mesh's triangles meet does
    // not reach the loads. A car just set down keeps its gradient.
    let crest = {
        let slope = [
            plane.a * cos_yaw - plane.b * sin_yaw,
            plane.a * sin_yaw + plane.b * cos_yaw,
        ];
        let before = [state.ground_slope_f, state.ground_slope_y_f];
        let settled: [f32; 2] = if state.speed_mps < 2.0 {
            slope
        } else {
            let k = (dt / SLOPE_FILTER_S).min(1.0);
            std::array::from_fn(|i| before[i] + (slope[i] - before[i]) * k)
        };
        let raw = if state.speed_mps < 2.0 {
            0.0
        } else {
            path_curvature_accel(before, settled, state.yaw_rad, v_long0, v_lat0, dt)
        };
        state.ground_slope_f = settled[0];
        state.ground_slope_y_f = settled[1];
        let accel = state.vertical_accel_mps2
            + (raw - state.vertical_accel_mps2) * (dt / VERTICAL_ACCEL_FILTER_S).min(1.0);
        state.vertical_accel_mps2 = accel.clamp(
            -MAX_VERTICAL_ACCEL_G * GRAVITY,
            MAX_VERTICAL_ACCEL_G * GRAVITY,
        );
        if state.vertical_accel_mps2 == 0.0 {
            1.0
        } else {
            (1.0 + state.vertical_accel_mps2 / GRAVITY).clamp(0.0, 2.0)
        }
    };
    let front_weight = static_front_weight * crest + downforce_front - weight_transfer_long;
    let rear_weight = static_rear_weight * crest + downforce_rear + weight_transfer_long;

    let sample_wheel_state = |contact: &WheelContact,
                              front: bool,
                              spring_rate_n_per_m: f32,
                              damper_compression: f32,
                              damper_rebound: f32,
                              previous_compression: f32|
     -> WheelState {
        // The hub on the body's plane, at the car's own height: the body
        // standing above the plane (a landing, a crest) extends every wheel.
        let wheel_hub_z = hub_z - plane.z0 + plane.z_at(contact.local_x, contact.local_y);
        let wheel_extension = (wheel_hub_z - contact.contact_z - config.wheel_radius_m).max(0.0);
        let compression =
            (suspension_rest_length_m - wheel_extension).clamp(0.0, config.suspension.max_travel_m);

        // The compression is set by geometry (no wheel mass), so a step in the
        // surface (a kerb edge, a landing) is a spike of step/dt: capped at a
        // damper shaft speed so the load it makes does not grow with the tick
        // rate.
        let compression_velocity = ((compression - previous_compression) / dt.max(1e-4))
            .clamp(-MAX_DAMPER_SPEED_MPS, MAX_DAMPER_SPEED_MPS);
        let damping_coeff = if compression_velocity >= 0.0 {
            damper_compression
        } else {
            damper_rebound
        };

        // Past its bump stop (over a kerb, bottoming out) the wheel carries
        // the stop's force too (`crate::geometry`).
        let spring_force = spring_rate_n_per_m * compression
            + crate::geometry::bump_stop_force_n(
                &config.suspension,
                front,
                compression,
                suspension_rest_length_m,
            );
        let damper_force = damping_coeff * compression_velocity;

        WheelState {
            load_n: (spring_force + damper_force).max(0.0),
            contact_z: contact.contact_z,
            suspension_compression: compression,
            suspension_velocity_mps: compression_velocity,
            spring_force_n: spring_force,
            damper_force_n: damper_force,
            surface: contact.contact.feedback(),
            off_track: contact.contact.off_track(),
            grip_modifier: contact.grip_modifier,
            soft_ground: (contact.contact == RoadContact::Off).then_some(contact.ground),
            ..Default::default()
        }
    };

    let mut wheel_front_left = sample_wheel_state(
        &contacts[0],
        true,
        config.suspension.spring_rate_front_n_per_m,
        config.suspension.damper_compression_front,
        config.suspension.damper_rebound_front,
        prev_fl_compression,
    );
    let mut wheel_front_right = sample_wheel_state(
        &contacts[1],
        true,
        config.suspension.spring_rate_front_n_per_m,
        config.suspension.damper_compression_front,
        config.suspension.damper_rebound_front,
        prev_fr_compression,
    );
    let mut wheel_rear_left = sample_wheel_state(
        &contacts[2],
        false,
        config.suspension.spring_rate_rear_n_per_m,
        config.suspension.damper_compression_rear,
        config.suspension.damper_rebound_rear,
        prev_rl_compression,
    );
    let mut wheel_rear_right = sample_wheel_state(
        &contacts[3],
        false,
        config.suspension.spring_rate_rear_n_per_m,
        config.suspension.damper_compression_rear,
        config.suspension.damper_rebound_rear,
        prev_rr_compression,
    );

    let any_wheel_contact = wheel_front_left.suspension_compression > 0.001
        || wheel_front_right.suspension_compression > 0.001
        || wheel_rear_left.suspension_compression > 0.001
        || wheel_rear_right.suspension_compression > 0.001;

    if is_airborne && any_wheel_contact {
        is_airborne = false;
    } else if !is_airborne && !any_wheel_contact {
        is_airborne = true;
    }

    if is_airborne {
        state.weight_front_left_n = 0.0;
        state.weight_front_right_n = 0.0;
        state.weight_rear_left_n = 0.0;
        state.weight_rear_right_n = 0.0;
        wheel_front_left.load_n = 0.0;
        wheel_front_right.load_n = 0.0;
        wheel_rear_left.load_n = 0.0;
        wheel_rear_right.load_n = 0.0;
    } else {
        // Tire normal load = analytic model (static weight + aero downforce
        // + longitudinal/lateral transfer) plus a ZERO-SUM suspension term.
        // The raw spring/damper forces carry the car's static weight, so
        // adding them outright would double-count it (~2x grip). Only the
        // deviation from the axle mean transfers load — this preserves
        // terrain-asymmetry response (bumps, kerbs) without inflating the
        // total normal force.
        let front_mean_load = (wheel_front_left.load_n + wheel_front_right.load_n) / 2.0;
        let rear_mean_load = (wheel_rear_left.load_n + wheel_rear_right.load_n) / 2.0;
        let susp_delta_fl = wheel_front_left.load_n - front_mean_load;
        let susp_delta_fr = wheel_front_right.load_n - front_mean_load;
        let susp_delta_rl = wheel_rear_left.load_n - rear_mean_load;
        let susp_delta_rr = wheel_rear_right.load_n - rear_mean_load;

        // Lateral transfer is signed with the acceleration (+ = left). Load
        // moves to the OUTSIDE of the turn, i.e. away from the acceleration:
        // accelerating left loads the right wheels. With the sign the other
        // way the inside wheels carry the load, and under ABS braking (every
        // wheel at its load limit) the inside brakes harder, yaws the nose
        // further off line and the car spins from a straight-line stop.
        state.weight_front_left_n =
            (front_weight / 2.0 - weight_transfer_lat_front + susp_delta_fl).max(0.0);
        state.weight_front_right_n =
            (front_weight / 2.0 + weight_transfer_lat_front + susp_delta_fr).max(0.0);
        state.weight_rear_left_n =
            (rear_weight / 2.0 - weight_transfer_lat_rear + susp_delta_rl).max(0.0);
        state.weight_rear_right_n =
            (rear_weight / 2.0 + weight_transfer_lat_rear + susp_delta_rr).max(0.0);

        // The anti-roll bar resists one wheel of an axle compressing more
        // than the other: twisted, it pushes harder on the more compressed
        // wheel and eases off the other, so that wheel carries more load.
        // The body has no roll of its own here, so the difference comes from
        // the ground under each wheel, as when one wheel runs over a bump.
        let front_anti_roll_transfer = config.suspension.anti_roll_bar_front
            * (wheel_front_left.suspension_compression - wheel_front_right.suspension_compression)
            * 0.5;
        state.weight_front_left_n = (state.weight_front_left_n + front_anti_roll_transfer).max(0.0);
        state.weight_front_right_n =
            (state.weight_front_right_n - front_anti_roll_transfer).max(0.0);

        let rear_anti_roll_transfer = config.suspension.anti_roll_bar_rear
            * (wheel_rear_left.suspension_compression - wheel_rear_right.suspension_compression)
            * 0.5;
        state.weight_rear_left_n = (state.weight_rear_left_n + rear_anti_roll_transfer).max(0.0);
        state.weight_rear_right_n = (state.weight_rear_right_n - rear_anti_roll_transfer).max(0.0);

        wheel_front_left.load_n = state.weight_front_left_n;
        wheel_front_right.load_n = state.weight_front_right_n;
        wheel_rear_left.load_n = state.weight_rear_left_n;
        wheel_rear_right.load_n = state.weight_rear_right_n;
    }

    state.suspension.front_left_travel_m = wheel_front_left.suspension_compression;
    state.suspension.front_right_travel_m = wheel_front_right.suspension_compression;
    state.suspension.rear_left_travel_m = wheel_rear_left.suspension_compression;
    state.suspension.rear_right_travel_m = wheel_rear_right.suspension_compression;
    state.suspension.front_left_velocity_mps = wheel_front_left.suspension_velocity_mps;
    state.suspension.front_right_velocity_mps = wheel_front_right.suspension_velocity_mps;
    state.suspension.rear_left_velocity_mps = wheel_rear_left.suspension_velocity_mps;
    state.suspension.rear_right_velocity_mps = wheel_rear_right.suspension_velocity_mps;
    state.suspension.front_left_spring_force_n = wheel_front_left.spring_force_n;
    state.suspension.front_right_spring_force_n = wheel_front_right.spring_force_n;
    state.suspension.rear_left_spring_force_n = wheel_rear_left.spring_force_n;
    state.suspension.rear_right_spring_force_n = wheel_rear_right.spring_force_n;
    state.suspension.front_left_damper_force_n = wheel_front_left.damper_force_n;
    state.suspension.front_right_damper_force_n = wheel_front_right.damper_force_n;
    state.suspension.rear_left_damper_force_n = wheel_rear_left.damper_force_n;
    state.suspension.rear_right_damper_force_n = wheel_rear_right.damper_force_n;

    state.is_airborne = is_airborne;

    // Body-frame velocities: forward (+x) and leftward (+y) components
    let v_long = state.vel_x * cos_yaw + state.vel_y * sin_yaw;
    let v_lat = -state.vel_x * sin_yaw + state.vel_y * cos_yaw;

    // 9. Calculate steering angle, through the speed-sensitive aid when the
    // driver has it on.
    let steering = if state.steering_assist {
        let front_axle_travel_rad =
            (v_lat + state.angular_vel_yaw * front_axle_x).atan2(v_long.max(MIN_SPEED_THRESHOLD));
        assisted_steering(
            config,
            mass,
            input.steering,
            state.speed_mps,
            downforce_front + downforce_rear,
            front_axle_travel_rad,
        )
    } else {
        input.steering
    };
    // A bent side toes its front wheel in, and the car pulls toward it
    // (`crate::damage`).
    let felt = state.felt_damage();
    let steering_angle =
        steering * config.max_steering_angle_rad + crate::damage::toe_offset_rad(&felt);

    // Apply Ackermann steering geometry (inner wheel turns more), and each
    // wheel's toe on top (`crate::geometry`): the rears steer by theirs.
    let (steer_left, steer_right) = calculate_ackermann_steering(
        steering_angle,
        config.wheelbase_m,
        config.track_width_front_m,
    );
    let toe = crate::geometry::toe_steer_rad(&config.suspension);
    let (steer_left, steer_right) = (steer_left + toe[0], steer_right + toe[1]);
    let (steer_rear_left, steer_rear_right) = (toe[2], toe[3]);
    // Camber: each tyre's grip sideways and along from its lean against
    // the road in last tick's cornering (`crate::geometry`); exactly 1.0
    // for a car.toml without camber.
    let camber = crate::geometry::camber_grip(config, mass, lateral_accel);

    // 10. Calculate tire forces using Pacejka-inspired model
    // Each tyre has the grip of the surface under its own patch: two wheels
    // on the grass lose theirs while the other two keep the road's, and a
    // wheel on the curb has the curb's. Each tyre's temperature and the
    // pressure it puts the tyre at (`tyre_thermal::grip_multiplier`, from
    // the end of the last tick) are exactly the set pressure's factor in
    // the window, so a tyre at its optimum grips as the setup says. The
    // axle's compound and the tyre's load sensitivity at the load it
    // carries (`CarConfig::compound_tyre_mu`: the compound's own where it
    // has one) are exactly 1.0 unless the car's `[tires]` table says
    // otherwise.
    let tyre_config = &config.tire_config;
    let compound = tyre_config.compound(state.tyre_compound);
    let thermal = |tyre: &crate::data::TireData, set_kpa: f32, c: &WheelContact| {
        crate::tyre_thermal::grip_multiplier(
            tyre_config,
            compound,
            set_kpa,
            tyre,
            c.water,
            c.snow,
            c.ice,
        )
    };
    let side_left = crate::damage::side_grip_factor(&felt, true);
    let side_right = crate::damage::side_grip_factor(&felt, false);
    let grip_fl = side_left
        * camber[0].lateral
        * config.compound_tyre_mu(true, state.weight_front_left_n, compound)
        * wheel_front_left.grip_modifier
        * thermal(
            &state.tires.front_left,
            tyre_config.pressure_front_kpa,
            &contacts[0],
        );
    let grip_fr = side_right
        * camber[1].lateral
        * config.compound_tyre_mu(true, state.weight_front_right_n, compound)
        * wheel_front_right.grip_modifier
        * thermal(
            &state.tires.front_right,
            tyre_config.pressure_front_kpa,
            &contacts[1],
        );
    let grip_rl = side_left
        * camber[2].lateral
        * config.compound_tyre_mu(false, state.weight_rear_left_n, compound)
        * wheel_rear_left.grip_modifier
        * thermal(
            &state.tires.rear_left,
            tyre_config.pressure_rear_kpa,
            &contacts[2],
        );
    let grip_rr = side_right
        * camber[3].lateral
        * config.compound_tyre_mu(false, state.weight_rear_right_n, compound)
        * wheel_rear_right.grip_modifier
        * thermal(
            &state.tires.rear_right,
            tyre_config.pressure_rear_kpa,
            &contacts[3],
        );

    // The differential shares each driven axle's torque between its two
    // wheels by what each can carry. Without one (every car that does not
    // ask for it) each wheel gets half, as it always did.
    let long_scale = camber.map(|c| c.longitudinal / c.lateral);
    let long_factor = config.tire_config.longitudinal_grip_factor;
    let traction_torque =
        |grip: f32, load_n: f32| grip * load_n.max(0.0) * long_factor * config.wheel_radius_m;
    // Camber thrust: a leaning tyre pushes toward its lean before it has any
    // slip, as an offset to its slip angle (`crate::geometry`; 0 without the
    // key).
    let thrust =
        camber.map(|c| crate::geometry::camber_thrust_rad(&config.suspension, c.lean_left_rad));
    let on_power = crank_torque > 0.0;
    // A front-axle motor's torque sets which way the front differential
    // locks while it drives or recovers.
    let on_power_front = if motor.front_axle_torque_nm != 0.0 {
        drive_torque_front > 0.0
    } else {
        on_power
    };
    let (drive_fl, drive_fr) = split_axle_torque(
        drive_torque_front,
        traction_torque(grip_fl * long_scale[0], state.weight_front_left_n),
        traction_torque(grip_fr * long_scale[1], state.weight_front_right_n),
        on_power_front,
        &config.differential,
    );
    let (drive_rl, drive_rr) = split_axle_torque(
        drive_torque_rear,
        traction_torque(grip_rl * long_scale[2], state.weight_rear_left_n),
        traction_torque(grip_rr * long_scale[3], state.weight_rear_right_n),
        on_power,
        &config.differential,
    );

    // Solve per-wheel tire forces (quasi-static torque balance with
    // wheelspin / lockup / ABS behavior and friction-ellipse coupling)
    let mut fl = WheelForces::default();
    let mut fr = WheelForces::default();
    let mut rl = WheelForces::default();
    let mut rr = WheelForces::default();

    // The driver's own aids win over the car's; an AI or an old client has
    // neither set and drives the car as its file describes it.
    let abs_enabled = state.abs.unwrap_or(config.abs_enabled);
    // A held handbrake locks the rears whatever ABS would do.
    let rear_abs = abs_enabled && !input.handbrake;
    let traction_control = state
        .traction_control
        .unwrap_or(if config.traction_control_enabled {
            TractionControl::Low
        } else {
            TractionControl::Off
        });

    if is_airborne {
        state.weight_front_left_n = 0.0;
        state.weight_front_right_n = 0.0;
        state.weight_rear_left_n = 0.0;
        state.weight_rear_right_n = 0.0;
    } else {
        fl = solve_wheel_forces(
            v_long,
            v_lat,
            state.angular_vel_yaw,
            steer_left,
            front_axle_x,
            drive_fl,
            brake_wheel[0],
            config.wheel_radius_m,
            state.weight_front_left_n,
            grip_fl,
            long_scale[0],
            thrust[0],
            &config.tire_config,
            abs_enabled,
            traction_control,
        );
        fr = solve_wheel_forces(
            v_long,
            v_lat,
            state.angular_vel_yaw,
            steer_right,
            front_axle_x,
            drive_fr,
            brake_wheel[1],
            config.wheel_radius_m,
            state.weight_front_right_n,
            grip_fr,
            long_scale[1],
            thrust[1],
            &config.tire_config,
            abs_enabled,
            traction_control,
        );
        rl = solve_wheel_forces(
            v_long,
            v_lat,
            state.angular_vel_yaw,
            steer_rear_left,
            rear_axle_x,
            drive_rl,
            brake_wheel[2],
            config.wheel_radius_m,
            state.weight_rear_left_n,
            grip_rl,
            long_scale[2],
            thrust[2],
            &config.tire_config,
            rear_abs,
            traction_control,
        );
        rr = solve_wheel_forces(
            v_long,
            v_lat,
            state.angular_vel_yaw,
            steer_rear_right,
            rear_axle_x,
            drive_rr,
            brake_wheel[3],
            config.wheel_radius_m,
            state.weight_rear_right_n,
            grip_rr,
            long_scale[3],
            thrust[3],
            &config.tire_config,
            rear_abs,
            traction_control,
        );
    }

    // A rear tyre the handbrake has locked slides: its force is the sliding
    // friction against the way its patch travels, so it gives no cornering
    // grip to speak of and the tail comes round.
    if input.handbrake && !is_airborne {
        for (wheel, load, grip, scale) in [
            (&mut rl, state.weight_rear_left_n, grip_rl, long_scale[2]),
            (&mut rr, state.weight_rear_right_n, grip_rr, long_scale[3]),
        ] {
            if wheel.slip_ratio <= -0.99 {
                let d = grip * load;
                let dx = d * config.tire_config.longitudinal_grip_factor * scale;
                let (fx, fy) = locked_wheel_force(
                    v_long,
                    v_lat + state.angular_vel_yaw * rear_axle_x,
                    dx,
                    &config.tire_config,
                );
                wheel.fx = fx;
                wheel.fy = fy;
            }
        }
    }

    // What the motor's axle's tyres took out of the car braking this tick:
    // what the hybrid may recover next tick (`crate::hybrid`).
    state.driven_axle_brake_w = {
        let braking = |w: &WheelForces| (-w.fx * v_long.signum()).max(0.0);
        (front_motor_share * (braking(&fl) + braking(&fr))
            + rear_motor_share * (braking(&rl) + braking(&rr)))
            * v_long.abs()
    };

    let fl_slip = (fl.slip_ratio, fl.slip_angle);
    let fr_slip = (fr.slip_ratio, fr.slip_angle);
    let rl_slip = (rl.slip_ratio, rl.slip_angle);
    let rr_slip = (rr.slip_ratio, rr.slip_angle);
    let fl_forces = (fl.fx, fl.fy);
    let fr_forces = (fr.fx, fr.fy);
    let rl_forces = (rl.fx, rl.fy);
    let rr_forces = (rr.fx, rr.fy);
    state.wheel_angular_vel = [fl.omega, fr.omega, rl.omega, rr.omega];
    // Which tyres are sliding hard enough to smoke, and which are locked,
    // for the client (`network::CompactCarState::slide_flags`): the road
    // sound's own thresholds, a wheel well past its peak slip.
    state.slide_flags = {
        let peak_ratio = config.tire_config.optimal_slip_ratio.max(1e-4);
        let peak_angle = config.tire_config.optimal_slip_angle_rad.max(1e-4);
        let mut flags = 0u8;
        let surfaces = [
            wheel_front_left.surface,
            wheel_front_right.surface,
            wheel_rear_left.surface,
            wheel_rear_right.surface,
        ];
        if !is_airborne && state.speed_mps > SLIDE_FLAG_MIN_SPEED_MPS {
            for (i, w) in [&fl, &fr, &rl, &rr].into_iter().enumerate() {
                let spinning = w.slip_ratio / peak_ratio >= SLIDE_FLAG_RATIO;
                let locked = w.slip_ratio <= -crate::tyre_thermal::LOCK_SLIP_RATIO;
                let sideways = (w.slip_angle / peak_angle).abs() >= SLIDE_FLAG_ANGLE;
                if (spinning || locked || sideways) && surfaces[i] != ContactSurface::Off {
                    flags |= 1 << i;
                }
                if locked {
                    flags |= 1 << (i + SLIDE_FLAG_LOCKED_SHIFT as usize);
                }
            }
        }
        flags
    };

    // 10a. The heat this tick's work put into each tyre, and what the air
    // and the road took out; the grip reads it next tick.
    // Where on its width each tyre works: its lean toward the car (the inner
    // shoulder on the road), the lateral force rolling it onto the outer
    // shoulder (toward the car is -y on a left wheel, +y on a right), its
    // toe against its axle's mean steer (the setup's toe and the Ackermann
    // spread: toe-in, a left wheel turned right of the mean, scrubs the
    // outer shoulder), the downforce the wake took from its axle, and the
    // water under it.
    let wheel_steer = [steer_left, steer_right, steer_rear_left, steer_rear_right];
    let tyre_work = |i: usize, w: &WheelForces, load_n: f32| {
        let left = i.is_multiple_of(2);
        let sign = if left { -1.0 } else { 1.0 };
        let axle = i - i % 2;
        let axle_steer = 0.5 * (wheel_steer[axle] + wheel_steer[axle + 1]);
        let wake_loss = if i < 2 {
            1.0 - state.wake.downforce_front
        } else {
            1.0 - state.wake.downforce_rear
        };
        crate::tyre_thermal::TyreWork {
            fx: w.fx,
            fy: w.fy,
            slip_ratio: w.slip_ratio,
            slip_angle_rad: w.slip_angle,
            load_n,
            speed_mps: v_long,
            air_mps: cooling_air_mps,
            inner_lean_rad: sign * camber[i].lean_left_rad,
            outer_push: (sign * w.fy / load_n.max(1.0)).clamp(-3.0, 3.0),
            toe_in_rad: sign * (wheel_steer[i] - axle_steer),
            wake_loss: wake_loss.clamp(0.0, 1.0),
            water: contacts[i].water,
            marbles: contacts[i].marbles,
            snow: contacts[i].snow,
        }
    };
    let work = [
        tyre_work(0, &fl, state.weight_front_left_n),
        tyre_work(1, &fr, state.weight_front_right_n),
        tyre_work(2, &rl, state.weight_rear_left_n),
        tyre_work(3, &rr, state.weight_rear_right_n),
    ];
    let worn_before = state.tires.each().map(|t| t.wear_percent);
    crate::tyre_thermal::step_all(state, &work, tyre_config, &track.track_surface, dt);
    // What the tyres did to the road this tick: their sliding lays rubber,
    // their load makes their passes, the tread they wore rolls off as
    // marbles (`crate::road_state::RoadWork`).
    let worn = state.tires.each().map(|t| t.wear_percent);
    state.road_work.add(
        dt,
        std::array::from_fn(|i| work[i].slide_power_w()),
        std::array::from_fn(|i| work[i].load_n),
        std::array::from_fn(|i| worn[i] - worn_before[i]),
    );

    // 10b. The brakes: each takes what its pads absorb (the pads' share of
    // the brake force the tyre carried, at the speed its wheel turns: none
    // from a locked wheel, none of what the motor recovered), and the air
    // through its axle's duct takes it out; the pads wear by it.
    let air_c = track.track_surface.air_temperature_c;
    state.brake_discs_wear = config.brake_disc_wear_per_mj > 0.0;
    for (i, w) in [&fl, &fr, &rl, &rr].into_iter().enumerate() {
        let carried = if brake_wheel[i] > 0.0 {
            (w.fx.abs() / brake_wheel[i]).min(1.0)
        } else {
            0.0
        };
        let absorbed = pads_force[i] * carried * (w.omega * config.wheel_radius_m).abs();
        let duct = if i < 2 {
            config.brake_duct_scale
        } else {
            config.brake_duct_scale_rear
        };
        state.brake_wear_pct[i] = (state.brake_wear_pct[i]
            + crate::brakes::wear_percent(
                config.brake_material,
                config.brake_pads,
                absorbed,
                state.brake_temp_c[i],
                dt,
            ))
        .min(100.0);
        if config.brake_disc_wear_per_mj > 0.0 {
            state.brake_disc_wear_pct[i] = (state.brake_disc_wear_pct[i]
                + crate::brakes::disc_wear_percent(
                    config.brake_material,
                    config.brake_pads,
                    config.brake_disc_wear_per_mj,
                    absorbed,
                    state.brake_temp_c[i],
                    dt,
                ))
            .min(100.0);
        }
        crate::brakes::step(
            &mut state.brake_temp_c[i],
            absorbed,
            state.speed_mps,
            air_c,
            config.brake_material,
            duct,
            crate::brakes::disc_capacity_scale(state.brake_disc_wear_pct[i]),
            dt,
        );
    }

    // 10c. The engine's coolant: the combustion power in, the radiator's
    // air out (the slower air of a tow through it). Traction control cuts
    // the engine, not the tyre: what it took off the drive is power the
    // engine never made, so a car held at its peak slip (on snow, all the
    // way round) burns and heats for the drive it is given. Only what is
    // burnt is cut: the drive the tyres were given this tick is as solved.
    let combustion_torque = combustion_torque * traction_kept(&[fl, fr, rl, rr]);
    let shaft_w = combustion_torque.max(0.0) * engine_rpm * (2.0 * PI / 60.0);
    let radiator = crate::damage::radiator_factor(&state.felt_damage());
    crate::engine_heat::step(
        &mut state.water_temp_c,
        shaft_w,
        cooling_air_mps,
        air_c,
        crate::engine_heat::radiator_conductance(
            config.max_engine_power_w,
            config.engine.radiator_scale,
        ) * radiator,
        dt,
    );
    // Run past its limit, the engine wears itself out.
    let overheat =
        crate::damage::overheat_damage(state.water_temp_c, dt) * state.engine_damage_scale();
    state.damage.hurt_engine(overheat);

    // 10b. What the driver feels, for the DriverFeedback message. Output
    // only: nothing below reads it back.
    let per_slip_ratio =
        |w: &WheelForces| w.slip_ratio / config.tire_config.optimal_slip_ratio.max(1e-4);
    let per_slip_angle =
        |w: &WheelForces| w.slip_angle / config.tire_config.optimal_slip_angle_rad.max(1e-4);
    let wheels = [&fl, &fr, &rl, &rr];
    let wheel_states = [
        &wheel_front_left,
        &wheel_front_right,
        &wheel_rear_left,
        &wheel_rear_right,
    ];
    let front_tyres = [
        FrontTyre::of(
            &fl,
            state.weight_front_left_n,
            steer_left,
            grip_fl,
            &config.tire_config,
        ),
        FrontTyre::of(
            &fr,
            state.weight_front_right_n,
            steer_right,
            grip_fr,
            &config.tire_config,
        ),
    ];
    // What one more unit of the driver's input turns the wheels by: full
    // lock, or the aid's slope where the driver is (nothing where it is
    // holding the wheels at the grip limit).
    let aid_gain = if state.steering_assist {
        let front_axle_travel_rad =
            (v_lat + state.angular_vel_yaw * front_axle_x).atan2(v_long.max(MIN_SPEED_THRESHOLD));
        let aided = |input: f32| {
            assisted_steering(
                config,
                mass,
                input,
                state.speed_mps,
                downforce_front + downforce_rear,
                front_axle_travel_rad,
            )
        };
        let probe = STIFFNESS_PROBE_INPUT;
        (aided(input.steering + probe) - aided(input.steering - probe)) / (2.0 * probe)
    } else {
        1.0
    };
    // Each wheel's slip and surface, for the driver's feedback and for the
    // spectator stream's rows.
    let wheel_slip_ratio = wheels.map(per_slip_ratio);
    let wheel_slip_angle = wheels.map(per_slip_angle);
    let wheel_surface = if is_airborne {
        [ContactSurface::Road; 4]
    } else {
        wheel_states.map(|w| w.surface)
    };
    state.wheel_slip_ratio = wheel_slip_ratio;
    state.wheel_slip_angle = wheel_slip_angle;
    state.wheel_surface = wheel_surface.map(|s| s as u8);
    state.wheel_ground = if is_airborne {
        [0; 4]
    } else {
        wheel_states.map(|w| w.soft_ground.map_or(0, ground_byte))
    };
    state.feedback.record_tick(&FeedbackTick {
        steer_torque: steering_column_torque(front_tyres, config, static_front_weight),
        steer_input: input.steering,
        steer_stiffness: steering_column_stiffness(
            front_tyres,
            config,
            static_front_weight,
            steering_angle,
            config.max_steering_angle_rad * aid_gain,
        ),
        front_load: (state.weight_front_left_n + state.weight_front_right_n)
            / static_front_weight.max(1.0),
        slip_ratio: wheel_slip_ratio,
        slip_angle: wheel_slip_angle,
        surface: wheel_surface,
        suspension_mps: wheel_states.map(|w| w.suspension_velocity_mps),
        abs_active: wheels.iter().any(|w| w.abs_active),
        tc_active: wheels.iter().any(|w| w.tc_active),
        flat_spot: state.tires.each().map(|t| t.flat_spot),
    });

    // Track limits are judged on the same per-wheel surfaces the force
    // feedback uses: all four past the curb band is off the track. A car in
    // the air is not counted — it left from somewhere, and that tick already
    // counted.
    state.wheels_off_track = !is_airborne && wheel_states.iter().all(|w| w.off_track);

    // Kerb strikes and bottoming (`crate::damage`): read off each wheel's
    // suspension speed filtered over a few ticks, which a one-tick step in
    // the road mesh does not reach and a real strike does.
    if !is_airborne && state.damage_scale() > 0.0 {
        let scale = state.damage_scale();
        for (i, w) in wheel_states.iter().enumerate() {
            let strike = state.strike_mps[i]
                + (w.suspension_velocity_mps.abs() - state.strike_mps[i])
                    * (dt / crate::damage::STRIKE_FILTER_S).min(1.0);
            state.strike_mps[i] = strike;
            if w.surface == ContactSurface::Curb {
                let hit = crate::damage::kerb_strike_damage(strike, dt) * scale;
                if hit > 0.0 {
                    state.damage.hurt_side(i % 2 == 0, hit);
                }
            }
            let past = crate::geometry::past_bump_stop_m(
                &config.suspension,
                i < 2,
                w.suspension_compression,
                suspension_rest_length_m,
            );
            let hit = crate::damage::bottoming_damage(past, strike, dt) * scale;
            if hit > 0.0 {
                state.damage.hurt_end(i < 2, hit);
            }
        }
        state.keep_visual_damage_drivable();
    } else if is_airborne {
        state.strike_mps = [0.0; 4];
    }

    // 11. Sum all forces
    // Rotate front tire forces by steering angle
    let fl_force_x = fl_forces.0 * steer_left.cos() - fl_forces.1 * steer_left.sin();
    let fl_force_y = fl_forces.0 * steer_left.sin() + fl_forces.1 * steer_left.cos();
    let fr_force_x = fr_forces.0 * steer_right.cos() - fr_forces.1 * steer_right.sin();
    let fr_force_y = fr_forces.0 * steer_right.sin() + fr_forces.1 * steer_right.cos();
    // The rears by their toe (nothing without one).
    let rl_forces = (
        rl_forces.0 * steer_rear_left.cos() - rl_forces.1 * steer_rear_left.sin(),
        rl_forces.0 * steer_rear_left.sin() + rl_forces.1 * steer_rear_left.cos(),
    );
    let rr_forces = (
        rr_forces.0 * steer_rear_right.cos() - rr_forces.1 * steer_rear_right.sin(),
        rr_forces.0 * steer_rear_right.sin() + rr_forces.1 * steer_rear_right.cos(),
    );

    // Off-track rolling resistance (and a punctured tyre's), per tyre at
    // its own patch: a share of the tyre's load along the way it rolls,
    // against its rolling speed. Grass takes the track's figure; gravel
    // and sand plough harder the faster the tyre goes into them.
    // Two wheels on the grass drag that side, so the nose is pulled toward
    // the grass, as in a real car. Faded in over the first metre a second
    // of rolling speed so it never reverses a wheel at a standstill.
    let soft_drag = {
        let rolling = track.track_surface.off_track_rolling_resistance;
        let wheel_pos = [
            (front_axle_x, config.track_width_front_m / 2.0),
            (front_axle_x, -config.track_width_front_m / 2.0),
            (rear_axle_x, config.track_width_rear_m / 2.0),
            (rear_axle_x, -config.track_width_rear_m / 2.0),
        ];
        let wheel_steer = [steer_left, steer_right, steer_rear_left, steer_rear_right];
        let wheel_load = [
            state.weight_front_left_n,
            state.weight_front_right_n,
            state.weight_rear_left_n,
            state.weight_rear_right_n,
        ];
        // A punctured tyre drags on its carcass wherever it is.
        let punctured = state.tires.each().map(|t| t.punctured);
        let mut drag = (0.0f32, 0.0f32, 0.0f32);
        if !is_airborne {
            for i in 0..4 {
                let soft = wheel_states[i].soft_ground;
                if soft.is_none() && !punctured[i] {
                    continue;
                }
                let (x, y) = wheel_pos[i];
                let (sin_s, cos_s) = wheel_steer[i].sin_cos();
                // The patch's velocity in the body frame, then along the wheel.
                let patch_vx = v_long - state.angular_vel_yaw * y;
                let patch_vy = v_lat + state.angular_vel_yaw * x;
                let v_roll = patch_vx * cos_s + patch_vy * sin_s;
                let rolling = soft.map_or(0.0, |g| g.rolling_resistance(rolling, v_roll.abs()))
                    + if punctured[i] {
                        crate::tyre_thermal::PUNCTURE_ROLLING_RESISTANCE
                    } else {
                        0.0
                    };
                if rolling <= 0.0 {
                    continue;
                }
                let fade = v_roll.clamp(-1.0, 1.0);
                let f = -rolling * wheel_load[i].max(0.0) * fade;
                let (fx, fy) = (f * cos_s, f * sin_s);
                drag.0 += fx;
                drag.1 += fy;
                drag.2 += x * fy - y * fx;
            }
        }
        drag
    };

    // Total forces in vehicle frame, the air's included: the drag along
    // the airflow (rearwards going forwards in still air) and the side
    // force of a crosswind; and the grass's rolling resistance.
    let total_force_x =
        fl_force_x + fr_force_x + rl_forces.0 + rr_forces.0 + air.force_x + soft_drag.0;
    let total_force_y =
        fl_force_y + fr_force_y + rl_forces.1 + rr_forces.1 + air.force_y + soft_drag.1;

    // Gravity along the ground the body stands on: the plane through the
    // four contact patches, in the car's own frame, so it follows the car's
    // heading on a grade or a bank (uphill slows it whichever way it
    // points; positive banking lifts the left edge and pulls toward the
    // right) and a car with two wheels dropped onto the verge leans toward
    // it. In the air nothing pulls sideways.
    let (gravity_pull_x, gravity_pull_y) = if is_airborne {
        (0.0, 0.0)
    } else {
        let (gx, gy) = plane.gravity_pull();
        (mass * gx, mass * gy)
    };

    // 12. Calculate yaw moment: front tires ahead of CoG, rear tires behind,
    // plus lateral offsets of left/right wheels.
    let yaw_moment = (fl_force_y + fr_force_y) * front_axle_x
        + (rl_forces.1 + rr_forces.1) * rear_axle_x
        + (fr_force_x - fl_force_x) * (config.track_width_front_m / 2.0)
        + (rr_forces.0 - rl_forces.0) * (config.track_width_rear_m / 2.0)
        + soft_drag.2;

    // 13. Calculate accelerations
    let accel_x = (total_force_x + gravity_pull_x) / mass;
    let accel_y = (total_force_y + gravity_pull_y) / mass;

    // Yaw moment of inertia (simplified as rectangular body)
    let yaw_inertia = mass * (config.length_m.powi(2) + config.width_m.powi(2)) / 12.0;
    let angular_accel_yaw = yaw_moment / yaw_inertia;

    // 14. Update G-forces
    state.g_forces.longitudinal_g = accel_x / GRAVITY;
    state.g_forces.lateral_g = accel_y / GRAVITY;
    state.g_forces.vertical_g = crest + (downforce_front + downforce_rear) / (mass * GRAVITY);

    // 15. Integrate velocities
    // Transform acceleration from vehicle frame to world frame
    let cos_yaw = state.yaw_rad.cos();
    let sin_yaw = state.yaw_rad.sin();

    let accel_world_x = accel_x * cos_yaw - accel_y * sin_yaw;
    let accel_world_y = accel_x * sin_yaw + accel_y * cos_yaw;

    state.vel_x += accel_world_x * dt;
    state.vel_y += accel_world_y * dt;

    state.speed_mps = (state.vel_x.powi(2) + state.vel_y.powi(2) + state.vel_z.powi(2)).sqrt();

    // Prevent negative speed
    if state.speed_mps < MIN_SPEED_THRESHOLD && input.throttle < 0.1 {
        state.vel_x = 0.0;
        state.vel_y = 0.0;
        state.speed_mps = 0.0;
    }

    // 16. Integrate angular velocity
    state.angular_vel_yaw += angular_accel_yaw * dt;

    // Apply angular damping, scaled by dt so behavior is tick-rate
    // independent (it was 0.995/tick at 240 Hz ⇒ decay rate ln(0.995)·240 ≈ 1.2/s).
    const YAW_DAMPING_RATE_PER_SEC: f32 = 1.2029;
    state.angular_vel_yaw *= (-YAW_DAMPING_RATE_PER_SEC * dt).exp();

    // Low-speed kinematic constraint: below walking-to-jogging speeds real
    // tires roll instead of sliding, so yaw follows bicycle-model kinematics
    // (v/L·tan(δ)). The pure force-based yaw dynamics are singular near
    // standstill (huge moments from clamped slip angles at ~zero speed) and
    // make the car pirouette. Blend from kinematic to dynamic with speed.
    const KINEMATIC_BLEND_SPEED_MPS: f32 = 8.0;
    if !is_airborne && state.speed_mps < KINEMATIC_BLEND_SPEED_MPS {
        // Signed with the direction of travel: backing up with the wheels
        // turned left swings the nose right.
        let reversing = state.vel_x * cos_yaw + state.vel_y * sin_yaw < 0.0;
        let signed_speed = if reversing {
            -state.speed_mps
        } else {
            state.speed_mps
        };
        let kinematic_yaw_rate = signed_speed / config.wheelbase_m.max(0.1) * steering_angle.tan();
        let blend = (state.speed_mps / KINEMATIC_BLEND_SPEED_MPS).clamp(0.0, 1.0);
        state.angular_vel_yaw = kinematic_yaw_rate * (1.0 - blend) + state.angular_vel_yaw * blend;
    }

    // 17. Integrate position
    let (step_x, step_y) = (state.vel_x * dt, state.vel_y * dt);
    state.pos_x += step_x;
    state.pos_y += step_y;
    // The ground the body will stand on where it has moved to: the contact
    // plane carried along by this tick's step (in the body frame it was
    // fitted in). The wheels sample the ground afresh at the start of the
    // next tick, so a bump the plane did not see yet reaches the body
    // through the suspension, not as a jump of the whole car.
    let ground_z = plane.z_at(
        step_x * cos_yaw + step_y * sin_yaw,
        -step_x * sin_yaw + step_y * cos_yaw,
    );

    if is_airborne {
        state.vel_z -= GRAVITY * dt;
        state.pos_z += state.vel_z * dt;
    }

    let post_track_ctx = get_track_context(state, track);
    state.nearest_centerline_idx = Some(post_track_ctx.nearest_point as u32);
    // With a baked ground heightfield the surface is defined everywhere and
    // the car follows it wherever it goes. Without one, the centerline height
    // is only meaningful near the road, so beyond a margin z is held.
    let post_lateral_query_limit =
        post_track_ctx.width_left.max(post_track_ctx.width_right) + SURFACE_QUERY_LATERAL_MARGIN_M;
    let can_query_post_surface =
        track.ground.is_some() || post_track_ctx.lateral_offset.abs() <= post_lateral_query_limit;

    // Height a grounded car will follow the surface DOWN in one tick before
    // being considered launched (crest handling). Suspension keeps wheels in
    // contact over ordinary elevation changes; only a genuine drop-off (or
    // enough upward velocity) makes the car airborne.
    // A rate, not a distance per tick: as 0.35 m/tick at 240 Hz it launched
    // less often the faster the sim ticked.
    const GROUND_FOLLOW_MAX_DROP_MPS: f32 = 84.0;
    let ground_follow_max_drop_m = GROUND_FOLLOW_MAX_DROP_MPS * dt;

    // How fast the body was falling into this tick: only a car that was in
    // the air has a vertical speed, and touching down zeroes it below.
    let falling = (-state.vel_z).max(0.0);
    if can_query_post_surface {
        if is_airborne {
            if state.pos_z <= ground_z {
                state.pos_z = ground_z;
                state.vel_z = 0.0;
                is_airborne = false;
            }
        } else {
            let gap = state.pos_z - ground_z;
            if gap <= ground_follow_max_drop_m {
                // Stay glued to the surface: snap down as well as up, so
                // cresting a hill doesn't flag the car airborne and bounce
                // the wheel loads every tick.
                state.pos_z = ground_z;
                state.vel_z = 0.0;
            } else {
                // The surface dropped away faster than suspension can
                // follow: the car is genuinely launched.
                is_airborne = true;
            }
        }
    } else {
        state.vel_z = 0.0;
        is_airborne = false;
    }
    // A landing: the fall's speed goes into the suspension, and past what
    // it can take into the car (`crate::damage`), nose first or tail first
    // by the attitude it lands at.
    if !is_airborne && falling > 0.0 {
        let hit = crate::damage::landing_damage(falling) * state.damage_scale();
        if hit > 0.0 {
            let nose = (0.5 - 0.5 * (state.pitch_rad / 0.1).clamp(-1.0, 1.0)).clamp(0.0, 1.0);
            state.damage.hurt_end(true, hit * nose);
            state.damage.hurt_end(false, hit * (1.0 - nose));
            state.keep_visual_damage_drivable();
        }
    }
    state.is_airborne = is_airborne;

    state.is_on_track = post_track_ctx.is_on_track;
    state.current_surface = post_track_ctx.surface_type;
    state.surface_grip_modifier = post_track_ctx.grip_modifier;
    state.lateral_offset_m = post_track_ctx.lateral_offset;

    // 18. Integrate orientation
    state.yaw_rad += state.angular_vel_yaw * dt;
    state.yaw_rad = normalize_angle(state.yaw_rad);

    // Grounded, the body takes the attitude of its contact plane: pitch
    // and roll in the car's own frame, so a car crossing a grade sideways
    // rolls rather than pitches, and one with a wheel on a curb leans off it.
    if state.is_airborne {
        state.pitch_rad += state.angular_vel_pitch * dt;
        state.roll_rad += state.angular_vel_roll * dt;
    } else {
        state.pitch_rad = plane.a.atan();
        state.roll_rad = -plane.b.atan();
    }

    // 19. Store inputs
    state.throttle_input = input.throttle;
    state.brake_input = input.brake;
    // What the front wheels were given, after the steering aid, so the
    // cockpit wheel turns as far as the road wheels do.
    state.steering_input = steering;

    // Apply gear and clutch inputs if provided. The box refuses to change
    // direction while the car is still rolling the other way.
    if let Some(gear) = input.gear {
        let gear = gear_within_box(config, gear);
        let v_long_now = state.vel_x * cos_yaw + state.vel_y * sin_yaw;
        if gear_engages(state.gear, gear, v_long_now) {
            let allowed = protected_gear(state, config, gear);
            if allowed != gear {
                // The protection stepped in: shown on the dash for a moment.
                state.shift_refused_s = SHIFT_REFUSED_CUE_S;
            }
            state.gear = allowed;
        }
    }
    if let Some(clutch) = input.clutch {
        state.clutch_input = clutch;
    }

    // 20. Update telemetry
    update_telemetry_3d(
        state,
        config,
        input,
        &post_track_ctx,
        fl_slip,
        fr_slip,
        rl_slip,
        rr_slip,
        dt,
    );

    // 21. Update fuel consumption
    update_fuel_consumption(state, config, input, combustion_torque, dt);
}

/// Where the axles sit along the body relative to the centre of gravity
/// (+x forward): the front axle `(1 - w_f)·L` ahead of it and the rear
/// `w_f·L` behind, from the static weight split `w_f`. These are the lever
/// arms of the tyre forces about the CoG. With both axles at `L/2` the
/// steady-state yaw balance demanded equal lateral force from each axle,
/// so the lighter axle (the rear, on every car with a forward weight bias)
/// hit its limit first and every car oversteered at the limit; with the
/// arms in the right place the axles reach their limits together, and the
/// balance is set by aero and suspension as it should be.
fn axle_positions(config: &CarConfig) -> (f32, f32) {
    axle_positions_at(config, config.weight_distribution_front)
}

/// [`axle_positions`] for a car whose weight split is `front_share`, as a
/// fuel load puts it.
fn axle_positions_at(config: &CarConfig, front_share: f32) -> (f32, f32) {
    let w_f = front_share.clamp(0.05, 0.95);
    (config.wheelbase_m * (1.0 - w_f), -config.wheelbase_m * w_f)
}

/// Static axle loads for a weight split of `front_share`.
fn calculate_static_weight_distribution(front_share: f32, total_weight: f32) -> (f32, f32) {
    let front_weight = total_weight * front_share;
    let rear_weight = total_weight * (1.0 - front_share);
    (front_weight, rear_weight)
}

/// What the car weighs as it stands, fuel included, kg.
pub fn car_mass_kg(config: &CarConfig, state: &CarState) -> f32 {
    config.laden(state.fuel_liters).0
}

/// Calculate aerodynamic forces (drag and downforce)
/// The air on the car this tick, in its own frame.
#[derive(Debug, Clone, Copy, Default)]
struct AeroForces {
    /// The drag's magnitude, N (telemetry).
    drag: f32,
    /// Everything the air pushes the body with, body frame (+x forward, +y
    /// left): the drag along the airflow and the side force of air crossing
    /// the car.
    force_x: f32,
    force_y: f32,
    downforce_front: f32,
    downforce_rear: f32,
    /// The tyres' load with this downforce over their load with what the
    /// car would make at this ground speed in still, clean air: what the
    /// wind and the wake of a car ahead have done to its grip.
    load_share: f32,
    /// The speed of the air that reaches the car's tyres and radiator,
    /// m/s: the airflow through the wind, slowed by the wake of a car
    /// ahead (a car in a tow is cooled by slower air).
    cooling_air_mps: f32,
}

/// Side force coefficient of a car's flank, and the share of its length x
/// height that the flank presents.
const SIDE_FORCE_COEFFICIENT: f32 = 0.9;
const FLANK_AREA_SHARE: f32 = 0.75;

/// What the handbrake adds to the rear axle, as a share of the car's whole
/// pedal braking force (`max_brake_force_n`): enough to lock two rear tyres
/// on any road, held or not under the pedal.
pub const HANDBRAKE_SHARE: f32 = 0.6;

/// The vertical acceleration, m/s² (positive into the road), the ground
/// gives a body moving at `v_long`/`v_lat` (its own frame, yawed `yaw_rad`)
/// while the world-frame gradient under it went from `before` to `after`
/// over `dt`: the gradient's change dotted with the velocity, which is the
/// surface's curvature along the path times the speed squared. It reads
/// the surface's own shape, so it is the same for a car taking a crest
/// square, diagonally or sideways, and a car turning on a plain grade
/// (whose gradient does not change) is given nothing.
pub fn path_curvature_accel(
    before: [f32; 2],
    after: [f32; 2],
    yaw_rad: f32,
    v_long: f32,
    v_lat: f32,
    dt: f32,
) -> f32 {
    let (c, s) = (yaw_rad.cos(), yaw_rad.sin());
    let (dx, dy) = (after[0] - before[0], after[1] - before[1]);
    let along = dx * c + dy * s;
    let across = -dx * s + dy * c;
    (v_long * along + v_lat * across) / dt.max(1e-4)
}

/// The crest model's filters (`update_car_3d`): the ground's grade is
/// settled over this long, and the vertical acceleration read off it over
/// this long, so a one-tick step in the road mesh hardly reaches the
/// loads while a real crest (a grade changing over a second) does; and the
/// most the road's curvature may load or unload the car, in g.
const SLOPE_FILTER_S: f32 = 0.05;
const VERTICAL_ACCEL_FILTER_S: f32 = 0.08;
const MAX_VERTICAL_ACCEL_G: f32 = 1.5;

/// A tyre smokes (`CarState::slide_flags`) spinning past this multiple of
/// its peak slip ratio or sliding past this multiple of its peak slip
/// angle, above this speed, m/s (the road sound's thresholds).
const SLIDE_FLAG_RATIO: f32 = 1.6;
const SLIDE_FLAG_ANGLE: f32 = 2.4;
const SLIDE_FLAG_MIN_SPEED_MPS: f32 = 5.0;

fn calculate_aerodynamic_forces(
    state: &CarState,
    config: &CarConfig,
    surface: &TrackSurface,
    ride_front_m: f32,
    ride_rear_m: f32,
    posture: crate::aero::Posture,
) -> AeroForces {
    // The air the car drives through: its own velocity less the wind, in
    // the car's frame. In still air this is the car's own velocity.
    let (cos_yaw, sin_yaw) = (state.yaw_rad.cos(), state.yaw_rad.sin());
    let air_x = state.vel_x - surface.wind_now_mps[0];
    let air_y = state.vel_y - surface.wind_now_mps[1];
    let along = air_x * cos_yaw + air_y * sin_yaw;
    let across = -air_x * sin_yaw + air_y * cos_yaw;
    let airspeed_sq = along * along + across * across + state.vel_z * state.vel_z;
    // Filed at the reference day's air: the density scales every figure.
    let rho = AIR_DENSITY * surface.air_density_ratio;
    let dynamic_pressure = 0.5 * rho * airspeed_sq;
    // Downforce is the flow along the car; a crosswind makes none.
    let flow_pressure = 0.5 * rho * (along * along + state.vel_z * state.vel_z);

    // The open DRS flap takes its share off the drag and the rear wing.
    let (drag_scale, rear_scale) = match (state.drs_open, config.drs) {
        (true, Some(drs)) => (1.0 - drs.drag_reduction, 1.0 - drs.rear_downforce_reduction),
        _ => (1.0, 1.0),
    };
    // The wake of the cars ahead (`crate::slipstream`): less drag in the
    // tow, less downforce in the dirty air, the front wing worst. Exactly
    // 1.0 in clean air.
    let wake = state.wake;
    // The posture (`crate::aero`: ride height and rake, the attitude to the
    // air and the porpoising; exactly 1.0 for a car without an `[aero]`
    // table) and a damaged nose.
    let posture = crate::aero::multipliers_at(config, ride_front_m, ride_rear_m, posture);
    // Wings that move with the car's speed (exactly 1.0 without a speed map).
    let by_speed = crate::aero::speed_multipliers(config, state.speed_mps);
    // And with the driver: the last tick's pedals, steering and cornering
    // (exactly 1.0 without an input map).
    let by_driver = crate::aero::input_multipliers(
        config,
        crate::aero::DriverInputs {
            throttle: state.throttle_input,
            brake: state.brake_input,
            steer: state.steering_input,
            lateral_g: state.g_forces.lateral_g,
        },
    );
    let felt = state.felt_damage();
    let nose = 1.0
        - crate::aero::FRONT_DAMAGE_AERO_LOSS * (felt.front_damage_percent / 100.0).clamp(0.0, 1.0);

    // Drag, along the airflow.
    let drag = dynamic_pressure
        * config.drag_coefficient
        * config.frontal_area_m2
        * drag_scale
        * wake.drag
        * posture.drag
        * by_speed.drag
        * by_driver.drag;
    let airspeed = airspeed_sq.sqrt();
    let (drag_x, drag_y) = if airspeed > 1e-3 {
        (-drag * along / airspeed, -drag * across / airspeed)
    } else {
        (0.0, 0.0)
    };
    // Air crossing the car pushes its flank.
    let flank = config.length_m * config.height_m * FLANK_AREA_SHARE;
    let side = -0.5 * rho * across * across.abs() * SIDE_FORCE_COEFFICIENT * flank;

    // Downforce (lift coefficients are negative for downforce)
    let front_filed = (-config.lift_coefficient_front
        * config.frontal_area_m2
        * posture.downforce_front
        * by_speed.downforce_front
        * by_driver.downforce_front
        * nose)
        .max(0.0);
    let tail = crate::damage::rear_downforce_factor(&felt);
    let rear_filed = (-config.lift_coefficient_rear
        * config.frontal_area_m2
        * rear_scale
        * posture.downforce_rear
        * by_speed.downforce_rear
        * by_driver.downforce_rear)
        .max(0.0);
    let downforce_front = flow_pressure * front_filed * wake.downforce_front;
    let downforce_rear = flow_pressure * rear_filed * tail * wake.downforce_rear;

    // Against the same undamaged car at this ground speed in still, clean
    // air: the share tells the AI what the wake and the damage cost it.
    let front_whole = if nose > 1e-3 { front_filed / nose } else { 0.0 };
    let still = 0.5 * rho * state.speed_mps * state.speed_mps * (front_whole + rear_filed);
    let weight = car_mass_kg(config, state) * GRAVITY;
    let load_share = if still > 0.0 {
        ((weight + downforce_front + downforce_rear) / (weight + still)).min(1.0)
    } else {
        1.0
    };

    AeroForces {
        drag,
        force_x: drag_x,
        force_y: drag_y + side,
        downforce_front,
        downforce_rear,
        load_share,
        cooling_air_mps: airspeed * wake.drag,
    }
}

/// Time constant of a free-revving engine climbing toward the revs the
/// throttle asks for (nothing but its own inertia to turn).
const FREE_REV_RISE_S: f32 = 0.25;
/// Time constant of a free-revving engine falling back toward idle.
const FREE_REV_FALL_S: f32 = 0.5;
/// How far the limiter's ignition cut drops the revs before they climb
/// again, so a flat-out engine in neutral bounces off the limiter.
const FREE_REV_LIMITER_DROP_RPM: f32 = 250.0;

/// Engine rpm one tick on from `rpm` with nothing connected to the wheels
/// (neutral): the throttle opening sets a target between idle and just past
/// the limiter, which the revs chase with the engine's inertia and the
/// limiter cuts.
pub fn free_rev_rpm(rpm: f32, config: &CarConfig, throttle: f32, dt: f32) -> f32 {
    let limiter = config
        .engine
        .rev_limiter_rpm
        .max(config.redline_rpm)
        .min(config.max_engine_rpm.max(config.idle_rpm));
    let span = (limiter - config.idle_rpm).max(0.0);
    // Aim past the limiter so full throttle reaches it rather than creeping
    // up on it forever.
    let target = config.idle_rpm + throttle.clamp(0.0, 1.0) * span * 1.1;
    let rpm = rpm.max(config.idle_rpm);
    let tau = if target > rpm {
        FREE_REV_RISE_S
    } else {
        FREE_REV_FALL_S
    };
    let next = rpm + (target - rpm) * (1.0 - (-dt / tau).exp());
    if next >= limiter {
        (limiter - FREE_REV_LIMITER_DROP_RPM).max(config.idle_rpm)
    } else {
        next
    }
}

/// A car held on the grid during the countdown: it cannot move, but the
/// driver can pick a gear and blip the engine against the limiter. The
/// automatic box does nothing here; it takes first when the lights go out.
pub fn update_car_on_grid(
    state: &mut CarState,
    config: &CarConfig,
    input: &PlayerInputData,
    dt: f32,
) {
    if let Some(gear) = input.gear {
        let gear = gear_within_box(config, gear);
        if gear_engages(state.gear, gear, 0.0) {
            state.gear = gear;
        }
    }
    // With the car held, the clutch is in whatever gear is selected.
    state.engine_rpm = free_rev_rpm(state.engine_rpm, config, input.throttle, dt);
    state.throttle_input = input.throttle;
    state.brake_input = input.brake;
    state.steering_input = input.steering;
    state.auto_reverse_ticks = 0;
}

/// The gear a driver's request can select on this car: a gear past the
/// car's top gear means top gear. The wire lets any gear from -1 to 10
/// through (`PlayerInputData::sanitized`), whatever box the car has.
pub fn gear_within_box(config: &CarConfig, requested: i8) -> i8 {
    let top = config
        .gear_ratios
        .len()
        .saturating_sub(1)
        .min(i8::MAX as usize) as i8;
    requested.min(top)
}

/// The revs the wheels turn the engine at through the gear it is in, not
/// clamped to the limit: past it a downshift is over-revving the engine.
/// Zero in neutral.
pub fn geared_rpm(state: &CarState, config: &CarConfig) -> f32 {
    let ratio = match state.gear {
        g if g > 0 => config.gear_ratios.get(g as usize).copied().unwrap_or(0.0),
        0 => 0.0,
        _ => config.gear_ratios.first().copied().unwrap_or(0.0),
    };
    let wheel_rpm = state.speed_mps / (2.0 * PI * config.wheel_radius_m) * 60.0;
    wheel_rpm * ratio.abs() * config.final_drive_ratio
}

/// The gear a requested shift ends in. A box with downshift protection
/// (`TransmissionConfig::downshift_protection`) will not drop into a gear
/// that would spin the engine past its limit at this road speed: it stops
/// at the lowest gear on the way that fits, or stays where it is. Any other
/// request, and every request to a box without it, goes in as asked.
/// How long the dash shows that a downshift was refused, s.
pub const SHIFT_REFUSED_CUE_S: f32 = 0.6;

pub fn protected_gear(state: &CarState, config: &CarConfig, requested: i8) -> i8 {
    if !config.transmission.downshift_protection || requested < 1 || requested >= state.gear {
        return requested;
    }
    let wheel_rpm = state.speed_mps / (2.0 * PI * config.wheel_radius_m) * 60.0;
    let fits = |g: i8| {
        let ratio = config
            .gear_ratios
            .get(g as usize)
            .copied()
            .unwrap_or(0.0)
            .abs();
        wheel_rpm * ratio * config.final_drive_ratio <= config.max_engine_rpm
    };
    (requested..state.gear)
        .find(|&g| fits(g))
        .unwrap_or(state.gear)
}

/// Calculate engine output torque and RPM
/// The engine this tick: the net torque at the crank (negative when it
/// brakes the car), its revs, and the part of the torque the fuel made,
/// which is what burns it. A dry tank makes none.
fn calculate_engine_output(
    state: &CarState,
    config: &CarConfig,
    input: &PlayerInputData,
    air_density_ratio: f32,
    heat_limit: f32,
    dt: f32,
) -> (f32, f32, f32) {
    // Calculate wheel speed based on current velocity
    let wheel_rpm = if state.speed_mps > MIN_SPEED_THRESHOLD {
        (state.speed_mps / (2.0 * PI * config.wheel_radius_m)) * 60.0
    } else {
        0.0
    };

    // Calculate engine RPM from wheel speed through drivetrain
    let gear_ratio = if state.gear > 0 && (state.gear as usize) < config.gear_ratios.len() {
        config.gear_ratios[state.gear as usize]
    } else if state.gear == 0 {
        0.0 // Neutral
    } else {
        config.gear_ratios[0] // Reverse
    };

    // The wheels turning the engine at or past its limit: the limiter has
    // cut the fuel, so the engine cannot drive the car any faster in this
    // gear (and over-rev itself on the limiter alone).
    let past_limit = gear_ratio.abs() > 0.001
        && wheel_rpm * gear_ratio.abs() * config.final_drive_ratio >= config.max_engine_rpm;
    let engine_rpm = if gear_ratio.abs() > 0.001 {
        let geared_rpm = (wheel_rpm * gear_ratio.abs() * config.final_drive_ratio)
            .clamp(config.idle_rpm, config.max_engine_rpm);
        // Clutch-slip launch: at low road speed in the launch gears the
        // clutch slips, letting the engine rev toward a throttle-dependent
        // launch RPM and deliver its torque there instead of being pinned
        // to idle by the (near-zero) wheel speed.
        const CLUTCH_SLIP_MAX_SPEED_MPS: f32 = 10.0;
        const CLUTCH_SLIP_MAX_GEAR: i8 = 2;
        if state.speed_mps < CLUTCH_SLIP_MAX_SPEED_MPS
            && (state.gear < 0 || (1..=CLUTCH_SLIP_MAX_GEAR).contains(&state.gear))
            && input.throttle > 0.05
        {
            let launch_rpm =
                config.idle_rpm + input.throttle * (config.redline_rpm - config.idle_rpm) * 0.45;
            geared_rpm.max(launch_rpm)
        } else {
            geared_rpm
        }
    } else {
        free_rev_rpm(state.engine_rpm, config, input.throttle, dt)
    };

    let torque_at_rpm = engine_curve_torque_nm(config, engine_rpm);

    // Rev limiter torque cut
    let limiter_rpm = config.engine.rev_limiter_rpm.max(config.redline_rpm);
    let limiter_cut = if past_limit {
        0.0
    } else if engine_rpm >= limiter_rpm {
        // Hard cut near limiter
        0.2
    } else {
        1.0
    };

    // Engine braking & friction
    let rpm_frac = ((engine_rpm - config.idle_rpm)
        / (config.redline_rpm - config.idle_rpm).max(1.0))
    .clamp(0.0, 1.0);
    let engine_brake = if input.throttle < 0.01 {
        config.engine.engine_brake_torque_nm * rpm_frac
    } else {
        0.0
    };

    // A turbo still spooling holds back the boosted part of the curve.
    let torque_at_rpm = match &config.engine.turbo {
        Some(turbo) => torque_at_rpm * turbo.torque_factor(state.turbo_spool, input.throttle),
        None => torque_at_rpm,
    };

    // What the combustion makes: nothing once the tank is dry, and what
    // the air it breathes allows (thin air at altitude, dense on a cold
    // morning; exactly the curve on the reference day).
    let combustion_torque =
        if state.fuel_liters > 0.0 && config.fuel.stint_left_mj(state.stint_energy_used_mj) > 0.0 {
            input.throttle
                * torque_at_rpm
                * limiter_cut
                * engine_density_factor(config, air_density_ratio)
                * heat_limit
        } else {
            0.0
        };

    // Net torque produced by engine (positive = drive, negative = braking)
    let mut engine_torque = combustion_torque - engine_brake;

    // Always apply a small friction torque opposing rotation
    engine_torque -= config.engine.friction_torque_nm * rpm_frac;

    (engine_torque, engine_rpm, combustion_torque)
}

/// Share of a turbo engine's torque that follows the air's density: the
/// turbo makes up the rest (its wastegate holds the manifold pressure), so
/// a turbo loses a quarter of what a naturally aspirated engine does at
/// altitude.
pub const TURBO_DENSITY_SHARE: f32 = 0.25;

/// What the air's density (against the reference day the car is filed at)
/// does to a combustion engine's torque: all of it for a naturally
/// aspirated engine, [`TURBO_DENSITY_SHARE`] of it for a turbo. Exactly 1.0
/// on the reference day.
pub fn engine_density_factor(config: &CarConfig, air_density_ratio: f32) -> f32 {
    if air_density_ratio == 1.0 {
        return 1.0;
    }
    if config.engine.forced_induction || config.engine.turbo.is_some() {
        1.0 - TURBO_DENSITY_SHARE * (1.0 - air_density_ratio)
    } else {
        air_density_ratio
    }
}

/// Torque the engine makes at `rpm` with the throttle wide open, before the
/// limiter cut: the car's torque curve, or the legacy parabola (peak at ~60%
/// of the redline) for a car that has none.
pub(crate) fn engine_curve_torque_nm(config: &CarConfig, rpm: f32) -> f32 {
    if !config.engine.torque_curve.is_empty() {
        interpolate_torque_curve(&config.engine.torque_curve, rpm)
    } else {
        let rpm_normalized = (rpm - config.idle_rpm) / (config.redline_rpm - config.idle_rpm);
        let torque_factor = 1.0 - (rpm_normalized - 0.6).powi(2);
        config.max_engine_torque_nm * torque_factor.clamp(0.3, 1.0)
    }
}

/// What reaches the gearbox at full throttle: the curve less the engine's
/// internal friction, which grows with revs exactly as it does on the road.
fn full_throttle_net_torque_nm(config: &CarConfig, rpm: f32) -> f32 {
    let rpm_frac =
        ((rpm - config.idle_rpm) / (config.redline_rpm - config.idle_rpm).max(1.0)).clamp(0.0, 1.0);
    engine_curve_torque_nm(config, rpm) - config.engine.friction_torque_nm * rpm_frac
}

pub(crate) fn interpolate_torque_curve(curve: &[TorqueCurvePoint], rpm: f32) -> f32 {
    if curve.is_empty() {
        return 0.0;
    }

    // If curve isn't sorted, this still behaves reasonably for monotonic input, but
    // data authors should keep it ordered by RPM.
    if rpm <= curve[0].rpm {
        return curve[0].torque_nm;
    }
    if rpm >= curve[curve.len() - 1].rpm {
        return curve[curve.len() - 1].torque_nm;
    }

    for window in curve.windows(2) {
        let a = window[0];
        let b = window[1];
        if rpm >= a.rpm && rpm <= b.rpm {
            let t = (rpm - a.rpm) / (b.rpm - a.rpm).max(1.0);
            return a.torque_nm + (b.torque_nm - a.torque_nm) * t;
        }
    }

    curve[curve.len() - 1].torque_nm
}

/// Calculate drive torques for front and rear axles
fn calculate_drive_torques(engine_torque: f32, config: &CarConfig, gear: i8) -> (f32, f32) {
    if gear == 0 {
        return (0.0, 0.0); // Neutral
    }

    let gear_ratio = if gear > 0 && (gear as usize) < config.gear_ratios.len() {
        config.gear_ratios[gear as usize]
    } else {
        config.gear_ratios[0] // Reverse
    };

    let total_ratio = gear_ratio * config.final_drive_ratio;
    let wheel_torque = engine_torque * total_ratio * config.transmission.efficiency.clamp(0.0, 1.0);

    match config.drivetrain {
        Drivetrain::FWD => (wheel_torque, 0.0),
        Drivetrain::RWD => (0.0, wheel_torque),
        Drivetrain::AWD => {
            let (front, rear) = config.awd_shares();
            (wheel_torque * front, wheel_torque * rear)
        }
    }
}

/// One driven axle's torque shared between its left and right wheel,
/// `(left, right)`, given the torque each tyre can put on the road.
///
/// The wheels' speeds come out of the quasi-static slip solution rather than
/// a wheel ODE, and left and right roll at the same speed, so there is no
/// speed difference for a differential to act on. What is modelled is what
/// a differential decides on a corner exit: while both tyres can carry half
/// the torque each gets half; once the weaker one cannot, the stronger one
/// may take the weaker one's torque plus the locking torque (Assetto Corsa's
/// semantics: `preload_nm` plus `lock_power` or `lock_coast` times the axle
/// torque), and what it cannot take spins the weaker wheel. An open
/// differential therefore gives the gripping wheel no more than the
/// spinning one can hold; a locked one gives it everything the spinning one
/// cannot use. A viscous or Torsen unit is taken as a clutch pack with the
/// same figures.
///
/// `simulated = false` (every car without the key) is the old even split.
fn split_axle_torque(
    axle_torque: f32,
    capacity_left: f32,
    capacity_right: f32,
    on_power: bool,
    diff: &DifferentialConfig,
) -> (f32, f32) {
    let half = axle_torque / 2.0;
    if !diff.simulated {
        return (half, half);
    }
    let total = axle_torque.abs();
    let weak_capacity = capacity_left.min(capacity_right).max(0.0);
    if total / 2.0 <= weak_capacity {
        return (half, half);
    }
    let locking = match diff.differential_type {
        DifferentialType::Open => 0.0,
        DifferentialType::Locked => f32::INFINITY,
        DifferentialType::ClutchLSD | DifferentialType::ViscousLSD | DifferentialType::Torsen => {
            let lock = if on_power {
                diff.lock_power
            } else {
                diff.lock_coast
            };
            diff.preload_nm.max(0.0) + lock.clamp(0.0, 1.0) * total
        }
    };
    // A locked axle gives the stronger wheel everything the weaker cannot
    // use while it can carry it; past both wheels' grip the two spin at the
    // same slip, which the slip solution reads as the same overshoot, so the
    // torque is shared by grip. A limited-slip unit gives the stronger wheel
    // no more than that, and no more than the weaker wheel's torque plus
    // its locking torque; the rest spins the weaker wheel (in a car it
    // would flare the engine, which here is held to the road speed).
    let strong_capacity = capacity_left.max(capacity_right).max(0.0);
    let axle_capacity = weak_capacity + strong_capacity;
    let locked_strong = if total <= axle_capacity || axle_capacity <= 0.0 {
        total - weak_capacity
    } else {
        total * strong_capacity / axle_capacity
    };
    let strong = locked_strong.min(weak_capacity + locking);
    let weak = total - strong;
    let sign = axle_torque.signum();
    if capacity_left <= capacity_right {
        (weak * sign, strong * sign)
    } else {
        (strong * sign, weak * sign)
    }
}

/// Calculate weight transfer from acceleration
fn calculate_weight_transfer(
    config: &CarConfig,
    longitudinal_accel: f32,
    lateral_accel: f32,
    total_weight: f32,
) -> (f32, f32, f32) {
    let mass = total_weight / GRAVITY;
    // Longitudinal weight transfer
    let weight_transfer_long =
        (mass * longitudinal_accel * config.cog_height_m) / config.wheelbase_m;

    // Lateral weight transfer, per axle (`crate::geometry::lateral_transfer`):
    // through each axle's roll centre at once and through the springs and
    // bars by roll stiffness; without roll centres all of it is the
    // springs' and bars', split by roll stiffness, so with zero ARBs the
    // springs still resist roll and lateral transfer never vanishes.
    let (lateral_transfer_front, lateral_transfer_rear) = crate::geometry::lateral_transfer(
        config,
        mass,
        config.weight_distribution_front,
        lateral_accel,
    );

    (
        weight_transfer_long,
        lateral_transfer_front,
        lateral_transfer_rear,
    )
}

/// Wheel angle of the tightest turn the car can hold at `speed_mps`: the
/// radius at which cornering takes all its grip (downforce included), as a
/// steering angle `L·a/v²`.
/// `mass_kg` is the car as it stands, fuel included (`car_mass_kg`).
pub fn grip_limit_lock_rad(
    config: &CarConfig,
    mass_kg: f32,
    speed_mps: f32,
    downforce_n: f32,
) -> f32 {
    let mass = mass_kg.max(1.0);
    let load_ratio = 1.0 + downforce_n.max(0.0) / (mass * GRAVITY);
    let grip_accel = config.envelope_mu(load_ratio) * (GRAVITY + downforce_n.max(0.0) / mass);
    config.wheelbase_m * grip_accel / (speed_mps * speed_mps).max(1e-3)
}

/// Front slip the steering aid lets a stick at the stop hold, as a share
/// of the tyre's peak slip angle. The front tyres only make their peak
/// force at that slip, so with no allowance a stick at the stop held the
/// car short of its grip once the axles were balanced (`axle_positions`).
/// 0.7 of the peak is inside the flat top of the curve (over 95% of the
/// force), where extra lock is force, not scrub, and it is what the stop
/// gave at 60 m/s before the lock stopped double-counting the kinematic
/// angle (below), so a fast corner feels as it did.
const STEERING_AID_SLIP_ALLOWANCE: f32 = 0.7;

/// The speed-sensitive steering aid: the driver's input (-1..1, + = left)
/// turned into the share of the rack's lock the front wheels get.
///
/// Full input asks for the tightest turn the car can hold at this speed and
/// no more, so a pad's stick at the stop never overdrives the tyres: at
/// walking pace that is full lock, at 300 km/h about 2° for an F1 and under
/// half a degree for a road car with little downforce.
/// Any lock past it would only make the car rotate faster than it can
/// corner, which is how a flick of the stick at speed became a spin.
///
/// The lock is the larger of the kinematic angle for the tightest turn
/// (full lock at a crawl, a degree at speed) and the angle the front axle
/// is already travelling at toward that side plus the slip allowance.
/// Once the car is turning, the second term holds the fronts at the
/// allowance of slip whatever the speed, and with the tail out the stick
/// can still point the wheels past where the car is going and catch the
/// slide. The first version *added* the travel angle to the kinematic
/// angle and the allowance, and in a steady corner at the limit the travel
/// angle is the kinematic angle less the rear's slip, so the stop held the
/// fronts at the kinematic angle plus the allowance of slip: a degree
/// more at speed, 10° at 20 m/s, 18° at 12 m/s. A pad driver who leans
/// on the stop (every pad driver) scrubbed the fronts through every slow
/// corner at Zandvoort to 169 °C and 48% worn in a lap, with the rears
/// cold. Centred, the wheels stay straight: the aid never countersteers by
/// itself.
pub fn assisted_steering(
    config: &CarConfig,
    mass_kg: f32,
    input: f32,
    speed_mps: f32,
    downforce_n: f32,
    front_axle_travel_rad: f32,
) -> f32 {
    let full_lock = config.max_steering_angle_rad.max(1e-3);
    let toward_travel = (input.signum() * front_axle_travel_rad).max(0.0);
    let slip_allowance = STEERING_AID_SLIP_ALLOWANCE * config.tire_config.optimal_slip_angle_rad;
    let lock = grip_limit_lock_rad(config, mass_kg, speed_mps, downforce_n)
        .max(toward_travel + slip_allowance)
        .min(full_lock);
    (input.clamp(-1.0, 1.0) * lock / full_lock).clamp(-1.0, 1.0)
}

/// Ackermann steering geometry: (left, right) wheel angles for a centre
/// angle, positive to the LEFT as everywhere in the sim. The inner wheel runs
/// the tighter circle, so it turns further.
fn calculate_ackermann_steering(
    steering_angle: f32,
    wheelbase: f32,
    track_width: f32,
) -> (f32, f32) {
    if steering_angle.abs() < 0.001 {
        return (0.0, 0.0);
    }

    // Calculate turn radius
    let turn_radius = wheelbase / steering_angle.tan().abs();

    // Inner and outer wheel angles
    let inner_radius = turn_radius - track_width / 2.0;
    let outer_radius = turn_radius + track_width / 2.0;

    let inner_angle = (wheelbase / inner_radius).atan();
    let outer_angle = (wheelbase / outer_radius).atan();

    if steering_angle > 0.0 {
        // Turning left: the left wheel is inner
        (inner_angle, outer_angle)
    } else {
        // Turning right: the right wheel is inner
        (-outer_angle, -inner_angle)
    }
}

/// Magic-formula shape factors. Slip inputs are NORMALIZED (1.0 = the
/// tire's optimal slip), so the stiffness factor B places the curve's peak
/// at exactly 1.0: sin(C·atan(B·x)) peaks at B·x = tan(π/(2C)).
const PACEJKA_C_LONG: f32 = 1.9;
const PACEJKA_C_LAT: f32 = 1.3;

/// Absolute slip-ratio ceiling for wheelspin (deep in the magic formula's
/// falloff region). Reached when drive torque exceeds traction ~3x.
const WHEELSPIN_MAX_SLIP_RATIO: f32 = 0.35;
/// High traction control caps drive at this share of the longitudinal grip
/// left beside the lateral force, so a corner exit keeps a little in hand.
const TC_HIGH_LATERAL_MARGIN: f32 = 0.9;

/// Body-frame speed below which brakes produce no tire force (the low-speed
/// stop snap handles the final halt) and the launch model applies.
const BRAKE_DEADZONE_SPEED_MPS: f32 = 0.15;

fn pacejka(d: f32, c: f32, normalized_slip: f32) -> f32 {
    let b = (std::f32::consts::PI / (2.0 * c)).tan();
    d * (c * (b * normalized_slip).atan()).sin()
}

/// Invert the magic formula in its stable region: the normalized slip at
/// which the tire produces `force` (|force| <= d).
fn pacejka_inverse(d: f32, c: f32, force: f32) -> f32 {
    let b = (std::f32::consts::PI / (2.0 * c)).tan();
    (((force / d).clamp(-1.0, 1.0)).asin() / c).tan() / b
}

/// The share of the drive asked of the tyres that traction control let
/// through, over the wheels driving (1 with none cut, or no drive).
fn traction_kept(wheels: &[WheelForces]) -> f32 {
    let asked: f32 = wheels.iter().map(|w| w.drive_asked_n).sum();
    if asked < 1.0 {
        return 1.0;
    }
    let kept: f32 = wheels.iter().map(|w| w.drive_kept_n).sum();
    (kept / asked).clamp(0.0, 1.0)
}

/// Per-wheel longitudinal/lateral force solution.
#[derive(Clone, Copy, Default)]
struct WheelForces {
    fx: f32,
    fy: f32,
    slip_ratio: f32,
    slip_angle: f32,
    /// Wheel angular velocity (rad/s) consistent with the slip solution.
    omega: f32,
    /// ABS held the wheel at peak slip instead of letting it lock.
    abs_active: bool,
    /// Traction control cut drive torque to the traction limit.
    tc_active: bool,
    /// The drive force asked of the tyre, N (none braking), and what it
    /// was given: less where traction control cut it.
    drive_asked_n: f32,
    drive_kept_n: f32,
}

/// Where the zero-slip pneumatic trail has shrunk to nothing, in multiples of
/// the tyre's peak slip angle. As the rear of the contact patch starts to
/// slide, its centre of pressure walks forward toward the steering axis. The
/// aligning torque therefore peaks at about half the peak slip, well before
/// the lateral force does, and falls away through the limit: the wheel going
/// light is how a driver feels the fronts letting go. At 2.0 the fall was
/// 14% by the peak and nobody could feel it; at 1.4 it is about a third.
const PNEUMATIC_TRAIL_ZERO_AT_SLIP: f32 = 1.4;

/// How far past zero the pneumatic trail goes once the whole patch slides, as
/// a share of its zero-slip length. A real tyre's centre of pressure ends up
/// just ahead of the contact centre, so a washed-out front is lighter than
/// the caster alone would make it.
const PNEUMATIC_TRAIL_FLOOR: f32 = -0.1;

/// Caster (mechanical) trail as a share of the zero-slip pneumatic trail.
/// It never shrinks, so a sliding front still pulls the wheel toward where
/// the car is going, which is what winds the rim into a countersteer.
const MECHANICAL_TRAIL_SHARE: f32 = 0.35;

/// Scrub radius as a share of the zero-slip pneumatic trail: how far outboard
/// of the kingpin axis the contact patch sits. A longitudinal force on one
/// front tyre turns the wheel toward that side, so a tyre braking harder than
/// its partner (loaded on the outside of a corner, or on a different surface)
/// tugs the rim. Equal forces cancel.
const SCRUB_RADIUS_SHARE: f32 = 0.25;

/// Kingpin-inclination jacking arm, in zero-slip-trail units: steering lifts
/// the front of the car, so the axle's weight pulls the wheels back to the
/// centre. Small at racing lock; it is what centres the wheel at a crawl,
/// where the tyres have no slip to align with, and it grows with the load
/// braking puts on the front.
const JACKING_ARM_SHARE: f32 = 0.6;

/// Longest the contact patch grows over its static length, however much load
/// is on the tyre.
const MAX_CONTACT_PATCH_GROWTH: f32 = 2.0;

/// One front tyre as the steering column sees it.
#[derive(Clone, Copy, Debug, Default)]
struct FrontTyre {
    /// Lateral force, wheel frame, + = left.
    fy: f32,
    /// Longitudinal force, wheel frame, + = driving.
    fx: f32,
    slip_angle: f32,
    load_n: f32,
    steer_rad: f32,
    /// Radius of the tyre's friction circle, N (`d` in the magic formula).
    grip_n: f32,
    /// How much of the magic formula's lateral force the friction ellipse
    /// left the tyre (1 unless braking or drive took some of it), so the
    /// force can be solved again at a slightly different slip angle.
    lateral_scale: f32,
}

impl FrontTyre {
    fn of(
        forces: &WheelForces,
        load_n: f32,
        steer_rad: f32,
        grip_coefficient: f32,
        tire: &TireConfig,
    ) -> Self {
        let grip_n = grip_coefficient * load_n.max(0.0);
        let unscaled = -pacejka(
            grip_n,
            PACEJKA_C_LAT,
            forces.slip_angle / tire.optimal_slip_angle_rad.max(1e-4),
        );
        let lateral_scale = if unscaled.abs() > 1e-3 * grip_n.max(1.0) {
            (forces.fy / unscaled).clamp(0.0, 1.0)
        } else {
            1.0
        };
        Self {
            fy: forces.fy,
            fx: forces.fx,
            slip_angle: forces.slip_angle,
            load_n,
            steer_rad,
            grip_n,
            lateral_scale,
        }
    }

    /// The same tyre with its wheel turned `delta_rad` further left: the slip
    /// angle falls by as much, and the lateral force follows the magic
    /// formula under the same share of the friction ellipse.
    fn steered_by(self, delta_rad: f32, tire: &TireConfig) -> Self {
        let slip_angle = (self.slip_angle - delta_rad).clamp(-0.5, 0.5);
        let fy = -pacejka(
            self.grip_n,
            PACEJKA_C_LAT,
            slip_angle / tire.optimal_slip_angle_rad.max(1e-4),
        ) * self.lateral_scale;
        Self {
            fy,
            slip_angle,
            steer_rad: self.steer_rad + delta_rad,
            ..self
        }
    }
}

/// Steering input the column stiffness is measured over, either side of the
/// driver's own: a hundredth of full lock, a couple of degrees of rim.
const STIFFNESS_PROBE_INPUT: f32 = 0.01;

/// How the column torque changes with the steering input, per unit of input
/// (full lock is 1), around where the driver is holding it, in the torque's
/// units and sign. Negative while the tyres are gripping: turn the wheel
/// further left and the rim pushes harder to the right. It falls to nothing
/// at the aligning torque's crest and turns positive past it, where the
/// fronts are letting go.
///
/// The torque reaches the driver a network round trip after the rim moved,
/// which on its own is a spring that answers late: let go of the wheel in a
/// corner and it holds where it was for a few hundredths of a second, then
/// jumps. With this slope a wheel can work out the torque at the rim's
/// position *now* from the newest sample, and only what the slope does not
/// explain (the car's own motion) arrives late.
///
/// `steering_angle` is the centre angle the wheels are at; each wheel is
/// moved to where the Ackermann geometry puts it for the nudged angle, since
/// the inner wheel turns further than the outer, plus its own toe: the
/// tyres' `steer_rad` carries the toe, and a probe without it read every
/// toed wheel as turned by its toe on top of the nudge.
fn steering_column_stiffness(
    front: [FrontTyre; 2],
    config: &CarConfig,
    static_front_load_n: f32,
    steering_angle: f32,
    rad_per_input: f32,
) -> f32 {
    let delta = STIFFNESS_PROBE_INPUT * rad_per_input;
    let toe = crate::geometry::toe_steer_rad(&config.suspension);
    let at = |angle: f32| {
        let (left, right) =
            calculate_ackermann_steering(angle, config.wheelbase_m, config.track_width_front_m);
        let (left, right) = (left + toe[0], right + toe[1]);
        let [fl, fr] = front;
        steering_column_torque(
            [
                fl.steered_by(left - fl.steer_rad, &config.tire_config),
                fr.steered_by(right - fr.steer_rad, &config.tire_config),
            ],
            config,
            static_front_load_n,
        )
    };
    (at(steering_angle + delta) - at(steering_angle - delta)) / (2.0 * STIFFNESS_PROBE_INPUT)
}

/// Torque the two front tyres put into the steering column, `[left, right]`.
/// Positive turns the wheel left, the steering sign, so in a corner the
/// aligning part is against the lock: the self-centring a driver steers
/// against. Per tyre it is
///
/// - **aligning**: `-Fy · (pneumatic + caster trail)`. The pneumatic trail
///   is the contact patch's length, which grows with the square root of the
///   tyre's load, times a shape that shrinks with slip (see
///   [`PNEUMATIC_TRAIL_ZERO_AT_SLIP`]). The load is the tyre's own, so the
///   outside front loaded in a corner, the fronts loaded under braking and
///   the downforce at speed all make the rim heavier, and a front unloaded
///   over a crest or under power makes it light;
/// - **scrub**: `-side · scrub · Fx`, the pull toward a tyre braking harder
///   than its partner;
/// - **jacking**: `-load · arm · sin(steer)`, the axle's weight centring
///   the wheel.
///
/// 1.0 is the car's reference: the front axle cornering at its static grip
/// limit on zero-slip trail. Downforce and load transfer take it past 1. The
/// value is not clamped, because a device with more headroom can use it.
///
/// Shape of the aligning part, for an evenly and statically loaded axle at
/// slip `n` times the tyre's peak (C_LAT = 1.3): 0.53 at n = 0.2, a crest of
/// 0.69 around 0.45, 0.47 at the peak, 0.21 at 1.5 and about 0.18 from 2 on.
fn steering_column_torque(
    front: [FrontTyre; 2],
    config: &CarConfig,
    static_front_load_n: f32,
) -> f32 {
    let reference = config.axle_tyre_mu(true, static_front_load_n / 2.0)
        * static_front_load_n
        * (1.0 + MECHANICAL_TRAIL_SHARE);
    if reference <= 1.0 {
        return 0.0;
    }
    let peak_slip = config.tire_config.optimal_slip_angle_rad.max(1e-4);
    let static_tyre_load = (static_front_load_n / 2.0).max(1.0);
    let moment: f32 = front
        .iter()
        .zip([1.0f32, -1.0])
        .map(|(tyre, side)| {
            let n = (tyre.slip_angle / peak_slip).abs();
            let patch = (tyre.load_n.max(0.0) / static_tyre_load)
                .sqrt()
                .min(MAX_CONTACT_PATCH_GROWTH);
            let pneumatic =
                patch * (1.0 - n / PNEUMATIC_TRAIL_ZERO_AT_SLIP).max(PNEUMATIC_TRAIL_FLOOR);
            let aligning = -tyre.fy * (pneumatic + MECHANICAL_TRAIL_SHARE);
            let scrub = -side * SCRUB_RADIUS_SHARE * tyre.fx;
            let jacking = -tyre.load_n.max(0.0) * JACKING_ARM_SHARE * tyre.steer_rad.sin();
            aligning + scrub + jacking
        })
        .sum();
    moment / reference
}

/// Solve one wheel's tire forces from the applied torques using a
/// quasi-static torque balance (real slip-ratio behavior without the stiff
/// wheel ODE):
///
/// - While the requested longitudinal force fits inside the grip circle the
///   tire is in its stable region: it transmits exactly the request, at the
///   slip ratio the magic formula prescribes for that force.
/// - Excess drive torque spins the wheel up (`WHEELSPIN_SLIP_RATIO`, force
///   drops into the falloff region).
/// - Excess brake torque locks the wheel (slip −1, sliding-friction force)
///   — unless ABS is enabled, which holds the wheel at peak slip.
///
/// The friction ellipse then couples longitudinal and lateral force so a
/// braking or spinning tire loses cornering force and vice versa.
#[allow(clippy::too_many_arguments)]
fn solve_wheel_forces(
    v_long: f32, // Body-frame longitudinal velocity (+ = forward)
    v_lat: f32,  // Body-frame lateral velocity (+ = left)
    yaw_rate: f32,
    steer_angle: f32,
    wheel_pos_x: f32, // Distance from CoG (+ = front)
    drive_torque: f32,
    brake_force: f32,
    wheel_radius: f32,
    wheel_load: f32,
    grip_coefficient: f32,
    long_scale: f32,      // The tyre's grip along over its grip across (camber)
    slip_offset_rad: f32, // Camber thrust: the lean's slip, positive pushing left
    tire_config: &TireConfig,
    abs_enabled: bool,
    traction_control: TractionControl,
) -> WheelForces {
    // Wheel contact-patch velocity in the body frame: the body's own
    // velocity plus the rotational contribution at this wheel's position.
    // The lateral term is what lets tires resist sideways sliding — without
    // it the car is on ice.
    //
    // The slip solution is worked in the direction of travel (`dir`), so a
    // car backing up has the same grip as one going forwards. At a
    // standstill the direction is the one the drive is pushing.
    let dir = if v_long < -BRAKE_DEADZONE_SPEED_MPS
        || (v_long <= BRAKE_DEADZONE_SPEED_MPS && drive_torque < 0.0)
    {
        -1.0
    } else {
        1.0
    };
    let wheel_vel_x = v_long.abs().max(MIN_SPEED_THRESHOLD);
    let wheel_vel_y = v_lat + yaw_rate * wheel_pos_x;
    let free_rolling_omega = dir * wheel_vel_x / wheel_radius;

    if wheel_load < 1.0 {
        return WheelForces {
            omega: free_rolling_omega,
            ..Default::default()
        };
    }

    // Peak available force: `d` sideways, `dx` along the tyre. The two are
    // the same (a friction circle) unless the car's `[tires]` table gives
    // the tyre a longitudinal peak of its own, when they are the semi-axes
    // of a friction ellipse.
    let d = grip_coefficient * wheel_load;
    let dx = d * tire_config.longitudinal_grip_factor * long_scale;

    // Slip angle: angle between where the wheel points and where its
    // contact patch actually travels. Backing up, the steered wheel's
    // heading enters with the opposite sign.
    let slip_angle = if wheel_vel_x > MIN_SPEED_THRESHOLD {
        ((wheel_vel_y / wheel_vel_x).atan() - dir * steer_angle - slip_offset_rad).clamp(-0.5, 0.5)
    } else {
        0.0
    };

    // Lateral force (Fy): RESTORING — a positive slip angle means the
    // contact patch travels left of where the wheel points, so the tire
    // pushes right (negative). With the sign the other way the car turns
    // against the steering input and spins.
    let fy = -pacejka(
        d,
        PACEJKA_C_LAT,
        slip_angle / tire_config.optimal_slip_angle_rad,
    );

    // Net longitudinal torque on the wheel, along the direction of travel
    // (positive drives the car the way it is going, negative slows it).
    // Brakes produce nothing in the deadzone around standstill.
    let braking = if v_long.abs() > BRAKE_DEADZONE_SPEED_MPS {
        brake_force
    } else {
        0.0
    };
    let requested_force = (drive_torque * dir - braking * wheel_radius) / wheel_radius;

    // High traction control leaves the tyre a lateral budget: drive is capped
    // at what the friction circle has left beside the cornering force, less a
    // margin, so the ellipse below never has to scale the lateral force down.
    let tc_limit = match traction_control {
        TractionControl::High => {
            // The lateral force in longitudinal units, so the root is the
            // ellipse's remaining reach along the tyre.
            let fy_x = if d > 0.0 { fy * (dx / d) } else { 0.0 };
            ((dx * dx - fy_x * fy_x).max(0.0).sqrt() * TC_HIGH_LATERAL_MARGIN).min(dx)
        }
        TractionControl::Low | TractionControl::Off => dx,
    };
    let tc_enabled = traction_control != TractionControl::Off;

    let (fx, slip_ratio) = if tc_enabled && requested_force > tc_limit {
        // Traction control cuts drive torque to what the tyre can carry: at
        // Low the wheel is held at peak slip and delivers peak force, at High
        // it stays short of the peak with the lateral share kept.
        let normalized = pacejka_inverse(dx, PACEJKA_C_LONG, tc_limit);
        (
            tc_limit,
            (normalized * tire_config.optimal_slip_ratio).clamp(-1.0, 1.0),
        )
    } else if requested_force.abs() <= dx {
        // Stable region: the tire transmits exactly what is asked of it.
        let normalized = pacejka_inverse(dx, PACEJKA_C_LONG, requested_force);
        (
            requested_force,
            (normalized * tire_config.optimal_slip_ratio).clamp(-1.0, 1.0),
        )
    } else if requested_force < 0.0 {
        // Brake torque exceeds traction.
        if abs_enabled {
            // ABS holds the wheel at peak slip → peak braking force.
            (-dx, -tire_config.optimal_slip_ratio)
        } else {
            // Locked wheel: full negative slip, sliding-friction force from
            // the falloff region of the magic formula.
            let normalized = -1.0 / tire_config.optimal_slip_ratio;
            (pacejka(dx, PACEJKA_C_LONG, normalized), -1.0)
        }
    } else {
        // Drive torque exceeds traction: wheelspin. The spin depth grades
        // with the torque oversupply — a slight excess hovers just past the
        // peak (little force lost), a large excess spins deep into the
        // falloff region.
        let overshoot = (requested_force / dx).min(3.0);
        let slip = (tire_config.optimal_slip_ratio * (1.25 + (overshoot - 1.0) * 1.5))
            .min(WHEELSPIN_MAX_SLIP_RATIO);
        let normalized = slip / tire_config.optimal_slip_ratio;
        (pacejka(dx, PACEJKA_C_LONG, normalized), slip)
    };

    // Combined slip: friction ellipse. Longitudinal and lateral demands
    // share one grip budget; scale both down proportionally when the
    // combined demand exceeds it.
    let usage = ((fx / dx).powi(2) + (fy / d).powi(2)).sqrt();
    let (fx, fy) = if usage > 1.0 {
        (fx / usage, fy / usage)
    } else {
        (fx, fy)
    };
    // Back from the direction of travel to the body frame.
    let fx = fx * dir;

    // Wheel angular velocity consistent with the slip solution.
    let omega = free_rolling_omega * (1.0 + slip_ratio);

    WheelForces {
        fx,
        fy,
        slip_ratio,
        slip_angle,
        omega,
        abs_active: abs_enabled && requested_force < -dx,
        tc_active: tc_enabled && requested_force > tc_limit,
        drive_asked_n: requested_force.max(0.0),
        drive_kept_n: if tc_enabled && requested_force > tc_limit {
            tc_limit.max(0.0)
        } else {
            requested_force.max(0.0)
        },
    }
}

/// What a locked (not rolling) tyre pushes with: the sliding friction
/// (`dx` at the tail of the longitudinal curve), against the way its contact
/// patch travels over the road, `v_long` along the car and `v_lat` across it
/// (positive left). A slow patch keeps none of it, so a standing car is not
/// pushed about.
fn locked_wheel_force(v_long: f32, v_lat: f32, dx: f32, tire_config: &TireConfig) -> (f32, f32) {
    let speed = v_long.hypot(v_lat);
    if speed < BRAKE_DEADZONE_SPEED_MPS || dx <= 0.0 {
        return (0.0, 0.0);
    }
    let sliding = -pacejka(dx, PACEJKA_C_LONG, -1.0 / tire_config.optimal_slip_ratio);
    (-sliding * v_long / speed, -sliding * v_lat / speed)
}

/// Automatic gearbox. Where it shifts comes from the engine's torque curve,
/// not a fixed fraction of the redline: a gear is worth being in while it
/// puts more torque on the road than its neighbour would at the same road
/// speed. A peaky engine therefore shifts at the limiter and a torquey one
/// well short of it, each at the point that accelerates the car hardest.
///
/// The limiter is still a hard backstop for an engine that pulls all the way
/// to it (a torque curve flat to the redline has no crossover at all).
const AUTO_UPSHIFT_CEILING_FRAC: f32 = 0.98;
/// On throttle, a lower gear must pull this much harder than the current one
/// before the box kicks down. The margin is the hysteresis: right after an
/// upshift the gear below pulls about as hard as the new one, and without it
/// the box would hunt between the two.
const AUTO_KICKDOWN_TORQUE_GAIN: f32 = 1.05;
/// Throttle at or above which the driver is asking to accelerate, so the box
/// picks gears for torque; below it the box only keeps the revs up.
const AUTO_KICKDOWN_THROTTLE: f32 = 0.5;
/// Off throttle, drop a gear once revs have fallen out of the power band,
/// so there is drive waiting when the throttle comes back.
const AUTO_DOWNSHIFT_FRAC: f32 = 0.60;
/// Never downshift into a gear that would put the engine above this.
const AUTO_DOWNSHIFT_CEILING_FRAC: f32 = 0.92;
/// Minimum time between automatic shifts: a sequential box under braking
/// steps down one gear at a time rather than dumping four at once.
const AUTO_SHIFT_HOLD_S: f32 = 0.3;

/// Torque at the wheels, bar the constant final drive and efficiency, in
/// gear ratio `ratio` with the engine at `rpm` and the throttle wide open.
fn wheel_torque_potential(config: &CarConfig, ratio: f32, rpm: f32) -> f32 {
    full_throttle_net_torque_nm(config, rpm) * ratio
}

/// Whether the next gear up would put more torque on the road than this one
/// does now, at the same road speed.
fn next_gear_pulls_harder(config: &CarConfig, ratio_now: f32, ratio_up: f32, rpm: f32) -> bool {
    let rpm_up = rpm * ratio_up / ratio_now;
    rpm_up >= config.idle_rpm
        && wheel_torque_potential(config, ratio_up, rpm_up)
            > wheel_torque_potential(config, ratio_now, rpm)
}

/// Engine rpm at which the box leaves `gear` for the next one up on full
/// throttle: the torque crossover, or the limiter backstop if the engine
/// pulls all the way there. `None` in top gear.
pub fn auto_upshift_rpm(config: &CarConfig, gear: i8) -> Option<f32> {
    let g = usize::try_from(gear).ok().filter(|g| *g >= 1)?;
    let ratio_now = config.gear_ratios.get(g)?.abs();
    let ratio_up = config.gear_ratios.get(g + 1)?.abs();
    let ceiling = config.redline_rpm * AUTO_UPSHIFT_CEILING_FRAC;
    // Walk up from idle in 10 rpm steps; the curve is piecewise linear, so
    // this finds the crossover to well inside a tick's worth of revs.
    let mut rpm = config.idle_rpm;
    while rpm < ceiling {
        if next_gear_pulls_harder(config, ratio_now, ratio_up, rpm) {
            return Some(rpm);
        }
        rpm += 10.0;
    }
    Some(ceiling)
}

/// Speed below which the car counts as standing still: the automatic box
/// may change direction, and a manual shift into or out of reverse engages.
pub const DIRECTION_CHANGE_MAX_SPEED_MPS: f32 = 1.0;
/// How long the brake must be held at a standstill before the automatic box
/// selects reverse, so stopping at the end of a braking zone (or on the grid)
/// does not start the car backing up.
pub const AUTO_REVERSE_HOLD_S: f32 = 0.4;
/// Pedal travel that counts as "held" for the automatic box's direction
/// changes.
const AUTO_DIRECTION_PEDAL: f32 = 0.3;

/// Whether a shift from `from` to `to` engages with the car rolling at
/// `v_long` (body frame, + forwards). Reverse only goes in once the car is
/// no longer rolling forwards, and a forward gear once it is no longer
/// rolling backwards; neutral always engages.
pub fn gear_engages(from: i8, to: i8, v_long: f32) -> bool {
    match (from.signum(), to.signum()) {
        (_, -1) if from >= 0 => v_long < DIRECTION_CHANGE_MAX_SPEED_MPS,
        (-1, 1) => v_long > -DIRECTION_CHANGE_MAX_SPEED_MPS,
        _ => true,
    }
}

/// Gear the automatic box wants this tick, or `None` to keep the current
/// one. Holding the brake at a standstill selects reverse; the throttle at a
/// standstill in reverse or neutral selects first. Runs on the server
/// because it needs the car's torque curve and gear ratios, which the client
/// never learns from the wire protocol.
///
/// `input` is the driver's pedals as sent, not the swapped pair the car
/// drives on in reverse.
pub fn auto_gear_selection(
    state: &mut CarState,
    config: &CarConfig,
    input: &PlayerInputData,
    dt: f32,
) -> Option<i8> {
    // Direction changes come first and ignore the shift hold: the hold
    // paces a sequential box through its ratios, not a car at rest.
    let standstill = state.speed_mps < DIRECTION_CHANGE_MAX_SPEED_MPS;
    let braking_to_reverse = standstill
        && state.gear >= 0
        && input.brake >= AUTO_DIRECTION_PEDAL
        && input.throttle < AUTO_DIRECTION_PEDAL;
    if braking_to_reverse {
        state.auto_reverse_ticks = state.auto_reverse_ticks.saturating_add(1);
        if f32::from(state.auto_reverse_ticks) * dt >= AUTO_REVERSE_HOLD_S {
            state.auto_reverse_ticks = 0;
            state.auto_shift_hold_ticks = 0;
            return Some(-1);
        }
    } else {
        state.auto_reverse_ticks = 0;
    }
    if standstill && state.gear <= 0 && input.throttle >= AUTO_DIRECTION_PEDAL {
        state.auto_shift_hold_ticks = 0;
        return Some(1);
    }

    if state.auto_shift_hold_ticks > 0 {
        state.auto_shift_hold_ticks -= 1;
        return None;
    }
    let max_gear = (config.gear_ratios.len() as i8 - 1).max(1);
    let redline = config.redline_rpm.max(config.idle_rpm + 1.0);
    let rpm = state.engine_rpm;
    let ratio = |g: i8| {
        config
            .gear_ratios
            .get(g as usize)
            .map(|r| r.abs().max(1e-3))
    };
    let wanted = match state.gear {
        g if g < 0 => None,
        0 => (input.throttle > 0.05).then_some(1),
        g => {
            let upshift = match (ratio(g), ratio(g + 1)) {
                (Some(now), Some(up)) if g < max_gear => {
                    rpm >= redline * AUTO_UPSHIFT_CEILING_FRAC
                        || next_gear_pulls_harder(config, now, up, rpm)
                }
                _ => false,
            };
            let downshift = match (ratio(g), ratio(g - 1)) {
                (Some(now), Some(down)) if g > 1 => {
                    let rpm_down = rpm * down / now;
                    let fits = rpm_down <= redline * AUTO_DOWNSHIFT_CEILING_FRAC;
                    let wants = if input.throttle >= AUTO_KICKDOWN_THROTTLE {
                        wheel_torque_potential(config, down, rpm_down)
                            > wheel_torque_potential(config, now, rpm) * AUTO_KICKDOWN_TORQUE_GAIN
                    } else {
                        rpm < redline * AUTO_DOWNSHIFT_FRAC
                    };
                    fits && wants
                }
                _ => false,
            };
            if upshift {
                Some(g + 1)
            } else if downshift {
                Some(g - 1)
            } else {
                None
            }
        }
    };
    if wanted.is_some() {
        state.auto_shift_hold_ticks = (AUTO_SHIFT_HOLD_S / dt.max(1e-4)).round() as u16;
    }
    wanted
}

/// Half-width of the windowed nearest-point search around a previous tick's
/// index. At 420 Hz a car at 100 m/s moves 0.24 m per tick, a small fraction
/// of the window at typical centerline point spacing.
const CENTERLINE_SEARCH_WINDOW: usize = 32;

/// The pose on the centerline at `station_m` from the line: (x, y, z, yaw),
/// interpolated between the two samples either side, the yaw along the
/// segment. A station past the end lands on the last point, one before the
/// start on the first. Used to put a car down at a chosen distance along
/// the lap (the hotlap run-up); at least two points are expected.
pub fn pose_at_station(centerline: &[TrackPoint], station_m: f32) -> (f32, f32, f32, f32) {
    let last = centerline.len() - 1;
    let idx = centerline
        .partition_point(|p| p.distance_from_start_m < station_m)
        .clamp(1, last);
    let (a, b) = (&centerline[idx - 1], &centerline[idx]);
    let span = (b.distance_from_start_m - a.distance_from_start_m).max(1e-3);
    let t = ((station_m - a.distance_from_start_m) / span).clamp(0.0, 1.0);
    let yaw = (b.y - a.y).atan2(b.x - a.x);
    (
        a.x + (b.x - a.x) * t,
        a.y + (b.y - a.y) * t,
        a.z + (b.z - a.z) * t,
        yaw,
    )
}

/// How far above the centerline's own height a car being put down looks
/// for the road mesh: high enough to find a road that stands a little
/// above the centerline formula, never the deck of a bridge over it.
pub const SEAT_LOOKUP_M: f32 = 3.0;

/// The height a car is put down at (the grid, the hotlap run-up, the
/// garage): the road mesh under `(x, y)` when the track drives on one, so
/// a slot on a bridge lands on the deck; `centerline_z` otherwise.
pub fn seat_height(track: &TrackConfig, x: f32, y: f32, centerline_z: f32) -> f32 {
    match track.road_mesh.as_deref() {
        Some(mesh) => seat_height_on(mesh, x, y, centerline_z),
        None => centerline_z,
    }
}

/// [`seat_height`] on a given mesh.
pub fn seat_height_on(mesh: &RoadMesh, x: f32, y: f32, centerline_z: f32) -> f32 {
    mesh.contact_at(x, y, centerline_z + SEAT_LOOKUP_M)
        .map_or(centerline_z, |hit| hit.z)
}

/// Find the index of the centerline point nearest to (x, y).
///
/// With a `hint` (the previous tick's index) only a small window around it
/// is searched — O(1) instead of O(track points). If the best match sits at
/// the window edge (car teleported/reset, or moved further than the window),
/// the result is distrusted and a full scan runs instead.
pub fn find_nearest_centerline_idx(
    centerline: &[TrackPoint],
    x: f32,
    y: f32,
    hint: Option<usize>,
) -> Option<usize> {
    let n = centerline.len();
    if n == 0 {
        return None;
    }

    let dist_sq = |idx: usize| {
        let dx = x - centerline[idx].x;
        let dy = y - centerline[idx].y;
        dx * dx + dy * dy
    };

    if let Some(hint) = hint {
        if hint < n && n > 2 * CENTERLINE_SEARCH_WINDOW {
            let mut best_idx = hint;
            let mut best_d = dist_sq(hint);
            let mut best_off: usize = 0;
            for off in 1..=CENTERLINE_SEARCH_WINDOW {
                // Window with wraparound (tracks are typically closed loops)
                let fwd = (hint + off) % n;
                let back = (hint + n - off) % n;
                for idx in [fwd, back] {
                    let d = dist_sq(idx);
                    if d < best_d {
                        best_d = d;
                        best_idx = idx;
                        best_off = off;
                    }
                }
            }
            if best_off < CENTERLINE_SEARCH_WINDOW {
                return Some(best_idx);
            }
            // Best at window edge: hint unreliable, fall through to full scan
        }
    }

    let mut best_idx = 0;
    let mut best_d = f32::MAX;
    for idx in 0..n {
        let d = dist_sq(idx);
        if d < best_d {
            best_d = d;
            best_idx = idx;
        }
    }
    Some(best_idx)
}

/// Query ground/surface properties at a world-space position. `hint` is the
/// car's cached nearest-centerline index from the previous query, enabling a
/// windowed (near-constant-time) search; `z_ref` is the height of the point
/// asking (a wheel's hub, the car's centre), which is what decides which
/// of two stacked levels of the road mesh it is on.
///
/// The centerline is always sampled: it is the lap's spine, and the
/// nearest point, lateral, heading and widths every reader keys on. With a
/// road mesh (`TrackConfig::road_mesh`) the height and the surface class
/// come from the triangle under the point instead, and on a road or
/// pit-lane triangle so do the slope and banking everything downstream
/// reads, from its normal. On a curb, run-off or ground triangle the
/// centerline's slope and banking stand: a curb's lip is a 10° facet, and
/// a car whose centre crosses one would otherwise be pulled sideways and
/// rolled as if the road were banked that much. Where the mesh has nothing
/// under the point (past its outermost band, a hole, the clamped inside of
/// a hairpin) the centerline sample stands, exactly as without a mesh.
fn query_track_surface(
    track: &TrackConfig,
    world_x: f32,
    world_y: f32,
    hint: Option<usize>,
    z_ref: f32,
) -> Option<SurfaceQuerySample> {
    let sample = query_track_surface_centerline(track, world_x, world_y, hint)?;
    let Some(mesh) = track.road_mesh.as_deref() else {
        return Some(sample);
    };
    let Some(hit) = mesh.contact_at(world_x, world_y, z_ref) else {
        return Some(sample);
    };
    let surface = mesh.surface(hit.surface);
    let contact = RoadContact::from_surface(surface);
    let (slope_rad, banking_rad) = match contact {
        RoadContact::Road | RoadContact::PitLane => {
            slope_and_banking(hit.normal, sample.heading_rad)
        }
        _ => (sample.slope_rad, sample.banking_rad),
    };
    Some(SurfaceQuerySample {
        elevation: hit.z,
        slope_rad,
        banking_rad,
        mesh: Some(MeshHit {
            contact,
            friction: surface.friction,
            ground: mesh.ground(hit.surface),
        }),
        ..sample
    })
}

/// A road mesh normal as the centerline's slope (uphill along `heading_rad`
/// positive: `tan` of it is the grade) and banking (left edge up positive:
/// `sin` of it is the cross fall, the shear the centerline formula and the
/// track editor's ribbon both use).
fn slope_and_banking(normal: [f32; 3], heading_rad: f32) -> (f32, f32) {
    let (sin_h, cos_h) = heading_rad.sin_cos();
    let nz = normal[2].max(1e-6);
    let along = -(normal[0] * cos_h + normal[1] * sin_h) / nz;
    let across = (normal[0] * sin_h - normal[1] * cos_h) / nz;
    (along.atan(), across.clamp(-1.0, 1.0).asin())
}

/// Lateral distance past the road edge over which the surface blends from
/// the asphalt onto the baked ground, so the verge is a small ramp rather
/// than a step for the wheel that crosses the white line first.
const ROAD_EDGE_BLEND_M: f32 = 1.5;

/// Within this far past the road edge, baked ground more than
/// [`OTHER_LEVEL_M`] from the edge's height belongs to another level of the
/// circuit, so the road edge height is held instead. The exporter keeps the
/// verge within centimetres of the edge everywhere else, so only a grade
/// separation trips it: the lower road seen from a car on the bridge (the
/// deck reaches `DECK_OVERHANG_M`, 1.6 m, past the edge, the parapet a
/// little further), or the upper road seen from the lower one.
const DECK_REACH_M: f32 = 2.5;
/// See [`DECK_REACH_M`]; the exporter's `OVERHEAD_M`.
const OTHER_LEVEL_M: f32 = 3.0;

/// Height of the surface under (world_x, world_y) given the nearest
/// centerline point and the signed lateral offset (positive = right).
///
/// On the asphalt it is the centerline elevation sheared by the banking, the
/// formula the track editor bakes the road ribbon with, and on a profiled
/// road ([`TrackConfig::road_profile`]) its crown and bumps
/// ([`apexsim_formats::road_profile`]), which the road mesh is baked with
/// too; the road edge holds the edge's. Off the asphalt it is
/// the baked ground heightfield when the track ships one (the grass the
/// client actually draws), blended in over [`ROAD_EDGE_BLEND_M`]. Without a
/// heightfield the road-edge height is held, as before.
fn surface_elevation(
    track: &TrackConfig,
    nearest: &TrackPoint,
    lateral_offset: f32,
    world_x: f32,
    world_y: f32,
) -> f32 {
    let (half_width, edge_lateral) = if lateral_offset >= 0.0 {
        (nearest.width_right_m, nearest.width_right_m)
    } else {
        (nearest.width_left_m, -nearest.width_left_m)
    };
    let shear = nearest.banking_rad.sin();
    // Positive left, as the profile (and the content) count it; past an
    // edge it holds the edge's.
    let profile = if track.road_profile {
        apexsim_formats::road_profile::height_offset(
            nearest.x,
            nearest.y,
            nearest.heading_rad,
            -lateral_offset,
            nearest.width_left_m,
            nearest.width_right_m,
            nearest.banking_rad,
        )
    } else {
        0.0
    };
    let overhang = lateral_offset.abs() - half_width;
    if overhang <= 0.0 {
        return nearest.z - lateral_offset * shear + profile;
    }
    let edge_z = nearest.z - edge_lateral * shear + profile;
    match track.ground.as_ref() {
        Some(ground) => {
            let ground_z = ground.sample(world_x, world_y);
            if overhang <= DECK_REACH_M && (ground_z - edge_z).abs() > OTHER_LEVEL_M {
                return edge_z;
            }
            let t = (overhang / ROAD_EDGE_BLEND_M).clamp(0.0, 1.0);
            edge_z + (ground_z - edge_z) * t
        }
        None => edge_z,
    }
}

/// Longest gap between consecutive centerline points that still counts as a
/// segment of road. It separates a closed loop's last-to-first segment (a
/// normal point spacing) from an open track's two far-apart ends.
const MAX_CENTERLINE_SEGMENT_M: f32 = 50.0;

/// The centerline between the points either side of (x, y): the nearest
/// point on the polyline through `nearest` and its neighbours, as a
/// centerline point interpolated along that segment, plus the signed lateral
/// offset from it (positive = right).
///
/// Interpolating is what keeps the ground continuous under a wheel. Reading
/// the nearest point's height outright turns every slope into a staircase
/// (a centimetre or two per point at ~1 m spacing), and a wheel that drops
/// down one step a tick before its partner on the same axle reads it as a
/// 4 m/s suspension stroke: the damper puts the whole axle load on one wheel
/// and none on the other. At speed on Le Mans that happened several times a
/// second, with the unloaded rear wheel spinning up under drive, and the car
/// wobbled and stepped out on the straights.
pub(crate) fn centerline_at(
    centerline: &[TrackPoint],
    nearest: usize,
    x: f32,
    y: f32,
) -> (TrackPoint, f32) {
    let n = centerline.len();
    let p = &centerline[nearest];
    let neighbour = |idx: usize| {
        let q = &centerline[idx];
        let gap_sq = (q.x - p.x).powi(2) + (q.y - p.y).powi(2);
        (idx != nearest && gap_sq <= MAX_CENTERLINE_SEGMENT_M.powi(2)).then_some(idx)
    };
    let next = neighbour((nearest + 1) % n);
    let prev = neighbour((nearest + n - 1) % n);

    // Closest point on each segment touching `nearest`; the nearer one wins.
    let project = |a: usize, b: usize| {
        let (pa, pb) = (&centerline[a], &centerline[b]);
        let (sx, sy) = (pb.x - pa.x, pb.y - pa.y);
        let len_sq = (sx * sx + sy * sy).max(1e-9);
        let t = (((x - pa.x) * sx + (y - pa.y) * sy) / len_sq).clamp(0.0, 1.0);
        let dist_sq = (x - pa.x - sx * t).powi(2) + (y - pa.y - sy * t).powi(2);
        (a, b, t, dist_sq)
    };
    let segment = match (
        prev.map(|a| project(a, nearest)),
        next.map(|b| project(nearest, b)),
    ) {
        (Some(back), Some(fwd)) => Some(if back.3 < fwd.3 { back } else { fwd }),
        (back, fwd) => back.or(fwd),
    };
    let Some((a, b, t, _)) = segment else {
        // A single point: nothing to interpolate.
        let cross = (x - p.x) * p.heading_rad.sin() - (y - p.y) * p.heading_rad.cos();
        return (p.clone(), cross);
    };

    let (pa, pb) = (&centerline[a], &centerline[b]);
    let lerp = |from: f32, to: f32| from + (to - from) * t;
    let (sx, sy) = (pb.x - pa.x, pb.y - pa.y);
    let len = (sx * sx + sy * sy).sqrt().max(1e-6);
    let foot_x = lerp(pa.x, pb.x);
    let foot_y = lerp(pa.y, pb.y);
    // Positive = right of the direction of travel along the segment.
    let lateral_offset = ((x - foot_x) * sy - (y - foot_y) * sx) / len;
    let point = TrackPoint {
        x: foot_x,
        y: foot_y,
        z: lerp(pa.z, pb.z),
        distance_from_start_m: lerp(pa.distance_from_start_m, pb.distance_from_start_m),
        width_left_m: lerp(pa.width_left_m, pb.width_left_m),
        width_right_m: lerp(pa.width_right_m, pb.width_right_m),
        banking_rad: lerp(pa.banking_rad, pb.banking_rad),
        camber_rad: lerp(pa.camber_rad, pb.camber_rad),
        // A point's slope and heading describe the segment leaving it.
        slope_rad: pa.slope_rad,
        heading_rad: sy.atan2(sx),
        surface_type: p.surface_type,
        grip_modifier: p.grip_modifier,
    };
    (point, lateral_offset)
}

/// Centerline-backed surface query implementation.
fn query_track_surface_centerline(
    track: &TrackConfig,
    world_x: f32,
    world_y: f32,
    hint: Option<usize>,
) -> Option<SurfaceQuerySample> {
    let nearest_idx = find_nearest_centerline_idx(&track.centerline, world_x, world_y, hint)?;
    let (line, lateral_offset) = centerline_at(&track.centerline, nearest_idx, world_x, world_y);
    let half_width = if lateral_offset >= 0.0 {
        line.width_right_m
    } else {
        line.width_left_m
    };
    let on_pit_lane =
        lateral_offset.abs() > half_width && on_pit_lane_strip(track, world_x, world_y);

    Some(SurfaceQuerySample {
        nearest_point: nearest_idx,
        elevation: surface_elevation(track, &line, lateral_offset, world_x, world_y),
        banking_rad: line.banking_rad,
        slope_rad: line.slope_rad,
        heading_rad: line.heading_rad,
        lateral_offset,
        width_left: line.width_left_m,
        width_right: line.width_right_m,
        surface_type: line.surface_type,
        grip_modifier: line.grip_modifier,
        mesh: None,
        on_pit_lane,
    })
}

/// Whether `(x, y)` is on the pit lane's strip, from its sidecar: within
/// half the lane's width of its middle. Only asked past the road edge.
fn on_pit_lane_strip(track: &TrackConfig, x: f32, y: f32) -> bool {
    let Some(lane) = track.pit_lane.as_ref() else {
        return false;
    };
    if lane.nodes.len() < 2 || !lane.near(x, y, lane.width_m) {
        return false;
    }
    lane.locate(x, y, None).distance_m <= 0.5 * lane.width_m
}

/// Where a surface sample sits against the track limits: on the road, on the
/// curb band past its edge, or beyond both.
///
/// The curbs reach a little past the road edge: a driver who puts two wheels
/// on a curb is using the track, not cutting it, so the band counts as on it
/// (with the curb's own grip, and without the off-track speed penalty).
/// What is under a point of the car, as the sim distinguishes it: the
/// road, the curb band (still track), the prepared tarmac run-off past it
/// (off the track for the lap, but asphalt to drive on), or the grass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoadContact {
    Road,
    Curb,
    Runoff,
    Off,
    /// The pit lane (the road mesh's strip, or the pit sidecar's lane
    /// beside the centerline): asphalt with the road's grip, and on the
    /// track for the lap (`off_track` is false), so a lap with a stop counts.
    PitLane,
}

impl RoadContact {
    /// Off the track for the lap: past the curbs. The pit lane is not: a
    /// lap with a stop in it counts, and the limiter takes any shortcut
    /// the lane might be.
    pub fn off_track(self) -> bool {
        matches!(self, RoadContact::Runoff | RoadContact::Off)
    }

    /// What the driver feels: the tarmac run-off is as smooth as the road.
    pub fn feedback(self) -> ContactSurface {
        match self {
            RoadContact::Road | RoadContact::Runoff | RoadContact::PitLane => ContactSurface::Road,
            RoadContact::Curb => ContactSurface::Curb,
            RoadContact::Off => ContactSurface::Off,
        }
    }

    /// What a road mesh surface is to the sim. A road or curb surface an
    /// importer marks outside the track limits drives as run-off: asphalt,
    /// but off the track for the lap. A surface flagged `pit_lane` is the
    /// pit lane whatever its contact class.
    pub fn from_surface(surface: &crate::road_mesh::RoadSurface) -> Self {
        use crate::road_mesh::{CONTACT_CURB, CONTACT_OFF, CONTACT_PIT_LANE, CONTACT_RUNOFF};
        if surface.pit_lane {
            return RoadContact::PitLane;
        }
        match surface.contact {
            CONTACT_CURB if surface.valid_track => RoadContact::Curb,
            CONTACT_CURB | CONTACT_RUNOFF => RoadContact::Runoff,
            CONTACT_OFF => RoadContact::Off,
            CONTACT_PIT_LANE => RoadContact::PitLane,
            _ if surface.valid_track => RoadContact::Road,
            _ => RoadContact::Runoff,
        }
    }
}

/// `ground`'s two bits a wheel.
pub const GROUND_GRAVEL: u8 = 1;
pub const GROUND_SAND: u8 = 2;
pub const GROUND_DESERT: u8 = 3;

/// The wire's byte for a soft ground: 0 for grass, which throws no dust.
pub fn ground_byte(ground: OffGround) -> u8 {
    match ground {
        OffGround::Grass => 0,
        OffGround::Gravel => GROUND_GRAVEL,
        OffGround::Sand => GROUND_SAND,
        OffGround::Desert => GROUND_DESERT,
    }
}

/// `slide_flags`: a sliding tyre is bit `i`, a locked one bit `i + 4`.
pub const SLIDE_FLAG_LOCKED_SHIFT: u8 = 4;

/// What a tyre off the road and the run-off stands on. Grass is the
/// track's own off-track figures (`TrackSurface::off_track_grip`,
/// `off_track_rolling_resistance`); the others scale its grip and plough
/// with their own rolling resistance, which grows with the speed the tyre
/// meets them at: a car into a gravel trap is bogged down hard, and one
/// that has stopped in it can still crawl out. Unknown ground is grass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OffGround {
    #[default]
    Grass,
    /// A gravel trap (`off_gravel`).
    Gravel,
    /// A sand trap (`off_sand`): loose, deeper than gravel.
    Sand,
    /// A desert circuit's floor (`off_desert`): packed sand where another
    /// circuit has grass.
    Desert,
}

/// Speed into the ground at which a trap's rolling resistance reaches its
/// full figure, m/s (from its standing figure, linearly).
pub const TRAP_FULL_DRAG_MPS: f32 = 40.0;

impl OffGround {
    /// A ground by the name the bake gives it (`gravel`, `sand`, `desert`;
    /// a road mesh key without its `off_` prefix). Anything else is grass.
    pub fn from_kind(kind: &str) -> Self {
        match kind {
            "gravel" => OffGround::Gravel,
            "sand" => OffGround::Sand,
            "desert" => OffGround::Desert,
            _ => OffGround::Grass,
        }
    }

    /// A road mesh surface key (`off_gravel`, ...): an importer's own key
    /// that does not name one is grass.
    pub fn from_surface_key(key: &str) -> Self {
        key.strip_prefix("off_")
            .map_or(OffGround::Grass, OffGround::from_kind)
    }

    /// Grip as a share of the track's grass figure.
    pub fn grip_factor(self) -> f32 {
        match self {
            OffGround::Grass => 1.0,
            OffGround::Gravel => 0.8,
            OffGround::Sand => 0.7,
            OffGround::Desert => 0.9,
        }
    }

    /// Rolling resistance (a share of the tyre's load) at `speed_mps`
    /// along the tyre; `grass` is the track's own figure.
    pub fn rolling_resistance(self, grass: f32, speed_mps: f32) -> f32 {
        let (standing, full) = match self {
            OffGround::Grass => return grass,
            OffGround::Gravel => (0.08, 0.40),
            OffGround::Sand => (0.10, 0.50),
            OffGround::Desert => (0.07, 0.14),
        };
        standing + (full - standing) * (speed_mps / TRAP_FULL_DRAG_MPS).clamp(0.0, 1.0)
    }

    /// The `SurfaceType` the car reports while on it.
    fn surface_type(self) -> SurfaceType {
        match self {
            OffGround::Grass => SurfaceType::Grass,
            OffGround::Gravel => SurfaceType::Gravel,
            OffGround::Sand | OffGround::Desert => SurfaceType::Sand,
        }
    }
}

/// Grip of the tarmac run-off relative to the road: swept less often, no
/// rubber laid on it.
pub const RUNOFF_GRIP_FACTOR: f32 = 0.95;

/// How far grass grip strays either side of the track's figure, as a share
/// of it: drier and wetter turf, thinner and lusher grass, ruts.
pub const GRASS_GRIP_VARIATION: f32 = 0.2;
/// The size of a grass patch, metres: about a wheelbase, so the four tyres
/// of a car on the grass rarely stand on the same one.
const GRASS_PATCH_M: f32 = 2.5;

/// The grass under a point, as a multiplier on its grip, in
/// `1 +- GRASS_GRIP_VARIATION`: smooth value noise over the ground from an
/// integer hash of the cell, so it is the same patch every lap and every
/// replay (no RNG, no clock).
pub fn grass_grip_patch(x: f32, y: f32) -> f32 {
    let (gx, gy) = (x / GRASS_PATCH_M, y / GRASS_PATCH_M);
    let (ix, iy) = (gx.floor(), gy.floor());
    let ease = |f: f32| f * f * (3.0 - 2.0 * f);
    let (ex, ey) = (ease(gx - ix), ease(gy - iy));
    let corner = |dx: i64, dy: i64| {
        let cx = (ix as i64 + dx) as u64;
        let cy = (iy as i64 + dy) as u64;
        crate::wind::hash01(cx, cy ^ 0x6A55_5000_0000_0000) * 2.0 - 1.0
    };
    let top = corner(0, 0) + (corner(1, 0) - corner(0, 0)) * ex;
    let bottom = corner(0, 1) + (corner(1, 1) - corner(0, 1)) * ex;
    1.0 + GRASS_GRIP_VARIATION * (top + (bottom - top) * ey)
}

fn road_contact(track: &TrackConfig, surface: &SurfaceQuerySample) -> RoadContact {
    surface_contact(track, surface).0
}

/// The contact class under a sample and, off the road and run-off, the
/// ground there (grass otherwise).
fn surface_contact(track: &TrackConfig, surface: &SurfaceQuerySample) -> (RoadContact, OffGround) {
    // The mesh knows what it is standing on; the curb bands are only for
    // the centerline, and for wherever the mesh has nothing.
    if let Some(hit) = surface.mesh {
        let ground = if hit.contact == RoadContact::Off {
            hit.ground
        } else {
            OffGround::Grass
        };
        return (hit.contact, ground);
    }
    let half_width = if surface.lateral_offset >= 0.0 {
        surface.width_right
    } else {
        surface.width_left
    };
    let overhang = surface.lateral_offset.abs() - half_width;
    if overhang <= 0.0 {
        return (RoadContact::Road, OffGround::Grass);
    }
    let station_m = track
        .centerline
        .get(surface.nearest_point)
        .map_or(0.0, |p| p.distance_from_start_m);
    let (curb_width, runoff_reach) = track.curbs.as_ref().map_or((0.0, 0.0), |bands| {
        (
            bands.width_at(station_m, surface.lateral_offset),
            bands.runoff_at(station_m, surface.lateral_offset),
        )
    });
    if overhang <= curb_width {
        return (RoadContact::Curb, OffGround::Grass);
    }
    if surface.on_pit_lane {
        // The road mesh draws the lane as a surface of its own; without
        // one the sidecar's strip is the lane, not the grass beside it.
        return (RoadContact::PitLane, OffGround::Grass);
    }
    // A trap is laid over the run-off band, as the bake draws it.
    let bands = track.curbs.as_ref();
    if let Some(trap) = bands.and_then(|b| b.trap_at(station_m, surface.lateral_offset, overhang)) {
        return (RoadContact::Off, trap);
    }
    if overhang <= runoff_reach {
        (RoadContact::Runoff, OffGround::Grass)
    } else {
        (
            RoadContact::Off,
            bands.map_or(OffGround::Grass, |b| b.base_ground()),
        )
    }
}

/// Get track context at the car's current position
fn get_track_context(state: &CarState, track: &TrackConfig) -> TrackContext {
    let hint = state.nearest_centerline_idx.map(|i| i as usize);
    let Some(surface) = query_track_surface(track, state.pos_x, state.pos_y, hint, state.pos_z)
    else {
        return TrackContext::default();
    };
    track_context_of(track, &surface)
}

/// What the sim sees under a point, for tests and tools that hold the
/// road mesh against the centerline: the [`TrackContext`] a car there
/// would get, the contact class, and whether the road mesh answered.
#[derive(Debug, Clone)]
pub struct SurfaceProbe {
    pub context: TrackContext,
    pub contact: RoadContact,
    pub from_mesh: bool,
}

/// [`SurfaceProbe`] at `(x, y)`, asked from height `z_ref` (see
/// `query_track_surface`); `hint` seeds the centerline search.
pub fn probe_surface(
    track: &TrackConfig,
    x: f32,
    y: f32,
    z_ref: f32,
    hint: Option<usize>,
) -> Option<SurfaceProbe> {
    let surface = query_track_surface(track, x, y, hint, z_ref)?;
    Some(SurfaceProbe {
        context: track_context_of(track, &surface),
        contact: road_contact(track, &surface),
        from_mesh: surface.mesh.is_some(),
    })
}

/// The track context a surface sample gives a car standing on it.
fn track_context_of(track: &TrackConfig, surface: &SurfaceQuerySample) -> TrackContext {
    let surface = *surface;
    let (contact, ground) = surface_contact(track, &surface);
    // On the track as the physics means it — a surface with grip and no
    // grass drag. The tarmac run-off counts: it is asphalt. The lap's track
    // limits are judged per wheel (`WheelState::off_track`), where the
    // run-off is off.
    let is_on_track = contact != RoadContact::Off;

    // Determine surface type and grip: the class's own figure for this
    // track (weather-scaled at session creation), times the mesh surface's
    // multiplier where there is one (1.0 on every generated mesh).
    let (surface_type, grip_modifier) = match contact {
        RoadContact::Curb => (SurfaceType::Curb, track.track_surface.curb_grip),
        RoadContact::Road => (surface.surface_type, surface.grip_modifier),
        RoadContact::Runoff => (
            SurfaceType::Asphalt,
            surface.grip_modifier * RUNOFF_GRIP_FACTOR,
        ),
        RoadContact::PitLane => (SurfaceType::Asphalt, surface.grip_modifier),
        RoadContact::Off => (
            ground.surface_type(),
            if ground == OffGround::Grass {
                track.track_surface.off_track_grip
            } else {
                track.track_surface.off_track_grip * ground.grip_factor()
            },
        ),
    };
    let grip_modifier = grip_modifier * surface.mesh.map_or(1.0, |m| m.friction);

    TrackContext {
        nearest_point: surface.nearest_point,
        elevation: surface.elevation,
        banking_rad: surface.banking_rad,
        slope_rad: surface.slope_rad,
        heading_rad: surface.heading_rad,
        lateral_offset: surface.lateral_offset,
        is_on_track,
        surface_type,
        grip_modifier,
        width_left: surface.width_left,
        width_right: surface.width_right,
    }
}

/// Update telemetry data for 3D physics
#[allow(clippy::too_many_arguments)]
fn update_telemetry_3d(
    state: &mut CarState,
    config: &CarConfig,
    input: &PlayerInputData,
    _track_ctx: &TrackContext,
    fl_slip: (f32, f32),
    fr_slip: (f32, f32),
    rl_slip: (f32, f32),
    rr_slip: (f32, f32),
    _dt: f32,
) {
    // Slip per tyre; the temperatures, pressures and wear are the tyre
    // model's (`tyre_thermal`), stepped with the forces.
    for (tyre, (slip_ratio, slip_angle)) in state
        .tires
        .each_mut()
        .into_iter()
        .zip([fl_slip, fr_slip, rl_slip, rr_slip])
    {
        tyre.slip_ratio = slip_ratio;
        tyre.slip_angle_rad = slip_angle;
    }

    // The engine runs at its coolant's temperature (`engine_heat`, stepped
    // with the forces); the oil follows a little hotter and slower, and
    // thins as it heats.
    state.engine_temp_c = state.water_temp_c;
    let oil_blend = 1.0 - (-_dt / 60.0).exp();
    state.oil_temp_c += (state.water_temp_c + 5.0 - state.oil_temp_c) * oil_blend;
    state.oil_pressure_kpa = (400.0 - (state.oil_temp_c - 80.0) * 2.0).clamp(100.0, 500.0);
    let _ = (config, input);
}

/// Burn this tick's fuel: idle, plus what the combustion torque made at
/// these revs over the engine's efficiency (`FuelConfig::burn_lps`), so a
/// lift burns only idle and lifting early into a braking zone saves fuel.
/// A car.toml that still names `load_consumption_scale` (and no
/// `thermal_efficiency`) keeps the old throttle-times-revs rule. A dry
/// tank burns nothing.
fn update_fuel_consumption(
    state: &mut CarState,
    config: &CarConfig,
    input: &PlayerInputData,
    combustion_torque: f32,
    dt: f32,
) {
    state.stint_energy_pct = config.fuel.stint_pct(state.stint_energy_used_mj);
    if state.fuel_liters <= 0.0 || config.fuel.stint_left_mj(state.stint_energy_used_mj) <= 0.0 {
        state.fuel_consumption_lps = 0.0;
        return;
    }
    let fuel = &config.fuel;
    let load = match fuel.load_consumption_scale {
        Some(scale) => input.throttle * (state.engine_rpm / config.max_engine_rpm) * scale,
        None => fuel.burn_lps(combustion_torque * state.engine_rpm * (2.0 * PI / 60.0)),
    };
    state.fuel_consumption_lps = fuel.idle_consumption_lps + load;
    let before = state.fuel_liters;
    state.fuel_liters = (state.fuel_liters - state.fuel_consumption_lps * dt).max(0.0);
    if fuel.stint_energy_mj.is_some() {
        state.stint_energy_used_mj += fuel.energy_mj(before - state.fuel_liters);
    }
}

/// Check and resolve 3D OBB collisions between cars (owned-slice wrapper).
pub fn check_obb_collisions_3d(states: &mut [CarState], configs: &HashMap<CarConfigId, CarConfig>) {
    let mut refs: Vec<&mut CarState> = states.iter_mut().collect();
    check_collisions_refs(&mut refs, configs);
}

/// Forget last tick's contact: what the car-car pass does to every car
/// before it looks for new ones, and so what a car alone on the track goes
/// through each tick (`car_step::step_lone_car`).
pub fn clear_contact(state: &mut CarState) {
    state.is_colliding = false;
    state.collision_normal_x = 0.0;
    state.collision_normal_y = 0.0;
    state.collision_normal_z = 0.0;
}

/// Check and resolve collisions on a slice of mutable references — lets the
/// caller pass `participants.values_mut().collect()` directly, avoiding a
/// full clone + map rebuild of every CarState per tick. Returns the pairs
/// found touching this tick, in the order checked, with how fast they were
/// closing (`crate::incidents` keeps the race's contacts from them).
pub fn check_collisions_refs(
    states: &mut [&mut CarState],
    configs: &HashMap<CarConfigId, CarConfig>,
) -> Vec<crate::incidents::CarContact> {
    let mut contacts = Vec::new();
    // Reset collision flags
    for state in states.iter_mut() {
        clear_contact(state);
    }

    // Check all pairs; a car towed away or held by a recovery is in
    // nobody's way.
    for i in 0..states.len() {
        for j in (i + 1)..states.len() {
            if states[i].is_ghost() || states[j].is_ghost() {
                continue;
            }
            let config_i = configs.get(&states[i].car_config_id);
            let config_j = configs.get(&states[j].car_config_id);

            if let (Some(cfg_i), Some(cfg_j)) = (config_i, config_j) {
                if let Some(overlap) = check_obb_overlap(states[i], cfg_i, states[j], cfg_j) {
                    // Mark as colliding
                    states[i].is_colliding = true;
                    states[j].is_colliding = true;

                    // SAT gives the minimum-translation normal (a → b)
                    let nx = overlap.normal_x;
                    let ny = overlap.normal_y;
                    let nz = 0.0;

                    states[i].collision_normal_x = -nx;
                    states[i].collision_normal_y = -ny;
                    states[i].collision_normal_z = -nz;
                    states[j].collision_normal_x = nx;
                    states[j].collision_normal_y = ny;
                    states[j].collision_normal_z = nz;

                    // Separate exactly by penetration depth, split inversely
                    // proportional to mass (light car moves further).
                    let inv_mass_i = 1.0 / car_mass_kg(cfg_i, states[i]).max(1.0);
                    let inv_mass_j = 1.0 / car_mass_kg(cfg_j, states[j]).max(1.0);
                    let total_inv_mass = inv_mass_i + inv_mass_j;
                    let sep_i = overlap.penetration * inv_mass_i / total_inv_mass;
                    let sep_j = overlap.penetration * inv_mass_j / total_inv_mass;
                    states[i].pos_x -= nx * sep_i;
                    states[i].pos_y -= ny * sep_i;
                    states[j].pos_x += nx * sep_j;
                    states[j].pos_y += ny * sep_j;

                    // Calculate impact velocity and apply impulse
                    let rel_vel_x = states[j].vel_x - states[i].vel_x;
                    let rel_vel_y = states[j].vel_y - states[i].vel_y;
                    let rel_vel_normal = rel_vel_x * nx + rel_vel_y * ny;

                    // Both drivers feel the hit by how fast they were closing.
                    let closing_mps = (-rel_vel_normal).max(0.0);
                    states[i].feedback.record_impact(closing_mps);
                    states[j].feedback.record_impact(closing_mps);
                    contacts.push(crate::incidents::CarContact {
                        a: states[i].player_id,
                        b: states[j].player_id,
                        closing_mps,
                    });

                    if rel_vel_normal < 0.0 {
                        // Collision impulse (elastic coefficient)
                        let restitution = 0.3;
                        let impulse = -(1.0 + restitution) * rel_vel_normal;
                        let impulse = impulse / total_inv_mass;

                        let dv_i = (-impulse * nx * inv_mass_i, -impulse * ny * inv_mass_i);
                        let dv_j = (impulse * nx * inv_mass_j, impulse * ny * inv_mass_j);
                        states[i].vel_x += dv_i.0;
                        states[i].vel_y += dv_i.1;
                        states[j].vel_x += dv_j.0;
                        states[j].vel_y += dv_j.1;
                        let kick_i = impact_steer_kick(states[i], cfg_i, dv_i, 0.0, None);
                        let kick_j = impact_steer_kick(states[j], cfg_j, dv_j, 0.0, None);
                        states[i].feedback.record_steer_kick(kick_i);
                        states[j].feedback.record_steer_kick(kick_j);
                    }

                    // Recalculate speeds
                    states[i].speed_mps = (states[i].vel_x.powi(2)
                        + states[i].vel_y.powi(2)
                        + states[i].vel_z.powi(2))
                    .sqrt();
                    states[j].speed_mps = (states[j].vel_x.powi(2)
                        + states[j].vel_y.powi(2)
                        + states[j].vel_z.powi(2))
                    .sqrt();

                    // Apply damage from the CLOSING speed along the contact
                    // normal — not the cars' travel speed. Two cars racing
                    // side by side at 250 km/h that touch lightly have a
                    // closing speed near zero; using travel speed bricked
                    // whole packs from incidental contact.
                    // Only while closing: two cars left overlapping after
                    // the push-out took damage on every tick of the overlap,
                    // so a scrape cost more the faster the sim ticked.
                    let impact_speed = rel_vel_normal.abs().min(50.0);
                    if rel_vel_normal < 0.0 && impact_speed > 1.0 {
                        let damage_amount = crate::damage::impact_damage(impact_speed);

                        let angle_i = (ny.atan2(nx) - states[i].yaw_rad).rem_euclid(2.0 * PI);
                        let angle_j = (ny.atan2(nx) - states[j].yaw_rad + PI).rem_euclid(2.0 * PI);

                        apply_damage_to_car(states[i], angle_i, damage_amount);
                        apply_damage_to_car(states[j], angle_j, damage_amount);
                    }
                }
            }
        }
    }
    contacts
}

/// Another car as the own car's step meets it on a predicting client
/// (`collide_with_boxes`): where it is at the tick being stepped, how fast it
/// moves, its box and its mass. A contact pushes it and changes its speed
/// as the car-car pass does; it does not steer or brake.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ContactBox {
    pub pos_x: f32,
    pub pos_y: f32,
    pub pos_z: f32,
    pub yaw_rad: f32,
    pub vel_x: f32,
    pub vel_y: f32,
    pub length_m: f32,
    pub width_m: f32,
    pub height_m: f32,
    pub mass_kg: f32,
}

impl ContactBox {
    /// A car's box where its state has it (`config` the shared one, as the
    /// car-car pass reads it).
    pub fn of(state: &CarState, config: &CarConfig) -> Self {
        Self {
            pos_x: state.pos_x,
            pos_y: state.pos_y,
            pos_z: state.pos_z,
            yaw_rad: state.yaw_rad,
            vel_x: state.vel_x,
            vel_y: state.vel_y,
            length_m: config.length_m,
            width_m: config.width_m,
            height_m: config.height_m,
            mass_kg: car_mass_kg(config, state),
        }
    }
}

/// The car-car pass (`check_collisions_refs`) between one car and other
/// cars given as boxes: the same overlap test, push-out by mass share and
/// impulse for both, and for `state` the hit felt, the steering kick and
/// the damage, box by box in the order given. It clears last tick's contact
/// first, as the pass does. A predicting client steps its car among the
/// others with it (`car_step::step_car_among`), the others carried on from
/// where it last heard them. Returns whether any box touched.
pub fn collide_with_boxes(
    state: &mut CarState,
    config: &CarConfig,
    boxes: &mut [ContactBox],
) -> bool {
    clear_contact(state);
    if state.is_ghost() {
        return false;
    }
    let mut touched = false;
    for other in boxes.iter_mut() {
        let dz = (state.pos_z - other.pos_z).abs();
        if dz >= (config.height_m + other.height_m) / 2.0 {
            continue;
        }
        let Some(overlap) = obb_overlap(
            (state.pos_x, state.pos_y),
            (state.yaw_rad.cos(), state.yaw_rad.sin()),
            config.length_m / 2.0,
            config.width_m / 2.0,
            (other.pos_x, other.pos_y),
            (other.yaw_rad.cos(), other.yaw_rad.sin()),
            other.length_m / 2.0,
            other.width_m / 2.0,
        ) else {
            continue;
        };
        touched = true;
        let nx = overlap.normal_x;
        let ny = overlap.normal_y;
        state.is_colliding = true;
        state.collision_normal_x = -nx;
        state.collision_normal_y = -ny;
        state.collision_normal_z = -0.0;

        let inv_mass_i = 1.0 / car_mass_kg(config, state).max(1.0);
        let inv_mass_j = 1.0 / other.mass_kg.max(1.0);
        let total_inv_mass = inv_mass_i + inv_mass_j;
        let sep_i = overlap.penetration * inv_mass_i / total_inv_mass;
        let sep_j = overlap.penetration * inv_mass_j / total_inv_mass;
        state.pos_x -= nx * sep_i;
        state.pos_y -= ny * sep_i;
        other.pos_x += nx * sep_j;
        other.pos_y += ny * sep_j;

        let rel_vel_x = other.vel_x - state.vel_x;
        let rel_vel_y = other.vel_y - state.vel_y;
        let rel_vel_normal = rel_vel_x * nx + rel_vel_y * ny;
        let closing_mps = (-rel_vel_normal).max(0.0);
        state.feedback.record_impact(closing_mps);
        if rel_vel_normal < 0.0 {
            let restitution = 0.3;
            let impulse = -(1.0 + restitution) * rel_vel_normal;
            let impulse = impulse / total_inv_mass;
            let dv_i = (-impulse * nx * inv_mass_i, -impulse * ny * inv_mass_i);
            state.vel_x += dv_i.0;
            state.vel_y += dv_i.1;
            other.vel_x += impulse * nx * inv_mass_j;
            other.vel_y += impulse * ny * inv_mass_j;
            let kick = impact_steer_kick(state, config, dv_i, 0.0, None);
            state.feedback.record_steer_kick(kick);
        }
        state.speed_mps = (state.vel_x.powi(2) + state.vel_y.powi(2) + state.vel_z.powi(2)).sqrt();
        let impact_speed = rel_vel_normal.abs().min(50.0);
        if rel_vel_normal < 0.0 && impact_speed > 1.0 {
            let damage_amount = crate::damage::impact_damage(impact_speed);
            let angle = (ny.atan2(nx) - state.yaw_rad).rem_euclid(2.0 * PI);
            apply_damage_to_car(state, angle, damage_amount);
        }
    }
    touched
}

/// Result of an OBB separating-axis test: the minimum-translation vector.
struct ObbOverlap {
    /// Unit normal pointing from car A toward car B
    normal_x: f32,
    normal_y: f32,
    /// Overlap depth along the normal (meters)
    penetration: f32,
}

/// Yaw-aware oriented-bounding-box overlap test (SAT on the two cars'
/// rectangles in the ground plane, plus a height gate). Returns the
/// minimum-translation vector when the boxes overlap.
fn check_obb_overlap(
    state_a: &CarState,
    config_a: &CarConfig,
    state_b: &CarState,
    config_b: &CarConfig,
) -> Option<ObbOverlap> {
    // Height gate first (cars at different elevations don't collide)
    let dz = (state_a.pos_z - state_b.pos_z).abs();
    if dz >= (config_a.height_m + config_b.height_m) / 2.0 {
        return None;
    }
    obb_overlap(
        (state_a.pos_x, state_a.pos_y),
        (state_a.yaw_rad.cos(), state_a.yaw_rad.sin()),
        config_a.length_m / 2.0,
        config_a.width_m / 2.0,
        (state_b.pos_x, state_b.pos_y),
        (state_b.yaw_rad.cos(), state_b.yaw_rad.sin()),
        config_b.length_m / 2.0,
        config_b.width_m / 2.0,
    )
}

/// Separating-axis test between two rectangles in the ground plane, each
/// given by its centre, unit forward axis and half extents along and
/// across it. The normal points from A toward B.
#[allow(clippy::too_many_arguments)]
fn obb_overlap(
    center_a: (f32, f32),
    fwd_a: (f32, f32),
    half_l_a: f32,
    half_w_a: f32,
    center_b: (f32, f32),
    fwd_b: (f32, f32),
    half_l_b: f32,
    half_w_b: f32,
) -> Option<ObbOverlap> {
    // Local axes of each box (forward, left)
    let ax_a = fwd_a;
    let ay_a = (-fwd_a.1, fwd_a.0);
    let ax_b = fwd_b;
    let ay_b = (-fwd_b.1, fwd_b.0);

    let dx = center_b.0 - center_a.0;
    let dy = center_b.1 - center_a.1;

    // Projected extent of a box onto a unit axis
    let extent = |axis: (f32, f32), fwd: (f32, f32), left: (f32, f32), hl: f32, hw: f32| {
        hl * (axis.0 * fwd.0 + axis.1 * fwd.1).abs()
            + hw * (axis.0 * left.0 + axis.1 * left.1).abs()
    };

    let mut min_penetration = f32::INFINITY;
    let mut best_axis = (0.0f32, 0.0f32);

    for axis in [ax_a, ay_a, ax_b, ay_b] {
        let center_dist = dx * axis.0 + dy * axis.1;
        let overlap = extent(axis, ax_a, ay_a, half_l_a, half_w_a)
            + extent(axis, ax_b, ay_b, half_l_b, half_w_b)
            - center_dist.abs();
        if overlap <= 0.0 {
            return None; // Separating axis found
        }
        if overlap < min_penetration {
            min_penetration = overlap;
            // Orient the axis from A toward B
            best_axis = if center_dist >= 0.0 {
                axis
            } else {
                (-axis.0, -axis.1)
            };
        }
    }

    Some(ObbOverlap {
        normal_x: best_axis.0,
        normal_y: best_axis.1,
        penetration: min_penetration,
    })
}

/// Apply damage to a car based on collision angle: the zone the hit came
/// from takes it, and a hit to the nose dents the engine behind it too
/// (`crate::damage`), scaled by the driver's damage level. A zone at 100%
/// puts the car out, unless the damage is only drawn
/// (`DamageLevel::VisualOnly`).
pub(crate) fn apply_damage_to_car(car: &mut CarState, angle: f32, damage_amount: f32) {
    let raw = damage_amount;
    let damage_amount = raw * car.damage_scale();
    if damage_amount <= 0.0 {
        return;
    }
    let engine_share = raw * car.engine_damage_scale() * crate::damage::NOSE_TO_ENGINE;
    // The hardest hit since the session last looked: what sheds debris and
    // may puncture the tyre nearest it (`GameSession::update_debris`); a
    // hit that is only drawn does neither.
    let felt = car.damage_level.unwrap_or_default().costs_performance();
    if damage_amount > car.last_hit_pct && felt {
        car.last_hit_pct = damage_amount;
        car.last_hit_angle = angle;
    }
    // Where along its face the zone was hit, for the dent.
    let (zone, at) = crate::damage::hit_zone(angle);
    let before = match zone {
        crate::damage::HitZone::Front => car.damage.front_damage_percent,
        crate::damage::HitZone::Rear => car.damage.rear_damage_percent,
        crate::damage::HitZone::Left => car.damage.left_damage_percent,
        crate::damage::HitZone::Right => car.damage.right_damage_percent,
    };
    car.damage.hit_at.note(zone, at, before, damage_amount);
    if !(PI / 4.0..=7.0 * PI / 4.0).contains(&angle) {
        car.damage.front_damage_percent =
            (car.damage.front_damage_percent + damage_amount).min(100.0);
        car.damage.engine_damage_percent =
            (car.damage.engine_damage_percent + engine_share).min(100.0);
    } else if (PI / 4.0..3.0 * PI / 4.0).contains(&angle) {
        car.damage.left_damage_percent =
            (car.damage.left_damage_percent + damage_amount).min(100.0);
    } else if (3.0 * PI / 4.0..5.0 * PI / 4.0).contains(&angle) {
        car.damage.rear_damage_percent =
            (car.damage.rear_damage_percent + damage_amount).min(100.0);
    } else {
        car.damage.right_damage_percent =
            (car.damage.right_damage_percent + damage_amount).min(100.0);
    }

    car.damage.refresh();
    car.keep_visual_damage_drivable();
}

// ---------------------------------------------------------------------------
// Walls
// ---------------------------------------------------------------------------

/// A wall is solid this far below its footing too, so a car on a verge a
/// little lower than the barrier's base still meets it.
const WALL_BELOW_M: f32 = 0.3;
/// Half-thickness a wall face is given for the overlap test.
const WALL_HALF_THICKNESS_M: f32 = 0.05;
/// Fraction of the tangential speed lost per second while the flank grinds
/// along a wall.
const WALL_SCRAPE_RATE_PER_SEC: f32 = 0.4;
/// Fraction of speed a car loses per second while riding a sausage kerb.
const KERB_SCRUB_RATE_PER_SEC: f32 = 0.6;
/// Closing speed reported to the feedback while on a kerb, so it rumbles.
const KERB_JOLT_MPS: f32 = 1.5;
/// Cap on the yaw-rate change one wall contact may apply.
const WALL_MAX_YAW_KICK_RAD_S: f32 = 4.0;
/// Steering-column kick, in reference torques, per m/s the front axle is
/// shoved sideways (or a front corner stopped) by a hit. A 5 m/s side swipe
/// is well past anything the tyres can put into the rim.
const STEER_KICK_PER_MPS: f32 = 0.35;
/// A front corner stopped short kicks this much per m/s against a sideways
/// shove: the scrub radius is a shorter lever than the trail.
const STEER_KICK_CORNER_SHARE: f32 = 0.5;
/// Largest kick one hit reports; the client soft-limits it anyway.
const MAX_STEER_KICK: f32 = 3.0;

/// The jolt a hit puts through the steering column, from the velocity change
/// it gave the car (`dv`, world frame, m/s), the yaw-rate change and, when
/// known, where it landed (`contact`, world offset from the car's centre).
/// Positive turns the wheel left, as the steering torque does.
///
/// Either way the rim is yanked toward the side that was hit. A front tyre
/// shoved sideways at its contact patch, which trails the steering axis,
/// turns the wheel toward the push's source, as the aligning torque would;
/// and a front corner stopped short turns it toward that corner, as a tyre
/// braking alone does through the scrub radius.
fn impact_steer_kick(
    state: &CarState,
    config: &CarConfig,
    dv: (f32, f32),
    dyaw: f32,
    contact: Option<(f32, f32)>,
) -> f32 {
    let (sin_yaw, cos_yaw) = state.yaw_rad.sin_cos();
    let (front_axle_x, _) = axle_positions(config);
    let dv_long = dv.0 * cos_yaw + dv.1 * sin_yaw;
    let dv_lat = -dv.0 * sin_yaw + dv.1 * cos_yaw + dyaw * front_axle_x;
    let mut kick = -dv_lat;
    if let Some((cx, cy)) = contact {
        let ahead = cx * cos_yaw + cy * sin_yaw;
        let left = -cx * sin_yaw + cy * cos_yaw;
        if ahead > 0.0 {
            // Only a rearward jolt stops a corner; a push from behind is
            // taken by the body, not the wheels.
            kick += left.signum() * (-dv_long).max(0.0) * STEER_KICK_CORNER_SHARE;
        }
    }
    (kick * STEER_KICK_PER_MPS).clamp(-MAX_STEER_KICK, MAX_STEER_KICK)
}

/// Stop every car at the track's walls (`TrackConfig::walls`, the baked
/// barriers). Runs after the car-car pass, so the contact flags it sets
/// survive the tick; a track without a walls sidecar has nothing to hit.
pub fn check_wall_collisions(
    states: &mut [&mut CarState],
    configs: &HashMap<CarConfigId, CarConfig>,
    track: &TrackConfig,
    dt: f32,
) {
    if track.walls.is_none() {
        return;
    }
    let mut nearby = Vec::new();
    for state in states.iter_mut() {
        if let Some(config) = configs.get(&state.car_config_id) {
            collide_with_walls(state, config, track, dt, &mut nearby);
        }
    }
}

/// One car against the track's walls ([`resolve_wall_contacts`]), unless
/// it is out of everyone's way. `config` is the car's shared config (the
/// wall pass never reads a driver's tuned copy); `nearby` is scratch.
pub fn collide_with_walls(
    state: &mut CarState,
    config: &CarConfig,
    track: &TrackConfig,
    dt: f32,
    nearby: &mut Vec<u32>,
) {
    let Some(walls) = track.walls.as_ref() else {
        return;
    };
    if state.is_ghost() {
        return;
    }
    resolve_wall_contacts(state, config, walls, dt, nearby);
}

/// Push one car out of every wall it overlaps and take the hit out of its
/// velocity. `nearby` is scratch for the wall query, kept by the caller so
/// the tick does not allocate per car.
///
/// Each wall is a thin rectangle; the same separating-axis test as the
/// car-car pass gives the push. A closing hit bounces by the wall's
/// restitution, loses tangential speed to its friction, and spins the car
/// by the moment of that impulse about the deepest corner, so a nose-in
/// hit swings the car round rather than stopping it dead. A car already
/// resting against the wall just scrapes along it.
pub fn resolve_wall_contacts(
    state: &mut CarState,
    config: &CarConfig,
    walls: &Walls,
    dt: f32,
    nearby: &mut Vec<u32>,
) {
    let half_l = config.length_m / 2.0;
    let half_w = config.width_m / 2.0;
    walls.candidates(state.pos_x, state.pos_y, half_l.hypot(half_w) + 0.5, nearby);
    for &idx in nearby.iter() {
        let wall = walls.segments()[idx as usize];

        // Height gate: a car on a bridge deck is above the abutment walls
        // of the road beneath, and a car below is under the parapets.
        let car_low = state.pos_z - WALL_BELOW_M;
        let car_high = state.pos_z + config.height_m;
        if car_high <= wall.z || car_low >= wall.z + wall.height_m {
            continue;
        }

        let len = wall.length();
        let dir = ((wall.x1 - wall.x0) / len, (wall.y1 - wall.y0) / len);
        let car_fwd = (state.yaw_rad.cos(), state.yaw_rad.sin());
        let Some(overlap) = obb_overlap(
            (state.pos_x, state.pos_y),
            car_fwd,
            half_l,
            half_w,
            ((wall.x0 + wall.x1) / 2.0, (wall.y0 + wall.y1) / 2.0),
            dir,
            len / 2.0,
            WALL_HALF_THICKNESS_M,
        ) else {
            continue;
        };

        let kind = wall.kind();
        if kind == WallKind::Kerb {
            // A sausage kerb is driven over, not into: no push-out, no
            // bounce, just a scrub of speed and a rumble for the wheel.
            let keep = (-KERB_SCRUB_RATE_PER_SEC * dt).exp();
            state.vel_x *= keep;
            state.vel_y *= keep;
            state.feedback.record_impact(KERB_JOLT_MPS);
            state.speed_mps =
                (state.vel_x.powi(2) + state.vel_y.powi(2) + state.vel_z.powi(2)).sqrt();
            continue;
        }

        // Normal from the wall into the car.
        let (nx, ny) = (-overlap.normal_x, -overlap.normal_y);
        state.pos_x += nx * overlap.penetration;
        state.pos_y += ny * overlap.penetration;
        state.is_colliding = true;
        state.collision_normal_x = nx;
        state.collision_normal_y = ny;
        state.collision_normal_z = 0.0;

        let vn = state.vel_x * nx + state.vel_y * ny;
        let (tx, ty) = (-ny, nx);
        let vt = state.vel_x * tx + state.vel_y * ty;
        if vn < 0.0 {
            let closing = -vn;
            let dvn = (1.0 + kind.restitution()) * closing;
            let dvt = -vt.signum() * (kind.friction() * dvn).min(vt.abs());
            let (jx, jy) = (dvn * nx + dvt * tx, dvn * ny + dvt * ty);
            state.vel_x += jx;
            state.vel_y += jy;

            // The impulse lands on the corner deepest in the wall; its
            // moment about the centre is the yaw kick (impulse and inertia
            // both per unit mass).
            let (rx, ry) = deepest_corner(car_fwd, half_l, half_w, (nx, ny));
            let inertia = (config.length_m.powi(2) + config.width_m.powi(2)) / 12.0;
            let kick = ((rx * jy - ry * jx) / inertia.max(0.1))
                .clamp(-WALL_MAX_YAW_KICK_RAD_S, WALL_MAX_YAW_KICK_RAD_S);
            state.angular_vel_yaw += kick;

            state.feedback.record_impact(closing);
            let steer_kick = impact_steer_kick(state, config, (jx, jy), kick, Some((rx, ry)));
            state.feedback.record_steer_kick(steer_kick);
            let impact_speed = closing.min(50.0);
            if impact_speed > 1.0 {
                let damage_amount = crate::damage::impact_damage(impact_speed);
                // Where the wall is, seen from the car (0 = dead ahead),
                // as the car-car pass measures it.
                let angle = ((-ny).atan2(-nx) - state.yaw_rad).rem_euclid(2.0 * PI);
                apply_damage_to_car(state, angle, damage_amount);
            }
        } else {
            // Resting against the wall: the flank grinds along it.
            let scraped = vt * (-WALL_SCRAPE_RATE_PER_SEC * dt).exp();
            state.vel_x += (scraped - vt) * tx;
            state.vel_y += (scraped - vt) * ty;
        }
        state.speed_mps = (state.vel_x.powi(2) + state.vel_y.powi(2) + state.vel_z.powi(2)).sqrt();
    }
}

/// The car corner furthest along `-normal`, relative to the car's centre.
fn deepest_corner(fwd: (f32, f32), half_l: f32, half_w: f32, normal: (f32, f32)) -> (f32, f32) {
    let left = (-fwd.1, fwd.0);
    let mut best = (0.0, 0.0);
    let mut best_depth = f32::INFINITY;
    for (sl, sw) in [(1.0, 1.0), (1.0, -1.0), (-1.0, 1.0), (-1.0, -1.0)] {
        let corner = (
            fwd.0 * half_l * sl + left.0 * half_w * sw,
            fwd.1 * half_l * sl + left.1 * half_w * sw,
        );
        let depth = corner.0 * normal.0 + corner.1 * normal.1;
        if depth < best_depth {
            best_depth = depth;
            best = corner;
        }
    }
    best
}

/// Number of virtual checkpoints synthesized (at 25%/50%/75% of track
/// length) when a track defines no explicit checkpoints, so anti-shortcut
/// lap validation always applies.
pub const VIRTUAL_CHECKPOINT_COUNT: usize = 3;

/// Maximum forward track-progress delta (m) in a single tick that still
/// advances checkpoints. Larger jumps are treated as teleports/nearest-point
/// discontinuities (e.g. corner cutting across a hairpin) and do not credit
/// checkpoints. Physically a car moves <0.5 m/tick at any sane rate; the windowed
/// nearest-point search moves at most ~32 m/tick.
const MAX_CHECKPOINT_ADVANCE_PER_TICK_M: f32 = 50.0;

/// Distance from start (m) of checkpoint `idx` for this track. Uses the
/// track's explicit checkpoints when defined, otherwise virtual checkpoints
/// at even fractions of the lap.
fn checkpoint_distance_m(track: &TrackConfig, track_length: f32, idx: usize) -> f32 {
    if track.checkpoints.is_empty() {
        track_length * (idx as f32 + 1.0) / (VIRTUAL_CHECKPOINT_COUNT as f32 + 1.0)
    } else {
        track.checkpoints[idx]
    }
}

/// Place a car on the centerline without counting anything: the station and
/// the search hint are set from where the car stands. Called when a car is
/// put on the grid, so the first racing tick sees no movement. Otherwise the
/// jump from the default station 0 to a grid slot just short of the line
/// reads as crossing the 10% mark and starts lap 1 almost a lap early.
pub fn seed_track_progress(state: &mut CarState, track: &TrackConfig) {
    let Some(idx) = find_nearest_centerline_idx(&track.centerline, state.pos_x, state.pos_y, None)
    else {
        return;
    };
    state.nearest_centerline_idx = Some(idx as u32);
    state.track_progress = track.centerline[idx].distance_from_start_m;
    // The stopwatch starts again with the car: splits and any strike against
    // the lap in progress belong to the race that just ended. Session bests
    // are kept, like `best_lap_time_ms`.
    state.laps.start_lap(0);
    state.wheels_off_track = false;
}

/// The speed above which a car travelling against the track is going the
/// wrong way: 20 km/h, so a car backing out of a gravel trap or turning
/// round after a spin is not.
pub const WRONG_WAY_MIN_SPEED_MPS: f32 = 20.0 / 3.6;
/// How far the car's direction of travel turns from the track's before it
/// counts as against it: the cosine of 120°.
const WRONG_WAY_COS: f32 = -0.5;
/// How long a car travels against the track before it is told: longer than
/// a spin slides backwards.
pub const WRONG_WAY_HOLD_S: f32 = 1.0;

/// Count the time the car has travelled against the track's direction at
/// its nearest centerline point (`heading_rad`) faster than
/// [`WRONG_WAY_MIN_SPEED_MPS`]; anything else sets it back to 0. The
/// direction of travel is the velocity, not the yaw: a car spun round and
/// still sliding on along the track is not going the wrong way.
pub fn note_wrong_way(state: &mut CarState, heading_rad: f32, dt: f32) {
    let speed = state.vel_x.hypot(state.vel_y);
    let against = speed > WRONG_WAY_MIN_SPEED_MPS
        && (state.vel_x * heading_rad.cos() + state.vel_y * heading_rad.sin())
            < WRONG_WAY_COS * speed;
    state.wrong_way_s = if against { state.wrong_way_s + dt } else { 0.0 };
}

/// The car has been going the wrong way for [`WRONG_WAY_HOLD_S`]: what
/// telemetry carries as `RACE_FLAG_WRONG_WAY`.
pub fn is_wrong_way(state: &CarState) -> bool {
    state.wrong_way_s >= WRONG_WAY_HOLD_S
}

/// Update track progress and detect lap completion.
///
/// Laps are validated with checkpoints: a lap only counts when every
/// checkpoint was passed in order (driving forward) before the start/finish
/// wrap. This rejects driving backwards across the line and shortcut/teleport
/// exploits. Tracks without explicit checkpoints get virtual ones at
/// 25/50/75% of the lap.
///
/// Returns the timing line the car crossed on this tick, if any: a sector
/// boundary or the lap itself (`crate::laps`). At most one per tick — the
/// boundaries are hundreds of metres apart and a tick is a few centimetres.
pub fn update_track_progress_3d(
    state: &mut CarState,
    track: &TrackConfig,
    current_tick: u32,
    tick_rate_hz: u16,
) -> Option<crate::laps::LapEvent> {
    if track.centerline.is_empty() {
        return None;
    }

    let track_length = track
        .centerline
        .last()
        .map(|p| p.distance_from_start_m)
        .unwrap_or(1000.0);

    // Find nearest centerline point (windowed, seeded by the cached index)
    let hint = state.nearest_centerline_idx.map(|i| i as usize);
    let nearest_idx =
        find_nearest_centerline_idx(&track.centerline, state.pos_x, state.pos_y, hint)?;
    state.nearest_centerline_idx = Some(nearest_idx as u32);

    let old_progress = state.track_progress;
    state.track_progress = track.centerline[nearest_idx].distance_from_start_m;
    note_wrong_way(
        state,
        track.centerline[nearest_idx].heading_rad,
        1.0 / tick_rate_hz.max(1) as f32,
    );

    // Debug: Log track progress once per second
    if current_tick.is_multiple_of(tick_rate_hz as u32) {
        debug!(
            "[Lap Debug] Tick {}: current_lap={}, track_progress={:.1}m/{:.1}m, lap_time={}ms",
            current_tick,
            state.current_lap,
            state.track_progress,
            track_length,
            state.current_lap_time_ms
        );
    }

    // Update current lap time
    if state.current_lap > 0 {
        let ticks_elapsed = current_tick.saturating_sub(state.lap_start_tick);
        state.current_lap_time_ms = ((ticks_elapsed as f32 * 1000.0) / tick_rate_hz as f32) as u32;
        crate::laps::note_track_limits(state, tick_rate_hz);
    }

    let mut lap_event = None;

    // Sector boundaries. Only a step to the next sector counts: the wrap back
    // to sector 1 over the line is the lap's business, below, and a car
    // rejoining several sectors along never gets the splits it did not drive.
    if state.current_lap > 0 && track_length > 0.0 {
        let forward = (state.track_progress - old_progress).rem_euclid(track_length);
        let new_sector = crate::laps::sector_of(track, state.track_progress);
        if forward > 0.0
            && forward <= MAX_CHECKPOINT_ADVANCE_PER_TICK_M
            && new_sector == state.laps.sector + 1
            && (new_sector as usize) < crate::laps::SECTOR_COUNT
        {
            lap_event = Some(crate::laps::close_sector(
                state,
                new_sector,
                current_tick,
                tick_rate_hz,
            ));
        }
    }

    // Advance checkpoints passed by this tick's forward movement.
    // `forward` is the wrap-aware forward delta; backwards movement wraps to
    // a large positive value and teleports exceed the per-tick cap, so
    // neither credits checkpoints.
    let num_checkpoints = if track.checkpoints.is_empty() {
        VIRTUAL_CHECKPOINT_COUNT
    } else {
        track.checkpoints.len()
    };
    if track_length > 0.0 {
        let forward = (state.track_progress - old_progress).rem_euclid(track_length);
        if forward > 0.0 && forward <= MAX_CHECKPOINT_ADVANCE_PER_TICK_M {
            while (state.next_checkpoint as usize) < num_checkpoints {
                let cp = checkpoint_distance_m(track, track_length, state.next_checkpoint as usize);
                let to_cp = (cp - old_progress).rem_euclid(track_length);
                if to_cp > 0.0 && to_cp <= forward {
                    state.next_checkpoint += 1;
                } else {
                    break;
                }
            }
        }
    }

    // Detect lap completion (start/finish wrap). The lap only counts when
    // every checkpoint was hit in order.
    if state.current_lap > 0
        && old_progress > track_length * 0.8
        && state.track_progress < track_length * 0.2
    {
        if (state.next_checkpoint as usize) >= num_checkpoints {
            // Calculate lap time (time since lap started)
            let ticks_elapsed = current_tick.saturating_sub(state.lap_start_tick);
            let lap_time_ms = ((ticks_elapsed as f32 * 1000.0) / tick_rate_hz as f32) as u32;
            state.last_lap_time_ms = Some(lap_time_ms);

            // The lap closes the final sector. The time is always kept, but
            // only a lap inside track limits can become a best.
            let completed = state.current_lap;
            let event =
                crate::laps::close_lap(state, completed, lap_time_ms, current_tick, tick_rate_hz);
            if event.valid
                && (state.best_lap_time_ms.is_none()
                    || lap_time_ms < state.best_lap_time_ms.unwrap())
            {
                state.best_lap_time_ms = Some(lap_time_ms);
            }
            lap_event = Some(event);

            state.current_lap += 1;
            state.lap_start_tick = current_tick; // Reset lap timer
            state.current_lap_time_ms = 0;
        } else {
            // The car reached the line without passing every checkpoint: it
            // cut the course, so the lap it is on is struck.
            state.laps.invalid = true;
        }
        // Counted or not, the car is back at the start of a lap: it must hit
        // every checkpoint again before the next wrap can count.
        state.next_checkpoint = 0;
    }

    // Start lap 1. A car waiting behind the line (the grid) starts it as it
    // crosses the line, so the first lap is timed from the line like every
    // other. Checkpoints are credited from the line on: any behind the car's
    // new station were passed on this lap. A qualifying car on its outlap
    // that crosses the line in the pit lane (its box before the line) has
    // not started it: the outlap runs on to the next crossing.
    if state.current_lap == 0
        && old_progress > track_length * 0.8
        && state.track_progress < track_length * 0.2
        && !(state.outlap && state.pit.in_lane)
    {
        state.current_lap = 1;
        state.outlap = false;
        state.lap_start_tick = current_tick;
        state.current_lap_time_ms = 0;
        state.next_checkpoint = checkpoints_before(track, track_length, state.track_progress);
        state
            .laps
            .start_lap_at(current_tick, track, state.track_progress);
    }

    // A car that starts past the line (placed there, not on a grid behind
    // it) starts lap 1 on clearing 10% of the track, so spawning near the
    // finish cannot trigger it.
    // (next_checkpoint is NOT reset here: checkpoint tracking began when the
    // car crossed the start line, so any checkpoint inside the first 10% of
    // the track has already been credited for this lap.)
    if state.current_lap == 0
        && !state.outlap
        && old_progress < track_length * 0.1
        && state.track_progress > track_length * 0.1
    {
        state.current_lap = 1;
        state.lap_start_tick = current_tick; // Start timing first lap
        state.current_lap_time_ms = 0;
        state
            .laps
            .start_lap_at(current_tick, track, state.track_progress);
    }

    lap_event
}

/// How many checkpoints lie at or before `station_m` on the lap: the value
/// of `next_checkpoint` for a car that starts a lap standing there.
fn checkpoints_before(track: &TrackConfig, track_length: f32, station_m: f32) -> u8 {
    let count = if track.checkpoints.is_empty() {
        VIRTUAL_CHECKPOINT_COUNT
    } else {
        track.checkpoints.len()
    };
    (0..count)
        .take_while(|&idx| checkpoint_distance_m(track, track_length, idx) <= station_m)
        .count() as u8
}

/// Start lap 1 for a car standing at or past the start line when the race
/// goes green (pole sits on the line). Cars behind the line are left on lap 0
/// and start it as they cross. Returns whether the lap was started.
pub fn start_lap_on_green(state: &mut CarState, track: &TrackConfig, current_tick: u32) -> bool {
    let track_length = track
        .centerline
        .last()
        .map(|p| p.distance_from_start_m)
        .unwrap_or(0.0);
    if state.current_lap != 0 || track_length <= 0.0 || state.track_progress >= track_length * 0.5 {
        return false;
    }
    state.current_lap = 1;
    state.lap_start_tick = current_tick;
    state.current_lap_time_ms = 0;
    state.next_checkpoint = checkpoints_before(track, track_length, state.track_progress);
    state
        .laps
        .start_lap_at(current_tick, track, state.track_progress);
    true
}

/// Normalize angle to -PI to PI range
fn normalize_angle(angle: f32) -> f32 {
    let mut a = angle % (2.0 * PI);
    if a > PI {
        a -= 2.0 * PI;
    } else if a < -PI {
        a += 2.0 * PI;
    }
    a
}

// ============================================================================
// Legacy 2D API - Wrapper for backward compatibility
// ============================================================================

/// Legacy 2D physics update - wraps the 3D implementation
pub fn update_car_2d(state: &mut CarState, config: &CarConfig, input: &PlayerInputData, dt: f32) {
    // Create a default track for legacy 2D mode
    let track = TrackConfig::default();
    update_car_3d(state, config, input, &track, dt);
}

/// Legacy track progress update
pub fn update_track_progress(
    state: &mut CarState,
    centerline: &[TrackPoint],
    track_length: f32,
    current_tick: u32,
) {
    if centerline.is_empty() {
        return;
    }

    let mut min_dist = f32::MAX;
    let mut nearest_idx = 0;

    for (idx, point) in centerline.iter().enumerate() {
        let dx = state.pos_x - point.x;
        let dy = state.pos_y - point.y;
        let dist = dx * dx + dy * dy;

        if dist < min_dist {
            min_dist = dist;
            nearest_idx = idx;
        }
    }

    let old_progress = state.track_progress;
    state.track_progress = centerline[nearest_idx].distance_from_start_m;

    // Update current lap time
    if state.current_lap > 0 {
        let ticks_elapsed = current_tick.saturating_sub(state.lap_start_tick);
        state.current_lap_time_ms = ((ticks_elapsed as f32 * 1000.0) / 240.0) as u32;
    }

    if state.current_lap > 0
        && old_progress > track_length * 0.8
        && state.track_progress < track_length * 0.2
    {
        // Calculate lap time (time since lap started)
        let ticks_elapsed = current_tick.saturating_sub(state.lap_start_tick);
        let lap_time_ms = ((ticks_elapsed as f32 * 1000.0) / 240.0) as u32;
        state.last_lap_time_ms = Some(lap_time_ms);

        if state.best_lap_time_ms.is_none() || lap_time_ms < state.best_lap_time_ms.unwrap() {
            state.best_lap_time_ms = Some(lap_time_ms);
        }

        state.current_lap += 1;
        state.lap_start_tick = current_tick; // Reset lap timer
        state.current_lap_time_ms = 0;
    }

    // Start lap 1 - only when crossing the start line going forward
    // This prevents false start detection when spawning near the finish line
    if state.current_lap == 0
        && old_progress < track_length * 0.1
        && state.track_progress > track_length * 0.1
    {
        state.current_lap = 1;
        state.lap_start_tick = current_tick; // Start timing first lap
        state.current_lap_time_ms = 0;
    }
}

/// Legacy collision check - wraps 3D version
pub fn check_obb_collisions(states: &mut [CarState], configs: &HashMap<CarConfigId, CarConfig>) {
    check_obb_collisions_3d(states, configs);
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// The crest model reads the surface, not the car's heading: a ridge
    /// crossed square, diagonally (the ridge at 45° to the car) or with the
    /// car sliding sideways over it gives the same lift for the same
    /// velocity across it, the ridge's curvature times the speed squared;
    /// a banked turn (a cone) loads the car by its lateral acceleration
    /// times the bank's slope; a plain grade gives nothing whichever way
    /// the car turns on it.
    #[test]
    fn the_crest_reads_the_surface_along_the_path() {
        let dt = 1.0 / crate::game_session::DEFAULT_TICK_RATE_HZ as f32;
        // A ridge across the direction `n` (unit), 1 m high, 20 m sigma.
        let n = [0.6f32, 0.8];
        let (h, w) = (1.0f32, 20.0f32);
        let grad = |p: [f32; 2]| {
            let u = p[0] * n[0] + p[1] * n[1];
            let d = -2.0 * u / (w * w) * h * (-(u / w).powi(2)).exp();
            [d * n[0], d * n[1]]
        };
        let v = 40.0f32;
        let across_ridge = [v * n[0], v * n[1]];
        let at_crest = [0.0f32, 0.0];
        let lift = |yaw: f32| {
            // The body frame's velocity for this heading.
            let (c, s) = (yaw.cos(), yaw.sin());
            let (v_long, v_lat) = (
                across_ridge[0] * c + across_ridge[1] * s,
                -across_ridge[0] * s + across_ridge[1] * c,
            );
            let next = [
                at_crest[0] + across_ridge[0] * dt,
                at_crest[1] + across_ridge[1] * dt,
            ];
            path_curvature_accel(grad(at_crest), grad(next), yaw, v_long, v_lat, dt)
        };
        let heading = n[1].atan2(n[0]);
        let square = lift(heading);
        // Over the crest: f'' = -2h/w², times v².
        let expect = -2.0 * h / (w * w) * v * v;
        assert!(
            (square - expect).abs() < 0.02 * expect.abs(),
            "{square} vs {expect}"
        );
        for yaw in [heading + 0.785, heading + 1.571, heading - 0.4] {
            let other = lift(yaw);
            assert!(
                (other - square).abs() < 1e-3 * square.abs(),
                "heading {yaw}: {other} vs {square}"
            );
        }
        // A cone rising 0.1 per metre outward, circled at 30 m/s on a
        // 100 m radius (9 m/s² sideways): 0.9 m/s² into the road.
        let (k, r, v) = (0.1f32, 100.0f32, 30.0f32);
        let theta = v / r * dt;
        let before = [k, 0.0];
        let after = [k * theta.cos(), k * theta.sin()];
        let banked = path_curvature_accel(before, after, std::f32::consts::FRAC_PI_2, v, 0.0, dt);
        assert!((banked - k * v * v / r).abs() < 0.01, "{banked}");
        // A plain grade: the gradient does not move, whatever the yaw.
        assert_eq!(
            path_curvature_accel([0.05, 0.02], [0.05, 0.02], 1.0, 30.0, 3.0, dt),
            0.0
        );
    }
    use crate::feedback::DriverFeedback;
    use uuid::Uuid;

    fn create_test_car_state() -> CarState {
        let grid_slot = GridSlot {
            position: 1,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            yaw_rad: 0.0,
        };
        CarState::new(Uuid::new_v4(), Uuid::new_v4(), &grid_slot)
    }

    fn create_test_config() -> CarConfig {
        CarConfig::default()
    }

    fn create_test_track() -> TrackConfig {
        TrackConfig::default()
    }

    /// A 2km straight along +x through the origin, so a car spawned at
    /// (0,0) is ON the track (the default oval's centerline is 100m away,
    /// which silently puts dynamics tests on 0.4-grip grass).
    fn create_straight_test_track() -> TrackConfig {
        TrackConfig {
            centerline: (0..500)
                .map(|i| TrackPoint {
                    x: i as f32 * 4.0,
                    distance_from_start_m: i as f32 * 4.0,
                    width_left_m: 10.0,
                    width_right_m: 10.0,
                    ..Default::default()
                })
                .collect(),
            ..TrackConfig::default()
        }
    }

    /// The straight above, with a curb of `curb_m` along its right edge for
    /// the whole length.
    fn straight_track_with_right_curb(curb_m: f32) -> TrackConfig {
        let mut track = create_straight_test_track();
        let stations = (track.centerline.len() as f32 * 4.0) as usize;
        track.curbs = Some(crate::curbs::CurbBands {
            version: 1,
            step_m: 1.0,
            left_cm: vec![0; stations],
            right_cm: vec![(curb_m * 100.0) as u16; stations],
            runoff_left_cm: Vec::new(),
            runoff_right_cm: Vec::new(),
            ..Default::default()
        });
        track
    }

    /// The straight with a curb and, past it, `runoff_m` of tarmac along
    /// its right edge.
    fn straight_track_with_right_runoff(curb_m: f32, runoff_m: f32) -> TrackConfig {
        let mut track = straight_track_with_right_curb(curb_m);
        let stations = track.centerline.len() * 4;
        if let Some(bands) = track.curbs.as_mut() {
            bands.version = 2;
            bands.runoff_left_cm = vec![0; stations];
            bands.runoff_right_cm = vec![(runoff_m * 100.0) as u16; stations];
        }
        track
    }

    /// The straight with a gravel trap `inner_m..outer_m` past its right
    /// edge for the whole length, and no curb.
    fn straight_track_with_right_gravel(inner_m: f32, outer_m: f32) -> TrackConfig {
        let mut track = straight_track_with_right_curb(0.0);
        let stations = track.centerline.len() * 4;
        if let Some(bands) = track.curbs.as_mut() {
            bands.version = 3;
            bands.gravel_left_cm = vec![[0, 0]; stations];
            bands.gravel_right_cm =
                vec![[(inner_m * 100.0) as u16, (outer_m * 100.0) as u16]; stations];
        }
        track
    }

    fn context_at(track: &TrackConfig, y: f32) -> TrackContext {
        let mut state = create_test_car_state();
        state.pos_x = 100.0;
        state.pos_y = y;
        get_track_context(&state, track)
    }

    /// Off the edge of a bridge the baked ground is the road far below it.
    /// A wheel over the deck's overhang stays at road height; past the deck
    /// it is over the drop.
    #[test]
    fn test_bridge_deck_holds_road_height_past_the_edge() {
        let mut track = create_straight_test_track();
        for p in &mut track.centerline {
            p.z = 12.0;
        }
        // 10 m of asphalt each side; everything around is 12 m below.
        track.ground = Some(crate::ground::GroundHeightfield {
            version: 1,
            origin_x: -50.0,
            origin_y: -50.0,
            cell_m: 4.0,
            cols: 100,
            rows: 26,
            heights_cm: vec![0; 2600],
        });

        let on_the_deck = context_at(&track, -11.5);
        assert!(
            (on_the_deck.elevation - 12.0).abs() < 1e-3,
            "1.5 m past the edge is deck, got {}",
            on_the_deck.elevation
        );
        let over_the_drop = context_at(&track, -14.0);
        assert!(
            over_the_drop.elevation < 0.5,
            "4 m past the edge is over the drop, got {}",
            over_the_drop.elevation
        );

        // An ordinary verge, a little below the edge, still blends in.
        let mut verge = track.clone();
        verge.ground.as_mut().unwrap().heights_cm = vec![1150; 2600];
        let blended = context_at(&verge, -10.75);
        assert!(blended.elevation < 12.0 && blended.elevation > 11.5);
    }

    /// Driving over a curb is using the track, not leaving it: the sim has
    /// to agree, or a driver taking the normal line through a chicane is
    /// slowed as if they had put two wheels on the grass.
    #[test]
    fn test_curb_counts_as_on_track() {
        // 10 m of asphalt each side of the centerline, then 1.5 m of curb
        // on the right.
        on_both_backends(straight_track_with_right_curb(1.5), 20.0, |track| {
            // Negative y is to the right of a car heading along +x.
            let asphalt = context_at(track, -9.0);
            assert!(asphalt.is_on_track);
            assert_eq!(asphalt.surface_type, SurfaceType::Asphalt);

            let curb = context_at(track, -11.0);
            assert!(curb.is_on_track, "1 m past the edge is still curb");
            assert_eq!(curb.surface_type, SurfaceType::Curb);
            assert_eq!(curb.grip_modifier, track.track_surface.curb_grip);

            let past_the_curb = context_at(track, -12.0);
            assert!(!past_the_curb.is_on_track, "2 m past the edge is grass");
            assert_eq!(past_the_curb.surface_type, SurfaceType::Grass);

            // The curb is on the right edge only.
            let other_side = context_at(track, 11.0);
            assert!(!other_side.is_on_track);
            assert_eq!(other_side.surface_type, SurfaceType::Grass);
        });
    }

    /// The tarmac run-off past the curb is asphalt to drive on — grip and
    /// no grass drag — but off the track for the lap: a car with all four
    /// wheels on it is struck like one on the grass.
    #[test]
    fn test_tarmac_runoff_is_asphalt_but_off_the_track() {
        // 1.5 m of curb, then tarmac out to 8 m past the edge.
        on_both_backends(straight_track_with_right_runoff(1.5, 8.0), 20.0, |track| {
            let runoff = context_at(track, -15.0);
            assert!(runoff.is_on_track, "5 m past the edge is tarmac run-off");
            assert_eq!(runoff.surface_type, SurfaceType::Asphalt);
            assert!(
                (runoff.grip_modifier - RUNOFF_GRIP_FACTOR).abs() < 1e-4,
                "run-off grip {}",
                runoff.grip_modifier
            );
            let grass = context_at(track, -19.0);
            assert!(!grass.is_on_track, "9 m past the edge is grass");

            // Track limits: a car wholly on the run-off is off the track.
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.pos_y = -15.0;
            state.vel_x = 30.0;
            state.speed_mps = 30.0;
            let config = CarConfig::default();
            let input = PlayerInputData {
                throttle: 0.5,
                ..Default::default()
            };
            update_car_3d(&mut state, &config, &input, track, 1.0 / 240.0);
            assert!(
                state.wheels_off_track,
                "four wheels on the run-off is off the track"
            );
            assert!(state.is_on_track, "but the physics is on asphalt");
            // And the run-off car coasts as a car on the road does: no grass
            // drag on it.
            let mut on_road = create_test_car_state();
            on_road.pos_x = 100.0;
            on_road.pos_y = -5.0;
            on_road.vel_x = 30.0;
            on_road.speed_mps = 30.0;
            let mut coasting = create_test_car_state();
            coasting.pos_x = 100.0;
            coasting.pos_y = -15.0;
            coasting.vel_x = 30.0;
            coasting.speed_mps = 30.0;
            let coast = PlayerInputData::default();
            for _ in 0..240 {
                update_car_3d(&mut on_road, &config, &coast, track, 1.0 / 240.0);
                update_car_3d(&mut coasting, &config, &coast, track, 1.0 / 240.0);
            }
            assert!(
                (coasting.vel_x - on_road.vel_x).abs() < 0.25,
                "run-off {} vs road {} after a second",
                coasting.vel_x,
                on_road.vel_x
            );
        });
    }

    /// Without the sidecar the road edge is the limit, exactly as it was
    /// before curbs were baked for the sim.
    #[test]
    fn test_without_curb_bands_the_road_edge_is_the_limit() {
        let track = create_straight_test_track();
        assert!(track.curbs.is_none());
        let just_off = context_at(&track, -11.0);
        assert!(!just_off.is_on_track);
        assert_eq!(just_off.surface_type, SurfaceType::Grass);
    }

    /// The off-track penalty is what the driver actually feels, so check it
    /// through the real tick rather than the surface query alone.
    #[test]
    fn test_curb_does_not_trigger_the_off_track_penalty() {
        let config = create_test_config();
        let input = PlayerInputData {
            throttle: 0.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        let dt = 1.0 / 240.0;

        let run = |track: &TrackConfig, y: f32| {
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.pos_y = y;
            state.vel_x = 50.0;
            state.speed_mps = 50.0;
            state.gear = 4;
            for _ in 0..120 {
                update_car_3d(&mut state, &config, &input, track, dt);
            }
            state.speed_mps
        };

        let curbed = straight_track_with_right_curb(1.5);
        // The right wheels on the curb (road edge 10 m, curb to 11.5 m, the
        // car 1.6 m across): each tyre is judged on its own patch.
        let on_curb = run(&curbed, -10.5);
        let on_asphalt = run(&curbed, -9.0);
        // All four wheels past the curb: the drag is shared per tyre now,
        // and a car straddling the curb's outer edge pays only half of it.
        let on_grass = run(&curbed, -14.0);

        assert!(
            (on_curb - on_asphalt).abs() < 0.5,
            "a lap over the curb should coast like the asphalt: {on_curb} vs {on_asphalt}"
        );
        assert!(
            on_grass < on_curb - 0.2,
            "grass should still cost speed: {on_grass} vs {on_curb}"
        );
    }

    /// A car that went off must be able to drive back at a useful speed:
    /// the drag used to be a fraction of speed per second (0.8/s on loaded
    /// tracks), which held a car on full throttle near 8 m/s.
    #[test]
    fn test_car_accelerates_on_grass() {
        let config = create_test_config();
        let input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        let dt = 1.0 / 240.0;
        let mut track = straight_track_with_right_curb(1.5);
        // What `track_loader` gives every real circuit.
        track.track_surface.off_track_grip = crate::data::OFF_TRACK_GRIP;

        let mut state = create_test_car_state();
        state.pos_x = 100.0;
        state.pos_y = -14.0;
        state.vel_x = 5.0;
        state.speed_mps = 5.0;
        state.gear = 1;
        state.auto_gearbox = true;
        let mut at_5s = 0.0;
        for tick in 1..=(240 * 8) {
            update_car_3d(&mut state, &config, &input, &track, dt);
            // Hold the car on the grass line; only the speed matters here.
            state.pos_y = -14.0;
            if tick == 240 * 5 {
                at_5s = state.speed_mps;
            }
        }
        assert!(!state.is_on_track);
        // Grass at a third of the road's grip spins the rears on full
        // throttle, so it is slow going, but it never stops gaining.
        assert!(
            at_5s > 9.0,
            "five seconds of full throttle on grass should be well past a crawl: {at_5s}"
        );
        assert!(
            state.speed_mps > at_5s + 2.0,
            "and still pulling: {at_5s} at 5 s, {} at 8 s",
            state.speed_mps
        );
    }

    #[test]
    fn test_update_car_acceleration() {
        let mut state = create_test_car_state();
        let config = create_test_config();
        let track = create_test_track();
        let input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        let dt = 1.0 / 240.0;

        // Run multiple ticks to allow car to accelerate
        for _ in 0..100 {
            update_car_3d(&mut state, &config, &input, &track, dt);
        }

        // Speed should increase with throttle
        assert!(
            state.speed_mps > 0.0,
            "Speed should increase: {}",
            state.speed_mps
        );
        // RPM increases as the car gains speed in gear
        assert!(
            state.engine_rpm >= config.idle_rpm,
            "RPM should be at least idle: {}",
            state.engine_rpm
        );
    }

    #[test]
    fn test_update_car_braking() {
        let mut state = create_test_car_state();
        state.vel_x = 10.0;
        state.speed_mps = 10.0;

        let config = create_test_config();
        let track = create_test_track();
        let input = PlayerInputData {
            throttle: 0.0,
            brake: 1.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        let dt = 1.0 / 240.0;
        let initial_speed = state.speed_mps;

        update_car_3d(&mut state, &config, &input, &track, dt);

        assert!(
            state.speed_mps < initial_speed,
            "Speed should decrease from braking"
        );
    }

    #[test]
    fn test_full_braking_with_abs_achieves_near_peak_grip_decel() {
        // With ABS the tires must brake near the friction limit (~1g for
        // grip 1.0), not the ~0.5g of a locked wheel deep in the falloff.
        let mut state = create_test_car_state();
        state.vel_x = 60.0;
        state.speed_mps = 60.0;
        state.gear = 5;

        let config = create_test_config();
        assert!(config.abs_enabled);
        let track = create_straight_test_track();
        let input = PlayerInputData {
            throttle: 0.0,
            brake: 1.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        // Measure the average decel between 55 and 25 m/s
        let dt = 1.0 / 240.0;
        let mut ticks_in_window = 0u32;
        for _ in 0..240 * 6 {
            update_car_3d(&mut state, &config, &input, &track, dt);
            if (25.0..55.0).contains(&state.speed_mps) {
                ticks_in_window += 1;
            }
            if state.speed_mps < 25.0 {
                break;
            }
        }
        assert!(state.speed_mps < 25.0, "car should slow substantially");
        let decel = (55.0 - 25.0) / (ticks_in_window as f32 * dt);
        assert!(
            decel > 8.0,
            "ABS braking should reach near-peak decel (~1g), got {:.1} m/s² over {} ticks",
            decel,
            ticks_in_window
        );
    }

    #[test]
    fn a_gear_past_the_top_gear_selects_top_gear_not_reverse() {
        let config = create_test_config();
        let top = config.gear_ratios.len() as i8 - 1;
        assert_eq!(top, 6, "the test car has a six-speed box");
        let ask_for = |gear: i8| PlayerInputData {
            gear: Some(gear),
            ..PlayerInputData::default()
        };
        // Every real gear goes in as asked.
        for gear in -1..=top {
            assert_eq!(gear_within_box(&config, gear), gear);
        }
        assert_eq!(gear_within_box(&config, 9), top);

        // At speed in fifth, "ninth" is sixth: never reverse.
        let mut state = create_test_car_state();
        state.vel_x = 40.0;
        state.speed_mps = 40.0;
        state.gear = 5;
        update_car_3d(
            &mut state,
            &config,
            &ask_for(9),
            &create_test_track(),
            1.0 / 240.0,
        );
        assert_eq!(state.gear, top);

        // On the grid too.
        let mut state = create_test_car_state();
        update_car_on_grid(&mut state, &config, &ask_for(9), 1.0 / 240.0);
        assert_eq!(state.gear, top);
    }

    #[test]
    fn auto_gearbox_shifts_from_the_cars_own_rev_range() {
        let config = create_test_config();
        let redline = config.redline_rpm;
        let top = config.gear_ratios.len() as i8 - 1;
        let dt = 1.0 / 240.0;
        let coast = PlayerInputData::default();
        let full = PlayerInputData {
            throttle: 1.0,
            ..PlayerInputData::default()
        };

        // Near the limiter: up one.
        let mut state = create_test_car_state();
        state.auto_gearbox = true;
        state.gear = 2;
        state.engine_rpm = redline * 0.99;
        assert_eq!(auto_gear_selection(&mut state, &config, &full, dt), Some(3));
        // ...but not past the last gear.
        state.auto_shift_hold_ticks = 0;
        state.gear = top;
        assert_eq!(auto_gear_selection(&mut state, &config, &full, dt), None);

        // Revs fallen out of the band off throttle: down one.
        state.auto_shift_hold_ticks = 0;
        state.gear = 4;
        state.engine_rpm = redline * 0.5;
        assert_eq!(
            auto_gear_selection(&mut state, &config, &coast, dt),
            Some(3)
        );

        // Right after an upshift the revs sit where the shift left them: on
        // throttle that must not bounce straight back down (hunting).
        state.auto_shift_hold_ticks = 0;
        state.gear = 2;
        let shifted_at = auto_upshift_rpm(&config, 1).unwrap();
        state.engine_rpm = shifted_at * config.gear_ratios[2] / config.gear_ratios[1];
        assert_eq!(auto_gear_selection(&mut state, &config, &full, dt), None);

        // Neutral goes to first on throttle, never to reverse.
        state.auto_shift_hold_ticks = 0;
        state.gear = 0;
        assert_eq!(auto_gear_selection(&mut state, &config, &full, dt), Some(1));
        state.auto_shift_hold_ticks = 0;
        state.gear = -1;
        assert_eq!(auto_gear_selection(&mut state, &config, &coast, dt), None);
    }

    /// An engine whose torque falls away hard after a mid-range peak, on a
    /// close-ratio box: the torque crossover sits well short of the redline.
    fn peaky_config() -> CarConfig {
        let mut config = create_test_config();
        config.idle_rpm = 1000.0;
        config.redline_rpm = 9000.0;
        config.engine.friction_torque_nm = 0.0;
        config.gear_ratios = vec![-3.0, 3.0, 2.5, 2.1, 1.8];
        config.engine.torque_curve = [(1000.0, 200.0), (5000.0, 400.0), (9000.0, 150.0)]
            .into_iter()
            .map(|(rpm, torque_nm)| TorqueCurvePoint { rpm, torque_nm })
            .collect();
        config
    }

    #[test]
    fn auto_gearbox_upshifts_where_the_next_gear_pulls_harder() {
        let config = peaky_config();
        let dt = 1.0 / 240.0;
        let full = PlayerInputData {
            throttle: 1.0,
            ..PlayerInputData::default()
        };
        let crossover = auto_upshift_rpm(&config, 1).unwrap();
        assert!(
            crossover < config.redline_rpm * 0.9,
            "a peaky engine on close ratios should shift well short of the              redline, not at it: {crossover}"
        );
        // It really is the crossover: second pulls harder above it, first
        // below it.
        let (first, second) = (config.gear_ratios[1], config.gear_ratios[2]);
        let at = |rpm: f32, ratio: f32| full_throttle_net_torque_nm(&config, rpm) * ratio;
        let above = crossover + 50.0;
        let below = crossover - 50.0;
        assert!(at(above * second / first, second) > at(above, first));
        assert!(at(below * second / first, second) <= at(below, first));

        let mut state = create_test_car_state();
        state.auto_gearbox = true;
        state.gear = 1;
        state.engine_rpm = below;
        assert_eq!(auto_gear_selection(&mut state, &config, &full, dt), None);
        state.engine_rpm = above;
        assert_eq!(auto_gear_selection(&mut state, &config, &full, dt), Some(2));
    }

    #[test]
    fn auto_gearbox_kicks_down_on_throttle_but_not_when_cruising() {
        let config = peaky_config();
        let dt = 1.0 / 240.0;
        let full = PlayerInputData {
            throttle: 1.0,
            ..PlayerInputData::default()
        };
        let cruise = PlayerInputData {
            throttle: 0.3,
            ..PlayerInputData::default()
        };
        // Third gear, well below the peak: second would land near the peak
        // and put far more torque down.
        let mut state = create_test_car_state();
        state.auto_gearbox = true;
        state.gear = 3;
        state.engine_rpm = 3500.0;
        assert_eq!(auto_gear_selection(&mut state, &config, &full, dt), Some(2));

        // Easing along at the same revs the box leaves the gear alone: the
        // revs are still above the band it drops out of off throttle.
        state.auto_shift_hold_ticks = 0;
        state.gear = 3;
        state.engine_rpm = config.redline_rpm * AUTO_DOWNSHIFT_FRAC + 100.0;
        assert_eq!(auto_gear_selection(&mut state, &config, &cruise, dt), None);

        // A kickdown that would throw the engine at the limiter is refused,
        // however hard the lower gear would pull. (Torque rising to the
        // redline, so the gear below always pulls harder and upshifting is
        // never the better answer at these revs.)
        let mut rising = config.clone();
        rising.engine.torque_curve = [(1000.0, 200.0), (9000.0, 400.0)]
            .into_iter()
            .map(|(rpm, torque_nm)| TorqueCurvePoint { rpm, torque_nm })
            .collect();
        state.auto_shift_hold_ticks = 0;
        state.gear = 3;
        state.engine_rpm = rising.redline_rpm * 0.85;
        assert_eq!(auto_gear_selection(&mut state, &rising, &full, dt), None);
    }

    /// Flat torque to the redline has no crossover: the box must still
    /// shift, at the limiter backstop, rather than sit on the limiter.
    #[test]
    fn auto_gearbox_shifts_at_the_backstop_when_torque_never_falls() {
        let mut config = peaky_config();
        config.engine.torque_curve = [(1000.0, 300.0), (9000.0, 300.0)]
            .into_iter()
            .map(|(rpm, torque_nm)| TorqueCurvePoint { rpm, torque_nm })
            .collect();
        let backstop = config.redline_rpm * AUTO_UPSHIFT_CEILING_FRAC;
        assert_eq!(auto_upshift_rpm(&config, 1), Some(backstop));
        assert_eq!(auto_upshift_rpm(&config, 4), None, "no gear above top");
    }

    #[test]
    fn downshift_protection_refuses_a_shift_that_would_over_rev() {
        let mut config = create_test_config();
        let mut state = create_test_car_state();
        state.gear = 4;
        // The road speed at which each gear reaches the limit.
        let limit_mps = |g: usize| {
            config.max_engine_rpm / (config.gear_ratios[g] * config.final_drive_ratio) / 60.0
                * 2.0
                * PI
                * config.wheel_radius_m
        };
        // Too fast for 2nd but slow enough for 3rd.
        state.speed_mps = 0.5 * (limit_mps(2) + limit_mps(3));
        assert!(state.speed_mps < limit_mps(3) && state.speed_mps > limit_mps(2));
        // Without protection the box goes where it is told.
        assert_eq!(protected_gear(&state, &config, 2), 2);
        config.transmission.downshift_protection = true;
        assert_eq!(protected_gear(&state, &config, 3), 3);
        assert_eq!(
            protected_gear(&state, &config, 2),
            3,
            "stops at the lowest gear that fits"
        );
        state.speed_mps = 1.1 * limit_mps(3);
        assert_eq!(protected_gear(&state, &config, 3), 4, "refused outright");
        // Upshifts, neutral and reverse are not its business.
        assert_eq!(protected_gear(&state, &config, 5), 5);
        assert_eq!(protected_gear(&state, &config, 0), 0);
    }

    /// The cues a missed or refused downshift leaves on the car: the
    /// over-rev ratio while the box forces the engine past its limit, the
    /// refusal for a moment after the protection held the gear, and the
    /// risk while the next gear down would over-rev.
    #[test]
    fn a_missed_or_refused_downshift_is_told() {
        let mut config = create_test_config();
        config.transmission.downshift_protection = true;
        let track = TrackConfig::default();
        let mut state = create_test_car_state();
        state.gear = 4;
        // Fast enough that 3rd fits and 2nd would over-rev.
        let wheel_rpm_per_mps = 60.0 / (2.0 * PI * config.wheel_radius_m);
        let limit = config.max_engine_rpm;
        let r2 = config.gear_ratios[2] * config.final_drive_ratio;
        let r3 = config.gear_ratios[3] * config.final_drive_ratio;
        let speed = 0.5 * (limit / (r2 * wheel_rpm_per_mps) + limit / (r3 * wheel_rpm_per_mps));
        state.speed_mps = speed;
        state.vel_x = speed;
        let dt = 1.0 / 240.0;
        let input = PlayerInputData {
            gear: Some(2),
            ..Default::default()
        };
        update_car_3d(&mut state, &config, &input, &track, dt);
        assert_eq!(state.gear, 3, "stopped at the gear that fits");
        assert!(state.shift_refused_s > 0.0, "the refusal is shown");
        assert_eq!(state.over_rev_ratio, 0.0);
        // The risk is judged from the gear the car is in at the start of a
        // tick: the one after the shift sees 3rd, and 2nd under it.
        update_car_3d(&mut state, &config, &PlayerInputData::default(), &track, dt);
        assert!(
            state.downshift_risk,
            "2nd would over-rev: {}",
            state.speed_mps
        );
        for _ in 0..(SHIFT_REFUSED_CUE_S / dt) as u32 + 2 {
            update_car_3d(&mut state, &config, &PlayerInputData::default(), &track, dt);
        }
        assert_eq!(state.shift_refused_s, 0.0, "and goes after its moment");

        // Without protection the same shift goes in and over-revs.
        config.transmission.downshift_protection = false;
        state.speed_mps = speed;
        state.vel_x = speed;
        state.gear = 4;
        update_car_3d(&mut state, &config, &input, &track, dt);
        assert_eq!(state.gear, 2);
        update_car_3d(&mut state, &config, &PlayerInputData::default(), &track, dt);
        assert!(state.over_rev_ratio > 1.0, "{}", state.over_rev_ratio);
        assert_eq!(state.shift_refused_s, 0.0);
    }

    #[test]
    fn running_on_the_limiter_does_not_over_rev_the_engine() {
        let mut state = create_test_car_state();
        state.gear = 1;
        state.vel_x = 5.0;
        state.speed_mps = 5.0;
        let config = create_test_config();
        let track = create_straight_test_track();
        let input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        let rate = crate::game_session::DEFAULT_TICK_RATE_HZ as usize;
        let dt = 1.0 / rate as f32;
        for _ in 0..rate * 10 {
            update_car_3d(&mut state, &config, &input, &track, dt);
        }
        assert_eq!(state.gear, 1);
        let forced = geared_rpm(&state, &config) / config.max_engine_rpm;
        assert!(
            forced < 1.02,
            "the limiter let the car run to {forced:.3}x the limit"
        );
        let over_rev = state.damage.engine_damage_percent - state.damage.engine_wear_percent;
        assert!(
            over_rev < 1e-3,
            "{over_rev:.3} % of over-rev damage on the limiter alone"
        );
    }

    #[test]
    fn auto_gearbox_downshifts_while_braking_to_a_stop() {
        let mut state = create_test_car_state();
        state.auto_gearbox = true;
        state.vel_x = 45.0;
        state.speed_mps = 45.0;
        state.gear = 4;
        let config = create_test_config();
        let track = create_straight_test_track();
        let input = PlayerInputData {
            throttle: 0.0,
            brake: 1.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        let dt = 1.0 / 240.0;
        let mut lowest = state.gear;
        // Up to the moment it stops: held on, the brake then selects reverse.
        for _ in 0..(240 * 6) {
            update_car_3d(&mut state, &config, &input, &track, dt);
            lowest = lowest.min(state.gear);
            if state.speed_mps < 0.5 {
                break;
            }
        }
        assert!(
            state.speed_mps < 2.0,
            "should have stopped, still doing {:.1} m/s",
            state.speed_mps
        );
        assert_eq!(
            lowest, 1,
            "the box should have worked its way down to first"
        );
        assert_eq!(state.gear, 1);
    }

    fn forward_speed(state: &CarState) -> f32 {
        state.vel_x * state.yaw_rad.cos() + state.vel_y * state.yaw_rad.sin()
    }

    #[test]
    fn auto_gearbox_reverses_on_the_brake_at_a_standstill() {
        let mut state = create_test_car_state();
        state.auto_gearbox = true;
        state.gear = 1;
        let config = create_test_config();
        let track = create_straight_test_track();
        let dt = 1.0 / 240.0;
        let brake = PlayerInputData {
            brake: 1.0,
            ..Default::default()
        };

        // A short press at rest (stopping on the grid) stays in first.
        for _ in 0..(AUTO_REVERSE_HOLD_S * 0.5 / dt) as usize {
            update_car_3d(&mut state, &config, &brake, &track, dt);
        }
        assert_eq!(state.gear, 1);
        assert_eq!(state.speed_mps, 0.0);

        // Held on, it engages reverse and the brake pedal drives backwards.
        for _ in 0..(240 * 2) {
            update_car_3d(&mut state, &config, &brake, &track, dt);
        }
        assert_eq!(state.gear, -1);
        assert!(
            forward_speed(&state) < -3.0,
            "should be backing up, v_long={:.2}",
            forward_speed(&state)
        );

        // The throttle now brakes the car to a stop, then takes it forwards.
        let throttle = PlayerInputData {
            throttle: 1.0,
            ..Default::default()
        };
        let mut stopped_in_reverse = false;
        for _ in 0..(240 * 3) {
            update_car_3d(&mut state, &config, &throttle, &track, dt);
            if state.gear == -1 && state.speed_mps < DIRECTION_CHANGE_MAX_SPEED_MPS {
                stopped_in_reverse = true;
            }
        }
        assert!(stopped_in_reverse, "the throttle should brake in reverse");
        assert!(state.gear >= 1);
        assert!(
            forward_speed(&state) > 3.0,
            "should be driving forwards again, v_long={:.2}",
            forward_speed(&state)
        );
    }

    #[test]
    fn reverse_gear_backs_up_and_steers_the_right_way() {
        let mut state = create_test_car_state();
        let config = create_test_config();
        let track = create_straight_test_track();
        let dt = 1.0 / 240.0;
        let input = PlayerInputData {
            throttle: 0.6,
            steering: 0.5,
            gear: Some(-1),
            ..Default::default()
        };
        // Manual box: the throttle drives, the shift lands at the end of the
        // first tick.
        for _ in 0..240 {
            update_car_3d(&mut state, &config, &input, &track, dt);
        }
        assert_eq!(state.gear, -1);
        assert!(
            forward_speed(&state) < -1.0,
            "v_long={}",
            forward_speed(&state)
        );
        // Backing up with the wheels turned left swings the nose right.
        assert!(
            state.angular_vel_yaw < 0.0,
            "yaw rate {} should be clockwise",
            state.angular_vel_yaw
        );
        assert!(state.yaw_rad < 0.0);
    }

    #[test]
    fn a_car_rolling_backwards_is_slowed_by_drag_and_holds_its_line() {
        let mut state = create_test_car_state();
        let config = create_test_config();
        let track = create_straight_test_track();
        let dt = 1.0 / 240.0;
        state.pos_x = 500.0;
        state.gear = 0;
        state.vel_x = -20.0;
        state.speed_mps = 20.0;
        // A small sideways drift that the tyres must take out.
        state.vel_y = 0.5;
        for _ in 0..240 {
            update_car_3d(&mut state, &config, &PlayerInputData::default(), &track, dt);
        }
        assert!(
            state.vel_x > -20.0 && state.vel_x < 0.0,
            "drag should slow a reversing car, vel_x={}",
            state.vel_x
        );
        assert!(state.vel_y.abs() < 0.5, "vel_y={}", state.vel_y);
    }

    #[test]
    fn a_free_revving_engine_climbs_bounces_off_the_limiter_and_falls_back() {
        let config = create_test_config();
        let limiter = config.engine.rev_limiter_rpm.max(config.redline_rpm);
        let dt = 1.0 / 240.0;
        let mut rpm = config.idle_rpm;
        let mut peak = rpm;
        let mut cuts = 0;
        for _ in 0..(240 * 2) {
            let next = free_rev_rpm(rpm, &config, 1.0, dt);
            if next < rpm {
                cuts += 1;
            }
            rpm = next;
            peak = peak.max(rpm);
        }
        assert!(peak < limiter, "never past the limiter, peak={peak}");
        assert!(peak > limiter - FREE_REV_LIMITER_DROP_RPM);
        assert!(cuts >= 5, "bouncing off the limiter, {cuts} cuts");

        // Half throttle holds part way; letting go returns to idle.
        let mut half = config.idle_rpm;
        for _ in 0..(240 * 3) {
            half = free_rev_rpm(half, &config, 0.5, dt);
        }
        assert!(half > config.idle_rpm + 1000.0 && half < limiter - 500.0);
        for _ in 0..(240 * 4) {
            half = free_rev_rpm(half, &config, 0.0, dt);
        }
        assert!(half < config.idle_rpm + 50.0, "back to idle, rpm={half}");
    }

    #[test]
    fn reverse_only_engages_once_the_car_stops_rolling_forwards() {
        assert!(!gear_engages(1, -1, 10.0));
        assert!(!gear_engages(0, -1, 10.0));
        assert!(gear_engages(1, 0, 10.0));
        assert!(gear_engages(1, -1, 0.2));
        assert!(!gear_engages(-1, 1, -5.0));
        assert!(gear_engages(-1, 1, -0.2));
        assert!(gear_engages(-1, 0, -5.0));
        assert!(gear_engages(3, 2, 40.0));

        let mut state = create_test_car_state();
        let config = create_test_config();
        let track = create_straight_test_track();
        state.pos_x = 500.0;
        state.gear = 3;
        state.vel_x = 30.0;
        state.speed_mps = 30.0;
        let input = PlayerInputData {
            gear: Some(-1),
            ..Default::default()
        };
        update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
        assert_eq!(state.gear, 3, "reverse must not go in at 30 m/s");
    }

    /// A straight along +x with a point every metre, climbing `grade` and
    /// banked `banking_rad`, like the real circuits' adaptive centerlines.
    fn graded_straight(grade: f32, banking_rad: f32) -> TrackConfig {
        let slope_rad = grade.atan();
        TrackConfig {
            centerline: (0..3000)
                .map(|i| TrackPoint {
                    x: i as f32,
                    z: i as f32 * grade,
                    distance_from_start_m: i as f32,
                    width_left_m: 10.0,
                    width_right_m: 10.0,
                    slope_rad,
                    banking_rad,
                    ..Default::default()
                })
                .collect(),
            ..TrackConfig::default()
        }
    }

    #[test]
    fn surface_height_is_continuous_between_centerline_points() {
        // The height under a wheel must not step at each centerline point:
        // a step taken in one tick reads as a violent suspension stroke.
        let track = graded_straight(0.03, 0.0);
        let mut previous: Option<f32> = None;
        let mut hint = None;
        for i in 0..2000 {
            let x = 100.0 + i as f32 * 0.005;
            let sample = query_track_surface_centerline(&track, x, 0.7, hint).unwrap();
            hint = Some(sample.nearest_point);
            assert!((sample.elevation - x * 0.03).abs() < 1e-3);
            if let Some(previous) = previous {
                assert!(
                    (sample.elevation - previous).abs() < 1e-3,
                    "height jumped {:.4} m at x={x}",
                    sample.elevation - previous
                );
            }
            previous = Some(sample.elevation);
        }
    }

    #[test]
    fn rear_loads_stay_even_at_speed_on_a_graded_straight() {
        // Flat out up a 3% grade, a hair off the centerline's heading so the
        // two rear wheels pass each centerline point on different ticks.
        // With the ground read from the nearest point the surface was a
        // staircase, the wheel that dropped a step first took the whole
        // axle's load from the damper, and the other one spun up under
        // drive: several times a second on the Mulsanne, and the car
        // wobbled and stepped out on the straight.
        let track = graded_straight(0.03, 0.0);
        let config = create_test_config();
        let mut state = create_test_car_state();
        state.pos_x = 20.0;
        state.pos_z = 20.0 * 0.03;
        state.yaw_rad = 0.01;
        state.vel_x = 70.0 * state.yaw_rad.cos();
        state.vel_y = 70.0 * state.yaw_rad.sin();
        state.speed_mps = 70.0;
        state.gear = 5;
        state.auto_gearbox = true;
        let input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        let dt = 1.0 / 240.0;
        let mut worst: f32 = 0.0;
        for tick in 0..(240 * 3) {
            update_car_3d(&mut state, &config, &input, &track, dt);
            if tick > 10 {
                let (rl, rr) = (state.weight_rear_left_n, state.weight_rear_right_n);
                worst = worst.max((rl - rr).abs() / (rl + rr));
            }
        }
        assert!(
            worst < 0.1,
            "rear loads split {:.0}% between the wheels on a straight",
            worst * 100.0
        );
        assert!(
            state.angular_vel_yaw.abs() < 0.01,
            "car is yawing at {:.3} rad/s",
            state.angular_vel_yaw
        );
    }

    #[test]
    fn banking_pulls_the_car_toward_the_low_edge() {
        // Positive banking lifts the left edge, so a car coasting down a
        // banked straight drifts right, toward the low side; driven the
        // other way it drifts toward the same edge, now on its left.
        on_both_backends(graded_straight(0.0, 0.2), 0.0, |track| {
            let config = create_test_config();
            for (yaw, heading_sign) in [(0.0f32, 1.0f32), (std::f32::consts::PI, -1.0)] {
                let mut state = create_test_car_state();
                state.pos_x = 1500.0;
                state.yaw_rad = yaw;
                state.vel_x = 30.0 * heading_sign;
                state.speed_mps = 30.0;
                let input = PlayerInputData::default();
                let start_y = state.pos_y;
                for _ in 0..240 {
                    update_car_3d(&mut state, &config, &input, track, 1.0 / 240.0);
                }
                assert!(
                    state.pos_y < start_y - 0.05,
                    "car heading {yaw:.2} moved {:.3} m across a bank lifting the left edge",
                    state.pos_y - start_y
                );
            }
        });
    }

    #[test]
    fn banked_road_does_not_load_the_lower_wheels() {
        // The body sits parallel to a banked road, so its suspension is
        // evenly compressed and left and right carry the same load. With
        // every hub at the centre's height the lower wheels were held
        // compressed, the upper ones hung out, and a straight line on a
        // cambered road ran with kilonewtons more on one side.
        on_both_backends(graded_straight(0.0, 0.06), 0.0, |track| {
            let config = create_test_config();
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            let input = PlayerInputData::default();
            update_car_3d(&mut state, &config, &input, track, 1.0 / 240.0);
            let s = &state.suspension;
            assert!(
                (s.front_left_travel_m - s.front_right_travel_m).abs() < 1e-3,
                "front suspension {:.3} vs {:.3}",
                s.front_left_travel_m,
                s.front_right_travel_m
            );
            assert!(
                (state.weight_front_left_n - state.weight_front_right_n).abs() < 50.0,
                "front loads {:.0} vs {:.0}",
                state.weight_front_left_n,
                state.weight_front_right_n
            );
            assert!(
                (state.weight_rear_left_n - state.weight_rear_right_n).abs() < 50.0,
                "rear loads {:.0} vs {:.0}",
                state.weight_rear_left_n,
                state.weight_rear_right_n
            );
        });
    }

    /// A straight far wider than any turn in these tests, so a car can
    /// corner for seconds without leaving the asphalt.
    fn open_asphalt() -> TrackConfig {
        TrackConfig {
            centerline: (0..2000)
                .map(|i| TrackPoint {
                    x: i as f32 * 4.0,
                    distance_from_start_m: i as f32 * 4.0,
                    width_left_m: 2000.0,
                    width_right_m: 2000.0,
                    ..Default::default()
                })
                .collect(),
            ..TrackConfig::default()
        }
    }

    /// Steering input held for `seconds` at a steady `speed`; the feedback
    /// collected over the last tick.
    fn feedback_after_steering(steering: f32, speed: f32, seconds: f32) -> DriverFeedback {
        let config = create_test_config();
        let track = open_asphalt();
        let mut state = create_test_car_state();
        state.vel_x = speed;
        state.speed_mps = speed;
        state.gear = 3;
        for _ in 0..(seconds * 240.0) as u32 {
            state.feedback.take(0);
            let input = PlayerInputData {
                throttle: ((speed - state.speed_mps) * 0.5 + 0.2).clamp(0.0, 1.0),
                steering,
                ..Default::default()
            };
            update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
        }
        state.feedback.take(0)
    }

    /// The column stiffness is what lets a wheel answer its own movement
    /// without a round trip: one tick after the rim moves the car has not
    /// yet turned, so the torque's change is the tyres' slip changing with
    /// the steering, which is what the slope predicts.
    #[test]
    fn column_stiffness_predicts_the_torque_after_the_rim_moves() {
        let config = create_test_config();
        let track = open_asphalt();
        for (steer, speed) in [
            (0.03f32, 30.0f32),
            (0.08, 30.0),
            (0.05, 15.0),
            (-0.04, 45.0),
        ] {
            let mut state = create_test_car_state();
            state.vel_x = speed;
            state.speed_mps = speed;
            state.gear = 3;
            let drive = |state: &mut CarState, steering: f32| {
                state.feedback.take(0);
                let input = PlayerInputData {
                    throttle: ((speed - state.speed_mps) * 0.5 + 0.2).clamp(0.0, 1.0),
                    steering,
                    ..Default::default()
                };
                update_car_3d(state, &config, &input, &track, 1.0 / 240.0);
                state.feedback.take(0)
            };
            for _ in 0..360 {
                drive(&mut state, steer);
            }
            let settled = drive(&mut state, steer);
            assert_eq!(settled.steer_input, steer);
            // Against the same car driven on unchanged for the tick, so only
            // the rim's movement differs.
            let mut control = state.clone();
            let held = drive(&mut control, steer).steer_torque[0];
            // A couple of degrees of rim: a slope is a slope only so far,
            // and at the aligning crest (0.08 here) the torque curves.
            let step = 0.01 * steer.signum();
            let moved = drive(&mut state, steer + step);
            let predicted = held + settled.steer_stiffness * step;
            let actual = moved.steer_torque[0];
            let change = actual - held;
            assert!(
                settled.steer_stiffness < 0.0,
                "gripping, turning further in pushes back harder: stiffness {} at {steer}",
                settled.steer_stiffness
            );
            assert!(
                (predicted - actual).abs() < 0.25 * change.abs() + 0.01,
                "steer {steer} at {speed} m/s: predicted {predicted}, got {actual} (from {held})"
            );
        }
    }

    /// With toe the tyres' `steer_rad` carries it; the probe must too, or
    /// the nudge reads as the nudge plus the toe and the slope is wrong.
    #[test]
    fn column_stiffness_reads_the_same_slope_with_toe() {
        let mut config = create_test_config();
        let static_front = config.mass_kg * GRAVITY * config.weight_distribution_front;
        let mut front = front_axle_at(&config, 0.3, 1.0);
        let straight = steering_column_stiffness(
            front,
            &config,
            static_front,
            0.0,
            config.max_steering_angle_rad,
        );
        config.suspension.toe_front_deg = 0.5;
        let toe = crate::geometry::toe_steer_rad(&config.suspension);
        front[0].steer_rad = toe[0];
        front[1].steer_rad = toe[1];
        let toed = steering_column_stiffness(
            front,
            &config,
            static_front,
            0.0,
            config.max_steering_angle_rad,
        );
        assert!(
            (toed - straight).abs() < 0.02 * straight.abs(),
            "toe is in the wheels, not in the nudge: {toed} against {straight}"
        );
    }

    #[test]
    fn column_stiffness_falls_through_the_aligning_crest() {
        let config = create_test_config();
        let static_front = config.mass_kg * GRAVITY * config.weight_distribution_front;
        let stiffness = |n: f32| {
            steering_column_stiffness(
                front_axle_at(&config, n, 1.0),
                &config,
                static_front,
                0.0,
                config.max_steering_angle_rad,
            )
        };
        // A left turn: steering further left adds torque to the right.
        assert!(stiffness(0.1) < 0.0, "{}", stiffness(0.1));
        assert!(
            stiffness(0.2) < 0.5 * stiffness(0.05),
            "it softens toward the crest"
        );
        assert!(
            stiffness(1.0) > 0.0,
            "past the crest more lock is lighter: {}",
            stiffness(1.0)
        );
    }

    #[test]
    fn steering_torque_centres_the_wheel_and_is_quiet_straight_ahead() {
        let straight = feedback_after_steering(0.0, 30.0, 0.5);
        assert!(
            straight.steer_torque[0].abs() < 0.01,
            "straight ahead the wheel should carry no torque: {:?}",
            straight.steer_torque
        );

        // Positive steering is left; the tyres push back toward centre.
        let left = feedback_after_steering(0.05, 25.0, 1.5).steer_torque[0];
        let right = feedback_after_steering(-0.05, 25.0, 1.5).steer_torque[0];
        assert!(left < -0.05 && left > -1.5, "left turn torque {left}");
        assert!(right > 0.05 && right < 1.5, "right turn torque {right}");
        assert!(
            (left + right).abs() < 0.1 * left.abs(),
            "the two sides should mirror: {left} vs {right}"
        );
    }

    /// A front axle at `n` times the peak slip angle in a left turn, both
    /// tyres at `load_ratio` times their static load.
    fn front_axle_at(config: &CarConfig, n: f32, load_ratio: f32) -> [FrontTyre; 2] {
        let static_front = config.mass_kg * GRAVITY * config.weight_distribution_front;
        let load = static_front / 2.0 * load_ratio;
        let d = config.tire_config.grip_coefficient * load;
        let peak = config.tire_config.optimal_slip_angle_rad;
        // A left turn: the tyres run a negative slip angle and push left.
        let tyre = FrontTyre {
            fy: -pacejka(d, PACEJKA_C_LAT, -n),
            fx: 0.0,
            slip_angle: -n * peak,
            load_n: load,
            steer_rad: 0.0,
            grip_n: d,
            lateral_scale: 1.0,
        };
        [tyre, tyre]
    }

    fn column_torque(config: &CarConfig, front: [FrontTyre; 2]) -> f32 {
        let static_front = config.mass_kg * GRAVITY * config.weight_distribution_front;
        steering_column_torque(front, config, static_front)
    }

    #[test]
    fn steering_goes_light_as_the_front_tyres_pass_their_peak() {
        let config = create_test_config();
        let torque_at = |n: f32| column_torque(&config, front_axle_at(&config, n, 1.0));
        let weight = |n: f32| -torque_at(n);

        assert!(torque_at(0.5) < 0.0, "the torque is against the lock");
        assert!((weight(0.2) - 0.53).abs() < 0.02, "{}", weight(0.2));
        assert!((weight(0.45) - 0.69).abs() < 0.02, "{}", weight(0.45));
        assert!((weight(1.0) - 0.47).abs() < 0.02, "{}", weight(1.0));
        assert!((weight(1.5) - 0.21).abs() < 0.02, "{}", weight(1.5));
        assert!(weight(0.2) < weight(0.45), "it builds with cornering force");
        assert!(
            weight(1.0) < 0.75 * weight(0.45),
            "and is plainly lighter by the grip peak: {} vs {}",
            weight(1.0),
            weight(0.45)
        );
        assert!(
            weight(1.5) < 0.35 * weight(0.45),
            "a washed-out front is light: {}",
            weight(1.5)
        );
        assert!(weight(3.0) > 0.1, "the caster trail keeps some centring");
    }

    #[test]
    fn a_loaded_front_axle_makes_the_steering_heavier() {
        let config = create_test_config();
        let weight = |load: f32| -column_torque(&config, front_axle_at(&config, 0.4, load));
        // Braking or downforce: more load, a longer contact patch and more
        // force for the same slip.
        assert!(
            weight(1.4) > 1.5 * weight(1.0),
            "{} vs {}",
            weight(1.4),
            weight(1.0)
        );
        // Under power or over a crest the front goes light.
        assert!(
            weight(0.6) < 0.6 * weight(1.0),
            "{} vs {}",
            weight(0.6),
            weight(1.0)
        );

        // The outside tyre carries the torque in a corner: the same total
        // load split 1.6 : 0.4 steers heavier than an even split.
        let mut split = front_axle_at(&config, 0.4, 1.0);
        for (tyre, ratio) in split.iter_mut().zip([0.4f32, 1.6]) {
            let even = front_axle_at(&config, 0.4, ratio)[0];
            *tyre = even;
        }
        assert!(-column_torque(&config, split) > weight(1.0));
    }

    #[test]
    fn a_front_tyre_braking_alone_pulls_the_wheel_toward_it() {
        let config = create_test_config();
        let mut front = front_axle_at(&config, 0.0, 1.0);
        front[0].fx = -3000.0; // the left front brakes
        assert!(column_torque(&config, front) > 0.05, "pulls left");
        front[0].fx = 0.0;
        front[1].fx = -3000.0;
        assert!(column_torque(&config, front) < -0.05, "pulls right");
        front[0].fx = -3000.0;
        assert!(
            column_torque(&config, front).abs() < 1e-4,
            "even braking cancels"
        );
    }

    #[test]
    fn the_axle_weight_centres_a_steered_wheel_at_a_standstill() {
        let config = create_test_config();
        let mut front = front_axle_at(&config, 0.0, 1.0);
        for tyre in front.iter_mut() {
            tyre.steer_rad = 0.3;
        }
        let parked = column_torque(&config, front);
        assert!(parked < -0.05, "steered left, pulled back right: {parked}");
        for tyre in front.iter_mut() {
            tyre.load_n *= 1.5;
        }
        assert!(
            column_torque(&config, front) < 1.4 * parked,
            "heavier with load"
        );
    }

    #[test]
    fn a_hit_yanks_the_steering_toward_the_side_that_was_struck() {
        let config = create_test_config();
        let state = create_test_car_state(); // heading +X, left is +Y
                                             // Struck from the right: shoved left.
        let from_right = impact_steer_kick(&state, &config, (0.0, 4.0), 0.0, None);
        assert!(
            from_right < -0.5,
            "turns right, toward the hit: {from_right}"
        );
        let from_left = impact_steer_kick(&state, &config, (0.0, -4.0), 0.0, None);
        assert!((from_left + from_right).abs() < 1e-5);

        // The left front corner stopped by a wall ahead.
        let half_l = config.length_m / 2.0;
        let half_w = config.width_m / 2.0;
        let corner = impact_steer_kick(&state, &config, (-6.0, 0.0), 0.0, Some((half_l, half_w)));
        assert!(
            corner > 0.5,
            "turns left, toward the stopped corner: {corner}"
        );
        // The same jolt at the back is the body's, not the wheels'.
        let rear = impact_steer_kick(&state, &config, (-6.0, 0.0), 0.0, Some((-half_l, half_w)));
        assert_eq!(rear, 0.0);
        assert!(
            impact_steer_kick(&state, &config, (0.0, 1000.0), 0.0, None) >= -MAX_STEER_KICK,
            "capped"
        );
    }

    /// Which wheels touch the curb is judged per wheel and reported on the
    /// car's real sides, in FL, FR, RL, RR order.
    #[test]
    fn feedback_reports_the_surface_under_each_wheel() {
        // Asphalt to 10 m right of the centerline, then 1.5 m of curb. The
        // wheels sit about 0.8 m either side of the car's centre.
        on_both_backends(straight_track_with_right_curb(1.5), 20.0, |track| {
            let config = create_test_config();
            let surfaces_at = |y: f32| {
                let mut state = create_test_car_state();
                state.pos_x = 100.0;
                state.pos_y = y;
                state.vel_x = 30.0;
                state.speed_mps = 30.0;
                state.gear = 3;
                let input = PlayerInputData::default();
                update_car_3d(&mut state, &config, &input, track, 1.0 / 240.0);
                state.feedback.take(0).surface
            };
            let (road, curb, off) = (
                ContactSurface::Road as u8,
                ContactSurface::Curb as u8,
                ContactSurface::Off as u8,
            );

            // Negative y is right of a car heading +x: right wheels on the curb.
            assert_eq!(surfaces_at(-10.2), [road, curb, road, curb]);
            // Further out: left wheels on the curb, right wheels past it.
            assert_eq!(surfaces_at(-11.2), [curb, off, curb, off]);
            assert_eq!(surfaces_at(0.0), [road; 4]);
        });
    }

    #[test]
    fn feedback_tells_abs_from_a_locked_wheel() {
        let track = create_straight_test_track();
        let run = |abs: bool| {
            let mut config = create_test_config();
            config.abs_enabled = abs;
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.vel_x = 40.0;
            state.speed_mps = 40.0;
            state.gear = 4;
            let input = PlayerInputData {
                brake: 1.0,
                ..Default::default()
            };
            for _ in 0..24 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            }
            state.feedback.take(0)
        };

        let with_abs = run(true);
        assert!(with_abs.abs_active);
        let deepest = with_abs.slip_ratio.iter().cloned().fold(0.0f32, f32::min);
        assert!(
            (deepest + 1.0).abs() < 0.05,
            "ABS holds the tyres at their peak slip: {:?}",
            with_abs.slip_ratio
        );

        let locked = run(false);
        assert!(!locked.abs_active);
        assert!(
            locked.slip_ratio.iter().any(|&s| s < -5.0),
            "a locked wheel is far past its peak: {:?}",
            locked.slip_ratio
        );
    }

    #[test]
    fn the_handbrake_locks_the_rears_and_swings_the_tail_out() {
        let track = create_straight_test_track();
        let run = |handbrake: bool| {
            let mut config = create_test_config();
            config.abs_enabled = true;
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.vel_x = 30.0;
            state.speed_mps = 30.0;
            state.gear = 4;
            let input = PlayerInputData {
                steering: 0.25,
                handbrake,
                ..Default::default()
            };
            let mut worst_slip = 0.0f32;
            let mut yaw_rate = 0.0f32;
            for _ in 0..480 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
                let feedback = state.feedback.take(0);
                let rear = feedback.slip_ratio[2].min(feedback.slip_ratio[3]);
                worst_slip = worst_slip.min(rear);
                yaw_rate = yaw_rate.max(state.angular_vel_yaw.abs());
            }
            (worst_slip, yaw_rate, state.speed_mps)
        };
        let (free_slip, free_yaw, free_speed) = run(false);
        let (locked_slip, locked_yaw, locked_speed) = run(true);
        println!(
            "rear slip {free_slip:.2} -> {locked_slip:.2}, yaw rate {free_yaw:.2} -> {locked_yaw:.2}, speed {free_speed:.1} -> {locked_speed:.1}"
        );
        assert!(
            free_slip > -0.5,
            "off the handbrake the rears roll: {free_slip}"
        );
        assert!(locked_slip < -0.9, "held, they lock: {locked_slip}");
        assert!(locked_yaw > free_yaw * 1.3, "and the tail comes round");
        assert!(locked_speed < free_speed - 2.0, "and the car slows");
    }

    use crate::walls::WallSegment;

    fn wall_across(x: f32, kind: u8) -> Walls {
        Walls::from_segments(vec![WallSegment {
            x0: x,
            y0: -30.0,
            x1: x,
            y1: 30.0,
            z: 0.0,
            height_m: 1.0,
            kind,
        }])
    }

    fn car_at(config: &CarConfig, x: f32, y: f32, yaw_rad: f32) -> CarState {
        let slot = GridSlot {
            position: 1,
            x,
            y,
            z: 0.0,
            yaw_rad,
        };
        CarState::new(Uuid::new_v4(), config.id, &slot)
    }

    /// Step a car on at its velocity, resolving walls each tick, and
    /// report whether it ever touched one.
    fn drive_into_walls(
        state: &mut CarState,
        config: &CarConfig,
        walls: &Walls,
        ticks: usize,
    ) -> bool {
        let dt = 1.0 / 240.0;
        let mut nearby = Vec::new();
        let mut hit = false;
        for _ in 0..ticks {
            state.pos_x += state.vel_x * dt;
            state.pos_y += state.vel_y * dt;
            state.is_colliding = false;
            resolve_wall_contacts(state, config, walls, dt, &mut nearby);
            hit |= state.is_colliding;
        }
        hit
    }

    #[test]
    fn a_wall_stops_a_car_driving_into_it() {
        let config = create_test_config();
        let mut state = car_at(&config, 0.0, 0.0, 0.0);
        state.vel_x = 40.0;
        state.speed_mps = 40.0;
        let walls = wall_across(10.0, 2);
        let dt = 1.0 / 240.0;
        let mut nearby = Vec::new();
        let mut hit = false;
        for _ in 0..240 {
            state.pos_x += state.vel_x * dt;
            resolve_wall_contacts(&mut state, &config, &walls, dt, &mut nearby);
            hit |= state.is_colliding;
            assert!(
                state.pos_x + config.length_m / 2.0 <= 10.0 + 0.2,
                "nose through the wall at x = {}",
                state.pos_x
            );
        }
        assert!(hit, "never touched the wall");
        assert!(state.vel_x <= 0.0, "still going forward at {}", state.vel_x);
        assert!(
            state.damage.front_damage_percent > 0.0,
            "a 144 km/h hit dents the nose"
        );
        assert!(
            state.feedback.take(0).impact_mps > 30.0,
            "the driver feels the hit"
        );
    }

    #[test]
    fn a_glancing_hit_keeps_the_car_moving_along_the_wall() {
        let config = create_test_config();
        // A wall along the road to the car's left, the car drifting into it.
        let wall_y = config.width_m / 2.0 + 0.4;
        let walls = Walls::from_segments(vec![WallSegment {
            x0: -50.0,
            y0: wall_y,
            x1: 300.0,
            y1: wall_y,
            z: 0.0,
            height_m: 1.0,
            kind: 0,
        }]);
        let mut state = car_at(&config, 0.0, 0.0, 0.0);
        state.vel_x = 30.0;
        state.vel_y = 2.0;
        state.speed_mps = state.vel_x.hypot(state.vel_y);
        assert!(drive_into_walls(&mut state, &config, &walls, 240));
        assert!(
            state.vel_y <= 0.0,
            "still moving into the wall at {}",
            state.vel_y
        );
        assert!(
            state.vel_x > 20.0,
            "a glancing armco hit is not a stop: {}",
            state.vel_x
        );
        assert!(
            state.pos_y + config.width_m / 2.0 <= wall_y + 0.1,
            "flank through the wall at y = {}",
            state.pos_y
        );
    }

    #[test]
    fn a_wall_the_car_is_not_level_with_is_ignored() {
        let config = create_test_config();
        for wall_z in [5.0f32, -3.0] {
            let mut segments = wall_across(10.0, 2).segments().to_vec();
            segments[0].z = wall_z;
            let walls = Walls::from_segments(segments);
            let mut state = car_at(&config, 0.0, 0.0, 0.0);
            state.vel_x = 40.0;
            let hit = drive_into_walls(&mut state, &config, &walls, 120);
            assert!(!hit, "hit a wall footed at z = {wall_z}");
            assert!(state.pos_x > 15.0);
        }
    }

    #[test]
    fn a_nose_first_hit_turns_the_car() {
        let config = create_test_config();
        // Yawed a little left, so the right-front corner meets the wall
        // first and the push on it swings the nose right (clockwise).
        let mut state = car_at(&config, 0.0, 0.0, 0.2);
        state.vel_x = 30.0;
        state.speed_mps = 30.0;
        let walls = wall_across(10.0, 2);
        assert!(drive_into_walls(&mut state, &config, &walls, 240));
        assert!(
            state.angular_vel_yaw < -0.1,
            "expected a clockwise kick, got {}",
            state.angular_vel_yaw
        );
    }

    #[test]
    fn tires_absorb_more_of_the_hit_than_concrete() {
        let config = create_test_config();
        let bounce = |kind: u8| {
            let mut state = car_at(&config, 0.0, 0.0, 0.0);
            state.vel_x = 30.0;
            drive_into_walls(&mut state, &config, &wall_across(10.0, kind), 120);
            -state.vel_x
        };
        assert!(
            bounce(1) < bounce(2),
            "tires {} vs concrete {}",
            bounce(1),
            bounce(2)
        );
        assert!(bounce(1) >= 0.0);
    }

    #[test]
    fn a_track_without_walls_stops_nothing() {
        let config = create_test_config();
        let track = TrackConfig::default();
        let mut configs = HashMap::new();
        configs.insert(config.id, config.clone());
        let mut state = car_at(&config, 0.0, 0.0, 0.0);
        state.vel_x = 40.0;
        let mut refs = vec![&mut state];
        check_wall_collisions(&mut refs, &configs, &track, 1.0 / 240.0);
        assert!(!state.is_colliding);
        assert_eq!(state.vel_x, 40.0);
    }

    #[test]
    fn a_collision_is_felt_by_both_drivers() {
        let config = create_test_config();
        // Nose to tail with half a metre of overlap, so the contact normal
        // is along the cars' length; closing at 8 m/s.
        let slot = |position: u8, x: f32| GridSlot {
            position,
            x,
            y: 0.0,
            z: 0.0,
            yaw_rad: 0.0,
        };
        let mut states = vec![
            CarState::new(Uuid::new_v4(), config.id, &slot(1, 0.0)),
            CarState::new(Uuid::new_v4(), config.id, &slot(2, config.length_m - 0.5)),
        ];
        states[0].vel_x = 5.0;
        states[1].vel_x = -3.0;
        let mut configs = HashMap::new();
        configs.insert(config.id, config.clone());

        check_obb_collisions_3d(&mut states, &configs);

        for state in &mut states {
            let impact = state.feedback.take(0).impact_mps;
            assert!((impact - 8.0).abs() < 0.01, "impact {impact}");
        }
    }

    /// A predicting client's contact (`collide_with_boxes`) is the car-car
    /// pass's: the same push, speed, feel and damage for the car, the same
    /// push and speed for the other, whichever of the pair the car is.
    #[test]
    fn a_contact_with_a_box_is_the_car_car_pass() {
        let config = create_test_config();
        let mut configs = HashMap::new();
        configs.insert(config.id, config.clone());
        // Side by side and angled in, closing hard.
        let pair = || {
            let mut a = CarState::new(
                Uuid::from_u128(1),
                config.id,
                &GridSlot {
                    position: 1,
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                    yaw_rad: 0.0,
                },
            );
            let mut b = CarState::new(
                Uuid::from_u128(2),
                config.id,
                &GridSlot {
                    position: 2,
                    x: 1.1,
                    y: config.width_m - 0.3,
                    z: 0.0,
                    yaw_rad: -0.2,
                },
            );
            a.vel_x = 40.0;
            a.vel_y = 1.0;
            b.vel_x = 41.0;
            b.vel_y = -4.0;
            (a, b)
        };
        for own_first in [true, false] {
            let (mut a, mut b) = pair();
            let (mut own, other) = pair();
            {
                let mut refs: Vec<&mut CarState> = if own_first {
                    vec![&mut a, &mut b]
                } else {
                    vec![&mut b, &mut a]
                };
                let contacts = check_collisions_refs(&mut refs, &configs);
                assert_eq!(contacts.len(), 1);
            }
            let mut boxes = [ContactBox::of(&other, &config)];
            assert!(collide_with_boxes(&mut own, &config, &mut boxes));
            let close = |x: f32, y: f32| (x - y).abs() <= 1e-5 * x.abs().max(1.0);
            for (name, got, want) in [
                ("pos_x", own.pos_x, a.pos_x),
                ("pos_y", own.pos_y, a.pos_y),
                ("vel_x", own.vel_x, a.vel_x),
                ("vel_y", own.vel_y, a.vel_y),
                ("speed", own.speed_mps, a.speed_mps),
                ("normal_x", own.collision_normal_x, a.collision_normal_x),
                ("normal_y", own.collision_normal_y, a.collision_normal_y),
                ("other pos_x", boxes[0].pos_x, b.pos_x),
                ("other pos_y", boxes[0].pos_y, b.pos_y),
                ("other vel_x", boxes[0].vel_x, b.vel_x),
                ("other vel_y", boxes[0].vel_y, b.vel_y),
            ] {
                assert!(
                    close(got, want),
                    "{name} {got} against {want} (own first {own_first})"
                );
            }
            assert!(own.is_colliding);
            for (name, got, want) in [
                (
                    "front",
                    own.damage.front_damage_percent,
                    a.damage.front_damage_percent,
                ),
                (
                    "rear",
                    own.damage.rear_damage_percent,
                    a.damage.rear_damage_percent,
                ),
                (
                    "left",
                    own.damage.left_damage_percent,
                    a.damage.left_damage_percent,
                ),
                (
                    "right",
                    own.damage.right_damage_percent,
                    a.damage.right_damage_percent,
                ),
                ("hit left", own.damage.hit_at.left, a.damage.hit_at.left),
                ("hit right", own.damage.hit_at.right, a.damage.hit_at.right),
            ] {
                assert!(close(got, want), "damage {name} {got} against {want}");
            }
            let (felt, want) = (own.feedback.take(0), a.feedback.take(0));
            assert!(close(felt.impact_mps, want.impact_mps));
        }
        // Apart, nothing happens.
        let (mut own, mut other) = pair();
        other.pos_y += 5.0;
        let before = own.clone();
        assert!(!collide_with_boxes(
            &mut own,
            &config,
            &mut [ContactBox::of(&other, &config)]
        ));
        assert_eq!(own.pos_y, before.pos_y);
        assert_eq!(own.vel_y, before.vel_y);
    }

    #[test]
    fn steering_assist_gives_full_lock_slowly_and_less_at_speed() {
        let config = create_test_config();
        let full = |speed: f32, downforce: f32| {
            assisted_steering(&config, config.mass_kg, 1.0, speed, downforce, 0.0)
        };
        assert_eq!(full(0.0, 0.0), 1.0);
        assert_eq!(full(5.0, 0.0), 1.0);
        // Where full lock is allowed, the input maps straight through.
        assert_eq!(
            assisted_steering(&config, config.mass_kg, 0.5, 5.0, 0.0, 0.0),
            0.5
        );
        let mut previous = 1.0;
        for speed in [10.0, 20.0, 40.0, 60.0, 80.0] {
            let share = full(speed, 0.0);
            assert!(share <= previous, "lock should never grow with speed");
            previous = share;
        }
        // At speed the stop is the slip allowance from straight ahead.
        let allowance = STEERING_AID_SLIP_ALLOWANCE * config.tire_config.optimal_slip_angle_rad
            / config.max_steering_angle_rad;
        assert!(
            (previous - allowance).abs() < 1e-4,
            "{previous} vs {allowance}"
        );
        // Downforce is grip, and grip is lock worth having.
        assert!(full(80.0, 20000.0) >= previous);
        // Centred is centred, whatever the car is doing.
        assert_eq!(
            assisted_steering(&config, config.mass_kg, 0.0, 60.0, 0.0, -0.2),
            0.0
        );
    }

    /// Full input held for `seconds` at `speed`, then the car's sideslip at
    /// the rear axle (rad), lateral g, and the front tyres' slip angle (rad).
    fn hold_full_lock(assist: bool, speed: f32, seconds: f32) -> (f32, f32, f32) {
        let config = create_test_config();
        let track = TrackConfig {
            centerline: (0..2000)
                .map(|i| TrackPoint {
                    x: i as f32 * 4.0,
                    distance_from_start_m: i as f32 * 4.0,
                    width_left_m: 2000.0,
                    width_right_m: 2000.0,
                    ..Default::default()
                })
                .collect(),
            ..TrackConfig::default()
        };
        let mut state = create_test_car_state();
        state.vel_x = speed;
        state.speed_mps = speed;
        state.gear = 5;
        state.steering_assist = assist;
        for _ in 0..(seconds * 240.0) as u32 {
            let input = PlayerInputData {
                throttle: ((speed - state.speed_mps) * 0.5 + 0.3).clamp(0.0, 1.0),
                steering: 1.0,
                ..Default::default()
            };
            update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
        }
        let v_long = state.vel_x * state.yaw_rad.cos() + state.vel_y * state.yaw_rad.sin();
        let v_lat = -state.vel_x * state.yaw_rad.sin() + state.vel_y * state.yaw_rad.cos();
        let rear = (v_lat + state.angular_vel_yaw * axle_positions(&config).1).atan2(v_long);
        (
            rear,
            state.g_forces.lateral_g,
            state.tires.front_left.slip_angle_rad,
        )
    }

    #[test]
    fn steering_assist_holds_the_limit_with_the_stick_at_the_stop() {
        // A pad stick held at the stop at 60 m/s. With the aid the car
        // corners hard with its tail in line and its front tyres near their
        // peak; the rack's full lock throws the fronts far past it, where
        // they only scrub.
        let peak = create_test_config().tire_config.optimal_slip_angle_rad;
        let (rear_slip, lateral_g, front_slip) = hold_full_lock(true, 60.0, 3.0);
        assert!(
            rear_slip.abs() < 0.15,
            "rear axle sliding at {rear_slip:.2} rad with the aid"
        );
        assert!(lateral_g > 0.7, "only {lateral_g:.2} g at the stop");
        assert!(
            front_slip.abs() < 1.5 * peak,
            "fronts at {front_slip:.2} rad with the aid, peak {peak:.2}"
        );

        let (_, _, front_slip) = hold_full_lock(false, 60.0, 3.0);
        assert!(
            front_slip.abs() > 2.5 * peak,
            "full rack lock left the fronts at {front_slip:.2} rad"
        );
    }

    /// Zandvoort on a pad (2026-10-02): the fronts at 169 °C and 48% worn
    /// after one lap, the rears cold, with the aid on. The aid's lock was
    /// the kinematic angle for the limit radius plus the slip allowance
    /// plus the angle the front axle already travels at, and in a steady
    /// corner the travel angle *is* the kinematic angle, so the stick at
    /// the stop held the fronts at kinematic + allowance of slip: nothing
    /// at speed, 10° at 20 m/s, 15° at 15 m/s, past the peak in every slow
    /// corner. The stop now holds the allowance alone once the car turns.
    #[test]
    fn steering_assist_never_scrubs_the_fronts_in_a_slow_corner() {
        let peak = create_test_config().tire_config.optimal_slip_angle_rad;
        for speed in [12.0, 20.0, 30.0] {
            let (_, lateral_g, front_slip) = hold_full_lock(true, speed, 4.0);
            assert!(
                front_slip.abs() < peak,
                "{speed} m/s: fronts at {front_slip:.3} rad with the stick on the stop, peak {peak:.2}"
            );
            assert!(
                lateral_g > 0.6,
                "{speed} m/s: only {lateral_g:.2} g at the stop"
            );
        }
    }

    #[test]
    fn steering_assist_lets_the_stick_catch_a_slide() {
        // The car points 0.15 rad left of where it is going: the tail is
        // out. Full opposite lock must reach past the direction the front
        // axle travels, or a slide at speed could never be caught; the other
        // way the lock stays at the grip limit.
        let config = create_test_config();
        let track = create_straight_test_track();
        let slide = |steering: f32| {
            let mut state = create_test_car_state();
            state.vel_x = 50.0;
            state.speed_mps = 50.0;
            state.yaw_rad = 0.15;
            state.gear = 5;
            state.steering_assist = true;
            let input = PlayerInputData {
                steering,
                ..Default::default()
            };
            update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            state.steering_input * config.max_steering_angle_rad
        };
        let kinematic = grip_limit_lock_rad(
            &config,
            car_mass_kg(&config, &create_test_car_state()),
            50.0,
            0.0,
        );
        let allowance = STEERING_AID_SLIP_ALLOWANCE * config.tire_config.optimal_slip_angle_rad;
        let grip_lock = kinematic + allowance;
        let countersteer = slide(-1.0);
        assert!(
            countersteer < -0.15 && countersteer > -(0.15 + allowance + 0.01),
            "countersteer reached {countersteer:.3} rad"
        );
        let into = slide(1.0);
        assert!(
            into > 0.0 && into < grip_lock + 0.01,
            "into the slide reached {into:.3} rad"
        );
    }

    #[test]
    fn straight_line_braking_is_yaw_stable() {
        // Hard braking with a small sideways nudge must settle, not spin.
        // With the lateral load transfer signed the wrong way the loaded
        // inside wheels braked harder under ABS and a 0.05 m/s nudge became
        // a full spin within 1.5 s ("braking feels like ice").
        let mut state = create_test_car_state();
        state.vel_x = 50.0;
        state.vel_y = 0.05;
        state.speed_mps = 50.0;
        state.gear = 4;
        let config = create_test_config();
        let track = create_straight_test_track();
        let input = PlayerInputData {
            throttle: 0.0,
            brake: 1.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        let dt = 1.0 / 240.0;
        for _ in 0..480 {
            update_car_3d(&mut state, &config, &input, &track, dt);
        }
        let v_lat = -state.vel_x * state.yaw_rad.sin() + state.vel_y * state.yaw_rad.cos();
        assert!(
            state.yaw_rad.abs() < 0.02 && v_lat.abs() < 0.05,
            "car yawed {:.3} rad with {:.2} m/s lateral velocity under straight braking",
            state.yaw_rad,
            v_lat
        );
        assert!(
            state.g_forces.longitudinal_g < -0.9,
            "still braking hard at the end: {:.2} g",
            state.g_forces.longitudinal_g
        );
        // Load went to the outside: the nudge is leftward, the correction
        // accelerates right, so the LEFT wheels carry more than the right.
        assert!(state.weight_front_left_n >= state.weight_front_right_n - 1.0);
    }

    #[test]
    fn test_braking_without_abs_locks_wheels() {
        let mut state = create_test_car_state();
        state.vel_x = 40.0;
        state.speed_mps = 40.0;
        state.gear = 4;

        let mut config = create_test_config();
        config.abs_enabled = false;
        let track = create_straight_test_track();
        let input = PlayerInputData {
            throttle: 0.0,
            brake: 1.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        let dt = 1.0 / 240.0;
        for _ in 0..24 {
            update_car_3d(&mut state, &config, &input, &track, dt);
        }
        // Full pedal without ABS exceeds front traction -> locked fronts
        assert_eq!(
            state.tires.front_left.slip_ratio, -1.0,
            "front wheels should lock under full braking without ABS"
        );
        // A locked wheel stops rotating
        assert_eq!(state.wheel_angular_vel[0], 0.0);
    }

    #[test]
    fn test_partial_braking_stays_in_stable_region() {
        let mut state = create_test_car_state();
        state.vel_x = 40.0;
        state.speed_mps = 40.0;
        state.gear = 4;

        let mut config = create_test_config();
        config.abs_enabled = false;
        let track = create_straight_test_track();
        let input = PlayerInputData {
            throttle: 0.0,
            brake: 0.2,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        let dt = 1.0 / 240.0;
        for _ in 0..24 {
            update_car_3d(&mut state, &config, &input, &track, dt);
        }
        let slip = state.tires.front_left.slip_ratio;
        assert!(
            slip < 0.0 && slip > -config.tire_config.optimal_slip_ratio,
            "light braking must stay below optimal slip, got {}",
            slip
        );
    }

    #[test]
    fn test_launch_is_not_idle_limited() {
        // From standstill at full throttle the clutch-slip launch model must
        // deliver strong acceleration (engine at launch RPM, traction-limited
        // rather than idle-torque-limited): 0-100 km/h in a plausible time
        // for a 300kW/1200kg car.
        let mut state = create_test_car_state();
        let config = create_test_config();
        let track = create_straight_test_track();

        let dt = 1.0 / 240.0;
        let mut ticks_to_100 = None;
        for tick in 0..240 * 10 {
            // Simple AI-style shift logic
            let gear = if state.engine_rpm > 7000.0 && state.gear < 6 {
                Some(state.gear + 1)
            } else {
                None
            };
            let input = PlayerInputData {
                throttle: 1.0,
                brake: 0.0,
                steering: 0.0,
                gear,
                clutch: Some(1.0),
                drs: false,
                headlights: None,
                flash: false,
                ers_mode: None,
                ers_boost: false,
                handbrake: false,
            };
            update_car_3d(&mut state, &config, &input, &track, dt);
            if state.speed_mps >= 27.8 {
                ticks_to_100 = Some(tick);
                break;
            }
        }
        let ticks = ticks_to_100.expect("car must reach 100 km/h within 10s");
        let secs = ticks as f32 / 240.0;
        assert!(
            secs < 7.0,
            "0-100 km/h should take well under 7s for this car, took {:.2}s",
            secs
        );
    }

    #[test]
    fn test_combined_slip_reduces_lateral_force_under_braking() {
        // Friction ellipse: heavy braking must consume grip that would
        // otherwise be available laterally.
        let tire = TireConfig::default();
        let braking = solve_wheel_forces(
            30.0,
            2.0,
            0.0,
            0.0,
            1.35,
            0.0,
            6000.0,
            0.33,
            3000.0,
            1.0,
            1.0,
            0.0,
            &tire,
            true,
            TractionControl::Low,
        );
        let coasting = solve_wheel_forces(
            30.0,
            2.0,
            0.0,
            0.0,
            1.35,
            0.0,
            0.0,
            0.33,
            3000.0,
            1.0,
            1.0,
            0.0,
            &tire,
            true,
            TractionControl::Low,
        );
        assert!(
            braking.fy.abs() < coasting.fy.abs() * 0.8,
            "lateral force under heavy braking ({:.0}N) must be well below \
             the free-rolling value ({:.0}N)",
            braking.fy,
            coasting.fy
        );
    }

    #[test]
    fn test_excess_drive_torque_causes_wheelspin() {
        let tire = TireConfig::default();
        // 5000 Nm on one wheel with 3000 N load: way past traction
        let spinning = solve_wheel_forces(
            5.0,
            0.0,
            0.0,
            0.0,
            -1.35,
            5000.0,
            0.0,
            0.33,
            3000.0,
            1.0,
            1.0,
            0.0,
            &tire,
            true,
            TractionControl::Off,
        );
        assert!(
            spinning.slip_ratio > 0.3,
            "massive torque oversupply should spin deep, got {}",
            spinning.slip_ratio
        );
        // Spun-up wheel rotates faster than free rolling
        assert!(spinning.omega > 5.0 / 0.33);
        // Force in the falloff region is below peak
        assert!(spinning.fx < 3000.0);
        assert!(spinning.fx > 0.0);
    }

    #[test]
    fn test_hybrid_assist_drains_battery_and_regen_charges() {
        let mut state = create_test_car_state();
        state.vel_x = 30.0;
        state.speed_mps = 30.0;
        state.gear = 3;

        let mut config = create_test_config();
        config.hybrid = HybridConfig {
            enabled: true,
            battery_capacity_kwh: 1.0,
            battery_max_discharge_kw: 120.0,
            battery_max_charge_kw: 100.0,
            motor_max_torque_nm: 200.0,
            motor_max_power_kw: 120.0,
            regen_max_power_kw: 100.0,
            ..Default::default()
        };
        let track = create_straight_test_track();
        let dt = 1.0 / 240.0;

        let throttle_input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        for _ in 0..240 {
            update_car_3d(&mut state, &config, &throttle_input, &track, dt);
        }
        let after_assist = state.hybrid_battery_kwh;
        assert!(
            after_assist < 1.0,
            "assist must drain the battery, got {}",
            after_assist
        );

        let brake_input = PlayerInputData {
            throttle: 0.0,
            brake: 1.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };
        for _ in 0..120 {
            update_car_3d(&mut state, &config, &brake_input, &track, dt);
        }
        assert!(
            state.hybrid_battery_kwh > after_assist,
            "regen must charge the battery ({} -> {})",
            after_assist,
            state.hybrid_battery_kwh
        );
    }

    #[test]
    fn test_update_car_steering() {
        let mut state = create_test_car_state();
        state.vel_x = 10.0;
        state.speed_mps = 10.0;

        let config = create_test_config();
        let track = create_test_track();
        let input = PlayerInputData {
            throttle: 0.5,
            brake: 0.0,
            steering: 0.5,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        let dt = 1.0 / 240.0;

        update_car_3d(&mut state, &config, &input, &track, dt);

        // Angular velocity should change with steering
        assert!(
            state.angular_vel_yaw.abs() > 0.0 || state.yaw_rad.abs() > 0.0001,
            "Steering should cause yaw change"
        );
    }

    #[test]
    fn test_collision_detection() {
        let config = create_test_config();
        let grid_slot1 = GridSlot {
            position: 1,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            yaw_rad: 0.0,
        };
        let grid_slot2 = GridSlot {
            position: 2,
            x: 1.0,
            y: 0.0,
            z: 0.0,
            yaw_rad: 0.0,
        };

        let mut states = vec![
            CarState::new(Uuid::new_v4(), config.id, &grid_slot1),
            CarState::new(Uuid::new_v4(), config.id, &grid_slot2),
        ];
        states[0].speed_mps = 10.0;
        states[1].speed_mps = 10.0;

        let mut configs = HashMap::new();
        configs.insert(config.id, config.clone());

        check_obb_collisions_3d(&mut states, &configs);

        assert!(states[0].is_colliding, "Car 1 should be colliding");
        assert!(states[1].is_colliding, "Car 2 should be colliding");
    }

    #[test]
    fn test_track_progress_update() {
        let track = create_test_track();
        let mut state = create_test_car_state();
        state.pos_x = track.centerline[1].x;
        state.pos_y = track.centerline[1].y;

        update_track_progress_3d(&mut state, &track, 0, 240);

        assert!(
            state.track_progress > 0.0,
            "Track progress should be positive"
        );
    }

    #[test]
    fn wrong_way_needs_speed_against_the_track_held_a_second() {
        let mut state = create_test_car_state();
        let dt = 1.0 / 420.0;
        let drive = |state: &mut CarState, vx: f32, vy: f32, s: f32| {
            state.vel_x = vx;
            state.vel_y = vy;
            for _ in 0..(s / dt).round() as u32 {
                note_wrong_way(state, 0.0, dt);
            }
        };
        // Against the track at 30 km/h: told after the hold, not before.
        drive(&mut state, -30.0 / 3.6, 0.0, 0.5);
        assert!(!is_wrong_way(&state), "a spin's moment backwards is not");
        drive(&mut state, -30.0 / 3.6, 0.0, 0.6);
        assert!(is_wrong_way(&state));
        // Turned round: cleared at once.
        drive(&mut state, 30.0 / 3.6, 0.0, dt);
        assert!(!is_wrong_way(&state));
        // Backwards at 15 km/h, or across the track: never.
        drive(&mut state, -15.0 / 3.6, 0.0, 3.0);
        assert!(!is_wrong_way(&state), "under 20 km/h");
        drive(&mut state, -5.0, 20.0, 3.0);
        assert!(!is_wrong_way(&state), "across the track");
    }

    /// Move the car onto centerline point `idx` and update track progress.
    fn step_to_centerline_point(state: &mut CarState, track: &TrackConfig, idx: usize, tick: u32) {
        state.pos_x = track.centerline[idx].x;
        state.pos_y = track.centerline[idx].y;
        update_track_progress_3d(state, track, tick, 240);
    }

    #[test]
    fn test_lap_counts_when_driving_forward_through_all_checkpoints() {
        let track = create_test_track();
        let n = track.centerline.len();
        let mut state = create_test_car_state();

        let mut tick = 0;
        // Drive forward: one full loop plus a bit (lap 1 starts when
        // crossing 10% of track length, wrap ends it back at the line)
        step_to_centerline_point(&mut state, &track, 0, tick);
        for i in 1..=n {
            tick += 1;
            step_to_centerline_point(&mut state, &track, i % n, tick);
        }

        assert_eq!(
            state.current_lap, 2,
            "full forward lap through all checkpoints should count"
        );
        assert!(
            state.last_lap_time_ms.is_some(),
            "completed lap should record a lap time"
        );
    }

    #[test]
    fn test_backwards_across_finish_line_does_not_count_lap() {
        let track = create_test_track();
        let n = track.centerline.len();
        let mut state = create_test_car_state();

        // Car is mid-race on lap 1, sitting just past the start line
        let mut tick = 0;
        step_to_centerline_point(&mut state, &track, 1, tick);
        state.current_lap = 1;
        state.lap_start_tick = 0;

        // Reverse across the start/finish line and keep backing up
        for idx in [0, n - 1, n - 2, n - 3] {
            tick += 1;
            step_to_centerline_point(&mut state, &track, idx, tick);
        }
        // Now drive forward across the line again (line-crossing exploit)
        for idx in [n - 2, n - 1, 0, 1] {
            tick += 1;
            step_to_centerline_point(&mut state, &track, idx, tick);
        }

        assert_eq!(
            state.current_lap, 1,
            "crossing the finish line without hitting checkpoints must not count a lap"
        );
        assert!(
            state.last_lap_time_ms.is_none(),
            "no lap time should be recorded for an invalid lap"
        );

        // A subsequent full, honest lap must count again (checkpoint state
        // was reset at the rejected wrap)
        for i in 2..=(n + 1) {
            tick += 1;
            step_to_centerline_point(&mut state, &track, i % n, tick);
        }
        assert_eq!(
            state.current_lap, 2,
            "an honest full lap after the exploit attempt should count"
        );
    }

    #[test]
    fn test_teleport_past_checkpoint_invalidates_lap() {
        let track = create_test_track();
        let n = track.centerline.len();
        let track_length = track.centerline.last().unwrap().distance_from_start_m;
        let mut state = create_test_car_state();

        let mut tick = 0;
        step_to_centerline_point(&mut state, &track, 0, tick);
        state.current_lap = 1;
        state.lap_start_tick = 0;

        // Drive forward until just before the first virtual checkpoint (25%)
        let cp0 = track_length * 0.25;
        let mut idx = 0;
        while track.centerline[idx + 1].distance_from_start_m < cp0 - 20.0 {
            idx += 1;
            tick += 1;
            step_to_centerline_point(&mut state, &track, idx, tick);
        }

        // Teleport well past the checkpoint (> per-tick advance cap)
        let skip_to = idx + 6; // ~94m jump on the default oval (15.7m spacing)
        tick += 1;
        step_to_centerline_point(&mut state, &track, skip_to, tick);

        // Drive the rest of the lap normally
        for i in (skip_to + 1)..=n {
            tick += 1;
            step_to_centerline_point(&mut state, &track, i % n, tick);
        }

        assert_eq!(
            state.current_lap, 1,
            "lap with a skipped checkpoint (teleport) must not count"
        );
        assert!(state.last_lap_time_ms.is_none());
    }

    #[test]
    fn test_aerodynamic_forces() {
        let mut state = create_test_car_state();
        state.speed_mps = 50.0; // 180 km/h
        state.vel_x = 50.0;
        state.yaw_rad = 0.0;
        let config = create_test_config();
        let still = TrackSurface::default();

        let air = calculate_aerodynamic_forces(
            &state,
            &config,
            &still,
            0.06,
            0.08,
            crate::aero::Posture::STRAIGHT,
        );

        assert!(air.drag > 0.0, "Drag should be positive at speed");
        assert!(air.force_x < 0.0, "and pull the car back");
        assert!(
            air.force_y.abs() < 1e-3,
            "straight into still air: no side force"
        );
        assert!(
            air.downforce_front > 0.0,
            "Front downforce should be positive"
        );
        assert!(
            air.downforce_rear > 0.0,
            "Rear downforce should be positive"
        );
        assert_eq!(air.load_share, 1.0);
    }

    #[test]
    fn an_air_brake_stands_up_on_the_brake_pedal_only() {
        let mut state = create_test_car_state();
        state.speed_mps = 50.0;
        state.vel_x = 50.0;
        state.throttle_input = 1.0;
        let plain = create_test_config();
        let mut braked = plain.clone();
        let point = |at, rear, drag| crate::aero::InputPoint {
            input: crate::aero::AeroInput::Brake,
            at,
            downforce_front: 1.0,
            downforce_rear: rear,
            drag,
        };
        braked.aero.input_map = vec![point(0.0, 1.0, 1.0), point(1.0, 1.3, 2.0)];
        let air = |state: &CarState, config: &CarConfig| {
            calculate_aerodynamic_forces(
                state,
                config,
                &TrackSurface::default(),
                0.06,
                0.08,
                crate::aero::Posture::STRAIGHT,
            )
        };
        // Flat out the map is neutral, bit for bit.
        let (a, b) = (air(&state, &plain), air(&state, &braked));
        assert_eq!(a.drag.to_bits(), b.drag.to_bits());
        assert_eq!(a.downforce_rear.to_bits(), b.downforce_rear.to_bits());
        state.throttle_input = 0.0;
        state.brake_input = 1.0;
        let (a, b) = (air(&state, &plain), air(&state, &braked));
        assert!((b.drag / a.drag - 2.0).abs() < 1e-4);
        assert!((b.downforce_rear / a.downforce_rear - 1.3).abs() < 1e-4);
        assert_eq!(a.downforce_front.to_bits(), b.downforce_front.to_bits());
    }

    #[test]
    fn the_wind_is_the_air_the_car_drives_through() {
        let mut state = create_test_car_state();
        state.speed_mps = 50.0;
        state.vel_x = 50.0;
        state.yaw_rad = 0.0;
        let config = create_test_config();
        let air_with = |wind: [f32; 2]| {
            let surface = TrackSurface {
                wind_now_mps: wind,
                ..TrackSurface::default()
            };
            calculate_aerodynamic_forces(
                &state,
                &config,
                &surface,
                0.06,
                0.08,
                crate::aero::Posture::STRAIGHT,
            )
        };
        let still = air_with([0.0, 0.0]);
        let head = air_with([-10.0, 0.0]);
        let tail = air_with([10.0, 0.0]);
        let from_left = air_with([0.0, -10.0]);
        // Into a headwind: more drag and more downforce; a tailwind, less.
        assert!(head.drag > still.drag && tail.drag < still.drag);
        assert!(head.downforce_rear > still.downforce_rear);
        assert!(tail.downforce_rear < still.downforce_rear);
        assert!(tail.load_share < 1.0, "a tailwind takes grip away");
        assert_eq!(
            head.load_share, 1.0,
            "a headwind's extra grip is not counted on"
        );
        // A wind from the left pushes the car to the right (-y).
        assert!(from_left.force_y < 0.0, "{}", from_left.force_y);
        assert!((from_left.downforce_rear - still.downforce_rear).abs() < 1e-3);
    }

    #[test]
    fn thin_air_costs_an_engine_its_breath_and_a_turbo_less() {
        let mut na = create_test_config();
        na.engine.turbo = None;
        assert_eq!(engine_density_factor(&na, 1.0), 1.0);
        assert_eq!(engine_density_factor(&na, 0.8), 0.8);
        let mut turbo = na.clone();
        turbo.engine.turbo = Some(crate::data::TurboConfig {
            boosted_share: 0.4,
            lag_up_s: 0.5,
            lag_down_s: 0.8,
        });
        let t = engine_density_factor(&turbo, 0.8);
        assert!((t - (1.0 - TURBO_DENSITY_SHARE * 0.2)).abs() < 1e-6);
    }

    #[test]
    fn test_weight_transfer() {
        let config = create_test_config();
        let total_weight = config.mass_kg * GRAVITY;

        // Under braking (negative longitudinal accel)
        let (long_transfer, _, _) = calculate_weight_transfer(&config, -10.0, 0.0, total_weight);
        assert!(
            long_transfer < 0.0,
            "Weight should transfer forward under braking"
        );

        // Under acceleration
        let (long_transfer, _, _) = calculate_weight_transfer(&config, 5.0, 0.0, total_weight);
        assert!(
            long_transfer > 0.0,
            "Weight should transfer rearward under acceleration"
        );
    }

    #[test]
    fn test_tire_forces() {
        let tire_config = TireConfig::default();
        let load = 3000.0; // 3000N wheel load

        // Drive torque within traction: the tire transmits the request
        let driving = solve_wheel_forces(
            20.0,
            0.0,
            0.0,
            0.0,
            -1.35,
            300.0,
            0.0,
            0.33,
            load,
            1.0,
            1.0,
            0.0,
            &tire_config,
            true,
            TractionControl::Low,
        );
        assert!(
            (driving.fx - 300.0 / 0.33).abs() < 1.0,
            "stable-region tire must transmit the requested force, got {}",
            driving.fx
        );
        assert!(driving.slip_ratio > 0.0);
        assert!(
            driving.fy.abs() < 1.0,
            "no lateral force when tracking straight"
        );

        // Pure cornering: slip angle produces restoring lateral force
        let cornering = solve_wheel_forces(
            20.0,
            2.0,
            0.0,
            0.0,
            1.35,
            0.0,
            0.0,
            0.33,
            load,
            1.0,
            1.0,
            0.0,
            &tire_config,
            true,
            TractionControl::Low,
        );
        assert!(
            cornering.fx.abs() < 1.0,
            "no longitudinal force when coasting"
        );
        assert!(
            cornering.fy < 0.0,
            "positive slip angle must produce restoring (negative) lateral force"
        );
    }

    #[test]
    fn test_ackermann_steering() {
        let wheelbase = 2.7;
        let track_width = 1.6;

        // Positive steering is a LEFT turn (+y is left): the left wheel is
        // inner and turns further.
        let (left, right) = calculate_ackermann_steering(0.3, wheelbase, track_width);
        assert!(left > 0.0 && right > 0.0, "Both wheels should turn left");
        assert!(left > right, "Inner wheel (left) should turn more");

        // And a right turn mirrors it.
        let (left_r, right_r) = calculate_ackermann_steering(-0.3, wheelbase, track_width);
        assert!(
            left_r < 0.0 && right_r < 0.0,
            "Both wheels should turn right"
        );
        assert!(right_r < left_r, "Inner wheel (right) should turn more");
        assert!((left_r + right).abs() < 1e-6 && (right_r + left).abs() < 1e-6);

        // Test straight
        let (left, right) = calculate_ackermann_steering(0.0, wheelbase, track_width);
        assert!(
            left.abs() < 0.001 && right.abs() < 0.001,
            "No steering angle"
        );
    }

    #[test]
    fn test_3d_position_and_orientation() {
        let mut state = create_test_car_state();
        let config = create_test_config();
        let track = create_test_track();

        let input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        // Run several ticks
        for _ in 0..100 {
            update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
        }

        // Car should have moved and adopted track elevation
        assert!(
            state.pos_x != 0.0 || state.pos_y != 0.0,
            "Car should have moved"
        );
    }

    #[test]
    fn test_airborne_gravity_and_landing() {
        let mut state = create_test_car_state();
        let config = create_test_config();
        let track = TrackConfig {
            id: Uuid::new_v4(),
            name: "Flat Test Track".to_string(),
            centerline: vec![TrackPoint {
                x: 0.0,
                y: 0.0,
                z: 0.0,
                distance_from_start_m: 0.0,
                width_left_m: 20.0,
                width_right_m: 20.0,
                banking_rad: 0.0,
                camber_rad: 0.0,
                slope_rad: 0.0,
                heading_rad: 0.0,
                surface_type: SurfaceType::Asphalt,
                grip_modifier: 1.0,
            }],
            width_m: 40.0,
            source_path: None,
            content_crc: 0,
            start_positions: Vec::new(),
            track_surface: TrackSurface::default(),
            pit_lane: None,
            raceline: Vec::new(),
            raceline_distances: Vec::new(),
            drs_zones: Vec::new(),
            checkpoints: Vec::new(),
            sectors: Vec::new(),
            metadata: TrackMetadata::default(),
            ground: None,
            curbs: None,
            walls: None,
            road_state: None,
            road_mesh: None,
            road_profile: false,
        };

        state.pos_x = 0.0;
        state.pos_y = 0.0;
        state.pos_z = 1.0;
        state.vel_z = 0.0;

        let input = PlayerInputData {
            throttle: 0.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        let dt = 1.0 / 240.0;

        update_car_3d(&mut state, &config, &input, &track, dt);

        assert!(
            state.is_airborne,
            "Car should be airborne when above track surface"
        );
        assert!(state.vel_z < 0.0, "Gravity should accelerate car downward");
        assert_eq!(
            state.weight_front_left_n, 0.0,
            "Airborne car should have no tire load"
        );

        for _ in 0..400 {
            update_car_3d(&mut state, &config, &input, &track, dt);
        }

        assert!(!state.is_airborne, "Car should land back on track surface");
        assert!(
            state.pos_z.abs() < 0.2,
            "Car should settle near track elevation"
        );
        assert_eq!(
            state.vel_z, 0.0,
            "Vertical velocity should reset on landing"
        );
    }

    /// The track's road, curb bands, tarmac run-off and `grass_m` of grass
    /// past them, lofted into a road mesh from the centerline formula
    /// itself (one quad per centerline segment and band), so the mesh
    /// backend runs on the same synthetic tracks the centerline tests use
    /// and the two can be held to the same answers.
    fn mesh_from_centerline(track: &TrackConfig, grass_m: f32) -> RoadMesh {
        use crate::road_mesh::*;
        let surface = |key: &str, contact: u8, valid: bool| RoadSurface {
            key: key.to_string(),
            contact,
            friction: 1.0,
            valid_track: valid,
            pit_lane: false,
        };
        let mut file = RoadMeshFile {
            version: ROAD_MESH_VERSION,
            vertices: Vec::new(),
            triangles: Vec::new(),
            triangle_surface: Vec::new(),
            surfaces: vec![
                surface("road", CONTACT_ROAD, true),
                surface("curb", CONTACT_CURB, true),
                surface("runoff_asphalt", CONTACT_RUNOFF, false),
                surface("off_grass", CONTACT_OFF, false),
                surface("off_gravel", CONTACT_OFF, false),
            ],
            source: "mesh_from_centerline".to_string(),
        };
        // Right-positive laterals, like `surface_elevation`.
        let corner = |p: &TrackPoint, lat: f32| {
            let (sin_h, cos_h) = p.heading_rad.sin_cos();
            let x = p.x + lat * sin_h;
            let y = p.y - lat * cos_h;
            [x, y, surface_elevation(track, p, lat, x, y)]
        };
        for pair in track.centerline.windows(2) {
            let (a, b) = (&pair[0], &pair[1]);
            let mut bands: Vec<(f32, f32, u16)> = vec![(-a.width_left_m, a.width_right_m, 0)];
            for sign in [1.0f32, -1.0] {
                let half = if sign > 0.0 {
                    a.width_right_m
                } else {
                    a.width_left_m
                };
                let station = a.distance_from_start_m;
                let (curb, runoff) = track.curbs.as_ref().map_or((0.0, 0.0), |c| {
                    (c.width_at(station, sign), c.runoff_at(station, sign))
                });
                let mut reach = half;
                if curb > 0.0 {
                    bands.push((sign * reach, sign * (reach + curb), 1));
                    reach += curb;
                }
                if half + runoff > reach {
                    bands.push((sign * reach, sign * (half + runoff), 2));
                    reach = half + runoff;
                }
                if grass_m > 0.0 {
                    bands.push((sign * reach, sign * (reach + grass_m), 3));
                }
                // The gravel trap laid over the grass, after it.
                if let Some(c) = track.curbs.as_ref() {
                    let band = if sign > 0.0 {
                        &c.gravel_right_cm
                    } else {
                        &c.gravel_left_cm
                    };
                    if let Some([inner, outer]) = band
                        .get((station / c.step_m).round() as usize % band.len().max(1))
                        .copied()
                        .filter(|[i, o]| o > i)
                    {
                        let (inner, outer) = (inner as f32 * 0.01, outer as f32 * 0.01);
                        bands.push((sign * (half + inner), sign * (half + outer), 4));
                    }
                }
            }
            for (l0, l1, s) in bands {
                let base = file.vertices.len() as u32;
                file.vertices
                    .extend([corner(a, l0), corner(a, l1), corner(b, l1), corner(b, l0)]);
                file.triangles.push([base, base + 1, base + 2]);
                file.triangles.push([base, base + 2, base + 3]);
                file.triangle_surface.extend([s, s]);
            }
        }
        RoadMesh::from_file(file).expect("a mesh from the centerline is valid")
    }

    /// The track as it is, and the track driving on a mesh of itself.
    fn on_both_backends(track: TrackConfig, grass_m: f32, body: impl Fn(&TrackConfig)) {
        body(&track);
        let mut meshed = track;
        meshed.road_mesh = Some(std::sync::Arc::new(mesh_from_centerline(&meshed, grass_m)));
        body(&meshed);
    }

    /// On a mesh of the centerline formula the mesh backend reads the same
    /// height, slope and banking as the centerline backend, and says so
    /// through the mesh field.
    #[test]
    fn mesh_backend_agrees_with_the_centerline_on_a_banked_grade() {
        let track = graded_straight(0.03, 0.2);
        let mut meshed = track.clone();
        meshed.road_mesh = Some(std::sync::Arc::new(mesh_from_centerline(&track, 0.0)));
        for (x, y) in [(100.0, 0.0), (1234.5, 3.0), (2000.25, -7.5)] {
            let line = query_track_surface(&track, x, y, None, 0.0).unwrap();
            // Asked from the road's own height, as a wheel would.
            let mesh = query_track_surface(&meshed, x, y, None, line.elevation).unwrap();
            assert!(line.mesh.is_none());
            assert!(mesh.mesh.is_some(), "no triangle under ({x}, {y})");
            assert!(
                (line.elevation - mesh.elevation).abs() < 2e-3,
                "({x}, {y}): centerline {} vs mesh {}",
                line.elevation,
                mesh.elevation
            );
            assert!(
                (line.slope_rad - mesh.slope_rad).abs() < 1e-3,
                "slope {} vs {}",
                line.slope_rad,
                mesh.slope_rad
            );
            assert!(
                (line.banking_rad - mesh.banking_rad).abs() < 1e-3,
                "banking {} vs {}",
                line.banking_rad,
                mesh.banking_rad
            );
            assert_eq!(line.nearest_point, mesh.nearest_point);
            assert_eq!(line.heading_rad, mesh.heading_rad);
        }
    }

    /// Where the mesh has nothing under the point — past its last band, a
    /// hole — the centerline sample stands, exactly as without a mesh.
    #[test]
    fn mesh_backend_falls_back_to_the_centerline_off_the_mesh() {
        let track = straight_track_with_right_curb(1.5);
        let mut meshed = track.clone();
        // No grass band: the mesh ends at the curb's outer edge.
        meshed.road_mesh = Some(std::sync::Arc::new(mesh_from_centerline(&track, 0.0)));
        let on = context_at(&meshed, -11.0);
        assert_eq!(on.surface_type, SurfaceType::Curb);
        let off = context_at(&meshed, -13.0);
        let line = context_at(&track, -13.0);
        assert_eq!(off.surface_type, SurfaceType::Grass);
        assert!(!off.is_on_track);
        assert_eq!(off.elevation, line.elevation);
        assert_eq!(off.grip_modifier, line.grip_modifier);
    }

    /// Two levels of road: the wheel's own height picks the one it is on,
    /// and a car being seated from the centerline lands on the upper one
    /// where the centerline runs over the bridge.
    #[test]
    fn mesh_backend_picks_the_level_under_the_wheel() {
        let mut track = create_straight_test_track();
        for p in &mut track.centerline {
            p.z = 12.0;
        }
        let deck = mesh_from_centerline(&track, 0.0);
        // The same road 12 m lower, as a second level under it.
        let mut lower = track.clone();
        for p in &mut lower.centerline {
            p.z = 0.0;
        }
        let mut file = crate::road_mesh::RoadMeshFile {
            version: crate::road_mesh::ROAD_MESH_VERSION,
            vertices: Vec::new(),
            triangles: Vec::new(),
            triangle_surface: Vec::new(),
            surfaces: deck.surfaces().to_vec(),
            source: "two levels".to_string(),
        };
        let lower_mesh = mesh_from_centerline(&lower, 0.0);
        for level in [&deck, &lower_mesh] {
            for t in 0..level.triangle_count() as u32 {
                let base = file.vertices.len() as u32;
                for v in level.triangle(t) {
                    file.vertices.push(v);
                }
                file.triangles.push([base, base + 1, base + 2]);
                file.triangle_surface.push(0);
            }
        }
        let mesh = std::sync::Arc::new(crate::road_mesh::RoadMesh::from_file(file).unwrap());
        track.road_mesh = Some(mesh.clone());

        let mut state = create_test_car_state();
        state.pos_x = 100.0;
        state.pos_z = 12.0;
        assert!((get_track_context(&state, &track).elevation - 12.0).abs() < 1e-3);
        state.pos_z = 0.0;
        assert!((get_track_context(&state, &track).elevation - 0.0).abs() < 1e-3);

        // Seating looks a few metres up from the centerline's own height:
        // the deck is where the centerline runs.
        assert!((seat_height(&track, 100.0, 0.0, 12.0) - 12.0).abs() < 1e-3);
        // From the lower road's height it finds the lower road, never the
        // deck twelve metres up.
        assert!((seat_height_on(&mesh, 100.0, 0.0, 0.0) - 0.0).abs() < 1e-3);
    }

    /// An imported mesh's surface table maps onto the sim's classes: a
    /// pit lane is asphalt off the track, a curb outside the limits drives
    /// as run-off, and a surface's friction scales the class's grip.
    #[test]
    fn mesh_surfaces_map_onto_contact_classes() {
        use crate::road_mesh::*;
        let surface = |contact: u8, valid: bool| RoadSurface {
            key: String::new(),
            contact,
            friction: 1.0,
            valid_track: valid,
            pit_lane: contact == CONTACT_PIT_LANE,
        };
        assert_eq!(
            RoadContact::from_surface(&surface(CONTACT_ROAD, true)),
            RoadContact::Road
        );
        assert_eq!(
            RoadContact::from_surface(&surface(CONTACT_ROAD, false)),
            RoadContact::Runoff
        );
        assert_eq!(
            RoadContact::from_surface(&surface(CONTACT_CURB, true)),
            RoadContact::Curb
        );
        assert_eq!(
            RoadContact::from_surface(&surface(CONTACT_CURB, false)),
            RoadContact::Runoff
        );
        assert_eq!(
            RoadContact::from_surface(&surface(CONTACT_OFF, false)),
            RoadContact::Off
        );
        let pit = RoadContact::from_surface(&surface(CONTACT_PIT_LANE, false));
        assert_eq!(pit, RoadContact::PitLane);
        let flagged = RoadSurface {
            pit_lane: true,
            ..surface(CONTACT_ROAD, false)
        };
        assert_eq!(
            RoadContact::from_surface(&flagged),
            RoadContact::PitLane,
            "the flag wins over the class"
        );
        assert!(!pit.off_track(), "a lap with a stop in it counts");
        assert_eq!(pit.feedback(), ContactSurface::Road);

        let track = create_straight_test_track();
        let mut meshed = track.clone();
        let mut file = {
            let m = mesh_from_centerline(&track, 0.0);
            RoadMeshFile {
                version: ROAD_MESH_VERSION,
                vertices: (0..m.triangle_count() as u32)
                    .flat_map(|t| m.triangle(t))
                    .collect(),
                triangles: (0..m.triangle_count() as u32)
                    .map(|t| [t * 3, t * 3 + 1, t * 3 + 2])
                    .collect(),
                triangle_surface: vec![0; m.triangle_count()],
                surfaces: vec![surface(CONTACT_ROAD, true)],
                source: String::new(),
            }
        };
        file.surfaces[0].friction = 0.5;
        meshed.road_mesh = Some(std::sync::Arc::new(RoadMesh::from_file(file).unwrap()));
        let plain = context_at(&track, 0.0);
        let scaled = context_at(&meshed, 0.0);
        assert!((scaled.grip_modifier - plain.grip_modifier * 0.5).abs() < 1e-6);
    }

    /// The straight test track driving on a road mesh that is flat at z = 0
    /// except for a square pad `height_m` high and 0.6 m across under the
    /// point `(pad_x, pad_y)`: a bump under one wheel.
    fn flat_road_with_pad(pad_x: f32, pad_y: f32, height_m: f32) -> TrackConfig {
        use crate::road_mesh::*;
        let mut track = create_straight_test_track();
        let mut file = RoadMeshFile {
            version: ROAD_MESH_VERSION,
            vertices: Vec::new(),
            triangles: Vec::new(),
            triangle_surface: Vec::new(),
            surfaces: vec![RoadSurface {
                key: "road".to_string(),
                contact: CONTACT_ROAD,
                friction: 1.0,
                valid_track: true,
                pit_lane: false,
            }],
            source: "flat_road_with_pad".to_string(),
        };
        let mut quad = |x0: f32, y0: f32, x1: f32, y1: f32, z: f32| {
            let base = file.vertices.len() as u32;
            file.vertices
                .extend([[x0, y0, z], [x1, y0, z], [x1, y1, z], [x0, y1, z]]);
            file.triangles.push([base, base + 1, base + 2]);
            file.triangles.push([base, base + 2, base + 3]);
            file.triangle_surface.extend([0, 0]);
        };
        quad(0.0, -10.0, 1996.0, 10.0, 0.0);
        quad(pad_x - 0.3, pad_y - 0.3, pad_x + 0.3, pad_y + 0.3, height_m);
        track.road_mesh = Some(std::sync::Arc::new(RoadMesh::from_file(file).unwrap()));
        track
    }

    /// A car parked at x = 100 with a pad of `height_m` under its right
    /// front tyre, after a second to settle.
    fn settled_on_a_pad(config: &CarConfig, height_m: f32) -> CarState {
        let (front_axle_x, _) = axle_positions(config);
        let track = flat_road_with_pad(
            100.0 + front_axle_x,
            -config.track_width_front_m / 2.0,
            height_m,
        );
        let mut state = create_test_car_state();
        state.pos_x = 100.0;
        let input = PlayerInputData::default();
        for _ in 0..240 {
            update_car_3d(&mut state, config, &input, &track, 1.0 / 240.0);
        }
        state
    }

    #[test]
    fn contact_plane_fits_a_plane_exactly_and_twists_over_one_raised_patch() {
        // Four patches on a plane: the plane back, whatever the weights.
        let (a, b, z0) = (0.03f32, -0.05f32, 1.2f32);
        let at = |x: f32, y: f32, w: f32| (x, y, z0 + a * x + b * y, w);
        let plane = fit_contact_plane(&[
            at(1.6, 0.8, 90_000.0),
            at(1.6, -0.8, 90_000.0),
            at(-1.2, 0.78, 110_000.0),
            at(-1.2, -0.78, 110_000.0),
        ]);
        assert!((plane.z0 - z0).abs() < 1e-5, "{plane:?}");
        assert!((plane.a - a).abs() < 1e-5, "{plane:?}");
        assert!((plane.b - b).abs() < 1e-5, "{plane:?}");

        // One patch 4 cm up on a symmetric layout with equal springs: the
        // body rises a quarter of it, pitches and rolls toward it, and the
        // residual is a twist of ±1 cm, the raised patch and its diagonal
        // up, the other two down.
        let pts = [
            (1.5, 0.8, 0.0, 1.0),
            (1.5, -0.8, 0.04, 1.0),
            (-1.5, 0.8, 0.0, 1.0),
            (-1.5, -0.8, 0.0, 1.0),
        ];
        let plane = fit_contact_plane(&pts);
        assert!((plane.z0 - 0.01).abs() < 1e-6, "{plane:?}");
        assert!(plane.a > 0.0 && plane.b < 0.0, "{plane:?}");
        let residual = pts.map(|(x, y, z, _)| z - plane.z_at(x, y));
        for (r, want) in residual.iter().zip([-0.01f32, 0.01, 0.01, -0.01]) {
            assert!((r - want).abs() < 1e-6, "residual {residual:?}");
        }
    }

    /// A bump under one tyre compresses that corner and its diagonal: the
    /// body is a rigid plane on four springs, twisted over the bump. On
    /// the old model (body on the road's plane at the centre) the other
    /// three wheels never knew.
    #[test]
    fn a_bump_under_one_wheel_twists_the_body_onto_its_diagonal() {
        let config = create_test_config();
        let flat = settled_on_a_pad(&config, 0.0);
        let bumped = settled_on_a_pad(&config, 0.03);
        let (f, b) = (&flat.suspension, &bumped.suspension);
        assert!(
            b.front_right_travel_m > b.front_left_travel_m + 1e-3,
            "front right {:.4} vs front left {:.4}",
            b.front_right_travel_m,
            b.front_left_travel_m
        );
        assert!(
            b.rear_left_travel_m > b.rear_right_travel_m + 1e-3,
            "the diagonal rear left {:.4} vs rear right {:.4}",
            b.rear_left_travel_m,
            b.rear_right_travel_m
        );
        assert!(
            (f.front_left_travel_m - f.front_right_travel_m).abs() < 1e-4,
            "flat road, even front: {:.4} vs {:.4}",
            f.front_left_travel_m,
            f.front_right_travel_m
        );
        // The body rose off the flat road, and leans off the bump: nose up,
        // right side up (roll positive = left side down).
        assert!(
            bumped.pos_z > 0.003 && bumped.pos_z < 0.015,
            "z {}",
            bumped.pos_z
        );
        assert!(bumped.pitch_rad > 0.0, "pitch {}", bumped.pitch_rad);
        assert!(bumped.roll_rad > 0.0, "roll {}", bumped.roll_rad);
        assert_eq!(flat.pitch_rad, 0.0);
        assert_eq!(flat.roll_rad, 0.0);
    }

    /// The more compressed wheel of the bump's axle carries more load, and
    /// an anti-roll bar, twisted by the difference, loads it further still
    /// without adding load to the axle.
    #[test]
    fn test_anti_roll_bar_loads_the_more_compressed_wheel() {
        let mut config_no_arb = create_test_config();
        config_no_arb.suspension.anti_roll_bar_front = 0.0;
        config_no_arb.suspension.anti_roll_bar_rear = 0.0;
        let mut config_with_arb = config_no_arb.clone();
        config_with_arb.suspension.anti_roll_bar_front = 20000.0;

        let no_arb = settled_on_a_pad(&config_no_arb, 0.03);
        let with_arb = settled_on_a_pad(&config_with_arb, 0.03);

        // Right minus left: positive when the bumped (right) wheel is loaded.
        let split_no_arb = no_arb.weight_front_right_n - no_arb.weight_front_left_n;
        let split_with_arb = with_arb.weight_front_right_n - with_arb.weight_front_left_n;
        assert!(
            split_no_arb > 0.0,
            "the wheel on the bump should carry more load: split {split_no_arb:.0} N"
        );
        assert!(
            split_with_arb > split_no_arb,
            "the bar should load the compressed wheel further: {split_with_arb:.0} N with, \
             {split_no_arb:.0} N without"
        );
        let axle = |s: &CarState| s.weight_front_left_n + s.weight_front_right_n;
        assert!(
            (axle(&with_arb) - axle(&no_arb)).abs() < 1.0,
            "the bar moves load across the axle, it does not add any"
        );
    }

    /// Driven across a grade rather than up it, the car rolls with the
    /// ground and does not pitch: the attitude is the contact plane's in
    /// the car's own frame, not the centerline's slope.
    #[test]
    fn a_car_across_a_grade_rolls_rather_than_pitches() {
        let track = graded_straight(0.05, 0.0);
        let config = create_test_config();
        let mut state = create_test_car_state();
        state.pos_x = 100.0;
        state.pos_z = 5.0;
        state.yaw_rad = std::f32::consts::FRAC_PI_2; // facing +y, left is -x
        let input = PlayerInputData::default();
        for _ in 0..10 {
            update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
        }
        assert!(state.pitch_rad.abs() < 1e-3, "pitch {}", state.pitch_rad);
        // The ground rises along +x, which is the car's right: right side
        // up is positive roll.
        assert!(
            (state.roll_rad - 0.05f32.atan()).abs() < 1e-3,
            "roll {}",
            state.roll_rad
        );
    }

    /// Each tyre has the grip of its own patch: braking hard with the right
    /// wheels on the grass and the left ones on the road, the left side
    /// brakes harder and the nose is pulled left, toward the grip.
    #[test]
    fn braking_with_two_wheels_on_the_grass_pulls_toward_the_road() {
        let config = create_test_config();
        let input = PlayerInputData {
            brake: 1.0,
            ..Default::default()
        };
        let run = |y: f32| {
            let track = create_straight_test_track();
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.pos_y = y;
            state.vel_x = 40.0;
            state.speed_mps = 40.0;
            state.gear = 4;
            state.abs = Some(true);
            for _ in 0..24 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            }
            state
        };
        let on_road = run(0.0);
        let straddling = run(-10.0); // road edge at -10: right wheels off
        assert!(
            on_road.angular_vel_yaw.abs() < 1e-3,
            "on the road it brakes straight: yaw rate {}",
            on_road.angular_vel_yaw
        );
        assert!(
            straddling.angular_vel_yaw > 0.01,
            "straddling the edge it should turn toward the road (left): yaw rate {}",
            straddling.angular_vel_yaw
        );
        assert!(
            straddling.speed_mps > on_road.speed_mps,
            "half the tyres on the grass brake less: {} vs {}",
            straddling.speed_mps,
            on_road.speed_mps
        );
    }

    /// Coasting with the right wheels on the grass, the grass drags that
    /// side back and the nose is pulled right, into it.
    #[test]
    fn coasting_with_two_wheels_on_the_grass_pulls_toward_the_grass() {
        let config = create_test_config();
        let input = PlayerInputData::default();
        let run = |y: f32| {
            let track = create_straight_test_track();
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.pos_y = y;
            state.vel_x = 40.0;
            state.speed_mps = 40.0;
            state.gear = 0;
            for _ in 0..24 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            }
            state
        };
        let on_road = run(0.0);
        let straddling = run(-10.0); // road edge at -10: right wheels off
        assert!(
            on_road.angular_vel_yaw.abs() < 1e-3,
            "on the road it rolls straight: yaw rate {}",
            on_road.angular_vel_yaw
        );
        assert!(
            straddling.angular_vel_yaw < -1e-3,
            "straddling the edge it should turn toward the grass (right): yaw rate {}",
            straddling.angular_vel_yaw
        );
        assert!(straddling.speed_mps < on_road.speed_mps);
    }

    /// A gravel trap is its own ground on both backends: off the track,
    /// less grip than the grass beside it, and it bogs a car down far
    /// harder than the grass does.
    #[test]
    fn a_gravel_trap_bogs_a_car_down_harder_than_grass() {
        // Road edge at -10 (right); gravel from 2 m to 30 m past it.
        on_both_backends(straight_track_with_right_gravel(2.0, 30.0), 60.0, |track| {
            let grass = context_at(track, -11.0);
            let gravel = context_at(track, -20.0);
            assert!(!grass.is_on_track && !gravel.is_on_track);
            assert_eq!(grass.surface_type, SurfaceType::Grass);
            assert_eq!(gravel.surface_type, SurfaceType::Gravel);
            assert!(
                (grass.grip_modifier - track.track_surface.off_track_grip).abs() < 1e-6,
                "the grass keeps the track's figure: {}",
                grass.grip_modifier
            );
            assert!(
                (gravel.grip_modifier - grass.grip_modifier * OffGround::Gravel.grip_factor())
                    .abs()
                    < 1e-6
            );
            let past = context_at(track, -45.0);
            assert_eq!(past.surface_type, SurfaceType::Grass, "past the trap");

            let config = create_test_config();
            let coast = |y: f32| {
                let mut state = create_test_car_state();
                state.pos_x = 100.0;
                state.pos_y = y;
                state.vel_x = 30.0;
                state.speed_mps = 30.0;
                state.gear = 0;
                for _ in 0..crate::game_session::DEFAULT_TICK_RATE_HZ as usize {
                    update_car_3d(
                        &mut state,
                        &config,
                        &PlayerInputData::default(),
                        track,
                        1.0 / crate::game_session::DEFAULT_TICK_RATE_HZ as f32,
                    );
                }
                state.speed_mps
            };
            let on_grass = coast(-55.0);
            let in_gravel = coast(-20.0);
            assert!(
                30.0 - in_gravel > 3.0 * (30.0 - on_grass),
                "a second coasting from 30 m/s: grass {on_grass}, gravel {in_gravel}"
            );
            assert!(in_gravel > 15.0, "but it is not a wall: {in_gravel}");
        });
    }

    /// A trap ploughs harder the faster a tyre meets it, from a standing
    /// figure a car can drive out against; grass is the track's figure at
    /// any speed, and unknown ground is grass.
    #[test]
    fn trap_drag_grows_with_speed_and_grass_keeps_its_figure() {
        for g in [OffGround::Gravel, OffGround::Sand, OffGround::Desert] {
            let slow = g.rolling_resistance(0.06, 0.0);
            let fast = g.rolling_resistance(0.06, 60.0);
            assert!(slow < 0.15 && fast > slow, "{g:?}: {slow} .. {fast}");
            assert!(fast > 0.06, "{g:?} drags more than grass at speed");
        }
        assert!(
            OffGround::Sand.rolling_resistance(0.06, 30.0)
                > OffGround::Gravel.rolling_resistance(0.06, 30.0)
        );
        assert_eq!(OffGround::Grass.rolling_resistance(0.06, 50.0), 0.06);
        assert_eq!(OffGround::Grass.grip_factor(), 1.0);
        assert_eq!(OffGround::from_surface_key("off_gravel"), OffGround::Gravel);
        assert_eq!(OffGround::from_surface_key("off_sand"), OffGround::Sand);
        assert_eq!(OffGround::from_surface_key("off_desert"), OffGround::Desert);
        for key in ["off_grass", "off_astroturf", "road", "gravel", "ac_dirt"] {
            assert_eq!(OffGround::from_surface_key(key), OffGround::Grass, "{key}");
        }
    }

    /// A desert circuit's ground past the bands (`CurbBands::ground`) is
    /// the desert floor, on the centerline backend and wherever the mesh
    /// has nothing.
    #[test]
    fn a_desert_circuits_ground_is_its_floor() {
        let mut track = straight_track_with_right_curb(0.0);
        if let Some(b) = track.curbs.as_mut() {
            b.ground = "desert".to_string();
        }
        let off = context_at(&track, -20.0);
        assert_eq!(off.surface_type, SurfaceType::Sand);
        assert!(
            (off.grip_modifier
                - track.track_surface.off_track_grip * OffGround::Desert.grip_factor())
            .abs()
                < 1e-6
        );
        assert_eq!(context_at(&track, -5.0).surface_type, SurfaceType::Asphalt);
    }

    /// The grass's grip varies over the ground within its bounds, the same
    /// every time it is asked, and averages out at the track's figure.
    #[test]
    fn grass_grip_comes_in_patches() {
        let mut sum = 0.0f64;
        let (mut lo, mut hi) = (f32::INFINITY, f32::NEG_INFINITY);
        let n = 200;
        for i in 0..n {
            for j in 0..n {
                let (x, y) = (i as f32 * 0.7 - 70.0, j as f32 * 0.7 - 70.0);
                let g = grass_grip_patch(x, y);
                assert_eq!(g, grass_grip_patch(x, y));
                lo = lo.min(g);
                hi = hi.max(g);
                sum += g as f64;
            }
        }
        let mean = sum / (n * n) as f64;
        assert!(lo >= 1.0 - GRASS_GRIP_VARIATION - 1e-6, "low {lo}");
        assert!(hi <= 1.0 + GRASS_GRIP_VARIATION + 1e-6, "high {hi}");
        assert!(hi - lo > GRASS_GRIP_VARIATION, "barely varies: {lo}..{hi}");
        assert!((mean - 1.0).abs() < 0.03, "mean {mean}");
        // Smooth: a few centimetres apart is nearly the same grass.
        assert!((grass_grip_patch(3.0, 4.0) - grass_grip_patch(3.02, 4.0)).abs() < 0.01);
    }

    #[test]
    fn test_fuel_consumption() {
        let mut state = create_test_car_state();
        state.fuel_liters = 100.0;
        let config = create_test_config();
        let track = create_test_track();

        let input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        let initial_fuel = state.fuel_liters;
        update_car_3d(&mut state, &config, &input, &track, 1.0);

        assert!(state.fuel_liters < initial_fuel, "Fuel should be consumed");
        assert!(
            state.fuel_consumption_lps > 0.0,
            "Fuel consumption rate should be positive"
        );
    }

    /// A second flat out in fourth from 20 m/s, well short of the limiter:
    /// where the car got to.
    fn pull_away_with(fuel_liters: f32) -> CarState {
        let config = create_test_config();
        let track = create_straight_test_track();
        let mut state = create_test_car_state();
        state.fuel_liters = fuel_liters;
        state.vel_x = 20.0;
        state.speed_mps = 20.0;
        state.gear = 4;
        let input = PlayerInputData {
            throttle: 1.0,
            ..Default::default()
        };
        for _ in 0..240 {
            update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
        }
        state
    }

    #[test]
    fn a_full_tank_weighs_on_the_car() {
        let config = create_test_config();
        let full = pull_away_with(config.fuel.capacity_liters);
        let light = pull_away_with(2.0);
        assert!(
            light.speed_mps > full.speed_mps + 0.2,
            "2 L of fuel pulls away harder than a full tank: {:.2} vs {:.2} m/s",
            light.speed_mps,
            full.speed_mps
        );
        // The static loads carry the fuel's weight.
        let (mass, share) = config.laden(config.fuel.capacity_liters);
        assert!((mass - config.mass_kg - 74.5).abs() < 0.01, "{mass}");
        assert!((share - config.weight_distribution_front).abs() < 1e-5);
        let loads = full.weight_front_left_n
            + full.weight_front_right_n
            + full.weight_rear_left_n
            + full.weight_rear_right_n;
        assert!(loads > config.mass_kg * GRAVITY, "{loads} N on the wheels");
    }

    #[test]
    fn a_dry_tank_stops_the_engine() {
        let dry = pull_away_with(0.0);
        assert!(
            dry.speed_mps < 20.0,
            "no fuel, no drive: {:.2} m/s after a second flat out",
            dry.speed_mps
        );
        assert_eq!(dry.fuel_liters, 0.0);
        assert_eq!(dry.fuel_consumption_lps, 0.0);
    }

    #[test]
    fn the_engine_burns_by_the_power_it_makes() {
        let config = create_test_config();
        let track = create_straight_test_track();
        let run = |throttle: f32| {
            let mut state = create_test_car_state();
            state.vel_x = 40.0;
            state.speed_mps = 40.0;
            state.gear = 4;
            let input = PlayerInputData {
                throttle,
                ..Default::default()
            };
            for _ in 0..24 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            }
            state
        };
        let lift = run(0.0);
        assert!(
            (lift.fuel_consumption_lps - config.fuel.idle_consumption_lps).abs() < 1e-9,
            "a lift burns idle only: {}",
            lift.fuel_consumption_lps
        );
        let flat = run(1.0);
        let power =
            engine_curve_torque_nm(&config, flat.engine_rpm) * flat.engine_rpm * (2.0 * PI / 60.0);
        let expected = config.fuel.idle_consumption_lps + config.fuel.burn_lps(power);
        assert!(
            (flat.fuel_consumption_lps - expected).abs() < expected * 0.02,
            "flat out burns {:.4} L/s, the curve's power says {expected:.4}",
            flat.fuel_consumption_lps
        );
        // A 300 kW engine at 30% burns about 0.03 L/s: a racing car's rate.
        assert!((0.005..0.08).contains(&flat.fuel_consumption_lps));
    }

    #[test]
    fn the_old_consumption_rule_stays_for_a_file_that_names_it() {
        let mut config = create_test_config();
        config.fuel.load_consumption_scale = Some(0.003);
        let track = create_straight_test_track();
        let mut state = create_test_car_state();
        state.vel_x = 40.0;
        state.speed_mps = 40.0;
        state.gear = 4;
        let input = PlayerInputData {
            throttle: 1.0,
            ..Default::default()
        };
        update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
        let expected =
            config.fuel.idle_consumption_lps + state.engine_rpm / config.max_engine_rpm * 0.003;
        assert!((state.fuel_consumption_lps - expected).abs() < 1e-7);
    }

    #[test]
    fn a_tank_behind_the_axle_moves_the_balance_as_it_drains() {
        let mut config = create_test_config();
        config.fuel.tank_front_share = Some(0.2);
        let (_, full) = config.laden(config.fuel.capacity_liters);
        let (_, empty) = config.laden(0.0);
        assert!(full < empty, "a rear tank puts weight on the rear");
        assert_eq!(empty, config.weight_distribution_front);
    }

    #[test]
    fn test_damage_system() {
        let config = create_test_config();
        let grid_slot1 = GridSlot {
            position: 1,
            x: 0.0,
            y: 0.0,
            z: 0.0,
            yaw_rad: 0.0,
        };
        // First-contact geometry: barely overlapping along the approach
        // axis, as produced by incremental per-tick motion (a deep instant
        // overlap would make the minimum-translation axis lateral, where
        // the closing speed is zero).
        let grid_slot2 = GridSlot {
            position: 2,
            x: config.length_m - 0.1,
            y: 0.0,
            z: 0.0,
            yaw_rad: 0.0,
        };

        let mut states = vec![
            CarState::new(Uuid::new_v4(), config.id, &grid_slot1),
            CarState::new(Uuid::new_v4(), config.id, &grid_slot2),
        ];
        states[0].speed_mps = 30.0;
        states[0].vel_x = 30.0;
        states[1].speed_mps = 30.0;
        states[1].vel_x = -30.0;

        let mut configs = HashMap::new();
        configs.insert(config.id, config.clone());

        check_obb_collisions_3d(&mut states, &configs);

        // Check that damage was applied
        let total_damage_0 = states[0].damage.front_damage_percent
            + states[0].damage.rear_damage_percent
            + states[0].damage.left_damage_percent
            + states[0].damage.right_damage_percent;

        assert!(total_damage_0 > 0.0, "Collision should cause damage");
    }

    /// The damage aid scales the same hit: none with it off, half reduced,
    /// and the car's partner in the crash takes its own level's share.
    #[test]
    fn the_damage_level_scales_what_a_hit_does() {
        let config = create_test_config();
        let mut configs = HashMap::new();
        configs.insert(config.id, config.clone());
        let front_after = |level: Option<DamageLevel>| {
            let slot = |position: u8, x: f32| GridSlot {
                position,
                x,
                y: 0.0,
                z: 0.0,
                yaw_rad: 0.0,
            };
            let mut states = vec![
                CarState::new(Uuid::new_v4(), config.id, &slot(1, 0.0)),
                CarState::new(Uuid::new_v4(), config.id, &slot(2, config.length_m - 0.1)),
            ];
            states[0].vel_x = 30.0;
            states[0].speed_mps = 30.0;
            states[1].vel_x = -30.0;
            states[1].speed_mps = 30.0;
            states[0].damage_level = level;
            check_obb_collisions_3d(&mut states, &configs);
            let d = &states[0].damage;
            let other = &states[1].damage;
            (
                d.front_damage_percent + d.rear_damage_percent + d.engine_damage_percent,
                other.front_damage_percent + other.rear_damage_percent,
            )
        };
        let (full, _) = front_after(None);
        let (reduced, other_reduced) = front_after(Some(DamageLevel::Reduced));
        let (off, other_off) = front_after(Some(DamageLevel::Off));
        assert!(full > 0.0);
        assert_eq!(off, 0.0, "damage off takes nothing");
        assert!((reduced - full * DamageLevel::REDUCED_SHARE).abs() < 1e-3);
        assert_eq!(
            other_off, other_reduced,
            "the other car keeps its own level"
        );
        assert!(other_off > 0.0);
    }

    /// Visual-only damage: the hit dents the body as full damage does, but
    /// the engine takes nothing, the car loses nothing it drives on, the
    /// hit sheds no debris, and a zone at 100% does not put it out.
    #[test]
    fn visual_only_damage_dents_but_costs_nothing() {
        let config = create_test_config();
        let mut configs = HashMap::new();
        configs.insert(config.id, config.clone());
        let slot = |position: u8, x: f32| GridSlot {
            position,
            x,
            y: 0.0,
            z: 0.0,
            yaw_rad: 0.0,
        };
        let crash = |level: Option<DamageLevel>| {
            let mut states = vec![
                CarState::new(Uuid::new_v4(), config.id, &slot(1, 0.0)),
                CarState::new(Uuid::new_v4(), config.id, &slot(2, config.length_m - 0.1)),
            ];
            states[0].vel_x = 30.0;
            states[0].speed_mps = 30.0;
            states[1].vel_x = -30.0;
            states[1].speed_mps = 30.0;
            states[0].damage_level = level;
            check_obb_collisions_3d(&mut states, &configs);
            states.swap_remove(0)
        };
        let full = crash(None);
        let visual = crash(Some(DamageLevel::VisualOnly));
        assert!(full.damage.front_damage_percent > 0.0);
        assert_eq!(
            visual.damage.front_damage_percent, full.damage.front_damage_percent,
            "the body is dented as under full damage"
        );
        assert_eq!(visual.damage.engine_damage_percent, 0.0);
        assert!(full.damage.engine_damage_percent > 0.0);
        assert_eq!(visual.last_hit_pct, 0.0, "no debris, no puncture");
        let felt = visual.felt_damage();
        assert_eq!(felt.front_damage_percent, 0.0);
        assert_eq!(crate::damage::engine_power_factor(&felt), 1.0);

        let mut wrecked = visual.clone();
        apply_damage_to_car(&mut wrecked, 0.0, 500.0);
        assert_eq!(wrecked.damage.front_damage_percent, 100.0);
        assert!(
            wrecked.damage.is_drivable,
            "visual damage never retires a car"
        );
        let mut full_wreck = full.clone();
        apply_damage_to_car(&mut full_wreck, 0.0, 500.0);
        assert!(!full_wreck.damage.is_drivable);
    }

    #[test]
    fn test_legacy_2d_api() {
        let mut state = create_test_car_state();
        let config = create_test_config();
        let input = PlayerInputData {
            throttle: 1.0,
            brake: 0.0,
            steering: 0.0,
            gear: None,
            clutch: None,
            drs: false,
            headlights: None,
            flash: false,
            ers_mode: None,
            ers_boost: false,
            handbrake: false,
        };

        // Test that legacy API still works
        update_car_2d(&mut state, &config, &input, 1.0 / 240.0);

        assert!(state.speed_mps > 0.0, "Legacy API should work");
    }

    /// Low traction control holds the wheel at its peak; the friction
    /// ellipse then takes the lateral force down to fit. High leaves the
    /// lateral force alone and trims the drive instead.
    #[test]
    fn high_traction_control_keeps_the_lateral_force_low_spends_it() {
        let tire = TireConfig::default();
        let load = 3000.0;
        let run = |tc: TractionControl, drive_torque: f32| {
            solve_wheel_forces(
                20.0,
                2.0,
                0.0,
                0.0,
                -1.35,
                drive_torque,
                0.0,
                0.33,
                load,
                1.0,
                1.0,
                0.0,
                &tire,
                true,
                tc,
            )
        };
        let coasting = run(TractionControl::Off, 0.0);
        let low = run(TractionControl::Low, 5000.0);
        let high = run(TractionControl::High, 5000.0);
        let d = load;

        assert!(low.tc_active && high.tc_active);
        assert!(
            (low.fy.abs() - coasting.fy.abs()) < -0.1 * d,
            "low TC takes the whole circle and the ellipse scales the lateral force: {} vs coasting {}",
            low.fy,
            coasting.fy
        );
        assert!(
            (high.fy - coasting.fy).abs() < 1.0,
            "high TC keeps the cornering force: {} vs coasting {}",
            high.fy,
            coasting.fy
        );
        assert!(
            high.fx > 0.0 && high.fx < low.fx,
            "and spends the rest on drive"
        );
        let usage = ((high.fx / d).powi(2) + (high.fy / d).powi(2)).sqrt();
        assert!(usage < 1.0, "with a margin left: usage {usage}");

        // Off, the same torque spins the wheel into the falloff.
        let off = run(TractionControl::Off, 5000.0);
        assert!(!off.tc_active);
        assert!(off.slip_ratio > tire.optimal_slip_ratio * 1.2);
    }

    /// The driver's aids override the car's file: ABS off for this player
    /// locks the wheels on a car whose file has it on, and traction control
    /// from the player wins the same way. An unset aid is the file's.
    #[test]
    fn a_drivers_aids_override_the_cars_file() {
        let track = create_straight_test_track();
        let config = create_test_config();
        assert!(config.abs_enabled && config.traction_control_enabled);

        let brake = |abs: Option<bool>| {
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.vel_x = 40.0;
            state.speed_mps = 40.0;
            state.gear = 4;
            state.abs = abs;
            let input = PlayerInputData {
                brake: 1.0,
                ..Default::default()
            };
            for _ in 0..24 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            }
            state.feedback.take(0)
        };
        assert!(brake(None).abs_active, "unset: the file's ABS");
        assert!(brake(Some(true)).abs_active);
        let locked = brake(Some(false));
        assert!(!locked.abs_active);
        assert!(
            locked.slip_ratio.iter().any(|s| *s < -1.5),
            "ABS off for this driver locks a wheel: {:?}",
            locked.slip_ratio
        );

        let launch = |tc: Option<TractionControl>| {
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.vel_x = 5.0;
            state.speed_mps = 5.0;
            state.gear = 1;
            state.traction_control = tc;
            let input = PlayerInputData {
                throttle: 1.0,
                ..Default::default()
            };
            for _ in 0..24 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            }
            state.feedback.take(0)
        };
        assert!(launch(None).tc_active, "unset: the file's traction control");
        assert!(launch(Some(TractionControl::High)).tc_active);
        assert!(!launch(Some(TractionControl::Off)).tc_active);
    }

    // --- Tyre, drivetrain and turbo keys (`[tires]`, `awd_front_share`,
    // `[differential] simulated`, `[engine.turbo]`) ---

    /// A scripted drive that uses everything the new keys touch: a launch,
    /// wheelspin through the bends with traction control off, a lift, hard
    /// braking and a weave, every state bit fingerprinted.
    fn drive_fingerprint(config: &CarConfig) -> Vec<u32> {
        let track = open_asphalt();
        let mut state = create_test_car_state();
        state.auto_gearbox = true;
        state.traction_control = Some(TractionControl::Off);
        let mut out = Vec::new();
        for tick in 0..240 * 12u32 {
            let t = tick as f32 / 240.0;
            let braking = (6.0..7.5).contains(&t);
            let input = PlayerInputData {
                throttle: if braking { 0.0 } else { 1.0 },
                brake: if braking { 1.0 } else { 0.0 },
                steering: 0.6 * (t * 0.9).sin(),
                ..Default::default()
            };
            update_car_3d(&mut state, config, &input, &track, 1.0 / 240.0);
            for v in [
                state.pos_x,
                state.pos_y,
                state.yaw_rad,
                state.vel_x,
                state.vel_y,
                state.angular_vel_yaw,
                state.engine_rpm,
                state.wheel_angular_vel[0],
                state.wheel_angular_vel[3],
                state.weight_front_left_n,
            ] {
                out.push(v.to_bits());
            }
        }
        out
    }

    fn assert_same_drive(a: &CarConfig, b: &CarConfig, what: &str) {
        let (fa, fb) = (drive_fingerprint(a), drive_fingerprint(b));
        let first = fa.iter().zip(&fb).position(|(x, y)| x != y);
        assert!(first.is_none(), "{what}: diverged at {first:?}");
    }

    #[test]
    fn default_valued_tyre_keys_simulate_to_the_bit() {
        let base = create_test_config();
        let mut explicit = base.clone();
        let tyre = &mut explicit.tire_config;
        tyre.load_sensitivity_front = 1.0;
        tyre.load_sensitivity_rear = 1.0;
        // With a linear tyre the reference load cannot matter.
        tyre.reference_load_front_n = Some(2500.0);
        tyre.reference_load_rear_n = Some(9000.0);
        tyre.longitudinal_grip_factor = 1.0;
        tyre.front_grip_scale = 1.0;
        tyre.rear_grip_scale = 1.0;
        assert_same_drive(&base, &explicit, "linear tyre, explicit keys");
    }

    #[test]
    fn a_linear_single_compound_tyre_grips_as_its_coefficient() {
        let mut config = create_test_config();
        config.tire_config.grip_coefficient = 1.37;
        for load in [0.0, 500.0, 3000.0, 12000.0] {
            assert_eq!(config.axle_tyre_mu(true, load), 1.37);
            assert_eq!(config.axle_tyre_mu(false, load), 1.37);
        }
        for ratio in [1.0, 1.8, 3.0] {
            assert_eq!(config.envelope_mu(ratio), 1.37);
        }
    }

    #[test]
    fn a_compound_may_fall_off_with_load_its_own_way() {
        let mut config = create_test_config();
        config.tire_config.load_sensitivity_front = 0.8;
        config.tire_config.load_sensitivity_rear = 0.8;
        let static_front = config.static_wheel_load_n(true);
        let plain = crate::tyre_thermal::compound(crate::tyre_thermal::MEDIUM).clone();
        // A compound that names nothing grips as the car's tyre, to the bit.
        for load in [0.3, 1.0, 2.5].map(|k| k * static_front) {
            assert_eq!(
                config.compound_tyre_mu(true, load, &plain).to_bits(),
                config.axle_tyre_mu(true, load).to_bits()
            );
        }
        // A compound less sensitive to the load keeps more of its grip
        // loaded, and one with its own reference grips its figure there.
        let mut stiff = plain.clone();
        stiff.load_sensitivity_front = Some(0.9);
        let doubled = 2.0 * static_front;
        let mu = config.tire_config.grip_coefficient;
        assert!(
            (config.compound_tyre_mu(true, doubled, &stiff) - mu * 2f32.powf(-0.1)).abs() < 1e-4
        );
        assert_eq!(
            config.compound_tyre_mu(false, doubled, &stiff).to_bits(),
            config.axle_tyre_mu(false, doubled).to_bits(),
            "the rear keeps the car's"
        );
        stiff.reference_load_front_n = Some(doubled);
        assert!((config.compound_tyre_mu(true, doubled, &stiff) - mu).abs() < 1e-5);
    }

    #[test]
    fn a_load_sensitive_tyre_grips_less_per_newton_the_harder_it_is_pressed() {
        let mut config = create_test_config();
        config.tire_config.load_sensitivity_front = 0.8;
        config.tire_config.load_sensitivity_rear = 0.8;
        let static_front = config.static_wheel_load_n(true);
        let mu = config.tire_config.grip_coefficient;
        // At the reference (the static load, by default) it is the figure
        // the file gives; twice as loaded, 2^-0.2 of it.
        assert!((config.axle_tyre_mu(true, static_front) - mu).abs() < 1e-6);
        let doubled = config.axle_tyre_mu(true, 2.0 * static_front);
        assert!((doubled - mu * 2f32.powf(-0.2)).abs() < 1e-4, "{doubled}");
        assert!(config.axle_tyre_mu(true, 0.5 * static_front) > mu);
        // The peak force still grows with load, only more slowly.
        assert!(doubled * 2.0 * static_front > mu * static_front);
        // An explicit reference moves the load it grips as the file says at.
        config.tire_config.reference_load_front_n = Some(2.0 * static_front);
        assert!((config.axle_tyre_mu(true, 2.0 * static_front) - mu).abs() < 1e-6);
        // At the limit of a corner the outside tyres carry the transfer and
        // grip less per newton than the inside ones gain, so the envelope
        // sits a little under the figure at the static load; downforce loads
        // the tyres further and it plans with less grip still.
        config.tire_config.reference_load_front_n = None;
        let at_rest = config.envelope_mu(1.0);
        assert!(at_rest < mu && at_rest > 0.95 * mu, "{at_rest}");
        assert!(config.envelope_mu(2.5) < mu * 0.9);
        // The weaker axle sets it: a rear that grips less holds the car.
        config.tire_config.rear_grip_scale = 0.9;
        let weak_rear = config.envelope_mu(1.0);
        assert!(weak_rear < 0.95 * at_rest, "{weak_rear} against {at_rest}");

        // On the road: the same car on a steady lock at the limit holds less
        // lateral g, because load transfer loads the outside tyres where
        // they grip less per newton.
        let lateral_g = |config: &CarConfig| {
            let track = open_asphalt();
            let mut state = create_test_car_state();
            state.vel_x = 30.0;
            state.speed_mps = 30.0;
            state.gear = 3;
            let mut peak: f32 = 0.0;
            for _ in 0..240 * 2 {
                let input = PlayerInputData {
                    throttle: ((30.0 - state.speed_mps) * 0.5 + 0.3).clamp(0.0, 1.0),
                    steering: 0.5,
                    ..Default::default()
                };
                update_car_3d(&mut state, config, &input, &track, 1.0 / 240.0);
                peak = peak.max(state.g_forces.lateral_g.abs());
            }
            peak
        };
        let linear = lateral_g(&create_test_config());
        let sensitive = lateral_g(&config);
        assert!(
            sensitive < linear * 0.98,
            "load-sensitive {sensitive:.3} g vs linear {linear:.3} g"
        );
    }

    #[test]
    fn a_longer_longitudinal_peak_brakes_harder_but_corners_the_same() {
        let mut tire = TireConfig::default();
        let solve = |tire: &TireConfig, brake: f32, v_lat: f32| {
            solve_wheel_forces(
                30.0,
                v_lat,
                0.0,
                0.0,
                1.35,
                0.0,
                brake,
                0.33,
                3000.0,
                1.0,
                1.0,
                0.0,
                tire,
                true,
                TractionControl::Low,
            )
        };
        let circle = solve(&tire, 20000.0, 0.0);
        let cornering_circle = solve(&tire, 0.0, 2.0);
        tire.longitudinal_grip_factor = 1.2;
        let ellipse = solve(&tire, 20000.0, 0.0);
        let cornering_ellipse = solve(&tire, 0.0, 2.0);
        assert!(circle.abs_active && ellipse.abs_active);
        assert!((circle.fx + 3000.0).abs() < 1.0, "{}", circle.fx);
        assert!((ellipse.fx + 3600.0).abs() < 1.0, "{}", ellipse.fx);
        assert_eq!(cornering_circle.fy, cornering_ellipse.fy);
    }

    #[test]
    fn per_axle_compounds_scale_each_axle() {
        let mut config = create_test_config();
        config.tire_config.grip_coefficient = 1.5;
        config.tire_config.front_grip_scale = 1.1;
        config.tire_config.rear_grip_scale = 0.9;
        assert!((config.axle_tyre_mu(true, 3000.0) - 1.65).abs() < 1e-5);
        assert!((config.axle_tyre_mu(false, 3000.0) - 1.35).abs() < 1e-5);
        let w_f = config.weight_distribution_front;
        let blended = w_f * 1.65 + (1.0 - w_f) * 1.35;
        assert!((config.envelope_mu(1.0) - blended).abs() < 1e-5);
    }

    #[test]
    fn the_awd_split_is_a_key_and_defaults_to_forty_sixty() {
        let mut config = create_test_config();
        config.drivetrain = Drivetrain::AWD;
        let (front, rear) = calculate_drive_torques(100.0, &config, 3);
        let wheel = 100.0
            * (config.gear_ratios[3] * config.final_drive_ratio)
            * config.transmission.efficiency;
        assert_eq!(front, wheel * 0.4);
        assert_eq!(rear, wheel * 0.6);

        let mut explicit = config.clone();
        explicit.awd_front_share = 0.4;
        assert_same_drive(&config, &explicit, "AWD at an explicit 0.4");

        explicit.awd_front_share = 0.7;
        let (front, rear) = calculate_drive_torques(100.0, &explicit, 3);
        assert!((front - wheel * 0.7).abs() < 1e-3 && (rear - wheel * 0.3).abs() < 1e-3);
        explicit.awd_front_share = 0.0;
        assert_eq!(calculate_drive_torques(100.0, &explicit, 3).0, 0.0);
    }

    fn lsd(kind: DifferentialType, simulated: bool) -> DifferentialConfig {
        DifferentialConfig {
            differential_type: kind,
            preload_nm: 100.0,
            lock_power: 0.3,
            lock_coast: 0.1,
            simulated,
        }
    }

    #[test]
    fn the_differential_shares_the_torque_the_weak_wheel_cannot_use() {
        use DifferentialType::*;
        // Not simulated: halves, whatever the wheels can carry.
        assert_eq!(
            split_axle_torque(2000.0, 200.0, 5000.0, true, &lsd(Locked, false)),
            (1000.0, 1000.0)
        );
        // Both wheels can carry half: halves, whatever the unit.
        for kind in [Open, Locked, ClutchLSD] {
            assert_eq!(
                split_axle_torque(2000.0, 1200.0, 5000.0, true, &lsd(kind, true)),
                (1000.0, 1000.0)
            );
        }
        // The left wheel can hold 400 Nm. Open: the right gets as much as
        // the left can react; the rest spins the left.
        let open = split_axle_torque(2000.0, 400.0, 5000.0, true, &lsd(Open, true));
        assert_eq!(open, (1600.0, 400.0));
        // Locked: the left is held at what it can carry; the right takes the
        // rest while it can hold it, and past both they share by grip.
        assert_eq!(
            split_axle_torque(8000.0, 1000.0, 3000.0, true, &lsd(Locked, true)),
            (2000.0, 6000.0)
        );
        assert_eq!(
            split_axle_torque(3000.0, 1000.0, 2500.0, true, &lsd(Locked, true)),
            (1000.0, 2000.0)
        );
        let locked = split_axle_torque(2000.0, 400.0, 5000.0, true, &lsd(Locked, true));
        assert_eq!(locked, (400.0, 1600.0));
        // Clutch pack on power: 400 + 100 preload + 0.3 x 2000 = 1100 on the right.
        let clutch = split_axle_torque(2000.0, 400.0, 5000.0, true, &lsd(ClutchLSD, true));
        assert_eq!(clutch, (900.0, 1100.0));
        // On coast the coast lock, 400 + 100 + 0.1 x 2000 = 700, signs kept.
        let coast = split_axle_torque(-2000.0, 5000.0, 400.0, false, &lsd(ClutchLSD, true));
        assert_eq!(coast, (-700.0, -1300.0));
    }

    #[test]
    fn a_differential_decides_how_hard_a_split_grip_axle_pulls() {
        // Right-hand wheels on the grass, in second with no traction
        // control: the right rear can hold little, so what reaches the left
        // rear is up to the differential. The acceleration is read on the
        // second tick, before the car has turned off the line.
        let run = |diff: DifferentialConfig, throttle: f32| {
            let mut config = create_test_config();
            config.differential = diff;
            let track = create_straight_test_track();
            let mut state = create_test_car_state();
            state.pos_x = 100.0;
            state.pos_y = -10.0;
            state.vel_x = 12.0;
            state.speed_mps = 12.0;
            state.gear = 2;
            state.traction_control = Some(TractionControl::Off);
            let input = PlayerInputData {
                throttle,
                ..Default::default()
            };
            for _ in 0..2 {
                update_car_3d(&mut state, &config, &input, &track, 1.0 / 240.0);
            }
            state.g_forces.longitudinal_g
        };
        use DifferentialType::*;
        // Gently, both rear tyres carry half: every unit is the even split.
        let gentle = run(lsd(ClutchLSD, false), 0.1);
        for kind in [Open, ClutchLSD, Locked] {
            assert_eq!(run(lsd(kind, true), 0.1), gentle);
        }
        // Harder, the grass tyre cannot: an open unit gives the road tyre
        // only what the grass one holds, a locked one everything it cannot
        // use, a clutch pack in between.
        let legacy = run(lsd(ClutchLSD, false), 0.45);
        let open = run(lsd(Open, true), 0.45);
        let clutch = run(lsd(ClutchLSD, true), 0.45);
        let locked = run(lsd(Locked, true), 0.45);
        assert!(
            open < legacy && legacy < clutch && clutch <= locked,
            "open {open:.3} < even split {legacy:.3} < clutch {clutch:.3} <= locked {locked:.3} g"
        );
    }

    #[test]
    fn a_turbo_without_boost_is_no_turbo() {
        let base = create_test_config();
        let mut turbo = base.clone();
        turbo.engine.turbo = Some(TurboConfig {
            boosted_share: 0.0,
            lag_up_s: 0.8,
            lag_down_s: 1.2,
        });
        assert_same_drive(&base, &turbo, "a turbo with no boost");
    }

    #[test]
    fn turbo_lag_holds_back_the_boost_on_a_tip_in_only() {
        let spec = TurboConfig {
            boosted_share: 0.5,
            lag_up_s: 0.5,
            lag_down_s: 1.0,
        };
        // Spooled to the pedal: the whole curve. Lifting never costs torque.
        assert_eq!(spec.torque_factor(1.0, 1.0), 1.0);
        assert_eq!(spec.torque_factor(1.0, 0.4), 1.0);
        assert_eq!(spec.torque_factor(0.0, 1.0), 0.5);
        // The spool reaches 63% of a step in one time constant.
        let mut spool = 0.0;
        for _ in 0..120 {
            spool = spec.spool_toward(spool, 1.0, 1.0 / 240.0);
        }
        assert!((spool - (1.0 - (-1.0f32).exp())).abs() < 0.01, "{spool}");

        // On the road: from a steady cruise, the first half second of full
        // throttle pulls less than the same car without lag, while the
        // spool catches up.
        let accelerate = |config: &CarConfig| {
            let track = create_straight_test_track();
            let mut state = create_test_car_state();
            state.vel_x = 20.0;
            state.speed_mps = 20.0;
            state.gear = 3;
            for _ in 0..120 {
                let input = PlayerInputData {
                    throttle: 1.0,
                    ..Default::default()
                };
                update_car_3d(&mut state, config, &input, &track, 1.0 / 240.0);
            }
            state
        };
        let base = create_test_config();
        let mut lagged = base.clone();
        lagged.engine.turbo = Some(spec);
        let without = accelerate(&base);
        let with = accelerate(&lagged);
        assert!(
            with.speed_mps < without.speed_mps - 0.2,
            "lagged {:.2} m/s vs instant {:.2} m/s",
            with.speed_mps,
            without.speed_mps
        );
        assert!(with.turbo_spool > 0.6 && without.turbo_spool == 0.0);
    }
}
