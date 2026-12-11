//! Static voxel map: `CHUNK_SIZE^3` chunks, palette-indexed voxels.
//! The grid IS the collision world (plan ART STYLE). No runtime editing in v1.

use crate::world::WorldQuery;
use glam::{IVec2, IVec3, Vec3};

pub const VOXEL_SIZE: f32 = 0.25;
pub const CHUNK_SIZE: i32 = 32;
/// Allocation cap for [`VoxelGrid::empty`]: grids declaring more cells
/// than this get empty storage (dims retained). 256M cells ~ 512 MB of
/// payload — comfortably above the largest legit map (large400,
/// 122.88M cells) while keeping absurd dims from aborting allocation.
pub const MAX_GRID_CELLS: usize = 256_000_000;
/// Gameplay-namespace water palette id (mapgen `PAL_WATER` after remap).
/// Water is renderable+queryable but NOT solid: bodies pass through it
/// and swim (see movement `step`), rays/grapples pass through too.
pub const WATER_PALETTE_ID: u8 = 28;

#[derive(Debug, Clone, PartialEq)]
pub struct VoxelGrid {
    /// Grid dimensions in voxels.
    pub dims: IVec3,
    /// Palette indices, row-major x + y*dims.x + z*dims.x*dims.y. 0 = empty.
    pub voxels: Vec<u8>,
    /// Voxels tagged NoGrapple (bitset parallel to voxels, 1 = no-grapple).
    pub no_grapple: Vec<bool>,
}

/// Borrowing iterator over the voxels of a single chunk.
///
/// Produced by [`VoxelGrid::chunk_voxels`]. It visits only the voxels inside
/// the chunk's [`VoxelGrid::chunk_bounds_clamped`] range (the upstream
/// [`VoxelGrid::chunk_bounds`] intersected with the grid dims), in
/// deterministic order: `x` fastest, then `y`, then `z` — the same order
/// [`VoxelGrid::fill_box`] traverses. It borrows the grid and does not
/// allocate a copy of any voxels.
#[derive(Debug, Clone)]
pub struct ChunkVoxelIter<'a> {
    grid: &'a VoxelGrid,
    min: IVec3,
    max_exclusive: IVec3,
    cur: IVec3,
    done: bool,
}

impl Iterator for ChunkVoxelIter<'_> {
    /// `(grid coords, palette id)` for each voxel in the chunk.
    type Item = (IVec3, u8);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done
            || self.cur.x >= self.max_exclusive.x
            || self.cur.y >= self.max_exclusive.y
            || self.cur.z >= self.max_exclusive.z
        {
            self.done = true;
            return None;
        }
        let coord = self.cur;
        let palette = self.grid.get(coord);
        // Advance x fastest, then y, then z.
        self.cur.x += 1;
        if self.cur.x >= self.max_exclusive.x {
            self.cur.x = self.min.x;
            self.cur.y += 1;
            if self.cur.y >= self.max_exclusive.y {
                self.cur.y = self.min.y;
                self.cur.z += 1;
                if self.cur.z >= self.max_exclusive.z {
                    self.done = true;
                }
            }
        }
        Some((coord, palette))
    }
}

impl VoxelGrid {
    pub fn empty(dims: IVec3) -> Self {
        // Checked u64 product with an allocation cap: absurd dims
        // (i32 product would overflow; valid-but-huge products would
        // attempt impossible allocations) yield empty storage instead
        // of panicking/aborting; accessors are length-safe on such
        // malformed grids. The cap covers every legit map here
        // (large400 = 122.88M cells). Callers accepting untrusted dims
        // (e.g. parse_vox, BRMP decode) validate/cap beforehand too.
        let n = (dims.x.max(0) as u64)
            .checked_mul(dims.y.max(0) as u64)
            .and_then(|xy| xy.checked_mul(dims.z.max(0) as u64))
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n <= MAX_GRID_CELLS)
            .unwrap_or(0);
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
        // Checked u64 math: i32 products overflow for very large dims.
        let i = (v.x as u64)
            .checked_add((v.y as u64).checked_mul(self.dims.x as u64)?)?
            .checked_add(
                (v.z as u64).checked_mul((self.dims.x as u64).checked_mul(self.dims.y as u64)?)?,
            )?;
        usize::try_from(i).ok()
    }
    pub fn get(&self, v: IVec3) -> u8 {
        // Length-safe: malformed storage (shorter than dims) reads as
        // empty instead of panicking (idx() bounds by dims, not by len).
        self.idx(v)
            .and_then(|i| self.voxels.get(i))
            .copied()
            .unwrap_or(0)
    }
    pub fn set(&mut self, v: IVec3, palette: u8) {
        if let Some(i) = self.idx(v)
            && let Some(slot) = self.voxels.get_mut(i)
        {
            *slot = palette;
        }
    }
    /// True when `v` is solid and at least one face neighbour is empty
    /// or outside the grid (outside counts as exposed on every side,
    /// matching [`VoxelGrid::get`] returning 0 out of bounds — note this
    /// deliberately differs from [`WorldQuery::is_solid`]'s implicit
    /// solid floor at `y < 0`: exposedness is a grid-geometry question,
    /// not a physics one). Empty/out-of-bounds `v` is never exposed.
    pub fn is_exposed(&self, v: IVec3) -> bool {
        if self.get(v) == 0 {
            return false;
        }
        [
            IVec3::new(1, 0, 0),
            IVec3::new(-1, 0, 0),
            IVec3::new(0, 1, 0),
            IVec3::new(0, -1, 0),
            IVec3::new(0, 0, 1),
            IVec3::new(0, 0, -1),
        ]
        .iter()
        .any(|&d| self.get(v + d) == 0)
    }

    /// Exact exposed-face count over the whole grid: every non-empty
    /// voxel contributes one face per empty/out-of-grid face neighbour
    /// (the naive mesher's face count; greedy meshing emits fewer).
    /// Fast slice-indexing path for well-formed storage; 0 on
    /// empty/degenerate grids and on malformed storage (length != dims
    /// product), never panicking on inconsistent grids.
    pub fn exposed_face_count(&self) -> u64 {
        let (dx, dy, dz) = (self.dims.x.max(0), self.dims.y.max(0), self.dims.z.max(0));
        if dx == 0 || dy == 0 || dz == 0 || self.voxels.is_empty() {
            return 0;
        }
        let expected = (dx as usize)
            .checked_mul(dy as usize)
            .and_then(|xy| xy.checked_mul(dz as usize));
        if expected != Some(self.voxels.len()) {
            // Malformed storage: `get` indexing would panic, so report
            // 0 faces rather than guessing (callers validate lengths).
            return 0;
        }
        let (dxu, dyu) = (dx as usize, dy as usize);
        let mut faces = 0u64;
        for z in 0..dz as usize {
            for y in 0..dyu {
                let row = z * dxu * dyu + y * dxu;
                for x in 0..dxu {
                    if self.voxels[row + x] == 0 {
                        continue;
                    }
                    faces += u64::from(x == 0 || self.voxels[row + x - 1] == 0);
                    faces += u64::from(x + 1 == dxu || self.voxels[row + x + 1] == 0);
                    faces += u64::from(y == 0 || self.voxels[row - dxu + x] == 0);
                    faces += u64::from(y + 1 == dyu || self.voxels[row + dxu + x] == 0);
                    faces += u64::from(z == 0 || self.voxels[row - dxu * dyu + x] == 0);
                    faces +=
                        u64::from(z + 1 == dz as usize || self.voxels[row + dxu * dyu + x] == 0);
                }
            }
        }
        faces
    }

    /// Exposed faces contributed by the voxels inside one chunk.
    /// Neighbours just outside the chunk are read from the grid, so a
    /// face shared with a solid in the adjacent chunk is (correctly)
    /// not counted — summing over all chunks equals
    /// [`VoxelGrid::exposed_face_count`] on well-formed grids.
    pub fn exposed_face_count_in_chunk(&self, chunk: IVec3) -> u64 {
        let mut faces = 0u64;
        for (coord, palette) in self.chunk_voxels(chunk) {
            if palette == 0 {
                continue;
            }
            for d in [
                IVec3::new(1, 0, 0),
                IVec3::new(-1, 0, 0),
                IVec3::new(0, 1, 0),
                IVec3::new(0, -1, 0),
                IVec3::new(0, 0, 1),
                IVec3::new(0, 0, -1),
            ] {
                if self.get(coord + d) == 0 {
                    faces += 1;
                }
            }
        }
        faces
    }

    /// Number of chunks (per [`VoxelGrid::chunks_for_dims`]) containing
    /// at least one non-empty voxel. Stops each chunk scan at its first
    /// solid voxel — no face counting (see
    /// [`VoxelGrid::exposed_face_count_in_chunk`] for that).
    pub fn nonempty_chunk_count(&self) -> u64 {
        let chunks = Self::chunks_for_dims(self.dims);
        let mut n = 0u64;
        for cz in 0..chunks.z {
            for cy in 0..chunks.y {
                for cx in 0..chunks.x {
                    if self
                        .chunk_voxels(IVec3::new(cx, cy, cz))
                        .any(|(_, p)| p != 0)
                    {
                        n += 1;
                    }
                }
            }
        }
        n
    }

    /// Sorted distinct non-zero palette ids actually used by this grid.
    /// Delegates to [`VoxelGrid::palette_counts`] (non-zero entries).
    pub fn used_palette_ids(&self) -> Vec<u8> {
        self.palette_counts()
            .iter()
            .enumerate()
            .filter(|&(i, &c)| i != 0 && c > 0)
            .map(|(i, _)| i as u8)
            .collect()
    }

    /// Per-palette-id voxel counts (index 0 = empty cells included, so
    /// the entries sum to `voxels.len()` on well-formed grids).
    pub fn palette_counts(&self) -> [u32; 256] {
        let mut counts = [0u32; 256];
        for &v in &self.voxels {
            counts[v as usize] += 1;
        }
        counts
    }

    /// Number of non-empty (solid, palette != 0) voxels.
    /// Delegates to [`VoxelGrid::count_nonempty`] (same count).
    pub fn solid_count(&self) -> usize {
        self.count_nonempty()
    }

    /// Number of solid voxels tagged no-grapple (flags on empty voxels
    /// are not counted). Zips `voxels`/`no_grapple`, so malformed
    /// shorter storage counts only the paired prefix.
    pub fn no_grapple_solid_count(&self) -> usize {
        self.voxels
            .iter()
            .zip(self.no_grapple.iter())
            .filter(|(v, ng)| **v != 0 && **ng)
            .count()
    }

    /// Number of voxels whose no-grapple flag is set, regardless of
    /// solidity (flags on empty voxels included — unlike
    /// [`VoxelGrid::no_grapple_solid_count`]).
    pub fn no_grapple_flag_count(&self) -> usize {
        self.no_grapple.iter().filter(|&&b| b).count()
    }

    /// Storage payload sizes in bytes: (`voxels` bytes at 1 byte each,
    /// `no_grapple` bytes at 1 byte per bool). Reflects actual storage
    /// lengths, so malformed grids report their real footprint.
    pub fn memory_bytes(&self) -> (usize, usize) {
        (
            self.voxels.len() * std::mem::size_of::<u8>(),
            self.no_grapple.len() * std::mem::size_of::<bool>(),
        )
    }

    pub fn set_no_grapple(&mut self, v: IVec3, val: bool) {
        if let Some(i) = self.idx(v)
            && let Some(slot) = self.no_grapple.get_mut(i)
        {
            *slot = val;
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

    /// Voxel range of `chunk` as `(min_inclusive, max_exclusive)`, clamped
    /// to this grid's `dims`: the upstream unclamped
    /// [`VoxelGrid::chunk_bounds`] intersected with `0..dims` per axis.
    /// A partial chunk at the far edge is cut short at `dims` (e.g. dims
    /// x=50, chunk x=1 -> min x=32, max_exclusive x=50); a chunk entirely
    /// outside the grid (negative, or at/beyond
    /// [`VoxelGrid::chunks_for_dims`]) yields an empty range with
    /// `min == max_exclusive` at the clamped boundary.
    pub fn chunk_bounds_clamped(&self, chunk: IVec3) -> (IVec3, IVec3) {
        let (min, max_exclusive) = Self::chunk_bounds(chunk);
        let dims = self.dims.max(IVec3::ZERO);
        (
            min.clamp(IVec3::ZERO, dims),
            max_exclusive.clamp(IVec3::ZERO, dims),
        )
    }

    /// Centre of voxel `v` in world metres: the inverse of
    /// [`VoxelGrid::world_to_voxel`], i.e.
    /// `world_to_voxel(voxel_center(v)) == v`. Per axis the centre is
    /// `(v + 0.5) * VOXEL_SIZE`. (Both are associated functions, like
    /// `world_to_voxel`, so call them as `VoxelGrid::voxel_center(v)`.)
    pub fn voxel_center(v: IVec3) -> Vec3 {
        Vec3::new(
            (v.x as f32 + 0.5) * VOXEL_SIZE,
            (v.y as f32 + 0.5) * VOXEL_SIZE,
            (v.z as f32 + 0.5) * VOXEL_SIZE,
        )
    }

    /// Iterator over `(grid coords, palette id)` for the voxels of one
    /// chunk only (clamped to the grid via
    /// [`VoxelGrid::chunk_bounds_clamped`]), in `x`-fastest, then `y`,
    /// then `z` order. Borrows the grid; does not allocate a copy.
    /// Out-of-range chunks yield nothing.
    pub fn chunk_voxels(&self, chunk: IVec3) -> ChunkVoxelIter<'_> {
        let (min, max_exclusive) = self.chunk_bounds_clamped(chunk);
        ChunkVoxelIter {
            grid: self,
            min,
            max_exclusive,
            cur: min,
            done: false,
        }
    }

    /// Call `f(coord, palette)` for each voxel of one chunk, in the same
    /// order as [`VoxelGrid::chunk_voxels`], without allocating.
    pub fn for_each_voxel_in_chunk(&self, chunk: IVec3, mut f: impl FnMut(IVec3, u8)) {
        for (coord, palette) in self.chunk_voxels(chunk) {
            f(coord, palette);
        }
    }

    /// Fill a vertical (Y-axis) cylinder in voxel coords.
    ///
    /// Semantics: voxel `(x, y, z)` is set to `palette` iff it is inside
    /// the grid, `y_min <= y <= y_max` (**both inclusive**, matching
    /// [`VoxelGrid::fill_box`]'s `min..=max`), and
    /// `(x - center_xz.x)^2 + (z - center_xz.y)^2 <= radius_voxels^2`
    /// (boundary inclusive). `center_xz` is in voxel coords (`x`, `z`).
    /// The fill is clipped to the grid, so centres/radii extending past
    /// a border (or centred outside the grid) only affect in-bounds
    /// voxels. `radius_voxels < 0` or `y_min > y_max` is a no-op;
    /// `radius_voxels == 0` fills only the centre column. Passing
    /// `palette == 0` erases, as with `fill_box`.
    pub fn fill_cylinder_y(
        &mut self,
        center_xz: IVec2,
        radius_voxels: i32,
        y_min: i32,
        y_max: i32,
        palette: u8,
    ) {
        if radius_voxels < 0 || y_min > y_max {
            return;
        }
        let r2 = radius_voxels as i64 * radius_voxels as i64;
        let x_lo = center_xz.x.saturating_sub(radius_voxels).max(0);
        let x_hi = center_xz
            .x
            .saturating_add(radius_voxels)
            .min(self.dims.x - 1);
        let z_lo = center_xz.y.saturating_sub(radius_voxels).max(0);
        let z_hi = center_xz
            .y
            .saturating_add(radius_voxels)
            .min(self.dims.z - 1);
        let y_lo = y_min.max(0);
        let y_hi = y_max.min(self.dims.y - 1);
        if x_lo > x_hi || y_lo > y_hi || z_lo > z_hi {
            return;
        }
        for z in z_lo..=z_hi {
            let dz = (z - center_xz.y) as i64;
            for y in y_lo..=y_hi {
                for x in x_lo..=x_hi {
                    let dx = (x - center_xz.x) as i64;
                    if dx * dx + dz * dz <= r2 {
                        self.set(IVec3::new(x, y, z), palette);
                    }
                }
            }
        }
    }

    /// Fill a sphere in voxel coords.
    ///
    /// Semantics: voxel `(x, y, z)` is set to `palette` iff it is inside
    /// the grid and `(x - center.x)^2 + (y - center.y)^2 + (z - center.z)^2
    /// <= radius_voxels^2` (boundary inclusive). `center` is in voxel
    /// coords. The fill is clipped to the grid, so centres/radii
    /// extending past a border (or centred outside the grid) only affect
    /// in-bounds voxels. `radius_voxels < 0` is a no-op;
    /// `radius_voxels == 0` fills only the centre voxel. Passing
    /// `palette == 0` erases, as with `fill_box`.
    pub fn fill_sphere(&mut self, center: IVec3, radius_voxels: i32, palette: u8) {
        if radius_voxels < 0 {
            return;
        }
        let r2 = radius_voxels as i64 * radius_voxels as i64;
        let x_lo = center.x.saturating_sub(radius_voxels).max(0);
        let x_hi = center.x.saturating_add(radius_voxels).min(self.dims.x - 1);
        let y_lo = center.y.saturating_sub(radius_voxels).max(0);
        let y_hi = center.y.saturating_add(radius_voxels).min(self.dims.y - 1);
        let z_lo = center.z.saturating_sub(radius_voxels).max(0);
        let z_hi = center.z.saturating_add(radius_voxels).min(self.dims.z - 1);
        if x_lo > x_hi || y_lo > y_hi || z_lo > z_hi {
            return;
        }
        for z in z_lo..=z_hi {
            let dz = (z - center.z) as i64;
            for y in y_lo..=y_hi {
                let dy = (y - center.y) as i64;
                for x in x_lo..=x_hi {
                    let dx = (x - center.x) as i64;
                    if dx * dx + dy * dy + dz * dz <= r2 {
                        self.set(IVec3::new(x, y, z), palette);
                    }
                }
            }
        }
    }

    /// Number of voxels with palette != 0 (non-empty).
    pub fn count_nonempty(&self) -> usize {
        self.voxels.iter().filter(|&&v| v != 0).count()
    }

    /// Number of voxels with exactly this palette id. `count_palette(0)`
    /// counts the empty voxels. Delegates to
    /// [`VoxelGrid::palette_counts`] (same single pass over storage).
    pub fn count_palette(&self, palette: u8) -> usize {
        self.palette_counts()[palette as usize] as usize
    }
}

