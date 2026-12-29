//! End-to-end tests of the C ABI against a fake driver that answers like MoltenVK 1.4.0. The library's
//! state is per process (read once from the environment), so each scenario runs in a child process: the
//! parent test re-runs this test binary on `e2e_child` with the scenario's environment.

use super::*;
use crate::features::tests::{moltenvk_extensions, moltenvk_features};
use crate::pipeline::tests::Fixture;
use crate::spirv::tests::fixture;
use std::ffi::CString;
use std::process::Command;
use std::sync::atomic::AtomicU32;

static SEEN: Mutex<Vec<String>> = Mutex::new(Vec::new());
static NEXT: AtomicU64 = AtomicU64::new(0x3000);
static FAIL_VIEW_ASPECT: AtomicU32 = AtomicU32::new(0);
static LAST_DEVICE_INFO_PTR: AtomicUsize = AtomicUsize::new(0);
static LAST_SM_CODE_PTR: AtomicUsize = AtomicUsize::new(0);
static LAST_SM_WORDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static FAIL_SM_ONCE: AtomicBool = AtomicBool::new(false);
static FEATURES_CALLS: AtomicU32 = AtomicU32::new(0);
static ENUM_CALLS: AtomicU32 = AtomicU32::new(0);

fn seen(s: String) {
    SEEN.lock().unwrap().push(s);
}

const INSTANCE: usize = 0x1000;
const DEVICE: usize = 0x2000;

const LOAD_OP_LOAD: i32 = 0;
const LOAD_OP_CLEAR: i32 = 1;
const STORE_OP_STORE: i32 = 0;
const STORE_OP_DONT_CARE: i32 = 1;
const RESOLVE_MODE_NONE: i32 = 0;
const RESOLVE_MODE_SAMPLE_ZERO: i32 = 1;

unsafe extern "C" fn f_create_instance(
    _: *const InstanceCreateInfo,
    _: *const c_void,
    out: *mut Handle,
) -> VkResult {
    // SAFETY: the caller's out handle.
    unsafe { *out = INSTANCE as Handle };
    SUCCESS
}

unsafe extern "C" fn f_features(_: Handle, out: *mut Features) {
    FEATURES_CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the caller's out-struct.
    unsafe { *out = moltenvk_features() };
}

unsafe extern "C" fn f_features2(_: Handle, out: *mut Features2) {
    // SAFETY: the caller's out-struct.
    unsafe { (*out).features = moltenvk_features() };
}

unsafe extern "C" fn f_properties2(_: Handle, _: *mut BaseOut) {}

unsafe extern "C" fn f_enum(
    _: Handle,
    _: *const c_char,
    count: *mut u32,
    props: *mut ExtensionProperties,
) -> VkResult {
    ENUM_CALLS.fetch_add(1, Ordering::Relaxed);
    let e = moltenvk_extensions();
    // SAFETY: the two-call idiom on the caller's count and array.
    unsafe {
        if props.is_null() {
            *count = e.len() as u32;
            return SUCCESS;
        }
        let n = (*count as usize).min(e.len());
        core::ptr::copy_nonoverlapping(e.as_ptr(), props, n);
        *count = n as u32;
        if n < e.len() { INCOMPLETE } else { SUCCESS }
    }
}

