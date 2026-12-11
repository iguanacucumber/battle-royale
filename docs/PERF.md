# Performance: budgets, low-end simulation, measurement

Targets are **targets to measure**, not claims (see DECISIONS.md).
Status of every budget below is UNKNOWN until measured on
UHD 620-class hardware; do not quote a number as achieved.

## Simulate the low-end machine (plan MEASUREMENT)

Min spec: Intel UHD 620 / Vega 8-class iGPU (Vulkan 1.1), 2 cores /
4 threads ~2.5 GHz, 4 GB RAM, 720p Low @ 60 FPS.

```sh
# 1. Release build (never -C target-cpu=native for shipped builds;
#    profile.release in the workspace Cargo.toml: thin LTO, strip).
export CARGO_TARGET_DIR=/home/user/projects/battle-royale/target
cargo build --release -p client        # (crate name per workspace)

# 2. Pin to 2 physical cores (taskset) and run at 720p Low.
taskset -c 0,1 <path-to-client-binary> --window 1280x720 --preset low
#    Clocks: cap CPU/GPU clocks with your platform tooling where
#    available (cpupower / intel_gpu_top class tools); hardware
#    behind a stronger GPU without clock caps is NOT a valid
#    substitute measurement -- say so in the perf note.
```

- Window: 1280×720, Low preset (render scale 0.70, SMAA or FSR
  Balanced/Performance per `docs/AA_TEST_PLAN.md` results, shadows
  off/1 cascade 1024, view distance 150 m, no post FX, 2 dynamic
  lights, VFX density 50%, 32 audio voices).
- Thread pool: sized from detected cores; on 2 cores disable
  pipelined rendering if profiling shows it hurts (plan CPU rules).
- Warm-up: loading screen spawns every material/skin/weapon/VFX once
  off-screen so no pipeline first appears mid-match (stutter rule).

## Overlay metrics (required, plan MEASUREMENT + NETCODE debug overlay)

Always-on overlay: FPS, frame time (mean + worst spike), draw calls
(if available), entity count, adapter/backend.

Debug overlay (toggle key): ping, packet loss, pending input count,
last reconciliation error (m), corrections/s, bandwidth (KB/s up/down).

Audio debug (plan AUDIO debug tools): active voices by category,
dropped voices, audio-thread CPU %, underrun count; mute/solo per bus.

Instrumentation: Tracy behind a cargo feature; RenderDoc-friendly
debug names on passes/buffers. Frame-time graphs exist in Bevy 0.17+
(see FRAME_GEN_FEASIBILITY sources) — wiring them is runtime work, not
claimed here.

## Measured (dev machine — NOT target-class hardware)

Method: `BR_BENCH_SECONDS=10 taskset -c 0,1 ./target/debug/client`
(dev profile, not release), Ryzen 7 7840HS + Radeon 780M (RADV, Vulkan),
Low preset auto-picked (render scale 0.70 via
`MainPassResolutionOverride`, SMAA, 1-cascade shadows), spawn view on the
64 m test map, no server connected (bots not in scene).

| Metric | Value |
|---|---|
| Frames sampled (after 0.5 s warm-up) | 1538 in 9.5 s |
| Mean frame time | 6.18 ms |
| p50 / p95 | 6.10 ms / 6.91 ms |
| Worst spike | 15.68 ms |
| Mean FPS (of sampled frames) | 161.7 |

Caveats, plainly: the 780M is far stronger than a UHD 620, this is a
debug build at spawn view with an empty server, and the window's physical
size reported by Bevy on this desktop was 955×1163 (not exactly 720p).
Treat this as "the loop is not CPU-bound at 2 cores on this scene", not
as target-spec evidence. UHD 620 numbers remain UNKNOWN below.

Bench mode: `BR_BENCH_SECONDS=<n>` in the client collects frame times,
prints `[bench] frames=… avg_ms=… p95_ms=… max_ms=… avg_fps=…`, exits.

