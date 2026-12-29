//! Clears a Direct3D unordered access view of a buffer with Metal.
//!
//! [`Pattern::new`] turns the view's format and the clear value into the bytes of one element.
//! [`plan_clear`] then picks the cheapest way to repeat them over the view: Metal's blit fill, which
//! repeats a single byte over a range aligned to 4, or else the compute shader in `clear.metal`. On
//! macOS, [`metal::ClearPipeline`] encodes the plan.
//!
//! Sources:
//! - Metal's fill and buffer binding rules:
//!   <https://developer.apple.com/documentation/metal/mtlblitcommandencoder/fill(buffer:range:value:)>,
//!   <https://developer.apple.com/documentation/metal/mtlcomputecommandencoder/setbuffer(_:offset:index:)>
//! - What a clear writes, D3D12:
//!   <https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12graphicscommandlist-clearunorderedaccessviewuint>,
//!   <https://learn.microsoft.com/en-us/windows/win32/api/d3d12/nf-d3d12-id3d12graphicscommandlist-clearunorderedaccessviewfloat>
//! - The same, D3D11:
//!   <https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-clearunorderedaccessviewuint>,
//!   <https://learn.microsoft.com/en-us/windows/win32/api/d3d11/nf-d3d11-id3d11devicecontext-clearunorderedaccessviewfloat>
//! - Format conversion:
//!   <https://learn.microsoft.com/en-us/windows/win32/direct3d10/d3d10-graphics-programming-guide-resources-data-conversion>
//! - vkd3d-proton's tests/d3d12_clear.c (LGPL-2.1-or-later), test inputs and results only:
//!   <https://github.com/HansKristian-Work/vkd3d-proton/blob/master/tests/d3d12_clear.c>
//! - Format numbers: mingw-w64's dxgiformat.h, <https://www.mingw-w64.org>

mod format;
#[cfg(target_os = "macos")]
pub mod metal;

pub use format::{ClearError, ClearValue, Pattern, ViewFormat};

/// The part of a buffer that a clear covers, in bytes from the start of the Metal buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BufferView {
    pub format: ViewFormat,
    pub offset: u64,
    pub len: u64,
}

/// How to write a clear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClearPlan {
    /// The view is empty.
    Nothing,
    /// `fillBuffer:range:value:`: `offset` and `len` are multiples of 4 and `len` is not 0.
    Fill { offset: u64, len: u64, byte: u8 },
    /// The compute shader, as the [`Dispatch`]es of [`ClearPlan::dispatches`].
    Compute {
        offset: u64,
        len: u64,
        pattern: Pattern,
    },
}

/// Plans a clear of `view` in a buffer of `buffer_len` bytes. An error means that nothing may be
/// written.
pub fn plan_clear(
    view: BufferView,
    buffer_len: u64,
    value: ClearValue,
) -> Result<ClearPlan, ClearError> {
    let pattern = Pattern::new(view.format, value)?;
    let BufferView { offset, len, .. } = view;
    if offset.checked_add(len).is_none_or(|end| end > buffer_len) {
        return Err(ClearError::OutOfBounds);
    }
    if !len.is_multiple_of(pattern.bytes().len() as u64) {
        return Err(ClearError::PartialElement);
    }
    Ok(match pattern.single_byte() {
        _ if len == 0 => ClearPlan::Nothing,
        Some(byte) if offset.is_multiple_of(4) && len.is_multiple_of(4) => {
            ClearPlan::Fill { offset, len, byte }
        }
        _ => ClearPlan::Compute {
            offset,
            len,
            pattern,
        },
    })
}

/// The shader's `ClearParams`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClearParams {
    /// 48 bytes: a whole number of elements for every element size.
    pub pattern: [[u32; 4]; 3],
    /// The first byte to write, from the binding offset.
    pub lo: u32,
    /// The end of the bytes to write, from the binding offset.
    pub hi: u32,
    pub unused: [u32; 2],
}

/// One run of the shader.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dispatch {
    /// Where the buffer is bound: a multiple of 16.
    pub bind_offset: u64,
    /// Threads, one per 16 bytes.
    pub threads: u64,
    pub params: ClearParams,
}

/// The shader counts bytes in 32 bits, so a larger clear takes several dispatches.
const MAX_DISPATCH: u64 = 1 << 30;

impl ClearPlan {
    /// The number of bytes the clear writes, for the statistics.
    pub fn cleared_bytes(&self) -> u64 {
        match *self {
            ClearPlan::Nothing => 0,
            ClearPlan::Fill { len, .. } | ClearPlan::Compute { len, .. } => len,
        }
    }

    /// The dispatches of a `Compute` plan; none for the other plans.
    pub fn dispatches(&self) -> impl Iterator<Item = Dispatch> + use<> {
        let (offset, len, pattern) = match *self {
            ClearPlan::Compute {
                offset,
                len,
                pattern,
            } => (offset, len, pattern),
            _ => (0, 0, Pattern::ZERO),
        };
        let end = offset + len;
        let first = if len == 0 { end } else { offset & !15 };
        (first..end)
            .step_by(MAX_DISPATCH as usize)
            .map(move |base| {
                let stop = end.min(base + MAX_DISPATCH);
                let bytes = pattern.bytes();
                let size = bytes.len() as u64;
                // `offset` is at most 15 above `base`, so 16 elements more keep this from going below 0
                let phase = base + 16 * size - offset;
                let byte = |k: usize| bytes[((phase + k as u64) % size) as usize];
                let word =
                    |k: usize| u32::from_le_bytes([byte(k), byte(k + 1), byte(k + 2), byte(k + 3)]);
                Dispatch {
                    bind_offset: base,
                    threads: (stop - base).div_ceil(16),
                    params: ClearParams {
                        pattern: std::array::from_fn(|q| {
                            std::array::from_fn(|w| word(16 * q + 4 * w))
                        }),
                        lo: offset.saturating_sub(base) as u32,
                        hi: (stop - base) as u32,
                        unused: [0; 2],
                    },
                }
            })
    }
}
