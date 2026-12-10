# AA test plan (plan §ANTI-ALIASING: test scenes & acceptance)

Test map geometry is **code-built** (VoxelGrid/`fill_box` and plain
meshes) — it is a test fixture, not a downloaded asset, so nothing here
needs a MANIFEST row. Every scene below is placed in one dedicated test
map file/region with a deterministic camera rig per scene (fixed spawn
pos/yaw/pitch, scripted input from a seeded list, replayed through the
same fixed-timestep path as gameplay). Capture = PNG frame sequence +
per-mode GPU-ms log, per scene, per mode, at Low and Medium presets.

## Scene list → buildable geometry

| # | Scene (plan) | Buildable geometry (voxel coords, 0.25 m world voxels) | Camera rig |
|---|---|---|---|
| S1 | Thin poles & fences at 5 / 20 / 80 m | 1-voxel-wide vertical poles (palette strip: dark/light alternating) at 20 / 80 / 320 voxels from rig; fence run = posts every 4 voxels + 1-voxel rails, same distances; flat ground plane, plain sky background | Static, eye 1.62 m, slight downward pitch (10°) |
| S2 | Stair-step diagonal edges | 45° staircase (1-voxel steps) rising 32 voxels, plus a 27° diagonal ramp approximated in voxels; high-contrast palette steps (near-black / near-white alternating bands) | Static 3/4 view, then slow dolly along the stair |
| S3 | High-contrast rooftop edges vs sky | Flat roof slab (1 voxel thick) silhouetted against sky at 10 m and 60 m, bright edge trim palette vs saturated sky-blue background | Low angle looking up at roofline; then rooftop-level pan |
| S4 | Fast strafe | Open flat arena, scattered 1–4 voxel cover blocks at mixed distances, one animated rigid-part character crossing | Lateral strafe at sprint speed (scripted inputs, full left↔right sweeps) |
| S5 | Fast 180° turn | Same arena as S4, dense cover behind the rig (disocclusion stress) | Snap 180° yaw turns, repeated (scripted) |
| S6 | Grapple whip-pan | Vertical tower (grappleable) 20 m ahead + low cover; anchor point fixed | Grapple attach at t=0, whip-pan yaw sweep while pulled (scripted) |
| S7 | Particle burst + tracers over dark **and** bright backgrounds | Burst emitter rig (pooled voxel-cube particles, capped per preset) + tracer lines; run twice: against dark wall, against bright sky/rooftop | Static rig; burst on cue at fixed frame |
| S8 | First-person weapon sweep | Weapon viewmodel in its own pass (own FOV/depth), plain mid-grey room | Slow yaw sweep ±60° (viewmodel must not crawl/ghost against the room) |
| S9 | Respawn / teleport cut | Any textured corridor (S3 roofline reuse is fine) | Hard camera cut (teleport) at a fixed frame; history must reset |

Modes under test (one temporal mode at a time; no MSAA):
Off · FXAA · SMAA 1x · CMAA2 (evaluate only — keep only if it beats
SMAA on quality-per-ms) · TAA · FSR Native AA (1.0x) · FSR Quality
(1.5x) · FSR Balanced (1.7x) · FSR Performance (2.0x) · FSR Ultra
Performance (3.0x). Frame order per plan: jitter → opaque + motion
vectors → temporal resolve on linear HDR → bloom/tonemap/grade →
one sharpen (CAS/RCAS) · non-temporal modes run LDR after tonemap ·
UI last at display res, un-jittered. Motion vectors required for:
rigid voxel parts (previous-frame transforms), projectiles, particles;
static terrain = camera motion only. Reactive/transparency mask for
particles, tracers, muzzle flash.

## Capture procedure (to be implemented with the AA code)

1. For each scene × mode × preset: warm up (pipeline warm-up pass,
   plan PERF), then capture N≥300 frames at the fixed rig while the
   scripted input list replays identically (same seed list per mode).
