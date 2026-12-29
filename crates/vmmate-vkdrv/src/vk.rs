//! The Vulkan C API this crate uses, declared by hand: only the handful of types it reads or builds.
//! Every layout is checked against vk.xml's (src/registry.rs, scripts/gen-vkdrv.py) at compile time.

use core::ffi::{c_char, c_void};

pub use crate::registry::*;

pub type VkResult = i32;
pub type VkBool32 = u32;
pub type Handle = *mut c_void;
pub type Pfn = Option<unsafe extern "C" fn()>;
pub type GetProcAddr = unsafe extern "C" fn(Handle, *const c_char) -> Pfn;

pub const SUCCESS: VkResult = 0;
pub const INCOMPLETE: VkResult = 5;
pub const ERROR_OUT_OF_HOST_MEMORY: VkResult = -1;
pub const ERROR_INITIALIZATION_FAILED: VkResult = -3;
pub const ERROR_FEATURE_NOT_PRESENT: VkResult = -8;

pub const STAGE_VERTEX: u32 = 0x1;
pub const STAGE_TESS_CONTROL: u32 = 0x2;
pub const STAGE_TESS_EVAL: u32 = 0x4;
pub const STAGE_GEOMETRY: u32 = 0x8;
pub const STAGE_FRAGMENT: u32 = 0x10;

pub const TOPOLOGY_POINT_LIST: i32 = 0;
pub const TOPOLOGY_LINE_LIST_WITH_ADJACENCY: i32 = 6;
pub const TOPOLOGY_TRIANGLE_STRIP_WITH_ADJACENCY: i32 = 9;
pub const RATE_VERTEX: i32 = 0;
pub const PROVOKING_LAST: i32 = 1;

pub const FORMAT_D16_UNORM_S8_UINT: i32 = 128;
pub const FORMAT_D24_UNORM_S8_UINT: i32 = 129;
pub const FORMAT_D32_SFLOAT_S8_UINT: i32 = 130;
pub const ASPECT_DEPTH: u32 = 0x2;
pub const ASPECT_STENCIL: u32 = 0x4;
pub const IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT: u32 = 0x20;

pub const EXT_PROVOKING_VERTEX: &[u8] = b"VK_EXT_provoking_vertex";
pub const EXT_PROVOKING_VERTEX_SPEC: u32 = 1;
pub const EXT_GRAPHICS_PIPELINE_LIBRARY: &[u8] = b"VK_EXT_graphics_pipeline_library";
pub const EXT_EXTENDED_DYNAMIC_STATE: &[u8] = b"VK_EXT_extended_dynamic_state";
pub const MAX_EXTENSION_NAME: usize = 256;

/// `VkPhysicalDeviceFeatures`: 55 VkBool32 in vk.xml's order.
pub const FEATURE_COUNT: usize = 55;
pub const F_GEOMETRY_SHADER: usize = 4;
pub const F_LOGIC_OP: usize = 8;

#[repr(C)]
pub struct BaseIn {
    pub s_type: i32,
    pub p_next: *const BaseIn,
}

#[repr(C)]
pub struct BaseOut {
    pub s_type: i32,
    pub p_next: *mut BaseOut,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Features(pub [VkBool32; FEATURE_COUNT]);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Features2 {
    pub s_type: i32,
    pub p_next: *mut c_void,
    pub features: Features,
}

#[repr(C)]
pub struct ProvokingVertexFeatures {
    pub s_type: i32,
    pub p_next: *mut c_void,
    pub provoking_vertex_last: VkBool32,
    pub transform_feedback_preserves_provoking_vertex: VkBool32,
}

#[repr(C)]
pub struct ProvokingVertexProperties {
    pub s_type: i32,
    pub p_next: *mut c_void,
    pub provoking_vertex_mode_per_pipeline: VkBool32,
    pub transform_feedback_preserves_triangle_fan_provoking_vertex: VkBool32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ExtensionProperties {
    pub name: [c_char; MAX_EXTENSION_NAME],
    pub spec_version: u32,
}

#[repr(C)]
pub struct ApplicationInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub app_name: *const c_char,
    pub app_version: u32,
    pub engine_name: *const c_char,
    pub engine_version: u32,
    pub api_version: u32,
}

#[repr(C)]
pub struct InstanceCreateInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub app_info: *const ApplicationInfo,
    pub layer_count: u32,
    pub layers: *const *const c_char,
    pub extension_count: u32,
    pub extensions: *const *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DeviceCreateInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub queue_info_count: u32,
    pub queue_infos: *const c_void,
    pub layer_count: u32,
    pub layers: *const *const c_char,
    pub extension_count: u32,
    pub extensions: *const *const c_char,
    pub enabled_features: *const Features,
}

#[repr(C)]
pub struct ShaderModuleCreateInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub code_size: usize,
    pub code: *const u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ShaderStage {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub stage: u32,
    pub module: u64,
    pub name: *const c_char,
    pub specialization: *const c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GraphicsPipelineCreateInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub stage_count: u32,
    pub stages: *const ShaderStage,
    pub vertex_input: *const VertexInputState,
    pub input_assembly: *const InputAssemblyState,
    pub tessellation: *const c_void,
    pub viewport: *const c_void,
    pub rasterization: *const RasterizationState,
    pub multisample: *const c_void,
    pub depth_stencil: *const c_void,
    pub color_blend: *const ColorBlendState,
    pub dynamic: *const DynamicState,
    pub layout: u64,
    pub render_pass: u64,
    pub subpass: u32,
    pub base_pipeline: u64,
    pub base_index: i32,
}

