//! Method dispatch (W3b): from a method id and the guest's entry esp to the native handler.
//! Rows are keyed by (interface, method name) from the contract's METHODS, so a contract revision
//! that renumbers ids changes nothing here. W3a's context rows come from ctx (merged later). A D3D9
//! object's call, and every D3D9 row, goes to crate::d9dispatch.

use std::sync::OnceLock;

use vmmate_d3d_w64abi::methods::{FIRST9, METHODS};
use vmmate_d3d_w64abi::{Method, Ret};

use crate::call::{Res, hr};
use crate::guest::{Guest, Host};
use crate::table::{Handle, Kind, Table};
use crate::{common, devquery, dxgi, queries, resource, shaders, states, swapchain, views};

fn kind_of(t: &Table, h: Handle) -> Option<Kind> {
    t.peek(h).map(|p| p.kind)
}

/// A native method: (table, guest, this, the arguments after this as 4-byte stack words).
pub type Handler<G> = fn(&Table, &G, Handle, &[u32]) -> Res;

/// W3b's rows.
pub fn handler<G: Guest>(iface: &str, name: &str) -> Option<Handler<G>> {
    let h: Handler<G> = match (iface, name) {
        ("IUnknown", "QueryInterface") => |t, g, h, a| common::query_interface(t, g, h, a[0], a[1]),
        ("IUnknown", "AddRef") => |t, _, h, _| common::add_ref(t, h),
        ("IUnknown", "Release") => |t, g, h, _| common::release(t, g, h),
        ("ID3D11DeviceChild", "GetDevice") => |t, g, h, a| common::get_device(t, g, h, a[0]),
        ("ID3D11DeviceChild" | "ID3D11Device" | "IDXGIObject", "SetPrivateData") => {
            |t, g, h, a| common::set_private_data(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11DeviceChild" | "ID3D11Device" | "IDXGIObject", "GetPrivateData") => {
            |t, g, h, a| common::get_private_data(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11DeviceChild" | "ID3D11Device" | "IDXGIObject", "SetPrivateDataInterface") => {
            |t, g, h, a| common::set_private_data_interface(t, g, h, a[0], a[1])
        }
        ("IDXGIDeviceSubObject", "GetDevice") => |t, g, h, a| match kind_of(t, h) {
            Some(Kind::SwapChain) => swapchain::get_device(t, g, h, a[0], a[1]),
            _ => common::sub_object_get_device(t, g, h, a[0], a[1]),
        },
        ("IDXGIObject", "GetParent") => |t, g, h, a| match kind_of(t, h) {
            Some(Kind::SwapChain) => swapchain::get_parent(t, g, h, a[0], a[1]),
            Some(Kind::Factory) => dxgi::factory_get_parent(t, g, h, a[0], a[1]),
            Some(Kind::Device) => dxgi::device_get_parent(t, g, h, a[0], a[1]),
            _ => dxgi::get_parent(t, g, h, a[0], a[1]),
        },
        ("IDXGIFactory" | "IDXGIFactory1", "EnumAdapters" | "EnumAdapters1") => {
            |t, g, h, a| dxgi::enum_adapters(t, g, h, a[0], a[1])
        }
        ("IDXGIFactory", "MakeWindowAssociation") => {
            |t, _, h, a| dxgi::make_window_association(t, h, a[0], a[1])
        }
        ("IDXGIFactory", "GetWindowAssociation") => {
            |t, g, h, a| dxgi::get_window_association(t, g, h, a[0])
        }
        ("IDXGIFactory", "CreateSwapChain") => {
            |t, g, h, a| swapchain::create_swap_chain(t, g, h, a[0], a[1], a[2])
        }
        ("IDXGIFactory2", "CreateSwapChainForHwnd") => |t, g, h, a| {
            swapchain::create_swap_chain_for_hwnd(t, g, h, a[0], a[1], a[2], a[3], a[4], a[5])
        },
        ("IDXGIFactory", "CreateSoftwareAdapter")
        | ("IDXGIFactory2", "GetSharedResourceAdapterLuid" | "RegisterStereoStatusEvent")
        | ("IDXGIFactory2", "RegisterOcclusionStatusEvent")
        | ("IDXGIOutput1", "DuplicateOutput") => |_, _, _, a| Ok(dxgi::not_implemented(a[1])),
        ("IDXGIFactory2", "RegisterStereoStatusWindow" | "RegisterOcclusionStatusWindow") => {
            |_, _, _, a| Ok(dxgi::not_implemented(a[2]))
        }
        ("IDXGIFactory2", "CreateSwapChainForComposition") => {
            |_, _, _, a| Ok(dxgi::not_implemented(a[3]))
        }
        ("IDXGIFactory2", "CreateSwapChainForCoreWindow")
        | ("IDXGIOutput5", "DuplicateOutput1") => |_, _, _, a| Ok(dxgi::not_implemented(a[4])),
        ("IDXGIFactory2", "UnregisterStereoStatus" | "UnregisterOcclusionStatus") => {
            |_, _, _, _| Ok(0)
        }
        ("IDXGIFactory1", "IsCurrent") => |_, _, _, _| Ok(dxgi::is_current()),
        ("IDXGIFactory2", "IsWindowedStereoEnabled") => {
            |_, _, _, _| Ok(dxgi::is_windowed_stereo_enabled())
        }
        ("IDXGIFactory3", "GetCreationFlags") => |_, _, _, _| Ok(dxgi::get_creation_flags()),
        ("IDXGIFactory4", "EnumAdapterByLuid") => {
            |t, g, h, a| dxgi::enum_adapter_by_luid(t, g, h, a[0], a[1], a[2], a[3])
        }
        ("IDXGIFactory4", "EnumWarpAdapter") => {
            |t, g, h, a| dxgi::enum_warp_adapter(t, g, h, a[0], a[1])
        }
        ("IDXGIFactory5", "CheckFeatureSupport") => {
            |t, g, h, a| dxgi::check_feature_support(t, g, h, a[0], a[1], a[2])
        }
        ("IDXGIFactory6", "EnumAdapterByGpuPreference") => {
            |t, g, h, a| dxgi::enum_adapter_by_gpu_preference(t, g, h, a[0], a[1], a[2], a[3])
        }
        ("IDXGIFactory7", "RegisterAdaptersChangedEvent") => {
            |t, g, h, a| dxgi::register_cookie(t, g, h, Kind::Factory, a[1])
        }
        ("IDXGIFactory7", "UnregisterAdaptersChangedEvent") => {
            |t, _, h, _| dxgi::unregister(t, h, Kind::Factory)
        }
        ("IDXGIAdapter", "EnumOutputs") => |t, g, h, a| dxgi::enum_outputs(t, g, h, a[0], a[1]),
        ("IDXGIAdapter", "GetDesc") => |t, g, h, a| dxgi::adapter_get_desc(t, g, h, 0, a[0]),
        ("IDXGIAdapter1", "GetDesc1") => |t, g, h, a| dxgi::adapter_get_desc(t, g, h, 1, a[0]),
        ("IDXGIAdapter2", "GetDesc2") => |t, g, h, a| dxgi::adapter_get_desc(t, g, h, 2, a[0]),
        ("IDXGIAdapter4", "GetDesc3") => |t, g, h, a| dxgi::adapter_get_desc(t, g, h, 3, a[0]),
        ("IDXGIAdapter", "CheckInterfaceSupport") => {
            |t, g, h, a| dxgi::check_interface_support(t, g, h, a[0], a[1])
        }
        ("IDXGIAdapter3", "RegisterHardwareContentProtectionTeardownStatusEvent") => {
            |t, g, h, a| dxgi::register_cookie(t, g, h, Kind::Adapter, a[1])
        }
        ("IDXGIAdapter3", "RegisterVideoMemoryBudgetChangeNotificationEvent") => {
            |t, g, h, a| dxgi::register_budget_event(t, g, h, a[0], a[1])
        }
        ("IDXGIAdapter3", "UnregisterHardwareContentProtectionTeardownStatus") => {
            |t, _, h, _| dxgi::unregister(t, h, Kind::Adapter)
        }
        ("IDXGIAdapter3", "UnregisterVideoMemoryBudgetChangeNotification") => {
            |t, _, h, a| dxgi::unregister_budget_event(t, h, a[0])
        }
        ("IDXGIAdapter3", "QueryVideoMemoryInfo") => {
            |t, g, h, a| dxgi::query_video_memory_info(t, g, h, a[0], a[1], a[2])
        }
        ("IDXGIAdapter3", "SetVideoMemoryReservation") => {
            |t, _, h, a| dxgi::set_video_memory_reservation(t, h, a[0])
        }
        ("IDXGIOutput", "GetDesc") => |t, g, h, a| dxgi::output_get_desc(t, g, h, false, a[0]),
        ("IDXGIOutput6", "GetDesc1") => |t, g, h, a| dxgi::output_get_desc(t, g, h, true, a[0]),
        ("IDXGIOutput", "GetDisplayModeList") => {
            |t, g, h, a| dxgi::get_display_mode_list(t, g, h, a[0], a[1], a[2], a[3], false)
        }
        ("IDXGIOutput1", "GetDisplayModeList1") => {
            |t, g, h, a| dxgi::get_display_mode_list(t, g, h, a[0], a[1], a[2], a[3], true)
        }
        ("IDXGIOutput", "FindClosestMatchingMode") => {
            |t, g, h, a| dxgi::find_closest_matching_mode(t, g, h, a[0], a[1], a[2], false)
        }
        ("IDXGIOutput1", "FindClosestMatchingMode1") => {
            |t, g, h, a| dxgi::find_closest_matching_mode(t, g, h, a[0], a[1], a[2], true)
        }
        ("IDXGIOutput", "WaitForVBlank") => |t, _, h, _| dxgi::wait_for_vblank(t, h),
        ("IDXGIOutput", "GetGammaControlCapabilities" | "SetGammaControl" | "GetGammaControl") => {
            |t, _, h, a| dxgi::gamma_control(t, h, a[0])
        }
        ("IDXGIOutput", "GetFrameStatistics") => {
            |t, g, h, a| dxgi::output_get_frame_statistics(t, g, h, a[0])
        }
        ("IDXGIOutput2", "SupportsOverlays") => |_, _, _, _| Ok(dxgi::supports_overlays()),
        ("IDXGIOutput3", "CheckOverlaySupport") => |t, g, h, a| dxgi::no_support(t, g, h, a[2]),
        ("IDXGIOutput4", "CheckOverlayColorSpaceSupport") => {
            |t, g, h, a| dxgi::no_support(t, g, h, a[3])
        }
        ("IDXGIOutput6", "CheckHardwareCompositionSupport") => {
            |t, g, h, a| dxgi::no_support(t, g, h, a[0])
        }
        ("IDXGISwapChain", "Present") => |t, g, h, a| swapchain::present(t, g, h, a[0], a[1], 0),
        ("IDXGISwapChain1", "Present1") => {
            |t, g, h, a| swapchain::present(t, g, h, a[0], a[1], a[2])
        }
        ("IDXGISwapChain", "GetBuffer") => {
            |t, g, h, a| swapchain::get_buffer(t, g, h, a[0], a[1], a[2])
        }
        ("IDXGISwapChain", "SetFullscreenState") => {
            |t, g, h, a| swapchain::set_fullscreen_state(t, g, h, a[0], a[1])
        }
        ("IDXGISwapChain", "GetFullscreenState") => {
            |t, g, h, a| swapchain::get_fullscreen_state(t, g, h, a[0], a[1])
        }
        ("IDXGISwapChain", "GetDesc") => |t, g, h, a| swapchain::get_desc(t, g, h, a[0]),
        ("IDXGISwapChain1", "GetDesc1") => |t, g, h, a| swapchain::get_desc1(t, g, h, a[0]),
        ("IDXGISwapChain1", "GetFullscreenDesc") => {
            |t, g, h, a| swapchain::get_fullscreen_desc(t, g, h, a[0])
        }
        ("IDXGISwapChain1", "GetHwnd") => |t, g, h, a| swapchain::get_hwnd(t, g, h, a[0]),
        ("IDXGISwapChain1", "SetBackgroundColor") => {
            |t, g, h, a| swapchain::set_background_color(t, g, h, a[0])
        }
        ("IDXGISwapChain1", "GetBackgroundColor") => {
            |t, g, h, a| swapchain::get_background_color(t, g, h, a[0])
        }
        ("IDXGISwapChain1", "SetRotation") => |t, _, h, a| swapchain::set_rotation(t, h, a[0]),
        ("IDXGISwapChain1", "GetRotation") => |t, g, h, a| swapchain::get_rotation(t, g, h, a[0]),
        ("IDXGISwapChain", "ResizeBuffers") | ("IDXGISwapChain3", "ResizeBuffers1") => {
            |t, g, h, a| swapchain::resize_buffers(t, g, h, a[0], a[1], a[2], a[3], a[4])
        }
        ("IDXGISwapChain", "GetContainingOutput") => {
            |t, g, h, a| swapchain::get_containing_output(t, g, h, a[0])
        }
        ("IDXGISwapChain", "GetFrameStatistics") => {
            |t, g, h, a| swapchain::get_frame_statistics(t, g, h, a[0])
        }
        ("IDXGISwapChain", "GetLastPresentCount") => {
            |t, g, h, a| swapchain::get_last_present_count(t, g, h, a[0])
        }
        ("IDXGISwapChain2", "SetSourceSize") => {
            |t, _, h, a| swapchain::set_source_size(t, h, a[0], a[1])
        }
        ("IDXGISwapChain2", "GetSourceSize") => {
            |t, g, h, a| swapchain::get_source_size(t, g, h, a[0], a[1])
        }
        ("IDXGISwapChain2", "SetMaximumFrameLatency") => {
            |t, _, h, a| swapchain::set_maximum_frame_latency(t, h, a[0])
        }
        ("IDXGISwapChain2", "GetMaximumFrameLatency") => {
            |t, g, h, a| swapchain::get_maximum_frame_latency(t, g, h, a[0])
        }
        ("IDXGISwapChain2", "GetFrameLatencyWaitableObject") => {
            |t, _, h, _| swapchain::get_frame_latency_waitable_object(t, h)
        }
        ("IDXGISwapChain2", "SetMatrixTransform" | "GetMatrixTransform") => {
            |t, _, h, _| swapchain::matrix_transform(t, h)
        }
        ("IDXGISwapChain3", "GetCurrentBackBufferIndex") => |_, _, _, _| Ok(0),
        ("IDXGISwapChain3", "CheckColorSpaceSupport") => {
            |t, g, h, a| swapchain::check_color_space_support(t, g, h, a[0], a[1])
        }
        ("IDXGISwapChain3", "SetColorSpace1") => {
            |t, _, h, a| swapchain::set_color_space1(t, h, a[0])
        }
        ("IDXGISwapChain4", "SetHDRMetaData") => |t, _, h, _| swapchain::set_hdr_meta_data(t, h),
        ("IDXGIDevice", "GetAdapter") => |t, g, h, a| dxgi::device_get_adapter(t, g, h, a[0]),
        ("IDXGIDevice", "SetGPUThreadPriority") => {
            |t, _, h, a| dxgi::set_gpu_thread_priority(t, h, a[0] as i32)
        }
        ("IDXGIDevice", "GetGPUThreadPriority") => {
            |t, g, h, a| dxgi::get_gpu_thread_priority(t, g, h, a[0])
        }
        ("IDXGIDevice1", "SetMaximumFrameLatency") => {
            |t, _, h, a| dxgi::device_set_maximum_frame_latency(t, h, a[0])
        }
        ("IDXGIDevice1", "GetMaximumFrameLatency") => {
            |t, g, h, a| dxgi::device_get_maximum_frame_latency(t, g, h, a[0])
        }
        ("IDXGIDevice2", "OfferResources") | ("IDXGIDevice4", "OfferResources1") => {
            |t, _, h, _| dxgi::offer_resources(t, h)
        }
        ("IDXGIDevice2", "ReclaimResources") | ("IDXGIDevice4", "ReclaimResources1") => {
            |t, g, h, a| dxgi::reclaim_resources(t, g, h, a[0], a[2])
        }
        ("IDXGIDevice3", "Trim") => |_, _, _, _| Ok(0),
        ("ID3DUserDefinedAnnotation", "BeginEvent" | "EndEvent") => |_, _, _, _| Ok(u32::MAX),
        ("ID3DUserDefinedAnnotation", "SetMarker" | "GetStatus") => |_, _, _, _| Ok(0),
        ("ID3D11CommandList", "GetContextFlags") => |_, _, _, _| Ok(0),
        ("ID3D11Resource", "GetType") => |t, g, h, a| common::resource_type(t, g, h, a[0]),
        ("ID3D11Resource", "SetEvictionPriority" | "GetEvictionPriority") => |_, _, _, _| Ok(0),
        ("IDXGIResource", "GetUsage") => |t, g, h, a| common::dxgi_usage(t, g, h, a[0]),
        ("IDXGIResource", "SetEvictionPriority") => {
            |t, _, h, _| common::dxgi_set_eviction_priority(t, h)
        }
        ("IDXGIResource", "GetEvictionPriority") => {
            |t, g, h, a| common::dxgi_get_eviction_priority(t, g, h, a[0])
        }
        ("ID3D11Device", "CreateBuffer") => {
            |t, g, h, a| resource::create_buffer(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device", "CreateTexture1D") => {
            |t, g, h, a| resource::create_texture(t, g, h, 1, a[0], a[1], a[2])
        }
        ("ID3D11Device", "CreateTexture2D") => {
            |t, g, h, a| resource::create_texture(t, g, h, 2, a[0], a[1], a[2])
        }
        ("ID3D11Device", "CreateTexture3D") => {
            |t, g, h, a| resource::create_texture(t, g, h, 3, a[0], a[1], a[2])
        }
        ("ID3D11Device3", "CreateTexture2D1") => {
            |t, g, h, a| resource::create_texture1(t, g, h, 2, a[0], a[1], a[2])
        }
        ("ID3D11Device3", "CreateTexture3D1") => {
            |t, g, h, a| resource::create_texture1(t, g, h, 3, a[0], a[1], a[2])
        }
        ("ID3D11Buffer" | "ID3D11Texture1D" | "ID3D11Texture2D" | "ID3D11Texture3D", "GetDesc") => {
            |t, g, h, a| resource::get_desc(t, g, h, a[0]).map(|()| 0)
        }
        ("ID3D11Texture2D1" | "ID3D11Texture3D1", "GetDesc1") => {
            |t, g, h, a| resource::get_desc1(t, g, h, a[0]).map(|()| 0)
        }
        ("IDXGISurface", "GetDesc") => |t, g, h, a| resource::dxgi_surface_get_desc(t, g, h, a[0]),
        ("ID3D11Device", "CreateRenderTargetView") => {
            |t, g, h, a| views::create_render_target_view(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device3", "CreateRenderTargetView1") => {
            |t, g, h, a| views::create_render_target_view1(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device", "CreateShaderResourceView") => {
            |t, g, h, a| views::create_shader_resource_view(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device3", "CreateShaderResourceView1") => {
            |t, g, h, a| views::create_shader_resource_view1(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device", "CreateDepthStencilView") => {
            |t, g, h, a| views::create_depth_stencil_view(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device", "CreateUnorderedAccessView") => {
            |t, g, h, a| views::create_unordered_access_view(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device3", "CreateUnorderedAccessView1") => {
            |t, g, h, a| views::create_unordered_access_view1(t, g, h, a[0], a[1], a[2])
        }
        (
            "ID3D11RenderTargetView"
            | "ID3D11ShaderResourceView"
            | "ID3D11DepthStencilView"
            | "ID3D11UnorderedAccessView",
            "GetDesc",
        ) => |t, g, h, a| views::get_desc(t, g, h, false, a[0]).map(|()| 0),
        (
            "ID3D11RenderTargetView1" | "ID3D11ShaderResourceView1" | "ID3D11UnorderedAccessView1",
            "GetDesc1",
        ) => |t, g, h, a| views::get_desc(t, g, h, true, a[0]).map(|()| 0),
        ("ID3D11View", "GetResource") => {
            |t, g, h, a| views::get_resource(t, g, h, a[0]).map(|()| 0)
        }
        ("ID3D11Device", "CreateBlendState") => {
            |t, g, h, a| states::create_blend_state(t, g, h, a[0], a[1])
        }
        ("ID3D11Device1", "CreateBlendState1") => {
            |t, g, h, a| states::create_blend_state1(t, g, h, a[0], a[1])
        }
        ("ID3D11Device", "CreateDepthStencilState") => {
            |t, g, h, a| states::create_depth_stencil_state(t, g, h, a[0], a[1])
        }
        ("ID3D11Device", "CreateRasterizerState") => {
            |t, g, h, a| states::create_rasterizer_state(t, g, h, a[0], a[1])
        }
        ("ID3D11Device1", "CreateRasterizerState1") => {
            |t, g, h, a| states::create_rasterizer_state1(t, g, h, a[0], a[1])
        }
        ("ID3D11Device3", "CreateRasterizerState2") => {
            |t, g, h, a| states::create_rasterizer_state2(t, g, h, a[0], a[1])
        }
        ("ID3D11Device", "CreateSamplerState") => {
            |t, g, h, a| states::create_sampler_state(t, g, h, a[0], a[1])
        }
        (
            "ID3D11BlendState"
            | "ID3D11DepthStencilState"
            | "ID3D11RasterizerState"
            | "ID3D11SamplerState",
            "GetDesc",
        ) => |t, g, h, a| states::get_desc(t, g, h, 0, a[0]).map(|()| 0),
        ("ID3D11BlendState1" | "ID3D11RasterizerState1", "GetDesc1") => {
            |t, g, h, a| states::get_desc(t, g, h, 1, a[0]).map(|()| 0)
        }
        ("ID3D11RasterizerState2", "GetDesc2") => {
            |t, g, h, a| states::get_desc(t, g, h, 2, a[0]).map(|()| 0)
        }
        ("ID3D11Device", "CreateInputLayout") => {
            |t, g, h, a| states::create_input_layout(t, g, h, a[0], a[1], a[2], a[3], a[4])
        }
        ("ID3D11Device", "CreateVertexShader") => {
            |t, g, h, a| shaders::create_shader(t, g, h, Kind::VertexShader, a[0], a[1], a[3])
        }
        ("ID3D11Device", "CreatePixelShader") => {
            |t, g, h, a| shaders::create_shader(t, g, h, Kind::PixelShader, a[0], a[1], a[3])
        }
        ("ID3D11Device", "CreateGeometryShader") => {
            |t, g, h, a| shaders::create_shader(t, g, h, Kind::GeometryShader, a[0], a[1], a[3])
        }
        ("ID3D11Device", "CreateHullShader") => {
            |t, g, h, a| shaders::create_shader(t, g, h, Kind::HullShader, a[0], a[1], a[3])
        }
        ("ID3D11Device", "CreateDomainShader") => {
            |t, g, h, a| shaders::create_shader(t, g, h, Kind::DomainShader, a[0], a[1], a[3])
        }
        ("ID3D11Device", "CreateComputeShader") => {
            |t, g, h, a| shaders::create_shader(t, g, h, Kind::ComputeShader, a[0], a[1], a[3])
        }
        ("ID3D11Device", "CreateGeometryShaderWithStreamOutput") => |t, g, h, a| {
            shaders::create_geometry_shader_with_stream_output(
                t, g, h, a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[8],
            )
        },
        ("ID3D11Device", "CreateQuery") => |t, g, h, a| queries::create_query(t, g, h, a[0], a[1]),
        ("ID3D11Device3", "CreateQuery1") => {
            |t, g, h, a| queries::create_query1(t, g, h, a[0], a[1])
        }
        ("ID3D11Device", "CreatePredicate") => {
            |t, g, h, a| queries::create_predicate(t, g, h, a[0], a[1])
        }
        ("ID3D11Device", "CreateCounter") => |_, _, _, _| Ok(queries::create_counter()),
        ("ID3D11Device", "CheckCounter") => |_, _, _, _| Ok(queries::check_counter()),
        ("ID3D11Device", "CheckCounterInfo") => |_, _, _, _| {
            queries::check_counter_info();
            Ok(0)
        },
        ("ID3D11Query", "GetDesc") => |t, g, h, a| queries::get_desc(t, g, h, a[0]).map(|()| 0),
        ("ID3D11Query1", "GetDesc1") => |t, g, h, a| queries::get_desc1(t, g, h, a[0]).map(|()| 0),
        ("ID3D11Asynchronous", "GetDataSize") => |t, _, h, _| queries::get_data_size(t, h),
        (
            "ID3D11Device" | "ID3D11Device1" | "ID3D11Device2" | "ID3D11Device3",
            "CreateDeferredContext"
            | "CreateDeferredContext1"
            | "CreateDeferredContext2"
            | "CreateDeferredContext3",
        ) => |t, g, h, a| queries::create_deferred_context(t, g, h, a[0], a[1]),
        ("ID3D11Device1", "CreateDeviceContextState") => |t, g, h, a| {
            queries::create_device_context_state(t, g, h, a[0], a[1], a[2], a[3], a[4], a[5], a[6])
        },
        (
            "ID3D11Device" | "ID3D11Device1" | "ID3D11Device2" | "ID3D11Device3",
            "GetImmediateContext"
            | "GetImmediateContext1"
            | "GetImmediateContext2"
            | "GetImmediateContext3",
        ) => |t, g, h, a| devquery::get_immediate_context(t, g, h, a[0]).map(|()| 0),
        ("ID3D11Device", "CheckFormatSupport") => {
            |t, g, h, a| devquery::check_format_support(t, g, h, a[0], a[1])
        }
        ("ID3D11Device", "CheckMultisampleQualityLevels") => {
            |t, g, h, a| devquery::check_multisample_quality_levels(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device2", "CheckMultisampleQualityLevels1") => |t, g, h, a| {
            devquery::check_multisample_quality_levels1(t, g, h, a[0], a[1], a[2], a[3])
        },
        ("ID3D11Device", "CheckFeatureSupport") => {
            |t, g, h, a| devquery::check_feature_support(t, g, h, a[0], a[1], a[2])
        }
        ("ID3D11Device", "GetFeatureLevel") => |t, _, h, _| devquery::get_feature_level(t, h),
        ("ID3D11Device", "GetCreationFlags") => |t, _, h, _| devquery::get_creation_flags(t, h),
        ("ID3D11Device", "GetDeviceRemovedReason") => {
            |t, _, h, _| devquery::get_device_removed_reason(t, h)
        }
        ("ID3D11Device", "SetExceptionMode") => |_, _, _, a| Ok(devquery::set_exception_mode(a[0])),
        ("ID3D11Device", "GetExceptionMode") => |_, _, _, _| Ok(devquery::get_exception_mode()),
        ("ID3D11Device2", "GetResourceTiling") => {
            |_, g, _, a| devquery::get_resource_tiling(g, a[1], a[2], a[3], a[4]).map(|()| 0)
        }
        ("ID3D11Device4", "RegisterDeviceRemovedEvent") => {
            |_, g, _, a| devquery::register_device_removed_event(g, a[0], a[1])
        }
        ("ID3D11Device4", "UnregisterDeviceRemoved") => |_, _, _, a| {
            devquery::unregister_device_removed(a[0]);
            Ok(0)
        },
        _ => return None,
    };
    Some(h)
}

/// The handler of method id for guest type G (uncached: tests).
pub fn handler_for<G: Guest>(id: u16) -> Option<Handler<G>> {
    let m = METHODS.get(usize::from(id))?;
    handler::<G>(m.iface, m.name)
}

/// The engine's table, built once.
fn host_table() -> &'static [Option<Handler<Host>>] {
    static T: OnceLock<Vec<Option<Handler<Host>>>> = OnceLock::new();
    T.get_or_init(|| {
        METHODS
            .iter()
            .map(|m| handler::<Host>(m.iface, m.name))
            .collect()
    })
}

/// What a method returns when this is not a live native object (validate fails): E_INVALIDARG,
/// or 0 for void and count methods.
pub fn bad_this(m: &Method) -> u32 {
    match m.ret {
        Ret::Hresult => hr::E_INVALIDARG,
        _ => 0,
    }
}

/// Run method id for a call whose entry esp is esp ([esp] the return address, [esp + 4] this).
pub fn call<G: Guest>(t: &Table, g: &G, id: u16, esp: u32, h: Option<Handler<G>>) -> Res {
    call_via(t, g, id, esp, h, false)
}

/// [call] for a row that came through PRIVATE_CALL under its own id (via_private: an i686 shim
/// forwarding its native half) or through the method's export.
pub fn call_via<G: Guest>(
    t: &Table,
    g: &G,
    id: u16,
    esp: u32,
    h: Option<Handler<G>>,
    via_private: bool,
) -> Res {
    let Some(m) = METHODS.get(usize::from(id)) else {
        return Ok(hr::E_NOTIMPL);
    };
    let words = (u32::from(m.pop) / 4) as usize;
    let mut b = [0u8; 64];
    g.read(esp.wrapping_add(4), &mut b[..4 * words])?;
    let a: Vec<u32> = b[..4 * words]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect();
    let Some((this, p)) = t.resolve(g, a[0]) else {
        return Ok(bad_this(m));
    };
    if p.kind.is_d9() || m.id >= FIRST9 {
        return crate::d9dispatch::call(t, g, m, this, p.kind, &a[1..], via_private);
    }
    match h {
        Some(f) => f(t, g, this, &a[1..]),
        None => Ok(match m.ret {
            Ret::Hresult => hr::E_NOTIMPL,
            _ => 0,
        }),
    }
}

/// The engine's handler of method id (built once).
pub fn host_handler(id: u16) -> Option<Handler<Host>> {
    host_table().get(usize::from(id)).copied().flatten()
}

/// The engine's dispatch (vmm_ndll_call's method path).
pub fn call_host(t: &Table, g: &Host, id: u16, esp: u32) -> Res {
    let h = host_table().get(usize::from(id)).copied().flatten();
    call(t, g, id, esp, h)
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
