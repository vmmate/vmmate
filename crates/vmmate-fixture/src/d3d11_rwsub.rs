//! `--d3d11-rwsub <out.txt>`: end-to-end ID3D11Device3::WriteToSubresource and
//! ReadFromSubresource probe (run for both i686 on the native provider route and x86_64 on the
//! COM route by `scripts/d3d-native-fs-test.py`).
//!
//! Creates the device through a DXGI factory adapter with `D3D_DRIVER_TYPE_UNKNOWN`, exercises
//! WriteToSubresource (boxed) and ReadFromSubresource (with and without a box, mip 0 and mip 1)
//! plus an independent GPU readback via `CopyResource` to a STAGING texture and `Map`, on:
//!   1. a DEFAULT 2D texture with SRV bind and CPU READ|WRITE access (`rw_*` checks), and
//!   2. a plain DEFAULT 2D texture with SRV bind and no CPU access (`plain_*` checks).
//!
//! Writes one `CHECK <name> PASS|FAIL <detail>` line per check (printing FNV-1a 64-bit hashes of
//! every readback so i386 and x86_64 outputs can be compared textually) and a final
//! `SUMMARY pass=<p> fail=<f>`.

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::core::*;

struct Report {
    lines: Vec<String>,
    pass: u32,
    fail: u32,
}

impl Report {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            pass: 0,
            fail: 0,
        }
    }

    fn record(&mut self, name: &str, ok: bool, detail: String) {
        if ok {
            self.pass += 1;
            self.lines.push(format!("CHECK {name} PASS {detail}"));
        } else {
            self.fail += 1;
            self.lines.push(format!("CHECK {name} FAIL {detail}"));
        }
    }

    fn write(&self, path: &str) {
        if let Some(parent) = std::path::Path::new(path).parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let mut text = self.lines.join("\n");
        text.push_str(&format!(
            "\nSUMMARY pass={} fail={}\n",
            self.pass, self.fail
        ));
        let _ = std::fs::write(path, text);
    }
}

fn fnv64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

fn create_tex2d(
    dev: &ID3D11Device,
    size: (u32, u32, u32),
    usage: D3D11_USAGE,
    bind: u32,
    cpu: u32,
    init: Option<&[D3D11_SUBRESOURCE_DATA]>,
) -> Result<ID3D11Texture2D> {
    let (w, h, mips) = size;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: mips,
        ArraySize: 1,
        Format: DXGI_FORMAT_R8G8B8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    };
    let mut tex = None;
    // SAFETY: valid description and optional initial subresource array covering `mips` levels.
    unsafe { dev.CreateTexture2D(&desc, init.map(|s| s.as_ptr()), Some(&mut tex))? };
    tex.ok_or_else(|| Error::from(E_FAIL))
}

