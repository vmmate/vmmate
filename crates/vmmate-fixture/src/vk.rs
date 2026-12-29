//! `--vk [fifo|immediate|mailbox] [rgb10a2|bgr10a2|rgba16f|rgba16f-linear]`: a Vulkan swapchain on window
//! "vmmate vk" (gfx-v2, e2e `vk-desktop`), cleared to red (255, 0, 0) with
//! `vkCmdClearColorImage` and presented continuously (FIFO unless asked otherwise);
//! `C:\vmmate\vk-<mode>.txt` gets the device, the swapchain's format, present mode and image
//! count, the surface's formats, and the frames presented after about a second. With a format
//! (gfx-v3: 10-bit and half-float swapchains were black under the presenter) the swapchain has
//! that format (an error when the surface does not offer it), the clear is orange (1.0, 0.5, 0.0)
//! so a channel swap or a wrong sRGB encode shows (`rgba16f` is `VK_COLOR_SPACE_SRGB_NONLINEAR_KHR`,
//! shown as stored; `rgba16f-linear` is `VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT` through
//! `VK_EXT_swapchain_colorspace`, linear light sRGB-encoded on the way, gfx-v3b), and the report is
//! `C:\vmmate\vk-<mode>-<format>.txt`. No shaders and no memory allocation: only the loader (vulkan-1.dll, through
//! `vkGetInstanceProcAddr`), a surface, a device, a swapchain and transfer clears, so a black
//! window is a presentation fault, never a rendering one. Red rather than a grey shows a red /
//! blue swap on the way to the screen.

use std::ffi::{CString, c_void};
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

type Handle = *mut c_void; // dispatchable handles
type Nd = u64; // non-dispatchable handles
type Pfn = unsafe extern "system" fn();

#[repr(C)]
struct AppInfo {
    s_type: u32,
    next: *const c_void,
    app_name: *const u8,
    app_version: u32,
    engine_name: *const u8,
    engine_version: u32,
    api_version: u32,
}
#[repr(C)]
struct InstanceInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    app: *const AppInfo,
    layer_count: u32,
    layers: *const *const u8,
    ext_count: u32,
    exts: *const *const u8,
}
#[repr(C)]
struct Win32SurfaceInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    hinstance: isize,
    hwnd: isize,
}
#[repr(C)]
struct QueueInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    family: u32,
    count: u32,
    priorities: *const f32,
}
#[repr(C)]
struct DeviceInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    queue_count: u32,
    queues: *const QueueInfo,
    layer_count: u32,
    layers: *const *const u8,
    ext_count: u32,
    exts: *const *const u8,
    features: *const c_void,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct Caps {
    min_images: u32,
    max_images: u32,
    current: [u32; 2],
    min_extent: [u32; 2],
    max_extent: [u32; 2],
    max_layers: u32,
    transforms: u32,
    current_transform: u32,
    alpha: u32,
    usage: u32,
}
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct SurfaceFormat {
    format: u32,
    color_space: u32,
}
#[repr(C)]
struct SwapchainInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    surface: Nd,
    min_images: u32,
    format: u32,
    color_space: u32,
    extent: [u32; 2],
    layers: u32,
    usage: u32,
    sharing: u32,
    family_count: u32,
    families: *const u32,
    transform: u32,
    alpha: u32,
    present_mode: u32,
    clipped: u32,
    old: Nd,
}
#[repr(C)]
struct PoolInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    family: u32,
}
#[repr(C)]
struct CbAllocInfo {
    s_type: u32,
    next: *const c_void,
    pool: Nd,
    level: u32,
    count: u32,
}
#[repr(C)]
struct CbBegin {
    s_type: u32,
    next: *const c_void,
    flags: u32,
    inheritance: *const c_void,
}
#[repr(C)]
#[derive(Clone, Copy)]
struct Range {
    aspect: u32,
    base_level: u32,
    levels: u32,
    base_layer: u32,
    layers: u32,
}
#[repr(C)]
struct ImageBarrier {
    s_type: u32,
    next: *const c_void,
    src_access: u32,
    dst_access: u32,
    old_layout: u32,
    new_layout: u32,
    src_family: u32,
    dst_family: u32,
    image: Nd,
    range: Range,
}
#[repr(C)]
struct SimpleInfo {
    s_type: u32,
    next: *const c_void,
    flags: u32,
}
#[repr(C)]
struct SubmitInfo {
    s_type: u32,
    next: *const c_void,
    wait_count: u32,
    waits: *const Nd,
    wait_stages: *const u32,
    cb_count: u32,
    cbs: *const Handle,
    signal_count: u32,
    signals: *const Nd,
}
#[repr(C)]
struct PresentInfo {
    s_type: u32,
    next: *const c_void,
    wait_count: u32,
    waits: *const Nd,
    swapchain_count: u32,
    swapchains: *const Nd,
    indices: *const u32,
    results: *mut i32,
}

