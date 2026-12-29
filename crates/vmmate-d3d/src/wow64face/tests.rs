//! Host-portable tests of the faces: the generator's output is current and matches the table, and
//! every decoder of guest input behaves at its edges (checked u32 math, 4 GiB wrap, malformed input).
use super::*;
use abi::access;

fn sweep_rounds() -> u32 {
    std::env::var("VMMATE_W64_FUZZ_ROUNDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000)
}

#[cfg(not(windows))]
const GEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/wow64face/generated.rs");

#[test]
#[cfg(not(windows))]
fn generated_is_current() {
    let want = render();
    if std::env::var_os("VMMATE_REGEN").is_some() {
        std::fs::write(GEN, &want).unwrap();
    }
    let have = std::fs::read_to_string(GEN).expect("generated.rs");
    assert!(
        have == want,
        "src/wow64face/generated.rs is stale: VMMATE_REGEN=1 cargo test -p vmmate-d3d --lib wow64face::tests::generated_is_current"
    );
}

#[test]
fn only_the_d3d9_device_vtables_hold_the_cross_at_release() {
    let g = render();
    let rel = format!("_{}", vmmate_d3d_w64abi::d9::DEVICE_RELEASE);
    let sc_rel = format!("_{}", vmmate_d3d_w64abi::SWAPCHAIN_RELEASE);
    assert_eq!(g.matches("cmp edx, [ecx+4]").count(), 1);
    assert_eq!(g.matches("\"call {sc_release_body}\"").count(), 1);
    assert!(g.contains(&format!("\"{sc_rel}:\"")));
    for (iface, _) in VTABLES {
        let at = g.find(&format!("\"_vmm_w64_vt_{iface}:\"")).unwrap();
        let rest = &g[at + 1..];
        let end = [
            rest.find("\"_vmm_w64_vt_"),
            rest.find(".globl _vmm_w64_vtbl_dir"),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap();
        let row = &rest[..end];
        let device9 = matches!(*iface, "IDirect3DDevice9" | "IDirect3DDevice9Ex");
        let swapchain = matches!(
            *iface,
            "IDXGISwapChain"
                | "IDXGISwapChain1"
                | "IDXGISwapChain2"
                | "IDXGISwapChain3"
                | "IDXGISwapChain4"
        );
        assert_eq!(row.contains(&rel), device9, "{iface}");
        assert_eq!(row.contains(&sc_rel), swapchain, "{iface}");
        assert_eq!(
            row.contains("_vmm_w64_IUnknown_Release"),
            !device9 && !swapchain,
            "{iface}"
        );
    }
}

#[test]
fn every_method_has_an_export_and_its_pop() {
    let g = render();
    for m in METHODS {
        let name = export_name(m);
        assert!(
            g.contains(&format!("\" -export:{name}\\\"")),
            "{name} not exported"
        );
        assert!(g.contains(&format!("\"_{name}:\"")), "{name} has no body");
    }
    for m in METHODS.iter().filter(|m| !matches!(m.name, "AddRef")) {
        assert!(
            g.contains(&format!("\"ret {}\"", m.pop)),
            "{}",
            export_name(m)
        );
    }
    let shims = METHODS.iter().filter(|m| super::d9::is_shim_row(m)).count();
    assert_eq!(
        g.matches("\"push esp\"").count(),
        METHODS.len() - 1 - shims + 1,
        "one fallback per method but AddRef (Release crosses at 0) and the D3D9 shim rows, plus the D3D9 device Release (CROSS_AT)"
    );
    assert_eq!(
        g.matches("\"call {shim_body}\"").count(),
        shims,
        "D9N: every Shim and I686Only row's export is its i686 shim, never the private call"
    );
    let rets =
        |r: fn(&vmmate_d3d_w64abi::Ret) -> bool| METHODS.iter().filter(|m| r(&m.ret)).count();
    assert_eq!(
        g.matches("fld dword ptr [esp]").count(),
        rets(|r| matches!(r, vmmate_d3d_w64abi::Ret::F32))
    );
    assert_eq!(
        g.matches("mov edx, [esp+4]").count(),
        rets(|r| matches!(r, vmmate_d3d_w64abi::Ret::U64))
    );
}

#[test]
fn every_export_starts_with_the_hot_patch_prologue() {
    let g = render();
    let lines: Vec<&str> = g.lines().map(str::trim).collect();
    for m in METHODS {
        let at = lines
            .iter()
            .position(|l| *l == format!("\"_{}:\",", export_name(m)))
            .unwrap();
        assert_eq!(
            lines[at + 1],
            "\".byte 0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d\",",
            "{}",
            export_name(m)
        );
    }
    assert_eq!(abi::PROLOGUE, [0x8b, 0xff, 0x55, 0x8b, 0xec, 0x5d]);
}

#[test]
fn the_directory_follows_the_vtable_order() {
    let g = render();
    let dir: Vec<&str> = g
        .split("\"_vmm_w64_vtbl_dir:\",")
        .nth(1)
        .unwrap()
        .lines()
        .skip(1)
        .map(str::trim)
        .take_while(|l| l.starts_with("\".long _vmm_w64_vt_"))
        .collect();
    assert_eq!(dir.len(), VTABLES.len());
    for (d, (iface, _)) in dir.iter().zip(VTABLES) {
        assert_eq!(*d, format!("\".long _vmm_w64_vt_{iface}\","));
    }
}

fn stack(esp: u32, words: &[u32]) -> Vec<u8> {
    let _ = esp;
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn find(i: &str, n: &str) -> &'static Method {
    METHODS
        .iter()
        .find(|m| m.iface == i && m.name == n)
        .unwrap()
}

#[test]
fn frames_decode_every_argument_kind() {
    let m = find("IDXGIFactory4", "EnumAdapterByLuid");
    let esp = 0x10_0000;
    let b = stack(esp, &[0xdead, 0x5000, 0x1111, 0x2222, 0x3333, 0x4444]);
    let f = read_frame(
        u32::from(m.id),
        esp,
        &Image {
            base: esp,
            bytes: &b,
        },
    )
    .unwrap();
    assert_eq!((f.ret, f.this, f.nslots), (0xdead, 0x5000, 4));
    let a: Vec<Val> = f.args().collect();
    assert_eq!(
        a,
        [
            Val::Val8(0x2222_0000_1111),
            Val::Ptr(0x3333),
            Val::Ptr(0x4444)
        ]
    );
    let d = find("ID3D11DeviceContext", "SetResourceMinLOD");
    let b = stack(esp, &[1, 2, 3, 1.5f32.to_bits()]);
    let f = read_frame(
        u32::from(d.id),
        esp,
        &Image {
            base: esp,
            bytes: &b,
        },
    )
    .unwrap();
    assert_eq!(
        f.args().collect::<Vec<_>>(),
        [Val::Ptr(3), Val::F32(1.5f32.to_bits())]
    );
}

#[test]
fn frames_refuse_bad_ids_wraps_and_unreadable_stacks() {
    let g = Image {
        base: 0x1000,
        bytes: &[0; 64],
    };
    assert_eq!(
        read_frame(METHODS.len() as u32, 0x1000, &g).unwrap_err(),
        FrameErr::Method
    );
    assert_eq!(
        read_frame(u32::MAX, 0x1000, &g).unwrap_err(),
        FrameErr::Method
    );
    let draw = u32::from(find("ID3D11DeviceContext", "DrawIndexedInstanced").id);
    assert_eq!(
        read_frame(draw, 0xffff_fff0, &g).unwrap_err(),
        FrameErr::Wrap
    );
    assert!(read_frame(draw, 0xffff_ffe4, &g).is_err());
    assert_eq!(
        read_frame(draw, 0x1000 + 40, &g).unwrap_err(),
        FrameErr::Fault(0x1040)
    );
    assert!(read_frame(draw, 0x1000, &g).is_ok());
}

fn face_bytes(f: Face32) -> Vec<u8> {
    [f.vtbl, f.count, f.handle, f.kind]
        .iter()
        .flat_map(|w| w.to_le_bytes())
        .collect()
}

#[test]
fn faces_classify_by_directory_kind_flags_and_slab() {
    let vt = [0x7000, 0x7100, 0x7200];
    let dir = Dir {
        vtbls: &vt,
        slab: 0x10_0000,
        slab_len: 0x10_1000,
    };
    let good = Face32 {
        vtbl: 0x7100,
        count: 0x10_0010,
        handle: Handle::new(1, 1).0,
        kind: face_flags::NATIVE | 1 << 16,
    };
    let at = |f: Face32| {
        let b = face_bytes(f);
        classify(
            0x20_0000,
            &dir,
            &Image {
                base: 0x20_0000,
                bytes: &b,
            },
        )
    };
    assert_eq!(
        at(good),
        Ok(Obj::Native {
            face: good,
            iface: 1
        })
    );
    assert_eq!(
        at(Face32 {
            kind: face_flags::NATIVE | 2 << 16,
            ..good
        }),
        Ok(Obj::Forged),
        "kind names another vtable"
    );
    assert_eq!(
        at(Face32 {
            kind: 1 << 16,
            ..good
        }),
        Ok(Obj::Forged),
        "not NATIVE"
    );
    assert_eq!(
        at(Face32 {
            kind: good.kind | face_flags::DEAD,
            ..good
        }),
        Ok(Obj::Forged),
        "dead"
    );
    assert_eq!(
        at(Face32 {
            count: 0x10_0012,
            ..good
        }),
        Ok(Obj::Forged),
        "unaligned count"
    );
    assert_eq!(
        at(Face32 {
            count: 0x20_0ffc,
            ..good
        }),
        Ok(Obj::Native {
            face: Face32 {
                count: 0x20_0ffc,
                ..good
            },
            iface: 1
        })
    );
    assert_eq!(
        at(Face32 {
            count: 0x20_1000,
            ..good
        }),
        Ok(Obj::Forged),
        "count past the slab"
    );
    let b = face_bytes(good);
    assert_eq!(
        classify(
            0x20_0ff4,
            &dir,
            &Image {
                base: 0x20_0ff4,
                bytes: &b
            }
        ),
        Ok(Obj::Forged),
        "face runs past the slab"
    );
    assert_eq!(
        classify(
            0x30_0000,
            &dir,
            &Image {
                base: 0x30_0000,
                bytes: &b
            }
        ),
        Ok(Obj::Forged),
        "face outside the slab"
    );
    assert_eq!(
        classify(
            0x20_0002,
            &dir,
            &Image {
                base: 0x20_0002,
                bytes: &b
            }
        ),
        Ok(Obj::Forged),
        "unaligned face"
    );
    assert_eq!(at(Face32 { handle: 0, ..good }), Ok(Obj::Forged));
    assert_eq!(
        at(Face32 {
            vtbl: 0x9999,
            ..good
        }),
        Ok(Obj::Other(0x9999))
    );
    assert_eq!(
        classify(
            0,
            &dir,
            &Image {
                base: 0,
                bytes: &[]
            }
        ),
        Ok(Obj::Null)
    );
    assert!(
        classify(
            0x30_0000,
            &dir,
            &Image {
                base: 0,
                bytes: &[]
            }
        )
        .is_err()
    );
    let wrap = Dir {
        vtbls: &vt,
        slab: 0xffff_f000,
        slab_len: 0x2000,
    };
    let b = face_bytes(Face32 {
        count: 0xffff_fffc,
        ..good
    });
    assert_eq!(
        classify(
            0x20_0000,
            &wrap,
            &Image {
                base: 0x20_0000,
                bytes: &b
            }
        ),
        Ok(Obj::Forged),
        "slab end wraps"
    );
}

#[test]
fn tail_records_round_trip_and_reject_junk() {
    let t = tail_record(tail::word0(tail::WAIT, 0, 158), 0x1234);
    assert_eq!(
        t,
        Some((
            Tail::Wait {
                method: 158,
                token: Token(0x1234)
            },
            false
        ))
    );
    let a = tail_record(
        tail::word0(tail::AV, access::WRITE, 192) | tail::VIA_PRIVATE,
        0xdead_0000,
    );
    assert_eq!(
        a,
        Some((
            Tail::Av {
                method: 192,
                access: access::WRITE,
                addr: 0xdead_0000
            },
            true
        ))
    );
    let k = tail_record(tail::wake_word0(200, true, 7), 0x8000_4005);
    assert_eq!(
        k,
        Some((
            Tail::Wake {
                method: 7,
                slot: 200,
                eax: 0x8000_4005
            },
            true
        ))
    );
    assert_eq!(
        tail_record(tail::wake_word0(255, false, 7), 1).map(|t| t.1),
        Some(false)
    );
    assert_eq!(tail_record(0, 0), None);
    assert_eq!(
        tail_record(tail::word0(tail::WAIT, access::READ, 1), 0),
        None,
        "a wait has no access"
    );
    assert_eq!(
        tail_record(tail::word0(tail::AV, 0, 1), 0),
        None,
        "an AV has one"
    );
    assert_eq!(
        tail_record(tail::word0(tail::AV, access::READ, METHODS.len() as u16), 0),
        None
    );
    assert_eq!(
        tail_record(tail::word0(tail::AV, access::READ, 1) | 1 << 20, 0),
        None,
        "slot bits outside WAKE"
    );
    assert_eq!(
        tail_record(tail::word0(tail::WAIT, 0, 1) | 5 << tail::SLOT_SHIFT, 0),
        None
    );
    assert_eq!(
        tail_record(tail::wake_word0(1, false, 1) | 1 << 25, 0),
        None,
        "bits 24-26 stay reserved"
    );
    assert_eq!(
        tail_record(tail::word0(tail::WAKE, access::READ, 1), 0),
        None
    );
    assert_eq!(
        tail_record(
            tail::word0(tail::AV, access::READ, abi::DXGI_DISPLAY) | tail::VIA_PRIVATE,
            0x2000
        ),
        Some((
            Tail::Av {
                method: abi::DXGI_DISPLAY,
                access: access::READ,
                addr: 0x2000
            },
            true
        ))
    );
    assert_eq!(
        tail_record(
            tail::word0(tail::AV, access::READ, abi::DXGI_DISPLAY),
            0x2000
        ),
        None,
        "DXGI_DISPLAY only comes through PRIVATE_CALL"
    );
}

#[test]
fn wait_slots_decode_and_stay_inside_the_table() {
    let mut b = vec![0u8; (slab::WAIT_SLOTS + 32 * slab::WAIT_SLOT_COUNT) as usize];
    let at = (slab::WAIT_SLOTS + 32 * 255) as usize;
    for (k, v) in [3u32, 1, 0x10_0040, 0, 7, 0, 0xaabb, 0xccdd]
        .iter()
        .enumerate()
    {
        b[at + 4 * k..at + 4 * k + 4].copy_from_slice(&v.to_le_bytes());
    }
    let g = Image {
        base: 0x10_0000,
        bytes: &b,
    };
    let s = wait_slot(&g, 0x10_0000, 255).unwrap();
    assert_eq!(
        s,
        WaitSlot {
            seq: 3,
            kind: 1,
            word: 0x10_0040,
            value: 7,
            handle: 0xccdd_0000_aabb
        }
    );
    assert_eq!(wait_slot(&g, 0x10_0000, 256), None);
    assert_eq!(wait_slot(&g, 0xffff_f000, 0), None, "wraps");
    assert_eq!(std::mem::size_of::<WaitSlot>(), 32);
}

#[test]
fn the_mode_binding_rule() {
    let native = Obj::Native {
        face: Face32::default(),
        iface: 0,
    };
    assert_eq!(
        decide(false, false, native),
        Decision::I686,
        "switch off: today's path whatever is passed"
    );
    assert_eq!(
        decide(true, false, Obj::Null),
        Decision::Probe { must: false }
    );
    assert_eq!(decide(true, false, native), Decision::Probe { must: true });
    assert_eq!(
        decide(true, false, Obj::Other(5)),
        Decision::I686,
        "an i686 adapter stays i686"
    );
    assert_eq!(decide(true, false, Obj::Forged), Decision::Invalid);
    assert_eq!(
        decide(true, true, Obj::Null),
        Decision::I686,
        "sharing: self-contained i686"
    );
    assert_eq!(
        decide(true, true, native),
        Decision::Invalid,
        "a native adapter cannot go i686"
    );
    for v in [None, Some("1"), Some(""), Some("yes")] {
        assert!(switch_on(v), "{v:?}: on by default");
    }
    assert!(!switch_on(Some("0")), "the kill switch");
}

/// A minimal PE32 image importing `imports` (and delay-importing `delayed`).
pub(super) fn pe(imports: &[&str], delayed: &[&str]) -> Vec<u8> {
    let mut b = vec![0u8; 0x2000];
    b[0..2].copy_from_slice(b"MZ");
    b[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
    b[0x80..0x84].copy_from_slice(&0x4550u32.to_le_bytes());
    let opt = 0x80 + 24;
    b[opt..opt + 2].copy_from_slice(&0x10bu16.to_le_bytes());
    let dirs = opt + 96;
    let mut names = 0x1000usize;
    let mut put_name = |b: &mut Vec<u8>, s: &str| {
        let at = names;
        b[at..at + s.len()].copy_from_slice(s.as_bytes());
        names += s.len() + 1;
        at as u32
    };
    b[dirs + 8..dirs + 12].copy_from_slice(&0x400u32.to_le_bytes());
    for (k, n) in imports.iter().enumerate() {
        let d = 0x400 + 20 * k;
        let r = put_name(&mut b, n);
        b[d..d + 4].copy_from_slice(&1u32.to_le_bytes());
        b[d + 12..d + 16].copy_from_slice(&r.to_le_bytes());
    }
    b[dirs + 8 * 13..dirs + 8 * 13 + 4].copy_from_slice(&0x800u32.to_le_bytes());
    for (k, n) in delayed.iter().enumerate() {
        let d = 0x800 + 32 * k;
        let r = put_name(&mut b, n);
        b[d..d + 4].copy_from_slice(&1u32.to_le_bytes());
        b[d + 4..d + 8].copy_from_slice(&r.to_le_bytes());
    }
    b
}

#[test]
fn the_sharing_scan_reads_imports_and_delay_imports() {
    let base = 0x40_0000;
    let hit = |b: &[u8]| imports_sharing(&Image { base, bytes: b }, base);
    assert!(!hit(&pe(&["kernel32.dll", "d3d11.dll"], &["user32.dll"])));
    assert!(hit(&pe(&["kernel32.dll", "D2D1.dll"], &[])));
    assert!(hit(&pe(&["kernel32.dll"], &["dcomp.dll"])));
    assert!(hit(&pe(&[], &["d3d11on12.dll"])));
    assert!(!hit(&pe(&["d2d1.dll.evil"], &[])));
    assert!(!hit(&[0u8; 16]));
    assert!(!hit(&[]));
    let mut b = pe(&["kernel32.dll"], &[]);
    b[0x3c..0x40].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
    assert!(!hit(&b), "e_lfanew wraps");
}

#[test]
fn image_reads_are_bounded() {
    let g = Image {
        base: 0xffff_fff0,
        bytes: &[7; 16],
    };
    let mut o = [0u8; 4];
    assert!(g.read(0xffff_fffc, &mut o).is_ok());
    assert!(g.read(0xffff_fffe, &mut o).is_err());
    assert!(g.read(0x10, &mut o).is_err());
    assert_eq!(range(0xffff_fff0, 0x10), None);
    assert_eq!(range(0xffff_fff0, 0xf), Some((0xffff_fff0, 0xffff_ffff)));
}

#[test]
fn removed_values() {
    assert_eq!(
        removed_value(find("ID3D11Device", "CreateBuffer")),
        0x887a_0005
    );
    assert_eq!(removed_value(find("ID3D11DeviceContext", "Draw")), 0);
    assert_eq!(removed_value(find("ID3D11Device", "GetFeatureLevel")), 0);
}

#[test]
fn fuzz_bodies_survive_a_seeded_sweep() {
    let mut s = 0x9e37_79b9_7f4a_7c15u64;
    let mut buf = vec![0u8; 0x3000];
    for round in 0..sweep_rounds() {
        for b in buf.iter_mut() {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            *b = (s >> 24) as u8;
        }
        let len = 12 + (round as usize * 7) % (buf.len() - 12);
        if round % 3 == 0 {
            let p = pe(&["d2d1.dll", "kernel32.dll"], &["dcomp.dll"]);
            buf[12..12 + p.len().min(len - 12)].copy_from_slice(&p[..p.len().min(len - 12)]);
            buf[0..4].copy_from_slice(&0x40_0000u32.to_le_bytes());
        }
        fuzz_one(&buf[..len]);
    }
}

/// A slot the provider rewrites under the reader: seq is read n before the copy settles.
struct Rewritten {
    reads: std::cell::Cell<u32>,
    settles_at: u32,
}

impl Guest for Rewritten {
    fn read(&self, _addr: u32, out: &mut [u8]) -> Result<(), u32> {
        let n = self.reads.get();
        self.reads.set(n + 1);
        let seq = if n < self.settles_at { n } else { 9 };
        out.fill(0);
        out[..4].copy_from_slice(&seq.to_le_bytes());
        Ok(())
    }
}

#[test]
fn a_wait_slot_torn_by_a_rewrite_is_read_again_or_treated_as_stale() {
    let g = |settles_at| Rewritten {
        reads: std::cell::Cell::new(0),
        settles_at,
    };
    assert_eq!(wait_slot(&g(3), 0x10_0000, 0).map(|s| s.seq), Some(9));
    assert_eq!(wait_slot(&g(9), 0x10_0000, 0).map(|s| s.seq), Some(9));
    assert_eq!(wait_slot(&g(u32::MAX), 0x10_0000, 0), None);
}

/// D9N §6f step 0 (rev 2 H5): the faces read the contract's class column. Every Direct3D 9 row has
/// a class and an export; until S3 a Shim or I686Only row's export is still the plain crossing (S3
/// replaces those bodies with the shims and the i686 answers), so its body reaches PRIVATE_CALL.
#[test]
fn the_d9_class_column_is_read() {
    let g = render();
    let mut n = [0usize; 4];
    for m in METHODS.iter().filter(|m| m.id >= abi::methods::FIRST9) {
        let c = m.class().expect("every D3D9 row has a class");
        n[c as usize] += 1;
        let name = export_name(m);
        assert!(g.contains(&format!("\"_{name}:\"")), "{name} has no body");
    }
    assert_eq!(n[abi::Class::Shim as usize], 17);
    assert_eq!(n[abi::Class::I686Only as usize], 3);
    assert!(n[abi::Class::Setter as usize] >= 25);
    let dxgi_shims: Vec<(&str, &str)> = METHODS
        .iter()
        .filter(|m| m.id < abi::methods::FIRST9 && m.class().is_some())
        .map(|m| {
            assert_eq!(m.class(), Some(abi::Class::Shim));
            (m.iface, m.name)
        })
        .collect();
    assert_eq!(
        dxgi_shims,
        [
            ("IDXGIFactory", "CreateSwapChain"),
            ("IDXGISwapChain", "SetFullscreenState"),
            ("IDXGISwapChain", "ResizeTarget"),
            ("ID3D11Device", "CreateClassLinkage"),
        ]
    );
}
