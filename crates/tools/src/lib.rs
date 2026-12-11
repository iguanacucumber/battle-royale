//! Test/debug helpers: fake lag queue, bot harness support, .vox import.
//! Owned by the tools subagent; skeleton provides the fake-lag core used by
//! server/client debug overlays.
//!
//! Everything here is deterministic: fake lag uses a seeded LCG (never
//! wall-clock / OS RNG) and replay digests hash quantized sim states, so a
//! netcode or movement regression shows up as a digest change in CI.

use std::collections::VecDeque;
use std::fmt;

use glam::{IVec3, Vec3};
use shared::{Config, PlayerInput, PlayerState, VoxelGrid};

/// Headless map benchmark (`mapbench` CLI): dims / exposed faces /
/// draw-call estimate / BRMP size for the fixed, procedural and active
/// maps, via shared pub APIs only.
pub mod mapbench;
/// Map validation (`validate_map`, dump reader/writer, `mapcheck` CLI).
/// See `docs/MAP.md`.
pub mod mapcheck;

// ---------------------------------------------------------------------------
// Fake lag (jitter + loss extension of the skeleton LagQueue)
// ---------------------------------------------------------------------------

/// Deterministic tick-based fake-lag queue wrapped around a transport.
/// Delay/jitter/loss come from Config (data), never wall-clock in sim logic:
/// callers advance with explicit tick numbers.
///
/// `new(delay)` keeps the original behaviour exactly (no jitter, no loss).
/// `with_jitter_loss` adds per-packet effects driven by a seeded LCG, so the
/// same seed always produces the same release ticks / drop pattern.
#[derive(Debug, Clone)]
pub struct LagQueue<T> {
    pub delay_ticks: u32,
    /// Extra release offset range in ticks: actual offset is drawn uniformly
    /// from `[-jitter_ticks, +jitter_ticks]`. 0 = fixed delay.
    pub jitter_ticks: u32,
    /// Drop probability in percent, clamped to `0.0..=100.0` on construction
    /// (non-finite values become 0).
    pub loss_pct: f32,
    /// Number of packets dropped by the loss roll since construction.
    pub dropped_count: u64,
    pub queue: VecDeque<(u64, T)>,
    rng_state: u64,
}

impl<T> LagQueue<T> {
    pub fn new(delay_ticks: u32) -> Self {
        Self {
            delay_ticks,
            jitter_ticks: 0,
            loss_pct: 0.0,
            dropped_count: 0,
            queue: VecDeque::new(),
            rng_state: 0,
        }
    }

    /// Queue with jitter and loss. `seed` fully determines every draw:
    /// two queues built with the same arguments behave identically.
    pub fn with_jitter_loss(delay_ticks: u32, jitter_ticks: u32, loss_pct: f32, seed: u64) -> Self {
        Self {
            delay_ticks,
            jitter_ticks,
            loss_pct: sanitize_loss_pct(loss_pct),
            dropped_count: 0,
            queue: VecDeque::new(),
            rng_state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    /// Next LCG draw (Knuth MMIX constants). Deterministic, not secure.
    fn next_rand(&mut self) -> u64 {
        self.rng_state = self
            .rng_state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        // High bits of an LCG state are far better distributed than low bits.
        self.rng_state >> 33
    }

    /// Push applying the loss roll first, then the jitter roll.
    /// Returns `true` if the packet was DROPPED (and not queued).
    pub fn push_with_effects(&mut self, now_tick: u64, packet: T) -> bool {
        if self.loss_pct > 0.0 {
            // Roll in basis points: 0..10000 vs loss_pct * 100.
            let roll = (self.next_rand() % 10_000) as f32;
            if roll < self.loss_pct * 100.0 {
                self.dropped_count += 1;
                return true;
            }
        }
        let mut offset: i128 = self.delay_ticks as i128;
        if self.jitter_ticks > 0 {
            let span = (2 * self.jitter_ticks as u64) + 1;
            let draw = (self.next_rand() % span) as i128;
            offset += draw - self.jitter_ticks as i128;
        }
        let release = (now_tick as i128 + offset).max(0) as u64;
        self.queue.push_back((release, packet));
        false
    }

    pub fn push(&mut self, now_tick: u64, packet: T) {
        let _ = self.push_with_effects(now_tick, packet);
    }
    /// Pop a packet whose release tick has arrived, if any.
    /// Unchanged from the skeleton: only the front of the queue is examined,
    /// so with jitter an early-releasing later packet waits for the front.
    pub fn poll(&mut self, now_tick: u64) -> Option<T> {
        if self
            .queue
            .front()
            .map(|(t, _)| *t <= now_tick)
            .unwrap_or(false)
        {
            self.queue.pop_front().map(|(_, p)| p)
        } else {
            None
        }
    }
    pub fn len(&self) -> usize {
        self.queue.len()
    }
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }
}

fn sanitize_loss_pct(loss_pct: f32) -> f32 {
    if loss_pct.is_finite() {
        loss_pct.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// MagicaVoxel .vox import
// ---------------------------------------------------------------------------
//
// File format (ephtracy's MagicaVoxel-file-format-vox.txt, 2016):
//   header: 'VOX ' + version u32 LE
//   chunk:  id[4] + content_len u32 LE + children_len u32 LE + content + children
//   MAIN (root) children: PACK?, then SIZE/XYZI model pairs, then RGBA?
//   SIZE: 3 x i32 LE  (size x, size y, size z)  -- z is the up axis in .vox
//   XYZI: num_voxels u32 LE, then per voxel 4 bytes (x, y, z, colorIndex)
//   RGBA: 256 x (R,G,B,A). Palette index 0 is unused: file entry i (0..=254)
//         maps to palette index i+1 (1..=255); file entry 255 is padding.
//         XYZI colorIndex is the palette index (1..=255). A voxel whose
//         colorIndex is 0 would map to grid palette 0 (= empty here), so it
//         is stored verbatim and is indistinguishable from empty in the grid;
//         real MagicaVoxel exports use indices 1..=255.
//
// Coordinate mapping (.vox -> shared VoxelGrid, y-up):
//   grid.x = vox.x
//   grid.y = vox.z                       (vox z is up -> grid y is up)
//   grid.z = (size_y - 1) - vox.y        (flip: .vox y runs "north"/away,
//                                         grid z runs toward the viewer in a
//                                         right-handed y-up frame; flipping y
//                                         keeps the model unmirrored overall)
// Grid dims are therefore (size_x, size_z, size_y).

/// Maximum chunk nesting depth the recursive chunk walker descends.
/// Real .vox files nest ~2 deep (MAIN > SIZE/XYZI/RGBA); the bound
/// keeps a crafted deeply-nested file from overflowing the stack.
pub const MAX_VOXEL_CHUNK_DEPTH: u32 = 32;

/// Typed .vox parse errors. Never panics on malformed input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoxError {
    /// File does not start with `VOX ` (or is shorter than the 8-byte header).
    BadMagic,
    /// A read ran past the end of the buffer / enclosing chunk.
    Truncated { offset: usize, needed: usize },
    /// Chunk content+children lengths exceed the enclosing region.
    BadChunkLen { id: String, offset: usize },
    /// Chunk nesting deeper than [`MAX_VOXEL_CHUNK_DEPTH`].
    TooDeep,
    /// No SIZE chunk found before any XYZI (a model needs its size first).
    MissingSize,
    /// No XYZI chunk found.
    MissingXyzi,
    /// SIZE chunk content was not exactly 12 bytes.
    BadSizeLen { len: u32 },
    /// SIZE dimensions were <= 0.
    InvalidSize { size: IVec3 },
    /// XYZI content length did not match `4 + 4 * num_voxels`.
    BadXyziLen { len: u32, num_voxels: u32 },
    /// RGBA chunk content was not exactly 1024 bytes.
    BadRgbaLen { len: u32 },
    /// A voxel coordinate lies outside the SIZE dimensions.
    VoxelOutOfBounds { voxel: (u8, u8, u8), size: IVec3 },
    /// I/O failure reading a .vox file from disk.
    Io(String),
}

impl fmt::Display for VoxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VoxError::BadMagic => write!(f, "not a .vox file (bad 'VOX ' header)"),
            VoxError::Truncated { offset, needed } => {
                write!(f, "truncated .vox at offset {offset} (need {needed} bytes)")
            }
            VoxError::BadChunkLen { id, offset } => {
                write!(f, "chunk {id:?} at offset {offset} overruns its parent")
            }
            VoxError::TooDeep => {
                write!(f, "chunk nesting deeper than {MAX_VOXEL_CHUNK_DEPTH}")
            }
            VoxError::MissingSize => write!(f, ".vox has no SIZE chunk"),
            VoxError::MissingXyzi => write!(f, ".vox has no XYZI chunk"),
            VoxError::BadSizeLen { len } => write!(f, "SIZE chunk len {len}, expected 12"),
            VoxError::InvalidSize { size } => write!(f, "invalid SIZE dimensions {size}"),
            VoxError::BadXyziLen { len, num_voxels } => write!(
                f,
                "XYZI chunk len {len} does not match 4 + 4*{num_voxels} voxels"
            ),
            VoxError::BadRgbaLen { len } => write!(f, "RGBA chunk len {len}, expected 1024"),
            VoxError::VoxelOutOfBounds { voxel, size } => {
                write!(f, "voxel {voxel:?} outside SIZE {size}")
            }
            VoxError::Io(msg) => write!(f, "io error reading .vox: {msg}"),
        }
    }
}

