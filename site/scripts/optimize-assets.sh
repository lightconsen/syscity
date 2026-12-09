#!/usr/bin/env bash
#
# Regenerate the landing page's media in modern formats.
#
# The originals were a 195 KB GIF (the demo animation) and four 82–222 KB PNGs
# (phone screenshots) — 87% of the page's weight. This converts them to
# WebP/AVIF and MP4/WebM once, into `src/assets/` so Vite fingerprints them
# (fingerprinted names are what make the immutable cache headers in
# `public/_headers` safe).
#
# Run after replacing any source asset in `public/assets/`:
#   ./scripts/optimize-assets.sh
#
# Requires ffmpeg, cwebp, avifenc.
#
# Resolution is deliberately NOT reduced: the screenshots render at ~258×560
# CSS px, so a 480 px-wide source is the 2x asset a retina display wants.
# Only the format changes.
set -euo pipefail

cd "$(dirname "$0")/.."
SRC=public/assets
OUT=src/assets
mkdir -p "$OUT"

# ── Logo: 192×172 PNG used at 20–80 px ─────────────────────────────────────
# One WebP is enough; it lands under 5 KB.
cwebp -quiet -q 88 -m 6 -alpha_q 100 "$SRC/../syscity.png" -o "$OUT/syscity.webp"

# ── Demo clip ───────────────────────────────────────────────────────────────
# NOT generated here. The landing page's demo is a three-beat highlight cut by
# `make-demo-highlight.sh` from the authored three-panel composite
# (`src/assets/demo-desktop.mp4`, the app + the Linux desktop it drove, with
# captions burned in). Re-run that script — not this one — to rebuild the
# highlight after changing the composite. The phone screenshots this script
# used to emit are gone: the landing page no longer shows them.

echo "Generated:"
ls -la "$OUT" | awk 'NF>3 && $9 !~ /^\.\.?$/ {printf "  %-32s %7.0f KB\n", $9, $5/1024}'
