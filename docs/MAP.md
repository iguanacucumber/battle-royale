# Map pipeline & validation (milestone 0B)

This doc ties the map pipeline together for the integrator. It is honest
about state: on skeleton `main` (`ce2ce7a`) the only map pieces that exist
are the frozen `shared` voxel grid/world query and the validator delivered
here. Mapgen, the BRMP map format, `.vox` import, the mesher and streaming
are parallel milestone-0B pieces written by other agents on other branches;
their interfaces below are **TARGET / ASSUMPTION** until those PRs land and
the integrator reconciles them. Nothing in `crates/tools/src/mapcheck.rs`
depends on those modules.

## Frozen foundations (exist on main)

- `VoxelGrid` (`crates/shared/src/voxel.rs`): `dims`, palette-indexed
  `voxels` (`0` = empty), parallel `no_grapple: Vec<bool>`. Row-major index
  `x + y*dims.x + z*dims.x*dims.y`. The grid **is** the collision world;
  there is no runtime voxel editing in v1 (plan ART STYLE).
- `VOXEL_SIZE = 0.25 m`; `CHUNK_SIZE = 32` voxels. One chunk is therefore
  `32^3` voxels = an 8 m cube with 32,768 cells. Maps should be assembled
  in chunk units (chunk alignment of `dims` is a TARGET convention for the
  mesher/streaming stages; the validator does not require it).
- `WorldQuery` (`world.rs`): `is_solid` (out-of-grid is solid below `y=0`,
  empty above), `is_no_grapple`, `palette_at`, DDA `raycast`,
  `ground_height`. Grapple, hitscan and line-of-sight all use this grid.
- Player capsule 1.8 m tall; grapple range 25 m, anchors are any static
  surface not tagged `NoGrapple` (plan GRAPPLE GUN). Matches hold up to
  20 players spawning at random spread points (plan GAME).

## Pipeline stages (target shape)

| Stage | TARGET interface | Status on this branch |
|---|---|---|
| 1. Source art/layout | Downloaded voxel kits / `.vox` scenes plus a fixed-seed layout script; map is static, no runtime editing | ASSUMPTION — parallel mapgen agent |
| 2. Build a grid | Produces a `VoxelGrid` (palette + `no_grapple` tags) in memory | ASSUMPTION — parallel mapgen agent; `VoxelGrid` itself exists |
| 3. Serialize | **BRMP** map format on disk (name/format assigned by the parallel map-format agent) | ASSUMPTION — pending |
| 4. **Validate** | `tools::mapcheck::validate_map(&VoxelGrid, spawns, cfg) -> Vec<MapIssue>`, plus the `mapcheck` CLI over the ASSUMPTION dump format below | **Delivered here** |
| 5. Mesh | Greedy meshing per 32³ chunk, hidden-face culling, baked AO/lighting, chunk LOD/culling (plan RENDERING) | ASSUMPTION — parallel render/mesher agents |
| 6. Stream | Chunk residency + frustum/distance culling at runtime | ASSUMPTION — parallel streaming agent |

The gate ordering matters: a map must pass validation (stage 4) before it
is worth meshing or streaming. Validation is a pure function over
`&VoxelGrid` + spawns, so mapgen (stage 2) can call it in-process and the
CLI can run it over dumps until BRMP lands.

## Validation rules (`crates/tools/src/mapcheck.rs`)

`MapValidationConfig::default()`: `spawn_headroom_voxels = 8`,
`max_no_grapple_ratio = 0.5`, `check_border = true`.

Spawn semantics (ASSUMPTION for the integrator): a spawn `Vec3` is a **feet
position** in world metres, matching `PlayerState::pos`; its cell is
`VoxelGrid::world_to_voxel(spawn)`.

