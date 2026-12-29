# Build A records of ffprobe 1 and resprobe 1

Build A: main 42ba59c7b's d3d9, d3d8 and ddraw DLLs on ref1 r47 (`--d3d vmmate`), run by the Mac operator
on 12 Nov 2026 in throwaway environments, with defaults and with `VMMATE_D3D9_CAPS=1` (`-caps`).
Only the 32-bit (WoW64) records are kept: their system DLLs are build A's (`A-*-dlls.txt`), while the 64-bit
prefix held other x86-64 files. The 64-bit records were identical to these line for line. ffprobe 1's part B
drew nothing on build A (it drew from vertex buffers); ffprobe 2 draws from pointers and needs a new record.

# Windows records of resprobe 1

`WIN-resprobe-<runner>-<arch>.txt`: the Windows oracle's run 43207152186 (probes-run6), resprobe 1 at
commit adcc80fa, x86-64 and x86 on Windows Server 2025 build 26100.33674 (x64 runner) and Windows 11 build
26200.9725 (Arm64 runner). Saved with carriage
returns removed; the sha256 of the files as received (`<runner>/<arch>/probes/resprobe.txt`):
fab4f25a…e2 (x64/x86_64), 2ca226e3…ce (x64/i686), a0743114…cb (arm64/x86_64), 788a8dbf…e8 (arm64/i686). The
header's "answered-by WIN" predates the oracle review: resprobe's device is WARP on these runners, so the
default-pool and format answers are WARP's (d3d9-tables.md section L, "Who answers").

# ffprobe 2 on build A, and ffprobe 3 on Windows

`A-ffprobe2-32.txt` and `A-ffprobe2-32-caps.txt` (870 lines each, source sha256 18734b9e…, the A6 version): the
Mac operator's run of ffprobe 2 on build A, 12 Nov 2026, as before 32-bit only; DLL identities in
`A-ffprobe2-dlls.txt`. sha256 as received: 537a0a9e…b6 and e35bd1e9…d6.
`WIN-ffprobe3-x64-<arch>.txt`: ffprobe 3 (commit 31a8fcd4) in the oracle's run 43214490985 on the x64 runner
(Windows Server 2025 build 26100.33674), carriage returns removed; labelled WARP. sha256 as received
(`probes-run7/win/x64/<arch>/probes/ffprobe.txt`): 68183b33…4c (x86_64) and 31771508…d7 (i686). The Arm64
runner's records are left out: they agree where they finished, and three cases timed out under emulation.

# Windows records of ffprobe 4, resprobe 3, d7probe, capsprobe and caps8probe

`WIN-<probe>-<runner>-<arch>.txt`: the Windows oracle's run 43265482832 (probes-run9), 13 Nov 2026, with
the probes at commit 0a07dffa, x86-64 and x86 on Windows Server
2025 build 26100.33674 (x64 runner) and Windows 11 build 26200.9725 (Arm64 runner). Saved with carriage
returns removed. Labels: ffprobe4, capsprobe and caps8probe
WARP; resprobe3 and d7probe WIN+WARP. The completeness word below is the runner's header line; the sha256 of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 601884f8…b0 (complete); x64/i686 89a8cfb4…ed (complete); arm64/x86_64 c8948b87…68 (complete); arm64/i686 105ee43a…e4 (complete).
- resprobe3: x64/x86_64 7ce1eed7…cd (complete); x64/i686 aac1a41d…60 (complete); arm64/x86_64 90ac3c9b…60 (complete); arm64/i686 aed54245…32 (complete).
- d7probe: x64/x86_64 b3687128…8b (complete); x64/i686 08a29506…68 (complete); arm64/x86_64 647a0e51…a2 (complete); arm64/i686 c3692802…c8 (complete).
- capsprobe: x64/x86_64 9ed5cf58…e5 (complete); x64/i686 6b14c37f…e9 (complete); arm64/x86_64 73d872ef…44 (complete); arm64/i686 08ea4337…d4 (complete).
- caps8probe: x64/x86_64 c27c736a…81 (INCOMPLETE); x64/i686 fa08ed25…f7 (complete); arm64/x86_64 0591b41a…e7 (INCOMPLETE); arm64/i686 cf4dbcba…50 (complete).

