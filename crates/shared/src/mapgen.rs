//! Deterministic procedural test-map generation (plan milestone 0B).
//!
//! Everything here is a pure function of `(seed, voxel coords)`: no `rand`
//! crate, no wall clock, no global state, no `HashMap` iteration. The same
//! seed therefore produces the byte-identical [`VoxelGrid`] on the client,
//! the server, and in tests, and a single 32-wide chunk column can be
//! generated independently of the rest of the map (chunk seams match a
//! whole-map generation because both paths call the same [`voxel_at`]).
//!
//! Map: [`MAP_WIDTH`] x [`MAP_HEIGHT`] x [`MAP_DEPTH`] voxels =
//! 256 x 48 x 256 at 0.25 m/voxel = 64 m x 12 m x 64 m, on an 8x8 grid of
//! [`MAP_CHUNK_SIZE`]-wide chunk columns. Contents (fixed layout, terrain
//! and scattered cover vary with the seed):
//! - value-noise heightfield terrain (3 octaves, seeded lattice hashes),
//!   flattened onto a spawn plateau at the map centre and onto building
//!   pads under the structures below;
//! - scattered fixed cover (low walls, blocks, stepped crates, pillars,
//!   trees) — the game has no player building (plan: fixed cover);
//! - three hollow houses (doorway + window gaps, one glass window each);
//! - a hollow tower with two switchback stair flights, a landing, a top
//!   platform and a glass (no-grapple) railing segment;
//! - a freestanding glass barrier wall tagged no-grapple;
//! - concrete boundary walls (top rows no-grapple) so players stay inside.
//!
//! Palette ids ([`PAL_GROUND`] etc.) are stable `u8` ids other code can
//! reference. Final palette *colours* are owned by the map-format agent;
//! this module only fixes the ids/names. Id 0 is always empty.

use crate::voxel::{VoxelGrid, CHUNK_SIZE, VOXEL_SIZE};
use glam::{IVec3, Vec3};

// ---------------------------------------------------------------------------
// Map dimensions
// ---------------------------------------------------------------------------

/// Map width in voxels (x). 256 voxels = 64 m.
pub const MAP_WIDTH: i32 = 256;
/// Map height in voxels (y). 48 voxels = 12 m.
pub const MAP_HEIGHT: i32 = 48;
/// Map depth in voxels (z). 256 voxels = 64 m.
pub const MAP_DEPTH: i32 = 256;
/// Chunk column width in voxels (matches `voxel::CHUNK_SIZE`).
pub const MAP_CHUNK_SIZE: i32 = CHUNK_SIZE;
/// Map dimensions in voxels.
pub const MAP_DIMS: IVec3 = IVec3::new(MAP_WIDTH, MAP_HEIGHT, MAP_DEPTH);

/// Centre of the spawn plateau (voxel coords).
pub const PLATEAU_CENTER_X: i32 = 128;
pub const PLATEAU_CENTER_Z: i32 = 128;
/// Top terrain voxel Y of the flattened spawn plateau.
pub const PLATEAU_Y: i32 = 12;

// ---------------------------------------------------------------------------
// Palette ids (stable; colours owned by the map-format agent)
// ---------------------------------------------------------------------------

/// Terrain surface voxel.
pub const PAL_GROUND: u8 = 1;
/// Subsurface dirt (just below the surface).
pub const PAL_DIRT: u8 = 2;
/// Deep stone below the dirt.
pub const PAL_STONE: u8 = 3;
/// Wood (tree trunks, tower posts).
pub const PAL_WOOD: u8 = 4;
/// Planks (house floors, tower stair slabs, porch steps).
pub const PAL_PLANK: u8 = 5;
/// Foliage (tree canopies).
pub const PAL_LEAF: u8 = 6;
/// Glass. Always tagged no-grapple: grapple anchors are refused here.
pub const PAL_GLASS: u8 = 7;
/// Metal (cover, wall trim / caps, glass-barrier posts).
pub const PAL_METAL: u8 = 8;
/// Brick (house and tower walls).
pub const PAL_BRICK: u8 = 9;
/// Roof slabs.
pub const PAL_ROOF: u8 = 10;
/// Concrete (boundary walls, some cover).
pub const PAL_CONCRETE: u8 = 11;
/// Sand (lakeshore/river banks and shallow lakebeds).
pub const PAL_SAND: u8 = 12;
/// Water surface/fill voxels (lakes + river, `surface_y < WATER_TOP_Y`).
pub const PAL_WATER: u8 = 13;
/// Flower detail voxels scattered on dry grass.
pub const PAL_FLOWER_RED: u8 = 14;
/// Flower detail voxels scattered on dry grass.
pub const PAL_FLOWER_YELLOW: u8 = 15;
/// Snow caps on the highest terrain.
pub const PAL_SNOW: u8 = 16;

/// Palette names indexed by id (`PALETTE_NAMES[id]`). Id 0 = `"empty"`.
pub const PALETTE_NAMES: &[&str] = &[
    "empty",
    "ground",
    "dirt",
    "stone",
    "wood",
    "plank",
    "leaf",
    "glass",
    "metal",
    "brick",
    "roof",
    "concrete",
    "sand",
    "water",
    "flower_red",
    "flower_yellow",
    "snow",
];

/// Name of a palette id, or `"unknown"` for ids outside the table.
pub fn palette_name(id: u8) -> &'static str {
    PALETTE_NAMES.get(id as usize).copied().unwrap_or("unknown")
}

// ---------------------------------------------------------------------------
// Seeded PRNG (SplitMix64) — implemented here, no external crates
// ---------------------------------------------------------------------------

fn splitmix64_finalizer(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }
    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        splitmix64_finalizer(self.state)
    }
    /// Uniform integer in `0..n` (`n > 0`). Modulo bias is irrelevant here.
    fn next_below(&mut self, n: u32) -> u32 {
        debug_assert!(n > 0);
        (self.next_u64() % u64::from(n)) as u32
    }
}

