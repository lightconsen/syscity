#!/usr/bin/env bash
#
# Regenerate the landing page's demo highlight clip from the authored composite.
#
# The source (src/assets/demo-desktop.mp4) is a 33-second, three-panel
# composite — chat / run panel / the Linux desktop it drove — with captions
# burned in. Shown whole at 1600×662 it reads as three tiny windows and the
# viewer cannot read any of them. This script cuts a ~9-second "three-beat"
# highlight that pushes in on one panel at a time:
#
#   beat 1  1.6–4.2s  the instruction          (left panel, pushed in)
#   beat 2  24–29.5s  the three-step ladder     (run panel, pushed in) — the star
#   beat 3  28–32s   the terminal result       (desktop crop) + the "Done" caption
#
# Each beat is cropped to its panel, scaled so the text is readable, and
# cross-faded (xfade) into the next. The burned-in captions travel with the
# beat they belong to, so no text is re-laid today — the one beat whose caption
# lives in the composite's bottom band ("That's a real Linux desktop…") is
# obsolete once the panel is cropped, so that band is cropped away.
#
# Needs ffmpeg with libx264 and libvpx-vp9 (no freetype/drawtext: this
# environment's ffmpeg has neither, so nothing here draws text at runtime).
#
# Output (Vite fingerprints these; keep the names):
#   src/assets/demo-highlight.mp4          H.264, broad support
#   src/assets/demo-highlight.webm         VP9, smaller
#   src/assets/demo-highlight-poster.webp  first frame, fills the box pre-play
#
# Run from anywhere; paths are resolved relative to this script.
set -euo pipefail

cd "$(dirname "$0")/.."
SRC=src/assets/demo-desktop.mp4
OUT=src/assets

if [ ! -f "$SRC" ]; then
  echo "missing $SRC — this script rebuilds from the authored composite" >&2
  exit 1
fi

# ── Panel geometry in the 1600×662 source (measured) ──────────────────────
# The white app spans x 0..990 split into the chat (0..560) and the run panel
# (560..990); the Linux desktop window sits at x ~1002..1520. The composite's
# own burned-in caption band lives at y ≥ 598 — every crop stops above it, so
# the old captions do not leak in; the page carries one HTML caption line
# under the clip instead.
CHAT_CROP="crop=560:270:0:70"         # the instruction bubble + SYSCITY reply
PANEL_CROP="crop=430:430:560:70"      # the three-step ladder (the money shot)
DESK_CROP="crop=420:340:1005:135"     # the terminal window, `uname -a` output
CANVAS_W=1280
CANVAS_H=760

# zoompan slow push-in: z rises toward 1.10 as the beat plays. On a *video*
# stream `d` must be 1 (it defaults to 90, which duplicates every input frame
# — the classic zoompan-on-video bug that turns 3 s into 270 s).
zoompan() { # $1=w $2=h $3=x_expr $4=y_expr
  printf "zoompan=z='min(zoom+0.0010,1.08)':d=1:s=%sx%s:x='%s':y='%s':fps=30" \
    "$1" "$2" "$3" "$4"
}

# Fit a crop inside the canvas without distorting it, then pad to the full
# canvas; zoompan works on the padded frame so the push-in stays centered.
fit_pad() {
  printf "scale=%s:%s:force_original_aspect_ratio=decrease,pad=%s:%s:(ow-iw)/2:(oh-ih)/2:color=0x14151c" \
    "$CANVAS_W" "$CANVAS_H" "$CANVAS_W" "$CANVAS_H"
}

# ── Beat 1: instruction (chat bubble), 0..3.0s of the source ──────────────
ffmpeg -v error -y -ss 1.6 -t 2.6 -i "$SRC" \
  -vf "${CHAT_CROP},$(fit_pad),$(zoompan ${CANVAS_W} ${CANVAS_H} 'iw/2-(iw/zoom/2)' 'ih/2-(ih/zoom/2)'),format=yuv420p" \
  -r 30 -an /tmp/demo_b1.mp4

# ── Beat 2: the three-step ladder, 17..22.5s of the source ────────────────
# The money shot: Step 1 Verified / Step 2 Unverified / Step 3 Verified.
ffmpeg -v error -y -ss 24 -t 5.5 -i "$SRC" \
  -vf "${PANEL_CROP},$(fit_pad),$(zoompan ${CANVAS_W} ${CANVAS_H} 'iw/2-(iw/zoom/2)' 'ih/2-(ih/zoom/2)'),format=yuv420p" \
  -r 30 -an /tmp/demo_b2.mp4

# ── Beat 3: the terminal result, 27..31s of the source ────────────────────
ffmpeg -v error -y -ss 28 -t 4.0 -i "$SRC" \
  -vf "${DESK_CROP},$(fit_pad),$(zoompan ${CANVAS_W} ${CANVAS_H} 'iw/2-(iw/zoom/2)' 'ih/2-(ih/zoom/2)'),format=yuv420p" \
  -r 30 -an /tmp/demo_b3.mp4

# ── Join with cross-fades. Offsets are cumulative minus the 0.4s fade. ────
ffmpeg -v error -y \
  -i /tmp/demo_b1.mp4 -i /tmp/demo_b2.mp4 -i /tmp/demo_b3.mp4 \
  -filter_complex "\
    [0:v][1:v]xfade=transition=fade:duration=0.4:offset=2.2[v01]; \
    [v01][2:v]xfade=transition=fade:duration=0.4:offset=7.3,format=yuv420p[v]" \
  -map "[v]" -an -r 30 -c:v libx264 -pix_fmt yuv420p -crf 20 -preset slow \
  -movflags +faststart "$OUT/demo-highlight.mp4"

ffmpeg -v error -y -i "$OUT/demo-highlight.mp4" \
  -c:v libvpx-vp9 -b:v 0 -crf 34 -row-mt 1 -an "$OUT/demo-highlight.webm"

# Poster: the first frame (beat 1) so the reserved box is filled before play.
# This ffmpeg build has no libwebp encoder, so extract a PNG and let Python/PIL
# write the WebP (both are already dependencies of the asset pass).
ffmpeg -v error -y -i "$OUT/demo-highlight.mp4" -frames:v 1 /tmp/demo_hl_poster.png
python3 - <<'PY'
from PIL import Image
Image.open("/tmp/demo_hl_poster.png").save("src/assets/demo-highlight-poster.webp", quality=82)
PY

rm -f /tmp/demo_b1.mp4 /tmp/demo_b2.mp4 /tmp/demo_b3.mp4 /tmp/demo_hl_poster.png

echo "Generated:"
ls -la "$OUT"/demo-highlight* | awk '{printf "  %-32s %7.0f KB\n", $9, $5/1024}'
ffprobe -v error -show_entries format=duration -of default=nw=1:nk=1 "$OUT/demo-highlight.mp4" \
  | awk '{printf "  duration: %.1fs\n", $1}'
