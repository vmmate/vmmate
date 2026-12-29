//! COM plumbing shared by the blob and reflection objects: GUIDs, HRESULTs, the IUnknown slots.

/// A GUID as Windows lays it out.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Guid {
    pub data1: u32,
    pub data2: u16,
    pub data3: u16,
    pub data4: [u8; 8],
}

impl Guid {
    #[must_use]
    pub const fn new(data1: u32, data2: u16, data3: u16, data4: [u8; 8]) -> Self {
        Self {
            data1,
            data2,
            data3,
            data4,
        }
    }
}

pub const IID_IUNKNOWN: Guid = Guid::new(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
/// ID3D10Blob (ID3DBlob is the same interface).
pub const IID_ID3D10BLOB: Guid = Guid::new(
    0x8ba5_fb08,
    0x5195,
    0x40e2,
    [0xac, 0x58, 0x0d, 0x98, 0x9c, 0x3a, 0x01, 0x02],
);
/// ID3D11ShaderReflection of the Windows SDK (d3dcompiler_46 and _47).
pub const IID_ID3D11SHADERREFLECTION: Guid = Guid::new(
    0x8d53_6ca1,
    0x0cca,
    0x4956,
    [0xa8, 0x37, 0x78, 0x69, 0x63, 0x75, 0x55, 0x84],
);
/// ID3D11ShaderReflection of the June 2010 DirectX SDK (d3dcompiler_43).
pub const IID_ID3D11SHADERREFLECTION_43: Guid = Guid::new(
    0x0a23_3719,
    0x3960,
    0x4578,
    [0x9d, 0x7c, 0x20, 0x3b, 0x8b, 0x1d, 0x9c, 0xc1],
);
pub const IID_ID3D12SHADERREFLECTION: Guid = Guid::new(
    0x5a58_797d,
    0xa72c,
    0x478d,
    [0x8b, 0xa2, 0xef, 0xc6, 0xb0, 0xef, 0xe8, 0x8e],
);

pub const S_OK: i32 = 0;
pub const S_FALSE: i32 = 1;
pub const E_NOTIMPL: i32 = 0x8000_4001_u32 as i32;
pub const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
pub const E_POINTER: i32 = 0x8000_4003_u32 as i32;
pub const E_FAIL: i32 = 0x8000_4005_u32 as i32;
pub const E_OUTOFMEMORY: i32 = 0x8007_000e_u32 as i32;
pub const E_INVALIDARG: i32 = 0x8007_0057_u32 as i32;
/// D3DERR_INVALIDCALL (d3dx10core.h), what d3dcompiler returns for bad arguments.
pub const D3DERR_INVALIDCALL: i32 = 0x8876_086c_u32 as i32;
/// HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND).
pub const E_FILE_NOT_FOUND: i32 = 0x8007_0002_u32 as i32;
/// HRESULT_FROM_WIN32(ERROR_FILE_EXISTS).
pub const E_FILE_EXISTS: i32 = 0x8007_0050_u32 as i32;

/// `*riid`, or None for a null pointer.
///
/// # Safety
/// `riid` is null or points to a GUID.
pub unsafe fn guid(riid: *const Guid) -> Option<Guid> {
    // SAFETY: by contract; read unaligned (a caller's GUID may sit anywhere).
    (!riid.is_null()).then(|| unsafe { riid.read_unaligned() })
}