# Windows records of ffprobe 4 (cdcdaa7d) and caps8probe on x86, run 11

`WIN-<probe>-r11-<runner>-<arch>.txt`: the Windows oracle's run 43286699204 (probes-run11), with the probes at
commit cdcdaa7d, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 901e80bd…8c (complete); x64/i686 e69f58b1…ac (complete); arm64/x86_64 31640a1d…a3 (complete); arm64/i686 14a6a992…81 (complete).
- caps8probe: x64/x86_64 not run (the manifest runs it on the other architecture only; no file); x64/i686 41787d57…2d (complete); arm64/x86_64 not run (the manifest runs it on the other architecture only; no file); arm64/i686 ec5e613a…14 (complete).

# Windows records of ffprobe 4 (b2b89eae), run 12

`WIN-<probe>-r12-<runner>-<arch>.txt`: the Windows oracle's run 43300402222 (probes-run12/12b), with the probes at
commit b2b89eae, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 c76c1374…87 (complete); x64/i686 9cfe7792…28 (complete); arm64/x86_64 5e05c8f4…76 (complete); arm64/i686 099a599e…82 (complete).

# Windows records of ffprobe 4, declprobe, zbprobe8 and d7probe (63f9f130), run 14

`WIN-<probe>-r14-<runner>-<arch>.txt`: the Windows oracle's run 43310492888 (probes-run14), with the probes at
commit 63f9f130, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 93105d92…73 (complete); x64/i686 86ac338f…41 (complete); arm64/x86_64 a80af2d8…b1 (complete); arm64/i686 ffbb7b47…d5 (complete).
- declprobe: x64/x86_64 3bf0e784…fb (complete); x64/i686 0ef91738…ac (complete); arm64/x86_64 e3b60123…ad (complete); arm64/i686 3c0e91fb…bb (complete).
- zbprobe8: x64/x86_64 not run (left out here by runner= or only= in the manifest; no file); x64/i686 45468f08…1d (complete); arm64/x86_64 not run (left out here by runner= or only= in the manifest; no file); arm64/i686 316a878b…7f (complete).
- d7probe: x64/x86_64 not run (left out here by runner= or only= in the manifest; no file); x64/i686 a109cc10…83 (complete); arm64/x86_64 not run (left out here by runner= or only= in the manifest; no file); arm64/i686 a9863616…6e (complete).

# Windows records of ffprobe 4 and declprobe (dde88100), run 15

`WIN-<probe>-r15-<runner>-<arch>.txt`: the Windows oracle's run 43317390128 (probes-run15), with the probes at
commit dde88100, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 74fce23f…17 (complete); x64/i686 9a1aa3dd…9c (complete); arm64/x86_64 b3ee8e59…d6 (complete); arm64/i686 1ecb5c42…67 (complete).
- declprobe: x64/x86_64 85727659…ad (complete); x64/i686 a11138a4…09 (complete); arm64/x86_64 bc24ee0f…81 (complete); arm64/i686 da9425b7…6c (complete).

# Windows records of ffprobe 4 (87fc9beff), run 16

`WIN-<probe>-r16-<runner>-<arch>.txt`: the Windows oracle's run 43335208628 (probes-run16), with the probes at
commit 87fc9beff, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 42386f1b…cd (complete); x64/i686 e35ddf8a…44 (complete); arm64/x86_64 a9c58207…f9 (complete); arm64/i686 c2c0b626…8d (complete).

# Windows records of ffprobe 4, declprobe and d7probe (d8ec1405), run 18

`WIN-<probe>-r18-<runner>-<arch>.txt`: the Windows oracle's run 43345953811 (probes-run18), with the probes at
commit d8ec1405, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 b2f2202d…7d (complete); x64/i686 21809232…fa (complete); arm64/x86_64 d8f4a75c…23 (complete); arm64/i686 b9b7c9b5…4c (complete).
- declprobe: x64/x86_64 01c5a091…0f (complete); x64/i686 9d088eda…47 (complete); arm64/x86_64 e7223432…24 (complete); arm64/i686 09a45d7b…fb (complete).
- d7probe: x64/x86_64 not run (left out here by runner= or only= in the manifest; no file); x64/i686 c733335f…8d (complete); arm64/x86_64 not run (left out here by runner= or only= in the manifest; no file); arm64/i686 not run (left out here by runner= or only= in the manifest; no file).

