# Uninstalling VMMate

Release checklist R8 (docs/designs/release-v1.md). Words the app shows are quoted between guillemets, `«…»`, and
`scripts/docs-copy-check.py` checks them against `crates/vmmate-statusbar/src/copy.rs` (checked against the
current Remove-data copy 2026-11-06, ST1).

## 1. Remove VMMate's data (in the app)

VMMate menu › «Settings…» › «Advanced» › «VMMate data» › **«Remove…»** (it asks first, in «Remove all VMMate data?» with «Remove»
and Cancel, and refuses while a change or an install is running). It stops the open Windows apps, then removes:

- the data folder (`~/.vmmate`, or `VMMATE_HOME`): the Windows engine, every Windows app and
  everything saved in it, run records, logs, crash reports, environment snapshots (`snapshots/`), saved diagnostics
  (`diagnostics/`) and the updater's state (`update/`); a `~/.vmmate` link left by
  `vmmate migrate-home` goes with it;
- the apps' launchers in `~/Applications/VMMate` (or `~/Applications/vmmate` on earlier installs; only bundles VMMate made; the folder when
  empty);
- the `# added by vmmate` PATH line in `~/.zprofile` («Use VMMate in Terminal»);
- the `vmmate` command links in `~/.local/bin` and `/usr/local/bin`, only when they are links
  into `vmmate.app` (a file or a link to anything else is left alone);
- the login item («Open at login», SMAppService);
- VMMate's settings (the `com.oleg.vmmate` defaults domain).

Nothing outside these is touched: your own files, shared folders and the files you opened in
Windows apps stay where they are.

Then VMMate quits (it does not set itself up again, which would recreate the data). Environment
snapshots (`snapshots/`) go with the data folder.

## 2. Remove the app

Quit VMMate (menu › «Quit VMMate»), then drag `vmmate.app` from Applications to the Trash.

If VMMate is opened again before that, it sets itself up again (a new data folder and
settings). After quitting, `defaults delete com.oleg.vmmate` removes any settings that run
wrote.
