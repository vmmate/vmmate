//! Per-call trace of the Direct3D 9 COM objects, for finding out what a hooking tool
//! does with our d3d9.
//!
//! `VMMATE_D3D9_TRACE=1`, x86-64 build only (there a caller's return address is its own x64
//! code, so the calling module is known): every vtable slot of the IDirect3D9Ex, device and
//! swap chain types, and of the surfaces, textures, buffers, state blocks, queries and
//! declarations they hand out, is pointed at a trampoline that records the call (method,
//! calling module + offset, the first ten arguments) and, for calls it logs, swaps the return
//! address for a stub that logs the result (rax) and returns to the caller. The first
//! `PER_KEY` calls of each (method, calling module) are logged (more for modules whose name
//! contains "overlay"), as `tr9 <iface>.<method> <module>+<off> a=[..] -> <rax>`; QueryInterface
//! lines carry the IID. Off: nothing is patched (one env read per object creation).
//!
//! Diagnostic only: the trampolines have no unwind info (an exception unwinding through a
//! traced call would not find its way), which is fine for COM methods that do not throw.

#[cfg(target_arch = "x86_64")]
pub(crate) use imp::{created, object};

#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn object(_: *mut core::ffi::c_void, _: Kind) {}
#[cfg(not(target_arch = "x86_64"))]
pub(crate) fn created(_: &str) {}

/// UTC time of day `hh:mm:ss.mmm` (to line trace lines up with other logs, e.g. the overlay's).
#[cfg_attr(
    not(target_arch = "x86_64"),
    allow(dead_code, reason = "the x86-64 build's")
)]
fn utc() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let s = t.as_secs() % 86400;
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        s / 3600,
        s / 60 % 60,
        s % 60,
        t.subsec_millis()
    )
}

/// The interface type an object is traced as (its vtable's slot names).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[cfg_attr(
    not(target_arch = "x86_64"),
    allow(dead_code, reason = "the x86-64 build's")
)]
pub(crate) enum Kind {
    D3d9,
    Device,
    SwapChain,
    Surface,
    Texture,
    Buffer,
    StateBlock,
    Query,
    Decl,
}

