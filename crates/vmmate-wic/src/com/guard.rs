// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! NULL out-pointer guards for the objects windows-rs `#[implement]` builds. Its shims write a
//! method's result through the out-pointer unchecked, so a caller passing NULL (Wine's tests do;
//! Windows and Wine answer E_INVALIDARG) would crash the process. Each object's vtable pointer is
//! switched, right after creation, to a copy of its type's vtable whose result-returning slots
//! first check the out-pointer and then call the original slot.

use core::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::Foundation::{E_INVALIDARG, E_NOINTERFACE};
use windows::Win32::Graphics::Imaging::IWICMetadataBlockReader;
use windows_core::{HRESULT, Interface};

/// One guarded slot: its index, the guard, and the guard's id (where it finds the original).
type Slot = (usize, usize, usize);

/// Originals of guarded slots, by guard id (every object of a type shares its vtable, so one
/// value per slot; written before the patched table is published).
static ORIG: [AtomicUsize; 128] = [const { AtomicUsize::new(0) }; 128];

macro_rules! guards {
    ($( $name:ident = $id:literal ($($a:ident),*); )*) => {
        $(
            unsafe extern "system" fn $name(this: *mut c_void, $($a: usize,)* out: *mut c_void) -> HRESULT {
                if out.is_null() {
                    return E_INVALIDARG;
                }
                // SAFETY: the original slot of this vtable, same signature
                unsafe {
                    let f: unsafe extern "system" fn(*mut c_void, $($a: usize,)* *mut c_void) -> HRESULT =
                        core::mem::transmute(ORIG[$id].load(Ordering::Acquire));
                    f(this, $($a,)* out)
                }
            }
        )*
    };
}

guards! {
    dec_query_capability = 0 (a);
    dec_container = 1 ();
    dec_info = 2 ();
    dec_query_reader = 3 ();
    dec_preview = 4 ();
    dec_thumbnail = 5 ();
    dec_frame_count = 6 ();
    dec_frame = 7 (a);
    frame_format = 8 ();
    frame_query_reader = 9 ();
    frame_thumbnail = 10 ();
    conv_format = 11 ();
    conv_can_convert = 12 (a, b);
    br_container = 13 ();
    br_count = 14 ();
    br_reader = 15 (a);
    br_enum = 16 ();
    frbr_container = 17 ();
    frbr_count = 18 ();
    frbr_reader = 19 (a);
    frbr_enum = 20 ();
    bmpf_format = 21 ();
    bmpf_query_reader = 22 ();
    bmpf_thumbnail = 23 ();
    md_query_capability = 24 (a);
    md_container = 25 ();
    md_info = 26 ();
    md_query_reader = 27 ();
    md_preview = 28 ();
    md_thumbnail = 29 ();
    md_frame_count = 30 ();
    md_frame = 31 (a);
    gd_query_capability = 32 (a);
    gd_container = 33 ();
    gd_info = 34 ();
    gd_query_reader = 35 ();
    gd_preview = 36 ();
    gd_thumbnail = 37 ();
    gd_frame_count = 38 ();
    gd_frame = 39 (a);
    gbr_container = 40 ();
    gbr_count = 41 ();
    gbr_reader = 42 (a);
    gbr_enum = 43 ();
    pal_type = 44 ();
    pal_count = 45 ();
    pal_bw = 46 ();
    pal_gray = 47 ();
    pal_alpha = 48 ();
    mr_format = 56 ();
    mr_info = 57 ();
    mr_count = 58 ();
    mr_enum = 59 ();
    mr_classid = 60 ();
    mr_stream = 61 ();
    mr_options = 62 ();
    mr_vendor = 63 ();
    me_clone = 64 ();
    enc_container = 88 ();
    enc_info = 89 ();
    efr_query_writer = 90 ();
    cf_query = 91 (a);
}

/// Switch the vtable of the interface pointer `p` (an object of one type, `n` slots) to the
/// guarded copy kept in `table` (built on first use from `p`'s own vtable).
///
/// # Safety
/// `p` is a live COM interface pointer whose vtable has `n` slots, not yet shared with any other
/// thread; every object passed with the same `table` has the same original vtable.
unsafe fn patch(p: *mut c_void, n: usize, slots: &[Slot], table: &'static OnceLock<usize>) {
    // SAFETY: the caller's contract
    unsafe {
        let field = p as *mut *const usize;
        let orig = *field;
        let t = *table.get_or_init(|| {
            let mut copy: Vec<usize> = (0..n).map(|i| *orig.add(i)).collect();
            for &(i, g, id) in slots {
                ORIG[id].store(copy[i], Ordering::Release);
                copy[i] = g;
            }
            Box::leak(copy.into_boxed_slice()).as_ptr() as usize
        });
        *field = t as *const usize;
    }
}

