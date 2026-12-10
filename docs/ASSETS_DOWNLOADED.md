# Downloaded CC0 assets (2026-12-10)

Branch `feat/cc0-assets`. Scope: `assets/**`, `tools/convert_sfx.sh`
(bugfix, see Conversion), and this document. No Rust code changed.
Nothing below is wired in code yet: `crates/client/src/audio.rs` still
expects `audio/sfx/<slug>.ogg` files and `data/skins.ron` still points
at `PLACEHOLDER_*` mesh refs. This document is the handoff for wiring
(file names here are source stems, mostly not `audio.rs` slugs).

Totals: **308 committed files, 3,732,510 bytes (3.73 MB / 3.56 MiB)** —
132 model files (`modified: no`) + 176 sfx files (`modified: yes`).
Per-file hashes: `assets/SHA256SUMS.txt` (`sha256sum -c` from repo
root; it does not contain its own hash). The frozen
`assets/MANIFEST.csv` schema has no hash column, so hashes live in
that auxiliary file instead of breaking the schema.
`assets/CREDITS.md` regenerated via `python3 tools/gen_credits.py`
(308 rows; script needed no change).

## Fetch method (how to reproduce)

Kenney pack pages contain no static `.zip` href. The page's inline
script defines `initiateDownload()`, which requests a signed link:

```
GET https://kenney.nl/download-link/<hex("assets/"+slug)>
    Referer: https://kenney.nl/assets/<slug>
    (same session that just fetched the pack page)
-> {"url": "https://kenney.nl/download/<hex>/<signature>?expires=<epoch>"}
```

Failure observed: calling `download-link` cold (no prior pack-page
fetch in the session) returns `{"error":"forbidden"}` for all five
packs. Fetching the pack page first in the same session, then the
endpoint with the page as Referer, returned a signed URL for every
pack. Treat signed URLs as session-scoped; reproducible identifiers
are the page URLs + zip SHA-256s below. All five slugs returned
HTTP 200 (voxel-kit, blocky-characters, impact-sounds,
interface-sounds, music-jingles); no slug 404s, no search fallback
was needed. Zips were downloaded to `/tmp/opencode` only, never
committed raw.

## License evidence (verified on fetched pages, 2026-12-10)

Every pack page carries (profile meta tag, quoted verbatim):

> `Download this package (N assets) for free, CC0 licensed!`

…plus a metadata link rendered as `CC0 License` pointing to
`https://creativecommons.org/publicdomain/zero/1.0/`. Each zip also
contains its own `License.txt` (not committed; manifest records
license per file), e.g. Voxel Kit / Blocky Characters / Impact
Sounds / Interface Sounds:

> `License: (Creative Commons Zero, CC0)` /
> `http://creativecommons.org/publicdomain/zero/1.0/`

Music Jingles' file reads `License (Creative Commons Zero, CC0)`
(same URL). No file was committed from any pack without this
verification. Author recorded as `Kenney` in every manifest row;
`attribution_required=false` (CC0; the pack texts say crediting
Kenney is welcome but "not mandatory" / "not a requirement").

## Packs downloaded (zip inventory, hashed before extraction)

| Pack (page) | Zip SHA-256 | Zip bytes | Zip entries | Contents |
|---|---|---|---|---|
| https://kenney.nl/assets/voxel-kit | `7c50fd9ee2b9b6b2a692d62ba5bf5a0b58000ddf7c3ea6e4bbeebdb39d8107c3` | 855,735 | 252 | 48 blocks × (FBX, glTF, OBJ) + Unity package + Preview.png + License.txt |
| https://kenney.nl/assets/blocky-characters | `5e123859aa0c1598342b600c6db197024a1d63eb9ec531398b310725f589887e` | 2,148,510 | 158 | 18 characters (a–r) × (FBX, GLB, OBJ) + per-format Textures, Previews, Overview.html |
| https://kenney.nl/assets/impact-sounds | `029d734af1582474edf3a694d1b0cebc97c1c152f2f39fa34d4c2bafc5de77f8` | 800,850 | 134 | 130 `.ogg` (44.1 kHz) |
| https://kenney.nl/assets/interface-sounds | `f2193d072726d6758a5f7871b2dcc54dcce0d5c35c6f0a62f92549b327c81232` | 834,536 | 104 | 100 `.ogg` (44.1 kHz) |
| https://kenney.nl/assets/music-jingles | `b729ba57959bd58793d2c5cafa348aaf2655d354f3da35ec4729e03ec77197b8` | 1,239,525 | 95 | 85 jingles (5 families × 17, stereo 44.1 kHz) + Preview.ogg |

