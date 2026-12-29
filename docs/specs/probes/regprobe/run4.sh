#!/usr/bin/env bash
# REG-17 continuation probe (LIC4-SPEC): does a backslash after a string's closing quote, or
# after dword data, continue the line? Run init.sh first, with the reference engine's wine and wineserver
# first on PATH.
set -u
W=${REGPROBE_DIR:-$HOME/regprobe}
export WINEPREFIX=$W/pfx WINEDEBUG=-all DISPLAY=
timeout 60 wineserver -w
python3 -I "$(dirname "$0")"/append4.py $WINEPREFIX/user.reg
rm -f $W/out4.reg
timeout 120 wine reg export 'HKCU\Software\LicProbe4' 'Z:'$(echo $W | sed 's#/#\\#g')'\out4.reg' /y >$W/export4.log 2>&1; echo "export exit $?"
timeout 60 wineserver -k; sleep 2
iconv -f UTF-16LE -t UTF-8 $W/out4.reg | tr -d '\r' > $W/out4.txt; cat -vet $W/out4.txt
wine --version > $W/wine-version.txt