#[cfg(target_arch = "x86_64")]
mod imp {
    use super::Kind;
    use core::ffi::c_void;
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
    use std::sync::{Mutex, OnceLock};

    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        GetModuleFileNameW, GetModuleHandleExW,
    };
    use windows_core::PCWSTR;

    use crate::com::log_line;

    const GROUPS: usize = 16;
    const SLOTS: usize = 160;
    const ENTRIES: usize = GROUPS * SLOTS;
    /// Calls logged per (method, calling module); overlay modules get more.
    const PER_KEY: u32 = 6;
    const PER_KEY_OVERLAY: u32 = 400;

    const D3D9: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "RegisterSoftwareDevice",
        "GetAdapterCount",
        "GetAdapterIdentifier",
        "GetAdapterModeCount",
        "EnumAdapterModes",
        "GetAdapterDisplayMode",
        "CheckDeviceType",
        "CheckDeviceFormat",
        "CheckDeviceMultiSampleType",
        "CheckDepthStencilMatch",
        "CheckDeviceFormatConversion",
        "GetDeviceCaps",
        "GetAdapterMonitor",
        "CreateDevice",
        "GetAdapterModeCountEx",
        "EnumAdapterModesEx",
        "GetAdapterDisplayModeEx",
        "CreateDeviceEx",
        "GetAdapterLUID",
    ];
    const DEVICE: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "TestCooperativeLevel",
        "GetAvailableTextureMem",
        "EvictManagedResources",
        "GetDirect3D",
        "GetDeviceCaps",
        "GetDisplayMode",
        "GetCreationParameters",
        "SetCursorProperties",
        "SetCursorPosition",
        "ShowCursor",
        "CreateAdditionalSwapChain",
        "GetSwapChain",
        "GetNumberOfSwapChains",
        "Reset",
        "Present",
        "GetBackBuffer",
        "GetRasterStatus",
        "SetDialogBoxMode",
        "SetGammaRamp",
        "GetGammaRamp",
        "CreateTexture",
        "CreateVolumeTexture",
        "CreateCubeTexture",
        "CreateVertexBuffer",
        "CreateIndexBuffer",
        "CreateRenderTarget",
        "CreateDepthStencilSurface",
        "UpdateSurface",
        "UpdateTexture",
        "GetRenderTargetData",
        "GetFrontBufferData",
        "StretchRect",
        "ColorFill",
        "CreateOffscreenPlainSurface",
        "SetRenderTarget",
        "GetRenderTarget",
        "SetDepthStencilSurface",
        "GetDepthStencilSurface",
        "BeginScene",
        "EndScene",
        "Clear",
        "SetTransform",
        "GetTransform",
        "MultiplyTransform",
        "SetViewport",
        "GetViewport",
        "SetMaterial",
        "GetMaterial",
        "SetLight",
        "GetLight",
        "LightEnable",
        "GetLightEnable",
        "SetClipPlane",
        "GetClipPlane",
        "SetRenderState",
        "GetRenderState",
        "CreateStateBlock",
        "BeginStateBlock",
        "EndStateBlock",
        "SetClipStatus",
        "GetClipStatus",
        "GetTexture",
        "SetTexture",
        "GetTextureStageState",
        "SetTextureStageState",
        "GetSamplerState",
        "SetSamplerState",
        "ValidateDevice",
        "SetPaletteEntries",
        "GetPaletteEntries",
        "SetCurrentTexturePalette",
        "GetCurrentTexturePalette",
        "SetScissorRect",
        "GetScissorRect",
        "SetSoftwareVertexProcessing",
        "GetSoftwareVertexProcessing",
        "SetNPatchMode",
        "GetNPatchMode",
        "DrawPrimitive",
        "DrawIndexedPrimitive",
        "DrawPrimitiveUP",
        "DrawIndexedPrimitiveUP",
        "ProcessVertices",
        "CreateVertexDeclaration",
        "SetVertexDeclaration",
        "GetVertexDeclaration",
        "SetFVF",
        "GetFVF",
        "CreateVertexShader",
        "SetVertexShader",
        "GetVertexShader",
        "SetVertexShaderConstantF",
        "GetVertexShaderConstantF",
        "SetVertexShaderConstantI",
        "GetVertexShaderConstantI",
        "SetVertexShaderConstantB",
        "GetVertexShaderConstantB",
        "SetStreamSource",
        "GetStreamSource",
        "SetStreamSourceFreq",
        "GetStreamSourceFreq",
        "SetIndices",
        "GetIndices",
        "CreatePixelShader",
        "SetPixelShader",
        "GetPixelShader",
        "SetPixelShaderConstantF",
        "GetPixelShaderConstantF",
        "SetPixelShaderConstantI",
        "GetPixelShaderConstantI",
        "SetPixelShaderConstantB",
        "GetPixelShaderConstantB",
        "DrawRectPatch",
        "DrawTriPatch",
        "DeletePatch",
        "CreateQuery",
        "SetConvolutionMonoKernel",
        "ComposeRects",
        "PresentEx",
        "GetGPUThreadPriority",
        "SetGPUThreadPriority",
        "WaitForVBlank",
        "CheckResourceResidency",
        "SetMaximumFrameLatency",
        "GetMaximumFrameLatency",
        "CheckDeviceState",
        "CreateRenderTargetEx",
        "CreateOffscreenPlainSurfaceEx",
        "CreateDepthStencilSurfaceEx",
        "ResetEx",
        "GetDisplayModeEx",
    ];
    const SWAPCHAIN: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "Present",
        "GetFrontBufferData",
        "GetBackBuffer",
        "GetRasterStatus",
        "GetDisplayMode",
        "GetDevice",
        "GetPresentParameters",
        "GetLastPresentCount",
        "GetPresentStats",
        "GetDisplayModeEx",
    ];
    const SURFACE: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetDevice",
        "SetPrivateData",
        "GetPrivateData",
        "FreePrivateData",
        "SetPriority",
        "GetPriority",
        "PreLoad",
        "GetType",
        "GetContainer",
        "GetDesc",
        "LockRect",
        "UnlockRect",
        "GetDC",
        "ReleaseDC",
    ];
    const TEXTURE: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetDevice",
        "SetPrivateData",
        "GetPrivateData",
        "FreePrivateData",
        "SetPriority",
        "GetPriority",
        "PreLoad",
        "GetType",
        "SetLOD",
        "GetLOD",
        "GetLevelCount",
        "SetAutoGenFilterType",
        "GetAutoGenFilterType",
        "GenerateMipSubLevels",
        "GetLevelDesc",
        "GetSurfaceLevel",
        "LockRect",
        "UnlockRect",
        "AddDirtyRect",
    ];
    const BUFFER: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetDevice",
        "SetPrivateData",
        "GetPrivateData",
        "FreePrivateData",
        "SetPriority",
        "GetPriority",
        "PreLoad",
        "GetType",
        "Lock",
        "Unlock",
        "GetDesc",
    ];
    const STATEBLOCK: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetDevice",
        "Capture",
        "Apply",
    ];
    const QUERY: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetDevice",
        "GetType",
        "GetDataSize",
        "Issue",
        "GetData",
    ];
    const DECL: &[&str] = &[
        "QueryInterface",
        "AddRef",
        "Release",
        "GetDevice",
        "GetDeclaration",
    ];

    impl Kind {
        fn names(self) -> &'static [&'static str] {
            match self {
                Kind::D3d9 => D3D9,
                Kind::Device => DEVICE,
                Kind::SwapChain => SWAPCHAIN,
                Kind::Surface => SURFACE,
                Kind::Texture => TEXTURE,
                Kind::Buffer => BUFFER,
                Kind::StateBlock => STATEBLOCK,
                Kind::Query => QUERY,
                Kind::Decl => DECL,
            }
        }
        fn label(self) -> &'static str {
            match self {
                Kind::D3d9 => "IDirect3D9Ex",
                Kind::Device => "Device9",
                Kind::SwapChain => "SwapChain9",
                Kind::Surface => "Surface9",
                Kind::Texture => "Texture9",
                Kind::Buffer => "Buffer9",
                Kind::StateBlock => "StateBlock9",
                Kind::Query => "Query9",
                Kind::Decl => "Decl9",
            }
        }
        /// Methods that hand out another object: (slot, out-pointer argument, its kind).
        fn outs(self) -> &'static [(usize, usize, Kind)] {
            match self {
                Kind::D3d9 => &[(16, 6, Kind::Device), (20, 7, Kind::Device)],
                Kind::Device => &[
                    (13, 2, Kind::SwapChain),
                    (14, 2, Kind::SwapChain),
                    (18, 4, Kind::Surface),
                    (23, 7, Kind::Texture),
                    (26, 5, Kind::Buffer),
                    (27, 5, Kind::Buffer),
                    (28, 7, Kind::Surface),
                    (29, 7, Kind::Surface),
                    (36, 5, Kind::Surface),
                    (38, 2, Kind::Surface),
                    (40, 1, Kind::Surface),
                    (59, 2, Kind::StateBlock),
                    (61, 1, Kind::StateBlock),
                    (86, 2, Kind::Decl),
                    (91, 2, Kind::Decl),
                    (106, 2, Kind::Decl),
                    (118, 2, Kind::Query),
                    (129, 7, Kind::Surface),
                    (130, 5, Kind::Surface),
                    (131, 7, Kind::Surface),
                ],
                Kind::SwapChain => &[(5, 3, Kind::Surface)],
                Kind::Texture => &[(18, 2, Kind::Surface)],
                _ => &[],
            }
        }
    }

    fn enabled() -> bool {
        static ON: AtomicU8 = AtomicU8::new(0);
        match ON.load(Ordering::Relaxed) {
            0 => {
                let on = std::env::var_os("VMMATE_D3D9_TRACE").is_some_and(|v| v != "0");
                ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
                if on {
                    log_line("tr9: Direct3D 9 call trace on (VMMATE_D3D9_TRACE)");
                }
                on
            }
            v => v == 2,
        }
    }

    // SAFETY (the asm): `vmmate_tr9_table` is ENTRIES 16-byte entries `mov eax, <entry>; jmp
    // common` (position-independent: an inline hooker that relocates the first instruction
    // keeps it working); the common stub saves the four argument registers and
    // xmm0-3 in a 16-byte aligned frame with the Win64 home space, asks `enter` for the original
    // method (and lets it swap the caller's return address), restores everything and jumps to
    // the original with the caller's stack exactly as it was. `vmmate_tr9_ret` is where a logged
    // call returns: it keeps rax/rdx/xmm0, asks `leave` for the caller's real return address and
    // returns there.
    core::arch::global_asm!(
        ".text",
        ".p2align 4",
        ".globl vmmate_tr9_table",
        "vmmate_tr9_table:",
        ".set vmmate_tr9_i, 0",
        ".rept {n}",
        ".p2align 4",
        "mov eax, vmmate_tr9_i",
        "jmp vmmate_tr9_common",
        ".set vmmate_tr9_i, vmmate_tr9_i + 1",
        ".endr",
        ".p2align 4",
        "vmmate_tr9_common:",
        "push rcx",
        "push rdx",
        "push r8",
        "push r9",
        "sub rsp, 104",
        "movdqu [rsp+32], xmm0",
        "movdqu [rsp+48], xmm1",
        "movdqu [rsp+64], xmm2",
        "movdqu [rsp+80], xmm3",
        "mov rcx, rax",
        "lea rdx, [rsp+104]",
        "call {enter}",
        "movdqu xmm0, [rsp+32]",
        "movdqu xmm1, [rsp+48]",
        "movdqu xmm2, [rsp+64]",
        "movdqu xmm3, [rsp+80]",
        "add rsp, 104",
        "pop r9",
        "pop r8",
        "pop rdx",
        "pop rcx",
        "jmp rax",
        ".globl vmmate_tr9_ret",
        "vmmate_tr9_ret:",
        "sub rsp, 8",
        "push rax",
        "push rdx",
        "sub rsp, 56",
        "movdqu [rsp+32], xmm0",
        "mov rcx, rax",
        "call {leave}",
        "movdqu xmm0, [rsp+32]",
        "add rsp, 56",
        "pop rdx",
        "mov [rsp+8], rax",
        "pop rax",
        "ret",
        n = const ENTRIES,
        enter = sym enter,
        leave = sym leave,
    );

    unsafe extern "C" {
        static vmmate_tr9_table: u8;
        fn vmmate_tr9_ret();
    }

    fn table() -> usize {
        // only the address of the asm table is taken (no read: no unsafe needed)
        &raw const vmmate_tr9_table as usize
    }

    /// The original method of each entry (group * SLOTS + slot).
    static ORIG: [AtomicUsize; ENTRIES] = [const { AtomicUsize::new(0) }; ENTRIES];

    struct Group {
        vtbl: usize,
        kind: Kind,
    }

    #[derive(Default)]
    struct State {
        groups: Vec<Group>,
        /// Calls seen per (entry, calling module base).
        seen: HashMap<(usize, usize), u32>,
        /// Loaded module ranges: (base, end, name).
        mods: Vec<(usize, usize, String)>,
    }

    fn state() -> &'static Mutex<State> {
        static S: OnceLock<Mutex<State>> = OnceLock::new();
        S.get_or_init(|| Mutex::new(State::default()))
    }

    struct Pending {
        ret: usize,
        entry: usize,
        caller: String,
        args: [usize; 10],
        extra: String,
    }

    thread_local! {
        static STACK: RefCell<Vec<Pending>> = const { RefCell::new(Vec::new()) };
    }

    /// Traces `iface` (an object of ours whose first word is its vtable) as `kind`: once per
    /// vtable, every slot is pointed at its trampoline.
    pub(crate) fn object(iface: *mut c_void, kind: Kind) {
        use windows::Win32::System::Memory::{
            PAGE_EXECUTE_READWRITE, PAGE_PROTECTION_FLAGS, VirtualProtect,
        };
        if iface.is_null() || !enabled() {
            return;
        }
        let Ok(mut st) = state().lock() else { return };
        // SAFETY: the interface pointer's first word is its vtable (ours, static).
        let vtbl = unsafe { *(iface as *const usize) };
        if st.groups.iter().any(|g| g.vtbl == vtbl) || st.groups.len() >= GROUPS {
            return;
        }
        let g = st.groups.len();
        st.groups.push(Group { vtbl, kind });
        let n = kind.names().len().min(SLOTS);
        let mut old = PAGE_PROTECTION_FLAGS(0);
        // SAFETY: the vtable's n slots (n = the interface's method count); made writable
        // around the stores, restored after.
        unsafe {
            if VirtualProtect(
                vtbl as *const c_void,
                n * 8,
                PAGE_EXECUTE_READWRITE,
                &mut old,
            )
            .is_err()
            {
                return;
            }
            for i in 0..n {
                let slot = AtomicUsize::from_ptr((vtbl + i * 8) as *mut usize);
                ORIG[g * SLOTS + i].store(slot.load(Ordering::Acquire), Ordering::Release);
                slot.store(table() + 16 * (g * SLOTS + i), Ordering::Release);
            }
            let mut tmp = PAGE_PROTECTION_FLAGS(0);
            let _ = VirtualProtect(vtbl as *const c_void, n * 8, old, &mut tmp);
        }
        log_line(&format!(
            "tr9: {} tracing {} vtable {vtbl:#x} ({n} slots)",
            super::utc(),
            kind.label()
        ));
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn RtlCaptureStackBackTrace(
            skip: u32,
            count: u32,
            frames: *mut *mut c_void,
            hash: *mut u32,
        ) -> u16;
    }

    /// Logs who made a Direct3D 9 object (`what`, e.g. "Direct3DCreate9Ex"): the UTC time and
    /// the calling modules (up to 8 frames above us), so a hooker's wrapper shows up in the chain.
    pub(crate) fn created(what: &str) {
        if !enabled() {
            return;
        }
        let mut frames = [core::ptr::null_mut::<c_void>(); 10];
        // SAFETY: our buffer of 10 frames.
        let n =
            unsafe { RtlCaptureStackBackTrace(1, 10, frames.as_mut_ptr(), core::ptr::null_mut()) }
                as usize;
        let Ok(mut st) = state().lock() else { return };
        let chain: Vec<String> = frames[..n.min(10)]
            .iter()
            .map(|&f| {
                let (b, name) = module_of(&mut st, f as usize);
                format!("{name}+{:#x}", (f as usize).wrapping_sub(b))
            })
            .collect();
        drop(st);
        log_line(&format!(
            "tr9: {} {what} from {}",
            super::utc(),
            chain.join(" < ")
        ));
    }

    fn module_of(st: &mut State, addr: usize) -> (usize, String) {
        if let Some((b, _, n)) = st.mods.iter().find(|m| addr >= m.0 && addr < m.1) {
            return (*b, n.clone());
        }
        let mut h = HMODULE::default();
        // SAFETY: FROM_ADDRESS takes the address as the name argument.
        let ok = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS
                    | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                PCWSTR(addr as *const u16),
                &mut h,
            )
        };
        if ok.is_err() || h.0.is_null() {
            return (0, format!("?{addr:#x}"));
        }
        let base = h.0 as usize;
        let mut buf = [0u16; 260];
        // SAFETY: a loaded module and our buffer.
        let n = unsafe { GetModuleFileNameW(Some(h), &mut buf) } as usize;
        let full = String::from_utf16_lossy(&buf[..n.min(buf.len())]);
        let name = full.rsplit('\\').next().unwrap_or("").to_ascii_lowercase();
        // SAFETY: a mapped PE image: e_lfanew at 0x3c, SizeOfImage at +0x50 of the NT headers.
        let size = unsafe {
            let nt = base + *((base + 0x3c) as *const u32) as usize;
            *((nt + 0x50) as *const u32) as usize
        };
        st.mods.push((base, base + size, name.clone()));
        (base, name)
    }

    fn guid(p: usize) -> String {
        if p == 0 {
            return "null".into();
        }
        // SAFETY: QueryInterface's riid points at a GUID.
        let g = unsafe { *(p as *const windows_core::GUID) };
        format!("{g:?}")
    }

    /// The trampoline's entry: `entry` = its index (group * SLOTS + slot),
    /// `frame` = [r9, r8, rdx, rcx, return address, home space x4, stack arguments..].
    /// Returns the original method.
    unsafe extern "C" fn enter(entry: usize, frame: *mut usize) -> usize {
        if entry >= ENTRIES {
            std::process::abort();
        }
        let orig = ORIG[entry].load(Ordering::Acquire);
        // SAFETY: frame is the stub's saved-register area on the caller's stack; the caller
        // passed at least as many arguments as the method takes (only those are read for
        // methods that have them, the rest are whatever the stack holds: logged, not used).
        unsafe {
            let ret = *frame.add(4);
            let args = [
                *frame.add(3),
                *frame.add(2),
                *frame.add(1),
                *frame,
                *frame.add(9),
                *frame.add(10),
                *frame.add(11),
                *frame.add(12),
                *frame.add(13),
                *frame.add(14),
            ];
            let Ok(mut st) = state().lock() else {
                return orig;
            };
            let (g, slot) = (entry / SLOTS, entry % SLOTS);
            let Some(kind) = st.groups.get(g).map(|g| g.kind) else {
                return orig;
            };
            let (base, name) = module_of(&mut st, ret);
            let n = st.seen.entry((entry, base)).or_insert(0);
            *n += 1;
            let count = *n;
            let limit = if name.contains("overlay") {
                PER_KEY_OVERLAY
            } else {
                PER_KEY
            };
            let out = kind.outs().iter().any(|o| o.0 == slot);
            let log = count <= limit || count.is_power_of_two();
            if !log && !out {
                return orig;
            }
            drop(st);
            let extra = if slot == 0 {
                guid(args[1])
            } else {
                String::new()
            };
            let caller = format!("{name}+{:#x}#{count}", ret.wrapping_sub(base));
            STACK.with(|s| {
                s.borrow_mut().push(Pending {
                    ret,
                    entry,
                    caller: if log { caller } else { String::new() },
                    args,
                    extra,
                })
            });
            *frame.add(4) = vmmate_tr9_ret as *const () as usize;
        }
        orig
    }

    /// A logged call returned with `rax`: log it, trace an object it handed out; the caller's
    /// real return address.
    unsafe extern "C" fn leave(rax: usize) -> usize {
        let Some(p) = STACK.with(|s| s.borrow_mut().pop()) else {
            // cannot happen (every swapped return address has its entry)
            std::process::abort();
        };
        let (g, slot) = (p.entry / SLOTS, p.entry % SLOTS);
        let kind = state()
            .lock()
            .ok()
            .and_then(|st| st.groups.get(g).map(|g| g.kind));
        if let Some(kind) = kind {
            let mut made = 0usize;
            if (rax as u32 as i32) >= 0
                && let Some(&(_, arg, k)) = kind.outs().iter().find(|o| o.0 == slot)
                && p.args[arg] != 0
            {
                // SAFETY: the method succeeded and wrote its out pointer.
                made = unsafe { *(p.args[arg] as *const usize) };
                object(made as *mut c_void, k);
            }
            if slot == 0 && (rax as u32 as i32) >= 0 && p.args[2] != 0 {
                // SAFETY: QueryInterface succeeded and wrote ppv.
                made = unsafe { *(p.args[2] as *const usize) };
            }
            if !p.caller.is_empty() {
                let m = kind.names().get(slot).copied().unwrap_or("?");
                let a: Vec<String> = p.args.iter().map(|a| format!("{a:x}")).collect();
                log_line(&format!(
                    "tr9 {}.{m} {} a=[{}] {} -> {:#x}{}",
                    kind.label(),
                    p.caller,
                    a.join(","),
                    p.extra,
                    rax,
                    if made != 0 {
                        format!(" obj {made:#x}")
                    } else {
                        String::new()
                    }
                ));
            }
        }
        p.ret
    }
}
