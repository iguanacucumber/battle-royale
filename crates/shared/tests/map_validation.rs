//! Standalone structural invariants for a small valid arena, asserted
//! directly through `WorldQuery` / `VoxelGrid`.
//!
//! This test deliberately does NOT import the `tools` validator: the
//! `shared` crate must not depend on `tools`. The same rules (in-bounds,
//! clear feet cell, solid ground below, headroom above, enclosed border,
//! low no-grapple ratio) are implemented for real in
//! `crates/tools/src/mapcheck.rs`; here they are mirrored locally so the
//! invariant is pinned on the frozen shared side too.

use glam::{IVec3, Vec3};
use shared::{TEST_MAP_SEED, VOXEL_SIZE, VoxelGrid, WorldQuery, build_test_map};

fn voxel_center(v: IVec3) -> Vec3 {
    Vec3::new(
        (v.x as f32 + 0.5) * VOXEL_SIZE,
        (v.y as f32 + 0.5) * VOXEL_SIZE,
        (v.z as f32 + 0.5) * VOXEL_SIZE,
    )
}

/// The live procedural map exactly as `build_active_map` builds it in its
/// `BR_MAP=procedural` branch (`voxel.rs`): `mapgen::generate_test_map`
/// at `TEST_MAP_SEED`, then the pub `remap_mapgen_grid` rewrite. Built
/// directly (no env var, which would race other tests).
fn procedural_live_grid() -> VoxelGrid {
    let mut g = shared::mapgen::generate_test_map(TEST_MAP_SEED as u64);
    shared::remap_mapgen_grid(&mut g);
    g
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

#[test]
fn arena_spawns_have_ground_headroom_and_clear_cells() {
    let grid = arena();
    // Feet cells (y=1 stands on the y=0 floor slab). Doors to the tools
    // validator defaults: headroom 8 voxels = 2.0 m, ground within 4 below.
    let feet_cells = [
        IVec3::new(8, 1, 8),
        IVec3::new(3, 1, 3),
        IVec3::new(12, 1, 12),
        IVec3::new(3, 1, 12),
    ];
    for cell in feet_cells {
        let spawn = voxel_center(cell);
        assert_eq!(VoxelGrid::world_to_voxel(spawn), cell);
        assert!(
            cell.x >= 0
                && cell.y >= 0
                && cell.z >= 0
                && cell.x < grid.dims.x
                && cell.y < grid.dims.y
                && cell.z < grid.dims.z,
            "spawn cell {cell:?} out of bounds"
        );
        assert!(!grid.is_solid(cell), "spawn cell {cell:?} inside solid");
        // Solid ground directly below (task rule: within a few voxels).
        assert!(
            grid.is_solid(IVec3::new(cell.x, cell.y - 1, cell.z)),
            "no solid ground below {cell:?}"
        );
        // >= 8 non-solid voxels of headroom from the feet cell upward.
        for dy in 0..8 {
            let above = IVec3::new(cell.x, cell.y + dy, cell.z);
            assert!(
                above.y >= grid.dims.y || !grid.is_solid(above),
                "blocked headroom at {above:?}"
            );
        }
        // The shared ground probe agrees there is ground under the spawn.
        assert!(grid.ground_height(spawn, spawn.y + 1.0).is_some());
    }
}

/// The upstream unified test map (`build_test_map(TEST_MAP_SEED)`, shared by
/// server sim / client meshing / prediction since c33be63): server spawn
/// #0 and client `LOCAL_SPAWN` are both the plateau centre (32, 1, 32) m.
/// That spawn must satisfy the same ground/headroom invariants. (Its
/// perimeter is only a 0.75 m lip, so it is a dev arena, not a closed
/// battle-royale border — see docs/MAP.md.)
#[test]
fn upstream_test_map_spawn_zero_invariants() {
    let grid = build_test_map(TEST_MAP_SEED);
    assert_eq!(grid.dims, IVec3::new(256, 40, 256));
    let spawn = Vec3::new(32.0, 1.0, 32.0);
    let cell = VoxelGrid::world_to_voxel(spawn);
    assert_eq!(cell, IVec3::new(128, 4, 128));
    assert!(!grid.is_solid(cell), "spawn cell inside solid");
    assert!(
        grid.is_solid(IVec3::new(cell.x, cell.y - 1, cell.z)),
        "no solid ground below spawn"
    );
    for dy in 0..8 {
        let above = IVec3::new(cell.x, cell.y + dy, cell.z);
        assert!(
            above.y >= grid.dims.y || !grid.is_solid(above),
            "blocked headroom at {above:?}"
        );
    }
    assert!(grid.ground_height(spawn, spawn.y + 1.0).is_some());
}

/// The procedural live map under the same mirrored rules (tools'
/// `validate_map` pins the exact outcome — clean, no issues — in
/// `crates/tools/src/mapcheck.rs`; shared cannot import tools, so the
/// rules are mirrored here as invariants). Unlike `build_test_map`, the
/// procedural border is closed: terrain (`y <= surface`, clamped >= 2)
/// plus concrete boundary walls solid to `y=40` cover `y in [0, 8)` on
/// every perimeter column, and every column has terrain from `y=0`.
#[test]
fn procedural_map_spawns_border_and_structure_invariants() {
    let grid = procedural_live_grid();
    assert_eq!(grid.dims, shared::mapgen::MAP_DIMS);

    // All 20 mapgen spawns: in bounds, clear feet cell, ground directly
    // below, 8 voxels headroom (mirrors the validator's spawn rules with
    // its documented thresholds; ground-directly-below is stronger than
    // the validator's within-4-voxels rule).
    let spawns = shared::mapgen::spawn_points(TEST_MAP_SEED as u64, 20);
    assert_eq!(spawns.len(), 20);
    for spawn in &spawns {
        let cell = VoxelGrid::world_to_voxel(*spawn);
        assert!(
            cell.x >= 0
                && cell.y >= 1
                && cell.z >= 0
                && cell.x < grid.dims.x
                && cell.y < grid.dims.y
                && cell.z < grid.dims.z,
            "spawn cell {cell:?} out of bounds for {spawn:?}"
        );
        assert!(!grid.is_solid(cell), "spawn cell {cell:?} inside solid");
        assert!(
            grid.is_solid(IVec3::new(cell.x, cell.y - 1, cell.z)),
            "no solid ground directly below spawn {spawn:?} cell {cell:?}"
        );
        for dy in 0..8 {
            let above = IVec3::new(cell.x, cell.y + dy, cell.z);
            assert!(
                above.y >= grid.dims.y || !grid.is_solid(above),
                "blocked headroom at {above:?} for spawn {spawn:?}"
            );
        }
        assert!(grid.ground_height(*spawn, spawn.y + 1.0).is_some());
    }

    // Border rule: every perimeter column solid for y in [0, 8).
    for z in 0..grid.dims.z {
        for x in 0..grid.dims.x {
            if x != 0 && z != 0 && x != grid.dims.x - 1 && z != grid.dims.z - 1 {
                continue;
            }
            for y in 0..8 {
                assert!(
                    grid.is_solid(IVec3::new(x, y, z)),
                    "open border column ({x},{z}) at y={y}"
                );
            }
        }
    }

    // Floating-voxel mirror: every column's lowest solid is at y=0
    // (terrain fills from the bottom), so no column floats.
    for z in 0..grid.dims.z {
        for x in 0..grid.dims.x {
            assert!(
                grid.is_solid(IVec3::new(x, 0, z)),
                "column ({x},{z}) has no solid at y=0"
            );
        }
    }

    // No-grapple ratio at or below the validator threshold (0.5).
    let solid = grid.voxels.iter().filter(|&&v| v != 0).count();
    let no_grapple = grid
        .voxels
        .iter()
        .zip(grid.no_grapple.iter())
        .filter(|pair| *pair.0 != 0 && *pair.1)
        .count();
    assert!(solid > 0);
    assert!(
        (no_grapple as f32 / solid as f32) <= 0.5,
        "no-grapple ratio {no_grapple}/{solid} exceeds 0.5"
    );
}

/// BRMP round-trip of the procedural live map (the format `tools
/// mapcheck` now reads and validates): grid and spawn cells survive
/// `from_grid -> encode -> decode -> to_grid`. Cm quantization of the
/// mapgen spawns (centres at .125 m offsets) must stay inside the
/// original voxel cells, so validation outcomes are unchanged.
#[test]
fn procedural_brmp_round_trip_preserves_grid_and_spawn_cells() {
    let grid = procedural_live_grid();
    let spawns = shared::mapgen::spawn_points(TEST_MAP_SEED as u64, 20);
    let spawns_f32: Vec<[f32; 3]> = spawns.iter().map(|p| [p.x, p.y, p.z]).collect();
    let palette: Vec<[u8; 4]> = (0..256u16)
        .map(|i| [(i % 256) as u8, (i % 251) as u8, 128, 255])
        .collect();
    let data =
        shared::map_format::MapData::from_grid(&grid, "procedural-live", palette, spawns_f32);

    let bytes = shared::map_format::encode_map(&data);
    let decoded = shared::map_format::decode_map(&bytes).unwrap();
    assert_eq!(decoded.name, "procedural-live");
    assert_eq!(decoded.dims, grid.dims);
    assert_eq!(decoded.to_grid().unwrap(), grid);
    assert_eq!(decoded.spawn_points.len(), spawns.len());
    for (decoded_p, orig) in decoded.spawn_points.iter().zip(spawns.iter()) {
        let dv = Vec3::new(decoded_p[0], decoded_p[1], decoded_p[2]);
        assert_eq!(
            VoxelGrid::world_to_voxel(dv),
            VoxelGrid::world_to_voxel(*orig),
            "cm quantization moved spawn {orig:?} to {dv:?}"
        );
    }
}

#[test]
fn arena_border_columns_solid_and_no_grapple_ratio_zero() {
    let grid = arena();
    // Border rule (tools validator): every perimeter column solid y in [0,8).
    for z in 0..grid.dims.z {
        for x in 0..grid.dims.x {
            if x != 0 && z != 0 && x != grid.dims.x - 1 && z != grid.dims.z - 1 {
                continue;
            }
            for y in 0..8 {
                assert!(
                    grid.is_solid(IVec3::new(x, y, z)),
                    "open border column ({x},{z}) at y={y}"
                );
            }
        }
    }
    let solid = grid.voxels.iter().filter(|&&v| v != 0).count();
    let no_grapple = grid
        .voxels
        .iter()
        .zip(grid.no_grapple.iter())
        .filter(|pair| *pair.0 != 0 && *pair.1)
        .count();
    assert!(solid > 0);
    assert_eq!(no_grapple, 0, "arena should have no NoGrapple solids");
    assert!((no_grapple as f32 / solid as f32) <= 0.5);
}