const FORMAT_B8G8R8A8_UNORM: u32 = 44;
const FORMAT_R8G8B8A8_UNORM: u32 = 37;
const COLOR_SPACE_SRGB_NONLINEAR: u32 = 0;
const COLOR_SPACE_EXTENDED_SRGB_LINEAR: u32 = 1_000_104_002;
/// `--vk <mode> <format>`: the wide formats a swapchain may have (MoltenVK offers them), with
/// their colour space.
const WIDE_FORMATS: [(&str, u32, u32); 4] = [
    // VK_FORMAT_A2B10G10R10_UNORM_PACK32 (MTLPixelFormatRGB10A2Unorm)
    ("rgb10a2", 64, COLOR_SPACE_SRGB_NONLINEAR),
    // VK_FORMAT_A2R10G10B10_UNORM_PACK32 (MTLPixelFormatBGR10A2Unorm)
    ("bgr10a2", 58, COLOR_SPACE_SRGB_NONLINEAR),
    // VK_FORMAT_R16G16B16A16_SFLOAT (MTLPixelFormatRGBA16Float)
    ("rgba16f", 97, COLOR_SPACE_SRGB_NONLINEAR),
    ("rgba16f-linear", 97, COLOR_SPACE_EXTENDED_SRGB_LINEAR),
];
const LAYOUT_UNDEFINED: u32 = 0;
const LAYOUT_TRANSFER_DST: u32 = 7;
const LAYOUT_PRESENT: u32 = 1_000_001_002;
const STAGE_TOP: u32 = 0x1;
const STAGE_TRANSFER: u32 = 0x1000;
const STAGE_BOTTOM: u32 = 0x2000;
const ACCESS_TRANSFER_WRITE: u32 = 0x1000;
const USAGE_TRANSFER_DST: u32 = 0x2;
const USAGE_COLOR_ATTACHMENT: u32 = 0x10;
const IGNORED: u32 = !0;

extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: standard window procedure.
    unsafe {
        if m == WM_DESTROY {
            PostQuitMessage(0);
            return LRESULT(0);
        }
        DefWindowProcW(h, m, w, l)
    }
}

/// `C:\vmmate\vk-<tag>.txt` (`tag`: the mode, and the format when one was asked for): one
/// file per run kind, so a test running several in one environment never reads an earlier
/// run's report.
fn report(tag: &str, text: &str) {
    let _ = std::fs::create_dir_all("C:\\vmmate");
    let _ = std::fs::write(format!("C:\\vmmate\\vk-{tag}.txt"), text);
}

/// `--vk [mode] [format]`.
pub fn run(mode: &str, format: Option<&str>) -> i32 {
    let tag = format.map_or_else(|| mode.to_string(), |f| format!("{mode}-{f}"));
    let wanted = match format {
        None => Ok(None),
        Some(f) => WIDE_FORMATS
            .iter()
            .find(|(n, ..)| *n == f)
            .map(|&(_, v, cs)| Some((v, cs)))
            .ok_or_else(|| format!("unknown format {f}")),
    };
    match wanted.and_then(|w| go(mode, w, &tag)) {
        Ok(c) => c,
        Err(e) => {
            report(
                &tag,
                &format!("{{\"error\":\"{}\"}}\n", e.replace('"', "'")),
            );
            3
        }
    }
}

