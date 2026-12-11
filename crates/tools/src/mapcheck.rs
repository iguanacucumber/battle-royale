//! Map validation: pure structural checks over a [`VoxelGrid`] plus spawn points.
//!
//! The library entry point is [`validate_map`]. It depends only on `shared`
//! (`VoxelGrid`, `Vec3`), so it can gate any generated or imported map before
//! meshing/streaming exists. [`validate_map_data`] adapts a BRMP
//! [`MapData`] (see [`shared::map_format`]) to the same checks.
//!
//! Spawn semantics: a spawn
//! `Vec3` is a *feet* position in world metres, matching
//! `PlayerState::pos` (`eye_pos` adds 1.62 m). Its voxel cell is
//! `VoxelGrid::world_to_voxel` (floor division by `VOXEL_SIZE` = 0.25 m).
//!
//! Loot semantics: a loot `Vec3` is validated the same way, as an
//! authored pickup position in metres, except there is no headroom
//! check (loot is a small pickup, not a 1.8 m capsule). The checks
//! run on the authored point, before the server's runtime snap
//! (`snap_loot_to_grid` in server sim re-derives Y from the column
//! top surface + 0.5 m and discards authored Y): a correctly snapped
//! authored point sits 3 voxels above its surface's top solid cell,
//! within [`SPAWN_GROUND_SEARCH_VOXELS`], while a point authored
//! inside solid, outside the grid, or floating more than 1 m above
//! any surface is flagged here instead of being silently relocated
//! by the snap to whatever surface tops its column.
//!
//! Complexity: let `N` be the voxel count and `S` the spawn count. Spawn
//! checks are `O(S)` with small constants, the border / no-grapple / floating
//! scans are `O(N)`, and reachability is two 6-neighbourhood BFS floods
//! (`O(N)` time, `O(N)` visited + frontier memory). Reachability is skipped
//! (with a warning) above [`MAX_REACHABILITY_VOXELS`] cells.

use glam::{IVec3, Vec3};
use shared::VoxelGrid;
use shared::WorldQuery as _;
use shared::map_format::{MAP_MAGIC, MapData, MapFormatError};

/// Solid ground is only accepted within this many voxels below the feet cell
/// (4 voxels = 1.0 m of drop tolerance). Ground must be an in-grid solid;
/// the implicit `y < 0` solid floor of `WorldQuery` does NOT count, so maps
/// validate standalone.
pub const SPAWN_GROUND_SEARCH_VOXELS: i32 = 4;

/// Default border rule height: every perimeter column must be solid for
/// all `y in [0, min(border_wall_voxels, dims.y))` (8 voxels = 2.0 m),
/// i.e. a continuous wall stack from the bottom of the grid. This const
/// is the documented default source for
/// [`MapValidationConfig::border_wall_voxels`]; see `docs/MAP.md`.
pub const BORDER_WALL_VOXELS: i32 = 8;

/// Reachability floods are skipped above this many cells (offline `bool` +
/// queue memory guard). The rest of the checks always run.
pub const MAX_REACHABILITY_VOXELS: usize = 64_000_000;

/// True when the per-spawn grapple anchor scan applies at this grid
/// size. Above the guard the scan (an exposed-anchor list over the
/// whole grid) is skipped silently — the reachability section emits
/// its own skipped-warning for the same bound when spawns are given.
pub fn grapple_coverage_applies(n_cells: usize) -> bool {
    n_cells <= MAX_REACHABILITY_VOXELS
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapIssueKind {
    EmptyMap,
    SpawnOutOfBounds,
    SpawnNoGround,
    SpawnLowHeadroom,
    SpawnInsideSolid,
    LootOutOfBounds,
    LootInsideSolid,
    LootNoGround,
    BorderOpen,
    ExcessNoGrapple,
    SparseGrappleAnchors,
    UnreachableVoid,
    FloatingVoxel,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MapIssue {
    pub severity: Severity,
    pub kind: MapIssueKind,
    /// Offending voxel for spawn/border/floating issues (spawn cell for
    /// spawn issues), first offending cell for summarised scans, or `None`
    /// for whole-map issues (empty map, no-grapple ratio).
    pub voxel: Option<IVec3>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MapValidationConfig {
    /// Non-solid voxels required from the feet cell upward. Default 8
    /// (2.0 m, covers the 1.8 m capsule). Cells above the grid top count as
    /// open sky, so only an in-grid solid blocker fails this check.
    pub spawn_headroom_voxels: i32,
    /// Warn when `no_grapple solids / solid voxels` exceeds this ratio.
    pub max_no_grapple_ratio: f32,
    /// Grapple range for the per-spawn anchor coverage check, in metres.
    /// Default 25.0 (plan grapple range). No line-of-sight modelling.
    pub grapple_range_m: f32,
    /// Warn per spawn when fewer than this many exposed, grappleable
    /// solid voxels within `grapple_range_m` are raycast-reachable from
    /// eye height (feet + 1.62 m).
    /// Default 100 — far below what open terrain provides (thousands),
    /// so this only fires in genuine anchor deserts (e.g. a spawn sealed
    /// in no-grapple material). 0 disables the check.
    pub min_grapple_anchors_per_spawn: usize,
    /// Perimeter wall height required from `y=0` upward, in voxels.
    /// Default [`BORDER_WALL_VOXELS`] (8 voxels = 2.0 m). The effective
    /// requirement is `min(border_wall_voxels.max(0), dims.y)`, so a
    /// value above the grid height clamps to `dims.y`, and 0 (or a
    /// negative value, clamped to 0) effectively disables the height
    /// requirement — every column is vacuously solid over the empty
    /// range. `check_border: false` remains the explicit off switch
    /// for the whole border check.
    pub border_wall_voxels: i32,
    pub check_border: bool,
}

impl Default for MapValidationConfig {
    fn default() -> Self {
        Self {
            spawn_headroom_voxels: 8,
            max_no_grapple_ratio: 0.5,
            grapple_range_m: 25.0,
            min_grapple_anchors_per_spawn: 100,
            border_wall_voxels: BORDER_WALL_VOXELS,
            check_border: true,
        }
    }
}

fn idx(dims: IVec3, x: i32, y: i32, z: i32) -> usize {
    (x + y * dims.x + z * dims.x * dims.y) as usize
}

fn decode(dims: IVec3, i: usize) -> IVec3 {
    let plane = (dims.x * dims.y) as usize;
    let z = (i / plane) as i32;
    let rem = i % plane;
    IVec3::new(
        (rem % dims.x as usize) as i32,
        (rem / dims.x as usize) as i32,
        z,
    )
}

fn is_solid(grid: &VoxelGrid, v: IVec3) -> bool {
    grid.get(v) != 0
}

fn in_bounds(grid: &VoxelGrid, v: IVec3) -> bool {
    v.x >= 0 && v.y >= 0 && v.z >= 0 && v.x < grid.dims.x && v.y < grid.dims.y && v.z < grid.dims.z
}

/// BFS over non-solid cells (6-neighbourhood) from `seeds`, confined to the
/// grid. Returns the visited mask; `false` for solid cells.
fn flood_reachable(grid: &VoxelGrid, seeds: &[usize]) -> Vec<bool> {
    let dims = grid.dims;
    let plane = (dims.x * dims.y) as usize;
    let mut visited = vec![false; grid.voxels.len()];
    let mut queue: Vec<usize> = Vec::new();
    let mut head = 0usize;
    for &s in seeds {
        if s < visited.len() && !visited[s] && grid.voxels[s] == 0 {
            visited[s] = true;
            queue.push(s);
        }
    }
    while head < queue.len() {
        let cur = queue[head];
        head += 1;
        let c = decode(dims, cur);
        // saturating_*: the unused entries at grid faces are guarded by `ok`.
        let neighbours: [(bool, usize); 6] = [
            (c.x + 1 < dims.x, cur.saturating_add(1)),
            (c.x > 0, cur.saturating_sub(1)),
            (c.y + 1 < dims.y, cur.saturating_add(dims.x as usize)),
            (c.y > 0, cur.saturating_sub(dims.x as usize)),
            (c.z + 1 < dims.z, cur.saturating_add(plane)),
            (c.z > 0, cur.saturating_sub(plane)),
        ];
        for (ok, n) in neighbours {
            if ok && !visited[n] && grid.voxels[n] == 0 {
                visited[n] = true;
                queue.push(n);
            }
        }
    }
    visited
}

/// Validate `grid` against the supplied spawn points (feet positions, world
/// metres). An empty `spawns` slice validates structure only: border,
/// no-grapple ratio and floating-voxel checks still run, spawn checks and
/// reachability are skipped.
pub fn validate_map(grid: &VoxelGrid, spawns: &[Vec3], cfg: &MapValidationConfig) -> Vec<MapIssue> {
    let mut issues: Vec<MapIssue> = Vec::new();
    let dims = grid.dims;

    // -- whole-map sanity -------------------------------------------------
    if dims.x <= 0 || dims.y <= 0 || dims.z <= 0 {
        issues.push(MapIssue {
            severity: Severity::Error,
            kind: MapIssueKind::EmptyMap,
            voxel: None,
            message: format!("grid dims {dims:?} are non-positive"),
        });
        return issues;
    }
    let expected = (dims.x as usize)
        .checked_mul(dims.y as usize)
        .and_then(|n| n.checked_mul(dims.z as usize));
    if expected != Some(grid.voxels.len()) || expected != Some(grid.no_grapple.len()) {
        issues.push(MapIssue {
            severity: Severity::Error,
            kind: MapIssueKind::EmptyMap,
            voxel: None,
            message: format!(
                "grid storage inconsistent with dims {dims:?}: voxels.len()={}, no_grapple.len()={}",
                grid.voxels.len(),
                grid.no_grapple.len()
            ),
        });
        return issues;
    }
    let n_cells = grid.voxels.len();
    let solid_count = grid.solid_count();
    if solid_count == 0 {
        issues.push(MapIssue {
            severity: Severity::Error,
            kind: MapIssueKind::EmptyMap,
            voxel: None,
            message: "grid contains no solid voxels".to_string(),
        });
        return issues;
    }

    // -- spawns ------------------------------------------------------------
    for (i, spawn) in spawns.iter().enumerate() {
        let cell = VoxelGrid::world_to_voxel(*spawn);
        if !in_bounds(grid, cell) {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::SpawnOutOfBounds,
                voxel: Some(cell),
                message: format!(
                    "spawn {i} at {spawn:?} (cell {cell:?}) is outside grid dims {dims:?}"
                ),
            });
            continue;
        }
        if is_solid(grid, cell) {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::SpawnInsideSolid,
                voxel: Some(cell),
                message: format!("spawn {i} at {spawn:?} (cell {cell:?}) is inside a solid voxel"),
            });
            continue; // ground/headroom would only cascade from this
        }
        let has_ground = (1..=SPAWN_GROUND_SEARCH_VOXELS).any(|dy| {
            let y = cell.y - dy;
            y >= 0 && is_solid(grid, IVec3::new(cell.x, y, cell.z))
        });
        if !has_ground {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::SpawnNoGround,
                voxel: Some(cell),
                message: format!(
                    "spawn {i} at {spawn:?} (cell {cell:?}) has no solid voxel within \
                     {SPAWN_GROUND_SEARCH_VOXELS} voxels below it"
                ),
            });
        }
        let headroom = cfg.spawn_headroom_voxels.max(0);
        let blocker = (0..headroom).find_map(|dy| {
            let y = cell.y + dy;
            // Above the grid top is open sky, never a blocker.
            if y < dims.y && is_solid(grid, IVec3::new(cell.x, y, cell.z)) {
                Some(IVec3::new(cell.x, y, cell.z))
            } else {
                None
            }
        });
        if let Some(b) = blocker {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::SpawnLowHeadroom,
                voxel: Some(cell),
                message: format!(
                    "spawn {i} at {spawn:?} (cell {cell:?}) needs {headroom} non-solid voxels \
                     of headroom but cell {b:?} is solid"
                ),
            });
        }
    }

    // -- border ------------------------------------------------------------
    if cfg.check_border {
        let configured = cfg.border_wall_voxels.max(0);
        let required = configured.min(dims.y);
        let mut open_count = 0usize;
        let mut total = 0usize;
        let mut first_open: Option<IVec3> = None;
        for z in 0..dims.z {
            for x in 0..dims.x {
                if x != 0 && z != 0 && x != dims.x - 1 && z != dims.z - 1 {
                    continue;
                }
                total += 1;
                let enclosed = (0..required).all(|y| is_solid(grid, IVec3::new(x, y, z)));
                if !enclosed {
                    open_count += 1;
                    if first_open.is_none() {
                        first_open = Some(IVec3::new(x, 0, z));
                    }
                }
            }
        }
        if open_count > 0 {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::BorderOpen,
                voxel: first_open,
                message: format!(
                    "{open_count} of {total} perimeter columns are not solid for all \
                     y in [0, {required}); border rule: continuous solid wall stack from y=0 \
                     (border_wall_voxels={configured} voxels, effective required {required} voxels)"
                ),
            });
        }
    }

    // -- no-grapple coverage ----------------------------------------------
    let no_grapple_count = grid.no_grapple_solid_count();
    let ratio = no_grapple_count as f32 / solid_count as f32;
    if ratio > cfg.max_no_grapple_ratio {
        issues.push(MapIssue {
            severity: Severity::Warning,
            kind: MapIssueKind::ExcessNoGrapple,
            voxel: None,
            message: format!(
                "no-grapple ratio {ratio:.3} ({no_grapple_count}/{solid_count} solid voxels) \
                 exceeds max_no_grapple_ratio {:.3}; grapple anchors need non-NoGrapple surfaces",
                cfg.max_no_grapple_ratio
            ),
        });
    }

    // -- grapple anchor coverage -------------------------------------------
    // Per spawn: count exposed solids that are grappleable (not tagged
    // no-grapple) within grapple range AND reachable by a straight DDA
    // raycast from eye height (feet + 1.62 m, matching PlayerState
    // eye_pos) to the anchor cell centre — the first voxel the ray hits
    // must be the anchor itself (within one voxel of slack for the
    // centre-vs-face offset). Counting stops at the configured minimum,
    // so healthy spawns only pay for ~min raycasts. Grapple arcs and
    // mantle are not modelled. "Exposed" = [`VoxelGrid::is_exposed`].
    if !spawns.is_empty()
        && cfg.min_grapple_anchors_per_spawn > 0
        && cfg.grapple_range_m.is_finite()
        && cfg.grapple_range_m > 0.0
        && grapple_coverage_applies(n_cells)
    {
        let range_vox = (cfg.grapple_range_m / shared::voxel::VOXEL_SIZE).ceil() as i32;
        let range2 = range_vox as i64 * range_vox as i64;
        let mut anchors: Vec<IVec3> = Vec::new();
        for z in 0..dims.z {
            for y in 0..dims.y {
                for x in 0..dims.x {
                    let v = IVec3::new(x, y, z);
                    if !is_solid(grid, v) || grid.no_grapple[idx(dims, x, y, z)] {
                        continue;
                    }
                    if grid.is_exposed(v) {
                        anchors.push(v);
                    }
                }
            }
        }
        for (i, spawn) in spawns.iter().enumerate() {
            let cell = VoxelGrid::world_to_voxel(*spawn);
            if !in_bounds(grid, cell) {
                continue; // already reported as SpawnOutOfBounds
            }
            let eye = *spawn + Vec3::new(0.0, 1.62, 0.0);
            let mut count = 0usize;
            for a in &anchors {
                if count >= cfg.min_grapple_anchors_per_spawn {
                    break;
                }
                let d = *a - cell;
                let in_range = d.x.abs() <= range_vox
                    && d.y.abs() <= range_vox
                    && d.z.abs() <= range_vox
                    && (d.x as i64 * d.x as i64
                        + d.y as i64 * d.y as i64
                        + d.z as i64 * d.z as i64)
                        <= range2;
                if !in_range {
                    continue;
                }
                let target = Vec3::new(
                    a.x as f32 * shared::voxel::VOXEL_SIZE + 0.5 * shared::voxel::VOXEL_SIZE,
                    a.y as f32 * shared::voxel::VOXEL_SIZE + 0.5 * shared::voxel::VOXEL_SIZE,
                    a.z as f32 * shared::voxel::VOXEL_SIZE + 0.5 * shared::voxel::VOXEL_SIZE,
                );
                let to = target - eye;
                let dist = to.length();
                if dist == 0.0 || dist > cfg.grapple_range_m {
                    continue;
                }
                let reachable = grid.has_line_of_sight(eye, target);
                if reachable {
                    count += 1;
                }
            }
            if count < cfg.min_grapple_anchors_per_spawn {
                issues.push(MapIssue {
                    severity: Severity::Warning,
                    kind: MapIssueKind::SparseGrappleAnchors,
                    voxel: Some(cell),
                    message: format!(
                        "spawn {i} at {spawn:?} (cell {cell:?}) has only {count} reachable exposed \
                         grappleable solids within {:.0} m (min {}); grapple anchors need \
                         raycast-reachable non-NoGrapple surfaces",
                        cfg.grapple_range_m, cfg.min_grapple_anchors_per_spawn
                    ),
                });
            }
        }
    }

    // -- floating voxels ---------------------------------------------------
    // Heuristic: a column whose lowest solid voxel sits above y=0 has
    // nothing solid below it in its column. Bridge/roof voxels over ground
    // are not flagged (ground is below in the column); a truly floating
    // chunk flags one candidate per column it covers. Summary only.
    let mut floating_count = 0usize;
    let mut first_floating: Option<IVec3> = None;
    for z in 0..dims.z {
        for x in 0..dims.x {
            if let Some(y) = (0..dims.y).find(|&y| is_solid(grid, IVec3::new(x, y, z)))
                && y > 0
            {
                floating_count += 1;
                if first_floating.is_none() {
                    first_floating = Some(IVec3::new(x, y, z));
                }
            }
        }
    }
    if floating_count > 0 {
        issues.push(MapIssue {
            severity: Severity::Warning,
            kind: MapIssueKind::FloatingVoxel,
            voxel: first_floating,
            message: format!(
                "{floating_count} column(s) have their lowest solid voxel above y=0 with no \
                 solid below in the column (heuristic; platforms intended to float will \
                 false-positive)"
            ),
        });
    }

    // -- reachability -------------------------------------------------------
    // Enclosed unreachable air = non-solid cells reached by neither the
    // flood from the first spawn nor a flood from the grid boundary
    // (exterior-connected air). Reported as one summarised warning.
    if let Some(first) = spawns.first() {
        let cell = VoxelGrid::world_to_voxel(*first);
        if in_bounds(grid, cell) && !is_solid(grid, cell) {
            if n_cells > MAX_REACHABILITY_VOXELS {
                issues.push(MapIssue {
                    severity: Severity::Warning,
                    kind: MapIssueKind::UnreachableVoid,
                    voxel: None,
                    message: format!(
                        "reachability check skipped: grid has {n_cells} cells, above the \
                         MAX_REACHABILITY_VOXELS={MAX_REACHABILITY_VOXELS} guard; void count unknown"
                    ),
                });
            } else {
                let spawn_seen = flood_reachable(grid, &[idx(dims, cell.x, cell.y, cell.z)]);
                let mut exterior_seeds: Vec<usize> = Vec::new();
                let mut i = 0usize;
                for z in 0..dims.z {
                    for y in 0..dims.y {
                        for x in 0..dims.x {
                            let on_boundary = x == 0
                                || z == 0
                                || y == 0
                                || x == dims.x - 1
                                || z == dims.z - 1
                                || y == dims.y - 1;
                            if on_boundary && grid.voxels[i] == 0 {
                                exterior_seeds.push(i);
                            }
                            i += 1;
                        }
                    }
                }
                let exterior_seen = flood_reachable(grid, &exterior_seeds);
                let mut void_count = 0usize;
                let mut first_void: Option<IVec3> = None;
                for i in 0..n_cells {
                    if grid.voxels[i] == 0 && !spawn_seen[i] && !exterior_seen[i] {
                        void_count += 1;
                        if first_void.is_none() {
                            first_void = Some(decode(dims, i));
                        }
                    }
                }
                if void_count > 0 {
                    issues.push(MapIssue {
                        severity: Severity::Warning,
                        kind: MapIssueKind::UnreachableVoid,
                        voxel: first_void,
                        message: format!(
                            "{void_count} non-solid cell(s) are fully enclosed: unreachable \
                             from the first spawn and not connected to the grid boundary"
                        ),
                    });
                }
            }
        }
        // First spawn invalid: its spawn error(s) above already explain why
        // reachability was skipped; do not cascade a void warning.
    }

    issues
}

