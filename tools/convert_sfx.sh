#!/usr/bin/env bash
# convert_sfx.sh -- SFX asset-prep pipeline skeleton (plan AUDIO asset prep).
#
# Converts every audio file in assets/raw/ to the in-game format in
# assets/sfx/:
#   * 48 kHz, mono (positional sources are downmixed to mono)
#   * silence trimmed from the head/tail of one-shots
#   * loudness normalized per file with loudnorm (16 LUFS integrated,
#     -1.5 dBTP true peak, 11 LU loudness range -- adjust per group in
#     the LOUDNORM_ARGS variable below and record the choice in the PR)
#   * 10 ms fades at both ends to stop clicks
#   * Ogg Vorbis output (~quality 5)
#
# This is a *conversion* pipeline only: it creates no audio content.
# Every converted file must be recorded in assets/MANIFEST.csv with
# modified: yes (plan ASSETS: allowed edits). This script prints that
# reminder and does not edit the manifest itself: manifest rows are
# owned by the asset curator, one row per downloaded source file.
#
# Usage: tools/convert_sfx.sh [--help] [SRC_DIR] [OUT_DIR]
# Exit:  0 converted (or nothing to do), 1 bad usage / missing src dir,
#        127 ffmpeg not found.
set -euo pipefail

SRC_DIR="${1:-assets/raw}"
OUT_DIR="${2:-assets/sfx}"

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
	cat <<'EOF'
convert_sfx.sh -- convert downloaded SFX to the in-game format.

Usage: tools/convert_sfx.sh [--help] [SRC_DIR] [OUT_DIR]
  SRC_DIR   downloaded sources      (default: assets/raw)
  OUT_DIR   converted output        (default: assets/sfx)

Pipeline per file: ffmpeg loudnorm (I=-16:TP=-1.5:LRA=11), trim leading/
trailing silence, 10 ms fades, 48 kHz mono Ogg Vorbis. Requires ffmpeg
on PATH. Every output must be recorded in assets/MANIFEST.csv with
modified: yes before it ships.
EOF
	exit 0
fi

if ! command -v ffmpeg >/dev/null 2>&1; then
	echo "convert_sfx: ffmpeg not found on PATH; install ffmpeg to run the SFX pipeline" >&2
	exit 127
fi

if [[ ! -d "$SRC_DIR" ]]; then
	echo "convert_sfx: source dir not found: $SRC_DIR (download assets first with tools/fetch_assets.py)" >&2
	exit 1
fi

mkdir -p "$OUT_DIR"

# Per-group loudness targets can be tuned here; one pass loudnorm is the
# documented skeleton setting (2-pass is more accurate but needs a
# measured-values dance per file -- see ffmpeg loudnorm docs).
LOUDNORM_ARGS="loudnorm=I=-16:TP=-1.5:LRA=11"
SILENCE_TRIM="silenceremove=start_periods=1:start_threshold=-50dB:start_silence=0.02,areverse,silenceremove=start_periods=1:start_threshold=-50dB:start_silence=0.02,areverse"
# Fade-out via reverse trick: afade st=-0.01 is rejected by ffmpeg >= 8
# (start time must be >= 0), so fade in, reverse, fade in, reverse back.
FADES="afade=t=in:st=0:d=0.01,areverse,afade=t=in:st=0:d=0.01,areverse"

converted=0
for src in "$SRC_DIR"/*.wav "$SRC_DIR"/*.mp3 "$SRC_DIR"/*.ogg "$SRC_DIR"/*.flac; do
	[[ -e "$src" ]] || continue
	base="$(basename "$src")"
	stem="${base%.*}"
	dst="$OUT_DIR/${stem}.ogg"
	echo "convert_sfx: $src -> $dst"
	ffmpeg -y -i "$src" \
		-vn -ar 48000 -ac 1 \
		-af "$SILENCE_TRIM,$LOUDNORM_ARGS,$FADES" \
		-c:a libvorbis -q:a 5 \
		"$dst"
	converted=$((converted + 1))
done

if [[ "$converted" -eq 0 ]]; then
	echo "convert_sfx: no audio files found in $SRC_DIR; nothing converted"
else
	echo "convert_sfx: converted $converted file(s) into $OUT_DIR"
	echo "convert_sfx: remember to set modified: yes in assets/MANIFEST.csv for every converted file"
fi
