# Tools usage

Covers the Rust tools binary (`crates/tools/**`), the Python/shell
asset scripts (`tools/`), and downloaded-asset provenance
(`assets/**`). **No asset in this repo was downloaded by these tools in
CI or by an agent**: scripts only fetch URLs an owner has verified and
written into `assets/MANIFEST.csv`. There are no hardcoded asset URLs
and no fabricated licences anywhere in `tools/`.

## Rust tools binary (`crates/tools`)

```sh
export CARGO_TARGET_DIR=/home/user/projects/battle-royale/target
cargo test -p tools
cargo run -q -p tools -- --help          # (also: no args)
cargo run -q -p tools -- vox <file.vox>  # stats; graceful error + exit 1 if missing/bad
cargo run -q -p tools -- mapcheck --active procedural   # validate live map (exit 1 = errors)
cargo run -q -p tools -- mapbench --json large400       # headless stats as JSON
cargo run -q -p tools -- replay --selftest
cargo run -q -p tools -- credits [assets/MANIFEST.csv]
cargo run -q -p tools -- bots            # points at the server-crate harness
```

- `vox <path>` — imports one MagicaVoxel `.vox` model
  (`tools::parse_vox_file`, typed `VoxError`s, never panics) and prints
  grid dims, voxel counts, palette usage and occupied bounds.
  Mapping: `grid.x = vox.x`, `grid.y = vox.z` (vox z is up),
  `grid.z = (size_y − 1) − vox.y` (flip documented in `lib.rs`); dims
  become `(size_x, size_z, size_y)`. Palette: RGBA file entry `i`
  (0..=254) → `palette_rgba[i+1]`; entry 255 is padding; index 0 is
  unused (grid empty). Only the first SIZE/XYZI model is imported.
  Imports are allocation-capped (`MAX_VOXEL_IMPORT_CELLS` = 128M cells,
  covering the 400 m map); an oversized SIZE is a typed `InvalidSize`
  error before any grid allocation. Chunk nesting is likewise capped
  (`MAX_VOXEL_CHUNK_DEPTH` = 32, typed `TooDeep`) so crafted deep
  nesting cannot overflow the recursive walker stack.
  Optional `vox <path> <out.dump|.brmp>` writes the grid as a tools dump
  (for `mapcheck`) or, by `.brmp` extension, as BRMP v1 with the full
  palette (loadable via `BR_MAP_FILE`, validated by `mapcheck`).
  `--json` anywhere prints the stats as one JSON object instead (write
  confirmations go to stderr).
- `mapcheck [--json] [--active [kind]] <dump|.brmp> [spawnfile]` —
  validates a map (rules/thresholds in `docs/MAP.md`): spawn
  ground/headroom, border, no-grapple ratio, per-spawn raycast-reachable
  grapple anchors, floating voxels, enclosed-void reachability. Input
  auto-detects BRMP (`.brmp`/magic, embedded spawns unless a spawnfile
  overrides) vs the tools dump; `--active [fixed|procedural|large400|
  active]` validates the live generated map in-process instead (all
  kinds validate with spawns; reachability still skips above 64M
  cells). `--json` anywhere switches to one JSON report object.
  Exit codes: 0 pass (warnings allowed), 1 validation errors,
  2 usage/IO/format (stderr text even with `--json`).