/// Validate authored loot points (pickup positions, world metres)
/// against `grid`. Mirrors the per-spawn checks in [`validate_map`]
/// with two deliberate differences: there is no headroom check (loot
/// is a small pickup, not a capsule) and no grapple-anchor coverage.
/// Per point, in order: out-of-bounds cell → [`MapIssueKind::LootOutOfBounds`];
/// solid cell → [`MapIssueKind::LootInsideSolid`] (ground check skipped
/// for that point); no in-grid solid within [`SPAWN_GROUND_SEARCH_VOXELS`]
/// voxels below → [`MapIssueKind::LootNoGround`] (the implicit `y < 0`
/// world floor does not count, as for spawns). Messages carry the loot
/// index and position/cell like the spawn messages.
///
/// The points are checked as authored, before the server snap
/// re-derives Y from the column top surface + 0.5 m: a correctly
/// snapped point's top solid is 3 voxels below its cell, inside the
/// search depth, so snapped authorship passes while inside-solid /
/// out-of-bounds / floating placement errors surface at validation
/// time instead of being silently relocated by the snap.
pub fn validate_loot_points(grid: &VoxelGrid, loot: &[Vec3]) -> Vec<MapIssue> {
    let mut issues: Vec<MapIssue> = Vec::new();
    let dims = grid.dims;
    for (i, point) in loot.iter().enumerate() {
        let cell = VoxelGrid::world_to_voxel(*point);
        if !in_bounds(grid, cell) {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::LootOutOfBounds,
                voxel: Some(cell),
                message: format!(
                    "loot {i} at {point:?} (cell {cell:?}) is outside grid dims {dims:?}"
                ),
            });
            continue;
        }
        if is_solid(grid, cell) {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::LootInsideSolid,
                voxel: Some(cell),
                message: format!("loot {i} at {point:?} (cell {cell:?}) is inside a solid voxel"),
            });
            continue; // ground check would only cascade from this
        }
        let has_ground = (1..=SPAWN_GROUND_SEARCH_VOXELS).any(|dy| {
            let y = cell.y - dy;
            y >= 0 && is_solid(grid, IVec3::new(cell.x, y, cell.z))
        });
        if !has_ground {
            issues.push(MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::LootNoGround,
                voxel: Some(cell),
                message: format!(
                    "loot {i} at {point:?} (cell {cell:?}) has no solid voxel within \
                     {SPAWN_GROUND_SEARCH_VOXELS} voxels below it"
                ),
            });
        }
    }
    issues
}

/// [`validate_map`] plus [`validate_loot_points`]: spawn/structure
/// issues first (in `validate_map` order), loot issues appended after.
/// [`validate_map`]'s signature is unchanged for loot-less callers
/// (the dump path, generated-mode `--active` kinds); an empty `loot`
/// slice makes this exactly [`validate_map`].
pub fn validate_map_with_loot(
    grid: &VoxelGrid,
    spawns: &[Vec3],
    loot: &[Vec3],
    cfg: &MapValidationConfig,
) -> Vec<MapIssue> {
    let mut issues = validate_map(grid, spawns, cfg);
    issues.extend(validate_loot_points(grid, loot));
    issues
}

/// Convert BRMP spawn points (`[f32; 3]` metres) to the feet-position
/// `Vec3`s [`validate_map`] expects.
fn map_data_spawns(data: &MapData) -> Vec<Vec3> {
    data.spawn_points
        .iter()
        .map(|p| Vec3::new(p[0], p[1], p[2]))
        .collect()
}

