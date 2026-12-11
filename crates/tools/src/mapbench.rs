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
//! - `fixed`      — `shared::build_test_map(shared::TEST_MAP_SEED)`.
//! - `procedural` — the exact construction
//!   `shared::build_active_map()` uses under `BR_MAP=procedural`
//!   (`crates/shared/src/voxel.rs`): `shared::mapgen::generate_test_map(
//!   shared::TEST_MAP_SEED as u64)` followed by the pub
//!   `shared::remap_mapgen_grid(&mut grid)`. Both are the same calls the
//!   seam makes, so this path cannot drift from the live map.
//! - `active` (default) — `shared::build_active_map()`. NOTE: the
//!   `BR_MAP` environment variable affects this selection and only this
//!   one: `BR_MAP=procedural` selects the procedural grid, any other
//!   value (or unset) selects the fixed test map. `fixed` and
//!   `procedural` as explicit arguments ignore `BR_MAP`.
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

use std::time::{Duration, Instant};

use glam::IVec3;
use shared::map_format::{MapData, encode_map};
use shared::{
    CHUNK_SIZE, TEST_MAP_SEED, VoxelGrid, build_active_map, build_test_map, procedural_map_enabled,
    remap_mapgen_grid,
};

/// Map name used for the BRMP size estimate (fixed so sizes are
/// comparable across maps; see module docs).
pub const BRMP_NAME: &str = "mapbench";

pub const USAGE: &str = "\
usage: tools mapbench [--json] [--chunks] [active|fixed|procedural|large400|all]
  --chunks    list per-chunk stats (coord, nonempty voxels, exposed
              faces) for one map kind instead of the totals report;
              cannot combine with `all`
  active      shared::build_active_map() (default; honors BR_MAP: \
`procedural` selects the procedural map, anything else the fixed test map)
  fixed       shared::build_test_map(TEST_MAP_SEED)
  procedural  shared::mapgen::generate_test_map(TEST_MAP_SEED as u64) \
+ shared::remap_mapgen_grid (same construction as BR_MAP=procedural)
  large400    shared::mapgen::generate_large_map(TEST_MAP_SEED as u64) \
+ shared::remap_mapgen_grid (1600x48x1600 voxels = 400x400 m; same \
construction as BR_MAP=large400)
  all         fixed + procedural sequentially (large400 excluded: run \
it separately, it takes seconds and ~250 MB of grid)";

/// Which grid to benchmark. `active` is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapKind {
    /// `shared::build_active_map()` — honors `BR_MAP` (see module docs).
    Active,
    /// `shared::build_test_map(shared::TEST_MAP_SEED)`.
    Fixed,
    /// `generate_test_map` + `remap_mapgen_grid`;
    /// [`MapKind::Active`] under `BR_MAP=procedural`.
    Procedural,
    /// `generate_large_map` + `remap_mapgen_grid` (400×400 m);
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
pub fn active_source_label(
    brmp_path: Option<&str>,
    large: bool,
    procedural: bool,
) -> String {
    match (brmp_path, large, procedural) {
        (Some(p), _, _) => {
            format!("shared::build_active_map() -> BRMP file (BR_MAP_FILE={p})")
        }
        (None, true, _) => {
            "shared::build_active_map() -> large400 (BR_MAP=large400)".to_string()
        }
        (None, false, true) => {
            "shared::build_active_map() -> procedural (BR_MAP=procedural)".to_string()
        }
        (None, false, false) => {
            "shared::build_active_map() -> fixed test map \
             (BR_MAP unset or not 'procedural'/'large400')"
                .to_string()
        }
    }
}