fn staging_readback(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    src: &ID3D11Texture2D,
    size: (u32, u32, u32),
    sub: u32,
) -> Result<Vec<u8>> {
    let (w, h, mips) = size;
    let staging = create_tex2d(
        dev,
        (w, h, mips),
        D3D11_USAGE_STAGING,
        0,
        D3D11_CPU_ACCESS_READ.0 as u32,
        None,
    )?;
    let mw = (w >> sub).max(1) as usize;
    let mh = (h >> sub).max(1) as usize;
    let row_bytes = mw * 4;
    let mut out = vec![0u8; row_bytes * mh];
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: live textures of matching dimensions and mips; Map/Unmap are paired on `sub`, and
    // each row lies within `mapped.RowPitch * mh` readable bytes returned by Map.
    unsafe {
        ctx.CopyResource(&staging, src);
        ctx.Map(&staging, sub, D3D11_MAP_READ, 0, Some(&mut mapped))?;
        let pitch = mapped.RowPitch as usize;
        let base = mapped.pData as *const u8;
        if !base.is_null() && pitch >= row_bytes {
            for y in 0..mh {
                let row = std::slice::from_raw_parts(base.add(y * pitch), row_bytes);
                out[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(row);
            }
        }
        ctx.Unmap(&staging, sub);
    }
    Ok(out)
}

fn apply_box(dst: &mut [u8], w: u32, b: &D3D11_BOX, src: &[u8]) {
    let bw = (b.right - b.left) as usize * 4;
    let bh = (b.bottom - b.top) as usize;
    let dpitch = w as usize * 4;
    for y in 0..bh {
        let doff = (b.top as usize + y) * dpitch + b.left as usize * 4;
        let soff = y * bw;
        dst[doff..doff + bw].copy_from_slice(&src[soff..soff + bw]);
    }
}

pub fn run(args: &[String]) -> i32 {
    let out_path = args
        .first()
        .map(String::as_str)
        .unwrap_or("C:\\vmmate\\d3d11-rwsub.txt");
    let mut rep = Report::new();
    if let Err(e) = run_checks(&mut rep) {
        rep.record("fatal", false, format!("unhandled error {:#x}", e.code().0));
    }
    rep.write(out_path);
    if rep.fail == 0 { 0 } else { 1 }
}

fn run_checks(rep: &mut Report) -> Result<()> {
    // On i386 the provider refuses a factory until a first device has loaded the executor library
    // (the factory, its adapter and device then stay on the i686 route): make one first.
    // SAFETY: plain device creation with no outputs but the device.
    let _first = unsafe {
        let mut dev = None;
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            None,
        )?;
        dev
    };
    // SAFETY: plain DXGI factory, adapter and D3D11 device creation with valid out pointers.
    let (dev, ctx) = unsafe {
        let factory: IDXGIFactory = CreateDXGIFactory1()?;
        let adapter: IDXGIAdapter = factory.EnumAdapters(0)?;
        let levels = [D3D_FEATURE_LEVEL_11_0];
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(
            Some(&adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_FLAG(0),
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        (
            dev.ok_or_else(|| Error::from(E_FAIL))?,
            ctx.ok_or_else(|| Error::from(E_FAIL))?,
        )
    };
    let d3: ID3D11Device3 = dev.cast()?;

    let size = (8u32, 8u32, 2u32);
    let srv = D3D11_BIND_SHADER_RESOURCE.0 as u32;
    let rw = (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32;

    let box0 = D3D11_BOX {
        left: 2,
        top: 1,
        front: 0,
        right: 6,
        bottom: 4,
        back: 1,
    };
    let box0_src: Vec<u8> = (0usize..48).map(|i| ((i * 23 + 5) & 0xff) as u8).collect();
    let box1 = D3D11_BOX {
        left: 1,
        top: 1,
        front: 0,
        right: 3,
        bottom: 3,
        back: 1,
    };
    let box1_src: Vec<u8> = (0usize..16).map(|i| ((i * 41 + 9) & 0xff) as u8).collect();

    // ---- 1. DEFAULT 2D texture with SRV + CPU READ|WRITE access
    let init0: Vec<u8> = (0usize..256).map(|i| ((i * 17 + 3) & 0xff) as u8).collect();
    let init1: Vec<u8> = (0usize..64).map(|i| ((i * 29 + 7) & 0xff) as u8).collect();
    let rw_inits = [
        D3D11_SUBRESOURCE_DATA {
            pSysMem: init0.as_ptr().cast(),
            SysMemPitch: 32,
            SysMemSlicePitch: 256,
        },
        D3D11_SUBRESOURCE_DATA {
            pSysMem: init1.as_ptr().cast(),
            SysMemPitch: 16,
            SysMemSlicePitch: 64,
        },
    ];
    let tex_rw = create_tex2d(&dev, size, D3D11_USAGE_DEFAULT, srv, rw, Some(&rw_inits))?;

    let mut expected_mip0 = init0.clone();
    apply_box(&mut expected_mip0, 8, &box0, &box0_src);
    let mut expected_mip1 = init1.clone();
    apply_box(&mut expected_mip1, 4, &box1, &box1_src);

    let mut box0_back = vec![0u8; 48];
    // SAFETY: live device/context/texture; buffers cover the boxes at the given pitches.
    unsafe {
        ctx.Map(&tex_rw, 0, D3D11_MAP_READ_WRITE, 0, None)?;
        d3.WriteToSubresource(&tex_rw, 0, Some(&box0), box0_src.as_ptr().cast(), 16, 48);
        d3.ReadFromSubresource(
            box0_back.as_mut_ptr().cast(),
            16,
            48,
            &tex_rw,
            0,
            Some(&box0),
        );
        ctx.Unmap(&tex_rw, 0);
    }
    let ok = box0_back == box0_src;
    rep.record(
        "rw_write_box_read_box",
        ok,
        format!("hash={:016x} match={ok}", fnv64(&box0_back)),
    );

    let mut full0_back = vec![0u8; 256];
    // SAFETY: `full0_back` holds 8x8 RGBA8 bytes at pitch 32.
    unsafe {
        d3.ReadFromSubresource(full0_back.as_mut_ptr().cast(), 32, 256, &tex_rw, 0, None);
    }
    let ok = full0_back == expected_mip0;
    rep.record(
        "rw_read_full",
        ok,
        format!("hash={:016x} match={ok}", fnv64(&full0_back)),
    );

    let gpu_mip0 = staging_readback(&dev, &ctx, &tex_rw, size, 0)?;
    let ok = gpu_mip0 == expected_mip0;
    rep.record(
        "rw_staging_mip0",
        ok,
        format!("hash={:016x} match={ok}", fnv64(&gpu_mip0)),
    );

    let mut box1_back = vec![0u8; 16];
    let mut full1_back = vec![0u8; 64];
    // SAFETY: buffers hold mip 1's box (2x2) and whole subresource (4x4) at the given pitches.
    unsafe {
        d3.WriteToSubresource(&tex_rw, 1, Some(&box1), box1_src.as_ptr().cast(), 8, 16);
        d3.ReadFromSubresource(
            box1_back.as_mut_ptr().cast(),
            8,
            16,
            &tex_rw,
            1,
            Some(&box1),
        );
        d3.ReadFromSubresource(full1_back.as_mut_ptr().cast(), 16, 64, &tex_rw, 1, None);
    }
    let ok = box1_back == box1_src && full1_back == expected_mip1;
    rep.record(
        "rw_mip1_write_read",
        ok,
        format!(
            "box_hash={:016x} full_hash={:016x} match={ok}",
            fnv64(&box1_back),
            fnv64(&full1_back)
        ),
    );

    let gpu_mip1 = staging_readback(&dev, &ctx, &tex_rw, size, 1)?;
    let ok = gpu_mip1 == expected_mip1;
    rep.record(
        "rw_staging_mip1",
        ok,
        format!("hash={:016x} match={ok}", fnv64(&gpu_mip1)),
    );

    // ---- 2. Plain DEFAULT 2D texture (SRV, CPU access 0): Write/ReadFromSubresource are ignored
    // and the GPU texture retains its initial data on both i386 and x86_64.
    let plain0: Vec<u8> = (0usize..256)
        .map(|i| ((i * 31 + 11) & 0xff) as u8)
        .collect();
    let plain1: Vec<u8> = (0usize..64).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
    let plain_inits = [
        D3D11_SUBRESOURCE_DATA {
            pSysMem: plain0.as_ptr().cast(),
            SysMemPitch: 32,
            SysMemSlicePitch: 256,
        },
        D3D11_SUBRESOURCE_DATA {
            pSysMem: plain1.as_ptr().cast(),
            SysMemPitch: 16,
            SysMemSlicePitch: 64,
        },
    ];
    let plain = create_tex2d(&dev, size, D3D11_USAGE_DEFAULT, srv, 0, Some(&plain_inits))?;

    let mut pbox0_back = vec![0x5au8; 48];
    // SAFETY: buffers hold the box at the given pitches.
    unsafe {
        d3.WriteToSubresource(&plain, 0, Some(&box0), box0_src.as_ptr().cast(), 16, 48);
        d3.ReadFromSubresource(
            pbox0_back.as_mut_ptr().cast(),
            16,
            48,
            &plain,
            0,
            Some(&box0),
        );
    }
    let ok = pbox0_back == [0x5a; 48];
    rep.record(
        "plain_write_box_read_box",
        ok,
        format!("hash={:016x} untouched={ok}", fnv64(&pbox0_back)),
    );

    let mut pfull0_back = vec![0xa5u8; 256];
    // SAFETY: `pfull0_back` holds 8x8 RGBA8 bytes at pitch 32.
    unsafe {
        d3.ReadFromSubresource(pfull0_back.as_mut_ptr().cast(), 32, 256, &plain, 0, None);
    }
    let ok = pfull0_back == [0xa5; 256];
    rep.record(
        "plain_read_full",
        ok,
        format!("hash={:016x} untouched={ok}", fnv64(&pfull0_back)),
    );

    let pgpu_mip0 = staging_readback(&dev, &ctx, &plain, size, 0)?;
    let ok = pgpu_mip0 == plain0;
    rep.record(
        "plain_staging_mip0",
        ok,
        format!("hash={:016x} match={ok}", fnv64(&pgpu_mip0)),
    );

    let mut pbox1_back = vec![0x3cu8; 16];
    let mut pfull1_back = vec![0xc3u8; 64];
    // SAFETY: buffers hold mip 1's box (2x2) and whole subresource (4x4) at the given pitches.
    unsafe {
        d3.WriteToSubresource(&plain, 1, Some(&box1), box1_src.as_ptr().cast(), 8, 16);
        d3.ReadFromSubresource(
            pbox1_back.as_mut_ptr().cast(),
            8,
            16,
            &plain,
            1,
            Some(&box1),
        );
        d3.ReadFromSubresource(pfull1_back.as_mut_ptr().cast(), 16, 64, &plain, 1, None);
    }
    let ok = pbox1_back == [0x3c; 16] && pfull1_back == [0xc3; 64];
    rep.record(
        "plain_mip1_write_read",
        ok,
        format!(
            "box_hash={:016x} full_hash={:016x} untouched={ok}",
            fnv64(&pbox1_back),
            fnv64(&pfull1_back)
        ),
    );

    let pgpu_mip1 = staging_readback(&dev, &ctx, &plain, size, 1)?;
    let ok = pgpu_mip1 == plain1;
    rep.record(
        "plain_staging_mip1",
        ok,
        format!("hash={:016x} match={ok}", fnv64(&pgpu_mip1)),
    );

    Ok(())
}
