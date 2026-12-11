# Map validation & pipeline gaps (milestone 0B)

Scope: the validator, the map pipeline around it, and the gaps that
remain. Other tools subcommands (fake lag, `replay`, `credits`,
asset scripts) are documented in `docs/TOOLS.md` and are not duplicated
here. Performance claims live in `docs/PERF.md`; nothing here claims the
0B 400 m / 60 FPS / <1500-draw-call test has been measured.

## Status (2026-12-11)

Merged map work: PR #12 (voxel chunk helpers + `ground_height_within`),
PR #13 (procedural `mapgen` + BRMP format, live behind
`BR_MAP=procedural`/`large400`; default is still `build_test_map`),
PR #14 (this validator), PR #25/#31/#33 (`mapbench` incl. `--json` and
the large400 kind), PR #26 (BRMP support in `mapcheck` + procedural
outcome pinned clean), PR #28 (per-spawn grapple-anchor coverage),
PR #29 (`BR_MAP_FILE` loading in the active-map seam), PR #30
(`mapcheck --json`), PR #32 (`vox` BRMP output), PR #34 (finite
spawn/loot validation). PR #66 unified spawns across
shared/server/client, PR #76 landed camera chunk streaming/LOD, and
PRs #27–#81 added the mapbench/mapcheck/vox JSON, atomic-write and
shared-counter series. BRMP embedded spawns are the live
`BR_MAP_FILE` spawn source behind the shared seam (this change; see
Remaining gaps). Still in flight: streaming config following the
quality preset (see item 4 below). Nothing below claims that has
landed — check the PR list.

## What already exists on main (not changed here, except where noted)