/// Build the grid for `kind` via shared pub APIs only, timing the
/// construction (see module docs for the exact calls per kind).
pub fn build_map(kind: MapKind) -> BuiltMap {
    let start = Instant::now();
    let (grid, source) = match kind {
        MapKind::Fixed => (
            build_test_map(TEST_MAP_SEED),
            "shared::build_test_map(shared::TEST_MAP_SEED)".to_string(),
        ),
        MapKind::Procedural => {
            let mut g = shared::mapgen::generate_test_map(TEST_MAP_SEED as u64);
            remap_mapgen_grid(&mut g);
            (
                g,
                "shared::mapgen::generate_test_map(TEST_MAP_SEED as u64) \
                 + shared::remap_mapgen_grid \
                 (same construction build_active_map uses under BR_MAP=procedural)"
                    .to_string(),
            )
        }
        MapKind::Large400 => {
            let mut g = shared::mapgen::generate_large_map(TEST_MAP_SEED as u64);
            remap_mapgen_grid(&mut g);
            (
                g,
                "shared::mapgen::generate_large_map(TEST_MAP_SEED as u64) \
                 + shared::remap_mapgen_grid \
                 (same construction build_active_map uses under BR_MAP=large400)"
                    .to_string(),
            )
        }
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

/// The 6 face-neighbour offsets.
const DIRS: [IVec3; 6] = [
    IVec3::new(1, 0, 0),
    IVec3::new(-1, 0, 0),
    IVec3::new(0, 1, 0),
    IVec3::new(0, -1, 0),
    IVec3::new(0, 0, 1),
    IVec3::new(0, 0, -1),
];

/// Exposed faces of one solid voxel: face neighbours that are empty
/// (out of grid counts as empty, matching [`VoxelGrid::get`]).
fn exposed_faces_at(grid: &VoxelGrid, coord: IVec3) -> u64 {
    DIRS.iter().filter(|&&d| grid.get(coord + d) == 0).count() as u64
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
                let mut faces = 0u64;
                for (coord, palette) in grid.chunk_voxels(chunk) {
                    if palette != 0 {
                        nonempty_voxels += 1;
                        faces += exposed_faces_at(grid, coord);
                    }
                }
                if nonempty_voxels > 0 {
                    out.push(ChunkStats {
                        chunk,
                        nonempty_voxels,
                        exposed_faces: faces,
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
         culling lowers per-frame draw calls. The 0B budget (<1500 draw calls, \
         plan.md:483) is for a 400 m map — these test maps are 64 m wide, so \
         the numbers are not directly comparable yet\n\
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

/// `mapbench` subcommand entry point. `args` excludes the `mapbench`
/// word. Returns the process exit code (0 ok, 2 usage).
pub fn run_cli(args: &[String]) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    let chunks_mode = args.iter().any(|a| a == "--chunks");
    let filtered: Vec<String> = args
        .iter()
        .filter(|a| *a != "--json" && *a != "--chunks")
        .cloned()
        .collect();
    let args: &[String] = &filtered;
    match args.first().map(|s| s.as_str()) {
        Some("-h") | Some("--help") | Some("help") => {
            println!("{USAGE}");
            return 0;
        }
        _ => {}
    }
    if args.len() > 1 {
        eprintln!("mapbench: too many arguments\n{USAGE}");
        return 2;
    }
    if chunks_mode && matches!(args.first().map(|s| s.as_str()), Some("all")) {
        eprintln!("mapbench: --chunks takes a single map kind, not `all`\n{USAGE}");
        return 2;
    }
    if matches!(args.first().map(|s| s.as_str()), Some("all")) {
        let kinds = bench_all_kinds();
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
    let built = build_map(kind);
    if chunks_mode {
        let chunks = per_chunk_stats(&built.grid);
        if json {
            println!(
                "{}",
                render_json_array(&render_chunk_json_objects(&chunks))
            );
        } else {
            println!(
                "mapbench chunks: {} ({})",
                kind.label(),
                built.source
            );
            let lines = render_chunk_lines(&chunks);
            if !lines.is_empty() {
                println!("{lines}");
            }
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
        assert!(report.contains("build_test_map"), "{report}");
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
        assert!(report.contains("generate_test_map"), "{report}");
        assert!(report.contains("remap_mapgen_grid"), "{report}");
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
        assert!(lines.contains("chunk (0,0,0): nonempty=1 faces=5"), "{lines}");
        assert!(lines.contains("chunk (1,0,0): nonempty=1 faces=5"), "{lines}");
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
        assert_eq!(
            bench_all_kinds(),
            [MapKind::Fixed, MapKind::Procedural]
        );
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
        assert!(active_source_label(Some("m.brmp"), true, true).contains("BRMP file (BR_MAP_FILE=m.brmp)"));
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
        assert!(json.contains("\"source\": \"src \\\"quoted\\\"\""), "{json}");
        assert!(json.contains("\"dims\": [4, 4, 4]"), "{json}");
        assert!(json.contains("\"dims_m\": [1.00, 1.00, 1.00]"), "{json}");
        assert!(json.contains("\"nonempty_voxels\": 1"), "{json}");
        assert!(json.contains("\"palette_ids_used\": [1]"), "{json}");
        assert!(json.contains("\"exposed_faces\": 6"), "{json}");
        assert!(json.contains(&format!("\"est_draw_calls\": {}", stats.est_draw_calls)), "{json}");
        assert!(json.contains("\"generation_ms\": 12.0"), "{json}");
    }
}
