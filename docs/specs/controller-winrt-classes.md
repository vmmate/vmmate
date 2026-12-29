# Behaviour specification: registering vmmate's runtime and COM classes in a Wine prefix

Specification, written on 12 Nov 2026 by an author who did not write the implementation.
This file describes behaviour only. The facts about
the engine come from our own black-box probe (`probes/rtprobe`, record below) and Microsoft's
documentation; the rest is our own design.

The part: `crates/vmmate/src/winclasses.rs`, which registers two classes of ours in a stopped
environment's `system.reg`: the runtime class `Windows.Media.SpeechSynthesis.SpeechSynthesizer` (served
by `vmmate_speech.dll`, switch `VMMATE_SPEECH`) and the COM class
`{D5120AA3-46BA-44C5-822D-CA8092C1FC72}` (served by `vmmate_inputpane.dll`, switch `VMMATE_INPUTPANE`).

## 1. The engine (observed)

- WRC-1. A fresh prefix registers the runtime class in both registry views: the key
  `HKLM\Software\Microsoft\WindowsRuntime\ActivatableClassId\Windows.Media.SpeechSynthesis.SpeechSynthesizer`
  (in `system.reg`: `[Software\\Microsoft\\WindowsRuntime\\ActivatableClassId\\...]`, and the same path
  under `Software\\Wow6432Node\\` for the 32-bit view) holds one value, `DllPath` (REG_SZ), naming
  `C:\windows\system32\windows.media.speech.dll` in both views. [OBS]
- WRC-2. `RoGetActivationFactory` for that class, in a 64-bit or a 32-bit process, reads the key of the
  process's own view, loads the DLL its `DllPath` names and calls that DLL's `DllGetActivationFactory`
  export; the call's result is what the DLL returns. `ActivationType` (1) and `Threading` (2) values
  beside `DllPath` change nothing. Without `DllPath` the call fails with 0x80040150 and loads nothing,
  whatever other values the key holds. [OBS]
- WRC-3. A prefix update (`wineboot -u`) writes the key again in both views: `DllPath` names Wine's DLL
  again, and every other value in the key is gone. [OBS]
- WRC-4. A fresh prefix has no key `HKLM\Software\Classes\CLSID\{D5120AA3-46BA-44C5-822D-CA8092C1FC72}` in
  either view. [OBS]
- WRC-5. A COM in-process server is registered by the key `HKLM\Software\Classes\CLSID\{clsid}\InprocServer32`:
  its default value is the DLL's path and its `ThreadingModel` value is one of `Apartment`, `Both`, `Free`
  and `Neutral`. [MS "InprocServer32"] In `system.reg` the 64-bit view's key is
  `[Software\\Classes\\CLSID\\{clsid}\\InprocServer32]`, and the 32-bit view's key is
  `[Software\\Classes\\Wow6432Node\\CLSID\\{clsid}\\InprocServer32]`: the engine writes it there when a
  32-bit process creates `HKLM\Software\Classes\CLSID\{clsid}\InprocServer32` through the API, and when
  64-bit `reg.exe` does with `/reg:32`. The key is visible in the 32-bit view only. This differs from WRC-1,
  whose 32-bit key lies under `Software\\Wow6432Node\\`. [OBS: probes/rtprobe, cases g1 to g3; Wine 9.0 and
  the reference engine]
- WRC-5a. A 32-bit key written into `system.reg` as text, with the engine stopped, is served to 32-bit COM
  (`CoGetClassObject` with `CLSCTX_INPROC_SERVER` loads its DLL) at either path,
  `Software\\Classes\\Wow6432Node\\CLSID\\...` or `Software\\Wow6432Node\\Classes\\CLSID\\...`, and is never
  served to 64-bit COM. When the engine next saves the registry, a key written at the second path is
  written back at the first path, and the second path no longer appears in the text. [OBS: cases t4, t5;
  Wine 9.0 and the reference engine]