impl WorldQuery for VoxelGrid {
    fn is_solid(&self, voxel: IVec3) -> bool {
        if voxel.y < 0 {
            return true;
        } // floor of the world
        let p = self.get(voxel);
        p != 0 && p != WATER_PALETTE_ID
    }
    fn is_no_grapple(&self, voxel: IVec3) -> bool {
        self.idx(voxel)
            .and_then(|i| self.no_grapple.get(i))
            .copied()
            .unwrap_or(false)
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

/// Grid dimensions of the fixed test map built by [`build_test_map`]
/// (256x40x256 voxels = 64 m x 10 m x 64 m). Lets dims-only consumers
/// (e.g. tools `mapbench --stream-sim fixed`) size chunk grids without
/// building the map.
pub const TEST_MAP_DIMS: IVec3 = IVec3::new(256, 40, 256);

pub fn build_test_map(seed: u32) -> VoxelGrid {
    let dims = TEST_MAP_DIMS;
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

/// True when the procedural map is selected via `BR_MAP=procedural`.
/// Default (unset/anything else) is the fixed [`build_test_map`], so all
/// existing behaviour and tests are unchanged unless opted in.
pub fn procedural_map_enabled() -> bool {
    std::env::var("BR_MAP")
        .map(|v| v == "procedural")
        .unwrap_or(false)
}

/// True when the 400 m large map is selected via `BR_MAP=large400`
/// (0.25 m voxels, 1600^2 footprint; see `mapgen::generate_large_map`).
pub fn large_map_enabled() -> bool {
    std::env::var("BR_MAP")
        .map(|v| v == "large400")
        .unwrap_or(false)
}

/// Mapgen palette id -> gameplay/render palette id (see render.rs
/// PALETTE_NAMES: 1 grass, 2 dirt, 3 stone, 7 wood_plank, 8 wood_dark,
/// 10 leaf, 11 brick, 12 roof_red, 14 concrete, 18 metal, 19 ice).
/// The two namespaces only agree on 1/2/3, hence this remap at the
/// boundary instead of sharing ids. Unknown ids fall back to stone (3)
/// so a future mapgen palette addition can never render as garbage.
pub fn remap_mapgen_palette(id: u8) -> u8 {
    match id {
        0 => 0,
        crate::mapgen::PAL_GROUND => 1,
        crate::mapgen::PAL_DIRT => 2,
        crate::mapgen::PAL_STONE => 3,
        crate::mapgen::PAL_WOOD => 8,
        crate::mapgen::PAL_PLANK => 7,
        crate::mapgen::PAL_LEAF => 10,
        crate::mapgen::PAL_GLASS => 19,
        crate::mapgen::PAL_METAL => 18,
        crate::mapgen::PAL_BRICK => 11,
        crate::mapgen::PAL_ROOF => 12,
        crate::mapgen::PAL_CONCRETE => 14,
        crate::mapgen::PAL_SAND => 6,
        crate::mapgen::PAL_WATER => WATER_PALETTE_ID, // render "blue", retuned as water
        crate::mapgen::PAL_FLOWER_RED => 23,
        crate::mapgen::PAL_FLOWER_YELLOW => 25,
        crate::mapgen::PAL_SNOW => 20,
        _ => 3,
    }
}

/// Rewrite a grid generated by [`crate::mapgen::generate_test_map`] in
/// place to gameplay/render palette ids (no-grapple flags preserved).
pub fn remap_mapgen_grid(g: &mut VoxelGrid) {
    for v in g.voxels.iter_mut() {
        *v = remap_mapgen_palette(*v);
    }
}

/// Path from `BR_MAP_FILE` when set and non-empty: load the active map
/// from that BRMP file instead of generating one. See [`build_active_map`].
pub fn brmp_map_path() -> Option<String> {
    std::env::var("BR_MAP_FILE").ok().filter(|v| !v.is_empty())
}

/// Decode BRMP bytes into the collision grid. Pure core of the
/// `BR_MAP_FILE` path in [`build_active_map`]; never panics on malformed
/// input (typed [`crate::map_format::MapFormatError`] instead).
pub fn build_map_from_brmp_bytes(
    bytes: &[u8],
) -> Result<VoxelGrid, crate::map_format::MapFormatError> {
    Ok(build_map_with_spawns_and_loot_from_brmp_bytes(bytes)?.0)
}

/// [`build_map_from_brmp_bytes`] plus the file's embedded spawn and
/// loot points as authored (feet/loot positions in metres, unsnapped,
/// in file order; either list empty when the file embeds none). Pure
/// core of [`build_active_map_with_spawns_and_loot`]; never panics on
/// malformed input (typed [`crate::map_format::MapFormatError`]
/// instead).
pub fn build_map_with_spawns_and_loot_from_brmp_bytes(
    bytes: &[u8],
) -> Result<(VoxelGrid, Vec<Vec3>, Vec<Vec3>), crate::map_format::MapFormatError> {
    let data = crate::map_format::decode_map(bytes)?;
    let grid = data.to_grid()?;
    Ok((
        grid,
        map_points_to_vec3(&data.spawn_points),
        map_points_to_vec3(&data.loot_points),
    ))
}

/// BRMP `[f32; 3]` points -> [`Vec3`], verbatim (cm quantization
/// already applied by the format codec).
fn map_points_to_vec3(points: &[[f32; 3]]) -> Vec<Vec3> {
    points.iter().map(|p| Vec3::new(p[0], p[1], p[2])).collect()
}

/// The live map for server, renderer and prediction: the BRMP file named
/// by `BR_MAP_FILE` when set (takes precedence over `BR_MAP`), else the
/// large/procedural generated map when `BR_MAP` selects it, else the
/// fixed test map. Single seam so all three consumers always agree on
/// one grid.
///
/// `BR_MAP_FILE` fails loudly (panic) on a missing/unreadable/invalid
/// file: an env-selected map that silently fell back to a different
/// grid per consumer would desync server and prediction.
pub fn build_active_map() -> VoxelGrid {
    if let Some(path) = brmp_map_path() {
        let data = crate::map_format::load_map(&path)
            .unwrap_or_else(|e| panic!("BR_MAP_FILE={path:?}: failed to load BRMP map: {e}"));
        return data
            .to_grid()
            .unwrap_or_else(|e| panic!("BR_MAP_FILE={path:?}: invalid BRMP map: {e}"));
    }
    if large_map_enabled() {
        let mut g = crate::mapgen::generate_large_map(TEST_MAP_SEED as u64);
        remap_mapgen_grid(&mut g);
        g
    } else if procedural_map_enabled() {
        let mut g = crate::mapgen::generate_test_map(TEST_MAP_SEED as u64);
        remap_mapgen_grid(&mut g);
        g
    } else {
        build_test_map(TEST_MAP_SEED)
    }
}

/// [`build_active_map`] plus the BRMP file's embedded spawn points,
/// loaded in the same single construction (one file load in
/// `BR_MAP_FILE` mode, one generated grid otherwise; no caller needs
/// to build/load the active map twice). Delegates to
/// [`build_active_map_with_spawns_and_loot`], discarding the loot
/// points: existing callers (client install, tools) keep this exact
/// signature/behaviour and never re-read the file for spawns.
///
/// The returned spawns are the file's embedded points **as authored**
/// (feet positions in metres, unsnapped, in file order): in
/// `BR_MAP_FILE` mode they are the live spawn source — server joins
/// cycle through them (`index % len`), the client local spawn is
/// #0 — with the callers' existing Y-snapping still applying on top
/// where it always did. The list is empty when the file embeds none,
/// and always empty in generated modes (no file to embed points):
/// derive generated spawns from the returned grid via
/// [`spawn_points_on_grid`] with [`active_map_kind`], or use the
/// unified [`spawn_points_for_map`] pure core. The grid part is
/// identical to [`build_active_map`] in every mode.
pub fn build_active_map_with_spawns() -> (VoxelGrid, Vec<Vec3>) {
    let (grid, spawns, _loot) = build_active_map_with_spawns_and_loot();
    (grid, spawns)
}

/// [`build_active_map_with_spawns`] plus the BRMP file's embedded
/// loot points, from the same single construction (the new primary
/// seam; [`build_active_map_with_spawns`] delegates here). Tuple
/// shape mirrors it with a third element rather than a new struct:
/// call sites destructure positionally everywhere today, and only
/// the server consumes the loot list.
///
/// The loot points are **as authored** (`[f32; 3]` -> [`Vec3`]
/// verbatim, unsnapped, in file order): in `BR_MAP_FILE` mode the
/// server places floor loot at them (snapped to the grid surface
/// there) when the list is non-empty. Following the spawn semantics,
/// the list is empty when the file embeds no loot points, and always
/// empty in generated modes (no file to embed points).
pub fn build_active_map_with_spawns_and_loot() -> (VoxelGrid, Vec<Vec3>, Vec<Vec3>) {
    if let Some(path) = brmp_map_path() {
        let data = crate::map_format::load_map(&path)
            .unwrap_or_else(|e| panic!("BR_MAP_FILE={path:?}: failed to load BRMP map: {e}"));
        let grid = data
            .to_grid()
            .unwrap_or_else(|e| panic!("BR_MAP_FILE={path:?}: invalid BRMP map: {e}"));
        let spawns = map_points_to_vec3(&data.spawn_points);
        let loot = map_points_to_vec3(&data.loot_points);
        return (grid, spawns, loot);
    }
    (
        build_map_for_kind(active_map_kind()),
        Vec::new(),
        Vec::new(),
    )
}

/// Which generated map [`build_active_map`] produces under `BR_MAP`.
/// Factored out as a pure parameter so spawn selection can be tested
/// for every kind without mutating the process-global env vars (racy
/// under parallel tests): tests pass a kind + its grid to
/// [`spawn_points_on_grid`]. The `BR_MAP_FILE` (BRMP) path, which takes
/// precedence inside [`build_active_map`], is not a kind — see
/// [`active_spawn_points`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveMapKind {
    /// Fixed [`build_test_map`] dev arena (the default).
    Fixed,
    /// Procedural `mapgen` map, palette-remapped (see [`remap_mapgen_grid`]).
    Procedural,
    /// 400 m `mapgen` large map, palette-remapped (`BR_MAP=large400`).
    Large,
}

/// The generated-map kind selected by `BR_MAP` (large takes precedence
/// over procedural, mirroring [`build_active_map`]). Ignores
/// `BR_MAP_FILE`, which overrides generation entirely.
pub fn active_map_kind() -> ActiveMapKind {
    if large_map_enabled() {
        ActiveMapKind::Large
    } else if procedural_map_enabled() {
        ActiveMapKind::Procedural
    } else {
        ActiveMapKind::Fixed
    }
}

/// Build the generated map for an explicit [`ActiveMapKind`], bypassing
/// the env. Without `BR_MAP_FILE` set, [`build_active_map`] is exactly
/// `build_map_for_kind(active_map_kind())`.
pub fn build_map_for_kind(kind: ActiveMapKind) -> VoxelGrid {
    match kind {
        ActiveMapKind::Fixed => build_test_map(TEST_MAP_SEED),
        ActiveMapKind::Procedural => {
            let mut g = crate::mapgen::generate_test_map(TEST_MAP_SEED as u64);
            remap_mapgen_grid(&mut g);
            g
        }
        ActiveMapKind::Large => {
            let mut g = crate::mapgen::generate_large_map(TEST_MAP_SEED as u64);
            remap_mapgen_grid(&mut g);
            g
        }
    }
}

/// Golden-angle spiral spawns for the fixed test map, verbatim from the
/// server's `spawn_position_for` (which callers then snapped onto the
/// grid): index 0 is exactly `(32, 1, 32)` m, the plateau centre.
/// Pure per-index formula (no grid), so the first `n` points never
/// depend on `count`. `radius` caps at 8.0 m for index >= 8.
pub fn fixed_spawn_points(count: usize) -> Vec<Vec3> {
    let centre = Vec3::new(32.0, 1.0, 32.0);
    (0..count)
        .map(|index| {
            let angle = index as f32 * 2.399_963;
            let radius = if index == 0 {
                0.0
            } else {
                (1.5 + index as f32 * 0.9).min(8.0)
            };
            Vec3::new(
                centre.x + angle.cos() * radius,
                1.0,
                centre.z + angle.sin() * radius,
            )
        })
        .collect()
}

/// Wide golden spiral for the large map, mirroring the server's
/// `spawn_pos_yaw_impl` large branch: centre at the grid centre in
/// metres (`(200, 200)` on large400), radius `(1.5 + 2.2 * index)`
/// capped at 48.0 m, pre-snap `y = 1.0`.
fn large_spiral_candidates(grid: &VoxelGrid, count: usize) -> Vec<Vec3> {
    let centre = Vec3::new(
        grid.dims.x as f32 * VOXEL_SIZE * 0.5,
        1.0,
        grid.dims.z as f32 * VOXEL_SIZE * 0.5,
    );
    (0..count)
        .map(|index| {
            let angle = index as f32 * 2.399_963;
            let radius = if index == 0 {
                0.0
            } else {
                (1.5 + index as f32 * 2.2).min(48.0)
            };
            Vec3::new(
                centre.x + angle.cos() * radius,
                1.0,
                centre.z + angle.sin() * radius,
            )
        })
        .collect()
}

/// Fixed-schedule spiral around an arbitrary grid's centre (used for
/// BRMP-file maps, whose content no seed can describe): centre at the
/// grid centre in metres, radius `(1.5 + 0.9 * index)` capped at
/// 8.0 m, pre-snap `y = 1.0`. Spawn #0 is the snapped grid centre,
/// matching the client's historic centre derivation in this mode.
fn centre_spiral_candidates(grid: &VoxelGrid, count: usize) -> Vec<Vec3> {
    let centre = Vec3::new(
        grid.dims.x as f32 * VOXEL_SIZE * 0.5,
        1.0,
        grid.dims.z as f32 * VOXEL_SIZE * 0.5,
    );
    (0..count)
        .map(|index| {
            let angle = index as f32 * 2.399_963;
            let radius = if index == 0 {
                0.0
            } else {
                (1.5 + index as f32 * 0.9).min(8.0)
            };
            Vec3::new(
                centre.x + angle.cos() * radius,
                1.0,
                centre.z + angle.sin() * radius,
            )
        })
        .collect()
}

/// Snap a candidate feet position's `y` onto `grid`'s surface at its xz
/// (highest solid top in the column), keeping the candidate xz. No
/// surface found -> the candidate is returned unchanged.
fn snap_spawn_onto_grid(grid: &VoxelGrid, pos: Vec3) -> Vec3 {
    let top_m = grid.dims.y as f32 * VOXEL_SIZE;
    match grid.ground_height_within(pos, top_m, top_m) {
        Some(y) => Vec3::new(pos.x, y, pos.z),
        None => pos,
    }
}

/// Spawn points for a given `grid` + [`ActiveMapKind`]: the single
/// source of truth shared by server sim and client prediction.
///
/// - `Fixed`: [`fixed_spawn_points`] (exact golden-spiral semantics,
///   spawn #0 `(32, 1, 32)` on the fixed grid), snapped onto `grid` —
///   on the real fixed grid this keeps spawn #0 at the plateau surface
///   `y = 1.0`, reproducing the server/client snap both sides did
///   before.
/// - `Procedural`: `mapgen::spawn_points(TEST_MAP_SEED, count)` (seeded
///   spread on the procedural plateau, each point already above solid
///   ground with >= 8 voxels of headroom inside the boundary walls),
///   snapped onto `grid`'s surface. On the remapped procedural grid
///   (identical solid set to the mapgen grid) the snap is the identity.
/// - `Large`: the wide centre spiral (see `large_spiral_candidates`),
///   snapped onto `grid` — spawn #0 is the snapped grid centre.
///
/// `grid` must be the map built for `kind` ([`build_map_for_kind`]);
/// results are deterministic, and the first `n` points do not depend
/// on `count` in any mode.
pub fn spawn_points_on_grid(grid: &VoxelGrid, kind: ActiveMapKind, count: usize) -> Vec<Vec3> {
    if count == 0 {
        return Vec::new();
    }
    let candidates = match kind {
        ActiveMapKind::Fixed => fixed_spawn_points(count),
        ActiveMapKind::Procedural => crate::mapgen::spawn_points(TEST_MAP_SEED as u64, count),
        ActiveMapKind::Large => large_spiral_candidates(grid, count),
    };
    candidates
        .into_iter()
        .map(|p| snap_spawn_onto_grid(grid, p))
        .collect()
}

/// Spawn points for a map of an explicit mode: pure core of
/// [`active_spawn_points`], parameterized so tests (and callers that
/// already hold a grid + embedded set, avoiding a second build) never
/// touch the `BR_MAP` / `BR_MAP_FILE` env vars.
///
/// - `kind = Some(k)`: a generated map — exactly
///   [`spawn_points_on_grid`] for `k`; `embedded_spawns` is ignored
///   (generated modes are byte-identical to the spawn unification,
///   spawn #0 `(32, 1, 32)` fixed / mapgen point procedural).
/// - `kind = None`: a BRMP-file map (no generated kind exists). A
///   non-empty `embedded_spawns` wins: the embedded points, cycled
///   (`index % len`), each snapped onto `grid` (authored points on
///   the surface are returned unchanged; the snap keeps the caller's
///   xz and replaces y with the column surface — the same snap
///   [`spawn_points_on_grid`] applies). An empty embedded set falls
///   back to the grid-centre spiral (see `centre_spiral_candidates`)
///   snapped onto `grid`, preserving the client's historic centre
///   derivation in this mode.
///
/// Exactly `count` points are returned (`count == 0` yields none);
/// for generated kinds and the empty-embedded fallback the first
/// `n` points do not depend on `count`, and for the embedded branch
/// the cycle makes larger counts reuse the same authored points.
pub fn spawn_points_for_map(
    grid: &VoxelGrid,
    kind: Option<ActiveMapKind>,
    embedded_spawns: &[Vec3],
    count: usize,
) -> Vec<Vec3> {
    if count == 0 {
        return Vec::new();
    }
    match kind {
        Some(kind) => spawn_points_on_grid(grid, kind, count),
        None if !embedded_spawns.is_empty() => (0..count)
            .map(|i| snap_spawn_onto_grid(grid, embedded_spawns[i % embedded_spawns.len()]))
            .collect(),
        None => centre_spiral_candidates(grid, count)
            .into_iter()
            .map(|p| snap_spawn_onto_grid(grid, p))
            .collect(),
    }
}

/// Spawn points for the live active map (see [`build_active_map`]):
/// builds that grid (and, in `BR_MAP_FILE` mode, loads its embedded
/// spawns) once via [`build_active_map_with_spawns`], then delegates
/// to [`spawn_points_for_map`]. Server sim and client local spawn
/// both derive from here so they cannot disagree — in `Fixed` mode
/// spawn #0 stays exactly `(32, 1, 32)`; in `Procedural` mode spawn
/// #0 is the mapgen plateau point (not the fixed centre); in `Large`
/// mode spawn #0 is the snapped grid centre `(200, y, 200)`.
///
/// `BR_MAP_FILE` mode has no seed/kind to generate from: the file's
/// embedded spawn points win when it embeds any (see
/// [`spawn_points_for_map`]); a file embedding none falls back to
/// the grid-centre spiral snapped onto the loaded grid, preserving
/// the client's historic centre derivation. (The server's
/// no-embedded BRMP fallback in `sim::spawn_pos_yaw_impl` keeps its
/// historic fixed-centre spiral — pre-existing divergence, unchanged
/// here; with embedded points both sides use the same set.)
pub fn active_spawn_points(count: usize) -> Vec<Vec3> {
    if count == 0 {
        return Vec::new();
    }
    let (grid, embedded) = build_active_map_with_spawns();
    let kind = if brmp_map_path().is_some() {
        None
    } else {
        Some(active_map_kind())
    };
    spawn_points_for_map(&grid, kind, &embedded, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brmp_bytes_round_trip_to_grid() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 3, 4));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(3, 0, 3), 3);
        g.set(IVec3::new(1, 1, 1), 7);
        g.set_no_grapple(IVec3::new(1, 1, 1), true);
        let palette: Vec<[u8; 4]> = (0..8).map(|i| [(i * 30) as u8, 0, 0, 255]).collect();
        let data =
            crate::map_format::MapData::from_grid(&g, "test-brmp", palette, vec![[1.0, 2.0, 3.0]]);
        let bytes = crate::map_format::encode_map(&data);
        let back = build_map_from_brmp_bytes(&bytes).expect("valid BRMP must decode");
        assert_eq!(back.dims, g.dims);
        assert_eq!(back.voxels, g.voxels);
        assert_eq!(back.no_grapple, g.no_grapple);
    }

    #[test]
    fn brmp_bytes_reject_garbage_without_panic() {
        assert!(build_map_from_brmp_bytes(b"").is_err());
        assert!(build_map_from_brmp_bytes(b"NOPE....").is_err());
        let mut g = VoxelGrid::empty(IVec3::new(4, 3, 4));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(3, 0, 3), 3);
        let data =
            crate::map_format::MapData::from_grid(&g, "test-brmp", vec![[0, 0, 0, 0]], Vec::new());
        let bytes = crate::map_format::encode_map(&data);
        let truncated = &bytes[..bytes.len() / 2];
        assert!(build_map_from_brmp_bytes(truncated).is_err());
    }

    #[test]
    fn memory_bytes_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        assert_eq!(g.memory_bytes(), (64, 64));
        g.voxels.truncate(3);
        assert_eq!(g.memory_bytes(), (3, 64));
        let empty = VoxelGrid::empty(IVec3::ZERO);
        assert_eq!(empty.memory_bytes(), (0, 0));
    }

    #[test]
    fn no_grapple_flag_count_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        assert_eq!(g.no_grapple_flag_count(), 0);
        g.set_no_grapple(IVec3::new(0, 0, 0), true); // empty voxel: counts here
        g.set(IVec3::new(1, 0, 0), 1);
        g.set_no_grapple(IVec3::new(1, 0, 0), true);
        assert_eq!(g.no_grapple_flag_count(), 2);
        assert_eq!(g.no_grapple_solid_count(), 1);
        g.set_no_grapple(IVec3::new(0, 0, 0), false);
        assert_eq!(g.no_grapple_flag_count(), 1);
    }

    #[test]
    fn no_grapple_solid_count_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        assert_eq!(g.no_grapple_solid_count(), 0);
        g.set(IVec3::new(0, 0, 0), 1);
        g.set(IVec3::new(1, 0, 0), 1);
        g.set_no_grapple(IVec3::new(0, 0, 0), true);
        // Flag on an empty voxel does not count.
        g.set_no_grapple(IVec3::new(2, 0, 0), true);
        assert_eq!(g.no_grapple_solid_count(), 1);
        g.set_no_grapple(IVec3::new(1, 0, 0), true);
        assert_eq!(g.no_grapple_solid_count(), 2);
        // Clearing the voxel (id 0) drops it from the count.
        g.set(IVec3::new(0, 0, 0), 0);
        assert_eq!(g.no_grapple_solid_count(), 1);
    }

    #[test]
    fn empty_huge_dims_no_overflow() {
        // i32 dims product would overflow (and idx arithmetic too):
        // construction and access must degrade to empty, never panic.
        let g = VoxelGrid::empty(IVec3::new(100_000, 100_000, 100_000));
        assert!(g.voxels.is_empty() && g.no_grapple.is_empty());
        assert_eq!(g.get(IVec3::new(99_999, 99_999, 99_999)), 0);
        assert_eq!(g.exposed_face_count(), 0);
    }

    #[test]
    fn malformed_storage_access_is_safe() {
        let mut g = VoxelGrid::empty(IVec3::new(2, 2, 2));
        g.voxels.truncate(3);
        g.no_grapple.truncate(3);
        // Index 7 is within dims but beyond storage: reads as empty/false,
        // writes are dropped, nothing panics.
        assert_eq!(g.get(IVec3::new(1, 1, 1)), 0);
        g.set(IVec3::new(1, 1, 1), 5);
        assert_eq!(g.get(IVec3::new(1, 1, 1)), 0);
        g.set_no_grapple(IVec3::new(1, 1, 1), true);
        assert!(!g.is_no_grapple(IVec3::new(1, 1, 1)));
        // In-storage cells still work.
        g.set(IVec3::new(0, 0, 0), 5);
        assert_eq!(g.get(IVec3::new(0, 0, 0)), 5);
        // is_exposed reads through the same length-safe get(): the one
        // stored solid sees truncated neighbours as empty (exposed),
        // and out-of-storage cells are never exposed — no panic.
        assert!(g.is_exposed(IVec3::new(0, 0, 0)));
        assert!(!g.is_exposed(IVec3::new(1, 1, 1)));
        g.set_no_grapple(IVec3::new(0, 0, 0), true);
        assert!(g.is_no_grapple(IVec3::new(0, 0, 0)));
    }

    #[test]
    fn no_grapple_oob_access_is_noop() {
        // Out-of-dims coords (positive overflow side and negative):
        // writes dropped, reads empty/false, no panic.
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        for c in [
            IVec3::new(999, 0, 0),
            IVec3::new(-1, 0, 0),
            IVec3::new(0, 0, 999),
        ] {
            g.set_no_grapple(c, true);
            assert!(!g.is_no_grapple(c));
            assert_eq!(g.palette_at(c), 0);
        }
        // In-range still works.
        g.set_no_grapple(IVec3::new(1, 1, 1), true);
        assert!(g.is_no_grapple(IVec3::new(1, 1, 1)));
    }

    #[test]
    fn root_reexports_resolve() {
        // The spawn-seam builder/kind are re-exported at the crate root
        // like the other voxel builders (callers use shared::ActiveMapKind).
        let g = crate::build_map_for_kind(crate::ActiveMapKind::Fixed);
        assert_eq!(g.dims, build_test_map(TEST_MAP_SEED).dims);
        assert_eq!(g.voxels, build_test_map(TEST_MAP_SEED).voxels);
        // Spawn-seam fns resolve at the root too (fixed spiral is pure:
        // spawn #0 is exactly the plateau centre, no env involved).
        assert_eq!(crate::fixed_spawn_points(1), [Vec3::new(32.0, 1.0, 32.0)]);
        assert_eq!(
            crate::spawn_points_on_grid(&g, crate::ActiveMapKind::Fixed, 1).len(),
            1
        );
    }

    #[test]
    fn test_map_dims_const_matches_build_test_map() {
        // Constant refactor guard: build_test_map must keep producing
        // exactly these dims (dims-only consumers rely on the const
        // agreeing with the built grid), re-exported at the crate root.
        assert_eq!(TEST_MAP_DIMS, IVec3::new(256, 40, 256));
        assert_eq!(crate::TEST_MAP_DIMS, TEST_MAP_DIMS);
        assert_eq!(build_test_map(TEST_MAP_SEED).dims, TEST_MAP_DIMS);
    }

    #[test]
    fn empty_grid_queries_are_empty() {
        // Zero-dims grid: every query degenerates safely (no panic, no
        // phantom voxels), except the WorldQuery implicit floor.
        let g = VoxelGrid::empty(IVec3::ZERO);
        assert_eq!(g.chunk_voxels(IVec3::ZERO).count(), 0);
        assert_eq!(g.exposed_face_count(), 0);
        assert_eq!(g.solid_count(), 0);
        assert!(!g.is_exposed(IVec3::ZERO));
        assert_eq!(g.get(IVec3::ZERO), 0);
        assert_eq!(g.ground_height(Vec3::ZERO, 1.0), Some(0.0));
        // WorldQuery floor semantics hold even with no storage:
        // y<0 is solid everywhere, y=0 is not (no voxels exist).
        assert!(g.is_solid(IVec3::new(0, -1, 0)));
        assert!(!g.is_solid(IVec3::ZERO));
    }

    #[test]
    fn chunk_voxels_out_of_range_yields_nothing() {
        // chunk_bounds_clamped yields an empty range for fully
        // out-of-range chunks (pinned in chunk_bounds_clamped_to_dims);
        // the iterator surfaces that as zero items and the callback
        // form never fires.
        let grid = VoxelGrid::empty(IVec3::new(50, 32, 33));
        assert_eq!(grid.chunk_voxels(IVec3::new(2, 1, 2)).count(), 0);
        assert_eq!(grid.chunk_voxels(IVec3::new(-1, 0, -2)).count(), 0);
        assert_eq!(grid.chunk_voxels(IVec3::new(999, 999, 999)).count(), 0);
        let mut calls = 0;
        grid.for_each_voxel_in_chunk(IVec3::new(2, 1, 2), |_, _| calls += 1);
        assert_eq!(calls, 0);
    }

    #[test]
    fn fill_box_inclusive_and_clipped() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        // Inclusive corners: (1,1,1)..=(2,2,2) is 8 voxels.
        g.fill_box(IVec3::new(1, 1, 1), IVec3::new(2, 2, 2), 3);
        assert_eq!(g.solid_count(), 8);
        assert_eq!(g.get(IVec3::new(1, 1, 1)), 3);
        assert_eq!(g.get(IVec3::new(2, 2, 2)), 3);
        assert_eq!(g.get(IVec3::new(0, 1, 1)), 0);
        assert_eq!(g.get(IVec3::new(3, 1, 1)), 0);
        // Inverted range is a no-op (empty loops).
        g.fill_box(IVec3::new(2, 2, 2), IVec3::new(1, 1, 1), 5);
        assert_eq!(g.solid_count(), 8);
        assert_eq!(g.get(IVec3::new(1, 1, 1)), 3);
        // Partially out-of-bounds: only in-grid voxels are written.
        g.fill_box(IVec3::new(-2, -2, -2), IVec3::new(0, 0, 0), 7);
        assert_eq!(g.get(IVec3::new(0, 0, 0)), 7);
        assert_eq!(g.solid_count(), 9);
        // Palette 0 erases: refilling the (1,1,1)..=(2,2,2) box with 0
        // clears exactly those 8 voxels, leaving only (0,0,0).
        g.fill_box(IVec3::new(1, 1, 1), IVec3::new(2, 2, 2), 0);
        assert_eq!(g.solid_count(), 1);
        assert_eq!(g.get(IVec3::new(1, 1, 1)), 0);
        assert_eq!(g.get(IVec3::new(0, 0, 0)), 7);
    }

    #[test]
    fn world_to_voxel_floor_semantics() {
        // Floor division by VOXEL_SIZE (0.25): exact boundaries land in
        // the cell starting at the boundary; negatives floor downward.
        assert_eq!(VoxelGrid::world_to_voxel(Vec3::ZERO), IVec3::ZERO);
        assert_eq!(
            VoxelGrid::world_to_voxel(Vec3::new(0.25, 0.5, 1.0)),
            IVec3::new(1, 2, 4)
        );
        assert_eq!(
            VoxelGrid::world_to_voxel(Vec3::new(-0.1, -0.25, -0.26)),
            IVec3::new(-1, -1, -2)
        );
        assert_eq!(
            VoxelGrid::world_to_voxel(Vec3::new(0.24, 0.24, 0.24)),
            IVec3::ZERO
        );
        // Absurd finite magnitudes saturate (Rust float->int cast) to
        // i32 bounds instead of wrapping/panicking; callers validate
        // the resulting cell against grid dims as usual.
        assert_eq!(
            VoxelGrid::world_to_voxel(Vec3::new(1e30, -1e30, 0.0)),
            IVec3::new(i32::MAX, i32::MIN, 0)
        );
        // Non-finite inputs follow Rust float->int cast semantics:
        // NaN -> 0, +inf -> i32::MAX, -inf -> i32::MIN. Callers that
        // accept untrusted positions validate finiteness beforehand
        // (validators/protocol do); this pins the conversion itself.
        assert_eq!(
            VoxelGrid::world_to_voxel(Vec3::new(f32::NAN, f32::INFINITY, f32::NEG_INFINITY)),
            IVec3::new(0, i32::MAX, i32::MIN)
        );
    }

    #[test]
    fn solid_count_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        assert_eq!(g.solid_count(), 0);
        g.set(IVec3::new(0, 0, 0), 1);
        g.set(IVec3::new(1, 0, 0), 255);
        assert_eq!(g.solid_count(), 2);
        // Overwriting with 0 decreases the count again.
        g.set(IVec3::new(0, 0, 0), 0);
        assert_eq!(g.solid_count(), 1);
        assert_eq!(
            g.solid_count() as u32,
            g.palette_counts()[255],
            "solid_count agrees with palette_counts nonzero sum"
        );
        assert_eq!(g.solid_count(), g.count_nonempty());
    }

    #[test]
    fn palette_counts_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        let counts = g.palette_counts();
        assert_eq!(counts[0], 64);
        assert_eq!(counts.iter().sum::<u32>(), 64);
        g.set(IVec3::new(0, 0, 0), 7);
        g.set(IVec3::new(1, 0, 0), 7);
        g.set(IVec3::new(2, 0, 0), 255);
        let counts = g.palette_counts();
        assert_eq!(counts[7], 2);
        assert_eq!(counts[255], 1);
        assert_eq!(counts[0], 61);
        assert_eq!(counts.iter().sum::<u32>(), 64);
        assert_eq!(g.count_palette(7), counts[7] as usize);
        assert_eq!(g.count_palette(0), counts[0] as usize);
        // Truncated storage: counts cover only the stored prefix
        // (idx 0,1 = id 7; idx 2 = id 255), no panic.
        g.voxels.truncate(3);
        let counts = g.palette_counts();
        assert_eq!(counts[7], 2);
        assert_eq!(counts[255], 1);
        assert_eq!(counts[0], 0);
        assert_eq!(counts.iter().sum::<u32>(), 3);
        assert_eq!(g.count_palette(7), 2);
    }

    #[test]
    fn used_palette_ids_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        assert_eq!(g.used_palette_ids(), Vec::<u8>::new());
        g.set(IVec3::new(0, 0, 0), 7);
        g.set(IVec3::new(1, 0, 0), 1);
        g.set(IVec3::new(2, 0, 0), 7);
        g.set(IVec3::new(3, 0, 0), 255);
        assert_eq!(g.used_palette_ids(), vec![1, 7, 255]);
    }

    #[test]
    fn nonempty_chunk_count_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(64, 4, 4));
        assert_eq!(g.nonempty_chunk_count(), 0);
        g.set(IVec3::new(0, 0, 0), 1);
        assert_eq!(g.nonempty_chunk_count(), 1);
        // Same chunk (x=31 still chunk 0), then across the border.
        g.set(IVec3::new(31, 0, 0), 1);
        assert_eq!(g.nonempty_chunk_count(), 1);
        g.set(IVec3::new(32, 0, 0), 1);
        assert_eq!(g.nonempty_chunk_count(), 2);
        // Agrees with per-chunk exposed-face stats' chunk set size is
        // covered in tools; here: cleared grid counts zero again.
        let empty = VoxelGrid::empty(IVec3::new(64, 64, 64));
        assert_eq!(empty.nonempty_chunk_count(), 0);
    }

    #[test]
    fn exposed_face_count_in_chunk_cases() {
        // Adjacent solids straddling a chunk border: shared face counts
        // for neither chunk, and chunk counts sum to the whole-grid count.
        let mut g = VoxelGrid::empty(IVec3::new(64, 4, 4));
        g.set(IVec3::new(31, 1, 1), 1);
        g.set(IVec3::new(32, 1, 1), 1);
        assert_eq!(g.exposed_face_count_in_chunk(IVec3::new(0, 0, 0)), 5);
        assert_eq!(g.exposed_face_count_in_chunk(IVec3::new(1, 0, 0)), 5);
        assert_eq!(g.exposed_face_count(), 10);
        assert_eq!(
            g.exposed_face_count_in_chunk(IVec3::new(0, 0, 0))
                + g.exposed_face_count_in_chunk(IVec3::new(1, 0, 0)),
            g.exposed_face_count()
        );
        // Empty chunk and single-voxel chunk.
        let mut single = VoxelGrid::empty(IVec3::new(64, 4, 4));
        assert_eq!(single.exposed_face_count_in_chunk(IVec3::ZERO), 0);
        single.set(IVec3::new(1, 1, 1), 1);
        assert_eq!(single.exposed_face_count_in_chunk(IVec3::ZERO), 6);
    }

    #[test]
    fn exposed_face_count_cases() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        assert_eq!(g.exposed_face_count(), 0);
        g.set(IVec3::new(1, 1, 1), 1);
        assert_eq!(g.exposed_face_count(), 6);
        g.set(IVec3::new(2, 1, 1), 1);
        assert_eq!(g.exposed_face_count(), 10);
        let mut block = VoxelGrid::empty(IVec3::new(5, 5, 5));
        block.fill_box(IVec3::new(1, 1, 1), IVec3::new(3, 3, 3), 1);
        assert_eq!(block.exposed_face_count(), 54);
        // Malformed storage (voxels shorter than dims): reports 0,
        // never panics (get() indexing would be out of range).
        let mut bad = VoxelGrid::empty(IVec3::new(2, 2, 2));
        bad.voxels.truncate(3);
        bad.no_grapple.truncate(3);
        assert_eq!(bad.exposed_face_count(), 0);
    }

    #[test]
    fn is_exposed_cases() {
        // Single solid voxel: exposed on all sides.
        let mut g = VoxelGrid::empty(IVec3::new(3, 3, 3));
        assert!(!g.is_exposed(IVec3::new(1, 1, 1))); // empty cell
        g.set(IVec3::new(1, 1, 1), 1);
        assert!(g.is_exposed(IVec3::new(1, 1, 1)));
        // Solid 3x3x3 block: centre buried, face centre exposed,
        // corner exposed via out-of-grid neighbours.
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(2, 2, 2), 1);
        assert!(!g.is_exposed(IVec3::new(1, 1, 1)));
        assert!(g.is_exposed(IVec3::new(1, 1, 0)));
        assert!(g.is_exposed(IVec3::new(0, 0, 0)));
        // Out-of-bounds query is never exposed.
        assert!(!g.is_exposed(IVec3::new(-1, 0, 0)));
        assert!(!g.is_exposed(IVec3::new(3, 1, 1)));
    }

    #[test]
    fn exposed_bottom_face_at_y_zero_cases() {
        // Bottom face of a y=0 voxel counts exposed: the neighbour at
        // y=-1 reads empty via get() (geometry), even though WorldQuery
        // is_solid reports the implicit floor there (physics; see the
        // DECISIONS exposedness bullet). (1,0,1) has every other
        // neighbour solid (y=0-layer sides plus the voxel above), so
        // its only exposed face is the downward out-of-grid one.
        let mut g = VoxelGrid::empty(IVec3::new(3, 3, 3));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(2, 0, 2), 1);
        g.set(IVec3::new(1, 1, 1), 1);
        assert_eq!(g.get(IVec3::new(1, -1, 1)), 0);
        assert!(g.is_solid(IVec3::new(1, -1, 1))); // implicit floor
        assert!(g.is_exposed(IVec3::new(1, 0, 1))); // via y=-1 face only
        // Exact total: bottom-layer corners 4 voxels x 4 faces (2 side
        // OOB + bottom OOB + empty above) = 16, bottom edge-centres
        // 4 x 3 (1 side OOB + bottom + empty above) = 12, bottom
        // centre 1 (bottom only; top covered), voxel above centre 5
        // (top + 4 lateral; bottom covered) => 16+12+1+5 = 34,
        // including all 9 downward out-of-grid faces.
        assert_eq!(g.exposed_face_count(), 34);
    }

    #[test]
    fn exposed_oob_corner_edge_and_interior_cases() {
        // 1x1x1 grid: the sole voxel's 6 faces are all out-of-grid
        // (min-side and max-side OOB on every axis at once).
        let mut tiny = VoxelGrid::empty(IVec3::new(1, 1, 1));
        tiny.set(IVec3::ZERO, 1);
        assert!(tiny.is_exposed(IVec3::ZERO));
        assert_eq!(tiny.exposed_face_count(), 6);
        // Full 3x3x3 grid: every counted face is out-of-grid (there are
        // no empty in-grid cells). Corners 8x3=24, edge-mids 12x2=24,
        // face-centres 6x1=6, interior centre 0 (all 6 neighbours
        // solid) => 54. The max corner (2,2,2) is exposed only via
        // its +x/+y/+z out-of-grid faces (all -x/-y/-z neighbours solid).
        let mut g = VoxelGrid::empty(IVec3::new(3, 3, 3));
        g.fill_box(IVec3::ZERO, IVec3::new(2, 2, 2), 1);
        assert!(!g.is_exposed(IVec3::new(1, 1, 1)));
        assert!(g.is_exposed(IVec3::new(2, 2, 2)));
        assert_eq!(g.exposed_face_count(), 54);
    }

    #[test]
    fn exposed_water_neighbour_cases() {
        // Water (WATER_PALETTE_ID) is non-empty for exposedness:
        // get()!=0 subjects and occludes, even though is_solid is
        // false for it. Exposedness is grid geometry, not physics
        // solidity. The centre (1,1,1) has solid neighbours on 5
        // sides and water on +x, so it is NOT exposed: the face
        // against water does not count.
        let mut g = VoxelGrid::empty(IVec3::new(3, 3, 3));
        g.set(IVec3::new(1, 1, 1), 1);
        for c in [
            IVec3::new(0, 1, 1),
            IVec3::new(1, 0, 1),
            IVec3::new(1, 2, 1),
            IVec3::new(1, 1, 0),
            IVec3::new(1, 1, 2),
        ] {
            g.set(c, 1);
        }
        let water = IVec3::new(2, 1, 1);
        g.set(water, WATER_PALETTE_ID);
        assert_eq!(g.get(water), WATER_PALETTE_ID);
        assert!(!g.is_solid(water));
        assert!(!g.is_exposed(IVec3::new(1, 1, 1)));
        // Water itself is an exposed subject: 5 faces against
        // empty/out-of-grid neighbours (only the centre side occludes).
        assert!(g.is_exposed(water));
        // Exact total: centre 0 + each of 6 arm voxels 5 (outward OOB
        // face + 4 lateral empty faces; inward neighbour is the
        // centre) = 30. The shared centre<->water face counts 0.
        assert_eq!(g.exposed_face_count(), 30);
    }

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
    fn mapgen_palette_remap_table() {
        assert_eq!(remap_mapgen_palette(0), 0);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_GROUND), 1);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_DIRT), 2);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_STONE), 3);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_WOOD), 8);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_PLANK), 7);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_LEAF), 10);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_GLASS), 19);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_METAL), 18);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_BRICK), 11);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_ROOF), 12);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_CONCRETE), 14);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_SAND), 6);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_WATER), 28);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_FLOWER_RED), 23);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_FLOWER_YELLOW), 25);
        assert_eq!(remap_mapgen_palette(crate::mapgen::PAL_SNOW), 20);
        assert_eq!(remap_mapgen_palette(200), 3); // unknown -> stone
    }

    #[test]
    fn procedural_map_remapped_dims_and_plateau() {
        let mut g = crate::mapgen::generate_test_map(TEST_MAP_SEED as u64);
        let ng_before: Vec<bool> = g.no_grapple.clone();
        remap_mapgen_grid(&mut g);
        assert_eq!(g.dims, crate::mapgen::MAP_DIMS);
        assert_eq!(g.no_grapple, ng_before); // flags preserved
        // Centre of the spawn plateau: surface voxel is GROUND -> id 1.
        let c = IVec3::new(128, crate::mapgen::PLATEAU_Y, 128);
        assert_eq!(g.get(c), 1);
        // Every voxel id is a known gameplay id (<= 28 after remap).
        assert!(g.voxels.iter().all(|&v| v <= 28));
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

/// Tests for the helpers added on top of upstream: clamped chunk bounds,
/// `voxel_center`, chunk iteration, cylinder/sphere fills, palette counts.
/// (Upstream `chunk_of`/`chunk_bounds`/`chunks_for_dims` semantics are
/// pinned by `tests::chunk_helpers` above.)
#[cfg(test)]
mod extra_helpers_tests {
    use super::*;

    #[test]
    fn chunk_bounds_clamped_to_dims() {
        let grid = VoxelGrid::empty(IVec3::new(50, 32, 33));
        // Upstream static bounds are unclamped.
        assert_eq!(
            VoxelGrid::chunk_bounds(IVec3::new(1, 0, 1)),
            (IVec3::new(32, 0, 32), IVec3::new(64, 32, 64))
        );
        // Clamped variant cuts partial far-edge chunks short at dims.
        assert_eq!(
            grid.chunk_bounds_clamped(IVec3::new(0, 0, 0)),
            (IVec3::new(0, 0, 0), IVec3::new(32, 32, 32))
        );
        assert_eq!(
            grid.chunk_bounds_clamped(IVec3::new(1, 0, 1)),
            (IVec3::new(32, 0, 32), IVec3::new(50, 32, 33))
        );
        // Fully past the far edge: empty range at the clamped boundary.
        assert_eq!(
            grid.chunk_bounds_clamped(IVec3::new(2, 1, 2)),
            (IVec3::new(50, 32, 33), IVec3::new(50, 32, 33))
        );
        // Negative chunk: empty range, clamped to 0 on the negative axes.
        assert_eq!(
            grid.chunk_bounds_clamped(IVec3::new(-1, 0, -2)),
            (IVec3::new(0, 0, 0), IVec3::new(0, 32, 0))
        );
    }

    #[test]
    fn voxel_center_round_trip() {
        assert_eq!(
            VoxelGrid::voxel_center(IVec3::new(1, 0, -1)),
            Vec3::new(0.375, 0.125, -0.125)
        );
        let voxels = [
            IVec3::new(0, 0, 0),
            IVec3::new(1, 2, 3),
            IVec3::new(-1, -2, -3),
            IVec3::new(31, 32, 63),
            IVec3::new(-32, -33, 100),
            IVec3::new(-64, 64, -65),
            IVec3::new(1000, -1000, 999),
            IVec3::new(-1000, 1000, -999),
        ];
        for v in voxels {
            assert_eq!(
                VoxelGrid::world_to_voxel(VoxelGrid::voxel_center(v)),
                v,
                "round-trip failed for {v}"
            );
        }
    }

    #[test]
    fn chunk_iteration_visits_only_chunk_clamped() {
        let mut grid = VoxelGrid::empty(IVec3::new(35, 3, 2));
        grid.set(IVec3::new(31, 0, 0), 7);
        grid.set(IVec3::new(32, 0, 0), 9);
        grid.set(IVec3::new(34, 2, 1), 5);

        // Chunk (1,0,0) is partial: x = 32..35 (3 wide), y = 0..3, z = 0..2.
        let chunk1: Vec<(IVec3, u8)> = grid.chunk_voxels(IVec3::new(1, 0, 0)).collect();
        assert_eq!(chunk1.len(), 3 * 3 * 2);
        assert!(
            chunk1
                .iter()
                .all(|(c, _)| VoxelGrid::chunk_of(*c) == IVec3::new(1, 0, 0))
        );
        // x fastest, then y, then z.
        assert_eq!(chunk1[0].0, IVec3::new(32, 0, 0));
        assert_eq!(chunk1[1].0, IVec3::new(33, 0, 0));
        assert_eq!(chunk1[2].0, IVec3::new(34, 0, 0));
        assert_eq!(chunk1[3].0, IVec3::new(32, 1, 0));
        assert!(chunk1.contains(&(IVec3::new(32, 0, 0), 9)));
        assert!(chunk1.contains(&(IVec3::new(34, 2, 1), 5)));
        assert!(!chunk1.iter().any(|(c, _)| *c == IVec3::new(31, 0, 0)));

        // Chunk (0,0,0) is full-width on x but short on y/z per dims.
        let chunk0: Vec<(IVec3, u8)> = grid.chunk_voxels(IVec3::new(0, 0, 0)).collect();
        assert_eq!(chunk0.len(), 32 * 3 * 2);
        assert!(chunk0.contains(&(IVec3::new(31, 0, 0), 7)));
        assert!(
            chunk0
                .iter()
                .all(|(c, _)| VoxelGrid::chunk_of(*c) == IVec3::new(0, 0, 0))
        );

        // Out-of-range chunks iterate nothing.
        assert_eq!(grid.chunk_voxels(IVec3::new(2, 0, 0)).count(), 0);
        assert_eq!(grid.chunk_voxels(IVec3::new(-1, 0, 0)).count(), 0);
        assert_eq!(grid.chunk_voxels(IVec3::new(0, 1, 0)).count(), 0);

        // for_each visits the same voxels.
        let mut count = 0usize;
        let mut saw9 = false;
        grid.for_each_voxel_in_chunk(IVec3::new(1, 0, 0), |coord, palette| {
            count += 1;
            if coord == IVec3::new(32, 0, 0) {
                assert_eq!(palette, 9);
                saw9 = true;
            }
        });
        assert_eq!(count, chunk1.len());
        assert!(saw9);
    }

    #[test]
    fn fill_cylinder_y_interior_and_bounds() {
        let mut grid = VoxelGrid::empty(IVec3::new(11, 6, 11));
        // Radius 2 per layer (y = 2..=3 inclusive):
        // dz=-2: 1, dz=-1: 3, dz=0: 5, dz=1: 3, dz=2: 1  => 13 per layer.
        grid.fill_cylinder_y(IVec2::new(5, 5), 2, 2, 3, 4);
        assert_eq!(grid.count_palette(4), 13 * 2);
        assert_eq!(grid.count_nonempty(), 13 * 2);

        assert_eq!(grid.get(IVec3::new(5, 2, 5)), 4); // centre
        assert_eq!(grid.get(IVec3::new(5, 3, 5)), 4); // y_max inclusive
        assert_eq!(grid.get(IVec3::new(7, 2, 5)), 4); // dx=2 boundary
        assert_eq!(grid.get(IVec3::new(5, 2, 3)), 4); // dz=-2 boundary
        assert_eq!(grid.get(IVec3::new(6, 2, 6)), 4); // dx=dz=1: 1+1 <= 4
        assert_eq!(grid.get(IVec3::new(7, 2, 7)), 0); // dx=dz=2: 8 > 4
        assert_eq!(grid.get(IVec3::new(5, 1, 5)), 0); // below y_min
        assert_eq!(grid.get(IVec3::new(5, 4, 5)), 0); // above y_max

        // Erasing with palette 0 over a single voxel works like fill_box.
        grid.fill_cylinder_y(IVec2::new(5, 5), 0, 2, 2, 0);
        assert_eq!(grid.get(IVec3::new(5, 2, 5)), 0);
        assert_eq!(grid.count_palette(4), 13 * 2 - 1);
    }

    #[test]
    fn fill_cylinder_y_clips_at_borders_and_noops() {
        // Centre on the corner: only the in-grid quarter circle is filled.
        // Per layer: z=0 -> x 0,1,2 (3); z=1 -> x 0,1 (2); z=2 -> x 0 (1) = 6.
        let mut grid = VoxelGrid::empty(IVec3::new(5, 3, 5));
        grid.fill_cylinder_y(IVec2::new(0, 0), 2, 0, 2, 3);
        assert_eq!(grid.count_nonempty(), 6 * 3);
        assert_eq!(grid.get(IVec3::new(2, 1, 0)), 3);
        assert_eq!(grid.get(IVec3::new(0, 1, 2)), 3);
        assert_eq!(grid.get(IVec3::new(2, 1, 1)), 0);
        assert_eq!(grid.get(IVec3::new(2, 1, 2)), 0);

        // Radius 0 fills only the centre column.
        let mut single = VoxelGrid::empty(IVec3::new(3, 3, 3));
        single.fill_cylinder_y(IVec2::new(1, 1), 0, 1, 1, 8);
        assert_eq!(single.count_nonempty(), 1);
        assert_eq!(single.get(IVec3::new(1, 1, 1)), 8);

        // Negative radius and inverted y range are no-ops.
        let mut noop = VoxelGrid::empty(IVec3::new(4, 4, 4));
        noop.fill_cylinder_y(IVec2::new(2, 2), -1, 0, 3, 5);
        noop.fill_cylinder_y(IVec2::new(2, 2), 2, 3, 0, 5);
        assert_eq!(noop.count_nonempty(), 0);
    }

    #[test]
    fn fill_sphere_interior_and_bounds() {
        let mut grid = VoxelGrid::empty(IVec3::new(11, 11, 11));
        // Radius 2, layers dy=-2..=2: 1 + 9 + 13 + 9 + 1 = 33 voxels.
        grid.fill_sphere(IVec3::new(5, 5, 5), 2, 6);
        assert_eq!(grid.count_palette(6), 33);
        assert_eq!(grid.count_nonempty(), 33);

        assert_eq!(grid.get(IVec3::new(5, 5, 5)), 6); // centre
        assert_eq!(grid.get(IVec3::new(7, 5, 5)), 6); // +x boundary (4 <= 4)
        assert_eq!(grid.get(IVec3::new(5, 5, 7)), 6); // +z boundary
        assert_eq!(grid.get(IVec3::new(6, 6, 6)), 6); // 1+1+1 <= 4
        assert_eq!(grid.get(IVec3::new(7, 7, 5)), 0); // 4+4 > 4
        assert_eq!(grid.get(IVec3::new(7, 5, 6)), 0); // 4+1 > 4
        assert_eq!(grid.get(IVec3::new(5, 3, 5)), 6); // dy=-2 boundary
        assert_eq!(grid.get(IVec3::new(5, 2, 5)), 0); // dy=-3 outside
    }

    #[test]
    fn fill_sphere_clips_at_borders_and_noops() {
        // Centre on the corner, radius 1: centre + one step on each
        // in-grid axis = 4 voxels.
        let mut grid = VoxelGrid::empty(IVec3::new(4, 4, 4));
        grid.fill_sphere(IVec3::ZERO, 1, 2);
        assert_eq!(grid.count_nonempty(), 4);
        assert_eq!(grid.get(IVec3::new(1, 0, 0)), 2);
        assert_eq!(grid.get(IVec3::new(0, 1, 0)), 2);
        assert_eq!(grid.get(IVec3::new(0, 0, 1)), 2);
        assert_eq!(grid.get(IVec3::new(1, 1, 0)), 0);

        // Radius 0 fills only the centre voxel; negative radius is a no-op.
        let mut single = VoxelGrid::empty(IVec3::new(3, 3, 3));
        single.fill_sphere(IVec3::new(1, 1, 1), 0, 9);
        assert_eq!(single.count_nonempty(), 1);
        assert_eq!(single.get(IVec3::new(1, 1, 1)), 9);
        single.fill_sphere(IVec3::new(1, 1, 1), -3, 7);
        assert_eq!(single.count_nonempty(), 1);
        assert_eq!(single.count_palette(7), 0);

        // Centre just outside the grid: only the in-grid cap fills
        // ((0,0,0) at distance 1; face neighbours are distance sqrt(2)).
        let mut outside = VoxelGrid::empty(IVec3::new(4, 4, 4));
        outside.fill_sphere(IVec3::new(-1, 0, 0), 1, 2);
        assert_eq!(outside.count_nonempty(), 1);
        assert_eq!(outside.get(IVec3::new(0, 0, 0)), 2);
        // Centre far outside: nothing fills, no panic.
        outside.fill_sphere(IVec3::new(-10, 0, 0), 2, 5);
        assert_eq!(outside.count_nonempty(), 1);
        assert_eq!(outside.count_palette(5), 0);
    }

    #[test]
    fn counts() {
        let mut grid = VoxelGrid::empty(IVec3::new(4, 3, 2)); // 24 voxels
        assert_eq!(grid.count_nonempty(), 0);
        assert_eq!(grid.count_palette(0), 24);
        assert_eq!(grid.count_palette(1), 0);

        grid.set(IVec3::new(0, 0, 0), 1);
        grid.set(IVec3::new(0, 0, 0), 1); // overwrite same voxel: still 1
        grid.set(IVec3::new(1, 0, 0), 1);
        grid.set(IVec3::new(2, 0, 0), 2);
        assert_eq!(grid.count_nonempty(), 3);
        assert_eq!(grid.count_palette(1), 2);
        assert_eq!(grid.count_palette(2), 1);
        assert_eq!(grid.count_palette(0), 24 - 3);
        assert_eq!(grid.count_palette(255), 0);

        // Overwriting with 0 frees the voxel again.
        grid.set(IVec3::new(2, 0, 0), 0);
        assert_eq!(grid.count_nonempty(), 2);
        assert_eq!(grid.count_palette(2), 0);
    }
}

/// Spawn unification: one shared source of truth (`active_spawn_points`
/// / `spawn_points_on_grid`) for server sim and client local spawn, in
/// every generated map mode. Kinds are passed explicitly here so no
/// test touches the `BR_MAP` / `BR_MAP_FILE` env vars.
#[cfg(test)]
mod spawn_unify_tests {
    use super::*;

    /// Feet cell clear, solid ground directly below, >= 8 voxels (2 m)
    /// of headroom above, inside the grid with a 2-voxel wall margin.
    fn assert_spawn_valid(grid: &VoxelGrid, p: Vec3) {
        let cell = VoxelGrid::world_to_voxel(p);
        assert!(
            cell.x >= 2 && cell.x < grid.dims.x - 2 && cell.z >= 2 && cell.z < grid.dims.z - 2,
            "spawn {p:?} cell {cell:?} outside wall margin"
        );
        assert!(
            cell.y >= 1 && cell.y < grid.dims.y,
            "spawn {p:?} cell {cell:?} outside grid height"
        );
        assert!(!grid.is_solid(cell), "spawn {p:?} feet cell solid");
        assert!(
            grid.is_solid(IVec3::new(cell.x, cell.y - 1, cell.z)),
            "spawn {p:?} has no solid ground below"
        );
        for dy in 0..8 {
            assert!(
                !grid.is_solid(IVec3::new(cell.x, cell.y + dy, cell.z)),
                "spawn {p:?} blocked {dy} voxels above feet"
            );
        }
        // The snap probe agrees: the surface under xz is exactly p.y.
        let top_m = grid.dims.y as f32 * VOXEL_SIZE;
        assert_eq!(
            grid.ground_height_within(p, top_m, top_m),
            Some(p.y),
            "spawn {p:?} not on grid surface"
        );
    }

    #[test]
    fn fixed_spiral_exact_semantics_and_spawn_zero() {
        assert!(fixed_spawn_points(0).is_empty());
        let centre = Vec3::new(32.0, 1.0, 32.0);
        let pts = fixed_spawn_points(20);
        assert_eq!(pts.len(), 20);
        // Spawn #0 pinned exactly (server/client agreement point).
        assert_eq!(pts[0], Vec3::new(32.0, 1.0, 32.0));
        // Radius schedule: 0, then 1.5 + 0.9*index capped at 8.0.
        let expected_radius = |index: usize| -> f32 {
            if index == 0 {
                0.0
            } else {
                (1.5 + index as f32 * 0.9).min(8.0)
            }
        };
        for (i, &p) in pts.iter().enumerate() {
            let r = Vec3::new(p.x - centre.x, 0.0, p.z - centre.z).length();
            assert!(
                (r - expected_radius(i)).abs() < 1e-4,
                "index {i} radius {r} want {}",
                expected_radius(i)
            );
            assert_eq!(p.y, 1.0, "index {i} y");
        }
        // Deterministic and prefix-stable in count.
        assert_eq!(pts, fixed_spawn_points(20));
        assert_eq!(&pts[..5], &fixed_spawn_points(5)[..]);
    }

    #[test]
    fn fixed_kind_on_grid_preserves_spawn_zero() {
        let grid = build_map_for_kind(ActiveMapKind::Fixed);
        assert_eq!(grid.dims, IVec3::new(256, 40, 256));
        assert!(spawn_points_on_grid(&grid, ActiveMapKind::Fixed, 0).is_empty());
        let pts = spawn_points_on_grid(&grid, ActiveMapKind::Fixed, 20);
        assert_eq!(pts.len(), 20);
        assert_eq!(pts[0], Vec3::new(32.0, 1.0, 32.0));
        // Snapping onto the real fixed grid is the identity for all 20
        // (plateau/floor surface at 1.0 m): exact spiral preserved.
        assert_eq!(pts, fixed_spawn_points(20));
        for &p in &pts {
            assert_spawn_valid(&grid, p);
        }
    }

    #[test]
    fn procedural_kind_on_grid_matches_mapgen_and_valid() {
        let grid = build_map_for_kind(ActiveMapKind::Procedural);
        assert_eq!(grid.dims, crate::mapgen::MAP_DIMS);
        assert!(spawn_points_on_grid(&grid, ActiveMapKind::Procedural, 0).is_empty());
        let pts = spawn_points_on_grid(&grid, ActiveMapKind::Procedural, 20);
        assert_eq!(pts.len(), 20);
        // Snap onto the remapped grid (same solid set as mapgen's) is the
        // identity: unified spawns ARE the mapgen spawns for the seed.
        assert_eq!(pts, crate::mapgen::spawn_points(TEST_MAP_SEED as u64, 20));
        // Spawn #0 in procedural mode: deterministic mapgen plateau point,
        // NOT the fixed centre (behaviour change vs the old snapped
        // spiral, which gave (32, 3.25, 32)).
        assert_eq!(pts[0], Vec3::new(33.875, 3.25, 26.875));
        assert_ne!(pts[0], Vec3::new(32.0, 1.0, 32.0));
        assert_ne!(pts[0], Vec3::new(32.0, 3.25, 32.0));
        // Deterministic, count-prefixed, and pairwise distinct.
        assert_eq!(
            pts,
            spawn_points_on_grid(&grid, ActiveMapKind::Procedural, 20)
        );
        let five = spawn_points_on_grid(&grid, ActiveMapKind::Procedural, 5);
        assert_eq!(&pts[..5], &five[..]);
        for i in 0..pts.len() {
            for j in i + 1..pts.len() {
                assert_ne!(pts[i], pts[j], "spawns {i} and {j} coincide");
            }
        }
        // Solid below, headroom, inside walls — via WorldQuery on the grid.
        for &p in &pts {
            assert_spawn_valid(&grid, p);
        }
    }

    #[test]
    fn large_kind_spiral_schedule_on_synthetic_grid() {
        // Synthetic stand-in grid (building the real 1600^2 large map in
        // a unit test is wasteful): 800x40x800 voxels => centre xz
        // (100, 100) m. Empty grid: the snap probe falls through to the
        // implicit y<0 floor, so every y snaps to 0.0; xz/radius are
        // the wide-spiral schedule under test.
        let grid = VoxelGrid::empty(IVec3::new(800, 40, 800));
        let pts = spawn_points_on_grid(&grid, ActiveMapKind::Large, 25);
        assert_eq!(pts.len(), 25);
        assert_eq!(
            Vec3::new(pts[0].x, 0.0, pts[0].z),
            Vec3::new(100.0, 0.0, 100.0)
        );
        let radius_at =
            |i: usize| -> f32 { Vec3::new(pts[i].x - 100.0, 0.0, pts[i].z - 100.0).length() };
        assert!(
            (radius_at(1) - 3.7).abs() < 1e-3,
            "radius1 {}",
            radius_at(1)
        );
        assert!(
            (radius_at(24) - 48.0).abs() < 1e-3,
            "radius24 {}",
            radius_at(24)
        );
        // Prefix-stable in count.
        let five = spawn_points_on_grid(&grid, ActiveMapKind::Large, 5);
        assert_eq!(&pts[..5], &five[..]);
    }

    #[test]
    fn pure_kind_selection_and_active_wrapper_agree() {
        // Kind -> grid mapping is pure (no env read in build_map_for_kind).
        assert_eq!(
            build_map_for_kind(ActiveMapKind::Fixed),
            build_test_map(TEST_MAP_SEED)
        );
        let mut proc = crate::mapgen::generate_test_map(TEST_MAP_SEED as u64);
        remap_mapgen_grid(&mut proc);
        assert_eq!(build_map_for_kind(ActiveMapKind::Procedural), proc);
        // The env-based wrapper is exactly the pure fn for the selected
        // kind when no BRMP file overrides generation. (No test here
        // sets BR_MAP/BR_MAP_FILE; guarded so an externally exported
        // BR_MAP_FILE cannot make this assertion meaningless.)
        if brmp_map_path().is_none() {
            let kind = active_map_kind();
            assert_eq!(build_active_map(), build_map_for_kind(kind));
            let grid = build_map_for_kind(kind);
            assert_eq!(active_spawn_points(3), spawn_points_on_grid(&grid, kind, 3));
        }
        // Empty regardless of mode (early return, no grid built).
        assert!(active_spawn_points(0).is_empty());
    }

    /// Flat synthetic floor: solid `y = 0` layer, surface at `0.25` m.
    fn flat_floor_grid(dims: IVec3) -> VoxelGrid {
        let mut g = VoxelGrid::empty(dims);
        g.fill_box(
            IVec3::new(0, 0, 0),
            IVec3::new(dims.x - 1, 0, dims.z - 1),
            1,
        );
        g
    }

    #[test]
    fn brmp_embedded_spawns_win_and_cycle_in_pure_core() {
        // `kind = None` models a BRMP-file map. 64x8x64 voxels = 16 m
        // square; authored points sit on the floor surface, so the
        // core snap is the identity and the authored feet return
        // verbatim.
        let grid = flat_floor_grid(IVec3::new(64, 8, 64));
        let embedded = [Vec3::new(2.0, 0.25, 3.0), Vec3::new(5.0, 0.25, 7.0)];
        assert!(spawn_points_for_map(&grid, None, &embedded, 0).is_empty());
        // Prefix: spawn #0 is embedded #0.
        assert_eq!(
            spawn_points_for_map(&grid, None, &embedded, 1),
            vec![embedded[0]]
        );
        assert_eq!(
            spawn_points_for_map(&grid, None, &embedded, 2),
            vec![embedded[0], embedded[1]]
        );
        // Beyond the set: cycle by index modulo len (the server's
        // join-order rule), never the centre spiral.
        assert_eq!(
            spawn_points_for_map(&grid, None, &embedded, 5),
            vec![
                embedded[0],
                embedded[1],
                embedded[0],
                embedded[1],
                embedded[0]
            ]
        );
        // Single embedded point: every join lands on it.
        let one = spawn_points_for_map(&grid, None, &[embedded[1]], 3);
        assert_eq!(one, vec![embedded[1]; 3]);
        for &p in &spawn_points_for_map(&grid, None, &embedded, 4) {
            assert_spawn_valid(&grid, p);
        }
    }

    #[test]
    fn brmp_empty_embedded_falls_back_to_centre_spiral() {
        let grid = flat_floor_grid(IVec3::new(64, 8, 64));
        assert!(spawn_points_for_map(&grid, None, &[], 0).is_empty());
        let pts = spawn_points_for_map(&grid, None, &[], 25);
        assert_eq!(pts.len(), 25);
        // Centre of the 16 m grid, snapped to the floor surface.
        assert_eq!(pts[0], Vec3::new(8.0, 0.25, 8.0));
        // Centre-spiral radius schedule (1.5 + 0.9 * index, cap 8.0).
        let radius_at = |i: usize| Vec3::new(pts[i].x - 8.0, 0.0, pts[i].z - 8.0).length();
        assert!(
            (radius_at(1) - 2.4).abs() < 1e-3,
            "radius1 {}",
            radius_at(1)
        );
        assert!(
            (radius_at(24) - 8.0).abs() < 1e-3,
            "radius24 {}",
            radius_at(24)
        );
        // Prefix-stable in count.
        assert_eq!(&pts[..5], &spawn_points_for_map(&grid, None, &[], 5)[..]);
    }

    #[test]
    fn generated_kinds_ignore_embedded_in_pure_core() {
        // `Some(kind)` must be byte-identical to `spawn_points_on_grid`
        // even when an embedded set is (incorrectly) supplied:
        // generated modes never consult the BRMP list.
        let embedded = [Vec3::new(2.0, 0.25, 3.0), Vec3::new(5.0, 0.25, 7.0)];

        let fixed = build_map_for_kind(ActiveMapKind::Fixed);
        let core = spawn_points_for_map(&fixed, Some(ActiveMapKind::Fixed), &embedded, 20);
        assert_eq!(core, spawn_points_on_grid(&fixed, ActiveMapKind::Fixed, 20));
        assert_eq!(core, fixed_spawn_points(20));
        assert_eq!(core[0], Vec3::new(32.0, 1.0, 32.0));

        let proc = build_map_for_kind(ActiveMapKind::Procedural);
        let core = spawn_points_for_map(&proc, Some(ActiveMapKind::Procedural), &embedded, 20);
        assert_eq!(
            core,
            spawn_points_on_grid(&proc, ActiveMapKind::Procedural, 20)
        );
        assert_eq!(core, crate::mapgen::spawn_points(TEST_MAP_SEED as u64, 20));
        assert_eq!(core[0], Vec3::new(33.875, 3.25, 26.875));

        // Large kinds likewise delegate (empty grid: snap falls
        // through to the implicit floor, as in the spiral test).
        let empty = VoxelGrid::empty(IVec3::new(800, 40, 800));
        assert_eq!(
            spawn_points_for_map(&empty, Some(ActiveMapKind::Large), &embedded, 5),
            spawn_points_on_grid(&empty, ActiveMapKind::Large, 5)
        );
        assert!(spawn_points_for_map(&fixed, Some(ActiveMapKind::Fixed), &embedded, 0).is_empty());
    }

    #[test]
    fn with_spawns_generated_grid_matches_build_active_map() {
        // No test sets BR_MAP/BR_MAP_FILE; guarded like the wrapper
        // test above so an exported BR_MAP_FILE cannot skew it.
        if brmp_map_path().is_none() {
            let (grid, embedded) = build_active_map_with_spawns();
            assert!(embedded.is_empty(), "generated modes embed no spawns");
            assert_eq!(grid, build_active_map());
            assert_eq!(grid, build_map_for_kind(active_map_kind()));
        }
    }

    #[test]
    fn brmp_bytes_seam_returns_embedded_loot_points() {
        // Pure bytes core (no env): BRMP bytes carrying loot_points
        // (set after from_grid, which starts them empty) round-trip
        // through encode -> the spawns-and-loot loader, as authored.
        // Coordinates are multiples of 0.25 m so the format's cm
        // quantization is exact.
        let mut g = VoxelGrid::empty(IVec3::new(16, 8, 16));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(15, 0, 15), 3);
        let mut data = crate::map_format::MapData::from_grid(
            &g,
            "test-brmp-loot",
            vec![[0, 0, 0, 0], [10, 20, 30, 255]],
            vec![[1.25, 0.25, -2.5]],
        );
        data.loot_points = vec![[3.75, 0.5, 5.0], [-1.0, 2.25, 7.5]];
        let bytes = crate::map_format::encode_map(&data);

        let (grid, spawns, loot) =
            build_map_with_spawns_and_loot_from_brmp_bytes(&bytes).expect("valid BRMP must decode");
        assert_eq!(grid.dims, g.dims);
        assert_eq!(grid.voxels, g.voxels);
        assert_eq!(spawns, vec![Vec3::new(1.25, 0.25, -2.5)]);
        assert_eq!(
            loot,
            vec![Vec3::new(3.75, 0.5, 5.0), Vec3::new(-1.0, 2.25, 7.5)]
        );
        // The grid-only bytes seam is the same grid (delegation).
        assert_eq!(build_map_from_brmp_bytes(&bytes).expect("valid"), grid);
    }

    #[test]
    fn brmp_bytes_seam_empty_loot_is_empty() {
        // A file embedding spawns but no loot yields an empty loot
        // list (not an error), spawns unaffected.
        let mut g = VoxelGrid::empty(IVec3::new(4, 3, 4));
        g.fill_box(IVec3::new(0, 0, 0), IVec3::new(3, 0, 3), 3);
        let data = crate::map_format::MapData::from_grid(
            &g,
            "test-brmp-no-loot",
            vec![[0, 0, 0, 0]],
            vec![[1.0, 2.0, 3.0]],
        );
        assert!(data.loot_points.is_empty());
        let bytes = crate::map_format::encode_map(&data);
        let (_grid, spawns, loot) =
            build_map_with_spawns_and_loot_from_brmp_bytes(&bytes).expect("valid BRMP must decode");
        assert_eq!(spawns, vec![Vec3::new(1.0, 2.0, 3.0)]);
        assert!(loot.is_empty(), "file embeds no loot points");
    }

    #[test]
    fn with_spawns_and_loot_generated_modes_are_empty() {
        // Generated modes have no file to embed points in: both lists
        // empty, grid identical to build_active_map, and the
        // spawns-only seam agrees (it delegates here). Guarded like
        // the sibling test so an exported BR_MAP_FILE cannot skew it.
        if brmp_map_path().is_none() {
            let (grid, spawns, loot) = build_active_map_with_spawns_and_loot();
            assert!(spawns.is_empty(), "generated modes embed no spawns");
            assert!(loot.is_empty(), "generated modes embed no loot");
            assert_eq!(grid, build_active_map());
            let (grid2, spawns2) = build_active_map_with_spawns();
            assert_eq!(grid2, grid);
            assert_eq!(spawns2, spawns);
        }
    }
}