# Windows records of d8lifeprobe (6a72ce1b), run 19

`WIN-<probe>-r19-<runner>-<arch>.txt`: the Windows oracle's run 43355707536 (probes-run19), with the probes at
commit 6a72ce1b, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- d8lifeprobe: x64/x86_64 not run (left out here by runner= or only= in the manifest; no file); x64/i686 6ff29f86…1c (complete); arm64/x86_64 not run (left out here by runner= or only= in the manifest; no file); arm64/i686 4ab2e2c2…1c (complete).

# Windows records of ffprobe 4 and declprobe round 5 (7fc29b0e), run 21a

`WIN-<probe>-r21a-<runner>-<arch>.txt`: the Windows oracle's run 43378575736 (probes-run21/21a), with the probes at
commit 7fc29b0e, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 ca9bc7d2…4b (complete); x64/i686 0a18bfd3…91 (complete); arm64/x86_64 d7b26cf0…0d (complete); arm64/i686 41113460…e5 (complete).
- declprobe: x64/x86_64 b4ae75c2…cf (complete); x64/i686 1e4b5f64…d8 (complete); arm64/x86_64 a9d6fefb…4f (INCOMPLETE); arm64/i686 999a661b…2f (complete).

# Windows records of d8lifeprobe with step 11 (7fc29b0e), run 21b

`WIN-<probe>-r21b-<runner>-<arch>.txt`: the Windows oracle's run 43379436954 (probes-run21/21b), with the probes at
commit 7fc29b0e, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- d8lifeprobe: x64/x86_64 not run (left out here by runner= or only= in the manifest; no file); x64/i686 e488c1bd…ad (complete); arm64/x86_64 not run (left out here by runner= or only= in the manifest; no file); arm64/i686 8d87c628…52 (complete).

# Windows records of declprobe round 5 on Arm64 at 180 s (7fc29b0e), run 22

`WIN-<probe>-r22-<runner>-<arch>.txt`: the Windows oracle's run 43386133358 (probes-run22), with the probes at
commit 7fc29b0e, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- declprobe: x64/x86_64 not run (left out here by runner= or only= in the manifest; no file); x64/i686 not run (left out here by runner= or only= in the manifest; no file); arm64/x86_64 fee1378a…fe (complete); arm64/i686 3683f066…28 (complete).

# Windows records of ffprobe 4 with D3DCompile cases and declprobe round 6 (8bdc2876), run 23a

`WIN-<probe>-r23a-<runner>-<arch>.txt`: the Windows oracle's run 43392361532 (probes-run23/23a), with the probes at
commit 8bdc2876, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- ffprobe4: x64/x86_64 cff91001…04 (complete); x64/i686 375c9da7…55 (complete); arm64/x86_64 4c49676f…28 (complete); arm64/i686 9c3579fe…4c (complete).
- declprobe: x64/x86_64 not run (left out here by runner= or only= in the manifest; no file); x64/i686 not run (left out here by runner= or only= in the manifest; no file); arm64/x86_64 42190514…6b (complete); arm64/i686 8b77afa4…6b (complete).

# Windows records of declprobe round 6 on x64 (8bdc2876), run 23b

`WIN-<probe>-r23b-<runner>-<arch>.txt`: the Windows oracle's run 43393925806 (probes-run23/23b), with the probes at
commit 8bdc2876, on Windows Server 2025 build 26100.33674 (x64 runner)
and Windows 11 build 26200.9725 (Arm64 runner). Saved with
carriage returns removed. The word after each hash is the runner's completeness header line; the sha256 is of the
files as received (`<runner>/<arch>/probes/<probe>.txt`):
- declprobe: x64/x86_64 00673d41…0c (complete); x64/i686 734ecc2b…ad (complete); arm64/x86_64 not run (left out here by runner= or only= in the manifest; no file); arm64/i686 not run (left out here by runner= or only= in the manifest; no file).
