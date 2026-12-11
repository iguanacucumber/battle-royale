//! Deterministic kinematic character controller + grapple.
//! ONE pure function used identically by client prediction and server sim.
//! No globals, no wall clock, no RNG, no reads outside `WorldQuery`+`Config`.
//!
//! Physics summary (all speeds/heights from `Config::default()` plan values
//! unless noted as a named constant below because `Config` is owned by
//! another branch and frozen for this PR):
//! - Capsule (r=0.4, h=1.8, feet-origin) approximated by its AABB, swept
//!   axis-separated (X, Z, then Y) in substeps of at most half a voxel, so
//!   displacement per tick far above voxel size cannot tunnel. A blocked
//!   axis move clamps exactly to the contacted voxel face and zeroes that
//!   velocity component (ceiling hits therefore zero `vy`).
//! - Slopes are stair-steps on the voxel grid: grounded step-up of up to
//!   `step_height`, ground snap-down of the same amount walking downhill,
//!   and mantling for ledges between `step_height` and `mantle_height`
//!   when horizontally blocked. See ASSUMPTION below for mantle state.
//! - Ground acceleration is exponential approach to the wish target;
//!   when the wish is aligned with an over-target velocity, the excess
//!   decays exponentially at [`MOMENTUM_DECAY_RATE`] instead of snapping,
//!   which is what lets a slide-jump / bhop chain carry speed.
//! - Air control is a Quake-style projection acceleration capped by the
//!   current (capped) horizontal speed, so turning in air redirects
//!   velocity without bleeding speed (air-strafe).
//! - Slide: sprinting at >=80% of sprint speed + slide input starts a
//!   slide with an immediate `slide_boost` scaling of horizontal velocity
//!   (capped at `slide_jump_cap_mult` x sprint), linear flat friction,
//!   steeper downhill acceleration from the ground slope sampled 1 m
//!   ahead when steeper than 5 degrees, cancellation on low ceiling
//!   (headroom below the 1.0 m slide height), and momentum kept when
//!   sliding off a ledge (becomes airborne, timer paused).
//! - Grapple pull accelerates toward the anchor at 3x `grapple_pull_speed`
//!   along the anchor direction while the velocity component toward the
//!   anchor is below `grapple_pull_speed` (~20 m/s); cancels on jump,
//!   release, timeout, proximity, or line of sight blocked on a fresh
//!   per-tick raycast. Momentum is kept on release (the global hard speed
//!   cap, 1.25x sprint while not attached, still applies after detach).
//!
//! ASSUMPTION (mantle state): `PlayerState` is frozen and has no
//! mantle-timer field. While `move_state == MoveState::Mantling`,
//! `slide_timer` holds the mantle time remaining and `slide_boost_speed`
//! holds the ledge-top Y being mantled to. The two uses are mutually
//! exclusive; external readers must branch on `move_state` first.
//!
//! ASSUMPTION (slide height): sliding capsule height is 1.0 m (plan says
//! "~1.0" via the task brief; no Config field exists for it).

use crate::config::Config;
use crate::world::WorldQuery;
use glam::{IVec3, Vec2, Vec3};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Capsule height while sliding (metres). ASSUMPTION: see module docs.
const SLIDE_HEIGHT: f32 = 1.0;
/// Shrink applied to the capsule AABB for overlap purposes so that merely
/// touching a voxel face does not count as overlapping it.
const CAPSULE_EPS: f32 = 1e-4;
/// Exponential approach rate (1/s) for grounded acceleration toward target.
const GROUND_ACCEL_RATE: f32 = 10.0;
/// Friction rate (1/s) when grounded with no wish input.
const GROUND_STOP_RATE: f32 = 10.0;
/// Decay rate (1/s) of over-target grounded speed when wish is aligned
/// with velocity (momentum carry after slide-jump / grapple / bhop land).
const MOMENTUM_DECAY_RATE: f32 = 1.2;
/// Minimum fraction of sprint speed actually attained to start a slide
/// ("starts while sprinting" means moving at sprint, not just holding keys).
const SLIDE_MIN_SPEED_FRAC: f32 = 0.8;
/// Flat-ground slide friction as a constant deceleration (m/s^2).
/// 1.5 m/s^2 costs ~0.08 m/s over a short slide-hop (the slide-jump tech
/// the acceptance test measures) and ~1.5 m/s over a full 1 s slide from
/// boost speed, after which normal ground acceleration takes over.
const SLIDE_FRICTION: f32 = 1.5;
/// Downhill threshold (radians, ~5 degrees) for slope acceleration.
const SLOPE_MIN_ANGLE: f32 = 0.087_3;
/// Forward speed (m/s) while creeping up during a mantle, before the
/// feet clear the ledge.
const MANTLE_CREEP_SPEED: f32 = 0.6;
/// Forward speed (m/s) once the feet have cleared the ledge top.
const MANTLE_FORWARD_SPEED: f32 = 3.0;
/// Hard cap on swept-collision substeps per tick.
const MAX_SUBSTEPS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlayerInput {
    pub seq: u32,
    /// strafe (x), forward (y), each clamped to [-1,1] by validation.
    pub move_vec: Vec2,
    pub jump: bool,
    pub slide: bool,
    pub sprint: bool,
    pub grapple_held: bool,
    /// Unit aim direction (camera forward). Zero = invalid, treated neutral.
    pub aim_dir: Vec3,
}

