// `--wic-info`: WIC component info Paint.NET 5's image load path needs: IWICPixelFormatInfo::
// GetColorContext for the formats it decodes to (Wine's windowscodecs returned E_NOTIMPL, so
// Paint.NET's ImagingFactoryExtensions.TryCreateDefaultColorContext failed every PNG/JPEG open:
// "There was an error while opening the file"). Expected: an EXIF colour context, sRGB (1).
// One line `wicinfo: {...}` on stdout; exit 0 all match, 1 a wrong answer, 2 E_NOTIMPL, 3 setup.

use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows_core::Interface;

pub fn run() -> i32 {
    // SAFETY: COM initialisation of this thread.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // SAFETY: plain COM creation.
    let f: IWICImagingFactory =
        match unsafe { CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) } {
            Ok(f) => f,
            Err(e) => {
                println!("wicinfo: {{\"error\": \"factory {e}\"}}");
                return 3;
            }
        };
    let formats = [
        ("bgra32", GUID_WICPixelFormat32bppBGRA),
        ("pbgra32", GUID_WICPixelFormat32bppPBGRA),
        ("rgb24", GUID_WICPixelFormat24bppRGB),
        ("gray8", GUID_WICPixelFormat8bppGray),
        ("rgba64", GUID_WICPixelFormat64bppRGBA),
    ];
    let (mut wrong, mut missing) = (false, false);
    let mut parts = Vec::new();
    for (name, guid) in formats {
        // SAFETY: COM calls on objects made here; out-params are locals.
        let r = unsafe {
            (|| -> windows_core::Result<(WICColorContextType, u32)> {
                let info = f.CreateComponentInfo(&guid)?;
                let pf: IWICPixelFormatInfo = info.cast()?;
                let ctx = pf.GetColorContext()?;
                let ty = ctx.GetType()?;
                let space = if ty == WICColorContextExifColorSpace {
                    ctx.GetExifColorSpace()?
                } else {
                    0
                };
                Ok((ty, space))
            })()
        };
        match r {
            Ok((ty, space)) => {
                let ok = ty == WICColorContextExifColorSpace && space == 1;
                wrong |= !ok;
                parts.push(format!(
                    "\"{name}\": \"{} type {} exif {space}\"",
                    if ok { "ok" } else { "MISMATCH" },
                    ty.0
                ));
            }
            Err(e) => {
                if e.code() == E_NOTIMPL {
                    missing = true;
                } else {
                    wrong = true;
                }
                parts.push(format!("\"{name}\": \"error {:#010x}\"", e.code().0 as u32));
            }
        }
    }
    let code = if wrong {
        1
    } else if missing {
        2
    } else {
        0
    };
    println!("wicinfo: {{{}, \"code\": {code}}}", parts.join(", "));
    code
}
