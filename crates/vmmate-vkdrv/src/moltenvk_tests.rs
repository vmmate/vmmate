//! Picture test on the real MoltenVK dylib: reproduces Blender 5.2.3's solid-mode pre-pass, where a
//! stencil-only view of a combined `D32_SFLOAT_S8_UINT` image with `SAMPLED` usage loses depth in
//! MoltenVK 1.4.0 unless interposed through a depth+stencil twin view.
//!
//! Skips unless `vmmate_gpulock` confirms the host `gpu-tests` lock is held and the pinned MoltenVK
//! dylib is present (`VMMATE_VKDRV_MOLTENVK`, else
//! `$HOME/.vmmate/cache/deps/libMoltenVK-aac02fea75b00aa2.dylib`).

use super::*;
use crate::features::ext_name;
use crate::spirv::tests::fixture;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::process::Command;

const WIDTH: u32 = 64;
const HEIGHT: u32 = 64;
const PIXELS: usize = (WIDTH * HEIGHT) as usize;
const DRAW_BOTH_CLEAR_DEPTH: f32 = 1.0;
const STENCIL_CLEAR_INIT_DEPTH: f32 = 0.25;
const STENCIL_CLEAR_DEPTH_CLOBBER: f32 = 0.75;
const STENCIL_CLEAR_STENCIL_VALUE: u8 = 3;

/// Fragment shader writing `vec4(1.0, 0.5, 0.25, 1.0)` to location 0:
///
/// ```spirv
///               OpCapability Shader
///               OpMemoryModel Logical GLSL450
///               OpEntryPoint Fragment %main "main" %out_color
///               OpExecutionMode %main OriginUpperLeft
///               OpDecorate %out_color Location 0
///       %void = OpTypeVoid
///    %fn_void = OpTypeFunction %void
///        %f32 = OpTypeFloat 32
///      %v4f32 = OpTypeVector %f32 4
/// %ptr_out_v4 = OpTypePointer Output %v4f32
///  %out_color = OpVariable %ptr_out_v4 Output
///      %c_1_0 = OpConstant %f32 1.0
///      %c_0_5 = OpConstant %f32 0.5
///     %c_0_25 = OpConstant %f32 0.25
///    %c_color = OpConstantComposite %v4f32 %c_1_0 %c_0_5 %c_0_25 %c_1_0
///       %main = OpFunction %void None %fn_void
///      %entry = OpLabel
///               OpStore %out_color %c_color
///               OpReturn
///               OpFunctionEnd
/// ```
#[rustfmt::skip]
const FS_SPIRV: &[u32] = &[
    // Header: magic, version 1.0, generator 0, bound 13, schema 0
    0x0723_0203, 0x0001_0000, 0, 13, 0,
    // OpCapability Shader (1)
    (2 << 16) | 17, 1,
    // OpMemoryModel Logical (0) GLSL450 (1)
    (3 << 16) | 14, 0, 1,
    // OpEntryPoint Fragment (4) %3 "main\0" %8
    (6 << 16) | 15, 4, 3, 0x6e69_616d, 0, 8,
    // OpExecutionMode %3 OriginUpperLeft (7)
    (3 << 16) | 16, 3, 7,
    // OpDecorate %8 Location (30) 0
    (4 << 16) | 71, 8, 30, 0,
    // %1 = OpTypeVoid
    (2 << 16) | 19, 1,
    // %2 = OpTypeFunction %1
    (3 << 16) | 33, 2, 1,
    // %5 = OpTypeFloat 32
    (3 << 16) | 22, 5, 32,
    // %6 = OpTypeVector %5 4
    (4 << 16) | 23, 6, 5, 4,
    // %7 = OpTypePointer Output (3) %6
    (4 << 16) | 32, 7, 3, 6,
    // %8 = OpVariable %7 Output (3)
    (4 << 16) | 59, 7, 8, 3,
    // %9 = OpConstant %5 1.0
    (4 << 16) | 43, 5, 9, 0x3f80_0000,
    // %10 = OpConstant %5 0.5
    (4 << 16) | 43, 5, 10, 0x3f00_0000,
    // %11 = OpConstant %5 0.25
    (4 << 16) | 43, 5, 11, 0x3e80_0000,
    // %12 = OpConstantComposite %6 %9 %10 %11 %9
    (7 << 16) | 44, 6, 12, 9, 10, 11, 9,
    // %3 = OpFunction %1 None (0) %2
    (5 << 16) | 54, 1, 3, 0, 2,
    // %4 = OpLabel
    (2 << 16) | 248, 4,
    // OpStore %8 %12
    (3 << 16) | 62, 8, 12,
    // OpReturn
    (1 << 16) | 253,
    // OpFunctionEnd
    (1 << 16) | 56,
];

/// Two triangles covering `x in [-1, 0], y in [-1, 1]` at `z = 0.5`: pixels `x < 32`.
const VERTS: [[f32; 4]; 6] = [
    [-1.0, -1.0, 0.5, 1.0],
    [0.0, -1.0, 0.5, 1.0],
    [-1.0, 1.0, 0.5, 1.0],
    [0.0, -1.0, 0.5, 1.0],
    [0.0, 1.0, 0.5, 1.0],
    [-1.0, 1.0, 0.5, 1.0],
];

#[allow(dead_code, reason = "Vulkan C ABI fields read by MoltenVK, not Rust")]
mod ffi {
    use super::*;

    pub const API_VERSION_1_2: u32 = (1 << 22) | (2 << 12);
    pub const INSTANCE_CREATE_ENUMERATE_PORTABILITY_BIT_KHR: u32 = 0x1;

    pub const STYPE_DEVICE_QUEUE_CREATE_INFO: i32 = 2;
    pub const STYPE_SUBMIT_INFO: i32 = 4;
    pub const STYPE_MEMORY_ALLOCATE_INFO: i32 = 5;
    pub const STYPE_BUFFER_CREATE_INFO: i32 = 12;
    pub const STYPE_IMAGE_CREATE_INFO: i32 = 14;
    pub const STYPE_IMAGE_VIEW_CREATE_INFO: i32 = 15;
    pub const STYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO: i32 = 19;
    pub const STYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO: i32 = 20;
    pub const STYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO: i32 = 22;
    pub const STYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO: i32 = 24;
    pub const STYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO: i32 = 25;
    pub const STYPE_PIPELINE_LAYOUT_CREATE_INFO: i32 = 30;
    pub const STYPE_COMMAND_POOL_CREATE_INFO: i32 = 39;
    pub const STYPE_COMMAND_BUFFER_ALLOCATE_INFO: i32 = 40;
    pub const STYPE_COMMAND_BUFFER_BEGIN_INFO: i32 = 42;
    pub const STYPE_IMAGE_MEMORY_BARRIER: i32 = 45;
    pub const STYPE_MEMORY_BARRIER: i32 = 46;
    pub const STYPE_RENDERING_INFO: i32 = 1000044000;
    pub const STYPE_RENDERING_ATTACHMENT_INFO: i32 = 1000044001;
    pub const STYPE_PIPELINE_RENDERING_CREATE_INFO: i32 = 1000044002;
    pub const STYPE_PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES: i32 = 1000044003;

    pub const FORMAT_R8G8B8A8_UNORM: i32 = 37;
    pub const FORMAT_R32G32B32A32_SFLOAT: i32 = 109;

    pub const ASPECT_COLOR: u32 = 0x1;

    pub const IMAGE_TYPE_2D: i32 = 1;
    pub const IMAGE_VIEW_TYPE_2D: i32 = 1;
    pub const IMAGE_TILING_OPTIMAL: i32 = 0;
    pub const SHARING_MODE_EXCLUSIVE: i32 = 0;
    pub const SAMPLE_COUNT_1: u32 = 1;

    pub const IMAGE_USAGE_TRANSFER_SRC: u32 = 0x01;
    pub const IMAGE_USAGE_TRANSFER_DST: u32 = 0x02;
    pub const IMAGE_USAGE_SAMPLED: u32 = 0x04;
    pub const IMAGE_USAGE_COLOR_ATTACHMENT: u32 = 0x10;

    pub const BUFFER_USAGE_TRANSFER_DST: u32 = 0x02;
    pub const BUFFER_USAGE_VERTEX_BUFFER: u32 = 0x80;

    pub const MEMORY_PROPERTY_DEVICE_LOCAL: u32 = 0x1;
    pub const MEMORY_PROPERTY_HOST_VISIBLE: u32 = 0x2;
    pub const MEMORY_PROPERTY_HOST_COHERENT: u32 = 0x4;

    pub const IMAGE_LAYOUT_UNDEFINED: i32 = 0;
    pub const IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL: i32 = 2;
    pub const IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL: i32 = 3;
    pub const IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL: i32 = 6;

    pub const LOAD_OP_LOAD: i32 = 0;
    pub const LOAD_OP_CLEAR: i32 = 1;
    pub const STORE_OP_STORE: i32 = 0;

    pub const TOPOLOGY_TRIANGLE_LIST: i32 = 3;
    pub const COMPARE_OP_LESS_OR_EQUAL: i32 = 3;
    pub const COMPARE_OP_NOT_EQUAL: i32 = 5;
    pub const STENCIL_OP_KEEP: i32 = 0;
    pub const STENCIL_OP_REPLACE: i32 = 2;
    pub const STENCIL_FACE_FRONT_AND_BACK: u32 = 0x3;

    pub const DYNAMIC_STATE_VIEWPORT: i32 = 0;
    pub const DYNAMIC_STATE_SCISSOR: i32 = 1;
    pub const DYNAMIC_STATE_STENCIL_COMPARE_MASK: i32 = 6;
    pub const DYNAMIC_STATE_STENCIL_WRITE_MASK: i32 = 7;
    pub const DYNAMIC_STATE_STENCIL_REFERENCE: i32 = 8;