static DEC: OnceLock<usize> = OnceLock::new();
static DEC_BR: OnceLock<usize> = OnceLock::new();
static FRAME: OnceLock<usize> = OnceLock::new();
static FRAME_BR: OnceLock<usize> = OnceLock::new();
static BMP_FRAME: OnceLock<usize> = OnceLock::new();
static CONV: OnceLock<usize> = OnceLock::new();
static MDEC: OnceLock<usize> = OnceLock::new();
static GDEC: OnceLock<usize> = OnceLock::new();
static GDEC_BR: OnceLock<usize> = OnceLock::new();
static PAL: OnceLock<usize> = OnceLock::new();
static MREAD: OnceLock<usize> = OnceLock::new();
static MREAD_PS: OnceLock<usize> = OnceLock::new();
static MREAD_SP: OnceLock<usize> = OnceLock::new();
static MENUM: OnceLock<usize> = OnceLock::new();
static ENC: OnceLock<usize> = OnceLock::new();
static ENC_FRAME: OnceLock<usize> = OnceLock::new();
static ENC_FRAME_BW: OnceLock<usize> = OnceLock::new();
static CF: OnceLock<usize> = OnceLock::new();

/// A new class factory of one type (factory.rs WrapClass), its QueryInterface guarded: a null
/// out-pointer gets E_INVALIDARG, as from Wine's class factory (clsfactory.c), not windows-rs' E_POINTER.
pub fn class_factory(
    cf: windows::Win32::System::Com::IClassFactory,
) -> windows::Win32::System::Com::IClassFactory {
    // SAFETY: a fresh object of that type; IClassFactory has 5 slots (unknwn.idl)
    unsafe {
        patch(
            cf.as_raw(),
            5,
            &[(0, cf_query as *const () as usize, 91)],
            &CF,
        )
    };
    cf
}

/// A new encoder object (com/encoder.rs), guarded.
pub fn encoder(
    e: windows::Win32::Graphics::Imaging::IWICBitmapEncoder,
) -> windows::Win32::Graphics::Imaging::IWICBitmapEncoder {
    // SAFETY: a fresh object of our encoder type; vtable size from wincodec.idl
    unsafe {
        patch(
            e.as_raw(),
            13,
            &[
                (4, enc_container as *const () as usize, 88),
                (5, enc_info as *const () as usize, 89),
            ],
            &ENC,
        )
    };
    e
}

/// QueryInterface of our PNG, JPEG and TIFF frame encoders, on both their interfaces: Wine's
/// frame (and Windows', which documents IWICMetadataBlockWriter only) answers E_NOINTERFACE for
/// IWICMetadataBlockReader, the parent windows-rs answers for as well.
///
/// # Safety
/// QueryInterface's contract; `id` holds the original slot of `this`'s vtable.
unsafe fn no_block_reader(
    id: usize,
    this: *mut c_void,
    iid: *const windows_core::GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: QueryInterface's contract; the original slot has this signature
    unsafe {
        if !iid.is_null() && *iid == IWICMetadataBlockReader::IID {
            *out = core::ptr::null_mut();
            return E_NOINTERFACE;
        }
        let f: unsafe extern "system" fn(
            *mut c_void,
            *const windows_core::GUID,
            *mut *mut c_void,
        ) -> HRESULT = core::mem::transmute(ORIG[id].load(Ordering::Acquire));
        f(this, iid, out)
    }
}

unsafe extern "system" fn efr_qi(
    this: *mut c_void,
    iid: *const windows_core::GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the frame interface's original QueryInterface is ORIG[91]
    unsafe { no_block_reader(91, this, iid, out) }
}

unsafe extern "system" fn efr_bw_qi(
    this: *mut c_void,
    iid: *const windows_core::GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    // SAFETY: the block writer interface's original QueryInterface is ORIG[92]
    unsafe { no_block_reader(92, this, iid, out) }
}