/// Hash one lattice/cell coordinate pair. Pure integer arithmetic.
fn hash2(seed: u64, salt: u64, ix: i32, iz: i32) -> u64 {
    let mut h = seed ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^= (ix as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    h = h.rotate_left(27) ^ (iz as u64).wrapping_mul(0x1656_67B1_9E37_79F9);
    splitmix64_finalizer(h)
}

/// Lattice random in `[0, 1)` for value noise.
fn lattice_value(seed: u64, salt: u64, ix: i32, iz: i32) -> f32 {
    let h = hash2(seed, salt, ix, iz);
    ((h >> 40) as f32) * (1.0 / 16_777_216.0)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Smooth (smoothstep) value noise with the given lattice cell size (voxels).
fn value_noise(seed: u64, salt: u64, x: i32, z: i32, cell: i32) -> f32 {
    let fx = x as f32 / cell as f32;
    let fz = z as f32 / cell as f32;
    let ix = fx.floor() as i32;
    let iz = fz.floor() as i32;
    let tx = fx - ix as f32;
    let tz = fz - iz as f32;
    let sx = tx * tx * (3.0 - 2.0 * tx);
    let sz = tz * tz * (3.0 - 2.0 * tz);
    let v00 = lattice_value(seed, salt, ix, iz);
    let v10 = lattice_value(seed, salt, ix + 1, iz);
    let v01 = lattice_value(seed, salt, ix, iz + 1);
    let v11 = lattice_value(seed, salt, ix + 1, iz + 1);
    lerp(lerp(v00, v10, sx), lerp(v01, v11, sx), sz)
}

// ---------------------------------------------------------------------------
// Heightfield
// ---------------------------------------------------------------------------

const TERRAIN_BASE_Y: i32 = 6;
const TERRAIN_AMPLITUDE: i32 = 14; // noise surface ranges over ~6..=19

/// Top water voxel: columns with `surface_y < WATER_TOP_Y` are flooded up
/// to this y (2.0 m). Terrain noise dips to 6, so natural low spots pond.
pub const WATER_TOP_Y: i32 = 8;
/// Carved lake/river bed target surface.
pub const WATER_BED_Y: i32 = 5;
/// Lakes as `(centre_x, centre_z, inner_radius)` in voxels. Placed away
/// from the plateau (r44@128,128 + blend 64) and every structure pad.
const LAKES: [(i32, i32, i32); 2] = [(44, 196, 20), (204, 36, 16)];
/// River centreline z for a given x (south meander, z ~216..232).
fn river_centre_z(x: i32) -> i32 {
    224 + (8.0 * (x as f32 * 0.02).sin()).round() as i32
}
/// Smoothly depress `h` toward the lake/river bed near water features.
/// Only ever lowers; structure pads/plateau are outside feature reach.
fn carve_water(x: i32, z: i32, mut h: i32) -> i32 {
    let depress = |h: i32, d: f32, inner: f32, outer: f32| -> i32 {
        if d >= outer {
            return h;
        }
        let t = if d <= inner {
            1.0
        } else {
            let u = (outer - d) / (outer - inner);
            u * u * (3.0 - 2.0 * u)
        };
        h.min(h + ((WATER_BED_Y - h) as f32 * t).round() as i32)
    };
    for &(cx, cz, r) in &LAKES {
        let d = ((x - cx) as f32).hypot((z - cz) as f32);
        h = depress(h, d, r as f32 - 6.0, r as f32 + 6.0);
    }
    // River stretches avoid the house-3 pad (88,192) and house-2 pad
    // (188,176) blend rings; z ~216+ stays south of both. Ends fade out
    // over 8 voxels so columns never cliff at the segment boundary.
    for &(x0, x1) in &[(8, 64), (168, 248)] {
        if (x0..x1).contains(&x) {
            let d = (z - river_centre_z(x)).abs() as f32;
            let fade_u = ((x - x0).min(x1 - 1 - x) as f32 / 8.0).clamp(0.0, 1.0);
            let fade = fade_u * fade_u * (3.0 - 2.0 * fade_u);
            let carved = depress(h, d, 4.0, 10.0);
            h = h.min(h + ((carved - h) as f32 * fade).round() as i32);
        }
    }
    h
}

struct FlattenZone {
    cx: i32,
    cz: i32,
    flat_radius: i32,
    blend_radius: i32,
    y: i32,
}

/// Flattened pads (spawn plateau + one per structure), in application order.
fn flatten_zones() -> [FlattenZone; 5] {
    [
        FlattenZone {
            cx: PLATEAU_CENTER_X,
            cz: PLATEAU_CENTER_Z,
            flat_radius: 44,
            blend_radius: 64,
            y: PLATEAU_Y,
        },
        FlattenZone {
            cx: 60,
            cz: 56,
            flat_radius: 18,
            blend_radius: 28,
            y: HOUSE1_PAD_Y,
        },
        FlattenZone {
            cx: 188,
            cz: 176,
            flat_radius: 18,
            blend_radius: 28,
            y: HOUSE2_PAD_Y,
        },
        FlattenZone {
            cx: 88,
            cz: 192,
            flat_radius: 16,
            blend_radius: 26,
            y: HOUSE3_PAD_Y,
        },
        FlattenZone {
            cx: 185,
            cz: 73,
            flat_radius: 18,
            blend_radius: 28,
            y: TOWER_PAD_Y,
        },
    ]
}

/// Terrain surface height at `(voxel_x, voxel_z)`: the Y voxel coordinate of
/// the highest terrain voxel (terrain is solid for `y <= surface_y(...)`),
/// before buildings/cover are placed on top. Pure function of the seed and
/// the column, so any chunk computes identical seams. The raw 3-octave
/// value-noise height is blended into the plateau/structure pads.
pub fn surface_y(seed: u64, voxel_x: i32, voxel_z: i32) -> i32 {
    let n = 0.50 * value_noise(seed, 0x51, voxel_x, voxel_z, 64)
        + 0.32 * value_noise(seed, 0x52, voxel_x, voxel_z, 32)
        + 0.18 * value_noise(seed, 0x53, voxel_x, voxel_z, 16);
    let mut h = TERRAIN_BASE_Y + (n * TERRAIN_AMPLITUDE as f32) as i32;
    for zone in flatten_zones() {
        let dx = i64::from(voxel_x - zone.cx);
        let dz = i64::from(voxel_z - zone.cz);
        let d2 = dx * dx + dz * dz;
        let flat2 = i64::from(zone.flat_radius * zone.flat_radius);
        let blend2 = i64::from(zone.blend_radius * zone.blend_radius);
        if d2 <= flat2 {
            h = zone.y;
        } else if d2 < blend2 {
            let dist = (d2 as f32).sqrt();
            let t =
                (dist - zone.flat_radius as f32) / (zone.blend_radius - zone.flat_radius) as f32;
            let s = t * t * (3.0 - 2.0 * t);
            h = zone.y + ((h - zone.y) as f32 * s).round() as i32;
        }
    }
    carve_water(voxel_x, voxel_z, h).clamp(2, MAP_HEIGHT - 3)
}

/// Top-voxel material: sand at/below the shoreline band, snow on high
/// peaks, hash patches of leaf-green/dirt in grass for ground texture.
fn terrain_top_palette(seed: u64, x: i32, z: i32, surface: i32) -> u8 {
    if surface <= WATER_TOP_Y + 1 {
        return PAL_SAND;
    }
    if surface >= 18 {
        return PAL_SNOW;
    }
    // Spawn plateau stays clean, uniform ground.
    let pdx = x - PLATEAU_CENTER_X;
    let pdz = z - PLATEAU_CENTER_Z;
    if pdx * pdx + pdz * pdz < 44 * 44 {
        return PAL_GROUND;
    }
    match hash2(seed, 0x7EA5, x, z) % 11 {
        0 => PAL_LEAF,
        5 => PAL_DIRT,
        _ => PAL_GROUND,
    }
}

fn terrain_palette(y: i32, surface: i32) -> u8 {
    if y == surface {
        PAL_GROUND
    } else if y >= surface - 3 {
        PAL_DIRT
    } else {
        PAL_STONE
    }
}

// ---------------------------------------------------------------------------
// Structures (fixed layout; analytic per-voxel queries)
// ---------------------------------------------------------------------------

const HOUSE1_PAD_Y: i32 = 11;
const HOUSE2_PAD_Y: i32 = 13;
const HOUSE3_PAD_Y: i32 = 9;
const TOWER_PAD_Y: i32 = 10;

const DOOR_SOUTH: u8 = 0;
const DOOR_NORTH: u8 = 1;
const DOOR_EAST: u8 = 2;

struct HouseDef {
    x0: i32,
    x1: i32,
    z0: i32,
    z1: i32,
    pad_y: i32,
    wall_h: i32,
    door_side: u8,
    wall_pal: u8,
}

fn houses() -> [HouseDef; 3] {
    [
        HouseDef {
            x0: 48,
            x1: 71,
            z0: 48,
            z1: 63,
            pad_y: HOUSE1_PAD_Y,
            wall_h: 12,
            door_side: DOOR_SOUTH,
            wall_pal: PAL_BRICK,
        },
        HouseDef {
            x0: 176,
            x1: 199,
            z0: 168,
            z1: 183,
            pad_y: HOUSE2_PAD_Y,
            wall_h: 12,
            door_side: DOOR_NORTH,
            wall_pal: PAL_BRICK,
        },
        HouseDef {
            x0: 80,
            x1: 95,
            z0: 184,
            z1: 199,
            pad_y: HOUSE3_PAD_Y,
            wall_h: 10,
            door_side: DOOR_EAST,
            wall_pal: PAL_WOOD,
        },
    ]
}

/// Door column range (inclusive) along a wall starting at `start`, spanning
/// `len` voxels. Doorways are 4 voxels (1 m) wide, 8 voxels (2 m) tall.
fn door_range(start: i32, len: i32) -> (i32, i32) {
    let centre = start + len / 2;
    (centre - 2, centre + 1)
}

/// Hollow house query. `Some((0, _))` carves door/window gaps.
fn house_voxel(def: &HouseDef, x: i32, y: i32, z: i32) -> Option<(u8, bool)> {
    if x < def.x0 - 2 || x > def.x1 + 2 || z < def.z0 - 2 || z > def.z1 + 2 {
        return None;
    }
    let dy = y - def.pad_y;
    // Roof: full slab with 1-voxel overhang, then a stepped inset slab.
    if dy == def.wall_h + 1
        && (def.x0 - 1..=def.x1 + 1).contains(&x)
        && (def.z0 - 1..=def.z1 + 1).contains(&z)
    {
        return Some((PAL_ROOF, false));
    }
    if dy == def.wall_h + 2
        && (def.x0 + 2..=def.x1 - 2).contains(&x)
        && (def.z0 + 2..=def.z1 - 2).contains(&z)
    {
        return Some((PAL_ROOF, false));
    }
    // Plank interior floor (1 voxel step up from the pad).
    if dy == 1 && (def.x0 + 1..=def.x1 - 1).contains(&x) && (def.z0 + 1..=def.z1 - 1).contains(&z) {
        return Some((PAL_PLANK, false));
    }
    // Porch step outside the doorway.
    let len_x = def.x1 - def.x0 + 1;
    let len_z = def.z1 - def.z0 + 1;
    let (dx0, dx1) = door_range(def.x0, len_x);
    let (dz0, dz1) = door_range(def.z0, len_z);
    let porch = match def.door_side {
        DOOR_SOUTH => dy == 1 && (dx0..=dx1).contains(&x) && (def.z1 + 1..=def.z1 + 2).contains(&z),
        DOOR_NORTH => dy == 1 && (dx0..=dx1).contains(&x) && (def.z0 - 2..=def.z0 - 1).contains(&z),
        _ => dy == 1 && (def.x1 + 1..=def.x1 + 2).contains(&x) && (dz0..=dz1).contains(&z),
    };
    if porch {
        return Some((PAL_PLANK, false));
    }
    // Interior crate stack in the north-west corner.
    if (def.x0 + 2..=def.x0 + 4).contains(&x)
        && (def.z0 + 2..=def.z0 + 4).contains(&z)
        && (2..=5).contains(&dy)
    {
        return Some((PAL_STONE, false));
    }
    // Walls.
    let on_x_wall = z == def.z0 || z == def.z1;
    let on_z_wall = x == def.x0 || x == def.x1;
    if !(on_x_wall || on_z_wall) || !(1..=def.wall_h).contains(&dy) {
        return None;
    }
    // Position along the wall, and whether this is the door wall.
    let (along, wall_len, is_door_wall) = if on_x_wall && !on_z_wall {
        let side = if z == def.z1 { DOOR_SOUTH } else { DOOR_NORTH };
        (x - def.x0, len_x, side == def.door_side)
    } else if on_z_wall && !on_x_wall {
        let side = if x == def.x1 { DOOR_EAST } else { 3 };
        (z - def.z0, len_z, side == def.door_side)
    } else {
        return Some((def.wall_pal, false)); // corners are always solid
    };
    // Doorway gap: 2 m tall.
    let door_centre = wall_len / 2;
    if is_door_wall && (door_centre - 2..=door_centre + 1).contains(&along) && dy <= 8 {
        return Some((0, false));
    }
    // Window band (dy 5..=8): 3-wide gaps every 6 voxels, piers at corners.
    // The first window on the door wall is glazed (no-grapple glass).
    if (5..=8).contains(&dy) && along >= 3 && along <= wall_len - 4 && along % 6 <= 2 {
        if is_door_wall && along / 6 == 1 {
            return Some((PAL_GLASS, true));
        }
        return Some((0, false));
    }
    Some((def.wall_pal, false))
}

// Tower layout (hollow, switchback stairs). See `tower_voxel`.
const TOWER_X0: i32 = 176;
const TOWER_X1: i32 = 195;
const TOWER_Z0: i32 = 64;
const TOWER_Z1: i32 = 83;
const TOWER_WALL_H: i32 = 34;

/// Top-slab dy (relative to the tower pad) of the stair/landing tread under
/// interior column `(x, z)`, or `None` if the column has no tread.
fn tower_tread_dy(x: i32, z: i32) -> Option<i32> {
    // Flight A: east strip (x 191..=194), ascending south -> north.
    if x >= TOWER_X1 - 4 && z >= TOWER_Z0 + 3 {
        let s = (TOWER_Z1 - 1 - z) / 2;
        return Some(2 + 2 * s);
    }
    // North landing across the full interior width.
    if z <= TOWER_Z0 + 2 {
        return Some(17);
    }
    // Flight B: west strip (x 177..=180), ascending north -> south.
    if x <= TOWER_X0 + 4 {
        let s = (z - (TOWER_Z0 + 3)) / 2;
        return Some(18 + 2 * s);
    }
    // Top platform extension eastward along the south strip.
    if z >= TOWER_Z1 - 2 && x <= TOWER_X0 + 12 {
        return Some(33);
    }
    None
}

/// Hollow tower query. `Some((0, _))` carves door/window gaps.
fn tower_voxel(x: i32, y: i32, z: i32) -> Option<(u8, bool)> {
    if !(TOWER_X0..=TOWER_X1).contains(&x) || !(TOWER_Z0..=TOWER_Z1).contains(&z) {
        return None;
    }
    let dy = y - TOWER_PAD_Y;
    let on_wall = x == TOWER_X0 || x == TOWER_X1 || z == TOWER_Z0 || z == TOWER_Z1;
    if on_wall && (1..=TOWER_WALL_H).contains(&dy) {
        // Doorway in the south wall, 2 m tall.
        if z == TOWER_Z1 && (184..=187).contains(&x) && dy <= 8 {
            return Some((0, false));
        }
        // Window bands; one east-wall window is glazed (no-grapple).
        let in_band = (10..=13).contains(&dy) || (20..=23).contains(&dy) || (29..=32).contains(&dy);
        let along = if z == TOWER_Z0 || z == TOWER_Z1 {
            x - TOWER_X0
        } else {
            z - TOWER_Z0
        };
        if in_band && (3..=16).contains(&along) && along % 6 <= 2 {
            if x == TOWER_X1 && (20..=23).contains(&dy) && along / 6 == 2 {
                return Some((PAL_GLASS, true));
            }
            return Some((0, false));
        }
        let pal = if dy <= 16 {
            PAL_STONE
        } else if dy >= TOWER_WALL_H - 1 {
            PAL_METAL
        } else {
            PAL_BRICK
        };
        return Some((pal, false));
    }
    // Interior only below.
    if x <= TOWER_X0 || x >= TOWER_X1 || z <= TOWER_Z0 || z >= TOWER_Z1 {
        return None;
    }
    // Support posts under the north landing corners.
    if (z == TOWER_Z0 + 1 && (x == TOWER_X0 + 1 || x == TOWER_X1 - 1)) && (1..=16).contains(&dy) {
        return Some((PAL_WOOD, false));
    }
    // Stair slabs / landing / top platform (1 voxel thick, wall-attached).
    if tower_tread_dy(x, z) == Some(dy) {
        return Some((PAL_PLANK, false));
    }
    // Glass railing on the top platform (gap at x 184..=185 to step/jump out).
    if (182..=187).contains(&x)
        && z == TOWER_Z1 - 2
        && (34..=36).contains(&dy)
        && !(184..=185).contains(&x)
    {
        return Some((PAL_GLASS, true));
    }
    None
}

// Freestanding glass barrier on the plateau's east side (no-grapple).
const GLASS_WALL_X0: i32 = 152;
const GLASS_WALL_X1: i32 = 167;
const GLASS_WALL_Z0: i32 = 136;
const GLASS_WALL_Z1: i32 = 137;

fn glass_wall_voxel(x: i32, dy: i32, z: i32) -> Option<(u8, bool)> {
    if !(GLASS_WALL_X0..=GLASS_WALL_X1).contains(&x)
        || !(GLASS_WALL_Z0..=GLASS_WALL_Z1).contains(&z)
    {
        return None;
    }
    if x == GLASS_WALL_X0 || x == GLASS_WALL_X1 {
        if (1..=13).contains(&dy) {
            return Some((PAL_METAL, false));
        }
    } else if (1..=12).contains(&dy) {
        return Some((PAL_GLASS, true));
    }
    None
}

// ---------------------------------------------------------------------------
// Boundary walls
// ---------------------------------------------------------------------------

const BOUNDARY_TOP_Y: i32 = 40; // ~10 m above y=0; top 2 rows are no-grapple

fn in_boundary_wall(x: i32, z: i32) -> bool {
    !(2..MAP_WIDTH - 2).contains(&x) || !(2..MAP_DEPTH - 2).contains(&z)
}

// ---------------------------------------------------------------------------
// Scattered cover / trees: hashed per 16x16 voxel cell, pure in (seed, cell)
// ---------------------------------------------------------------------------

const COVER_CELL: i32 = 16;
const COVER_PALETTES: [u8; 4] = [PAL_CONCRETE, PAL_STONE, PAL_METAL, PAL_WOOD];

fn cell_excluded(cx: i32, cz: i32) -> bool {
    // Keep a margin inside the boundary walls.
    let cells_per_side = MAP_WIDTH / COVER_CELL;
    if cx < 1 || cz < 1 || cx >= cells_per_side - 1 || cz >= cells_per_side - 1 {
        return true;
    }
    // Keep the spawn plateau clear of cover/trees.
    let centre_x = cx * COVER_CELL + COVER_CELL / 2;
    let centre_z = cz * COVER_CELL + COVER_CELL / 2;
    let dx = centre_x - PLATEAU_CENTER_X;
    let dz = centre_z - PLATEAU_CENTER_Z;
    if dx * dx + dz * dz < 56 * 56 {
        return true;
    }
    // Keep structure footprints (expanded) clear.
    let cell_x0 = cx * COVER_CELL;
    let cell_x1 = cell_x0 + COVER_CELL - 1;
    let cell_z0 = cz * COVER_CELL;
    let cell_z1 = cell_z0 + COVER_CELL - 1;
    let rects = [
        (48, 48, 71, 63),
        (176, 168, 199, 183),
        (80, 184, 95, 199),
        (TOWER_X0, TOWER_Z0, TOWER_X1, TOWER_Z1),
    ];
    for (rx0, rz0, rx1, rz1) in rects {
        if cell_x0 <= rx1 + 6 && cell_x1 >= rx0 - 6 && cell_z0 <= rz1 + 6 && cell_z1 >= rz0 - 6 {
            return true;
        }
    }
    false
}

/// Small ground-detail voxel (rock / flower / shrub) at `dy` above the
/// surface, rolled per column. Sparse by design; excluded near the spawn
/// plateau and structure pads so gameplay areas stay readable. Caller
/// guarantees dry land (`surface >= WATER_TOP_Y`).
fn detail_voxel(seed: u64, x: i32, z: i32, dy: i32, surface: i32) -> Option<(u8, bool)> {
    if dy > 2 || surface <= WATER_TOP_Y + 1 {
        return None; // beach/shore stays clean sand
    }
    let pdx = x - PLATEAU_CENTER_X;
    let pdz = z - PLATEAU_CENTER_Z;
    if pdx * pdx + pdz * pdz < 52 * 52 {
        return None;
    }
    for zone in flatten_zones() {
        let dx = x - zone.cx;
        let dz = z - zone.cz;
        let r = zone.blend_radius + 2;
        if dx * dx + dz * dz < r * r {
            return None;
        }
    }
    let roll = hash2(seed, 0xDE7A11, x, z) % 1000;
    if roll < 6 {
        // Single-voxel rock.
        if dy == 1 {
            Some((PAL_STONE, false))
        } else {
            None
        }
    } else if roll < 14 {
        // Flower (colour by hash bit).
        if dy == 1 {
            let pal = if hash2(seed, 0xF10A, x, z) & 1 == 0 {
                PAL_FLOWER_RED
            } else {
                PAL_FLOWER_YELLOW
            };
            Some((pal, false))
        } else {
            None
        }
    } else if roll < 24 {
        // Shrub: two stacked leaf voxels.
        Some((PAL_LEAF, false))
    } else {
        None
    }
}

/// Cover/tree voxel at column `(x, z)`, `dy` voxels above the terrain
/// surface. Returns `None` for an empty cell/column. All randomness is
/// drawn from a cell-seeded stream in a fixed order, independent of which
/// voxel in the cell is queried.
fn cover_voxel(seed: u64, x: i32, z: i32, dy: i32) -> Option<(u8, bool)> {
    let cx = x.div_euclid(COVER_CELL);
    let cz = z.div_euclid(COVER_CELL);
    if cell_excluded(cx, cz) {
        return None;
    }
    let lx = x - cx * COVER_CELL;
    let lz = z - cz * COVER_CELL;
    let mut rng = SplitMix64::new(hash2(seed, 0xC0FFEE, cx, cz));
    if rng.next_below(100) >= 40 {
        return None; // ~40% of cells carry something
    }
    let variant = rng.next_below(100) as i32;
    if variant >= 84 {
        // Tree: taller trunk + layered boxy canopy, offset within the
        // cell (canopy is clipped at cell borders by the per-cell query,
        // as before — reads as stylised flat-sided voxel trees).
        let tx = 3 + rng.next_below(10) as i32;
        let tz = 3 + rng.next_below(10) as i32;
        let trunk_h = 14 + rng.next_below(6) as i32;
        if lx == tx && lz == tz && (1..=trunk_h).contains(&dy) {
            return Some((PAL_WOOD, false));
        }
        let layer = dy - trunk_h;
        if (1..=5).contains(&layer) {
            let radius = [4, 4, 3, 3, 2][(layer - 1) as usize];
            let adx = (lx - tx).abs();
            let adz = (lz - tz).abs();
            let corner_cut = adx == radius && adz == radius;
            if adx <= radius && adz <= radius && !corner_cut {
                return Some((PAL_LEAF, false));
            }
        }
        return None;
    }
    if variant < 45 {
        // Thin wall segment (1.25..=2 m tall).
        let along_x = rng.next_below(2) == 0;
        let len = 10 + rng.next_below(5) as i32;
        let max_off = COVER_CELL - len;
        let off_along = max_off / 2 + (rng.next_below(2) as i32).min(max_off - max_off / 2);
        let off_perp = 6 + rng.next_below(3) as i32;
        let height = 5 + rng.next_below(4) as i32;
        let pal = COVER_PALETTES[rng.next_below(4) as usize];
        let inside = if along_x {
            (off_along..off_along + len).contains(&lx) && (off_perp..off_perp + 2).contains(&lz)
        } else {
            (off_perp..off_perp + 2).contains(&lx) && (off_along..off_along + len).contains(&lz)
        };
        if inside && dy <= height {
            return Some((pal, false));
        }
        return None;
    }
    if variant < 80 {
        // Block, sometimes with a smaller stacked block (stepped cover).
        let w = 6 + rng.next_below(5) as i32;
        let d = 6 + rng.next_below(5) as i32;
        let ox = rng.next_below((COVER_CELL - w + 1) as u32) as i32;
        let oz = rng.next_below((COVER_CELL - d + 1) as u32) as i32;
        let height = 4 + rng.next_below(3) as i32;
        let pal = COVER_PALETTES[rng.next_below(4) as usize];
        let stacked = rng.next_below(4) == 0;
        let pal2 = COVER_PALETTES[rng.next_below(4) as usize];
        let in_main = (ox..ox + w).contains(&lx) && (oz..oz + d).contains(&lz);
        let in_stack =
            stacked && (ox + 2..ox + w - 2).contains(&lx) && (oz + 2..oz + d - 2).contains(&lz);
        if in_stack && dy <= height + 4 {
            return Some((pal2, false));
        }
        if in_main && dy <= height {
            return Some((pal, false));
        }
        return None;
    }
    // Tall pillar (3..=4 m): mantle/grapple verticality.
    let ox = rng.next_below(13) as i32;
    let oz = rng.next_below(13) as i32;
    let height = 12 + rng.next_below(5) as i32;
    let pal = COVER_PALETTES[rng.next_below(4) as usize];
    if (ox..ox + 4).contains(&lx) && (oz..oz + 4).contains(&lz) && dy <= height {
        return Some((pal, false));
    }
    None
}

// ---------------------------------------------------------------------------
// Whole-map / chunk generation
// ---------------------------------------------------------------------------

/// Pure per-voxel query: `(palette, no_grapple)` for one voxel of the test
/// map. Outside the map bounds this is `(0, false)`. Both
/// [`generate_test_map`] and [`fill_chunk`] are built on this function,
/// which is what makes chunk-streamed generation equal whole-map
/// generation.
pub fn voxel_at(seed: u64, x: i32, y: i32, z: i32) -> (u8, bool) {
    if !(0..MAP_WIDTH).contains(&x)
        || !(0..MAP_DEPTH).contains(&z)
        || !(0..MAP_HEIGHT).contains(&y)
    {
        return (0, false);
    }
    let surface = surface_y(seed, x, z);
    if y <= surface {
        if y == surface {
            return (terrain_top_palette(seed, x, z, surface), false);
        }
        return (terrain_palette(y, surface), false);
    }
    // Flooded columns: water fill from the lakebed up to WATER_TOP_Y.
    // (Solid for collision purposes via palette != 0; wading depth here
    // is at most ~7 voxels = 1.75 m in carved beds.)
    if surface < WATER_TOP_Y && y <= WATER_TOP_Y {
        return (PAL_WATER, false);
    }
    let dy = y - surface;
    if in_boundary_wall(x, z) {
        if y <= BOUNDARY_TOP_Y {
            let pal = if y == BOUNDARY_TOP_Y {
                PAL_METAL
            } else {
                PAL_CONCRETE
            };
            return (pal, y >= BOUNDARY_TOP_Y - 1);
        }
        return (0, false);
    }
    if let Some(v) = tower_voxel(x, y, z) {
        return v;
    }
    for def in houses() {
        if let Some(v) = house_voxel(&def, x, y, z) {
            return v;
        }
    }
    if let Some(v) = glass_wall_voxel(x, dy, z) {
        return v;
    }
    // Cover/detail only on dry land (never sprouting through water).
    // dy<=26 leaves room for full tree canopies (trunk<=19 + 5 layers).
    if surface >= WATER_TOP_Y && dy <= 26 {
        if let Some(v) = cover_voxel(seed, x, z, dy) {
            return v;
        }
        if let Some(v) = detail_voxel(seed, x, z, dy, surface) {
            return v;
        }
    }
    (0, false)
}

/// Generate the whole deterministic test map (256 x 48 x 256 voxels).
pub fn generate_test_map(seed: u64) -> VoxelGrid {
    let mut grid = VoxelGrid::empty(MAP_DIMS);
    for z in 0..MAP_DEPTH {
        for y in 0..MAP_HEIGHT {
            for x in 0..MAP_WIDTH {
                let (pal, no_grapple) = voxel_at(seed, x, y, z);
                let v = IVec3::new(x, y, z);
                grid.set(v, pal);
                grid.set_no_grapple(v, no_grapple);
            }
        }
    }
    grid
}

/// Large 400 m variant: the base 64 m map upscaled 6.25x in X/Z
/// (1600 x 48 x 1600 voxels at 0.25 m; Y unscaled so heights, doorways
/// and stair rises keep their gameplay size). Each large voxel samples
/// the base voxel at `(x * 256 / 1600, y, z * 256 / 1600)`, so terrain
/// features (plateau, lakes, river, structures) land proportionally
/// across the full map. Deterministic; chunk streaming of the base map
/// is NOT equivalent here (this is a whole-map transform, dev-mode).
pub const LARGE_MAP_DIMS: IVec3 = IVec3::new(1600, MAP_HEIGHT, 1600);

pub fn generate_large_map(seed: u64) -> VoxelGrid {
    use crate::world::WorldQuery as _;
    let base = generate_test_map(seed);
    let mut grid = VoxelGrid::empty(LARGE_MAP_DIMS);
    for z in 0..LARGE_MAP_DIMS.z {
        let bz = z * MAP_DEPTH / LARGE_MAP_DIMS.z;
        for y in 0..LARGE_MAP_DIMS.y {
            for x in 0..LARGE_MAP_DIMS.x {
                let bx = x * MAP_WIDTH / LARGE_MAP_DIMS.x;
                let bv = IVec3::new(bx, y, bz);
                let lv = IVec3::new(x, y, z);
                grid.set(lv, base.get(bv));
                grid.set_no_grapple(lv, base.is_no_grapple(bv));
            }
        }
    }
    grid
}

/// Fill one [`MAP_CHUNK_SIZE`]-wide chunk column (`chunk_x`, `chunk_z`) of
/// `grid` from `seed`. Every voxel in the slice (clipped to `grid` bounds)
/// is overwritten, including clearing to empty, so filling every chunk
/// reproduces [`generate_test_map`] exactly. Out-of-range chunk
/// coordinates are a no-op for the parts outside the grid.
pub fn fill_chunk(grid: &mut VoxelGrid, chunk_x: i32, chunk_z: i32, seed: u64) {
    let xs = (i64::from(chunk_x) * i64::from(MAP_CHUNK_SIZE)).clamp(0, i64::from(grid.dims.x));
    let xe =
        ((i64::from(chunk_x) + 1) * i64::from(MAP_CHUNK_SIZE)).clamp(0, i64::from(grid.dims.x));
    let zs = (i64::from(chunk_z) * i64::from(MAP_CHUNK_SIZE)).clamp(0, i64::from(grid.dims.z));
    let ze =
        ((i64::from(chunk_z) + 1) * i64::from(MAP_CHUNK_SIZE)).clamp(0, i64::from(grid.dims.z));
    for z in zs as i32..ze as i32 {
        for y in 0..grid.dims.y {
            for x in xs as i32..xe as i32 {
                let (pal, no_grapple) = voxel_at(seed, x, y, z);
                let v = IVec3::new(x, y, z);
                grid.set(v, pal);
                grid.set_no_grapple(v, no_grapple);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Spawn points
// ---------------------------------------------------------------------------

/// Spawn candidates are drawn from this disc (voxels) around the plateau
/// centre; the systematic fallback searches wider.
const SPAWN_RADIUS: i32 = 36;

/// Feet voxel Y for a valid spawn column, or `None`. Valid = solid ground
/// directly below, and at least 8 voxels (2 m) of non-solid above the feet
/// (a 1.8 m capsule plus margin).
fn valid_spawn_feet_y(seed: u64, vx: i32, vz: i32) -> Option<i32> {
    if vx < 2 || vz < 2 || vx >= MAP_WIDTH - 2 || vz >= MAP_DEPTH - 2 {
        return None;
    }
    let mut top: Option<i32> = None;
    for y in (0..MAP_HEIGHT).rev() {
        if voxel_at(seed, vx, y, vz).0 != 0 {
            top = Some(y);
            break;
        }
    }
    let feet = top? + 1;
    if feet + 8 > MAP_HEIGHT {
        return None;
    }
    for dy in 0..8 {
        if voxel_at(seed, vx, feet + dy, vz).0 != 0 {
            return None;
        }
    }
    Some(feet)
}

fn voxel_to_world(vx: i32, feet_y: i32, vz: i32) -> Vec3 {
    Vec3::new(
        (vx as f32 + 0.5) * VOXEL_SIZE,
        feet_y as f32 * VOXEL_SIZE,
        (vz as f32 + 0.5) * VOXEL_SIZE,
    )
}

/// Deterministic spread spawn points in world metres: `count` points on the
/// flattened spawn plateau (falling back to the wider terrain surface),
/// each directly above solid ground with >= 8 voxels of headroom, inside
/// the boundary walls. The first `n` points do not depend on `count`.
pub fn spawn_points(seed: u64, count: usize) -> Vec<Vec3> {
    if count == 0 {
        return Vec::new();
    }
    let mut rng = SplitMix64::new(seed ^ 0x5350_4157_4E31 ^ 0x9E37_79B9_7F4A_7C15);
    // Accepted spawns as voxel coords (x, feet_y, z).
    let mut accepted: Vec<(i32, i32, i32)> = Vec::with_capacity(count);
    let mut first_valid: Option<(i32, i32, i32)> = None;

    let spawn_at = |vx: i32, vz: i32, accepted: &[(i32, i32, i32)], min_sep: i32| -> Option<i32> {
        let sep2 = i64::from(min_sep) * i64::from(min_sep);
        for &(ax, _, az) in accepted {
            let dx = i64::from(vx - ax);
            let dz = i64::from(vz - az);
            if dx * dx + dz * dz < sep2 {
                return None;
            }
        }
        valid_spawn_feet_y(seed, vx, vz)
    };

    for _ in 0..count {
        let mut placed: Option<(i32, i32, i32)> = None;
        // Seeded rejection sampling on the plateau disc, separation relaxed
        // in tiers so dense requests (up to the 20-player cap) still fill.
        for attempt in 0..768 {
            let min_sep = if attempt < 192 {
                32
            } else if attempt < 448 {
                20
            } else {
                10
            };
            let dx = rng.next_below((2 * SPAWN_RADIUS + 1) as u32) as i32 - SPAWN_RADIUS;
            let dz = rng.next_below((2 * SPAWN_RADIUS + 1) as u32) as i32 - SPAWN_RADIUS;
            if dx * dx + dz * dz > SPAWN_RADIUS * SPAWN_RADIUS {
                continue;
            }
            let (vx, vz) = (PLATEAU_CENTER_X + dx, PLATEAU_CENTER_Z + dz);
            match spawn_at(vx, vz, &accepted, min_sep) {
                Some(feet) => {
                    placed = Some((vx, feet, vz));
                    break;
                }
                None => {
                    if first_valid.is_none()
                        && let Some(feet) = valid_spawn_feet_y(seed, vx, vz)
                    {
                        first_valid = Some((vx, feet, vz));
                    }
                }
            }
        }
        // Systematic fallback: scan the plateau, then the whole interior.
        if placed.is_none() {
            'outer: for min_sep in [16, 8, 4] {
                for vz in (PLATEAU_CENTER_Z - 60..=PLATEAU_CENTER_Z + 60).step_by(2) {
                    for vx in (PLATEAU_CENTER_X - 60..=PLATEAU_CENTER_X + 60).step_by(2) {
                        let dx = vx - PLATEAU_CENTER_X;
                        let dz = vz - PLATEAU_CENTER_Z;
                        if dx * dx + dz * dz > 60 * 60 {
                            continue;
                        }
                        if let Some(feet) = spawn_at(vx, vz, &accepted, min_sep) {
                            placed = Some((vx, feet, vz));
                            break 'outer;
                        }
                    }
                }
                for vz in (4..MAP_DEPTH - 4).step_by(4) {
                    for vx in (4..MAP_WIDTH - 4).step_by(4) {
                        if let Some(feet) = spawn_at(vx, vz, &accepted, min_sep) {
                            placed = Some((vx, feet, vz));
                            break 'outer;
                        }
                    }
                }
            }
        }
        let spot = placed
            .or(first_valid)
            .expect("test map always has valid spawn columns");
        accepted.push(spot);
    }
    accepted
        .iter()
        .map(|&(vx, feet, vz)| voxel_to_world(vx, feet, vz))
        .collect()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::world::WorldQuery;

    const SEED_A: u64 = 0x1234_5678_9ABC_DEF0;
    const SEED_B: u64 = 0xDEAD_BEEF_CAFE_F00D;

    fn grid_hash(grid: &VoxelGrid) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |b: u64| {
            h ^= b;
            h = h.wrapping_mul(0x0000_0100_0000_01B3);
        };
        for &v in &grid.voxels {
            mix(u64::from(v));
        }
        for &ng in &grid.no_grapple {
            mix(if ng { 1 } else { 0 });
        }
        h
    }

    fn palette_counts(grid: &VoxelGrid) -> [usize; 256] {
        let mut counts = [0usize; 256];
        for &v in &grid.voxels {
            counts[v as usize] += 1;
        }
        counts
    }

    #[test]
    fn palette_ids_are_stable_and_valid() {
        let ids = [
            PAL_GROUND,
            PAL_DIRT,
            PAL_STONE,
            PAL_WOOD,
            PAL_PLANK,
            PAL_LEAF,
            PAL_GLASS,
            PAL_METAL,
            PAL_BRICK,
            PAL_ROOF,
            PAL_CONCRETE,
            PAL_SAND,
            PAL_WATER,
            PAL_FLOWER_RED,
            PAL_FLOWER_YELLOW,
            PAL_SNOW,
        ];
        for (i, &id) in ids.iter().enumerate() {
            assert!(id != 0, "palette id must be non-zero (0 is empty)");
            assert!(!ids[..i].contains(&id), "palette id {id} duplicated");
        }
        assert_eq!(PALETTE_NAMES[0], "empty");
        assert_eq!(palette_name(PAL_GLASS), "glass");
        assert_eq!(palette_name(200), "unknown");
        assert_eq!(PALETTE_NAMES.len(), usize::from(PAL_SNOW) + 1);
    }

    #[test]
    fn heightfield_is_pure_plateau_flat_and_sloped_gently() {
        // Pure: repeated calls agree.
        for &(x, z) in &[(0, 0), (31, 32), (128, 128), (255, 255), (17, 200)] {
            assert_eq!(surface_y(SEED_A, x, z), surface_y(SEED_A, x, z));
        }
        // Plateau core is exactly flat at PLATEAU_Y for any seed.
        for seed in [SEED_A, SEED_B, 0, u64::MAX] {
            for dz in -30..=30 {
                for dx in -30..=30 {
                    assert_eq!(
                        surface_y(seed, PLATEAU_CENTER_X + dx, PLATEAU_CENTER_Z + dz),
                        PLATEAU_Y
                    );
                }
            }
        }
        // Consecutive columns never jump more than a few voxels.
        let mut max_step = 0;
        for z in (8..MAP_DEPTH - 8).step_by(7) {
            for x in 8..MAP_WIDTH - 9 {
                let step = (surface_y(SEED_A, x + 1, z) - surface_y(SEED_A, x, z)).abs();
                max_step = max_step.max(step);
            }
        }
        assert!(max_step <= 4, "heightfield step {max_step} too steep");
    }

    #[test]
    fn same_seed_identical_different_seed_differs() {
        let a1 = generate_test_map(SEED_A);
        let a2 = generate_test_map(SEED_A);
        assert_eq!(a1.dims, MAP_DIMS);
        assert_eq!(a1.voxels, a2.voxels);
        assert_eq!(a1.no_grapple, a2.no_grapple);
        assert_eq!(grid_hash(&a1), grid_hash(&a2));
        // Spot voxels.
        assert_eq!(a1.get(IVec3::new(128, PLATEAU_Y, 128)), PAL_GROUND);
        assert_eq!(a1.get(IVec3::new(128, PLATEAU_Y + 1, 128)), 0);
        assert_eq!(a1.get(IVec3::new(0, 20, 128)), PAL_CONCRETE);

        let b = generate_test_map(SEED_B);
        assert_ne!(a1.voxels, b.voxels);
        assert_ne!(grid_hash(&a1), grid_hash(&b));
        // Heights differ somewhere.
        assert!(
            (0..MAP_WIDTH).step_by(13).any(|x| {
                (0..MAP_DEPTH)
                    .step_by(17)
                    .any(|z| surface_y(SEED_A, x, z) != surface_y(SEED_B, x, z))
            }),
            "different seeds must produce different heightfields"
        );
    }

    #[test]
    fn fill_chunk_matches_generate_test_map() {
        let whole = generate_test_map(SEED_A);
        let mut streamed = VoxelGrid::empty(MAP_DIMS);
        for cz in 0..MAP_DEPTH / MAP_CHUNK_SIZE {
            for cx in 0..MAP_WIDTH / MAP_CHUNK_SIZE {
                fill_chunk(&mut streamed, cx, cz, SEED_A);
            }
        }
        assert_eq!(streamed.voxels, whole.voxels);
        assert_eq!(streamed.no_grapple, whole.no_grapple);

        // Dirty-slice refill: pre-fill one chunk with garbage, refill it,
        // and compare just that region against the whole-map grid.
        let mut dirty = VoxelGrid::empty(MAP_DIMS);
        for v in dirty.voxels.iter_mut() {
            *v = 99;
        }
        for v in dirty.no_grapple.iter_mut() {
            *v = true;
        }
        fill_chunk(&mut dirty, 3, 5, SEED_A);
        for z in 5 * MAP_CHUNK_SIZE..6 * MAP_CHUNK_SIZE {
            for y in 0..MAP_HEIGHT {
                for x in 3 * MAP_CHUNK_SIZE..4 * MAP_CHUNK_SIZE {
                    let v = IVec3::new(x, y, z);
                    assert_eq!(dirty.get(v), whole.get(v), "chunk voxel {v:?} mismatch");
                    assert_eq!(
                        dirty.is_no_grapple(v),
                        whole.is_no_grapple(v),
                        "chunk no_grapple {v:?} mismatch"
                    );
                }
            }
        }
        // Out-of-range chunks are clipped no-ops (no panic, no writes).
        let before = grid_hash(&dirty);
        fill_chunk(&mut dirty, 1000, -5, SEED_A);
        fill_chunk(&mut dirty, -1, 0, SEED_A);
        assert_eq!(grid_hash(&dirty), before);
    }

    #[test]
    fn lakes_river_water_sand_present() {
        // Lake centres are carved to the bed and flooded to WATER_TOP_Y.
        for &(cx, cz, _r) in &LAKES {
            assert!(
                surface_y(SEED_A, cx, cz) <= WATER_BED_Y + 1,
                "lake bed at {cx},{cz}"
            );
            assert_eq!(
                voxel_at(SEED_A, cx, WATER_TOP_Y, cz).0,
                PAL_WATER,
                "water fill at lake centre"
            );
            assert_eq!(
                voxel_at(SEED_A, cx, surface_y(SEED_A, cx, cz), cz).0,
                PAL_SAND,
                "sandy lakebed"
            );
        }
        // River stretch (x=32) is carved below the water line.
        assert!(surface_y(SEED_A, 32, river_centre_z(32)) < WATER_TOP_Y);
        // Whole-map counts: water and sand are substantial, not sprinkles.
        let grid = generate_test_map(SEED_A);
        let water = grid.voxels.iter().filter(|&&v| v == PAL_WATER).count();
        let sand = grid.voxels.iter().filter(|&&v| v == PAL_SAND).count();
        assert!(water > 5000, "water voxels {water}");
        assert!(sand > 1000, "sand voxels {sand}");
        // No water inside the spawn plateau flat zone.
        assert_eq!(
            surface_y(SEED_A, PLATEAU_CENTER_X, PLATEAU_CENTER_Z),
            PLATEAU_Y
        );
    }

    #[test]
    fn large_map_is_400m_upscaled_base() {
        let base = generate_test_map(SEED_A);
        let large = generate_large_map(SEED_A);
        assert_eq!(large.dims, LARGE_MAP_DIMS);
        assert_eq!(LARGE_MAP_DIMS.x as f32 * VOXEL_SIZE, 400.0);
        // Spot-check scaled sampling: large (800, PLATEAU_Y, 800) maps to
        // base (128, PLATEAU_Y, 128) — the plateau surface ground voxel.
        assert_eq!(large.get(IVec3::new(800, PLATEAU_Y, 800)), PAL_GROUND);
        assert_eq!(
            large.get(IVec3::new(800, PLATEAU_Y, 800)),
            base.get(IVec3::new(128, PLATEAU_Y, 128))
        );
        // A scaled boundary voxel samples the base boundary wall.
        assert_eq!(
            large.get(IVec3::new(0, 20, 800)),
            base.get(IVec3::new(0, 20, 128))
        );
        // Water survives upscaling (lake centre region).
        let lake_x = 44 * 1600 / 256;
        assert_eq!(
            large.get(IVec3::new(lake_x, WATER_TOP_Y, 196 * 1600 / 256)),
            PAL_WATER
        );
    }

    #[test]
    fn trees_and_ground_detail_present() {
        let grid = generate_test_map(SEED_A);
        let count = |pal: u8| grid.voxels.iter().filter(|&&v| v == pal).count();
        // Enlarged tree canopies + shrubs.
        assert!(count(PAL_LEAF) > 3000, "leaf voxels {}", count(PAL_LEAF));
        // Rocks reuse stone above ground; flowers are the sparse tell.
        assert!(
            count(PAL_FLOWER_RED) > 50,
            "red flowers {}",
            count(PAL_FLOWER_RED)
        );
        assert!(
            count(PAL_FLOWER_YELLOW) > 50,
            "yellow flowers {}",
            count(PAL_FLOWER_YELLOW)
        );
        // Sand/water ids got palette names.
        assert_eq!(palette_name(PAL_WATER), "water");
        assert_eq!(palette_name(PAL_SAND), "sand");
    }

    #[test]
    fn structures_boundary_and_glass_present() {
        let grid = generate_test_map(SEED_A);
        let at = |x: i32, y: i32, z: i32| grid.get(IVec3::new(x, y, z));
        let ng = |x: i32, y: i32, z: i32| grid.is_no_grapple(IVec3::new(x, y, z));

        // Boundary walls on all four sides, metal no-grapple cap on top.
        assert_eq!(at(0, 20, 128), PAL_CONCRETE);
        assert_eq!(at(255, 20, 128), PAL_CONCRETE);
        assert_eq!(at(128, 20, 0), PAL_CONCRETE);
        assert_eq!(at(128, 20, 255), PAL_CONCRETE);
        assert_eq!(at(0, BOUNDARY_TOP_Y, 128), PAL_METAL);
        assert!(ng(0, BOUNDARY_TOP_Y, 128));

        // House 1: wall, doorway gap, open window, glazed window, roof, floor.
        assert_eq!(at(48, HOUSE1_PAD_Y + 4, 55), PAL_BRICK);
        assert_eq!(
            at(60, HOUSE1_PAD_Y + 4, 63),
            0,
            "house1 doorway must be open"
        );
        assert_eq!(
            at(48, HOUSE1_PAD_Y + 6, 54),
            0,
            "house1 window must be open"
        );
        assert_eq!(
            at(55, HOUSE1_PAD_Y + 6, 63),
            PAL_GLASS,
            "house1 glazed window"
        );
        assert!(ng(55, HOUSE1_PAD_Y + 6, 63));
        assert_eq!(at(47, HOUSE1_PAD_Y + 13, 56), PAL_ROOF);
        assert_eq!(at(60, HOUSE1_PAD_Y + 1, 55), PAL_PLANK);

        // Tower: wall, doorway gap, window gap, glazed window, stair tread
        // with headroom, top platform, no-grapple railing.
        assert_eq!(at(TOWER_X0, TOWER_PAD_Y + 4, 73), PAL_STONE);
        assert_eq!(
            at(185, TOWER_PAD_Y + 4, TOWER_Z1),
            0,
            "tower doorway must be open"
        );
        assert_eq!(
            at(TOWER_X0, TOWER_PAD_Y + 11, 70),
            0,
            "tower window must be open"
        );
        assert_eq!(
            at(TOWER_X1, TOWER_PAD_Y + 21, 76),
            PAL_GLASS,
            "tower glazed window"
        );
        assert!(ng(TOWER_X1, TOWER_PAD_Y + 21, 76));
        assert_eq!(at(192, TOWER_PAD_Y + 2, 81), PAL_PLANK, "tower first tread");
        assert_eq!(at(192, TOWER_PAD_Y + 3, 81), 0, "headroom above tread");
        assert_eq!(
            at(185, TOWER_PAD_Y + 33, 82),
            PAL_PLANK,
            "tower top platform"
        );
        assert_eq!(at(182, TOWER_PAD_Y + 34, 81), PAL_GLASS, "tower railing");
        assert!(ng(182, TOWER_PAD_Y + 34, 81));
        assert_eq!(at(184, TOWER_PAD_Y + 34, 81), 0, "railing gap");

        // Freestanding glass barrier on the plateau.
        assert_eq!(at(160, PLATEAU_Y + 6, 136), PAL_GLASS);
        assert!(ng(160, PLATEAU_Y + 6, 136));
        assert_eq!(at(152, PLATEAU_Y + 6, 136), PAL_METAL);

        // Every palette id is exercised by the generated map.
        let counts = palette_counts(&grid);
        for &id in &[
            PAL_GROUND,
            PAL_DIRT,
            PAL_STONE,
            PAL_WOOD,
            PAL_PLANK,
            PAL_LEAF,
            PAL_GLASS,
            PAL_METAL,
            PAL_BRICK,
            PAL_ROOF,
            PAL_CONCRETE,
        ] {
            assert!(counts[id as usize] > 0, "palette {id} unused in test map");
        }
        assert!(
            grid.no_grapple.iter().any(|&v| v),
            "expected no-grapple voxels"
        );
    }

    #[test]
    fn spawn_points_are_valid_and_deterministic() {
        assert!(spawn_points(SEED_A, 0).is_empty());
        for &seed in &[SEED_A, SEED_B] {
            let grid = generate_test_map(seed);
            let points = spawn_points(seed, 20);
            assert_eq!(points.len(), 20);
            assert_eq!(
                points,
                spawn_points(seed, 20),
                "spawns must be deterministic"
            );
            for &p in &points {
                let v = VoxelGrid::world_to_voxel(p);
                assert!(
                    v.x >= 2 && v.x < MAP_WIDTH - 2 && v.z >= 2 && v.z < MAP_DEPTH - 2,
                    "spawn {p:?} voxel {v:?} outside interior bounds"
                );
                // Solid ground directly below the feet voxel.
                assert_ne!(
                    grid.get(IVec3::new(v.x, v.y - 1, v.z)),
                    0,
                    "spawn {p:?} has no solid below"
                );
                // At least 8 voxels (2 m) of non-solid above the feet.
                for dy in 0..8 {
                    assert_eq!(
                        grid.get(IVec3::new(v.x, v.y + dy, v.z)),
                        0,
                        "spawn {p:?} blocked {dy} voxels above feet"
                    );
                }
                assert!(p.y >= 1.0 && p.y < MAP_HEIGHT as f32 * VOXEL_SIZE);
            }
            // Spread out: no two spawns on top of each other.
            for i in 0..points.len() {
                for j in i + 1..points.len() {
                    let d = (points[i] - points[j]).length();
                    assert!(d > 1.0, "spawns {i} and {j} too close ({d} m)");
                }
            }
            // Prefix stability: asking for fewer points keeps the first ones.
            let five = spawn_points(seed, 5);
            assert_eq!(&points[..5], &five[..]);
        }
        assert_ne!(spawn_points(SEED_A, 5), spawn_points(SEED_B, 5));
    }
}