Note: the blocky-characters page meta says "20 assets" while the zip
actually contains 18 characters (a–r; its bundled Overview.html also
says 18 models / 486 animations = 18 × 27). Inventory above follows
the zip, not the meta count.

## Committed subset (curated, smallest useful format)

| Pack | Kept | Files | Bytes | Omitted |
|---|---|---|---|---|
| Voxel Kit | `assets/models/voxel-kit/` glTF only: `block`, `block 1`…`block 47`, each `.gltf` + `.bin` (original names, spaces preserved) | 96 | 206,434 | FBX, OBJ, Unity package, Preview.png, `.url` files |
| Blocky Characters | `assets/models/blocky-characters/` GLB only: `character-a`…`character-r`.glb + `Textures/texture-a`…`texture-r`.png | 36 | 2,346,571 | FBX, OBJ (incl. their duplicate Textures), Previews, Overview.html |
| Impact Sounds | `assets/sfx/` all 130, converted (see Conversion) | 130 | 817,184 | — (whole pack audio) |
| Interface Sounds | `assets/sfx/` 41 of 100, converted: click×5, tick×3, select×5, confirmation×4, error×4, back×4, open×2, close×2, drop×4, switch×2, toggle×2, bong×1, glass×1, pluck×2 | 41 | 232,669 | maximize/minimize/scroll/scratch/glitch/question groups, remaining variations |
| Music Jingles | `assets/sfx/` 5 longest-per-family jingles, converted stereo: `jingles_NES00`, `jingles_HIT15`, `jingles_PIZZI07`, `jingles_SAX07`, `jingles_STEEL07` | 5 | 129,652 | other 80 jingles, Preview.ogg |

Models are byte-identical extracts from the zips (`modified: no`);
file-name spaces in voxel-kit were preserved so the `.gltf` files'
internal `"uri": "block N.bin"` references stay valid untouched.

## Format notes for the integrator (Bevy 0.20.1)

Client currently enables bevy `3d` features
(`crates/client/Cargo.toml`); `bevy_gltf` is already in `Cargo.lock`
as part of that feature set, so `.gltf`/`.glb` loading needs no new
crate. Bevy has no built-in OBJ/FBX loader — that is why only
glTF/GLB were committed; adding OBJ/FBX would need an extra loader
crate plus its own verification, out of scope here.

- **Voxel Kit glTF** (`block*.gltf` + sibling `.bin`, external buffer
  referenced by bare file name — keep `.gltf` and `.bin` in the same
  folder). Inspected honestly: all 48 `.bin` files are byte-identical
  (one unique hash); the blocks differ only in the node
  `translation`. Geometry is a single cube (glTF POSITION accessor
  spans −1…1; the omitted OBJ spans 0…−10, so units/scale differ per
  format — normalise on load, do not assume metres). Material is
  colourless (`blocks-_defaultMat`, white, no texture/baseColor) in
  both glTF and OBJ — tint/colour must come from game palette code.
  Committing all 48 preserves the pack; the integrator can dedupe to
  one cube geometry and place/scale it in code (plan map meshing
  works from the voxel grid, not from these meshes directly).
- **Blocky Characters GLB** (binary glTF). **Not self-contained**:
  each GLB references its texture externally
  (`"uri": "Textures/texture-<x>.png"`), hence the committed
  `Textures/` subfolder — do not flatten it away. Rig nodes in
  `character-a.glb`: `root`, `torso`, `head`, `arm-left`,
  `arm-right`, `leg-left`, `leg-right` (6 meshes, unlit material).
  27 embedded animations per GLB, including `idle`, `walk`,
  `sprint`, `die`, `pick-up`, `holding-right/left/both`,
  `holding-*-shoot`, `attack-melee-*`, `attack-kick-*`,
  `interact-*`, `emote-yes/no`, `sit`, `drive`, wheelchair clips —
  suitable for rigid-part procedural animation or direct clip
  playback. There is **no weapon node/mesh** (weapon part remains a
  gap). Materials use extensions `KHR_materials_unlit` and
  `KHR_texture_transform`; confirm the pinned loader accepts them at
  wiring time. 18 GLBs share the rig template and differ by texture
  variant (a–r); they are a generic base, not the
  ninja/mecha/magical-girl/marine/samurai archetypes.

