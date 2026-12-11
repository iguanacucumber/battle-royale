//! Chunk streaming / culling / LOD management (plan.md RENDERING:
//! VisibilityRange LOD, preset view distances Low 150 m / Medium
//! 250 m / High 400 m).
//!
//! # What upstream `render.rs` already does (rebased onto upstream main)
//!
//! `render::install` builds the static `WorldGrid`, creates ONE shared
//! `ChunkMaterial`, and at Startup `spawn_voxel_world` greedy-meshes
//! (`render::mesh_chunk(grid, min, max)`, chunk-local positions plus a
//! `Transform` at the chunk's world minimum) every non-empty chunk
//! whose centre is within the preset view distance of the FIXED
//! `ARENA_CENTER`, naming entities `chunk_<x>_<y>_<z>`. The grid is
//! `shared::voxel::build_active_map()` (the fixed test map, or the
//! live procedural `BR_MAP=procedural` map), so this streamer reads
//! chunk bounds from `WorldGrid` dims dynamically and covers either
//! map source without change.
//!
//! # The gap this module fills
//!
//! Nothing upstream follows the camera: no chunk streaming, no
//! despawn/respawn as the player moves, no `VisibilityRange` LOD
//! bands, no hysteresis, and no `ChunkCoord` bookkeeping. This module
//! adds exactly that layer, in `chunk_stream.rs` only (no edits to
//! upstream `render.rs`):
//!
//! - **Pure core** ([`ChunkStreamConfig`], [`chunk_coord_of`],
//!   [`desired_chunks`], [`LodBand`], …): no Bevy types, unit-tested.
//!   [`config_for_view_distance`] derives a config from a preset view
//!   distance in metres (load radius = ceil(view / 8 m chunk),
//!   unload = load + 2 chunks of hysteresis, LOD boundaries at
//!   view/3, 2·view/3, view rounded to whole metres). At the Low
//!   preset's 150 m that reproduces the original defaults exactly:
//!   19 chunks, LOD 50/100/150 m, hysteresis 16 m, checks every
//!   0.25 s. Non-finite, zero, or negative input falls back to
//!   those 150 m Low defaults.
//! - **Bevy layer** ([`install`]): a throttled `Update` system that
//!   finds the world camera, computes its chunk, adopts the
//!   statically-spawned upstream chunk entities (recognised by their
//!   `chunk_<x>_<y>_<z>` names, see [`parse_chunk_name`]) by inserting
//!   [`ChunkCoord`] + `VisibilityRange`, spawns missing desired
//!   chunks for real via upstream `render::mesh_chunk` on the shared
//!   `WorldGrid` with the shared `ChunkMaterial`, despawns chunks
//!   beyond the unload radius, and updates each managed chunk's
//!   `VisibilityRange` (Bevy 0.20.1 `VisibilityRange::abrupt`,
//!   `bevy_camera::visibility`, plugin provided by `CameraPlugin`
//!   in DefaultPlugins — verified in the 0.20.1 crate sources).
//!
//! Streaming is column-based: the desired set is an XZ disc of chunk
//! columns around the camera chunk, and every Y layer of a desired
//! column inside the grid is spawned (upstream `mesh_chunk` returns
//! empty for air layers, which are cached in the system state so
//! they are not re-meshed every tick). Entities spawned here are
//! named `chunk_<x>,<y>,<z>` per the slice brief; the adoption
//! parser accepts both that and upstream's underscore form.
//!
//! The streaming config follows the active quality preset (see
//! [`install`]): it is initialised from
//! `render::QualitySettings::view_distance()` and kept in sync by a
//! small observer system in this module whenever that resource's
//! preset changes (adapter probe, F2 key, or the settings menu —
//! upstream emits no preset-change signal, so the observer polls
//! and compares). A preset switch therefore takes effect on the
//! next throttled streaming pass (≤0.25 s).
//!
//! Known limits: LOD bands only cull via `VisibilityRange` — there
//! is no downsampled-LOD mesh yet (all bands use the full-res real
//! mesh; crossfade margins could be added by constructing
//! `start_margin`/`end_margin` ranges).

use std::collections::HashSet;

use bevy::camera::visibility::VisibilityRange;
use bevy::prelude::*;
use glam::{IVec3, Vec3};
use shared::voxel::{CHUNK_SIZE, VOXEL_SIZE};

use crate::render::{ChunkMaterial, QualitySettings, RenderStats, WorldGrid, mesh_chunk};

