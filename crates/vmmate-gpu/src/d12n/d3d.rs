//! D3D12 API constants that Cmd12 records carry as plain numbers ([`vmmate_gpucmd::cmd12`] names
//! only its own record and limit values).

/// `D3D12_RESOURCE_STATES`.
pub(crate) mod state {
    pub(crate) const COMMON: u32 = 0;
    pub(crate) const VERTEX_AND_CONSTANT_BUFFER: u32 = 0x1;
    pub(crate) const INDEX_BUFFER: u32 = 0x2;
    pub(crate) const RENDER_TARGET: u32 = 0x4;
    pub(crate) const UNORDERED_ACCESS: u32 = 0x8;
    pub(crate) const DEPTH_WRITE: u32 = 0x10;
    pub(crate) const DEPTH_READ: u32 = 0x20;
    pub(crate) const NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;
    pub(crate) const PIXEL_SHADER_RESOURCE: u32 = 0x80;
    pub(crate) const STREAM_OUT: u32 = 0x100;
    pub(crate) const INDIRECT_ARGUMENT: u32 = 0x200;
    pub(crate) const COPY_DEST: u32 = 0x400;
    pub(crate) const COPY_SOURCE: u32 = 0x800;
    pub(crate) const RESOLVE_DEST: u32 = 0x1000;
    pub(crate) const RESOLVE_SOURCE: u32 = 0x2000;
    pub(crate) const SHADING_RATE_SOURCE: u32 = 0x100_0000;
}

/// `D3D12_CLEAR_FLAGS`.
pub(crate) mod clear_flags {
    pub(crate) const DEPTH: u32 = 0x1;
    pub(crate) const STENCIL: u32 = 0x2;
}

/// `D3D12_RENDER_PASS_FLAGS`.
pub(crate) mod pass_flags {
    pub(crate) const SUSPENDING: u32 = 0x2;
    pub(crate) const RESUMING: u32 = 0x4;
}

/// `D3D12_RESOURCE_BARRIER_FLAGS`.
pub(crate) mod barrier_flags {
    pub(crate) const BEGIN_ONLY: u32 = 0x1;
    pub(crate) const END_ONLY: u32 = 0x2;
}

/// `D3D12_INDIRECT_ARGUMENT_TYPE` values the native path unrolls.
pub(crate) mod indirect_arg {
    pub(crate) const DRAW: u32 = 0;
    pub(crate) const DRAW_INDEXED: u32 = 1;
    pub(crate) const DISPATCH: u32 = 2;
    pub(crate) const DISPATCH_MESH: u32 = 10;
}

/// `D3D12_QUERY_TYPE`s the native path runs (the occlusion kinds and
/// [`vmmate_gpucmd::cmd12::QUERY_TIMESTAMP`]); the others go to the replay.
pub(crate) mod query_kind {
    pub(crate) const OCCLUSION: u32 = 0;
    pub(crate) const BINARY_OCCLUSION: u32 = 1;
    pub(crate) const TIMESTAMP: u32 = vmmate_gpucmd::cmd12::QUERY_TIMESTAMP;
}
