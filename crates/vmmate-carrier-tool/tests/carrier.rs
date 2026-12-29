// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-carrier-tool/LICENSE)
//! The carrier writer, checker and build tool on hand-built PE fixtures; on macOS also otool,
//! an ad hoc codesign of a temporary copy, F_ADDFILESIGS_RETURN and an RX mapping that runs.

use std::path::{Path, PathBuf};
use std::process::Command;
use vmmate_carrier_tool::format::{self, FLAG_CHPE, FLAG_DVRT, MIN_SLACK, PAGE, TEXT_ALIGN};
use vmmate_carrier_tool::writer::{self, Error};

const BASE: u64 = 0x1_8000_0000;
const EXEC: u32 = 0x6000_0020;
const RDATA: u32 = 0x4000_0040;
const DATA: u32 = 0xc000_0040;
/// mov w0, #42; ret
const CODE: [u8; 8] = [0x40, 0x05, 0x80, 0x52, 0xc0, 0x03, 0x5f, 0xd6];
/// File padding after a section's raw data (Wine maps it, rounding SizeOfRawData up to 512).
const PAD: u8 = 0xee;

struct S {
    name: &'static [u8],
    rva: u32,
    vsize: u32,
    raw: Vec<u8>,
    chars: u32,
}

fn s(name: &'static [u8], rva: u32, vsize: u32, raw: Vec<u8>, chars: u32) -> S {
    S {
        name,
        rva,
        vsize,
        raw,
        chars,
    }
}

fn put(v: &mut [u8], off: usize, b: &[u8]) {
    v[off..off + b.len()].copy_from_slice(b);
}

/// A PE32+ with `secs` (raw data from 0x400, each padded with [`PAD`] to 512), SizeOfImage the
/// end of the last section rounded to `salign`, and data directories `dirs`.
fn pe(machine: u16, salign: u32, secs: &[S], dirs: &[(usize, u32, u32)]) -> Vec<u8> {
    let (lfanew, opt) = (0x40usize, 112 + 16 * 8);
    let st = lfanew + 24 + opt;
    let mut v = vec![0u8; 0x400];
    let mut ptrs = Vec::new();
    for x in secs {
        ptrs.push(v.len() as u32);
        v.extend_from_slice(&x.raw);
        while !v.len().is_multiple_of(0x200) {
            v.push(PAD);
        }
    }
    put(&mut v, 0, b"MZ");
    put(&mut v, 0x3c, &(lfanew as u32).to_le_bytes());
    put(&mut v, lfanew, b"PE\0\0");
    let fh = lfanew + 4;
    put(&mut v, fh, &machine.to_le_bytes());
    put(&mut v, fh + 2, &(secs.len() as u16).to_le_bytes());
    put(&mut v, fh + 4, &0x6566_7788u32.to_le_bytes());
    put(&mut v, fh + 16, &(opt as u16).to_le_bytes());
    put(&mut v, fh + 18, &0x2022u16.to_le_bytes());
    let o = fh + 20;
    put(&mut v, o, &0x20bu16.to_le_bytes());
    put(&mut v, o + 24, &BASE.to_le_bytes());
    put(&mut v, o + 32, &salign.to_le_bytes());
    put(&mut v, o + 36, &0x200u32.to_le_bytes());
    let end = secs
        .iter()
        .map(|x| x.rva + x.vsize.max(x.raw.len() as u32))
        .max()
        .unwrap_or(0x1000);
    put(
        &mut v,
        o + 56,
        &end.div_ceil(salign).saturating_mul(salign).to_le_bytes(),
    );
    put(&mut v, o + 60, &0x400u32.to_le_bytes());
    put(&mut v, o + 108, &16u32.to_le_bytes());
    for &(i, rva, size) in dirs {
        put(&mut v, o + 112 + i * 8, &rva.to_le_bytes());
        put(&mut v, o + 112 + i * 8 + 4, &size.to_le_bytes());
    }
    for (i, (x, ptr)) in secs.iter().zip(ptrs).enumerate() {
        let h = st + i * 40;
        put(&mut v, h, x.name);
        put(&mut v, h + 8, &x.vsize.to_le_bytes());
        put(&mut v, h + 12, &x.rva.to_le_bytes());
        put(&mut v, h + 16, &(x.raw.len() as u32).to_le_bytes());
        put(&mut v, h + 20, &ptr.to_le_bytes());
        put(&mut v, h + 36, &x.chars.to_le_bytes());
    }
    v
}

