#!/usr/bin/env python3 -I
"""Test fonts for vmmate-text's exhaustion bounds, built with fontTools from an OFL font.

Default: a font whose GSUB needs ~266k lookup applications per 'a' (a contextual
lookup calling a lookup 64 times, three levels deep, over an identity substitution): finite in
Wine, past vmmate-text's per-call operation budget for a few 'a's (then past the grown retry
too, so the call declines to Wine).
  scripts/text-bomb-font.py BASE.ttf OUT.ttf

--cycle N: an Arabic font whose ccmp/isol/fina/init/medi features each hold N
lookups that never match ahead of one that always does (alef -> alef). Wine's
GSUB_apply_feature_all_lookups re-applies a feature while a lookup matches, recursing for ever
(stack overflow): never decline this to Wine. Every re-application costs N + 1 operations, so
the operation budget runs out before the 4096 re-application bound; vmmate-text must still
classify it as a step bound and serve the bounded result, in bounded time. BASE must map U+0627
and U+0628 (e.g. Noto Sans Arabic); shape a run of alefs (U+0627) as Arabic.
  scripts/text-bomb-font.py --cycle 300 NotoSansArabic.ttf OUT.ttf"""
import sys

from fontTools.feaLib.builder import addOpenTypeFeaturesFromString
from fontTools.ttLib import TTFont
from fontTools.ttLib.tables import otTables

REPS = 64


def bomb_fea(f):
    fea = ["languagesystem DFLT dflt;", "languagesystem latn dflt;", "lookup L4 { sub a by a; } L4;"]
    for lvl in (3, 2, 1):
        calls = " ".join(f"lookup L{lvl + 1}" for _ in range(REPS))
        fea.append(f"lookup L{lvl} {{ sub a' {calls}; }} L{lvl};")
    fea.append("feature ccmp { lookup L1; } ccmp;")
    return fea, "WX1F Bomb", "WX1FBomb"


def cycle_fea(f, n):
    cmap = f.getBestCmap()
    alef, beh = cmap[0x0627], cmap[0x0628]
    fea = ["languagesystem DFLT dflt;", "languagesystem arab dflt;"]
    # identical lookups: the builder keeps all N + 1 (asserted after the build)
    for i in range(n):
        fea.append(f"lookup M{i} {{ sub {beh} by {beh}; }} M{i};")
    fea.append(f"lookup C {{ sub {alef} by {alef}; }} C;")
    refs = " ".join(f"lookup M{i};" for i in range(n)) + " lookup C;"
    for feat in ("ccmp", "isol", "fina", "init", "medi"):
        fea.append(f"feature {feat} {{ {refs} }} {feat};")
    return fea, "WX1G Cycle", "WX1GCycle"


args = sys.argv[1:]
cycle = None
if args and args[0] == "--cycle":
    cycle = int(args[1])
    args = args[2:]
base, out = args
f = TTFont(base)
fea, family, ps = cycle_fea(f, cycle) if cycle is not None else bomb_fea(f)
for t in ("GSUB", "GPOS", "GDEF", "BASE", "JSTF", "MATH"):
    if t in f:
        del f[t]
addOpenTypeFeaturesFromString(f, "\n".join(fea))
# feaLib writes ContextSubst format 3, which Wine does not apply: make them ChainContextSubst
# format 3 with no backtrack or lookahead (Wine applies those)
for lk in f["GSUB"].table.LookupList.Lookup:
    if lk.LookupType != 5:
        continue
    subs = []
    for s in lk.SubTable:
        c = otTables.ChainContextSubst()
        c.Format = 3
        c.BacktrackGlyphCount, c.BacktrackCoverage = 0, []
        c.InputGlyphCount, c.InputCoverage = s.GlyphCount, s.Coverage
        c.LookAheadGlyphCount, c.LookAheadCoverage = 0, []
        c.SubstCount, c.SubstLookupRecord = s.SubstCount, s.SubstLookupRecord
        subs.append(c)
    lk.LookupType, lk.SubTable = 6, subs
if cycle is not None:
    lookups = len(f["GSUB"].table.LookupList.Lookup)
    assert lookups == cycle + 1, f"{lookups} lookups, want {cycle + 1}"
for rec in f["name"].names:
    if rec.nameID in (1, 4, 16):
        rec.string = family
    elif rec.nameID == 6:
        rec.string = ps
f.save(out)
print("wrote", out)
