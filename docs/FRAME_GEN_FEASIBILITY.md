# Frame-generation feasibility report (plan §7B)

**Date:** 2026-12-10 · **Status: research only, no FG code** (plan: no
frame-gen code before owner approval). **Recommendation: NO-GO for v1**
(ship upscaling/AA only). Every external claim below was verified by
fetching the cited page on 2026-12-10; anything not on those pages is
labelled UNVERIFIED.

## Sources actually fetched

- AMD FSR SDK overview (feature/DLL/hardware requirements):
  <https://gpuopen.com/amd-fsr-sdk/>
- AMD FSR Frame Generation (Swapchain) manual (integration, pacing,
  threads, memory, limits):
  <https://gpuopen.com/manuals/fsr_sdk/techniques/frame-interpolation-swap-chain/>
- AMD FidelityFX Super Resolution Frame Generation 3.1.6 manual
  (memory, limits):
  <https://gpuopen.com/manuals/fsr_sdk/techniques/frame-interpolation/>
- AMD FSR SDK license page:
  <https://gpuopen.com/manuals/fsr_sdk/license/>
- `bevy_metalfx` (crate repo `ushas`, Bevy 0.20) README:
  <https://github.com/mistakeknot/ushas>
- Bevy 0.17 release post (DLSS/swapchain section):
  <https://bevy.org/news/bevy-0-17/>

No other URLs were fetched. In particular, wgpu/wgpu-hal API availability
for the pinned Bevy 0.20.1 stack was **not** verified in this pass and is
marked UNVERIFIED below — it needs its own spike before any go decision.

## The blocker (verified)

Frame interpolation is not a post-process you can bolt onto a finished
frame: something must own **presentation and pacing** — generate an
extra frame between two real ones, compose UI onto both, and present on
a steady cadence. AMD's own swapchain manual states it implements
`IDXGISwapChain4` on DX12 and "replaces the application's
`VkSwapchainKHR`" on Vulkan, returning replacement entry points for
swapchain creation, image acquire and present. In Bevy, **wgpu owns the
swapchain** and presents once per update; Bevy's 0.17 post says of
swapchain-related features such as frame interpolation: "Support for
other swapchain-related features like frame interpolation/extrapolation,
latency reduction, or dynamic resolution scaling is not currently
planned." So any FG path must either hijack/replace wgpu's swapchain or
bypass wgpu presentation entirely. There is no supported middle path
evidenced by the fetched sources.

## Option A — FidelityFX frame-interpolation swapchain via wgpu-hal Vulkan handles

What AMD requires (fetched swapchain manual): on Vulkan, after creating
the FG swapchain context you query replacement functions
(`pOutGetSwapchainImagesKHR`, `pOutAcquireNextImageKHR`,
`pOutQueuePresentKHR`, `pOutSetHdrMetadataEXT`, plus create/destroy
variants taking an extra context pointer) and route **all** swapchain
calls through them. Context creation needs the physical device, device,
the swapchain create-info, and game / async-compute / present /
image-acquire **queues with family indices**. The swapchain spawns
**two extra CPU worker threads** (one partially spinning to time
presents) and recommends normal-priority app queues plus short command
lists so pacing can be precise. UI must be handled three ways (callback
rendered per presented frame, separate UI surface blended after, or
HUD-less scene for automatic detection).

For this project that means: extract raw `VkDevice`/`VkQueue`/swapchain
handles from wgpu-hal under Bevy 0.20.1, call the AMD loader, replace
wgpu's swapchain functions, and keep wgpu's surface from presenting
behind AMD's back. **UNVERIFIED:** whether the pinned wgpu/wgpu-hal
version exposes exactly those handles/queues in a form stable enough to
build on, and whether Bevy 0.20's renderer tolerates a foreign
swapchain. This is precisely the "wgpu-hal handles" spike the plan
anticipates; it has not been run.

Costs that apply even if the spike works:

- **Signed DLLs are mandatory.** The SDK overview: "Use of pre-built,
  signed AMD FSR API DLLs is required"; ship
  `amd_fidelityfx_framegeneration_vk.dll` plus
  `amd_fidelityfx_framegeneration_dx12.dll`-class loaders per API, looked
  up next to the exe/loader. There is no source-build fallback for the
  effect DLLs, and the fetched pages describe Windows DLL delivery —
  Linux packaging (`.so` equivalents) is **UNVERIFIED** from these pages.
- **Licence (fetched licence page):** binary redistribution is permitted
  (install/reproduce/copy/distribute in binary form) provided the AMD
  copyright/permission/disclaimer notices are reproduced, and **no
  reverse engineering, decompilation or disassembly**. Source files
  carry a separate MIT-style notice on the same page. Action item if
  ever adopted: legal/owner check of the exact DLL licence text shipped
  in the SDK package, plus notice reproduction in our credits.
