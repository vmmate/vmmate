# Recipes and the compatibility database

These are open data under CC0-1.0 (licenses/vmmate/CC0-1.0.txt), since 23 December 2026.
That replaces the decision of 11 November 2026 to keep them closed. You may use, change and share
them, in any product, without asking and without crediting us.

One part is not ours to dedicate. The anti-cheat statuses come from AreWeAntiCheatYet under the MIT
licence. Keep that notice with them: licenses/areweanticheatyet/LICENSE.

## The files

| Path | What it is |
|---|---|
| crates/vmmate-compatdb/data/compatdb.json | the built-in database (titles, anti-cheat status, profiles) |
| crates/vmmate-compatdb/data/known-issues.json | known issues per title |
| crates/vmmate-compatdb/data/installer-corpus.json | installer facts per title |
| apps/compat/*.json, apps/compat/profiles/*.json | per-app profiles folded into the database |
| docs/compat/awacy/games-min.json | the AreWeAntiCheatYet extract the database is built from (MIT) |

Recipes we publish are CC0 too. This repository ships none today.

The formats and the programs that read them are our own code, under GPL-3.0-or-later: the recipe format
(docs/agents/recipe-v1.md, crates/vmmate/src/recipe.rs) and the database format
(crates/vmmate-compatdb, scripts/build-compatdb.py).

## Signing

The database and recipes that VMMate delivers are signed (scripts/compatdb-sign.sh), and the app
refuses a changed file (crates/vmmate-update/src/compatdb.rs). Signing protects users from a tampered
download. It does not limit what you may do with the data.

## Adding data from elsewhere

Check the licence first. CC0 data (such as Highball's) can come in. ProtonDB is under ODbL (share-alike)
and AppleGamingWiki under a non-commercial licence, so neither can.
