set -u
W=${REGPROBE_DIR:-$HOME/regprobe}
export WINEPREFIX=$W/pfx WINEDEBUG=-all DISPLAY=
timeout 60 wineserver -w
cp $WINEPREFIX/user.reg $W/user.reg.orig
python3 -I "$(dirname "$0")"/append.py $WINEPREFIX/user.reg
cp $WINEPREFIX/user.reg $W/user.reg.probe
rm -f $W/out.reg
timeout 120 wine reg export 'HKCU\Software\LicProbe' 'Z:'$(echo $W | sed 's#/#\\#g')'\out.reg' /y >$W/export.log 2>&1; echo "export exit $?"
timeout 120 wine reg query 'HKCU\Software\LicProbe' /s > $W/query.txt 2>&1; echo "query exit $?"
timeout 60 wineserver -k; sleep 2
iconv -f UTF-16LE -t UTF-8 $W/out.reg 2>/dev/null | tr -d '\r' > $W/out.txt
cat $W/out.txt | head -80
echo ===== saved by wineserver
awk '/LicProbe/{p=1} p' $WINEPREFIX/user.reg | head -80 | cat -A | cut -c1-140
