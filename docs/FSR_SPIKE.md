# FSR1 / FSR2 / CMAA2 spike (milestone 7B follow-up)

Verified 2026-12-10 against upstream sources (fetched, not from memory).

## FSR 1 (spatial, single pass) — feasible, attempted gated
- Source: GPUOpen `FidelityFX-FSR` repo, `ffx-fsr/ffx_fsr1.h` +
  `ffx_a.h`, **MIT** (license.txt fetched; copyright AMD 2021).
  https://github.com/GPUOpen-Effects/FidelityFX-FSR
- Algorithm: EASU (directional upscaling, needs the 12-tap gather pattern +
  `FsrEasuF` weights from the 4 uint4 constants populated by
  `ffxFsrPopulateEasuConstants`) + optional RCAS sharpening pass.
  Input must be tonemapped LDR — Bevy's effect stack sits exactly there.
- Integration path in Bevy 0.20.1: the built-in
  `bevy_post_process::effect_stack` is a closed set (ChromaticAberration,
  LensDistortion, Vignette — no public extension trait), so EASU needs a
  fork of that plugin (~one effect) OR a DLSS-style custom Core3d node
  (see `bevy_anti_alias::dlss::node`). Render scale comes from
  `MainPassResolutionOverride` (already wired for presets; TAA currently
  consumes it as temporal upscale).
- Plan: fork minimal effect-stack plugin with one `Fsr1Easu` component +
  WGSL port of the `FsrEasuF` core (AF = f32 variant; WGSL
  `textureGather` covers the RGBA gathers), constants populated on CPU
  with the documented formula, AA mode `Fsr1` in the F3 cycle, default
  off. Verify by screenshot diff (AA_TEST scene) before enabling by
  default on Low.
- Honest sizing: the HLSL core is ~600 lines with macros; the WGSL port
  plus render-world plumbing is a focused half-day with compile-fix
  iterations. It is NOT a config flag. Until it passes the screenshot
  check it does not ship enabled.

## FSR 2/3 temporal — not feasible this milestone
- Needs motion vectors + jitter + history reactants, distributed as the
  FidelityFX SDK with signed prebuilt libraries for the frame-gen side
  (see FRAME_GEN_FEASIBILITY.md go/no-go: NO-GO for v1). The `fsr2` crate
  on crates.io is a 0.0.0 placeholder (checked 2026-12-10) — there is no
  maintained Rust binding to integrate. A from-scratch temporal
  implementation is a multi-week project with its own artifact-test
  burden (plan AA section). Current temporal upscale path is Bevy TAA
  driven by `MainPassResolutionOverride`, which gives the Low preset a
  temporal resolve today.

## CMAA2 — reference exists, port is a project
- Source: Intel `GameTechDev/CMAA2`, **Apache-2.0** (fetched README;
  project discontinued upstream). HLSL compute, 3 kernels
  (EdgesColor2x2, ProcessCandidates, DeferredColorApply) with
  DispatchIndirect between stages and in-place UAV updates on 2×2 tiles.
- Bevy/wgpu equivalent needs: custom render-graph compute passes,
  indirect dispatch buffers built from edge-count atomics, storage-texture
  read/write in one pass. wgpu supports indirect dispatch compute, but
  Bevy's render graph exposure for multi-pass compute with intermediate
  buffers is custom-plugin territory (same cost class as the DLSS node).
- Intel's own notes also flag: CMAA2 "not designed to be upsampled from
  Screen Percentage lower than 100%" (third-party plugin listing echoing
  Intel guidance) — so on Low (0.70x) it would pair with native-res
  rendering only, undercutting the preset strategy. SMAA 1x (built-in,
  passes the same LDR slot) remains the measured-baseline candidate
  until a CMAA2 port proves a quality/ms win on the AA_TEST scenes.

## Decision
Ship now: TAA temporal upscale via resolution override (Low/Medium),
SMAA/FXAA/CAS modes, AA test scene. Attempt next, gated and
screenshot-verified: FSR1 EASU effect. FSR2 temporal and CMAA2 ports are
scheduled work with their own acceptance tests (docs/AA_TEST_PLAN.md),
not silent drops — GPU-ms table in AA_TEST_PLAN.md stays TO MEASURE
until each lands.
