# AreWeAntiCheatYet snapshot (anti-cheat labels for "Will it run?")

`games-min.json` is a reduced copy of AreWeAntiCheatYet's `games.json`
(https://github.com/AreWeAntiCheatYet/AreWeAntiCheatYet, https://areweanticheatyet.com), MIT licence,
Copyright (c) 2021 Starz0r, Curve; the licence text is in `licenses/areweanticheatyet/LICENSE`.
Fetched 2026-11-03 (upstream games.json sha256 0efecbb16b75f1c447039292d13099d07616b2e14ac3c9a3a987cffd2dbdf70f);
kept fields: name, slug, status, anticheats, Steam store id, native, dateChanged. Thanks to its
maintainers and contributors.

`scripts/build-compatdb.py` turns it into the compat DB's `anti_cheat_titles` (data only): a title
whose status is Denied, Broken or Supported (the publisher enabled Linux/Proton only: its Linux
module cannot load on a Mac) with an anti-cheat other than VAC is labelled "Blocked by anti-cheat";
Running/Planned/unknown titles stay "Unknown" (untested). A label only: vmmate never bypasses or
hides from an anti-cheat. Refresh: download games.json again, rerun the reduction (fields above),
update the date and sha256 here.
