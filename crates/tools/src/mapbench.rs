//! Headless map benchmark harness (`mapbench` subcommand).
//!
//! Measures the metrics milestone 0B (`plan.md` acceptance: a 400 m map
//! holding 60 FPS on Low under 1500 draw calls) needs *before* any
//! optimisation work: grid size, exposed faces, an estimated draw-call
//! count under the current renderer, and the BRMP encoded size. It runs
//! with no renderer, window, client crate, or GPU — the client
//! `mesh_chunk` greedy mesher remains the truth for real triangle counts.
//!
//! # Grid construction (shared pub APIs only — nothing re-implemented)
//!
//! - `fixed` / `procedural` / `large400` —
//!   `shared::voxel::build_map_for_kind(ActiveMapKind::…)` (env-free;
//!   the same construction `build_active_map` uses under `BR_MAP`), so
//!   these paths cannot drift from the live generated maps.
//! - `active` (default) — `shared::build_active_map()`. NOTE: the env
//!   affects this selection and only this one: `BR_MAP_FILE` loads a
//!   BRMP file, else `BR_MAP=large400`/`procedural` select generated
//!   maps, anything else the fixed test map. Explicit kinds ignore env.
//!
//! # What the numbers mean (and do not mean)
//!
//! - *Exposed faces* is exact: for every non-empty voxel, each of the 6
//!   face neighbours that is empty or outside the grid contributes one
//!   face. This is the naive (non-greedy) mesher's face count.
//! - *Naive tris* is `faces * 2`. Greedy meshing (the client's
//!   `mesh_chunk`) merges coplanar faces and emits far fewer triangles;
//!   the naive figure is an upper-bound baseline, not a render claim.
//!   This module deliberately does not import the client crate.
//! - *Est. draw calls* equals the number of non-empty 32^3 chunks,
//!   matching the current renderer's one-chunk-one-mesh rule (see
//!   `RenderStats::draw_calls` in `crates/client/src/render.rs`).
//!   Frustum/view-distance culling would lower the per-frame figure on
//!   any given frame; this is the whole-map spawned-chunk count.
//! - *BRMP bytes* is a size estimate: `MapData::from_grid` +
//!   `encode_map` with the fixed name `"mapbench"`, no spawn/loot
//!   points, and a palette synthesised deterministically per used id
//!   (see [`synthetic_palette`]). Palette *length* (hence bytes) is
//!   realistic; the colours themselves are placeholders.
//! - *Grid memory* is `voxels.len()` bytes plus `no_grapple.len()`
//!   bytes (`bool` is one byte), i.e. the `Vec` payloads of
//!   [`VoxelGrid`].
//! - *Generation time* is `std::time::Instant` around grid construction
//!   only (tools code, not sim). It excludes stats and BRMP encoding.
//! - `--stream-sim` is a headless positional mirror of the client's
//!   chunk streaming load/unload/LOD state machine (see the stream-sim
//!   section below; tools cannot import the client crate, so the
//!   `chunk_stream.rs` formulas are mirrored by hand with citations).
//!   `--stream-sim-path circle|diagonal` (implying `--stream-sim`)
//!   swaps the default centre-row straight camera path for a closed
//!   circular loop or the main-diagonal walk; with the flag absent
//!   the straight outputs (text, JSON and footers) are byte-identical
//!   to before. The positional sim needs
//!   only grid dims, but the nonempty-aware
//!   bound (managed ∩ nonempty — the client spawns only mesh-nonempty
//!   chunks) needs the nonempty chunk coords, so `fixed`/`procedural`
//!   build their cheap 64 m grids in stream-sim mode (via
//!   [`build_map`] + [`per_chunk_stats`] coords) and `active` builds
//!   its env-selected grid as before. Explicit `large400` stays
//!   grid-free via [`sim_dims_for_kind`] but now gets its truth from
//!   a [`VoxelGrid`]-free [`nonempty_chunk_set_via_voxel_at`] scan
//!   (with `generate_large_map`'s resampling) instead of building
//!   its ~246 MB grid — so its nonempty-aware fields are numbers
//!   too. Positional results are identical on either path (same
//!   dims give the same chunk grid); only the `nonempty_*` fields
//!   differ between truth-supplied and dims-only
//!   ([`stream_sim_for_dims`]) reports.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use glam::{IVec3, Vec3};
use shared::map_format::{MapData, encode_map};
use shared::voxel::{ActiveMapKind, build_map_for_kind};
use shared::{
    CHUNK_SIZE, TEST_MAP_DIMS, TEST_MAP_SEED, VOXEL_SIZE, VoxelGrid, build_active_map,
    procedural_map_enabled,
};

/// Map name used for the BRMP size estimate (fixed so sizes are
/// comparable across maps; see module docs).
pub const BRMP_NAME: &str = "mapbench";

pub const USAGE: &str = "\
usage: tools mapbench [--json] [--chunks|--stream-sim [--stream-sim-path circle|diagonal|straight]] [active|fixed|procedural|large400|all]
  --chunks    list per-chunk stats (coord, nonempty voxels, exposed
              faces) for one map kind instead of the totals report;
              cannot combine with `all` or `--stream-sim`
  --stream-sim headless positional simulation of the client chunk
              streamer (load/unload hysteresis + LOD bands) along a
              centre-row camera path; combinable with `--json`, not
              with `--chunks`; `all` runs fixed+procedural sequentially.
              Also reports a nonempty-aware bound (managed ∩ nonempty
              chunks): `fixed` / `procedural` / `active` build their
              grid for it, while explicit `large400` stays grid-free
              (dims from LARGE_MAP_DIMS, nonempty truth from a
              voxel_at scan — no ~246 MB grid built)
  --stream-sim-path <circle|diagonal|straight>
              camera path for `--stream-sim` (implies `--stream-sim`;
              unknown/missing value is a usage error, exit 2). Default
              `straight` (centre-row walk) when absent, with
              byte-identical legacy output. `circle` is a closed loop
              of ceil(2*pi*R) steps at 1-chunk arc spacing, R =
              min(load_radius_chunks from the mirrored 150 m config
              (=19), (min(chunks_x, chunks_z)-1)/2); grids too small
              for R >= 1 degenerate to a single centre step.
              `diagonal` walks the main diagonal from (0, centre_y, 0)
              to (chunks_x-1, centre_y, chunks_z-1) in
              max(chunks_x, chunks_z) single-chunk steps (each step
              advances x and z together, rounded to the chunk grid;
              a 1x1 chunk grid is a single step). With `--json` the
              summary gains `\"path\": \"circle\"` (or `\"diagonal\"`,
              or `\"straight\"` when given explicitly)
  active      shared::build_active_map() (default; honors BR_MAP_FILE, \
then BR_MAP=large400/procedural, else the fixed test map)
  fixed       shared::voxel::build_map_for_kind(ActiveMapKind::Fixed)
  procedural  shared::voxel::build_map_for_kind(ActiveMapKind::Procedural)
  large400    shared::voxel::build_map_for_kind(ActiveMapKind::Large) \
(1600x48x1600 voxels = 400x400 m)
  all         fixed + procedural sequentially (large400 excluded: run \
it separately, it takes seconds and ~250 MB of grid)";

/// Which grid to benchmark. `active` is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapKind {
    /// `shared::build_active_map()` — honors `BR_MAP` (see module docs).
    Active,
    /// `build_map_for_kind(ActiveMapKind::Fixed)`.
    Fixed,
    /// `build_map_for_kind(ActiveMapKind::Procedural)`;
    /// [`MapKind::Active`] under `BR_MAP=procedural`.
    Procedural,
    /// `build_map_for_kind(ActiveMapKind::Large)` (400×400 m);
    /// [`MapKind::Active`] under `BR_MAP=large400`.
    Large400,
}

impl MapKind {
    /// CLI label (`active` / `fixed` / `procedural`).
    pub fn label(self) -> &'static str {
        match self {
            MapKind::Active => "active",
            MapKind::Fixed => "fixed",
            MapKind::Procedural => "procedural",
            MapKind::Large400 => "large400",
        }
    }

    /// Parse a CLI argument. `None` (no argument) is handled by the
    /// caller; unknown strings return `None` here.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(MapKind::Active),
            "fixed" => Some(MapKind::Fixed),
            "procedural" => Some(MapKind::Procedural),
            "large400" => Some(MapKind::Large400),
            _ => None,
        }
    }
}

/// A constructed grid plus how long construction took and which shared
/// pub calls produced it (for the report header / reuse notes).
#[derive(Debug)]
pub struct BuiltMap {
    pub grid: VoxelGrid,
    pub generation: Duration,
    pub source: String,
}

/// Source label for [`MapKind::Active`] given the env selection
/// (`BR_MAP_FILE` path, `BR_MAP=large400`, `BR_MAP=procedural`). Pure
/// for tests; mirrors `build_active_map` precedence (BRMP first).
pub fn active_source_label(brmp_path: Option<&str>, large: bool, procedural: bool) -> String {
    match (brmp_path, large, procedural) {
        (Some(p), _, _) => {
            format!("shared::build_active_map() -> BRMP file (BR_MAP_FILE={p})")
        }
        (None, true, _) => "shared::build_active_map() -> large400 (BR_MAP=large400)".to_string(),
        (None, false, true) => {
            "shared::build_active_map() -> procedural (BR_MAP=procedural)".to_string()
        }
        (None, false, false) => "shared::build_active_map() -> fixed test map \
             (BR_MAP unset or not 'procedural'/'large400')"
            .to_string(),
    }
}

/// Build the grid for `kind` via shared pub APIs only, timing the
/// construction (see module docs for the exact calls per kind).
pub fn build_map(kind: MapKind) -> BuiltMap {
    let start = Instant::now();
    let (grid, source) = match kind {
        MapKind::Fixed => (
            build_map_for_kind(ActiveMapKind::Fixed),
            "shared::voxel::build_map_for_kind(ActiveMapKind::Fixed)".to_string(),
        ),
        MapKind::Procedural => (
            build_map_for_kind(ActiveMapKind::Procedural),
            "shared::voxel::build_map_for_kind(ActiveMapKind::Procedural) \
             (same construction build_active_map uses under BR_MAP=procedural)"
                .to_string(),
        ),
        MapKind::Large400 => (
            build_map_for_kind(ActiveMapKind::Large),
            "shared::voxel::build_map_for_kind(ActiveMapKind::Large) \
             (same construction build_active_map uses under BR_MAP=large400)"
                .to_string(),
        ),
        MapKind::Active => {
            let g = build_active_map();
            let source = active_source_label(
                shared::brmp_map_path().as_deref(),
                shared::large_map_enabled(),
                procedural_map_enabled(),
            );
            (g, source)
        }
    };
    BuiltMap {
        grid,
        generation: start.elapsed(),
        source,
    }
}

/// Exact exposed-face count over the whole grid: every non-empty
/// voxel contributes one face per empty/out-of-grid face neighbour.
/// This is the naive mesher's face count (no greedy merging).
/// Delegates to [`VoxelGrid::exposed_face_count`] (shared impl).
pub fn exposed_face_count(grid: &VoxelGrid) -> u64 {
    grid.exposed_face_count()
}

/// Exposed faces contributed by the voxels inside one chunk. Neighbours
/// just outside the chunk are read from the grid, so faces on a chunk
/// border shared with a solid neighbour in the adjacent chunk are
/// (correctly) not counted — summing this over all chunks equals
/// [`exposed_face_count`]. Delegates to
/// [`VoxelGrid::exposed_face_count_in_chunk`] (shared impl).
pub fn exposed_face_count_in_chunk(grid: &VoxelGrid, chunk: IVec3) -> u64 {
    grid.exposed_face_count_in_chunk(chunk)
}

/// Per-chunk aggregation for one non-empty chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkStats {
    /// Chunk coordinate in [`CHUNK_SIZE`]^3 units.
    pub chunk: IVec3,
    /// Non-empty voxels inside the chunk.
    pub nonempty_voxels: u64,
    /// Exposed faces of those voxels (see [`exposed_face_count_in_chunk`]).
    pub exposed_faces: u64,
}

/// Aggregate every non-empty chunk of `grid`, in deterministic
/// `cz, cy, cx` order. Empty chunks are omitted.
pub fn per_chunk_stats(grid: &VoxelGrid) -> Vec<ChunkStats> {
    let chunks = VoxelGrid::chunks_for_dims(grid.dims);
    let mut out = Vec::new();
    for cz in 0..chunks.z {
        for cy in 0..chunks.y {
            for cx in 0..chunks.x {
                let chunk = IVec3::new(cx, cy, cz);
                let mut nonempty_voxels = 0u64;
                for (_coord, palette) in grid.chunk_voxels(chunk) {
                    if palette != 0 {
                        nonempty_voxels += 1;
                    }
                }
                if nonempty_voxels > 0 {
                    out.push(ChunkStats {
                        chunk,
                        nonempty_voxels,
                        exposed_faces: grid.exposed_face_count_in_chunk(chunk),
                    });
                }
            }
        }
    }
    out
}

/// Number of non-empty [`CHUNK_SIZE`]^3 chunks in `grid`.
/// Delegates to [`VoxelGrid::nonempty_chunk_count`] (early-exit per
/// chunk; no face counting, unlike [`per_chunk_stats`]).
pub fn nonempty_chunk_count(grid: &VoxelGrid) -> u64 {
    grid.nonempty_chunk_count()
}

/// Coord set of every voxel-nonempty chunk of `grid`: exactly the
/// coords [`per_chunk_stats`] keeps (its `len()` equals
/// [`nonempty_chunk_count`]). This is the nonempty set the stream-sim
/// nonempty-aware bound intersects the positional managed set with.
/// Note it is voxel-nonempty, not full-res mesh-nonempty: a
/// fully-buried solid chunk (no exposed face) is in the set, yet the
/// client meshes it empty at full resolution and spawns nothing in
/// Near/Mid — while its decimated mesh is non-empty (see the
/// stream-sim divergences below). So the bound is exact for the
/// decimated category and an upper bound for full-res bands.
pub fn nonempty_chunk_set(grid: &VoxelGrid) -> HashSet<IVec3> {
    per_chunk_stats(grid).into_iter().map(|c| c.chunk).collect()
}