2. Save frame PNGs + a JSON sidecar: mode, preset, render scale,
   resolution, scene id, commit hash, GPU name/driver, mean/p95 GPU ms.
3. A/B split-screen vs AA Off is a debug view (below), not a separate
   capture run.
4. Static-scene stability: S1 rig held perfectly still for 10 s;
   diff frame 1 vs frames at 1 s/5 s/10 s (pixel-stable = zero diff
   outside genuinely animated pixels).

## Acceptance checklist (per mode, measured on UHD 620-class)

- [ ] No ghost trail longer than **3 frames** after fast pan (S5/S6
      frame diffs; count frames with visible trail pixels above noise).
- [ ] No flicker in static scene over **10 s** (S1 diffs; S2 crawl /
      boiling checked on the stair steps).
- [ ] Edge quality ≥ SMAA 1x on stair-step scene (S2, human side-by-side
      + diff count vs Off).
- [ ] History resets on camera cut / respawn / teleport / resize /
      render-scale or mode change (S9 shows no smear past the cut frame).
- [ ] Disocclusion/neighbourhood clamping: whip-pan (S6) leaves no
      ghost trails; thin features (S1 poles/fences) intact at 80 m.
- [ ] Particles/tracers/muzzle flash (S7) do not smear on dark or
      bright backgrounds (reactive mask working).
- [ ] Viewmodel (S8) stable: own depth/velocity or excluded from
      reprojection — no crawling against the room.
- [ ] No sharpening halos/ringing on bright voxel edges (S3).
- [ ] No temporal pumping on exposure/tonemap change (step exposure
      while on S3; luminance of static pixels must settle, not oscillate).
- [ ] GPU ms per mode logged at Low and Medium (table below filled).

## GPU-ms table — TO MEASURE on UHD 620-class (all cells empty)

Dev-machine frame-time spot check (NOT GPU-ms, NOT target hardware;
BR_BENCH_SECONDS=8, taskset 2 cores, Low 0.70x, spawn view, debug build,
Radeon 780M): Off 6.07ms avg / 6.51 p95 · SMAA 6.08 / 6.54 · TAA 6.08 /
6.59 · FSR1-EASU 6.68 / 9.14 (1124 vs ~1235 frames in 8 s). FSR1 works
(edge-localized pixel diffs vs Off, screenshot-verified) but costs more
than SMAA here, so Low default stays SMAA per "pick by measurement".
Scene-specific GPU-ms cells below remain TO MEASURE on target hardware.

Hardware line to fill once measured: GPU ________ · driver ________ ·
CPU ________ · resolution 1280×720 · preset ____. **Status: NOT
MEASURED — no numbers may be quoted from this table until a run on
target-class hardware fills it.**

| Mode | S1 static | S2 stairs | S4 strafe | S5 180° | S6 grapple | S7 particles | Mean GPU ms | p95 GPU ms | Verdict |
|---|---|---|---|---|---|---|---|---|---|
| Off | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | — |
| FXAA | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| SMAA 1x | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| CMAA2 (eval) | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| TAA | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| FSR Native AA 1.0x | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| FSR Quality 1.5x | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| FSR Balanced 1.7x | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| FSR Performance 2.0x | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |
| FSR Ultra Perf 3.0x | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE | TO MEASURE |

Low-preset default decision (FSR Balanced/Performance vs SMAA 1x) is
made **from this table** once filled, per plan. Frame generation is
excluded from this table and from the Low preset — see
`docs/FRAME_GEN_FEASIBILITY.md`.

## Debug views (must exist before sign-off)

- Motion vectors (per-pixel, everything that moves).
- Jitter pattern (Halton 2,3 phase visualisation at render res).
- History validity / disocclusion mask.
- Reactive (transparency) mask.
- A/B split-screen against AA Off.
- Screenshot/sequence dump for diffing (capture procedure above).
- (Renderer debug views, plan RENDERING:) wireframe, chunk bounds,
  AO-only, lighting-only, overdraw.
