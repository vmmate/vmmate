#!/bin/bash
# Seed corpora of ot_shape (corpus/ot_shape/) and usp (corpus/usp/); ot_shape takes the
# layout tables of the fonts fontconfig knows (Linux) or of /System/Library/Fonts (macOS).
set -eu
cd "$(dirname "$0")"
if command -v fc-list > /dev/null; then
  mapfile -t fonts < <(fc-list --format '%{file}\n' | grep -iE 'noto(sans|serif)(arabic|hebrew|devanagari|bengali|thai|syriac)|dejavusans\.|freeserif\.|lato-regular|caladea-regular' | sort -u)
else
  mapfile -t fonts < <(ls /System/Library/Fonts/*.tt[fc] /System/Library/Fonts/Supplemental/*.tt[fc] 2>/dev/null | head -40)
fi
python3 -I seeds.py corpus/ot_shape "${fonts[@]}"
python3 -I seeds_usp.py corpus/usp