// ---------------------------------------------------------------------------
// Pure core (no Bevy types)
// ---------------------------------------------------------------------------

/// World size of one chunk edge in metres: 32 voxels * 0.25 m = 8 m.
pub const CHUNK_WORLD_SIZE: f32 = CHUNK_SIZE as f32 * VOXEL_SIZE;

/// Streaming configuration. All radii/boundaries are in chunk units
/// or metres as named; see field docs. Held as a [`Resource`] so the
/// preset observer ([`sync_config_from_preset`]) can update it at
/// runtime when the active quality preset changes.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct ChunkStreamConfig {
    /// Spawn chunks in columns within this XZ radius (chunk units)
    /// of the camera chunk. Default 19 (= 152 m at the chunk edge,
    /// covering the Low preset's 150 m view distance).
    pub load_radius_chunks: i32,
    /// Despawn managed chunks beyond this XZ radius (chunk units).
    /// Must exceed `load_radius_chunks`; the gap is the hysteresis
    /// band where chunks are neither newly loaded nor unloaded.
    pub unload_radius_chunks: i32,
    /// LOD band boundaries in metres, ascending:
    /// `[near_end, mid_end, far_end]`. Distances at/after `far_end`
    /// are [`LodBand::Beyond`] (culled by visibility range).
    pub lod_distances_m: [f32; 3],
    /// Load/unload hysteresis in metres. Informational: kept in sync
    /// with `(unload_radius_chunks - load_radius_chunks) *
    /// CHUNK_WORLD_SIZE` by default; the radius fields are the
    /// authoritative values used by the load/unload predicates.
    pub hysteresis_m: f32,
    /// Seconds between streaming checks (throttled system).
    pub check_interval_s: f32,
}

/// View distance (m) of the Low quality preset
/// (`shared::config::PresetTable::view_distance_m` for
/// `QualityPreset::Low`); the fallback for invalid input and the
/// [`ChunkStreamConfig::default`] derivation point.
pub const LOW_VIEW_DISTANCE_M: f32 = 150.0;

/// Load→unload hysteresis in chunks (× [`CHUNK_WORLD_SIZE`] = 16 m).
const HYSTERESIS_CHUNKS: i32 = 2;

/// Derive a streaming config from a preset view distance in metres
/// (plan.md quality preset table: Low 150 m / Medium 250 m /
/// High 400 m — the values of
/// `render::QualitySettings::view_distance()`):
///
/// | view (m) | load | unload | LOD boundaries (m) |
/// |---|---|---|---|
/// | 150 | 19 | 21 | [50, 100, 150] |
/// | 250 | 32 | 34 | [83, 167, 250] |
/// | 400 | 50 | 52 | [133, 267, 400] |
///
/// Load radius is `ceil(view / CHUNK_WORLD_SIZE)` chunks, unload is
/// load + [`HYSTERESIS_CHUNKS`], and LOD boundaries are
/// `[round(view/3), round(2·view/3), view]`. At 150 m this
/// reproduces the original Low defaults exactly.
///
/// Non-finite (NaN/±∞), zero, or negative input falls back to the
/// 150 m Low defaults ([`LOW_VIEW_DISTANCE_M`]) rather than
/// producing a degenerate (zero/negative-radius) config.
pub fn config_for_view_distance(view_distance_m: f32) -> ChunkStreamConfig {
    let view = if view_distance_m.is_finite() && view_distance_m > 0.0 {
        view_distance_m
    } else {
        LOW_VIEW_DISTANCE_M
    };
    let load_radius_chunks = ((view / CHUNK_WORLD_SIZE).ceil() as i32).max(1);
    ChunkStreamConfig {
        load_radius_chunks,
        unload_radius_chunks: load_radius_chunks + HYSTERESIS_CHUNKS,
        lod_distances_m: [(view / 3.0).round(), (2.0 * view / 3.0).round(), view],
        hysteresis_m: HYSTERESIS_CHUNKS as f32 * CHUNK_WORLD_SIZE, // 16 m
        check_interval_s: 0.25,
    }
}

impl Default for ChunkStreamConfig {
    fn default() -> Self {
        // Plan-derived Low-preset defaults: 150 m view distance.
        config_for_view_distance(LOW_VIEW_DISTANCE_M)
    }
}

