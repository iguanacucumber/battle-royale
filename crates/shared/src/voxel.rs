//! Static voxel map: `CHUNK_SIZE^3` chunks, palette-indexed voxels.
//! The grid IS the collision world (plan ART STYLE). No runtime editing in v1.

use crate::world::WorldQuery;
use glam::{IVec3, Vec3};

pub const VOXEL_SIZE: f32 = 0.25;
pub const CHUNK_SIZE: i32 = 32;

#[derive(Debug, Clone, PartialEq)]
pub struct VoxelGrid {
    /// Grid dimensions in voxels.
    pub dims: IVec3,
    /// Palette indices, row-major x + y*dims.x + z*dims.x*dims.y. 0 = empty.
    pub voxels: Vec<u8>,
    /// Voxels tagged NoGrapple (bitset parallel to voxels, 1 = no-grapple).
    pub no_grapple: Vec<bool>,
}

impl VoxelGrid {
    pub fn empty(dims: IVec3) -> Self {
        let n = (dims.x.max(0) * dims.y.max(0) * dims.z.max(0)) as usize;
        Self {
            dims,
            voxels: vec![0; n],
            no_grapple: vec![false; n],
        }
    }
    fn idx(&self, v: IVec3) -> Option<usize> {
        if v.x < 0
            || v.y < 0
            || v.z < 0
            || v.x >= self.dims.x
            || v.y >= self.dims.y
            || v.z >= self.dims.z
        {
            return None;
        }
        Some((v.x + v.y * self.dims.x + v.z * self.dims.x * self.dims.y) as usize)
    }
    pub fn get(&self, v: IVec3) -> u8 {
        self.idx(v).map(|i| self.voxels[i]).unwrap_or(0)
    }
    pub fn set(&mut self, v: IVec3, palette: u8) {
        if let Some(i) = self.idx(v) {
            self.voxels[i] = palette;
        }
    }
    pub fn set_no_grapple(&mut self, v: IVec3, val: bool) {
        if let Some(i) = self.idx(v) {
            self.no_grapple[i] = val;
        }
    }
    pub fn world_to_voxel(p: Vec3) -> IVec3 {
        IVec3::new(
            (p.x / VOXEL_SIZE).floor() as i32,
            (p.y / VOXEL_SIZE).floor() as i32,
            (p.z / VOXEL_SIZE).floor() as i32,
        )
    }
    /// Fill an axis-aligned box in voxel coords with a palette id.
    /// `min`/`max` are inclusive voxel coords.
    pub fn fill_box(&mut self, min: IVec3, max: IVec3, palette: u8) {
        for z in min.z..=max.z {
            for y in min.y..=max.y {
                for x in min.x..=max.x {
                    self.set(IVec3::new(x, y, z), palette);
                }
            }
        }
    }

    /// Index of the chunk containing voxel `v` (32^3 voxels per chunk),
    /// using Euclidean division so negative coords map consistently.
    pub fn chunk_of(v: IVec3) -> IVec3 {
        IVec3::new(
            v.x.div_euclid(CHUNK_SIZE),
            v.y.div_euclid(CHUNK_SIZE),
            v.z.div_euclid(CHUNK_SIZE),
        )
    }

    /// Voxel-space bounds `(min inclusive, max exclusive)` of chunk `chunk`,
    /// unclamped (the caller intersects with the grid dims). For rendering /
    /// meshing: iterate `min..max` per axis to cover the chunk.
    pub fn chunk_bounds(chunk: IVec3) -> (IVec3, IVec3) {
        let min = chunk * CHUNK_SIZE;
        (min, min + IVec3::splat(CHUNK_SIZE))
    }

    /// Number of chunks needed to cover a grid of `dims` voxels, per axis.
    pub fn chunks_for_dims(dims: IVec3) -> IVec3 {
        IVec3::new(
            (dims.x.max(0) + CHUNK_SIZE - 1) / CHUNK_SIZE,
            (dims.y.max(0) + CHUNK_SIZE - 1) / CHUNK_SIZE,
            (dims.z.max(0) + CHUNK_SIZE - 1) / CHUNK_SIZE,
        )
    }
}

impl WorldQuery for VoxelGrid {
    fn is_solid(&self, voxel: IVec3) -> bool {
        if voxel.y < 0 {
            return true;
        } // floor of the world
        self.get(voxel) != 0
    }
    fn is_no_grapple(&self, voxel: IVec3) -> bool {
        self.idx(voxel).map(|i| self.no_grapple[i]).unwrap_or(false)
    }
    fn palette_at(&self, voxel: IVec3) -> u8 {
        self.get(voxel)
    }
    fn voxel_size(&self) -> f32 {
        VOXEL_SIZE
    }
}