- **Memory:** SRFG 3.1.6 context alone is 124 MB at 1080p (457 MB at
  4K) on a RX 9070 XTX/DX12 per AMD's table, *excluding* swapchain
  overhead; the swapchain adds ~42 MB at 1080p. Our whole RAM budget is
  4 GB system / <100 MB audio; FG memory at 720p is smaller but still a
  three-digit-MB-class resident cost on the minimum spec. UNVERIFIED on
  UHD 620-class hardware (AMD's figures are from a high-end Radeon).
- **CPU:** two extra worker threads, one partially spinning, on a
  2-core/4-thread minimum CPU that already runs sim + render + audio.
  This alone is close to disqualifying for the Low preset.

## Option B — Custom presentation layer (bevy_metalfx precedent, verified)

The `bevy_metalfx` precedent is real and current (crate 0.5 targets
Bevy 0.20 / Rust 1.97.1, per its README compatibility table). Its
frame-interpolation mode is **experimental, macOS 26+ only**, and it
works by opting into an **owned `CAMetalLayer` presented above Bevy's
layer** (`MetalFxDualPresent`) — i.e. exactly a custom presentation
layer on top of the engine's own surface. With dual presentation off it
"computes an intermediate frame without presenting that frame", and its
UI/HDR composition for the new early upscaling path is explicitly not
yet established. Linux/Windows: the plugin disables itself (type stubs
only). So the precedent proves the *shape* of the work (own the topmost
layer, present real+interpolated yourself, compose UI after
interpolation) and proves it is platform-by-platform engineering, not a
portable toggle. For this project Option B means writing and
maintaining a Vulkan presentation layer (own `VkSwapchainKHR`,
acquire/present pacing, resize/teardown) beside wgpu, per OS, plus the
same AMD (or other) interpolation workload feeding it. That is a
renderer-fork-sized commitment.

## Option C — Skip FG, ship upscaling only

No swapchain changes: compute FSR (ported to wgpu compute, runs on any
GPU/OS per plan), Bevy TAA, SMAA/FXAA/CAS wired behind the AA test plan
in `docs/AA_TEST_PLAN.md`. No signed DLLs, no extra threads, no extra
VRAM, no present-path fork, works (subject to measurement) on the
UHD 620 target. FG also cannot help the case that matters most: AMD's
manual says SRFG 3.1.6 is "designed for an input framerate of at least
60 FPS" (the swapchain variant likewise targets ≥60 FPS input, merely
functioning down to 30 with sub-optimal pacing), while our Low target
is 60 FPS *output* at 720p — i.e. FG would be asked to work exactly
where its own docs say it degrades.

## Hardware support vs our minimum spec (verified)

- **FSR Frame Generation 4.0.2 (ML):** RX 9000-series (RDNA 4) or later,
  Windows 11, DX12 Agility SDK ≥1.4.9 or Vulkan ≥1.2. Irrelevant to the
  target machine.
- **FidelityFX SRFG 3.1.6 / Swapchain 3.1.7 (analytical fallback,
  auto-selected on other hardware):** "AMD Radeon RX 5000 Series
  graphics and above, or equivalent", GPU with typed-UAV /
  `R16G16B16A16_UNORM` (storage-image load) support. Intel UHD 620
  appears nowhere in the fetched requirements; whether it counts as
  "equivalent" is **UNVERIFIED** and must not be assumed. Even the
  upscaling side makes the target a fallback case (FSR Upscaling 4.x
  needs RX 6000+/listed Ryzen APUs; UHD 620-class falls back to
  analytical FSR 3.1.6) — which is why the plan ports FSR to wgpu
  compute in the first place.

## Latency (verified from AMD manual)

To minimise latency the FG present call **waits for the previous
frame's interpolation and UI composition**; with VSync on, an
interpolated frame can be shown for two refresh intervals, "may
increase input latency (by up to one refresh period)". Driver-assisted
pacing (RX 9000+, specific driver, exclusive/borderless fullscreen,
VSync off, VRR window) removes the busy-wait but is unavailable on the
target class. For a competitive FPS whose sim is server-authoritative
and whose input→photon budget already includes up to 100 ms interp +
250 ms max rewind, adding a generated-frame delay and presenting
non-sim frames is the wrong trade on weak hardware (plan §FG says the
same: "usually the wrong tool", "never present it as a fix for low FPS").

## Recommendation: NO-GO for v1

1. Target hardware (UHD 620 / 2-core CPU / 4 GB) matches none of the
   verified FG support tiers, and the 2 extra (partly spinning) pacing
   threads directly attack the CPU budget.
2. Both viable routes (A: foreign swapchain via wgpu-hal handles;
   B: owned presentation layer) require replacing/bypassing wgpu
   presentation — a fork-level change with per-OS costs, for a feature
   that is off-by-default and never in the Low preset anyway.
3. Signed-DLL redistribution + binary-only licence + unverified Linux
   packaging are open legal/packaging questions the owner would have to
   accept before any spike.
4. FG needs ≥60 FPS *input* to look right; our problem statement is
   holding 60 FPS output on integrated graphics — solve that with
   upscaling/AA/perf work (see `docs/PERF.md`, `docs/AA_TEST_PLAN.md`).

**Revisit only if all of these become true:** (a) a wgpu-hal spike on
the pinned stack demonstrates stable Vulkan handle/queue access;
(b) owner accepts the signed-DLL redistribution terms and Linux
packaging question is answered from the actual SDK package;
(c) a capability-gated, off-by-default toggle exists with automatic
fallback, HUD composited after interpolation, a pacing graph in the
debug overlay, and sim/netcode provably unaffected; (d) the AA test
plan's GPU-ms table shows headroom on UHD 620-class hardware. Until
then: **no FG code** (plan §7B rule).