/// LOD distance band for a chunk, from camera distance in metres.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LodBand {
    /// Closer than the first boundary.
    Near,
    /// Between the first and second boundaries.
    Mid,
    /// Between the second boundary and the view distance.
    Far,
    /// At or beyond the view distance. Documented behaviour: chunks
    /// in this band are kept spawned while inside the unload radius
    /// (hysteresis), but their `VisibilityRange` is the empty range
    /// `[view, view)`, so Bevy culls them until the camera comes
    /// back within view distance. They are not newly spawned from
    /// beyond the load radius.
    Beyond,
}

impl LodBand {
    /// Distance range (metres) covered by this band, given the
    /// ascending `[near, mid, far]` boundaries.
    pub fn range_m(self, lod_distances_m: [f32; 3]) -> (f32, f32) {
        let [a, b, c] = lod_distances_m;
        match self {
            LodBand::Near => (0.0, a),
            LodBand::Mid => (a, b),
            LodBand::Far => (b, c),
            LodBand::Beyond => (c, c),
        }
    }
}

/// Band for a camera distance (metres) under explicit boundaries.
/// Boundaries are inclusive at the low edge of each band:
/// `d < a` → Near, `a <= d < b` → Mid, `b <= d < c` → Far,
/// `d >= c` → [`LodBand::Beyond`].
pub fn lod_for_distance(distance_m: f32, lod_distances_m: [f32; 3]) -> LodBand {
    let [a, b, c] = lod_distances_m;
    if distance_m < a {
        LodBand::Near
    } else if distance_m < b {
        LodBand::Mid
    } else if distance_m < c {
        LodBand::Far
    } else {
        LodBand::Beyond
    }
}

impl ChunkStreamConfig {
    /// Band for a camera distance using this config's boundaries.
    pub fn lod_for_distance(&self, distance_m: f32) -> LodBand {
        lod_for_distance(distance_m, self.lod_distances_m)
    }

    /// Should a chunk at XZ distance `dist_chunks` (chunk units from
    /// the camera chunk) be loaded? Inclusive of the load radius.
    /// Pure-core predicate (the spawn loop encodes the same radius
    /// via the desired disc); exercised by unit tests.
    #[allow(dead_code)]
    pub fn should_load(&self, dist_chunks: f32) -> bool {
        dist_chunks <= self.load_radius_chunks as f32
    }

    /// Should a managed chunk at XZ distance `dist_chunks` be
    /// unloaded? Strictly beyond the unload radius. Between the
    /// load and unload radii neither predicate fires — that gap is
    /// the hysteresis band that prevents load/unload thrash when
    /// the camera hovers near the load boundary.
    pub fn should_unload(&self, dist_chunks: f32) -> bool {
        dist_chunks > self.unload_radius_chunks as f32
    }

    /// True when `dist_chunks` is inside the hysteresis band:
    /// too far to load, too near to unload.
    #[allow(dead_code)]
    pub fn in_hysteresis_band(&self, dist_chunks: f32) -> bool {
        !self.should_load(dist_chunks) && !self.should_unload(dist_chunks)
    }

    /// Desired chunk columns (XZ disc) around `center` under this
    /// config's load radius. See [`desired_chunks`].
    pub fn desired_chunks(&self, center: IVec3) -> Vec<IVec3> {
        desired_chunks(center, self.load_radius_chunks)
    }
}

/// Chunk coordinate containing a world position, using floor
/// division by the chunk world size so negative coordinates are
/// correct: x in `[-8, 0)` is chunk `-1`, x in `[0, 8)` is chunk `0`.
pub fn chunk_coord_of(world_pos: Vec3) -> IVec3 {
    let cell = CHUNK_WORLD_SIZE;
    IVec3::new(
        (world_pos.x / cell).floor() as i32,
        (world_pos.y / cell).floor() as i32,
        (world_pos.z / cell).floor() as i32,
    )
}

/// XZ disc of chunk coordinates around `center` with radius
/// `radius_chunks`: all `(dx, dz)` with `dx*dx + dz*dz <= r*r`, at
/// `y = center.y`. Counts: r=0 → 1, r=1 → 5, r=2 → 13.
/// Enumeration order is deterministic (z outer, x inner, ascending).
pub fn desired_chunks(center: IVec3, radius_chunks: i32) -> Vec<IVec3> {
    let r = radius_chunks.max(0);
    let r2 = r * r;
    let mut out = Vec::new();
    for dz in -r..=r {
        for dx in -r..=r {
            if dx * dx + dz * dz <= r2 {
                out.push(IVec3::new(center.x + dx, center.y, center.z + dz));
            }
        }
    }
    out
}