fn code(len: usize) -> Vec<u8> {
    let mut c: Vec<u8> = (0..len).map(|i| (i * 7 + 1) as u8).collect();
    c[..8].copy_from_slice(&CODE);
    c
}

/// A base relocation block for `page` with DIR64 entries at `offs` (and a padding entry).
fn reloc_block(page: u32, offs: &[u16]) -> Vec<u8> {
    let mut b = page.to_le_bytes().to_vec();
    let n = offs.len() + 1 + (offs.len() + 1) % 2;
    b.extend_from_slice(&((8 + 2 * n) as u32).to_le_bytes());
    for &o in offs {
        b.extend_from_slice(&(0xa000 | o).to_le_bytes());
    }
    b.resize(8 + 2 * n, 0);
    b
}

/// The main fixture: .text (exec, 0x1234 raw bytes, 2 relocations), .rdata, .hexpthk (exec,
/// raw data past its VirtualSize), .reloc.
fn fixture(machine: u16) -> Vec<u8> {
    let mut relocs = reloc_block(0x10000, &[0x100, 0x108]);
    relocs.extend(reloc_block(0x20000, &[0]));
    let rlen = relocs.len() as u32;
    pe(
        machine,
        0x10000,
        &[
            s(b".text", 0x10000, 0x1234, code(0x1234), EXEC),
            s(b".rdata", 0x20000, 0x80, vec![0x55; 0x80], RDATA),
            s(b".hexpthk", 0x30000, 0x10, code(0x10), EXEC),
            s(b".reloc", 0x40000, rlen, relocs, RDATA),
        ],
        &[(5, 0x40000, rlen)],
    )
}

/// The engine's macOS floor, from engine/macos-floor.sh.
fn floor() -> (String, u32) {
    let sh = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../engine/macos-floor.sh"),
    )
    .unwrap();
    let v = sh
        .lines()
        .find_map(|l| l.strip_prefix("MACOS_FLOOR="))
        .expect("MACOS_FLOOR= in engine/macos-floor.sh")
        .trim()
        .to_string();
    let enc = format::parse_version(&v).unwrap();
    (v, enc)
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[test]
fn carries_code_sections_at_their_rva() {
    let pe_bytes = fixture(0xaa64);
    let (_, minos) = floor();
    let c = writer::build(&pe_bytes, minos).unwrap();
    assert_eq!(
        c.len() as u64,
        0x34000,
        "__TEXT ends at .hexpthk's page, rounded to 16 KiB"
    );
    let p = format::parse(&c, c.len() as u64).unwrap();
    assert_eq!(p.minos, minos);
    assert_eq!(p.text_size, c.len() as u64);
    assert_eq!(p.signature, None);
    let id = p.identity;
    assert_eq!(
        (id.pe_size, id.timestamp, id.image_base, id.machine),
        (pe_bytes.len() as u64, 0x6566_7788, BASE, 0xaa64)
    );
    assert_eq!(
        (
            id.size_of_image,
            id.pe_sections,
            id.section_alignment,
            id.flags
        ),
        (0x50000, 4, 0x10000, 0)
    );
    assert_eq!(id.pe_sha256, writer::sha256(&[&pe_bytes]));
    let r = p.records();
    assert_eq!(r.len(), 2);
    assert_eq!(&r[0].name, b".text\0\0\0");
    assert_eq!(
        (
            r[0].rva,
            r[0].file_offset,
            r[0].raw_size,
            r[0].map_size,
            r[0].relocs
        ),
        (0x10000, 0x400, 0x1400, 0x2000, 2)
    );
    assert_eq!(
        (r[1].rva, r[1].raw_size, r[1].map_size, r[1].relocs),
        (0x30000, 0x200, 0x1000, 0)
    );
    // as Wine maps it: SizeOfRawData rounded up to 512 (the file's padding included), then zeros
    let text = &c[0x10000..0x12000];
    assert_eq!(&text[..0x1234], &pe_bytes[0x400..0x1634]);
    assert!(text[0x1234..0x1400].iter().all(|&b| b == PAD));
    assert!(text[0x1400..].iter().all(|&b| b == 0));
    assert_eq!(r[0].sha256, writer::sha256(&[text]));
    assert_eq!(&c[0x30000..0x30010], &code(0x10)[..]);
    assert!(c[0x30200..0x31000].iter().all(|&b| b == 0));
    // nothing but carried code after the header page: .rdata's pages are zeros
    assert!(
        c[PAGE as usize..0x10000]
            .iter()
            .chain(&c[0x12000..0x30000])
            .all(|&b| b == 0)
    );
    writer::check(&c, &pe_bytes).unwrap();
}