/// Convert BRMP loot points (`[f32; 3]` metres) to the pickup-position
/// `Vec3`s [`validate_loot_points`] expects (mirrors [`map_data_spawns`]).
fn map_data_loot(data: &MapData) -> Vec<Vec3> {
    data.loot_points
        .iter()
        .map(|p| Vec3::new(p[0], p[1], p[2]))
        .collect()
}

/// Validate a BRMP [`MapData`] without any filesystem access: convert it
/// with [`MapData::to_grid`] and run [`validate_map_with_loot`] with its
/// embedded spawn and loot points (spawn/structure issues first, loot
/// issues appended after). Returns the [`MapFormatError`] from `to_grid`
/// when the `MapData` itself is inconsistent with its dims (bad
/// lengths/palette); data produced by [`shared::map_format::decode_map`]
/// always converts.
pub fn validate_map_data(
    data: &MapData,
    cfg: &MapValidationConfig,
) -> Result<Vec<MapIssue>, MapFormatError> {
    let grid = data.to_grid()?;
    Ok(validate_map_with_loot(
        &grid,
        &map_data_spawns(data),
        &map_data_loot(data),
        cfg,
    ))
}

/// Environment variable opting shipped-map startups into strict
/// validation (see [`strict_enabled_for`]). Read by the server and
/// client startup log helpers via [`strict_validation_enabled`];
/// unset by default, so both startups stay warn-only.
pub const STRICT_VALIDATION_ENV: &str = "BR_MAP_STRICT";

/// Pure predicate for [`STRICT_VALIDATION_ENV`] values: `Some(v)` is
/// truthy iff `v` equals (ASCII case-insensitively) exactly one of
/// `"1"`, `"true"`, `"yes"`, `"on"`. Everything else is false:
/// `None` (unset / non-UTF-8), `""` (empty), `"0"`, `"false"`, `"no"`,
/// `"off"`, any other garbage, and any value with surrounding
/// whitespace (no trimming is performed — the set above is pinned).
/// Tests use this helper directly so they never mutate the process
/// environment.
pub fn strict_enabled_for(value: Option<&str>) -> bool {
    match value {
        Some(v) => {
            v.eq_ignore_ascii_case("1")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes")
                || v.eq_ignore_ascii_case("on")
        }
        None => false,
    }
}

/// True when strict shipped-map validation is opted into via
/// `BR_MAP_STRICT` (see [`strict_enabled_for`] for the exact truthy
/// set). A non-UTF-8 value reads as unset (false).
pub fn strict_validation_enabled() -> bool {
    strict_enabled_for(std::env::var(STRICT_VALIDATION_ENV).ok().as_deref())
}

/// True iff strict mode is on AND `issues` contains at least one
/// [`Severity::Error`] issue. Warnings alone never fail, and in
/// non-strict mode nothing fails (warn-only startup, as before).
pub fn strict_should_fail(issues: &[MapIssue], strict: bool) -> bool {
    strict && issues.iter().any(|i| i.severity == Severity::Error)
}

/// One-line summary of a validation result, shared by the server and
/// client warn-only startup logs: `"PASS (0 issues)"` when clean, else
/// `"{errors} error(s), {warnings} warning(s)"`.
pub fn summarize_map_issues(issues: &[MapIssue]) -> String {
    if issues.is_empty() {
        return "PASS (0 issues)".to_string();
    }
    let errors = issues
        .iter()
        .filter(|i| i.severity == Severity::Error)
        .count();
    let warnings = issues
        .iter()
        .filter(|i| i.severity == Severity::Warning)
        .count();
    format!("{errors} error(s), {warnings} warning(s)")
}

/// True when `path` ends in `.brmp` (case-insensitive).
fn is_brmp_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .map(|e| e.eq_ignore_ascii_case("brmp"))
        .unwrap_or(false)
}

/// True when the CLI input should be read as BRMP: the path ends in
/// `.brmp` (case-insensitive) or the bytes start with the BRMP magic.
fn is_brmp_input(path: &str, data: &[u8]) -> bool {
    is_brmp_path(path) || data.starts_with(&MAP_MAGIC)
}

// ===========================================================================
// CLI layer (dump format shared by the `vox` writer and this reader;
// see docs/MAP.md)
// ===========================================================================

const USAGE: &str = "\
usage: tools mapcheck [--json] [--active [fixed|procedural|large400|active]] <dumpfile|.brmp> [spawnfile]
  --active    validate the live generated map in-process instead of a
              file (kind defaults to `active`, i.e. BR_MAP selection);
              spawns come from the shared spawn API
              (`shared::voxel::spawn_points_on_grid`; under
              BR_MAP_FILE, `active` uses the file's embedded spawns and
              loot via the single-load
              `shared::voxel::build_active_map_with_spawns_and_loot`)

Validate a voxel map. Prints issues grouped by severity, or one JSON
object with `--json` (exit codes unchanged; usage/IO/format errors
still go to stderr as text).
Exit code: 0 = no errors (warnings allowed), 1 = at least one error,
2 = usage / IO / format error.

Input format is auto-detected: `.brmp` extension or BRMP magic bytes
select the BRMP reader (`shared::map_format`), anything else is read as
the dump format below. BRMP maps are validated with their embedded
spawn points unless a spawnfile is given, which then overrides them;
their embedded loot points are always validated (dump/generated modes
embed none). Loot issues are appended after spawn/structure issues.

With the dump format and no spawnfile the map is validated structurally
only (border, no-grapple ratio, floating voxels): spawn checks and
reachability are skipped and the output says so. The dump path has no
loot points to validate.

Dump format (written by `tools vox <file.vox> [out.dump]`):
  little-endian i32 x, y, z (dims.x, dims.y, dims.z), then dims.x*dims.y*dims.z
  voxel bytes row-major (x + y*dims.x + z*dims.x*dims.y, 0 = empty), then
  the same number of no_grapple bytes (0/1). Length must match exactly.
  Palette and .vox colours beyond grid palette ids are not stored.

Spawnfile format (tools CLI interim; BRMP embedded spawns preferred):
  UTF-8 text, one spawn per non-blank, non-`#` line as `x y z`
  (feet position, world metres, finite floats).";

/// Header size of the dump format: 3 x `i32` LE grid dims.
pub const DUMP_HEADER_BYTES: usize = 12;

/// Serialize a grid to the dump format (see [`USAGE`]). This is the write
/// side of the format the `vox` CLI uses for its optional `[out.dump]`
/// argument, so a `.vox` import (`parse_vox` in `crate`) can be piped into
/// `mapcheck` without an intermediate format. Palette is not included.
pub fn dump_bytes(grid: &VoxelGrid) -> Vec<u8> {
    let mut out = Vec::with_capacity(DUMP_HEADER_BYTES + grid.voxels.len() + grid.no_grapple.len());
    for d in [grid.dims.x, grid.dims.y, grid.dims.z] {
        out.extend_from_slice(&d.to_le_bytes());
    }
    out.extend_from_slice(&grid.voxels);
    out.extend(grid.no_grapple.iter().map(|&ng| u8::from(ng)));
    out
}

/// Write [`dump_bytes`] for `grid` to `path` atomically (sibling
/// `.tmp` file + rename, like `save_map`); returns the byte length.
pub fn write_dump(grid: &VoxelGrid, path: &std::path::Path) -> std::io::Result<usize> {
    let bytes = dump_bytes(grid);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, &bytes)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(bytes.len())
}

/// Parse the dump format written by [`dump_bytes`]; see [`USAGE`].
pub fn parse_dump_bytes(data: &[u8]) -> Result<VoxelGrid, String> {
    if data.len() < 12 {
        return Err(format!(
            "dump too short: need at least 12 header bytes, got {}",
            data.len()
        ));
    }
    let rd =
        |off: usize| i32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]]);
    let dims = IVec3::new(rd(0), rd(4), rd(8));
    if dims.x <= 0 || dims.y <= 0 || dims.z <= 0 {
        return Err(format!("dump dims {dims:?} are non-positive"));
    }
    let n = (dims.x as usize)
        .checked_mul(dims.y as usize)
        .and_then(|v| v.checked_mul(dims.z as usize))
        .ok_or_else(|| format!("dump dims {dims:?} overflow voxel count"))?;
    let expected = n
        .checked_mul(2)
        .and_then(|v| v.checked_add(12))
        .ok_or_else(|| "dump expected length overflows".to_string())?;
    if data.len() < expected {
        return Err(format!(
            "dump truncated: dims {dims:?} require {expected} bytes, got {}",
            data.len()
        ));
    }
    if data.len() > expected {
        return Err(format!(
            "dump has trailing bytes: dims {dims:?} require exactly {expected} bytes, got {} \
             (dump format may have drifted from the `vox` writer)",
            data.len()
        ));
    }
    Ok(VoxelGrid {
        dims,
        voxels: data[12..12 + n].to_vec(),
        no_grapple: data[12 + n..12 + 2 * n].iter().map(|&b| b != 0).collect(),
    })
}

/// Parse the spawnfile format (see [`USAGE`]).
pub fn parse_spawns_text(text: &str) -> Result<Vec<Vec3>, String> {
    let mut spawns = Vec::new();
    for (lineno, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() != 3 {
            return Err(format!(
                "spawnfile line {}: expected `x y z`, got `{line}`",
                lineno + 1
            ));
        }
        let mut xyz = [0.0f32; 3];
        for (slot, part) in xyz.iter_mut().zip(parts.iter()) {
            let v: f32 = part
                .parse()
                .map_err(|_| format!("spawnfile line {}: `{part}` is not a float", lineno + 1))?;
            if !v.is_finite() {
                return Err(format!(
                    "spawnfile line {}: `{part}` is not finite",
                    lineno + 1
                ));
            }
            *slot = v;
        }
        spawns.push(Vec3::new(xyz[0], xyz[1], xyz[2]));
    }
    Ok(spawns)
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// Render a validation report as a single JSON object (see `--json` in
/// [`USAGE`]). Field order fixed; `issues` preserves validator order.
pub fn issues_to_json(
    issues: &[MapIssue],
    source: &str,
    brmp_name: Option<&str>,
    dims: IVec3,
    spawn_count: usize,
    structure_only: bool,
) -> String {
    let errors = issues
        .iter()
        .filter(|i| i.severity == Severity::Error)
        .count();
    let warnings = issues
        .iter()
        .filter(|i| i.severity == Severity::Warning)
        .count();
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"source\": \"{}\",\n", json_escape(source)));
    match brmp_name {
        Some(name) => out.push_str(&format!("  \"brmp_name\": \"{}\",\n", json_escape(name))),
        None => out.push_str("  \"brmp_name\": null,\n"),
    }
    out.push_str(&format!(
        "  \"dims\": [{}, {}, {}],\n",
        dims.x, dims.y, dims.z
    ));
    out.push_str(&format!("  \"spawns\": {spawn_count},\n"));
    out.push_str(&format!("  \"structure_only\": {structure_only},\n"));
    out.push_str(&format!("  \"pass\": {},\n", errors == 0));
    out.push_str(&format!("  \"errors\": {errors},\n"));
    out.push_str(&format!("  \"warnings\": {warnings},\n"));
    if issues.is_empty() {
        out.push_str("  \"issues\": []\n");
    } else {
        out.push_str("  \"issues\": [\n");
        for (i, issue) in issues.iter().enumerate() {
            let severity = match issue.severity {
                Severity::Error => "error",
                Severity::Warning => "warning",
            };
            let voxel = match issue.voxel {
                Some(v) => format!("[{}, {}, {}]", v.x, v.y, v.z),
                None => "null".to_string(),
            };
            out.push_str(&format!(
                "    {{\"severity\": \"{severity}\", \"kind\": \"{:?}\", \"voxel\": {voxel}, \"message\": \"{}\"}}",
                issue.kind,
                json_escape(&issue.message)
            ));
            if i + 1 < issues.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ]\n");
    }
    out.push('}');
    out
}

fn format_voxel(v: Option<IVec3>) -> String {
    match v {
        Some(v) => format!("({},{},{})", v.x, v.y, v.z),
        None => "-".to_string(),
    }
}

/// Spawn count validated by `--active`: the default player count
/// (`Config::default().max_players`, currently 20). The server's
/// warn-only startup validation uses its live config value instead;
/// tools validates offline against defaults.
pub fn active_spawn_count() -> usize {
    shared::Config::default().max_players
}