/// Deterministic xorshift32 PRNG for map generation (no external crates,
/// no wall clock). Only used to scatter cover in [`build_test_map`].
struct SimpleRng(u32);
impl SimpleRng {
    fn next_u32(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }
    /// Value in `0..n` (n must be > 0).
    fn below(&mut self, n: u32) -> u32 {
        self.next_u32() % n
    }
}

/// Build the deterministic fixed-seed test map: 256x40x256 voxels
/// (64 m x 10 m x 64 m at 0.25 m voxels), palette ids 1..=8:
///
/// - 1: floor (top surface at y = 1.0 m everywhere)
/// - 2: spawn plateau top layer (flat, obstacle-free: voxels
///   x/z in 108..148, centre (32 m, 32 m); spawn at (32, 1, 32))
/// - 3: perimeter lip and low cover
/// - 4: stairs and ramp wooden steps
/// - 5: tower columns / platform supports
/// - 6: platform slabs
/// - 7: ruin walls, hut blocks, scattered cover
/// - 8: pillars, including one NoGrapple pillar top
///
/// Fixed features (independent of seed): two towers with top platforms,
/// a 12-step staircase to a platform, a 16-step ramp to a platform,
/// L-ruins with a doorway, and a NoGrapple-flagged pillar top plus a small
/// NoGrapple patch on the first tower's platform. `seed` only scatters
/// extra cover blocks (avoiding the plateau and the fixed structures), so
/// different seeds still share the same navigable skeleton.
///
/// Cost: allocation zeroes 2.6 M voxels; fills touch a few hundred
/// thousand cells. Measured well under the 50 ms budget in debug builds
/// (see PR notes); memory is ~5 MB (palette bytes + no-grapple bools).
/// Seed of the one shared test map every binary builds (server sim,
/// client render meshing and client prediction must all collide against
/// the identical grid or reconciliation fights the server).
pub const TEST_MAP_SEED: u32 = 1337;