#[repr(C)]
pub struct VertexInputState {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub binding_count: u32,
    pub bindings: *const VertexBinding,
    pub attribute_count: u32,
    pub attributes: *const VertexAttribute,
}

#[repr(C)]
pub struct VertexBinding {
    pub binding: u32,
    pub stride: u32,
    pub input_rate: i32,
}

#[repr(C)]
pub struct VertexAttribute {
    pub location: u32,
    pub binding: u32,
    pub format: i32,
    pub offset: u32,
}

#[repr(C)]
pub struct InputAssemblyState {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub topology: i32,
    pub primitive_restart: VkBool32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RasterizationState {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub depth_clamp: VkBool32,
    pub discard: VkBool32,
    pub polygon_mode: i32,
    pub cull_mode: u32,
    pub front_face: i32,
    pub depth_bias: VkBool32,
    pub depth_bias_constant: f32,
    pub depth_bias_clamp: f32,
    pub depth_bias_slope: f32,
    pub line_width: f32,
}

#[repr(C)]
pub struct ProvokingVertexState {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub mode: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ColorBlendState {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub logic_op_enable: VkBool32,
    pub logic_op: i32,
    pub attachment_count: u32,
    pub attachments: *const c_void,
    pub blend_constants: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DynamicState {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub count: u32,
    pub states: *const i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ComponentMapping {
    pub r: i32,
    pub g: i32,
    pub b: i32,
    pub a: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ImageSubresourceRange {
    pub aspect_mask: u32,
    pub base_mip_level: u32,
    pub level_count: u32,
    pub base_array_layer: u32,
    pub layer_count: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ImageViewCreateInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub image: u64,
    pub view_type: i32,
    pub format: i32,
    pub components: ComponentMapping,
    pub subresource_range: ImageSubresourceRange,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Rect2D {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RenderingAttachmentInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub image_view: u64,
    pub image_layout: i32,
    pub resolve_mode: i32,
    pub resolve_image_view: u64,
    pub resolve_image_layout: i32,
    pub load_op: i32,
    pub store_op: i32,
    pub clear_value: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RenderingInfo {
    pub s_type: i32,
    pub p_next: *const c_void,
    pub flags: u32,
    pub render_area: Rect2D,
    pub layer_count: u32,
    pub view_mask: u32,
    pub color_attachment_count: u32,
    pub color_attachments: *const RenderingAttachmentInfo,
    pub depth_attachment: *const RenderingAttachmentInfo,
    pub stencil_attachment: *const RenderingAttachmentInfo,
}

const _: () = {
    use core::mem::{offset_of, size_of};
    assert!(size_of::<ApplicationInfo>() == SIZE_VkApplicationInfo);
    assert!(size_of::<InstanceCreateInfo>() == SIZE_VkInstanceCreateInfo);
    assert!(size_of::<Features>() == SIZE_VkPhysicalDeviceFeatures);
    assert!(size_of::<Features2>() == SIZE_VkPhysicalDeviceFeatures2);
    assert!(
        size_of::<ProvokingVertexFeatures>() == SIZE_VkPhysicalDeviceProvokingVertexFeaturesEXT
    );
    assert!(size_of::<ExtensionProperties>() == SIZE_VkExtensionProperties);
    assert!(size_of::<DeviceCreateInfo>() == SIZE_VkDeviceCreateInfo);
    assert!(size_of::<ShaderModuleCreateInfo>() == SIZE_VkShaderModuleCreateInfo);
    assert!(size_of::<ShaderStage>() == SIZE_VkPipelineShaderStageCreateInfo);
    assert!(size_of::<GraphicsPipelineCreateInfo>() == SIZE_VkGraphicsPipelineCreateInfo);
    assert!(size_of::<VertexInputState>() == SIZE_VkPipelineVertexInputStateCreateInfo);
    assert!(size_of::<VertexBinding>() == SIZE_VkVertexInputBindingDescription);
    assert!(size_of::<VertexAttribute>() == SIZE_VkVertexInputAttributeDescription);
    assert!(size_of::<InputAssemblyState>() == SIZE_VkPipelineInputAssemblyStateCreateInfo);
    assert!(size_of::<RasterizationState>() == SIZE_VkPipelineRasterizationStateCreateInfo);
    assert!(
        size_of::<ProvokingVertexState>()
            == SIZE_VkPipelineRasterizationProvokingVertexStateCreateInfoEXT
    );
    assert!(size_of::<ColorBlendState>() == SIZE_VkPipelineColorBlendStateCreateInfo);
    assert!(size_of::<DynamicState>() == SIZE_VkPipelineDynamicStateCreateInfo);
    assert!(size_of::<ImageViewCreateInfo>() == SIZE_VkImageViewCreateInfo);
    assert!(size_of::<RenderingInfo>() == SIZE_VkRenderingInfo);
    assert!(size_of::<RenderingAttachmentInfo>() == SIZE_VkRenderingAttachmentInfo);
    assert!(offset_of!(Features2, features) == 16);
    assert!(offset_of!(GraphicsPipelineCreateInfo, base_index) == 136);
    assert!(offset_of!(RasterizationState, discard) == 24);
    assert!(offset_of!(ImageViewCreateInfo, subresource_range) == 56);
    assert!(offset_of!(RenderingInfo, depth_attachment) == 56);
    assert!(offset_of!(RenderingAttachmentInfo, resolve_image_view) == 32);
};
