#!/bin/sh
# Wine oracle for vmmate-text's itemizer/BiDi/line breaking.
#
# Composes Wine's own code (usp10.c get_char_script/_ItemizeInternal/ScriptIsComplex/ScriptLayout,
# bidi.c, breaking.c and the generated direction/bracket/mirror/linebreak tables; read-only from
# WINE_SRC) with shim.h into one C file under $OUT and builds a native host binary that answers
# the case lines gen_cases.py writes. Nothing here runs Wine or touches the Wine tree.
#
#   OUT=/tmp/vmmate-text-oracle sh build.sh
#   python3 -I gen_cases.py "$WINE_SRC" 0 400 > $OUT/cases0.txt     # the committed set (seed 0)
#   $OUT/oracle < $OUT/cases0.txt > $OUT/out0.txt
#   python3 -I join.py $OUT/cases0.txt $OUT/out0.txt ../wine_oracle.txt
#   # bigger runs (not committed): seed 1, 100000 cases, or seed 2 with long strings (4th arg 700)
#   VMMATE_TEXT_ORACLE=$OUT/big.txt cargo test --release -p vmmate-text oracle_file -- --ignored
set -e
W=${WINE_SRC:-$HOME/.vmmate/wine-ref/cx/sources/wine}
U=$W/dlls/gdi32/uniscribe
H=$(cd "$(dirname "$0")" && pwd)
O=${OUT:-/tmp/vmmate-text-oracle}
mkdir -p "$O"
{
  echo '#include "shim.h"'
  echo '#include "wine/list.h"'
  sed -n '30,127p' $U/usp10_internal.h
  echo 'typedef struct _scriptData { SCRIPT_ANALYSIS a; SCRIPT_PROPERTIES props; OPENTYPE_TAG scriptTag; WCHAR fallbackFont[LF_FACESIZE]; } scriptData;'
  echo 'BOOL BIDI_DetermineLevels(const WCHAR *string, unsigned int count, const SCRIPT_STATE *s, const SCRIPT_CONTROL *c, WORD *levels, WORD *overrides);'
  echo 'BOOL BIDI_GetStrengths(const WCHAR *string, unsigned int count, const SCRIPT_CONTROL *c, WORD *strength);'
  echo 'INT BIDI_ReorderV2lLevel(int level, int *pIndices, const BYTE* plevel, int cch, BOOL fReverse);'
  echo 'INT BIDI_ReorderL2vLevel(int level, int *pIndices, const BYTE* plevel, int cch, BOOL fReverse);'
  echo 'void BREAK_line(const WCHAR *chars, int count, const SCRIPT_ANALYSIS *sa, SCRIPT_LOGATTR *la);'
  for t in direction bracket mirror linebreak; do grep -v '^#include' $U/$t.c; done
  # line ranges of the ref10 (e5d2d18) sources: script_ranges + scriptInformation, mirror_char ..
  # get_char_script, is_indic .. _ItemizeInternal, ScriptIsComplex, ScriptLayout
  sed -n '46,549p' $U/usp10.c
  sed -n '853,940p' $U/usp10.c
  sed -n '1219,1718p' $U/usp10.c
  sed -n '2983,3004p' $U/usp10.c
  sed -n '3663,3700p' $U/usp10.c
  awk 'NR>=61' $U/bidi.c
  awk 'NR>=38' $U/breaking.c
  echo 'HRESULT oracle_itemize(const WCHAR *s, int n, int max, const SCRIPT_CONTROL *c, const SCRIPT_STATE *st, SCRIPT_ITEM *it, OPENTYPE_TAG *tags, int *ni) { return _ItemizeInternal(s, n, max, c, st, it, tags, ni); }'
} > "$O/wine_part.c"
cc -O1 -w -fshort-wchar -I"$W/include" -I"$H" -o "$O/oracle" "$O/wine_part.c" "$H/main.c"
echo "built $O/oracle"