## 2. What the controller does (our design)

- WRC-6. Views. The 64-bit view is served by the files in `system32`, the 32-bit view by those in
  `syswow64`. A view names our DLL only while that view's file is in place.
- WRC-7. Input pane, on: when the `InprocServer32` key of WRC-5 is missing or empty in a view, it gets
  exactly two values, the default value `C:\windows\system32\vmmate_inputpane.dll` and `ThreadingModel`
  `Both`. The controller reads and writes each view only at WRC-5's text path for that view (for the
  32-bit view `Software\\Classes\\Wow6432Node\\CLSID\\{clsid}`, never `Software\\Wow6432Node\\Classes`, which
  the engine does not keep; WRC-5a). The class is somebody else's and is left alone (state `foreign`) when
  the `{clsid}` key holds anything besides that `InprocServer32` key, or the `InprocServer32` key holds
  anything besides our two values: a value of the `{clsid}` key, a `LocalServer32`, `InprocHandler32`,
  `TreatAs` or any other subkey, a different DLL path or `ThreadingModel`, or a subkey of
  `InprocServer32`. A `{clsid}` key for the 32-bit view at `Software\\Wow6432Node\\Classes\\CLSID` in the
  text also makes that view `foreign`. A foreign `LocalServer32` counts because a client that allows more
  than one server context (`CLSCTX_SERVER`, `CLSCTX_ALL`) is given the in-process server first: the
  contexts are tried in the order in which `CLSCTX` lists them, in-process before local [MS "CLSCTX
  enumeration"], and in-process activation reads only `InprocServer32` [MS "InprocServer32"]. Adding ours
  would take that class from its local server for every such client. Off: our key is removed, and so is
  the `{clsid}` key above it when nothing else is in or under it.
- WRC-8. Speech, on: if `DllPath` names Wine's DLL (any path ending in `\windows.media.speech.dll`, any
  case) or is missing, the current `DllPath` line, if any, is kept as the value `VmmateWineDllPath` with the
  same data, and `DllPath` becomes `C:\windows\system32\vmmate_speech.dll`. A `DllPath` naming any other DLL
  is somebody else's and is left alone (`foreign`). Off, while `DllPath` is ours: `DllPath` gets back the
  data kept in `VmmateWineDllPath` (or is removed when nothing was kept), `VmmateWineDllPath` is removed,
  and the key is removed if it is then empty. Off, when somebody else replaced ours meanwhile: only
  `VmmateWineDllPath` is removed.
- WRC-9. Order. Switching off writes the registry back before our files are removed; switching on writes
  the registry after the files are in place, per view, so that no registration ever names a missing DLL.
  `system.reg` is written only when its text changes.
- WRC-10. After a prefix update (WRC-3) the class is Wine's again in the registry while the environment's
  record still says ours; the next environment reset applies WRC-8 again. Nothing else detects it.
