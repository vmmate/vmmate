//! What the app is told about the device, and what the driver is asked for at `vkCreateDevice`.
//! Pure functions over the driver's real answers, so the tests feed them MoltenVK's recorded ones.

use core::ffi::{c_char, c_void};

use crate::chain::{self, Edit, Rebuilt};
use crate::profile::Fakes;
use crate::vk::*;

/// The driver's own answers for one physical device, after the test-only hide.
#[derive(Clone, Copy)]
pub struct Truth {
    pub features: Features,
    pub has_pv_ext: bool,
}

impl Truth {
    /// Which of `wanted` this device lacks: the fakes that apply to it.
    pub fn fakes(&self, wanted: Fakes) -> Fakes {
        let mut f = Fakes::NONE;
        if self.features.0[F_GEOMETRY_SHADER] == 0 {
            f = f.or(Fakes::GEOMETRY);
        }
        if self.features.0[F_LOGIC_OP] == 0 {
            f = f.or(Fakes::LOGIC_OP);
        }
        if !self.has_pv_ext {
            f = f.or(Fakes::PROVOKING);
        }
        f.and(wanted)
    }
}

/// Clear the hidden bits (test drivers made to look like MoltenVK), then set the faked ones.
pub fn report_features(f: &mut Features, hide: Fakes, fakes: Fakes) {
    for (flag, at) in [
        (Fakes::GEOMETRY, F_GEOMETRY_SHADER),
        (Fakes::LOGIC_OP, F_LOGIC_OP),
    ] {
        if hide.has(flag) {
            f.0[at] = 0;
        }
        if fakes.has(flag) {
            f.0[at] = 1;
        }
    }
}

/// The out-chain of `vkGetPhysicalDeviceFeatures2` after the driver filled it: the core features, a
/// chained `VkPhysicalDeviceProvokingVertexFeaturesEXT`, `graphicsPipelineLibrary` cleared in a chained
/// `VkPhysicalDeviceGraphicsPipelineLibraryFeaturesEXT` while the provoking vertex is faked (library parts
/// cannot be proved, so the app must build whole pipelines), and `extendedDynamicState` cleared in a chained
/// `VkPhysicalDeviceExtendedDynamicStateFeaturesEXT` while any fake is on (the extension is hidden then, see
/// `report_extensions`). Bounded walk; only those types are written.
///
/// # Safety
/// `f2` is the app's valid `VkPhysicalDeviceFeatures2` with a valid out-chain.
pub unsafe fn report_features2(f2: *mut Features2, hide: Fakes, fakes: Fakes) {
    // SAFETY: caller's contract.
    let top = unsafe { &mut *f2 };
    if top.s_type == PHYSICAL_DEVICE_FEATURES_2 {
        report_features(&mut top.features, hide, fakes);
    }
    let mut p = top.p_next.cast::<BaseOut>();
    for _ in 0..chain::MAX_LINKS {
        if p.is_null() {
            break;
        }
        // SAFETY: a node of the app's out-chain; its header is read first, its body only for a known type.
        let n = unsafe { &mut *p };
        if n.s_type == PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT
            && (hide.has(Fakes::PROVOKING) || fakes.has(Fakes::PROVOKING))
        {
            // SAFETY: sType says this node is a VkPhysicalDeviceProvokingVertexFeaturesEXT.
            let pv = unsafe { &mut *p.cast::<ProvokingVertexFeatures>() };
            pv.provoking_vertex_last = u32::from(fakes.has(Fakes::PROVOKING));
            pv.transform_feedback_preserves_provoking_vertex = 0;
        }
        if n.s_type == PHYSICAL_DEVICE_GRAPHICS_PIPELINE_LIBRARY_FEATURES_EXT
            && fakes.has(Fakes::PROVOKING)
        {
            // SAFETY: sType says this is a VkPhysicalDeviceGraphicsPipelineLibraryFeaturesEXT: the header, then
            // one VkBool32.
            unsafe { *p.add(1).cast::<u32>() = 0 };
        }
        if n.s_type == PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_FEATURES_EXT && fakes.any() {
            // SAFETY: sType says this is a VkPhysicalDeviceExtendedDynamicStateFeaturesEXT: the header, then
            // one VkBool32.
            unsafe { *p.add(1).cast::<u32>() = 0 };
        }
        p = n.p_next;
    }
}

