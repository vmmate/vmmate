#!/usr/bin/env bash
# Black-box probe of how wineserver loads registry text files (LIC4-SPEC).
set -u
W=${REGPROBE_DIR:-$HOME/regprobe}
export WINEPREFIX=$W/pfx WINEDEBUG=-all DISPLAY=
mkdir -p $W
if [ ! -f $WINEPREFIX/user.reg ]; then timeout 300 wineboot -i >/dev/null 2>&1; fi
timeout 60 wineserver -w
echo "prefix ready: $(head -1 $WINEPREFIX/user.reg)"