impl PlayerInput {
    pub fn neutral(seq: u32) -> Self {
        Self {
            seq,
            move_vec: Vec2::ZERO,
            jump: false,
            slide: false,
            sprint: false,
            grapple_held: false,
            aim_dir: Vec3::NEG_Z,
        }
    }
    /// Clamp to legal ranges. Server applies this to EVERY network input.
    pub fn sanitized(&self) -> Self {
        let mut s = *self;
        s.move_vec.x = s.move_vec.x.clamp(-1.0, 1.0);
        s.move_vec.y = s.move_vec.y.clamp(-1.0, 1.0);
        if !s.move_vec.is_finite() {
            s.move_vec = Vec2::ZERO;
        }
        if !s.aim_dir.is_finite() || s.aim_dir.length_squared() < 1e-6 {
            s.aim_dir = Vec3::NEG_Z;
        } else {
            s.aim_dir = s.aim_dir.normalize();
        }
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MoveState {
    Walk,
    Sprint,
    Airborne,
    Sliding,
    Mantling,
    Dead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GrapplePhase {
    Ready,
    Attached,
    Cooldown,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct GrappleState {
    pub phase: GrapplePhase,
    pub anchor: Vec3,
    pub pull_timer: f32,
    pub cooldown_timer: f32,
}

impl GrappleState {
    pub fn ready() -> Self {
        Self {
            phase: GrapplePhase::Ready,
            anchor: Vec3::ZERO,
            pull_timer: 0.0,
            cooldown_timer: 0.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PlayerState {
    /// Feet-centre position, metres.
    pub pos: Vec3,
    pub vel: Vec3,
    pub yaw: f32,
    pub pitch: f32,
    pub health: f32,
    pub shield: f32,
    pub move_state: MoveState,
    pub grapple: GrappleState,
    pub grounded: bool,
    pub alive: bool,
    pub slide_timer: f32,
    /// Horizontal speed carried into a slide-jump (momentum).
    /// While mantling: ledge-top Y (see module ASSUMPTION).
    pub slide_boost_speed: f32,
}

impl PlayerState {
    pub fn spawn(pos: Vec3, yaw: f32, cfg: &Config) -> Self {
        Self {
            pos,
            vel: Vec3::ZERO,
            yaw,
            pitch: 0.0,
            health: cfg.max_health,
            shield: cfg.max_shield,
            move_state: MoveState::Walk,
            grapple: GrappleState::ready(),
            grounded: false,
            alive: true,
            slide_timer: 0.0,
            slide_boost_speed: 0.0,
        }
    }
    pub fn eye_pos(&self) -> Vec3 {
        self.pos + Vec3::new(0.0, 1.62, 0.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrappleVerdict {
    Ok,
    OutOfRange,
    BlockedLineOfSight,
    NoGrappleSurface,
    OnCooldown,
    Dead,
}

/// Validate a grapple attach attempt exactly as the server does:
/// ray from eye along aim_dir, must hit a grappleable static surface
/// within range, cooldown ready, player alive. Returns the anchor point.
pub fn validate_grapple(
    state: &PlayerState,
    input: &PlayerInput,
    world: &impl WorldQuery,
    cfg: &Config,
) -> (GrappleVerdict, Option<Vec3>) {
    if !state.alive {
        return (GrappleVerdict::Dead, None);
    }
    if state.grapple.phase == GrapplePhase::Cooldown || state.grapple.cooldown_timer > 0.0 {
        return (GrappleVerdict::OnCooldown, None);
    }
    let eye = state.eye_pos() + input.aim_dir * cfg.capsule_radius;
    match world.raycast(eye, input.aim_dir, cfg.grapple_range) {
        None => (GrappleVerdict::OutOfRange, None),
        Some(hit) if hit.no_grapple => (GrappleVerdict::NoGrappleSurface, None),
        Some(hit) => (GrappleVerdict::Ok, Some(hit.point)),
    }
}

fn comp(v: Vec3, axis: usize) -> f32 {
    match axis {
        0 => v.x,
        1 => v.y,
        _ => v.z,
    }
}
fn set_comp(v: &mut Vec3, axis: usize, val: f32) {
    match axis {
        0 => v.x = val,
        1 => v.y = val,
        _ => v.z = val,
    }
}
fn hs_len(vel: Vec3) -> f32 {
    Vec3::new(vel.x, 0.0, vel.z).length()
}
fn hs_vec(vel: Vec3) -> Vec3 {
    Vec3::new(vel.x, 0.0, vel.z)
}

/// Voxel index range overlapped by the capsule AABB at `pos` (feet centre,
/// radius `r`, height `h`), shrunk by `CAPSULE_EPS` so touching a face is
/// not an overlap.
fn capsule_ranges(pos: Vec3, r: f32, h: f32, vs: f32) -> (IVec3, IVec3) {
    let min = Vec3::new(pos.x - r, pos.y, pos.z - r);
    let max = Vec3::new(pos.x + r, pos.y + h, pos.z + r);
    let lo = IVec3::new(
        (min.x / vs).floor() as i32,
        (min.y / vs).floor() as i32,
        (min.z / vs).floor() as i32,
    );
    let hi = IVec3::new(
        ((max.x - CAPSULE_EPS) / vs).floor() as i32,
        ((max.y - CAPSULE_EPS) / vs).floor() as i32,
        ((max.z - CAPSULE_EPS) / vs).floor() as i32,
    );
    (lo, hi)
}

fn capsule_blocked(world: &impl WorldQuery, pos: Vec3, r: f32, h: f32) -> bool {
    let vs = world.voxel_size();
    let (lo, hi) = capsule_ranges(pos, r, h, vs);
    for z in lo.z..=hi.z {
        for y in lo.y..=hi.y {
            for x in lo.x..=hi.x {
                if world.is_solid(IVec3::new(x, y, z)) {
                    return true;
                }
            }
        }
    }
    false
}

fn overlapping_solids(world: &impl WorldQuery, pos: Vec3, r: f32, h: f32) -> Vec<IVec3> {
    let vs = world.voxel_size();
    let (lo, hi) = capsule_ranges(pos, r, h, vs);
    let mut out = Vec::new();
    for z in lo.z..=hi.z {
        for y in lo.y..=hi.y {
            for x in lo.x..=hi.x {
                let v = IVec3::new(x, y, z);
                if world.is_solid(v) {
                    out.push(v);
                }
            }
        }
    }
    out
}

/// Push a penetrated capsule out along single axes, deterministically.
/// Axis order is by distance from the capsule centre to the centroid of
/// the overlapping solids (largest first, ties Y,X,Z); each candidate
/// pushes *away* from that centroid by the minimum amount clearing all
/// currently-overlapping voxels, and the first candidate landing in free
/// space wins. Iterates up to 4 times for corners. If no away-push clears
/// (e.g. capsule grown into a ceiling with floor beneath), the position
/// is left penetrated rather than teleported through a solid — movement
/// then resolves what it can and the state stays deterministic.
fn depenetrate(world: &impl WorldQuery, pos: &mut Vec3, vel: &mut Vec3, r: f32, h: f32) {
    let vs = world.voxel_size();
    for _ in 0..4 {
        let solids = overlapping_solids(world, *pos, r, h);
        if solids.is_empty() {
            return;
        }
        let mut centroid = Vec3::ZERO;
        let (mut mn, mut mx) = (IVec3::MAX, IVec3::MIN);
        for v in &solids {
            centroid += Vec3::new(
                (v.x as f32 + 0.5) * vs,
                (v.y as f32 + 0.5) * vs,
                (v.z as f32 + 0.5) * vs,
            );
            mn = mn.min(*v);
            mx = mx.max(*v);
        }
        centroid /= solids.len() as f32;
        let centre = *pos + Vec3::new(0.0, h * 0.5, 0.0);
        let diff = centroid - centre;
        // (axis, |diff|) with initial tie order Y, X, Z (stable sort).
        let mut axes: [(usize, f32); 3] = [(1, diff.y.abs()), (0, diff.x.abs()), (2, diff.z.abs())];
        axes.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(Ordering::Equal));
        let min_corner = Vec3::new(mn.x as f32 * vs, mn.y as f32 * vs, mn.z as f32 * vs);
        let max_corner = Vec3::new(
            (mx.x as f32 + 1.0) * vs,
            (mx.y as f32 + 1.0) * vs,
            (mx.z as f32 + 1.0) * vs,
        );
        let cap_min = Vec3::new(pos.x - r, pos.y, pos.z - r);
        let cap_max = Vec3::new(pos.x + r, pos.y + h, pos.z + r);
        let mut applied = false;
        for (axis, _) in axes {
            let dc = comp(diff, axis);
            // Push away from the centroid; a tie on Y defaults up (floor).
            let sign = if dc > 0.0 { -1.0 } else { 1.0 };
            let push = if sign > 0.0 {
                comp(max_corner, axis) - comp(cap_min, axis)
            } else {
                comp(cap_max, axis) - comp(min_corner, axis)
            }
            .max(0.0);
            let mut cand = *pos;
            let new_val = comp(cand, axis) + sign * push;
            set_comp(&mut cand, axis, new_val);
            if !capsule_blocked(world, cand, r, h) {
                // Stop velocity that drove into the solid we exited.
                let vc = comp(*vel, axis);
                if (sign > 0.0 && vc < 0.0) || (sign < 0.0 && vc > 0.0) {
                    set_comp(vel, axis, 0.0);
                }
                *pos = cand;
                applied = true;
                break;
            }
        }
        if !applied {
            return;
        }
    }
}

/// Top Y of the ledge in the voxel column just ahead of the capsule front
/// in horizontal direction `dir` (unit), considering surfaces up to
/// `max_above` metres above the feet. Returns None when the column in
/// that height band has no true surface (either the surface is above the
/// band and the column continues through it, or nothing is within reach):
/// the voxel above the returned top must be empty, so a tall wall whose
/// interior tops lie inside the band is correctly rejected.
fn ledge_top_ahead(
    world: &impl WorldQuery,
    cfg: &Config,
    pos: Vec3,
    dir: Vec3,
    max_above: f32,
) -> Option<f32> {
    let vs = world.voxel_size();
    let probe = pos + dir * (cfg.capsule_radius + vs * 0.5);
    let top = world.ground_height(probe, pos.y + max_above)?;
    let vx = (probe.x / vs).floor() as i32;
    let vz = (probe.z / vs).floor() as i32;
    let vy = (top / vs).round() as i32; // first voxel index above the surface
    if world.is_solid(IVec3::new(vx, vy, vz)) {
        return None;
    }
    Some(top)
}

/// Line of sight from the eye to the grapple anchor is blocked if a fresh
/// raycast hits a solid more than one voxel (0.25 m) before the anchor
/// point. The tolerance absorbs re-entering the anchor voxel through a
/// side face when the pull direction has swung.
fn grapple_los_blocked(world: &impl WorldQuery, eye: Vec3, anchor: Vec3) -> bool {
    let to = anchor - eye;
    let dist = to.length();
    if dist < 1e-4 {
        return false;
    }
    match world.raycast(eye, to, dist) {
        Some(hit) => hit.dist < dist - 0.25,
        None => false,
    }
}

#[derive(Debug, Default)]
struct CollideInfo {
    stepped: bool,
    landed: bool,
    ceiling: bool,
    blocked_x_sign: i8,
    blocked_z_sign: i8,
}

/// Exact contact limit for a blocked axis move: the contacted voxel face
/// (nearest along the move direction) that keeps the capsule just outside
/// every solid overlapped at the destination, clamped between the current
/// position and the destination so it can never overshoot or reverse.
fn axis_contact_limit(
    world: &impl WorldQuery,
    from: Vec3,
    dest: Vec3,
    axis: usize,
    r: f32,
    h: f32,
) -> f32 {
    let vs = world.voxel_size();
    let (lo, hi) = capsule_ranges(dest, r, h, vs);
    let from_c = comp(from, axis);
    let dest_c = comp(dest, axis);
    let forward = dest_c >= from_c;
    let mut limit = if forward {
        f32::INFINITY
    } else {
        f32::NEG_INFINITY
    };
    for z in lo.z..=hi.z {
        for y in lo.y..=hi.y {
            for x in lo.x..=hi.x {
                if !world.is_solid(IVec3::new(x, y, z)) {
                    continue;
                }
                let cand = match (axis, forward) {
                    (0, true) => x as f32 * vs - r,
                    (0, false) => (x as f32 + 1.0) * vs + r,
                    (2, true) => z as f32 * vs - r,
                    (2, false) => (z as f32 + 1.0) * vs + r,
                    (1, true) => y as f32 * vs - h,
                    (1, false) => (y as f32 + 1.0) * vs,
                    _ => unreachable!("axis is 0, 1 or 2"),
                };
                limit = if forward {
                    limit.min(cand)
                } else {
                    limit.max(cand)
                };
            }
        }
    }
    if forward {
        limit.clamp(from_c, dest_c)
    } else {
        limit.clamp(dest_c, from_c)
    }
}

/// Move the capsule along one axis by `delta`, resolving against voxels.
/// On block: try a grounded step-up (horizontal axes), else clamp to the
/// exact contact face and zero that velocity component.
#[allow(clippy::too_many_arguments)]
fn move_axis(
    world: &impl WorldQuery,
    cfg: &Config,
    pos: &mut Vec3,
    vel: &mut Vec3,
    axis: usize,
    delta: f32,
    h: f32,
    allow_step: bool,
    info: &mut CollideInfo,
) {
    if delta == 0.0 {
        return;
    }
    let r = cfg.capsule_radius;
    let mut dest = *pos;
    let dest_val = comp(dest, axis) + delta;
    set_comp(&mut dest, axis, dest_val);
    if !capsule_blocked(world, dest, r, h) {
        *pos = dest;
        return;
    }
    // Step-up: a ledge within step_height with free standing space on top.
    if axis != 1 && allow_step {
        let sign = delta.signum();
        let dir = if axis == 0 {
            Vec3::new(sign, 0.0, 0.0)
        } else {
            Vec3::new(0.0, 0.0, sign)
        };
        if let Some(top) = ledge_top_ahead(world, cfg, *pos, dir, cfg.step_height + 0.05)
            && top > pos.y + 0.02
            && top <= pos.y + cfg.step_height + 0.02
        {
            let raised = Vec3::new(pos.x, top, pos.z);
            let cand = Vec3::new(dest.x, top, dest.z);
            if !capsule_blocked(world, raised, r, h) && !capsule_blocked(world, cand, r, h) {
                *pos = cand;
                info.stepped = true;
                return;
            }
        }
    }
    // Clamp to the contacted face; kill velocity into it.
    let clamped = axis_contact_limit(world, *pos, dest, axis, r, h);
    set_comp(pos, axis, clamped);
    set_comp(vel, axis, 0.0);
    match axis {
        0 => info.blocked_x_sign = delta.signum() as i8,
        2 => info.blocked_z_sign = delta.signum() as i8,
        _ => {
            if delta > 0.0 {
                info.ceiling = true;
            } else {
                info.landed = true;
            }
        }
    }
}

/// Advance one fixed tick. Pure and deterministic for a given world.
pub fn step(
    state: &PlayerState,
    input: &PlayerInput,
    dt: f32,
    world: &impl WorldQuery,
    cfg: &Config,
) -> PlayerState {
    let input = &input.sanitized();
    let mut s = *state;
    if !s.alive {
        // Death cancels any grapple (and slide); velocity is zeroed.
        s.vel = Vec3::ZERO;
        if s.grapple.phase == GrapplePhase::Attached {
            s.grapple.phase = GrapplePhase::Cooldown;
            s.grapple.cooldown_timer = cfg.grapple_cooldown;
            s.grapple.pull_timer = 0.0;
        }
        s.slide_timer = 0.0;
        s.slide_boost_speed = 0.0;
        s.grounded = false;
        s.move_state = MoveState::Dead;
        return s;
    }
    let dt = dt.clamp(0.0, 0.1);
    let r = cfg.capsule_radius;

    // Grapple cooldown ticks down (expiring this tick re-readies the gun).
    if s.grapple.phase == GrapplePhase::Cooldown {
        s.grapple.cooldown_timer = (s.grapple.cooldown_timer - dt).max(0.0);
        if s.grapple.cooldown_timer <= 0.0 {
            s.grapple.phase = GrapplePhase::Ready;
        }
    }

    // Mantle in progress? (slide_timer/slide_boost_speed reuse, see docs.)
    let mut mantling = s.move_state == MoveState::Mantling && s.slide_timer > 0.0;

    // Penetration recovery with the capsule height in effect last tick.
    let prev_h =
        if !mantling && s.slide_timer > 0.0 && (s.grounded || s.move_state == MoveState::Sliding) {
            SLIDE_HEIGHT
        } else {
            cfg.capsule_height
        };
    depenetrate(world, &mut s.pos, &mut s.vel, r, prev_h);

    // Mantle timer: expiry snaps the last centimetres onto the ledge top.
    if mantling {
        s.slide_timer -= dt;
        if s.slide_timer <= 0.0 {
            let top = s.slide_boost_speed;
            if (s.pos.y - top).abs() <= 0.1 {
                s.pos.y = top;
            }
            s.slide_timer = 0.0;
            s.slide_boost_speed = 0.0;
            mantling = false;
        }
    }

    // Strict ground probe: feet essentially on the surface below.
    let ground_now = world.ground_height(s.pos, s.pos.y + 0.05);
    let mut on_ground = !mantling && ground_now.is_some_and(|g| s.pos.y <= g + 0.06);
    let grounded_pre_move = on_ground;

    // Swimming: torso/legs inside a water voxel (gameplay palette 28,
    // pass-through solid). Determined pre-move from the current body
    // position; test-map mocks never produce it, so dry physics and the
    // deterministic bot hash are unchanged.
    let in_water = !mantling && {
        let vs = world.voxel_size();
        [0.3, 0.9].iter().any(|dy| {
            let v = IVec3::new(
                (s.pos.x / vs).floor() as i32,
                ((s.pos.y + dy) / vs).floor() as i32,
                (s.pos.z / vs).floor() as i32,
            );
            world.palette_at(v) == crate::voxel::WATER_PALETTE_ID
        })
    };

    // Wish direction from yaw (snapshot yaw = input owner's facing).
    let (sy, cy) = s.yaw.sin_cos();
    let fwd = Vec3::new(-sy, 0.0, -cy);
    let right = Vec3::new(cy, 0.0, -sy);
    let wish = right * input.move_vec.x + fwd * input.move_vec.y;
    let wish_len = wish.length();
    let wish = if wish_len > 1.0 {
        wish / wish_len
    } else {
        wish
    };
    let wish_now_len = wish.length();
    let wish_dir = if wish_now_len > 1e-4 {
        wish / wish_now_len
    } else {
        Vec3::ZERO
    };
    let sprinting = input.sprint && input.move_vec.y > 0.1;

    // Grapple: attach when held & ready; pull toward anchor; cancel rules.
    if !mantling && s.grapple.phase == GrapplePhase::Ready && input.grapple_held {
        let (verdict, anchor) = validate_grapple(&s, input, world, cfg);
        if verdict == GrappleVerdict::Ok
            && let Some(a) = anchor
        {
            s.grapple.phase = GrapplePhase::Attached;
            s.grapple.anchor = a;
            s.grapple.pull_timer = 0.0;
        }
    }
    let mut grapple_accel = Vec3::ZERO;
    if s.grapple.phase == GrapplePhase::Attached {
        if mantling {
            // Mantle owns the body; cancel the pull (momentum kept).
            s.grapple.phase = GrapplePhase::Cooldown;
            s.grapple.cooldown_timer = cfg.grapple_cooldown;
            s.grapple.pull_timer = 0.0;
        } else {
            s.grapple.pull_timer += dt;
            let eye = s.eye_pos();
            let to_anchor = s.grapple.anchor - eye;
            let dist = to_anchor.length();
            let cancel = !input.grapple_held
                || input.jump
                || s.grapple.pull_timer >= cfg.grapple_max_pull_time
                || (s.grapple.anchor - (s.pos + Vec3::new(0.0, 1.0, 0.0))).length()
                    <= cfg.grapple_detach_dist
                || grapple_los_blocked(world, eye, s.grapple.anchor);
            if cancel {
                s.grapple.phase = GrapplePhase::Cooldown;
                s.grapple.cooldown_timer = cfg.grapple_cooldown;
                s.grapple.pull_timer = 0.0;
            } else if dist > 1e-4 {
                let dir = to_anchor / dist;
                // Accelerate toward the anchor, but do not add energy
                // along the anchor direction beyond the pull speed.
                if s.vel.dot(dir) < cfg.grapple_pull_speed {
                    grapple_accel = dir * (cfg.grapple_pull_speed * 3.0);
                }
            }
        }
    }

    // Slide start: sprinting (attained speed) + slide input on ground.
    if !mantling && on_ground && sprinting && input.slide && s.slide_timer <= 0.0 {
        let hs = hs_len(s.vel);
        if hs >= cfg.sprint_speed * SLIDE_MIN_SPEED_FRAC {
            s.slide_timer = cfg.slide_duration;
            // Plan semantics: +10% over sprint speed when entering a slide
            // from a sprint (the skeleton used the same formula). The
            // attained-speed gate above (>= 80% of sprint) prevents this
            // from acting as a launch from standstill; a held slide that
            // re-triggers after expiry at decayed speed cycles between
            // boost and friction-decayed speed at an average near sprint.
            s.slide_boost_speed = (hs.max(cfg.sprint_speed) * cfg.slide_boost)
                .min(cfg.sprint_speed * cfg.slide_jump_cap_mult);
            // The +10% boost is applied to horizontal velocity immediately
            // (capped), then flat friction bleeds it off over the slide.
            if hs > 1e-4 {
                let f = s.slide_boost_speed / hs;
                s.vel.x *= f;
                s.vel.z *= f;
            }
        }
    }
    // Low-ceiling cancel: sliding headroom below the slide height.
    if !mantling
        && s.slide_timer > 0.0
        && on_ground
        && capsule_blocked(world, s.pos, r, SLIDE_HEIGHT)
    {
        s.slide_timer = 0.0;
        s.slide_boost_speed = 0.0;
    }
    let mut sliding = !mantling && s.slide_timer > 0.0 && on_ground;
    if sliding {
        s.slide_timer = (s.slide_timer - dt).max(0.0);
    }

    // Jump (grounded, or slide-jump keeping 100% horizontal speed capped).
    let mut just_jumped = false;
    if !mantling && input.jump && on_ground {
        if sliding {
            let hs = hs_len(s.vel);
            let cap = cfg.sprint_speed * cfg.slide_jump_cap_mult;
            if hs > cap && hs > 1e-4 {
                let f = cap / hs;
                s.vel.x *= f;
                s.vel.z *= f;
            }
            s.slide_timer = 0.0;
            s.slide_boost_speed = 0.0;
            sliding = false;
        }
        s.vel.y = cfg.jump_speed();
        just_jumped = true;
        on_ground = false;
        s.grounded = false;
    }

    // Horizontal acceleration.
    if mantling {
        // Scripted mantle velocity: rise to the ledge top by expiry while
        // creeping forward, then move forward onto the ledge.
        let top = s.slide_boost_speed;
        let remaining = s.slide_timer.max(dt).max(1e-3);
        let rise_needed = top - s.pos.y;
        let dir = {
            let vh = hs_vec(s.vel);
            if vh.length() > 0.01 {
                vh.normalize()
            } else {
                wish_dir
            }
        };
        let fwd_speed = if rise_needed <= 0.03 {
            MANTLE_FORWARD_SPEED
        } else {
            MANTLE_CREEP_SPEED
        };
        s.vel.x = dir.x * fwd_speed;
        s.vel.z = dir.z * fwd_speed;
        s.vel.y = (rise_needed / remaining).max(0.0);
    } else if on_ground {
        if sliding {
            // Locked slide direction (from velocity), gentle steering
            // toward wish, linear flat friction, slope acceleration.
            let vh = hs_vec(s.vel);
            let hs = vh.length();
            let mut dir = if hs > 1e-4 { vh / hs } else { wish_dir };
            if wish_now_len > 1e-4 && hs > 1e-4 {
                let blend = 1.0 - (-1.5 * dt).exp();
                let nd = dir * (1.0 - blend) + wish_dir * blend;
                if nd.length_squared() > 1e-6 {
                    dir = nd.normalize();
                }
            }
            if dir != Vec3::ZERO {
                let mut speed = (hs - SLIDE_FRICTION * dt).max(0.0);
                // Slope sampled from ground_height 1 m ahead vs underfoot.
                let cur_g = world.ground_height(s.pos, s.pos.y + 0.2);
                let ahead_g = world.ground_height(s.pos + dir, s.pos.y + 1.0);
                if let (Some(cur), Some(ahead)) = (cur_g, ahead_g) {
                    let drop = cur - ahead; // >0 downhill along dir
                    let angle = drop.atan2(1.0);
                    if angle.abs() > SLOPE_MIN_ANGLE {
                        let sin = drop / (1.0 + drop * drop).sqrt();
                        let accel = (cfg.gravity * sin).clamp(-20.0, 20.0);
                        speed = (speed + accel * dt).max(0.0);
                    }
                }
                s.vel.x = dir.x * speed;
                s.vel.z = dir.z * speed;
            }
        } else if wish_now_len < 1e-4 {
            // No input: friction stop. While grapple-attached the pull owns
            // the body, so ground friction must not fight it en route to
            // liftoff (near-zero rate; the pull accel is added below).
            let rate = if s.grapple.phase == GrapplePhase::Attached {
                0.5
            } else {
                GROUND_STOP_RATE
            };
            let blend = 1.0 - (-rate * dt).exp();
            s.vel.x -= s.vel.x * blend;
            s.vel.z -= s.vel.z * blend;
        } else {
            // Exponential approach to wish target; over-target overspeed
            // aligned with wish decays slowly (momentum carry).
            let target_speed = if sprinting {
                cfg.sprint_speed
            } else {
                cfg.walk_speed
            } * wish_now_len.min(1.0);
            let target = wish_dir * target_speed;
            let vh = hs_vec(s.vel);
            let hs = vh.length();
            let aligned = hs > target_speed && hs > 1e-4 && vh.normalize().dot(wish_dir) > 0.85;
            let rate = if aligned {
                MOMENTUM_DECAY_RATE
            } else {
                GROUND_ACCEL_RATE
            };
            let blend = 1.0 - (-rate * dt).exp();
            s.vel.x += (target.x - s.vel.x) * blend;
            s.vel.z += (target.z - s.vel.z) * blend;
        }
    } else {
        // Air control: Quake-style projection acceleration. Preserves the
        // current capped speed when turning (air-strafe); grapple accel
        // below adds on top.
        if wish_now_len > 1e-4 {
            let cap = cfg.sprint_speed * cfg.speed_hard_cap_mult;
            let hs = hs_len(s.vel);
            let target_proj = (cfg.sprint_speed * wish_now_len.min(1.0)).max(hs.min(cap));
            let proj = hs_vec(s.vel).dot(wish_dir);
            if proj < target_proj {
                let rate = cfg.air_control * 10.0;
                let add = (target_proj - proj) * (1.0 - (-rate * dt).exp());
                s.vel.x += wish_dir.x * add;
                s.vel.z += wish_dir.z * add;
            }
        }
    }
    if !mantling {
        s.vel += grapple_accel * dt;
    }

    // Gravity (mantle velocity is scripted, so it is exempt).
    if !mantling {
        if in_water {
            // Buoyant sink (terminal -1.6 m/s) + swim-up while jump held.
            // Grapple-attached bodies skip the upward clamp.
            s.vel.y -= cfg.gravity * 0.22 * dt;
            if input.jump {
                s.vel.y += 16.0 * dt;
            }
            s.vel.y = s.vel.y.max(-1.6);
            if s.grapple.phase != GrapplePhase::Attached {
                s.vel.y = s.vel.y.min(2.4);
            }
            if on_ground
                && !just_jumped
                && s.grapple.phase != GrapplePhase::Attached
                && s.vel.y < 0.0
            {
                s.vel.y = 0.0;
            }
        } else {
            s.vel.y -= cfg.gravity * dt;
            if on_ground
                && !just_jumped
                && s.grapple.phase != GrapplePhase::Attached
                && s.vel.y < 0.0
            {
                s.vel.y = 0.0;
            }
        }
    }

    // Hard speed cap (rejects impossible states server-side too); the
    // grapple pull is exempt while attached.
    let max_speed = cfg.sprint_speed * cfg.speed_hard_cap_mult;
    let hs = hs_len(s.vel);
    if s.grapple.phase != GrapplePhase::Attached && hs > max_speed && hs > 1e-4 {
        let f = max_speed / hs;
        s.vel.x *= f;
        s.vel.z *= f;
    }

    // Water drag on horizontal velocity (wading/swimming is slower;
    // applied after accel so wish input still converges, just lower).
    if in_water && !mantling {
        let drag = (-1.1 * dt).exp();
        s.vel.x *= drag;
        s.vel.z *= drag;
    }

    // Swept, substepped, axis-separated integration + collision.
    let h_eff = if !mantling && sliding {
        SLIDE_HEIGHT
    } else {
        cfg.capsule_height
    };
    let allow_step = grounded_pre_move && !just_jumped && !mantling;
    let mut info = CollideInfo::default();
    {
        let total = s.vel * dt;
        let max_comp = total.x.abs().max(total.y.abs()).max(total.z.abs());
        let vs = world.voxel_size();
        let substep_len = (vs * 0.5).max(1e-4);
        let n = ((max_comp / substep_len).ceil() as usize).clamp(1, MAX_SUBSTEPS);
        let sub_dt = dt / n as f32;
        let order: [usize; 3] = if mantling { [1, 0, 2] } else { [0, 2, 1] };
        for _ in 0..n {
            if s.vel == Vec3::ZERO {
                break;
            }
            for &axis in &order {
                let delta = comp(s.vel, axis) * sub_dt;
                move_axis(
                    world, cfg, &mut s.pos, &mut s.vel, axis, delta, h_eff, allow_step, &mut info,
                );
            }
        }
        let _ = info.ceiling;
    }
    let hit_wall = info.blocked_x_sign != 0 || info.blocked_z_sign != 0;

    // Grounded recompute + snap-down for downhill stair-steps.
    let mut grounded_now = false;
    if !mantling {
        if let Some(g) = world.ground_height(s.pos, s.pos.y + 0.06)
            && s.pos.y <= g + 0.06
        {
            grounded_now = true;
            if s.pos.y < g {
                s.pos.y = g;
                if s.vel.y < 0.0 {
                    s.vel.y = 0.0;
                }
            }
        }
        if info.landed {
            grounded_now = true;
        }
        if !grounded_now
            && grounded_pre_move
            && !just_jumped
            && s.vel.y <= 0.01
            && let Some(g) = world.ground_height(s.pos, s.pos.y + 0.05)
        {
            let gap = s.pos.y - g;
            if gap > 0.0 && gap <= cfg.step_height + 0.05 {
                s.pos.y = g;
                s.vel.y = 0.0;
                grounded_now = true;
            }
        }
    }
    s.grounded = grounded_now;

    // A wall hit ends a slide (step-ups do not record a block).
    if sliding && hit_wall {
        s.slide_timer = 0.0;
        s.slide_boost_speed = 0.0;
    }

    // Landing from a ledge slide-off: resume only if slide still held.
    if grounded_now
        && !grounded_pre_move
        && !mantling
        && s.slide_timer > 0.0
        && !just_jumped
        && !input.slide
    {
        s.slide_timer = 0.0;
        s.slide_boost_speed = 0.0;
    }

    // Mantle trigger: horizontally blocked while pushing toward the wall,
    // ledge above step height and within mantle height, with standing
    // space free on top. (Not while grapple-attached: the pull owns the
    // body; not on the jump tick itself — next ticks may still grab it.)
    if !mantling
        && !just_jumped
        && s.grapple.phase != GrapplePhase::Attached
        && hit_wall
        && wish_now_len > 0.1
    {
        let mut best_dir = Vec3::ZERO;
        let mut best_dot = 0.3f32; // must push appreciably into the wall
        if info.blocked_x_sign != 0 {
            let d = Vec3::new(info.blocked_x_sign as f32, 0.0, 0.0);
            let dot = d.dot(wish_dir);
            if dot > best_dot {
                best_dot = dot;
                best_dir = d;
            }
        }
        if info.blocked_z_sign != 0 {
            let d = Vec3::new(0.0, 0.0, info.blocked_z_sign as f32);
            let dot = d.dot(wish_dir);
            if dot > best_dot {
                best_dir = d;
            }
        }
        if best_dir != Vec3::ZERO
            && let Some(top) =
                ledge_top_ahead(world, cfg, s.pos, best_dir, cfg.mantle_height + 0.05)
        {
            let rise = top - s.pos.y;
            if rise > cfg.step_height + 0.02 && rise <= cfg.mantle_height + 0.02 {
                let raised = Vec3::new(s.pos.x, top, s.pos.z);
                let target = Vec3::new(
                    s.pos.x + best_dir.x * (r + 0.35),
                    top,
                    s.pos.z + best_dir.z * (r + 0.35),
                );
                if !capsule_blocked(world, raised, r, cfg.capsule_height)
                    && !capsule_blocked(world, target, r, cfg.capsule_height)
                {
                    s.slide_timer = cfg.mantle_duration;
                    s.slide_boost_speed = top;
                    s.vel.x = best_dir.x * MANTLE_CREEP_SPEED;
                    s.vel.z = best_dir.z * MANTLE_CREEP_SPEED;
                    s.vel.y = (rise / cfg.mantle_duration.max(1e-3)).max(0.0);
                    s.grounded = false;
                    mantling = true;
                }
            }
        }
    }

    s.move_state = if mantling {
        MoveState::Mantling
    } else if s.slide_timer > 0.0 && s.grounded {
        MoveState::Sliding
    } else if !s.grounded {
        MoveState::Airborne
    } else if sprinting {
        MoveState::Sprint
    } else {
        MoveState::Walk
    };
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voxel::VoxelGrid;
    use glam::IVec3;

    fn flat_world() -> VoxelGrid {
        let mut g = VoxelGrid::empty(IVec3::new(160, 32, 160));
        // floor at y<4 voxels = up to 1.0 m
        for z in 0..160 {
            for x in 0..160 {
                for y in 0..4 {
                    g.set(IVec3::new(x, y, z), 1);
                }
            }
        }
        g
    }

    /// Long flat runway (16 m wide, 350 m long along z, floor top 1.0 m)
    /// for the 30 m+ acceptance runs. Player runs -z from z=320.
    fn long_flat_world() -> VoxelGrid {
        let mut g = VoxelGrid::empty(IVec3::new(64, 16, 1400));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(63, 3, 1399), 1);
        g
    }

    fn hs(s: &PlayerState) -> f32 {
        hs_len(s.vel)
    }

    fn sprint_input(seq: u32) -> PlayerInput {
        let mut inp = PlayerInput::neutral(seq);
        inp.move_vec = Vec2::new(0.0, 1.0);
        inp.sprint = true;
        inp
    }

    #[test]
    fn swimming_sinks_slowly_and_jump_swims_up() {
        let cfg = Config::default();
        // Floor top at 1.0 m (y<4 solid), water voxels y 4..8 (=1..2 m).
        let mut w = flat_world();
        w.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let dt = cfg.tick_dt();
        // Neutral: starts torso-submerged (feet 1.6 m, water top 2.0 m),
        // sinks slowly and rests on the bed (never reaches dry speed).
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.6, 10.0), 0.0, &cfg);
        let mut min_sinking_speed = 0.0f32;
        for i in 0..600u32 {
            s = step(&s, &PlayerInput::neutral(i), dt, &w, &cfg);
            if s.pos.y > 1.05 && s.pos.y < 1.9 {
                min_sinking_speed = min_sinking_speed.min(s.vel.y);
            }
        }
        assert!(
            min_sinking_speed > -1.7,
            "in-water sink clamped, got {min_sinking_speed}"
        );
        assert!(
            (s.pos.y - 1.0).abs() < 0.08,
            "neutral swimmer rests on lakebed (probe tolerance), y={}",
            s.pos.y
        );
        // Jump held: swims upward from the bed toward the surface.
        let mut rising = false;
        for i in 0..300u32 {
            let mut inp = PlayerInput::neutral(i);
            inp.jump = true;
            s = step(&s, &inp, dt, &w, &cfg);
            if s.vel.y > 1.0 {
                rising = true;
            }
        }
        assert!(rising, "jump-held swimmer gains upward velocity");
        assert!(s.pos.y > 1.5, "swimmer ascends, y={}", s.pos.y);
    }

    #[test]
    fn deterministic_same_inputs_same_state() {
        let cfg = Config::default();
        let w = flat_world();
        let run = || {
            let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
            for i in 0..600u32 {
                let inp = fake_input(i, &cfg);
                s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            }
            s
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn step_dt_is_clamped_to_zero_through_tenth() {
        // step() clamps dt into [0, 0.1] (hitch cap): negative and
        // -inf dt behave exactly as 0, oversized and +inf dt exactly
        // as the 0.1 cap, for the same starting state and input.
        let cfg = Config::default();
        let w = flat_world();
        let s0 = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let inp = PlayerInput::neutral(0);
        let at_zero = step(&s0, &inp, 0.0, &w, &cfg);
        assert_eq!(step(&s0, &inp, -5.0, &w, &cfg), at_zero);
        assert_eq!(step(&s0, &inp, f32::NEG_INFINITY, &w, &cfg), at_zero);
        let at_cap = step(&s0, &inp, 0.1, &w, &cfg);
        assert_eq!(step(&s0, &inp, 99.0, &w, &cfg), at_cap);
        assert_eq!(step(&s0, &inp, f32::INFINITY, &w, &cfg), at_cap);
    }

    #[test]
    fn sanitized_clamps_components_and_repairs_nonfinite() {
        // Per-component |.|<=1 clamp (not magnitude normalize); seq
        // and buttons pass through untouched.
        let mut inp = PlayerInput::neutral(7);
        inp.move_vec = Vec2::new(2.0, -3.0);
        inp.jump = true;
        let s = inp.sanitized();
        assert_eq!(s.move_vec, Vec2::new(1.0, -1.0));
        assert_eq!(s.seq, 7);
        assert!(s.jump);
        // Finite diagonals are kept as-is (no normalize step).
        inp.move_vec = Vec2::new(0.5, 0.5);
        assert_eq!(inp.sanitized().move_vec, Vec2::new(0.5, 0.5));
        // Infinity clamps to the bound first and stays finite;
        // any NaN component zeroes the whole vector.
        inp.move_vec = Vec2::new(f32::INFINITY, 0.5);
        assert_eq!(inp.sanitized().move_vec, Vec2::new(1.0, 0.5));
        inp.move_vec = Vec2::new(f32::NAN, 0.5);
        assert_eq!(inp.sanitized().move_vec, Vec2::ZERO);
        // Aim: zero/tiny/non-finite fall back to NEG_Z, else normalized.
        inp.move_vec = Vec2::ZERO;
        inp.aim_dir = Vec3::ZERO;
        assert_eq!(inp.sanitized().aim_dir, Vec3::NEG_Z);
        inp.aim_dir = Vec3::new(1e-4, 0.0, 0.0);
        assert_eq!(inp.sanitized().aim_dir, Vec3::NEG_Z);
        inp.aim_dir = Vec3::NAN;
        assert_eq!(inp.sanitized().aim_dir, Vec3::NEG_Z);
        inp.aim_dir = Vec3::new(3.0, 4.0, 0.0);
        let a = inp.sanitized().aim_dir;
        assert!((a.x - 0.6).abs() < 1e-6 && (a.y - 0.8).abs() < 1e-6 && a.z == 0.0);
    }

    fn fake_input(i: u32, _cfg: &Config) -> PlayerInput {
        PlayerInput {
            seq: i,
            move_vec: Vec2::new(0.0, 1.0),
            jump: i == 120,
            slide: (200..260).contains(&i),
            sprint: true,
            grapple_held: false,
            aim_dir: Vec3::NEG_Z,
        }
    }

    /// Plan acceptance (milestone 1): a slide-jump chain driven like a
    /// player (sprint held; whenever grounded at speed, a short slide then
    /// a jump) must cover >= 1.20x the plain-sprint distance over the same
    /// duration, with both runs covering ~30 m+.
    #[test]
    fn slide_jump_chain_beats_sprint_by_20pct_over_30m() {
        let cfg = Config::default();
        let w = long_flat_world();
        let dist = |chain: bool, cfg: &Config, w: &VoxelGrid| -> f32 {
            let mut s = PlayerState::spawn(Vec3::new(8.0, 1.0, 320.0), 0.0, cfg);
            let start = s.pos;
            let mut slide_ticks_left: u32 = 0;
            for i in 0..600u32 {
                let mut inp = sprint_input(i);
                if chain {
                    if slide_ticks_left > 0 {
                        slide_ticks_left -= 1;
                        inp.slide = true;
                        if slide_ticks_left == 0 {
                            inp.jump = true; // slide-jump: jump shortly after slide start
                        }
                    } else if s.grounded && hs(&s) >= 6.5 {
                        slide_ticks_left = 3;
                        inp.slide = true;
                    }
                }
                s = step(&s, &inp, cfg.tick_dt(), w, cfg);
            }
            (s.pos - start).length()
        };
        let sprint = dist(false, &cfg, &w);
        let sj = dist(true, &cfg, &w);
        assert!(
            sprint >= 30.0,
            "sprint run covered only {sprint:.2} m (<30 m)"
        );
        assert!(sj >= 30.0, "slide-jump run covered only {sj:.2} m (<30 m)");
        assert!(
            sj >= 1.20 * sprint,
            "slide-jump chain {sj:.2} m must be >= 1.20x plain sprint {sprint:.2} m (ratio {:.3})",
            sj / sprint
        );
    }

    #[test]
    fn falls_and_lands_on_voxel_floor() {
        let cfg = Config::default();
        let w = flat_world();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 5.0, 10.0), 0.0, &cfg);
        for i in 0..300 {
            s = step(&s, &PlayerInput::neutral(i), cfg.tick_dt(), &w, &cfg);
        }
        assert!((s.pos.y - 1.0).abs() < 0.26, "landed y={}", s.pos.y);
        assert!(s.grounded);
    }

    #[test]
    fn spoofed_out_of_range_grapple_rejected() {
        let cfg = Config::default();
        let w = flat_world();
        let s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::new(0.0, 1.0, 0.0); // sky: nothing in range
        inp.grapple_held = true;
        let (v, a) = validate_grapple(&s, &inp, &w, &cfg);
        assert_ne!(v, GrappleVerdict::Ok);
        assert!(a.is_none());
    }

    #[test]
    fn validate_grapple_verdict_priorities() {
        // Priority order in validate_grapple: Dead beats OnCooldown,
        // and a positive cooldown_timer blocks even in Ready phase;
        // with neither, an upward aim on flat ground is OutOfRange.
        let cfg = Config::default();
        let w = flat_world();
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::new(0.0, 1.0, 0.0);
        inp.grapple_held = true;

        let mut dead = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        dead.alive = false;
        dead.grapple.phase = GrapplePhase::Cooldown;
        dead.grapple.cooldown_timer = 5.0;
        assert_eq!(
            validate_grapple(&dead, &inp, &w, &cfg),
            (GrappleVerdict::Dead, None)
        );

        let mut timed = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        timed.grapple.phase = GrapplePhase::Ready;
        timed.grapple.cooldown_timer = 0.5;
        assert_eq!(
            validate_grapple(&timed, &inp, &w, &cfg),
            (GrappleVerdict::OnCooldown, None)
        );

        let ready = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        assert_eq!(
            validate_grapple(&ready, &inp, &w, &cfg),
            (GrappleVerdict::OutOfRange, None)
        );
    }

    #[test]
    fn validate_grapple_ok_anchor_on_wall_face() {
        // Horizontal aim at a wall face: verdict Ok and the anchor is
        // the raycast surface point at eye height (spawn y + 1.62).
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        let (v, anchor) = validate_grapple(&s, &inp, &w, &cfg);
        assert_eq!(v, GrappleVerdict::Ok);
        let a = anchor.expect("anchor on wall face");
        assert!((a.x - 15.0).abs() < 1e-4, "anchor x={}", a.x);
        assert!((a.y - 2.62).abs() < 1e-4, "anchor y={}", a.y);
        assert!((a.z - 24.0).abs() < 1e-4, "anchor z={}", a.z);
    }

    #[test]
    fn grapple_los_blocked_tolerance_boundary() {
        // Blocked iff the fresh raycast hit lands more than one voxel
        // (0.25 m) before the anchor: a hit exactly at dist-0.25 is
        // NOT blocked (side-face anchor tolerance), one 0.01 m
        // earlier is.
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let eye = Vec3::new(15.0, 2.62, 26.0);
        // Wall face z=24.0 is 2.0 m from the eye. Anchor 2.25 m away:
        // threshold dist-0.25 = 2.0, hit exactly at threshold.
        assert!(!grapple_los_blocked(&w, eye, Vec3::new(15.0, 2.62, 23.75)));
        // Anchor 2.26 m away: threshold 2.01 > hit 2.0 -> blocked.
        assert!(grapple_los_blocked(&w, eye, Vec3::new(15.0, 2.62, 23.74)));
        // Far anchor behind the wall is blocked (existing cancel path).
        assert!(grapple_los_blocked(&w, eye, Vec3::new(15.0, 2.62, 20.0)));
    }

    #[test]
    fn grapple_pull_timer_just_below_max_stays_attached() {
        // Timeout cancel fires only once pull_timer (incremented by
        // dt first) reaches grapple_max_pull_time: starting two
        // ticks shy, one held step lands one tick short and the
        // grapple stays Attached (open-sky anchor, LOS clear).
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.grapple.phase = GrapplePhase::Attached;
        s.grapple.anchor = Vec3::new(10.0, 12.0, 5.0);
        s.grapple.pull_timer = cfg.grapple_max_pull_time - 2.0 * dt;
        let mut inp = PlayerInput::neutral(1);
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Attached);
        assert!(
            (out.grapple.pull_timer - (cfg.grapple_max_pull_time - dt)).abs() < 1e-5,
            "pull_timer {} want {}",
            out.grapple.pull_timer,
            cfg.grapple_max_pull_time - dt
        );
    }

    #[test]
    fn grapple_detach_distance_boundary() {
        // Detach-proximity cancel uses <= grapple_detach_dist (1.5 m
        // from pos + (0,1,0)): an anchor exactly 1.5 m away cancels
        // into full Cooldown, one 1.6 m away stays Attached.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mk = |anchor_z: f32| {
            let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 15.0), 0.0, &cfg);
            s.grapple.phase = GrapplePhase::Attached;
            s.grapple.anchor = Vec3::new(15.0, 2.0, anchor_z);
            s
        };
        let mut inp = PlayerInput::neutral(1);
        inp.grapple_held = true;

        let at_boundary = step(&mk(13.5), &inp, dt, &w, &cfg);
        assert_eq!(at_boundary.grapple.phase, GrapplePhase::Cooldown);
        assert_eq!(at_boundary.grapple.cooldown_timer, cfg.grapple_cooldown);
        assert_eq!(at_boundary.grapple.pull_timer, 0.0);

        let beyond = step(&mk(13.4), &inp, dt, &w, &cfg);
        assert_eq!(beyond.grapple.phase, GrapplePhase::Attached);
        assert!((beyond.grapple.pull_timer - dt).abs() < 1e-6);
    }

    #[test]
    fn sprint_reaches_sprint_speed_and_walk_is_slower() {
        let cfg = Config::default();
        let w = long_flat_world();
        let run = |sprint: bool| {
            let mut s = PlayerState::spawn(Vec3::new(8.0, 1.0, 320.0), 0.0, &cfg);
            for i in 0..180u32 {
                let mut inp = sprint_input(i);
                inp.sprint = sprint;
                s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            }
            s
        };
        let sp = run(true);
        let wk = run(false);
        assert!(
            (hs(&sp) - cfg.sprint_speed).abs() < 0.1,
            "sprint hs {}",
            hs(&sp)
        );
        assert!(
            (hs(&wk) - cfg.walk_speed).abs() < 0.1,
            "walk hs {}",
            hs(&wk)
        );
        assert!(sp.grounded && wk.grounded);
    }

    #[test]
    fn slide_boosts_then_expires() {
        let cfg = Config::default();
        let w = long_flat_world();
        let mut s = PlayerState::spawn(Vec3::new(8.0, 1.0, 320.0), 0.0, &cfg);
        for i in 0..90u32 {
            s = step(&s, &sprint_input(i), cfg.tick_dt(), &w, &cfg);
        }
        assert!((hs(&s) - 7.0).abs() < 0.2);
        let mut saw_sliding = false;
        let mut boost_speed = 0.0f32;
        for i in 90..170u32 {
            let mut inp = sprint_input(i);
            // Release slide after 30 ticks; the slide itself runs its full
            // 1.0 s course on friction alone (a still-held slide input
            // would legitimately re-trigger after expiry at speed).
            inp.slide = i < 120;
            s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            if s.move_state == MoveState::Sliding {
                saw_sliding = true;
            }
            if i < 95 {
                boost_speed = boost_speed.max(hs(&s));
            }
        }
        assert!(saw_sliding);
        assert!(boost_speed > 7.5, "slide boost speed {boost_speed}");
        // 1.0 s slide (60 ticks from tick 90) has expired by tick 170.
        assert_ne!(s.move_state, MoveState::Sliding);
        assert!(s.slide_timer <= 0.0);
    }

    #[test]
    fn slide_start_gate_at_eighty_percent_of_sprint() {
        // Slide start requires attained horizontal speed >= 80% of
        // sprint speed: just below the gate no slide starts, just
        // above it the slide triggers (timer running, boost applied).
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let threshold = cfg.sprint_speed * 0.8;
        let run = |speed: f32| {
            let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
            s.vel = Vec3::new(0.0, 0.0, -speed);
            let mut inp = PlayerInput::neutral(1);
            inp.sprint = true;
            inp.move_vec = Vec2::new(0.0, 1.0);
            inp.slide = true;
            step(&s, &inp, dt, &w, &cfg)
        };
        let below = run(threshold - 0.05);
        assert_eq!(below.slide_timer, 0.0);
        assert_ne!(below.move_state, MoveState::Sliding);

        let above = run(threshold + 0.05);
        assert!(above.slide_timer > 0.0, "slide should start above gate");
        assert_eq!(above.move_state, MoveState::Sliding);
        assert!(
            hs(&above) > threshold + 0.05,
            "boost applied, hs={}",
            hs(&above)
        );
    }

    #[test]
    fn slide_boost_speed_caps_at_jump_cap() {
        // Slide entry boost is (attained speed * slide_boost) capped
        // at sprint * slide_jump_cap_mult: entering at sprint speed
        // boosts by the plain 1.10x, entering above sprint caps at
        // exactly 1.25x sprint instead of scaling without bound.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let run = |speed: f32| {
            let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
            s.vel = Vec3::new(0.0, 0.0, -speed);
            let mut inp = PlayerInput::neutral(1);
            inp.sprint = true;
            inp.move_vec = Vec2::new(0.0, 1.0);
            inp.slide = true;
            step(&s, &inp, dt, &w, &cfg)
        };
        let at_sprint = run(cfg.sprint_speed);
        assert_eq!(at_sprint.move_state, MoveState::Sliding);
        assert!(
            (at_sprint.slide_boost_speed - 7.7).abs() < 1e-4,
            "boost {} want 7.7",
            at_sprint.slide_boost_speed
        );

        let above_sprint = run(10.0);
        assert_eq!(above_sprint.move_state, MoveState::Sliding);
        assert_eq!(
            above_sprint.slide_boost_speed,
            cfg.sprint_speed * cfg.slide_jump_cap_mult
        );
    }

    #[test]
    fn slide_jump_caps_horizontal_speed_and_clears_slide() {
        // Jumping out of a slide first caps horizontal speed at
        // sprint * slide_jump_cap_mult, clears slide timer/boost,
        // then applies jump velocity (gravity already subtracted
        // for this tick), ending airborne.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let cap = cfg.sprint_speed * cfg.slide_jump_cap_mult;
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = cap;
        s.vel = Vec3::new(0.0, 0.0, -10.0);
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        assert!((hs(&out) - cap).abs() < 1e-4, "hs {} want {cap}", hs(&out));
        assert!(
            (out.vel.y - (cfg.jump_speed() - cfg.gravity * dt)).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            cfg.jump_speed() - cfg.gravity * dt
        );
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn hard_speed_cap_scales_unattached_but_not_attached() {
        // The hard cap (sprint * speed_hard_cap_mult) scales down an
        // impossible unattached velocity after friction/gravity,
        // while a grapple-attached body is exempt: at 20 m/s toward
        // the anchor (no pull accel added at/above pull speed) only
        // the gentle attached ground friction (rate 0.5) applies.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let cap = cfg.sprint_speed * cfg.speed_hard_cap_mult;

        let mut fast = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        fast.vel = Vec3::new(0.0, 0.0, -20.0);
        let capped = step(&fast, &PlayerInput::neutral(1), dt, &w, &cfg);
        assert!(
            (hs(&capped) - cap).abs() < 1e-4,
            "hs {} want {cap}",
            hs(&capped)
        );

        let mut attached = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        attached.vel = Vec3::new(0.0, 0.0, -20.0);
        attached.grapple.phase = GrapplePhase::Attached;
        attached.grapple.anchor = Vec3::new(10.0, 2.62, -10.0);
        let mut inp = PlayerInput::neutral(1);
        inp.grapple_held = true;
        let exempt = step(&attached, &inp, dt, &w, &cfg);
        assert_eq!(exempt.grapple.phase, GrapplePhase::Attached);
        assert!(
            hs(&exempt) > 19.0 && hs(&exempt) < 20.0,
            "hs {} want ~19.83 (attached friction only)",
            hs(&exempt)
        );
    }

    #[test]
    fn grapple_pull_accel_one_tick_airborne() {
        // Airborne attached, moving toward the anchor below pull
        // speed: grapple accel adds pull_speed*3*dt along the anchor
        // direction (hard-cap exempt), gravity applies in vel.y.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 3.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -10.0);
        s.grapple.phase = GrapplePhase::Attached;
        s.grapple.anchor = Vec3::new(10.0, 4.62, 0.0);
        let mut inp = PlayerInput::neutral(1);
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Attached);
        assert!(
            (out.vel.z - (-10.0 - cfg.grapple_pull_speed * 3.0 * dt)).abs() < 1e-4,
            "vel.z {} want {}",
            out.vel.z,
            -10.0 - cfg.grapple_pull_speed * 3.0 * dt
        );
        assert!((out.vel.y - (-cfg.gravity * dt)).abs() < 1e-4);
        assert!(!out.grounded);
    }

    #[test]
    fn slide_steering_at_zero_speed_floors_speed_at_zero() {
        // Sliding with (near-)zero velocity: direction falls back
        // to wish_dir, but speed floors at zero after friction —
        // velocity stays exactly zero, timer still ticks down.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(1.0, 0.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel, Vec3::ZERO);
        assert!((out.slide_timer - (0.5 - dt)).abs() < 1e-6);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sliding);
    }

