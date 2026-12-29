set -u
W=${REGPROBE_DIR:-$HOME/regprobe}
export WINEPREFIX=$W/pfx WINEDEBUG=-all DISPLAY=
timeout 60 wineserver -w
python3 -I "$(dirname "$0")"/append3.py $WINEPREFIX/user.reg
rm -f $W/out3.reg
timeout 120 wine reg export 'HKCU\Software\LicProbe3' 'Z:'$(echo $W | sed 's#/#\\#g')'\out3.reg' /y >$W/export3.log 2>&1; echo "export exit $?"
timeout 60 wineserver -k; sleep 2
iconv -f UTF-16LE -t UTF-8 $W/out3.reg | tr -d '\r' > $W/out3.txt; cat -A $W/out3.txt
wine --version > $W/wine-version.txt; sha256sum /usr/bin/wineserver /usr/lib/wine/wineserver64 2>/dev/null | tee $W/wineserver.sha256