/// Nonempty-chunk set of a `mapgen` grid of `dims`, computed by
/// scanning [`shared::mapgen::voxel_at`] directly — **without
/// allocating a [`VoxelGrid`]** (the large400 grid's voxel +
/// no-grapple payloads total ~246 MB). A chunk is in the set iff
/// any voxel in it is solid (`voxel_at(...).0 != 0`), exactly the
/// [`per_chunk_stats`] definition; the scan early-exits each chunk
/// at its first solid voxel.
///
/// # Coordinate mapping (the scaling trap)
///
/// `voxel_at` is defined only on the small 256x48x256 test map:
/// outside `0..MAP_WIDTH` / `0..MAP_HEIGHT` / `0..MAP_DEPTH` it
/// returns `(0, false)` (`mapgen.rs` `voxel_at`). Calling it at raw
/// large400 coordinates would therefore read empty for every
/// `x >= 256` or `z >= 256`. [`shared::mapgen::generate_large_map`]
/// does **not** fill the large grid that way: it builds the small
/// map and resamples it, every large voxel `(x, y, z)` copying the
/// base voxel at `(x * MAP_WIDTH / LARGE_MAP_DIMS.x, y,
/// z * MAP_DEPTH / LARGE_MAP_DIMS.z)` (y unscaled). This helper
/// applies that same resampling formula for arbitrary `dims`
/// (`bx = x * MAP_WIDTH / dims.x`, `bz = z * MAP_DEPTH / dims.z`,
/// y unchanged), so it reproduces both generated grids exactly:
///
/// - `dims == MAP_DIMS` (`generate_test_map`): the formula is the
///   identity and this is a direct `voxel_at(seed, x, y, z)` scan
///   of the coords `generate_test_map` fills from.
/// - `dims == LARGE_MAP_DIMS` (`generate_large_map`): the formula
///   is byte-for-byte `generate_large_map`'s own sampling.
/// - any other `dims` is interpreted as that resampling (no other
///   `mapgen` grid exists); the only callers are the two cases
///   above.
///
/// Palette remapping does not disturb the equivalence:
/// `build_map_for_kind` maps the procedural/large grids through
/// `remap_mapgen_palette`, which sends 0 -> 0 and every non-zero
/// id to a non-zero id (unknown ids fall back to stone), so
/// "nonempty" is the same before and after the remap. Equivalence
/// is pinned by tests against `build_map(Procedural)` (identity
/// case) and against a resampled copy of that grid (scaled case);
/// the large400 count is pinned against the known built-grid
/// count (2759, from the #128 large400 smoke).
///
/// # Scan order and cost
///
/// Chunks are visited `cz, cy, cx` (as [`per_chunk_stats`] and
/// `VoxelGrid::nonempty_chunk_count` do) and voxels inside a chunk
/// `x` fastest, then `y`, then `z` (the [`VoxelGrid::chunk_voxels`]
/// order), stopping at the first solid voxel. Terrain chunks hit
/// solid at their very first voxel: terrain is solid for
/// `y <= surface_y(...)` and `surface_y` clamps to `>= 2`, so a
/// chunk covering `y = 0` exits after one query. Chunks above the
/// terrain (for large400, the `y = 32..48` layer) that contain no
/// structure must scan every voxel logically — but consecutive
/// `x` steps usually resample the *same* base voxel, and
/// `voxel_at` is pure, so a one-entry memo of the previous query
/// reuses its result without changing scan order or outcome.
/// That keeps a large400 scan to roughly one `voxel_at` call per
/// distinct base voxel in the unscanned layer (~1M calls) instead
/// of one per large voxel (~41M); see `docs/TOOLS.md` for the
/// measured smoke wall time. No `surface_y` shortcut is taken:
/// structures (tower, houses, boundary walls) sit above the
/// terrain surface, so a surface-only test would miss chunks
/// whose only solids are above it. Non-positive `dims` yield an
/// empty set.
pub fn nonempty_chunk_set_via_voxel_at(seed: u64, dims: IVec3) -> HashSet<IVec3> {
    let mut out = HashSet::new();
    if dims.x <= 0 || dims.y <= 0 || dims.z <= 0 {
        return out;
    }
    let chunks = VoxelGrid::chunks_for_dims(dims);
    // One-entry memo of the previous pure `voxel_at` query: the
    // resampling repeats the same base voxel for several
    // consecutive x steps, so this avoids recomputing it. Being the
    // immediately previous query, it can never change a result.
    let mut last: Option<(i32, i32, i32, u8)> = None;
    for cz in 0..chunks.z {
        for cy in 0..chunks.y {
            'next_chunk: for cx in 0..chunks.x {
                let chunk = IVec3::new(cx, cy, cz);
                let (min, max_exclusive) = VoxelGrid::chunk_bounds(chunk);
                let min = min.clamp(IVec3::ZERO, dims);
                let max_exclusive = max_exclusive.clamp(IVec3::ZERO, dims);
                // x fastest, then y, then z (`chunk_voxels` order).
                for z in min.z..max_exclusive.z {
                    let bz = (i64::from(z) * i64::from(shared::mapgen::MAP_DEPTH)
                        / i64::from(dims.z)) as i32;
                    for y in min.y..max_exclusive.y {
                        for x in min.x..max_exclusive.x {
                            let bx = (i64::from(x) * i64::from(shared::mapgen::MAP_WIDTH)
                                / i64::from(dims.x)) as i32;
                            let palette = match last {
                                Some((lx, ly, lz, p)) if (lx, ly, lz) == (bx, y, bz) => p,
                                _ => {
                                    let p = shared::mapgen::voxel_at(seed, bx, y, bz).0;
                                    last = Some((bx, y, bz, p));
                                    p
                                }
                            };
                            if palette != 0 {
                                out.insert(chunk);
                                continue 'next_chunk;
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// Sorted distinct non-zero palette ids actually used by `grid`.
/// Delegates to [`VoxelGrid::used_palette_ids`] (shared impl).
pub fn used_palette_ids(grid: &VoxelGrid) -> Vec<u8> {
    grid.used_palette_ids()
}

/// Deterministic placeholder palette for the BRMP size estimate: entry
/// 0 is `[0, 0, 0, 0]` (reserved empty), entry `i >= 1` derives RGB from
/// a wrapping multiply hash of `i` with alpha 255. Length is
/// `max_used_id + 1` (1 for an empty map), so the encoded size reflects
/// a real palette covering every used id. Colours are meaningless —
/// only the length matters for the estimate.
pub fn synthetic_palette(grid: &VoxelGrid) -> Vec<[u8; 4]> {
    let max_id = used_palette_ids(grid).into_iter().max().unwrap_or(0) as usize;
    let mut palette = Vec::with_capacity(max_id + 1);
    palette.push([0, 0, 0, 0]);
    for i in 1..=max_id {
        let h = (i as u32).wrapping_mul(0x9E37_79B1);
        palette.push([(h >> 24) as u8, (h >> 16) as u8, (h >> 8) as u8, 255]);
    }
    palette
}

/// BRMP encoded size in bytes for `grid`, via
/// `MapData::from_grid(grid, BRMP_NAME, synthetic_palette(grid), &[])`
/// + `encode_map`. No spawn/loot points. See module docs.
pub fn brmp_encoded_size(grid: &VoxelGrid) -> usize {
    let data = MapData::from_grid(grid, BRMP_NAME, synthetic_palette(grid), Vec::new());
    encode_map(&data).len()
}

/// Grid memory payload in bytes: `voxels.len()` (u8 each) plus
/// `no_grapple.len()` (`bool` = 1 byte each). Delegates to
/// [`VoxelGrid::memory_bytes`].
pub fn grid_memory_bytes(grid: &VoxelGrid) -> usize {
    let (voxel_bytes, no_grapple_bytes) = grid.memory_bytes();
    voxel_bytes + no_grapple_bytes
}

/// All benchmark numbers for one grid. Generation time is *not* part of
/// this struct (it is measured around construction, see [`build_map`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapBenchStats {
    pub dims: IVec3,
    /// `grid.voxels.len()` (grid cells, empty included).
    pub total_voxels: u64,
    pub nonempty_voxels: u64,
    /// Entries of `no_grapple` that are `true`.
    pub no_grapple_voxels: u64,
    /// Sorted distinct non-zero palette ids used.
    pub palette_ids_used: Vec<u8>,
    /// Chunks covering the grid (`chunks_for_dims`), all of them.
    pub total_chunks: u64,
    pub chunks_dims: IVec3,
    pub nonempty_chunks: u64,
    /// Exact 6-neighbourhood exposed-face count (naive mesher).
    pub exposed_faces: u64,
    /// `exposed_faces * 2` (naive mesher upper bound; greedy emits less).
    pub naive_tris: u64,
    /// Non-empty chunks == spawned chunks == draw calls under the
    /// current one-chunk-one-mesh renderer.
    pub est_draw_calls: u64,
    /// BRMP v1 encoded size (estimate, see [`brmp_encoded_size`]).
    pub brmp_bytes: usize,
    pub grid_memory_bytes: usize,
    pub voxel_bytes: usize,
    pub no_grapple_bytes: usize,
}

/// Compute every stat for `grid` (BRMP encode included; generation time
/// is measured separately by [`build_map`]).
pub fn compute_stats(grid: &VoxelGrid) -> MapBenchStats {
    // Totals come from the shared early-exit/fast counters rather than
    // building full per-chunk stats (identical results on well-formed
    // grids: per-chunk exposed faces sum to the whole-grid count, and
    // nonempty chunks are exactly the chunks per_chunk_stats keeps).
    let chunks_dims = VoxelGrid::chunks_for_dims(grid.dims);
    let nonempty_voxels = grid.solid_count() as u64;
    let exposed_faces = grid.exposed_face_count();
    let nonempty_chunks = grid.nonempty_chunk_count();
    let (voxel_bytes, no_grapple_bytes) = grid.memory_bytes();
    MapBenchStats {
        dims: grid.dims,
        total_voxels: grid.voxels.len() as u64,
        nonempty_voxels,
        no_grapple_voxels: grid.no_grapple_flag_count() as u64,
        palette_ids_used: used_palette_ids(grid),
        total_chunks: (chunks_dims.x.max(0) as u64)
            * (chunks_dims.y.max(0) as u64)
            * (chunks_dims.z.max(0) as u64),
        chunks_dims,
        nonempty_chunks,
        exposed_faces,
        naive_tris: exposed_faces * 2,
        est_draw_calls: nonempty_chunks,
        brmp_bytes: brmp_encoded_size(grid),
        grid_memory_bytes: voxel_bytes + no_grapple_bytes,
        voxel_bytes,
        no_grapple_bytes,
    }
}

/// Render the plain-text report table for one map. Pure (no I/O), so
/// tests can assert on the content.
pub fn render_report(
    kind: MapKind,
    source: &str,
    stats: &MapBenchStats,
    generation: Duration,
) -> String {
    let d = stats.dims;
    let metres = |v: i32| (v as f32) * shared::VOXEL_SIZE;
    let palette = stats
        .palette_ids_used
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "mapbench: {} ({source})\n\
         dims (voxels x,y,z): {} x {} x {} ({:.2} x {:.2} x {:.2} m at {:.2} m/voxel)\n\
         total voxels (grid cells): {}\n\
         nonempty voxels: {}\n\
         no-grapple voxels: {}\n\
         palette ids used ({}): [{}]\n\
         chunks total ({}^3): {} ({} x {} x {})\n\
         nonempty chunks: {}\n\
         exposed faces (exact, 6-neighbourhood naive): {}\n\
         est. tris naive (faces*2): {}\n\
         note: greedy meshing (client mesh_chunk is truth) emits far fewer tris \
         than the naive count; the client crate is not imported here\n\
         est. draw calls (= nonempty chunks, 1 chunk = 1 mesh): {}\n\
         note: whole-map spawned-chunk count under the current renderer; \
         culling/streaming lowers per-frame draw calls. Compare with the \
         0B budget (under 1500 draw calls, plan.md:483) via the \
         measurement notes in docs/PERF.md\n\
         BRMP encoded size (bytes): {} (via MapData::from_grid + encode_map, name={BRMP_NAME:?}, \
         no spawns/loot, palette synthesised deterministically per used id — size estimate only)\n\
         grid memory bytes: {} (voxels {} + no_grapple {})\n\
         generation time: {} ms (construction only; excludes stats + BRMP encode)",
        kind.label(),
        d.x,
        d.y,
        d.z,
        metres(d.x),
        metres(d.y),
        metres(d.z),
        shared::VOXEL_SIZE,
        stats.total_voxels,
        stats.nonempty_voxels,
        stats.no_grapple_voxels,
        stats.palette_ids_used.len(),
        palette,
        CHUNK_SIZE,
        stats.total_chunks,
        stats.chunks_dims.x,
        stats.chunks_dims.y,
        stats.chunks_dims.z,
        stats.nonempty_chunks,
        stats.exposed_faces,
        stats.naive_tris,
        stats.est_draw_calls,
        stats.brmp_bytes,
        stats.grid_memory_bytes,
        stats.voxel_bytes,
        stats.no_grapple_bytes,
        duration_ms(generation),
    )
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

/// Render the stats as one JSON object (see `--json` in [`USAGE`]).
/// Pure (no I/O), mirroring [`render_report`]'s fields in snake_case.
pub fn render_json(
    kind: MapKind,
    source: &str,
    stats: &MapBenchStats,
    generation: Duration,
) -> String {
    let d = stats.dims;
    let metres = |v: i32| (v as f32) * shared::VOXEL_SIZE;
    let palette = stats
        .palette_ids_used
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{{\n\
         \x20 \"map\": \"{}\",\n\
         \x20 \"source\": \"{}\",\n\
         \x20 \"dims\": [{}, {}, {}],\n\
         \x20 \"dims_m\": [{:.2}, {:.2}, {:.2}],\n\
         \x20 \"total_voxels\": {},\n\
         \x20 \"nonempty_voxels\": {},\n\
         \x20 \"no_grapple_voxels\": {},\n\
         \x20 \"palette_ids_used\": [{}],\n\
         \x20 \"total_chunks\": {},\n\
         \x20 \"chunks_dims\": [{}, {}, {}],\n\
         \x20 \"nonempty_chunks\": {},\n\
         \x20 \"exposed_faces\": {},\n\
         \x20 \"naive_tris\": {},\n\
         \x20 \"est_draw_calls\": {},\n\
         \x20 \"brmp_bytes\": {},\n\
         \x20 \"grid_memory_bytes\": {},\n\
         \x20 \"voxel_bytes\": {},\n\
         \x20 \"no_grapple_bytes\": {},\n\
         \x20 \"generation_ms\": {}\n\
         }}",
        kind.label(),
        json_escape(source),
        d.x,
        d.y,
        d.z,
        metres(d.x),
        metres(d.y),
        metres(d.z),
        stats.total_voxels,
        stats.nonempty_voxels,
        stats.no_grapple_voxels,
        palette,
        stats.total_chunks,
        stats.chunks_dims.x,
        stats.chunks_dims.y,
        stats.chunks_dims.z,
        stats.nonempty_chunks,
        stats.exposed_faces,
        stats.naive_tris,
        stats.est_draw_calls,
        stats.brmp_bytes,
        stats.grid_memory_bytes,
        stats.voxel_bytes,
        stats.no_grapple_bytes,
        duration_ms(generation),
    )
}

fn duration_ms(d: Duration) -> String {
    // One decimal place is plenty for a bench printout and keeps the
    // table stable-looking across runs.
    format!("{:.1}", d.as_secs_f64() * 1000.0)
}

/// Kinds benched by the `all` CLI pseudo-kind, in order. Large400 is
/// deliberately excluded (seconds of generation + ~250 MB grid); bench
/// it explicitly with `large400`.
pub fn bench_all_kinds() -> [MapKind; 2] {
    [MapKind::Fixed, MapKind::Procedural]
}

/// One `chunk (x,y,z): nonempty=N faces=F` line per chunk (already in
/// deterministic cz,cy,cx order from [`per_chunk_stats`]), joined by
/// newlines; empty input yields an empty string.
pub fn render_chunk_lines(chunks: &[ChunkStats]) -> String {
    chunks
        .iter()
        .map(|c| {
            format!(
                "chunk ({},{},{}): nonempty={} faces={}",
                c.chunk.x, c.chunk.y, c.chunk.z, c.nonempty_voxels, c.exposed_faces
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One JSON object per chunk from [`per_chunk_stats`], for joining via
/// [`render_json_array`].
pub fn render_chunk_json_objects(chunks: &[ChunkStats]) -> Vec<String> {
    chunks
        .iter()
        .map(|c| {
            format!(
                "{{\"chunk\": [{}, {}, {}], \"nonempty_voxels\": {}, \"exposed_faces\": {}}}",
                c.chunk.x, c.chunk.y, c.chunk.z, c.nonempty_voxels, c.exposed_faces
            )
        })
        .collect()
}

/// Join per-map JSON objects into one JSON array document.
pub fn render_json_array(objects: &[String]) -> String {
    format!("[\n{}\n]", objects.join(",\n"))
}

// ---------------------------------------------------------------------------
// Headless stream-sim: documented mirror of the client chunk streamer
// ---------------------------------------------------------------------------
//
// Tools cannot import the client binary crate, so every formula below is
// mirrored by hand from `crates/client/src/chunk_stream.rs`. Client
// locations cited are for the mainline the mirror was written against:
//
// - Config derivation `config_for_view_distance` (client lines 168-182,
//   defaults 184-189): load = `ceil(view / CHUNK_WORLD_SIZE)` (min 1),
//   unload = load + 2 hysteresis chunks, LOD =
//   `[round(view/3), round(2*view/3), view]`, hysteresis 16 m, check
//   0.25 s; non-finite/zero/negative view falls back to Low 150 m
//   (`LOW_VIEW_DISTANCE_M`, client line 144). At 150 m: load 19,
//   unload 21, LOD [50, 100, 150].
// - `chunk_coord_of` (client lines 291-298): floor division by the
//   8 m chunk world size (`CHUNK_WORLD_SIZE`, lines 98-99:
//   `CHUNK_SIZE * VOXEL_SIZE` = 32 * 0.25 m).
// - `desired_chunks` (client lines 304-316): XZ-only disc
//   `dx*dx + dz*dz <= r*r` (radius clamped at 0) at `y = center.y`;
//   r=0 -> 1, r=1 -> 5, r=2 -> 13. Streaming is column-based, so Y
//   never enters the disc or the distance (`chunk_distance_xz`,
//   lines 320-324).
// - Load/unload predicates (client lines 261-279): load is inclusive
//   (`dist <= load`), unload is strict (`dist > unload`), and between
//   them (exclusive of load, inclusive of unload) neither fires: the
//   hysteresis band. Distances are XZ chunk units (f32).
// - LOD bands `lod_for_distance` (client lines 237-248): boundaries
//   inclusive at the low edge of each band: `d < a` Near,
//   `a <= d < b` Mid, `b <= d < c` Far, `d >= c` Beyond. So 50 -> Mid,
//   100 -> Far, 150 -> Beyond under [50, 100, 150].
//   `LodBand::uses_decimated_mesh` (lines 217-219): Far and Beyond
//   share the decimated category; Near/Mid are full-res. Beyond is
//   kept spawned inside the unload radius but culled by its empty
//   `VisibilityRange` `[view, view)` (lines 200-207, 228, 437-445).
// - Streaming pass order (client `stream_chunks`, lines 585-749):
//   (1) managed chunks beyond the unload radius despawn, otherwise a
//   full<->decimated category change despawns+respawns and a plain
//   band change just refreshes the visibility range; (3) missing
//   desired columns spawn for every Y layer in bounds. The pass is
//   throttled to `check_interval_s` (0.25 s, lines 547-569).
//   Chunk centres for band distances come from `chunk_center_world`
//   (lines 327-329) against the continuous camera position.
//
// Camera paths are sim inputs, not client behaviour, so they are not
// mirrored from the client — but every constant they reuse is:
// the straight path's centre y/z and the circle/diagonal paths'
// centre y are `stream_sim_chunk_coord_of` of the world centre (client
// `chunk_coord_of`, lines 291-298, via [`stream_sim_centre_chunk`]),
// and the circle radius is capped by the mirrored config's
// `load_radius_chunks` (`config_for_view_distance`, client lines
// 168-182; 19 at the Low 150 m defaults) — see
// [`stream_sim_circle_radius_chunks`]. No new magic radius is introduced.
//
// Deliberate sim divergences (documented, counts unaffected or noted):
// - Positional managed set: every in-bounds Y layer of a desired
//   column counts as managed, mesh-empty or not. The client spawns
//   only mesh-nonempty chunks — no placeholder entity — and caches
//   mesh-empty ones per mesh category (`chunk_stream.rs:805-816`;
//   spawn paths at `chunk_stream.rs:899-911`, `964-969` and
//   `1021-1031`; Startup spawn at `render.rs:1427-1431`), so
//   positional managed/decimated counts are upper bounds on spawned
//   entities. When a nonempty set is supplied ([`nonempty_chunk_set`]
//   from a built grid, or [`nonempty_chunk_set_via_voxel_at`] for
//   explicit `large400`), the sim additionally tracks the
//   nonempty-aware intersection (managed ∩ nonempty, its visible
//   subset excluding Beyond, its decimated Far+Beyond subset, and
//   spawn/despawn events restricted to the set), mirroring those
//   spawn-elsewhere semantics. The set is voxel-nonempty
//   (`per_chunk_stats` coords): exact for the decimated category —
//   a chunk "decimate-meshes empty iff it has no solid source voxel"
//   (`chunk_stream.rs:814-815`) — but an upper bound at full
//   resolution, where a fully-buried chunk meshes empty (no exposed
//   face) despite being in the set (`chunk_stream.rs:808-812`,
//   `900-902`). Category-change respawns of such a chunk (decimated
//   shell -> nothing at full res) are therefore not modelled. The
//   grid-free helper ([`stream_sim_for_dims`]) still reports the
//   nonempty-aware fields as null/skipped (`None`) for callers that
//   suppress truth entirely, but the CLI `large400` path supplies
//   the set via the `voxel_at` scan instead of building the
//   ~246 MB grid; positional counts are unaffected either way
//   because they depend only on the chunk grid derived from the
//   same dims.
// - Category changes are counted (`category_changes`) but do not fold
//   into spawn/despawn churn: the client despawn+respawn in the same
//   pass (lines 597-628) keeps the chunk managed, so load/unload
//   churn stays apples-to-apples with the hysteresis state machine.
//   Add `category_changes` for total render-event churn.
// - No upstream Startup adoption pass (client lines 639-693): the sim
//   managed set starts empty and only step 3 spawns.
// - One path entry = one throttled pass (no wall clock), and the
//   camera position is the centre of the camera chunk (reproducible;
//   the client uses its continuous camera position for band
//   distances). Band distance per chunk is then measured from that
//   centre to the chunk centre, exactly as the client measures to
//   its camera position.

/// World size of one chunk edge in metres. Mirrors
/// `CHUNK_WORLD_SIZE` (`chunk_stream.rs:98-99`).
pub const STREAM_SIM_CHUNK_WORLD_SIZE: f32 = CHUNK_SIZE as f32 * VOXEL_SIZE;

/// Low preset view distance (m). Mirrors `LOW_VIEW_DISTANCE_M`
/// (`chunk_stream.rs:144`).
pub const STREAM_SIM_LOW_VIEW_DISTANCE_M: f32 = 150.0;

/// Load-to-unload hysteresis in chunks. Mirrors `HYSTERESIS_CHUNKS`
/// (`chunk_stream.rs:147`).
const STREAM_SIM_HYSTERESIS_CHUNKS: i32 = 2;

/// Mirrored streaming configuration. Field-for-field the client's
/// `ChunkStreamConfig` (`chunk_stream.rs:118-138`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StreamSimConfig {
    /// Spawn columns within this XZ radius (chunk units).
    pub load_radius_chunks: i32,
    /// Despawn managed chunks strictly beyond this XZ radius.
    pub unload_radius_chunks: i32,
    /// LOD boundaries `[near_end, mid_end, far_end]` in metres.
    pub lod_distances_m: [f32; 3],
    /// Hysteresis in metres (informational; radii are authoritative).
    pub hysteresis_m: f32,
    /// Seconds between client streaming checks (throttle).
    pub check_interval_s: f32,
}

impl StreamSimConfig {
    /// Mirrors `config_for_view_distance` (`chunk_stream.rs:168-182`).
    pub fn for_view_distance(view_distance_m: f32) -> Self {
        let view = if view_distance_m.is_finite() && view_distance_m > 0.0 {
            view_distance_m
        } else {
            STREAM_SIM_LOW_VIEW_DISTANCE_M
        };
        let load_radius_chunks = ((view / STREAM_SIM_CHUNK_WORLD_SIZE).ceil() as i32).max(1);
        StreamSimConfig {
            load_radius_chunks,
            unload_radius_chunks: load_radius_chunks + STREAM_SIM_HYSTERESIS_CHUNKS,
            lod_distances_m: [(view / 3.0).round(), (2.0 * view / 3.0).round(), view],
            hysteresis_m: STREAM_SIM_HYSTERESIS_CHUNKS as f32 * STREAM_SIM_CHUNK_WORLD_SIZE,
            check_interval_s: 0.25,
        }
    }

    /// LOD band for a camera distance (metres) under this config.
    pub fn lod_for_distance(&self, distance_m: f32) -> StreamSimLodBand {
        stream_sim_lod_for_distance(distance_m, self.lod_distances_m)
    }

    /// Mirrors `should_load` (`chunk_stream.rs:261-263`): inclusive.
    pub fn should_load(&self, dist_chunks: f32) -> bool {
        dist_chunks <= self.load_radius_chunks as f32
    }

    /// Mirrors `should_unload` (`chunk_stream.rs:270-272`): strict.
    pub fn should_unload(&self, dist_chunks: f32) -> bool {
        dist_chunks > self.unload_radius_chunks as f32
    }

    /// Mirrors `in_hysteresis_band` (`chunk_stream.rs:277-279`).
    pub fn in_hysteresis_band(&self, dist_chunks: f32) -> bool {
        !self.should_load(dist_chunks) && !self.should_unload(dist_chunks)
    }
}

impl Default for StreamSimConfig {
    /// Low-preset defaults via the 150 m derivation, exactly as the
    /// client's `ChunkStreamConfig::default` (lines 184-189).
    fn default() -> Self {
        Self::for_view_distance(STREAM_SIM_LOW_VIEW_DISTANCE_M)
    }
}

/// Mirrored LOD band. Mirrors `LodBand` (`chunk_stream.rs:193-208`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamSimLodBand {
    Near,
    Mid,
    Far,
    Beyond,
}

impl StreamSimLodBand {
    /// Mirrors `uses_decimated_mesh` (`chunk_stream.rs:217-219`):
    /// Far and Beyond are the decimated category.
    pub fn uses_decimated_mesh(self) -> bool {
        matches!(self, StreamSimLodBand::Far | StreamSimLodBand::Beyond)
    }

    /// Mirrors `range_m` (`chunk_stream.rs:222-230`); Beyond is the
    /// empty range `(far_end, far_end)`.
    pub fn range_m(self, lod_distances_m: [f32; 3]) -> (f32, f32) {
        let [a, b, c] = lod_distances_m;
        match self {
            StreamSimLodBand::Near => (0.0, a),
            StreamSimLodBand::Mid => (a, b),
            StreamSimLodBand::Far => (b, c),
            StreamSimLodBand::Beyond => (c, c),
        }
    }
}

/// Mirrors `lod_for_distance` (`chunk_stream.rs:237-248`): boundaries
/// inclusive at the low edge of each band.
pub fn stream_sim_lod_for_distance(distance_m: f32, lod_distances_m: [f32; 3]) -> StreamSimLodBand {
    let [a, b, c] = lod_distances_m;
    if distance_m < a {
        StreamSimLodBand::Near
    } else if distance_m < b {
        StreamSimLodBand::Mid
    } else if distance_m < c {
        StreamSimLodBand::Far
    } else {
        StreamSimLodBand::Beyond
    }
}

/// Mirrors `chunk_coord_of` (`chunk_stream.rs:291-298`): floor
/// division by the chunk world size, so negatives are correct.
pub fn stream_sim_chunk_coord_of(world_pos: Vec3) -> IVec3 {
    let cell = STREAM_SIM_CHUNK_WORLD_SIZE;
    IVec3::new(
        (world_pos.x / cell).floor() as i32,
        (world_pos.y / cell).floor() as i32,
        (world_pos.z / cell).floor() as i32,
    )
}

/// Mirrors `desired_chunks` (`chunk_stream.rs:304-316`): XZ disc
/// around `center` at `y = center.y`, radius clamped at 0,
/// deterministic z-outer/x-inner ascending order.
pub fn stream_sim_desired_chunks(center: IVec3, radius_chunks: i32) -> Vec<IVec3> {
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

/// Mirrors `chunk_distance_xz` (`chunk_stream.rs:320-324`): Y ignored.
pub fn stream_sim_chunk_distance_xz(a: IVec3, b: IVec3) -> f32 {
    let dx = (a.x - b.x) as f32;
    let dz = (a.z - b.z) as f32;
    (dx * dx + dz * dz).sqrt()
}

/// Mirrors `chunk_center_world` (`chunk_stream.rs:327-329`).
pub fn stream_sim_chunk_center_world(coord: IVec3) -> Vec3 {
    (coord.as_vec3() * CHUNK_SIZE as f32 + Vec3::splat(CHUNK_SIZE as f32 * 0.5)) * VOXEL_SIZE
}

/// One simulated streaming pass (one camera chunk = one throttled
/// client pass). `managed`/`decimated` are positional entity counts
/// (all Y layers; see module divergences), `visible` excludes Beyond
/// chunks (culled by the empty visibility range), and `spawned` /
/// `despawned` are load/unload events only (category changes are
/// counted separately and keep the chunk managed). The
/// `nonempty_*` fields are the same quantities restricted to the
/// nonempty set supplied to [`simulate_stream_path`]: `Some(count)`
/// when a set was provided (an empty set yields `Some(0)`), `None`
/// when none was (dims-only path) — positional fields never change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSimStep {
    /// Camera chunk for this pass.
    pub chunk: IVec3,
    /// Managed chunk entities after this pass.
    pub managed: usize,
    /// Distinct XZ columns covered by the managed entities.
    pub managed_columns: usize,
    /// Managed chunks in the decimated category (Far + Beyond).
    pub decimated: usize,
    pub far: usize,
    pub beyond: usize,
    /// Managed chunks not culled as Beyond (`managed - beyond`).
    pub visible: usize,
    /// Load (spawn) events this pass.
    pub spawned_this_step: usize,
    /// Unload (despawn) events this pass.
    pub despawned_this_step: usize,
    /// Full<->decimated category changes this pass (client
    /// despawn+respawns in place; chunk stays managed).
    pub category_changes: usize,
    /// Managed chunks in the nonempty set (`managed ∩ nonempty`):
    /// the spawned-entity bound (client spawns no entity for
    /// mesh-empty chunks). `None` when no set was supplied.
    pub nonempty_managed: Option<usize>,
    /// `nonempty_managed` excluding Beyond (culled by the empty
    /// visibility range), i.e. `visible ∩ nonempty`.
    pub nonempty_visible: Option<usize>,
    /// `nonempty_managed` in the decimated category (Far+Beyond,
    /// per `uses_decimated_mesh`); Beyond members are spawned but
    /// culled, so this is not a subset of `nonempty_visible`.
    pub nonempty_decimated: Option<usize>,
    /// Load events this pass restricted to the nonempty set.
    pub nonempty_spawned_this_step: Option<usize>,
    /// Unload events this pass restricted to the nonempty set.
    pub nonempty_despawned_this_step: Option<usize>,
}

/// Aggregates over a simulated path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSimResult {
    pub steps: Vec<StreamSimStep>,
    pub peak_managed: usize,
    pub peak_managed_columns: usize,
    pub peak_decimated: usize,
    pub peak_far: usize,
    pub peak_beyond: usize,
    pub peak_visible: usize,
    pub total_spawned: usize,
    pub total_despawned: usize,
    /// `total_spawned + total_despawned` (load/unload churn).
    pub churn: usize,
    pub total_category_changes: usize,
    pub final_managed: usize,
    pub final_managed_columns: usize,
    pub final_decimated: usize,
    pub final_far: usize,
    pub final_beyond: usize,
    pub final_visible: usize,
    /// Aggregates of the per-step `nonempty_*` fields (see
    /// [`StreamSimStep`]); all `None` when no nonempty set was
    /// supplied, `Some(0)`-based when one was (even an empty set or
    /// an empty path).
    pub peak_nonempty_managed: Option<usize>,
    pub peak_nonempty_visible: Option<usize>,
    pub peak_nonempty_decimated: Option<usize>,
    pub total_nonempty_spawned: Option<usize>,
    pub total_nonempty_despawned: Option<usize>,
    /// `total_nonempty_spawned + total_nonempty_despawned`.
    pub nonempty_churn: Option<usize>,
    pub final_nonempty_managed: Option<usize>,
    pub final_nonempty_visible: Option<usize>,
    pub final_nonempty_decimated: Option<usize>,
}

impl StreamSimResult {
    fn empty() -> Self {
        StreamSimResult {
            steps: Vec::new(),
            peak_managed: 0,
            peak_managed_columns: 0,
            peak_decimated: 0,
            peak_far: 0,
            peak_beyond: 0,
            peak_visible: 0,
            total_spawned: 0,
            total_despawned: 0,
            churn: 0,
            total_category_changes: 0,
            final_managed: 0,
            final_managed_columns: 0,
            final_decimated: 0,
            final_far: 0,
            final_beyond: 0,
            final_visible: 0,
            peak_nonempty_managed: None,
            peak_nonempty_visible: None,
            peak_nonempty_decimated: None,
            total_nonempty_spawned: None,
            total_nonempty_despawned: None,
            nonempty_churn: None,
            final_nonempty_managed: None,
            final_nonempty_visible: None,
            final_nonempty_decimated: None,
        }
    }
}

/// Run the positional hysteresis state machine over a camera-chunk
/// path. The managed set starts empty; each path entry is one
/// throttled pass: despawn managed chunks beyond the unload radius,
/// refresh bands of the rest (counting category changes), then load
/// every in-bounds Y layer of the desired XZ disc columns not
/// already managed. `chunks_dims` clips loads to the grid (the
/// client's `0 <= coord < n_chunks` check); distances are XZ-only.
///
/// `nonempty` optionally supplies the nonempty-chunk set (see
/// [`nonempty_chunk_set`]): when `Some`, each step/result also
/// records the nonempty-aware counts (managed ∩ nonempty and its
/// visible/decimated subsets, spawn/despawn events restricted to
/// the set) mirroring the client's spawn-only-nonempty behaviour;
/// when `None` those fields stay `None` and every positional number
/// is exactly as without the set. The managed set itself is always
/// positional — only the accounting is filtered.
pub fn simulate_stream_path(
    path: &[IVec3],
    chunks_dims: IVec3,
    cfg: &StreamSimConfig,
    nonempty: Option<&HashSet<IVec3>>,
) -> StreamSimResult {
    let chunks_dims = chunks_dims.max(IVec3::ZERO);
    let mut result = StreamSimResult::empty();
    if nonempty.is_some() {
        // Truth was supplied (even for an empty set/path): seed the
        // Option aggregates at Some(0) so they never read as null.
        result.peak_nonempty_managed = Some(0);
        result.peak_nonempty_visible = Some(0);
        result.peak_nonempty_decimated = Some(0);
        result.total_nonempty_spawned = Some(0);
        result.total_nonempty_despawned = Some(0);
        result.final_nonempty_managed = Some(0);
        result.final_nonempty_visible = Some(0);
        result.final_nonempty_decimated = Some(0);
    }
    let in_nonempty = |coord: &IVec3| nonempty.is_some_and(|s| s.contains(coord));
    let mut managed: HashMap<IVec3, StreamSimLodBand> = HashMap::new();
    for &camera_chunk in path {
        let camera_pos = stream_sim_chunk_center_world(camera_chunk);
        let mut spawned = 0usize;
        let mut despawned = 0usize;
        let mut nonempty_spawned = 0usize;
        let mut nonempty_despawned = 0usize;
        let mut category_changes = 0usize;
        // Pass step 1 (client lines 585-637): unload first, then band
        // refresh / category-change accounting for the survivors.
        let existing: Vec<IVec3> = managed.keys().copied().collect();
        for coord in existing {
            let dist_chunks = stream_sim_chunk_distance_xz(coord, camera_chunk);
            if cfg.should_unload(dist_chunks) {
                managed.remove(&coord);
                despawned += 1;
                if in_nonempty(&coord) {
                    nonempty_despawned += 1;
                }
                continue;
            }
            let dist_m = (stream_sim_chunk_center_world(coord) - camera_pos).length();
            let band = cfg.lod_for_distance(dist_m);
            let old = managed[&coord];
            if band.uses_decimated_mesh() != old.uses_decimated_mesh() {
                category_changes += 1;
            }
            managed.insert(coord, band);
        }
        // Pass step 3 (client lines 704-749): spawn missing desired
        // columns, every Y layer in bounds. Positional: no mesh-empty
        // suppression (see divergences above).
        for column in stream_sim_desired_chunks(camera_chunk, cfg.load_radius_chunks) {
            if column.x < 0
                || column.z < 0
                || column.x >= chunks_dims.x
                || column.z >= chunks_dims.z
            {
                continue;
            }
            for cy in 0..chunks_dims.y {
                let coord = IVec3::new(column.x, cy, column.z);
                if managed.contains_key(&coord) {
                    continue;
                }
                let dist_m = (stream_sim_chunk_center_world(coord) - camera_pos).length();
                managed.insert(coord, cfg.lod_for_distance(dist_m));
                spawned += 1;
                if in_nonempty(&coord) {
                    nonempty_spawned += 1;
                }
            }
        }
        let mut far = 0usize;
        let mut beyond = 0usize;
        let mut nonempty_managed = 0usize;
        let mut nonempty_visible = 0usize;
        let mut nonempty_decimated = 0usize;
        let mut columns: HashSet<(i32, i32)> = HashSet::new();
        for (coord, band) in &managed {
            columns.insert((coord.x, coord.z));
            match band {
                StreamSimLodBand::Far => far += 1,
                StreamSimLodBand::Beyond => beyond += 1,
                _ => {}
            }
            if in_nonempty(coord) {
                nonempty_managed += 1;
                match band {
                    // Far is visible (range [100,150) m at Low) and
                    // decimated; Beyond is decimated but culled by
                    // its empty range; Near/Mid are visible only.
                    StreamSimLodBand::Far => {
                        nonempty_visible += 1;
                        nonempty_decimated += 1;
                    }
                    StreamSimLodBand::Beyond => nonempty_decimated += 1,
                    _ => nonempty_visible += 1,
                }
            }
        }
        let decimated = far + beyond;
        let visible = managed.len() - beyond;
        let step = StreamSimStep {
            chunk: camera_chunk,
            managed: managed.len(),
            managed_columns: columns.len(),
            decimated,
            far,
            beyond,
            visible,
            spawned_this_step: spawned,
            despawned_this_step: despawned,
            category_changes,
            nonempty_managed: nonempty.map(|_| nonempty_managed),
            nonempty_visible: nonempty.map(|_| nonempty_visible),
            nonempty_decimated: nonempty.map(|_| nonempty_decimated),
            nonempty_spawned_this_step: nonempty.map(|_| nonempty_spawned),
            nonempty_despawned_this_step: nonempty.map(|_| nonempty_despawned),
        };
        result.peak_managed = result.peak_managed.max(step.managed);
        result.peak_managed_columns = result.peak_managed_columns.max(step.managed_columns);
        result.peak_decimated = result.peak_decimated.max(step.decimated);
        result.peak_far = result.peak_far.max(step.far);
        result.peak_beyond = result.peak_beyond.max(step.beyond);
        result.peak_visible = result.peak_visible.max(step.visible);
        result.total_spawned += spawned;
        result.total_despawned += despawned;
        result.total_category_changes += category_changes;
        result.final_managed = step.managed;
        result.final_managed_columns = step.managed_columns;
        result.final_decimated = step.decimated;
        result.final_far = step.far;
        result.final_beyond = step.beyond;
        result.final_visible = step.visible;
        if nonempty.is_some() {
            result.peak_nonempty_managed = Some(
                result
                    .peak_nonempty_managed
                    .unwrap_or(0)
                    .max(step.nonempty_managed.unwrap_or(0)),
            );
            result.peak_nonempty_visible = Some(
                result
                    .peak_nonempty_visible
                    .unwrap_or(0)
                    .max(step.nonempty_visible.unwrap_or(0)),
            );
            result.peak_nonempty_decimated = Some(
                result
                    .peak_nonempty_decimated
                    .unwrap_or(0)
                    .max(step.nonempty_decimated.unwrap_or(0)),
            );
            result.total_nonempty_spawned =
                Some(result.total_nonempty_spawned.unwrap_or(0) + nonempty_spawned);
            result.total_nonempty_despawned =
                Some(result.total_nonempty_despawned.unwrap_or(0) + nonempty_despawned);
            result.final_nonempty_managed = step.nonempty_managed;
            result.final_nonempty_visible = step.nonempty_visible;
            result.final_nonempty_decimated = step.nonempty_decimated;
        }
        result.steps.push(step);
    }
    result.churn = result.total_spawned + result.total_despawned;
    result.nonempty_churn = match (
        result.total_nonempty_spawned,
        result.total_nonempty_despawned,
    ) {
        (Some(s), Some(d)) => Some(s + d),
        _ => None,
    };
    result
}

/// Camera path sampled by `--stream-sim` (`--stream-sim-path`).
/// `Straight` is the original centre-row walk and the default when
/// the flag is absent; `Circle` is the closed-loop walk and
/// `Diagonal` the main-diagonal walk below.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamSimPathKind {
    /// Centre-row walk along +x ([`stream_sim_camera_path`]).
    #[default]
    Straight,
    /// Closed circular loop ([`stream_sim_circle_path_chunks`]).
    Circle,
    /// Main-diagonal walk ([`stream_sim_diagonal_path_chunks`]).
    Diagonal,
}

impl StreamSimPathKind {
    /// CLI / JSON label (`straight` / `circle` / `diagonal`).
    pub fn label(self) -> &'static str {
        match self {
            StreamSimPathKind::Straight => "straight",
            StreamSimPathKind::Circle => "circle",
            StreamSimPathKind::Diagonal => "diagonal",
        }
    }

    /// Parse a `--stream-sim-path` value. `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "straight" => Some(StreamSimPathKind::Straight),
            "circle" => Some(StreamSimPathKind::Circle),
            "diagonal" => Some(StreamSimPathKind::Diagonal),
            _ => None,
        }
    }
}

/// Chunk containing the world centre of a grid of `grid_dims`
/// (`chunk_coord_of` of `dims * VOXEL_SIZE / 2`, mirroring the
/// client's `chunk_stream.rs:291-298`), clamped into `chunks`.
/// The straight path has always flown at this chunk's y/z; factoring
/// it out keeps circle and straight heights identical on the same
/// map (camera y feeds the LOD band distances, so a different y
/// would make the two paths incomparable). Callers must pass
/// positive `chunks` (both path builders check first).
fn stream_sim_centre_chunk(grid_dims: IVec3, chunks: IVec3) -> IVec3 {
    let centre_world = Vec3::new(
        grid_dims.x.max(0) as f32 * VOXEL_SIZE * 0.5,
        grid_dims.y.max(0) as f32 * VOXEL_SIZE * 0.5,
        grid_dims.z.max(0) as f32 * VOXEL_SIZE * 0.5,
    );
    let centre_chunk = stream_sim_chunk_coord_of(centre_world);
    IVec3::new(
        centre_chunk.x.clamp(0, chunks.x - 1),
        centre_chunk.y.clamp(0, chunks.y - 1),
        centre_chunk.z.clamp(0, chunks.z - 1),
    )
}

/// Camera-chunk path for a grid: chunk x = `0..chunks_x` in 1-chunk
/// steps along +x, at the map centre in y/z. Centre y/z is the chunk
/// containing the world centre of the grid (`chunk_coord_of` of
/// `dims * VOXEL_SIZE / 2`), matching how the client derives the
/// camera chunk from a world position. Empty for non-positive dims.
pub fn stream_sim_camera_path(grid_dims: IVec3) -> Vec<IVec3> {
    let chunks = VoxelGrid::chunks_for_dims(grid_dims);
    if chunks.x <= 0 || chunks.y <= 0 || chunks.z <= 0 {
        return Vec::new();
    }
    let centre_chunk = stream_sim_centre_chunk(grid_dims, chunks);
    (0..chunks.x)
        .map(|x| IVec3::new(x, centre_chunk.y, centre_chunk.z))
        .collect()
}

/// Centre chunk of the circular path. X/Z are the chunk-grid midpoint
/// (`chunks_x / 2`, `chunks_z / 2`, integer division — the circle
/// lies in the XZ plane, so its centre is that plane's midpoint);
/// Y mirrors the straight path's centre-row height
/// ([`stream_sim_centre_chunk`].y, the world-centre chunk clamped
/// into bounds) so circle/straight LOD distances stay comparable.
/// On every built map (fixed/procedural 256x40x256, large400
/// 1600x48x1600 voxels) the X/Z midpoint also equals the
/// world-centre chunk the straight path uses — e.g. large400
/// centre (25, 0, 25) — while Y is the one axis where the naive
/// `chunks_y / 2` (= 1 on those maps) would *not* mirror straight.
fn stream_sim_circle_centre_chunk(grid_dims: IVec3, chunks: IVec3) -> IVec3 {
    IVec3::new(
        chunks.x / 2,
        stream_sim_centre_chunk(grid_dims, chunks).y,
        chunks.z / 2,
    )
}

/// CLI circle radius (chunks) for `grid_dims` under the mirrored
/// streaming config `cfg`:
///
/// `min(cfg.load_radius_chunks, (min(chunks_x, chunks_z) - 1) / 2)`
///
/// `cfg` is the same config the sim itself runs under
/// ([`StreamSimConfig::for_view_distance`], client
/// `config_for_view_distance` `chunk_stream.rs:168-182`; the CLI
/// uses the Low 150 m defaults, so `load_radius_chunks = 19`), never
/// a new magic number — a caller passing a different view distance
/// gets a proportionally capped circle. The grid cap keeps
/// `centre ± radius` inside the chunk grid on the limiting axis, so
/// CLI circles never need clamping (the pure builder below still
/// clamps for direct callers). Returns 0 when either chunk axis has
/// <= 2 chunks (or dims are non-positive): the circle then
/// degenerates to the single centre step documented on
/// [`stream_sim_circle_path_chunks`].
pub fn stream_sim_circle_radius_chunks(grid_dims: IVec3, cfg: &StreamSimConfig) -> i32 {
    let chunks = VoxelGrid::chunks_for_dims(grid_dims);
    if chunks.x <= 0 || chunks.y <= 0 || chunks.z <= 0 {
        return 0;
    }
    let grid_cap = (chunks.x.min(chunks.z) - 1) / 2;
    cfg.load_radius_chunks.max(0).min(grid_cap).max(0)
}

/// Closed circular camera path over `grid_dims` at `radius_chunks`:
/// `ceil(2*pi*R)` steps sampled at 1-chunk arc length (step `i` at
/// angle `i / R` radians, offset
/// `(round(cos(angle) * R), round(sin(angle) * R))` from the centre
/// chunk — see [`stream_sim_circle_centre_chunk`] — clamped into the
/// grid's chunk bounds). Pure and deterministic (f32 trig, no env).
///
/// Invariants (pinned by tests for the CLI-relevant radii 1..=19,
/// i.e. every radius [`stream_sim_circle_radius_chunks`] can return
/// under the Low defaults): consecutive steps differ by at most 1
/// chunk per axis (the real-valued offset moves < 1 chunk per
/// coordinate per arc step — `2R*sin(1/(2R)) < 1` — so rounding it
/// to the chunk grid, and clamping, keep the integer step <= 1),
/// and the loop closes — the last step is
/// equal or adjacent (<= 1 chunk per axis) to the first, because the
/// next hypothetical step would land within `1/R` radians of the
/// starting angle. Rounding to the chunk grid may repeat a chunk
/// for a step (diff 0, still within the bound); a repeated entry is
/// simply a second streaming pass at the same camera chunk.
///
/// Degenerate cases: non-positive dims yield an empty path (as the
/// straight path); `radius_chunks <= 0` yields the single centre
/// step. The CLI reaches the radius-0 case on tiny grids via
/// [`stream_sim_circle_radius_chunks`] and keeps it (rather than
/// silently falling back to a straight walk under a `circle` label).
pub fn stream_sim_circle_path_chunks(grid_dims: IVec3, radius_chunks: i32) -> Vec<IVec3> {
    let chunks = VoxelGrid::chunks_for_dims(grid_dims);
    if chunks.x <= 0 || chunks.y <= 0 || chunks.z <= 0 {
        return Vec::new();
    }
    let centre = stream_sim_circle_centre_chunk(grid_dims, chunks);
    if radius_chunks <= 0 {
        return vec![centre];
    }
    let radius = radius_chunks as f32;
    let steps = ((2.0 * std::f32::consts::PI * radius).ceil() as i32).max(1);
    (0..steps)
        .map(|step| {
            let angle = step as f32 / radius;
            let dx = (angle.cos() * radius).round() as i32;
            let dz = (angle.sin() * radius).round() as i32;
            IVec3::new(
                (centre.x + dx).clamp(0, chunks.x - 1),
                centre.y,
                (centre.z + dz).clamp(0, chunks.z - 1),
            )
        })
        .collect()
}

/// Main-diagonal camera path over `grid_dims`: the camera chunk
/// walks from `(0, centre_y, 0)` to `(chunks_x - 1, centre_y,
/// chunks_z - 1)` in single-chunk steps advancing x and z together.
/// `centre_y` mirrors the straight/circle centre-row height
/// ([`stream_sim_centre_chunk`].y, the world-centre chunk via the
/// [`stream_sim_chunk_coord_of`] mirror of the client's
/// `chunk_coord_of`), so LOD band distances stay comparable across
/// paths on the same map. Pure and deterministic (integer
/// arithmetic, no env).
///
/// Step formula (Bresenham-style rounding): with
/// `steps = max(chunks_x, chunks_z)`, step `i` (`0 <= i < steps`) is
/// at `x = round(i * (chunks_x - 1) / (steps - 1))` and
/// `z = round(i * (chunks_z - 1) / (steps - 1))`, rounding half up,
/// computed in integers as `(2*numerator + denom) / (2*denom)` with
/// `numerator = i * (extent - 1)` and `denom = steps - 1`. The axis
/// attaining `steps` therefore advances by exactly 1 per step
/// (`x = i` when `chunks_x >= chunks_z`), the other by 0 or 1, so
/// consecutive steps differ by at most 1 chunk per axis, never
/// repeat a chunk and never move backwards on either axis. Length
/// is exactly `steps = max(chunks_x, chunks_z)`.
///
/// Degenerate cases: non-positive dims yield an empty path (as the
/// straight/circle paths); a 1x1 chunk grid (`steps == 1`) yields
/// the single step `(0, centre_y, 0)` — handled explicitly because
/// the formula's `steps - 1` denominator would be zero.
pub fn stream_sim_diagonal_path_chunks(grid_dims: IVec3) -> Vec<IVec3> {
    let chunks = VoxelGrid::chunks_for_dims(grid_dims);
    if chunks.x <= 0 || chunks.y <= 0 || chunks.z <= 0 {
        return Vec::new();
    }
    let centre_y = stream_sim_centre_chunk(grid_dims, chunks).y;
    let steps = chunks.x.max(chunks.z);
    if steps == 1 {
        return vec![IVec3::new(0, centre_y, 0)];
    }
    let denom = i64::from(steps - 1);
    // Round half up of `i * (extent - 1) / denom` in integers:
    // floor((2*numerator + denom) / (2*denom)) for numerator >= 0.
    let coord = |i: i32, extent: i32| -> i32 {
        let numerator = i64::from(i) * i64::from(extent - 1);
        ((2 * numerator + denom) / (2 * denom)) as i32
    };
    (0..steps)
        .map(|i| IVec3::new(coord(i, chunks.x), centre_y, coord(i, chunks.z)))
        .collect()
}

/// Camera path for `path_kind` under `cfg`: straight is
/// [`stream_sim_camera_path`] unchanged; circle derives its radius
/// from `cfg` via [`stream_sim_circle_radius_chunks`] (single
/// centre step when that radius is 0 on a tiny grid); diagonal is
/// [`stream_sim_diagonal_path_chunks`] and ignores `cfg`.
pub fn stream_sim_camera_path_for_kind(
    grid_dims: IVec3,
    cfg: &StreamSimConfig,
    path_kind: StreamSimPathKind,
) -> Vec<IVec3> {
    match path_kind {
        StreamSimPathKind::Straight => stream_sim_camera_path(grid_dims),
        StreamSimPathKind::Circle => stream_sim_circle_path_chunks(
            grid_dims,
            stream_sim_circle_radius_chunks(grid_dims, cfg),
        ),
        StreamSimPathKind::Diagonal => stream_sim_diagonal_path_chunks(grid_dims),
    }
}

/// Grid dims for stream-simming `kind` without building its grid.
/// The positional sim needs only the chunk grid derived from these
/// dims, so explicit kinds answer from the same shared constants
/// [`build_map_for_kind`] generates from:
///
/// - `Fixed` -> [`TEST_MAP_DIMS`] (`build_test_map`),
/// - `Procedural` -> `shared::mapgen::MAP_DIMS` (`generate_test_map`),
/// - `Large400` -> `shared::mapgen::LARGE_MAP_DIMS`
///   (`generate_large_map`).
///
/// `Active` returns `None`: its grid is selected by env (`BR_MAP_FILE`
/// / `BR_MAP`) at build time and has no dims const, so stream-sim on
/// `active` must build the grid via [`build_map`]. The CLI stream-sim
/// path uses this dims-only route (no grid built) only for
/// `Large400`, pairing these dims with a
/// [`nonempty_chunk_set_via_voxel_at`] scan for truth (building its
/// ~246 MB grid just for truth defeats the point); for
/// `Fixed`/`Procedural` it builds the cheap grid so the
/// nonempty-aware fields carry truth. This function remains the
/// positional-only dims source for callers/tests that want it.
/// Pure: no env reads, no allocation beyond the returned dims.
pub fn sim_dims_for_kind(kind: MapKind) -> Option<IVec3> {
    match kind {
        MapKind::Fixed => Some(TEST_MAP_DIMS),
        MapKind::Procedural => Some(shared::mapgen::MAP_DIMS),
        MapKind::Large400 => Some(shared::mapgen::LARGE_MAP_DIMS),
        MapKind::Active => None,
    }
}

/// Report-header source label for the dims-only stream-sim path of
/// `kind` (`None` for `Active`, which builds its grid instead). Names
/// the dims const the sim sized itself from, so the report never
/// claims a grid was built when none was.
pub fn sim_dims_source_label(kind: MapKind) -> Option<&'static str> {
    match kind {
        MapKind::Fixed => Some("shared::TEST_MAP_DIMS (dims-only; no grid built)"),
        MapKind::Procedural => Some("shared::mapgen::MAP_DIMS (dims-only; no grid built)"),
        MapKind::Large400 => Some("shared::mapgen::LARGE_MAP_DIMS (dims-only; no grid built)"),
        MapKind::Active => None,
    }
}

/// Stream-sim over one grid's dims: positional sim along the
/// report's camera path (straight centre-row by default), plus
/// ground-truth chunk totals.
/// `nonempty_chunks` is `Some(nonempty_chunk_count(grid))` — the count
/// `per_chunk_stats` keeps (see `compute_stats`) — and the result
/// carries the full nonempty-aware fields from
/// [`nonempty_chunk_set`] (built via `per_chunk_stats`, face counting
/// included). See [`stream_sim_for_dims`] for the grid-free variant;
/// both share one core, so positional results for the same dims are
/// identical and only the ground-truth fields differ.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSimGridReport {
    pub chunks_dims: IVec3,
    pub total_chunks: u64,
    /// Nonempty-chunk ground truth: from a built grid
    /// ([`stream_sim_for_grid`]) or, for explicit `large400`, from
    /// the grid-free `voxel_at` scan (see
    /// [`nonempty_chunk_set_via_voxel_at`]); `None` only on the
    /// truth-suppressed [`stream_sim_for_dims`] path. Rendered as
    /// `null`/skipped when `None`; every other field is present on
    /// all paths. The result's `nonempty_*` fields follow the same
    /// rule: numbers whenever a truth set was supplied, `null`
    /// otherwise.
    pub nonempty_chunks: Option<u64>,
    /// Camera path actually walked (straight centre-row by default,
    /// circle loop when [`StreamSimPathKind::Circle`] was selected,
    /// main diagonal when [`StreamSimPathKind::Diagonal`] was).
    pub path: Vec<IVec3>,
    /// Which camera path `path` is. `Straight` for the original
    /// builders ([`stream_sim_for_grid`] / [`stream_sim_for_dims`]).
    pub path_kind: StreamSimPathKind,
    /// Circle radius (chunks) when `path_kind` is `Circle`
    /// (`Some(0)` on the tiny-grid single-centre-step fallback);
    /// `None` for straight and diagonal.
    pub path_radius_chunks: Option<i32>,
    /// Whether the caller selected the path explicitly (CLI
    /// `--stream-sim-path`, or the `*_with_path_kind` builders).
    /// Controls one legacy-compatibility detail in the JSON
    /// renderer: the additive summary `"path"` field is emitted only
    /// when this is set (or the path is non-default: circle/diagonal),
    /// so output with the flag absent stays byte-identical to the
    /// pre-circle shape.
    pub path_explicit: bool,
    pub result: StreamSimResult,
}

fn stream_sim_report_for_dims(
    grid_dims: IVec3,
    cfg: &StreamSimConfig,
    nonempty_chunks: Option<u64>,
    nonempty: Option<&HashSet<IVec3>>,
    path_kind: StreamSimPathKind,
    path_explicit: bool,
) -> StreamSimGridReport {
    let chunks_dims = VoxelGrid::chunks_for_dims(grid_dims);
    let total_chunks = (chunks_dims.x.max(0) as u64)
        * (chunks_dims.y.max(0) as u64)
        * (chunks_dims.z.max(0) as u64);
    let path = stream_sim_camera_path_for_kind(grid_dims, cfg, path_kind);
    let path_radius_chunks = match path_kind {
        StreamSimPathKind::Straight | StreamSimPathKind::Diagonal => None,
        StreamSimPathKind::Circle => Some(stream_sim_circle_radius_chunks(grid_dims, cfg)),
    };
    let result = simulate_stream_path(&path, chunks_dims, cfg, nonempty);
    StreamSimGridReport {
        chunks_dims,
        total_chunks,
        nonempty_chunks,
        path,
        path_kind,
        path_radius_chunks,
        path_explicit,
        result,
    }
}

fn stream_sim_for_grid_inner(
    grid: &VoxelGrid,
    cfg: &StreamSimConfig,
    path_kind: StreamSimPathKind,
    path_explicit: bool,
) -> StreamSimGridReport {
    let set = nonempty_chunk_set(grid);
    let truth = set.len() as u64;
    debug_assert_eq!(truth, nonempty_chunk_count(grid));
    stream_sim_report_for_dims(
        grid.dims,
        cfg,
        Some(truth),
        Some(&set),
        path_kind,
        path_explicit,
    )
}

/// Build the [`StreamSimGridReport`] for `grid` under `cfg` (grid
/// path: reports nonempty ground truth — the count plus the full
/// nonempty-aware fields from [`nonempty_chunk_set`]). Straight
/// centre-row path, not explicit — the original behaviour and
/// output shape, unchanged.
pub fn stream_sim_for_grid(grid: &VoxelGrid, cfg: &StreamSimConfig) -> StreamSimGridReport {
    stream_sim_for_grid_inner(grid, cfg, StreamSimPathKind::Straight, false)
}

/// [`stream_sim_for_grid`] along an explicitly selected camera path
/// (`path_explicit = true`; see [`StreamSimGridReport`]). Positional
/// results for `Straight` are identical to [`stream_sim_for_grid`].
pub fn stream_sim_for_grid_with_path_kind(
    grid: &VoxelGrid,
    cfg: &StreamSimConfig,
    path_kind: StreamSimPathKind,
) -> StreamSimGridReport {
    stream_sim_for_grid_inner(grid, cfg, path_kind, true)
}

/// Build the [`StreamSimGridReport`] for raw `grid_dims` under `cfg`
/// without any grid existing and without truth (positional-only
/// path): the positional sim is identical to
/// [`stream_sim_for_grid`] on a grid of the same dims, but
/// `nonempty_chunks` and the result's `nonempty_*` fields are
/// `None` (null/skipped in reports) because no truth set was
/// supplied. Explicit `large400` in the CLI no longer uses this
/// variant — it supplies the scan-derived set via
/// `stream_sim_report_for_dims` instead (see
/// `stream_sim_source_and_report`).
pub fn stream_sim_for_dims(grid_dims: IVec3, cfg: &StreamSimConfig) -> StreamSimGridReport {
    stream_sim_report_for_dims(
        grid_dims,
        cfg,
        None,
        None,
        StreamSimPathKind::Straight,
        false,
    )
}

/// [`stream_sim_for_dims`] along an explicitly selected camera path
/// (`path_explicit = true`; see [`StreamSimGridReport`]). The circle
/// radius derives from `cfg` via [`stream_sim_circle_radius_chunks`];
/// the diagonal path ignores `cfg`.
pub fn stream_sim_for_dims_with_path_kind(
    grid_dims: IVec3,
    cfg: &StreamSimConfig,
    path_kind: StreamSimPathKind,
) -> StreamSimGridReport {
    stream_sim_report_for_dims(grid_dims, cfg, None, None, path_kind, true)
}

fn stream_sim_lod_list(cfg: &StreamSimConfig) -> String {
    cfg.lod_distances_m
        .iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// `Option<usize>` as a report scalar: the number, or `null` when
/// no nonempty set was supplied (dims-only path). Shared by the
/// text and JSON stream-sim renderers so `None` reads identically.
fn stream_sim_opt_usize(v: Option<usize>) -> String {
    match v {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    }
}

/// Render the plain-text stream-sim report: header, one line per
/// step, then an aggregate footer (mirroring `--chunks` style).
/// Pure (no I/O), so tests can assert on the content.
pub fn render_stream_sim_text(
    kind: MapKind,
    source: &str,
    report: &StreamSimGridReport,
    cfg: &StreamSimConfig,
) -> String {
    let r = &report.result;
    let mut out = format!(
        "mapbench stream-sim: {} ({source})\n\
         config (mirrored chunk_stream Low 150 m): load_radius_chunks={} \
         unload_radius_chunks={} lod_distances_m=[{}] hysteresis_m={} \
         check_interval_s={} chunk_world_size_m={}\n",
        kind.label(),
        cfg.load_radius_chunks,
        cfg.unload_radius_chunks,
        stream_sim_lod_list(cfg),
        cfg.hysteresis_m,
        cfg.check_interval_s,
        STREAM_SIM_CHUNK_WORLD_SIZE,
    );
    // Path line: straight wording is the original byte-for-byte
    // (explicit-straight text output is identical to absent-flag
    // output); circle describes the closed loop and diagonal the
    // main-diagonal walk instead. Aggregate footers below are shared
    // unchanged for all kinds.
    match report.path_kind {
        StreamSimPathKind::Straight => match (report.path.first(), report.path.last()) {
            (Some(first), Some(last)) => {
                out.push_str(&format!(
                    "path: camera chunk x={}..={} step 1 chunk along +x at centre (y={}, z={}); \
                     camera pos = camera chunk centre\n",
                    first.x, last.x, first.y, first.z
                ));
            }
            _ => out.push_str("path: empty (no chunks)\n"),
        },
        StreamSimPathKind::Circle => match report.path.first() {
            Some(first) => {
                let radius = report.path_radius_chunks.unwrap_or(0);
                if radius <= 0 {
                    out.push_str(&format!(
                        "path: camera chunk circle radius_chunks=0 single centre step ({},{},{}); \
                         camera pos = camera chunk centre\n",
                        first.x, first.y, first.z
                    ));
                } else {
                    out.push_str(&format!(
                        "path: camera chunk circle radius_chunks={} steps={} closed loop at \
                         centre-row y={}; camera pos = camera chunk centre\n",
                        radius,
                        report.path.len(),
                        first.y
                    ));
                }
            }
            None => out.push_str("path: empty (no chunks)\n"),
        },
        StreamSimPathKind::Diagonal => match (report.path.first(), report.path.last()) {
            (Some(first), Some(last)) => {
                out.push_str(&format!(
                    "path: camera chunk diagonal ({},{},{})..=({},{},{}) steps={} main diagonal at \
                     centre-row y={}; camera pos = camera chunk centre\n",
                    first.x,
                    first.y,
                    first.z,
                    last.x,
                    last.y,
                    last.z,
                    report.path.len(),
                    first.y
                ));
            }
            _ => out.push_str("path: empty (no chunks)\n"),
        },
    }
    // Ground truth when a truth set was supplied (grid path or
    // large400 voxel_at scan); null/skipped only when none was
    // (see StreamSimGridReport).
    let nonempty = match report.nonempty_chunks {
        Some(n) => format!("{n} (ground truth)"),
        None => "null (skipped: dims-only, no grid built)".to_string(),
    };
    out.push_str(&format!(
        "chunks_dims: {} x {} x {} total_chunks={} nonempty_chunks={nonempty}\n",
        report.chunks_dims.x, report.chunks_dims.y, report.chunks_dims.z, report.total_chunks,
    ));
    for (i, s) in r.steps.iter().enumerate() {
        out.push_str(&format!(
            "step {i}: chunk ({},{},{}) managed={} managed_columns={} decimated={} \
             far={} beyond={} visible={} spawned_this_step={} despawned_this_step={} \
             category_changes={} nonempty_managed={} nonempty_visible={} \
             nonempty_decimated={} nonempty_spawned_this_step={} \
             nonempty_despawned_this_step={}\n",
            s.chunk.x,
            s.chunk.y,
            s.chunk.z,
            s.managed,
            s.managed_columns,
            s.decimated,
            s.far,
            s.beyond,
            s.visible,
            s.spawned_this_step,
            s.despawned_this_step,
            s.category_changes,
            stream_sim_opt_usize(s.nonempty_managed),
            stream_sim_opt_usize(s.nonempty_visible),
            stream_sim_opt_usize(s.nonempty_decimated),
            stream_sim_opt_usize(s.nonempty_spawned_this_step),
            stream_sim_opt_usize(s.nonempty_despawned_this_step),
        ));
    }
    out.push_str(&format!(
        "stream-sim steps: {} peak managed: {} peak managed_columns: {} \
         peak decimated: {} peak visible: {} total spawned: {} total despawned: {} \
         churn (spawn+despawn): {} category changes: {} final managed: {} \
         final decimated: {} final visible: {}\n",
        r.steps.len(),
        r.peak_managed,
        r.peak_managed_columns,
        r.peak_decimated,
        r.peak_visible,
        r.total_spawned,
        r.total_despawned,
        r.churn,
        r.total_category_changes,
        r.final_managed,
        r.final_decimated,
        r.final_visible,
    ));
    // Nonempty-aware summary (second footer line): numbers when a
    // nonempty set was supplied, null/skipped when none was.
    if r.peak_nonempty_managed.is_some() {
        out.push_str(&format!(
            "nonempty-aware: peak nonempty managed: {} peak nonempty visible: {} \
             peak nonempty decimated: {} total nonempty spawned: {} \
             total nonempty despawned: {} nonempty churn (spawn+despawn): {} \
             final nonempty managed: {} final nonempty visible: {} \
             final nonempty decimated: {}\n",
            stream_sim_opt_usize(r.peak_nonempty_managed),
            stream_sim_opt_usize(r.peak_nonempty_visible),
            stream_sim_opt_usize(r.peak_nonempty_decimated),
            stream_sim_opt_usize(r.total_nonempty_spawned),
            stream_sim_opt_usize(r.total_nonempty_despawned),
            stream_sim_opt_usize(r.nonempty_churn),
            stream_sim_opt_usize(r.final_nonempty_managed),
            stream_sim_opt_usize(r.final_nonempty_visible),
            stream_sim_opt_usize(r.final_nonempty_decimated),
        ));
    } else {
        out.push_str(
            "nonempty-aware: null (skipped: dims-only, no grid built; nonempty set unavailable)\n",
        );
    }
    out.push_str(
        "note: managed/decimated are positional upper bounds (all Y layers, mesh-empty \
         chunks included; the client spawns only mesh-nonempty chunks). The nonempty-aware \
         line intersects with the voxel-nonempty set (per_chunk_stats coords): exact for \
         the decimated category, still an upper bound at full resolution (a fully-buried \
         chunk meshes empty full-res but is in the set). decimated = Far+Beyond \
         (uses_decimated_mesh); visible excludes Beyond (empty VisibilityRange culled). \
         category_changes are client full<->decimated in-place respawns, not load/unload churn",
    );
    out
}

/// Render one stream-sim report as a JSON object (see `--json`):
/// config, per-step array, and summary aggregates. Pure (no I/O).
/// `nonempty_chunks` and every `nonempty_*` field are numbers
/// whenever a truth set was supplied — the grid path
/// (`fixed`/`procedural`/`active`) and explicit `large400` (via
/// the `voxel_at` scan) alike — and `null` only on the
/// truth-suppressed [`stream_sim_for_dims`] path. The keys are
/// always present, so the schema is stable apart from those
/// nullable fields — with one documented additive exception: when
/// the camera path was selected explicitly (CLI
/// `--stream-sim-path`, or the `*_with_path_kind` builders) or is
/// non-default (circle/diagonal), the summary gains a first
/// `"path": "circle"|"diagonal"|"straight"` key. With the flag
/// absent the straight JSON is byte-identical to the pre-circle
/// shape (no `path` key).
pub fn render_stream_sim_json(
    kind: MapKind,
    source: &str,
    report: &StreamSimGridReport,
    cfg: &StreamSimConfig,
) -> String {
    let r = &report.result;
    let steps = r
        .steps
        .iter()
        .map(|s| {
            format!(
                "    {{\"chunk\": [{}, {}, {}], \"managed\": {}, \"managed_columns\": {}, \
                 \"decimated\": {}, \"far\": {}, \"beyond\": {}, \"visible\": {}, \
                 \"spawned_this_step\": {}, \"despawned_this_step\": {}, \
                 \"category_changes\": {}, \"nonempty_managed\": {}, \
                 \"nonempty_visible\": {}, \"nonempty_decimated\": {}, \
                 \"nonempty_spawned_this_step\": {}, \
                 \"nonempty_despawned_this_step\": {}}}",
                s.chunk.x,
                s.chunk.y,
                s.chunk.z,
                s.managed,
                s.managed_columns,
                s.decimated,
                s.far,
                s.beyond,
                s.visible,
                s.spawned_this_step,
                s.despawned_this_step,
                s.category_changes,
                stream_sim_opt_usize(s.nonempty_managed),
                stream_sim_opt_usize(s.nonempty_visible),
                stream_sim_opt_usize(s.nonempty_decimated),
                stream_sim_opt_usize(s.nonempty_spawned_this_step),
                stream_sim_opt_usize(s.nonempty_despawned_this_step),
            )
        })
        .collect::<Vec<_>>()
        .join(",\n");
    // Nullable ground truth: number when a truth set was supplied,
    // null only when none was.
    let nonempty_chunks = match report.nonempty_chunks {
        Some(n) => n.to_string(),
        None => "null".to_string(),
    };
    // Additive summary key (see doc comment): present only for an
    // explicitly selected path or a non-default path (circle/diagonal),
    // absent (empty string, byte-identical legacy shape) for the default
    // straight path.
    let path_field = if report.path_explicit || report.path_kind != StreamSimPathKind::Straight {
        format!("\"path\": \"{}\", ", report.path_kind.label())
    } else {
        String::new()
    };
    format!(
        "{{\n\
         \x20 \"map\": \"{}\",\n\
         \x20 \"source\": \"{}\",\n\
         \x20 \"mode\": \"stream-sim\",\n\
         \x20 \"chunks_dims\": [{}, {}, {}],\n\
         \x20 \"total_chunks\": {},\n\
         \x20 \"nonempty_chunks\": {},\n\
         \x20 \"config\": {{\"view_distance_m\": {}, \"load_radius_chunks\": {}, \
         \"unload_radius_chunks\": {}, \"lod_distances_m\": [{}], \"hysteresis_m\": {}, \
         \"check_interval_s\": {}}},\n\
         \x20 \"steps\": [\n{}\n\x20 ],\n\
         \x20 \"summary\": {{{}\"steps\": {}, \"peak_managed\": {}, \"peak_managed_columns\": {}, \
         \"peak_decimated\": {}, \"peak_far\": {}, \"peak_beyond\": {}, \"peak_visible\": {}, \
         \"total_spawned\": {}, \"total_despawned\": {}, \"churn\": {}, \
         \"category_changes\": {}, \"final_managed\": {}, \"final_managed_columns\": {}, \
         \"final_decimated\": {}, \"final_far\": {}, \"final_beyond\": {}, \
         \"final_visible\": {}, \"peak_nonempty_managed\": {}, \"peak_nonempty_visible\": {}, \
         \"peak_nonempty_decimated\": {}, \"total_nonempty_spawned\": {}, \
         \"total_nonempty_despawned\": {}, \"nonempty_churn\": {}, \
         \"final_nonempty_managed\": {}, \"final_nonempty_visible\": {}, \
         \"final_nonempty_decimated\": {}}}\n\
         }}",
        kind.label(),
        json_escape(source),
        report.chunks_dims.x,
        report.chunks_dims.y,
        report.chunks_dims.z,
        report.total_chunks,
        nonempty_chunks,
        cfg.lod_distances_m[2],
        cfg.load_radius_chunks,
        cfg.unload_radius_chunks,
        stream_sim_lod_list(cfg),
        cfg.hysteresis_m,
        cfg.check_interval_s,
        steps,
        path_field,
        r.steps.len(),
        r.peak_managed,
        r.peak_managed_columns,
        r.peak_decimated,
        r.peak_far,
        r.peak_beyond,
        r.peak_visible,
        r.total_spawned,
        r.total_despawned,
        r.churn,
        r.total_category_changes,
        r.final_managed,
        r.final_managed_columns,
        r.final_decimated,
        r.final_far,
        r.final_beyond,
        r.final_visible,
        stream_sim_opt_usize(r.peak_nonempty_managed),
        stream_sim_opt_usize(r.peak_nonempty_visible),
        stream_sim_opt_usize(r.peak_nonempty_decimated),
        stream_sim_opt_usize(r.total_nonempty_spawned),
        stream_sim_opt_usize(r.total_nonempty_despawned),
        stream_sim_opt_usize(r.nonempty_churn),
        stream_sim_opt_usize(r.final_nonempty_managed),
        stream_sim_opt_usize(r.final_nonempty_visible),
        stream_sim_opt_usize(r.final_nonempty_decimated),
    )
}

/// `(source, report)` for stream-sim on `kind`, by truth source:
///
/// | kind | grid built? | nonempty-aware fields |
/// |---|---|---|
/// | `Fixed` / `Procedural` | yes (cheap 64 m builds) | numbers |
/// | `Active` | yes (env/BRMP selection, no dims const) | numbers |
/// | `Large400` | no — dims via [`sim_dims_for_kind`], truth via [`nonempty_chunk_set_via_voxel_at`] scan | numbers |
///
/// Building explicit `large400` (~246 MB, seconds of generation)
/// just for truth would defeat the grid-free fast path, so its
/// nonempty set comes from the `voxel_at` scan at
/// `TEST_MAP_SEED as u64` — the same seed
/// `build_map_for_kind(ActiveMapKind::Large)` generates with —
/// applying `generate_large_map`'s resampling (see
/// [`nonempty_chunk_set_via_voxel_at`]). Positional results are
/// identical either way (shared core in
/// [`stream_sim_report_for_dims`]).
fn stream_sim_source_and_report(
    kind: MapKind,
    cfg: &StreamSimConfig,
    path_kind: StreamSimPathKind,
    path_explicit: bool,
) -> (String, StreamSimGridReport) {
    if kind == MapKind::Large400 {
        let dims = sim_dims_for_kind(kind).expect("large400 has dims const");
        let source = format!(
            "{} (nonempty truth via nonempty_chunk_set_via_voxel_at scan)",
            sim_dims_source_label(kind).expect("large400 has a dims source label")
        );
        let set = nonempty_chunk_set_via_voxel_at(TEST_MAP_SEED as u64, dims);
        let truth = set.len() as u64;
        (
            source,
            stream_sim_report_for_dims(
                dims,
                cfg,
                Some(truth),
                Some(&set),
                path_kind,
                path_explicit,
            ),
        )
    } else {
        let built = build_map(kind);
        let report = stream_sim_for_grid_inner(&built.grid, cfg, path_kind, path_explicit);
        (built.source, report)
    }
}

/// `mapbench` subcommand entry point. `args` excludes the `mapbench`
/// word. Returns the process exit code (0 ok, 2 usage).
pub fn run_cli(args: &[String]) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    let chunks_mode = args.iter().any(|a| a == "--chunks");
    let stream_sim_flag = args.iter().any(|a| a == "--stream-sim");
    // `--stream-sim-path <circle|diagonal|straight>` (also `=value` form) is a
    // valued flag, unlike the booleans above, so it is consumed in
    // the same pass that strips `--json`/`--chunks`/`--stream-sim`
    // from the positional args. A repeated valid occurrence
    // overwrites (last wins); any unknown/missing value is an
    // error. A valid occurrence implies `--stream-sim`; an
    // unknown/missing value is recorded
    // here and reported as a usage error (exit 2) below, after the
    // help check that historically wins over trailing junk.
    let mut stream_path: Option<StreamSimPathKind> = None;
    let mut stream_path_error: Option<String> = None;
    let mut filtered: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--json" || a == "--chunks" || a == "--stream-sim" {
            i += 1;
            continue;
        }
        let eq_value = a.strip_prefix("--stream-sim-path=");
        if a == "--stream-sim-path" || eq_value.is_some() {
            let (value, advance) = match eq_value {
                Some(v) => (Some(v.to_string()), 1),
                None => (args.get(i + 1).cloned(), 2),
            };
            match value.as_deref().and_then(StreamSimPathKind::parse) {
                Some(k) => stream_path = Some(k),
                None if stream_path_error.is_none() => {
                    stream_path_error = Some(match &value {
                        Some(v) => {
                            format!(
                                "unknown --stream-sim-path value `{v}` (expected circle|diagonal|straight)"
                            )
                        }
                        None => "missing value for --stream-sim-path (expected circle|diagonal|straight)"
                            .to_string(),
                    });
                }
                None => {}
            }
            i += advance;
            continue;
        }
        filtered.push(a.clone());
        i += 1;
    }
    let stream_sim_mode = stream_sim_flag || stream_path.is_some();
    let path_kind = stream_path.unwrap_or(StreamSimPathKind::Straight);
    let path_explicit = stream_path.is_some();
    let args: &[String] = &filtered;
    match args.first().map(|s| s.as_str()) {
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            return 0;
        }
        _ => {}
    }
    if let Some(msg) = stream_path_error {
        eprintln!("mapbench: {msg}\n{USAGE}");
        return 2;
    }
    if args.len() > 1 {
        eprintln!("mapbench: too many arguments\n{USAGE}");
        return 2;
    }
    if chunks_mode && stream_sim_mode {
        eprintln!("mapbench: --chunks cannot combine with --stream-sim\n{USAGE}");
        return 2;
    }
    if chunks_mode && matches!(args.first().map(|s| s.as_str()), Some("all")) {
        eprintln!("mapbench: --chunks takes a single map kind, not `all`\n{USAGE}");
        return 2;
    }
    if matches!(args.first().map(|s| s.as_str()), Some("all")) {
        let kinds = bench_all_kinds();
        if stream_sim_mode {
            // `all` loops fixed+procedural sequentially (like the
            // totals report); `--chunks` is the only single-kind mode.
            // Both kinds build their cheap grid (helper decides) so
            // the nonempty-aware fields carry ground truth.
            let cfg = StreamSimConfig::default();
            if json {
                let parts: Vec<String> = kinds
                    .iter()
                    .map(|&k| {
                        let (source, report) =
                            stream_sim_source_and_report(k, &cfg, path_kind, path_explicit);
                        render_stream_sim_json(k, &source, &report, &cfg)
                    })
                    .collect();
                println!("{}", render_json_array(&parts));
            } else {
                for &k in &kinds {
                    let (source, report) =
                        stream_sim_source_and_report(k, &cfg, path_kind, path_explicit);
                    println!("{}\n", render_stream_sim_text(k, &source, &report, &cfg));
                }
            }
            return 0;
        }
        if json {
            let parts: Vec<String> = kinds
                .iter()
                .map(|&k| {
                    let built = build_map(k);
                    let stats = compute_stats(&built.grid);
                    render_json(k, &built.source, &stats, built.generation)
                })
                .collect();
            println!("{}", render_json_array(&parts));
        } else {
            for &k in &kinds {
                let built = build_map(k);
                let stats = compute_stats(&built.grid);
                println!(
                    "{}\n",
                    render_report(k, &built.source, &stats, built.generation)
                );
            }
        }
        return 0;
    }
    let kind = match args.first().map(|s| MapKind::parse(s)) {
        None => MapKind::Active,
        Some(Some(k)) => k,
        Some(None) => {
            eprintln!("mapbench: unknown map kind `{}`\n{USAGE}", args[0]);
            return 2;
        }
    };
    if stream_sim_mode {
        // Truth source per kind is decided by the helper:
        // fixed/procedural/active build their grid, explicit
        // large400 scans voxel_at grid-free.
        let cfg = StreamSimConfig::default();
        let (source, report) = stream_sim_source_and_report(kind, &cfg, path_kind, path_explicit);
        if json {
            println!("{}", render_stream_sim_json(kind, &source, &report, &cfg));
        } else {
            println!("{}", render_stream_sim_text(kind, &source, &report, &cfg));
        }
        return 0;
    }
    let built = build_map(kind);
    if chunks_mode {
        let chunks = per_chunk_stats(&built.grid);
        if json {
            println!("{}", render_json_array(&render_chunk_json_objects(&chunks)));
        } else {
            println!("mapbench chunks: {} ({})", kind.label(), built.source);
            let lines = render_chunk_lines(&chunks);
            if !lines.is_empty() {
                println!("{lines}");
            }
            let dims = VoxelGrid::chunks_for_dims(built.grid.dims);
            let total = (dims.x.max(0) as u64) * (dims.y.max(0) as u64) * (dims.z.max(0) as u64);
            println!(
                "chunks listed: {} nonempty of {} total",
                chunks.len(),
                total
            );
        }
        return 0;
    }
    let stats = compute_stats(&built.grid);
    if json {
        println!(
            "{}",
            render_json(kind, &built.source, &stats, built.generation)
        );
    } else {
        println!(
            "{}",
            render_report(kind, &built.source, &stats, built.generation)
        );
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grid_with(dims: IVec3, solids: &[IVec3]) -> VoxelGrid {
        let mut g = VoxelGrid::empty(dims);
        for &c in solids {
            g.set(c, 1);
        }
        g
    }

    #[test]
    fn exposed_faces_empty_is_zero() {
        let g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        assert_eq!(exposed_face_count(&g), 0);
        assert_eq!(per_chunk_stats(&g).len(), 0);
        assert_eq!(nonempty_chunk_count(&g), 0);
    }

    #[test]
    fn exposed_faces_single_voxel_is_six() {
        let g = grid_with(IVec3::new(5, 5, 5), &[IVec3::new(2, 2, 2)]);
        assert_eq!(exposed_face_count(&g), 6);
        assert_eq!(exposed_face_count_in_chunk(&g, IVec3::ZERO), 6);
    }

    #[test]
    fn exposed_faces_two_adjacent_is_ten() {
        let g = grid_with(
            IVec3::new(5, 5, 5),
            &[IVec3::new(2, 2, 2), IVec3::new(3, 2, 2)],
        );
        assert_eq!(exposed_face_count(&g), 10);
    }

    #[test]
    fn exposed_faces_solid_3x3x3_is_54() {
        // Exact 3x3x3 grid (boundary faces count: outside is empty).
        let mut g = VoxelGrid::empty(IVec3::new(3, 3, 3));
        g.fill_box(IVec3::ZERO, IVec3::new(2, 2, 2), 1);
        assert_eq!(exposed_face_count(&g), 54);

        // Same cube embedded in a larger empty grid: also 54.
        let mut g2 = VoxelGrid::empty(IVec3::new(5, 5, 5));
        g2.fill_box(IVec3::new(1, 1, 1), IVec3::new(3, 3, 3), 1);
        assert_eq!(exposed_face_count(&g2), 54);
        assert_eq!(
            per_chunk_stats(&g2)
                .iter()
                .map(|c| c.exposed_faces)
                .sum::<u64>(),
            54
        );
    }

    #[test]
    fn chunk_counting_on_synthetic_grid() {
        // 64x32x32 = two chunk columns along x. Two voxels in chunk
        // (0,0,0), one isolated voxel in chunk (1,0,0).
        let g = grid_with(
            IVec3::new(64, 32, 32),
            &[
                IVec3::new(0, 0, 0),
                IVec3::new(31, 31, 31),
                IVec3::new(33, 0, 0),
            ],
        );
        assert_eq!(nonempty_chunk_count(&g), 2);
        let stats = per_chunk_stats(&g);
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].chunk, IVec3::new(0, 0, 0));
        assert_eq!(stats[0].nonempty_voxels, 2);
        assert_eq!(stats[0].exposed_faces, 12);
        assert_eq!(stats[1].chunk, IVec3::new(1, 0, 0));
        assert_eq!(stats[1].nonempty_voxels, 1);
        assert_eq!(stats[1].exposed_faces, 6);
        assert_eq!(exposed_face_count(&g), 18);
        // Per-chunk faces sum to the global count.
        assert_eq!(
            stats.iter().map(|c| c.exposed_faces).sum::<u64>(),
            exposed_face_count(&g)
        );
    }

    #[test]
    fn chunk_border_shared_face_is_not_exposed() {
        // Two voxels adjacent across a chunk border (x=31 in chunk 0,
        // x=32 in chunk 1): each chunk sees 5 faces, global is 10.
        let g = grid_with(
            IVec3::new(64, 32, 32),
            &[IVec3::new(31, 5, 5), IVec3::new(32, 5, 5)],
        );
        assert_eq!(exposed_face_count(&g), 10);
        assert_eq!(exposed_face_count_in_chunk(&g, IVec3::new(0, 0, 0)), 5);
        assert_eq!(exposed_face_count_in_chunk(&g, IVec3::new(1, 0, 0)), 5);
        assert_eq!(
            per_chunk_stats(&g)
                .iter()
                .map(|c| c.exposed_faces)
                .sum::<u64>(),
            10
        );
    }

    #[test]
    fn synthetic_palette_is_deterministic_and_sized_to_max_id() {
        let mut g = VoxelGrid::empty(IVec3::new(4, 4, 4));
        g.set(IVec3::new(0, 0, 0), 3);
        g.set(IVec3::new(1, 0, 0), 7);
        let p1 = synthetic_palette(&g);
        let p2 = synthetic_palette(&g);
        assert_eq!(p1, p2, "synthesis must be deterministic");
        assert_eq!(p1.len(), 8, "max used id 7 -> palette len 8");
        assert_eq!(p1[0], [0, 0, 0, 0]);
        assert_eq!(used_palette_ids(&g), vec![3, 7]);
        assert!(brmp_encoded_size(&g) > 0);
    }

    #[test]
    fn kind_parse_and_default_active() {
        assert_eq!(MapKind::parse("active"), Some(MapKind::Active));
        assert_eq!(MapKind::parse("fixed"), Some(MapKind::Fixed));
        assert_eq!(MapKind::parse("procedural"), Some(MapKind::Procedural));
        assert_eq!(MapKind::parse("bogus"), None);
        // Usage errors / help exit codes (no map is built on these paths).
        assert_eq!(run_cli(&["bogus".to_string()]), 2);
        assert_eq!(run_cli(&["fixed".to_string(), "extra".to_string()]), 2);
        assert_eq!(run_cli(&["--help".to_string()]), 0);
    }

    #[test]
    fn fixed_real_map_stats_run_without_panic() {
        let built = build_map(MapKind::Fixed);
        let stats = compute_stats(&built.grid);
        assert_eq!(stats.dims, IVec3::new(256, 40, 256));
        assert!(stats.nonempty_voxels > 0);
        assert!(!stats.palette_ids_used.is_empty());
        assert!(stats.exposed_faces > 0);
        assert_eq!(stats.naive_tris, stats.exposed_faces * 2);
        assert!(stats.nonempty_chunks > 0);
        assert_eq!(stats.est_draw_calls, stats.nonempty_chunks);
        assert!(stats.brmp_bytes > 0);
        assert_eq!(
            stats.grid_memory_bytes,
            stats.voxel_bytes + stats.no_grapple_bytes
        );
        // Report renders the headline fields.
        let report = render_report(MapKind::Fixed, &built.source, &stats, built.generation);
        assert!(report.contains("nonempty chunks:"), "{report}");
        assert!(report.contains("BRMP encoded size (bytes):"), "{report}");
        assert!(
            report.contains("build_map_for_kind(ActiveMapKind::Fixed)"),
            "{report}"
        );
        assert!(report.contains("culling/streaming lowers"), "{report}");
    }

    #[test]
    fn procedural_real_map_stats_run_without_panic() {
        let built = build_map(MapKind::Procedural);
        let stats = compute_stats(&built.grid);
        assert_eq!(stats.dims, shared::mapgen::MAP_DIMS);
        assert!(stats.nonempty_voxels > 0);
        assert!(!stats.palette_ids_used.is_empty());
        assert!(stats.exposed_faces > 0);
        assert_eq!(stats.naive_tris, stats.exposed_faces * 2);
        assert!(stats.nonempty_chunks > 0);
        assert_eq!(stats.est_draw_calls, stats.nonempty_chunks);
        assert!(stats.brmp_bytes > 0);
        // Procedural path goes through the shared remap, so its palette
        // ids are gameplay ids (<= the remap table's max of 28), and the
        // BR_MAP=procedural active construction must agree with it.
        assert!(
            stats.palette_ids_used.iter().all(|&id| id <= 28),
            "unexpected ids {:?}",
            stats.palette_ids_used
        );
        let report = render_report(MapKind::Procedural, &built.source, &stats, built.generation);
        assert!(
            report.contains("build_map_for_kind(ActiveMapKind::Procedural)"),
            "{report}"
        );
    }

    #[test]
    fn chunk_listing_renderers() {
        let g = grid_with(
            IVec3::new(64, 4, 4),
            &[IVec3::new(31, 1, 1), IVec3::new(32, 1, 1)],
        );
        let chunks = per_chunk_stats(&g);
        assert_eq!(chunks.len(), 2);
        let lines = render_chunk_lines(&chunks);
        assert!(
            lines.contains("chunk (0,0,0): nonempty=1 faces=5"),
            "{lines}"
        );
        assert!(
            lines.contains("chunk (1,0,0): nonempty=1 faces=5"),
            "{lines}"
        );
        assert_eq!(render_chunk_lines(&[]), "");
        let objects = render_chunk_json_objects(&chunks);
        assert_eq!(objects.len(), 2);
        assert_eq!(
            objects[0],
            "{\"chunk\": [0, 0, 0], \"nonempty_voxels\": 1, \"exposed_faces\": 5}"
        );
        // --chunks with `all` is a usage error, before any map builds.
        assert_eq!(run_cli(&["--chunks".to_string(), "all".to_string()]), 2);
    }

    #[test]
    fn compute_stats_matches_per_chunk_sums() {
        // Border-straddling solids: fast whole-grid counters must agree
        // with the per-chunk aggregation they replaced.
        let g = grid_with(
            IVec3::new(64, 4, 4),
            &[IVec3::new(31, 1, 1), IVec3::new(32, 1, 1)],
        );
        let stats = compute_stats(&g);
        let per_chunk = per_chunk_stats(&g);
        assert_eq!(stats.nonempty_chunks, per_chunk.len() as u64);
        assert_eq!(stats.est_draw_calls, stats.nonempty_chunks);
        assert_eq!(
            stats.exposed_faces,
            per_chunk.iter().map(|c| c.exposed_faces).sum::<u64>()
        );
        assert_eq!(stats.exposed_faces, 10);
        assert_eq!(stats.nonempty_voxels, 2);
    }

    #[test]
    fn bench_all_kinds_excludes_large400() {
        assert_eq!(bench_all_kinds(), [MapKind::Fixed, MapKind::Procedural]);
        let arr = render_json_array(&["{\"a\": 1}".to_string(), "{\"b\": 2}".to_string()]);
        assert!(arr.starts_with("[\n{"), "{arr}");
        assert!(arr.contains("},\n{"), "{arr}");
        assert!(arr.trim_end().ends_with(']'), "{arr}");
        assert_eq!(render_json_array(&[]), "[\n\n]");
    }

    #[test]
    fn map_kind_parses_large400() {
        assert_eq!(MapKind::parse("large400"), Some(MapKind::Large400));
        assert_eq!(MapKind::Large400.label(), "large400");
        assert_eq!(MapKind::parse("large"), None);
    }

    #[test]
    fn active_source_label_precedence() {
        // BR_MAP_FILE beats both generated modes (build_active_map order).
        assert!(
            active_source_label(Some("m.brmp"), true, true)
                .contains("BRMP file (BR_MAP_FILE=m.brmp)")
        );
        assert!(active_source_label(Some("m.brmp"), false, false).contains("BRMP file"));
        assert!(active_source_label(None, true, true).contains("large400"));
        assert!(active_source_label(None, false, true).contains("procedural"));
        assert!(active_source_label(None, false, false).contains("fixed test map"));
    }

    #[test]
    fn render_json_shape_and_escaping() {
        let g = grid_with(IVec3::new(4, 4, 4), &[IVec3::new(1, 1, 1)]);
        let stats = compute_stats(&g);
        let json = render_json(
            MapKind::Fixed,
            "src \"quoted\"",
            &stats,
            Duration::from_millis(12),
        );
        assert!(json.contains("\"map\": \"fixed\""), "{json}");
        assert!(
            json.contains("\"source\": \"src \\\"quoted\\\"\""),
            "{json}"
        );
        assert!(json.contains("\"dims\": [4, 4, 4]"), "{json}");
        assert!(json.contains("\"dims_m\": [1.00, 1.00, 1.00]"), "{json}");
        assert!(json.contains("\"nonempty_voxels\": 1"), "{json}");
        assert!(json.contains("\"palette_ids_used\": [1]"), "{json}");
        assert!(json.contains("\"exposed_faces\": 6"), "{json}");
        assert!(
            json.contains(&format!("\"est_draw_calls\": {}", stats.est_draw_calls)),
            "{json}"
        );
        assert!(json.contains("\"generation_ms\": 12.0"), "{json}");
    }

    #[test]
    fn stream_sim_disc_lod_and_config_mirror_client() {
        // Disc: XZ-only, y pinned to the centre's y (client lines 304-316).
        let c = IVec3::new(10, 3, -5);
        assert_eq!(stream_sim_desired_chunks(c, 0), vec![c]);
        assert_eq!(stream_sim_desired_chunks(c, 1).len(), 5);
        assert_eq!(stream_sim_desired_chunks(c, 2).len(), 13);
        assert_eq!(stream_sim_desired_chunks(c, -3), vec![c]);
        assert!(stream_sim_desired_chunks(c, 2).iter().all(|v| v.y == 3));
        assert!(stream_sim_desired_chunks(c, 1).contains(&IVec3::new(11, 3, -5)));
        assert!(!stream_sim_desired_chunks(c, 1).contains(&IVec3::new(11, 3, -6)));
        // XZ distance ignores Y (client lines 320-324).
        assert_eq!(
            stream_sim_chunk_distance_xz(IVec3::new(0, 0, 0), IVec3::new(3, 99, 4)),
            5.0
        );
        // Floor division for chunk coords (client lines 291-298).
        assert_eq!(
            stream_sim_chunk_coord_of(Vec3::new(-0.1, 8.0, -8.1)),
            IVec3::new(-1, 1, -2)
        );
        assert_eq!(
            stream_sim_chunk_coord_of(Vec3::new(7.99, 0.0, 0.0)),
            IVec3::ZERO
        );
        // Chunk centre round-trips (client lines 327-329).
        assert_eq!(
            stream_sim_chunk_center_world(IVec3::ZERO),
            Vec3::new(4.0, 4.0, 4.0)
        );
        assert_eq!(
            stream_sim_chunk_coord_of(stream_sim_chunk_center_world(IVec3::new(-2, 1, 3))),
            IVec3::new(-2, 1, 3)
        );
        // LOD boundaries inclusive at the low edge (client: 50->Mid,
        // 100->Far, 150->Beyond under [50, 100, 150]).
        let d = [50.0, 100.0, 150.0];
        assert_eq!(stream_sim_lod_for_distance(0.0, d), StreamSimLodBand::Near);
        assert_eq!(
            stream_sim_lod_for_distance(49.99, d),
            StreamSimLodBand::Near
        );
        assert_eq!(stream_sim_lod_for_distance(50.0, d), StreamSimLodBand::Mid);
        assert_eq!(stream_sim_lod_for_distance(99.99, d), StreamSimLodBand::Mid);
        assert_eq!(stream_sim_lod_for_distance(100.0, d), StreamSimLodBand::Far);
        assert_eq!(
            stream_sim_lod_for_distance(149.99, d),
            StreamSimLodBand::Far
        );
        assert_eq!(
            stream_sim_lod_for_distance(150.0, d),
            StreamSimLodBand::Beyond
        );
        assert_eq!(
            stream_sim_lod_for_distance(10_000.0, d),
            StreamSimLodBand::Beyond
        );
        // Far+Beyond share the decimated category; Beyond range empty.
        assert!(!StreamSimLodBand::Near.uses_decimated_mesh());
        assert!(!StreamSimLodBand::Mid.uses_decimated_mesh());
        assert!(StreamSimLodBand::Far.uses_decimated_mesh());
        assert!(StreamSimLodBand::Beyond.uses_decimated_mesh());
        assert_eq!(StreamSimLodBand::Beyond.range_m(d), (150.0, 150.0));
        assert_eq!(StreamSimLodBand::Near.range_m(d), (0.0, 50.0));
        // Config derivation at 150 m reproduces the Low defaults.
        let cfg = StreamSimConfig::default();
        assert_eq!(cfg, StreamSimConfig::for_view_distance(150.0));
        assert_eq!(cfg.load_radius_chunks, 19);
        assert_eq!(cfg.unload_radius_chunks, 21);
        assert_eq!(cfg.lod_distances_m, [50.0, 100.0, 150.0]);
        assert_eq!(cfg.hysteresis_m, 16.0);
        assert_eq!(cfg.check_interval_s, 0.25);
        assert_eq!(StreamSimConfig::for_view_distance(f32::NAN), cfg);
        assert_eq!(StreamSimConfig::for_view_distance(-5.0), cfg);
        let med = StreamSimConfig::for_view_distance(250.0);
        assert_eq!((med.load_radius_chunks, med.unload_radius_chunks), (32, 34));
        assert_eq!(med.lod_distances_m, [83.0, 167.0, 250.0]);
        // Hysteresis predicates: load inclusive, unload strict.
        assert!(cfg.should_load(19.0));
        assert!(!cfg.should_load(20.0));
        assert!(!cfg.should_unload(21.0));
        assert!(cfg.should_unload(21.01));
        assert!(cfg.in_hysteresis_band(20.0));
        assert!(cfg.in_hysteresis_band(21.0));
        assert!(!cfg.in_hysteresis_band(19.0));
    }

    #[test]
    fn stream_sim_hysteresis_oscillation_never_despawns() {
        // Small synthetic grid/config so the test stays fast. Camera
        // oscillates 11 <-> 10 (z=15): column x=13 is at distance 2
        // (loads) from 11 and 3 (hysteresis band) from 10.
        let cfg = StreamSimConfig {
            load_radius_chunks: 2,
            unload_radius_chunks: 4,
            lod_distances_m: [1000.0, 2000.0, 3000.0],
            hysteresis_m: 16.0,
            check_interval_s: 0.25,
        };
        assert!(cfg.in_hysteresis_band(3.0));
        assert!(!cfg.should_load(3.0));
        let path: Vec<IVec3> = [11, 10, 11, 10, 11, 10]
            .iter()
            .map(|&x| IVec3::new(x, 0, 15))
            .collect();
        let result = simulate_stream_path(&path, IVec3::new(30, 1, 30), &cfg, None);
        assert_eq!(result.steps.len(), 6);
        // Warm-up loads the r=2 disc (13 cells at ny=1); after that no
        // step may despawn, so the step-0 disc (incl. column 13, in
        // the hysteresis band on even steps) is retained throughout.
        assert_eq!(result.steps[0].managed, 13);
        assert_eq!(result.steps[0].spawned_this_step, 13);
        assert!(
            result.steps[1..].iter().all(|s| s.despawned_this_step == 0),
            "hysteresis must prevent load/unload flicker: {:?}",
            result.steps
        );
        assert_eq!(result.total_despawned, 0);
        assert!(result.final_managed >= 13);
    }

    #[test]
    fn stream_sim_decimated_includes_beyond_visible_excludes_it() {
        // 1-D row (ny=nz=1): distance from the camera-chunk centre to
        // a chunk dx away is exactly dx*8 m.
        let cfg = StreamSimConfig {
            load_radius_chunks: 5,
            unload_radius_chunks: 7,
            lod_distances_m: [16.0, 24.0, 32.0],
            hysteresis_m: 16.0,
            check_interval_s: 0.25,
        };
        let dims = IVec3::new(30, 1, 1);
        let one = simulate_stream_path(&[IVec3::new(15, 0, 0)], dims, &cfg, None);
        let s0 = one.steps[0];
        // dx 0,1 Near; 2 Mid; 3 Far (24 m); 4,5 Beyond (>=32 m), both sides.
        assert_eq!(s0.managed, 11);
        assert_eq!(s0.far, 2);
        assert_eq!(s0.beyond, 4);
        assert_eq!(s0.decimated, 6, "decimated = Far+Beyond");
        assert_eq!(s0.visible, 7, "visible excludes Beyond");
        assert_eq!(one.peak_decimated, 6);
        // Move 5 chunks west: 3 unloads (dx>7), 5 loads, and all 8
        // survivors cross the full<->decimated category.
        let two = simulate_stream_path(
            &[IVec3::new(15, 0, 0), IVec3::new(10, 0, 0)],
            dims,
            &cfg,
            None,
        );
        let s1 = two.steps[1];
        assert_eq!(s1.despawned_this_step, 3);
        assert_eq!(s1.spawned_this_step, 5);
        assert_eq!(s1.managed, 13);
        assert_eq!(s1.category_changes, 8);
        assert_eq!(s1.far, 2);
        assert_eq!(s1.beyond, 6);
        assert_eq!(s1.decimated, 8);
        assert_eq!(
            s1.visible, 7,
            "visible = managed-beyond (Far stays visible)"
        );
        assert_eq!(two.total_spawned, 16);
        assert_eq!(two.total_despawned, 3);
        assert_eq!(two.churn, 19);
        assert_eq!(two.final_managed, 13);
        // No nonempty set supplied: every nonempty-aware field is
        // None (positional numbers above are unchanged).
        assert!(two.steps.iter().all(|s| s.nonempty_managed.is_none()
            && s.nonempty_visible.is_none()
            && s.nonempty_decimated.is_none()
            && s.nonempty_spawned_this_step.is_none()
            && s.nonempty_despawned_this_step.is_none()));
        assert_eq!(two.peak_nonempty_managed, None);
        assert_eq!(two.peak_nonempty_visible, None);
        assert_eq!(two.final_nonempty_managed, None);
        assert_eq!(two.nonempty_churn, None);
    }

    #[test]
    fn stream_sim_fixed_map_counts_are_sane() {
        let cfg = StreamSimConfig::default();
        let built = build_map(MapKind::Fixed);
        let report = stream_sim_for_grid(&built.grid, &cfg);
        assert_eq!(report.chunks_dims, IVec3::new(8, 2, 8));
        assert_eq!(report.total_chunks, 128);
        // Centre-row path: world centre (32, 5, 32) m -> chunk (4,0,4).
        assert_eq!(report.path.len(), 8);
        assert_eq!(report.path[0], IVec3::new(0, 0, 4));
        assert_eq!(report.path[7], IVec3::new(7, 0, 4));
        let r = &report.result;
        // The 64 m map fits inside one load disc from every step, so
        // step 0 loads all 128 positional chunks and nothing unloads.
        assert_eq!(r.peak_managed, 128);
        assert_eq!(r.final_managed, 128);
        assert_eq!(r.total_spawned, 128);
        assert_eq!(r.total_despawned, 0);
        assert_eq!(r.churn, 128);
        // Peak managed columns fit a single unload disc (XZ invariant).
        let disc_unload = stream_sim_desired_chunks(IVec3::ZERO, cfg.unload_radius_chunks).len();
        assert!(r.peak_managed_columns <= disc_unload);
        assert!(r.peak_managed <= disc_unload);
        // 64 m across: no chunk centre is 100 m from any path camera.
        assert_eq!(r.peak_decimated, 0);
        assert_eq!(r.final_visible, r.final_managed);
        // Ground truth: same nonempty count per_chunk_stats reports,
        // and positional managed is an upper bound over it. The grid
        // path reports it as Some(..); dims-only reports None (tested
        // in stream_sim_dims_only_matches_grid_positional_results).
        let truth = report
            .nonempty_chunks
            .expect("grid path reports ground truth");
        assert_eq!(truth, per_chunk_stats(&built.grid).len() as u64);
        assert!(truth > 0);
        assert!(truth <= report.total_chunks);
        assert!(truth <= r.final_managed as u64);
        // Nonempty-aware (grid path): the 64 m map fits one load disc,
        // so step 0 already loads every nonempty chunk and no
        // chunk is ever Far/Beyond — the nonempty-aware visible and
        // managed finals both equal the full nonempty truth.
        assert_eq!(r.final_nonempty_managed, Some(truth as usize));
        assert_eq!(r.final_nonempty_visible, Some(truth as usize));
        assert_eq!(r.final_nonempty_decimated, Some(0));
        assert_eq!(r.peak_nonempty_managed, Some(truth as usize));
        assert_eq!(r.peak_nonempty_visible, Some(truth as usize));
        assert_eq!(r.peak_nonempty_decimated, Some(0));
        assert_eq!(r.total_nonempty_spawned, Some(truth as usize));
        assert_eq!(r.total_nonempty_despawned, Some(0));
        assert_eq!(r.nonempty_churn, Some(truth as usize));
        assert!(
            r.steps
                .iter()
                .all(|s| s.nonempty_managed == Some(truth as usize))
        );
    }

    #[test]
    fn stream_sim_renderers_and_cli_rejection() {
        let g = grid_with(
            IVec3::new(64, 32, 32),
            &[IVec3::new(0, 0, 0), IVec3::new(63, 0, 0)],
        );
        let cfg = StreamSimConfig::default();
        let report = stream_sim_for_grid(&g, &cfg);
        assert_eq!(report.chunks_dims, IVec3::new(2, 1, 1));
        // Grid path: ground truth present as a number in both shapes.
        assert_eq!(report.nonempty_chunks, Some(2));
        assert_eq!(report.result.steps.len(), 2);
        let text = render_stream_sim_text(MapKind::Fixed, "src", &report, &cfg);
        assert!(text.contains("mapbench stream-sim: fixed (src)"), "{text}");
        assert!(text.contains("load_radius_chunks=19"), "{text}");
        assert!(text.contains("step 0: chunk (0,0,0) managed=2"), "{text}");
        assert!(text.contains("spawned_this_step=2"), "{text}");
        assert!(text.contains("despawned_this_step=0"), "{text}");
        assert!(text.contains("stream-sim steps: 2"), "{text}");
        assert!(text.contains("churn (spawn+despawn): 2"), "{text}");
        assert!(text.contains("decimated = Far+Beyond"), "{text}");
        let json = render_stream_sim_json(MapKind::Fixed, "src", &report, &cfg);
        assert!(json.contains("\"mode\": \"stream-sim\""), "{json}");
        assert!(json.contains("\"load_radius_chunks\": 19"), "{json}");
        assert!(
            json.contains("\"lod_distances_m\": [50, 100, 150]"),
            "{json}"
        );
        assert!(json.contains("\"chunk\": [0, 0, 0]"), "{json}");
        assert!(json.contains("\"spawned_this_step\": 2"), "{json}");
        assert!(json.contains("\"churn\": 2"), "{json}");
        assert!(json.contains("\"nonempty_chunks\": 2"), "{json}");
        // Both chunks are nonempty and inside one load disc: the
        // nonempty-aware fields carry numbers (2 managed/visible).
        assert!(text.contains("nonempty_managed=2"), "{text}");
        assert!(
            text.contains("nonempty-aware: peak nonempty managed: 2"),
            "{text}"
        );
        assert!(text.contains("final nonempty visible: 2"), "{text}");
        assert!(json.contains("\"nonempty_managed\": 2"), "{json}");
        assert!(json.contains("\"peak_nonempty_visible\": 2"), "{json}");
        assert!(json.contains("\"nonempty_churn\": 2"), "{json}");
        // --chunks + --stream-sim is a usage error in either order,
        // before any map is built; unknown kinds still exit 2.
        assert_eq!(
            run_cli(&[
                "--chunks".to_string(),
                "--stream-sim".to_string(),
                "fixed".to_string()
            ]),
            2
        );
        assert_eq!(
            run_cli(&["--stream-sim".to_string(), "--chunks".to_string()]),
            2
        );
        assert_eq!(
            run_cli(&["--stream-sim".to_string(), "bogus".to_string()]),
            2
        );
        assert!(USAGE.contains("--stream-sim"), "{USAGE}");
        assert!(
            USAGE.contains("cannot combine with `all` or `--stream-sim`"),
            "{USAGE}"
        );
    }

    #[test]
    fn sim_dims_for_kind_matches_built_and_const_dims() {
        // Explicit kinds answer from the shared dims consts generation
        // uses; `active` has none (env/BRMP selection) and must build.
        assert_eq!(sim_dims_for_kind(MapKind::Active), None);
        assert_eq!(sim_dims_for_kind(MapKind::Fixed), Some(TEST_MAP_DIMS));
        assert_eq!(
            sim_dims_for_kind(MapKind::Procedural),
            Some(shared::mapgen::MAP_DIMS)
        );
        assert_eq!(
            sim_dims_for_kind(MapKind::Large400),
            Some(shared::mapgen::LARGE_MAP_DIMS)
        );
        assert_eq!(shared::mapgen::LARGE_MAP_DIMS, IVec3::new(1600, 48, 1600));
        assert_eq!(sim_dims_source_label(MapKind::Active), None);
        assert!(
            sim_dims_source_label(MapKind::Large400)
                .expect("explicit kind")
                .contains("LARGE_MAP_DIMS")
        );
        // The consts agree with the grids actually built (small grids
        // only; large400 is deliberately NOT built in this test — its
        // ~246 MB grid is exactly what the dims-only path avoids).
        assert_eq!(
            sim_dims_for_kind(MapKind::Fixed),
            Some(build_map(MapKind::Fixed).grid.dims)
        );
        assert_eq!(
            sim_dims_for_kind(MapKind::Procedural),
            Some(build_map(MapKind::Procedural).grid.dims)
        );
    }

    #[test]
    fn stream_sim_dims_only_matches_grid_positional_results() {
        let cfg = StreamSimConfig::default();
        for kind in [MapKind::Fixed, MapKind::Procedural] {
            let built = build_map(kind);
            let grid_report = stream_sim_for_grid(&built.grid, &cfg);
            let dims_report =
                stream_sim_for_dims(sim_dims_for_kind(kind).expect("explicit kind"), &cfg);
            // Positional sim identical: shared core, same dims.
            assert_eq!(dims_report.chunks_dims, grid_report.chunks_dims, "{kind:?}");
            assert_eq!(
                dims_report.total_chunks, grid_report.total_chunks,
                "{kind:?}"
            );
            assert_eq!(dims_report.path, grid_report.path, "{kind:?}");
            // Positional results identical (shared core, same dims);
            // only the nonempty-aware fields differ (grid numbers vs
            // dims-only None), so compare positional fields directly.
            let (dr, gr) = (&dims_report.result, &grid_report.result);
            assert_eq!(dr.peak_managed, gr.peak_managed, "{kind:?}");
            assert_eq!(dr.peak_managed_columns, gr.peak_managed_columns, "{kind:?}");
            assert_eq!(dr.peak_decimated, gr.peak_decimated, "{kind:?}");
            assert_eq!(dr.peak_far, gr.peak_far, "{kind:?}");
            assert_eq!(dr.peak_beyond, gr.peak_beyond, "{kind:?}");
            assert_eq!(dr.peak_visible, gr.peak_visible, "{kind:?}");
            assert_eq!(dr.total_spawned, gr.total_spawned, "{kind:?}");
            assert_eq!(dr.total_despawned, gr.total_despawned, "{kind:?}");
            assert_eq!(dr.churn, gr.churn, "{kind:?}");
            assert_eq!(
                dr.total_category_changes, gr.total_category_changes,
                "{kind:?}"
            );
            assert_eq!(dr.final_managed, gr.final_managed, "{kind:?}");
            assert_eq!(dr.final_decimated, gr.final_decimated, "{kind:?}");
            assert_eq!(dr.final_visible, gr.final_visible, "{kind:?}");
            assert_eq!(dr.steps.len(), gr.steps.len(), "{kind:?}");
            for (ds, gs) in dr.steps.iter().zip(&gr.steps) {
                assert_eq!(ds.chunk, gs.chunk, "{kind:?}");
                assert_eq!(ds.managed, gs.managed, "{kind:?}");
                assert_eq!(ds.managed_columns, gs.managed_columns, "{kind:?}");
                assert_eq!(ds.decimated, gs.decimated, "{kind:?}");
                assert_eq!(ds.far, gs.far, "{kind:?}");
                assert_eq!(ds.beyond, gs.beyond, "{kind:?}");
                assert_eq!(ds.visible, gs.visible, "{kind:?}");
                assert_eq!(ds.spawned_this_step, gs.spawned_this_step, "{kind:?}");
                assert_eq!(ds.despawned_this_step, gs.despawned_this_step, "{kind:?}");
                assert_eq!(ds.category_changes, gs.category_changes, "{kind:?}");
                assert_eq!(ds.nonempty_managed, None, "{kind:?}");
                assert!(gs.nonempty_managed.is_some(), "{kind:?}");
            }
            assert_eq!(dr.peak_nonempty_managed, None, "{kind:?}");
            assert_eq!(dr.nonempty_churn, None, "{kind:?}");
            assert!(gr.peak_nonempty_managed.is_some(), "{kind:?}");
            assert!(gr.nonempty_churn.is_some(), "{kind:?}");
            // Only the ground-truth fields differ: grid path counts it,
            // dims-only honestly reports None (null/skipped).
            assert_eq!(
                grid_report.nonempty_chunks,
                Some(nonempty_chunk_count(&built.grid)),
                "{kind:?}"
            );
            assert_eq!(dims_report.nonempty_chunks, None, "{kind:?}");
            let text = render_stream_sim_text(
                kind,
                sim_dims_source_label(kind).expect("explicit kind"),
                &dims_report,
                &cfg,
            );
            assert!(
                text.contains("nonempty_chunks=null (skipped: dims-only, no grid built)"),
                "{text}"
            );
            assert!(text.contains("dims-only; no grid built"), "{text}");
            assert!(
                text.contains("nonempty-aware: null (skipped: dims-only"),
                "{text}"
            );
            assert!(text.contains("nonempty_managed=null"), "{text}");
            let json = render_stream_sim_json(
                kind,
                sim_dims_source_label(kind).expect("explicit kind"),
                &dims_report,
                &cfg,
            );
            assert!(json.contains("\"nonempty_chunks\": null"), "{json}");
            assert!(json.contains("\"nonempty_managed\": null"), "{json}");
            assert!(json.contains("\"peak_nonempty_visible\": null"), "{json}");
            assert!(json.contains("\"nonempty_churn\": null"), "{json}");
        }
        // large400 via the truth-suppressed stream_sim_for_dims
        // helper, without building the large grid: 50x2x50 chunk
        // grid, 50-step centre-row walk at (y=0, z=25). (The CLI
        // large400 path supplies scan truth instead; see
        // large400_stream_sim_truth_via_voxel_at_scan.)
        let large_dims = sim_dims_for_kind(MapKind::Large400).expect("explicit kind");
        let large = stream_sim_for_dims(large_dims, &cfg);
        assert_eq!(large.chunks_dims, IVec3::new(50, 2, 50));
        assert_eq!(large.total_chunks, 5000);
        assert_eq!(large.nonempty_chunks, None);
        assert_eq!(large.path.len(), 50);
        assert_eq!(large.path[0], IVec3::new(0, 0, 25));
        assert_eq!(large.path[49], IVec3::new(49, 0, 25));
        assert_eq!(large.result.steps.len(), 50);
        // Headline adoption numbers (dims-only made this reachable
        // without building the ~246 MB large grid first): steady
        // state holds 2474 managed / 1496 decimated mid-walk.
        assert_eq!(large.result.peak_managed, 2474);
        assert_eq!(large.result.peak_managed_columns, 1237);
        assert_eq!(large.result.peak_decimated, 1496);
        assert_eq!(large.result.peak_visible, 2202);
        assert_eq!(large.result.churn, 6416);
        assert_eq!(large.result.final_managed, 1384);
        // This helper stays positional-only: every nonempty-aware
        // field is None (null in both renderers).
        assert_eq!(large.result.final_nonempty_managed, None);
        assert_eq!(large.result.peak_nonempty_visible, None);
        assert_eq!(large.result.nonempty_churn, None);
        let large_text = render_stream_sim_text(
            MapKind::Large400,
            sim_dims_source_label(MapKind::Large400).expect("explicit kind"),
            &large,
            &cfg,
        );
        assert!(
            large_text.contains("nonempty-aware: null (skipped: dims-only"),
            "{large_text}"
        );
        let large_json = render_stream_sim_json(
            MapKind::Large400,
            sim_dims_source_label(MapKind::Large400).expect("explicit kind"),
            &large,
            &cfg,
        );
        assert!(
            large_json.contains("\"nonempty_chunks\": null"),
            "{large_json}"
        );
        assert!(
            large_json.contains("\"nonempty_managed\": null"),
            "{large_json}"
        );
        assert!(
            large_json.contains("\"final_nonempty_visible\": null"),
            "{large_json}"
        );
    }

    #[test]
    fn stream_sim_nonempty_subset_intersects_positional() {
        // Same 1-D setup as stream_sim_decimated_includes_beyond_*:
        // load 5, unload 7, LOD [16, 24, 32] m (dx*8 m per chunk),
        // path x=15 -> x=10. Nonempty subset = every even-x chunk.
        let cfg = StreamSimConfig {
            load_radius_chunks: 5,
            unload_radius_chunks: 7,
            lod_distances_m: [16.0, 24.0, 32.0],
            hysteresis_m: 16.0,
            check_interval_s: 0.25,
        };
        let dims = IVec3::new(30, 1, 1);
        let path = [IVec3::new(15, 0, 0), IVec3::new(10, 0, 0)];
        let nonempty: HashSet<IVec3> = (0..30)
            .filter(|x| x % 2 == 0)
            .map(|x| IVec3::new(x, 0, 0))
            .collect();
        let with_set = simulate_stream_path(&path, dims, &cfg, Some(&nonempty));
        let no_set = simulate_stream_path(&path, dims, &cfg, None);
        // Positional numbers identical with/without the set.
        assert_eq!(with_set.peak_managed, no_set.peak_managed);
        assert_eq!(with_set.peak_decimated, no_set.peak_decimated);
        assert_eq!(with_set.peak_visible, no_set.peak_visible);
        assert_eq!(with_set.churn, no_set.churn);
        assert_eq!(with_set.final_managed, no_set.final_managed);
        for (a, b) in with_set.steps.iter().zip(&no_set.steps) {
            assert_eq!(a.managed, b.managed);
            assert_eq!(a.decimated, b.decimated);
            assert_eq!(a.visible, b.visible);
            assert_eq!(a.spawned_this_step, b.spawned_this_step);
            assert_eq!(a.despawned_this_step, b.despawned_this_step);
            assert_eq!(b.nonempty_managed, None);
        }
        // Step 0 (camera x=15): positional managed x=10..=20 (11).
        // Even-x subset ∩ managed = {10,12,14,16,18,20} (6); bands by
        // dx: 10 Beyond, 12 Far, 14/16 Near, 18 Far, 20 Beyond, so
        // visible = {12,14,16,18} (4), decimated = Far+Beyond ∩ set (4).
        let s0 = with_set.steps[0];
        assert_eq!(s0.managed, 11);
        assert_eq!(s0.nonempty_managed, Some(6));
        assert_eq!(s0.nonempty_visible, Some(4));
        assert_eq!(s0.nonempty_decimated, Some(4));
        assert_eq!(s0.nonempty_spawned_this_step, Some(6));
        assert_eq!(s0.nonempty_despawned_this_step, Some(0));
        // Step 1 (camera x=10): positional managed x=5..=17 (13);
        // even ∩ managed = {6,8,10,12,14,16} (6); bands: 6 Beyond,
        // 8/12 Mid, 10 Near, 14/16 Beyond, so visible = {8,10,12} (3),
        // decimated = {6,14,16} (3). Events: despawned {18,19,20} ∩
        // even = {18,20} (2); spawned {5,6,7,8,9} ∩ even = {6,8} (2).
        let s1 = with_set.steps[1];
        assert_eq!(s1.managed, 13);
        assert_eq!(s1.nonempty_managed, Some(6));
        assert_eq!(s1.nonempty_visible, Some(3));
        assert_eq!(s1.nonempty_decimated, Some(3));
        assert_eq!(s1.nonempty_spawned_this_step, Some(2));
        assert_eq!(s1.nonempty_despawned_this_step, Some(2));
        // Aggregates restricted to the set.
        assert_eq!(with_set.peak_nonempty_managed, Some(6));
        assert_eq!(with_set.peak_nonempty_visible, Some(4));
        assert_eq!(with_set.peak_nonempty_decimated, Some(4));
        assert_eq!(with_set.total_nonempty_spawned, Some(8));
        assert_eq!(with_set.total_nonempty_despawned, Some(2));
        assert_eq!(with_set.nonempty_churn, Some(10));
        assert_eq!(with_set.final_nonempty_managed, Some(6));
        assert_eq!(with_set.final_nonempty_visible, Some(3));
        assert_eq!(with_set.final_nonempty_decimated, Some(3));
        // A supplied-but-empty set is truth available: Some(0), not None.
        let empty: HashSet<IVec3> = HashSet::new();
        let zero = simulate_stream_path(&path, dims, &cfg, Some(&empty));
        assert_eq!(zero.steps[0].nonempty_managed, Some(0));
        assert_eq!(zero.steps[0].nonempty_visible, Some(0));
        assert_eq!(zero.peak_nonempty_managed, Some(0));
        assert_eq!(zero.total_nonempty_spawned, Some(0));
        assert_eq!(zero.nonempty_churn, Some(0));
        assert_eq!(zero.final_nonempty_managed, Some(0));
        assert_eq!(zero.final_managed, no_set.final_managed);
    }

    #[test]
    fn voxel_at_scan_matches_procedural_grid_nonempty_set() {
        // Identity case (dims == MAP_DIMS): the resampling formula
        // in nonempty_chunk_set_via_voxel_at is the identity, so
        // the scan must reproduce the built procedural grid's
        // nonempty coords exactly. build_map(Procedural) goes
        // through remap_mapgen_palette (0 -> 0, non-zero -> non-zero),
        // which preserves nonempty-ness.
        let built = build_map(MapKind::Procedural);
        assert_eq!(built.grid.dims, shared::mapgen::MAP_DIMS);
        let grid_set = nonempty_chunk_set(&built.grid);
        let scan = nonempty_chunk_set_via_voxel_at(TEST_MAP_SEED as u64, shared::mapgen::MAP_DIMS);
        assert_eq!(scan, grid_set);
        assert_eq!(scan.len() as u64, nonempty_chunk_count(&built.grid));
        assert!(!scan.is_empty());
        // Non-positive dims scan nothing.
        assert!(nonempty_chunk_set_via_voxel_at(TEST_MAP_SEED as u64, IVec3::ZERO).is_empty());
    }

    #[test]
    fn voxel_at_scan_matches_scaled_resampling_of_base_grid() {
        // Scaled analog of generate_large_map at 2x instead of
        // 6.25x: build the expected set by sampling the built
        // procedural (base) grid with generate_large_map's own
        // formula (bx = x * MAP_WIDTH / dims.x, bz likewise, y
        // unchanged), early-exiting per chunk. Together with the
        // identity-case test above (voxel_at == base grid) this
        // proves the scan reproduces a resampled grid's nonempty
        // set; LARGE_MAP_DIMS is the same formula with different
        // dims, and its count is pinned in
        // large400_stream_sim_truth_via_voxel_at_scan below. The
        // large grid itself (~246 MB) is deliberately not built.
        let dims = IVec3::new(512, shared::mapgen::MAP_HEIGHT, 512);
        let base = build_map(MapKind::Procedural).grid;
        assert_eq!(base.dims, shared::mapgen::MAP_DIMS);
        let chunks = VoxelGrid::chunks_for_dims(dims);
        let mut expected = HashSet::new();
        for cz in 0..chunks.z {
            for cy in 0..chunks.y {
                'next_chunk: for cx in 0..chunks.x {
                    let chunk = IVec3::new(cx, cy, cz);
                    let (min, max_exclusive) = VoxelGrid::chunk_bounds(chunk);
                    let min = min.clamp(IVec3::ZERO, dims);
                    let max_exclusive = max_exclusive.clamp(IVec3::ZERO, dims);
                    for z in min.z..max_exclusive.z {
                        let bz = z * shared::mapgen::MAP_DEPTH / dims.z;
                        for y in min.y..max_exclusive.y {
                            for x in min.x..max_exclusive.x {
                                let bx = x * shared::mapgen::MAP_WIDTH / dims.x;
                                if base.get(IVec3::new(bx, y, bz)) != 0 {
                                    expected.insert(chunk);
                                    continue 'next_chunk;
                                }
                            }
                        }
                    }
                }
            }
        }
        let scan = nonempty_chunk_set_via_voxel_at(TEST_MAP_SEED as u64, dims);
        assert_eq!(scan, expected);
        assert!(!expected.is_empty());
    }

    #[test]
    fn large400_stream_sim_truth_via_voxel_at_scan() {
        // Explicit large400 CLI path: no grid built, but the
        // nonempty set comes from the voxel_at scan. 2759 is the
        // known nonempty-chunk count of the built large grid
        // (mapbench large400 smoke, #128); the scan is the system
        // under test here and runs in a few seconds in debug
        // thanks to per-chunk early exit + the repeated-base-voxel
        // memo, so this stays un-ignored. Positional results must
        // be identical to the truth-suppressed dims report (and
        // to the #140 headline numbers asserted there).
        let cfg = StreamSimConfig::default();
        let (source, report) = stream_sim_source_and_report(
            MapKind::Large400,
            &cfg,
            StreamSimPathKind::Straight,
            false,
        );
        assert!(
            source.contains("nonempty_chunk_set_via_voxel_at"),
            "{source}"
        );
        assert_eq!(report.chunks_dims, IVec3::new(50, 2, 50));
        assert_eq!(report.total_chunks, 5000);
        assert_eq!(report.nonempty_chunks, Some(2759));
        let dims_report = stream_sim_for_dims(shared::mapgen::LARGE_MAP_DIMS, &cfg);
        assert_eq!(dims_report.nonempty_chunks, None);
        // Positional identity (same dims/path, shared core).
        let (r, d) = (&report.result, &dims_report.result);
        assert_eq!(r.peak_managed, d.peak_managed);
        assert_eq!(r.peak_managed_columns, d.peak_managed_columns);
        assert_eq!(r.peak_decimated, d.peak_decimated);
        assert_eq!(r.peak_far, d.peak_far);
        assert_eq!(r.peak_beyond, d.peak_beyond);
        assert_eq!(r.peak_visible, d.peak_visible);
        assert_eq!(r.total_spawned, d.total_spawned);
        assert_eq!(r.total_despawned, d.total_despawned);
        assert_eq!(r.churn, d.churn);
        assert_eq!(r.total_category_changes, d.total_category_changes);
        assert_eq!(r.final_managed, d.final_managed);
        assert_eq!(r.final_decimated, d.final_decimated);
        assert_eq!(r.final_visible, d.final_visible);
        assert_eq!(r.steps.len(), d.steps.len());
        for (a, b) in r.steps.iter().zip(&d.steps) {
            assert_eq!(a.chunk, b.chunk);
            assert_eq!(a.managed, b.managed);
            assert_eq!(a.managed_columns, b.managed_columns);
            assert_eq!(a.decimated, b.decimated);
            assert_eq!(a.far, b.far);
            assert_eq!(a.beyond, b.beyond);
            assert_eq!(a.visible, b.visible);
            assert_eq!(a.spawned_this_step, b.spawned_this_step);
            assert_eq!(a.despawned_this_step, b.despawned_this_step);
            assert_eq!(a.category_changes, b.category_changes);
            assert_eq!(b.nonempty_managed, None);
            assert!(a.nonempty_managed.is_some());
        }
        // Headline nonempty numbers from the first smoke of this
        // path (deterministic for TEST_MAP_SEED): step 0 loads
        // 629 nonempty chunks, peaking at 1297 managed.
        assert_eq!(r.steps[0].nonempty_managed, Some(629));
        assert_eq!(r.peak_nonempty_managed, Some(1297));
        assert_eq!(r.peak_nonempty_visible, Some(1156));
        assert_eq!(r.peak_nonempty_decimated, Some(789));
        assert_eq!(r.total_nonempty_spawned, Some(2083));
        assert_eq!(r.total_nonempty_despawned, Some(1319));
        assert_eq!(r.nonempty_churn, Some(3402));
        assert_eq!(r.final_nonempty_managed, Some(764));
        assert_eq!(r.final_nonempty_visible, Some(635));
        assert_eq!(r.final_nonempty_decimated, Some(472));
        // Renderers emit numbers, never null, for large400.
        let text = render_stream_sim_text(MapKind::Large400, &source, &report, &cfg);
        assert!(
            text.contains("nonempty_chunks=2759 (ground truth)"),
            "{text}"
        );
        assert!(
            text.contains("nonempty-aware: peak nonempty managed: 1297"),
            "{text}"
        );
        assert!(!text.contains("nonempty_chunks=null"), "{text}");
        assert!(!text.contains("nonempty-aware: null"), "{text}");
        let json = render_stream_sim_json(MapKind::Large400, &source, &report, &cfg);
        assert!(json.contains("\"nonempty_chunks\": 2759"), "{json}");
        assert!(json.contains("\"peak_nonempty_managed\": 1297"), "{json}");
        assert!(!json.contains("\"nonempty_chunks\": null"), "{json}");
        assert!(!json.contains("\"peak_nonempty_visible\": null"), "{json}");
        // Absent-flag straight output stays in the legacy shape: no
        // additive summary `path` key, original path line in text.
        assert!(!json.contains("\"path\":"), "{json}");
        assert!(
            text.contains(
                "path: camera chunk x=0..=49 step 1 chunk along +x at centre (y=0, z=25)"
            ),
            "{text}"
        );
    }

    #[test]
    fn stream_sim_circle_path_invariants_and_radius() {
        let cfg = StreamSimConfig::default();
        // Path-kind parsing/labels/default.
        assert_eq!(StreamSimPathKind::default(), StreamSimPathKind::Straight);
        assert_eq!(
            StreamSimPathKind::parse("straight"),
            Some(StreamSimPathKind::Straight)
        );
        assert_eq!(
            StreamSimPathKind::parse("circle"),
            Some(StreamSimPathKind::Circle)
        );
        assert_eq!(StreamSimPathKind::parse("bogus"), None);
        assert_eq!(StreamSimPathKind::Straight.label(), "straight");
        assert_eq!(StreamSimPathKind::Circle.label(), "circle");
        // Radius derivation comes from the mirrored config's load
        // radius (19 at Low 150 m), capped by the chunk grid — not a
        // magic number: a config with load 2 caps at 2 on large400.
        assert_eq!(
            stream_sim_circle_radius_chunks(shared::mapgen::LARGE_MAP_DIMS, &cfg),
            19
        );
        assert_eq!(stream_sim_circle_radius_chunks(TEST_MAP_DIMS, &cfg), 3);
        assert_eq!(
            stream_sim_circle_radius_chunks(shared::mapgen::MAP_DIMS, &cfg),
            3
        );
        let small_cfg = StreamSimConfig {
            load_radius_chunks: 2,
            unload_radius_chunks: 4,
            lod_distances_m: [1000.0, 2000.0, 3000.0],
            hysteresis_m: 16.0,
            check_interval_s: 0.25,
        };
        assert_eq!(
            stream_sim_circle_radius_chunks(shared::mapgen::LARGE_MAP_DIMS, &small_cfg),
            2
        );
        // Tiny grids: (min(chunks_x, chunks_z) - 1) / 2 == 0.
        assert_eq!(
            stream_sim_circle_radius_chunks(IVec3::new(32, 32, 32), &cfg),
            0
        );
        assert_eq!(
            stream_sim_circle_radius_chunks(IVec3::new(64, 32, 64), &cfg),
            0
        );
        assert_eq!(stream_sim_circle_radius_chunks(IVec3::ZERO, &cfg), 0);
        // Pure circle invariants on large400 dims (chunks 50x2x50,
        // centre (25,0,25) — y mirrors the straight centre-row)
        // for every CLI-reachable radius under the Low defaults.
        let dims = shared::mapgen::LARGE_MAP_DIMS;
        for r in 1..=19 {
            let path = stream_sim_circle_path_chunks(dims, r);
            let expected_steps = (2.0 * std::f32::consts::PI * r as f32).ceil() as i32;
            assert_eq!(path.len() as i32, expected_steps, "r={r}");
            assert_eq!(path[0], IVec3::new(25 + r, 0, 25), "r={r}");
            assert!(
                path.iter().all(|p| (0..50).contains(&p.x)
                    && (0..2).contains(&p.y)
                    && (0..50).contains(&p.z)
                    && p.y == 0),
                "r={r} out of bounds: {path:?}"
            );
            for w in path.windows(2) {
                assert!(
                    (w[1].x - w[0].x).abs() <= 1
                        && (w[1].y - w[0].y).abs() <= 1
                        && (w[1].z - w[0].z).abs() <= 1,
                    "r={r} consecutive jump {:?} -> {:?}",
                    w[0],
                    w[1]
                );
            }
            let (first, last) = (path[0], *path.last().expect("nonempty for r>=1"));
            assert!(
                (last.x - first.x).abs() <= 1
                    && (last.y - first.y).abs() <= 1
                    && (last.z - first.z).abs() <= 1,
                "r={r} loop does not close: first {first:?} last {last:?}"
            );
        }
        // Headline step counts pin the ceil(2*pi*R) formula.
        assert_eq!(stream_sim_circle_path_chunks(dims, 1).len(), 7);
        assert_eq!(stream_sim_circle_path_chunks(dims, 3).len(), 19);
        assert_eq!(stream_sim_circle_path_chunks(dims, 19).len(), 120);
        // Oversized radius: clamped into chunk bounds, invariants hold.
        let clamped = stream_sim_circle_path_chunks(IVec3::new(128, 32, 128), 10);
        assert_eq!(clamped.len(), 63);
        assert!(
            clamped
                .iter()
                .all(|p| (0..4).contains(&p.x) && (0..4).contains(&p.z))
        );
        assert!(
            clamped
                .windows(2)
                .all(|w| (w[1].x - w[0].x).abs() <= 1 && (w[1].z - w[0].z).abs() <= 1)
        );
        // Degenerate radius / dims: single centre step / empty.
        assert_eq!(
            stream_sim_circle_path_chunks(IVec3::new(64, 32, 64), 0),
            vec![IVec3::new(1, 0, 1)]
        );
        assert_eq!(
            stream_sim_circle_path_chunks(IVec3::new(64, 32, 64), -3),
            vec![IVec3::new(1, 0, 1)]
        );
        assert!(stream_sim_circle_path_chunks(IVec3::ZERO, 5).is_empty());
        // Dispatch helper: straight is unchanged, circle derives its
        // radius from cfg, tiny grids fall back to the centre step.
        assert_eq!(
            stream_sim_camera_path_for_kind(dims, &cfg, StreamSimPathKind::Straight),
            stream_sim_camera_path(dims)
        );
        let circ = stream_sim_camera_path_for_kind(dims, &cfg, StreamSimPathKind::Circle);
        assert_eq!(circ.len(), 120);
        assert_eq!(circ[0], IVec3::new(44, 0, 25));
        assert_eq!(
            stream_sim_camera_path_for_kind(
                IVec3::new(64, 32, 64),
                &cfg,
                StreamSimPathKind::Circle
            ),
            vec![IVec3::new(1, 0, 1)]
        );
    }

    #[test]
    fn stream_sim_circle_sim_bounds_and_hysteresis_final() {
        // Synthetic 30x1x30 chunk grid (960x32x960 voxels), small
        // radii so the disc arithmetic stays checkable by hand:
        // load disc r=5 has 81 columns, unload disc r=7 has 149.
        let cfg = StreamSimConfig {
            load_radius_chunks: 5,
            unload_radius_chunks: 7,
            lod_distances_m: [16.0, 24.0, 32.0],
            hysteresis_m: 16.0,
            check_interval_s: 0.25,
        };
        let dims = IVec3::new(960, 32, 960);
        let report = stream_sim_for_dims_with_path_kind(dims, &cfg, StreamSimPathKind::Circle);
        assert_eq!(report.path_kind, StreamSimPathKind::Circle);
        assert_eq!(report.path_radius_chunks, Some(5));
        assert_eq!(report.chunks_dims, IVec3::new(30, 1, 30));
        assert_eq!(report.path.len(), 32);
        assert_eq!(report.path[0], IVec3::new(20, 0, 15));
        // R=5 closes exactly: the last step equals the first chunk.
        assert_eq!(report.path.last(), Some(&report.path[0]));
        let r = &report.result;
        // Step 0 starts from an empty managed set, so it is exactly
        // the (unclipped) load disc at the first camera chunk.
        let load_disc = stream_sim_desired_chunks(IVec3::ZERO, cfg.load_radius_chunks).len();
        let unload_disc = stream_sim_desired_chunks(IVec3::ZERO, cfg.unload_radius_chunks).len();
        assert_eq!(load_disc, 81);
        assert_eq!(unload_disc, 149);
        assert_eq!(r.steps[0].managed, load_disc);
        // Positional bound: after every pass, every managed chunk is
        // within the unload radius of that pass's camera (the unload
        // step removes the rest, spawns only load within), so peak
        // columns fit one unload disc and peak managed fits it times
        // the Y-layer count (1 here).
        assert!(r.peak_managed_columns <= unload_disc);
        assert!(r.peak_managed <= unload_disc * report.chunks_dims.y as usize);
        for s in &r.steps {
            assert!(s.visible <= s.managed, "{s:?}");
            assert!(s.decimated <= s.managed, "{s:?}");
            assert_eq!(s.decimated, s.far + s.beyond, "{s:?}");
            assert_eq!(s.visible, s.managed - s.beyond, "{s:?}");
        }
        // Closed-loop final state. Exact equality with step 0 is NOT
        // expected and NOT claimed: the last camera chunk equals the
        // first, so the final managed set certainly contains the
        // load disc at that chunk (missing desired columns spawn) —
        // hence final >= initial is provable — but chunks loaded
        // en route that are still within the *unload* radius at the
        // final camera (the hysteresis band, load < dist <= unload)
        // are retained, inflating the final set beyond step 0's
        // load-only disc. Pin both the provable invariant and the
        // actual deterministic numbers.
        assert!(r.final_managed >= r.steps[0].managed);
        assert_eq!(r.steps[0].managed, 81);
        assert_eq!(r.final_managed, 109);
        assert_eq!(r.peak_managed, 112);
    }

    #[test]
    fn stream_sim_circle_renderers_and_cli_path_flag() {
        let cfg = StreamSimConfig::default();
        let dims = TEST_MAP_DIMS; // chunks 8x2x8, circle R=3, 19 steps
        let absent = stream_sim_for_dims(dims, &cfg);
        let explicit_straight =
            stream_sim_for_dims_with_path_kind(dims, &cfg, StreamSimPathKind::Straight);
        let circle = stream_sim_for_dims_with_path_kind(dims, &cfg, StreamSimPathKind::Circle);
        assert_eq!(circle.path_radius_chunks, Some(3));
        assert_eq!(circle.path.len(), 19);
        assert_eq!(circle.path[0], IVec3::new(7, 0, 4));
        // Text: explicit straight is byte-identical to absent-flag
        // straight; circle gets its own path line; footers shared.
        let t_absent = render_stream_sim_text(MapKind::Fixed, "src", &absent, &cfg);
        let t_straight = render_stream_sim_text(MapKind::Fixed, "src", &explicit_straight, &cfg);
        assert_eq!(t_absent, t_straight);
        assert!(
            t_absent
                .contains("path: camera chunk x=0..=7 step 1 chunk along +x at centre (y=0, z=4)"),
            "{t_absent}"
        );
        let t_circle = render_stream_sim_text(MapKind::Fixed, "src", &circle, &cfg);
        assert!(
            t_circle.contains(
                "path: camera chunk circle radius_chunks=3 steps=19 closed loop at centre-row y=0"
            ),
            "{t_circle}"
        );
        assert!(t_circle.contains("stream-sim steps: 19"), "{t_circle}");
        // JSON: absent straight has no `path` key (legacy shape);
        // explicit straight differs only by the additive key;
        // circle carries `"path": "circle"` in the summary with the
        // steps array shape unchanged.
        let j_absent = render_stream_sim_json(MapKind::Fixed, "src", &absent, &cfg);
        assert!(!j_absent.contains("\"path\":"), "{j_absent}");
        let j_straight = render_stream_sim_json(MapKind::Fixed, "src", &explicit_straight, &cfg);
        assert!(
            j_straight.contains("\"summary\": {\"path\": \"straight\""),
            "{j_straight}"
        );
        assert_eq!(
            j_straight.replace("\"path\": \"straight\", ", ""),
            j_absent,
            "explicit straight JSON must equal absent-flag JSON apart from the additive path key"
        );
        let j_circle = render_stream_sim_json(MapKind::Fixed, "src", &circle, &cfg);
        assert!(
            j_circle.contains("\"summary\": {\"path\": \"circle\""),
            "{j_circle}"
        );
        assert!(j_circle.contains("\"chunk\": [7, 0, 4]"), "{j_circle}");
        assert!(j_circle.contains("\"steps\": 19"), "{j_circle}");
        // Grid path + circle: nonempty truth flows through unchanged.
        let g = grid_with(dims, &[IVec3::new(0, 0, 0)]);
        let grid_circle = stream_sim_for_grid_with_path_kind(&g, &cfg, StreamSimPathKind::Circle);
        assert_eq!(grid_circle.nonempty_chunks, Some(1));
        assert_eq!(grid_circle.result.steps.len(), 19);
        assert_eq!(grid_circle.result.final_nonempty_managed, Some(1));
        // CLI usage errors (no map built on these paths): unknown or
        // missing path values, both spellings; --chunks with a path
        // flag (which implies --stream-sim) still exits 2.
        assert_eq!(
            run_cli(&[
                "--stream-sim".to_string(),
                "--stream-sim-path".to_string(),
                "bogus".to_string(),
                "fixed".to_string()
            ]),
            2
        );
        assert_eq!(
            run_cli(&["--stream-sim-path".to_string(), "bogus".to_string()]),
            2
        );
        assert_eq!(run_cli(&["--stream-sim-path".to_string()]), 2);
        assert_eq!(
            run_cli(&["--stream-sim-path=bogus".to_string(), "fixed".to_string()]),
            2
        );
        assert_eq!(
            run_cli(&[
                "--chunks".to_string(),
                "--stream-sim-path".to_string(),
                "circle".to_string(),
                "fixed".to_string()
            ]),
            2
        );
        assert!(USAGE.contains("--stream-sim-path"), "{USAGE}");
    }

    #[test]
    fn stream_sim_diagonal_path_invariants_and_parse() {
        // Path-kind parsing/labels.
        assert_eq!(
            StreamSimPathKind::parse("diagonal"),
            Some(StreamSimPathKind::Diagonal)
        );
        assert_eq!(StreamSimPathKind::Diagonal.label(), "diagonal");
        assert_eq!(StreamSimPathKind::parse("diagonals"), None);
        assert_eq!(StreamSimPathKind::parse("diag"), None);

        // Generic invariants over synthetic dims: length is exactly
        // max(chunks_x, chunks_z), endpoints are the grid corners at
        // the straight/circle centre-row y, every step advances each
        // axis by 0 or 1 (never backwards, y fixed), and no chunk
        // repeats (the max axis advances by exactly 1 per step).
        let cases: [IVec3; 8] = [
            IVec3::new(32, 32, 32),         // 1x1x1 chunks (steps == 1)
            IVec3::new(32, 32, 256),        // 1x1x8 chunks
            IVec3::new(256, 32, 32),        // 8x1x1 chunks
            TEST_MAP_DIMS,                  // 8x2x8 chunks (fixed map)
            IVec3::new(1600, 48, 256),      // 50x2x8 chunks (large400-like, non-square)
            IVec3::new(256, 48, 1600),      // 8x2x50 chunks (transposed non-square)
            IVec3::new(160, 32, 96),        // 5x1x3 chunks (rounding pin below)
            shared::mapgen::LARGE_MAP_DIMS, // 50x2x50 chunks
        ];
        for dims in cases {
            let chunks = VoxelGrid::chunks_for_dims(dims);
            let centre_y = stream_sim_centre_chunk(dims, chunks).y;
            let path = stream_sim_diagonal_path_chunks(dims);
            assert_eq!(
                path.len() as i32,
                chunks.x.max(chunks.z),
                "len for dims {dims:?}"
            );
            assert_eq!(path[0], IVec3::new(0, centre_y, 0), "dims {dims:?}");
            assert_eq!(
                *path.last().expect("steps >= 1 for positive dims"),
                IVec3::new(chunks.x - 1, centre_y, chunks.z - 1),
                "dims {dims:?}"
            );
            assert!(
                path.iter().all(|p| p.y == centre_y
                    && (0..chunks.x).contains(&p.x)
                    && (0..chunks.y).contains(&p.y)
                    && (0..chunks.z).contains(&p.z)),
                "dims {dims:?} out of bounds or off centre-row: {path:?}"
            );
            for w in path.windows(2) {
                let (dx, dy, dz) = (w[1].x - w[0].x, w[1].y - w[0].y, w[1].z - w[0].z);
                assert!(
                    (0..=1).contains(&dx) && (0..=1).contains(&dz) && dy == 0,
                    "dims {dims:?} bad step {:?} -> {:?}",
                    w[0],
                    w[1]
                );
                assert!(
                    dx + dz >= 1,
                    "dims {dims:?} repeated chunk {:?} -> {:?}",
                    w[0],
                    w[1]
                );
            }
        }
        // 1x1 chunk grid: single corner step, no division by zero.
        assert_eq!(
            stream_sim_diagonal_path_chunks(IVec3::new(32, 32, 32)),
            vec![IVec3::new(0, 0, 0)]
        );
        // Square fixed dims: plain (i, centre_y, i) diagonal.
        assert_eq!(
            stream_sim_diagonal_path_chunks(TEST_MAP_DIMS),
            (0..8).map(|i| IVec3::new(i, 0, i)).collect::<Vec<_>>()
        );
        // Rounding pin (half up): chunks 5x1x3, steps = 5, z =
        // round(i * 2 / 4) = 0, 1, 1, 2, 2 for i = 0..5.
        assert_eq!(
            stream_sim_diagonal_path_chunks(IVec3::new(160, 32, 96)),
            vec![
                IVec3::new(0, 0, 0),
                IVec3::new(1, 0, 1),
                IVec3::new(2, 0, 1),
                IVec3::new(3, 0, 2),
                IVec3::new(4, 0, 2),
            ]
        );
        // Non-square analog: 50x2x8 chunks walk 50 steps, x = i.
        let rect = stream_sim_diagonal_path_chunks(IVec3::new(1600, 48, 256));
        assert_eq!(rect.len(), 50);
        assert_eq!(rect[0], IVec3::new(0, 0, 0));
        assert_eq!(rect[49], IVec3::new(49, 0, 7));
        // Degenerate dims: empty, as straight/circle.
        assert!(stream_sim_diagonal_path_chunks(IVec3::ZERO).is_empty());
        // Dispatch helper: diagonal ignores cfg, straight unchanged.
        let cfg = StreamSimConfig::default();
        assert_eq!(
            stream_sim_camera_path_for_kind(TEST_MAP_DIMS, &cfg, StreamSimPathKind::Diagonal),
            stream_sim_diagonal_path_chunks(TEST_MAP_DIMS)
        );
        assert_eq!(
            stream_sim_camera_path_for_kind(TEST_MAP_DIMS, &cfg, StreamSimPathKind::Straight),
            stream_sim_camera_path(TEST_MAP_DIMS)
        );
    }

    #[test]
    fn stream_sim_diagonal_sim_renderers_and_cli_path_flag() {
        let cfg = StreamSimConfig::default();
        let built = build_map(MapKind::Fixed);
        let report =
            stream_sim_for_grid_with_path_kind(&built.grid, &cfg, StreamSimPathKind::Diagonal);
        assert_eq!(report.path_kind, StreamSimPathKind::Diagonal);
        assert!(report.path_explicit);
        assert_eq!(report.path_radius_chunks, None);
        assert_eq!(report.chunks_dims, IVec3::new(8, 2, 8));
        assert_eq!(report.path, stream_sim_diagonal_path_chunks(TEST_MAP_DIMS));
        assert_eq!(report.path[0], IVec3::new(0, 0, 0));
        assert_eq!(report.path[7], IVec3::new(7, 0, 7));
        let r = &report.result;
        assert_eq!(r.steps.len(), 8);
        // Characterization pins (observed from the first diagonal
        // fixed smoke; deterministic, not invariants): the 64 m map
        // fits inside one load disc from every camera chunk, so
        // step 0 loads all 128 positional chunks (64 ground-truth
        // nonempty) and nothing ever unloads — the same totals as
        // straight on this small map, which says nothing about
        // larger grids (see the large400 pins below).
        assert_eq!(r.steps[0].chunk, IVec3::new(0, 0, 0));
        assert_eq!(r.steps[0].managed, 128);
        assert_eq!(r.steps[0].nonempty_managed, Some(64));
        assert_eq!(r.peak_managed, 128);
        assert_eq!(r.peak_managed_columns, 64);
        assert_eq!(r.peak_decimated, 0);
        assert_eq!(r.peak_visible, 128);
        assert_eq!(r.total_spawned, 128);
        assert_eq!(r.total_despawned, 0);
        assert_eq!(r.churn, 128);
        assert_eq!(r.total_category_changes, 0);
        assert_eq!(r.final_managed, 128);
        assert_eq!(report.nonempty_chunks, Some(64));
        assert_eq!(r.peak_nonempty_managed, Some(64));
        assert_eq!(r.peak_nonempty_visible, Some(64));
        assert_eq!(r.peak_nonempty_decimated, Some(0));
        assert_eq!(r.total_nonempty_spawned, Some(64));
        assert_eq!(r.nonempty_churn, Some(64));
        assert_eq!(r.final_nonempty_managed, Some(64));
        // Text renderer: diagonal path line, shared footers.
        let text = render_stream_sim_text(MapKind::Fixed, "src", &report, &cfg);
        assert!(
            text.contains(
                "path: camera chunk diagonal (0,0,0)..=(7,0,7) steps=8 main diagonal at \
                 centre-row y=0"
            ),
            "{text}"
        );
        assert!(text.contains("stream-sim steps: 8"), "{text}");
        assert!(text.contains("churn (spawn+despawn): 128"), "{text}");
        assert!(
            text.contains("nonempty-aware: peak nonempty managed: 64"),
            "{text}"
        );
        // JSON renderer: additive summary `path` key (explicit /
        // non-default), steps shape unchanged.
        let json = render_stream_sim_json(MapKind::Fixed, "src", &report, &cfg);
        assert!(
            json.contains("\"summary\": {\"path\": \"diagonal\""),
            "{json}"
        );
        assert!(json.contains("\"chunk\": [0, 0, 0]"), "{json}");
        assert!(json.contains("\"chunk\": [7, 0, 7]"), "{json}");
        assert!(json.contains("\"steps\": 8"), "{json}");
        assert!(json.contains("\"nonempty_chunks\": 64"), "{json}");
        assert!(!json.contains("\"nonempty_chunks\": null"), "{json}");
        // Dims-only diagonal: same positional core, truth suppressed.
        let dims_report =
            stream_sim_for_dims_with_path_kind(TEST_MAP_DIMS, &cfg, StreamSimPathKind::Diagonal);
        assert_eq!(dims_report.path, report.path);
        assert_eq!(dims_report.result.peak_managed, r.peak_managed);
        assert_eq!(dims_report.result.churn, r.churn);
        assert_eq!(dims_report.result.final_managed, r.final_managed);
        assert_eq!(dims_report.nonempty_chunks, None);
        assert_eq!(dims_report.result.peak_nonempty_managed, None);
        assert_eq!(dims_report.result.nonempty_churn, None);
        let dims_json = render_stream_sim_json(MapKind::Fixed, "src", &dims_report, &cfg);
        assert!(
            dims_json.contains("\"summary\": {\"path\": \"diagonal\""),
            "{dims_json}"
        );
        assert!(
            dims_json.contains("\"nonempty_chunks\": null"),
            "{dims_json}"
        );
        // CLI: space and `=value` forms accepted (implies
        // --stream-sim; fixed map only, cheap), unknown values and
        // --chunks combinations still exit 2 before building.
        assert_eq!(
            run_cli(&[
                "--stream-sim-path".to_string(),
                "diagonal".to_string(),
                "fixed".to_string()
            ]),
            0
        );
        assert_eq!(
            run_cli(&[
                "--stream-sim-path=diagonal".to_string(),
                "fixed".to_string()
            ]),
            0
        );
        assert_eq!(
            run_cli(&[
                "--stream-sim-path".to_string(),
                "diagonalx".to_string(),
                "fixed".to_string()
            ]),
            2
        );
        assert_eq!(
            run_cli(&[
                "--stream-sim-path=diagonalx".to_string(),
                "fixed".to_string()
            ]),
            2
        );
        assert_eq!(
            run_cli(&[
                "--stream-sim-path".to_string(),
                "diagonal".to_string(),
                "bogus".to_string()
            ]),
            2
        );
        assert_eq!(
            run_cli(&[
                "--chunks".to_string(),
                "--stream-sim-path".to_string(),
                "diagonal".to_string(),
                "fixed".to_string()
            ]),
            2
        );
        assert!(USAGE.contains("circle|diagonal|straight"), "{USAGE}");
    }

    #[test]
    fn large400_stream_sim_diagonal_truth_via_voxel_at_scan() {
        // Explicit large400 diagonal CLI path: no grid built, truth
        // from the voxel_at scan, diagonal path through the same
        // shared core. Characterization pins below are the first
        // diagonal large400 smoke numbers (deterministic for
        // TEST_MAP_SEED); positional results must match the
        // dims-only diagonal report exactly.
        let cfg = StreamSimConfig::default();
        let (source, report) = stream_sim_source_and_report(
            MapKind::Large400,
            &cfg,
            StreamSimPathKind::Diagonal,
            true,
        );
        assert!(
            source.contains("nonempty_chunk_set_via_voxel_at"),
            "{source}"
        );
        assert_eq!(report.path_kind, StreamSimPathKind::Diagonal);
        assert_eq!(report.path_radius_chunks, None);
        assert_eq!(report.chunks_dims, IVec3::new(50, 2, 50));
        assert_eq!(report.total_chunks, 5000);
        assert_eq!(report.nonempty_chunks, Some(2759));
        assert_eq!(report.path.len(), 50);
        assert_eq!(report.path[0], IVec3::new(0, 0, 0));
        assert_eq!(report.path[49], IVec3::new(49, 0, 49));
        let r = &report.result;
        assert_eq!(r.steps.len(), 50);
        assert_eq!(r.steps[0].managed, 604);
        assert_eq!(r.steps[0].nonempty_managed, Some(341));
        assert_eq!(r.peak_managed, 2448);
        assert_eq!(r.peak_managed_columns, 1224);
        assert_eq!(r.peak_decimated, 1470);
        assert_eq!(r.peak_visible, 2202);
        assert_eq!(r.total_spawned, 3896);
        assert_eq!(r.total_despawned, 3166);
        assert_eq!(r.churn, 7062);
        assert_eq!(r.total_category_changes, 5236);
        assert_eq!(r.final_managed, 730);
        assert_eq!(r.peak_nonempty_managed, Some(1301));
        assert_eq!(r.peak_nonempty_visible, Some(1170));
        assert_eq!(r.peak_nonempty_decimated, Some(796));
        assert_eq!(r.total_nonempty_spawned, Some(2117));
        assert_eq!(r.total_nonempty_despawned, Some(1697));
        assert_eq!(r.nonempty_churn, Some(3814));
        assert_eq!(r.final_nonempty_managed, Some(420));
        assert_eq!(r.final_nonempty_visible, Some(342));
        assert_eq!(r.final_nonempty_decimated, Some(258));
        // Positional identity with the truth-suppressed dims-only
        // diagonal report (same dims/path, shared core).
        let dims_report = stream_sim_for_dims_with_path_kind(
            shared::mapgen::LARGE_MAP_DIMS,
            &cfg,
            StreamSimPathKind::Diagonal,
        );
        assert_eq!(dims_report.nonempty_chunks, None);
        assert_eq!(dims_report.path, report.path);
        let d = &dims_report.result;
        assert_eq!(d.peak_managed, r.peak_managed);
        assert_eq!(d.peak_managed_columns, r.peak_managed_columns);
        assert_eq!(d.peak_decimated, r.peak_decimated);
        assert_eq!(d.peak_visible, r.peak_visible);
        assert_eq!(d.churn, r.churn);
        assert_eq!(d.total_category_changes, r.total_category_changes);
        assert_eq!(d.final_managed, r.final_managed);
        assert_eq!(d.peak_nonempty_managed, None);
        assert_eq!(d.nonempty_churn, None);
        // Renderers emit the diagonal path with numbers, never null.
        let text = render_stream_sim_text(MapKind::Large400, &source, &report, &cfg);
        assert!(
            text.contains(
                "path: camera chunk diagonal (0,0,0)..=(49,0,49) steps=50 main diagonal at \
                 centre-row y=0"
            ),
            "{text}"
        );
        assert!(
            text.contains("nonempty_chunks=2759 (ground truth)"),
            "{text}"
        );
        assert!(
            text.contains("nonempty-aware: peak nonempty managed: 1301"),
            "{text}"
        );
        assert!(!text.contains("nonempty_chunks=null"), "{text}");
        let json = render_stream_sim_json(MapKind::Large400, &source, &report, &cfg);
        assert!(
            json.contains("\"summary\": {\"path\": \"diagonal\""),
            "{json}"
        );
        assert!(json.contains("\"nonempty_chunks\": 2759"), "{json}");
        assert!(json.contains("\"peak_nonempty_managed\": 1301"), "{json}");
        assert!(!json.contains("\"nonempty_chunks\": null"), "{json}");
    }
}