## Conversion (audio)

`tools/convert_sfx.sh` was broken under ffmpeg 8.1.3: its fade-out
used `afade=t=out:st=-0.01`, which ffmpeg now rejects
(`Value -0.010000 for parameter 'st' out of range`). Fixed in that
script (tools scope) using the reverse trick
`afade=t=in:st=0:d=0.01,areverse,afade=t=in:st=0:d=0.01,areverse`;
no other pipeline change. Pipeline per file: silence-trim head/tail,
single-pass `loudnorm=I=-16:TP=-1.5:LRA=11`, 10 ms fades, 48 kHz,
Ogg Vorbis q5. Impact + Interface files: mono (`-ac 1`, positional
sources; local/UI are 2D in code regardless). The 5 music jingles
were converted with the same chain but kept stereo (`-ac 2`, music
bus), because `convert_sfx.sh` is a mono-only skeleton and jingles
are not positional. Originals were 44.1 kHz Ogg Vorbis. All 176 sfx
rows: `modified: yes`.

Exact reproduction (from repo root, sources staged from the zips
under /tmp): `tools/convert_sfx.sh <staged-impact-dir> assets/sfx`,
`tools/convert_sfx.sh <staged-interface-selected-dir> assets/sfx`,
plus one ffmpeg call per jingle with `-ac 2` and the filter chain
above.

## Audio mapping (event → committed file)

Mapping is by source file name/pack semantics. "Candidate" means a
generic sound that could serve the event; it was not auditioned and
must be listened to before wiring. Sprint is derived in code
(rate/pitch) from the walk set — the packs contain no separate
sprint recordings. `audio.rs` slugs (e.g. `footstep_stone_walk`)
do **not** exist as files; wiring must rename or map.