unsafe extern "C" fn f_create_device(
    _: Handle,
    info: *const DeviceCreateInfo,
    _: *const c_void,
    out: *mut Handle,
) -> VkResult {
    LAST_DEVICE_INFO_PTR.store(info as usize, Ordering::Relaxed);
    // SAFETY: the create info the interposer built, valid for this call.
    let info = unsafe { &*info };
    let mut gs = 0;
    let mut lo = 0;
    if !info.enabled_features.is_null() {
        // SAFETY: as above.
        let f = unsafe { &*info.enabled_features };
        gs |= f.0[F_GEOMETRY_SHADER];
        lo |= f.0[F_LOGIC_OP];
    }
    // SAFETY: as above.
    if let Some(f2) = unsafe { chain::find(info.p_next, PHYSICAL_DEVICE_FEATURES_2) } {
        // SAFETY: sType says so.
        let f = unsafe { &*f2.cast::<Features2>() };
        gs |= f.features.0[F_GEOMETRY_SHADER];
        lo |= f.features.0[F_LOGIC_OP];
    }
    // SAFETY: as above.
    let pv = unsafe { chain::find(info.p_next, PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT) }
        .is_some();
    let names: Vec<String> = (0..info.extension_count as usize)
        .map(|i| {
            // SAFETY: the extension name array.
            unsafe { CStr::from_ptr(*info.extensions.add(i)) }
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    seen(format!(
        "device gs={gs} lo={lo} pv_struct={pv} exts={}",
        names.join(",")
    ));
    // SAFETY: the caller's out handle.
    unsafe { *out = DEVICE as Handle };
    SUCCESS
}

unsafe extern "C" fn f_create_sm(
    _: Handle,
    info: *const ShaderModuleCreateInfo,
    _: *const c_void,
    out: *mut u64,
) -> VkResult {
    if !info.is_null() {
        // SAFETY: the create info the interposer passed, valid for this call.
        let info = unsafe { &*info };
        LAST_SM_CODE_PTR.store(info.code as usize, Ordering::Relaxed);
        // SAFETY: info.code points to info.code_size readable bytes when non-null and valid.
        if let Ok(w) = unsafe { spirv::words(info.code, info.code_size) } {
            *LAST_SM_WORDS.lock().unwrap() = w;
        } else {
            LAST_SM_WORDS.lock().unwrap().clear();
        }
    }
    if FAIL_SM_ONCE.swap(false, Ordering::AcqRel) {
        return ERROR_INITIALIZATION_FAILED;
    }
    // SAFETY: the caller's out handle.
    unsafe { *out = NEXT.fetch_add(1, Ordering::Relaxed) };
    SUCCESS
}

unsafe extern "C" fn f_destroy_sm(_: Handle, m: u64, _: *const c_void) {
    seen(format!("destroy module {m:#x}"));
}

unsafe extern "C" fn f_create_gp(
    _: Handle,
    _: u64,
    n: u32,
    infos: *const GraphicsPipelineCreateInfo,
    _: *const c_void,
    out: *mut u64,
) -> VkResult {
    for i in 0..n as usize {
        // SAFETY: the create infos the interposer passed, valid for this call.
        let p = unsafe { &*infos.add(i) };
        // SAFETY: as above.
        let r = unsafe { &*p.rasterization };
        // SAFETY: as above.
        let pv = unsafe {
            chain::find(
                r.p_next,
                PIPELINE_RASTERIZATION_PROVOKING_VERTEX_STATE_CREATE_INFO_EXT,
            )
        }
        .is_some();
        // SAFETY: as above.
        let lo = unsafe { &*p.color_blend }.logic_op_enable;
        seen(format!(
            "pipeline discard={} pv_struct={pv} logic={lo}",
            r.discard
        ));
        // SAFETY: the out array of n handles.
        unsafe { *out.add(i) = 0x4000 + i as u64 };
    }
    SUCCESS
}

unsafe extern "C" fn f_destroy_device(_: Handle, _: *const c_void) {
    seen("destroy device".into());
}

unsafe extern "C" fn f_create_image_view(
    _: Handle,
    info: *const ImageViewCreateInfo,
    _: *const c_void,
    out: *mut u64,
) -> VkResult {
    // SAFETY: the create info the interposer passed, valid for this call.
    let info = unsafe { &*info };
    let aspect = info.subresource_range.aspect_mask;
    let c = info.components;
    seen(format!(
        "create_view fmt={} aspect={aspect:#x} swizzle={},{},{},{}",
        info.format, c.r, c.g, c.b, c.a
    ));
    if FAIL_VIEW_ASPECT
        .compare_exchange(aspect, 0, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        return ERROR_OUT_OF_HOST_MEMORY;
    }
    // SAFETY: the caller's out handle.
    unsafe { *out = NEXT.fetch_add(1, Ordering::Relaxed) };
    SUCCESS
}

unsafe extern "C" fn f_destroy_image_view(_: Handle, view: u64, _: *const c_void) {
    seen(format!("destroy_view {view:#x}"));
}

unsafe fn record_begin_rendering(tag: &str, info: *const RenderingInfo) {
    // SAFETY: the rendering info the interposer passed, valid for this call.
    let info = unsafe { &*info };
    let (d, dr, d_rm, d_pn, d_ops) = if info.depth_attachment.is_null() {
        (0, 0, RESOLVE_MODE_NONE, false, "-".to_string())
    } else {
        // SAFETY: non-null depth attachment struct.
        let a = unsafe { &*info.depth_attachment };
        (
            a.image_view,
            a.resolve_image_view,
            a.resolve_mode,
            !a.p_next.is_null(),
            format!("{}/{}", a.load_op, a.store_op),
        )
    };
    let (s, sr, s_rm, s_pn, s_ops) = if info.stencil_attachment.is_null() {
        (0, 0, RESOLVE_MODE_NONE, false, "-".to_string())
    } else {
        // SAFETY: non-null stencil attachment struct.
        let a = unsafe { &*info.stencil_attachment };
        (
            a.image_view,
            a.resolve_image_view,
            a.resolve_mode,
            !a.p_next.is_null(),
            format!("{}/{}", a.load_op, a.store_op),
        )
    };
    let col = if info.color_attachment_count > 0 && !info.color_attachments.is_null() {
        // SAFETY: color_attachment_count > 0 valid array.
        unsafe { (*info.color_attachments).image_view }
    } else {
        0
    };
    seen(format!(
        "{tag} color={col:#x} depth={d:#x} depth_resolve={dr:#x} depth_rm={d_rm} depth_pnext={d_pn} depth_ops={d_ops} stencil={s:#x} stencil_resolve={sr:#x} stencil_rm={s_rm} stencil_pnext={s_pn} stencil_ops={s_ops}"
    ));
}

unsafe extern "C" fn f_begin_rendering(_: Handle, info: *const RenderingInfo) {
    // SAFETY: passed on.
    unsafe { record_begin_rendering("begin_rendering", info) };
}

unsafe extern "C" fn f_begin_rendering_khr(_: Handle, info: *const RenderingInfo) {
    // SAFETY: passed on.
    unsafe { record_begin_rendering("begin_rendering_khr", info) };
}

unsafe extern "C" fn f_gdpa(_: Handle, name: *const c_char) -> Pfn {
    // SAFETY: a NUL-terminated name.
    match unsafe { CStr::from_ptr(name) }.to_bytes() {
        b"vkCreateShaderModule" => pfn(f_create_sm as FnCreateShaderModule),
        b"vkDestroyShaderModule" => pfn(f_destroy_sm as FnDestroyShaderModule),
        b"vkCreateGraphicsPipelines" => pfn(f_create_gp as FnCreateGraphicsPipelines),
        b"vkCreateImageView" => pfn(f_create_image_view as dsview::FnCreateImageView),
        b"vkDestroyImageView" => pfn(f_destroy_image_view as dsview::FnDestroyImageView),
        b"vkCmdBeginRendering" => pfn(f_begin_rendering as dsview::FnCmdBeginRendering),
        b"vkCmdBeginRenderingKHR" => pfn(f_begin_rendering_khr as dsview::FnCmdBeginRendering),
        b"vkDestroyDevice" => pfn(f_destroy_device as FnDestroyDevice),
        b"vkGetDeviceProcAddr" => pfn(f_gdpa as GetProcAddr),
        _ => None,
    }
}

unsafe extern "C" fn f_gipa(i: Handle, name: *const c_char) -> Pfn {
    // SAFETY: a NUL-terminated name.
    match unsafe { CStr::from_ptr(name) }.to_bytes() {
        b"vkCreateInstance" => pfn(f_create_instance as FnCreateInstance),
        b"vkGetPhysicalDeviceFeatures" => pfn(f_features as FnFeatures),
        b"vkGetPhysicalDeviceFeatures2" => pfn(f_features2 as FnFeatures2),
        b"vkGetPhysicalDeviceProperties2" | b"vkGetPhysicalDeviceProperties2KHR" => {
            pfn(f_properties2 as FnProperties2)
        }
        b"vkEnumerateDeviceExtensionProperties" => pfn(f_enum as FnEnumDevExt),
        b"vkCreateDevice" => pfn(f_create_device as FnCreateDevice),
        b"vkGetInstanceProcAddr" => pfn(f_gipa as GetProcAddr),
        // SAFETY: passed on.
        _ => unsafe { f_gdpa(i, name) },
    }
}

fn gipa(i: usize, n: &CStr) -> usize {
    // SAFETY: our export with a NUL-terminated name.
    addr(unsafe { vkGetInstanceProcAddr(i as Handle, n.as_ptr()) })
}

fn gdpa(d: usize, n: &CStr) -> usize {
    // SAFETY: as above.
    addr(unsafe { vkGetDeviceProcAddr(d as Handle, n.as_ptr()) })
}

fn module(create: FnCreateShaderModule, name: &str) -> u64 {
    let code = fixture(name);
    let info = ShaderModuleCreateInfo {
        s_type: SHADER_MODULE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        code_size: code.len() * 4,
        code: code.as_ptr(),
    };
    let mut m = 0;
    // SAFETY: a valid create info and out handle.
    let r = unsafe { create(DEVICE as Handle, &info, core::ptr::null(), &mut m) };
    assert_eq!(r, SUCCESS);
    m
}

fn pass_through() {
    // SAFETY: the fake driver's own lookups.
    let own = |n: &CStr| addr(unsafe { f_gipa(core::ptr::null_mut(), n.as_ptr()) });
    assert_eq!(
        gipa(0, c"vkCreateInstance"),
        own(c"vkCreateInstance"),
        "the driver's own pointer"
    );
    assert_eq!(gipa(INSTANCE, c"vkCreateDevice"), own(c"vkCreateDevice"));
    assert_eq!(
        gipa(INSTANCE, c"vkGetDeviceProcAddr"),
        own(c"vkGetDeviceProcAddr")
    );
    assert_eq!(
        gdpa(DEVICE, c"vkCreateGraphicsPipelines"),
        f_create_gp as FnCreateGraphicsPipelines as usize
    );
    for n in [
        c"vkCreateImageView",
        c"vkDestroyImageView",
        c"vkCmdBeginRendering",
        c"vkCmdBeginRenderingKHR",
    ] {
        assert_eq!(gipa(INSTANCE, n), own(n));
    }
    assert_eq!(
        gdpa(DEVICE, c"vkCreateImageView"),
        f_create_image_view as dsview::FnCreateImageView as usize
    );
    assert_eq!(
        gdpa(DEVICE, c"vkDestroyImageView"),
        f_destroy_image_view as dsview::FnDestroyImageView as usize
    );
    assert_eq!(
        gdpa(DEVICE, c"vkCmdBeginRendering"),
        f_begin_rendering as dsview::FnCmdBeginRendering as usize
    );
    assert_eq!(
        gdpa(DEVICE, c"vkCmdBeginRenderingKHR"),
        f_begin_rendering_khr as dsview::FnCmdBeginRendering as usize
    );
    assert_ne!(PASS_GIPA.load(Ordering::Relaxed), 0);
    assert_ne!(PASS_GDPA.load(Ordering::Relaxed), 0);
    println!("E2E-OK pass");
}

fn blender(mode: &str) {
    assert_eq!(
        PASS_GIPA.load(Ordering::Relaxed),
        0,
        "a profile never passes through"
    );
    // SAFETY: each pointer is our wrapper of the named call (checked by type below).
    unsafe {
        let ci = as_fn::<FnCreateInstance>(gipa(0, c"vkCreateInstance")).unwrap();
        assert_ne!(
            ci as usize, f_create_instance as FnCreateInstance as usize,
            "wrapped"
        );
        let name = CString::new("Blender").unwrap();
        let app = ApplicationInfo {
            s_type: APPLICATION_INFO,
            p_next: core::ptr::null(),
            app_name: name.as_ptr(),
            app_version: 0,
            engine_name: core::ptr::null(),
            engine_version: 0,
            api_version: 0,
        };
        let ii = InstanceCreateInfo {
            s_type: INSTANCE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            app_info: &app,
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 0,
            extensions: core::ptr::null(),
        };
        let mut inst = core::ptr::null_mut();
        assert_eq!(ci(&ii, core::ptr::null(), &mut inst), SUCCESS);
        let pd = 0x1100 as Handle;

        let gf = as_fn::<FnFeatures>(gipa(INSTANCE, c"vkGetPhysicalDeviceFeatures")).unwrap();
        let mut f = Features([0; FEATURE_COUNT]);
        gf(pd, &mut f);
        assert_eq!((f.0[F_GEOMETRY_SHADER], f.0[F_LOGIC_OP]), (1, 1));

        let ge =
            as_fn::<FnEnumDevExt>(gipa(INSTANCE, c"vkEnumerateDeviceExtensionProperties")).unwrap();
        let mut n = 0;
        assert_eq!(
            ge(pd, core::ptr::null(), &mut n, core::ptr::null_mut()),
            SUCCESS
        );
        // VK_EXT_provoking_vertex added, VK_EXT_extended_dynamic_state hidden
        assert_eq!(n as usize, moltenvk_extensions().len());
        let mut v = vec![
            ExtensionProperties {
                name: [0; MAX_EXTENSION_NAME],
                spec_version: 0
            };
            n as usize
        ];
        let mut short = n - 1;
        assert_eq!(
            ge(pd, core::ptr::null(), &mut short, v.as_mut_ptr()),
            INCOMPLETE
        );
        assert_eq!(ge(pd, core::ptr::null(), &mut n, v.as_mut_ptr()), SUCCESS);
        assert_eq!(features::ext_name(&v[n as usize - 1]), EXT_PROVOKING_VERTEX);

        let pvf = ProvokingVertexFeatures {
            s_type: PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT,
            p_next: core::ptr::null_mut(),
            provoking_vertex_last: 1,
            transform_feedback_preserves_provoking_vertex: 0,
        };
        let mut want = moltenvk_features();
        want.0[F_GEOMETRY_SHADER] = 1;
        want.0[F_LOGIC_OP] = 1;
        let f2 = Features2 {
            s_type: PHYSICAL_DEVICE_FEATURES_2,
            p_next: (&raw const pvf).cast_mut().cast(),
            features: want,
        };
        let exts = [
            c"VK_KHR_swapchain".as_ptr(),
            c"VK_EXT_provoking_vertex".as_ptr(),
        ];
        let di = DeviceCreateInfo {
            s_type: DEVICE_CREATE_INFO,
            p_next: (&raw const f2).cast(),
            flags: 0,
            queue_info_count: 0,
            queue_infos: core::ptr::null(),
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 2,
            extensions: exts.as_ptr(),
            enabled_features: core::ptr::null(),
        };
        let cd = as_fn::<FnCreateDevice>(gipa(INSTANCE, c"vkCreateDevice")).unwrap();
        let mut dev = core::ptr::null_mut();
        assert_eq!(cd(pd, &di, core::ptr::null(), &mut dev), SUCCESS);

        assert_eq!(
            gipa(INSTANCE, c"vkGetDeviceProcAddr"),
            vkGetDeviceProcAddr as GetProcAddr as usize,
            "device lookups come to us"
        );
        let csm = as_fn::<FnCreateShaderModule>(gdpa(DEVICE, c"vkCreateShaderModule")).unwrap();
        let (vs, fs, vsb) = (
            module(csm, "vs_flat_uniform"),
            module(csm, "fs_flat"),
            module(csm, "vs_flat_branch"),
        );
        let mut a = Fixture::new(vs, Some(fs));
        let mut b = Fixture::new(vsb, Some(fs));
        let mut c = Fixture::new(vs, Some(fs));
        c.blend.logic_op_enable = 1;
        let infos = [a.info(), b.info(), c.info()];
        let cgp =
            as_fn::<FnCreateGraphicsPipelines>(gdpa(DEVICE, c"vkCreateGraphicsPipelines")).unwrap();
        let mut out = [7u64; 3];
        let r = cgp(
            DEVICE as Handle,
            0,
            3,
            infos.as_ptr(),
            core::ptr::null(),
            out.as_mut_ptr(),
        );
        let pipes: Vec<String> = SEEN
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("pipeline"))
            .cloned()
            .collect();
        match mode {
            "discard" => {
                assert_eq!(r, SUCCESS);
                assert_eq!(out, [0x4000, 0x4001, 0x4002]);
                assert_eq!(
                    pipes,
                    [
                        "pipeline discard=0 pv_struct=false logic=0",
                        "pipeline discard=1 pv_struct=false logic=0",
                        "pipeline discard=1 pv_struct=false logic=0"
                    ]
                );
                assert_eq!(
                    (
                        PROVED.load(Ordering::Relaxed),
                        REF_PV.load(Ordering::Relaxed),
                        REF_LOGIC.load(Ordering::Relaxed)
                    ),
                    (1, 1, 1)
                );
            }
            "error" => {
                assert_eq!(r, ERROR_FEATURE_NOT_PRESENT);
                assert_eq!(out, [0x4000, 0, 0]);
                assert_eq!(pipes, ["pipeline discard=0 pv_struct=false logic=0"]);
            }
            "first" => {
                assert_eq!(r, SUCCESS);
                assert_eq!(
                    pipes,
                    [
                        "pipeline discard=0 pv_struct=false logic=0",
                        "pipeline discard=0 pv_struct=false logic=0",
                        "pipeline discard=1 pv_struct=false logic=0"
                    ]
                );
                assert_eq!(
                    (
                        PROVED.load(Ordering::Relaxed),
                        FIRST.load(Ordering::Relaxed),
                        REF_PV.load(Ordering::Relaxed)
                    ),
                    (1, 1, 0)
                );
            }
            o => panic!("{o}"),
        }
        let dsm = as_fn::<FnDestroyShaderModule>(gdpa(DEVICE, c"vkDestroyShaderModule")).unwrap();
        dsm(DEVICE as Handle, vs, core::ptr::null());
        assert!(
            lock(&MODULES)
                .as_ref()
                .unwrap()
                .get(&(DEVICE, vs))
                .is_none()
        );
        let dd = as_fn::<FnDestroyDevice>(gdpa(DEVICE, c"vkDestroyDevice")).unwrap();
        dd(DEVICE as Handle, core::ptr::null());
        assert!(lock(&MODULES).as_ref().unwrap().is_empty());
    }
    let s = SEEN.lock().unwrap();
    assert_eq!(
        s[0], "device gs=0 lo=0 pv_struct=false exts=VK_KHR_swapchain",
        "{s:?}"
    );
    assert_eq!(s.last().unwrap(), "destroy device");
    println!("E2E-OK blender {mode}");
}

/// A driver that does not load: win32u's two unchecked calls fail instead of calling null.
fn no_driver() {
    // SAFETY: each is our stub of that type.
    unsafe {
        let e =
            as_fn::<FnEnumInstanceExt>(gipa(0, c"vkEnumerateInstanceExtensionProperties")).unwrap();
        let mut n = 7;
        assert_eq!(
            e(core::ptr::null(), &mut n, core::ptr::null_mut()),
            ERROR_INITIALIZATION_FAILED
        );
        assert_eq!(n, 0, "the count is written");
        let c = as_fn::<FnCreateInstance>(gipa(0, c"vkCreateInstance")).unwrap();
        let mut i = core::ptr::null_mut();
        assert_eq!(
            c(core::ptr::null(), core::ptr::null(), &mut i),
            ERROR_INITIALIZATION_FAILED
        );
    }
    assert_eq!(gipa(0, c"vkCreateDevice"), 0);
    assert_eq!(gdpa(DEVICE, c"vkCreateGraphicsPipelines"), 0);
    println!("E2E-OK nodriver");
}

fn dsview_scenario() {
    #[repr(C)]
    struct UsageInfo {
        s_type: i32,
        p_next: *const c_void,
        usage: u32,
    }
    assert_eq!(
        PASS_GIPA.load(Ordering::Relaxed),
        0,
        "a profile never passes through"
    );
    // SAFETY: each pointer is our wrapper of the named call.
    unsafe {
        let ci = as_fn::<FnCreateInstance>(gipa(0, c"vkCreateInstance")).unwrap();
        let name = CString::new("Blender").unwrap();
        let app = ApplicationInfo {
            s_type: APPLICATION_INFO,
            p_next: core::ptr::null(),
            app_name: name.as_ptr(),
            app_version: 0,
            engine_name: core::ptr::null(),
            engine_version: 0,
            api_version: 0,
        };
        let ii = InstanceCreateInfo {
            s_type: INSTANCE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            app_info: &app,
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 0,
            extensions: core::ptr::null(),
        };
        let mut inst = core::ptr::null_mut();
        assert_eq!(ci(&ii, core::ptr::null(), &mut inst), SUCCESS);
        let pd = 0x1100 as Handle;

        let di = DeviceCreateInfo {
            s_type: DEVICE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            queue_info_count: 0,
            queue_infos: core::ptr::null(),
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 0,
            extensions: core::ptr::null(),
            enabled_features: core::ptr::null(),
        };
        let cd = as_fn::<FnCreateDevice>(gipa(INSTANCE, c"vkCreateDevice")).unwrap();
        let mut dev = core::ptr::null_mut();
        assert_eq!(cd(pd, &di, core::ptr::null(), &mut dev), SUCCESS);

        let civ = as_fn::<dsview::FnCreateImageView>(gdpa(DEVICE, c"vkCreateImageView")).unwrap();
        let div = as_fn::<dsview::FnDestroyImageView>(gdpa(DEVICE, c"vkDestroyImageView")).unwrap();
        let br =
            as_fn::<dsview::FnCmdBeginRendering>(gdpa(DEVICE, c"vkCmdBeginRendering")).unwrap();
        let br_khr =
            as_fn::<dsview::FnCmdBeginRendering>(gdpa(DEVICE, c"vkCmdBeginRenderingKHR")).unwrap();
        assert_ne!(
            civ as usize,
            f_create_image_view as dsview::FnCreateImageView as usize
        );
        assert_ne!(
            div as usize,
            f_destroy_image_view as dsview::FnDestroyImageView as usize
        );
        assert_ne!(
            br as usize,
            f_begin_rendering as dsview::FnCmdBeginRendering as usize
        );
        assert_ne!(
            br_khr as usize,
            f_begin_rendering_khr as dsview::FnCmdBeginRendering as usize
        );

        let make_view = |format: i32, aspect: u32, swizzle: [i32; 4], p_next: *const c_void| {
            let info = ImageViewCreateInfo {
                s_type: 15,
                p_next,
                flags: 0,
                image: 0x5000,
                view_type: 1,
                format,
                components: ComponentMapping {
                    r: swizzle[0],
                    g: swizzle[1],
                    b: swizzle[2],
                    a: swizzle[3],
                },
                subresource_range: ImageSubresourceRange {
                    aspect_mask: aspect,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                },
            };
            let mut v = 0u64;
            let r = civ(dev, &info, core::ptr::null(), &mut v);
            (r, v)
        };
        let mk_att = |view: u64, resolve: u64| RenderingAttachmentInfo {
            s_type: 1000044001,
            p_next: core::ptr::null(),
            image_view: view,
            image_layout: 3,
            resolve_mode: RESOLVE_MODE_NONE,
            resolve_image_view: resolve,
            resolve_image_layout: 0,
            load_op: LOAD_OP_LOAD,
            store_op: STORE_OP_STORE,
            clear_value: [0; 4],
        };

        // 0 twins: straight pass-through
        let cmd = 0x9000 as Handle;
        let plain_att = mk_att(0x7001, 0);
        let ri_plain = RenderingInfo {
            s_type: 1000044000,
            p_next: core::ptr::null(),
            flags: 0,
            render_area: Rect2D {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            layer_count: 1,
            view_mask: 0,
            color_attachment_count: 0,
            color_attachments: core::ptr::null(),
            depth_attachment: &plain_att,
            stencil_attachment: core::ptr::null(),
        };
        br(cmd, &ri_plain);
        assert_eq!(
            SEEN.lock().unwrap().last().unwrap(),
            "begin_rendering color=0x0 depth=0x7001 depth_resolve=0x0 depth_rm=0 depth_pnext=false depth_ops=0/0 stencil=0x0 stencil_resolve=0x0 stencil_rm=0 stencil_pnext=false stencil_ops=-"
        );

        // Stencil-only view on D32_SFLOAT_S8_UINT with non-identity swizzle creates a twin
        let before = SEEN.lock().unwrap().len();
        let (r, st_view) = make_view(
            FORMAT_D32_SFLOAT_S8_UINT,
            ASPECT_STENCIL,
            [2, 3, 4, 5],
            core::ptr::null(),
        );
        assert_eq!(r, SUCCESS);
        let st_twin = st_view + 1;
        {
            let s = SEEN.lock().unwrap();
            assert_eq!(s.len(), before + 2, "{s:?}");
            assert_eq!(s[before], "create_view fmt=130 aspect=0x4 swizzle=2,3,4,5");
            assert_eq!(
                s[before + 1],
                "create_view fmt=130 aspect=0x6 swizzle=0,0,0,0"
            );
        }

        // Stencil-only view with VkImageViewUsageCreateInfo containing DEPTH_STENCIL_ATTACHMENT
        // also creates a twin (kept alive until vkDestroyDevice to check leftover cleanup)
        let usage_ds = UsageInfo {
            s_type: IMAGE_VIEW_USAGE_CREATE_INFO,
            p_next: core::ptr::null(),
            usage: IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT | 0x4,
        };
        let before = SEEN.lock().unwrap().len();
        let (r, st2_view) = make_view(
            FORMAT_D24_UNORM_S8_UINT,
            ASPECT_STENCIL,
            [0, 0, 0, 0],
            (&raw const usage_ds).cast(),
        );
        assert_eq!(r, SUCCESS);
        let st2_twin = st2_view + 1;
        assert_eq!(SEEN.lock().unwrap().len(), before + 2);

        // Views that must NOT create a twin: DEPTH, DEPTH|STENCIL, color, S8_UINT (127),
        // and SAMPLED-only usage-restricted stencil view
        let usage_sampled = UsageInfo {
            s_type: IMAGE_VIEW_USAGE_CREATE_INFO,
            p_next: core::ptr::null(),
            usage: 0x4,
        };
        let mut color_view = 0u64;
        for (i, (fmt, asp, pn)) in [
            (FORMAT_D32_SFLOAT_S8_UINT, ASPECT_DEPTH, core::ptr::null()),
            (
                FORMAT_D32_SFLOAT_S8_UINT,
                ASPECT_DEPTH | ASPECT_STENCIL,
                core::ptr::null(),
            ),
            (37, 0x1, core::ptr::null()),
            (127, ASPECT_STENCIL, core::ptr::null()),
            (
                FORMAT_D32_SFLOAT_S8_UINT,
                ASPECT_STENCIL,
                (&raw const usage_sampled).cast(),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let before = SEEN.lock().unwrap().len();
            let (r, v) = make_view(fmt, asp, [0; 4], pn);
            assert_eq!(r, SUCCESS);
            assert_eq!(
                SEEN.lock().unwrap().len(),
                before + 1,
                "case {i} must not create a twin"
            );
            if i == 2 {
                color_view = v;
            }
        }

        // Begin rendering substitutes twin for depth, depth resolve, and stencil; color and app's
        // own structs are untouched
        let color_att = mk_att(color_view, 0);
        let depth_att = mk_att(st_view, st_view);
        let stencil_att = mk_att(st_view, 0);
        let ri = RenderingInfo {
            s_type: 1000044000,
            p_next: core::ptr::null(),
            flags: 0,
            render_area: Rect2D {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            layer_count: 1,
            view_mask: 0,
            color_attachment_count: 1,
            color_attachments: &color_att,
            depth_attachment: &depth_att,
            stencil_attachment: &stencil_att,
        };
        br(cmd, &ri);
        assert_eq!(
            SEEN.lock().unwrap().last().unwrap(),
            &format!(
                "begin_rendering color={color_view:#x} depth={st_twin:#x} depth_resolve={st_twin:#x} depth_rm=0 depth_pnext=false depth_ops=0/0 stencil={st_twin:#x} stencil_resolve=0x0 stencil_rm=0 stencil_pnext=false stencil_ops=0/0"
            )
        );
        assert_eq!(color_att.image_view, color_view);
        assert_eq!(depth_att.image_view, st_view);
        assert_eq!(depth_att.resolve_image_view, st_view);
        assert_eq!(stencil_att.image_view, st_view);

        // Null pDepthAttachment with stencil attachment on vkCmdBeginRenderingKHR:
        // interposer supplies a LOAD/STORE depth attachment with the twin and no resolve
        let dummy_next = BaseIn {
            s_type: 0,
            p_next: core::ptr::null(),
        };
        let stencil_clear_att = RenderingAttachmentInfo {
            p_next: (&raw const dummy_next).cast(),
            resolve_mode: RESOLVE_MODE_SAMPLE_ZERO,
            load_op: LOAD_OP_CLEAR,
            store_op: STORE_OP_DONT_CARE,
            ..mk_att(st_view, st_view)
        };
        let ri_null_d = RenderingInfo {
            depth_attachment: core::ptr::null(),
            stencil_attachment: &stencil_clear_att,
            ..ri
        };
        br_khr(cmd, &ri_null_d);
        assert_eq!(
            SEEN.lock().unwrap().last().unwrap(),
            &format!(
                "begin_rendering_khr color={color_view:#x} depth={st_twin:#x} depth_resolve=0x0 depth_rm={RESOLVE_MODE_NONE} depth_pnext=false depth_ops={LOAD_OP_LOAD}/{STORE_OP_STORE} stencil={st_twin:#x} stencil_resolve={st_twin:#x} stencil_rm={RESOLVE_MODE_SAMPLE_ZERO} stencil_pnext=true stencil_ops={LOAD_OP_CLEAR}/{STORE_OP_DONT_CARE}"
            )
        );
        assert_eq!(stencil_clear_att.image_view, st_view);
        assert_eq!(stencil_clear_att.resolve_image_view, st_view);

        // Mirror case: null pStencilAttachment with depth attachment supplies LOAD/STORE stencil
        let depth_clear_att = RenderingAttachmentInfo {
            p_next: (&raw const dummy_next).cast(),
            resolve_mode: RESOLVE_MODE_SAMPLE_ZERO,
            load_op: LOAD_OP_CLEAR,
            store_op: STORE_OP_DONT_CARE,
            ..mk_att(st_view, st_view)
        };
        let ri_null_s = RenderingInfo {
            depth_attachment: &depth_clear_att,
            stencil_attachment: core::ptr::null(),
            ..ri
        };
        br(cmd, &ri_null_s);
        assert_eq!(
            SEEN.lock().unwrap().last().unwrap(),
            &format!(
                "begin_rendering color={color_view:#x} depth={st_twin:#x} depth_resolve={st_twin:#x} depth_rm={RESOLVE_MODE_SAMPLE_ZERO} depth_pnext=true depth_ops={LOAD_OP_CLEAR}/{STORE_OP_DONT_CARE} stencil={st_twin:#x} stencil_resolve=0x0 stencil_rm={RESOLVE_MODE_NONE} stencil_pnext=false stencil_ops={LOAD_OP_LOAD}/{STORE_OP_STORE}"
            )
        );
        assert_eq!(depth_clear_att.image_view, st_view);
        assert_eq!(depth_clear_att.resolve_image_view, st_view);

        // Non-null pDepthAttachment with image_view 0 is treated as absent:
        // with a stencil twin it gets a LOAD/STORE depth twin; without one its resolve view is
        // not looked up or replaced
        let absent_depth_att = RenderingAttachmentInfo {
            p_next: (&raw const dummy_next).cast(),
            resolve_mode: RESOLVE_MODE_SAMPLE_ZERO,
            load_op: LOAD_OP_CLEAR,
            store_op: STORE_OP_DONT_CARE,
            ..mk_att(0, st_view)
        };
        let ri_zero_d = RenderingInfo {
            depth_attachment: &absent_depth_att,
            stencil_attachment: &stencil_clear_att,
            ..ri
        };
        br_khr(cmd, &ri_zero_d);
        assert_eq!(
            SEEN.lock().unwrap().last().unwrap(),
            &format!(
                "begin_rendering_khr color={color_view:#x} depth={st_twin:#x} depth_resolve=0x0 depth_rm={RESOLVE_MODE_NONE} depth_pnext=false depth_ops={LOAD_OP_LOAD}/{STORE_OP_STORE} stencil={st_twin:#x} stencil_resolve={st_twin:#x} stencil_rm={RESOLVE_MODE_SAMPLE_ZERO} stencil_pnext=true stencil_ops={LOAD_OP_CLEAR}/{STORE_OP_DONT_CARE}"
            )
        );
        assert_eq!(absent_depth_att.image_view, 0);
        assert_eq!(absent_depth_att.resolve_image_view, st_view);

        let ri_zero_d_only = RenderingInfo {
            depth_attachment: &absent_depth_att,
            stencil_attachment: core::ptr::null(),
            ..ri
        };
        br(cmd, &ri_zero_d_only);
        assert_eq!(
            SEEN.lock().unwrap().last().unwrap(),
            &format!(
                "begin_rendering color={color_view:#x} depth=0x0 depth_resolve={st_view:#x} depth_rm={RESOLVE_MODE_SAMPLE_ZERO} depth_pnext=true depth_ops={LOAD_OP_CLEAR}/{STORE_OP_DONT_CARE} stencil=0x0 stencil_resolve=0x0 stencil_rm={RESOLVE_MODE_NONE} stencil_pnext=false stencil_ops=-"
            )
        );

        // Destroy removes twin first, then app's view; null view passes through
        let before = SEEN.lock().unwrap().len();
        div(dev, st_view, core::ptr::null());
        {
            let s = SEEN.lock().unwrap();
            assert_eq!(s.len(), before + 2, "{s:?}");
            assert_eq!(s[before], format!("destroy_view {st_twin:#x}"));
            assert_eq!(s[before + 1], format!("destroy_view {st_view:#x}"));
        }
        div(dev, 0, core::ptr::null());
        assert_eq!(SEEN.lock().unwrap().last().unwrap(), "destroy_view 0x0");

        // Failing twin leaves the app's view working
        FAIL_VIEW_ASPECT.store(ASPECT_DEPTH | ASPECT_STENCIL, Ordering::Relaxed);
        let (r, fail_view) = make_view(
            FORMAT_D16_UNORM_S8_UINT,
            ASPECT_STENCIL,
            [0; 4],
            core::ptr::null(),
        );
        assert_eq!(r, SUCCESS);
        assert_ne!(fail_view, 0);
        let fail_att = mk_att(fail_view, 0);
        let ri_fail = RenderingInfo {
            color_attachment_count: 0,
            color_attachments: core::ptr::null(),
            depth_attachment: &fail_att,
            stencil_attachment: core::ptr::null(),
            ..ri
        };
        br(cmd, &ri_fail);
        assert_eq!(
            SEEN.lock().unwrap().last().unwrap(),
            &format!(
                "begin_rendering color=0x0 depth={fail_view:#x} depth_resolve=0x0 depth_rm=0 depth_pnext=false depth_ops=0/0 stencil=0x0 stencil_resolve=0x0 stencil_rm=0 stencil_pnext=false stencil_ops=-"
            )
        );
        let before = SEEN.lock().unwrap().len();
        div(dev, fail_view, core::ptr::null());
        {
            let s = SEEN.lock().unwrap();
            assert_eq!(s.len(), before + 1);
            assert_eq!(s[before], format!("destroy_view {fail_view:#x}"));
        }

        // vkDestroyDevice destroys leftover twins before the driver's vkDestroyDevice
        let before = SEEN.lock().unwrap().len();
        let dd = as_fn::<FnDestroyDevice>(gdpa(DEVICE, c"vkDestroyDevice")).unwrap();
        dd(dev, core::ptr::null());
        {
            let s = SEEN.lock().unwrap();
            assert_eq!(s[before], format!("destroy_view {st2_twin:#x}"), "{s:?}");
            assert_eq!(s[before + 1], "destroy device", "{s:?}");
        }
    }
    println!("E2E-OK dsview");
}

fn fixes_scenario() {
    assert_eq!(PASS_GIPA.load(Ordering::Relaxed), 0);
    assert_eq!(PASS_GDPA.load(Ordering::Relaxed), 0);
    // Names outside the fixes-only list return the driver's own pointer.
    assert_eq!(
        gipa(INSTANCE, c"vkGetPhysicalDeviceFeatures"),
        f_features as FnFeatures as usize
    );
    assert_eq!(
        gipa(INSTANCE, c"vkGetPhysicalDeviceFeatures2"),
        f_features2 as FnFeatures2 as usize
    );
    assert_eq!(
        gipa(INSTANCE, c"vkGetPhysicalDeviceProperties2"),
        f_properties2 as FnProperties2 as usize
    );
    assert_eq!(
        gipa(INSTANCE, c"vkGetPhysicalDeviceProperties2KHR"),
        f_properties2 as FnProperties2 as usize
    );
    assert_eq!(
        gipa(INSTANCE, c"vkEnumerateDeviceExtensionProperties"),
        f_enum as FnEnumDevExt as usize
    );
    assert_eq!(
        gdpa(DEVICE, c"vkDestroyShaderModule"),
        f_destroy_sm as FnDestroyShaderModule as usize
    );
    assert_eq!(
        gdpa(DEVICE, c"vkCreateGraphicsPipelines"),
        f_create_gp as FnCreateGraphicsPipelines as usize
    );
    // Wrapped names in fixes-only mode.
    assert_ne!(
        gdpa(DEVICE, c"vkCreateShaderModule"),
        f_create_sm as FnCreateShaderModule as usize
    );
    assert_eq!(
        gipa(INSTANCE, c"vkGetInstanceProcAddr"),
        vkGetInstanceProcAddr as GetProcAddr as usize
    );
    assert_eq!(
        gipa(INSTANCE, c"vkGetDeviceProcAddr"),
        vkGetDeviceProcAddr as GetProcAddr as usize
    );
    assert_ne!(
        gipa(0, c"vkCreateInstance"),
        f_create_instance as FnCreateInstance as usize
    );
    assert_ne!(
        gipa(INSTANCE, c"vkCreateDevice"),
        f_create_device as FnCreateDevice as usize
    );
    assert_ne!(
        gdpa(DEVICE, c"vkDestroyDevice"),
        f_destroy_device as FnDestroyDevice as usize
    );
    assert_ne!(
        gdpa(DEVICE, c"vkCreateImageView"),
        f_create_image_view as dsview::FnCreateImageView as usize
    );
    assert_ne!(
        gdpa(DEVICE, c"vkDestroyImageView"),
        f_destroy_image_view as dsview::FnDestroyImageView as usize
    );
    assert_ne!(
        gdpa(DEVICE, c"vkCmdBeginRendering"),
        f_begin_rendering as dsview::FnCmdBeginRendering as usize
    );
    assert_ne!(
        gdpa(DEVICE, c"vkCmdBeginRenderingKHR"),
        f_begin_rendering_khr as dsview::FnCmdBeginRendering as usize
    );

    // SAFETY: each pointer is our wrapper or the fake driver's function of that type.
    unsafe {
        let ci = as_fn::<FnCreateInstance>(gipa(0, c"vkCreateInstance")).unwrap();
        let app_name = CString::new("Godot").unwrap();
        let eng_name = CString::new("Godot").unwrap();
        let app = ApplicationInfo {
            s_type: APPLICATION_INFO,
            p_next: core::ptr::null(),
            app_name: app_name.as_ptr(),
            app_version: 0,
            engine_name: eng_name.as_ptr(),
            engine_version: 0,
            api_version: 0,
        };
        let ii = InstanceCreateInfo {
            s_type: INSTANCE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            app_info: &app,
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 0,
            extensions: core::ptr::null(),
        };
        let mut inst = core::ptr::null_mut();
        assert_eq!(ci(&ii, core::ptr::null(), &mut inst), SUCCESS);
        let pd = 0x1100 as Handle;

        // Features and extensions are the driver's own answers.
        let gf = as_fn::<FnFeatures>(gipa(INSTANCE, c"vkGetPhysicalDeviceFeatures")).unwrap();
        let mut f = Features([0; FEATURE_COUNT]);
        gf(pd, &mut f);
        assert_eq!(f.0, moltenvk_features().0);

        let ge =
            as_fn::<FnEnumDevExt>(gipa(INSTANCE, c"vkEnumerateDeviceExtensionProperties")).unwrap();
        let mut n = 0;
        assert_eq!(
            ge(pd, core::ptr::null(), &mut n, core::ptr::null_mut()),
            SUCCESS
        );
        assert_eq!(n as usize, moltenvk_extensions().len());

        // vkCreateDevice passes create info unchanged and never calls truth()/fakes_for().
        FEATURES_CALLS.store(0, Ordering::Relaxed);
        ENUM_CALLS.store(0, Ordering::Relaxed);
        let exts = [c"VK_KHR_swapchain".as_ptr()];
        let want = moltenvk_features();
        let di = DeviceCreateInfo {
            s_type: DEVICE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            queue_info_count: 0,
            queue_infos: core::ptr::null(),
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 1,
            extensions: exts.as_ptr(),
            enabled_features: &want,
        };
        let cd = as_fn::<FnCreateDevice>(gipa(INSTANCE, c"vkCreateDevice")).unwrap();
        let mut dev = core::ptr::null_mut();
        assert_eq!(cd(pd, &di, core::ptr::null(), &mut dev), SUCCESS);
        assert_eq!(
            LAST_DEVICE_INFO_PTR.load(Ordering::Relaxed),
            (&raw const di) as usize,
            "create info pointer passed to the driver unchanged"
        );
        assert_eq!(
            (
                FEATURES_CALLS.load(Ordering::Relaxed),
                ENUM_CALLS.load(Ordering::Relaxed)
            ),
            (0, 0),
            "truth()/fakes_for() must not be called in fixes-only mode"
        );

        // Stencil-only view creates a twin and substitutes it in vkCmdBeginRendering.
        let civ = as_fn::<dsview::FnCreateImageView>(gdpa(DEVICE, c"vkCreateImageView")).unwrap();
        let br =
            as_fn::<dsview::FnCmdBeginRendering>(gdpa(DEVICE, c"vkCmdBeginRendering")).unwrap();
        let iv_info = ImageViewCreateInfo {
            s_type: 15,
            p_next: core::ptr::null(),
            flags: 0,
            image: 0x5000,
            view_type: 1,
            format: FORMAT_D32_SFLOAT_S8_UINT,
            components: ComponentMapping {
                r: 0,
                g: 0,
                b: 0,
                a: 0,
            },
            subresource_range: ImageSubresourceRange {
                aspect_mask: ASPECT_STENCIL,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            },
        };
        let before = SEEN.lock().unwrap().len();
        let mut st_view = 0u64;
        assert_eq!(civ(dev, &iv_info, core::ptr::null(), &mut st_view), SUCCESS);
        let st_twin = st_view + 1;
        {
            let s = SEEN.lock().unwrap();
            assert_eq!(s.len(), before + 2, "{s:?}");
            assert_eq!(s[before], "create_view fmt=130 aspect=0x4 swizzle=0,0,0,0");
            assert_eq!(
                s[before + 1],
                "create_view fmt=130 aspect=0x6 swizzle=0,0,0,0"
            );
        }
        let att = RenderingAttachmentInfo {
            s_type: 1000044001,
            p_next: core::ptr::null(),
            image_view: st_view,
            image_layout: 3,
            resolve_mode: RESOLVE_MODE_NONE,
            resolve_image_view: 0,
            resolve_image_layout: 0,
            load_op: LOAD_OP_LOAD,
            store_op: STORE_OP_STORE,
            clear_value: [0; 4],
        };
        let ri = RenderingInfo {
            s_type: 1000044000,
            p_next: core::ptr::null(),
            flags: 0,
            render_area: Rect2D {
                x: 0,
                y: 0,
                width: 64,
                height: 64,
            },
            layer_count: 1,
            view_mask: 0,
            color_attachment_count: 0,
            color_attachments: core::ptr::null(),
            depth_attachment: &att,
            stencil_attachment: &att,
        };
        br(0x9000 as Handle, &ri);
        assert!(
            SEEN.lock()
                .unwrap()
                .last()
                .unwrap()
                .contains(&format!("depth={st_twin:#x}")),
            "twin substituted"
        );

        // Matching shader is rewritten before reaching the driver; non-matching shader keeps the
        // app's own code pointer; driver error on the rewritten words falls back to the app's own;
        // fixes-only mode never touches MODULES.
        let csm = as_fn::<FnCreateShaderModule>(gdpa(DEVICE, c"vkCreateShaderModule")).unwrap();
        let good = elect::tests::godot_unopt();
        let expected = elect::rewrite(&good).unwrap();
        let good_info = ShaderModuleCreateInfo {
            s_type: SHADER_MODULE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            code_size: good.len() * 4,
            code: good.as_ptr(),
        };
        let mut sm1 = 0u64;
        assert_eq!(csm(dev, &good_info, core::ptr::null(), &mut sm1), SUCCESS);
        assert_ne!(
            LAST_SM_CODE_PTR.load(Ordering::Relaxed),
            good.as_ptr() as usize,
            "driver must receive the rewritten words for a matching shader"
        );
        assert_eq!(*LAST_SM_WORDS.lock().unwrap(), expected);

        let plain = fixture("fs_flat");
        let plain_info = ShaderModuleCreateInfo {
            s_type: SHADER_MODULE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            code_size: plain.len() * 4,
            code: plain.as_ptr(),
        };
        let mut sm2 = 0u64;
        assert_eq!(csm(dev, &plain_info, core::ptr::null(), &mut sm2), SUCCESS);
        assert_eq!(
            LAST_SM_CODE_PTR.load(Ordering::Relaxed),
            plain.as_ptr() as usize,
            "driver must receive the app's own pointer for a non-matching shader"
        );

        FAIL_SM_ONCE.store(true, Ordering::Release);
        let mut sm3 = 0u64;
        assert_eq!(csm(dev, &good_info, core::ptr::null(), &mut sm3), SUCCESS);
        assert_eq!(
            LAST_SM_CODE_PTR.load(Ordering::Relaxed),
            good.as_ptr() as usize,
            "driver error with rewritten words must fall back to the app's own"
        );
        assert_eq!(ELECTED_REWRITTEN.load(Ordering::Relaxed), 1);

        let bad_info = ShaderModuleCreateInfo {
            s_type: SHADER_MODULE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            code_size: 3,
            code: core::ptr::null(),
        };
        let mut sm4 = 0u64;
        assert_eq!(csm(dev, &bad_info, core::ptr::null(), &mut sm4), SUCCESS);
        assert!(
            lock(&MODULES).is_none(),
            "fixes-only mode must not touch MODULES"
        );

        let dd = as_fn::<FnDestroyDevice>(gdpa(DEVICE, c"vkDestroyDevice")).unwrap();
        dd(dev, core::ptr::null());
    }
    println!("E2E-OK fixes");
}

fn fixes_no_stencil_scenario() {
    assert_eq!(
        gdpa(DEVICE, c"vkCreateImageView"),
        f_create_image_view as dsview::FnCreateImageView as usize,
        "vkCreateImageView not wrapped when stencil_views is off"
    );
    assert_eq!(
        gdpa(DEVICE, c"vkDestroyImageView"),
        f_destroy_image_view as dsview::FnDestroyImageView as usize,
        "vkDestroyImageView not wrapped when stencil_views is off"
    );
    assert_eq!(
        gdpa(DEVICE, c"vkCmdBeginRendering"),
        f_begin_rendering as dsview::FnCmdBeginRendering as usize,
        "vkCmdBeginRendering not wrapped when stencil_views is off"
    );
    assert_eq!(
        gdpa(DEVICE, c"vkCmdBeginRenderingKHR"),
        f_begin_rendering_khr as dsview::FnCmdBeginRendering as usize,
        "vkCmdBeginRenderingKHR not wrapped when stencil_views is off"
    );
    assert_ne!(
        gdpa(DEVICE, c"vkCreateShaderModule"),
        f_create_sm as FnCreateShaderModule as usize,
        "vkCreateShaderModule still wrapped for elected_writes"
    );
    assert_ne!(
        gipa(INSTANCE, c"vkCreateDevice"),
        f_create_device as FnCreateDevice as usize,
        "vkCreateDevice still wrapped for elected_writes"
    );
    assert_ne!(
        gdpa(DEVICE, c"vkDestroyDevice"),
        f_destroy_device as FnDestroyDevice as usize,
        "vkDestroyDevice still wrapped for elected_writes"
    );
    println!("E2E-OK fixes_no_stencil");
}

fn fixes_no_elected_scenario() {
    assert_eq!(
        gdpa(DEVICE, c"vkCreateShaderModule"),
        f_create_sm as FnCreateShaderModule as usize,
        "vkCreateShaderModule not wrapped when elected_writes is off"
    );
    assert_ne!(
        gdpa(DEVICE, c"vkCreateImageView"),
        f_create_image_view as dsview::FnCreateImageView as usize,
        "vkCreateImageView still wrapped for stencil_views"
    );
    assert_ne!(
        gdpa(DEVICE, c"vkDestroyImageView"),
        f_destroy_image_view as dsview::FnDestroyImageView as usize,
        "vkDestroyImageView still wrapped for stencil_views"
    );
    assert_ne!(
        gdpa(DEVICE, c"vkCmdBeginRendering"),
        f_begin_rendering as dsview::FnCmdBeginRendering as usize,
        "vkCmdBeginRendering still wrapped for stencil_views"
    );
    assert_ne!(
        gdpa(DEVICE, c"vkCmdBeginRenderingKHR"),
        f_begin_rendering_khr as dsview::FnCmdBeginRendering as usize,
        "vkCmdBeginRenderingKHR still wrapped for stencil_views"
    );
    assert_ne!(
        gipa(INSTANCE, c"vkCreateDevice"),
        f_create_device as FnCreateDevice as usize,
        "vkCreateDevice still wrapped for stencil_views"
    );
    assert_ne!(
        gdpa(DEVICE, c"vkDestroyDevice"),
        f_destroy_device as FnDestroyDevice as usize,
        "vkDestroyDevice still wrapped for stencil_views"
    );
    println!("E2E-OK fixes_no_elected");
}

/// The child half: runs only when the parent sets VKDRV_E2E.
#[test]
fn e2e_child() {
    let Ok(scenario) = std::env::var("VKDRV_E2E") else {
        return;
    };
    if scenario == "nodriver" {
        return no_driver();
    }
    assert!(TEST_DRIVER.set((f_gipa, Some(f_gdpa))).is_ok());
    match scenario.as_str() {
        "pass" => pass_through(),
        "blender" => {
            blender(&std::env::var("VMMATE_VK_REFUSE").unwrap_or_else(|_| "discard".into()))
        }
        "first" => blender("first"),
        "dsview" => dsview_scenario(),
        "fixes" => fixes_scenario(),
        "fixes_no_stencil" => fixes_no_stencil_scenario(),
        "fixes_no_elected" => fixes_no_elected_scenario(),
        o => panic!("scenario {o}"),
    }
}

fn run_child(scenario: &str, env: &[(&str, &str)]) -> String {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "--exact",
        "tests::e2e_child",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("VKDRV_E2E", scenario);
    for k in [
        "VMMATE_VK_FEATURES",
        "VMMATE_VK_REFUSE",
        "VMMATE_VK_PV",
        "VMMATE_VK_DRIVER",
        "VMMATE_VK_HIDE",
        "VMMATE_VK_STENCIL_VIEWS",
        "VMMATE_VK_ELECTED_WRITES",
    ] {
        c.env_remove(k);
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(o.status.success(), "{scenario}: {text}");
    text
}

/// Runs a scenario with the child's stderr on the write end of a pipe the caller prepared.
fn run_child_on(
    scenario: &str,
    env: &[(&str, &str)],
    stderr: std::os::fd::OwnedFd,
) -> (bool, String) {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "--exact",
        "tests::e2e_child",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("VKDRV_E2E", scenario)
    .env_remove("VMMATE_VK_HIDE")
    .env_remove("VMMATE_VK_STENCIL_VIEWS")
    .env_remove("VMMATE_VK_ELECTED_WRITES")
    .stderr(std::process::Stdio::from(stderr));
    for (k, v) in env {
        c.env(k, v);
    }
    let o = c.output().unwrap();
    (
        o.status.success(),
        String::from_utf8_lossy(&o.stdout).into_owned(),
    )
}

fn pipe() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    // SAFETY: fds is two ints for pipe() to fill.
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    // SAFETY: both are fresh descriptors this function owns.
    unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    }
}

#[test]
fn e2e_a_log_write_never_aborts_and_never_blocks_long() {
    use std::os::fd::AsRawFd;
    let env = [("VMMATE_VK_FEATURES", "blender"), ("VMMATE_VK_PV", "prove")];
    // the reader is gone: every write fails with EPIPE (SIGPIPE ignored, as in the test runner and Wine)
    let (r, w) = pipe();
    drop(r);
    let (ok, out) = run_child_on("blender", &env, w);
    assert!(ok && out.contains("E2E-OK blender discard"), "{out}");
    // the reader is alive but never reads, and the pipe is already full: each line waits at most
    // LOG_WAIT_MS and is dropped
    let (r, w) = pipe();
    let fd = w.as_raw_fd();
    // SAFETY: fcntl on our own descriptor; the flags are restored before the child gets it.
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above.
    unsafe { libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) };
    let junk = [b'x'; 4096];
    // SAFETY: junk is 4096 readable bytes.
    while unsafe { libc::write(fd, junk.as_ptr().cast(), junk.len()) } > 0 {}
    // SAFETY: as above.
    unsafe { libc::fcntl(fd, libc::F_SETFL, fl) };
    let t = std::time::Instant::now();
    let (ok, out) = run_child_on("blender", &env, w);
    assert!(ok && out.contains("E2E-OK blender discard"), "{out}");
    assert!(
        t.elapsed() < std::time::Duration::from_secs(20),
        "{:?}",
        t.elapsed()
    );
    drop(r);
}

#[test]
fn the_log_prints_the_first_50_of_a_kind_then_every_1000th() {
    assert!((1..=50).all(loud));
    assert!(!loud(51) && !loud(999) && loud(1000) && !loud(1001) && loud(2000));
}

#[test]
fn a_long_log_line_is_cut_to_one_pipe_write() {
    let s = log_line(&"é".repeat(400));
    assert!(s.len() <= LOG_LINE_MAX && s.ends_with("é\n"), "{}", s.len());
    assert_eq!(log_line("short"), "vmmate-vkdrv: short\n");
}

#[test]
fn e2e_pass_through_hands_out_the_drivers_own_pointers() {
    let t = run_child(
        "pass",
        &[
            ("VMMATE_VK_STENCIL_VIEWS", "0"),
            ("VMMATE_VK_ELECTED_WRITES", "0"),
        ],
    );
    assert!(t.contains("E2E-OK pass"), "{t}");
    assert!(!t.contains("vmmate-vkdrv:"), "pass-through is silent: {t}");
    let t = run_child(
        "pass",
        &[
            ("VMMATE_VK_FEATURES", "blender,bogus"),
            ("VMMATE_VK_STENCIL_VIEWS", "0"),
            ("VMMATE_VK_ELECTED_WRITES", "0"),
        ],
    );
    assert!(
        t.contains("E2E-OK pass") && t.contains("profile off"),
        "an unknown word fails closed: {t}"
    );
}

#[test]
fn e2e_fixes_only_twins_stencil_views_and_rewrites_elected_writes() {
    let t = run_child("fixes", &[]);
    assert!(t.contains("E2E-OK fixes"), "{t}");
    assert!(
        t.contains("vmmate-vkdrv: driver test driver; fixes [stencil_views elected_writes]"),
        "{t}"
    );
    assert_eq!(
        t.matches(concat!(
            "fragment shader with one elected writer per subgroup: ",
            "every pixel writes (MoltenVK loses a helper pixel's write)",
        ))
        .count(),
        1,
        "{t}"
    );
    assert!(
        t.contains("summary app \"Godot\": stencil-only attachment views 1; elected-writer fragment shaders 1"),
        "{t}"
    );
}

#[test]
fn e2e_fixes_without_stencil_views_keeps_elected_writes_wrapped() {
    let t = run_child("fixes_no_stencil", &[("VMMATE_VK_STENCIL_VIEWS", "0")]);
    assert!(t.contains("E2E-OK fixes_no_stencil"), "{t}");
    assert!(
        t.contains("vmmate-vkdrv: driver test driver; fixes [elected_writes]"),
        "{t}"
    );
}

#[test]
fn e2e_fixes_without_elected_writes_keeps_stencil_views_wrapped() {
    let t = run_child("fixes_no_elected", &[("VMMATE_VK_ELECTED_WRITES", "0")]);
    assert!(t.contains("E2E-OK fixes_no_elected"), "{t}");
    assert!(
        t.contains("vmmate-vkdrv: driver test driver; fixes [stencil_views]"),
        "{t}"
    );
}

#[test]
fn e2e_blender_profile_discards_refused_pipelines_with_a_line_and_a_count() {
    let t = run_child(
        "blender",
        &[("VMMATE_VK_FEATURES", "blender"), ("VMMATE_VK_PV", "prove")],
    );
    assert!(t.contains("E2E-OK blender discard"), "{t}");
    assert!(t.contains("device for app \"Blender\": reported [geometry_shader logic_op provoking_vertex], enabled by the app [geometry_shader logic_op provoking_vertex]"), "{t}");
    assert!(
        t.contains("refused provoking_vertex app \"Blender\" pid "),
        "{t}"
    );
    assert!(
        t.contains("pipeline 2/3") && t.contains("flat input location 1 may differ per vertex"),
        "{t}"
    );
    assert!(
        t.contains("refused logic_op app \"Blender\"") && t.contains("pipeline 3/3"),
        "{t}"
    );
    assert!(
        t.contains(
            "drawn as discard; refusals 2 (logic_op 1 provoking_vertex 1 geometry_shader 0)"
        ),
        "{t}"
    );
    assert!(t.contains("summary app \"Blender\": fakes [geometry_shader logic_op provoking_vertex] enabled [geometry_shader logic_op provoking_vertex]; pipelines 3; provoking vertex proved 1, first 0; refused 2"), "{t}");
}

#[test]
fn e2e_a_driver_that_does_not_load_fails_vulkan_without_a_crash() {
    let t = run_child(
        "nodriver",
        &[
            ("VMMATE_VK_FEATURES", "blender"),
            ("VMMATE_VK_DRIVER", "/nonexistent/libvulkan_none.so"),
        ],
    );
    assert!(
        t.contains("E2E-OK nodriver") && t.contains("vmmate-vkdrv: no Vulkan driver: "),
        "{t}"
    );
}

#[test]
fn e2e_refuse_error_returns_null_handles_and_feature_not_present() {
    let t = run_child(
        "blender",
        &[
            ("VMMATE_VK_FEATURES", "blender"),
            ("VMMATE_VK_REFUSE", "error"),
            ("VMMATE_VK_PV", "prove"),
        ],
    );
    assert!(
        t.contains("E2E-OK blender error") && t.contains("drawn as error"),
        "{t}"
    );
}

#[test]
fn e2e_pv_first_is_the_default_and_names_and_counts_each_pipeline() {
    let t = run_child("first", &[("VMMATE_VK_FEATURES", "blender")]);
    assert!(t.contains("provoking vertex first"), "{t}");
    assert!(t.contains("E2E-OK blender first"), "{t}");
    assert!(
        t.contains("provoking_vertex_first app \"Blender\"")
            && t.contains("drawn with the first vertex; first 1"),
        "{t}"
    );
}

#[test]
fn e2e_dsview_twins_stencil_only_views() {
    let t = run_child("dsview", &[("VMMATE_VK_FEATURES", "geometry")]);
    assert!(t.contains("E2E-OK dsview"), "{t}");
    let first_use = concat!(
        "stencil-only view used as a depth/stencil attachment: ",
        "drawn through a depth+stencil view (MoltenVK stores no depth otherwise)",
    );
    assert_eq!(t.matches(first_use).count(), 1, "{t}");
    assert!(
        t.contains("stencil-only view twin failed (VkResult -1)"),
        "{t}"
    );
    assert!(t.contains("; stencil-only attachment views 2"), "{t}");
}