Palette detail bake (feat/gfx-palette): per-vertex hash colour variation
and AO tuning are baked once at mesh time (startup), with identical
greedy quad/index counts and draw calls (64 chunks, 3216 vertices,
4824 indices before and after), so per-frame cost should be zero.
Same-session 8 s benches (`taskset -c 0,1`, debug): before avg 6.084 ms /
p95 6.446 ms (1234 frames); after avg 6.338 ms / p95 8.045 ms (1184
frames) — p95 is run-to-run noisy at this scale; treat as no measurable
change, not target-hardware evidence.

### X1 lighting (sun shadows on, linear fog, pinned exposure) — 2026-12-11

Same dev machine/method (780M, debug, 2 cores), 8 s run after the change
(`preset applied: shadow_map_size=1024 cascades=1 shadow_distance=40m
fog=linear 50..130m exposure_ev100=9.7 ambient=850`, Low auto-picked):

| Metric | Before (table above) | After (X1) |
|---|---|---|
| Frames sampled | 1538 in 9.5 s | 1217 in 7.5 s |
| Mean frame time | 6.18 ms | 6.17 ms |
| p50 / p95 | 6.10 / 6.91 ms | 6.08 / 6.70 ms |
| Worst spike | 15.68 ms | 24.31 ms |
| Mean FPS | 161.7 | 162.0 |