| Kind | Severity | Rule |
|---|---|---|
| `EmptyMap` | Error | Non-positive dims, storage length inconsistent with dims, or zero solid voxels. Returned alone (remaining checks would be noise). |
| `SpawnOutOfBounds` | Error | Spawn cell outside `[0, dims)` on any axis. |
| `SpawnInsideSolid` | Error | Spawn (feet) cell is solid. Ground/headroom checks are skipped for that spawn to avoid cascading noise. |
| `SpawnNoGround` | Error | No solid voxel within `SPAWN_GROUND_SEARCH_VOXELS = 4` voxels (1.0 m) below the feet cell. Ground must be in-grid; the implicit solid `y < 0` world floor does **not** count, so maps validate standalone. |
| `SpawnLowHeadroom` | Error | A solid cell within the first `spawn_headroom_voxels` (8 voxels = 2.0 m, covers the 1.8 m capsule) cells from the feet cell upward. Cells above the grid top count as open sky, so outdoor spawns near the top pass. |
| `BorderOpen` | Error | Chosen border rule: **every** perimeter column (`x=0`, `x=dims.x-1`, `z=0` or `z=dims.z-1`) must be solid for all `y in [0, min(8, dims.y))` — a continuous 2 m wall stack from the bottom of the grid. One summarised issue reports the open-column count. ASSUMPTION: generators fill terrain down to `y=0`; a floating-base map whose walls start above `y=0` will (correctly per this rule) flag until the integrator retunes `BORDER_WALL_VOXELS`. Disable with `check_border = false`. |
| `ExcessNoGrapple` | Warning | `no_grapple` solids / all solids `> max_no_grapple_ratio` (default 0.5). A coarse global coverage check only — it does not measure anchor density within grapple range of any spawn. |
| `UnreachableVoid` | Warning | See reachability below. One summarised issue with the enclosed-cell count. |
| `FloatingVoxel` | Warning | Heuristic: a column whose **lowest** solid voxel is above `y=0` (nothing solid below it in that column). One summarised issue with the column count. Intentionally floating platforms false-positive; bridges/roofs over ground do not flag (ground exists below in the column). |

### Reachability

With at least one spawn, two 6-neighbourhood BFS floods run over non-solid
cells: one from the first spawn's cell, one from every boundary cell
(exterior-connected air). A non-solid cell reached by **neither** flood is
a fully enclosed unreachable void. This catches sealed air pockets without
flagging outdoor sky areas merely disconnected from the first spawn by a
full-height wall. Caveats, honestly:

- Flood fill is voxel-air connectivity, not movement reachability: a
  1-voxel gap counts as connected even though the 0.4 m-radius /
  1.8 m-tall capsule may not fit, and mantle/jump limits are not modelled.
- If the first spawn is itself invalid (out of bounds / inside solid),
  reachability is skipped — the spawn error already explains why.
- Grid sizes above `MAX_REACHABILITY_VOXELS = 64,000,000` cells skip the
  floods with a warning naming the guard, rather than allocating
  unbounded visited/queue memory in an offline tool.

Complexity: `O(N)` for each scan/flood over `N = dims.x*dims.y*dims.z`
cells, plus `O(S)` spawn checks; memory `O(N)` only while flooding.

Warnings are advisory by design (designer may intend a floating platform
or a sealed decorative cavity); **errors fail the CLI with exit code 1**.

Explicit non-goals: the validator does not generate spawns, judge spawn
spread/minimum separation for the 20-player random placement, check zone
geometry, chunk alignment, or grapple line-of-sight from real play —
callers supply the spawn list (plan: up to 20 random spread points).

## CLI: `mapcheck`

```
cargo run -p tools -- mapcheck <dumpfile> [spawnfile]
```

- Exit codes: `0` no errors (warnings allowed), `1` at least one error,
  `2` usage / IO / format error. `mapcheck --help` prints the same text.
- Without a spawnfile it validates **structure only** (empty-map, border,
  no-grapple, floating checks) and says so on stdout; spawn checks and
  reachability are skipped.