/// XZ (column) distance between two chunk coordinates, in chunk
/// units. Y is ignored: streaming is column-based (see module docs).
pub fn chunk_distance_xz(a: IVec3, b: IVec3) -> f32 {
    let dx = (a.x - b.x) as f32;
    let dz = (a.z - b.z) as f32;
    (dx * dx + dz * dz).sqrt()
}

/// World-space centre of a chunk.
pub fn chunk_center_world(coord: IVec3) -> Vec3 {
    (coord.as_vec3() * CHUNK_SIZE as f32 + (CHUNK_SIZE as f32 * 0.5)) * VOXEL_SIZE
}

/// Parse a chunk entity name into its chunk coordinate.
/// Accepts upstream's `chunk_<x>_<y>_<z>` and this module's spawned
/// form `chunk_<x>,<y>,<z>`; anything else returns `None`.
pub fn parse_chunk_name(name: &str) -> Option<IVec3> {
    let rest = name.strip_prefix("chunk_")?;
    let normalized: String = rest
        .chars()
        .map(|c| if c == ',' { '_' } else { c })
        .collect();
    let mut parts = normalized.split('_');
    let x: i32 = parts.next()?.parse().ok()?;
    let y: i32 = parts.next()?.parse().ok()?;
    let z: i32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(IVec3::new(x, y, z))
}

// ---------------------------------------------------------------------------
// Bevy layer
// ---------------------------------------------------------------------------

/// Bookkeeping on every streaming-managed chunk entity: its chunk
/// coordinate and the LOD band it was last assigned.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkCoord {
    pub coord: IVec3,
    pub lod: LodBand,
}

fn visibility_range_for_band(band: LodBand, cfg: &ChunkStreamConfig) -> VisibilityRange {
    let (start, end) = band.range_m(cfg.lod_distances_m);
    let mut range = VisibilityRange::abrupt(start, end);
    // Measure distance to the chunk AABB centre, matching the
    // centre-based band computation in the streaming system (the
    // entity origin is the chunk's world-minimum corner).
    range.use_aabb = true;
    range
}

#[derive(Default)]
struct StreamState {
    /// Time since the last completed streaming pass. The first
    /// run (0.0) is treated as overdue so the first Update pass
    /// runs immediately, adopting upstream's Startup chunks.
    elapsed_s: f32,
    /// Chunks that meshed empty (air layers of the static grid);
    /// caching them avoids re-meshing air every tick. The world
    /// grid is static in v1, so this never needs invalidation.
    empty_chunks: HashSet<IVec3>,
    /// Config the last completed pass ran with. A preset-driven
    /// config change forces every managed chunk's `VisibilityRange`
    /// to be refreshed on the next pass, even when its `LodBand`
    /// enum is unchanged (the band's metre range moved).
    last_config: Option<ChunkStreamConfig>,
}

