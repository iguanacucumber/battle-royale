# Missing assets (download, never create)

Policy: CC0/public-domain first, then CC-BY / Pixabay / Sonniss / itch
commercial-use licenses. Reject CC-BY-NC, CC-ND, GPL-only art, unclear.
Verify each site's license terms yourself; do not fabricate URLs.
Before downloading a non-CC0 batch, get the owner's OK.

| Placeholder name | Needed for | Search queries to try |
|---|---|---|
| PLACEHOLDER_cube | skeleton scene (code cube, not an asset) | n/a |
| PLACEHOLDER_ninja | ninja skin (rigid voxel parts: head/torso/arms/legs) | `CC0 voxel ninja character pack`, `site:quaternius voxel character`, `site:kenney voxel characters` |
| PLACEHOLDER_mecha_pilot | mecha pilot skin | `CC0 voxel mecha character`, `site:opengameart.org CC0 voxel character` |
| PLACEHOLDER_magical_girl | magical girl skin | `CC0 voxel magical girl character`, `site:itch.io voxel character pack CC0` |
| PLACEHOLDER_space_marine | space marine skin | `CC0 voxel space marine`, `site:poly.pizza voxel character` |
| PLACEHOLDER_cyber_samurai | cyber samurai skin | `CC0 voxel samurai character`, `site:opengameart.org voxel warrior` |
| PLACEHOLDER_voxel_kit_map | map voxel kit (.vox scenes) | `CC0 voxel environment pack vox`, `MagicaVoxel CC0 building kit` |
| PLACEHOLDER_sfx_* | all SFX (see plan AUDIO list) | `site:freesound.org CC0 footstep`, `Kenney audio impact pack CC0`, `Sonniss GDC bundle license` |

Rules: record every downloaded file in MANIFEST.csv (sha256 via
`tools/fetch_assets`), set `modified: yes` for any conversion, generate
CREDITS.md from the manifest. Unclear license ⇒ do not use, ask owner.