- Output is grouped `== Errors (n) ==` then `== Warnings (n) ==`, one
  `-[Kind] voxel (x,y,z): message` line per issue.

**ASSUMPTION — dump format** (parallel map-format/`vox` agent, pending;
this defined so the CLI is testable today):

| Offset | Content |
|---|---|
| 0 | i32 LE `dims.x`, `dims.y`, `dims.z` |
| 12 | voxel bytes, `dims.x*dims.y*dims.z` bytes, row-major `x + y*dims.x + z*dims.x*dims.y`, `0` = empty |
| 12 + N | no-grapple bytes, N bytes, `0/1` per voxel |

Length must match exactly; a mismatch is a format error (exit 2), which
surfaces ASSUMPTION drift loudly instead of misreading silently. When BRMP
lands, the integrator swaps the reader behind `parse_dump_bytes` and keeps
`validate_map` unchanged.

**ASSUMPTION — spawnfile format** (pending mapgen agent): UTF-8 text, one
spawn per non-blank, non-`#` line as `x y z` — feet position in world
metres, finite floats.

## Milestone 0B acceptance mapping (plan.md milestone 0B)

Plan 0B test: a 400 m × 400 m map holds 60 FPS on Low on the target iGPU,
under 1500 draw calls, no cracks between LOD levels, no light leaks. What
each piece must prove to get there:

| Piece | Must prove | This branch |
|---|---|---|
| `.vox` import | A downloaded `.vox` scene converts to a `VoxelGrid` (+ palette, `no_grapple` where tagged) that the validator accepts and the mesher can consume | Not present — ASSUMPTION target (parallel agent) |
| Mapgen | Fixed-seed layout deterministically produces a chunk-aligned (32³) grid; every supplied spawn (up to 20) passes spawn checks; border closed per the rule above | Not present — ASSUMPTION target; validator is the gate it must pass |
| BRMP format | Round-trip `VoxelGrid <-> bytes` losslessly, including no-grapple tags; replaces the ASSUMPTION dump reader | Not present — ASSUMPTION target |
| Mesher | Greedy per-chunk meshes, baked AO/lighting, no cracks/light leaks at chunk and LOD seams (halo handling is the mesher agent's ASSUMPTION to specify) | Not present — ASSUMPTION target |
| Streaming/culling | 400 m × 400 m at 60 FPS Low on target iGPU, < 1500 draw calls — measured on real target hardware, never claimed from a validator run | Not present — ASSUMPTION target |
| `WorldQuery` on the grid | DDA raycast / solidity already frozen in `shared`; grapple uses the same DDA | Exists on skeleton main |
| **Validation** | Generated/imported maps are provably playable before meshing: spawns stand on ground with headroom, border enclosed, grapple coverage sane, no sealed voids, no unsupported floating columns | **Delivered here**, with unit tests per rule |

Performance numbers are targets to measure on target hardware (see
`docs/DECISIONS.md`), not claims made by this PR.

## Integrator checklist (after all parallel branches land)

1. Reconcile the `mapcheck` and `vox` arms in `crates/tools/src/main.rs`
   (both kept to a 3-line wiring block by design).
2. Point the CLI reader at BRMP; delete or keep the ASSUMPTION dump parser
   (`parse_dump_bytes`) as a debug aid.
3. Feed real mapgen spawns (and decide whether spawn-separation checks are
   wanted as a follow-up — not in this validator).
4. Retune `BORDER_WALL_VOXELS` / `max_no_grapple_ratio` defaults against
   real generated maps; consider a within-25 m grapple-coverage metric as
   a follow-up to the global ratio.
5. Wire `validate_map` into the mapgen/import pipeline so invalid maps
   fail before meshing, and run it in CI over fixture dumps.

Tests: `cargo test -p tools -p shared` (validator unit tests inside
`crates/tools/src/mapcheck.rs`; standalone invariant tests in
`crates/shared/tests/map_validation.rs`, which cannot import `tools`).