#[allow(clippy::too_many_arguments)]
fn stream_chunks(
    time: Res<Time>,
    cfg: Option<Res<ChunkStreamConfig>>,
    mut state: Local<StreamState>,
    mut commands: Commands,
    mut meshes: ResMut<Assets<Mesh>>,
    grid: Option<Res<WorldGrid>>,
    mat: Option<Res<ChunkMaterial>>,
    mut stats: Option<ResMut<RenderStats>>,
    world_cameras: Query<&GlobalTransform, With<crate::game::WorldCamera>>,
    any_cameras: Query<&GlobalTransform, With<Camera3d>>,
    managed: Query<(Entity, &ChunkCoord, Option<&VisibilityRange>)>,
    unadopted: Query<(Entity, &Name), Without<ChunkCoord>>,
) {
    // Config resource (kept in sync with the active quality preset
    // by `sync_config_from_preset`); fall back to the Low defaults
    // if `install` somehow has not run yet.
    let cfg = cfg.as_deref().cloned().unwrap_or_default();
    if state.elapsed_s == 0.0 {
        // First run (Local default 0.0): treat as overdue so
        // upstream's Startup chunks are adopted immediately.
        state.elapsed_s = f32::MAX;
    }
    state.elapsed_s += time.delta_secs();
    if state.elapsed_s < cfg.check_interval_s {
        return;
    }
    // Resources/camera are required; if any is missing (e.g. this
    // system somehow runs before render::install/Startup), retry
    // next frame instead of consuming the throttle window.
    let Some(grid) = grid else { return };
    let Some(mat) = mat else { return };
    // Prefer game's WorldCamera; fall back to any Camera3d (the
    // viewmodel camera sits at the player, so its chunk agrees).
    let camera_pos = world_cameras
        .iter()
        .next()
        .or_else(|| any_cameras.iter().next())
        .map(|t| t.translation());
    let Some(camera_pos) = camera_pos else { return };
    state.elapsed_s = 0.0;
    // Preset-driven config change since the last completed pass?
    // Forces a VisibilityRange refresh below even where a chunk's
    // LodBand enum is unchanged but its metre range moved.
    let config_changed = state.last_config.as_ref() != Some(&cfg);

    let center = chunk_coord_of(camera_pos);
    let mut loaded: HashSet<IVec3> = HashSet::new();

    // 1) Existing managed chunks: despawn beyond unload radius,
    //    refresh VisibilityRange when the LOD band changes (or the
    //    whole config changed with the preset since the last pass).
    for (entity, cc, range) in managed.iter() {
        let dist_chunks = chunk_distance_xz(cc.coord, center);
        if cfg.should_unload(dist_chunks) {
            commands.entity(entity).despawn();
            if let Some(stats) = stats.as_deref_mut() {
                stats.chunks_spawned = stats.chunks_spawned.saturating_sub(1);
            }
            continue;
        }
        loaded.insert(cc.coord);
        let dist_m = (chunk_center_world(cc.coord) - camera_pos).length();
        let band = cfg.lod_for_distance(dist_m);
        if band != cc.lod || range.is_none() || config_changed {
            commands.entity(entity).insert((
                ChunkCoord {
                    coord: cc.coord,
                    lod: band,
                },
                visibility_range_for_band(band, &cfg),
            ));
        }
    }

    // 2) Adopt upstream's statically spawned chunks (named
    //    `chunk_x_y_z`, no ChunkCoord yet) so they become
    //    streaming-managed without duplicating geometry.
    for (entity, name) in unadopted.iter() {
        let Some(coord) = parse_chunk_name(name.as_str()) else {
            continue;
        };
        if loaded.contains(&coord) {
            continue;
        }
        let dist_chunks = chunk_distance_xz(coord, center);
        if cfg.should_unload(dist_chunks) {
            commands.entity(entity).despawn();
            if let Some(stats) = stats.as_deref_mut() {
                stats.chunks_spawned = stats.chunks_spawned.saturating_sub(1);
            }
            continue;
        }
        loaded.insert(coord);
        let dist_m = (chunk_center_world(coord) - camera_pos).length();
        let band = cfg.lod_for_distance(dist_m);
        commands.entity(entity).insert((
            ChunkCoord { coord, lod: band },
            visibility_range_for_band(band, &cfg),
        ));
    }

    // 3) Spawn missing chunks for desired columns (all Y layers in
    //    bounds), meshing real geometry from the shared WorldGrid.
    let dims = grid.get().dims;
    let n_chunks = IVec3::new(
        (dims.x + CHUNK_SIZE - 1) / CHUNK_SIZE,
        (dims.y + CHUNK_SIZE - 1) / CHUNK_SIZE,
        (dims.z + CHUNK_SIZE - 1) / CHUNK_SIZE,
    );
    for column in cfg.desired_chunks(center) {
        for cy in 0..n_chunks.y {
            let coord = IVec3::new(column.x, cy, column.z);
            if coord.x < 0
                || coord.z < 0
                || coord.x >= n_chunks.x
                || coord.z >= n_chunks.z
                || loaded.contains(&coord)
                || state.empty_chunks.contains(&coord)
            {
                continue;
            }
            let min = coord * CHUNK_SIZE;
            let max = min + IVec3::splat(CHUNK_SIZE);
            let data = mesh_chunk(grid.get(), min, max);
            if data.is_empty() {
                state.empty_chunks.insert(coord);
                if let Some(stats) = stats.as_deref_mut() {
                    stats.chunks_empty += 1;
                }
                continue;
            }
            let dist_m = (chunk_center_world(coord) - camera_pos).length();
            let band = cfg.lod_for_distance(dist_m);
            let world_min = min.as_vec3() * VOXEL_SIZE;
            commands.spawn((
                Mesh3d(meshes.add(data.to_mesh())),
                MeshMaterial3d(mat.0.clone()),
                Transform::from_translation(world_min),
                ChunkCoord { coord, lod: band },
                visibility_range_for_band(band, &cfg),
                Name::new(format!("chunk_{},{},{}", coord.x, coord.y, coord.z)),
            ));
            loaded.insert(coord);
            if let Some(stats) = stats.as_deref_mut() {
                stats.chunks_spawned += 1;
                stats.total_vertices += data.positions.len() as u32;
                stats.total_indices += data.indices.len() as u32;
            }
        }
    }
    state.last_config = Some(cfg);
}