#[test]
fn mach_o_shape() {
    let (_, minos) = floor();
    let c = writer::build(&fixture(0xaa64), minos).unwrap();
    assert_eq!(u32_at(&c, 0), 0xfeed_facf);
    assert_eq!(
        (u32_at(&c, 4), u32_at(&c, 12)),
        (0x0100_000c, 8),
        "arm64 MH_BUNDLE"
    );
    let (ncmds, sizeofcmds) = (u32_at(&c, 16) as usize, u32_at(&c, 20) as usize);
    assert!(32 + sizeofcmds + MIN_SLACK <= format::META_OFF);
    let mut off = 32;
    let mut segs = Vec::new();
    let mut build = None;
    for _ in 0..ncmds {
        match u32_at(&c, off) {
            0x19 => {
                let name = String::from_utf8_lossy(&c[off + 8..off + 24])
                    .trim_end_matches('\0')
                    .to_string();
                segs.push((
                    name,
                    u64_at(&c, off + 40),
                    u64_at(&c, off + 48),
                    u32_at(&c, off + 56),
                    u32_at(&c, off + 60),
                ));
            }
            0x32 => build = Some((u32_at(&c, off + 8), u32_at(&c, off + 12))),
            other => panic!("unexpected load command {other:#x}"),
        }
        off += u32_at(&c, off + 4) as usize;
    }
    assert_eq!(
        build,
        Some((1, minos)),
        "LC_BUILD_VERSION macOS, minos = MACOS_FLOOR"
    );
    let len = c.len() as u64;
    assert_eq!(
        segs,
        [
            ("__TEXT".into(), 0, len, 5, 5),
            ("__LINKEDIT".into(), len, 0, 1, 1)
        ]
    );
    assert_eq!(len % TEXT_ALIGN, 0);
}

#[test]
fn stale_or_damaged_carriers_are_caught() {
    let pe_bytes = fixture(0xaa64);
    let c = writer::build(&pe_bytes, 27 << 16).unwrap();
    let stale = |e: Result<(), Error>| assert!(matches!(e, Err(Error::Stale(_))), "{e:?}");
    let mut rebuilt = pe_bytes.clone();
    rebuilt[0x500] ^= 1;
    stale(writer::check(&c, &rebuilt));
    let mut stamped = pe_bytes.clone();
    stamped[0x48] ^= 1;
    stale(writer::check(&c, &stamped));
    let mut grown = pe_bytes.clone();
    grown.extend_from_slice(&[0; 0x200]);
    stale(writer::check(&c, &grown));
    let mut damaged = c.clone();
    damaged[0x10010] ^= 1;
    stale(writer::check(&damaged, &pe_bytes));
    assert!(matches!(
        writer::check(&c[..0x20000], &pe_bytes),
        Err(Error::Format(_))
    ));
}

#[test]
fn arm64ec_behind_an_amd64_header() {
    // load config (Size 0x140) in .rdata: CHPE pointer at 0xc8, DVRT offset/section at 0xe0/0xe4
    let build = |chpe: u64, dvrt: bool| {
        let mut lc = vec![0u8; 0x140];
        put(&mut lc, 0, &0x140u32.to_le_bytes());
        put(&mut lc, 0xc8, &chpe.to_le_bytes());
        if dvrt {
            put(&mut lc, 0xe0, &0x10u32.to_le_bytes());
            put(&mut lc, 0xe4, &2u16.to_le_bytes());
        }
        pe(
            0x8664,
            0x10000,
            &[
                s(b".text", 0x10000, 0x100, code(0x100), EXEC),
                s(b".rdata", 0x20000, 0x140, lc, RDATA),
            ],
            &[(10, 0x20000, 0x140)],
        )
    };
    let flags = |b: &[u8]| writer::plan(b).map(|(id, _)| id.flags);
    assert_eq!(flags(&build(BASE + 0x20100, false)), Ok(FLAG_CHPE));
    assert_eq!(
        flags(&build(BASE + 0x20100, true)),
        Ok(FLAG_CHPE | FLAG_DVRT)
    );
    assert_eq!(
        flags(&build(0, false)),
        Err(Error::NotNative(0x8664)),
        "plain x86-64"
    );
    assert_eq!(
        flags(&build(BASE + 0x9_0000, false)),
        Err(Error::NotNative(0x8664)),
        "CHPE outside the image"
    );
    assert_eq!(
        flags(&fixture(0x8664)),
        Err(Error::NotNative(0x8664)),
        "no load config"
    );
    assert_eq!(flags(&fixture(0x14c)), Err(Error::NotNative(0x14c)));
}

