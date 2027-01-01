# Runtime switches

Runtime switches are environment variables that enable or disable features and
tuning paths in the controller, runtime libraries, and x86 translator. Unless a
table below says otherwise, switches are on by default.

To turn a default-on switch off for testing or bisecting, set it to `0`
(for example, `SWITCH=0`) in the environment or per-app settings. The tables
below are checked by automated tests.

## READY: on by default

| switch | before | after | kill switch | read at | evidence |
|---|---|---|---|---|---|
| VMMATE_VK_LAYER | (new) | on | =0 (profile `vk_features` and `VMMATE_VK_DRIVER=kosmickrisp` still route; per-program `vk_layer:off` or `VMMATE_VK_FEATURES=0` / `off` gives plain MoltenVK) | crates/vmmate/src/runtime.rs (apply_vk_features_under, via vmmate_switches::VK_LAYER) | docs/designs/gl43-plan.md §5.1a: route every native arm64 Vulkan launch through libvmmate_vkdrv.dylib by default in fixes-only mode (no `VMMATE_VK_FEATURES`; silent no-op if the dylib is missing or the engine is not native arm64) so MoltenVK workarounds apply to all Vulkan titles |
| VMMATE_VK_ELECTED_WRITES | (new) | on (MoltenVK only) | =0 (or `off`) | crates/vmmate-vkdrv/src/profile.rs (from_env), lib.rs (create_shader_module), elect.rs (rewrite); forwarded by crates/vmmate/src/runtime.rs (VK_SWITCHES) | docs/designs/gl43-plan.md §5.1a: rewrites SPIR-V fragment shaders on MoltenVK that elect one writer per subgroup via `gl_HelperInvocation` and `subgroupBallotExclusiveBitCount` around idempotent atomics so every pixel writes (MoltenVK can elect a helper invocation under MSAA and drop its write; seen in Godot 4.3, 4.4.1 and 4.7.2) |
| VMMATE_VK_STENCIL_VIEWS | (new) | on (MoltenVK only) | =0 (or `off`) | crates/vmmate-vkdrv/src/profile.rs (from_env), dsview.rs (create_image_view); forwarded by crates/vmmate/src/runtime.rs (VK_SWITCHES) | docs/designs/gl43-plan.md §5.1a: twins stencil-only views of combined depth/stencil images in dynamic rendering on MoltenVK (fixes `MTLPixelFormatX32_Stencil8` depth `DontCare` store) even with no `VMMATE_VK_FEATURES` profile |
| VMMATE_AUTO_SNAPSHOT | off | `engine` only (a snapshot before a start that updates the environment's Windows files) | =0 | crates/vmmate/src/runtime_snap.rs (AutoTriggers::from_value) | every environment gets a rollback point before an engine update |
| VMMATE_STARTER_EXIT | (new) | on | =0 | crates/vmmate/src/starter.rs (vmmate_switches::STARTER_EXIT) | a program that only starts another one hands over to it, and background leftovers no longer block Open |
| VMMATE_GL_FEEDBACK | (new) | on | =0 | crates/vmmate-display/src/glcompat/feedback.rs (vmmate_switches::GL_FEEDBACK); controller D3D_DIGIT_SWITCHES | OpenGL depth-texture read/write feedback barrier (`glTextureBarrierNV` or `glFlush` fallback) for core, compat and legacy contexts on Apple's tile-based GPU; fixes SuperTuxKart deferred-renderer 8x4 tile depth corruption (0/960 bad frames vs 25/960 in native CGL repro); pure tracker and live-CGL tests in feedbacktests.rs |
| VMMATE_D3D11_REQUIRE_EXECUTOR | (new) | on | =0 | crates/vmmate-d3d/src/com.rs (create_device_i686, probe_executor_capability), com/d3d12/mod.rs (D3D12CreateDevice); controller D3D_DIGIT_SWITCHES | Refuse D3D10/11/12 devices when no GPU executor attaches |
| VMMATE_ROBUST_VERTEX | (new) | on | =0 | crates/vmmate-gpu/src/bind.rs (robust_vertex_switch, Bindings::prepare, robust_cut), crates/vmmate-gpu/src/lib.rs (Executor::new), forwarded by crates/vmmate/src/runtime.rs (D3D_DIGIT_SWITCHES) | Zero-pad out-of-range vertex buffer draws instead of refusing them |
| VMMATE_X86_NZCV_CARRIER | (new) | on for i386 only, x64 off: measured -3.5-6 % on 7z/x264, ledger 3 Dec (where the host has FEAT_FlagM, every Apple core from M1 on; without it the switch reads as off) | =0 (i386 kill switch; =1 turns x64 on) | crates/vmmate-xtajit/src/lib.rs (nzcv_carrier: nzcv_carrier_env(false).0), crates/vmmate-xtajit/src/wow.rs (i386_config: nzcv_carrier_env(true).0), crates/vmmate-x86/src/jit/mod.rs (Config::nzcv_carrier, carrier_on) | Carry x86 flags across block edges in host NZCV |
| VMMATE_X86_RMW_PEND | (new) | on (with FLAGS2) | =0 | crates/vmmate-xtajit/src/lib.rs (rmw_pend: on_unless_0), crates/vmmate-x86/src/jit/mod.rs (Config::rmw_pend), translate/flags2.rs (f2_plan's memory arm, f2_plan_incdec) | Keep pending flag records across memory ALU and INC/DEC operations |
| VMMATE_X86_FSCOPE | (new) | on (with FLAGS2; both levers) | =0 (or `inl` / `call` for one lever) | crates/vmmate-xtajit/src/lib.rs (fscope: fscope_switch), crates/vmmate-x86/src/jit/mod.rs (Config::fscope, fscope_from), translate/flags2.rs (f2_keeps, fscope_call), translate.rs (the CALL and inlined RET arms, Tr::finish's inl_miss stubs) | Carry pending flag records across inlined and direct calls |
| VMMATE_X86_NARROW | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (narrow_fast: on_unless_0), crates/vmmate-x86/src/jit/mod.rs (Config::narrow_fast) | Lower narrow moves, ALU, and SETcc without dead merges |
| VMMATE_X86_FLAGS_NZCV | (new) | on where NZCV-CARRIER is on | =0 | crates/vmmate-xtajit/src/lib.rs (flags_nzcv: on_unless_0), crates/vmmate-x86/src/jit/mod.rs (Config::flags_nzcv), translate.rs (Lahf/Sahf/Pushf/Popf arms) | Lower LAHF, SAHF, PUSHF, and POPF through the flag carrier |
| VMMATE_X86_SHLD_FAST | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (shld_fast: on_unless_0), crates/vmmate-x86/src/jit/mod.rs (Config::shld_fast), translate.rs (Tr::shld) | Lower SHLD and SHRD with dead flags inline without branches |
| VMMATE_RETINA_96DPI | off | on | =0 | crates/vmmate/src/runtime.rs (retina_pixel_dpi), profile.rs (uses_d3d) | Report 96 DPI at native pixel size for Direct3D and DirectDraw |
| VMMATE_D3D_UNLOCKED_WAIT | off | on | =0 | crates/vmmate-d3d/src/unlocked_wait.rs:20 | |
| VMMATE_D3D_DYNPOOL | off | on | =0 | crates/vmmate-d3d/src/dynpool.rs:35 | |
| VMMATE_D3D9_LOCK_NOWAIT | off | on | =0 | crates/vmmate-d3d/src/d3d9/mod.rs:110 | |
| VMMATE_D3D11_CAPS | current | next | =0 (current) | crates/vmmate-d3d/src/com/hostcaps.rs:47 | |
| VMMATE_D3D12_CAPS | current | next | =0 (current) | crates/vmmate-d3d/src/com/hostcaps.rs:34 | Expose extended D3D12 capability answers |
| VMMATE_GPU_KICK_ASYNC | off | on | =0 | crates/vmmate-d3d/src/com.rs:883 | |
| VMMATE_RING_SPACE_WAIT | off | on | =0 | crates/vmmate-d3d/src/com.rs:708 | Reserve command ring space before taking the lock |
| VMMATE_D3D12_GPU_INDIRECT | off | on | =0 | crates/vmmate-d3d/src/com/d3d12/list.rs:1462 | |
| VMMATE_D3D12_MTL4_BARRIERS | full | exact | =full | crates/vmmate-gpu/src/d12n/barrier.rs | Derive barrier masks from D3D12 states and skip read-to-read transitions |
| VMMATE_D3D12_MTL4_COALESCE | (new) | on | =0 | crates/vmmate-gpu/src/d12n/glue.rs (exec_ext12, flush_exec12) | Commit consecutive ExecuteCommandLists calls on one queue as one group |
| VMMATE_D3D12_MTL4_CQUEUE | (new) | on | =0 | crates/vmmate-gpu/src/lanes.rs, crates/vmmate-d3d (classify) | Run D3D12 compute-queue lists natively on the async queue |
| VMMATE_XLATE_POOL | off | on | =0 | crates/vmmate-xlate/src/lib.rs:42 | |
| VMMATE_COMPILE_LOOKAHEAD | off | on | =0 | crates/vmmate-gpu/src/prewarm.rs:605 | |
| VMMATE_XLATE_PUT_ASYNC | off | on | =0 | crates/vmmate-xlate/src/lib.rs:68 | |
| VMMATE_XLATE_PACK | off | on | =0 | crates/vmmate-xlate/src/lib.rs:75 | |
| VMMATE_MSL_OPT_SPECLOAD | off | on | =0 (or VMMATE_MSL_OPT=0) | crates/vmmate-dxbc/src/msl/mod.rs (MslOpt::SWITCHES) | |
| VMMATE_MSL_OPT_HWLD | off | on (where the executor's hwld self-test passes) | =0 (or VMMATE_MSL_OPT=0) | crates/vmmate-dxbc/src/msl/mod.rs (MslOpt::SWITCHES), crates/vmmate-gpu/src/selftest.rs (hwld) | Use unguarded texture loads and native float-to-integer conversions when verified |
| VMMATE_GPU_CB_KEEP | off | on | =0 | crates/vmmate-gpu/src/bind.rs:1644 | Avoid resending unchanged constant buffers across shader switches |
| VMMATE_RTLSYNC | (not on main) | on | =0 | engine/patches/0274-ntdll-vmmate-rtlsync-route.patch (crates/vmmate-rtlsync/glue/vmmate_rtlsync_glue.c, vmr_env) | Implement ntdll SRW locks, condition variables, WaitOnAddress, and RunOnce in Rust |
| VMMATE_GPU_PROGRESS | off | on | =0 | crates/vmmate-gpu/src/cbbudget.rs | Bound work per command buffer to avoid GPU watchdog timeouts |
| VMMATE_GPU_REMOVE_LATCH | (not on main) | on | =0 | crates/vmmate-gpu/src/cbbudget.rs:48 | Latch device removed after a GPU watchdog kill |
| VMMATE_GPU_REMOVE_LIMIT | (new) | on (2: two watchdog kills within 60 s remove every device of the process; 1: the first kill does) | =0 (each kill removes only its own device) | crates/vmmate-gpu/src/cbbudget.rs (remove_limit, REMOVE_WINDOW) | Remove all process devices after repeated GPU watchdog kills |
| VMMATE_GPU_FENCE_LIMIT_MS | (new) | on (60000: a GPU fence without a sign of life for this long removes the device, and a held command buffer waits this long for work already handed to the GPU; 1000 at least) | a larger value waits longer; the check itself has no off switch | crates/vmmate-metal/src/hold.rs (handed_limit), used by crates/vmmate-gpu/src/fences.rs | a fence is never reported before its work ended, so a hang ends in a removed device, and healthy long GPU jobs are not dropped by a held commit's 5 s limit |
| VMMATE_SHADER_LOOP_BUDGET | (new) | on (LOOP_BUDGET_DEFAULT iterations per thread; a number sets it) | =0 | crates/vmmate-dxbc/src/msl/mod.rs (loop_budget), shared by vmmate-dxil | Enforce a per-thread iteration budget on translated shader loops |
| VMMATE_SHADER_COHERENT | (new) | on | =0 | crates/vmmate-dxbc/src/msl/mod.rs (coherent) | Honour HLSL globallycoherent in translated shaders |
| VMMATE_GPU_DRAWCOST | off | on (all five cuts: er1, pipehash, release, pipeonce (one pipeline-cache lookup per pipeline change), er1flat (the ER1 tracker on flat arrays and hash maps); =1, =all or a comma list of cut names) | =0 | crates/vmmate-gpu/src/drawcost.rs (parse) | |
| VMMATE_GPU_LEAN_VIEWS | off | on | =0 | crates/vmmate-gpu/src/views.rs (lean_views) | Avoid pixel-format-view usage on compatible views and compress aliased textures |
| VMMATE_D3D9_NATIVE_FMT | off | on (executor protocol 1.37) | =0 | crates/vmmate-d3d/src/d3d9/core.rs (native_formats) | Store and upload 16-bit and A8 D3D9 textures without conversion |
| VMMATE_GPU_RECORD_STAGE | off | on | =0 | crates/vmmate-gpu/src/bind.rs:1653 | |
| VMMATE_CREATE_AHEAD | off | on | =0 | crates/vmmate-gpu/src/prewarm.rs:622 | |
| VMMATE_COLD_COMPILE | off | on | =0 | crates/vmmate-gpu/src/prewarm.rs:553 | |
| VMMATE_PREWARM_CREATE | off | on | =0 (also STARTUP_COMPILE=0 STARTUP_PIPELINES=0, which imply it) | crates/vmmate-gpu/src/prewarm.rs:560 | |
| VMMATE_STARTUP_COMPILE | off | on | =0 (also STARTUP_PIPELINES=0, which implies it) | crates/vmmate-gpu/src/prewarm.rs:652 | |
| VMMATE_STARTUP_PIPELINES | off | on | =0 | crates/vmmate-gpu/src/prewarm.rs:589 | |
| VMMATE_D3D11_READBACK2 | off | on | =0 | crates/vmmate-d3d/src/readback2.rs:20 | |
| VMMATE_EXEC_SYNC_EVENT | off | on | =0 | crates/vmmate-gpu/src/lib.rs:1026 | |
| VMMATE_GPU_SYNC_TIMEOUT | off | on | =0 | crates/vmmate-gpu/src/lib.rs:1035 | Apply the executor timeout bound to zero-texture waits |
| VMMATE_D3D12_NYI2 | off | on | =0 (VMMATE_D3D12_TARGET_PARK follows it; =0 there alone) | crates/vmmate-d3d/src/com/d3d12/ue1.rs:32 | |
| VMMATE_D3D11_LIST_REFS | off | on | =0 | crates/vmmate-d3d/src/com/refs.rs:1054 | |
| VMMATE_FRAME_COPY_QUEUE | off | on | =0 | crates/vmmate-gpucmd/src/copyq.rs:60 | |
| VMMATE_D3D11_DEFERRED_PAR | 0 | 2 | =0 | crates/vmmate-d3d/src/com/deferred/par.rs:35 | |
| VMMATE_PRESENT_CAP | off | 1 | =0 | crates/vmmate-gpucmd/src/presentwait.rs:47 | Drop lagging presents and optionally log present-wait summaries |
| VMMATE_A8_BORDER | off | on | =0 | crates/vmmate-gpu/src/a8border.rs:21 | |
| VMMATE_VSYNC | the virtual 60 Hz clock | real (display-link pacing, the display's rate in VMMATE_SCREEN) | =off (also 0, virtual) | crates/vmmate-gpucmd/src/vsync.rs (Mode::of), read by vmmate-gpu vsync.rs, vmmate-d3d com/vsync.rs, the controller (present.rs @hz, runtime.rs vsync_forward) | Leave sync-0 presents unthrottled under display-link pacing |
| VMMATE_GAMEMODE (controller) | off | on: games-category loaders (wine-game, wine-low-game for stage 2) and presenter bundle for D3D programs | =0 | crates/vmmate-gamemode/src/lib.rs controller_on, runtime.rs apply_gamemode | |
| VMMATE_GPU_TIMESTAMPS | off (CPU times) | on (Metal counter timestamps, CPU fallback when the executor cannot sample) | =0 | crates/vmmate-d3d/src/recorder/ts.rs, crates/vmmate-gpu/src/tsquery_exec.rs | |
| VMMATE_GPU_HAZARD_RANGES | off | 1 | =0 | crates/vmmate-gpu/src/hazard.rs:36 | |
| VMMATE_GPU_RESUME | off | 1 | =0 | crates/vmmate-gpucmd/src/resume.rs:48 | |
| VMMATE_MSL_OPT | off | on (CB, SRVBUF, WIDE) | =0 (or one of VMMATE_MSL_OPT_CB/_SRVBUF/_WIDE=0) | crates/vmmate-dxbc/src/msl/mod.rs:1246 | |
| VMMATE_TBDR_SPEC | off | exact (`1` = guesses) | =0 | crates/vmmate-gpucmd/src/tbdrspec.rs | |
| VMMATE_TBDR_KEEP | (not on main) | on | =0 | crates/vmmate-gpu/src/tbdr.rs (keep) | Store only render-pass attachments that were written |
| VMMATE_TBDR_BLIND | (not on main) | on | =0 | crates/vmmate-gpucmd/src/dsblind.rs (Mode::parse), read in vmmate-gpu tbdr.rs | Skip loading and storing depth/stencil when a pass never reads it |
| VMMATE_CLEAR_SINK_UPD | (not on main) | on | =0 | crates/vmmate-gpu/src/tbdr.rs (sink_updates) | Sink held clears past texture uploads to other textures |
| VMMATE_PLACED_HEAPS | 0 | 1 (texture heaps) | =0 | crates/vmmate-gpu/src/lib.rs:1011 | |
| VMMATE_GPU_RECORDS | off | on | =0 | crates/vmmate-gpu/src/lib.rs:1283 | Use argument-buffer texture records when tier 2 is supported |
| VMMATE_D3D12_MESH | off | on | =0 | crates/vmmate-d3d/src/com/d3d12/objects.rs:2448 | |
| VMMATE_D3D12_TILED | off | on | =0 | crates/vmmate-d3d/src/com/d3d12/tiled.rs:34 | Enable D3D12 tiled resources when placement sparse is supported |
| VMMATE_D3D11ON12 | off | on | =0 | crates/vmmate-d3d/src/com/d3d12/on12.rs:32 | Enable D3D11On12CreateDevice support |
| VMMATE_D3D12_RASTER | off | on | =0 | crates/vmmate-d3d/src/com/hostcaps.rs:61 | Enable D3D12 raster capabilities under D3D12_CAPS=next |
| VMMATE_GPU_OCCLUSION | off | 1 | =0 | crates/vmmate-d3d/src/recorder.rs:6613 | Count occlusion queries on the GPU |
| VMMATE_GAMMA | off | on | =0 | crates/vmmate-d3d/src/gamma.rs:15 | |
| VMMATE_D3D9_CAPS | off | on | =0 | crates/vmmate-d3d/src/d3d9/core.rs:91 | Use the rewritten D3D9 capabilities |
| VMMATE_D3D9_COMPAT | off | on | =0 | crates/vmmate-d3d/src/d3d9/core.rs:105 | Use the rewritten D3D9 compatibility layer |
| VMMATE_D3D_SHARED_FENCE | off | on | =0 | crates/vmmate-d3d/src/com/shared.rs:445 | Enable D3D shared fences |
| VMMATE_D3D_NT_KEEPALIVE | off | on | =0 | crates/vmmate-d3d/src/com/shared.rs:456 | Keep shared D3D NT handles alive |
| VMMATE_DXIL_NEXT | u16 map | 1 (UAV ranges across u16 too) | =2 restores main's u16 map (the bisect setting); =0 turns every register map off, its old meaning | crates/vmmate-d3d/src/com/d3d12/objects.rs:4409 | |
| VMMATE_D3D12_COALESCE_SUBMIT | off | on | =0 | crates/vmmate-d3d/src/com/d3d12/queue.rs:62 | |
| VMMATE_D3D12_APP_LATENCY | off | on | =0 | crates/vmmate-d3d/src/app_latency.rs:26 | Queue present before waiting on the frame-latency object |
| VMMATE_D3D_TALLY_BATCH | off | on | =0 | crates/vmmate-d3d/src/com/refs.rs:961 | Batch D3D reference-count tallies |
| VMMATE_I686_GLUE | off | on | =0 | crates/vmmate-d3d/src/com/fastcast.rs:62 | Enable fast i686 interface casts |
| VMMATE_D3DCOMPILER | off | on | =0 (now passed through by the controller) | crates/vmmate-d3dcompiler/src/lib.rs:50 | Use the Rust D3DCompiler implementation |
| VMMATE_MEDIA_VPROC2 | off | on | =0 | crates/vmmate-media/src/color.rs:846 | Use the video processor path |
| VMMATE_AUDIO_LOWLAT | off | on (the controller exports it to every engine process as 1 or 0, so engine patch 0256 takes the exclusive event render path) | =0 | crates/vmmate-audio/src/host.rs:51 | |
| VMMATE_DSOUND_FX | off | on | =0 | crates/vmmate-dsound/src/device.rs:1063 | Run DirectSound SetFX on the buffer's native format |
| VMMATE_CABINET | off | on | =0 | crates/vmmate-cabinet/src/face.rs:92 | Implement cabinet.dll FDI in Rust |
| VMMATE_CON_RING | off | on | =0 | crates/vmmate-nt/src/config.rs:344 | |
| VMMATE_CPU_TOPO | pecores decides | 1 | =2 restores main's "pecores decides" (the bisect setting); =0 is off even over pecores | crates/vmmate-nt/src/config.rs:326 | |
| VMMATE_MSIREF | off | on | =0 | crates/vmmate/src/comcompat.rs:55 | |
| VMMATE_KBDLAYOUT | (new) | on | =0 | crates/vmmate/src/kbdlayout.rs (comcompat::wanted) | Install the keyboard layout file and its registry entry, which GTK programs need for letter shortcuts |
| VMMATE_SPEECH | off | on | =0 | crates/vmmate/src/winclasses.rs:31 | |
| VMMATE_EDGE_NO_APPCONTAINER | off | on | =0 | crates/vmmate/src/edgeac.rs:41 | Disable Edge renderer AppContainer inside the macOS sandbox |
| VMMATE_CRASH_NOTICE | off | on | =0 | crates/vmmate/src/crashnotice.rs:41 | Disable winedbg crash dialogs for interactive launches |
| VMMATE_CRASH_SIG | off | on | =0 | crates/vmmate/src/crash.rs:57 | Include crash signatures in run results |
| VMMATE_D2D | unset (no route) | fx (main's default, D2D_ROLLOUT = Rollout::Flip) | =0 (no route; Paint.NET then draws a black canvas) | crates/vmmate/src/runtime.rs:12378 | Run Direct2D effects on the D3D11 backend |
| VMMATE_VCRT_REPAIR | off | 1 (repair) | =0 (log: report only) | crates/vmmate/src/vcrtpair.rs:46 | |
| VMMATE_DESKTOP_APPBAR | off | on | =0 | crates/vmmate-desktop/src/appbar_sys.rs:39 | Enable the desktop appbar server |
| VMMATE_DESKTOP_TRAY | off | on | =0 | crates/vmmate-desktop/src/win.rs:963 | Show Windows tray icons in the Mac menu bar |
| VMMATE_SHELLWIN_DESKTOP | off | on | =0 | crates/vmmate-desktop/src/shellwin.rs:127 | Expose the ShellWindows desktop entry |
| VMMATE_VCRT | Rollout::Off | Rollout::Flip | =0 or VMMATE_FLIPS=0 | crates/vmmate/src/rustmods.rs:178 | Use versioned C runtime modules |
| VMMATE_CRT2 | Rollout::Off | Rollout::Flip | =0 or VMMATE_FLIPS=0 | crates/vmmate/src/rustmods.rs:148 | Use extended C runtime families |
| VMMATE_WIC | Rollout::Off | Rollout::Flip (the whole windowscodecs module: our factory, PNG/JPEG/BMP decoders, converter; with it the ImageIO JPEG path for large sequential JPEGs, com/hw.rs, and the HEIF/HEIC decoder class where the engine's media library decodes HEIF, a class Wine does not have) | =0 (the guard-only level stays, VMMATE_WIC_GUARD) or VMMATE_FLIPS=0; narrower: VMMATE_WIC_IMAGEIO=0 (zune-jpeg decodes every JPEG), VMMATE_WIC_HEIF=0 (no HEIF class, as Wine), VMMATE_WIC_GUARD=0 (with WIC=0: plain Wine) | crates/vmmate/src/rustmods.rs:265 | Refuse unsafe JPEG sampling inputs before decoding |
| VMMATE_X86_FLAGS_CALLS | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:334 | |
| VMMATE_X86_CALL_NEXT | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:340 | |
| VMMATE_X86_CF_INCDEC | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:342 | |
| VMMATE_X86_NZCV_JCC | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:362 | |
| VMMATE_X86_X87_ZONE_LINKS | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:364 | |
| VMMATE_X86_NATIVE_FORMS | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:366 | |
| VMMATE_X86_YCACHE_LOOP | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:344 | |
| VMMATE_X86_X87_CARRY | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:289 | |
| VMMATE_X86_X87_PE_STICKY | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:291 | |
| VMMATE_X86_X87_VCACHE | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:293 | |
| VMMATE_X86_UNIT | off | on for i386 guests at hot entries (cap 512; `1,<n>` names one), off for x64 guests unless `=1` because large programs start slower with them | =0 or VMMATE_X86_FUNC=0 | crates/vmmate-xtajit/src/lib.rs (func_switches) | Form hot-entry function units for i386 and x64 guests |
| VMMATE_X86_UNIT_FLAGS2 | (new) | on for x64 when VMMATE_X86_UNIT=1 (with FLAGS2); i386 always off | =0 (x64 kill switch; i386 always off) | crates/vmmate-xtajit/src/lib.rs (x64_config, unit_flags2), crates/vmmate-x86/src/jit/mod.rs (Config::unit_flags2), translate/flags2.rs (f2_unit, f2_on), translate/unit.rs, translate.rs | Enable pending flag records inside function units |
| VMMATE_X86_UNIT_HEAT | (new) | 16 for x64 when VMMATE_X86_UNIT=1 (trimmed u16 back-edge link hits before a hot-entry unit forms; 0 disables the gate; invalid or >4096 falls back to 16, not clamped); i386 always 0 | =0 (disables heat wait; VMMATE_X86_UNIT=0 disables units) | crates/vmmate-xtajit/src/lib.rs (x64_config, unit_heat_from), crates/vmmate-x86/src/jit/mod.rs (Config::unit_heat, Jit::link, Jit::unit_heat_map) | Count back-edge hits before forming a hot-entry function unit |
| VMMATE_X86_X87_SCREEN_RUN | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:295 | |
| VMMATE_X86_IC | off | calls and jumps | =0 (calls or jumps: one) | crates/vmmate-xtajit/src/lib.rs:371 | |
| VMMATE_X86_SMC_FOREIGN | off | on | =0 | crates/vmmate-x86/src/jit/smc.rs:674 | Handle self-modifying code writes from foreign threads |
| VMMATE_X86_JITAPP | off | on (ship-ON rule, 18 Nov) | =0 | crates/vmmate-xtajit/src/lib.rs (jitapp) | Revive parked JIT blocks when their bytes are unchanged |
| VMMATE_X86_SMC_TRIM | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (smc_trim) | Keep live-in memos outside invalidated host pages on translation drops |
| VMMATE_X86_PARK_RANGE | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (park_range) | Forget only parked blocks overlapping non-write invalidation ranges |
| VMMATE_X86_GIVENUP_CHECK | off | on (ship-ON rule, 18 Nov; blocks on given-up pages) | =0 (=all checks every block, a diagnostic) | crates/vmmate-xtajit/src/lib.rs (given_up_checks) | Verify guest bytes on entry for blocks on given-up pages |
| VMMATE_PLACE_CACHE | off | on | =0 | crates/vmmate-display/src/placecache.rs:58 | Cache window placement lookups across presents |
| VMMATE_PRESENT_INPROC | off | on | =0 (display and presenter read the same parse, vmmate-presentlink) | crates/vmmate-presentlink/src/lib.rs:65 | |
| VMMATE_PRESENT_OPEN | (new) | on | =0 (macOS brings the Windows app forward, as before) | crates/vmmate-present/src/app.rs (vmmate_dir) | Hand "open VMMate" and opened files that macOS brings to a Windows app's window process on to VMMate |
| VMMATE_PRESENT_END | (new) | on | =0 (they stay until the environment is stopped) | crates/vmmate/src/runtime.rs (pump_ends) | A Windows app's window process and input helper end with the environment's last program |
| VMMATE_X86_NATIVE_FPCR | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:257 | |
| VMMATE_X86_DISPATCH2 | off | on (ship-ON rule, 18 Nov) | =0 | crates/vmmate-xtajit/src/lib.rs (dispatch2) | |
| VMMATE_X86_SIMDLOWER | off | on (ship-ON rule, 21 Nov) | =0 | crates/vmmate-xtajit/src/lib.rs (simd_lower) | Lower SIMD reciprocals, shuffles, masks, conversions, and comparisons natively |
| VMMATE_X86_EC_RET_SLOT | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:317 | Support ARM64EC tail-jump continuations |
| VMMATE_X86_CALL_CONT | off | on | =0 | crates/vmmate-xtajit/src/lib.rs:353 | Save and stage cache records with mid-block call continuations |
| VMMATE_X86_AHEAD | off | on | =0 | crates/vmmate-x86/src/jit/ahead.rs:98 | Translate x64 image blocks ahead of time |
| VMMATE_SRV_SHM | off | on | =0, in every process of the prefix (the wineserver and its clients must agree, srvshm.rs section 9) | crates/vmmate-nt/src/config.rs:355, crates/vmmate-server/src/shmobj.rs:515 | |
| VMMATE_D3D11_GPU_INDIRECT | off | on | =0 (=2 the executor's CPU route) | crates/vmmate-d3d/src/indirect.rs:48 | |
| VMMATE_D3D12_SO | off | on | =0 | crates/vmmate-d3d/src/so12.rs:13 | Support D3D12 stream output without rasterizer scissor culling |
| VMMATE_X86_FP_EXCEPTIONS | off (not on main) | on | =0 | crates/vmmate-xtajit/src/lib.rs (fp_exceptions) | Deliver unmasked x86 floating-point exceptions via hardware traps |
| VMMATE_X86_FAULT_FLAGS | off (not on main) | on | =0 | crates/vmmate-xtajit/src/lib.rs (fault_flags) | Preserve exact x86 flags at faulting sites |
| VMMATE_X86_STATEMAP | off (not on main) | on | =0 or X86_FUNC=0 (either `VMMATE_X86_` or `VMMATE_X86_` spelling, kill wins); any value but 1 also turns it off unless FUNC=1 | crates/vmmate-xtajit/src/lib.rs (func_switches) | Apply per-instruction state records on faulting paths |
| VMMATE_X86_FLAGS2 | off (not on main) | on | =0, or X86_STATEMAP=0 or X86_FUNC=0 (either `VMMATE_X86_` or `VMMATE_X86_` spelling, kill wins) | crates/vmmate-xtajit/src/lib.rs (func_switches) | Keep arithmetic flags pending until a fault, call, or exit |
| VMMATE_X86_YWB | off (not on main) | on | =0, or X86_STATEMAP=0 or X86_FUNC=0 (either `VMMATE_X86_` or `VMMATE_X86_` spelling, kill wins) | crates/vmmate-xtajit/src/lib.rs (func_switches) | Keep YMM upper halves in vector registers across faulting instructions |
| VMMATE_X86_SPLIT_LOCK_EXACT | off (not on main) | on | =0 | crates/vmmate-xtajit/src/lib.rs (split_lock_exact) | Serialize split locked memory operations across guest threads |
| VMMATE_FRAME_LATENCY | off (adaptive since present-s1 cd90f82fdc) | on (adaptive) | =0 (depth 2) | crates/vmmate-gpucmd/src/latency.rs:22 | |
| VMMATE_FEED_DRAWABLES | off (three drawables) | on (two drawables; three while VMMATE_PRESENT_INCB and VMMATE_PRESENT_ZEROCOPY are both on, their defaults, whatever this says) | =0 or =3 (three) | crates/vmmate-gpu/src/feed.rs:1857 | |
| VMMATE_PRESENT_FEEDBACK | off (not on main) | on | =0 | crates/vmmate-gpu/src/feed.rs (present_feedback) | Use presented-handler feedback, feed thread QoS, and memory counters |
| VMMATE_PRESENT_REPEAT | off | on | =0 | crates/vmmate-gpu/src/feed.rs (present_repeat) | Present the last image of a hosted layer once more when macOS did not show it |
| VMMATE_PRESENT_EVENT_WAIT | off (not on main) | on | =0 (status polling) | crates/vmmate-gpu/src/present.rs (event_wait) | Wait on a kernel completion event instead of polling presents |
| VMMATE_PRESENT_INPROC_SCALED | off | on | =0 | crates/vmmate-display/src/inproc.rs (scaled_on) | Present scaled windows on the hosted layer using Core Animation |
| VMMATE_PRESENT_INPROC_CROP | off | on | =0 | crates/vmmate-display/src/inproc.rs (crop_on) | Present partially off-surface frames inside a clipped hosted layer |
| VMMATE_WINESERVER_QOS | off (not on main) | on | =0 (any zeros) | crates/vmmate-server/src/srvqos.rs (wanted) | Run the wineserver main loop at USER_INTERACTIVE QoS |
| VMMATE_D3D12_ASYNC_COMPUTE | off (not on main) | on | =0 (=force is the stress arm) | crates/vmmate-gpucmd/src/asyncq.rs:51 (DEFAULT) | Enable D3D12 asynchronous compute queues |
| VMMATE_AIR | off (not on main) | on | =0 (VMMATE_AIR=0 too; every compute shader then builds from MSL) | crates/vmmate-air/src/lib.rs:32 (switch_on) | Compile DXBC compute shaders directly to Apple IR |
| VMMATE_MSL_INVARIANT | off (not on main) | on | =0 (Metal then optimises each pipeline's position on its own) | crates/vmmate-metal/src/lib.rs (msl_invariant) | Mark translated shader position outputs invariant to prevent z-fighting |
| VMMATE_X86_REGION | off | on (cap 256) | =0 (VMMATE_X86_REGION=0 only: no umbrella switch turns it off, VMMATE_FLIPS=0 included) | crates/vmmate-xtajit/src/lib.rs (region_max) | Form tier-1 translation regions in mapped PE images |
| VMMATE_X86_ALIGN | off (not on main) | on | =0 | crates/vmmate-xtajit/src/lib.rs:456 (align_switch) | Align loop heads with trap padding |
| VMMATE_D3D12_PASS_ACCESS | off (not on main) | on | =0 | crates/vmmate-d3d/src/com/d3d12/list.rs:319 | Map D3D12 render-pass discard accesses to Metal DontCare actions |
| VMMATE_X86_AVXQ | off | on (ship-ON rule, 18 Nov; every lever) | =0 (or a lever list: forms, lanes, defer) | crates/vmmate-x86/src/jit/mod.rs (avxq_from) | |
| VMMATE_X86_TIER2_I386 | off | on (ship-ON rule, 18 Nov; where tier 2 is on) | =0 | crates/vmmate-xtajit/src/lib.rs (tier2_i386) | Enable tier-2 optimizing translation for i386 guests |
| VMMATE_X86_TIER2 | off (NOT READY) | on (32 profiled iterations; ship-ON rule, 18 Nov) | =0 (VMMATE_X86_TIER2_ITERS sets the iterations) | crates/vmmate-xtajit/src/lib.rs (tier2) | Profile and compile hot loop regions in tier 2 |
| VMMATE_X86_X87_F64 | off (NOT READY) | on (with X87_RANGE) | =0 | crates/vmmate-xtajit/src/lib.rs (x87_f64) | |
| VMMATE_X86_X87_RANGE | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (x87_range) | Certify x87 double runs with an exponent range check |
| VMMATE_X86_X87_CTX | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs:877 (x87_fill, x87_load, x87_capture) | Preserve the x87 environment in x64 exception contexts and RtlCaptureContext |
| VMMATE_X86_X87_STATIC | off | on as =2 (step 1, S1 and long runs) | =0 (=1: step 1 with X87_SHORT's runs; add X87_SHORT=0 for step 1 alone) | crates/vmmate-xtajit/src/lib.rs (x87_static_from) | Translate x87 double runs with stores and forward deoptimization |
| VMMATE_X86_X87_SHORT | off | on (with X87_STATIC) | =0 | crates/vmmate-xtajit/src/lib.rs (x87_short) | Form short x87 runs for stack shuffles, loads, and FNSTSW |
| VMMATE_X86_X87_G1 | off | on (with X87_STATIC=2) | =0 | crates/vmmate-xtajit/src/lib.rs (x87_g1) | Join x87 runs across intervening integer instructions |
| VMMATE_X86_X87_NEON | off | on (with X87_G1) | =0 | crates/vmmate-xtajit/src/lib.rs (x87_neon) | Include FNSTSW instructions inside x87 runs |
| VMMATE_X86_X87_NEON_ZONE | (new) | on (with X87_NEON and X87_RANGE) | =0 | crates/vmmate-xtajit/src/lib.rs (x87_neon_zone) | Run certified x87 passes under guest FPCR without zone switches |
| VMMATE_X86_X87_NEON_FCOMI | (new) | on (with X87_NEON) | =0 | crates/vmmate-xtajit/src/lib.rs (x87_neon_fcomi) | Keep FCOMI/FUCOMI flags in host NZCV and inside x87 runs |
| VMMATE_X86_X87_FPCRFREE | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (x87_fpcr_free) | Skip x87 FPCR zone switches for standalone loads, stores, and FXCH |
| VMMATE_X86_X87_WINDOW | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (x87_window) | Check x87 arithmetic result exponents once before error-free transforms |
| VMMATE_X86_NAN_HW | (new) | on (under hardware TSO, not with VMMATE_X86_AFP) | =0 | crates/vmmate-xtajit/src/lib.rs (nan_hw, x64 process_jit and WoW64 process_jit32) | Skip per-operation NaN checks under hardware x86 compatibility mode |
| VMMATE_X86_XLATE_JCC | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (xlate_jcc) | Canonicalize Jcc instructions up front during the first translation pass |
| VMMATE_X86_XLATE_POOL | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (xlate_pool) | Reuse the translator code buffer instead of allocating per block |
| VMMATE_X86_LOCKFREE_HITS | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (lockfree_hits) | Resolve indirect-table collisions without the JIT lock via a hit index |
| VMMATE_X86_T2POLL | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (t2_poll) | Emit tier-2 loop safe points |
| VMMATE_X86_T2RETFWD | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (t2_ret_fwd) | Forward tier-2 RET predictions across joins |
| VMMATE_X86_CALLLIT | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (call_lit) | Emit i386 tier-1 CALL return-address literals |
| VMMATE_X86_RINGFAULT | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (ring_fault) | Omit return-ring wrap checks on push |
| VMMATE_X86_SHUF1 | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (shuf_single) | Optimize single-source SHUFPS permutes of tracked XMM copies |
| VMMATE_X86_FLAGX | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (flagx) | Keep narrow and memory CMP/TEST/ADD/SUB flag records pending |
| VMMATE_X86_CALLINL_UNIT | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (call_inline_unit) | Inline short direct-call leaf callees inside function units |
| VMMATE_X86_CALLINL_X87 | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (call_inline_x87) | Allow inlined leaf callees to contain x87 instructions |
| VMMATE_X86_T2FUNC | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (tier2_func) | Profile and compile hot function entries as tier-2 regions |
| VMMATE_X86_T2FUNC_CALLOUT | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (t2func_callout) | Resume tier-2 function regions after tier-1 call-outs via ring continuations |
| VMMATE_X86_STAGE_MISS | (new) | on (canonical) | =0; =live stages with the live Config (only blocks without state records) | crates/vmmate-xtajit/src/lib.rs (set_stage_miss), crates/vmmate-x86/src/jit/stage.rs | Translate x64 misses outside the lock in a staging translator |
| VMMATE_X86_CC128 | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (cc128) | Use 128 MiB translation code caches |
| VMMATE_D3D_WOW64_NATIVE | off | on | =0 | crates/vmmate-xtajit/src/ndll.rs load_own, crates/vmmate-d3d/src/wow64face/rt.rs switch, crates/vmmate-d3d-ndll/src/abi.rs switch (one rule: vmmate-d3d-w64abi switch_on) | Run i386 D3D11 and DXGI devices in the native provider |
| VMMATE_D3D_UPD_FAST | (new) | on | =0 | crates/vmmate-d3d-ndll/src/ctx/xfer_methods.rs (upd_fast) | Copy and record small UpdateSubresource calls in one locked section |
| VMMATE_D3D_OFFTHREAD | (new) | on | =0 | crates/vmmate-d3d-ndll/src/ctx/cs.rs (mode), methods.rs (rec, queued), xfer_methods.rs (update_subresource), table.rs (try_lock catch-up, NATIVE_HELD) | Queue recordable immediate-context D3D calls to a per-device worker thread |
| VMMATE_D3D_CS_WAKE1 | (new) | on | =0 | crates/vmmate-d3d-ndll/src/ctx/cs.rs (wake1, wake_with) | Clear the worker parked flag on the first queued push |
| VMMATE_D3D_CS_PARK | (new) | on | =0 | crates/vmmate-d3d-ndll/src/table.rs (cs_park, NATIVE_WAIT nap), ctx/cs.rs (PARK_IDLE) | Sleep on the device lock word instead of spinning |
| VMMATE_D3D_CS_SPIN | (new) | short | =0 (the old 40 us Instant-timed spin) | crates/vmmate-d3d-ndll/src/ctx/cs.rs (spin_mode, worker, locked_wait), table.rs (try_lock_native) | Shorten CS worker lock spin time using CNTVCT |
| VMMATE_D3D_UPD_DIRECT | (new) | on | =0 | crates/vmmate-d3d-ndll/src/ctx/xfer_methods.rs (upd_direct), xfer.rs (update_inline_planned), crates/vmmate-d3d/src/recorder.rs (update_inline_with) | Copy inline constant-buffer updates straight into the recorder buffer |
| VMMATE_DXGI_BUDGET_LIVE | (new) | on | =0 | crates/vmmate-d3d-ndll/src/budget.rs (on), crates/vmmate-d3d/src/com/budgetev.rs (on) | Report live video memory budgets and signal budget-change events |
| VMMATE_D3D_HOLDS_LEAN | off | on | =0 | crates/vmmate-d3d/src/recorder.rs (holds_lean) | Drop identity tracking from recorder resource holds |
| VMMATE_D3D_LEAN_CALLS | off | on | =0 | crates/vmmate-d3d/src/recorder.rs (lean_calls) | Cache diagnostic switch flags in one byte per call |
| VMMATE_D3D_WAIT_WORD | (new) | on | =0 | crates/vmmate-d3d/src/recorder.rs (wait_word), crates/vmmate-display/src/gpu.rs (wait_word_switch) | Sleep on ring and fence wait words instead of polling |
| VMMATE_GPU_KICK_LEAN | (new) | on | =0 | crates/vmmate-display/src/gpu.rs (kick_lean_switch) | Signal the executor thread only when parked using a thread-local lookup |
| VMMATE_X86_FLAGINL | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (flag_inline) | Inline flag materializations, conditions, and saved carry for unknown producers |
| VMMATE_X86_MMXLAZY | off (NOT READY) | on | =0 | crates/vmmate-xtajit/src/lib.rs (mmx_lazy) | |
| VMMATE_X86_MMXV | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (mmxv) | Keep MMX register copies in host vector registers within runs |
| VMMATE_X86_MMXWB | off | on (with MMXV) | =0 | crates/vmmate-xtajit/src/lib.rs (mmxwb) | Keep MMX writes unstored across non-faulting instructions |
| VMMATE_X86_MMXWARM | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (mmx_warm) | Branch MMX self-loops past their run prologue |
| VMMATE_X86_MMXR | off | on (with MMXV, MMXWB, STATEMAP, MMXLAZY) | =0 | crates/vmmate-xtajit/src/lib.rs (mmxr) | Keep unstored MMX values across faulting instructions via state records |
| VMMATE_X86_MMXLOOP | off | on (with MMXWARM, MMXR) | =0 | crates/vmmate-xtajit/src/lib.rs (mmx_loop) | Keep MMX register copies live across warm loop back edges |
| VMMATE_X86_VRA | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (vra) | Use a 14-register vector pool for YMM-upper and MMX caches |
| VMMATE_SPIN_PARK | off | on (yields never park: Wine's sched_yield, the trap skipped for 20 us after one that found the core free; SPINWAIT's spin phase waits in WFE after 2 us, back-offs on a NOTE_CRITICAL kqueue timer; PAUSE lowered to ISB unless VMMATE_X86_PAUSE_ISB is set) | =0 (=yield or =spin keeps one half) | crates/vmmate-nt/src/config.rs (yield_elide), crates/vmmate-x86/src/jit/spinwait.rs (SPIN_PARK, read by vmmate-xtajit spinwait_from_env) | Elide redundant yields and back off spinning guest threads |
| VMMATE_SPIN_PARK_POLL | off | on with VMMATE_SPIN_PARK (Windows yield semantics, SwitchToThread, Sleep(0) and NtYieldExecution return at once unless a peer of the process that a K3 wake made ready has not run yet, then they yield every call; only a proven pure poller, 2 ms and 256 yields under 20 us apart with no ready peer and every trap finding the core free, parks one yield in 4 for a sixteenth of the run, 20-250 us; counters yield.parked and yield.ready) | =0 (or VMMATE_SPIN_PARK=fast) | crates/vmmate-nt/src/sync/wait.rs (poll_yield), config.rs (yield_poll_park) | |
| VMMATE_NT_YIELD_PARK | off | on only with VMMATE_SPIN_PARK=0 (=1: spin 50 us, then park 50 us doubling to MAX_US 400) | =0 | crates/vmmate-nt/src/config.rs (yield_park) | Park NtYieldExecution and Sleep(0) polling loops on a kqueue timer |
| VMMATE_X86_SPINWAIT | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (spinwait_from_env) | Back off guest load-only spin loops in the spinwait helper |
| VMMATE_X86_ADDR32FOLD | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (addr32_fold) | Fold small i386 displacements behind a 4 GB guard |
| VMMATE_X86_ADDR32CARRY | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (addr32_carry) | Reuse an i386 MOV address across the next memory access |
| VMMATE_X86_MADDKEEP | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (maddubs_keep) | Keep the PMADDUBSW mask in scratch registers across adjacent ops |
| VMMATE_X86_REPCHUNK | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (rep_chunk) | Lower REP MOVS and REP STOS in multi-element chunks |
| VMMATE_X86_REPBULK | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (rep_bulk) | Lower REP MOVS/STOS in 32-byte blocks split at page boundaries |
| VMMATE_X86_NANACC2 | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (nan_acc2) | Fold deferred NaN checks into two alternating accumulators |
| VMMATE_GPU_CB_GROW | (new) | on | =0 | crates/vmmate-gpu/src/bind.rs (cb_grow_on), exec.rs (grow_cbs) | Grow small padded constant buffers once to match shader read size |
| VMMATE_IB_SUMMARY | (new) | on | =0 | crates/vmmate-gpu/src/bind.rs (ib_summary_on, index_bounds, IndexSummary) | Cache per-block index buffer min/max bounds for vertex range checks |
| VMMATE_GPU_TRUST_INPROC | (new) | on | =0 | crates/vmmate-gpu/src/lib.rs (trust_inproc), vmmate-gpucmd ring.rs (Consumer::set_trusted), vmmate-display gpu.rs (attach) | Decode contiguous in-process command ring records in place |
| VMMATE_D3D9_DRAW_MEMO | (new) | on | =0 | crates/vmmate-d3d/src/d3d9/core.rs (draw_memo) | Reuse shader variants, input layouts, and samplers across unchanged D3D9 draws |
| VMMATE_D3D9_DRAW_REPLAY | (new) | on (with VMMATE_D3D9_DRAW_MEMO) | =0 | crates/vmmate-d3d/src/d3d9/core.rs (draw_replay) | Replay the previous D3D9 draw setup when only constants change |
| VMMATE_D3D9_FPU_SETUP | (new) | on | =0 | crates/vmmate-d3d/src/d3d9/mod.rs (fpu_setup9) | Set 24-bit x87 precision on D3D9 device creation without FPU_PRESERVE |
| VMMATE_D3D9_NATIVE | (new) | on | =0 (every D3D9 device stays the i686 one) | crates/vmmate-d3d-ndll/src/d9arena.rs (native_on), d9dispatch.rs (covered) | Run i386 Direct3D 9 devices in the native provider |
| VMMATE_RUST_VM_NOLOCK | off | on | =0 | crates/vmmate-ntmem/src/vm.rs (vmm_vm_init, NOLOCK) | Read the Rust VM map lock-free via a seqlock |
| VMMATE_COM_REGEVENT | off | on | =0 | crates/vmmate-cosec/src/comreg.rs (patch 0276 glue) | Wait on per-class registration events for out-of-process COM activation |
| VMMATE_X86_SHUF2 | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (shuf_two) | Lower two-source SHUFPS with lane-pair moves and a combine |
| VMMATE_X86_BLENDM | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (blend_mask) | Lower immediate BLENDPS, BLENDPD, and PBLENDW using MOVI and BIT |
| VMMATE_X86_INTFAST | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (int_fast) | Fast-path TZCNT/LZCNT/POPCNT, 32-bit DIV/IDIV, and zeroing XOR/SUB |
| VMMATE_X86_ZEROIDIOM | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (zero_idiom) | Zero self-XOR/SUB and legacy SSE zero idioms without reading old values |
| VMMATE_X86_RDTSC_PLAIN | off | on (requires VMMATE_X86_FENCE_LITE not 0) | =0 (or VMMATE_X86_FENCE_LITE=0) | crates/vmmate-xtajit/src/lib.rs (rdtsc_plain) | Use an unordered CNTVCT read for a block's first RDTSC |
| VMMATE_X86_LOOPSTEADY | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (loop_steady) | Keep pending flag records across self-loop bodies in a steady copy |
| VMMATE_X86_BLOCKSIMD | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (max_block_insts_simd) | Translate straight-line SIMD runs in blocks up to 256 instructions |
| VMMATE_X86_STAGE_JIT | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (stage_jit), crates/vmmate-x86/src/jit/stage.rs | Stage x64 anonymous JIT translations outside the translation lock |
| VMMATE_X86_PRELOCK | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (prelock), crates/vmmate-x86/src/jit/prelock.rs | before translating an image-code miss near an `XCHG` with memory, a read-only decode walk collects up to 8 untranslated atomic-adjacent neighbours, translates or cache-loads each first under its own hold of the translation lock (`Step::Again`), then translates the miss last and pre-links the group so no thread stalls on a translation between a lock-init read and its atomic exchange (and `Jit::link` defers such unknown targets to `lookup`); shapes no generated word (neutral in `tc::codegen_key`); counters on the `prelock:` STATS/LOCKPROF line (tests/prelock.rs, docs/designs/x86-emulator.md 10.65) |
| VMMATE_X86_FALLSB_BACK | off | on (inert while VMMATE_X86_FALLSB is off) | =0 | crates/vmmate-xtajit/src/lib.rs (fallsb_back) | Branch Jcc superblock back edges directly to the block entry |
| VMMATE_X86_FALLSB_F2 | off | on (inert while VMMATE_X86_FALLSB is off) | =0 | crates/vmmate-xtajit/src/lib.rs (fallsb_f2), crates/vmmate-x86/src/jit/translate.rs (Tr::fallsb_fork_jcc) | Keep pending flag records across fall-through superblock Jcc instructions |
| VMMATE_X86_FALLSB_CHURN | (new) | on (inert while VMMATE_X86_FALLSB is off) | =0 | crates/vmmate-xtajit/src/lib.rs (fallsb_churn), crates/vmmate-x86/src/jit/mod.rs (Jit::fallsb_quiet) | Avoid forming fall-through superblocks on frequently rewritten code |
| VMMATE_X86_CALLINL | off (not on main) | on (x64 and i386) | =0 (kill switch; VMMATE_X86_CALLINL_MAX=<n> its cap, 1..=48, default 24) | crates/vmmate-xtajit/src/lib.rs (config_from_env, call_inline) | Inline short direct calls into the caller's block |
| VMMATE_X86_CALLINL_BIG | (new) | 136 on x64 (with CALLINL); 0 on i386 | =0 (x64 kill switch; =<n> sets/caps it, at most 136) | crates/vmmate-xtajit/src/lib.rs (x64_config, config_from_env, call_inline_big) | Inline larger read-only PE leaf callees up to 136 instructions |
| VMMATE_X86_CALLINL_TAIL | (new) | on for x64 (with CALLINL and CALLINL_BIG); i386 off | =0 | crates/vmmate-xtajit/src/lib.rs (x64_config, call_inline_tail), crates/vmmate-x86/src/jit/translate.rs | Continue caller translation past an inlined big leaf's return |
| VMMATE_X86_MADDKEEP_WIDE | (new) | on for x64 (with MADDKEEP); i386 off | =0 | crates/vmmate-xtajit/src/lib.rs (x64_config, maddubs_keep_wide), crates/vmmate-x86/src/jit/translate/avx.rs (mb_preserves, mb_step) | Keep VPMADDUBSW multipliers and mask across non-clobbering intervening instructions |
| VMMATE_X86_AVX2_FAST | (new) | on for x64; i386 off | =0 | crates/vmmate-xtajit/src/lib.rs (x64_config, avx2_fast), crates/vmmate-x86/src/jit/translate/avx.rs (vld256, vst256, riprel_aligned32) | Emit paired 256-bit loads/stores and elide aligned RIP-relative alignment checks |
| VMMATE_X86_SAVECF_STUB | (new) | on for x64; i386 off until its execution cases run | =0 | crates/vmmate-xtajit/src/lib.rs (x64_config, save_cf_stub), crates/vmmate-x86/src/jit/translate.rs (save_cf_stub, save_cf_body, materialize_flags_body, materialize_inline) | Use a shared stub for carry-flag saving and inline SHR materialization |
| VMMATE_X86_IND_PROBE | off | on | =0 | crates/vmmate-xtajit/src/lib.rs (ind_probe), crates/vmmate-x86/src/jit/mod.rs (hit_index_probe) | Probe the hit index from the shared indirect-branch stub |
| VMMATE_X86_JCC_SINK | off | x64 default on; i386 opt-in | =0 (x64 kill switch; =1 turns it on for i386) | crates/vmmate-xtajit/src/lib.rs (x64_config: on_unless_0; config_from_env: =1), crates/vmmate-x86/src/jit/mod.rs (Config::jcc_sink), translate.rs (Tr::jcc_sink_jcc, Tr::jcc_sink_dead, Op::Jcc) | Sink pending flag records to the live edge of block-ending Jccs |
| VMMATE_X86_V8_CODEGEN | off | x64 default on; i386 opt-in | =0 (x64 kill switch; =1 turns it on for i386) | crates/vmmate-xtajit/src/lib.rs (x64_config: on_unless_0; config_from_env: =1), crates/vmmate-x86/src/jit/mod.rs (Config::v8_codegen), translate.rs (Op::Imul, Op::Test/And, FusedBr, Op::Jcc) | Emit fused IMUL+JO, narrow bitmask TEST/AND, and direct bit/zero branches |
| VMMATE_X86_RING_KEEP | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (ring_keep) | Preserve the return ring across system calls when top matches |
| VMMATE_X86_WOW_FPKEEP | (new) | on | =0 | crates/vmmate-xtajit/src/wow.rs (fp_keep) | Skip redundant FXSAVE-to-CpuState conversion on unchanged i386 syscall contexts |
| VMMATE_X86_LOCK_FAULTSPLIT | (new) | on | =0 | crates/vmmate-xtajit/src/lib.rs (lock_faultsplit) | Handle split locked atomics via alignment fault and back-patching |
| VMMATE_IMG_CARRIER | (new) | on | =0 | crates/vmmate-ntmem/src/carrier.rs (vmm_exec_map_section, patches-arm64 0011 glue) | Map engine native code sections read-execute from signed carriers |
| VMMATE_X86_CARRIER_DYN_EXT | (new) | on (with NZCV_CARRIER) | =0 | crates/vmmate-xtajit/src/lib.rs (carrier_dyn_ext) | Convert 32/64-bit arithmetic and shift lazy records in a shared stub |
| VMMATE_X86_CARRIER_EDGE_TRIM | (new) | on (with NZCV_CARRIER) | =0 | crates/vmmate-xtajit/src/lib.rs (carrier_edge_trim) | Trim redundant NZCV save and restore traffic at edges and loops |
| VMMATE_DOTNET_WXOFF | off | on | =0 | crates/vmmate/src/runtime.rs (dotnet_wx of a launch), crates/vmmate-switches/src/lib.rs | The list apps/compat/dotnet-wx.json of .NET programs that run without write-or-execute; the list is empty |
| VMMATE_X86_PAUSE_ISB | off | on when unset (inherits VMMATE_SPIN_PARK first, then VMMATE_SPIN_PARK: trimmed 0, ASCII case-insensitive off, or exact yield disables, while =spin leaves x86 on; explicit VMMATE_X86_PAUSE_ISB overrides: exact 1 on, anything else off; commit 15ac01a91b) | =0 (or any value other than exact 1; when unset, VMMATE_SPIN_PARK or VMMATE_SPIN_PARK =0 / off / yield) | crates/vmmate-xtajit/src/lib.rs (pause_isb), crates/vmmate-x86/src/jit/spinwait.rs (spin_park_from) | |
| VMMATE_RENDER_QOS | off | on (commit 70a6fe2ec0; direct NT byte parser disables on trimmed 0 or ASCII case-insensitive off) | =0 (use =0 through the controller, which passes digits only; trimmed ASCII case-insensitive off is accepted only by the direct NT reader; VMMATE_NT_UNFAIR_LOCK=1 keeps the unfair lock alone) | crates/vmmate-nt/src/config.rs (render_qos), crates/vmmate-display/src/renderqos.rs | |

Notes on groups:
- **Removed (2026-12-23): VMMATE_NLS.** The switch and `crates/vmmate-nls` were removed on 2026-12-23; Wine answers those calls.
- **Pipeline prewarm group.** STARTUP_PIPELINES implies STARTUP_COMPILE, which implies PREWARM_CREATE (as before). COLD_COMPILE (on) also implies PREWARM_CREATE. To turn create-time compiles off, set all four to `0`. CREATE_AHEAD needs COMPILE_LOOKAHEAD, and both need VMMATE_PIPELINE_PREWARM (on).
- **D3D12_TARGET_PARK** follows D3D12_NYI2 when unset, so it is on too; `VMMATE_D3D12_TARGET_PARK=0` turns it off alone.
- **Pin tests.** vmmate-d3d and vmmate-gpu read their flipped switches through `crate::allon`. Its test checks that each listed switch reads through it, so a revert fails the test. vmmate-xtajit has the same check for its levers. Every other switch has a test on its parse function with unset on and `0` off.

## NOT READY: off by default

| switch | before | after | kill switch | read at | why |
|---|---|---|---|---|---|
| VMMATE_X86_FALLSB | on (READY) | off | (=1 turns it on) | crates/vmmate-xtajit/src/lib.rs (fallsb: VMMATE_X86_FALLSB=1), crates/vmmate-x86/src/jit/mod.rs (Config::fallsb) | Build fall-through superblocks past conditional branches |
| VMMATE_X86_TSC_SCALE | off | off | (=1 turns it on) | crates/vmmate-xtajit/src/lib.rs:541 | |
| VMMATE_X86_CACHE_UNITS | off (not on main) | off | (=2..6 turns it on: that many live code caches) | crates/vmmate-xtajit/src/lib.rs (cache_units) | Retain full code caches as FIFO units with branch veneers |
| VMMATE_X86_CACHE_RECLAIM | off (not on main) | off | (=1 turns it on) | crates/vmmate-xtajit/src/lib.rs (cache_reclaim) | Unmap retired code caches once all threads leave them |
| VMMATE_X86_T2FUNC_ICALL | (new) | off | (=1 turns it on) | crates/vmmate-xtajit/src/lib.rs (t2func_icall) | Emit indirect call-outs inline inside tier-2 function regions |
| VMMATE_X86_T2FUNC_RET | (new) | off | (=1 turns it on) | crates/vmmate-xtajit/src/lib.rs (t2func_ret) | Emit frame-exiting RET checks inline inside tier-2 function regions |
| VMMATE_X86_PUSHIDX | off (not on main) | off | (=1 turns it on) | crates/vmmate-xtajit/src/lib.rs (push_index) | Lower PUSH and POP using pre-index and post-index memory ops |
| VMMATE_X86_UNFAIR | off (not on main) | off; =1: the translation lock is an os_unfair_lock taken after up to 128 spins (VMMATE_X86_LOCK_SPIN=<n>) | unset or any value but 1 | crates/vmmate-xtajit/src/lib.rs (lock_spin), Config::lock_spin | |
| VMMATE_X86_FLUSH_FAST | off (not on main) | off; =1: an instruction-cache flush whose range holds no tracked translation skips the translation lock (SharedJit::flush_may_matter: smc table, no alias watched, no lock holder overlapping, a seqlock read) | unset or any value but 1 | crates/vmmate-xtajit/src/lib.rs (flush_fast) | |
| VMMATE_X86_UNIT_T2STOP | off (not on main) | x64 on (=0 kills it); i386 off, =1: a hot-entry unit stops at a loop head tier 2 holds (installed, in flight, or still counting its tier2_heat) | x64: =0; i386: unset or any value but 1 | crates/vmmate-xtajit/src/lib.rs, wow.rs (set_unit_t2_stop) | |
| VMMATE_X86_PREFETCH | off (not on main) | off | (=1 turns it on) | crates/vmmate-xtajit/src/lib.rs (prefetch) | Lower x86 prefetch instructions to ARM64 PRFUM hints |
| VMMATE_X86_AFP | off (not on main) | off | (=1 turns it on, only where the host has FEAT_AFP, M4+, and NATIVE_FPCR is off) | crates/vmmate-xtajit/src/lib.rs (afp) | Use FEAT_AFP floating-point modes in generated code |
| VMMATE_X86_SPLIT_ASYM | off (not on main) | off | (=1 turns it on; under SPLIT_LOCK_EXACT, where the host has the stopper's barrier) | crates/vmmate-xtajit/src/lib.rs (split_asym: on_if_1_either), crates/vmmate-x86/src/jit/mod.rs (Config::split_asym, split_dmb), crates/vmmate-x86/src/mem.rs (set_split_asym, all_stopped) | Omit native-return DMBs and issue remote barriers during split-lock stops |
| VMMATE_D3D12_MTL4_HELLO | on (S6, lane only) | off | (=1 turns it on) | crates/vmmate-gpu/src/d12n/glue.rs (probe), crates/vmmate-gpu/src/lib.rs (hello bit) | Record D3D12 command lists natively into Metal 4 command buffers |
| VMMATE_D3D12_MTL4_WORKERS | (new) | off (S6b; unset = 0 workers) | (=auto or =n opts in) | crates/vmmate-gpu/src/d12n/ahead.rs (workers_from) | Enable encode-ahead workers for Metal 4 command buffers |
| VMMATE_LICENCE | (new) | off | (=1 turns it on in a development build, once a licence key is trusted in crates/vmmate-update/src/keys.rs; VMMate's own release always has it, compiled in by VMMATE_LICENSED_BUILD, and ignores the variable) | crates/vmmate-key/src/store.rs (vmmate_key::on, via vmmate_switches::LICENCE) | Licence keys and the trial; copies built from the source have neither |

## Default-on fixes with a kill switch

Strict fixes that ship on, each with an exact =0 kill switch for bisecting.

| switch | before | after | kill switch | read at | what |
|---|---|---|---|---|---|
| VMMATE_X86_FENCE_LITE | (not on main) | on | =0 | crates/vmmate-xtajit/src/lib.rs (fence_lite) | Omit redundant LFENCE/SFENCE barriers under hardware TSO |
| VMMATE_X86_LOCK_INLINE | (not on main) | on | =0 | crates/vmmate-xtajit/src/lib.rs (lock_inline) | Inline LOCK bit-test, NEG, NOT, and misaligned intra-granule atomics |
| VMMATE_X86_LOCK_FATAL | (new) | on | =0 | crates/vmmate-x86/src/jit/fault.rs (init_lock_fatal, fatal_with_lock), crates/vmmate-xtajit/src/suspend.rs (abrt_handler) | End the process with a stderr line and default host crash report on a fatal host signal (SIGABRT, SIGILL, SIGTRAP, unresolved SIGSEGV/SIGBUS) while holding the translation lock |
| VMMATE_BASE_AUTOREFRESH | (not on main) | on for the engine bundled in vmmate.app (=1: any engine) | =0 | crates/vmmate/src/baserefresh.rs (enabled), runtime.rs (autorefresh_on) | Refresh stale bases in the background after an engine update |
| VMMATE_SYSMAX | off | on | =0 | engine/patches/0290 (dlls/win32u/defwnd.c, is_hidden_maximized); forwarded by crates/vmmate/src/policy.rs (passes_through) | Ignore the system command "maximize" for a window that is hidden and already maximized, as Windows does (Chrome and Edge starting maximized) |

## KNOWN-BAD

| switch | default | why |
|---|---|---|

## NEEDS-HARDWARE: off by default

| switch | default | why |
|---|---|---|
| VMMATE_INPUT | Rollout::Next, crates/vmmate/src/rustmods.rs | Route XInput through the native gamepad table |
| VMMATE_FILE_DIALOGS | Rollout::Off, crates/vmmate/src/rustmods.rs | Route Open and Save dialogs to the macOS panel |

## DIAGNOSTIC: never on

Statistics, traces and test knobs: every `*_STATS`, `*_TRACE`, `*_LOG` and `*_DUMP*` switch, VMMATE_AGENT_INTERNET_TEST (controller-only test setting for automated MCP runs; never forwarded to child processes), VMMATE_BOUNDARY_STATS, VMMATE_PRESENT_WHY, VMMATE_D3D_ZOMBIES, VMMATE_GPU_LABELS, VMMATE_GPU_PASSCHECK, VMMATE_GPU_PASS_TIMES, VMMATE_GPUCAPS_NO_ATOMIC64, VMMATE_HITCH_LOG, VMMATE_X86_GIVENUP_CHECK=all and VMMATE_X86_GIVENUP_CHECK_INLINE, VMMATE_X86_BLOCK_SPIN, VMMATE_X86_COUNT_INSNS, VMMATE_X86_COUNT_IND, VMMATE_X86_X87_SPLITS, VMMATE_X86_INTERP_ONLY, VMMATE_MTL_DEBUG_LAYER, VMMATE_D3D_FACE_KEEP, and the `verify` and `log` values of mode switches.

## OPTION: default unchanged

| switch | default | description |
|---|---|---|
| VMMATE_GPU_HOLD_WAITS | off, crates/vmmate-metal/src/hold.rs (enabled) | the second way to wait: commits held on the CPU instead of GPU waits. Not reviewed, never run on a GPU; job mode is off with it |
| VMMATE_X86_T2FUNC_HOT | 4096 | Calls before a function head triggers tier-2 profiling |
| VMMATE_X86_T2FUNC_K | 16 | Invocations profiled per hot function head |
| VMMATE_GPU_KEEPALIVE | off | Spin the GPU to hold clock speed at higher power |
| VMMATE_DESKTOP_SCALE | pixel | Choose pixel or point desktop scaling for D3D programs |
| VMMATE_D3D9_MSAA | app's choice | Override D3D9 multisample anti-aliasing quality level |
| VMMATE_D3D12_PARALLEL | 1 (on) | Select the D3D12 command drain mode |
| VMMATE_SKIP_DRAW | off | Skip draws whose pipeline is not ready to avoid stalls |
| VMMATE_X86_EXACT_DE | off | Compute exact denormal flags per operation |
| VMMATE_X86_X87_FZ, VMMATE_X86_TSO, VMMATE_X86_TSO_VEC | today's modes | Memory-order and floating-point precision modes |
| VMMATE_NT_YIELD_PARK_MAX_US, VMMATE_NT_YIELD_PARK_WORK_US | 400, 20 | Maximum park duration and backoff reset pause for yield parking |
| VMMATE_NT_OFF | unset | Comma-separated kill-switch list for default-on NT features and syscalls |
| VMMATE_MALLOC_SPACE | off | Allocator space-for-speed trade-off |
| VMMATE_X86_SIGCHAIN, VMMATE_X86_UNIXCALL=1 | off | Fallback switches to restore legacy paths |
| VMMATE_SRV_SAVE_TEXT, VMMATE_SRV_SAVE_SYNC | off | Registry save format and synchronization timing |
| VMMATE_DWM | on (`0` for programs whose profile has `dwm:off`) | Report desktop composition as on or off to a program |
| VMMATE_PLACEMENT | off (`work` for programs whose profile has `placement:work`) | Report window placement relative to the work area to a program |
| VMMATE_MATH_SAFE | off (fast math; x != x / x == x and the ftoi/ftou NaN checks tested by their bits, x1.004 GPU time) | Enable full IEEE shader math mode instead of fast math |

## Runtime-only controls

Direct-spelling runtime controls read locally in engine or provider code.

| switch | default | kill switch | read at |
|---|---|---|---|
| VMMATE_X86_CARRIER_REC | on (exact 0 disables; process logs show it on with NZCV_CARRIER and FEAT_FlagM, while actual use also needs active state records and FLAGS2 with a pending or kept form at RET; VMMATE_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (carrier_rec: on_unless_0) |
| VMMATE_X86_BCOND_EXACT | on (exact B.cond retargeting in Jit::patch_slot; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (bcond_exact: on_unless_0) |
| VMMATE_X86_RET_HOIST | on (hoist ring_pop before state_canon and inline carrier_out in Op::Ret; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (ret_hoist: on_unless_0) |
| VMMATE_X86_STUB_MAT | on (pure-ARM64 stub_materialize fast path; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (stub_mat: on_unless_0) |
| VMMATE_X86_LEAF_POLL | on (backward BL to strict pure_ret_leaf skips entry poll; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (leaf_poll: on_unless_0) |
| VMMATE_X86_IC_MISS_TRIM | on (trim filled-IC miss path and omit dead bits32 EC_MAP check; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (ic_miss_trim: on_unless_0) |
| VMMATE_X86_IC_CALLINL | on (guarded monomorphic-IC leaf inlining at hot CallInd sites; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (ic_callinl: on_unless_0) |
| VMMATE_X86_IC_CALLINL_DEOPT | 64 (u32 trimmed per-site J4 guard-miss deopt threshold; unset or non-numeric falls back to 64, capped at 1<<30; VMMATE_X86_ spelling only) | =0 (disables deopt only) | crates/vmmate-xtajit/src/lib.rs (ic_callinl_deopt) |
| VMMATE_D3D_CS_SPIN_US | 4 (u64 microseconds for Spin::Short; unset or unparseable falls back to 4, capped at 200; VMMATE_ spelling only) | =0 (parks in short mode) | crates/vmmate-d3d-ndll/src/ctx/cs.rs (spin_mode); forwarded by crates/vmmate/src/runtime.rs |
| VMMATE_X86_TC_TIERUP | on (x64 translation-cache tier-up in process_jit; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (process_jit: set_tc_tierup) |
| VMMATE_X86_NAN_DEFER | on (deferred x86 NaN checking runs; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (nan_defer) |
| VMMATE_X86_INLINE_EC | on for x64 (inline ARM64EC transition path; overridden off on i386 in wow.rs; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (inline_ec), crates/vmmate-xtajit/src/wow.rs (inline_ec = false) |
| VMMATE_X86_NDLL_DIRECT | on (i386 bound native DLL entries; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (direct_native) |
| VMMATE_X86_NDLL_DIRECT_CONT | on (i386 bound native DLL continuation path; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (direct_continue) |
| VMMATE_X86_X64_HEAP | on (x64 heap import fast path; VMMATE_X86_ spelling only) | =0 | crates/vmmate-xtajit/src/lib.rs (x64_heap) |