| Event / need | File(s) in `assets/sfx/` | Status |
|---|---|---|
| Footstep grass (walk/sprint) | `footstep_grass_000`–`004.ogg` | Satisfied (pack-labelled; x5 variations) |
| Footstep wood (walk/sprint) | `footstep_wood_000`–`004.ogg` | Satisfied (pack-labelled; x5) |
| Footstep stone | — | **Missing.** `footstep_concrete_000`–`004.ogg` downloaded as nearest neighbour only; not relabelled stone |
| Footstep metal | — | **Missing** (no footstep_metal in pack; metal impacts are not footsteps) |
| Footstep dirt | — | **Missing** (no footstep_dirt in pack) |
| Footsteps carpet / snow | `footstep_carpet_000`–`004.ogg`, `footstep_snow_000`–`004.ogg` | Downloaded extra; not in plan `Surface` enum (carpet = interior candidate) |
| Surface impact metal | `impactMetal_light/medium/heavy_000`–`004.ogg` | Satisfied (pack-labelled; x5 per weight) |
| Surface impact wood | `impactWood_light/medium/heavy_000`–`004.ogg`, `impactPlank_medium_000`–`004.ogg` | Satisfied (pack-labelled) |
| Surface impact stone | — | **Missing** (no stone-named impact; `impactMining_*` not claimed as stone) |
| Surface impact dirt / grass | candidate `impactSoft_medium/heavy_000`–`004.ogg` | Generic soft impacts only; audition pending, rows kept in MISSING.md |
| Land soft / land hard | candidate `impactSoft_medium_*` / `impactSoft_heavy_*` | Generic candidates only; not dedicated landing sounds |
| Other impacts (general hit palette) | `impactBell_heavy_*`, `impactGeneric_light_*`, `impactGlass_light/medium/heavy_*`, `impactMining_*`, `impactPlate_light/medium/heavy_*`, `impactPunch_medium/heavy_*`, `impactTin_medium_*` (x5 each) | Downloaded; use for hits/trigger impacts after audition. Not mapped to grapple or weapon fire |
| Weapon fire (close/far, all weapons), dry fire, reload, equip, whiz-by | — | **Missing.** No gunshot-like file in any of the three audio packs; directional gunshots remain a gap |
| Grapple fire/attach/pull/release/cooldown | — | **Missing** (no dedicated grapple sounds in packs) |
| Jump, slide start/loop/end, mantle | — | **Missing** |
| UI click | `click_001`–`005.ogg` | Satisfied (x5) |
| UI hover | candidate `tick_001`, `tick_002`, `tick_004.ogg` (no `tick_003` exists in pack) | Tick sounds; audition pending |
| Hit marker | candidate same `tick_*` files | Generic candidate only |
| Purchase success | candidate `confirmation_001`–`004.ogg` | Generic candidate |
| Purchase fail | candidate `error_001`–`004.ogg` | Generic candidate |
| Token gain | candidate `bong_001.ogg`, `pluck_001`–`002.ogg` | Generic candidates |
| Shop rotate/refresh | candidate `switch_001`–`002.ogg` | Generic candidate |
| Loot drop | `drop_001`–`004.ogg` | Pack-labelled drop sounds (audition for loot semantics) |
| Shield break | candidate `glass_001.ogg` (interface pack) | Weak generic candidate; dedicated shield sounds missing |
| Headshot, shield damage, health damage, low health, kill confirm (dedicated), death, zone warning/shrink, countdown, pickups per rarity, skin unlock per rarity | — | **Missing** as dedicated sounds (confirmation/pluck are generic candidates at most) |
| Victory / defeat stinger | candidates `jingles_NES00.ogg` (1.76 s), `jingles_SAX07.ogg` (1.74 s), `jingles_STEEL07.ogg` (1.55 s), `jingles_PIZZI07.ogg` (1.32 s), `jingles_HIT15.ogg` (1.16 s) | Numbered jingles have no win/lose semantics in source; choose by ear. Longest per family selected so one candidate per timbre was kept |
| Menu music loop (and match music) | — | **Missing** (jingles are <2 s one-shots, not loops) |
| Ambience loops (outdoor/room/hall) | — | **Missing** (no ambience in any pack) |

`assets/MISSING.md` was updated accordingly: satisfied rows removed
(voxel-kit map kit, grass/wood footsteps, metal/wood impacts, UI
click); all rows above marked Missing/Candidate kept with their
original search queries.

## Manifest rows

308 rows appended to the previously header-only `assets/MANIFEST.csv`:
`voxel_kit_*` (96, model), `blocky_character_*_glb` (18, model),
`blocky_texture_*_png` (18, model), `sfx_*` (176). IDs are stable
slugs derived from file names; every row's `source_url` is its pack
page; `license=CC0`, `license_url=https://creativecommons.org/publicdomain/zero/1.0/`,
`author=Kenney`, `attribution_required=false`.

## Round 2 (2026-12-10): RPG Audio + Tabasco gunshots

- Kenney RPG Audio (https://kenney.nl/assets/rpg-audio, CC0 verified on page
  and in-zip License.txt): zip sha256
  `6dbeaf8544da958d8f2adcb4a4a4b76c1ade34a05f8ab9edccd327da7375f38b`,
  29 files converted (footsteps, cloth, knife slices/draws, metal
  click/latch, coins, belt handles) → `assets/sfx/rpg_*.ogg`, used as
  grapple/reload/equip/dirt-footstep candidates in audio.rs (audition
  pending; source files are unlabelled by surface/event).
- Tabasco Gunshot Sounds (https://opengameart.org/content/gunshot-sounds):
  page metadata said CC0 but the in-zip `creativecommons.txt` says
  CC-BY 3.0 — committed under the stricter CC-BY terms (author Vincent
  Sevedge, attribution required). Zip sha256
  `5b3960083a94e18ee47bc84376615a476debc884b18f25b93ea4b6ab3f278e4f`;
  multi-shot recordings split by onset detection into 16 single shots
  (SKS→rifle, Mosin→sniper, CZ-52→sidearm, shotgun), loudnorm mono ogg.