/// Keep the [`ChunkStreamConfig`] resource in step with the active
/// quality preset. Upstream emits no preset-change signal: the
/// preset is mutated in place on the `QualitySettings` resource by
/// render's adapter probe and F2 handler and by the settings menu,
/// so this observer polls it every frame (chained before
/// [`stream_chunks`]) and rewrites the config only when the derived
/// value actually changes. The throttle interval is preserved
/// across preset switches. Effect latency: the observer updates
/// the resource within a frame; `stream_chunks` applies it on its
/// next throttled pass (≤ `check_interval_s`).
fn sync_config_from_preset(
    quality: Option<Res<QualitySettings>>,
    cfg: Option<ResMut<ChunkStreamConfig>>,
) {
    let Some(quality) = quality else { return };
    let Some(mut cfg) = cfg else { return };
    let view_distance_m = quality.view_distance();
    let mut next = config_for_view_distance(view_distance_m);
    next.check_interval_s = cfg.check_interval_s;
    if *cfg != next {
        info!(
            "chunk_stream: preset view_distance={:.0}m -> load_radius {}->{} chunks, unload_radius {}->{} chunks, lod {:?} m",
            view_distance_m,
            cfg.load_radius_chunks,
            next.load_radius_chunks,
            cfg.unload_radius_chunks,
            next.unload_radius_chunks,
            next.lod_distances_m,
        );
        *cfg = next;
    }
}