    #[test]
    fn mantle_creep_velocity_one_tick_toward_ledge() {
        // While mantling, horizontal velocity is scripted (zero
        // with no wish direction) and vel.y is rise/remaining with
        // the timer decremented first this tick; gravity is exempt
        // and the body stays ungrounded in Mantling state.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.move_state = MoveState::Mantling;
        s.slide_timer = 0.3;
        s.slide_boost_speed = 2.0;
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(
            (out.vel.y - (1.0 / (0.3 - dt))).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            1.0 / (0.3 - dt)
        );
        assert!((out.slide_timer - (0.3 - dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Mantling);
    }

    #[test]
    fn mantle_forward_speed_once_feet_clear_ledge_top() {
        // Near the ledge top (rise <= 0.03 m), the scripted mantle
        // horizontal speed is MANTLE_FORWARD_SPEED (3.0) along wish
        // direction instead of creep speed; vel.y is still
        // rise/remaining with the timer decremented first.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.99, 10.0), 0.0, &cfg);
        s.move_state = MoveState::Mantling;
        s.slide_timer = 0.3;
        s.slide_boost_speed = 2.0;
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, -3.0);
        let want_y = (2.0f32 - 1.99) / (0.3 - dt);
        assert!(
            (out.vel.y - want_y).abs() < 1e-4,
            "vel.y {} want {want_y}",
            out.vel.y
        );
        assert!((out.slide_timer - (0.3 - dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Mantling);
    }

    #[test]
    fn mantle_creep_speed_with_forward_wish() {
        // Far below the ledge top (rise 1.0 m > 0.03 m), scripted
        // mantle horizontal speed is MANTLE_CREEP_SPEED (0.6) along
        // the wish direction; vel.y remains rise/remaining.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.move_state = MoveState::Mantling;
        s.slide_timer = 0.3;
        s.slide_boost_speed = 2.0;
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, -0.6);
        assert!(
            (out.vel.y - (1.0 / (0.3 - dt))).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            1.0 / (0.3 - dt)
        );
        assert!((out.slide_timer - (0.3 - dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Mantling);
    }

    #[test]
    fn plain_jump_first_tick_velocity() {
        // Grounded jump tick: vel.y is set to jump_speed and gravity
        // for the same tick still applies (no grounded clamp once
        // just_jumped), ending airborne with no slide state.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(
            (out.vel.y - (cfg.jump_speed() - cfg.gravity * dt)).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            cfg.jump_speed() - cfg.gravity * dt
        );
        assert_eq!(out.slide_timer, 0.0);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn airborne_jump_input_is_ignored() {
        // Jump only fires grounded (or slide-jumping): airborne
        // with jump held, one tick applies gravity only — no jump
        // velocity, still falling and Airborne.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(10.0, 3.0, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(
            (out.vel.y - (-cfg.gravity * dt)).abs() < 1e-6,
            "vel.y {} want {}",
            out.vel.y,
            -cfg.gravity * dt
        );
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn water_drag_and_sink_one_tick() {
        // Submerged with no input: horizontal speed decays by the
        // water drag factor exp(-1.1*dt) and gravity is the buoyant
        // 0.22x sink for one tick, still ungrounded mid-water.
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.6, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -5.0);
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        let want_hs = 5.0 * (-1.1 * dt).exp();
        assert!(
            (hs(&out) - want_hs).abs() < 1e-3,
            "hs {} want {want_hs}",
            hs(&out)
        );
        assert!(
            (out.vel.y - (-(cfg.gravity * 0.22 * dt))).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            -(cfg.gravity * 0.22 * dt)
        );
        assert!(!out.grounded);
    }

    #[test]
    fn water_sink_terminal_and_swimup_clamps() {
        // Buoyant gravity clamps: sinking floors at exactly
        // -1.6 m/s terminal velocity, and jump-held swim-up caps at
        // exactly +2.4 m/s while not grapple-attached.
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let dt = cfg.tick_dt();

        let mut sinking = PlayerState::spawn(Vec3::new(10.0, 1.6, 10.0), 0.0, &cfg);
        sinking.vel = Vec3::new(0.0, -5.0, 0.0);
        let out = step(&sinking, &PlayerInput::neutral(1), dt, &w, &cfg);
        assert_eq!(out.vel.y, -1.6);
        assert!(!out.grounded);

        let mut rising = PlayerState::spawn(Vec3::new(10.0, 1.6, 10.0), 0.0, &cfg);
        rising.vel = Vec3::new(0.0, 5.0, 0.0);
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        let out = step(&rising, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.y, 2.4);
        assert!(!out.grounded);
    }

    #[test]
    fn grounded_downward_velocity_clamped_to_zero_dry_and_wet() {
        // On-ground gravity clamp: a grounded body with downward
        // velocity has vel.y zeroed this tick (dry in the gravity
        // branch, submerged in the buoyant branch after the sink
        // clamp), instead of accumulating fall speed through the floor.
        let cfg = Config::default();
        let dt = cfg.tick_dt();

        let w = flat_world();
        let mut dry = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        dry.vel = Vec3::new(0.0, -5.0, 0.0);
        let out = step(&dry, &PlayerInput::neutral(1), dt, &w, &cfg);
        assert_eq!(out.vel.y, 0.0);
        assert!(out.grounded);

        let mut wets = flat_world();
        wets.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let mut wet = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        wet.vel = Vec3::new(0.0, -5.0, 0.0);
        let out = step(&wet, &PlayerInput::neutral(1), dt, &wets, &cfg);
        assert_eq!(out.vel.y, 0.0);
        assert!(out.grounded);
    }

    #[test]
    fn ground_accel_one_tick_moves_toward_sprint_target() {
        // Grounded exponential approach: from standstill, one sprint
        // tick closes (1 - exp(-GROUND_ACCEL_RATE*dt)) of the gap to
        // the sprint-speed wish target along facing (-Z at yaw 0).
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.sprint = true;
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        let want_z = -cfg.sprint_speed * (1.0 - (-10.0 * dt).exp());
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sprint);
    }

    #[test]
    fn air_control_one_tick_accelerates_toward_sprint_projection() {
        // Airborne Quake-style projection acceleration: from rest
        // with a sprint wish, one tick adds
        // sprint_speed * (1 - exp(-air_control*10*dt)) along facing,
        // while gravity applies undamped in the air.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(10.0, 3.0, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.sprint = true;
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        let rate = cfg.air_control * 10.0;
        let want_z = -cfg.sprint_speed * (1.0 - (-rate * dt).exp());
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert!((out.vel.y - (-cfg.gravity * dt)).abs() < 1e-4);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn air_control_no_accel_when_projection_equals_sprint_target() {
        // Airborne no-accel boundary: vel is already exactly sprint
        // speed toward the wish, so proj = 7.0 and
        // target_proj = max(sprint_speed * 1, min(hs, cap))
        //             = max(7.0, min(7.0, 8.75)) = 7.0.
        // proj < target_proj is false (equal), so the projection
        // branch adds nothing this tick; only gravity applies and
        // the hard cap does not rescale (hs 7 < 8.75).
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 3.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let mut inp = PlayerInput::neutral(1);
        inp.sprint = true;
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, -7.0);
        assert!((out.vel.y - (-cfg.gravity * dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn air_control_no_accel_preserves_overspeed_and_hard_caps_above_cap() {
        // Overspeed side of the same gate, sprint wish (-Z) throughout:
        // - vel -8.0: proj = 8.0, target_proj =
        //   max(7.0, min(8.0, 8.75)) = 8.0, so proj < target_proj is
        //   false and the below-cap overspeed is preserved exactly
        //   (no projection accel/decel toward sprint speed).
        // - vel -10.0: proj = 10.0, target_proj =
        //   max(7.0, min(10.0, 8.75)) = 8.75, so proj < target_proj is
        //   false and the projection branch adds nothing; the hard
        //   cap after gravity then scales hs to exactly 8.75.
        // Gravity applies undamped in both cases.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let cap = cfg.sprint_speed * cfg.speed_hard_cap_mult;

        let mut preserved = PlayerState::spawn(Vec3::new(10.0, 3.0, 10.0), 0.0, &cfg);
        preserved.vel = Vec3::new(0.0, 0.0, -8.0);
        let mut inp = PlayerInput::neutral(1);
        inp.sprint = true;
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&preserved, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, -8.0);
        assert!((out.vel.y - (-cfg.gravity * dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);

        let mut above_cap = PlayerState::spawn(Vec3::new(10.0, 3.0, 10.0), 0.0, &cfg);
        above_cap.vel = Vec3::new(0.0, 0.0, -10.0);
        let out = step(&above_cap, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - (-cap)).abs() < 1e-4,
            "vel.z {} want {} (-8.75)",
            out.vel.z,
            -cap
        );
        assert!((out.vel.y - (-cfg.gravity * dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn ground_stop_friction_one_tick_decays_velocity() {
        // Grounded with no wish input: the stop branch bleeds
        // horizontal velocity by (1 - exp(-GROUND_STOP_RATE*dt)) in
        // one tick (rate 10 when not grapple-attached), leaving the
        // body grounded in Walk with vel.y clamped to zero.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -5.0);
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        let want_z = -5.0 * (-10.0 * dt).exp();
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert_eq!(out.vel.y, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn grounded_aligned_overspeed_decays_at_momentum_rate() {
        // Grounded, wish-aligned overspeed (8 m/s toward a 7 m/s
        // sprint target, under the hard cap) decays at
        // MOMENTUM_DECAY_RATE (1.2), not GROUND_ACCEL_RATE (10):
        // one tick closes only the small exponential fraction.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -8.0);
        let mut inp = PlayerInput::neutral(1);
        inp.sprint = true;
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        let blend = 1.0 - (-1.2 * dt).exp();
        let want_z = -8.0 + (8.0 - cfg.sprint_speed) * blend;
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sprint);
    }

    #[test]
    fn slide_friction_one_tick_linear_deceleration() {
        // Sliding on flat ground: speed drops by the constant
        // SLIDE_FRICTION (1.5 m/s^2) * dt in one tick, direction
        // locked to velocity, timer ticking down, still Sliding.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - (-(7.0 - 1.5 * dt))).abs() < 1e-4,
            "vel.z {} want {}",
            out.vel.z,
            -(7.0 - 1.5 * dt)
        );
        assert!((out.slide_timer - (0.5 - dt)).abs() < 1e-6);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sliding);
    }

    #[test]
    fn low_ceiling_cancels_slide_immediately() {
        // A ceiling slab 1.75 m over the floor blocks the 1.0 m
        // slide capsule: the low-ceiling cancel clears slide timer
        // and boost this tick (full-map ceiling leaves the
        // depenetration push with no free candidate, so position
        // is untouched), ending grounded in Walk, not Sliding.
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(IVec3::new(0, 7, 0), IVec3::new(159, 8, 159), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        assert_eq!(out.vel.y, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn mantle_expiry_snaps_only_within_tenth_of_ledge() {
        // Mantle expiry (slide_timer reaches zero this tick) snaps
        // pos.y onto the ledge top stored in slide_boost_speed only
        // when within 0.1 m; timers clear either way and the body
        // then integrates one gravity tick from the snapped height.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let run = |y: f32| {
            let mut s = PlayerState::spawn(Vec3::new(10.0, y, 10.0), 0.0, &cfg);
            s.move_state = MoveState::Mantling;
            s.slide_timer = dt;
            s.slide_boost_speed = 2.0;
            step(&s, &PlayerInput::neutral(1), dt, &w, &cfg)
        };
        let snapped = run(1.95);
        assert_eq!(snapped.slide_timer, 0.0);
        assert_eq!(snapped.slide_boost_speed, 0.0);
        assert!(
            (snapped.pos.y - (2.0 - cfg.gravity * dt * dt)).abs() < 1e-4,
            "pos.y {} want {}",
            snapped.pos.y,
            2.0 - cfg.gravity * dt * dt
        );
        assert_eq!(snapped.move_state, MoveState::Airborne);

        let unsnapped = run(1.85);
        assert_eq!(unsnapped.slide_timer, 0.0);
        assert!(
            (unsnapped.pos.y - (1.85 - cfg.gravity * dt * dt)).abs() < 1e-4,
            "pos.y {} want {}",
            unsnapped.pos.y,
            1.85 - cfg.gravity * dt * dt
        );
    }

    #[test]
    fn mantle_expiry_above_ledge_snaps_down_within_tenth() {
        // Above-top mirror of mantle_expiry_snaps_only_within_tenth_of_ledge:
        // expiry uses (pos.y - top).abs() <= 0.1, so 0.05 m ABOVE the ledge
        // top snaps DOWN to the top while 0.15 m above does not snap; timers
        // clear either way and one gravity tick integrates from the
        // (possibly snapped) height, leaving the body Airborne over the
        // flat floor (top 1.0 m).
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let run = |y: f32| {
            let mut s = PlayerState::spawn(Vec3::new(10.0, y, 10.0), 0.0, &cfg);
            s.move_state = MoveState::Mantling;
            s.slide_timer = dt;
            s.slide_boost_speed = 2.0;
            step(&s, &PlayerInput::neutral(1), dt, &w, &cfg)
        };
        let snapped = run(2.05);
        assert_eq!(snapped.slide_timer, 0.0);
        assert_eq!(snapped.slide_boost_speed, 0.0);
        assert!(
            (snapped.pos.y - (2.0 - cfg.gravity * dt * dt)).abs() < 1e-4,
            "pos.y {} want {}",
            snapped.pos.y,
            2.0 - cfg.gravity * dt * dt
        );
        assert!(!snapped.grounded);
        assert_eq!(snapped.move_state, MoveState::Airborne);

        let unsnapped = run(2.15);
        assert_eq!(unsnapped.slide_timer, 0.0);
        assert_eq!(unsnapped.slide_boost_speed, 0.0);
        assert!(
            (unsnapped.pos.y - (2.15 - cfg.gravity * dt * dt)).abs() < 1e-4,
            "pos.y {} want {}",
            unsnapped.pos.y,
            2.15 - cfg.gravity * dt * dt
        );
        assert!(!unsnapped.grounded);
        assert_eq!(unsnapped.move_state, MoveState::Airborne);
    }

    #[test]
    fn slide_steering_blends_direction_toward_wish_one_tick() {
        // While sliding, wish input steers velocity direction by
        // blend = 1 - exp(-1.5*dt) toward wish_dir (renormalized),
        // at the friction-decayed speed (hs - SLIDE_FRICTION*dt).
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(1.0, 0.0); // strafe right at yaw 0
        let out = step(&s, &inp, dt, &w, &cfg);
        let speed = 7.0 - 1.5 * dt;
        let blend = 1.0 - (-1.5 * dt).exp();
        let len = (blend * blend + (1.0 - blend) * (1.0 - blend)).sqrt();
        let want_x = speed * blend / len;
        let want_z = -speed * (1.0 - blend) / len;
        assert!(
            (out.vel.x - want_x).abs() < 1e-4,
            "vel.x {} want {want_x}",
            out.vel.x
        );
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sliding);
    }

    #[test]
    fn slide_slope_accel_one_tick_downhill() {
        // Sliding downhill: after linear friction, slope sampling
        // (ground 1 m ahead vs underfoot) adds
        // gravity * sin(atan(drop)) * dt for a 1.0 m drop over 1 m.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(64, 24, 200));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(63, 3, 36), 1); // top 1.0 m ahead
        w.fill_box(IVec3::new(0, 0, 37), IVec3::new(63, 7, 199), 1); // plateau top 2.0 m
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 2.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        let drop = 1.0f32;
        let sin = drop / (1.0 + drop * drop).sqrt();
        let accel = (cfg.gravity * sin).clamp(-20.0, 20.0);
        let want_speed = (7.0 - 1.5 * dt) + accel * dt;
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - (-want_speed)).abs() < 1e-4,
            "vel.z {} want {}",
            out.vel.z,
            -want_speed
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sliding);
    }

    #[test]
    fn slide_slope_accel_one_tick_uphill() {
        // Uphill mirror: ground 1 m ahead is 1.0 m higher, drop is
        // -1.0, slope accel is negative and decelerates beyond
        // linear friction for one tick, still Sliding grounded.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(64, 24, 200));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(63, 7, 36), 1); // top 2.0 m ahead
        w.fill_box(IVec3::new(0, 0, 37), IVec3::new(63, 3, 199), 1); // top 1.0 m here
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        let drop = -1.0f32;
        let sin = drop / (1.0 + drop * drop).sqrt();
        let accel = (cfg.gravity * sin).clamp(-20.0, 20.0);
        let want_speed = (7.0 - 1.5 * dt) + accel * dt;
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - (-want_speed)).abs() < 1e-4,
            "vel.z {} want {}",
            out.vel.z,
            -want_speed
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sliding);
    }

    #[test]
    fn downhill_slide_beats_flat_slide() {
        let cfg = Config::default();
        // Slope: plateau top 3.0 m for z >= 35 m, descending 0.2 m per
        // metre to top 1.0 m at z = 25 m, flat 1.0 m below that.
        let mut slope = VoxelGrid::empty(IVec3::new(64, 24, 200));
        for iz in 0..200 {
            let z = iz as f32 * 0.25;
            let top = (1.0f32 + (z - 25.0) * 0.2).clamp(1.0, 3.0);
            let top_voxel = (top / 0.25).round() as i32; // first empty voxel
            slope.fill_box(IVec3::new(0, 0, iz), IVec3::new(63, top_voxel - 1, iz), 1);
        }
        let speed_after_slide = |w: &VoxelGrid, spawn: Vec3, cfg: &Config| -> f32 {
            let mut s = PlayerState::spawn(spawn, 0.0, cfg);
            for i in 0..60u32 {
                s = step(&s, &sprint_input(i), cfg.tick_dt(), w, cfg);
            }
            let mut v = 0.0;
            for i in 60..90u32 {
                let mut inp = sprint_input(i);
                inp.slide = true;
                s = step(&s, &inp, cfg.tick_dt(), w, cfg);
                v = hs(&s);
            }
            v
        };
        let flat = speed_after_slide(&long_flat_world(), Vec3::new(8.0, 1.0, 320.0), &cfg);
        let down = speed_after_slide(&slope, Vec3::new(8.0, 3.0, 38.0), &cfg);
        assert!(
            down > flat + 0.8,
            "downhill slide speed {down:.2} must beat flat slide {flat:.2} by >0.8"
        );
    }

    #[test]
    fn slide_off_ledge_becomes_airborne_keeping_momentum() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(64, 20, 200));
        // Upper platform top 3.0 m for z >= 30 m, lower floor top 1.0 m.
        w.fill_box(IVec3::new(0, 0, 120), IVec3::new(63, 11, 199), 1);
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(63, 3, 119), 1);
        let mut s = PlayerState::spawn(Vec3::new(8.0, 3.0, 38.0), 0.0, &cfg);
        for i in 0..60u32 {
            s = step(&s, &sprint_input(i), cfg.tick_dt(), &w, &cfg);
        }
        assert!(
            s.grounded && (s.pos.y - 3.0).abs() < 0.01,
            "on platform y={}",
            s.pos.y
        );
        let mut saw_airborne_momentum = false;
        for i in 60..140u32 {
            let mut inp = sprint_input(i);
            inp.slide = true;
            s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            if !s.grounded && s.move_state == MoveState::Airborne && hs(&s) > 6.5 {
                saw_airborne_momentum = true;
            }
        }
        assert!(
            saw_airborne_momentum,
            "slide off ledge must go airborne with momentum"
        );
    }

    #[test]
    fn low_ceiling_cancels_slide_but_higher_ceiling_allows_it() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(64, 20, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(63, 3, 119), 1); // floor top 1.0
        // Ceiling A (headroom 1.25 m > slide height 1.0): z 7.0..8.0 m.
        w.fill_box(IVec3::new(0, 9, 28), IVec3::new(63, 9, 31), 3);
        // Ceiling B (headroom 0.75 m < slide height): z 5.0..7.0 m, adjacent.
        w.fill_box(IVec3::new(0, 7, 20), IVec3::new(63, 7, 27), 3);
        let mut s = PlayerState::spawn(Vec3::new(8.0, 1.0, 20.0), 0.0, &cfg);
        for i in 0..90u32 {
            s = step(&s, &sprint_input(i), cfg.tick_dt(), &w, &cfg);
        }
        let mut saw_sliding_under_a = false;
        for i in 90..260u32 {
            let mut inp = sprint_input(i);
            inp.slide = true;
            s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            if s.move_state == MoveState::Sliding && s.pos.z > 7.0 && s.pos.z < 8.0 {
                saw_sliding_under_a = true;
            }
        }
        assert!(
            saw_sliding_under_a,
            "slide must fit under the 1.25 m ceiling"
        );
        assert_ne!(
            s.move_state,
            MoveState::Sliding,
            "low ceiling must cancel the slide"
        );
        assert!(
            s.pos.z > 7.0,
            "must not enter the 0.75 m ceiling segment, z={}",
            s.pos.z
        );
    }

    #[test]
    fn step_up_onto_half_metre_step_without_mantling() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 20, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        // Step top 1.5 m (0.5 m above floor), z 6.0..8.0 m, across the lane.
        w.fill_box(IVec3::new(36, 4, 24), IVec3::new(43, 5, 31), 4);
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 12.0), 0.0, &cfg);
        let mut saw_step_top = false;
        let mut saw_mantling = false;
        for i in 0..200u32 {
            s = step(&s, &sprint_input(i), cfg.tick_dt(), &w, &cfg);
            if (s.pos.y - 1.5).abs() < 0.01 && s.pos.z > 6.0 && s.pos.z < 8.0 {
                saw_step_top = true;
            }
            if s.move_state == MoveState::Mantling {
                saw_mantling = true;
            }
        }
        assert!(saw_step_top, "must step up onto the 0.5 m step");
        assert!(!saw_mantling, "step-height ledge uses step-up, not mantle");
    }

    #[test]
    fn grounded_walk_steps_onto_one_voxel_step_without_mantling() {
        let cfg = Config::default();
        let mut w = flat_world();
        // One-voxel step: layer y=4 (top 1.25 m, 0.25 m above the 1.0 m
        // floor), face at z=10.0 m, slab extending to z=5.0 m.
        w.fill_box(IVec3::new(36, 4, 20), IVec3::new(43, 4, 39), 4);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 12.0), 0.0, &cfg);
        let mut saw_mantling = false;
        for i in 0..60u32 {
            let mut inp = PlayerInput::neutral(i);
            inp.move_vec = Vec2::new(0.0, 1.0);
            s = step(&s, &inp, dt, &w, &cfg);
            if s.move_state == MoveState::Mantling {
                saw_mantling = true;
            }
        }
        assert!(
            !saw_mantling,
            "0.25 m rise is within step_height, no mantle"
        );
        assert!(
            (s.pos.y - 1.25).abs() < 1e-4,
            "must stand on the step top, y={}",
            s.pos.y
        );
        assert!(s.grounded);
        assert!(
            s.pos.z < 10.0 && s.pos.z > 5.0,
            "centre past the face, still on the slab, z={}",
            s.pos.z
        );
        assert_eq!(s.move_state, MoveState::Walk);
    }

    #[test]
    fn jump_tick_into_one_voxel_step_gets_no_step_assist() {
        let cfg = Config::default();
        let mut w = flat_world();
        // Same one-voxel step as above: top 1.25 m, face at z=10.0 m.
        w.fill_box(IVec3::new(36, 4, 20), IVec3::new(43, 4, 39), 4);
        let dt = cfg.tick_dt();
        // Sprint-speed approach, capsule front 0.10 m from the face: this
        // tick's -Z move (7.0 * dt = 0.117 m) would penetrate the step
        // voxel, so step-assist would engage were it allowed.
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.5), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -cfg.sprint_speed);
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(0.0, 1.0);
        inp.sprint = true;
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        // just_jumped denies step-assist: Z clamps to face + radius and
        // horizontal velocity is zeroed; Y is one jump tick of rise, not
        // a snap onto the 1.25 m step top.
        let want_y = 1.0 + (cfg.jump_speed() - cfg.gravity * dt) * dt;
        assert!(
            (out.pos.z - (10.0 + cfg.capsule_radius)).abs() < 1e-3,
            "blocked at the face, z={}",
            out.pos.z
        );
        assert_eq!(out.vel.z, 0.0);
        assert!(
            (out.pos.y - want_y).abs() < 1e-4,
            "pos.y {} want {want_y} (one jump tick, no snap to 1.25)",
            out.pos.y
        );
        assert!(out.pos.y < 1.25);
        assert!(out.vel.y > 0.0);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn mantle_onto_ledge_above_step_height() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 20, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        // Ledge top 2.5 m (1.5 m above floor): above step, within mantle.
        w.fill_box(IVec3::new(36, 4, 24), IVec3::new(43, 9, 31), 5);
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 12.0), 0.0, &cfg);
        let mut saw_mantling = false;
        let mut saw_top = false;
        for i in 0..240u32 {
            s = step(&s, &sprint_input(i), cfg.tick_dt(), &w, &cfg);
            if s.move_state == MoveState::Mantling {
                saw_mantling = true;
            }
            if (s.pos.y - 2.5).abs() < 0.01 && s.pos.z > 6.0 && s.pos.z < 8.0 && s.grounded {
                saw_top = true;
            }
        }
        assert!(saw_mantling, "1.5 m ledge must trigger a mantle");
        assert!(saw_top, "player must end up standing on the 2.5 m ledge");
    }

    #[test]
    fn wall_above_mantle_height_blocks() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        // Wall top 4.0 m (3.0 m above floor): above mantle height.
        w.fill_box(IVec3::new(36, 4, 24), IVec3::new(43, 15, 31), 5);
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 12.0), 0.0, &cfg);
        let mut saw_mantling = false;
        for i in 0..180u32 {
            s = step(&s, &sprint_input(i), cfg.tick_dt(), &w, &cfg);
            if s.move_state == MoveState::Mantling {
                saw_mantling = true;
            }
        }
        assert!(!saw_mantling);
        assert!(s.grounded);
        assert!((s.pos.y - 1.0).abs() < 0.01, "stays on floor y={}", s.pos.y);
        // Face at z=8.0; capsule centre stops at 8.0 + radius.
        assert!(s.pos.z > 8.3, "must stop at the wall, z={}", s.pos.z);
    }

    #[test]
    fn mantle_trigger_requires_wish_input() {
        // Same ledge as mantle_onto_ledge_above_step_height, but
        // with zero wish input the mantle trigger's wish gate
        // (wish_now_len > 0.1) rejects even on wall contact: the
        // body never enters Mantling and instead step-assist
        // climbs the voxel layers onto the ledge top.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 20, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        w.fill_box(IVec3::new(36, 4, 24), IVec3::new(43, 9, 31), 5);
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 8.6), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -5.0);
        let mut saw_mantling = false;
        for i in 0..30u32 {
            s = step(&s, &PlayerInput::neutral(i), cfg.tick_dt(), &w, &cfg);
            if s.move_state == MoveState::Mantling {
                saw_mantling = true;
            }
        }
        assert!(!saw_mantling, "no wish input must not trigger a mantle");
        assert_eq!(s.slide_timer, 0.0);
        assert!(s.grounded);
        assert!(
            (s.pos.y - 2.5).abs() < 0.01,
            "step-assist climbs to ledge top y={}",
            s.pos.y
        );
        assert!(
            (s.pos.z - 8.4).abs() < 1e-3,
            "stopped at face+radius on ledge top edge, z={}",
            s.pos.z
        );
    }

    #[test]
    fn mantle_trigger_wish_threshold_boundary() {
        // Trigger gate is wish_now_len > 0.1: weak wish 0.09
        // climbing the same ledge via step-assist never mantles,
        // while 0.11 mantles on wall contact like the full-wish case.
        let cfg = Config::default();
        let run = |wish_y: f32| {
            let mut w = VoxelGrid::empty(IVec3::new(80, 20, 80));
            w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
            w.fill_box(IVec3::new(36, 4, 24), IVec3::new(43, 9, 31), 5);
            let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 8.6), 0.0, &cfg);
            s.vel = Vec3::new(0.0, 0.0, -5.0);
            let mut saw_mantling = false;
            for i in 0..60u32 {
                let mut inp = PlayerInput::neutral(i);
                inp.move_vec = Vec2::new(0.0, wish_y);
                s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
                if s.move_state == MoveState::Mantling {
                    saw_mantling = true;
                }
            }
            (s, saw_mantling)
        };
        let (low, low_mantled) = run(0.09);
        assert!(!low_mantled, "wish 0.09 must not trigger a mantle");
        assert!(low.grounded);
        assert!(
            (low.pos.y - 2.5).abs() < 0.01,
            "step-assist top y={}",
            low.pos.y
        );

        let (_high, high_mantled) = run(0.11);
        assert!(high_mantled, "wish 0.11 must trigger a mantle on contact");
    }

    #[test]
    fn mantle_trigger_requires_wish_facing_wall() {
        // best_dot gate: wish must face the wall appreciably
        // (dot(normal, wish_dir) > 0.3). A mostly-strafe wish
        // (dot approx 0.11) contacts the ledge face but never
        // mantles; full forward wish on the same approach does.
        let cfg = Config::default();
        let run = |move_vec: Vec2| {
            let mut w = VoxelGrid::empty(IVec3::new(80, 20, 80));
            w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
            w.fill_box(IVec3::new(36, 4, 24), IVec3::new(43, 9, 31), 5);
            let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 8.6), 0.0, &cfg);
            s.vel = Vec3::new(-3.0, 0.0, -4.0);
            let mut saw_mantling = false;
            for i in 0..60u32 {
                let mut inp = PlayerInput::neutral(i);
                inp.move_vec = move_vec;
                s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
                if s.move_state == MoveState::Mantling {
                    saw_mantling = true;
                }
            }
            (s, saw_mantling)
        };
        let (low, low_mantled) = run(Vec2::new(1.0, 0.11));
        assert!(!low_mantled, "strafe-dominant wish must not trigger a mantle");
        assert!(low.grounded);

        let (_high, high_mantled) = run(Vec2::new(0.0, 1.0));
        assert!(high_mantled, "forward wish must trigger a mantle on contact");
    }

    #[test]
    fn grapple_los_blocked_by_wall_cancels_pull() {
        // Attached with the anchor across a wall from the eye
        // (eye in free space): the LOS term cancels the pull into
        // full Cooldown this tick, anchor untouched.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        w.fill_box(IVec3::new(36, 4, 32), IVec3::new(43, 15, 39), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 12.0), 0.0, &cfg);
        s.grapple.phase = GrapplePhase::Attached;
        s.grapple.anchor = Vec3::new(10.0, 2.62, 6.0);
        let mut inp = PlayerInput::neutral(1);
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Cooldown);
        assert_eq!(out.grapple.cooldown_timer, cfg.grapple_cooldown);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.grapple.anchor, Vec3::new(10.0, 2.62, 6.0));
        assert_eq!(out.vel, Vec3::ZERO);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn step_attach_sets_exact_anchor_and_pulls_same_tick() {
        // step() attach path (Ready + held + validate Ok): anchor is
        // the exact wall-face point at eye height, and the pull
        // acceleration already applies on the attach tick.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Attached);
        assert!(
            (out.grapple.anchor.x - 15.0).abs() < 1e-4,
            "anchor x={}",
            out.grapple.anchor.x
        );
        assert!(
            (out.grapple.anchor.y - 2.62).abs() < 1e-4,
            "anchor y={}",
            out.grapple.anchor.y
        );
        assert!(
            (out.grapple.anchor.z - 24.0).abs() < 1e-4,
            "anchor z={}",
            out.grapple.anchor.z
        );
        assert!((out.grapple.pull_timer - dt).abs() < 1e-6);
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - (-cfg.grapple_pull_speed * 3.0 * dt)).abs() < 1e-4,
            "vel.z {} want {}",
            out.vel.z,
            -cfg.grapple_pull_speed * 3.0 * dt
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn step_attach_while_sliding_composes_pull_with_slide_friction() {
        // The attach block requires only !mantling + Ready + held +
        // validate Ok (no sliding exclusion), so a sliding player
        // attaches and pulls on the same tick the slide continues:
        // slide timer ticks without restart (no sprint/slide input,
        // boost storage untouched), the sliding branch applies
        // linear friction first, then grapple accel is added after
        // the horizontal branch, and the move_state assignment keeps
        // Sliding while Attached.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Attached);
        assert!(
            (out.grapple.anchor.x - 15.0).abs() < 1e-4,
            "anchor x={}",
            out.grapple.anchor.x
        );
        assert!(
            (out.grapple.anchor.y - 2.62).abs() < 1e-4,
            "anchor y={}",
            out.grapple.anchor.y
        );
        assert!(
            (out.grapple.anchor.z - 24.0).abs() < 1e-4,
            "anchor z={}",
            out.grapple.anchor.z
        );
        assert!((out.grapple.pull_timer - dt).abs() < 1e-6);
        assert!((out.slide_timer - (0.5 - dt)).abs() < 1e-6);
        assert_eq!(out.slide_boost_speed, 7.7);
        let want_z = -(7.0 - 1.5 * dt) - cfg.grapple_pull_speed * 3.0 * dt;
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert_eq!(out.vel.y, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Sliding);
    }

    #[test]
    fn step_jump_while_attached_and_sliding_cancels_grapple_then_slide_jumps() {
        // Same-tick ordering: the Attached block's jump cancel term
        // runs before the jump block, so the grapple goes to
        // Cooldown at the full configured cooldown (no decrement
        // this tick: the cooldown tick-down already ran while
        // Attached), pull_timer resets, and grapple_accel stays
        // zero. The later slide-jump branch then caps horizontal
        // speed at sprint * slide_jump_cap_mult, clears the slide,
        // and sets vel.y = jump_speed (gravity subtracted later,
        // just_jumped gating the grounded clamp). Phase is now
        // Cooldown so the hard cap applies, but its limit equals
        // the slide-jump cap, leaving vel.z untouched.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        s.vel = Vec3::new(0.0, 0.0, -10.0);
        s.grapple.phase = GrapplePhase::Attached;
        s.grapple.anchor = Vec3::new(15.0, 2.62, 24.0);
        s.grapple.pull_timer = 0.0;
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Cooldown);
        assert_eq!(out.grapple.cooldown_timer, cfg.grapple_cooldown);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.grapple.anchor, Vec3::new(15.0, 2.62, 24.0));
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        assert_eq!(out.vel.x, 0.0);
        let want_z = -(cfg.sprint_speed * cfg.slide_jump_cap_mult);
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z} (-8.75)",
            out.vel.z
        );
        assert!(
            (out.vel.y - (cfg.jump_speed() - cfg.gravity * dt)).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            cfg.jump_speed() - cfg.gravity * dt
        );
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn step_attach_denied_when_out_of_range_or_cooling_down() {
        // step() attach block requires Ready phase + validate Ok:
        // aiming at sky stays Ready with zero anchor, and a
        // Cooldown-phase player aiming at a wall never attaches
        // (anchor sentinel untouched, timer just ticks down).
        let cfg = Config::default();
        let dt = cfg.tick_dt();

        let w = flat_world();
        let s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::Y;
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Ready);
        assert_eq!(out.grapple.anchor, Vec3::ZERO);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.vel, Vec3::ZERO);

        let mut w2 = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w2.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w2.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let mut s2 = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        s2.grapple.phase = GrapplePhase::Cooldown;
        s2.grapple.cooldown_timer = 1.0;
        s2.grapple.anchor = Vec3::new(1.0, 2.0, 3.0);
        let mut inp2 = PlayerInput::neutral(1);
        inp2.aim_dir = Vec3::NEG_Z;
        inp2.grapple_held = true;
        let out2 = step(&s2, &inp2, dt, &w2, &cfg);
        assert_eq!(out2.grapple.phase, GrapplePhase::Cooldown);
        assert!((out2.grapple.cooldown_timer - (1.0 - dt)).abs() < 1e-6);
        assert_eq!(out2.grapple.anchor, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(out2.vel, Vec3::ZERO);
        assert!(out2.grounded);
    }

    #[test]
    fn step_attach_denied_by_cooldown_timer_in_ready_phase() {
        // Ready phase alone is not enough: validate_grapple also
        // blocks when cooldown_timer > 0, and the step() cooldown
        // decrement only runs in Cooldown phase, so the timer is
        // untouched here and no attach happens.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        s.grapple.cooldown_timer = 0.5;
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Ready);
        assert_eq!(out.grapple.cooldown_timer, 0.5);
        assert_eq!(out.grapple.anchor, Vec3::ZERO);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.vel, Vec3::ZERO);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn airborne_ready_player_attaches_grapple() {
        // Attach block has no on_ground term: an airborne Ready
        // player with held valid aim attaches mid-air at the exact
        // wall anchor, pull accel applies same tick, gravity also
        // applies, ending ungrounded Airborne still Attached.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(15.0, 3.0, 26.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Attached);
        assert!(
            (out.grapple.anchor.x - 15.0).abs() < 1e-4,
            "anchor x={}",
            out.grapple.anchor.x
        );
        assert!(
            (out.grapple.anchor.y - 4.62).abs() < 1e-4,
            "anchor y={}",
            out.grapple.anchor.y
        );
        assert!(
            (out.grapple.anchor.z - 24.0).abs() < 1e-4,
            "anchor z={}",
            out.grapple.anchor.z
        );
        assert!((out.grapple.pull_timer - dt).abs() < 1e-6);
        assert_eq!(out.vel.x, 0.0);
        assert!(
            (out.vel.z - (-cfg.grapple_pull_speed * 3.0 * dt)).abs() < 1e-4,
            "vel.z {} want {}",
            out.vel.z,
            -cfg.grapple_pull_speed * 3.0 * dt
        );
        assert!((out.vel.y - (-cfg.gravity * dt)).abs() < 1e-4);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn step_grapple_attaches_through_water_slab_to_lakebed() {
        // Fresh attach through water (step()/validate_grapple
        // composition): the validate ray from eye + aim*capsule_radius
        // passes through non-solid water voxels and anchors on the
        // solid lakebed top, and the same-tick pull survives the
        // detach-distance and LOS cancel checks.
        //
        // Geometry (voxel = 0.25 m): floor y<4 tops at 1.0 m; water
        // slab (32,4,96)-(47,7,103) spans x 8..12 m, y 1..2 m,
        // z 24..26 m. Spawn (10,1,26) gives eye (10,2.62,26); aim
        // (0,-1,-1) normalized is (0,-0.7071068,-0.7071068), so the
        // validate origin is eye + aim*0.4 = (10, 2.3371573,
        // 25.7171573). Reaching the lakebed top y=1.0 takes
        // t = (2.3371573-1.0)/0.7071068 = 1.891026, hence anchor
        // z = 25.7171573 - 0.7071068*1.891026 = 25.7171573-1.3371573
        // = 24.38 (equal y/z slopes make dz == dy). The ray enters
        // the water top y=2.0 at z=25.38 and crosses only non-solid
        // water until the bed. Pre-move in_water is false: the torso
        // probes (pos.y+0.3/+0.9) at z=26 land in voxel z=104, just
        // outside the slab (96..=103), so dry gravity applies and no
        // water drag scales the pull.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(
            IVec3::new(32, 4, 96),
            IVec3::new(47, 7, 103),
            crate::voxel::WATER_PALETTE_ID,
        );
        // A voxel on the ray path inside the slab is water and
        // pass-through; the bed voxel under the anchor is solid.
        assert_eq!(
            w.palette_at(IVec3::new(40, 6, 99)),
            crate::voxel::WATER_PALETTE_ID
        );
        assert!(!w.is_solid(IVec3::new(40, 6, 99)));
        assert!(w.is_solid(IVec3::new(40, 3, 97)));
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(10.0, 1.0, 26.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::new(0.0, -1.0, -1.0).normalize();
        inp.grapple_held = true;

        let (v, anchor) = validate_grapple(&s, &inp, &w, &cfg);
        assert_eq!(v, GrappleVerdict::Ok);
        let a = anchor.expect("anchor on lakebed through water");
        assert!((a.x - 10.0).abs() < 1e-3, "anchor x={}", a.x);
        assert!((a.y - 1.0).abs() < 1e-3, "anchor y={}", a.y);
        assert!((a.z - 24.38).abs() < 1e-3, "anchor z={}", a.z);

        // No same-tick cancel: detach distance from pos+(0,1,0) is
        // sqrt((1.0-2.0)^2 + (24.38-26.0)^2) = sqrt(1+1.62^2)
        // = 1.904 > grapple_detach_dist (1.5), and the LOS ray from
        // the eye hits the bed exactly at the anchor (1.62*sqrt(2)
        // away), so hit.dist < dist-0.25 is false.
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Attached);
        assert_eq!(out.grapple.anchor, a);
        assert!((out.grapple.pull_timer - dt).abs() < 1e-6);

        // Pull dir eye->anchor is (0,-0.7071068,-0.7071068); grapple
        // accel adds dir*3*grapple_pull_speed*dt = dir*1.0 this tick
        // (no water drag: in_water is false pre-move), then dry
        // gravity subtracts 20*dt from vel.y. The grounded vel.y
        // clamp is exempt while Attached, so pre-integration vel.y
        // is -0.7071068-0.3333333 = -1.0404401; the Y integration is
        // then blocked by the lakebed (move_axis clamps pos.y to
        // the 1.0 m face and zeroes vel.y), while z moves freely.
        assert_eq!(out.vel.x, 0.0);
        let want_hs = -cfg.grapple_pull_speed * 3.0 * dt * std::f32::consts::FRAC_1_SQRT_2;
        assert!(
            (out.vel.z - want_hs).abs() < 1e-3,
            "vel.z {} want {want_hs}",
            out.vel.z
        );
        assert_eq!(out.vel.y, 0.0);
        assert!((out.pos.x - 10.0).abs() < 1e-3, "pos x={}", out.pos.x);
        assert!((out.pos.y - 1.0).abs() < 1e-3, "pos y={}", out.pos.y);
        let want_z = 26.0 + want_hs * dt;
        assert!(
            (out.pos.z - want_z).abs() < 1e-3,
            "pos.z {} want {want_z}",
            out.pos.z
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn grounded_lakebed_jump_swimup_clamps_to_cap() {
        // Grounded jump on the lakebed: jump velocity is set, then
        // the water branch adds swim-up and clamps vel.y to exactly
        // +2.4 this tick; the body remains grounded (probe tolerance).
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.y, 2.4);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert_eq!(out.slide_timer, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn water_swimup_clamp_exempt_while_grapple_attached() {
        // The +2.4 swim-up clamp is skipped while grapple-attached:
        // submerged at vel.y=5 with held grapple and no jump input
        // (jump would cancel the grapple), vel.y only takes the
        // buoyant gravity subtraction this tick.
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.6, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 5.0, 0.0);
        s.grapple.phase = GrapplePhase::Attached;
        s.grapple.anchor = Vec3::new(10.0, 3.22, 0.0);
        let mut inp = PlayerInput::neutral(1);
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Attached);
        assert!(
            (out.vel.y - (5.0 - cfg.gravity * 0.22 * dt)).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            5.0 - cfg.gravity * 0.22 * dt
        );
        // Grapple accel lands, then water drag scales it this tick.
        let want_z = -cfg.grapple_pull_speed * 3.0 * dt * (-1.1 * dt).exp();
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert_eq!(out.vel.x, 0.0);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn submerged_airborne_jump_swims_up_without_dry_jump() {
        // Airborne submerged with jump held: the dry jump block is
        // skipped (not grounded), leaving only swim-up accel minus
        // buoyant gravity this tick — vel.y = (16 - 0.22*gravity)*dt.
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(10.0, 1.6, 10.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        let want_y = (16.0 - cfg.gravity * 0.22) * dt;
        assert!(
            (out.vel.y - want_y).abs() < 1e-4,
            "vel.y {} want {want_y}",
            out.vel.y
        );
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert_eq!(out.slide_timer, 0.0);
        assert!(out.pos.y > 1.6, "rising pos.y={}", out.pos.y);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn lakebed_jump_cancels_grapple_before_swimup_clamp() {
        // Ordering: the attached-block jump term cancels the
        // grapple (full cooldown) before the grounded jump sets
        // vel.y, so the water swim-up clamp applies (cap 2.4)
        // instead of the attached exemption.
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(
            IVec3::new(0, 4, 0),
            IVec3::new(159, 7, 159),
            crate::voxel::WATER_PALETTE_ID,
        );
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.grapple.phase = GrapplePhase::Attached;
        s.grapple.anchor = Vec3::new(10.0, 2.62, 0.0);
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        inp.grapple_held = true;
        let out = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Cooldown);
        assert_eq!(out.grapple.cooldown_timer, cfg.grapple_cooldown);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.vel.y, 2.4);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn mantling_blocks_grapple_attach() {
        // Attach block requires !mantling: even Ready + held + a
        // valid wall aim (the #235 geometry), a mantling body does
        // not attach — scripted mantle velocity runs instead.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        s.move_state = MoveState::Mantling;
        s.slide_timer = 0.3;
        s.slide_boost_speed = 2.0;
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Ready);
        assert_eq!(out.grapple.anchor, Vec3::ZERO);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(
            (out.vel.y - (1.0 / (0.3 - dt))).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            1.0 / (0.3 - dt)
        );
        assert!((out.slide_timer - (0.3 - dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Mantling);
    }

    #[test]
    fn dead_ready_player_never_attaches_grapple() {
        // Death early-return precedes the attach block: a dead
        // Ready-phase player with held valid aim stays Ready,
        // anchor untouched, velocity zeroed, slide cleared.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        s.alive = false;
        s.vel = Vec3::new(1.0, 2.0, 3.0);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::NEG_Z;
        inp.grapple_held = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.pos, s.pos);
        assert_eq!(out.vel, Vec3::ZERO);
        assert_eq!(out.grapple.phase, GrapplePhase::Ready);
        assert_eq!(out.grapple.anchor, Vec3::ZERO);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.grapple.cooldown_timer, 0.0);
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Dead);
    }

    #[test]
    fn mantling_blocks_slide_restart() {
        // Slide start requires !mantling: a mantling body at sprint
        // speed with slide held does not restart a slide — the
        // mantle timer just ticks down and boost storage (ledge
        // top) is untouched while creep velocity runs.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.move_state = MoveState::Mantling;
        s.slide_timer = 0.3;
        s.slide_boost_speed = 2.0;
        s.grounded = true;
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let mut inp = PlayerInput::neutral(1);
        inp.sprint = true;
        inp.move_vec = Vec2::new(0.0, 1.0);
        inp.slide = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert!((out.slide_timer - (0.3 - dt)).abs() < 1e-6);
        assert_eq!(out.slide_boost_speed, 2.0);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, -0.6);
        assert!(
            (out.vel.y - (1.0 / (0.3 - dt))).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            1.0 / (0.3 - dt)
        );
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Mantling);
    }

    #[test]
    fn mantling_blocks_jump_input() {
        // Jump block requires !mantling: a mantling body with jump
        // held does not fire a jump — scripted mantle velocity runs
        // instead (vel.y is rise/remaining, well below a fired jump's
        // first-tick jump_speed-gravity*dt), slide_timer only ticks
        // the mantle decrement, and boost storage (ledge top) is
        // untouched.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.move_state = MoveState::Mantling;
        s.slide_timer = 0.3;
        s.slide_boost_speed = 2.0;
        let mut inp = PlayerInput::neutral(1);
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(
            (out.vel.y - (1.0 / (0.3 - dt))).abs() < 1e-4,
            "vel.y {} want {}",
            out.vel.y,
            1.0 / (0.3 - dt)
        );
        assert!(
            out.vel.y < cfg.jump_speed(),
            "vel.y {} must stay below jump_speed {} (a fired jump would end at {})",
            out.vel.y,
            cfg.jump_speed(),
            cfg.jump_speed() - cfg.gravity * dt
        );
        assert!((out.slide_timer - (0.3 - dt)).abs() < 1e-6);
        assert_eq!(out.slide_boost_speed, 2.0);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Mantling);
    }

    #[test]
    fn airborne_slide_input_does_not_start_slide() {
        // Slide start requires on_ground: airborne at sprint speed
        // with slide held, no slide starts (timer/boost stay zero)
        // and only gravity applies this tick.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 3.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let mut inp = PlayerInput::neutral(1);
        inp.sprint = true;
        inp.move_vec = Vec2::new(0.0, 1.0);
        inp.slide = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, -7.0);
        assert!((out.vel.y - (-cfg.gravity * dt)).abs() < 1e-6);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn snap_down_to_lower_floor_after_crossing_edge() {
        // Grounded step-down: crossing from the 1.25 m upper floor
        // onto the 1.0 m lower floor, the grounded recompute snaps
        // pos.y to the lower top and zeroes vel.y this same tick
        // (gap 0.25 within step_height + 0.05), staying grounded.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 16, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 39), 1); // lower top 1.0
        w.fill_box(IVec3::new(0, 0, 40), IVec3::new(79, 4, 79), 1); // upper top 1.25
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.25, 10.05), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -5.0);
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        assert!(out.pos.z < 10.0, "crossed the edge, z={}", out.pos.z);
        assert_eq!(out.pos.y, 1.0);
        assert_eq!(out.vel.y, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn snap_down_refused_beyond_step_height_gap() {
        // Boundary complement: crossing onto a floor 1.0 m below
        // (gap beyond step_height + 0.05) does not snap this tick —
        // pos.y stays at the upper top, vel.y clamped pre-move,
        // body ungrounded Airborne over the lower floor.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 16, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 39), 1); // lower top 1.0
        w.fill_box(IVec3::new(0, 0, 40), IVec3::new(79, 7, 79), 1); // upper top 2.0
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 2.0, 10.05), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -5.0);
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(0.0, 1.0);
        let out = step(&s, &inp, dt, &w, &cfg);
        assert!(out.pos.z < 10.0, "crossed the edge, z={}", out.pos.z);
        assert_eq!(out.pos.y, 2.0);
        assert_eq!(out.vel.y, 0.0);
        let blend = 1.0 - (-1.2 * dt).exp();
        let want_z = -5.0 + (5.0 - cfg.walk_speed) * blend;
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn snap_down_refused_on_jump_tick() {
        // Same 0.25 m crossing as the snap-down pin, but jump
        // fires this tick: just_jumped blocks the snap-down
        // branch, so the body rises from the upper top over the
        // lower floor Airborne instead of snapping down.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 16, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 39), 1); // lower top 1.0
        w.fill_box(IVec3::new(0, 0, 40), IVec3::new(79, 4, 79), 1); // upper top 1.25
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.25, 10.05), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -5.0);
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(0.0, 1.0);
        inp.jump = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert!(out.pos.z < 10.0, "crossed the edge, z={}", out.pos.z);
        let want_y = 1.25 + (cfg.jump_speed() - cfg.gravity * dt) * dt;
        assert!(
            (out.pos.y - want_y).abs() < 1e-4,
            "pos.y {} want {want_y}",
            out.pos.y
        );
        // Air control: proj 5 < target sprint 7, so one tick adds
        // (7-5) * (1 - exp(-air_control*10*dt)) along wish (-Z).
        let blend = 1.0 - (-(cfg.air_control * 10.0) * dt).exp();
        let want_z = -5.0 - (cfg.sprint_speed - 5.0) * blend;
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Airborne);
    }

    #[test]
    fn slide_start_requires_sprinting_not_just_speed() {
        // Above the 80% speed gate but without sprint input/active,
        // slide start is denied by the sprinting term: timer and
        // boost stay zero, and grounded aligned overspeed decays
        // toward the walk target at the momentum rate.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -7.0);
        let mut inp = PlayerInput::neutral(1);
        inp.move_vec = Vec2::new(0.0, 1.0);
        inp.slide = true;
        let out = step(&s, &inp, dt, &w, &cfg);
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        let blend = 1.0 - (-1.2 * dt).exp();
        let want_z = -7.0 + (7.0 - cfg.walk_speed) * blend;
        assert!(
            (out.vel.z - want_z).abs() < 1e-4,
            "vel.z {} want {want_z}",
            out.vel.z
        );
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn ceiling_hit_zeroes_vertical_velocity() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        // Ceiling underside at y=3.0 (2.0 m headroom: fits standing, not jump).
        w.fill_box(IVec3::new(32, 12, 32), IVec3::new(47, 15, 47), 3);
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        let mut saw_ceiling_zero = false;
        let mut max_head = 0.0f32;
        for i in 0..120u32 {
            let mut inp = PlayerInput::neutral(i);
            inp.jump = i == 0;
            s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            max_head = max_head.max(s.pos.y + cfg.capsule_height);
            if !s.grounded && s.vel.y == 0.0 && s.pos.y > 1.05 && i > 0 {
                saw_ceiling_zero = true;
            }
        }
        assert!(saw_ceiling_zero, "ceiling hit must zero vy while airborne");
        assert!(
            max_head <= 3.0 + 1e-3,
            "head must not pass ceiling underside, max {max_head}"
        );
    }

    #[test]
    fn no_tunneling_at_high_fall_speed() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1); // floor top 1.0
        // One-voxel-thick platform (top 2.25 m) floating over the floor.
        w.fill_box(IVec3::new(36, 8, 36), IVec3::new(43, 8, 43), 5);
        let mut s = PlayerState::spawn(Vec3::new(10.0, 8.0, 10.0), 0.0, &cfg);
        s.vel.y = -60.0; // ~2.4 voxels per tick at 60 Hz
        let mut min_over_platform = f32::INFINITY;
        for i in 0..120u32 {
            s = step(&s, &PlayerInput::neutral(i), cfg.tick_dt(), &w, &cfg);
            if s.pos.x > 9.0 && s.pos.x < 11.0 && s.pos.z > 9.0 && s.pos.z < 11.0 {
                min_over_platform = min_over_platform.min(s.pos.y);
            }
        }
        assert!(
            min_over_platform >= 2.25 - 1e-3,
            "tunneled platform, min y {min_over_platform}"
        );
        assert!(
            s.grounded && (s.pos.y - 2.25).abs() < 0.01,
            "lands on platform y={}",
            s.pos.y
        );
    }

    #[test]
    fn penetration_recovery_pushes_out_of_floor_and_wall() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        // Spawn sunk 0.2 m into the floor.
        let mut s = PlayerState::spawn(Vec3::new(10.0, 0.8, 10.0), 0.0, &cfg);
        for i in 0..10u32 {
            s = step(&s, &PlayerInput::neutral(i), cfg.tick_dt(), &w, &cfg);
        }
        assert!(s.pos.y >= 0.99, "depenetrated from floor, y={}", s.pos.y);
        assert!(s.grounded);

        // Spawn overlapping a wall by 0.2 m from the side (face at x=10.0).
        w.fill_box(IVec3::new(40, 4, 36), IVec3::new(43, 11, 43), 5);
        let mut s = PlayerState::spawn(Vec3::new(9.8, 1.0, 10.0), 0.0, &cfg);
        for i in 0..10u32 {
            s = step(&s, &PlayerInput::neutral(i), cfg.tick_dt(), &w, &cfg);
        }
        assert!(s.pos.x <= 9.6 + 1e-3, "pushed out of wall, x={}", s.pos.x);
    }

    #[test]
    fn depenetrate_one_tick_exact_push_out_floor_and_wall() {
        // One-tick exact depenetration (cf. the loose multi-tick
        // recovery test above): sunk 0.2 m into the floor pushes
        // straight up to the floor top; overlapping the wall face
        // by 0.2 m pushes straight back to face-minus-radius.
        let cfg = Config::default();
        let dt = cfg.tick_dt();

        let w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        let mut w = w;
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        let sunk = PlayerState::spawn(Vec3::new(10.0, 0.8, 10.0), 0.0, &cfg);
        let out = step(&sunk, &PlayerInput::neutral(0), dt, &w, &cfg);
        assert!((out.pos.y - 1.0).abs() < 1e-4, "pos.y {} want 1.0", out.pos.y);
        assert_eq!(out.vel, Vec3::ZERO);
        assert!(out.grounded);

        w.fill_box(IVec3::new(40, 4, 36), IVec3::new(43, 11, 43), 5);
        let overlapped = PlayerState::spawn(Vec3::new(9.8, 1.0, 10.0), 0.0, &cfg);
        let out = step(&overlapped, &PlayerInput::neutral(0), dt, &w, &cfg);
        assert!(
            (out.pos.x - 9.6).abs() < 1e-4,
            "pos.x {} want 9.6",
            out.pos.x
        );
        assert_eq!(out.pos.y, 1.0);
        assert_eq!(out.pos.z, 10.0);
        assert_eq!(out.vel, Vec3::ZERO);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn depenetrate_zeroes_velocity_toward_wall() {
        // Same wall overlap as the exact-push pin, but moving into
        // the wall: depenetration zeroes the into-wall velocity
        // component it exits against, so the tick ends at rest.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        w.fill_box(IVec3::new(40, 4, 36), IVec3::new(43, 11, 43), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(9.8, 1.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(2.0, 0.0, 0.0);
        let out = step(&s, &PlayerInput::neutral(0), dt, &w, &cfg);
        assert!(
            (out.pos.x - 9.6).abs() < 1e-4,
            "pos.x {} want 9.6",
            out.pos.x
        );
        assert_eq!(out.vel, Vec3::ZERO);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn depenetrate_preserves_velocity_away_from_wall() {
        // Complement of the into-wall zeroing pin: moving away
        // from the centroid side, depenetration leaves vel.x
        // untouched (only ground-stop friction decays it this tick).
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        w.fill_box(IVec3::new(40, 4, 36), IVec3::new(43, 11, 43), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(9.8, 1.0, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(-2.0, 0.0, 0.0);
        let out = step(&s, &PlayerInput::neutral(0), dt, &w, &cfg);
        let want_vx = -2.0 * (-10.0 * dt).exp();
        assert!(
            (out.vel.x - want_vx).abs() < 1e-4,
            "vel.x {} want {want_vx}",
            out.vel.x
        );
        assert!(
            (out.pos.x - (9.6 + want_vx * dt)).abs() < 1e-4,
            "pos.x {} want {}",
            out.pos.x,
            9.6 + want_vx * dt
        );
        assert_eq!(out.vel.y, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn depenetrate_preserves_upward_velocity_out_of_floor() {
        // Sunk spawn moving up: depenetration pushes straight up
        // to the floor top and preserves vel.y (zeroing only fires
        // for velocity into the exited solid); gravity then
        // applies for the tick and the probe tolerance still
        // reports grounded over the floor.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 0.8, 10.0), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 3.0, 0.0);
        let out = step(&s, &PlayerInput::neutral(0), dt, &w, &cfg);
        let want_vy = 3.0 - cfg.gravity * dt;
        assert!(
            (out.pos.y - (1.0 + want_vy * dt)).abs() < 1e-4,
            "pos.y {} want {}",
            out.pos.y,
            1.0 + want_vy * dt
        );
        assert!(
            (out.vel.y - want_vy).abs() < 1e-4,
            "vel.y {} want {want_vy}",
            out.vel.y
        );
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.z, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn depenetrate_z_push_preserves_away_velocity() {
        // Z-axis depenetration: overlapping the wall's south face
        // by 0.2 m pushes straight back (+Z) to face+radius; the
        // away-from-wall velocity is preserved (only ground-stop
        // friction decays it this tick).
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        w.fill_box(IVec3::new(36, 4, 32), IVec3::new(43, 11, 39), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.2), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, 2.0);
        let out = step(&s, &PlayerInput::neutral(0), dt, &w, &cfg);
        let want_vz = 2.0 * (-10.0 * dt).exp();
        assert!(
            (out.pos.z - (10.4 + want_vz * dt)).abs() < 1e-4,
            "pos.z {} want {}",
            out.pos.z,
            10.4 + want_vz * dt
        );
        assert!(
            (out.vel.z - want_vz).abs() < 1e-4,
            "vel.z {} want {want_vz}",
            out.vel.z
        );
        assert_eq!(out.pos.x, 10.0);
        assert_eq!(out.pos.y, 1.0);
        assert_eq!(out.vel.x, 0.0);
        assert_eq!(out.vel.y, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn depenetrate_z_push_zeroes_velocity_toward_wall() {
        // Z-axis complement of the into-wall zeroing pin: moving
        // into the south wall face, depenetration pushes straight
        // back to face+radius and zeroes vel.z this tick.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        w.fill_box(IVec3::new(36, 4, 32), IVec3::new(43, 11, 39), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.2), 0.0, &cfg);
        s.vel = Vec3::new(0.0, 0.0, -2.0);
        let out = step(&s, &PlayerInput::neutral(0), dt, &w, &cfg);
        assert!(
            (out.pos.z - 10.4).abs() < 1e-4,
            "pos.z {} want 10.4",
            out.pos.z
        );
        assert_eq!(out.pos.x, 10.0);
        assert_eq!(out.pos.y, 1.0);
        assert_eq!(out.vel, Vec3::ZERO);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn depenetrate_no_free_candidate_leaves_position() {
        // Full-map ceiling overhead: every depenetration push
        // candidate lands in a solid (down into floor, sideways
        // still under the slab), so position is left exactly as
        // spawned; the slide still cancels via the low-ceiling rule.
        let cfg = Config::default();
        let mut w = flat_world();
        w.fill_box(IVec3::new(0, 7, 0), IVec3::new(159, 8, 159), 5);
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.slide_timer = 0.5;
        s.slide_boost_speed = 7.7;
        s.grounded = true;
        s.move_state = MoveState::Sliding;
        let out = step(&s, &PlayerInput::neutral(1), dt, &w, &cfg);
        assert_eq!(out.pos, Vec3::new(10.0, 1.0, 10.0));
        assert_eq!(out.vel, Vec3::ZERO);
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn depenetrate_corner_overlap_no_candidate_leaves_position() {
        // Corner overlap (sunk in floor and into wall at once):
        // every single-axis push still lands in a solid (west
        // push still in floor, up push still in wall, south push
        // still in wall), so depenetration leaves the penetrated
        // position exactly as spawned this tick.
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(80, 24, 80));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(79, 3, 79), 1);
        w.fill_box(IVec3::new(40, 4, 36), IVec3::new(43, 11, 43), 5);
        let dt = cfg.tick_dt();
        let s = PlayerState::spawn(Vec3::new(9.8, 0.8, 10.0), 0.0, &cfg);
        let out = step(&s, &PlayerInput::neutral(0), dt, &w, &cfg);
        assert_eq!(out.pos, Vec3::new(9.8, 0.8, 10.0));
        assert_eq!(out.vel, Vec3::ZERO);
        assert!(out.grounded);
        assert_eq!(out.move_state, MoveState::Walk);
    }

    #[test]
    fn grapple_attach_pull_and_release_cancel() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        // Tall wall spanning z voxels 80..95 (20..24 m); the face toward
        // the player at z=26 is z=24.0.
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(0);
        // Aim 45 degrees up at the wall: a representative grapple anchor
        // above the player, whose pull lifts off against gravity.
        inp.aim_dir = Vec3::new(0.0, 1.0, -1.0).normalize();
        inp.grapple_held = true;
        s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
        assert_eq!(
            s.grapple.phase,
            GrapplePhase::Attached,
            "must attach to the wall"
        );
        let anchor = s.grapple.anchor;
        assert!(
            (anchor.z - 24.0).abs() < 0.3,
            "anchor on wall face z={}",
            anchor.z
        );
        // Hold the pull: must gain speed toward the anchor (stop as soon
        // as it is fast, before the proximity cancel far below matters).
        let mut gained = false;
        for i in 1..40u32 {
            inp.seq = i;
            s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
            if s.vel.length() > 8.0 {
                gained = true;
                break;
            }
        }
        assert!(gained, "grapple pull must accelerate the player");
        // Release cancels into cooldown with momentum kept (not zeroed).
        inp.grapple_held = false;
        inp.seq = 99;
        let pre_speed = hs(&s);
        s = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
        assert_eq!(s.grapple.phase, GrapplePhase::Cooldown);
        assert!((s.grapple.cooldown_timer - cfg.grapple_cooldown).abs() < 0.1);
        assert!(hs(&s) > 0.5 || pre_speed <= 0.5, "release keeps momentum");
    }

    #[test]
    fn grapple_cooldown_expires_exactly_at_zero() {
        // Cooldown decrement uses <= 0 expiry: a timer exactly equal
        // to this tick's dt re-readies the grapple in the same step,
        // while a full extra tick of timer remains in Cooldown.
        let cfg = Config::default();
        let w = flat_world();
        let dt = cfg.tick_dt();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.grapple.phase = GrapplePhase::Cooldown;
        s.grapple.cooldown_timer = dt;
        let out = step(&s, &PlayerInput::neutral(0), dt, &w, &cfg);
        assert_eq!(out.grapple.phase, GrapplePhase::Ready);
        assert_eq!(out.grapple.cooldown_timer, 0.0);

        let mut s2 = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s2.grapple.phase = GrapplePhase::Cooldown;
        s2.grapple.cooldown_timer = dt * 2.0;
        let out2 = step(&s2, &PlayerInput::neutral(0), dt, &w, &cfg);
        assert_eq!(out2.grapple.phase, GrapplePhase::Cooldown);
        assert!((out2.grapple.cooldown_timer - dt).abs() < 1e-6);
    }

    #[test]
    fn grapple_cancel_rules() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        // Wall between spawn point and the anchor: LOS blocked.
        w.fill_box(IVec3::new(56, 4, 56), IVec3::new(63, 15, 63), 5);
        let attached = |anchor: Vec3, pull_timer: f32| -> PlayerState {
            let mut s = PlayerState::spawn(Vec3::new(15.0, 1.0, 15.0), 0.0, &cfg);
            s.grapple.phase = GrapplePhase::Attached;
            s.grapple.anchor = anchor;
            s.grapple.pull_timer = pull_timer;
            s.vel = Vec3::new(0.0, 0.0, -5.0);
            s
        };
        let held = |seq: u32| -> PlayerInput {
            let mut inp = PlayerInput::neutral(seq);
            inp.grapple_held = true;
            inp
        };

        // LOS blocked: anchor on the far side of the wall column.
        let s = step(
            &attached(Vec3::new(17.0, 2.0, 13.0), 0.0),
            &held(1),
            cfg.tick_dt(),
            &w,
            &cfg,
        );
        assert_eq!(
            s.grapple.phase,
            GrapplePhase::Cooldown,
            "LOS blocked must cancel"
        );

        // Jump press cancels (open sky anchor, LOS clear).
        let mut inp = held(2);
        inp.jump = true;
        let s = step(
            &attached(Vec3::new(15.0, 12.0, 10.0), 0.0),
            &inp,
            cfg.tick_dt(),
            &w,
            &cfg,
        );
        assert_eq!(
            s.grapple.phase,
            GrapplePhase::Cooldown,
            "jump must cancel grapple"
        );

        // Timeout cancels.
        let s = step(
            &attached(Vec3::new(15.0, 12.0, 10.0), 1.49),
            &held(3),
            cfg.tick_dt(),
            &w,
            &cfg,
        );
        assert_eq!(
            s.grapple.phase,
            GrapplePhase::Cooldown,
            "timeout must cancel grapple"
        );

        // Within detach distance of the anchor cancels.
        let close = attached(Vec3::new(15.0, 2.62, 14.0), 0.0);
        let s = step(&close, &held(4), cfg.tick_dt(), &w, &cfg);
        assert_eq!(
            s.grapple.phase,
            GrapplePhase::Cooldown,
            "proximity must cancel grapple"
        );

        // Death cancels.
        let mut dead = attached(Vec3::new(15.0, 12.0, 10.0), 0.0);
        dead.alive = false;
        let s = step(&dead, &held(5), cfg.tick_dt(), &w, &cfg);
        assert_eq!(
            s.grapple.phase,
            GrapplePhase::Cooldown,
            "death must cancel grapple"
        );
        assert_eq!(s.vel, Vec3::ZERO);

        // Cooldown rejects a fresh attach attempt via validate_grapple
        // (on a living state, since validate checks death first).
        let mut revived = s;
        revived.alive = true;
        let (v, _) = validate_grapple(&revived, &held(6), &w, &cfg);
        assert_eq!(v, GrappleVerdict::OnCooldown);
    }

    #[test]
    fn dead_step_clears_motion_and_slide_state() {
        // Early return on death: velocity zeroed, slide cleared,
        // grounded/airborne state forced to Dead, position untouched,
        // and an Attached grapple converts to Cooldown at the full
        // configured cooldown. A pre-existing Cooldown timer is NOT
        // reset (the early return precedes the cooldown tick-down).
        let cfg = Config::default();
        let w = flat_world();
        let mut s = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s.alive = false;
        s.vel = Vec3::new(1.0, 2.0, 3.0);
        s.grapple.phase = GrapplePhase::Attached;
        s.grapple.anchor = Vec3::new(10.0, 5.0, 10.0);
        s.grapple.pull_timer = 0.7;
        s.slide_timer = 0.4;
        s.slide_boost_speed = 9.0;
        s.grounded = true;
        let out = step(&s, &PlayerInput::neutral(0), cfg.tick_dt(), &w, &cfg);
        assert_eq!(out.vel, Vec3::ZERO);
        assert_eq!(out.pos, s.pos);
        assert_eq!(out.grapple.phase, GrapplePhase::Cooldown);
        assert_eq!(out.grapple.cooldown_timer, cfg.grapple_cooldown);
        assert_eq!(out.grapple.pull_timer, 0.0);
        assert_eq!(out.slide_timer, 0.0);
        assert_eq!(out.slide_boost_speed, 0.0);
        assert!(!out.grounded);
        assert_eq!(out.move_state, MoveState::Dead);

        let mut s2 = PlayerState::spawn(Vec3::new(10.0, 1.0, 10.0), 0.0, &cfg);
        s2.alive = false;
        s2.grapple.phase = GrapplePhase::Cooldown;
        s2.grapple.cooldown_timer = 2.0;
        let out2 = step(&s2, &PlayerInput::neutral(0), cfg.tick_dt(), &w, &cfg);
        assert_eq!(out2.grapple.phase, GrapplePhase::Cooldown);
        assert_eq!(out2.grapple.cooldown_timer, 2.0);
    }

    #[test]
    fn spawn_defaults_match_config() {
        // spawn() seeds health/shield from cfg (not literals), Walk
        // state, ready grapple, zeroed motion/slide, ungrounded alive.
        let cfg = Config {
            max_health: 37.0,
            max_shield: 11.0,
            ..Config::default()
        };
        let s = PlayerState::spawn(Vec3::new(1.0, 2.0, 3.0), 0.7, &cfg);
        assert_eq!(s.pos, Vec3::new(1.0, 2.0, 3.0));
        assert_eq!(s.vel, Vec3::ZERO);
        assert_eq!(s.yaw, 0.7);
        assert_eq!(s.pitch, 0.0);
        assert_eq!(s.health, 37.0);
        assert_eq!(s.shield, 11.0);
        assert_eq!(s.move_state, MoveState::Walk);
        assert_eq!(s.grapple.phase, GrapplePhase::Ready);
        assert_eq!(s.grapple.anchor, Vec3::ZERO);
        assert_eq!(s.grapple.pull_timer, 0.0);
        assert_eq!(s.grapple.cooldown_timer, 0.0);
        assert!(!s.grounded);
        assert!(s.alive);
        assert_eq!(s.slide_timer, 0.0);
        assert_eq!(s.slide_boost_speed, 0.0);
        let eye = s.eye_pos();
        assert_eq!(eye.x, 1.0);
        assert!((eye.y - 3.62).abs() < 1e-6);
        assert_eq!(eye.z, 3.0);
    }

    #[test]
    fn grapple_no_grapple_surface_rejected() {
        let cfg = Config::default();
        let mut w = VoxelGrid::empty(IVec3::new(120, 40, 120));
        w.fill_box(IVec3::new(0, 0, 0), IVec3::new(119, 3, 119), 1);
        w.fill_box(IVec3::new(48, 4, 80), IVec3::new(71, 23, 95), 5);
        for z in 80..=95 {
            for y in 4..=23 {
                for x in 48..=71 {
                    w.set_no_grapple(IVec3::new(x, y, z), true);
                }
            }
        }
        let s = PlayerState::spawn(Vec3::new(15.0, 1.0, 26.0), 0.0, &cfg);
        let mut inp = PlayerInput::neutral(1);
        inp.aim_dir = Vec3::new(0.0, 0.2, -1.0).normalize();
        inp.grapple_held = true;
        let (v, a) = validate_grapple(&s, &inp, &w, &cfg);
        assert_eq!(v, GrappleVerdict::NoGrappleSurface);
        assert!(a.is_none());
        let s2 = step(&s, &inp, cfg.tick_dt(), &w, &cfg);
        assert_ne!(s2.grapple.phase, GrapplePhase::Attached);
    }
}
