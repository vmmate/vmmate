// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The WIC pixel formats this module produces or converts, their GUIDs and sizes.

/// A GUID as WIC passes it (same layout as Windows' GUID).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

/// `{6fddc324-4e03-4bfe-b185-3d77768dc9xx}`: every WIC pixel format GUID but the last byte.
const fn pf(last: u8) -> Guid {
    Guid {
        d1: 0x6fdd_c324,
        d2: 0x4e03,
        d3: 0x4bfe,
        d4: [0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, last],
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fmt {
    Indexed1,
    Indexed2,
    Indexed4,
    Indexed8,
    BlackWhite,
    Gray2,
    Gray4,
    Gray8,
    Gray16,
    Bgr555,
    Bgr565,
    Bgr24,
    Rgb24,
    Bgr32,
    Bgra32,
    Pbgra32,
    Rgba32,
    Prgba32,
    Rgb48,
    Rgba64,
}

pub const ALL: [Fmt; 20] = [
    Fmt::Indexed1,
    Fmt::Indexed2,
    Fmt::Indexed4,
    Fmt::Indexed8,
    Fmt::BlackWhite,
    Fmt::Gray2,
    Fmt::Gray4,
    Fmt::Gray8,
    Fmt::Gray16,
    Fmt::Bgr555,
    Fmt::Bgr565,
    Fmt::Bgr24,
    Fmt::Rgb24,
    Fmt::Bgr32,
    Fmt::Bgra32,
    Fmt::Pbgra32,
    Fmt::Rgba32,
    Fmt::Prgba32,
    Fmt::Rgb48,
    Fmt::Rgba64,
];

impl Fmt {
    #[must_use]
    pub const fn guid(self) -> Guid {
        match self {
            Fmt::Indexed1 => pf(0x01),
            Fmt::Indexed2 => pf(0x02),
            Fmt::Indexed4 => pf(0x03),
            Fmt::Indexed8 => pf(0x04),
            Fmt::BlackWhite => pf(0x05),
            Fmt::Gray2 => pf(0x06),
            Fmt::Gray4 => pf(0x07),
            Fmt::Gray8 => pf(0x08),
            Fmt::Bgr555 => pf(0x09),
            Fmt::Bgr565 => pf(0x0a),
            Fmt::Gray16 => pf(0x0b),
            Fmt::Bgr24 => pf(0x0c),
            Fmt::Rgb24 => pf(0x0d),
            Fmt::Bgr32 => pf(0x0e),
            Fmt::Bgra32 => pf(0x0f),
            Fmt::Pbgra32 => pf(0x10),
            Fmt::Rgb48 => pf(0x15),
            Fmt::Rgba64 => pf(0x16),
            // 32bppRGBA {f5c7ad2d-6a8d-43dd-a7a8-a29935261ae9}, 32bppPRGBA {3cc4a650-a527-4d37-a916-3142c7ebedba}
            Fmt::Rgba32 => Guid {
                d1: 0xf5c7_ad2d,
                d2: 0x6a8d,
                d3: 0x43dd,
                d4: [0xa7, 0xa8, 0xa2, 0x99, 0x35, 0x26, 0x1a, 0xe9],
            },
            Fmt::Prgba32 => Guid {
                d1: 0x3cc4_a650,
                d2: 0xa527,
                d3: 0x4d37,
                d4: [0xa9, 0x16, 0x31, 0x42, 0xc7, 0xeb, 0xed, 0xba],
            },
        }
    }

    #[must_use]
    pub fn from_guid(g: &Guid) -> Option<Fmt> {
        ALL.iter().copied().find(|f| f.guid() == *g)
    }

    #[must_use]
    pub const fn bpp(self) -> u32 {
        match self {
            Fmt::Indexed1 | Fmt::BlackWhite => 1,
            Fmt::Indexed2 | Fmt::Gray2 => 2,
            Fmt::Indexed4 | Fmt::Gray4 => 4,
            Fmt::Indexed8 | Fmt::Gray8 => 8,
            Fmt::Gray16 | Fmt::Bgr555 | Fmt::Bgr565 => 16,
            Fmt::Bgr24 | Fmt::Rgb24 => 24,
            Fmt::Bgr32 | Fmt::Bgra32 | Fmt::Pbgra32 | Fmt::Rgba32 | Fmt::Prgba32 => 32,
            Fmt::Rgb48 => 48,
            Fmt::Rgba64 => 64,
        }
    }

    #[must_use]
    pub const fn indexed(self) -> bool {
        matches!(
            self,
            Fmt::Indexed1 | Fmt::Indexed2 | Fmt::Indexed4 | Fmt::Indexed8
        )
    }
}

/// Bytes of one row of `w` pixels at `bpp` bits, rounded up to a byte (WIC's minimal stride).
#[must_use]
pub fn row_bytes(w: u32, bpp: u32) -> Option<usize> {
    (w as u64)
        .checked_mul(bpp as u64)
        .map(|b| b.div_ceil(8))
        .and_then(|b| usize::try_from(b).ok())
}

/// Largest decoded frame (and file) we allocate, bytes: above it the decoder declines and Wine's
/// copy decides. 256 MiB in 32-bit processes (a PNG bomb's inflate output plus its frame must
/// still fit their 2-4 GiB of address space), 1 GiB otherwise.
pub const MAX_FRAME_BYTES: usize = if cfg!(target_pointer_width = "32") {
    1 << 28
} else {
    1 << 30
};

/// Container format GUIDs (GUID_ContainerFormat*).
pub mod container {
    use super::Guid;
    pub const PNG: Guid = Guid {
        d1: 0x1b7c_faf4,
        d2: 0x713f,
        d3: 0x473c,
        d4: [0xbb, 0xcd, 0x61, 0x37, 0x42, 0x5f, 0xae, 0xaf],
    };
    pub const JPEG: Guid = Guid {
        d1: 0x19e4_a5aa,
        d2: 0x5662,
        d3: 0x4fc5,
        d4: [0xa0, 0xc0, 0x17, 0x58, 0x02, 0x8e, 0x10, 0x57],
    };
    pub const BMP: Guid = Guid {
        d1: 0x0af1_d87e,
        d2: 0xfcfe,
        d3: 0x4188,
        d4: [0xbd, 0xeb, 0xa7, 0x90, 0x64, 0x71, 0xcb, 0xe3],
    };
    pub const GIF: Guid = Guid {
        d1: 0x1f8a_5601,
        d2: 0x7d4d,
        d3: 0x4cbd,
        d4: [0x9c, 0x82, 0x1b, 0xc8, 0xd4, 0xee, 0xb9, 0xa5],
    };
    pub const ICO: Guid = Guid {
        d1: 0xa3a8_60c4,
        d2: 0x338f,
        d3: 0x4c17,
        d4: [0x91, 0x9a, 0xfb, 0xa4, 0xb5, 0x62, 0x8f, 0x21],
    };
    pub const TIFF: Guid = Guid {
        d1: 0x163b_cc30,
        d2: 0xe2e9,
        d3: 0x4f0b,
        d4: [0x96, 0x1d, 0xa3, 0xe9, 0xfd, 0xb7, 0x88, 0xa3],
    };
    /// GUID_ContainerFormatHeif (Windows' HEIF extension)
    pub const HEIF: Guid = Guid {
        d1: 0xe1e6_2521,
        d2: 0x6787,
        d3: 0x405b,
        d4: [0xa3, 0x39, 0x50, 0x07, 0x15, 0xb5, 0x76, 0x3f],
    };
}

/// Decoder class ids (CLSID_Wic*Decoder), the ones apps create directly.
pub mod clsid {
    use super::Guid;
    pub const PNG_DECODER: Guid = Guid {
        d1: 0x389e_a17b,
        d2: 0x5078,
        d3: 0x4cde,
        d4: [0xb6, 0xef, 0x25, 0xc1, 0x51, 0x75, 0xc7, 0x51],
    };
    pub const JPEG_DECODER: Guid = Guid {
        d1: 0x9456_a480,
        d2: 0xe88b,
        d3: 0x43ea,
        d4: [0x9e, 0x73, 0x0b, 0x2d, 0x9b, 0x71, 0xb1, 0xca],
    };
    pub const BMP_DECODER: Guid = Guid {
        d1: 0x6b46_2062,
        d2: 0x7cbf,
        d3: 0x400d,
        d4: [0x9f, 0xdb, 0x81, 0x3d, 0xd1, 0x0f, 0x27, 0x78],
    };
    pub const GIF_DECODER: Guid = Guid {
        d1: 0x381d_da3c,
        d2: 0x9ce9,
        d3: 0x4834,
        d4: [0xa2, 0x3e, 0x1f, 0x98, 0xf8, 0xfc, 0x52, 0xbe],
    };
    pub const ICO_DECODER: Guid = Guid {
        d1: 0xc61b_fcdf,
        d2: 0x2e0f,
        d3: 0x4aad,
        d4: [0xa8, 0xd7, 0xe0, 0x6b, 0xaf, 0xeb, 0xcd, 0xfe],
    };
    pub const TIFF_DECODER: Guid = Guid {
        d1: 0xb54e_85d9,
        d2: 0xfe23,
        d3: 0x499f,
        d4: [0x8b, 0x88, 0x6a, 0xce, 0xa7, 0x13, 0x75, 0x2b],
    };
    pub const PNG_ENCODER: Guid = Guid {
        d1: 0x2794_9969,
        d2: 0x876a,
        d3: 0x41d7,
        d4: [0x94, 0x47, 0x56, 0x8f, 0x6a, 0x35, 0xa4, 0xdc],
    };
    pub const BMP_ENCODER: Guid = Guid {
        d1: 0x69be_8bb4,
        d2: 0xd66d,
        d3: 0x47c8,
        d4: [0x86, 0x5a, 0xed, 0x15, 0x89, 0x43, 0x37, 0x82],
    };
    pub const JPEG_ENCODER: Guid = Guid {
        d1: 0x1a34_f5c1,
        d2: 0x4a5a,
        d3: 0x46dc,
        d4: [0xb6, 0x44, 0x1f, 0x45, 0x67, 0xe7, 0xa6, 0x76],
    };
    pub const TIFF_ENCODER: Guid = Guid {
        d1: 0x0131_be10,
        d2: 0x2001,
        d3: 0x4c5f,
        d4: [0xa9, 0xb0, 0xcc, 0x88, 0xfa, 0xb6, 0x4c, 0xe8],
    };
    /// CLSID_WICHeifDecoder (Windows' HEIF extension)
    pub const HEIF_DECODER: Guid = Guid {
        d1: 0xe9a4_a80a,
        d2: 0x44fe,
        d3: 0x4de4,
        d4: [0x89, 0x71, 0x71, 0x50, 0xb1, 0x0a, 0x51, 0x99],
    };
    pub const IMAGING_FACTORY: Guid = Guid {
        d1: 0xcaca_f262,
        d2: 0x9370,
        d3: 0x4615,
        d4: [0xa1, 0x3b, 0x9f, 0x55, 0x39, 0xda, 0x4c, 0x0a],
    };
    pub const IMAGING_FACTORY2: Guid = Guid {
        d1: 0x317d_06e8,
        d2: 0x5f24,
        d3: 0x433d,
        d4: [0xbd, 0xf7, 0x79, 0xce, 0x68, 0xd8, 0xab, 0xc2],
    };
    /// Metadata reader classes (VMMATE_WIC2=1: com/metadata.rs)
    pub const IFD_READER: Guid = Guid {
        d1: 0x8f91_4656,
        d2: 0x9d0a,
        d3: 0x4eb2,
        d4: [0x90, 0x19, 0x0b, 0xf9, 0x6d, 0x8a, 0x9e, 0xe6],
    };
    pub const EXIF_READER: Guid = Guid {
        d1: 0xd940_3860,
        d2: 0x297f,
        d3: 0x4a49,
        d4: [0xbf, 0x9b, 0x77, 0x89, 0x81, 0x50, 0xa4, 0x42],
    };
    pub const GPS_READER: Guid = Guid {
        d1: 0x3697_790b,
        d2: 0x223b,
        d3: 0x484e,
        d4: [0x99, 0x25, 0xc4, 0x86, 0x92, 0x18, 0xf1, 0x7a],
    };
    pub const APP1_READER: Guid = Guid {
        d1: 0xdde3_3513,
        d2: 0x774e,
        d3: 0x4bcd,
        d4: [0xae, 0x79, 0x02, 0xf4, 0xad, 0xfe, 0x62, 0xfc],
    };
    pub const XMP_READER: Guid = Guid {
        d1: 0x72b6_24df,
        d2: 0xae11,
        d3: 0x4948,
        d4: [0xa6, 0x5c, 0x35, 0x1e, 0xb0, 0x82, 0x94, 0x19],
    };
}