/// Wiring entry point (see docs/CONTRACTS.md):
/// `chunk_stream::install(&mut app);` — call after
/// `render::install(&mut app)` so `WorldGrid` exists.
///
/// The `ChunkStreamConfig` resource is initialised from the
/// currently active preset when `QualitySettings` is already
/// inserted (the `main.rs` wiring order: render before
/// chunk_stream); otherwise it falls back to the Low defaults.
/// That initial value is provisional — `render::install` inserts
/// the Medium default, after which the adapter probe, the menu's
/// persisted-settings apply (menu installs after this module in
/// `main.rs`), F2, or the settings menu can all change the preset
/// — so [`sync_config_from_preset`] re-derives it from
/// `QualitySettings::view_distance()` every frame, chained before
/// [`stream_chunks`]. No `render.rs` accessor was needed:
/// `QualitySettings::view_distance()` already exists.
pub fn install(app: &mut App) {
    let initial_view_distance_m = app
        .world_mut()
        .get_resource_mut::<QualitySettings>()
        .map(|q| q.view_distance());
    let cfg = initial_view_distance_m
        .map(config_for_view_distance)
        .unwrap_or_default();
    app.insert_resource(cfg.clone());
    app.add_systems(Update, (sync_config_from_preset, stream_chunks).chain());
    info!(
        "chunk_stream: preset view_distance={:.0} m, load_radius={} chunks ({} m), unload_radius={} chunks, hysteresis={:.0} m, lod={:?} m, check={:.2} s",
        cfg.lod_distances_m[2],
        cfg.load_radius_chunks,
        cfg.load_radius_chunks * CHUNK_WORLD_SIZE as i32,
        cfg.unload_radius_chunks,
        cfg.hysteresis_m,
        cfg.lod_distances_m,
        cfg.check_interval_s,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_coord_of_positive_boundaries() {
        assert_eq!(chunk_coord_of(Vec3::ZERO), IVec3::new(0, 0, 0));
        assert_eq!(
            chunk_coord_of(Vec3::new(7.99, 0.0, 0.0)),
            IVec3::new(0, 0, 0)
        );
        assert_eq!(
            chunk_coord_of(Vec3::new(8.0, 0.0, 0.0)),
            IVec3::new(1, 0, 0)
        );
        assert_eq!(
            chunk_coord_of(Vec3::new(15.99, 8.0, 23.99)),
            IVec3::new(1, 1, 2)
        );
        assert_eq!(
            chunk_coord_of(Vec3::new(200.0, 0.0, -1.0)),
            IVec3::new(25, 0, -1)
        );
    }

    #[test]
    fn chunk_coord_of_negatives_floor_division() {
        assert_eq!(
            chunk_coord_of(Vec3::new(-0.1, 0.0, 0.0)),
            IVec3::new(-1, 0, 0)
        );
        assert_eq!(
            chunk_coord_of(Vec3::new(-8.0, 0.0, 0.0)),
            IVec3::new(-1, 0, 0)
        );
        assert_eq!(
            chunk_coord_of(Vec3::new(-8.1, -8.1, -16.0)),
            IVec3::new(-2, -2, -2)
        );
        assert_eq!(
            chunk_coord_of(Vec3::new(-0.1, -0.1, -0.1)),
            IVec3::new(-1, -1, -1)
        );
    }

    #[test]
    fn desired_chunks_disc_counts() {
        let c = IVec3::new(10, 3, -5);
        assert_eq!(desired_chunks(c, 0), vec![c]);
        // r=1: centre + 4 neighbours (diagonals are sqrt2 > 1).
        let r1 = desired_chunks(c, 1);
        assert_eq!(r1.len(), 5);
        assert!(r1.iter().all(|v| v.y == 3));
        assert!(r1.contains(&IVec3::new(11, 3, -5)));
        assert!(r1.contains(&IVec3::new(10, 3, -6)));
        assert!(
            !r1.contains(&IVec3::new(11, 3, -6)),
            "diagonal outside r=1 disc"
        );
        // r=2: 13-cell disc.
        let r2 = desired_chunks(c, 2);
        assert_eq!(r2.len(), 13);
        assert!(r2.contains(&IVec3::new(12, 3, -5)));
        assert!(r2.contains(&IVec3::new(11, 3, -6)));
        assert!(!r2.contains(&IVec3::new(12, 3, -7)));
        // Negative radius clamps to the centre cell.
        assert_eq!(desired_chunks(c, -3), vec![c]);
    }

    #[test]
    fn desired_chunks_via_config_uses_load_radius() {
        let cfg = ChunkStreamConfig::default();
        let center = IVec3::new(0, 1, 0);
        let got = cfg.desired_chunks(center);
        assert_eq!(got, desired_chunks(center, cfg.load_radius_chunks));
    }

    #[test]
    fn lod_for_distance_boundaries() {
        let d = [50.0, 100.0, 150.0];
        assert_eq!(lod_for_distance(0.0, d), LodBand::Near);
        assert_eq!(lod_for_distance(49.99, d), LodBand::Near);
        assert_eq!(lod_for_distance(50.0, d), LodBand::Mid);
        assert_eq!(lod_for_distance(99.99, d), LodBand::Mid);
        assert_eq!(lod_for_distance(100.0, d), LodBand::Far);
        assert_eq!(lod_for_distance(149.99, d), LodBand::Far);
        assert_eq!(lod_for_distance(150.0, d), LodBand::Beyond);
        assert_eq!(lod_for_distance(10_000.0, d), LodBand::Beyond);
        // Method agrees with the free function.
        let cfg = ChunkStreamConfig::default();
        assert_eq!(cfg.lod_for_distance(75.0), LodBand::Mid);
        // Beyond range is the empty visibility range [far, far).
        assert_eq!(LodBand::Beyond.range_m(d), (150.0, 150.0));
        assert_eq!(LodBand::Near.range_m(d), (0.0, 50.0));
    }

    #[test]
    fn hysteresis_between_radii_neither_loads_nor_unloads() {
        let cfg = ChunkStreamConfig::default();
        assert!(cfg.unload_radius_chunks > cfg.load_radius_chunks);
        // At/within load radius: loads, never unloads.
        assert!(cfg.should_load(cfg.load_radius_chunks as f32));
        assert!(!cfg.should_unload(cfg.load_radius_chunks as f32));
        // Between radii (exclusive of load, inclusive of unload):
        // neither newly loads nor unloads.
        let between = (cfg.load_radius_chunks + cfg.unload_radius_chunks) as f32 / 2.0;
        assert!(!cfg.should_load(between), "between radii must not load");
        assert!(!cfg.should_unload(between), "between radii must not unload");
        assert!(cfg.in_hysteresis_band(between));
        assert!(cfg.in_hysteresis_band(cfg.unload_radius_chunks as f32));
        // Beyond unload radius: unloads.
        assert!(cfg.should_unload(cfg.unload_radius_chunks as f32 + 0.01));
        assert!(!cfg.should_load(cfg.unload_radius_chunks as f32 + 0.01));
        // Documented metres agree with the chunk gap.
        assert_eq!(
            (cfg.unload_radius_chunks - cfg.load_radius_chunks) as f32 * CHUNK_WORLD_SIZE,
            cfg.hysteresis_m
        );
        // Plan-derived Low defaults.
        assert_eq!(cfg.load_radius_chunks, 19); // ceil(150/8)
        assert_eq!(cfg.lod_distances_m, [50.0, 100.0, 150.0]);
    }

    #[test]
    fn config_for_view_distance_150_reproduces_low_defaults_exactly() {
        let cfg = config_for_view_distance(150.0);
        assert_eq!(cfg, ChunkStreamConfig::default());
        assert_eq!(cfg.load_radius_chunks, 19); // ceil(150/8)
        assert_eq!(cfg.unload_radius_chunks, 21);
        assert_eq!(cfg.lod_distances_m, [50.0, 100.0, 150.0]);
        assert_eq!(cfg.hysteresis_m, 16.0);
        assert_eq!(cfg.check_interval_s, 0.25);
    }

    #[test]
    fn config_for_view_distance_250_medium() {
        let cfg = config_for_view_distance(250.0);
        assert_eq!(cfg.load_radius_chunks, 32); // ceil(250/8)
        assert_eq!(cfg.unload_radius_chunks, 34);
        // round(250/3)=83, round(2*250/3)=167, far = view.
        assert_eq!(cfg.lod_distances_m, [83.0, 167.0, 250.0]);
        assert_eq!(cfg.hysteresis_m, 16.0);
        assert_eq!(cfg.check_interval_s, 0.25);
    }

    #[test]
    fn config_for_view_distance_400_high() {
        let cfg = config_for_view_distance(400.0);
        assert_eq!(cfg.load_radius_chunks, 50); // ceil(400/8)
        assert_eq!(cfg.unload_radius_chunks, 52);
        // round(400/3)=133, round(2*400/3)=267, far = view.
        assert_eq!(cfg.lod_distances_m, [133.0, 267.0, 400.0]);
        assert_eq!(cfg.hysteresis_m, 16.0);
        assert_eq!(cfg.check_interval_s, 0.25);
    }

    #[test]
    fn config_for_view_distance_invalid_falls_back_to_low() {
        let low = ChunkStreamConfig::default();
        for view in [
            0.0,
            -1.0,
            -250.0,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            assert_eq!(
                config_for_view_distance(view),
                low,
                "invalid view {view} must fall back to Low defaults"
            );
        }
    }

    #[test]
    fn chunk_distance_xz_ignores_y() {
        assert_eq!(
            chunk_distance_xz(IVec3::new(0, 0, 0), IVec3::new(3, 99, 4)),
            5.0
        );
        assert_eq!(
            chunk_distance_xz(IVec3::new(2, 0, 2), IVec3::new(2, 7, 2)),
            0.0
        );
    }

    #[test]
    fn parse_chunk_name_accepts_upstream_and_streamed_forms() {
        assert_eq!(parse_chunk_name("chunk_1_2_3"), Some(IVec3::new(1, 2, 3)));
        assert_eq!(parse_chunk_name("chunk_1,2,3"), Some(IVec3::new(1, 2, 3)));
        assert_eq!(
            parse_chunk_name("chunk_-1_0_12"),
            Some(IVec3::new(-1, 0, 12))
        );
        assert_eq!(
            parse_chunk_name("chunk_-1,-2,-3"),
            Some(IVec3::new(-1, -2, -3))
        );
        assert_eq!(parse_chunk_name("PLACEHOLDER_cube"), None);
        assert_eq!(parse_chunk_name("chunk_foo"), None);
        assert_eq!(parse_chunk_name("chunk_1_2"), None);
        assert_eq!(parse_chunk_name("chunk_1_2_3_4"), None);
        assert_eq!(parse_chunk_name("VoxelChunk_0_0_0"), None);
    }

    #[test]
    fn chunk_center_world_is_chunk_midpoint() {
        assert_eq!(chunk_center_world(IVec3::ZERO), Vec3::new(4.0, 4.0, 4.0));
        assert_eq!(
            chunk_center_world(IVec3::new(1, 0, -1)),
            Vec3::new(12.0, 4.0, -4.0)
        );
        // Round-trip: centre maps back to its own chunk.
        for coord in [IVec3::ZERO, IVec3::new(3, 1, -2), IVec3::new(-5, 0, 7)] {
            assert_eq!(chunk_coord_of(chunk_center_world(coord)), coord);
        }
    }
}