| Piece | Where | Notes |
|---|---|---|
| `VoxelGrid` + `WorldQuery` | `crates/shared/src/{voxel,world}.rs` | Palette-indexed grid (`0` = empty), parallel `no_grapple`, row-major `x + y*dims.x + z*dims.x*dims.y`; `VOXEL_SIZE = 0.25 m`, `CHUNK_SIZE = 32` (32³ chunk = 8 m cube, 32,768 cells) |
| Unified test map | `shared::build_test_map(TEST_MAP_SEED)` (seed 1337) | 256×40×256 voxels (64×10×64 m), fixed features + seeded cover scatter; server sim, client meshing and prediction all build this identical grid (c33be63) |
| Test-map spawns | `shared::voxel::spawn_points_on_grid` / `spawn_points_for_map` (server sim, client local spawn, tools `--active`) | Index 0 == (32, 1, 32) m on the spawn plateau for both sides in fixed mode; per-mode spawn #0: fixed `(32, 1, 32)`, procedural mapgen `(33.875, 3.25, 26.875)`, large400 snapped centre `(200, y, 200)`, BRMP-file embedded #0 (see below) |
| Procedural map + BRMP | `shared::mapgen::generate_test_map(seed)`; `shared::map_format` (PR #13) | Deterministic 256×48×256 procedural map (plateau, houses, tower, glass no-grapple) and the versioned BRMP v1 format (RLE voxels, packed no-grapple, palette, spawn/loot points). Live via the active-map seam below; lakes/rivers/trees detail added on main after the merge |
| Active-map seam | `shared::build_active_map()` (`voxel.rs`) | `BR_MAP=procedural` selects the remapped procedural map, anything else the fixed test map; `BR_MAP_FILE=<path.brmp>` takes precedence over `BR_MAP` and loads that BRMP file through `map_format` (fail-loud panic on a missing/invalid file, so consumers cannot silently drift). Server sim, client game and mesher all build through this one seam, so map identity cannot drift between them |
| Chunk helpers | `shared::voxel` / `shared::world` (PR #12) | `chunk_of`, `chunks_for_dims`, `chunk_bounds` (+ clamped variant), chunk voxel iteration, cylinder/sphere fills, counts, and `ground_height_within` for probes deeper than `ground_height`'s 4 m |
| `.vox` import | `tools::parse_vox` / `parse_vox_file` (lib.rs, e819d82) | First SIZE/XYZI model; typed `VoxError`, never panics. Axis mapping: `grid.x = vox.x`, `grid.y = vox.z`, `grid.z = (size_y − 1) − vox.y` (flip keeps the model unmirrored in a right-handed y-up frame); dims `(size_x, size_z, size_y)`. Palette: RGBA file entry `i` → `palette_rgba[i+1]`, entry 255 padding dropped, index 0 unused |
| Mesher | client `render.rs` | Greedy per-chunk meshing with baked AO exists upstream |
| Chunk streaming/LOD | client `chunk_stream.rs` (PR #76/#95) | Camera-relative spawn/despawn with load/unload hysteresis, `VisibilityRange` LOD bands following the quality preset view distance; adopts upstream Startup chunk entities by name, no duplicate geometry |
| Downloaded assets | `assets/MANIFEST.csv`, `docs/ASSETS_DOWNLOADED.md` (a7916d6) | CC0 voxel kit et al. are downloaded with a manifest; workflow in `docs/TOOLS.md` |

An absorbed Agent-5 `.vox` importer (branch `feat/map-vox-import`,
commit `03755b1`) was **dropped as a duplicate** of the upstream importer
above — its naive `grid.z = vox.y` mapping and verbatim palette are both
superseded by upstream's flipped mapping and `+1` palette rule. The one
concrete gap it pointed at is real, though: upstream `vox` prints stats
only and writes nothing `mapcheck` can read. This PR fills exactly that
gap (below) using upstream's import, not Agent 5's code.

## What this PR adds

- **Validator** (`crates/tools/src/mapcheck.rs`, `pub mod mapcheck` in the
  tools lib): pure `validate_map(&VoxelGrid, spawns, &MapValidationConfig)
  -> Vec<MapIssue>`. Upstream had no map validation at all.
- **Dump writer** (`mapcheck::dump_bytes` / `write_dump`) + `vox
  <file.vox> [out.dump]` optional output, so `.vox -> dump -> mapcheck`
  works end-to-end through the CLIs.
- **`mapcheck` CLI** over that dump format.
- Tests: validator unit tests in `mapcheck.rs` (synthetic arenas per rule,
  plus the real `build_test_map`), standalone invariants in
  `crates/shared/tests/map_validation.rs` (shared cannot import tools).

### Validation rules

Defaults: `spawn_headroom_voxels = 8`, `max_no_grapple_ratio = 0.5`,
`border_wall_voxels = 8` (`BORDER_WALL_VOXELS`), `check_border = true`.
A spawn `Vec3` is a **feet position** in metres
(matching `PlayerState::pos`); its cell is `VoxelGrid::world_to_voxel`.

| Kind | Severity | Rule |
|---|---|---|
| `EmptyMap` | Error | Non-positive dims, inconsistent storage lengths, or zero solids (returned alone) |
| `SpawnOutOfBounds` | Error | Feet cell outside `[0, dims)` |
| `SpawnInsideSolid` | Error | Feet cell is solid (ground/headroom skipped for that spawn) |
| `SpawnNoGround` | Error | No in-grid solid within 4 voxels (1 m) below the feet cell; the implicit `y < 0` world floor does not count, so maps validate standalone |
| `SpawnLowHeadroom` | Error | Solid within the first 8 voxels (2 m; capsule is 1.8 m) from the feet cell upward; cells above the grid top are open sky |
| `LootOutOfBounds` | Error | Loot cell (`world_to_voxel` of the authored point) outside `[0, dims)` |
| `LootInsideSolid` | Error | Loot cell is solid (ground check skipped for that point) |
| `LootNoGround` | Error | No in-grid solid within 4 voxels (1 m) below the loot cell; the implicit `y < 0` world floor does not count, so maps validate standalone |
| `BorderOpen` | Error | Every perimeter column solid for all `y in [0, min(border_wall_voxels, dims.y))` — continuous wall stack from `y=0` (default 8 voxels = 2 m, configurable per-map via `MapValidationConfig::border_wall_voxels`; 0 or negative clamps to 0 and effectively disables the height requirement, `check_border: false` is the explicit off switch); one summarised issue |
| `ExcessNoGrapple` | Warning | No-grapple solids / all solids > 0.5 (global ratio only) |
| `SparseGrappleAnchors` | Warning | Per spawn: exposed grappleable solids within `grapple_range_m` (default 25 m) of the feet cell that are raycast-reachable from eye height (feet + 1.62 m; first DDA hit must be the anchor) < `min_grapple_anchors_per_spawn` (default 100, counting stops there). Grapple arcs/mantle not modelled; skipped for non-positive/non-finite range, a zero minimum, or grids above 64M cells (shared guard with reachability) |
| `UnreachableVoid` | Warning | Non-solid cells reached by neither the 6-neighbourhood BFS from the first spawn nor a BFS from boundary cells (fully enclosed air); one summarised issue. Skipped with a warning above 64M cells |
| `FloatingVoxel` | Warning | Columns whose lowest solid is above `y=0`; one summarised issue (heuristic — intended floating platforms false-positive) |

Loot checks mirror the spawn ground/bounds/solid checks per authored
point, with **no headroom check** (loot is a small pickup, not a
1.8 m capsule) and no grapple coverage. They apply only where
embedded loot exists — the BRMP paths (`validate_map_data`,
`mapcheck <file.brmp>`, and `--active` under `BR_MAP_FILE`, the latter
via the single-load `build_active_map_with_spawns_and_loot`) **and
both startup paths** (server `ServerSim::build` and client install
in `game.rs`, each feeding the same as-authored embedded set from
that same single-load seam); the dump path and generated
`--active` kinds have no embedded loot and are unchanged, as are
generated startup modes (derived loot is not startup-validated).
Loot issues are appended after all spawn/structure issues
(`validate_map_with_loot`; `validate_map`'s signature is unchanged).
Points are validated **as authored**, before the server snap
(`snap_loot_to_grid` re-derives Y from the column top surface + 0.5 m,
discarding authored Y): a correctly snapped authored point's top
solid sits 3 voxels below its cell, inside the 4-voxel search, so
snapped authorship passes, while a point authored inside solid,
outside the grid, or floating >1 m above any surface is flagged at
validation time instead of being silently relocated by the snap to
whatever surface tops its column (roof, wall top, or the floor below a
missing platform). Startup follows the same raw rule — deliberately
not the snapped positions the server places: a snapped point's cell
is always 3 voxels above its column's top solid, so validating the
snapped set could never fire `LootInsideSolid`/`LootNoGround` and
would relocate authored errors silently. This is an intentional
asymmetry with spawns, whose startup set stays the snapped join set
(existing behaviour); the identical raw loot set on server and
client is available verbatim from `build_active_map_with_spawns_and_loot`
(the server-only snap has no shared/client seam, and replicating it
would risk the two sides diverging).

Complexity `O(N)` scans/floods over `N` cells, `O(S)` spawn checks.
Reachability is voxel-air connectivity, **not** capsule pathing: a
1-voxel gap floods as connected even if the 0.4 m-radius capsule cannot
pass, and mantle/jump limits are not modelled. The validator does not
generate spawns or judge their spread (server spiral / BR random spread
is the caller's job); it checks each supplied spawn.

### The upstream test map under these rules

`build_test_map` deliberately fails **only** `BorderOpen`: its perimeter
is a 3-voxel lip (`y=4..6`) on the `y=0..3` floor, so `y=7` is open on
every perimeter column. That is correct for a match map (the lip is
jumpable; containment there comes from the zone and the implicit floor),
and a unit test pins it: default config → exactly `[BorderOpen]`;
`check_border: false` → clean, including spawn #0 ground/headroom.
Retuning `border_wall_voxels: 4` also passes (the `y=0..=3` floor makes
`[0, 4)` solid), as do `0` and negative values (clamped to 0, which
effectively disables the height requirement). Dev maps should either
accept that one error, retune the height, or disable the border check
consciously; battle-royale maps must close the border.

The 400 m map (`generate_large_map`, `BR_MAP=large400`) validates
**PASS (0 errors, 1 warning)** via `mapcheck --active large400`
(smoke-run 2026-12-11; not a unit test — 123M cells is too heavy for
the suite). With the shared large-map spiral spawns
(20 snapped spawns from `shared::voxel::spawn_points_on_grid`) all
spawn/border/no-grapple/floating/grapple checks pass; the single
warning is reachability being skipped above the 64M-cell guard.

## CLI

```
cargo run -p tools -- vox <file.vox> [out.dump|.brmp]  # stats; dump or BRMP optional
cargo run -p tools -- mapcheck <dumpfile> [spawnfile] # validate
```

- `mapcheck` exit codes: `0` no errors (warnings allowed), `1` any
  error, `2` usage/IO/format. Issues are grouped `== Errors ==` /
  `== Warnings ==`. Without a spawnfile it validates structure only
  (border/no-grapple/floating) and says so; spawn checks and
  reachability are skipped.
- Dump format (tools-internal interim, written by `vox`, read by
  `mapcheck`): LE i32 `dims.x/y/z`, then `N` voxel bytes row-major
  (`0` = empty), then `N` no-grapple bytes (`0/1`); total `12 + 2N`
  bytes, exact length enforced. The palette is **not** stored (grid ids
  only; keep `VoxImport::palette_rgba` alongside), and `.vox` imports
  start all-grappleable because `.vox` has no no-grapple tags.
- `--json` (anywhere in the args) replaces the grouped text report with
  one JSON object (`source`, `brmp_name`, `dims`, `spawns`,
  `structure_only`, `pass`, `errors`, `warnings`, `issues[]` with
  severity/kind/voxel/message). Exit codes are unchanged; usage/IO/format
  errors still go to stderr as text.
- `--active [fixed|procedural|large400|active]` validates the live
  generated map in-process (no file): all generated kinds take their
  spawns from the shared spawn API
  (`shared::voxel::spawn_points_on_grid` — the same source server sim
  and client local spawn use): fixed uses the shared golden-spiral
  spawns, procedural uses `mapgen::spawn_points` (the shared snap is
  the identity on the remapped procedural grid, whose solid set is
  unchanged by the palette remap), large400 uses the shared wide
  centre-spiral spawns; under `BR_MAP_FILE`, `active` uses
  the BRMP's embedded spawn and loot points from the shared
  single-load construction
  (`shared::voxel::build_active_map_with_spawns_and_loot` — the
  same authored sets the server joins/startup-validates and places
  loot from, unrounded by any snap, exactly as the
  `mapcheck <file.brmp>` path below validates them; loot issues are
  appended after spawn/structure issues, and an embedded-empty file
  stays structure-only here). Combinable with `--json` (source
  label `active:<kind>`, or `active:brmp:<path>` under `BR_MAP_FILE`);
  exit codes unchanged.
- Spawnfile format (tools CLI interim; BRMP embedded spawns are
  preferred for BRMP inputs): UTF-8
  text, one `x y z` feet position (finite floats) per non-blank,
  non-`#` line. A spawnfile overrides only the embedded spawns; BRMP
  embedded loot is still validated. In-process callers should prefer
  passing the server's spawn list directly to `validate_map` (or
  `validate_map_with_loot` where embedded loot exists).

## Remaining gaps (milestone 0B)

1. **BRMP migration done; dump retained**: `mapcheck` reads BRMP
   (embedded spawns unless a spawnfile overrides, PR #26) and `vox`
   writes BRMP by extension (PR #32); the dump format remains as the
   `vox` default interim interchange. The procedural map's validation
   outcome is pinned clean (PR #26), and large400 validates with
   shared spiral spawns (reachability skipped >64M cells).
2. **Procedural map is live but opt-in, and not yet a 400 m match map**:
   `build_active_map()` defaults to the deterministic dev arena;
   `BR_MAP=procedural` (64 m) is the exception. A full-size match map
   assembled from the downloaded kit still has to pass `validate_map`
   (all 20 spawns, closed border) before meshing. Spawn sources are
   unified behind the active-map seam (`shared::voxel::spawn_points_on_grid`,
   PR #66; BRMP embedded spawns via
   `shared::voxel::build_active_map_with_spawns` /
   `spawn_points_for_map`): server, client and `mapcheck --active`
   all derive spawns from it, so spawn #0 stays identical across
   consumers in every mode. In `BR_MAP_FILE` mode the file's
   embedded spawn points are the live spawn source end to end:
   server joins cycle through them (`index % len`, yaw facing the
   map centre, Y snapped at join/reset as before) and the warn-only
   startup validation checks that same embedded set; the client's
   local spawn is embedded #0 snapped onto its grid, and the client
   startup validation now checks that same full set the server
   validates (`validation_spawns_on_grid` in `game.rs`, from the
   already-built grid + embedded spawns via the shared pure cores —
   no second active-map build): generated modes validate the
   `cfg.max_players` derived spawns (fixed golden spiral / procedural
   mapgen points / large wide spiral, snapped), BRMP mode validates
   the embedded set snapped onto the grid (exactly
   `embedded.len()` points, not cycled to `max_players`), and a
   BRMP file embedding none validates the shared centre-spiral
   fallback (`cfg.max_players` points). The client's spawn #0 per
   mode is unchanged (the validated set's #0 in every mode). Under
   `BR_MAP_STRICT` a bad remote join spawn now also fails strict
   client install, not just spawn #0 (integrator checklist item 1).
   Generated modes' derivations are unchanged. A BRMP file embedding
   no spawns keeps the pre-existing fallbacks (client/shared core:
   snapped grid-centre spiral; server: historic fixed-centre spiral;
   tools `--active`:
   structure-only) — embed spawns in shipped maps so all consumers
   agree. Embedded loot points are likewise the live `BR_MAP_FILE`
   loot source: when the file embeds any, the server places one
   loot entity per point (via
   `shared::voxel::build_active_map_with_spawns_and_loot`, snapped to
   the column surface + 0.5 m like derived snapped loot, weapons
   cycled catalog-minus-starter exactly as derived loot); a file
   embedding none, and all generated modes, keep the derived grid
   loot unchanged. Loot points are validated by `mapcheck` on the
   BRMP paths (`validate_map_data`, `mapcheck <file.brmp>`, and
   `--active` under `BR_MAP_FILE` via the same single-load seam)
   **and at startup on both binaries**: server `ServerSim::build`
   and client install validate the same as-authored embedded set
   from that seam (`validate_startup_map_with_loot` server-side,
   the mirror helper in client `game.rs`; client install now uses
   the `and_loot` construction, still a single load — its local
   spawn derivation is unchanged). Per authored point,
   out-of-bounds / inside-solid / no-ground within 4 voxels below
   are errors (`LootOutOfBounds` / `LootInsideSolid` /
   `LootNoGround`, no headroom check), appended after
   spawn/structure issues; generated modes and the dump path embed
   no loot, so they are unchanged, and derived (generated-mode)
   loot is not startup-validated. Startup is warn-only by default
   and, under `BR_MAP_STRICT`, a loot error fails strict boot on
   both sides like any other error. This is an authoring gate on
   the points as authored — the runtime snap still re-derives Y
   from the column top surface (see Validation rules for the
   raw-vs-snapped decision).
3. **Grapple coverage is straight-line reachability only**: the
   per-spawn warning now counts raycast-reachable anchors from eye
   height, but grapple arcs, pull dynamics and mantle are not modelled.
4. **Border rule vs. test-map-style maps**: retuning is now possible
   per-map via `MapValidationConfig::border_wall_voxels` (default 8,
   the `BORDER_WALL_VOXELS` const; clamped to `[0, dims.y]`, so 0 or
   negative effectively disables the height requirement and
   `check_border: false` remains the explicit off switch) for any map
   that intentionally relies on zone-only containment. Still open:
   deciding the shipped-map defaults (8, a lower retune, or off).
5. **0B acceptance** (400×400 m, 60 FPS Low on target iGPU, <1500 draw
   calls, no LOD cracks/light leaks) still needs a real map + target
   hardware measurement (`docs/PERF.md`); this PR only supplies the
   playability gate that runs before it.

## Integrator checklist

1. Wire `validate_map` into map loading: server startup logs
   validation over the active map + snapped spawns (the BRMP embedded
   set in `BR_MAP_FILE` mode, else `cfg.max_players` derived spawns)
   plus, in `BR_MAP_FILE` mode, the as-authored BRMP embedded loot
   points (`brmp_loot_points` verbatim, appended after
   spawn/structure issues via `validate_map_with_loot`; generated
   modes and files embedding no loot validate no loot);
   client startup does the same check at install
   (`crates/client/src/game.rs`: active grid + the same full spawn
   set the server validates — `validation_spawns_on_grid` over the
   already-built grid and embedded spawns via the shared pure cores,
   no second build — plus the identical as-authored embedded loot
   set from the same single-load `build_active_map_with_spawns_and_loot`
   construction; count from the client install's `cfg`
   (`Config::default()` there today, `max_players` 20 matching
   `data/config.ron`, which the server loads live) in generated and
   BRMP-empty modes, the snapped embedded set itself in BRMP mode —
   default config), logging the shared
   `tools::mapcheck::summarize_map_issues` one-liner plus per-issue
   lines mirroring the server format, and `mapcheck --active` covers
   the same check from tools. **Warn-only by default**: both sides
   continue regardless — dev maps intentionally fail `BorderOpen`, so
   that error on the default map is expected noise in the log.
   **Strict opt-in shipped gating done**: set `BR_MAP_STRICT=1`
   (truthy set exactly `1`/`true`/`yes`/`on`, ASCII case-insensitive,
   no trimming; everything else including unset/empty is false — pure
   helpers `strict_enabled_for` / `strict_validation_enabled` /
   `strict_should_fail` in `tools::mapcheck`) and both startup log
   fns — the env var is read inside the log fn/helper, the single
   seam, so `validate_startup_map` itself stays non-panicking — log
   every issue, then panic `[server] strict map validation failed:
   {summary}` / `[client] strict map validation failed: {summary}`
   if any error-severity issue is present (warnings alone never
   fail; non-strict logging is unchanged). That gates server boot
   and client install-time loading on errors for shipped maps when
   opted in — on the client the verdict now covers the full
   validated spawn set, so an invalid remote join spawn fails strict
   client boot too, and on both sides a bad as-authored embedded
   loot point (`Loot*` error) fails strict boot too (the default
   dev map's `BorderOpen` panics under strict by design — do not
   enable strict against dev maps). Still open:
   mesher-side gating beyond startup (refusing to mesh/stream chunks
   of an invalid map after load).
2. Decide the spawnfile format (or drop the CLI argument and require
   in-process spawns). Shared spawn unification landed in PR #66 and
   tools `--active` delegates to it (PR #69); the text spawnfile format
   above remains an interim CLI convenience.
3. Replace the interim dump reader with BRMP (landed in PR #13); keep
   exact-length validation so format drift fails loudly.
4. ~~Close the streaming gap~~ landed in PR #76 (camera-relative
   spawn/despawn + `VisibilityRange` LOD bands in `chunk_stream.rs`,
   one draw call per spawned chunk). The streaming config now
   follows the active quality preset's view distance
   (`config_for_view_distance`: Low 150 m → load 19 / unload 21
   chunks, LOD [50, 100, 150] m; Medium 250 m → 32 / 34,
   [83, 167, 250] m; High 400 m → 50 / 52, [133, 267, 400] m) and
   tracks runtime preset switches (adapter probe, F2, settings
   menu) via a `QualitySettings` observer in `chunk_stream`,
   taking effect on the next throttled streaming pass (≤0.25 s).
   Far-band chunks now render a 2×-decimated mesh (16³ grid, each
   output voxel solid iff any voxel of its 2×2×2 source block is,
   palette = first solid in scan order; entity scaled 2.0 about the
   chunk origin to cover the same 8 m); Beyond shares the decimated
   category but stays culled by its empty `VisibilityRange`, so
   Far↔Beyond never remeshes, while full↔decimated transitions
   despawn+respawn (adopted upstream chunks included). Near/Mid
   keep full meshes, and the per-band cull range still applies on
   top of the decimation. Border skirts now mitigate vertical
   border cracks at Far band boundaries: qualifying edges on a
   decimated chunk's vertical (`x`/`z`) boundary planes are extruded
   one decimated voxel down (0.25 m pre-scale, 0.5 m world after the
   entity scale) with outward normals and colours darkened ×0.7
   (`add_border_skirts` in `chunk_stream.rs`, applied only on the
   decimated spawn path). Honest remaining limits: there is still
   no cross-fade, edges on the chunk's top/bottom (`y`) planes are
   not skirted in v1, and the horizontal surface offset against a
   full-res neighbour remains — a decimated surface sits at
   decimated-voxel steps, so the two surfaces can meet at
   different heights (a visible step); skirts cover the vertical
   gap below a boundary edge, they do not align the surfaces.
   Collision and
   simulation are untouched: gameplay always queries the full-res
   grid — decimation is a throwaway render-time meshing input.
5. Decide whether `build_test_map` should grow a validator-closed border
   or stay a dev arena with the border check off.