Verdict: enabling the 1-cascade 1024²/40 m shadow map (previously the
cascade config was applied but `shadow_maps_enabled` stayed false) costs
no measurable mean/p95 time in this spawn-view debug scene. Caveats as
above, plus: the seeded-map change (#13) landed between the two runs, and
a single-spike max is noise at this scale. Still NOT target-hardware
evidence.

## Current-main spot check — 2026-12-11 (dev HW, NOT target)

`tools/bench_lowend.sh 8 smaa` on the dev Radeon 780M (debug build,
2 cores pinned, Low forced, fixed test map spawn view): 1151 frames
in 8 s, mean 6.52 ms, p50 6.07 ms, p95 6.85 ms, max spike 62.8 ms
(one startup/compile spike; p50/p95 are the representative figures).
Consistent with the earlier AA spot checks (SMAA ~6.1 ms). This is
dev-hardware evidence only — the table below stays UNKNOWN until run
on UHD 620-class hardware with the script above.

## Headless map stats (`mapbench`, PR #25) — 2026-12-11

`cargo run -p tools -- mapbench [fixed|procedural]` measures map
geometry without a GPU: nonempty voxels/chunks, exact exposed-face
count (6-neighbourhood — the naive mesher's face count), estimated
draw calls (1 per nonempty chunk, the current renderer's rule), and
BRMP encoded size. Reproduced by the integrator on the dev machine
(this is geometry accounting, not frame-time evidence):

| Map | Dims | Est. draw calls | Exposed faces | BRMP bytes |
|---|---|---|---|---|
| fixed (`build_test_map`) | 256×40×256 (64×10×64 m) | 64 | 153,708 | 364,749 |
| procedural (`BR_MAP=procedural`) | 256×48×256 (64×12×64 m) | 97 | 239,018 | 695,545 |
| large400 (`BR_MAP=large400`) | 1600×48×1600 (400×12×400 m) | 2,759 | 5,921,770 | 17,248,489 |

Caveats: greedy meshing emits far fewer triangles than the naive
face count (client `mesh_chunk` is the truth); draw calls here are
spawned-chunk counts before any culling/streaming, so per-frame
counts at spawn view will be lower. The large400 row is the actual
400 m budget map: spawn-everything would need 2,759 draw calls,
over the <1500 budget below — chunk streaming/LOD/culling landed in
PR #76, but per-frame calls with it remain to be measured on target
hardware.

Headless stream-sim (`mapbench --stream-sim`, PR #125; positional
mirror of the client formulas, an upper bound because the client
spawns only mesh-nonempty chunks): on both 64 m maps the whole map
fits one load disc — peak managed 128 positional chunks (64/97
nonempty), peak decimated 0, churn 128 spawns / 0 despawns along the
centre walk, so Far/Beyond behaviour is only exercised on large400.
There (dims-only sim, PR #128/#142): positional peak managed 2,474
chunks (1,237 columns), peak decimated 1,496, churn 6,416 events
(3,900 spawned / 2,516 despawned), final managed 1,384; the
nonempty-aware bound (voxel_at scan truth, no grid build) peaks at
1,297 managed / 1,156 visible / 789 decimated with churn 3,402 —
still sim upper bounds, not per-frame measurements. The circle
path (PR #163) peaks at 1,852 managed / 1,012 decimated / 1,720
visible positional chunks with churn 11,376 (final managed 1,688);
the diagonal path (PR #170) peaks at 2,448 managed / 1,470
decimated with churn 7,062 (final 730) — same upper-bound caveat.

Generation/memory cost (large400 smoke, PR #33, debug dev machine):
4,005.9 ms construction (excludes stats/BRMP encode) and a
245,760,000-byte grid payload (122,880,000 voxel bytes +
122,880,000 no-grapple flag bytes). Treat these as dev-machine
floors for 400 m startup time/RAM budgeting, not target claims.

## Budget table — status UNKNOWN until measured

| Budget | Target (plan) | Status |
|---|---|---|
| Frame rate, Low @720p, UHD 620-class | 60 FPS | UNKNOWN — TO MEASURE (dev-machine spot checks in the Measured section above are explicitly not target evidence) |
| Frame time | <16 ms, no spikes >33 ms in play | UNKNOWN — TO MEASURE (dev-machine spot checks in the Measured section above are explicitly not target evidence) |
| Draw calls (Low) | <1500/frame | Spawn-everything estimate on large400 is 2,759 (`mapbench`, PR #33) — over budget without streaming/LOD; chunk streaming/LOD landed (PR #76/#95/#108), but per-frame count with streaming UNKNOWN — TO MEASURE |
| 400×400 m map on Low | 60 FPS, no LOD cracks/light leaks | UNKNOWN — needs real target HW (geometry/spawns validate PASS via `mapcheck --active large400`, PR #47/#60; frame-time/LOD-crack evidence still outstanding) |
| Bandwidth/player | <15 KB/s down, <3 KB/s up avg | UNKNOWN — TO MEASURE (design bound only: protocol caps packets at 1200 B in `shared::protocol`; per-player rates unmeasured) |
| Audio RAM (Low) | <100 MB | UNKNOWN — TO MEASURE |
| Audio thread CPU (20 players, target CPU) | <3% of one core, 0 underruns/10 min | UNKNOWN — TO MEASURE |
| Audio voices | 32 Low / 64 High, per-category caps | UNKNOWN — TO MEASURE (preset caps documented in the Low-preset section above; measured concurrent voices unmeasured) |
| GPU ms per AA mode | table in AA_TEST_PLAN.md | TO MEASURE (per-mode GPU-ms table still empty; dev spot checks only, see Measured section) |

## Per-milestone perf note (template — copy into every PR/milestone report)

```
Perf note (milestone __, commit __):
- Hardware: GPU __ driver __ CPU __ RAM __ (or "not target-class: __")
- Build: cargo build --release, target-cpu=x86-64-v2, preset __
- Scene: __ (map/test scene, players __, bots __)
- Before: mean frame __ ms, p95 __ ms, worst spike __ ms, FPS __
- After:  mean frame __ ms, p95 __ ms, worst spike __ ms, FPS __
- Draw calls: before __ after __ · Entities: __
- Bandwidth: down __ KB/s up __ KB/s (per player, fake-lag __ ms/__% loss)
- Audio: voices __, thread CPU __%, underruns __ (if touched)
- Method: taskset -c 0,1, window 1280x720, run length __ s
- Verdict vs budgets above: PASS / FAIL / NOT MEASURED (state why)
```

Rules: (1) a perf note with no target-class hardware must say
NOT MEASURED, never estimate; (2) frame-gen FPS is never reported as
engine FPS (generated frames are not simulation); (3) any change that
adds a pipeline/material/skin/weapon must confirm the warm-up pass
covers it; (4) regressions >5% mean frame time need an explicit
owner-visible callout in the PR.