/// The out-chain of `vkGetPhysicalDeviceProperties2`: a chained `VkPhysicalDeviceProvokingVertexPropertiesEXT`
/// gets the minimal answer (no per-pipeline mode mixing, no transform feedback) when the extension is faked.
///
/// # Safety
/// `head` is the app's valid out-chain (the pNext of its `VkPhysicalDeviceProperties2`).
pub unsafe fn report_properties2_chain(head: *mut c_void, fakes: Fakes) {
    if !fakes.has(Fakes::PROVOKING) {
        return;
    }
    let mut p = head.cast::<BaseOut>();
    for _ in 0..chain::MAX_LINKS {
        if p.is_null() {
            break;
        }
        // SAFETY: as in report_features2.
        let n = unsafe { &mut *p };
        if n.s_type == PHYSICAL_DEVICE_PROVOKING_VERTEX_PROPERTIES_EXT {
            // SAFETY: sType says this is a VkPhysicalDeviceProvokingVertexPropertiesEXT.
            let pv = unsafe { &mut *p.cast::<ProvokingVertexProperties>() };
            pv.provoking_vertex_mode_per_pipeline = 0;
            pv.transform_feedback_preserves_triangle_fan_provoking_vertex = 0;
        }
        p = n.p_next;
    }
}

/// An extension's name as bytes (up to its NUL, at most 256).
pub fn ext_name(e: &ExtensionProperties) -> &[u8] {
    // SAFETY: c_char and u8 have the same layout; the slice stays inside the array.
    let b =
        unsafe { core::slice::from_raw_parts(e.name.as_ptr().cast::<u8>(), MAX_EXTENSION_NAME) };
    &b[..b.iter().position(|&c| c == 0).unwrap_or(MAX_EXTENSION_NAME)]
}

fn extension(name: &[u8], spec: u32) -> ExtensionProperties {
    let mut e = ExtensionProperties {
        name: [0; MAX_EXTENSION_NAME],
        spec_version: spec,
    };
    for (d, s) in e
        .name
        .iter_mut()
        .zip(name.iter().take(MAX_EXTENSION_NAME - 1))
    {
        *d = *s as c_char;
    }
    e
}

/// The list the app sees: the driver's (hidden ones removed) plus `VK_EXT_provoking_vertex` when faked.
/// While it is faked, `VK_EXT_graphics_pipeline_library` is hidden: a pipeline built from library parts
/// cannot be proved, so every one would be refused. While any fake is on (a Blender profile),
/// `VK_EXT_extended_dynamic_state` is hidden: Blender's own macOS build never uses it on MoltenVK
/// (vk_backend.cc:665-667, `#ifdef __APPLE__`), and its Windows build drew no shaded mesh surfaces
/// on MoltenVK with it (VKF1 Mac pass r3, 13 Nov 2026).
pub fn report_extensions(
    real: &[ExtensionProperties],
    hide: Fakes,
    fakes: Fakes,
) -> Vec<ExtensionProperties> {
    let mut v: Vec<ExtensionProperties> = real
        .iter()
        .filter(|e| !(hide.has(Fakes::PROVOKING) && ext_name(e) == EXT_PROVOKING_VERTEX))
        .filter(|e| !(fakes.has(Fakes::PROVOKING) && ext_name(e) == EXT_GRAPHICS_PIPELINE_LIBRARY))
        .filter(|e| !(fakes.any() && ext_name(e) == EXT_EXTENDED_DYNAMIC_STATE))
        .copied()
        .collect();
    if fakes.has(Fakes::PROVOKING) && !v.iter().any(|e| ext_name(e) == EXT_PROVOKING_VERTEX) {
        v.push(extension(EXT_PROVOKING_VERTEX, EXT_PROVOKING_VERTEX_SPEC));
    }
    v
}