#[test]
fn refuses_what_it_cannot_carry() {
    let one = |salign, secs: &[S]| writer::build(&pe(0xaa64, salign, secs, &[]), 0);
    let section =
        |r: Result<Vec<u8>, Error>| assert!(matches!(r, Err(Error::Section { .. })), "{r:?}");
    assert_eq!(
        one(
            0x10000,
            &[s(b".data", 0x10000, 0x100, vec![1; 0x100], DATA)]
        ),
        Err(Error::NoCode)
    );
    assert_eq!(
        one(0x10000, &[s(b".text", 0x10000, 0x100, vec![], EXEC)]),
        Err(Error::NoCode),
        "no file data"
    );
    assert!(matches!(
        one(0x200, &[s(b".text", 0x10000, 0x100, code(0x100), EXEC)]),
        Err(Error::Image(_))
    ));
    section(one(
        0x1000,
        &[s(b".text", 0x1000, 0x100, code(0x100), EXEC)],
    ));
    section(one(
        0x10000,
        &[s(b".text", 0x10000, 0x100, code(0x100), EXEC | 0x8000_0000)],
    ));
    section(one(
        0x1000,
        &[
            s(b".text", 0x10000, 0x100, code(0x100), EXEC),
            s(b".data", 0x11000, 0x100, vec![1; 0x100], DATA),
        ],
    ));
    let mut cut = pe(
        0xaa64,
        0x10000,
        &[s(b".text", 0x10000, 0x800, code(0x800), EXEC)],
        &[],
    );
    cut.truncate(0x800);
    section(writer::build(&cut, 0));
    let mut odd = pe(
        0xaa64,
        0x10000,
        &[s(b".text", 0x10000, 0x100, code(0x100), EXEC)],
        &[],
    );
    put(&mut odd, 0x40 + 24 + 240 + 20, &0x300u32.to_le_bytes());
    section(writer::build(&odd, 0));
    let many: Vec<S> = (0..17)
        .map(|i| s(b".text", 0x10000 * (i + 1), 0x100, code(0x100), EXEC))
        .collect();
    assert!(matches!(one(0x10000, &many), Err(Error::Image(_))));
    assert!(matches!(
        writer::build(b"MZ not a PE", 0),
        Err(Error::Pe(_))
    ));
}

fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vmmate-carrier-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn build_tool_exit_codes() {
    let d = scratch("tool");
    let bin = env!("CARGO_BIN_EXE_vmmate-carrier");
    let (floor, _) = floor();
    let write = |pe_bytes: &[u8], name: &str, minos: Option<&str>| {
        let (src, out) = (
            d.join(format!("{name}.dll")),
            d.join(format!("{name}.vmmcar")),
        );
        std::fs::write(&src, pe_bytes).unwrap();
        let mut cmd = Command::new(bin);
        cmd.env_remove("MACOSX_DEPLOYMENT_TARGET").arg("write");
        if let Some(m) = minos {
            cmd.args(["--minos", m]);
        }
        let rc = cmd.arg(&src).arg(&out).status().unwrap().code();
        (rc, src, out)
    };
    let (rc, src, out) = write(&fixture(0xaa64), "ok", Some(&floor));
    assert_eq!(rc, Some(0));
    let check = |c: &Path, p: &Path| {
        Command::new(bin)
            .arg("check")
            .arg(c)
            .arg(p)
            .status()
            .unwrap()
            .code()
    };
    assert_eq!(check(&out, &src), Some(0));
    assert_eq!(write(&fixture(0x14c), "x86", Some(&floor)).0, Some(2));
    let refused = pe(
        0xaa64,
        0x1000,
        &[s(b".text", 0x1000, 0x100, code(0x100), EXEC)],
        &[],
    );
    let (rc, _, refused_out) = write(&refused, "refused", Some(&floor));
    assert_eq!(rc, Some(3));
    assert!(!refused_out.exists());
    assert_eq!(write(&fixture(0xaa64), "nominos", None).0, Some(1));
    assert_eq!(write(&fixture(0xaa64), "badminos", Some("27.x")).0, Some(1));
    let mut rebuilt = fixture(0xaa64);
    rebuilt[0x500] ^= 1;
    std::fs::write(&src, rebuilt).unwrap();
    assert_eq!(check(&out, &src), Some(1));
    assert_eq!(
        Command::new(bin).arg("bogus").status().unwrap().code(),
        Some(64)
    );
    std::fs::remove_dir_all(&d).unwrap();
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::os::fd::AsRawFd;

    const F_ADDFILESIGS_RETURN: libc::c_int = 97;

    /// XNU's fsignatures_t.
    #[repr(C)]
    struct FSignatures {
        fs_file_start: libc::off_t,
        fs_blob_start: *mut libc::c_void,
        fs_blob_size: libc::size_t,
        fs_fsignatures_size: libc::size_t,
        fs_cdhash: [u8; 20],
        fs_hash_type: libc::c_int,
    }

    fn tool(name: &str) -> bool {
        Path::new("/usr/bin").join(name).exists()
    }

    /// otool reads the carrier; an ad hoc, hardened-runtime signature of a temporary copy (not a
    /// signing identity) verifies; after F_ADDFILESIGS_RETURN the code maps RX and runs.
    #[test]
    fn otool_codesign_and_an_rx_mapping() {
        if !tool("otool") || !tool("codesign") {
            eprintln!("skipped: no /usr/bin/otool or /usr/bin/codesign");
            return;
        }
        let (floor, minos) = floor();
        let pe_bytes = fixture(0xaa64);
        let d = scratch("macos");
        let path = d.join("fixture.vmmcar");
        std::fs::write(&path, writer::build(&pe_bytes, minos).unwrap()).unwrap();

        let otool = Command::new("/usr/bin/otool")
            .arg("-l")
            .arg(&path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&otool.stdout);
        assert!(otool.status.success(), "{text}");
        for want in [
            "segname __TEXT",
            "sectname __pe_text",
            "sectname __pe_hexpthk",
            "segname __LINKEDIT",
        ] {
            assert!(text.contains(want), "{want} missing in:\n{text}");
        }
        let got = text
            .lines()
            .find_map(|l| l.trim().strip_prefix("minos "))
            .unwrap();
        assert_eq!(got.trim(), floor);

        let sign = Command::new("/usr/bin/codesign")
            .args(["-s", "-", "-o", "runtime", "-f"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            sign.status.success(),
            "{}",
            String::from_utf8_lossy(&sign.stderr)
        );
        let verify = Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            verify.status.success(),
            "{}",
            String::from_utf8_lossy(&verify.stderr)
        );

        let signed = std::fs::read(&path).unwrap();
        let c = format::parse(&signed, signed.len() as u64).unwrap();
        let (sig_off, sig_size) = c.signature.expect("LC_CODE_SIGNATURE after codesign");
        assert_eq!(sig_off as u64, c.text_size);
        writer::check(&signed, &pe_bytes).unwrap();

        let f = std::fs::File::open(&path).unwrap();
        let mut fs = FSignatures {
            fs_file_start: 0,
            fs_blob_start: sig_off as usize as *mut libc::c_void,
            fs_blob_size: sig_size as usize,
            fs_fsignatures_size: 0,
            fs_cdhash: [0; 20],
            fs_hash_type: 0,
        };
        // SAFETY: a live fd and an fsignatures_t the kernel reads and updates (fs_file_start).
        let rc = unsafe {
            libc::fcntl(
                f.as_raw_fd(),
                F_ADDFILESIGS_RETURN,
                &mut fs as *mut FSignatures,
            )
        };
        assert_eq!(
            rc,
            0,
            "F_ADDFILESIGS_RETURN: {}",
            std::io::Error::last_os_error()
        );
        assert!(
            fs.fs_file_start as u64 >= c.text_size,
            "the signature covers __TEXT"
        );

        let len = c.text_size as usize;
        // SAFETY: a new private read/execute mapping of our file, unmapped below.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_EXEC,
                libc::MAP_PRIVATE,
                f.as_raw_fd(),
                0,
            )
        };
        assert_ne!(
            base,
            libc::MAP_FAILED,
            "mmap RX: {}",
            std::io::Error::last_os_error()
        );
        let r = c.records()[0];
        // SAFETY: the mapping covers 0..text_size, which holds the section.
        let mapped = unsafe {
            std::slice::from_raw_parts(base.cast::<u8>().add(r.rva as usize), r.map_size as usize)
        };
        assert_eq!(writer::sha256(&[mapped]), r.sha256);
        // SAFETY: the section starts with `mov w0, #42; ret` (CODE), mapped executable from a
        // file whose signature the kernel just registered.
        let f42: extern "C" fn() -> u32 =
            unsafe { std::mem::transmute(base.cast::<u8>().add(r.rva as usize)) };
        assert_eq!(f42(), 42);
        // SAFETY: our mapping.
        unsafe { libc::munmap(base, len) };
        std::fs::remove_dir_all(&d).unwrap();
    }
}
