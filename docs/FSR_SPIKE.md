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
- DONE (gated): `crates/client/src/fsr1.rs` + `fsr1_post.wesl` — trimmed
  fork of Bevy's effect-stack plugin, WGSL port of the AF EASU core,
  constants computed in-shader from source size + scale uniform.
  AaMode::Fsr1 in the F3 cycle (BR_AA=fsr1 to force). Two integration
  traps found by screenshot diff: (1) node must be ordered into
  Core3dSystems::PostProcess after bloom/before tonemapping or it reads
  a pre-main-pass buffer; (2) WGSL `textureGather(component, tex, samp,
  uv)` takes component FIRST, and Bevy's fullscreen `in.position` is
  not a usable pixel index here — pixel index derived from
  `in.uv * output_size`.
  Verification: passthrough diff vs SMAA 0.02 (plumbing), center-tap
  diff 0.35 (coordinates), full EASU vs Off: 0.29% of center pixels
  differ >10 (max 89), means equal — edge-localized, sane.
  Bench (dev 780M, 2 cores, Low): FSR1 6.68ms avg/9.14 p95 vs SMAA
  6.08/6.54 — Low default stays SMAA (plan: pick by measurement).
  RCAS sharpening pass not included (CAS component covers sharpening).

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
SMAA/FXAA/CAS modes, FSR1 EASU spatial upscale (gated, measured slower
than SMAA on dev hardware), AA test scene. FSR2 temporal and CMAA2 ports
are scheduled work with their own acceptance tests
(docs/AA_TEST_PLAN.md), not silent drops — scene GPU-ms cells in
AA_TEST_PLAN.md stay TO MEASURE on target hardware until each lands.

## Addendum 2026-12-11: FSR2 options re-checked, still deferred

New candidates found since the original spike (web-verified):

- **`sp-fidelity` / `sp-fidelity-wgpu` (crates.io, MIT, Oct 2026):**
  unofficial AI-produced Rust+WGSL port of FidelityFX SDK 1.1.4 FSR2
  with a wgpu backend recording compute passes into a caller-supplied
  `wgpu::CommandEncoder`. Conformance record claims bit-exact GPU
  comparisons — **on Apple Metal only**; "DX12/Vulkan conformance is
  not yet established". Requires wgpu device features `SUBGROUP`,
  `TEXTURE_ATOMIC`, `TEXTURE_FORMAT_16BIT_NORM`,
  `FLOAT32_FILTERABLE` — availability on the UHD 620-class Vulkan 1.1
  target is doubtful and must be probed on real hardware first.
  Integration into Bevy 0.20 additionally needs per-frame color/depth/
  motion-vector plumbing into a custom temporal node (TAA currently
  owns that slot). Verdict: evaluate as a dedicated milestone gated
  on (a) device-feature probe on target hardware, (b) Vulkan
  conformance evidence, (c) motion-vector exposure from the Bevy
  pipeline. Not shippable responsibly in a bench session.
- **`fsr` (Embark, Vulkan bindings over native FFX SDK):** needs ash +
  dynamically linked Vulkan FSR2 library and raw Vulkan objects from
  Bevy's wgpu device; same motion-vector plumbing cost, plus native
  library distribution. Not adopted.

CMAA2 unchanged: Apache-2.0 HLSL reference (GameTechDev/CMAA2,
discontinued upstream), 3 compute kernels + indirect dispatch +
in-place UAV. A faithful WGSL port is a multi-day project; a
single-pass approximation would be FXAA with a CMAA2 label, which we
will not ship. Note Intel's own caveat: not designed for upscaling
from <100% screen percentage, so it cannot serve the Low 0.70x preset
strategy anyway.

Current shipped temporal path remains Bevy TAA over
`MainPassResolutionOverride` (Low/Medium) + FSR1 EASU spatial (gated).