/// Has the extension, after the hide.
pub fn has_pv_ext(real: &[ExtensionProperties], hide: Fakes) -> bool {
    !hide.has(Fakes::PROVOKING) && real.iter().any(|e| ext_name(e) == EXT_PROVOKING_VERTEX)
}

/// The `vkCreateDevice` the driver gets: every faked (or hidden) bit cleared, the faked extension's name
/// dropped, the provoking-vertex features struct unlinked; and which fakes the app enabled.
pub struct DeviceRewrite {
    pub info: DeviceCreateInfo,
    pub enabled: Fakes,
    _features: Option<Box<Features>>,
    _names: Vec<*const c_char>,
    _chain: Option<Rebuilt>,
}

fn strip_features2(b: &mut [u8]) {
    strip_bits(
        b,
        core::mem::offset_of!(Features2, features),
        STRIP.with(|s| s.get()),
    );
}

fn strip_pv_last(b: &mut [u8]) {
    let at = core::mem::offset_of!(ProvokingVertexFeatures, provoking_vertex_last);
    b[at..at + 4].copy_from_slice(&0u32.to_ne_bytes());
}

fn strip_bits(b: &mut [u8], base: usize, strip: Fakes) {
    for (flag, i) in [
        (Fakes::GEOMETRY, F_GEOMETRY_SHADER),
        (Fakes::LOGIC_OP, F_LOGIC_OP),
    ] {
        if strip.has(flag) {
            let at = base + i * 4;
            b[at..at + 4].copy_from_slice(&0u32.to_ne_bytes());
        }
    }
}

std::thread_local! {
    // the strip set for strip_features2 (chain::Edit::Change takes a plain fn)
    static STRIP: core::cell::Cell<Fakes> = const { core::cell::Cell::new(Fakes::NONE) };
}

/// # Safety
/// `info` is the app's valid `VkDeviceCreateInfo` (chain, name array and feature pointers included). The
/// result points into it and must not outlive the `vkCreateDevice` call.
pub unsafe fn rewrite_device(
    info: &DeviceCreateInfo,
    hide: Fakes,
    fakes: Fakes,
    real_pv_ext: bool,
) -> Result<DeviceRewrite, String> {
    let strip = fakes.or(hide);
    let mut enabled = Fakes::NONE;
    let mut out = *info;
    let mut feats = None;
    if !info.enabled_features.is_null() {
        // SAFETY: caller's contract.
        let mut f = unsafe { *info.enabled_features };
        enabled = enabled.or(requested(&f).and(fakes));
        strip_bits(
            // SAFETY: Features is plain old data of FEATURE_COUNT u32s.
            unsafe {
                core::slice::from_raw_parts_mut(
                    (&raw mut f).cast::<u8>(),
                    core::mem::size_of::<Features>(),
                )
            },
            0,
            strip,
        );
        let b = Box::new(f);
        out.enabled_features = &raw const *b;
        feats = Some(b);
    }
    // SAFETY: caller's contract.
    if let Some(f2) = unsafe { chain::find(info.p_next, PHYSICAL_DEVICE_FEATURES_2) } {
        // SAFETY: sType says this is a VkPhysicalDeviceFeatures2.
        enabled = enabled.or(requested(&unsafe { &*f2.cast::<Features2>() }.features).and(fakes));
    }
    let drop_pv = strip.has(Fakes::PROVOKING) && !real_pv_ext;
    // SAFETY: caller's contract.
    let pv = unsafe { chain::find(info.p_next, PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT) };
    if let Some(pv) = pv {
        // SAFETY: sType says this is a VkPhysicalDeviceProvokingVertexFeaturesEXT.
        if unsafe { &*pv.cast::<ProvokingVertexFeatures>() }.provoking_vertex_last != 0 {
            enabled = enabled.or(fakes.and(Fakes::PROVOKING));
        }
    }
    STRIP.with(|s| s.set(strip));
    // SAFETY: caller's contract.
    let rebuilt = unsafe {
        chain::rebuild(info.p_next, |s| match s {
            PHYSICAL_DEVICE_FEATURES_2
                if strip.has(Fakes::GEOMETRY) || strip.has(Fakes::LOGIC_OP) =>
            {
                Edit::Change(strip_features2)
            }
            // the Vulkan loader's own link (Linux tests run as a loader ICD): no driver reads it, and
            // vk.xml gives no size to copy it by
            LOADER_DEVICE_CREATE_INFO => Edit::Drop,
            PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT if drop_pv => Edit::Drop,
            PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT if strip.has(Fakes::PROVOKING) => {
                Edit::Change(strip_pv_last)
            }
            _ => Edit::Keep,
        })
    }?;
    out.p_next = rebuilt.head;
    let mut names = vec![];
    if info.extension_count > 4096 {
        return Err(format!("{} extension names", info.extension_count));
    }
    for i in 0..info.extension_count as usize {
        // SAFETY: the app's array of extension_count NUL-terminated names.
        let p = unsafe { *info.extensions.add(i) };
        // SAFETY: as above (a name is at most 256 bytes; strnlen-like bounded read via CStr is the app's promise).
        let name = unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes();
        if name == EXT_PROVOKING_VERTEX {
            enabled = enabled.or(fakes.and(Fakes::PROVOKING));
            if drop_pv {
                continue;
            }
        }
        names.push(p);
    }
    out.extension_count = names.len() as u32;
    out.extensions = if names.is_empty() {
        core::ptr::null()
    } else {
        names.as_ptr()
    };
    Ok(DeviceRewrite {
        info: out,
        enabled,
        _features: feats,
        _names: names,
        _chain: Some(rebuilt),
    })
}