- WRC-11. Report per module: for each view the state `ours`, `wine` (Wine's, or nobody's) or `foreign`;
  the module is reported enabled only when the 64-bit view is `ours`, with the reason when it is not (the
  class is somebody else's, or only the 32-bit file is in place).
- WRC-T. Tests: WRC-T1, WRC-7 on a text without the key, with our key, and with a foreign value or subkey;
  WRC-T2, WRC-8 on and off from Wine's registration, from no registration, and with a foreign `DllPath`;
  WRC-T3, off after somebody else replaced ours; WRC-T4, both views independently (WRC-6); WRC-T5, on then
  off gives back the original text of the key exactly; WRC-T6, the 32-bit view written and removed at
  `Software\\Classes\\Wow6432Node\\CLSID` only, with a foreign key there making that view `foreign` and the
  64-bit view unaffected, and a `{clsid}` key at `Software\\Wow6432Node\\Classes\\CLSID` making the 32-bit
  view `foreign`; WRC-T7, WRC-7 on a `{clsid}` key that holds only a foreign `LocalServer32` (state
  `foreign`, text unchanged), and on one that holds only a value of the `{clsid}` key (`foreign`).

## Probe record

`docs/specs/probes/rtprobe/run.sh <wine> <wineserver>` builds a 64-bit and a 32-bit probe program and DLL
(`rtprobe.c`, `rtprobedll.c`: the DLL's `DllGetActivationFactory` leaves a marker file and refuses the
class), boots a throwaway prefix, and in each view: activates the class as installed, with `DllPath` naming
the probe DLL, with `ActivationType` 1 and `Threading` 2 added, without `DllPath`, and with `DllPath` again;
then runs `wineboot -u` and looks again. Since rtprobe 3 it then registers COM classes: g1 through the
API from the 32-bit probe program, g2 and g3 with 64-bit `reg.exe` and `/reg:32` or `/reg:64`, and prints
the `system.reg` key lines that name each class; it stops the engine, writes t4 and t5 into `system.reg`
as text at the two candidate 32-bit paths, asks COM for each from a 32-bit and a 64-bit process (the probe
DLL's `DllGetClassObject` leaves the marker and refuses), and prints the key lines after the next save.

Run 1 (12 Nov 2026, this machine, `wine-9.0 (Ubuntu 9.0~repack-4build3)`), both views alike:

    fresh: DllPath REG_SZ C:\windows\system32\windows.media.speech.dll (64 and 32)
    inputpane CLSID key: not present (64 and 32)
    as installed:           hr=00000000 dll_called=0
    DllPath = probe DLL:    hr=80040111 dll_called=1
    + ActivationType, Threading: hr=80040111 dll_called=1
    no DllPath:             hr=80040150 dll_called=0
    DllPath again:          hr=80040111 dll_called=1
    after wineboot -u: DllPath = Wine's DLL, the added value gone; hr=00000000 dll_called=0

Run 2 (12 Nov 2026, rtprobe 3, the same engine): the cases of run 1 alike, then

    g1 (32-bit process, API):  [Software\\Classes\\Wow6432Node\\CLSID\\{...01}\\InprocServer32]
    g2 (reg.exe /reg:32):      [Software\\Classes\\Wow6432Node\\CLSID\\{...02}\\InprocServer32]
    g3 (reg.exe /reg:64):      [Software\\Classes\\CLSID\\{...03}\\InprocServer32]
    g1 through the API: 32-bit view present, 64-bit view absent
    t4, text at Software\\Wow6432Node\\Classes\\CLSID:
      32-bit hr=80040111 dll_called=1; 64-bit hr=80040154 dll_called=0
    t5, text at Software\\Classes\\Wow6432Node\\CLSID:
      32-bit hr=80040111 dll_called=1; 64-bit hr=80040154 dll_called=0
    after the save: t4 and t5 both at [Software\\Classes\\Wow6432Node\\CLSID\\{...}\\InprocServer32]

**R-WRC-ENGINE.** The Mac operator runs the same script with the reference engine's `wine` and
`wineserver` (`scripts/nocrash.sh` first; it needs the two mingw compilers, or the four binaries built here).
The lines to compare for WRC-5 and WRC-5a are those from `g1-32bit-api` to the end: `g1-text`, `g2-text`,
`g3-text`, `g1-api64`, `g1-api32`, the four `t4`/`t5` `coget` lines and `t4-text-after`, `t5-text-after`.

Run 3 (12 Nov 2026, R-WRC-ENGINE, by the Mac operator): rtprobe 3 from 238647cb, built with the
Mac's mingw (GCC 16.2.0), on the reference engine ref1 r47 (`wine-11.0`, vmmate-engine.json
db0dff5d1fe8), through `scripts/nocrash.sh`, in a throwaway prefix. All 44 lines match run 2 except the
version header and one `#time=` value, so WRC-1 to WRC-5a are [OBS] on the reference engine as well.