/// A new PNG, JPEG or TIFF frame encoder (com/encoder.rs FrameEncode, with its block writer),
/// guarded.
pub fn encoder_frame(
    f: windows::Win32::Graphics::Imaging::IWICBitmapFrameEncode,
) -> windows::Win32::Graphics::Imaging::IWICBitmapFrameEncode {
    use windows::Win32::Graphics::Imaging::IWICMetadataBlockWriter;
    let bw = f.cast::<IWICMetadataBlockWriter>();
    // SAFETY: a fresh object of that type; vtable sizes from wincodec.idl and wincodecsdk.idl
    unsafe {
        patch(
            f.as_raw(),
            14,
            &[
                (0, efr_qi as *const () as usize, 91),
                (13, efr_query_writer as *const () as usize, 90),
            ],
            &ENC_FRAME,
        );
        if let Ok(b) = bw {
            patch(
                b.as_raw(),
                12,
                &[(0, efr_bw_qi as *const () as usize, 92)],
                &ENC_FRAME_BW,
            );
        }
    }
    f
}

/// A new metadata reader object (com/metadata.rs: IWICMetadataReader, IWICPersistStream,
/// IWICStreamProvider), guarded.
pub fn metadata_reader(
    r: windows::Win32::Graphics::Imaging::IWICMetadataReader,
) -> windows::Win32::Graphics::Imaging::IWICMetadataReader {
    use windows::Win32::Graphics::Imaging::{IWICPersistStream, IWICStreamProvider};
    // SAFETY: a fresh object of our reader type; vtable sizes from wincodec.idl/wincodecsdk.idl
    unsafe {
        patch(
            r.as_raw(),
            9,
            &[
                (3, mr_format as *const () as usize, 56),
                (4, mr_info as *const () as usize, 57),
                (5, mr_count as *const () as usize, 58),
                (8, mr_enum as *const () as usize, 59),
            ],
            &MREAD,
        );
        if let Ok(p) = r.cast::<IWICPersistStream>() {
            patch(
                p.as_raw(),
                10,
                &[(3, mr_classid as *const () as usize, 60)],
                &MREAD_PS,
            );
        }
        if let Ok(s) = r.cast::<IWICStreamProvider>() {
            let slots = [
                (3, mr_stream as *const () as usize, 61),
                (4, mr_options as *const () as usize, 62),
                (5, mr_vendor as *const () as usize, 63),
            ];
            patch(s.as_raw(), 7, &slots, &MREAD_SP);
        }
    }
    r
}

/// A new metadata item enumerator (com/metadata.rs), guarded.
pub fn metadata_enum(
    e: windows::Win32::Graphics::Imaging::IWICEnumMetadataItem,
) -> windows::Win32::Graphics::Imaging::IWICEnumMetadataItem {
    // SAFETY: a fresh object of our enumerator type
    unsafe {
        patch(
            e.as_raw(),
            7,
            &[(6, me_clone as *const () as usize, 64)],
            &MENUM,
        )
    };
    e
}

/// A new palette object (com/palette.rs), guarded.
pub fn palette(
    p: windows::Win32::Graphics::Imaging::IWICPalette,
) -> windows::Win32::Graphics::Imaging::IWICPalette {
    // SAFETY: a fresh object of our palette type; vtable size from wincodec.idl
    unsafe {
        patch(
            p.as_raw(),
            13,
            &[
                (7, pal_type as *const () as usize, 44),
                (8, pal_count as *const () as usize, 45),
                (10, pal_bw as *const () as usize, 46),
                (11, pal_gray as *const () as usize, 47),
                (12, pal_alpha as *const () as usize, 48),
            ],
            &PAL,
        );
    }
    p
}

/// A new lane-b11 ICO decoder object (com/multi.rs Decoder), guarded.
pub fn multi_decoder(
    d: windows::Win32::Graphics::Imaging::IWICBitmapDecoder,
) -> windows::Win32::Graphics::Imaging::IWICBitmapDecoder {
    // SAFETY: a fresh object of that type; vtable size from wincodec.idl
    unsafe {
        patch(
            d.as_raw(),
            14,
            &[
                (3, md_query_capability as *const () as usize, 24),
                (5, md_container as *const () as usize, 25),
                (6, md_info as *const () as usize, 26),
                (8, md_query_reader as *const () as usize, 27),
                (9, md_preview as *const () as usize, 28),
                (11, md_thumbnail as *const () as usize, 29),
                (12, md_frame_count as *const () as usize, 30),
                (13, md_frame as *const () as usize, 31),
            ],
            &MDEC,
        );
    }
    d
}