impl std::error::Error for VoxError {}

/// Inclusive bounds of the occupied voxels in grid coordinates.
/// `min`/`max` are both `(0,0,0)` when the model has no voxels.
/// `size` is the full grid dimension from SIZE (x, z, y) as mapped above.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoxBounds {
    pub min: IVec3,
    pub max: IVec3,
    pub size: IVec3,
}

/// Maximum grid cells a `.vox` import may allocate. Covers the largest
/// legit map (large400: 122,880,000 cells, ~246 MB payload) while
/// keeping a tiny hostile SIZE header from forcing a huge allocation
/// (or i32 product overflow inside `VoxelGrid::empty`) before any voxel
/// is read. Parser safety bound, not a format limit.
pub const MAX_VOXEL_IMPORT_CELLS: u64 = 128_000_000;

/// Result of importing one .vox model (the first SIZE/XYZI pair; later
/// models in a PACK sequence are walked but not merged in v1).
#[derive(Debug, Clone, PartialEq)]
pub struct VoxImport {
    pub grid: VoxelGrid,
    /// Palette indexed by XYZI colorIndex. `[0]` is unused/zero (grid empty).
    /// `[i]` for `i in 1..=255` is RGBA file entry `i-1`.
    pub palette_rgba: [[u8; 4]; 256],
    pub bounds: VoxBounds,
    /// Number of voxels read from XYZI (including any colorIndex-0 voxels).
    pub voxel_count: u64,
}

/// Per-palette usage statistics for an imported model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoxStats {
    /// Grid dimensions (mapped axes).
    pub dims: IVec3,
    /// Occupied grid cells (palette != 0). May be less than the XYZI count
    /// if a voxel had colorIndex 0 or two voxels shared a cell.
    pub voxel_count: u64,
    pub distinct_colors: usize,
    /// Occupied-cell count per palette index (index 0 stays 0).
    pub palette_counts: [u32; 256],
    pub bounds: VoxBounds,
}

pub fn vox_stats(import: &VoxImport) -> VoxStats {
    // Shared counts include index 0 (empty cells); the VoxStats
    // contract keeps palette_counts[0] at 0, so zero it after delegating.
    let mut palette_counts = import.grid.palette_counts();
    palette_counts[0] = 0;
    let voxel_count: u64 = palette_counts.iter().sum::<u32>() as u64;
    VoxStats {
        dims: import.grid.dims,
        voxel_count,
        distinct_colors: palette_counts.iter().filter(|&&c| c > 0).count(),
        palette_counts,
        bounds: import.bounds,
    }
}

/// Convert an import to BRMP [`MapData`](shared::map_format::MapData):
/// grid and full 256-entry palette carry over (grid ids are raw .vox
/// color indices, matching `palette_rgba` indexing), no spawn/loot
/// points (a .vox model has none). The result encodes with
/// `map_format::encode_map` for `BR_MAP_FILE` / `mapcheck` BRMP input.
pub fn vox_import_to_map_data(import: &VoxImport, name: &str) -> shared::map_format::MapData {
    shared::map_format::MapData::from_grid(
        &import.grid,
        name,
        import.palette_rgba.to_vec(),
        Vec::new(),
    )
}

/// Encode an import as BRMP v1 bytes (see [`vox_import_to_map_data`]).
pub fn vox_import_to_brmp_bytes(import: &VoxImport, name: &str) -> Vec<u8> {
    shared::map_format::encode_map(&vox_import_to_map_data(import, name))
}