fn requested(f: &Features) -> Fakes {
    let mut r = Fakes::NONE;
    if f.0[F_GEOMETRY_SHADER] != 0 {
        r = r.or(Fakes::GEOMETRY);
    }
    if f.0[F_LOGIC_OP] != 0 {
        r = r.or(Fakes::LOGIC_OP);
    }
    r
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::ffi::CString;

    /// MoltenVK 1.4.0 on the M2 (12 Nov 2026).
    pub const VK_TXT: &str = include_str!("../tests/data/moltenvk-1.4.0-m2-vk.txt");

    const FEATURE_NAMES: [&str; FEATURE_COUNT] = [
        "robustBufferAccess",
        "fullDrawIndexUint32",
        "imageCubeArray",
        "independentBlend",
        "geometryShader",
        "tessellationShader",
        "sampleRateShading",
        "dualSrcBlend",
        "logicOp",
        "multiDrawIndirect",
        "drawIndirectFirstInstance",
        "depthClamp",
        "depthBiasClamp",
        "fillModeNonSolid",
        "depthBounds",
        "wideLines",
        "largePoints",
        "alphaToOne",
        "multiViewport",
        "samplerAnisotropy",
        "textureCompressionETC2",
        "textureCompressionASTC_LDR",
        "textureCompressionBC",
        "occlusionQueryPrecise",
        "pipelineStatisticsQuery",
        "vertexPipelineStoresAndAtomics",
        "fragmentStoresAndAtomics",
        "shaderTessellationAndGeometryPointSize",
        "shaderImageGatherExtended",
        "shaderStorageImageExtendedFormats",
        "shaderStorageImageMultisample",
        "shaderStorageImageReadWithoutFormat",
        "shaderStorageImageWriteWithoutFormat",
        "shaderUniformBufferArrayDynamicIndexing",
        "shaderSampledImageArrayDynamicIndexing",
        "shaderStorageBufferArrayDynamicIndexing",
        "shaderStorageImageArrayDynamicIndexing",
        "shaderClipDistance",
        "shaderCullDistance",
        "shaderFloat64",
        "shaderInt64",
        "shaderInt16",
        "shaderResourceResidency",
        "shaderResourceMinLod",
        "sparseBinding",
        "sparseResidencyBuffer",
        "sparseResidencyImage2D",
        "sparseResidencyImage3D",
        "sparseResidency2Samples",
        "sparseResidency4Samples",
        "sparseResidency8Samples",
        "sparseResidency16Samples",
        "sparseResidencyAliased",
        "variableMultisampleRate",
        "inheritedQueries",
    ];

    /// MoltenVK's recorded 1.0 features: every bit on except the `features 1.0 OFF:` list.
    pub fn moltenvk_features() -> Features {
        let off: Vec<&str> = VK_TXT
            .lines()
            .find_map(|l| l.strip_prefix("features 1.0 OFF: "))
            .expect("vk.txt has the 1.0 OFF line")
            .split_whitespace()
            .collect();
        for o in &off {
            assert!(FEATURE_NAMES.contains(o), "vk.txt names {o}");
        }
        Features(core::array::from_fn(|i| {
            u32::from(!off.contains(&FEATURE_NAMES[i]))
        }))
    }

    /// MoltenVK's recorded device extensions.
    pub fn moltenvk_extensions() -> Vec<ExtensionProperties> {
        let line = VK_TXT
            .lines()
            .find_map(|l| l.strip_prefix("device extensions "))
            .expect("extensions line");
        let (n, list) = line.split_once(": ").unwrap();
        let v: Vec<_> = list
            .split_whitespace()
            .map(|e| extension(e.as_bytes(), 1))
            .collect();
        assert_eq!(v.len(), n.parse::<usize>().unwrap());
        v
    }

    /// Blender 5.2's Windows device check (vk_backend.cc:141-222), the parts this crate touches.
    fn blender52_missing(f: &Features, exts: &[ExtensionProperties]) -> Vec<&'static str> {
        let mut m = vec![];
        if f.0[F_GEOMETRY_SHADER] == 0 {
            m.push("geometry shaders");
        }
        if f.0[F_LOGIC_OP] == 0 {
            m.push("logical operations");
        }
        if !exts.iter().any(|e| ext_name(e) == EXT_PROVOKING_VERTEX) {
            m.push("VK_EXT_provoking_vertex");
        }
        m
    }

    fn moltenvk_truth() -> Truth {
        Truth {
            features: moltenvk_features(),
            has_pv_ext: has_pv_ext(&moltenvk_extensions(), Fakes::NONE),
        }
    }

    #[test]
    fn moltenvk_as_recorded_misses_exactly_blenders_three() {
        let f = moltenvk_features();
        let e = moltenvk_extensions();
        assert_eq!(
            blender52_missing(&f, &e),
            [
                "geometry shaders",
                "logical operations",
                "VK_EXT_provoking_vertex"
            ]
        );
        assert!(
            VK_TXT.contains(
                "missing [geometry shaders, logical operations, VK_EXT_provoking_vertex]"
            )
        );
        for need in [
            "VK_KHR_fragment_shader_barycentric",
            "VK_EXT_shader_viewport_index_layer",
            "VK_KHR_dynamic_rendering",
        ] {
            assert!(e.iter().any(|x| ext_name(x) == need.as_bytes()), "{need}");
        }
    }

    #[test]
    fn the_blender_profile_passes_the_check_and_changes_nothing_else() {
        let t = moltenvk_truth();
        let fakes = t.fakes(Fakes::ALL);
        assert_eq!(fakes, Fakes::ALL);
        let mut f = moltenvk_features();
        report_features(&mut f, Fakes::NONE, fakes);
        let e = report_extensions(&moltenvk_extensions(), Fakes::NONE, fakes);
        assert!(blender52_missing(&f, &e).is_empty());
        let before = moltenvk_features();
        for (i, name) in FEATURE_NAMES.iter().enumerate() {
            if i != F_GEOMETRY_SHADER && i != F_LOGIC_OP {
                assert_eq!(f.0[i], before.0[i], "{name}");
            }
        }
        // VK_EXT_provoking_vertex added, VK_EXT_extended_dynamic_state hidden, nothing else changed
        assert_eq!(e.len(), moltenvk_extensions().len());
        assert!(!e.iter().any(|x| ext_name(x) == EXT_EXTENDED_DYNAMIC_STATE));
        assert_eq!(ext_name(e.last().unwrap()), EXT_PROVOKING_VERTEX);
        assert_eq!(e.last().unwrap().spec_version, 1);
    }

    #[test]
    fn blender_5_3_gets_only_geometry_and_off_is_byte_identical() {
        let t = moltenvk_truth();
        let fakes = t.fakes(Fakes::GEOMETRY);
        let mut f = moltenvk_features();
        report_features(&mut f, Fakes::NONE, fakes);
        assert_eq!(f.0[F_GEOMETRY_SHADER], 1);
        assert_eq!(f.0[F_LOGIC_OP], 0);
        let shown = report_extensions(&moltenvk_extensions(), Fakes::NONE, fakes);
        let less: Vec<_> = moltenvk_extensions()
            .into_iter()
            .filter(|x| ext_name(x) != EXT_EXTENDED_DYNAMIC_STATE)
            .collect();
        assert_eq!(
            shown.len(),
            less.len(),
            "only VK_EXT_extended_dynamic_state hidden"
        );
        assert_eq!(
            report_extensions(&moltenvk_extensions(), Fakes::NONE, Fakes::NONE).len(),
            moltenvk_extensions().len()
        );
        let mut g = moltenvk_features();
        report_features(&mut g, Fakes::NONE, Fakes::NONE);
        assert_eq!(g.0, moltenvk_features().0);
    }

    #[test]
    fn a_driver_that_has_a_feature_is_never_faked_for_it() {
        let mut feats = moltenvk_features();
        feats.0[F_LOGIC_OP] = 1;
        let mut ext = moltenvk_extensions();
        ext.push(extension(EXT_PROVOKING_VERTEX, 1));
        let t = Truth {
            features: feats,
            has_pv_ext: has_pv_ext(&ext, Fakes::NONE),
        };
        assert_eq!(t.fakes(Fakes::ALL), Fakes::GEOMETRY);
        assert_eq!(
            report_extensions(&ext, Fakes::NONE, t.fakes(Fakes::ALL)).len(),
            ext.len() - 1,
            "only VK_EXT_extended_dynamic_state hidden"
        );
        // hiding makes a capable driver look like MoltenVK
        assert!(!has_pv_ext(&ext, Fakes::PROVOKING));
        let shown = report_extensions(&ext, Fakes::PROVOKING, Fakes::NONE);
        assert!(!shown.iter().any(|e| ext_name(e) == EXT_PROVOKING_VERTEX));
    }

    #[test]
    fn features2_fakes_the_provoking_vertex_struct_and_nothing_else_in_the_chain() {
        let mut pv = ProvokingVertexFeatures {
            s_type: PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT,
            p_next: core::ptr::null_mut(),
            provoking_vertex_last: 0,
            transform_feedback_preserves_provoking_vertex: 7,
        };
        let mut gpl = [0u64; 3];
        gpl[0] = PHYSICAL_DEVICE_GRAPHICS_PIPELINE_LIBRARY_FEATURES_EXT as u64;
        gpl[1] = (&raw mut pv) as u64;
        gpl[2] = 0x5a5a_5a5a_0000_0001;
        let mut other = [0x5a5a_5a5a_5a5a_5a5au64; 8];
        other[0] = 49;
        other[1] = gpl.as_mut_ptr() as u64;
        let mut f2 = Features2 {
            s_type: PHYSICAL_DEVICE_FEATURES_2,
            p_next: other.as_mut_ptr().cast(),
            features: moltenvk_features(),
        };
        // SAFETY: f2 -> other (a Vulkan11Features-sized blob) -> pv is a valid out-chain here.
        unsafe { report_features2(&raw mut f2, Fakes::NONE, Fakes::ALL) };
        assert_eq!(f2.features.0[F_GEOMETRY_SHADER], 1);
        assert_eq!(f2.features.0[F_LOGIC_OP], 1);
        assert_eq!(
            (
                pv.provoking_vertex_last,
                pv.transform_feedback_preserves_provoking_vertex
            ),
            (1, 0)
        );
        assert!(
            other[2..].iter().all(|&b| b == 0x5a5a_5a5a_5a5a_5a5a),
            "an unrelated node is never written"
        );
        assert_eq!(
            gpl[2], 0x5a5a_5a5a_0000_0000,
            "graphicsPipelineLibrary cleared, nothing after it"
        );
        gpl[2] = 1;
        let mut f2 = Features2 {
            s_type: PHYSICAL_DEVICE_FEATURES_2,
            p_next: gpl.as_mut_ptr().cast(),
            features: moltenvk_features(),
        };
        // SAFETY: as above.
        unsafe { report_features2(&raw mut f2, Fakes::NONE, Fakes::GEOMETRY) };
        assert_eq!(gpl[2], 1, "kept when the provoking vertex is not faked");
    }

    #[test]
    fn features2_clears_extended_dynamic_state_while_any_fake_is_on() {
        let run = |fakes: Fakes| {
            let mut eds = [0u64; 3];
            eds[0] = PHYSICAL_DEVICE_EXTENDED_DYNAMIC_STATE_FEATURES_EXT as u64;
            eds[2] = 0x5a5a_5a5a_0000_0001;
            let mut f2 = Features2 {
                s_type: PHYSICAL_DEVICE_FEATURES_2,
                p_next: eds.as_mut_ptr().cast(),
                features: moltenvk_features(),
            };
            // SAFETY: f2 -> eds (a header and one VkBool32, padded) is a valid out-chain here.
            unsafe { report_features2(&raw mut f2, Fakes::NONE, fakes) };
            eds[2]
        };
        assert_eq!(
            run(Fakes::ALL),
            0x5a5a_5a5a_0000_0000,
            "extendedDynamicState cleared, nothing after it"
        );
        assert_eq!(run(Fakes::GEOMETRY), 0x5a5a_5a5a_0000_0000);
        assert_eq!(
            run(Fakes::NONE),
            0x5a5a_5a5a_0000_0001,
            "kept with no profile"
        );
    }

    #[test]
    fn pipeline_libraries_are_hidden_only_while_the_provoking_vertex_is_faked() {
        let mut ext = moltenvk_extensions();
        ext.push(extension(EXT_GRAPHICS_PIPELINE_LIBRARY, 1));
        let has = |v: &[ExtensionProperties]| {
            v.iter()
                .any(|e| ext_name(e) == EXT_GRAPHICS_PIPELINE_LIBRARY)
        };
        assert!(!has(&report_extensions(&ext, Fakes::NONE, Fakes::ALL)));
        assert!(has(&report_extensions(&ext, Fakes::NONE, Fakes::GEOMETRY)));
        assert!(has(&report_extensions(&ext, Fakes::NONE, Fakes::NONE)));
    }

    #[test]
    fn extended_dynamic_state_is_hidden_while_any_fake_is_on() {
        let mut ext = moltenvk_extensions();
        ext.push(extension(EXT_EXTENDED_DYNAMIC_STATE, 1));
        let has =
            |v: &[ExtensionProperties]| v.iter().any(|e| ext_name(e) == EXT_EXTENDED_DYNAMIC_STATE);
        assert!(!has(&report_extensions(&ext, Fakes::NONE, Fakes::ALL)));
        assert!(!has(&report_extensions(&ext, Fakes::NONE, Fakes::GEOMETRY)));
        assert!(has(&report_extensions(&ext, Fakes::NONE, Fakes::NONE)));
        assert!(has(&report_extensions(&ext, Fakes::PROVOKING, Fakes::NONE)));
    }

    #[test]
    fn create_device_strips_every_fake_and_keeps_the_rest() {
        let pv = ProvokingVertexFeatures {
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
            p_next: (&raw const pv).cast_mut().cast(),
            features: want,
        };
        let names: Vec<CString> = [
            "VK_KHR_swapchain",
            "VK_EXT_provoking_vertex",
            "VK_KHR_dynamic_rendering",
        ]
        .iter()
        .map(|s| CString::new(*s).unwrap())
        .collect();
        let ptrs: Vec<*const c_char> = names.iter().map(|c| c.as_ptr()).collect();
        // the loader's own link first, as the Khronos loader passes it to an ICD (seen with Blender on
        // lavapipe): dropped, never copied
        let loader = BaseIn {
            s_type: LOADER_DEVICE_CREATE_INFO,
            p_next: (&raw const f2).cast(),
        };
        let info = DeviceCreateInfo {
            s_type: DEVICE_CREATE_INFO,
            p_next: (&raw const loader).cast(),
            flags: 0,
            queue_info_count: 0,
            queue_infos: core::ptr::null(),
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 3,
            extensions: ptrs.as_ptr(),
            enabled_features: core::ptr::null(),
        };
        // SAFETY: info and everything it points to live on this frame.
        let r = unsafe { rewrite_device(&info, Fakes::NONE, Fakes::ALL, false) }.unwrap();
        assert_eq!(r.enabled, Fakes::ALL);
        // SAFETY: r.info.p_next is our copy of f2.
        let c = unsafe { &*r.info.p_next.cast::<Features2>() };
        assert_eq!(c.s_type, PHYSICAL_DEVICE_FEATURES_2);
        assert_eq!(
            (c.features.0[F_GEOMETRY_SHADER], c.features.0[F_LOGIC_OP]),
            (0, 0)
        );
        assert!(
            c.p_next.is_null(),
            "the provoking-vertex struct is unlinked"
        );
        for i in 0..FEATURE_COUNT {
            if i != F_GEOMETRY_SHADER && i != F_LOGIC_OP {
                assert_eq!(c.features.0[i], want.0[i]);
            }
        }
        assert_eq!(r.info.extension_count, 2);
        // SAFETY: two names from the app's array.
        let got: Vec<&[u8]> = (0..2)
            .map(|i| unsafe { core::ffi::CStr::from_ptr(*r.info.extensions.add(i)) }.to_bytes())
            .collect();
        assert_eq!(
            got,
            [b"VK_KHR_swapchain".as_slice(), b"VK_KHR_dynamic_rendering"]
        );
        assert_eq!(
            f2.features.0[F_GEOMETRY_SHADER], 1,
            "the app's struct is untouched"
        );
        assert_eq!(info.extension_count, 3);
    }

    #[test]
    fn create_device_with_enabled_features_pointer_and_nothing_faked_requested() {
        let mut want = moltenvk_features();
        want.0[F_GEOMETRY_SHADER] = 1;
        let info = DeviceCreateInfo {
            s_type: DEVICE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            queue_info_count: 0,
            queue_infos: core::ptr::null(),
            layer_count: 0,
            layers: core::ptr::null(),
            extension_count: 0,
            extensions: core::ptr::null(),
            enabled_features: &raw const want,
        };
        // SAFETY: as above.
        let r = unsafe { rewrite_device(&info, Fakes::NONE, Fakes::GEOMETRY, false) }.unwrap();
        assert_eq!(r.enabled, Fakes::GEOMETRY);
        // SAFETY: our boxed copy.
        assert_eq!(unsafe { &*r.info.enabled_features }.0[F_GEOMETRY_SHADER], 0);
        assert_eq!(want.0[F_GEOMETRY_SHADER], 1);
        assert!(r.info.p_next.is_null());
        // nothing faked: the app's pointers pass as they are
        // SAFETY: as above.
        let r = unsafe { rewrite_device(&info, Fakes::NONE, Fakes::NONE, false) }.unwrap();
        assert_eq!(r.enabled, Fakes::NONE);
        // SAFETY: our copy.
        assert_eq!(unsafe { &*r.info.enabled_features }.0, want.0);
    }
}