- `mapbench [--json] [active|fixed|procedural|large400|all]` — headless
  map geometry stats (no GPU): dims, nonempty voxels/chunks, exact
  exposed-face count, estimated draw calls (= nonempty chunks under the
  current renderer), BRMP encoded size, grid memory, generation time.
  `all` benches fixed+procedural (`large400` separately: seconds +
  ~250 MB grid). `--chunks` lists per-chunk stats for one kind instead
  of the totals. `--stream-sim` (combinable with `--json`, not with
  `--chunks` — that combination is a usage error, exit 2; `all` loops
  fixed+procedural sequentially like the totals) runs a headless
  positional simulation of the client chunk streamer instead: a
  documented mirror of the pure formulas in
  `crates/client/src/chunk_stream.rs` (tools cannot import the client
  crate) driven along a centre-row camera path (chunk x across the
  map at the world-centre y/z chunk, camera at the camera-chunk
  centre), one path step per throttled 0.25 s pass.
  `--stream-sim-path circle|diagonal|straight` (also `=value` form; implies
  `--stream-sim`, usable with `--json` and with `all` — both kinds
  loop; unknown/missing value is a usage error, exit 2) selects the
  camera path. Absent, the default straight centre-row output is
  byte-identical (text, JSON, footers) to before. `circle` is a
  deterministic closed loop of `ceil(2*pi*R)` steps at 1-chunk arc
  spacing (`angle = step / R`, offset `(round(cos*R),
  round(sin*R))`, clamped to chunk bounds; consecutive steps differ
  by at most 1 chunk per axis, last step equal/adjacent to the
  first) around the chunk-grid XZ midpoint at the straight path's
  centre-row y, with
  `R = min(load_radius_chunks, (min(chunks_x, chunks_z)-1)/2)` where
  `load_radius_chunks` is the mirrored config's (19 at Low 150 m) —
  no separate magic radius. Grids with a chunk axis of ≤2 degenerate
  to a single centre step. `diagonal` walks the main diagonal from
  `(0, centre_y, 0)` to `(chunks_x-1, centre_y, chunks_z-1)` —
  `centre_y` is the straight path's centre-row y (`chunk_coord_of`
  of the world centre, mirrored) — in `max(chunks_x, chunks_z)`
  single-chunk steps advancing x and z together: step `i` is at
  `round(i*(chunks_x-1)/(steps-1))`, `round(i*(chunks_z-1)/(steps-1))`
  (half up; a 1x1 chunk grid is a single step). Consecutive steps
  differ by at most 1 chunk per axis, never repeat, and never move
  backwards. The JSON steps array is unchanged; the
  summary gains a first `"path": "circle"` key (`"diagonal"` for the
  diagonal walk; `"straight"` when
  the flag is given explicitly; absent straight omits the key).
  First `large400` circle smoke: 120 steps (R=19), peak managed
  1852 (926 columns; straight 2474/1237), peak decimated 1012
  (1496), churn 11376 (6416) plus 9912 category changes, final
  managed 1688 vs step-0 1538 — equality is *not* expected: chunks
  loaded en route still inside the unload radius at the final
  camera sit in the hysteresis band and are retained (final ≥
  initial is the provable invariant). Nonempty-aware circle peaks:
  managed 996 / visible 923 / decimated 551, churn 6278, final
  managed 920 (straight: 1297 / 1156 / 789, churn 3402, final 764).
  First `large400` diagonal smoke: 50 steps corner-to-corner, peak
  managed 2448 (1224 columns; straight 2474/1237), peak decimated
  1470 (1496), churn 7062 (6416) plus 5236 category changes, final
  managed 730 vs step-0 604 (both corner cameras clip the load disc
  to a quarter disc; hysteresis retention explains final ≥ initial).
  Nonempty-aware diagonal peaks: managed 1301 / visible 1170 /
  decimated 796, churn 3814, final managed 420 (straight: 1297 /
  1156 / 789, churn 3402, final 764).
  Per step it
  reports managed/decimated counts plus spawned/despawned events
  (load within radius 19, unload strictly beyond 21 at the Low
  150 m defaults, LOD [50, 100, 150] m; decimated = Far+Beyond per
  `uses_decimated_mesh`, while `visible` excludes Beyond, which the
  client culls with an empty visibility range). Managed counts are
  positional upper bounds — every Y layer of a desired column counts,
  whereas the client spawns only mesh-nonempty chunks (no placeholder
  entity; mesh-empty chunks are cached per mesh category in
  `crates/client/src/chunk_stream.rs`). So when ground truth is
  available the sim also reports a nonempty-aware bound: per step
  and in summary, `nonempty_managed` = managed ∩ nonempty chunks,
  `nonempty_visible` (that minus Beyond), `nonempty_decimated`
  (Far+Beyond ∩ nonempty), and spawn/despawn churn restricted to
  the nonempty set. Truth source by kind: `fixed` /
  `procedural` (and `all`) build their cheap 64 m grids in
  stream-sim mode for the nonempty coords (`per_chunk_stats`), and
  `active` builds its env-selected grid. Explicit `large400`
  stays grid-free — dims from `shared::mapgen::LARGE_MAP_DIMS`
  (building its ~246 MB grid just for truth defeats the fast
  path) — but its nonempty coords now come from a scan of
  `shared::mapgen::voxel_at` at seed `TEST_MAP_SEED`
  (`nonempty_chunk_set_via_voxel_at` in `mapbench.rs`) that
  applies `generate_large_map`'s own resampling
  (`bx = x * 256 / 1600`, `bz` likewise, y unscaled; raw
  large-coordinate `voxel_at` would read empty beyond the small
  map's 256-wide bounds), early-exiting per chunk at the first
  solid voxel with no `VoxelGrid` allocated. So `large400` also
  reports numbers (`nonempty_chunks=2759` of 5000; peak nonempty
  managed 1297 / visible 1156 / decimated 789, final nonempty
  managed 764) while positional numbers stay identical to the
  dims-only path. Debug smoke wall time for
  `--stream-sim large400` end-to-end (scan + positional sim) was
  ~2.6 s on the dev machine (terrain chunks exit at their first
  voxel; mostly-empty upper chunks scan all voxels but reuse the
  previous pure `voxel_at` result when consecutive x steps
  resample the same base voxel). The bounds
  use the voxel-nonempty set: exact for the decimated category,
  still an upper bound at full resolution (a fully-buried chunk
  meshes empty full-res but is voxel-nonempty). Full↔decimated
  category respawns are counted separately (`category_changes`),
  not folded into churn. Latest numbers + caveats in
  `docs/PERF.md`.
- `replay [--json] --selftest` — runs the built-in scenario
  (`tools::builtin_replay_scenario`: flat floor, sprint + jump + slide,
  600 inputs) through `shared::step` via `tools::replay_digest` and
  prints the FNV-1a digest over per-tick quantized states (pos/vel at
  0.01 m, yaw/pitch/slide at 0.001, plus move/grapple state and flags).
  Same inputs ⇒ same digest; use it as a determinism regression check.
  `--json` prints inputs/digest/final_pos as one JSON object.
- `credits [--json]` — prints `assets/MANIFEST.csv` grouped by licence
  with attribution flags (same grouping as `tools/gen_credits.py`);
  `--json` switches to structured licenses/entries JSON.

### Fake lag (`LagQueue`, skeleton API unchanged)

```rust
let mut q = tools::LagQueue::new(9);            // fixed 9-tick delay (compat)
q.push(0, packet);                              // no jitter/loss
let mut q = tools::LagQueue::with_jitter_loss(9, 3, 5.0, 42); // delay, ±jitter ticks, loss %, seed
let dropped: bool = q.push_with_effects(now, packet);         // true = dropped by loss roll
q.poll(now_tick)                                // unchanged: front-of-queue only
```

All rolls come from a seeded LCG (never wall-clock/OS RNG): same
`(delay, jitter, loss_pct, seed)` ⇒ same release ticks and drops.
Release offset is uniform in `[−jitter, +jitter]` ticks (clamped ≥ now);
`loss_pct` is clamped to `0..=100` (non-finite ⇒ 0); `dropped_count`
counts loss-roll drops. Plan test conditions: 150 ms ping (≈9 ticks
one-way at 60 Hz), 20 ms jitter, 5% loss.

## Python asset scripts (`tools/*.py`, stdlib only)

```sh
python3 tools/fetch_assets.py [--manifest assets/MANIFEST.csv]
                              [--out-dir assets/raw] [--timeout 30]
                              [--force] [--dry-run]
python3 tools/gen_credits.py [--manifest assets/MANIFEST.csv]
                             [--out assets/CREDITS.md]
python3 -m py_compile tools/fetch_assets.py tools/gen_credits.py
```

- `fetch_assets.py` reads the frozen manifest columns
  (`id,type,file,source_url,author,license,license_url,attribution_required,modified,used_in`)
  plus an optional `sha256` column if present. Rows with empty or
  `PLACEHOLDER` source URLs are skipped with a warning; others are
  downloaded (`urllib`, timeout) to `assets/raw/<file>` (basename only),
  SHA-256 verified when a hash is recorded (warned as unverified
  otherwise), and an existing file whose hash differs from the manifest
  is **never overwritten** (refused, exit 1). `--force` re-downloads
  only files with no recorded hash. `--help` prints full usage.
- `gen_credits.py` regenerates `assets/CREDITS.md` grouped by licence
  with `**attribution required**` flags from the manifest. Header-only
  (empty) manifest ⇒ valid CREDITS.md stating nothing is recorded yet.
- `convert_sfx.sh` (below) is the conversion step; after it, set
  `modified: yes` in the manifest for every converted file.

## SFX conversion (`tools/convert_sfx.sh`)

```sh
tools/convert_sfx.sh [--help] [SRC_DIR=assets/raw] [OUT_DIR=assets/sfx]
```

Pipeline per file: ffmpeg `loudnorm=I=-16:TP=-1.5:LRA=11` → trim
leading/trailing silence → 10 ms fades → 48 kHz mono Ogg Vorbis
(positional sources downmixed to mono, per plan AUDIO asset prep).
Exits 127 with a clear message if `ffmpeg` is missing; 1 if the source
dir does not exist; 0 with a "nothing converted" message when there are
no audio files. Conversion only — it creates no audio content and does
not edit the manifest (the curator records `modified: yes`).

## Asset workflow (owner-run, in order)

1. Pick assets per `assets/MISSING.md` (search queries there), verify
   each licence on its site, get owner OK for anything non-CC0.
2. Add full rows to `assets/MANIFEST.csv` (pinned `source_url`s; add a
   `sha256` column only if your workflow records hashes — the fetcher
   honors it when present, ignores it otherwise).
3. `python3 tools/fetch_assets.py` → files in `assets/raw/`.
4. `tools/convert_sfx.sh` for audio; mark `modified: yes` in the manifest.
5. `python3 tools/gen_credits.py` → `assets/CREDITS.md` for the credits screen.
6. Import `.vox` models with `cargo run -q -p tools -- vox <file.vox>`
   before meshing them into chunks.

Related docs: `assets/MISSING.md` (what is needed), `docs/PERF.md`
(budgets/measurement), `docs/AA_TEST_PLAN.md` (AA scenes),
`docs/FRAME_GEN_FEASIBILITY.md` (frame-gen NO-GO for v1).