pub fn build_test_map(seed: u32) -> VoxelGrid {
    let dims = IVec3::new(256, 40, 256);
    let mut g = VoxelGrid::empty(dims);
    let mut rng = SimpleRng(seed.wrapping_add(0x9E37_79B9).max(1));

    // Floor: solid voxels y 0..=3 => top surface y = 1.0 m.
    g.fill_box(IVec3::new(0, 0, 0), IVec3::new(255, 3, 255), 1);
    // Spawn plateau: recolour the top floor layer, keep it flat at 1.0 m.
    g.fill_box(IVec3::new(108, 3, 108), IVec3::new(147, 3, 147), 2);

    // Perimeter lip (3 voxels = 0.75 m) around the edge.
    g.fill_box(IVec3::new(0, 4, 0), IVec3::new(255, 6, 0), 3);
    g.fill_box(IVec3::new(0, 4, 255), IVec3::new(255, 6, 255), 3);
    g.fill_box(IVec3::new(0, 4, 0), IVec3::new(0, 6, 255), 3);
    g.fill_box(IVec3::new(255, 4, 0), IVec3::new(255, 6, 255), 3);

    // Staircase A: 12 steps (each 2 voxels run, 1 voxel rise) ascending +x
    // at x=64..88, z=58..70, leading to a platform slab top at 4.0 m.
    for i in 0..12 {
        let x = 64 + 2 * i;
        g.fill_box(IVec3::new(x, 4, 58), IVec3::new(x + 1, 4 + i, 70), 4);
    }
    g.fill_box(IVec3::new(88, 15, 56), IVec3::new(103, 15, 71), 6);
    g.fill_box(IVec3::new(94, 4, 62), IVec3::new(97, 14, 65), 5);

    // Ramp B: 16 steps (1 voxel run, 1 voxel rise) ascending +z at
    // x=160..175, z=176..192, leading to a platform slab top at 5.0 m.
    for i in 0..16 {
        let z = 176 + i;
        g.fill_box(IVec3::new(160, 4, z), IVec3::new(175, 4 + i, z), 4);
    }
    g.fill_box(IVec3::new(160, 19, 192), IVec3::new(175, 19, 207), 6);
    g.fill_box(IVec3::new(166, 4, 198), IVec3::new(169, 18, 201), 5);

    // Tower A: column to 7.0 m, top slab at 7.25 m, hut block on top.
    g.fill_box(IVec3::new(32, 4, 32), IVec3::new(39, 27, 39), 5);
    g.fill_box(IVec3::new(28, 28, 28), IVec3::new(43, 28, 43), 6);
    g.fill_box(IVec3::new(36, 29, 36), IVec3::new(39, 31, 39), 7);
    // Small NoGrapple patch in the middle of tower A's platform slab.
    for z in 34..=37 {
        for x in 34..=37 {
            g.set_no_grapple(IVec3::new(x, 28, z), true);
        }
    }

    // Tower B: column to 6.0 m, top slab at 6.25 m.
    g.fill_box(IVec3::new(208, 4, 204), IVec3::new(215, 23, 211), 5);
    g.fill_box(IVec3::new(204, 24, 200), IVec3::new(219, 24, 215), 6);

    // NoGrapple pillar: palette-8 column, top 4 layers flagged NoGrapple.
    g.fill_box(IVec3::new(212, 4, 36), IVec3::new(215, 15, 39), 8);
    for y in 12..=15 {
        for z in 36..=39 {
            for x in 212..=215 {
                g.set_no_grapple(IVec3::new(x, y, z), true);
            }
        }
    }

    // Ruin walls (2.0 m) with a doorway gap in the first.
    g.fill_box(IVec3::new(96, 4, 176), IVec3::new(127, 11, 178), 7);
    g.fill_box(IVec3::new(112, 4, 176), IVec3::new(115, 7, 178), 0);
    g.fill_box(IVec3::new(176, 4, 96), IVec3::new(178, 9, 127), 7);

    // Courtyard pillars (palette 8, 3.0 m), clear of the plateau.
    for (x, z) in [(48u32, 208u32), (64, 208), (48, 224), (64, 224)] {
        g.fill_box(
            IVec3::new(x as i32, 4, z as i32),
            IVec3::new(x as i32 + 3, 15, z as i32 + 3),
            8,
        );
    }

    // Scattered cover (seeded): avoid the plateau and fixed structures.
    // (x0, z0, x1, z1) reserved footprints, inclusive.
    let reserved: [(i32, i32, i32, i32); 8] = [
        (100, 100, 156, 156), // spawn plateau + margin
        (60, 52, 108, 76),    // staircase A + platform
        (156, 172, 180, 212), // ramp B + platform
        (24, 24, 48, 48),     // tower A
        (200, 196, 224, 220), // tower B
        (208, 32, 220, 44),   // NoGrapple pillar
        (92, 172, 132, 183),  // ruin wall 1 (+margin)
        (172, 92, 183, 132),  // ruin wall 2 (+margin)
    ];
    let overlaps_reserved = |x: i32, z: i32, w: i32, d: i32| -> bool {
        reserved
            .iter()
            .any(|&(x0, z0, x1, z1)| x <= x1 && x + w > x0 && z <= z1 && z + d > z0)
    };
    for _ in 0..28 {
        let w = 4 + rng.below(9) as i32; // 4..=12 voxels (1-3 m)
        let d = 4 + rng.below(5) as i32; // 4..=8
        let h = 4 + rng.below(9) as i32; // 4..=12 (1-3 m)
        let x = 4 + rng.below(248 - w as u32) as i32;
        let z = 4 + rng.below(248 - d as u32) as i32;
        if overlaps_reserved(x, z, w, d) {
            continue;
        }
        let palette = if rng.below(2) == 0 { 3 } else { 7 };
        g.fill_box(
            IVec3::new(x, 4, z),
            IVec3::new(x + w - 1, 3 + h, z + d - 1),
            palette,
        );
    }

    g
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_helpers() {
        assert_eq!(VoxelGrid::chunk_of(IVec3::new(0, 0, 0)), IVec3::ZERO);
        assert_eq!(
            VoxelGrid::chunk_of(IVec3::new(31, 32, 33)),
            IVec3::new(0, 1, 1)
        );
        assert_eq!(
            VoxelGrid::chunk_of(IVec3::new(-1, -33, 5)),
            IVec3::new(-1, -2, 0)
        );
        let (min, max) = VoxelGrid::chunk_bounds(IVec3::new(1, 0, 2));
        assert_eq!(min, IVec3::new(32, 0, 64));
        assert_eq!(max, IVec3::new(64, 32, 96));
        assert_eq!(
            VoxelGrid::chunks_for_dims(IVec3::new(256, 40, 256)),
            IVec3::new(8, 2, 8)
        );
        assert_eq!(
            VoxelGrid::chunks_for_dims(IVec3::new(32, 32, 32)),
            IVec3::new(1, 1, 1)
        );
    }

    #[test]
    fn test_map_deterministic_and_seed_sensitive() {
        let a = build_test_map(42);
        let b = build_test_map(42);
        assert_eq!(a, b);
        let c = build_test_map(7);
        assert_ne!(a.voxels, c.voxels);
        // Seed 0 must not degenerate the RNG.
        assert_ne!(build_test_map(0).voxels, build_test_map(1).voxels);
    }

    #[test]
    fn test_map_dims_palettes_and_memory() {
        let g = build_test_map(123);
        assert_eq!(g.dims, IVec3::new(256, 40, 256));
        assert_eq!(g.voxels.len(), 256 * 40 * 256);
        assert_eq!(g.no_grapple.len(), g.voxels.len());
        let mut present = [false; 9];
        let mut no_grapple_count = 0usize;
        for (i, &p) in g.voxels.iter().enumerate() {
            assert!(p <= 8, "palette {p} out of 0..=8");
            present[p as usize] = true;
            if g.no_grapple[i] {
                no_grapple_count += 1;
            }
        }
        for id in 1..=8u8 {
            assert!(present[id as usize], "palette {id} unused");
        }
        assert!(
            no_grapple_count > 0 && no_grapple_count < 1000,
            "no_grapple={no_grapple_count}"
        );
    }

    #[test]
    fn test_map_spawn_plateau_clear_and_flat() {
        let g = build_test_map(99);
        // Plateau top layer recoloured, surface flat at 1.0 m.
        assert_eq!(g.get(IVec3::new(128, 3, 128)), 2);
        assert_eq!(g.get(IVec3::new(108, 3, 108)), 2);
        for z in 108..148 {
            for x in 108..148 {
                assert_eq!(g.get(IVec3::new(x, 3, z)), 2);
                for y in 4..8 {
                    assert_eq!(g.get(IVec3::new(x, y, z)), 0, "obstacle at ({x},{y},{z})");
                }
            }
        }
        // Floor solid at corners and centre; below y=0 is the world floor.
        assert!(g.is_solid(IVec3::new(0, 0, 0)));
        assert!(g.is_solid(IVec3::new(255, 0, 255)));
        assert!(g.is_solid(IVec3::new(128, -1, 128)));
        // Spawn point (32 m, 1 m, 32 m) has ground at 1.0 m.
        let gh = g
            .ground_height(Vec3::new(32.0, 0.0, 32.0), 5.0)
            .expect("spawn ground");
        assert!((gh - 1.0).abs() < 1e-4, "spawn ground {gh}");
    }

    #[test]
    fn test_map_fixed_features() {
        let g = build_test_map(5);
        // Tower A column + platform slab + hut.
        assert_eq!(g.get(IVec3::new(35, 10, 35)), 5);
        assert_eq!(g.get(IVec3::new(30, 28, 30)), 6);
        assert_eq!(g.get(IVec3::new(37, 30, 37)), 7);
        // Tower A platform NoGrapple patch vs plain slab next to it.
        assert!(g.is_no_grapple(IVec3::new(35, 28, 35)));
        assert!(!g.is_no_grapple(IVec3::new(30, 28, 30)));
        // Staircase A: first step rises 1 voxel, top step 12 voxels.
        assert_eq!(g.get(IVec3::new(64, 4, 64)), 4);
        assert_eq!(g.get(IVec3::new(87, 15, 64)), 4);
        assert_eq!(g.get(IVec3::new(95, 15, 63)), 6); // platform slab
        // Ramp B: last step and platform.
        assert_eq!(g.get(IVec3::new(167, 19, 191)), 4);
        assert_eq!(g.get(IVec3::new(167, 19, 200)), 6);
        // NoGrapple pillar top flagged, its base not.
        assert!(g.is_no_grapple(IVec3::new(213, 14, 37)));
        assert!(!g.is_no_grapple(IVec3::new(213, 5, 37)));
        // Ruin doorway cleared.
        assert_eq!(g.get(IVec3::new(113, 5, 177)), 0);
        assert_eq!(g.get(IVec3::new(100, 8, 177)), 7);
    }
}