/// Spawn list for one `--active` kind on an already-built grid.
///
/// Generated kinds delegate to the shared spawn API
/// (`shared::voxel::spawn_points_on_grid`, the single source of truth
/// also used by server sim and client local spawn since the spawn
/// unification): `Fixed` is the shared golden spiral (spawn #0
/// `(32, 1, 32)`) snapped onto `grid`, `Large400` is the shared wide
/// centre spiral snapped onto `grid`, and `Procedural` is
/// `mapgen::spawn_points(TEST_MAP_SEED, count)` snapped onto `grid` —
/// on the remapped procedural grid the snap is the identity (the remap
/// rewrites palette ids only, so the solid set is identical to
/// mapgen's and each mapgen spawn already sits on its surface), i.e.
/// the same points the old unsnapped mapgen call returned.
///
/// `Active` with a BRMP embedded set (`Some`, BR_MAP_FILE selected)
/// uses that set as authored, mirroring `build_active_map`
/// precedence — pass the set from the shared single-load
/// construction ([`shared::voxel::build_active_map_with_spawns_and_loot`],
/// see [`active_map_and_spawns_and_loot`]); without it (`None`) it resolves by the
/// current BR_MAP env flags (`shared::voxel::active_map_kind`)
/// through the same shared call. `Some(&[])` (a BRMP file embedding
/// no spawns) yields no spawns: structure-only validation, exactly
/// as before. `grid` must be the map built for `kind`, as
/// [`shared::voxel::spawn_points_on_grid`] requires.
pub fn active_spawns_for(
    kind: crate::mapbench::MapKind,
    grid: &VoxelGrid,
    brmp_embedded: Option<&[Vec3]>,
) -> Vec<Vec3> {
    use shared::voxel::{ActiveMapKind, spawn_points_on_grid};
    let count = active_spawn_count();
    match kind {
        crate::mapbench::MapKind::Fixed => spawn_points_on_grid(grid, ActiveMapKind::Fixed, count),
        crate::mapbench::MapKind::Procedural => {
            spawn_points_on_grid(grid, ActiveMapKind::Procedural, count)
        }
        crate::mapbench::MapKind::Large400 => {
            spawn_points_on_grid(grid, ActiveMapKind::Large, count)
        }
        crate::mapbench::MapKind::Active => {
            if let Some(embedded) = brmp_embedded {
                embedded.to_vec()
            } else {
                spawn_points_on_grid(grid, shared::voxel::active_map_kind(), count)
            }
        }
    }
}

/// JSON `source` label for `--active` runs: `active:brmp:<path>` when
/// the Active kind resolved through `BR_MAP_FILE`, else `active:<kind>`.
pub fn active_json_source(kind: crate::mapbench::MapKind, brmp_path: Option<&str>) -> String {
    match (kind, brmp_path) {
        (crate::mapbench::MapKind::Active, Some(p)) => format!("active:brmp:{p}"),
        _ => format!("active:{}", kind.label()),
    }
}

/// Build the grid + spawn list for `--active <kind>` (same
/// construction as the live game maps). Returns (grid, spawns,
/// structure_only, source label). Generated-kind spawns come from
/// the shared spawn API (see [`active_spawns_for`]); reachability
/// still skips above 64M cells.
///
/// `Active` goes through the shared single-load construction
/// ([`shared::voxel::build_active_map_with_spawns_and_loot`], see
/// [`active_map_and_spawns_and_loot`]): under `BR_MAP_FILE` the grid
/// and its embedded spawn set come from that one load — the same
/// authored set server joins and startup validation use — with no
/// second file reload here (an invalid file panics inside the shared
/// seam, matching `build_active_map`). Other kinds keep the
/// [`crate::mapbench::build_map`] construction. This spawns-only
/// wrapper discards the embedded loot list; the `--active` CLI uses
/// [`active_map_and_spawns_and_loot`] so loot validation runs over
/// the same single load.
pub fn active_map_and_spawns(
    kind: crate::mapbench::MapKind,
) -> (VoxelGrid, Vec<Vec3>, bool, String) {
    let (grid, spawns, _loot, structure_only, source) = active_map_and_spawns_and_loot(kind);
    (grid, spawns, structure_only, source)
}

/// [`active_map_and_spawns`] plus the embedded loot list, from the
/// same single shared construction
/// ([`shared::voxel::build_active_map_with_spawns_and_loot`]). Returns
/// (grid, spawns, loot, structure_only, source label). Under
/// `BR_MAP_FILE` the spawns and loot validated here are the file's
/// authored embedded sets from that one load — the same loot the
/// server will consume (snapped there) — with no second file reload.
/// Generated kinds embed no loot (the seam returns an empty list,
/// exactly as the server's derived-loot modes require), so loot
/// validation is a no-op there.
pub fn active_map_and_spawns_and_loot(
    kind: crate::mapbench::MapKind,
) -> (VoxelGrid, Vec<Vec3>, Vec<Vec3>, bool, String) {
    match kind {
        crate::mapbench::MapKind::Active => {
            let (grid, embedded, loot) = shared::voxel::build_active_map_with_spawns_and_loot();
            let source = crate::mapbench::active_source_label(
                shared::brmp_map_path().as_deref(),
                shared::large_map_enabled(),
                shared::procedural_map_enabled(),
            );
            let brmp_embedded = if shared::brmp_map_path().is_some() {
                Some(&embedded[..])
            } else {
                None
            };
            let spawns = active_spawns_for(kind, &grid, brmp_embedded);
            let structure_only = spawns.is_empty();
            (grid, spawns, loot, structure_only, source)
        }
        _ => {
            let built = crate::mapbench::build_map(kind);
            let spawns = active_spawns_for(kind, &built.grid, None);
            let structure_only = spawns.is_empty();
            (built.grid, spawns, Vec::new(), structure_only, built.source)
        }
    }
}

/// Print the grouped text report and return the exit code
/// (0 = no errors, 1 = at least one error).
fn print_grouped_issues(errors: &[&MapIssue], warnings: &[&MapIssue]) -> i32 {
    println!("== Errors ({}) ==", errors.len());
    for issue in errors {
        println!(
            "- [{:?}] voxel {}: {}",
            issue.kind,
            format_voxel(issue.voxel),
            issue.message
        );
    }
    println!("== Warnings ({}) ==", warnings.len());
    for issue in warnings {
        println!(
            "- [{:?}] voxel {}: {}",
            issue.kind,
            format_voxel(issue.voxel),
            issue.message
        );
    }
    if errors.is_empty() {
        println!(
            "mapcheck: PASS ({} error(s), {} warning(s))",
            errors.len(),
            warnings.len()
        );
        0
    } else {
        println!(
            "mapcheck: FAIL ({} error(s), {} warning(s))",
            errors.len(),
            warnings.len()
        );
        1
    }
}