/// `vkGetInstanceProcAddr` as a typed function (used inside `go`'s unsafe block: the
/// loader's entry point, and the signature is the Vulkan one for that name).
macro_rules! pfn {
    ($gipa:expr, $inst:expr, $name:literal, $ty:ty) => {{
        let n = concat!($name, "\0");
        match $gipa($inst, n.as_ptr()) {
            Some(f) => std::mem::transmute::<Pfn, $ty>(f),
            None => return Err(format!("no {}", $name)),
        }
    }};
}

fn check(what: &str, r: i32) -> std::result::Result<(), String> {
    if r < 0 {
        Err(format!("{what} failed: {r}"))
    } else {
        Ok(())
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "one straight-line Vulkan setup and frame loop"
)]
fn go(mode: &str, wanted: Option<(u32, u32)>, tag: &str) -> std::result::Result<i32, String> {
    // SAFETY: Win32 and Vulkan calls with valid arguments on objects of this process; every
    // struct is laid out as the Vulkan headers declare it.
    unsafe {
        let inst = GetModuleHandleW(None).map_err(|e| e.to_string())?;
        let class = w!("VmmateVk");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("vmmate vk"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            140,
            140,
            480,
            360,
            None,
            None,
            Some(inst.into()),
            None,
        )
        .map_err(|e| e.to_string())?;
        let lib = LoadLibraryW(w!("vulkan-1.dll")).map_err(|e| format!("vulkan-1.dll: {e}"))?;
        type Gipa = unsafe extern "system" fn(Handle, *const u8) -> Option<Pfn>;
        let gipa: Gipa = match GetProcAddress(lib, s!("vkGetInstanceProcAddr")) {
            Some(f) => std::mem::transmute::<unsafe extern "system" fn() -> isize, Gipa>(f),
            None => return Err("no vkGetInstanceProcAddr".into()),
        };
        let null = std::ptr::null_mut();
        let create_instance = pfn!(
            gipa,
            null,
            "vkCreateInstance",
            unsafe extern "system" fn(*const InstanceInfo, *const c_void, *mut Handle) -> i32
        );
        let app_name = CString::new("vmmate vk").unwrap_or_default();
        let app = AppInfo {
            s_type: 0,
            next: std::ptr::null(),
            app_name: app_name.as_ptr().cast(),
            app_version: 1,
            engine_name: app_name.as_ptr().cast(),
            engine_version: 1,
            api_version: 1 << 22, // 1.0
        };
        let iexts = [
            c"VK_KHR_surface".as_ptr().cast::<u8>(),
            c"VK_KHR_win32_surface".as_ptr().cast(),
            c"VK_EXT_swapchain_colorspace".as_ptr().cast(),
        ];
        // the colour space extension only for a colour space other than sRGB
        let colour_ext = wanted.is_some_and(|(_, cs)| cs != COLOR_SPACE_SRGB_NONLINEAR);
        let ii = InstanceInfo {
            s_type: 1,
            next: std::ptr::null(),
            flags: 0,
            app: &app,
            layer_count: 0,
            layers: std::ptr::null(),
            ext_count: if colour_ext { 3 } else { 2 },
            exts: iexts.as_ptr(),
        };
        let mut instance: Handle = null;
        check(
            "vkCreateInstance",
            create_instance(&ii, std::ptr::null(), &mut instance),
        )?;
        let create_surface = pfn!(
            gipa,
            instance,
            "vkCreateWin32SurfaceKHR",
            unsafe extern "system" fn(
                Handle,
                *const Win32SurfaceInfo,
                *const c_void,
                *mut Nd,
            ) -> i32
        );
        let enum_devices = pfn!(
            gipa,
            instance,
            "vkEnumeratePhysicalDevices",
            unsafe extern "system" fn(Handle, *mut u32, *mut Handle) -> i32
        );
        let dev_props = pfn!(
            gipa,
            instance,
            "vkGetPhysicalDeviceProperties",
            unsafe extern "system" fn(Handle, *mut u8)
        );
        let surface_support = pfn!(
            gipa,
            instance,
            "vkGetPhysicalDeviceSurfaceSupportKHR",
            unsafe extern "system" fn(Handle, u32, Nd, *mut u32) -> i32
        );
        let surface_caps = pfn!(
            gipa,
            instance,
            "vkGetPhysicalDeviceSurfaceCapabilitiesKHR",
            unsafe extern "system" fn(Handle, Nd, *mut Caps) -> i32
        );
        let surface_formats = pfn!(
            gipa,
            instance,
            "vkGetPhysicalDeviceSurfaceFormatsKHR",
            unsafe extern "system" fn(Handle, Nd, *mut u32, *mut SurfaceFormat) -> i32
        );
        let present_modes = pfn!(
            gipa,
            instance,
            "vkGetPhysicalDeviceSurfacePresentModesKHR",
            unsafe extern "system" fn(Handle, Nd, *mut u32, *mut u32) -> i32
        );
        let create_device = pfn!(
            gipa,
            instance,
            "vkCreateDevice",
            unsafe extern "system" fn(Handle, *const DeviceInfo, *const c_void, *mut Handle) -> i32
        );

        let si = Win32SurfaceInfo {
            s_type: 1_000_009_000,
            next: std::ptr::null(),
            flags: 0,
            hinstance: inst.0 as isize,
            hwnd: hwnd.0 as isize,
        };
        let mut surface: Nd = 0;
        check(
            "vkCreateWin32SurfaceKHR",
            create_surface(instance, &si, std::ptr::null(), &mut surface),
        )?;
        let mut n = 1u32;
        let mut phys: Handle = null;
        let r = enum_devices(instance, &mut n, &mut phys);
        if r < 0 || n == 0 || phys.is_null() {
            return Err(format!("no physical device ({r})"));
        }
        // VkPhysicalDeviceProperties: the name at offset 20, 256 bytes
        let mut props = vec![0u8; 1024];
        dev_props(phys, props.as_mut_ptr());
        let name: String = props[20..276]
            .iter()
            .take_while(|b| **b != 0)
            .map(|b| *b as char)
            .filter(|c| *c != '"' && *c != '\\')
            .collect();
        let mut supported = 0u32;
        check(
            "vkGetPhysicalDeviceSurfaceSupportKHR",
            surface_support(phys, 0, surface, &mut supported),
        )?;
        if supported == 0 {
            return Err("queue family 0 cannot present".into());
        }
        let prio = 1.0f32;
        let qi = QueueInfo {
            s_type: 2,
            next: std::ptr::null(),
            flags: 0,
            family: 0,
            count: 1,
            priorities: &prio,
        };
        let dexts = [c"VK_KHR_swapchain".as_ptr().cast::<u8>()];
        let di = DeviceInfo {
            s_type: 3,
            next: std::ptr::null(),
            flags: 0,
            queue_count: 1,
            queues: &qi,
            layer_count: 0,
            layers: std::ptr::null(),
            ext_count: 1,
            exts: dexts.as_ptr(),
            features: std::ptr::null(),
        };
        let mut device: Handle = null;
        check(
            "vkCreateDevice",
            create_device(phys, &di, std::ptr::null(), &mut device),
        )?;
        let get_queue = pfn!(
            gipa,
            instance,
            "vkGetDeviceQueue",
            unsafe extern "system" fn(Handle, u32, u32, *mut Handle)
        );
        let create_swapchain = pfn!(
            gipa,
            instance,
            "vkCreateSwapchainKHR",
            unsafe extern "system" fn(Handle, *const SwapchainInfo, *const c_void, *mut Nd) -> i32
        );
        let get_images = pfn!(
            gipa,
            instance,
            "vkGetSwapchainImagesKHR",
            unsafe extern "system" fn(Handle, Nd, *mut u32, *mut Nd) -> i32
        );
        let acquire = pfn!(
            gipa,
            instance,
            "vkAcquireNextImageKHR",
            unsafe extern "system" fn(Handle, Nd, u64, Nd, Nd, *mut u32) -> i32
        );
        let queue_present = pfn!(
            gipa,
            instance,
            "vkQueuePresentKHR",
            unsafe extern "system" fn(Handle, *const PresentInfo) -> i32
        );
        let create_pool = pfn!(
            gipa,
            instance,
            "vkCreateCommandPool",
            unsafe extern "system" fn(Handle, *const PoolInfo, *const c_void, *mut Nd) -> i32
        );
        let alloc_cbs = pfn!(
            gipa,
            instance,
            "vkAllocateCommandBuffers",
            unsafe extern "system" fn(Handle, *const CbAllocInfo, *mut Handle) -> i32
        );
        let begin_cb = pfn!(
            gipa,
            instance,
            "vkBeginCommandBuffer",
            unsafe extern "system" fn(Handle, *const CbBegin) -> i32
        );
        let end_cb = pfn!(
            gipa,
            instance,
            "vkEndCommandBuffer",
            unsafe extern "system" fn(Handle) -> i32
        );
        let barrier = pfn!(
            gipa,
            instance,
            "vkCmdPipelineBarrier",
            unsafe extern "system" fn(
                Handle,
                u32,
                u32,
                u32,
                u32,
                *const c_void,
                u32,
                *const c_void,
                u32,
                *const ImageBarrier,
            )
        );
        let clear = pfn!(
            gipa,
            instance,
            "vkCmdClearColorImage",
            unsafe extern "system" fn(Handle, Nd, u32, *const [f32; 4], u32, *const Range)
        );
        let create_semaphore = pfn!(
            gipa,
            instance,
            "vkCreateSemaphore",
            unsafe extern "system" fn(Handle, *const SimpleInfo, *const c_void, *mut Nd) -> i32
        );
        let create_fence = pfn!(
            gipa,
            instance,
            "vkCreateFence",
            unsafe extern "system" fn(Handle, *const SimpleInfo, *const c_void, *mut Nd) -> i32
        );
        let wait_fences = pfn!(
            gipa,
            instance,
            "vkWaitForFences",
            unsafe extern "system" fn(Handle, u32, *const Nd, u32, u64) -> i32
        );
        let reset_fences = pfn!(
            gipa,
            instance,
            "vkResetFences",
            unsafe extern "system" fn(Handle, u32, *const Nd) -> i32
        );
        let submit = pfn!(
            gipa,
            instance,
            "vkQueueSubmit",
            unsafe extern "system" fn(Handle, u32, *const SubmitInfo, Nd) -> i32
        );

        let mut queue: Handle = null;
        get_queue(device, 0, 0, &mut queue);
        let mut caps = Caps::default();
        check(
            "vkGetPhysicalDeviceSurfaceCapabilitiesKHR",
            surface_caps(phys, surface, &mut caps),
        )?;
        if caps.usage & USAGE_TRANSFER_DST == 0 {
            return Err(format!(
                "swapchain images cannot be cleared (usage {:#x})",
                caps.usage
            ));
        }
        let mut nf = 0u32;
        surface_formats(phys, surface, &mut nf, std::ptr::null_mut());
        let mut formats = vec![SurfaceFormat::default(); nf as usize];
        surface_formats(phys, surface, &mut nf, formats.as_mut_ptr());
        // [format, colour space] pairs (JSON arrays in the report)
        let offered: Vec<[u32; 2]> = formats.iter().map(|f| [f.format, f.color_space]).collect();
        let fmt = match wanted {
            Some((w, cs)) => formats
                .iter()
                .find(|f| f.format == w && f.color_space == cs)
                .copied()
                .ok_or_else(|| {
                    format!(
                        "format {w} / colour space {cs} not offered by the surface: {offered:?}"
                    )
                })?,
            None => formats
                .iter()
                .find(|f| f.format == FORMAT_B8G8R8A8_UNORM)
                .or_else(|| formats.iter().find(|f| f.format == FORMAT_R8G8B8A8_UNORM))
                .or(formats.first())
                .copied()
                .ok_or("no surface format")?,
        };
        let mut nm = 0u32;
        present_modes(phys, surface, &mut nm, std::ptr::null_mut());
        let mut modes = vec![0u32; nm as usize];
        present_modes(phys, surface, &mut nm, modes.as_mut_ptr());
        let want = match mode {
            "immediate" => 0,
            "mailbox" => 1,
            _ => 2, // FIFO, always there
        };
        let present_mode = if modes.contains(&want) { want } else { 2 };
        let extent = if caps.current[0] == u32::MAX {
            [464, 321]
        } else {
            caps.current
        };
        let images_wanted = (caps.min_images + 1).min(if caps.max_images == 0 {
            8
        } else {
            caps.max_images
        });
        let sci = SwapchainInfo {
            s_type: 1_000_001_000,
            next: std::ptr::null(),
            flags: 0,
            surface,
            min_images: images_wanted,
            format: fmt.format,
            color_space: fmt.color_space,
            extent,
            layers: 1,
            usage: USAGE_TRANSFER_DST | (caps.usage & USAGE_COLOR_ATTACHMENT),
            sharing: 0,
            family_count: 0,
            families: std::ptr::null(),
            transform: caps.current_transform,
            alpha: if caps.alpha & 1 != 0 {
                1
            } else {
                caps.alpha & caps.alpha.wrapping_neg()
            },
            present_mode,
            clipped: 1,
            old: 0,
        };
        let mut swapchain: Nd = 0;
        check(
            "vkCreateSwapchainKHR",
            create_swapchain(device, &sci, std::ptr::null(), &mut swapchain),
        )?;
        let mut ni = 0u32;
        get_images(device, swapchain, &mut ni, std::ptr::null_mut());
        let mut images = vec![0 as Nd; ni as usize];
        check(
            "vkGetSwapchainImagesKHR",
            get_images(device, swapchain, &mut ni, images.as_mut_ptr()),
        )?;
        let pi = PoolInfo {
            s_type: 39,
            next: std::ptr::null(),
            flags: 2,
            family: 0,
        };
        let mut pool: Nd = 0;
        check(
            "vkCreateCommandPool",
            create_pool(device, &pi, std::ptr::null(), &mut pool),
        )?;
        // one command buffer, semaphore pair and fence per frame in flight
        const FLIGHT: usize = 2;
        let ai = CbAllocInfo {
            s_type: 40,
            next: std::ptr::null(),
            pool,
            level: 0,
            count: FLIGHT as u32,
        };
        let mut cbs: [Handle; FLIGHT] = [null; FLIGHT];
        check(
            "vkAllocateCommandBuffers",
            alloc_cbs(device, &ai, cbs.as_mut_ptr()),
        )?;
        let sem_info = SimpleInfo {
            s_type: 9,
            next: std::ptr::null(),
            flags: 0,
        };
        let fence_info = SimpleInfo {
            s_type: 8,
            next: std::ptr::null(),
            flags: 1,
        };
        let mut acquired = [0 as Nd; FLIGHT];
        let mut fences = [0 as Nd; FLIGHT];
        for i in 0..FLIGHT {
            check(
                "vkCreateSemaphore",
                create_semaphore(device, &sem_info, std::ptr::null(), &mut acquired[i]),
            )?;
            check(
                "vkCreateFence",
                create_fence(device, &fence_info, std::ptr::null(), &mut fences[i]),
            )?;
        }
        // one "rendered" semaphore per image (a present may still wait on the previous one)
        let mut rendered = vec![0 as Nd; images.len()];
        for s in &mut rendered {
            check(
                "vkCreateSemaphore",
                create_semaphore(device, &sem_info, std::ptr::null(), s),
            )?;
        }
        let range = Range {
            aspect: 1,
            base_level: 0,
            levels: 1,
            base_layer: 0,
            layers: 1,
        };
        // red; orange for a wide format (a channel swap or a missing sRGB encode shows)
        let red = if wanted.is_some() {
            [1.0f32, 0.5, 0.0, 1.0]
        } else {
            [1.0f32, 0.0, 0.0, 1.0]
        };
        let start = std::time::Instant::now();
        let mut frames = 0u64;
        let mut reported = false;
        let mut msg = MSG::default();
        loop {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return Ok(msg.wParam.0 as i32);
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let f = (frames as usize) % FLIGHT;
            check(
                "vkWaitForFences",
                wait_fences(device, 1, &fences[f], 1, u64::MAX),
            )?;
            let mut index = 0u32;
            let r = acquire(device, swapchain, u64::MAX, acquired[f], 0, &mut index);
            if r < 0 {
                return Err(format!("vkAcquireNextImageKHR failed: {r}"));
            }
            check("vkResetFences", reset_fences(device, 1, &fences[f]))?;
            let cb = cbs[f];
            let bi = CbBegin {
                s_type: 42,
                next: std::ptr::null(),
                flags: 1,
                inheritance: std::ptr::null(),
            };
            check("vkBeginCommandBuffer", begin_cb(cb, &bi))?;
            let image = images[index as usize];
            let to_dst = ImageBarrier {
                s_type: 45,
                next: std::ptr::null(),
                src_access: 0,
                dst_access: ACCESS_TRANSFER_WRITE,
                old_layout: LAYOUT_UNDEFINED,
                new_layout: LAYOUT_TRANSFER_DST,
                src_family: IGNORED,
                dst_family: IGNORED,
                image,
                range,
            };
            barrier(
                cb,
                STAGE_TRANSFER,
                STAGE_TRANSFER,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &to_dst,
            );
            clear(cb, image, LAYOUT_TRANSFER_DST, &red, 1, &range);
            let to_present = ImageBarrier {
                s_type: 45,
                next: std::ptr::null(),
                src_access: ACCESS_TRANSFER_WRITE,
                dst_access: 0,
                old_layout: LAYOUT_TRANSFER_DST,
                new_layout: LAYOUT_PRESENT,
                src_family: IGNORED,
                dst_family: IGNORED,
                image,
                range,
            };
            barrier(
                cb,
                STAGE_TRANSFER,
                STAGE_BOTTOM,
                0,
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                1,
                &to_present,
            );
            check("vkEndCommandBuffer", end_cb(cb))?;
            let wait_stage = STAGE_TRANSFER | STAGE_TOP;
            let sub = SubmitInfo {
                s_type: 4,
                next: std::ptr::null(),
                wait_count: 1,
                waits: &acquired[f],
                wait_stages: &wait_stage,
                cb_count: 1,
                cbs: &cb,
                signal_count: 1,
                signals: &rendered[index as usize],
            };
            check("vkQueueSubmit", submit(queue, 1, &sub, fences[f]))?;
            let pres = PresentInfo {
                s_type: 1_000_001_001,
                next: std::ptr::null(),
                wait_count: 1,
                waits: &rendered[index as usize],
                swapchain_count: 1,
                swapchains: &swapchain,
                indices: &index,
                results: std::ptr::null_mut(),
            };
            let r = queue_present(queue, &pres);
            if r < 0 {
                return Err(format!("vkQueuePresentKHR failed: {r}"));
            }
            frames += 1;
            if !reported && start.elapsed().as_millis() >= 1000 {
                reported = true;
                report(
                    tag,
                    &format!(
                        "{{\"device\":\"{name}\",\"format\":{},\"color_space\":{},\"formats\":{offered:?},\"present_mode\":{present_mode},\"images\":{},\"extent\":[{},{}],\"frames\":{frames},\"seconds\":{:.2}}}\n",
                        fmt.format,
                        fmt.color_space,
                        images.len(),
                        extent[0],
                        extent[1],
                        start.elapsed().as_secs_f64(),
                    ),
                );
            }
            if present_mode != 2 {
                // immediate / mailbox: a few hundred frames a second is plenty for a test
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        }
    }
}