/// Render import stats as one JSON object (all numeric fields; palette
/// counts only for indices actually used, in index order).
pub fn vox_stats_json(import: &VoxImport, stats: &VoxStats) -> String {
    let palette_counts = stats
        .palette_counts
        .iter()
        .enumerate()
        .filter(|(_, c)| **c > 0)
        .map(|(i, c)| format!("\"{i}\": {c}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{{\n\
         \x20 \"dims\": [{}, {}, {}],\n\
         \x20 \"voxels_in_xyzi\": {},\n\
         \x20 \"occupied_cells\": {},\n\
         \x20 \"distinct_colors\": {},\n\
         \x20 \"bounds_min\": [{}, {}, {}],\n\
         \x20 \"bounds_max\": [{}, {}, {}],\n\
         \x20 \"palette_counts\": {{{}}}\n\
         }}",
        stats.dims.x,
        stats.dims.y,
        stats.dims.z,
        import.voxel_count,
        stats.voxel_count,
        stats.distinct_colors,
        stats.bounds.min.x,
        stats.bounds.min.y,
        stats.bounds.min.z,
        stats.bounds.max.x,
        stats.bounds.max.y,
        stats.bounds.max.z,
        palette_counts,
    )
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32, VoxError> {
    let end = offset
        .checked_add(4)
        .ok_or(VoxError::Truncated { offset, needed: 4 })?;
    let s = bytes
        .get(offset..end)
        .ok_or(VoxError::Truncated { offset, needed: 4 })?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Result<i32, VoxError> {
    Ok(read_u32_le(bytes, offset)? as i32)
}

/// Parse a .vox file from memory. See module notes for the exact mapping.
pub fn parse_vox(bytes: &[u8]) -> Result<VoxImport, VoxError> {
    if bytes.len() < 8 || &bytes[0..4] != b"VOX " {
        return Err(VoxError::BadMagic);
    }
    // Version (bytes 4..8) is informational; any u32 is accepted.
    let _version = read_u32_le(bytes, 4)?;

    // Raw pieces collected while walking chunks.
    let mut size: Option<IVec3> = None; // (x, y, z) in .vox axes
    let mut xyzi: Option<&[u8]> = None;
    let mut palette_rgba = [[0u8; 4]; 256];

    fn walk<'a>(
        bytes: &'a [u8],
        mut pos: usize,
        end: usize,
        size: &mut Option<IVec3>,
        xyzi: &mut Option<&'a [u8]>,
        palette_rgba: &mut [[u8; 4]; 256],
        depth: u32,
    ) -> Result<(), VoxError> {
        if depth > MAX_VOXEL_CHUNK_DEPTH {
            return Err(VoxError::TooDeep);
        }
        while pos < end {
            let header_end = pos + 12;
            if header_end > end {
                return Err(VoxError::Truncated {
                    offset: pos,
                    needed: 12,
                });
            }
            let id_bytes = &bytes[pos..pos + 4];
            let id = String::from_utf8_lossy(id_bytes).into_owned();
            let content_len = read_u32_le(bytes, pos + 4)? as usize;
            let children_len = read_u32_le(bytes, pos + 8)? as usize;
            let content_start = pos + 12;
            let content_end =
                content_start
                    .checked_add(content_len)
                    .ok_or(VoxError::BadChunkLen {
                        id: id.clone(),
                        offset: pos,
                    })?;
            let chunk_end = content_end
                .checked_add(children_len)
                .ok_or(VoxError::BadChunkLen {
                    id: id.clone(),
                    offset: pos,
                })?;
            if chunk_end > end {
                return Err(VoxError::BadChunkLen { id, offset: pos });
            }
            let content = &bytes[content_start..content_end];
            match &bytes[pos..pos + 4] {
                b"SIZE" if size.is_none() => {
                    if content.len() != 12 {
                        return Err(VoxError::BadSizeLen {
                            len: content_len as u32,
                        });
                    }
                    let sx = read_i32_le(content, 0)?;
                    let sy = read_i32_le(content, 4)?;
                    let sz = read_i32_le(content, 8)?;
                    if sx <= 0 || sy <= 0 || sz <= 0 {
                        return Err(VoxError::InvalidSize {
                            size: IVec3::new(sx, sy, sz),
                        });
                    }
                    *size = Some(IVec3::new(sx, sy, sz));
                }
                b"XYZI" if xyzi.is_none() => {
                    *xyzi = Some(content);
                }
                b"RGBA" => {
                    if content.len() != 1024 {
                        return Err(VoxError::BadRgbaLen {
                            len: content_len as u32,
                        });
                    }
                    // File entry i (0..=254) -> palette index i+1.
                    // File entry 255 is padding and is dropped.
                    for i in 0..255 {
                        let o = i * 4;
                        palette_rgba[i + 1] =
                            [content[o], content[o + 1], content[o + 2], content[o + 3]];
                    }
                }
                _ => {}
            }
            // Recurse into children (MAIN holds SIZE/XYZI/RGBA; unknown
            // chunks with children are walked the same way, unknown leaf
            // chunks are simply skipped by the advance below).
            if children_len > 0 {
                walk(
                    bytes,
                    content_end,
                    chunk_end,
                    size,
                    xyzi,
                    palette_rgba,
                    depth + 1,
                )?;
            }
            pos = chunk_end;
        }
        Ok(())
    }

    walk(
        bytes,
        8,
        bytes.len(),
        &mut size,
        &mut xyzi,
        &mut palette_rgba,
        0,
    )?;

    let size = size.ok_or(VoxError::MissingSize)?;
    let xyzi = xyzi.ok_or(VoxError::MissingXyzi)?;
    if xyzi.len() < 4 {
        return Err(VoxError::BadXyziLen {
            len: xyzi.len() as u32,
            num_voxels: 0,
        });
    }
    let num_voxels = read_u32_le(xyzi, 0)?;
    let expected = 4usize.checked_add((num_voxels as usize).checked_mul(4).ok_or(
        VoxError::BadXyziLen {
            len: xyzi.len() as u32,
            num_voxels,
        },
    )?);
    if expected != Some(xyzi.len()) {
        return Err(VoxError::BadXyziLen {
            len: xyzi.len() as u32,
            num_voxels,
        });
    }

    // Bound the allocation before constructing the grid: SIZE dims are
    // attacker-controlled i32s from a tiny file, and VoxelGrid::empty
    // would otherwise multiply/allocate unboundedly.
    let cells = (size.x as u64)
        .checked_mul(size.z as u64)
        .and_then(|n| n.checked_mul(size.y as u64));
    match cells {
        Some(n) if n <= MAX_VOXEL_IMPORT_CELLS => {}
        _ => return Err(VoxError::InvalidSize { size }),
    }

    // .vox (x, y, z) -> grid (x, z, y-flipped); dims become (sx, sz, sy).
    let dims = IVec3::new(size.x, size.z, size.y);
    let mut grid = VoxelGrid::empty(dims);
    let mut min: Option<IVec3> = None;
    let mut max: Option<IVec3> = None;
    for n in 0..num_voxels as usize {
        let o = 4 + n * 4;
        let (x, y, z, color) = (xyzi[o], xyzi[o + 1], xyzi[o + 2], xyzi[o + 3]);
        if x as i32 >= size.x || y as i32 >= size.y || z as i32 >= size.z {
            return Err(VoxError::VoxelOutOfBounds {
                voxel: (x, y, z),
                size,
            });
        }
        let g = IVec3::new(x as i32, z as i32, (size.y - 1) - y as i32);
        grid.set(g, color);
        if color != 0 {
            min = Some(min.map_or(g, |m: IVec3| m.min(g)));
            max = Some(max.map_or(g, |m: IVec3| m.max(g)));
        }
    }
    let bounds = VoxBounds {
        min: min.unwrap_or(IVec3::ZERO),
        max: max.unwrap_or(IVec3::ZERO),
        size: dims,
    };
    Ok(VoxImport {
        grid,
        palette_rgba,
        bounds,
        voxel_count: num_voxels as u64,
    })
}

/// Read and parse a .vox file from disk.
pub fn parse_vox_file(path: &std::path::Path) -> Result<VoxImport, VoxError> {
    let bytes = std::fs::read(path).map_err(|e| VoxError::Io(e.to_string()))?;
    parse_vox(&bytes)
}

// ---------------------------------------------------------------------------
// Replay determinism digest
// ---------------------------------------------------------------------------

fn fnv1a_update(hash: &mut u64, bytes: &[u8]) {
    for &b in bytes {
        *hash ^= b as u64;
        *hash = hash.wrapping_mul(0x0000_0100_0000_01B3); // FNV prime
    }
}

fn quantize(v: f32, scale: f32) -> i32 {
    let q = (v * scale).round();
    if q.is_finite() {
        q.clamp(i32::MIN as f32, i32::MAX as f32) as i32
    } else {
        0
    }
}

fn fnv1a_i32(hash: &mut u64, v: i32) {
    fnv1a_update(hash, &v.to_le_bytes());
}

/// Replay `inputs` through `shared::step` from `spawn` and return an FNV-1a
/// digest over the quantized state after every tick.
///
/// Quantization: position/velocity at 0.01 m (the protocol quantum),
/// yaw/pitch/slide-timer at 0.001. Also hashed per tick: move state,
/// grapple phase, grounded/alive flags and the tick index. Same inputs +
/// same world + same cfg + same spawn therefore always give the same
/// digest; any divergence in the sim changes it. An empty input list
/// yields the bare FNV offset basis.
pub fn replay_digest(
    inputs: &[PlayerInput],
    world: &VoxelGrid,
    cfg: &Config,
    spawn: &PlayerState,
) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325; // FNV-1a 64 offset basis
    let mut state = *spawn;
    let dt = cfg.tick_dt();
    for (tick, input) in inputs.iter().enumerate() {
        state = shared::step(&state, input, dt, world, cfg);
        fnv1a_update(&mut hash, &(tick as u64).to_le_bytes());
        fnv1a_i32(&mut hash, quantize(state.pos.x, 100.0));
        fnv1a_i32(&mut hash, quantize(state.pos.y, 100.0));
        fnv1a_i32(&mut hash, quantize(state.pos.z, 100.0));
        fnv1a_i32(&mut hash, quantize(state.vel.x, 100.0));
        fnv1a_i32(&mut hash, quantize(state.vel.y, 100.0));
        fnv1a_i32(&mut hash, quantize(state.vel.z, 100.0));
        fnv1a_i32(&mut hash, quantize(state.yaw, 1000.0));
        fnv1a_i32(&mut hash, quantize(state.pitch, 1000.0));
        fnv1a_i32(&mut hash, quantize(state.slide_timer, 1000.0));
        fnv1a_i32(&mut hash, quantize(state.health, 100.0));
        fnv1a_i32(&mut hash, quantize(state.shield, 100.0));
        fnv1a_update(
            &mut hash,
            &[state.move_state as u8, state.grapple.phase as u8],
        );
        fnv1a_update(&mut hash, &[state.grounded as u8, state.alive as u8]);
    }
    hash
}

/// Built-in scenario for `tools replay --selftest`: flat floor, sprint
/// forward with a jump and a slide. Returns (inputs, world, cfg, spawn).
pub fn builtin_replay_scenario() -> (Vec<PlayerInput>, VoxelGrid, Config, PlayerState) {
    let cfg = Config::default();
    let mut world = VoxelGrid::empty(IVec3::new(640, 32, 640));
    for z in 0..640 {
        for x in 0..640 {
            for y in 0..4 {
                world.set(IVec3::new(x, y, z), 1);
            }
        }
    }
    // Sprinting -z for 600 ticks covers ~70 m; the 640-voxel (160 m)
    // floor and this spawn keep the whole run in bounds.
    let spawn = PlayerState::spawn(Vec3::new(20.0, 1.0, 140.0), 0.0, &cfg);
    let inputs: Vec<PlayerInput> = (0..600u32)
        .map(|i| {
            let mut inp = PlayerInput::neutral(i);
            inp.move_vec = glam::Vec2::new(0.0, 1.0);
            inp.sprint = true;
            inp.jump = i == 120;
            inp.slide = (200..260).contains(&i);
            inp
        })
        .collect();
    (inputs, world, cfg, spawn)
}

#[cfg(test)]
mod tests {
    use super::*;
    use glam::{IVec3, Vec2};

    #[test]
    fn lag_releases_after_delay() {
        let mut q = LagQueue::new(9); // ~150ms at 60Hz one-way = 9 ticks
        q.push(0, 42u8);
        assert_eq!(q.poll(8), None);
        assert_eq!(q.poll(9), Some(42));
    }

    #[test]
    fn jitter_stays_in_bounds_and_is_deterministic() {
        let run = || {
            let mut q: LagQueue<u32> = LagQueue::with_jitter_loss(10, 3, 0.0, 42);
            let mut releases = Vec::new();
            for i in 0..200u32 {
                assert!(!q.push_with_effects(0, i));
            }
            for (t, p) in &q.queue {
                assert!((7..=13).contains(t), "release {t} outside 7..=13");
                releases.push((*t, *p));
            }
            releases
        };
        assert_eq!(run(), run(), "same seed must give same release ticks");
    }

    #[test]
    fn jitter_changes_outcome_vs_no_jitter() {
        let mut plain: LagQueue<u32> = LagQueue::new(10);
        let mut jit: LagQueue<u32> = LagQueue::with_jitter_loss(10, 5, 0.0, 7);
        for i in 0..50u32 {
            plain.push(0, i);
            jit.push(0, i);
        }
        let plain_ticks: Vec<u64> = plain.queue.iter().map(|(t, _)| *t).collect();
        let jit_ticks: Vec<u64> = jit.queue.iter().map(|(t, _)| *t).collect();
        assert_ne!(plain_ticks, jit_ticks);
        assert!(plain_ticks.iter().all(|&t| t == 10));
    }

    #[test]
    fn loss_zero_never_drops_and_loss_hundred_always_drops() {
        let mut q: LagQueue<u32> = LagQueue::with_jitter_loss(1, 0, 0.0, 1);
        for i in 0..500u32 {
            assert!(!q.push_with_effects(0, i), "loss 0 must never drop");
        }
        assert_eq!(q.len(), 500);
        assert_eq!(q.dropped_count, 0);

        let mut q: LagQueue<u32> = LagQueue::with_jitter_loss(1, 0, 100.0, 1);
        for i in 0..500u32 {
            assert!(q.push_with_effects(0, i), "loss 100 must always drop");
        }
        assert_eq!(q.len(), 0);
        assert_eq!(q.dropped_count, 500);
        assert_eq!(q.poll(u64::MAX), None);
    }

    #[test]
    fn partial_loss_is_deterministic_for_a_seed() {
        let run = || {
            let mut q: LagQueue<u32> = LagQueue::with_jitter_loss(2, 1, 25.0, 99);
            let mut dropped = Vec::new();
            for i in 0..400u32 {
                if q.push_with_effects(0, i) {
                    dropped.push(i);
                }
            }
            (dropped, q.dropped_count, q.len())
        };
        let (dropped, count, kept) = run();
        assert_eq!(run().0, dropped);
        assert_eq!(count as usize, dropped.len());
        assert_eq!(kept + dropped.len(), 400);
        // ~25% of 400 must drop; bounds are generous but catch a dead roll.
        assert!(
            (50..=160).contains(&dropped.len()),
            "dropped {}",
            dropped.len()
        );
    }

    #[test]
    fn loss_pct_is_clamped() {
        assert_eq!(
            LagQueue::<u8>::with_jitter_loss(0, 0, 250.0, 1).loss_pct,
            100.0
        );
        assert_eq!(
            LagQueue::<u8>::with_jitter_loss(0, 0, -5.0, 1).loss_pct,
            0.0
        );
        assert_eq!(
            LagQueue::<u8>::with_jitter_loss(0, 0, f32::NAN, 1).loss_pct,
            0.0
        );
    }

    // -- .vox synthetic fixture (code-generated bytes, not an asset file) --

    fn chunk(id: &[u8; 4], content: &[u8], children: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(id);
        v.extend_from_slice(&(content.len() as u32).to_le_bytes());
        v.extend_from_slice(&(children.len() as u32).to_le_bytes());
        v.extend_from_slice(content);
        v.extend_from_slice(children);
        v
    }

    fn synthetic_vox() -> Vec<u8> {
        // SIZE (x=4, y=3, z=5) in .vox axes.
        let mut size = Vec::new();
        for d in [4i32, 3, 5] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        // XYZI: voxel A at vox (1,2,3) color 1; voxel B at vox (0,0,0) color 2.
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&2u32.to_le_bytes());
        xyzi.extend_from_slice(&[1, 2, 3, 1]);
        xyzi.extend_from_slice(&[0, 0, 0, 2]);
        // RGBA: file entry 0 -> palette[1], entry 1 -> palette[2].
        let mut rgba = vec![0u8; 1024];
        rgba[0..4].copy_from_slice(&[10, 20, 30, 255]); // palette 1
        rgba[4..8].copy_from_slice(&[200, 100, 50, 128]); // palette 2
        rgba[1020..1024].copy_from_slice(&[9, 9, 9, 9]); // padding entry, dropped

        let mut children = Vec::new();
        children.extend(chunk(b"SIZE", &size, &[]));
        children.extend(chunk(b"XYZI", &xyzi, &[]));
        children.extend(chunk(b"RGBA", &rgba, &[]));

        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend(chunk(b"MAIN", &[], &children));
        out
    }

    /// Hand-built golden fixture: SIZE vox (4, 3, 5) -> grid dims (4, 5, 3)
    /// (60 cells), three voxels including far corners, plus RGBA entries
    /// exercising the file-entry -> palette-index shift (i -> i+1) at both
    /// ends. Byte layout (offsets derived from the chunk/header fields in
    /// the parser notes above and `parse_vox`):
    ///   0..8    header 'VOX ' + version 150 LE
    ///   8..20   MAIN chunk header (content_len 0, children_len 1088)
    ///   20..44  SIZE chunk (12-byte header + 12-byte content)
    ///   44..72  XYZI chunk (12-byte header + 16-byte content: count 3)
    ///   72..1108 RGBA chunk (12-byte header + 1024-byte content)
    /// Total 1108 bytes; children_len = 24 (SIZE) + 28 (XYZI) + 1036 (RGBA).
    fn golden_corner_vox() -> Vec<u8> {
        let mut size = Vec::new();
        for d in [4i32, 3, 5] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        // Far-corner vox (3,2,4) color 255; opposite grid far corner via
        // vox (3,0,4) color 254; origin vox (0,0,0) color 1.
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&3u32.to_le_bytes());
        xyzi.extend_from_slice(&[3, 2, 4, 255]);
        xyzi.extend_from_slice(&[3, 0, 4, 254]);
        xyzi.extend_from_slice(&[0, 0, 0, 1]);
        // RGBA file entry i -> palette i+1 for i in 0..=254; entry 255 dropped.
        let mut rgba = vec![0u8; 1024];
        rgba[0..4].copy_from_slice(&[10, 20, 30, 255]); // entry 0 -> palette 1
        rgba[1012..1016].copy_from_slice(&[240, 241, 242, 243]); // entry 253 -> palette 254
        rgba[1016..1020].copy_from_slice(&[250, 251, 252, 253]); // entry 254 -> palette 255
        rgba[1020..1024].copy_from_slice(&[9, 9, 9, 9]); // entry 255 padding, dropped

        let mut children = Vec::new();
        children.extend(chunk(b"SIZE", &size, &[]));
        children.extend(chunk(b"XYZI", &xyzi, &[]));
        children.extend(chunk(b"RGBA", &rgba, &[]));

        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend(chunk(b"MAIN", &[], &children));
        out
    }

    #[test]
    fn vox_parses_synthetic_two_voxel_model() {
        let import = parse_vox(&synthetic_vox()).unwrap();
        // dims: (sx, sz, sy) = (4, 5, 3)
        assert_eq!(import.grid.dims, IVec3::new(4, 5, 3));
        // vox (1,2,3) -> grid (x=1, y=z=3, z=(3-1)-y=0)
        assert_eq!(import.grid.get(IVec3::new(1, 3, 0)), 1);
        // vox (0,0,0) -> grid (0, 0, (3-1)-0=2)
        assert_eq!(import.grid.get(IVec3::new(0, 0, 2)), 2);
        assert_eq!(import.voxel_count, 2);
        // Palette mapping: file entry 0 -> index 1, entry 1 -> index 2.
        assert_eq!(import.palette_rgba[0], [0, 0, 0, 0]);
        assert_eq!(import.palette_rgba[1], [10, 20, 30, 255]);
        assert_eq!(import.palette_rgba[2], [200, 100, 50, 128]);

        let stats = vox_stats(&import);
        assert_eq!(stats.dims, IVec3::new(4, 5, 3));
        assert_eq!(stats.voxel_count, 2);
        assert_eq!(stats.distinct_colors, 2);
        assert_eq!(stats.palette_counts[1], 1);
        assert_eq!(stats.palette_counts[2], 1);
        assert_eq!(import.bounds.min, IVec3::new(0, 0, 0));
        assert_eq!(import.bounds.max, IVec3::new(1, 3, 2));
        assert_eq!(import.bounds.size, IVec3::new(4, 5, 3));
    }

    #[test]
    fn vox_golden_corner_fixture_exact_layout_and_import() {
        let bytes = golden_corner_vox();
        // Exact hand-derived byte layout (see golden_corner_vox offsets).
        assert_eq!(bytes.len(), 1108);
        assert_eq!(bytes[0..8], [0x56, 0x4F, 0x58, 0x20, 150, 0, 0, 0]); // 'VOX ' + 150 LE
        assert_eq!(bytes[8..12], *b"MAIN");
        assert_eq!(bytes[12..16], 0u32.to_le_bytes()); // MAIN content_len
        assert_eq!(bytes[16..20], 1088u32.to_le_bytes()); // MAIN children_len: 24+28+1036
        assert_eq!(bytes[20..24], *b"SIZE");
        assert_eq!(bytes[24..28], 12u32.to_le_bytes()); // SIZE content_len
        assert_eq!(bytes[28..32], 0u32.to_le_bytes()); // SIZE children_len
        assert_eq!(bytes[32..44], [4, 0, 0, 0, 3, 0, 0, 0, 5, 0, 0, 0]); // sx, sy, sz LE
        assert_eq!(bytes[44..48], *b"XYZI");
        assert_eq!(bytes[48..52], 16u32.to_le_bytes()); // XYZI content_len: 4 + 4*3
        assert_eq!(bytes[52..56], 0u32.to_le_bytes()); // XYZI children_len
        assert_eq!(bytes[56..60], 3u32.to_le_bytes()); // num_voxels
        assert_eq!(bytes[60..72], [3, 2, 4, 255, 3, 0, 4, 254, 0, 0, 0, 1]); // (x, y, z, colorIndex) records
        assert_eq!(bytes[72..76], *b"RGBA");
        assert_eq!(bytes[76..80], 1024u32.to_le_bytes()); // RGBA content_len
        assert_eq!(bytes[80..84], 0u32.to_le_bytes()); // RGBA children_len
        assert_eq!(bytes[84..88], [10, 20, 30, 255]); // file entry 0 at RGBA content + 0
        assert_eq!(bytes[1096..1100], [240, 241, 242, 243]); // entry 253: 84 + 253*4
        assert_eq!(bytes[1100..1104], [250, 251, 252, 253]); // entry 254: 84 + 254*4
        assert_eq!(bytes[1104..1108], [9, 9, 9, 9]); // entry 255 padding: 84 + 255*4

        let import = parse_vox(&bytes).unwrap();
        // Grid dims (sx, sz, sy) = (4, 5, 3); 60 cells, all grapple-able:
        // the importer only calls grid.set, never set_no_grapple.
        assert_eq!(import.grid.dims, IVec3::new(4, 5, 3));
        assert_eq!(import.grid.voxels.len(), 60);
        assert_eq!(import.grid.no_grapple, vec![false; 60]);
        assert_eq!(import.grid.no_grapple_flag_count(), 0);
        // vox (3,2,4) -> grid (3, 4, (3-1)-2=0): far x/up corner, flipped z=0.
        assert_eq!(import.grid.get(IVec3::new(3, 4, 0)), 255);
        // vox (3,0,4) -> grid (3, 4, (3-1)-0=2): the linear far corner (last cell).
        assert_eq!(import.grid.get(IVec3::new(3, 4, 2)), 254);
        // vox (0,0,0) -> grid (0, 0, (3-1)-0=2).
        assert_eq!(import.grid.get(IVec3::new(0, 0, 2)), 1);
        // Unoccupied neighbours pin the flip: grid (0,0,0) is vox (0,2,0)
        // (empty here) and grid (3,4,1) is vox (3,1,4) (empty here).
        assert_eq!(import.grid.get(IVec3::new(0, 0, 0)), 0);
        assert_eq!(import.grid.get(IVec3::new(3, 4, 1)), 0);
        // Row-major storage idx = x + y*dims.x + z*dims.x*dims.y.
        assert_eq!(import.grid.voxels[19], 255); // 3 + 4*4 + 0*20
        assert_eq!(import.grid.voxels[59], 254); // 3 + 4*4 + 2*20 (last cell)
        assert_eq!(import.grid.voxels[40], 1); // 0 + 0*4 + 2*20
        assert_eq!(import.voxel_count, 3);
        // Palette shift: entry i -> index i+1; entry 255 padding dropped,
        // so palette 255 is entry 254, not the [9,9,9,9] padding.
        assert_eq!(import.palette_rgba[0], [0, 0, 0, 0]);
        assert_eq!(import.palette_rgba[1], [10, 20, 30, 255]);
        assert_eq!(import.palette_rgba[2], [0, 0, 0, 0]);
        assert_eq!(import.palette_rgba[253], [0, 0, 0, 0]);
        assert_eq!(import.palette_rgba[254], [240, 241, 242, 243]);
        assert_eq!(import.palette_rgba[255], [250, 251, 252, 253]);

        let stats = vox_stats(&import);
        assert_eq!(stats.dims, IVec3::new(4, 5, 3));
        assert_eq!(stats.voxel_count, 3);
        assert_eq!(stats.distinct_colors, 3);
        assert_eq!(stats.palette_counts[0], 0);
        assert_eq!(stats.palette_counts[1], 1);
        assert_eq!(stats.palette_counts[254], 1);
        assert_eq!(stats.palette_counts[255], 1);
        // Bounds over occupied grid cells: min of {(3,4,0),(3,4,2),(0,0,2)}.
        assert_eq!(import.bounds.min, IVec3::new(0, 0, 0));
        assert_eq!(import.bounds.max, IVec3::new(3, 4, 2));
        assert_eq!(import.bounds.size, IVec3::new(4, 5, 3));
    }

    #[test]
    fn vox_empty_xyzi_imports_as_empty_grid() {
        // SIZE vox (2, 3, 4) -> grid dims (2, 4, 3), 24 cells. XYZI content
        // is just num_voxels = 0 (4 bytes), which satisfies the
        // 4 + 4*num length check, so this imports as an empty grid.
        // No RGBA chunk: palette stays at its zero-initialised default.
        let mut size = Vec::new();
        for d in [2i32, 3, 4] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        let xyzi = 0u32.to_le_bytes();
        let children = [chunk(b"SIZE", &size, b""), chunk(b"XYZI", &xyzi, b"")].concat();
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend_from_slice(&chunk(b"MAIN", b"", &children));

        let import = parse_vox(&out).unwrap();
        assert_eq!(import.grid.dims, IVec3::new(2, 4, 3));
        assert_eq!(import.voxel_count, 0);
        assert_eq!(import.grid.voxels, vec![0u8; 24]);
        assert_eq!(import.grid.no_grapple, vec![false; 24]);
        assert_eq!(import.grid.count_nonempty(), 0);
        assert_eq!(import.palette_rgba, [[0u8; 4]; 256]);
        // No occupied voxels: bounds collapse to the origin, size = dims.
        assert_eq!(import.bounds.min, IVec3::ZERO);
        assert_eq!(import.bounds.max, IVec3::ZERO);
        assert_eq!(import.bounds.size, IVec3::new(2, 4, 3));
        let stats = vox_stats(&import);
        assert_eq!(stats.voxel_count, 0);
        assert_eq!(stats.distinct_colors, 0);
        assert_eq!(stats.palette_counts, [0u32; 256]);
    }

    #[test]
    fn vox_truncated_mid_xyzi_errors_are_exact() {
        let good = golden_corner_vox();
        // Chunk header cut short: header (8 bytes) + 2 bytes of the MAIN
        // chunk header. The walker needs 12 header bytes at offset 8.
        assert_eq!(
            parse_vox(&good[..10]),
            Err(VoxError::Truncated {
                offset: 8,
                needed: 12
            })
        );
        // Physical cut mid-XYZI: XYZI content starts at 56 (8 header + 12
        // MAIN header + 24 SIZE chunk + 12 XYZI header); byte 62 is inside
        // the first voxel record (count 56..60, record starts at 60). The
        // enclosing MAIN chunk (offset 8, children_len 1088) overruns the
        // 62-byte buffer, so the walker rejects at MAIN before any XYZI
        // record is examined.
        assert_eq!(
            parse_vox(&good[..62]),
            Err(VoxError::BadChunkLen {
                id: "MAIN".to_string(),
                offset: 8
            })
        );

        // Framing-consistent XYZI whose content is cut short relative to
        // its own count: num_voxels = 2 but only one 4-byte record follows
        // (content len 8, expected 4 + 4*2 = 12).
        let mut size = Vec::new();
        for d in [4i32, 3, 5] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&2u32.to_le_bytes());
        xyzi.extend_from_slice(&[0, 0, 0, 1]);
        let children = [chunk(b"SIZE", &size, b""), chunk(b"XYZI", &xyzi, b"")].concat();
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend_from_slice(&chunk(b"MAIN", b"", &children));
        assert_eq!(
            parse_vox(&out),
            Err(VoxError::BadXyziLen {
                len: 8,
                num_voxels: 2
            })
        );

        // Zero-length XYZI content cannot even hold the count field.
        let children = [chunk(b"SIZE", &size, b""), chunk(b"XYZI", b"", b"")].concat();
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend_from_slice(&chunk(b"MAIN", b"", &children));
        assert_eq!(
            parse_vox(&out),
            Err(VoxError::BadXyziLen {
                len: 0,
                num_voxels: 0
            })
        );

        // Boundary out-of-bounds: x == SIZE.x (4) is the first invalid x
        // (valid far corner x = 3 is pinned by the golden fixture above).
        // The error carries the .vox-axes voxel tuple and SIZE verbatim.
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&1u32.to_le_bytes());
        xyzi.extend_from_slice(&[4, 0, 0, 1]);
        let children = [chunk(b"SIZE", &size, b""), chunk(b"XYZI", &xyzi, b"")].concat();
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend_from_slice(&chunk(b"MAIN", b"", &children));
        assert_eq!(
            parse_vox(&out),
            Err(VoxError::VoxelOutOfBounds {
                voxel: (4, 0, 0),
                size: IVec3::new(4, 3, 5)
            })
        );
    }

    #[test]
    fn vox_size_just_over_import_cap_rejected_exactly() {
        // Allocation cap: MAX_VOXEL_IMPORT_CELLS cells, checked as the u64
        // product size.x * size.z * size.y before VoxelGrid::empty runs.
        // 1000 * 1000 * 129 = 129,000,000 cells is just over the cap, in a
        // tiny file, so this must fail typed without allocating.
        assert_eq!(MAX_VOXEL_IMPORT_CELLS, 128_000_000);
        let mut size = Vec::new();
        for d in [1000i32, 129, 1000] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&1u32.to_le_bytes());
        xyzi.extend_from_slice(&[0, 0, 0, 1]);
        let children = [chunk(b"SIZE", &size, b""), chunk(b"XYZI", &xyzi, b"")].concat();
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend_from_slice(&chunk(b"MAIN", b"", &children));
        // InvalidSize carries the SIZE in .vox axes (sx, sy, sz) verbatim.
        assert_eq!(
            parse_vox(&out),
            Err(VoxError::InvalidSize {
                size: IVec3::new(1000, 129, 1000)
            })
        );
    }

    #[test]
    fn vox_rejects_bad_inputs_without_panicking() {
        assert_eq!(parse_vox(b"nope"), Err(VoxError::BadMagic));
        // Header intact but MAIN chunk truncated: still a typed error.
        assert!(parse_vox(&synthetic_vox()[..10]).is_err());
    }

    #[test]
    fn vox_rejects_truncated_and_out_of_bounds() {
        let good = synthetic_vox();
        assert!(parse_vox(&good[..good.len() - 20]).is_err());

        // Voxel at x=9 with SIZE x=4 must be a typed error.
        let mut size = Vec::new();
        for d in [4i32, 3, 5] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&1u32.to_le_bytes());
        xyzi.extend_from_slice(&[9, 0, 0, 1]);
        let mut children = Vec::new();
        children.extend(chunk(b"SIZE", &size, &[]));
        children.extend(chunk(b"XYZI", &xyzi, &[]));
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend(chunk(b"MAIN", &[], &children));
        match parse_vox(&out) {
            Err(VoxError::VoxelOutOfBounds { voxel, .. }) => assert_eq!(voxel, (9, 0, 0)),
            other => panic!("expected VoxelOutOfBounds, got {other:?}"),
        }
    }

    #[test]
    fn vox_deep_nesting_rejected() {
        // SIZE+XYZI wrapped in 40 nested MAIN chunks: the recursive
        // walker must fail typed instead of overflowing the stack.
        let mut size = Vec::new();
        for d in [4i32, 3, 5] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&1u32.to_le_bytes());
        xyzi.extend_from_slice(&[0, 0, 0, 1]);
        let mut inner = [chunk(b"SIZE", &size, b""), chunk(b"XYZI", &xyzi, b"")].concat();
        for _ in 0..40 {
            inner = chunk(b"MAIN", b"", &inner);
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend_from_slice(&inner);
        assert_eq!(parse_vox(&out), Err(VoxError::TooDeep));
    }

    #[test]
    fn vox_huge_size_rejected_before_allocation() {
        // Tiny file, absurd SIZE: must fail typed, not allocate/panic.
        let mut size = Vec::new();
        for d in [100_000i32, 100_000, 100_000] {
            size.extend_from_slice(&d.to_le_bytes());
        }
        let mut xyzi = Vec::new();
        xyzi.extend_from_slice(&1u32.to_le_bytes());
        xyzi.extend_from_slice(&[0, 0, 0, 1]);
        let children = [chunk(b"SIZE", &size, b""), chunk(b"XYZI", &xyzi, b"")].concat();
        let mut out = Vec::new();
        out.extend_from_slice(b"VOX ");
        out.extend_from_slice(&150u32.to_le_bytes());
        out.extend_from_slice(&chunk(b"MAIN", b"", &children));
        match parse_vox(&out) {
            Err(VoxError::InvalidSize { size }) => {
                assert_eq!(size, IVec3::new(100_000, 100_000, 100_000));
            }
            other => panic!("expected InvalidSize, got {other:?}"),
        }
    }

    #[test]
    fn vox_missing_file_is_typed_io_error() {
        match parse_vox_file(std::path::Path::new("/nonexistent/nope.vox")) {
            Err(VoxError::Io(msg)) => assert!(!msg.is_empty()),
            other => panic!("expected Io error, got {other:?}"),
        }
    }

    #[test]
    fn vox_stats_json_shape() {
        let mut grid = VoxelGrid::empty(IVec3::new(2, 2, 2));
        grid.set(IVec3::new(0, 0, 0), 1);
        grid.set(IVec3::new(1, 0, 0), 2);
        let import = VoxImport {
            grid,
            palette_rgba: [[0u8; 4]; 256],
            bounds: VoxBounds {
                min: IVec3::new(0, 0, 0),
                max: IVec3::new(1, 0, 0),
                size: IVec3::new(2, 2, 2),
            },
            voxel_count: 2,
        };
        let stats = vox_stats(&import);
        let json = vox_stats_json(&import, &stats);
        assert!(json.contains("\"dims\": [2, 2, 2]"), "{json}");
        assert!(json.contains("\"voxels_in_xyzi\": 2"), "{json}");
        assert!(json.contains("\"occupied_cells\": 2"), "{json}");
        assert!(json.contains("\"distinct_colors\": 2"), "{json}");
        assert!(json.contains("\"bounds_min\": [0, 0, 0]"), "{json}");
        assert!(json.contains("\"bounds_max\": [1, 0, 0]"), "{json}");
        assert!(
            json.contains("\"palette_counts\": {\"1\": 1, \"2\": 1}"),
            "{json}"
        );
        assert!(!json.contains("\"0\":"), "{json}");
    }

    #[test]
    fn vox_import_converts_to_brmp_round_trip() {
        let mut grid = VoxelGrid::empty(IVec3::new(2, 2, 2));
        grid.set(IVec3::new(0, 0, 0), 1);
        grid.set_no_grapple(IVec3::new(0, 0, 0), true);
        let mut palette_rgba = [[0u8; 4]; 256];
        palette_rgba[1] = [10, 20, 30, 255];
        let import = VoxImport {
            grid: grid.clone(),
            palette_rgba,
            bounds: VoxBounds {
                min: IVec3::ZERO,
                max: IVec3::new(1, 1, 1),
                size: IVec3::new(2, 2, 2),
            },
            voxel_count: 1,
        };
        let data = vox_import_to_map_data(&import, "arena");
        assert_eq!(data.name, "arena");
        assert_eq!(data.palette[1], [10, 20, 30, 255]);
        assert!(data.spawn_points.is_empty() && data.loot_points.is_empty());
        let bytes = vox_import_to_brmp_bytes(&import, "arena");
        let decoded = shared::map_format::decode_map(&bytes).expect("BRMP must decode");
        let back = decoded.to_grid().expect("BRMP must convert to grid");
        assert_eq!(back.dims, grid.dims);
        assert_eq!(back.voxels, grid.voxels);
        assert_eq!(back.no_grapple, grid.no_grapple);
    }

    // -- replay digest --

    #[test]
    fn replay_digest_same_inputs_same_digest_different_input_differs() {
        let (inputs, world, cfg, spawn) = builtin_replay_scenario();
        let a = replay_digest(&inputs, &world, &cfg, &spawn);
        let b = replay_digest(&inputs, &world, &cfg, &spawn);
        assert_eq!(a, b);

        let mut changed = inputs.clone();
        changed[10].move_vec = Vec2::new(1.0, 1.0);
        changed[11].move_vec = Vec2::new(1.0, 1.0);
        let c = replay_digest(&changed, &world, &cfg, &spawn);
        assert_ne!(a, c);

        let mut jumped = inputs.clone();
        jumped[10].jump = true;
        assert_ne!(a, replay_digest(&jumped, &world, &cfg, &spawn));
    }

    #[test]
    fn replay_digest_empty_inputs_is_fnv_basis() {
        let (_, world, cfg, spawn) = builtin_replay_scenario();
        assert_eq!(
            replay_digest(&[], &world, &cfg, &spawn),
            0xcbf2_9ce4_8422_2325
        );
    }
}