/// `mapcheck` subcommand entry point. `args` excludes the `mapcheck` word.
/// Returns the process exit code (0 pass, 1 errors found, 2 usage/IO/format).
pub fn run_cli(args: &[String]) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    let active_mode = args.iter().any(|a| a == "--active");
    let filtered: Vec<String> = args
        .iter()
        .filter(|a| *a != "--json" && *a != "--active")
        .cloned()
        .collect();
    let args: &[String] = &filtered;
    match args.first().map(|s| s.as_str()) {
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            return 0;
        }
        None => {
            eprintln!("{USAGE}");
            return 2;
        }
        _ => {}
    }
    if args.len() > 2 {
        eprintln!("mapcheck: too many arguments\n{USAGE}");
        return 2;
    }
    if active_mode {
        if args.len() > 1 {
            eprintln!("mapcheck: --active takes at most one map kind\n{USAGE}");
            return 2;
        }
        let kind = match args.first().map(|s| crate::mapbench::MapKind::parse(s)) {
            None => crate::mapbench::MapKind::Active,
            Some(Some(k)) => k,
            Some(None) => {
                eprintln!("mapcheck: unknown --active map kind `{}`\n{USAGE}", args[0]);
                return 2;
            }
        };
        let (grid, spawns, loot, structure_only, source) = active_map_and_spawns_and_loot(kind);
        let issues = validate_map_with_loot(&grid, &spawns, &loot, &MapValidationConfig::default());
        let errors: Vec<&MapIssue> = issues
            .iter()
            .filter(|i| i.severity == Severity::Error)
            .collect();
        let warnings: Vec<&MapIssue> = issues
            .iter()
            .filter(|i| i.severity == Severity::Warning)
            .collect();
        let brmp_path = if kind == crate::mapbench::MapKind::Active {
            shared::brmp_map_path()
        } else {
            None
        };
        if json {
            println!(
                "{}",
                issues_to_json(
                    &issues,
                    &active_json_source(kind, brmp_path.as_deref()),
                    None,
                    grid.dims,
                    spawns.len(),
                    structure_only
                )
            );
            return if errors.is_empty() { 0 } else { 1 };
        }
        println!(
            "mapcheck: active {} ({source}) dims={:?} spawns={} loot={}",
            kind.label(),
            grid.dims,
            spawns.len(),
            loot.len()
        );
        if structure_only {
            println!(
                "note: no spawns for this active map kind; validating structure only \
                 (spawn checks and reachability skipped)"
            );
        }
        return print_grouped_issues(&errors, &warnings);
    }
    let dump_path = &args[0];
    let data = match std::fs::read(dump_path) {
        Ok(d) => d,
        Err(e) => {
            if is_brmp_path(dump_path) {
                eprintln!("mapcheck: cannot read BRMP map `{dump_path}`: {e}");
            } else {
                eprintln!("mapcheck: cannot read dump `{dump_path}`: {e}");
            }
            return 2;
        }
    };
    // BRMP input (by extension or magic) goes through the shared BRMP
    // codec; everything else keeps the original dump reader untouched.
    let brmp_data: Option<MapData> = if is_brmp_input(dump_path, &data) {
        match shared::map_format::decode_map(&data) {
            Ok(d) => Some(d),
            Err(e) => {
                eprintln!("mapcheck: {e}");
                return 2;
            }
        }
    } else {
        None
    };
    let grid = if let Some(md) = &brmp_data {
        match md.to_grid() {
            Ok(g) => g,
            Err(e) => {
                eprintln!("mapcheck: {e}");
                return 2;
            }
        }
    } else {
        match parse_dump_bytes(&data) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("mapcheck: {e}");
                return 2;
            }
        }
    };
    let spawnfile_given = args.len() == 2;
    let (spawns, structure_only) = if spawnfile_given {
        match std::fs::read_to_string(&args[1]) {
            Ok(text) => match parse_spawns_text(&text) {
                Ok(s) => (s, false),
                Err(e) => {
                    eprintln!("mapcheck: {e}");
                    return 2;
                }
            },
            Err(e) => {
                eprintln!("mapcheck: cannot read spawnfile `{}`: {e}", args[1]);
                return 2;
            }
        }
    } else if let Some(md) = &brmp_data {
        // No spawnfile: the BRMP embedded spawns are the spawn list
        // (structure-only only when the map embeds none at all).
        let embedded = map_data_spawns(md);
        let structure_only = embedded.is_empty();
        (embedded, structure_only)
    } else {
        (Vec::new(), true)
    };

    let cfg = MapValidationConfig::default();
    let issues = match (&brmp_data, spawnfile_given) {
        (Some(md), false) => match validate_map_data(md, &cfg) {
            Ok(i) => i,
            Err(e) => {
                eprintln!("mapcheck: {e}");
                return 2;
            }
        },
        // A spawnfile overrides the embedded spawns only; the file's
        // embedded loot is still validated (the server consumes it
        // regardless of any mapcheck spawnfile).
        (Some(md), true) => validate_map_with_loot(&grid, &spawns, &map_data_loot(md), &cfg),
        _ => validate_map(&grid, &spawns, &cfg),
    };
    let errors: Vec<&MapIssue> = issues
        .iter()
        .filter(|i| i.severity == Severity::Error)
        .collect();
    let warnings: Vec<&MapIssue> = issues
        .iter()
        .filter(|i| i.severity == Severity::Warning)
        .collect();

    if json {
        println!(
            "{}",
            issues_to_json(
                &issues,
                dump_path,
                brmp_data.as_ref().map(|md| md.name.as_str()),
                grid.dims,
                spawns.len(),
                structure_only
            )
        );
        return if errors.is_empty() { 0 } else { 1 };
    }

    if let Some(md) = &brmp_data {
        println!(
            "mapcheck: BRMP source {dump_path} name={:?} dims={:?} spawns={} loot={}",
            md.name,
            md.dims,
            spawns.len(),
            md.loot_points.len()
        );
        if spawnfile_given {
            println!("note: spawnfile given; its spawns override the BRMP embedded spawns");
        }
    } else {
        println!(
            "mapcheck: {dump_path} dims={:?} spawns={}",
            grid.dims,
            spawns.len()
        );
    }
    if structure_only {
        println!(
            "note: no spawnfile given; validating structure only \
             (spawn checks and reachability skipped)"
        );
    }
    print_grouped_issues(&errors, &warnings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn voxel_center(v: IVec3) -> Vec3 {
        Vec3::new(
            (v.x as f32 + 0.5) * shared::voxel::VOXEL_SIZE,
            (v.y as f32 + 0.5) * shared::voxel::VOXEL_SIZE,
            (v.z as f32 + 0.5) * shared::voxel::VOXEL_SIZE,
        )
    }

    /// 16x16x16 arena: floor slab at y=0, perimeter walls solid y=0..8.
    fn arena() -> VoxelGrid {
        let mut g = VoxelGrid::empty(IVec3::new(16, 16, 16));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(15, 0, 15), 1);
        for i in 0..16 {
            for y in 0..8 {
                g.set(IVec3::new(i, y, 0), 1);
                g.set(IVec3::new(i, y, 15), 1);
                g.set(IVec3::new(0, y, i), 1);
                g.set(IVec3::new(15, y, i), 1);
            }
        }
        g
    }

    fn spawn_at(v: IVec3) -> Vec3 {
        voxel_center(v)
    }

    fn kinds(issues: &[MapIssue]) -> Vec<MapIssueKind> {
        issues.iter().map(|i| i.kind).collect()
    }

    #[test]
    fn good_arena_passes_clean() {
        let g = arena();
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(8, 1, 8))],
            &MapValidationConfig::default(),
        );
        assert_eq!(issues, Vec::new(), "issues: {issues:?}");
    }

    #[test]
    fn spawn_inside_wall_is_error() {
        let g = arena();
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(0, 1, 8))],
            &MapValidationConfig::default(),
        );
        assert!(
            kinds(&issues).contains(&MapIssueKind::SpawnInsideSolid),
            "{issues:?}"
        );
        assert!(
            issues
                .iter()
                .any(|i| i.kind == MapIssueKind::SpawnInsideSolid && i.severity == Severity::Error)
        );
    }

    #[test]
    fn floating_spawn_without_ground_is_error() {
        let g = arena();
        // Feet cell y=5: nearest solid below (floor y=0) is 5 voxels down,
        // beyond SPAWN_GROUND_SEARCH_VOXELS=4.
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(8, 5, 8))],
            &MapValidationConfig::default(),
        );
        assert!(
            kinds(&issues).contains(&MapIssueKind::SpawnNoGround),
            "{issues:?}"
        );
    }

    #[test]
    fn low_ceiling_is_error() {
        let mut g = arena();
        g.set(IVec3::new(8, 3, 8), 1);
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(8, 1, 8))],
            &MapValidationConfig::default(),
        );
        assert!(
            kinds(&issues).contains(&MapIssueKind::SpawnLowHeadroom),
            "{issues:?}"
        );
    }

    #[test]
    fn sealed_air_pocket_warns_unreachable_void() {
        let mut g = arena();
        let pocket = IVec3::new(10, 2, 10);
        for d in [
            IVec3::new(1, 0, 0),
            IVec3::new(-1, 0, 0),
            IVec3::new(0, 1, 0),
            IVec3::new(0, -1, 0),
            IVec3::new(0, 0, 1),
            IVec3::new(0, 0, -1),
        ] {
            g.set(pocket + d, 1);
        }
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(4, 1, 4))],
            &MapValidationConfig::default(),
        );
        let void = issues
            .iter()
            .find(|i| i.kind == MapIssueKind::UnreachableVoid)
            .expect("expected UnreachableVoid");
        assert_eq!(void.severity, Severity::Warning);
        assert_eq!(void.voxel, Some(pocket));
    }

    #[test]
    fn all_no_grapple_warns_excess_no_grapple() {
        let mut g = arena();
        for z in 0..g.dims.z {
            for y in 0..g.dims.y {
                for x in 0..g.dims.x {
                    let v = IVec3::new(x, y, z);
                    if g.get(v) != 0 {
                        g.set_no_grapple(v, true);
                    }
                }
            }
        }
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(8, 1, 8))],
            &MapValidationConfig::default(),
        );
        let ng = issues
            .iter()
            .find(|i| i.kind == MapIssueKind::ExcessNoGrapple)
            .expect("expected ExcessNoGrapple");
        assert_eq!(ng.severity, Severity::Warning);
    }

    #[test]
    fn spawn_without_grapple_anchors_warns_sparse() {
        // Every solid tagged no-grapple: anchors within range = 0.
        let mut g = arena();
        for z in 0..g.dims.z {
            for y in 0..g.dims.y {
                for x in 0..g.dims.x {
                    let v = IVec3::new(x, y, z);
                    if g.get(v) != 0 {
                        g.set_no_grapple(v, true);
                    }
                }
            }
        }
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(8, 1, 8))],
            &MapValidationConfig::default(),
        );
        let sparse = issues
            .iter()
            .find(|i| i.kind == MapIssueKind::SparseGrappleAnchors)
            .expect("expected SparseGrappleAnchors");
        assert_eq!(sparse.severity, Severity::Warning);
        assert_eq!(sparse.voxel, Some(IVec3::new(8, 1, 8)));
    }

    #[test]
    fn anchors_behind_no_grapple_ring_are_unreachable() {
        // Spawn sealed inside a full-height no-grapple ring (radius 3,
        // spawn column left empty): anchors exist beyond the ring, but
        // every raycast from the eye hits the ring first.
        let mut g = arena();
        for dz in -3..=3 {
            for dx in -3..=3 {
                if dx == 0 && dz == 0 {
                    continue;
                }
                for y in 0..g.dims.y {
                    let v = IVec3::new(8 + dx, y, 8 + dz);
                    g.set(v, 1);
                    g.set_no_grapple(v, true);
                }
            }
        }
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(8, 1, 8))],
            &MapValidationConfig::default(),
        );
        let sparse = issues
            .iter()
            .find(|i| i.kind == MapIssueKind::SparseGrappleAnchors)
            .expect("expected SparseGrappleAnchors behind the ring");
        assert_eq!(sparse.severity, Severity::Warning);
        assert_eq!(sparse.voxel, Some(IVec3::new(8, 1, 8)));
    }

    #[test]
    fn sparse_anchor_threshold_is_configurable() {
        let g = arena();
        let strict = MapValidationConfig {
            min_grapple_anchors_per_spawn: 100_000,
            ..MapValidationConfig::default()
        };
        let issues = validate_map(&g, &[spawn_at(IVec3::new(8, 1, 8))], &strict);
        assert!(
            kinds(&issues).contains(&MapIssueKind::SparseGrappleAnchors),
            "{issues:?}"
        );
        let off = MapValidationConfig {
            min_grapple_anchors_per_spawn: 0,
            ..MapValidationConfig::default()
        };
        let issues = validate_map(&g, &[spawn_at(IVec3::new(8, 1, 8))], &off);
        assert!(
            !kinds(&issues).contains(&MapIssueKind::SparseGrappleAnchors),
            "{issues:?}"
        );
    }

    #[test]
    fn open_border_is_error() {
        let mut g = arena();
        for y in 0..8 {
            g.set(IVec3::new(8, y, 0), 0);
        }
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(8, 1, 8))],
            &MapValidationConfig::default(),
        );
        assert!(
            kinds(&issues).contains(&MapIssueKind::BorderOpen),
            "{issues:?}"
        );
    }

    #[test]
    fn border_wall_voxels_is_configurable_on_arena() {
        // Default is the documented const, unchanged from before.
        assert_eq!(
            MapValidationConfig::default().border_wall_voxels,
            BORDER_WALL_VOXELS
        );
        // Arena perimeter walls are solid y=0..8 (dims.y = 16).
        let g = arena();
        let spawn = [spawn_at(IVec3::new(8, 1, 8))];

        let lower = MapValidationConfig {
            border_wall_voxels: 4,
            ..MapValidationConfig::default()
        };
        let issues = validate_map(&g, &spawn, &lower);
        assert_eq!(issues, Vec::new(), "issues: {issues:?}");

        // 12 exceeds the 8-voxel walls: required height follows config.
        let taller = MapValidationConfig {
            border_wall_voxels: 12,
            ..MapValidationConfig::default()
        };
        let issues = validate_map(&g, &spawn, &taller);
        assert_eq!(kinds(&issues), vec![MapIssueKind::BorderOpen], "{issues:?}");
        assert!(
            issues[0].message.contains("y in [0, 12)")
                && issues[0].message.contains("border_wall_voxels=12 voxels")
                && issues[0].message.contains("effective required 12 voxels"),
            "{}",
            issues[0].message
        );

        // Above dims.y the effective requirement clamps to dims.y (16),
        // while the message still reports the configured value.
        let clamped = MapValidationConfig {
            border_wall_voxels: 100,
            ..MapValidationConfig::default()
        };
        let issues = validate_map(&g, &spawn, &clamped);
        assert_eq!(kinds(&issues), vec![MapIssueKind::BorderOpen], "{issues:?}");
        assert!(
            issues[0].message.contains("y in [0, 16)")
                && issues[0].message.contains("border_wall_voxels=100 voxels")
                && issues[0].message.contains("effective required 16 voxels"),
            "{}",
            issues[0].message
        );
    }

    #[test]
    fn border_wall_voxels_retunes_test_map_border_rule() {
        // `build_test_map`: floor solid y=0..=3, perimeter lip y=4..=6,
        // so [0, 4) is solid and the default 8 fails only at y=7 (pinned
        // by `upstream_test_map_fails_only_the_border_rule`). Retuning
        // to 4 passes the border rule; 0 and negative (clamped to 0)
        // effectively disable the height requirement.
        let g = shared::build_test_map(shared::TEST_MAP_SEED);
        let spawn = [Vec3::new(32.0, 1.0, 32.0)];
        for height in [4, 0, -3] {
            let cfg = MapValidationConfig {
                border_wall_voxels: height,
                ..MapValidationConfig::default()
            };
            let issues = validate_map(&g, &spawn, &cfg);
            assert!(
                !kinds(&issues).contains(&MapIssueKind::BorderOpen),
                "border_wall_voxels={height}: {issues:?}"
            );
            assert_eq!(
                issues,
                Vec::new(),
                "border_wall_voxels={height}: {issues:?}"
            );
        }
    }

    #[test]
    fn empty_map_is_single_error() {
        let g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        let issues = validate_map(&g, &[], &MapValidationConfig::default());
        assert_eq!(kinds(&issues), vec![MapIssueKind::EmptyMap]);
        assert_eq!(issues[0].severity, Severity::Error);
    }

    #[test]
    fn spawn_out_of_bounds_is_error() {
        let g = arena();
        let issues = validate_map(
            &g,
            &[Vec3::new(-10.0, 1.0, 2.0)],
            &MapValidationConfig::default(),
        );
        assert!(
            kinds(&issues).contains(&MapIssueKind::SpawnOutOfBounds),
            "{issues:?}"
        );
    }

    #[test]
    fn loot_inside_solid_is_error() {
        let g = arena();
        let issues = validate_loot_points(&g, &[spawn_at(IVec3::new(0, 1, 8))]);
        assert_eq!(
            kinds(&issues),
            vec![MapIssueKind::LootInsideSolid],
            "{issues:?}"
        );
        assert_eq!(issues[0].severity, Severity::Error);
        assert_eq!(issues[0].voxel, Some(IVec3::new(0, 1, 8)));
        assert!(
            issues[0].message.contains("loot 0"),
            "{}",
            issues[0].message
        );
    }

    #[test]
    fn loot_floating_without_ground_is_error() {
        let g = arena();
        // Loot cell y=12: nearest solid below (floor y=0) is 12 voxels
        // down, beyond SPAWN_GROUND_SEARCH_VOXELS=4.
        let issues = validate_loot_points(&g, &[spawn_at(IVec3::new(8, 12, 8))]);
        assert_eq!(
            kinds(&issues),
            vec![MapIssueKind::LootNoGround],
            "{issues:?}"
        );
        assert_eq!(issues[0].severity, Severity::Error);
        assert_eq!(issues[0].voxel, Some(IVec3::new(8, 12, 8)));
        assert!(
            issues[0].message.contains("loot 0"),
            "{}",
            issues[0].message
        );
    }

    #[test]
    fn loot_out_of_bounds_is_error() {
        let g = arena();
        let issues = validate_loot_points(&g, &[Vec3::new(-10.0, 1.0, 2.0)]);
        assert_eq!(
            kinds(&issues),
            vec![MapIssueKind::LootOutOfBounds],
            "{issues:?}"
        );
        assert_eq!(issues[0].severity, Severity::Error);
        assert_eq!(
            issues[0].voxel,
            Some(VoxelGrid::world_to_voxel(Vec3::new(-10.0, 1.0, 2.0)))
        );
    }

    #[test]
    fn correctly_snapped_loot_passes_and_has_no_headroom_check() {
        // Arena floor is solid at y=0 (surface top 0.25 m); the server
        // snap (`snap_loot_to_grid`) places loot at surface + 0.5 m =
        // 0.75 m, whose cell (y=3) is 3 voxels above the top solid —
        // within SPAWN_GROUND_SEARCH_VOXELS=4, so snapped loot is clean.
        let mut g = arena();
        let snapped = [
            Vec3::new(2.125, 0.75, 2.125),
            Vec3::new(2.125, 0.375, 2.125), // cell-centre authorship (y=1)
        ];
        assert_eq!(
            validate_loot_points(&g, &snapped),
            Vec::new(),
            "snapped loot must be clean"
        );
        // No headroom check for loot (small pickup, not a capsule): a
        // solid 2 voxels above the loot cell does not flag it, unlike
        // SpawnLowHeadroom for a spawn at the same cell.
        g.set(IVec3::new(8, 3, 8), 1);
        assert_eq!(
            validate_loot_points(&g, &[spawn_at(IVec3::new(8, 1, 8))]),
            Vec::new(),
            "loot under a low ceiling must not flag headroom"
        );
    }

    #[test]
    fn validate_map_with_loot_empty_loot_matches_validate_map() {
        // Generated/dump modes embed no loot: the loot-appending helper
        // must be exactly validate_map there (pins unchanged).
        let g = arena();
        let spawns = [spawn_at(IVec3::new(8, 1, 8))];
        let cfg = MapValidationConfig::default();
        assert_eq!(
            validate_map_with_loot(&g, &spawns, &[], &cfg),
            validate_map(&g, &spawns, &cfg)
        );
        assert_eq!(validate_loot_points(&g, &[]), Vec::new());
    }

    #[test]
    fn floating_voxel_column_warns() {
        let mut g = arena();
        g.set(IVec3::new(8, 0, 8), 0); // remove column foundation
        g.set(IVec3::new(8, 5, 8), 1); // lowest solid in column now floats at y=5
        let issues = validate_map(
            &g,
            &[spawn_at(IVec3::new(4, 1, 4))],
            &MapValidationConfig::default(),
        );
        let f = issues
            .iter()
            .find(|i| i.kind == MapIssueKind::FloatingVoxel)
            .expect("expected FloatingVoxel");
        assert_eq!(f.severity, Severity::Warning);
        assert_eq!(f.voxel, Some(IVec3::new(8, 5, 8)));
    }

    #[test]
    fn issues_to_json_shape_and_escaping() {
        let issues = vec![
            MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::BorderOpen,
                voxel: Some(IVec3::new(1, 2, 3)),
                message: "wall \"gap\" here\nsecond line".to_string(),
            },
            MapIssue {
                severity: Severity::Warning,
                kind: MapIssueKind::ExcessNoGrapple,
                voxel: None,
                message: "ratio".to_string(),
            },
        ];
        let json = issues_to_json(
            &issues,
            "some\"path.dump",
            None,
            IVec3::new(16, 16, 16),
            1,
            false,
        );
        assert!(json.contains("\"source\": \"some\\\"path.dump\""), "{json}");
        assert!(json.contains("\"brmp_name\": null"), "{json}");
        assert!(json.contains("\"dims\": [16, 16, 16]"), "{json}");
        assert!(json.contains("\"pass\": false"), "{json}");
        assert!(json.contains("\"errors\": 1"), "{json}");
        assert!(json.contains("\"warnings\": 1"), "{json}");
        assert!(json.contains("\"kind\": \"BorderOpen\""), "{json}");
        assert!(json.contains("\"voxel\": [1, 2, 3]"), "{json}");
        assert!(
            json.contains("wall \\\"gap\\\" here\\nsecond line"),
            "{json}"
        );
        assert!(json.contains("\"voxel\": null"), "{json}");
        let empty = issues_to_json(&[], "x.dump", Some("arena"), IVec3::new(1, 1, 1), 0, true);
        assert!(empty.contains("\"pass\": true"), "{empty}");
        assert!(empty.contains("\"issues\": []"), "{empty}");
        assert!(empty.contains("\"brmp_name\": \"arena\""), "{empty}");
    }

    // Exact-object pins for `issues_to_json`: the emitter is hand-rolled
    // (no serde_json dependency; see docs/DECISIONS.md) with documented
    // fixed field order, so full-string equality pins the parsed JSON
    // object, key order, and null-vs-absent optionals at once.
    #[test]
    fn issues_to_json_exact_mixed_object() {
        let issues = vec![
            MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::SpawnInsideSolid,
                voxel: Some(IVec3::new(4, 1, 4)),
                message: "spawn inside solid".to_string(),
            },
            MapIssue {
                severity: Severity::Warning,
                kind: MapIssueKind::FloatingVoxel,
                voxel: Some(IVec3::new(8, 5, 8)),
                message: "floating voxel".to_string(),
            },
            MapIssue {
                severity: Severity::Warning,
                kind: MapIssueKind::ExcessNoGrapple,
                voxel: None,
                message: "no-grapple ratio exceeded".to_string(),
            },
        ];
        let json = issues_to_json(
            &issues,
            "arena.brmp",
            Some("arena"),
            IVec3::new(32, 16, 32),
            2,
            false,
        );
        let expected = concat!(
            "{\n",
            "  \"source\": \"arena.brmp\",\n",
            "  \"brmp_name\": \"arena\",\n",
            "  \"dims\": [32, 16, 32],\n",
            "  \"spawns\": 2,\n",
            "  \"structure_only\": false,\n",
            "  \"pass\": false,\n",
            "  \"errors\": 1,\n",
            "  \"warnings\": 2,\n",
            "  \"issues\": [\n",
            "    {\"severity\": \"error\", \"kind\": \"SpawnInsideSolid\", \"voxel\": [4, 1, 4], \"message\": \"spawn inside solid\"},\n",
            "    {\"severity\": \"warning\", \"kind\": \"FloatingVoxel\", \"voxel\": [8, 5, 8], \"message\": \"floating voxel\"},\n",
            "    {\"severity\": \"warning\", \"kind\": \"ExcessNoGrapple\", \"voxel\": null, \"message\": \"no-grapple ratio exceeded\"}\n",
            "  ]\n",
            "}",
        );
        assert_eq!(json, expected);
    }

    #[test]
    fn issues_to_json_exact_empty_object() {
        let json = issues_to_json(&[], "clean.dump", None, IVec3::new(8, 8, 8), 0, true);
        let expected = concat!(
            "{\n",
            "  \"source\": \"clean.dump\",\n",
            "  \"brmp_name\": null,\n",
            "  \"dims\": [8, 8, 8],\n",
            "  \"spawns\": 0,\n",
            "  \"structure_only\": true,\n",
            "  \"pass\": true,\n",
            "  \"errors\": 0,\n",
            "  \"warnings\": 0,\n",
            "  \"issues\": []\n",
            "}",
        );
        assert_eq!(json, expected);
    }

    #[test]
    fn summarize_map_issues_empty_is_pass() {
        assert_eq!(summarize_map_issues(&[]), "PASS (0 issues)");
    }

    #[test]
    fn summarize_map_issues_counts_mixed_severities() {
        let issues = vec![
            MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::BorderOpen,
                voxel: None,
                message: "border".to_string(),
            },
            MapIssue {
                severity: Severity::Warning,
                kind: MapIssueKind::FloatingVoxel,
                voxel: Some(IVec3::new(1, 2, 3)),
                message: "floating".to_string(),
            },
            MapIssue {
                severity: Severity::Error,
                kind: MapIssueKind::SpawnNoGround,
                voxel: Some(IVec3::new(4, 1, 4)),
                message: "spawn".to_string(),
            },
            MapIssue {
                severity: Severity::Warning,
                kind: MapIssueKind::ExcessNoGrapple,
                voxel: None,
                message: "ratio".to_string(),
            },
            MapIssue {
                severity: Severity::Warning,
                kind: MapIssueKind::UnreachableVoid,
                voxel: None,
                message: "void".to_string(),
            },
        ];
        assert_eq!(summarize_map_issues(&issues), "2 error(s), 3 warning(s)");
        // Warnings-only still reports an explicit zero error count.
        assert_eq!(
            summarize_map_issues(&issues[1..2]),
            "0 error(s), 1 warning(s)"
        );
        // Errors-only likewise.
        assert_eq!(
            summarize_map_issues(&issues[..1]),
            "1 error(s), 0 warning(s)"
        );
    }

    #[test]
    fn strict_enabled_for_truthy_table() {
        // Pinned truthy set: "1", "true", "yes", "on" case-insensitive.
        for v in [
            "1", "true", "TRUE", "True", "tRuE", "yes", "YES", "yEs", "on", "ON", "oN",
        ] {
            assert!(strict_enabled_for(Some(v)), "{v:?} must be truthy");
        }
    }

    #[test]
    fn strict_enabled_for_falsy_table() {
        // Unset, empty, explicit negatives, garbage, and whitespace-
        // padded values (no trimming) are all false.
        assert!(!strict_enabled_for(None), "unset must be false");
        for v in [
            "", "0", "false", "FALSE", "False", "no", "NO", "off", "OFF", "2", "-1", "garbage",
            "enable", "y", "t", " true", "true ", " 1 ", "\ton",
        ] {
            assert!(!strict_enabled_for(Some(v)), "{v:?} must be false");
        }
    }

    #[test]
    fn strict_should_fail_table() {
        let err = MapIssue {
            severity: Severity::Error,
            kind: MapIssueKind::BorderOpen,
            voxel: None,
            message: "border".to_string(),
        };
        let warn = MapIssue {
            severity: Severity::Warning,
            kind: MapIssueKind::FloatingVoxel,
            voxel: Some(IVec3::new(1, 2, 3)),
            message: "floating".to_string(),
        };
        // Strict + error -> fail; strict + warnings-only / empty -> pass.
        assert!(strict_should_fail(std::slice::from_ref(&err), true));
        assert!(strict_should_fail(&[warn.clone(), err.clone()], true));
        assert!(!strict_should_fail(std::slice::from_ref(&warn), true));
        assert!(!strict_should_fail(&[], true));
        // Non-strict never fails, even with errors.
        assert!(!strict_should_fail(&[err], false));
        assert!(!strict_should_fail(&[warn], false));
        assert!(!strict_should_fail(&[], false));
    }

    #[test]
    fn grapple_coverage_guard_boundaries() {
        assert!(grapple_coverage_applies(0));
        assert!(grapple_coverage_applies(MAX_REACHABILITY_VOXELS));
        assert!(!grapple_coverage_applies(MAX_REACHABILITY_VOXELS + 1));
    }

    #[test]
    fn active_spawn_count_matches_default_config() {
        assert_eq!(active_spawn_count(), shared::Config::default().max_players);
        assert_eq!(active_spawn_count(), 20);
        // Fixed-kind spawn list honors it through active_spawns_for.
        let grid = shared::build_test_map(shared::TEST_MAP_SEED);
        assert_eq!(
            active_spawns_for(crate::mapbench::MapKind::Fixed, &grid, None).len(),
            active_spawn_count()
        );
    }

    #[test]
    fn active_json_source_labels() {
        use crate::mapbench::MapKind;
        assert_eq!(
            active_json_source(MapKind::Active, Some("m/map.brmp")),
            "active:brmp:m/map.brmp"
        );
        assert_eq!(active_json_source(MapKind::Active, None), "active:active");
        assert_eq!(
            active_json_source(MapKind::Fixed, Some("ignored.brmp")),
            "active:fixed"
        );
        assert_eq!(
            active_json_source(MapKind::Procedural, None),
            "active:procedural"
        );
    }

    #[test]
    fn active_spawns_for_prefers_brmp_embedded_for_active() {
        let grid = shared::build_test_map(shared::TEST_MAP_SEED);
        let embedded = [Vec3::new(1.0, 2.0, 3.0), Vec3::new(4.0, 5.0, 6.0)];
        // Active + BRMP embedded set: embedded spawns win over env
        // selection, returned as authored (unsnapped, full set).
        let spawns = active_spawns_for(crate::mapbench::MapKind::Active, &grid, Some(&embedded));
        assert_eq!(
            spawns,
            vec![Vec3::new(1.0, 2.0, 3.0), Vec3::new(4.0, 5.0, 6.0)]
        );
        // Fixed ignores the embedded set (spiral spawns, 20 of them).
        let fixed = active_spawns_for(crate::mapbench::MapKind::Fixed, &grid, Some(&embedded));
        assert_eq!(fixed.len(), 20);
        assert_eq!(fixed[0], Vec3::new(32.0, 1.0, 32.0));
    }

    #[test]
    fn active_brmp_tools_spawns_match_shared_embedded_set() {
        // Equivalence: the `--active` Active+BRMP spawn list is the
        // shared construction's authored embedded set — the same
        // `[f32; 3]` -> `Vec3` conversion `build_active_map_with_spawns`
        // applies to `MapData::spawn_points`, and the same list the
        // BRMP-file CLI path (`validate_map_data`) validates.
        let grid = shared::build_test_map(shared::TEST_MAP_SEED);
        let md = shared::map_format::MapData::from_grid(
            &grid,
            "brmp-spawns",
            vec![[0, 0, 0, 0]],
            vec![[32.0, 1.0, 32.0], [33.0, 1.0, 31.0], [31.0, 1.0, 33.0]],
        );
        let shared_embedded: Vec<Vec3> = md
            .spawn_points
            .iter()
            .map(|p| Vec3::new(p[0], p[1], p[2]))
            .collect();
        let spawns = active_spawns_for(
            crate::mapbench::MapKind::Active,
            &grid,
            Some(&shared_embedded),
        );
        assert_eq!(spawns, shared_embedded);
        assert_eq!(spawns, map_data_spawns(&md));
        // Empty embedded set stays empty (structure-only), as before.
        assert!(active_spawns_for(crate::mapbench::MapKind::Active, &grid, Some(&[])).is_empty());
    }

    #[test]
    fn active_spawns_for_large400_centre_and_snap() {
        // 512x8x512 voxels (128 m): the <=48 m spiral fits inside.
        // The shared Large-kind path is grid-relative (centre spiral +
        // snap), so it expresses this synthetic grid directly.
        let mut g = VoxelGrid::empty(IVec3::new(512, 8, 512));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(511, 0, 511), 1);
        let spawns = active_spawns_for(crate::mapbench::MapKind::Large400, &g, None);
        assert_eq!(spawns.len(), active_spawn_count());
        // Exactly the shared Large-kind spawns on this grid.
        assert_eq!(
            spawns,
            shared::voxel::spawn_points_on_grid(
                &g,
                shared::voxel::ActiveMapKind::Large,
                active_spawn_count(),
            )
        );
        // Centre of the 128 m grid at (64, _, 64), snapped to the floor
        // top (y=0 voxel -> surface 0.25 m).
        assert_eq!(spawns[0], Vec3::new(64.0, 0.25, 64.0));
        for s in &spawns {
            assert!(
                s.x >= 0.0 && s.x <= 128.0 && s.z >= 0.0 && s.z <= 128.0,
                "{s:?}"
            );
            assert_eq!(s.y, 0.25);
        }
    }

    #[test]
    fn active_spawns_for_fixed_matches_shared_spiral() {
        let g = shared::build_test_map(shared::TEST_MAP_SEED);
        let spawns = active_spawns_for(crate::mapbench::MapKind::Fixed, &g, None);
        assert_eq!(spawns.len(), 20);
        // Exactly the shared spiral, snapped onto the fixed grid.
        assert_eq!(
            spawns,
            shared::voxel::spawn_points_on_grid(&g, shared::voxel::ActiveMapKind::Fixed, 20,)
        );
        assert_eq!(spawns[0], Vec3::new(32.0, 1.0, 32.0));
        let issues = validate_map(&g, &spawns, &MapValidationConfig::default());
        assert_eq!(kinds(&issues), vec![MapIssueKind::BorderOpen], "{issues:?}");
    }

    #[test]
    fn active_spawns_for_procedural_matches_mapgen_on_remapped_grid() {
        // Pure kind-parameterized calls (no env mutation): the grid is
        // the remapped procedural grid `build_map_for_kind` builds,
        // whose solid set is identical to mapgen's (remap rewrites
        // palette ids only), so the shared snap is the identity and
        // tools spawns stay exactly the old mapgen spawn list.
        let grid = shared::voxel::build_map_for_kind(shared::voxel::ActiveMapKind::Procedural);
        let spawns = active_spawns_for(crate::mapbench::MapKind::Procedural, &grid, None);
        assert_eq!(
            spawns,
            shared::mapgen::spawn_points(shared::TEST_MAP_SEED as u64, active_spawn_count(),)
        );
        // Spawn #0: deterministic mapgen plateau point (not the fixed
        // centre), unchanged from the pre-delegation mapgen call.
        assert_eq!(spawns[0], Vec3::new(33.875, 3.25, 26.875));
    }

    #[test]
    fn active_procedural_map_validates_clean() {
        let (grid, spawns, structure_only, _source) =
            active_map_and_spawns(crate::mapbench::MapKind::Procedural);
        assert!(!structure_only);
        assert_eq!(spawns.len(), 20);
        let issues = validate_map(&grid, &spawns, &MapValidationConfig::default());
        assert_eq!(issues, Vec::new(), "{issues:?}");
    }

    #[test]
    fn upstream_test_map_fails_only_the_border_rule() {
        // shared::build_test_map(TEST_MAP_SEED) is the unified dev map
        // (server/client/prediction). Its perimeter is a 3-voxel lip
        // (y=4..6 on the y=0..3 floor), so the 2 m-from-y=0 border rule
        // flags every perimeter column at y=7 — by design for match maps
        // (see docs/MAP.md). Everything else, including spawn #0 at the
        // plateau centre (32, 1, 32) m, must validate clean.
        let g = shared::build_test_map(shared::TEST_MAP_SEED);
        let spawn = [Vec3::new(32.0, 1.0, 32.0)];
        let issues = validate_map(&g, &spawn, &MapValidationConfig::default());
        assert_eq!(kinds(&issues), vec![MapIssueKind::BorderOpen], "{issues:?}");
        let no_border = MapValidationConfig {
            check_border: false,
            ..MapValidationConfig::default()
        };
        let issues = validate_map(&g, &spawn, &no_border);
        assert_eq!(issues, Vec::new(), "issues: {issues:?}");
    }

    /// The live procedural map exactly as `build_active_map` builds it in
    /// its `BR_MAP=procedural` branch (`voxel.rs`), but constructed
    /// directly (no env var, which would race other tests).
    fn procedural_live_grid() -> VoxelGrid {
        let mut g = shared::mapgen::generate_test_map(shared::TEST_MAP_SEED as u64);
        shared::remap_mapgen_grid(&mut g);
        g
    }

    fn test_palette() -> Vec<[u8; 4]> {
        // Palette content is irrelevant to grid validation; entry 0 is
        // forced to transparent by `MapData::from_grid` anyway.
        (0..256u16)
            .map(|i| [(i % 256) as u8, (i % 251) as u8, 128, 255])
            .collect()
    }

    #[test]
    fn procedural_map_validates_clean() {
        // Pinned outcome for the live procedural map (seed 1337, remapped
        // exactly like `build_active_map`'s procedural branch, all 20
        // mapgen spawns): NO issues at all — not even a warning.
        //
        // Why this differs from `build_test_map` above (which pins exactly
        // `[BorderOpen]`): the procedural perimeter is terrain
        // (`y <= surface`, surface clamped >= 2) backed by concrete
        // boundary walls solid up to `y=40`, so every perimeter column is
        // solid for `y in [0, 8)`. Every column also has terrain from
        // `y=0` (no floating heuristic hits), no-grapple voxels are only
        // glass + boundary caps (ratio far below 0.5), houses/tower have
        // door/window gaps so no air is fully enclosed, and the mapgen
        // spawns guarantee ground directly below + 8 voxels headroom
        // (the palette remap sends non-zero -> non-zero, preserving
        // solidity). If any of that regresses, this pin fails on purpose:
        // update it only with a matching mapgen/validator change.
        let g = procedural_live_grid();
        assert_eq!(g.dims, shared::mapgen::MAP_DIMS);
        let spawns = shared::mapgen::spawn_points(shared::TEST_MAP_SEED as u64, 20);
        assert_eq!(spawns.len(), 20);
        let issues = validate_map(&g, &spawns, &MapValidationConfig::default());
        assert_eq!(
            kinds(&issues),
            Vec::<MapIssueKind>::new(),
            "procedural map must validate clean, issues: {issues:?}"
        );
        assert_eq!(issues, Vec::new(), "issues: {issues:?}");
    }

    #[test]
    fn procedural_brmp_round_trip_validates_identically() {
        // Same pinned set as the in-memory procedural map (empty), via
        // BRMP: `from_grid` (spawns = mapgen spawn points) -> encode ->
        // decode -> `validate_map_data`. Cm quantization of the spawns
        // must not move any spawn out of its voxel cell.
        let g = procedural_live_grid();
        let spawns = shared::mapgen::spawn_points(shared::TEST_MAP_SEED as u64, 20);
        let spawns_f32: Vec<[f32; 3]> = spawns.iter().map(|p| [p.x, p.y, p.z]).collect();
        let data = shared::map_format::MapData::from_grid(
            &g,
            "procedural-live",
            test_palette(),
            spawns_f32,
        );

        let direct = validate_map_data(&data, &MapValidationConfig::default()).unwrap();
        assert_eq!(kinds(&direct), Vec::<MapIssueKind>::new(), "{direct:?}");

        let bytes = shared::map_format::encode_map(&data);
        let decoded = shared::map_format::decode_map(&bytes).unwrap();
        assert_eq!(decoded.name, "procedural-live");
        assert_eq!(decoded.dims, g.dims);
        assert_eq!(decoded.to_grid().unwrap(), g);
        assert_eq!(decoded.spawn_points.len(), spawns.len());
        for (decoded_p, orig) in decoded.spawn_points.iter().zip(spawns.iter()) {
            let dv = Vec3::new(decoded_p[0], decoded_p[1], decoded_p[2]);
            assert_eq!(
                VoxelGrid::world_to_voxel(dv),
                VoxelGrid::world_to_voxel(*orig),
                "cm quantization moved spawn {orig:?} to {dv:?}"
            );
        }

        let round_tripped = validate_map_data(&decoded, &MapValidationConfig::default()).unwrap();
        assert_eq!(
            kinds(&round_tripped),
            kinds(&direct),
            "BRMP round-trip changed validation outcome: {round_tripped:?}"
        );
        assert_eq!(round_tripped, Vec::new(), "{round_tripped:?}");
    }

    #[test]
    fn validate_map_data_converts_spawns_and_rejects_bad_data() {
        // Pure helper (no fs): embedded [f32;3] spawns are converted and
        // actually checked — a spawn inside the arena wall must be caught,
        // not silently skipped (the procedural pin above is `[]`, so it
        // alone could not catch a conversion that drops spawns).
        let g = arena();
        let inside_wall = spawn_at(IVec3::new(0, 1, 8));
        let data = shared::map_format::MapData::from_grid(
            &g,
            "arena",
            test_palette(),
            vec![[inside_wall.x, inside_wall.y, inside_wall.z]],
        );
        let issues = validate_map_data(&data, &MapValidationConfig::default()).unwrap();
        assert!(
            kinds(&issues).contains(&MapIssueKind::SpawnInsideSolid),
            "{issues:?}"
        );

        // Inconsistent MapData is a format error, not a silent pass.
        let mut bad = data.clone();
        bad.voxels.pop();
        assert_eq!(
            validate_map_data(&bad, &MapValidationConfig::default()),
            Err(MapFormatError::LengthMismatch)
        );
    }

    #[test]
    fn validate_map_data_bad_loot_appended_after_spawn_issues() {
        // BRMP round-trip: embedded bad spawn (inside the arena wall)
        // and embedded bad loot (floating 12 voxels over the floor).
        // Both must be reported, loot kinds strictly after every
        // spawn/structure kind (documented ordering), and the outcome
        // must survive encode -> decode (cm quantization must not move
        // either point out of its offending cell).
        let g = arena();
        let wall_spawn = spawn_at(IVec3::new(0, 1, 8));
        let floating_loot = spawn_at(IVec3::new(8, 12, 8));
        let mut data = shared::map_format::MapData::from_grid(
            &g,
            "arena-bad-loot",
            test_palette(),
            vec![[wall_spawn.x, wall_spawn.y, wall_spawn.z]],
        );
        data.loot_points = vec![[floating_loot.x, floating_loot.y, floating_loot.z]];

        let direct = validate_map_data(&data, &MapValidationConfig::default()).unwrap();
        let spawn_pos = direct
            .iter()
            .position(|i| i.kind == MapIssueKind::SpawnInsideSolid)
            .expect("embedded bad spawn must be caught");
        let loot_pos = direct
            .iter()
            .position(|i| i.kind == MapIssueKind::LootNoGround)
            .expect("embedded bad loot must be caught");
        assert!(
            loot_pos > spawn_pos,
            "loot issues must follow spawn/structure issues: {direct:?}"
        );
        assert!(
            direct[loot_pos..].iter().all(|i| matches!(
                i.kind,
                MapIssueKind::LootOutOfBounds
                    | MapIssueKind::LootInsideSolid
                    | MapIssueKind::LootNoGround
            )),
            "loot issues must be a suffix: {direct:?}"
        );
        assert_eq!(direct[loot_pos].severity, Severity::Error);
        assert!(
            direct[loot_pos].message.contains("loot 0"),
            "{}",
            direct[loot_pos].message
        );

        let bytes = shared::map_format::encode_map(&data);
        let decoded = shared::map_format::decode_map(&bytes).unwrap();
        assert_eq!(decoded.loot_points.len(), 1);
        let round_tripped = validate_map_data(&decoded, &MapValidationConfig::default()).unwrap();
        assert_eq!(kinds(&round_tripped), kinds(&direct), "{round_tripped:?}");

        // Empty embedded loot (from_grid default) changes nothing: the
        // BRMP outcome is exactly validate_map over the same spawns.
        let mut clean_loot = data.clone();
        clean_loot.loot_points = vec![[2.125, 0.75, 2.125]]; // snapped on floor
        let with_good_loot =
            validate_map_data(&clean_loot, &MapValidationConfig::default()).unwrap();
        assert!(
            !kinds(&with_good_loot).iter().any(|k| matches!(
                k,
                MapIssueKind::LootOutOfBounds
                    | MapIssueKind::LootInsideSolid
                    | MapIssueKind::LootNoGround
            )),
            "snapped embedded loot must be clean: {with_good_loot:?}"
        );
    }

    #[test]
    fn active_map_and_spawns_and_loot_generated_kinds_have_empty_loot() {
        // Generated kinds embed no loot: the extended --active builder
        // returns an empty loot list and the same spawns/grid as the
        // spawns-only wrapper, so validate_map_with_loot over it is the
        // pinned clean procedural outcome.
        let (grid, spawns, loot, structure_only, _source) =
            active_map_and_spawns_and_loot(crate::mapbench::MapKind::Procedural);
        assert!(!structure_only);
        assert_eq!(spawns.len(), 20);
        assert_eq!(loot, Vec::new(), "generated modes embed no loot");
        let issues = validate_map_with_loot(&grid, &spawns, &loot, &MapValidationConfig::default());
        assert_eq!(issues, Vec::new(), "{issues:?}");
    }

    #[test]
    fn dump_round_trip_and_spawnfile_parse() {
        let g = arena();
        let back = parse_dump_bytes(&dump_bytes(&g)).unwrap();
        assert_eq!(back, g);
        assert!(parse_dump_bytes(&dump_bytes(&g)[..20]).is_err());
        let spawns = parse_spawns_text("# comment\n\n2.125 0.375 2.125\n").unwrap();
        assert_eq!(spawns.len(), 1);
        assert!(parse_spawns_text("1 2\n").is_err());
        assert!(parse_spawns_text("nan 0 0\n").is_err());
    }

    #[test]
    fn write_dump_atomic_round_trip() {
        let g = arena();
        let dir = std::env::temp_dir();
        let path = dir.join(format!("brmp-dump-write-test-{}.dump", std::process::id()));
        let tmp = path.with_extension("tmp");
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&tmp);
        let len = write_dump(&g, &path).unwrap();
        assert_eq!(len, dump_bytes(&g).len());
        assert!(!tmp.exists(), "tmp sibling must be renamed away");
        let back = parse_dump_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(back, g);
        // Overwrite replaces cleanly.
        let empty = VoxelGrid::empty(IVec3::new(1, 1, 1));
        write_dump(&empty, &path).unwrap();
        assert!(!tmp.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cli_exit_codes() {
        let dir = std::env::temp_dir();
        let stamp = format!("mapcheck-test-{}", std::process::id());
        let dump = dir.join(format!("{stamp}-good.bin"));
        let bad_dump = dir.join(format!("{stamp}-bad.bin"));
        let spawnfile = dir.join(format!("{stamp}-spawns.txt"));
        let g = arena();
        std::fs::write(&dump, dump_bytes(&g)).unwrap();
        let mut bad = arena();
        for y in 0..8 {
            bad.set(IVec3::new(8, y, 0), 0);
        }
        std::fs::write(&bad_dump, dump_bytes(&bad)).unwrap();
        std::fs::write(&spawnfile, "2.125 0.375 2.125\n").unwrap();

        let good_args = vec![
            dump.to_string_lossy().into_owned(),
            spawnfile.to_string_lossy().into_owned(),
        ];
        assert_eq!(run_cli(&good_args), 0);
        // Structure-only mode (no spawnfile) also passes for the good map.
        assert_eq!(run_cli(&[dump.to_string_lossy().into_owned()]), 0);
        let bad_args = vec![bad_dump.to_string_lossy().into_owned()];
        assert_eq!(run_cli(&bad_args), 1);
        assert_eq!(run_cli(&["--help".to_string()]), 0);
        assert_eq!(run_cli(&[]), 2);
        let _ = std::fs::remove_file(&dump);
        let _ = std::fs::remove_file(&bad_dump);
        let _ = std::fs::remove_file(&spawnfile);
    }

    #[test]
    fn cli_brmp_exit_codes_and_detection() {
        let dir = std::env::temp_dir();
        let stamp = format!("mapcheck-brmp-test-{}", std::process::id());
        let good_brmp = dir.join(format!("{stamp}-good.brmp"));
        let good_bin = dir.join(format!("{stamp}-good.bin"));
        let bad_brmp = dir.join(format!("{stamp}-bad.brmp"));
        let bad_spawn_brmp = dir.join(format!("{stamp}-badspawn.brmp"));
        let bad_loot_brmp = dir.join(format!("{stamp}-badloot.brmp"));
        let corrupt_brmp = dir.join(format!("{stamp}-corrupt.brmp"));
        let spawnfile = dir.join(format!("{stamp}-spawns.txt"));

        let good_spawn = [2.125f32, 0.375, 2.125]; // arena cell (8,1,8) centre
        let good_data = shared::map_format::MapData::from_grid(
            &arena(),
            "arena-brmp",
            test_palette(),
            vec![good_spawn],
        );
        let good_bytes = shared::map_format::encode_map(&good_data);
        std::fs::write(&good_brmp, &good_bytes).unwrap();
        // Same BRMP bytes under a non-.brmp name: magic detection.
        std::fs::write(&good_bin, &good_bytes).unwrap();

        let mut bad = arena();
        for y in 0..8 {
            bad.set(IVec3::new(8, y, 0), 0); // BorderOpen
        }
        let bad_data = shared::map_format::MapData::from_grid(
            &bad,
            "arena-brmp-bad-border",
            test_palette(),
            vec![good_spawn],
        );
        std::fs::write(&bad_brmp, shared::map_format::encode_map(&bad_data)).unwrap();

        // Embedded spawn inside a wall solid; a good spawnfile overrides it.
        let wall_spawn = spawn_at(IVec3::new(0, 1, 8));
        let bad_spawn_data = shared::map_format::MapData::from_grid(
            &arena(),
            "arena-brmp-bad-spawn",
            test_palette(),
            vec![[wall_spawn.x, wall_spawn.y, wall_spawn.z]],
        );
        std::fs::write(
            &bad_spawn_brmp,
            shared::map_format::encode_map(&bad_spawn_data),
        )
        .unwrap();

        // Good embedded spawn but embedded loot inside a wall solid:
        // loot validation must fail the CLI (exit 1) even though the
        // spawn/structure are clean, and even when a good spawnfile
        // overrides the spawns (the server consumes embedded loot
        // regardless of a mapcheck spawnfile).
        let wall_loot = spawn_at(IVec3::new(0, 1, 8));
        let mut bad_loot_data = shared::map_format::MapData::from_grid(
            &arena(),
            "arena-brmp-bad-loot",
            test_palette(),
            vec![good_spawn],
        );
        bad_loot_data.loot_points = vec![[wall_loot.x, wall_loot.y, wall_loot.z]];
        std::fs::write(
            &bad_loot_brmp,
            shared::map_format::encode_map(&bad_loot_data),
        )
        .unwrap();
        std::fs::write(&corrupt_brmp, &good_bytes[..10]).unwrap();
        std::fs::write(&spawnfile, "2.125 0.375 2.125\n").unwrap();

        let s = |p: &std::path::Path| p.to_string_lossy().into_owned();
        // Embedded spawns are used when no spawnfile is given.
        assert_eq!(run_cli(&[s(&good_brmp)]), 0);
        assert_eq!(run_cli(&[s(&good_bin)]), 0);
        assert_eq!(run_cli(&[s(&bad_brmp)]), 1);
        assert_eq!(run_cli(&[s(&bad_spawn_brmp)]), 1);
        // Embedded bad loot fails validation (LootInsideSolid).
        assert_eq!(run_cli(&[s(&bad_loot_brmp)]), 1);
        // Explicit spawnfile overrides the embedded spawns.
        assert_eq!(run_cli(&[s(&bad_spawn_brmp), s(&spawnfile)]), 0);
        // ...but does not excuse embedded bad loot.
        assert_eq!(run_cli(&[s(&bad_loot_brmp), s(&spawnfile)]), 1);
        // Truncated BRMP is a format error (2), not a validation failure.
        assert_eq!(run_cli(&[s(&corrupt_brmp)]), 2);

        for p in [
            &good_brmp,
            &good_bin,
            &bad_brmp,
            &bad_spawn_brmp,
            &bad_loot_brmp,
            &corrupt_brmp,
            &spawnfile,
        ] {
            let _ = std::fs::remove_file(p);
        }
    }
}