/// A new lane-b11 GIF decoder object (com/multi.rs GifDecoder, with a block reader), guarded.
pub fn gif_decoder(
    d: windows::Win32::Graphics::Imaging::IWICBitmapDecoder,
) -> windows::Win32::Graphics::Imaging::IWICBitmapDecoder {
    // SAFETY: a fresh object of that type; vtable sizes from wincodec.idl
    unsafe {
        patch(
            d.as_raw(),
            14,
            &[
                (3, gd_query_capability as *const () as usize, 32),
                (5, gd_container as *const () as usize, 33),
                (6, gd_info as *const () as usize, 34),
                (8, gd_query_reader as *const () as usize, 35),
                (9, gd_preview as *const () as usize, 36),
                (11, gd_thumbnail as *const () as usize, 37),
                (12, gd_frame_count as *const () as usize, 38),
                (13, gd_frame as *const () as usize, 39),
            ],
            &GDEC,
        );
        if let Ok(b) = d.cast::<IWICMetadataBlockReader>() {
            let slots = [
                (3, gbr_container as *const () as usize, 40),
                (4, gbr_count as *const () as usize, 41),
                (5, gbr_reader as *const () as usize, 42),
                (6, gbr_enum as *const () as usize, 43),
            ];
            patch(b.as_raw(), 7, &slots, &GDEC_BR);
        }
    }
    d
}

/// A new decoder object (IWICBitmapDecoder + IWICMetadataBlockReader), guarded.
pub fn decoder(
    d: windows::Win32::Graphics::Imaging::IWICBitmapDecoder,
) -> windows::Win32::Graphics::Imaging::IWICBitmapDecoder {
    // SAFETY: a fresh object of our decoder type; vtable sizes from wincodec.idl
    unsafe {
        patch(
            d.as_raw(),
            14,
            &[
                (3, dec_query_capability as *const () as usize, 0),
                (5, dec_container as *const () as usize, 1),
                (6, dec_info as *const () as usize, 2),
                (8, dec_query_reader as *const () as usize, 3),
                (9, dec_preview as *const () as usize, 4),
                (11, dec_thumbnail as *const () as usize, 5),
                (12, dec_frame_count as *const () as usize, 6),
                (13, dec_frame as *const () as usize, 7),
            ],
            &DEC,
        );
        // (no block reader on our decoders today; guarded if one is added)
        if let Ok(b) = d.cast::<IWICMetadataBlockReader>() {
            let slots = [
                (3, br_container as *const () as usize, 13),
                (4, br_count as *const () as usize, 14),
                (5, br_reader as *const () as usize, 15),
                (6, br_enum as *const () as usize, 16),
            ];
            patch(b.as_raw(), 7, &slots, &DEC_BR);
        }
    }
    d
}

/// A new frame object (IWICBitmapFrameDecode + IWICMetadataBlockReader), guarded.
pub fn frame(
    f: windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode,
) -> windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode {
    // SAFETY: a fresh object of our frame type
    unsafe {
        patch(
            f.as_raw(),
            11,
            &[
                (4, frame_format as *const () as usize, 8),
                (8, frame_query_reader as *const () as usize, 9),
                (10, frame_thumbnail as *const () as usize, 10),
            ],
            &FRAME,
        );
        if let Ok(b) = f.cast::<IWICMetadataBlockReader>() {
            let slots = [
                (3, frbr_container as *const () as usize, 17),
                (4, frbr_count as *const () as usize, 18),
                (5, frbr_reader as *const () as usize, 19),
                (6, frbr_enum as *const () as usize, 20),
            ];
            patch(b.as_raw(), 7, &slots, &FRAME_BR);
        }
    }
    f
}

/// A new BMP or HEIF frame object (IWICBitmapFrameDecode only), guarded (its own type: its own
/// originals).
pub fn plain_frame(
    f: windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode,
) -> windows::Win32::Graphics::Imaging::IWICBitmapFrameDecode {
    // SAFETY: a fresh object of our plain frame type
    unsafe {
        patch(
            f.as_raw(),
            11,
            &[
                (4, bmpf_format as *const () as usize, 21),
                (8, bmpf_query_reader as *const () as usize, 22),
                (10, bmpf_thumbnail as *const () as usize, 23),
            ],
            &BMP_FRAME,
        );
    }
    f
}

/// A new converter object, guarded.
pub fn converter(
    c: windows::Win32::Graphics::Imaging::IWICFormatConverter,
) -> windows::Win32::Graphics::Imaging::IWICFormatConverter {
    // SAFETY: a fresh object of our converter type
    unsafe {
        patch(
            c.as_raw(),
            10,
            &[
                (4, conv_format as *const () as usize, 11),
                (9, conv_can_convert as *const () as usize, 12),
            ],
            &CONV,
        )
    };
    c
}
