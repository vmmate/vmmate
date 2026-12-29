set -u
W=${REGPROBE_DIR:-$HOME/regprobe}
export WINEPREFIX=$W/pfx WINEDEBUG=-all DISPLAY=
timeout 60 wineserver -w
python3 -I "$(dirname "$0")"/append2.py $WINEPREFIX/user.reg
cp $WINEPREFIX/user.reg $W/user.reg.probe2
rm -f $W/out2.reg
timeout 120 wine reg export 'HKCU\Software\LicProbe2' 'Z:'$(echo $W | sed 's#/#\\#g')'\out2.reg' /y >$W/export2.log 2>&1; echo "export exit $?"
timeout 60 wineserver -k; sleep 2
iconv -f UTF-16LE -t UTF-8 $W/out2.reg | tr -d '\r' > $W/out2.txt; cat -A $W/out2.txt
echo ===== saved
awk '/LicProbe2/{p=1} /Microsoft/{p=0} p' $WINEPREFIX/user.reg | cat -A