    pub const STAGE_TOP_OF_PIPE: u32 = 0x0001;
    pub const STAGE_EARLY_FRAGMENT_TESTS: u32 = 0x0100;
    pub const STAGE_LATE_FRAGMENT_TESTS: u32 = 0x0200;
    pub const STAGE_COLOR_ATTACHMENT_OUTPUT: u32 = 0x0400;
    pub const STAGE_TRANSFER: u32 = 0x1000;
    pub const STAGE_HOST: u32 = 0x4000;

    pub const ACCESS_COLOR_ATTACHMENT_READ: u32 = 0x0080;
    pub const ACCESS_COLOR_ATTACHMENT_WRITE: u32 = 0x0100;
    pub const ACCESS_DEPTH_STENCIL_ATTACHMENT_READ: u32 = 0x0200;
    pub const ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE: u32 = 0x0400;
    pub const ACCESS_TRANSFER_READ: u32 = 0x0800;
    pub const ACCESS_TRANSFER_WRITE: u32 = 0x1000;
    pub const ACCESS_HOST_READ: u32 = 0x2000;

    pub const QUEUE_GRAPHICS_BIT: u32 = 0x1;
    pub const QUEUE_FAMILY_IGNORED: u32 = !0u32;
    pub const COMMAND_BUFFER_LEVEL_PRIMARY: i32 = 0;
    pub const COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT: u32 = 0x1;
    pub const PIPELINE_BIND_POINT_GRAPHICS: i32 = 0;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DeviceQueueCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub queue_family_index: u32,
        pub queue_count: u32,
        pub queue_priorities: *const f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct DynamicRenderingFeatures {
        pub s_type: i32,
        pub p_next: *mut c_void,
        pub dynamic_rendering: VkBool32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Extent3D {
        pub width: u32,
        pub height: u32,
        pub depth: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Offset3D {
        pub x: i32,
        pub y: i32,
        pub z: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct QueueFamilyProperties {
        pub queue_flags: u32,
        pub queue_count: u32,
        pub timestamp_valid_bits: u32,
        pub min_image_transfer_granularity: Extent3D,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MemoryType {
        pub property_flags: u32,
        pub heap_index: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MemoryHeap {
        pub size: u64,
        pub flags: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PhysicalDeviceMemoryProperties {
        pub memory_type_count: u32,
        pub memory_types: [MemoryType; 32],
        pub memory_heap_count: u32,
        pub memory_heaps: [MemoryHeap; 16],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct ImageCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub image_type: i32,
        pub format: i32,
        pub extent: Extent3D,
        pub mip_levels: u32,
        pub array_layers: u32,
        pub samples: u32,
        pub tiling: i32,
        pub usage: u32,
        pub sharing_mode: i32,
        pub queue_family_index_count: u32,
        pub queue_family_indices: *const u32,
        pub initial_layout: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct BufferCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub size: u64,
        pub usage: u32,
        pub sharing_mode: i32,
        pub queue_family_index_count: u32,
        pub queue_family_indices: *const u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MemoryRequirements {
        pub size: u64,
        pub alignment: u64,
        pub memory_type_bits: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MemoryAllocateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub allocation_size: u64,
        pub memory_type_index: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PipelineLayoutCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub set_layout_count: u32,
        pub set_layouts: *const u64,
        pub push_constant_range_count: u32,
        pub push_constant_ranges: *const c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PipelineRenderingCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub view_mask: u32,
        pub color_attachment_count: u32,
        pub color_attachment_formats: *const i32,
        pub depth_attachment_format: i32,
        pub stencil_attachment_format: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Viewport {
        pub x: f32,
        pub y: f32,
        pub width: f32,
        pub height: f32,
        pub min_depth: f32,
        pub max_depth: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PipelineViewportStateCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub viewport_count: u32,
        pub viewports: *const Viewport,
        pub scissor_count: u32,
        pub scissors: *const Rect2D,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PipelineMultisampleStateCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub rasterization_samples: u32,
        pub sample_shading_enable: VkBool32,
        pub min_sample_shading: f32,
        pub sample_mask: *const u32,
        pub alpha_to_coverage_enable: VkBool32,
        pub alpha_to_one_enable: VkBool32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct StencilOpState {
        pub fail_op: i32,
        pub pass_op: i32,
        pub depth_fail_op: i32,
        pub compare_op: i32,
        pub compare_mask: u32,
        pub write_mask: u32,
        pub reference: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PipelineDepthStencilStateCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub depth_test_enable: VkBool32,
        pub depth_write_enable: VkBool32,
        pub depth_compare_op: i32,
        pub depth_bounds_test_enable: VkBool32,
        pub stencil_test_enable: VkBool32,
        pub front: StencilOpState,
        pub back: StencilOpState,
        pub min_depth_bounds: f32,
        pub max_depth_bounds: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PipelineColorBlendAttachmentState {
        pub blend_enable: VkBool32,
        pub src_color: i32,
        pub dst_color: i32,
        pub color_op: i32,
        pub src_alpha: i32,
        pub dst_alpha: i32,
        pub alpha_op: i32,
        pub color_write_mask: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CommandPoolCreateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub queue_family_index: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CommandBufferAllocateInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub command_pool: u64,
        pub level: i32,
        pub command_buffer_count: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CommandBufferBeginInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub flags: u32,
        pub inheritance_info: *const c_void,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MemoryBarrier {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub src_access_mask: u32,
        pub dst_access_mask: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct ImageMemoryBarrier {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub src_access_mask: u32,
        pub dst_access_mask: u32,
        pub old_layout: i32,
        pub new_layout: i32,
        pub src_queue_family_index: u32,
        pub dst_queue_family_index: u32,
        pub image: u64,
        pub subresource_range: ImageSubresourceRange,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct ImageSubresourceLayers {
        pub aspect_mask: u32,
        pub mip_level: u32,
        pub base_array_layer: u32,
        pub layer_count: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct BufferImageCopy {
        pub buffer_offset: u64,
        pub buffer_row_length: u32,
        pub buffer_image_height: u32,
        pub image_subresource: ImageSubresourceLayers,
        pub image_offset: Offset3D,
        pub image_extent: Extent3D,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SubmitInfo {
        pub s_type: i32,
        pub p_next: *const c_void,
        pub wait_semaphore_count: u32,
        pub wait_semaphores: *const u64,
        pub wait_dst_stage_mask: *const u32,
        pub command_buffer_count: u32,
        pub command_buffers: *const Handle,
        pub signal_semaphore_count: u32,
        pub signal_semaphores: *const u64,
    }

    // LP64 layout checks against vulkan_core.h
    const _: () = {
        use core::mem::size_of;
        assert!(size_of::<DeviceQueueCreateInfo>() == 40);
        assert!(size_of::<DynamicRenderingFeatures>() == 24);
        assert!(size_of::<QueueFamilyProperties>() == 24);
        assert!(size_of::<PhysicalDeviceMemoryProperties>() == 520);
        assert!(size_of::<ImageCreateInfo>() == 88);
        assert!(size_of::<BufferCreateInfo>() == 56);
        assert!(size_of::<MemoryRequirements>() == 24);
        assert!(size_of::<MemoryAllocateInfo>() == 32);
        assert!(size_of::<PipelineLayoutCreateInfo>() == 48);
        assert!(size_of::<PipelineRenderingCreateInfo>() == 40);
        assert!(size_of::<Viewport>() == 24);
        assert!(size_of::<PipelineViewportStateCreateInfo>() == 48);
        assert!(size_of::<PipelineMultisampleStateCreateInfo>() == 48);
        assert!(size_of::<StencilOpState>() == 28);
        assert!(size_of::<PipelineDepthStencilStateCreateInfo>() == 104);
        assert!(size_of::<PipelineColorBlendAttachmentState>() == 32);
        assert!(size_of::<CommandPoolCreateInfo>() == 24);
        assert!(size_of::<CommandBufferAllocateInfo>() == 32);
        assert!(size_of::<CommandBufferBeginInfo>() == 32);
        assert!(size_of::<MemoryBarrier>() == 24);
        assert!(size_of::<ImageMemoryBarrier>() == 72);
        assert!(size_of::<BufferImageCopy>() == 56);
        assert!(size_of::<SubmitInfo>() == 72);
    };

    pub type FnDestroyInstance = unsafe extern "C" fn(Handle, *const c_void);
    pub type FnEnumPhysDevs = unsafe extern "C" fn(Handle, *mut u32, *mut Handle) -> VkResult;
    pub type FnGetQueueFamilies =
        unsafe extern "C" fn(Handle, *mut u32, *mut QueueFamilyProperties);
    pub type FnGetMemProps = unsafe extern "C" fn(Handle, *mut PhysicalDeviceMemoryProperties);
    pub type FnGetDeviceQueue = unsafe extern "C" fn(Handle, u32, u32, *mut Handle);
    pub type FnCreateImage =
        unsafe extern "C" fn(Handle, *const ImageCreateInfo, *const c_void, *mut u64) -> VkResult;
    pub type FnDestroyImage = unsafe extern "C" fn(Handle, u64, *const c_void);
    pub type FnGetImageMemReqs = unsafe extern "C" fn(Handle, u64, *mut MemoryRequirements);
    pub type FnBindImageMem = unsafe extern "C" fn(Handle, u64, u64, u64) -> VkResult;
    pub type FnCreateBuffer =
        unsafe extern "C" fn(Handle, *const BufferCreateInfo, *const c_void, *mut u64) -> VkResult;
    pub type FnDestroyBuffer = unsafe extern "C" fn(Handle, u64, *const c_void);
    pub type FnGetBufferMemReqs = unsafe extern "C" fn(Handle, u64, *mut MemoryRequirements);
    pub type FnBindBufferMem = unsafe extern "C" fn(Handle, u64, u64, u64) -> VkResult;
    pub type FnAllocMem = unsafe extern "C" fn(
        Handle,
        *const MemoryAllocateInfo,
        *const c_void,
        *mut u64,
    ) -> VkResult;
    pub type FnFreeMem = unsafe extern "C" fn(Handle, u64, *const c_void);
    pub type FnMapMem =
        unsafe extern "C" fn(Handle, u64, u64, u64, u32, *mut *mut c_void) -> VkResult;
    pub type FnUnmapMem = unsafe extern "C" fn(Handle, u64);
    pub type FnCreatePipeLayout = unsafe extern "C" fn(
        Handle,
        *const PipelineLayoutCreateInfo,
        *const c_void,
        *mut u64,
    ) -> VkResult;
    pub type FnDestroyPipeLayout = unsafe extern "C" fn(Handle, u64, *const c_void);
    pub type FnDestroyPipeline = unsafe extern "C" fn(Handle, u64, *const c_void);
    pub type FnCreateCmdPool = unsafe extern "C" fn(
        Handle,
        *const CommandPoolCreateInfo,
        *const c_void,
        *mut u64,
    ) -> VkResult;
    pub type FnDestroyCmdPool = unsafe extern "C" fn(Handle, u64, *const c_void);
    pub type FnAllocCmdBufs =
        unsafe extern "C" fn(Handle, *const CommandBufferAllocateInfo, *mut Handle) -> VkResult;
    pub type FnBeginCmdBuf =
        unsafe extern "C" fn(Handle, *const CommandBufferBeginInfo) -> VkResult;
    pub type FnEndCmdBuf = unsafe extern "C" fn(Handle) -> VkResult;
    pub type FnCmdPipelineBarrier = unsafe extern "C" fn(
        Handle,
        u32,
        u32,
        u32,
        u32,
        *const MemoryBarrier,
        u32,
        *const c_void,
        u32,
        *const ImageMemoryBarrier,
    );
    pub type FnCmdEndRendering = unsafe extern "C" fn(Handle);
    pub type FnCmdBindPipeline = unsafe extern "C" fn(Handle, i32, u64);
    pub type FnCmdSetViewport = unsafe extern "C" fn(Handle, u32, u32, *const Viewport);
    pub type FnCmdSetScissor = unsafe extern "C" fn(Handle, u32, u32, *const Rect2D);
    pub type FnCmdSetStencilMask = unsafe extern "C" fn(Handle, u32, u32);
    pub type FnCmdBindVertexBuffers =
        unsafe extern "C" fn(Handle, u32, u32, *const u64, *const u64);
    pub type FnCmdDraw = unsafe extern "C" fn(Handle, u32, u32, u32, u32);
    pub type FnCmdCopyImageToBuffer =
        unsafe extern "C" fn(Handle, u64, i32, u64, u32, *const BufferImageCopy);
    pub type FnQueueSubmit = unsafe extern "C" fn(Handle, u32, *const SubmitInfo, u64) -> VkResult;
    pub type FnQueueWaitIdle = unsafe extern "C" fn(Handle) -> VkResult;
}

use ffi::*;

struct Picture {
    color: Vec<[u8; 4]>,
    depth: Vec<f32>,
    stencil: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Scene {
    DrawBoth,
    StencilOnlyClear,
}

struct DevProcs {
    destroy_device: FnDestroyDevice,
    get_queue: FnGetDeviceQueue,
    create_image: FnCreateImage,
    destroy_image: FnDestroyImage,
    get_image_mem_reqs: FnGetImageMemReqs,
    bind_image_mem: FnBindImageMem,
    create_image_view: dsview::FnCreateImageView,
    destroy_image_view: dsview::FnDestroyImageView,
    create_buffer: FnCreateBuffer,
    destroy_buffer: FnDestroyBuffer,
    get_buffer_mem_reqs: FnGetBufferMemReqs,
    bind_buffer_mem: FnBindBufferMem,
    alloc_mem: FnAllocMem,
    free_mem: FnFreeMem,
    map_mem: FnMapMem,
    unmap_mem: FnUnmapMem,
    create_sm: FnCreateShaderModule,
    destroy_sm: FnDestroyShaderModule,
    create_pipe_layout: FnCreatePipeLayout,
    destroy_pipe_layout: FnDestroyPipeLayout,
    create_gp: FnCreateGraphicsPipelines,
    destroy_pipeline: FnDestroyPipeline,
    create_cmd_pool: FnCreateCmdPool,
    destroy_cmd_pool: FnDestroyCmdPool,
    alloc_cmd_bufs: FnAllocCmdBufs,
    begin_cmd_buf: FnBeginCmdBuf,
    end_cmd_buf: FnEndCmdBuf,
    cmd_barrier: FnCmdPipelineBarrier,
    cmd_begin_rendering: dsview::FnCmdBeginRendering,
    cmd_end_rendering: FnCmdEndRendering,
    cmd_bind_pipeline: FnCmdBindPipeline,
    cmd_set_viewport: FnCmdSetViewport,
    cmd_set_scissor: FnCmdSetScissor,
    cmd_set_stencil_cmp: FnCmdSetStencilMask,
    cmd_set_stencil_write: FnCmdSetStencilMask,
    cmd_set_stencil_ref: FnCmdSetStencilMask,
    cmd_bind_vb: FnCmdBindVertexBuffers,
    cmd_draw: FnCmdDraw,
    cmd_copy_img_to_buf: FnCmdCopyImageToBuffer,
    queue_submit: FnQueueSubmit,
    queue_wait_idle: FnQueueWaitIdle,
}

/// # Safety
/// `F` is the Vulkan function pointer type for `name`.
unsafe fn inst_fn<F: Copy>(gipa: GetProcAddr, inst: Handle, name: &CStr) -> F {
    // SAFETY: gipa is a valid vkGetInstanceProcAddr and name is NUL-terminated.
    let p = unsafe { gipa(inst, name.as_ptr()) };
    // SAFETY: caller's contract on F.
    unsafe { as_fn::<F>(addr(p)) }
        .unwrap_or_else(|| panic!("missing instance proc {}", name.to_string_lossy()))
}

/// # Safety
/// `F` is the Vulkan function pointer type for `name`.
unsafe fn dev_fn<F: Copy>(gdpa: GetProcAddr, dev: Handle, name: &CStr) -> F {
    // SAFETY: gdpa is a valid vkGetDeviceProcAddr and name is NUL-terminated.
    let p = unsafe { gdpa(dev, name.as_ptr()) };
    // SAFETY: caller's contract on F.
    unsafe { as_fn::<F>(addr(p)) }
        .unwrap_or_else(|| panic!("missing device proc {}", name.to_string_lossy()))
}

impl DevProcs {
    fn load(gdpa: GetProcAddr, dev: Handle) -> Self {
        // SAFETY: every name matches its Vulkan C function pointer type.
        unsafe {
            Self {
                destroy_device: dev_fn(gdpa, dev, c"vkDestroyDevice"),
                get_queue: dev_fn(gdpa, dev, c"vkGetDeviceQueue"),
                create_image: dev_fn(gdpa, dev, c"vkCreateImage"),
                destroy_image: dev_fn(gdpa, dev, c"vkDestroyImage"),
                get_image_mem_reqs: dev_fn(gdpa, dev, c"vkGetImageMemoryRequirements"),
                bind_image_mem: dev_fn(gdpa, dev, c"vkBindImageMemory"),
                create_image_view: dev_fn(gdpa, dev, c"vkCreateImageView"),
                destroy_image_view: dev_fn(gdpa, dev, c"vkDestroyImageView"),
                create_buffer: dev_fn(gdpa, dev, c"vkCreateBuffer"),
                destroy_buffer: dev_fn(gdpa, dev, c"vkDestroyBuffer"),
                get_buffer_mem_reqs: dev_fn(gdpa, dev, c"vkGetBufferMemoryRequirements"),
                bind_buffer_mem: dev_fn(gdpa, dev, c"vkBindBufferMemory"),
                alloc_mem: dev_fn(gdpa, dev, c"vkAllocateMemory"),
                free_mem: dev_fn(gdpa, dev, c"vkFreeMemory"),
                map_mem: dev_fn(gdpa, dev, c"vkMapMemory"),
                unmap_mem: dev_fn(gdpa, dev, c"vkUnmapMemory"),
                create_sm: dev_fn(gdpa, dev, c"vkCreateShaderModule"),
                destroy_sm: dev_fn(gdpa, dev, c"vkDestroyShaderModule"),
                create_pipe_layout: dev_fn(gdpa, dev, c"vkCreatePipelineLayout"),
                destroy_pipe_layout: dev_fn(gdpa, dev, c"vkDestroyPipelineLayout"),
                create_gp: dev_fn(gdpa, dev, c"vkCreateGraphicsPipelines"),
                destroy_pipeline: dev_fn(gdpa, dev, c"vkDestroyPipeline"),
                create_cmd_pool: dev_fn(gdpa, dev, c"vkCreateCommandPool"),
                destroy_cmd_pool: dev_fn(gdpa, dev, c"vkDestroyCommandPool"),
                alloc_cmd_bufs: dev_fn(gdpa, dev, c"vkAllocateCommandBuffers"),
                begin_cmd_buf: dev_fn(gdpa, dev, c"vkBeginCommandBuffer"),
                end_cmd_buf: dev_fn(gdpa, dev, c"vkEndCommandBuffer"),
                cmd_barrier: dev_fn(gdpa, dev, c"vkCmdPipelineBarrier"),
                cmd_begin_rendering: dev_fn(gdpa, dev, c"vkCmdBeginRenderingKHR"),
                cmd_end_rendering: dev_fn(gdpa, dev, c"vkCmdEndRenderingKHR"),
                cmd_bind_pipeline: dev_fn(gdpa, dev, c"vkCmdBindPipeline"),
                cmd_set_viewport: dev_fn(gdpa, dev, c"vkCmdSetViewport"),
                cmd_set_scissor: dev_fn(gdpa, dev, c"vkCmdSetScissor"),
                cmd_set_stencil_cmp: dev_fn(gdpa, dev, c"vkCmdSetStencilCompareMask"),
                cmd_set_stencil_write: dev_fn(gdpa, dev, c"vkCmdSetStencilWriteMask"),
                cmd_set_stencil_ref: dev_fn(gdpa, dev, c"vkCmdSetStencilReference"),
                cmd_bind_vb: dev_fn(gdpa, dev, c"vkCmdBindVertexBuffers"),
                cmd_draw: dev_fn(gdpa, dev, c"vkCmdDraw"),
                cmd_copy_img_to_buf: dev_fn(gdpa, dev, c"vkCmdCopyImageToBuffer"),
                queue_submit: dev_fn(gdpa, dev, c"vkQueueSubmit"),
                queue_wait_idle: dev_fn(gdpa, dev, c"vkQueueWaitIdle"),
            }
        }
    }
}

fn find_mem_type(props: &PhysicalDeviceMemoryProperties, bits: u32, req: u32) -> u32 {
    for (i, t) in props
        .memory_types
        .iter()
        .take(props.memory_type_count as usize)
        .enumerate()
    {
        if (bits & (1 << i)) != 0 && (t.property_flags & req) == req {
            return i as u32;
        }
    }
    panic!("no memory type matching bits={bits:#x} req={req:#x}");
}

fn create_image_2d(
    d: &DevProcs,
    dev: Handle,
    mem_props: &PhysicalDeviceMemoryProperties,
    format: i32,
    usage: u32,
) -> (u64, u64) {
    let ici = ImageCreateInfo {
        s_type: STYPE_IMAGE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        image_type: IMAGE_TYPE_2D,
        format,
        extent: Extent3D {
            width: WIDTH,
            height: HEIGHT,
            depth: 1,
        },
        mip_levels: 1,
        array_layers: 1,
        samples: SAMPLE_COUNT_1,
        tiling: IMAGE_TILING_OPTIMAL,
        usage,
        sharing_mode: SHARING_MODE_EXCLUSIVE,
        queue_family_index_count: 0,
        queue_family_indices: core::ptr::null(),
        initial_layout: IMAGE_LAYOUT_UNDEFINED,
    };
    let mut img = 0u64;
    assert_eq!(
        // SAFETY: valid ImageCreateInfo and out handle.
        unsafe { (d.create_image)(dev, &ici, core::ptr::null(), &mut img) },
        SUCCESS
    );
    let mut req = MemoryRequirements {
        size: 0,
        alignment: 0,
        memory_type_bits: 0,
    };
    // SAFETY: img is a valid VkImage on dev.
    unsafe { (d.get_image_mem_reqs)(dev, img, &mut req) };
    let ai = MemoryAllocateInfo {
        s_type: STYPE_MEMORY_ALLOCATE_INFO,
        p_next: core::ptr::null(),
        allocation_size: req.size,
        memory_type_index: find_mem_type(
            mem_props,
            req.memory_type_bits,
            MEMORY_PROPERTY_DEVICE_LOCAL,
        ),
    };
    let mut mem = 0u64;
    assert_eq!(
        // SAFETY: valid MemoryAllocateInfo and out handle.
        unsafe { (d.alloc_mem)(dev, &ai, core::ptr::null(), &mut mem) },
        SUCCESS
    );
    // SAFETY: img and mem are compatible and unbound.
    assert_eq!(unsafe { (d.bind_image_mem)(dev, img, mem, 0) }, SUCCESS);
    (img, mem)
}

fn create_host_buffer(
    d: &DevProcs,
    dev: Handle,
    mem_props: &PhysicalDeviceMemoryProperties,
    size: u64,
    usage: u32,
) -> (u64, u64) {
    let bci = BufferCreateInfo {
        s_type: STYPE_BUFFER_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        size,
        usage,
        sharing_mode: SHARING_MODE_EXCLUSIVE,
        queue_family_index_count: 0,
        queue_family_indices: core::ptr::null(),
    };
    let mut buf = 0u64;
    assert_eq!(
        // SAFETY: valid BufferCreateInfo and out handle.
        unsafe { (d.create_buffer)(dev, &bci, core::ptr::null(), &mut buf) },
        SUCCESS
    );
    let mut req = MemoryRequirements {
        size: 0,
        alignment: 0,
        memory_type_bits: 0,
    };
    // SAFETY: buf is a valid VkBuffer on dev.
    unsafe { (d.get_buffer_mem_reqs)(dev, buf, &mut req) };
    let ai = MemoryAllocateInfo {
        s_type: STYPE_MEMORY_ALLOCATE_INFO,
        p_next: core::ptr::null(),
        allocation_size: req.size,
        memory_type_index: find_mem_type(
            mem_props,
            req.memory_type_bits,
            MEMORY_PROPERTY_HOST_VISIBLE | MEMORY_PROPERTY_HOST_COHERENT,
        ),
    };
    let mut mem = 0u64;
    assert_eq!(
        // SAFETY: valid MemoryAllocateInfo and out handle.
        unsafe { (d.alloc_mem)(dev, &ai, core::ptr::null(), &mut mem) },
        SUCCESS
    );
    // SAFETY: buf and mem are compatible and unbound.
    assert_eq!(unsafe { (d.bind_buffer_mem)(dev, buf, mem, 0) }, SUCCESS);
    (buf, mem)
}

fn read_buf<T: Copy + Default>(d: &DevProcs, dev: Handle, mem: u64, count: usize) -> Vec<T> {
    let bytes = (count * core::mem::size_of::<T>()) as u64;
    let mut mapped = core::ptr::null_mut();
    assert_eq!(
        // SAFETY: mem is host-visible, coherent, and at least `bytes` long.
        unsafe { (d.map_mem)(dev, mem, 0, bytes, 0, &mut mapped) },
        SUCCESS
    );
    let mut out = vec![T::default(); count];
    // SAFETY: mapped holds `bytes` readable bytes and out holds `bytes` writable bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(
            mapped.cast::<u8>(),
            out.as_mut_ptr().cast::<u8>(),
            bytes as usize,
        );
    }
    // SAFETY: mem is currently mapped.
    unsafe { (d.unmap_mem)(dev, mem) };
    out
}

fn img_barrier(
    image: u64,
    aspect: u32,
    old_layout: i32,
    new_layout: i32,
    src_access: u32,
    dst_access: u32,
) -> ImageMemoryBarrier {
    ImageMemoryBarrier {
        s_type: STYPE_IMAGE_MEMORY_BARRIER,
        p_next: core::ptr::null(),
        src_access_mask: src_access,
        dst_access_mask: dst_access,
        old_layout,
        new_layout,
        src_queue_family_index: QUEUE_FAMILY_IGNORED,
        dst_queue_family_index: QUEUE_FAMILY_IGNORED,
        image,
        subresource_range: ImageSubresourceRange {
            aspect_mask: aspect,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        },
    }
}

fn run_scene(gipa: GetProcAddr, gdpa: GetProcAddr, depth_aspect: u32, scene: Scene) -> Picture {
    // 1. Instance (Vulkan 1.2, VK_KHR_portability_enumeration only if advertised)
    // SAFETY: global Vulkan instance entry points.
    let enum_inst_ext: FnEnumInstanceExt = unsafe {
        inst_fn(
            gipa,
            core::ptr::null_mut(),
            c"vkEnumerateInstanceExtensionProperties",
        )
    };
    // SAFETY: global Vulkan instance entry points.
    let create_inst: FnCreateInstance =
        unsafe { inst_fn(gipa, core::ptr::null_mut(), c"vkCreateInstance") };

    let mut ie_count = 0u32;
    assert_eq!(
        // SAFETY: two-call count query.
        unsafe { enum_inst_ext(core::ptr::null(), &mut ie_count, core::ptr::null_mut()) },
        SUCCESS
    );
    let mut ie = vec![
        ExtensionProperties {
            name: [0; MAX_EXTENSION_NAME],
            spec_version: 0,
        };
        ie_count as usize
    ];
    if ie_count > 0 {
        assert_eq!(
            // SAFETY: ie holds ie_count elements.
            unsafe { enum_inst_ext(core::ptr::null(), &mut ie_count, ie.as_mut_ptr()) },
            SUCCESS
        );
    }
    let has_portability_enum = ie
        .iter()
        .any(|e| ext_name(e) == b"VK_KHR_portability_enumeration");
    let mut inst_exts: Vec<*const c_char> = Vec::new();
    let mut inst_flags = 0u32;
    if has_portability_enum {
        inst_exts.push(c"VK_KHR_portability_enumeration".as_ptr());
        inst_flags |= INSTANCE_CREATE_ENUMERATE_PORTABILITY_BIT_KHR;
    }

    let app_info = ApplicationInfo {
        s_type: APPLICATION_INFO,
        p_next: core::ptr::null(),
        app_name: c"vkdrv-moltenvk-test".as_ptr(),
        app_version: 1,
        engine_name: c"vmmate".as_ptr(),
        engine_version: 1,
        api_version: API_VERSION_1_2,
    };
    let ici = InstanceCreateInfo {
        s_type: INSTANCE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: inst_flags,
        app_info: &app_info,
        layer_count: 0,
        layers: core::ptr::null(),
        extension_count: inst_exts.len() as u32,
        extensions: if inst_exts.is_empty() {
            core::ptr::null()
        } else {
            inst_exts.as_ptr()
        },
    };
    let mut inst = core::ptr::null_mut();
    assert_eq!(
        // SAFETY: valid InstanceCreateInfo and out handle.
        unsafe { create_inst(&ici, core::ptr::null(), &mut inst) },
        SUCCESS
    );

    // 2. Physical device, queue family, memory properties, device extensions
    // SAFETY: instance-level Vulkan procs on valid inst.
    let (destroy_inst, enum_pd, get_qfam, get_mem_props, enum_dev_ext, create_dev) = unsafe {
        (
            inst_fn::<FnDestroyInstance>(gipa, inst, c"vkDestroyInstance"),
            inst_fn::<FnEnumPhysDevs>(gipa, inst, c"vkEnumeratePhysicalDevices"),
            inst_fn::<FnGetQueueFamilies>(gipa, inst, c"vkGetPhysicalDeviceQueueFamilyProperties"),
            inst_fn::<FnGetMemProps>(gipa, inst, c"vkGetPhysicalDeviceMemoryProperties"),
            inst_fn::<FnEnumDevExt>(gipa, inst, c"vkEnumerateDeviceExtensionProperties"),
            inst_fn::<FnCreateDevice>(gipa, inst, c"vkCreateDevice"),
        )
    };
    let mut pd_count = 0u32;
    assert_eq!(
        // SAFETY: two-call count query.
        unsafe { enum_pd(inst, &mut pd_count, core::ptr::null_mut()) },
        SUCCESS
    );
    assert!(pd_count > 0, "no Vulkan physical devices");
    let mut pds = vec![core::ptr::null_mut(); pd_count as usize];
    assert_eq!(
        // SAFETY: pds holds pd_count slots.
        unsafe { enum_pd(inst, &mut pd_count, pds.as_mut_ptr()) },
        SUCCESS
    );
    let pd = pds[0];

    let mut qf_count = 0u32;
    // SAFETY: two-call count query.
    unsafe { get_qfam(pd, &mut qf_count, core::ptr::null_mut()) };
    let mut qfs = vec![
        QueueFamilyProperties {
            queue_flags: 0,
            queue_count: 0,
            timestamp_valid_bits: 0,
            min_image_transfer_granularity: Extent3D {
                width: 0,
                height: 0,
                depth: 0,
            },
        };
        qf_count as usize
    ];
    // SAFETY: qfs holds qf_count elements.
    unsafe { get_qfam(pd, &mut qf_count, qfs.as_mut_ptr()) };
    let qfam = qfs
        .iter()
        .position(|q| q.queue_flags & QUEUE_GRAPHICS_BIT != 0)
        .expect("no graphics queue family") as u32;

    // SAFETY: PhysicalDeviceMemoryProperties is POD.
    let mut mem_props: PhysicalDeviceMemoryProperties = unsafe { core::mem::zeroed() };
    // SAFETY: valid out pointer.
    unsafe { get_mem_props(pd, &mut mem_props) };

    let mut de_count = 0u32;
    assert_eq!(
        // SAFETY: two-call count query.
        unsafe { enum_dev_ext(pd, core::ptr::null(), &mut de_count, core::ptr::null_mut()) },
        SUCCESS
    );
    let mut de = vec![
        ExtensionProperties {
            name: [0; MAX_EXTENSION_NAME],
            spec_version: 0,
        };
        de_count as usize
    ];
    assert_eq!(
        // SAFETY: de holds de_count elements.
        unsafe { enum_dev_ext(pd, core::ptr::null(), &mut de_count, de.as_mut_ptr()) },
        SUCCESS
    );
    assert!(
        de.iter()
            .any(|e| ext_name(e) == b"VK_KHR_dynamic_rendering"),
        "VK_KHR_dynamic_rendering not advertised"
    );
    let mut dev_exts = vec![c"VK_KHR_dynamic_rendering".as_ptr()];
    if de
        .iter()
        .any(|e| ext_name(e) == b"VK_KHR_portability_subset")
    {
        dev_exts.push(c"VK_KHR_portability_subset".as_ptr());
    }

    // 3. Logical device with VK_KHR_dynamic_rendering feature
    let prio = 1.0f32;
    let qci = DeviceQueueCreateInfo {
        s_type: STYPE_DEVICE_QUEUE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        queue_family_index: qfam,
        queue_count: 1,
        queue_priorities: &prio,
    };
    let dr_feat = DynamicRenderingFeatures {
        s_type: STYPE_PHYSICAL_DEVICE_DYNAMIC_RENDERING_FEATURES,
        p_next: core::ptr::null_mut(),
        dynamic_rendering: 1,
    };
    let dci = DeviceCreateInfo {
        s_type: DEVICE_CREATE_INFO,
        p_next: (&raw const dr_feat).cast(),
        flags: 0,
        queue_info_count: 1,
        queue_infos: (&raw const qci).cast(),
        layer_count: 0,
        layers: core::ptr::null(),
        extension_count: dev_exts.len() as u32,
        extensions: dev_exts.as_ptr(),
        enabled_features: core::ptr::null(),
    };
    let mut dev = core::ptr::null_mut();
    assert_eq!(
        // SAFETY: valid DeviceCreateInfo and out handle.
        unsafe { create_dev(pd, &dci, core::ptr::null(), &mut dev) },
        SUCCESS
    );
    let d = DevProcs::load(gdpa, dev);
    let mut queue = core::ptr::null_mut();
    // SAFETY: valid queue family and index 0.
    unsafe { (d.get_queue)(dev, qfam, 0, &mut queue) };

    // 4. Images and views
    let (color_img, color_mem) = create_image_2d(
        &d,
        dev,
        &mem_props,
        FORMAT_R8G8B8A8_UNORM,
        IMAGE_USAGE_COLOR_ATTACHMENT | IMAGE_USAGE_TRANSFER_SRC,
    );
    let (ds_img, ds_mem) = create_image_2d(
        &d,
        dev,
        &mem_props,
        FORMAT_D32_SFLOAT_S8_UINT,
        IMAGE_USAGE_DEPTH_STENCIL_ATTACHMENT
            | IMAGE_USAGE_SAMPLED
            | IMAGE_USAGE_TRANSFER_SRC
            | IMAGE_USAGE_TRANSFER_DST,
    );
    let identity = ComponentMapping {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    let color_vci = ImageViewCreateInfo {
        s_type: STYPE_IMAGE_VIEW_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        image: color_img,
        view_type: IMAGE_VIEW_TYPE_2D,
        format: FORMAT_R8G8B8A8_UNORM,
        components: identity,
        subresource_range: ImageSubresourceRange {
            aspect_mask: ASPECT_COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        },
    };
    let mut color_view = 0u64;
    assert_eq!(
        // SAFETY: valid ImageViewCreateInfo and out handle.
        unsafe { (d.create_image_view)(dev, &color_vci, core::ptr::null(), &mut color_view) },
        SUCCESS
    );
    let ds_vci = ImageViewCreateInfo {
        s_type: STYPE_IMAGE_VIEW_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        image: ds_img,
        view_type: IMAGE_VIEW_TYPE_2D,
        format: FORMAT_D32_SFLOAT_S8_UINT,
        components: identity,
        subresource_range: ImageSubresourceRange {
            aspect_mask: depth_aspect,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        },
    };
    let mut ds_view = 0u64;
    assert_eq!(
        // SAFETY: valid ImageViewCreateInfo and out handle.
        unsafe { (d.create_image_view)(dev, &ds_vci, core::ptr::null(), &mut ds_view) },
        SUCCESS
    );

    // 5. Vertex buffer and readback buffers
    let vb_size = core::mem::size_of_val(&VERTS) as u64;
    let (vb, vb_mem) = create_host_buffer(&d, dev, &mem_props, vb_size, BUFFER_USAGE_VERTEX_BUFFER);
    let mut mapped = core::ptr::null_mut();
    assert_eq!(
        // SAFETY: vb_mem is host-visible and at least vb_size bytes.
        unsafe { (d.map_mem)(dev, vb_mem, 0, vb_size, 0, &mut mapped) },
        SUCCESS
    );
    // SAFETY: VERTS and mapped are both vb_size bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(
            VERTS.as_ptr().cast::<u8>(),
            mapped.cast::<u8>(),
            vb_size as usize,
        );
    }
    // SAFETY: vb_mem is mapped.
    unsafe { (d.unmap_mem)(dev, vb_mem) };

    let (color_buf, color_buf_mem) = create_host_buffer(
        &d,
        dev,
        &mem_props,
        (PIXELS * 4) as u64,
        BUFFER_USAGE_TRANSFER_DST,
    );
    let (depth_buf, depth_buf_mem) = create_host_buffer(
        &d,
        dev,
        &mem_props,
        (PIXELS * 4) as u64,
        BUFFER_USAGE_TRANSFER_DST,
    );
    let (stencil_buf, stencil_buf_mem) = create_host_buffer(
        &d,
        dev,
        &mem_props,
        PIXELS as u64,
        BUFFER_USAGE_TRANSFER_DST,
    );

    // 6. Shaders and graphics pipeline
    let vs_words = fixture("vs_vertex_index");
    let vs_ci = ShaderModuleCreateInfo {
        s_type: SHADER_MODULE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        code_size: vs_words.len() * 4,
        code: vs_words.as_ptr(),
    };
    let mut vs_mod = 0u64;
    assert_eq!(
        // SAFETY: vs_words is valid SPIR-V.
        unsafe { (d.create_sm)(dev, &vs_ci, core::ptr::null(), &mut vs_mod) },
        SUCCESS
    );
    let fs_ci = ShaderModuleCreateInfo {
        s_type: SHADER_MODULE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        code_size: FS_SPIRV.len() * 4,
        code: FS_SPIRV.as_ptr(),
    };
    let mut fs_mod = 0u64;
    assert_eq!(
        // SAFETY: FS_SPIRV is valid SPIR-V.
        unsafe { (d.create_sm)(dev, &fs_ci, core::ptr::null(), &mut fs_mod) },
        SUCCESS
    );

    let pl_ci = PipelineLayoutCreateInfo {
        s_type: STYPE_PIPELINE_LAYOUT_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        set_layout_count: 0,
        set_layouts: core::ptr::null(),
        push_constant_range_count: 0,
        push_constant_ranges: core::ptr::null(),
    };
    let mut pipe_layout = 0u64;
    assert_eq!(
        // SAFETY: valid PipelineLayoutCreateInfo.
        unsafe { (d.create_pipe_layout)(dev, &pl_ci, core::ptr::null(), &mut pipe_layout) },
        SUCCESS
    );

    let stages = [
        ShaderStage {
            s_type: PIPELINE_SHADER_STAGE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            stage: STAGE_VERTEX,
            module: vs_mod,
            name: c"main".as_ptr(),
            specialization: core::ptr::null(),
        },
        ShaderStage {
            s_type: PIPELINE_SHADER_STAGE_CREATE_INFO,
            p_next: core::ptr::null(),
            flags: 0,
            stage: STAGE_FRAGMENT,
            module: fs_mod,
            name: c"main".as_ptr(),
            specialization: core::ptr::null(),
        },
    ];
    let binding = VertexBinding {
        binding: 0,
        stride: 16,
        input_rate: RATE_VERTEX,
    };
    let attr = VertexAttribute {
        location: 0,
        binding: 0,
        format: FORMAT_R32G32B32A32_SFLOAT,
        offset: 0,
    };
    let vi = VertexInputState {
        s_type: STYPE_PIPELINE_VERTEX_INPUT_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        binding_count: 1,
        bindings: &binding,
        attribute_count: 1,
        attributes: &attr,
    };
    let ia = InputAssemblyState {
        s_type: STYPE_PIPELINE_INPUT_ASSEMBLY_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        topology: TOPOLOGY_TRIANGLE_LIST,
        primitive_restart: 0,
    };
    let vp_state = PipelineViewportStateCreateInfo {
        s_type: STYPE_PIPELINE_VIEWPORT_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        viewport_count: 1,
        viewports: core::ptr::null(),
        scissor_count: 1,
        scissors: core::ptr::null(),
    };
    let rast = RasterizationState {
        s_type: PIPELINE_RASTERIZATION_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        depth_clamp: 0,
        discard: 0,
        polygon_mode: 0,
        cull_mode: 0,
        front_face: 0,
        depth_bias: 0,
        depth_bias_constant: 0.0,
        depth_bias_clamp: 0.0,
        depth_bias_slope: 0.0,
        line_width: 1.0,
    };
    let ms_state = PipelineMultisampleStateCreateInfo {
        s_type: STYPE_PIPELINE_MULTISAMPLE_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        rasterization_samples: SAMPLE_COUNT_1,
        sample_shading_enable: 0,
        min_sample_shading: 0.0,
        sample_mask: core::ptr::null(),
        alpha_to_coverage_enable: 0,
        alpha_to_one_enable: 0,
    };
    let stencil_op = StencilOpState {
        fail_op: STENCIL_OP_KEEP,
        pass_op: STENCIL_OP_REPLACE,
        depth_fail_op: STENCIL_OP_KEEP,
        compare_op: COMPARE_OP_NOT_EQUAL,
        compare_mask: 0x02,
        write_mask: 0x01,
        reference: 0xFF,
    };
    let ds_state = PipelineDepthStencilStateCreateInfo {
        s_type: STYPE_PIPELINE_DEPTH_STENCIL_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        depth_test_enable: 1,
        depth_write_enable: 1,
        depth_compare_op: COMPARE_OP_LESS_OR_EQUAL,
        depth_bounds_test_enable: 0,
        stencil_test_enable: 1,
        front: stencil_op,
        back: stencil_op,
        min_depth_bounds: 0.0,
        max_depth_bounds: 1.0,
    };
    let cb_att = PipelineColorBlendAttachmentState {
        blend_enable: 0,
        src_color: 0,
        dst_color: 0,
        color_op: 0,
        src_alpha: 0,
        dst_alpha: 0,
        alpha_op: 0,
        color_write_mask: 0xF,
    };
    let cb_state = ColorBlendState {
        s_type: PIPELINE_COLOR_BLEND_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        logic_op_enable: 0,
        logic_op: 0,
        attachment_count: 1,
        attachments: (&raw const cb_att).cast(),
        blend_constants: [0.0; 4],
    };
    let dyn_states = [
        DYNAMIC_STATE_VIEWPORT,
        DYNAMIC_STATE_SCISSOR,
        DYNAMIC_STATE_STENCIL_COMPARE_MASK,
        DYNAMIC_STATE_STENCIL_WRITE_MASK,
        DYNAMIC_STATE_STENCIL_REFERENCE,
    ];
    let dyn_state = DynamicState {
        s_type: PIPELINE_DYNAMIC_STATE_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        count: dyn_states.len() as u32,
        states: dyn_states.as_ptr(),
    };
    let color_fmt = FORMAT_R8G8B8A8_UNORM;
    let pipe_rendering = PipelineRenderingCreateInfo {
        s_type: STYPE_PIPELINE_RENDERING_CREATE_INFO,
        p_next: core::ptr::null(),
        view_mask: 0,
        color_attachment_count: 1,
        color_attachment_formats: &color_fmt,
        depth_attachment_format: FORMAT_D32_SFLOAT_S8_UINT,
        stencil_attachment_format: FORMAT_D32_SFLOAT_S8_UINT,
    };
    let gp_ci = GraphicsPipelineCreateInfo {
        s_type: GRAPHICS_PIPELINE_CREATE_INFO,
        p_next: (&raw const pipe_rendering).cast(),
        flags: 0,
        stage_count: stages.len() as u32,
        stages: stages.as_ptr(),
        vertex_input: &vi,
        input_assembly: &ia,
        tessellation: core::ptr::null(),
        viewport: (&raw const vp_state).cast(),
        rasterization: &rast,
        multisample: (&raw const ms_state).cast(),
        depth_stencil: (&raw const ds_state).cast(),
        color_blend: &cb_state,
        dynamic: &dyn_state,
        layout: pipe_layout,
        render_pass: 0,
        subpass: 0,
        base_pipeline: 0,
        base_index: -1,
    };
    let mut pipeline = 0u64;
    assert_eq!(
        // SAFETY: valid GraphicsPipelineCreateInfo and out handle.
        unsafe { (d.create_gp)(dev, 0, 1, &gp_ci, core::ptr::null(), &mut pipeline) },
        SUCCESS
    );

    // 7. Command pool & buffer
    let cp_ci = CommandPoolCreateInfo {
        s_type: STYPE_COMMAND_POOL_CREATE_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        queue_family_index: qfam,
    };
    let mut cmd_pool = 0u64;
    assert_eq!(
        // SAFETY: valid CommandPoolCreateInfo.
        unsafe { (d.create_cmd_pool)(dev, &cp_ci, core::ptr::null(), &mut cmd_pool) },
        SUCCESS
    );
    let cb_ai = CommandBufferAllocateInfo {
        s_type: STYPE_COMMAND_BUFFER_ALLOCATE_INFO,
        p_next: core::ptr::null(),
        command_pool: cmd_pool,
        level: COMMAND_BUFFER_LEVEL_PRIMARY,
        command_buffer_count: 1,
    };
    let mut cmd = core::ptr::null_mut();
    assert_eq!(
        // SAFETY: valid CommandBufferAllocateInfo.
        unsafe { (d.alloc_cmd_bufs)(dev, &cb_ai, &mut cmd) },
        SUCCESS
    );
    let cb_bi = CommandBufferBeginInfo {
        s_type: STYPE_COMMAND_BUFFER_BEGIN_INFO,
        p_next: core::ptr::null(),
        flags: COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT,
        inheritance_info: core::ptr::null(),
    };
    // SAFETY: valid command buffer and begin info.
    assert_eq!(unsafe { (d.begin_cmd_buf)(cmd, &cb_bi) }, SUCCESS);

    // Transition images from UNDEFINED -> attachment layouts
    let b_init = [
        img_barrier(
            color_img,
            ASPECT_COLOR,
            IMAGE_LAYOUT_UNDEFINED,
            IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            0,
            ACCESS_COLOR_ATTACHMENT_WRITE,
        ),
        img_barrier(
            ds_img,
            ASPECT_DEPTH | ASPECT_STENCIL,
            IMAGE_LAYOUT_UNDEFINED,
            IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            0,
            ACCESS_DEPTH_STENCIL_ATTACHMENT_READ | ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE,
        ),
    ];
    // SAFETY: valid image memory barriers on recording command buffer.
    unsafe {
        (d.cmd_barrier)(
            cmd,
            STAGE_TOP_OF_PIPE,
            STAGE_COLOR_ATTACHMENT_OUTPUT | STAGE_EARLY_FRAGMENT_TESTS | STAGE_LATE_FRAGMENT_TESTS,
            0,
            0,
            core::ptr::null(),
            0,
            core::ptr::null(),
            b_init.len() as u32,
            b_init.as_ptr(),
        );
    }

    let area = Rect2D {
        x: 0,
        y: 0,
        width: WIDTH,
        height: HEIGHT,
    };
    let ds_clear = match scene {
        Scene::DrawBoth => [DRAW_BOTH_CLEAR_DEPTH.to_bits(), 0, 0, 0],
        Scene::StencilOnlyClear => [STENCIL_CLEAR_INIT_DEPTH.to_bits(), 0, 0, 0],
    };

    // Pass 1: CLEAR color=0, depth/stencil=ds_clear, STORE, nothing drawn
    let p1_color = RenderingAttachmentInfo {
        s_type: STYPE_RENDERING_ATTACHMENT_INFO,
        p_next: core::ptr::null(),
        image_view: color_view,
        image_layout: IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
        resolve_mode: 0,
        resolve_image_view: 0,
        resolve_image_layout: 0,
        load_op: LOAD_OP_CLEAR,
        store_op: STORE_OP_STORE,
        clear_value: [0; 4],
    };
    let p1_ds = RenderingAttachmentInfo {
        s_type: STYPE_RENDERING_ATTACHMENT_INFO,
        p_next: core::ptr::null(),
        image_view: ds_view,
        image_layout: IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
        resolve_mode: 0,
        resolve_image_view: 0,
        resolve_image_layout: 0,
        load_op: LOAD_OP_CLEAR,
        store_op: STORE_OP_STORE,
        clear_value: ds_clear,
    };
    let p1 = RenderingInfo {
        s_type: STYPE_RENDERING_INFO,
        p_next: core::ptr::null(),
        flags: 0,
        render_area: area,
        layer_count: 1,
        view_mask: 0,
        color_attachment_count: 1,
        color_attachments: &p1_color,
        depth_attachment: &p1_ds,
        stencil_attachment: &p1_ds,
    };
    // SAFETY: valid dynamic rendering pass 1.
    unsafe {
        (d.cmd_begin_rendering)(cmd, &p1);
        (d.cmd_end_rendering)(cmd);
    }

    // Barrier between Pass 1 stores and Pass 2 loads
    let b_mid = [
        img_barrier(
            color_img,
            ASPECT_COLOR,
            IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            ACCESS_COLOR_ATTACHMENT_WRITE,
            ACCESS_COLOR_ATTACHMENT_READ | ACCESS_COLOR_ATTACHMENT_WRITE,
        ),
        img_barrier(
            ds_img,
            ASPECT_DEPTH | ASPECT_STENCIL,
            IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE,
            ACCESS_DEPTH_STENCIL_ATTACHMENT_READ | ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE,
        ),
    ];
    // SAFETY: valid barriers between passes.
    unsafe {
        (d.cmd_barrier)(
            cmd,
            STAGE_COLOR_ATTACHMENT_OUTPUT | STAGE_LATE_FRAGMENT_TESTS,
            STAGE_COLOR_ATTACHMENT_OUTPUT | STAGE_EARLY_FRAGMENT_TESTS | STAGE_LATE_FRAGMENT_TESTS,
            0,
            0,
            core::ptr::null(),
            0,
            core::ptr::null(),
            b_mid.len() as u32,
            b_mid.as_ptr(),
        );
    }

    match scene {
        Scene::DrawBoth => {
            // Pass 2: LOAD, STORE; draw left half at z = 0.5
            let p2_color = RenderingAttachmentInfo {
                load_op: LOAD_OP_LOAD,
                ..p1_color
            };
            let p2_ds = RenderingAttachmentInfo {
                load_op: LOAD_OP_LOAD,
                ..p1_ds
            };
            let p2 = RenderingInfo {
                color_attachments: &p2_color,
                depth_attachment: &p2_ds,
                stencil_attachment: &p2_ds,
                ..p1
            };
            let vp = Viewport {
                x: 0.0,
                y: 0.0,
                width: WIDTH as f32,
                height: HEIGHT as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let vb_offset = 0u64;
            // SAFETY: valid dynamic rendering pass 2, pipeline, dynamic state, vertex buffer, draw.
            unsafe {
                (d.cmd_begin_rendering)(cmd, &p2);
                (d.cmd_bind_pipeline)(cmd, PIPELINE_BIND_POINT_GRAPHICS, pipeline);
                (d.cmd_set_viewport)(cmd, 0, 1, &vp);
                (d.cmd_set_scissor)(cmd, 0, 1, &area);
                (d.cmd_set_stencil_cmp)(cmd, STENCIL_FACE_FRONT_AND_BACK, 0x02);
                (d.cmd_set_stencil_write)(cmd, STENCIL_FACE_FRONT_AND_BACK, 0x01);
                (d.cmd_set_stencil_ref)(cmd, STENCIL_FACE_FRONT_AND_BACK, 0xFF);
                (d.cmd_bind_vb)(cmd, 0, 1, &vb, &vb_offset);
                (d.cmd_draw)(cmd, VERTS.len() as u32, 1, 0, 0);
                (d.cmd_end_rendering)(cmd);
            }
        }
        Scene::StencilOnlyClear => {
            // Pass 2: depth_attachment NULL, stencil CLEAR (depth 0.75, stencil 3) + STORE, nothing drawn
            let p2_stencil = RenderingAttachmentInfo {
                load_op: LOAD_OP_CLEAR,
                store_op: STORE_OP_STORE,
                clear_value: [
                    STENCIL_CLEAR_DEPTH_CLOBBER.to_bits(),
                    u32::from(STENCIL_CLEAR_STENCIL_VALUE),
                    0,
                    0,
                ],
                ..p1_ds
            };
            let p2 = RenderingInfo {
                color_attachment_count: 0,
                color_attachments: core::ptr::null(),
                depth_attachment: core::ptr::null(),
                stencil_attachment: &p2_stencil,
                ..p1
            };
            // SAFETY: valid dynamic rendering pass 2 (stencil-only CLEAR+STORE, nothing drawn).
            unsafe {
                (d.cmd_begin_rendering)(cmd, &p2);
                (d.cmd_end_rendering)(cmd);
            }
        }
    }

    // Transition images to TRANSFER_SRC_OPTIMAL and copy color, depth, stencil to buffers
    let b_copy = [
        img_barrier(
            color_img,
            ASPECT_COLOR,
            IMAGE_LAYOUT_COLOR_ATTACHMENT_OPTIMAL,
            IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            ACCESS_COLOR_ATTACHMENT_WRITE,
            ACCESS_TRANSFER_READ,
        ),
        img_barrier(
            ds_img,
            ASPECT_DEPTH | ASPECT_STENCIL,
            IMAGE_LAYOUT_DEPTH_STENCIL_ATTACHMENT_OPTIMAL,
            IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            ACCESS_DEPTH_STENCIL_ATTACHMENT_WRITE,
            ACCESS_TRANSFER_READ,
        ),
    ];
    let mk_copy = |aspect: u32| BufferImageCopy {
        buffer_offset: 0,
        buffer_row_length: 0,
        buffer_image_height: 0,
        image_subresource: ImageSubresourceLayers {
            aspect_mask: aspect,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        },
        image_offset: Offset3D { x: 0, y: 0, z: 0 },
        image_extent: Extent3D {
            width: WIDTH,
            height: HEIGHT,
            depth: 1,
        },
    };
    let copy_color = mk_copy(ASPECT_COLOR);
    let copy_depth = mk_copy(ASPECT_DEPTH);
    let copy_stencil = mk_copy(ASPECT_STENCIL);
    let mb_host = MemoryBarrier {
        s_type: STYPE_MEMORY_BARRIER,
        p_next: core::ptr::null(),
        src_access_mask: ACCESS_TRANSFER_WRITE,
        dst_access_mask: ACCESS_HOST_READ,
    };
    // SAFETY: valid barriers and image-to-buffer copies on recording command buffer.
    unsafe {
        (d.cmd_barrier)(
            cmd,
            STAGE_COLOR_ATTACHMENT_OUTPUT | STAGE_LATE_FRAGMENT_TESTS,
            STAGE_TRANSFER,
            0,
            0,
            core::ptr::null(),
            0,
            core::ptr::null(),
            b_copy.len() as u32,
            b_copy.as_ptr(),
        );
        (d.cmd_copy_img_to_buf)(
            cmd,
            color_img,
            IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            color_buf,
            1,
            &copy_color,
        );
        (d.cmd_copy_img_to_buf)(
            cmd,
            ds_img,
            IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            depth_buf,
            1,
            &copy_depth,
        );
        (d.cmd_copy_img_to_buf)(
            cmd,
            ds_img,
            IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
            stencil_buf,
            1,
            &copy_stencil,
        );
        (d.cmd_barrier)(
            cmd,
            STAGE_TRANSFER,
            STAGE_HOST,
            0,
            1,
            &mb_host,
            0,
            core::ptr::null(),
            0,
            core::ptr::null(),
        );
    }

    // SAFETY: cmd is recording.
    assert_eq!(unsafe { (d.end_cmd_buf)(cmd) }, SUCCESS);
    let submit = SubmitInfo {
        s_type: STYPE_SUBMIT_INFO,
        p_next: core::ptr::null(),
        wait_semaphore_count: 0,
        wait_semaphores: core::ptr::null(),
        wait_dst_stage_mask: core::ptr::null(),
        command_buffer_count: 1,
        command_buffers: &cmd,
        signal_semaphore_count: 0,
        signal_semaphores: core::ptr::null(),
    };
    // SAFETY: valid submit info and queue.
    assert_eq!(unsafe { (d.queue_submit)(queue, 1, &submit, 0) }, SUCCESS);
    // SAFETY: valid queue.
    assert_eq!(unsafe { (d.queue_wait_idle)(queue) }, SUCCESS);

    let pic = Picture {
        color: read_buf::<[u8; 4]>(&d, dev, color_buf_mem, PIXELS),
        depth: read_buf::<f32>(&d, dev, depth_buf_mem, PIXELS),
        stencil: read_buf::<u8>(&d, dev, stencil_buf_mem, PIXELS),
    };

    // Clean up all Vulkan objects in reverse order
    // SAFETY: queue is idle and every handle belongs to dev/inst.
    unsafe {
        (d.destroy_pipeline)(dev, pipeline, core::ptr::null());
        (d.destroy_pipe_layout)(dev, pipe_layout, core::ptr::null());
        (d.destroy_sm)(dev, vs_mod, core::ptr::null());
        (d.destroy_sm)(dev, fs_mod, core::ptr::null());
        (d.destroy_cmd_pool)(dev, cmd_pool, core::ptr::null());
        (d.destroy_image_view)(dev, color_view, core::ptr::null());
        (d.destroy_image_view)(dev, ds_view, core::ptr::null());
        (d.destroy_image)(dev, color_img, core::ptr::null());
        (d.free_mem)(dev, color_mem, core::ptr::null());
        (d.destroy_image)(dev, ds_img, core::ptr::null());
        (d.free_mem)(dev, ds_mem, core::ptr::null());
        (d.destroy_buffer)(dev, vb, core::ptr::null());
        (d.free_mem)(dev, vb_mem, core::ptr::null());
        (d.destroy_buffer)(dev, color_buf, core::ptr::null());
        (d.free_mem)(dev, color_buf_mem, core::ptr::null());
        (d.destroy_buffer)(dev, depth_buf, core::ptr::null());
        (d.free_mem)(dev, depth_buf_mem, core::ptr::null());
        (d.destroy_buffer)(dev, stencil_buf, core::ptr::null());
        (d.free_mem)(dev, stencil_buf_mem, core::ptr::null());
        (d.destroy_device)(dev, core::ptr::null());
        destroy_inst(inst, core::ptr::null());
    }

    pic
}

fn moltenvk_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("VMMATE_VKDRV_MOLTENVK")
        && !p.is_empty()
    {
        return Some(PathBuf::from(p));
    }
    std::env::var_os("HOME")
        .map(|h| Path::new(&h).join(".vmmate/cache/deps/libMoltenVK-aac02fea75b00aa2.dylib"))
}

fn check_control(p: &Picture) {
    assert_eq!(p.color.len(), PIXELS);
    assert_eq!(p.depth.len(), PIXELS);
    assert_eq!(p.stencil.len(), PIXELS);
    for y in 0..HEIGHT as usize {
        for x in 0..WIDTH as usize {
            let i = y * WIDTH as usize + x;
            if x < (WIDTH / 2) as usize {
                let [r, g, b, a] = p.color[i];
                assert!(
                    r.abs_diff(255) <= 1
                        && g.abs_diff(128) <= 1
                        && b.abs_diff(64) <= 1
                        && a.abs_diff(255) <= 1,
                    "left color at ({x},{y}): {:?}",
                    p.color[i]
                );
                assert!(
                    (p.depth[i] - 0.5).abs() <= 1e-5,
                    "left depth at ({x},{y}): {}",
                    p.depth[i]
                );
                assert_eq!(p.stencil[i], 1, "left stencil at ({x},{y})");
            } else {
                assert_eq!(p.color[i], [0, 0, 0, 0], "right color at ({x},{y})");
                assert_eq!(p.depth[i], 1.0, "right depth at ({x},{y})");
                assert_eq!(p.stencil[i], 0, "right stencil at ({x},{y})");
            }
        }
    }
}

#[test]
fn fs_spirv_is_valid() {
    assert!(spirv::summarize(FS_SPIRV).is_ok());
}

/// Child half: dlopens MoltenVK, installs it as `TEST_DRIVER`, and runs the picture scenes.
#[test]
fn moltenvk_child() {
    let Ok(path) = std::env::var("VKDRV_MOLTENVK_CHILD") else {
        return;
    };
    let cpath = CString::new(path.clone()).expect("NUL in MoltenVK path");
    // SAFETY: cpath is a NUL-terminated path to the MoltenVK dylib.
    let h = unsafe { libc::dlopen(cpath.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) } as usize;
    assert_ne!(h, 0, "dlopen {path}: {}", dlerror());
    // SAFETY: MoltenVK exports vkGetInstanceProcAddr and vkGetDeviceProcAddr.
    let drv_gipa = unsafe { as_fn::<GetProcAddr>(sym(h, c"vkGetInstanceProcAddr")) }
        .expect("MoltenVK missing vkGetInstanceProcAddr");
    // SAFETY: as above.
    let drv_gdpa = unsafe { as_fn::<GetProcAddr>(sym(h, c"vkGetDeviceProcAddr")) }
        .expect("MoltenVK missing vkGetDeviceProcAddr");
    assert!(TEST_DRIVER.set((drv_gipa, Some(drv_gdpa))).is_ok());

    let both = ASPECT_DEPTH | ASPECT_STENCIL;
    let control = run_scene(drv_gipa, drv_gdpa, both, Scene::DrawBoth);
    check_control(&control);

    let direct_stencil = run_scene(drv_gipa, drv_gdpa, ASPECT_STENCIL, Scene::DrawBoth);
    let wrong = direct_stencil
        .depth
        .iter()
        .zip(&control.depth)
        .filter(|(a, b)| a.to_bits() != b.to_bits())
        .count();
    println!("MoltenVK alone, stencil-only view: {wrong} of {PIXELS} depth texels wrong");
    assert!(
        wrong > 0,
        "MoltenVK alone preserved depth on a stencil-only view; \
         a MoltenVK without this bug makes dsview.rs unnecessary"
    );

    let interposed_both = run_scene(
        vkGetInstanceProcAddr,
        vkGetDeviceProcAddr,
        both,
        Scene::DrawBoth,
    );
    assert_eq!(
        interposed_both.color, control.color,
        "interposed both color"
    );
    assert_eq!(
        interposed_both.depth, control.depth,
        "interposed both depth"
    );
    assert_eq!(
        interposed_both.stencil, control.stencil,
        "interposed both stencil"
    );

    let interposed_stencil = run_scene(
        vkGetInstanceProcAddr,
        vkGetDeviceProcAddr,
        ASPECT_STENCIL,
        Scene::DrawBoth,
    );
    assert_eq!(
        interposed_stencil.color, control.color,
        "interposed stencil color"
    );
    assert_eq!(
        interposed_stencil.depth, control.depth,
        "interposed stencil depth"
    );
    assert_eq!(
        interposed_stencil.stencil, control.stencil,
        "interposed stencil stencil"
    );

    let stencil_clear = run_scene(
        vkGetInstanceProcAddr,
        vkGetDeviceProcAddr,
        ASPECT_STENCIL,
        Scene::StencilOnlyClear,
    );
    assert_eq!(stencil_clear.depth.len(), PIXELS);
    assert_eq!(stencil_clear.stencil.len(), PIXELS);
    for (i, (&depth, &stencil)) in stencil_clear
        .depth
        .iter()
        .zip(&stencil_clear.stencil)
        .enumerate()
    {
        assert_eq!(
            depth.to_bits(),
            STENCIL_CLEAR_INIT_DEPTH.to_bits(),
            "stencil-only CLEAR+STORE clobbered depth at texel {i}: got {depth}"
        );
        assert_eq!(
            stencil, STENCIL_CLEAR_STENCIL_VALUE,
            "stencil-only CLEAR+STORE stencil at texel {i}"
        );
    }

    assert_eq!(
        dsview::twins_created(),
        2,
        "only the two interposed stencil-only scenes make twins"
    );

    println!("E2E-OK moltenvk");
}

/// The pinned universal build's own arm64 signature does not verify, so macOS kills a process that maps
/// it, `lipo` included. Like `engine/build-arm64.sh`, copy it, then load the copy thinned and ad-hoc signed.
fn signed_arm64_copy(src: &Path) -> PathBuf {
    let dst = std::env::temp_dir().join(format!("vkdrv-moltenvk-{}.dylib", std::process::id()));
    std::fs::write(&dst, std::fs::read(src).unwrap()).unwrap();
    for (tool, args) in [
        (
            "/usr/bin/lipo",
            vec![
                dst.as_os_str(),
                "-thin".as_ref(),
                "arm64".as_ref(),
                "-output".as_ref(),
                dst.as_os_str(),
            ],
        ),
        (
            "/usr/bin/codesign",
            vec!["-f".as_ref(), "-s".as_ref(), "-".as_ref(), dst.as_os_str()],
        ),
    ] {
        let o = Command::new(tool).args(args).output().unwrap();
        assert!(
            o.status.success(),
            "{tool} {}: {}",
            src.display(),
            String::from_utf8_lossy(&o.stderr)
        );
    }
    dst
}

#[test]
fn moltenvk_stencil_only_view_keeps_depth() {
    stencil_only_view_keeps_depth(Some("geometry"));
}

/// The same picture with no feature profile: the layer in its default mode.
#[test]
fn moltenvk_stencil_only_view_keeps_depth_without_a_profile() {
    stencil_only_view_keeps_depth(None);
}

fn stencil_only_view_keeps_depth(features: Option<&str>) {
    vmmate_gpulock::gpu_test_guard!();
    let Some(path) = moltenvk_path() else {
        eprintln!("moltenvk_tests: skipped: neither VMMATE_VKDRV_MOLTENVK nor HOME is set");
        return;
    };
    if !path.is_file() {
        eprintln!(
            "moltenvk_tests: skipped: MoltenVK dylib not found at {} (set VMMATE_VKDRV_MOLTENVK)",
            path.display()
        );
        return;
    }
    let copy = signed_arm64_copy(&path);
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args([
        "--exact",
        "moltenvk_tests::moltenvk_child",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("VKDRV_MOLTENVK_CHILD", &copy)
    .env(vmmate_gpulock::HELD_BY_VAR, std::process::id().to_string());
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
    if let Some(f) = features {
        c.env("VMMATE_VK_FEATURES", f);
    }
    let o = c.output();
    let _ = std::fs::remove_file(&copy);
    let o = o.unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(
        o.status.success(),
        "moltenvk_child failed ({}):\n{text}",
        o.status
    );
    assert!(text.contains("E2E-OK moltenvk"), "{text}");
    for l in text.lines().filter(|l| l.starts_with("MoltenVK alone")) {
        eprintln!("{l}");
    }
}
