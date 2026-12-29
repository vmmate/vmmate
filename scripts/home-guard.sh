# Sourced by every script that keeps files under ~/.vmmate (the Python side is scripts/homeguard.py,
# the controller's is vmmate-brand's `unlinked_home`; keep the three in step).
# It stops, before anything is created, when this account keeps its development data in another
# folder and ~/.vmmate does not lead there: a script would otherwise start a second, empty home and
# split the data. A Mac without such data is not affected.
vmmate_home_guard() {
  local h=$HOME/.vmmate d
  if [ -L "$h" ] && [ ! -d "$h" ]; then
    echo "stop: ~/.vmmate is a link to $(readlink "$h"), which is not there. Nothing was created." >&2
    return 78
  fi
  for d in "$HOME"/.[!.]*; do
    [ -d "$d/bases" ] && [ -d "$d/engines/wine-arm64x-wow-ref1" ] || continue
    [ "$d" -ef "$h" ] && continue
    echo "stop: this account's VMMate development data is in $d, and ~/.vmmate does not lead there. Nothing was created." >&2
    if [ -e "$h" ]; then echo "~/.vmmate is a separate folder: look at it by hand before you replace it." >&2
    else echo "Make both names one folder first: ln -s $(basename "$d") ~/.vmmate" >&2; fi
    return 78
  done
}
vmmate_home_guard || exit 78
