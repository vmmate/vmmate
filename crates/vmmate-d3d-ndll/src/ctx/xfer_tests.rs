//! Crate tests of the transfer family: the update and box math, the guest-region allocator, the
//! read-ahead's eviction, Map/Unmap of a DYNAMIC buffer and a STAGING texture through the handlers
//! on an arena guest, and validate's faults leaving the stream untouched.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_d3d_w64abi::{NdllCallV2, methods::METHODS, ret_code};

use super::xfer_mem::{self, Region};
use super::*;
use crate::ctx::call::{self, Tails};
use crate::device::{Created, create_device};
use crate::exec::Drain;
use crate::guest::Arena;
use crate::objects::Texture;
use crate::resdesc::Tex;
use crate::slab::Slab;
use crate::table::{DomainState, TABLE};

const RGBA8: u32 = 28;
const BC1: u32 = 71;

fn tex2d(w: u32, h: u32, mips: u32, format: u32) -> ResInfo {
    let mut i = info_of(DIM_TEX2D);
    i.shape = Some(Shape {
        w,
        h,
        d: 1,
        mips,
        array: 1,
        format,
    });
    i.format = format;
    i
}

fn info_of(dim: u32) -> ResInfo {
    ResInfo {
        id: 1,
        dim,
        format: 0,
        samples: 1,
        mips: 1,
        slices: 1,
        cpu_read: false,
        mappable: false,
        shape: None,
        bind: 0,
        misc: 0,
        byte_width: 0,
        stride: 0,
        usage: 0,
        cpu: 0,
        backbuffer: false,
    }
}

fn bx(l: u32, t: u32, f: u32, r: u32, b: u32, k: u32) -> Box3 {
    Box3 {
        left: l,
        top: t,
        front: f,
        right: r,
        bottom: b,
        back: k,
    }
}

#[test]
fn update_lengths_are_com_rs_app_volume() {
    let t = tex2d(64, 64, 2, RGBA8);
    let len = |s, b: Option<Box3>, p, d| update_plan(&t, s, b.as_ref(), p, d).map(|p| p.len());
    assert_eq!(
        len(0, None, 0, 0),
        Some(64 * 4 * 64),
        "whole subresource, tight"
    );
    assert_eq!(len(0, Some(bx(0, 0, 0, 16, 8, 1)), 0, 0), Some(7 * 64 + 64));
    assert_eq!(
        len(0, Some(bx(0, 0, 0, 16, 8, 1)), 256, 0),
        Some(7 * 256 + 64)
    );
    assert_eq!(len(1, None, 0, 0), Some(32 * 4 * 32), "mip 1");
    assert_eq!(len(2, None, 0, 0), None, "no subresource 2");
    assert_eq!(
        len(1, Some(bx(0, 0, 0, 33, 1, 1)), 0, 0),
        None,
        "box past the mip"
    );
    assert_eq!(
        len(0, Some(bx(4, 4, 0, 4, 8, 1)), 0, 0),
        Some(3 * 4 + 4),
        "zero-width box: one texel a row, as com.rs (row_pitch's max(1))"
    );
    assert_eq!(
        len(0, Some(bx(0, 0, 0, 1, 64, 1)), u32::MAX, 0),
        None,
        "pitch past 4 GiB"
    );
    // block-compressed: 4x4 blocks of 8 bytes; a 2x2 mip is one block
    let c = tex2d(8, 8, 4, BC1);
    let clen = |s, b: Option<Box3>, p| update_plan(&c, s, b.as_ref(), p, 0).map(|p| p.len());
    assert_eq!(clen(0, Some(bx(0, 0, 0, 8, 8, 1)), 0), Some(16 + 16));
    assert_eq!(clen(0, Some(bx(0, 0, 0, 8, 8, 1)), 100), Some(100 + 16));
    assert_eq!(
        clen(2, Some(bx(0, 0, 0, 4, 4, 1)), 0),
        Some(8),
        "2x2 mip, block-aligned box"
    );
    // 3D: slices at the depth pitch
    let mut v = info_of(DIM_TEX3D);
    v.shape = Some(Shape {
        w: 8,
        h: 8,
        d: 4,
        mips: 1,
        array: 1,
        format: RGBA8,
    });
    let p = update_plan(&v, 0, Some(&bx(0, 0, 1, 8, 2, 3)), 0, 1000).unwrap();
    assert_eq!(p.len(), 1000 + 32 + 32);
    assert_eq!(
        update_plan(&v, 0, Some(&bx(0, 0, 0, 8, 8, 5)), 0, 0).map(|p| p.len()),
        None,
        "back past the depth"
    );
    // buffers: the box clamped to the buffer
    let mut b = info_of(DIM_BUFFER);
    b.byte_width = 100;
    assert_eq!(update_plan(&b, 0, None, 0, 0).map(|p| p.len()), Some(100));
    assert_eq!(
        update_plan(&b, 0, Some(&bx(10, 0, 0, 300, 1, 1)), 0, 0).map(|p| p.len()),
        Some(90)
    );
    assert!(update_plan(&b, 0, Some(&bx(100, 0, 0, 300, 1, 1)), 0, 0).is_none());
}

#[test]
fn deferred_update_len_is_deferred_rs() {
    let t = tex2d(64, 64, 1, RGBA8);
    // (d - 1) * depth + (h - 1) * row + last_row, raw pitches
    assert_eq!(
        deferred_update_len(&t, 0, Some(&bx(0, 0, 0, 16, 8, 1)), 256, 0),
        Some(7 * 256 + 64)
    );
    assert_eq!(
        deferred_update_len(&t, 0, None, 256, 0),
        Some(63 * 256 + 256)
    );
    assert_eq!(
        deferred_update_len(&t, 0, Some(&bx(0, 3, 0, 16, 3, 1)), 256, 0),
        Some(0)
    );
    assert_eq!(
        deferred_update_len(&t, 0, Some(&bx(0, 0, 0, 16, 2, 1)), u32::MAX, 0),
        None
    );
    let c = tex2d(16, 16, 1, BC1);
    assert_eq!(
        deferred_update_len(&c, 0, Some(&bx(0, 0, 0, 16, 9, 1)), 32, 0),
        Some(2 * 32 + 32),
        "rows by block"
    );
    let mut b = info_of(DIM_BUFFER);
    b.byte_width = 64;
    assert_eq!(deferred_update_len(&b, 0, None, 0, 0), Some(64));
    assert_eq!(
        deferred_update_len(&b, 0, Some(&bx(8, 0, 0, 4, 1, 1)), 0, 0),
        Some(0)
    );
}

#[test]
fn copy_boxes_follow_d3d11() {
    let t = tex2d(10, 10, 1, BC1);
    assert!(
        box_in_source(&t, 0, &bx(0, 0, 0, 12, 12, 1)),
        "up to the block-aligned extent"
    );
    assert!(!box_in_source(&t, 0, &bx(0, 0, 0, 13, 12, 1)));
    assert!(!box_in_source(&t, 0, &bx(4, 0, 0, 4, 4, 1)), "empty");
    assert!(
        !box_in_source(&t, 1, &bx(0, 0, 0, 4, 4, 1)),
        "no subresource 1"
    );
    let mut b = info_of(DIM_BUFFER);
    b.byte_width = 64;
    assert!(box_in_source(&b, 0, &bx(0, 0, 0, 64, 1, 1)));
    assert!(!box_in_source(&b, 0, &bx(0, 0, 0, 65, 1, 1)));
    assert!(!box_in_source(&b, 0, &bx(0, 0, 0, 8, 2, 1)));
    let e = gc::Box3 {
        right: 6,
        bottom: 6,
        back: 2,
        ..Default::default()
    };
    assert!(box_within(&bx(0, 0, 0, 8, 8, 9), &e, 4, false));
    assert!(!box_within(&bx(0, 0, 0, 8, 8, 3), &e, 4, true));
    assert!(!box_within(&bx(0, 0, 0, 9, 1, 1), &e, 4, false));
}

#[test]
fn guest_regions_are_carved_first_fit_and_coalesce() {
    let r = Region {
        base: 0xf000_0000,
        len: 0x1_0000,
        host: 0,
    };
    assert!(xfer_mem::attach(r));
    assert!(
        !xfer_mem::attach(Region {
            base: 0xf000_8000,
            len: 0x1_0000,
            host: 0
        }),
        "overlap"
    );
    let a = xfer_mem::alloc(r.base, 100, 256).unwrap();
    let b = xfer_mem::alloc(r.base, 0x4000, 0x4000).unwrap();
    assert_eq!(a, r.base);
    assert_eq!(b, r.base + 0x4000, "aligned");
    let c = xfer_mem::alloc(r.base, 0x100, 256).unwrap();
    assert_eq!(c, r.base + 0x100, "the gap before the aligned block");
    assert_eq!(xfer_mem::alloc(r.base, 0x1_0000, 256), None, "no room");
    xfer_mem::free(a, 100);
    xfer_mem::free(c, 0x100);
    xfer_mem::free(b, 0x4000);
    assert_eq!(xfer_mem::free_bytes(r.base), 0x1_0000);
    assert_eq!(
        xfer_mem::alloc(r.base, 0x1_0000, 256),
        Some(r.base),
        "coalesced"
    );
    xfer_mem::detach(r);
}

// ---- a device on the process table, an arena guest per test

const TAILS: Tails = Tails {
    wait: 0x5000_0000,
    av: 0x5000_0010,
    wake: 0x5000_0020,
    tls: [1, 2],
    slots: 0x10_1000,
};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Rig {
    g: Arena,
    dev: Created,
    base: u32,
}

impl Rig {
    fn new() -> Rig {
        Rig::with_opts(false, true)
    }

    fn with_opts(caps11_next: bool, with_context: bool) -> Rig {
        call::set_tails(TAILS);
        let base = 0x2000_0000 + NEXT.fetch_add(1, Ordering::Relaxed) * 0x100_0000;
        let g = Arena::new(base, 0x40_0000);
        let dir = (0..200).map(|i| 0x7000_0000 + 4 * i).collect();
        let slab = Arc::new(Mutex::new(Slab::new(base + 0x3000, 0x3_d000, dir).unwrap()));
        let dev = create_device(&TABLE, &g, &slab, &Drain, 0xb000, 0, with_context).unwrap();
        let r = Rig { g, dev, base };
        let dynpool = Region {
            base: base + 0x20_0000,
            len: 0x10_0000,
            host: r.g.host(base + 0x20_0000) as usize,
        };
        let readback = Region {
            base: base + 0x10_0000,
            len: 0x10_0000,
            host: r.g.host(base + 0x10_0000) as usize,
        };
        r.with(|w| {
            // SAFETY: the arena's memory lives as long as the rig (the regions are detached when
            // the test's device is dropped with the process; nothing maps after the test).
            assert!(unsafe { w.dev.xfer.attach(dynpool, readback, 0xb000, caps11_next) });
        });
        r
    }

    fn with<R>(&self, f: impl FnOnce(&mut World<'_>) -> R) -> R {
        let d = TABLE.peek(self.dev.device).unwrap().domain;
        let mut gd = TABLE.lock(d);
        let (st, objs) = gd.split();
        let DomainState::Device(st) = st else {
            panic!("not a device")
        };
        let mut w = World::of(st, objs).unwrap();
        f(&mut w)
    }

    fn at(&self, off: u32) -> u32 {
        self.base + off
    }

    fn words(&self, off: u32, w: &[u32]) {
        let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        self.g.poke(self.at(off), &b);
    }

    /// A buffer (size, usage, bind, cpu) with initial bytes fill.
    fn buffer(&self, size: u32, usage: u32, bind: u32, cpu: u32, fill: u8) -> u32 {
        self.words(0x4_0000, &[size, usage, bind, cpu, 0, 0]);
        self.words(0x4_0100, &[self.at(0x5_0000), 0, 0]);
        self.g.poke(self.at(0x5_0000), &vec![fill; size as usize]);
        let out = self.at(0x4_0200);
        let rc = crate::resource::create_buffer(
            &TABLE,
            &self.g,
            self.dev.device,
            self.at(0x4_0000),
            self.at(0x4_0100),
            out,
        );
        assert_eq!(rc, Ok(hr::S_OK));
        self.g.peek_u32(out)
    }

    /// A w x h RGBA8 2D texture (one mip), initial rows of bytes i * 4 + row.
    fn texture(&self, w: u32, h: u32, usage: u32, bind: u32, cpu: u32) -> u32 {
        self.words(0x4_0000, &[w, h, 1, 1, RGBA8, 1, 0, usage, bind, cpu, 0]);
        self.words(0x4_0100, &[self.at(0x5_0000), w * 4, 0]);
        let data: Vec<u8> = (0..w * 4 * h).map(|i| (i % 251) as u8).collect();
        self.g.poke(self.at(0x5_0000), &data);
        let out = self.at(0x4_0200);
        let rc = crate::resource::create_texture(
            &TABLE,
            &self.g,
            self.dev.device,
            2,
            self.at(0x4_0000),
            self.at(0x4_0100),
            out,
        );
        assert_eq!(rc, Ok(hr::S_OK));
        self.g.peek_u32(out)
    }

    fn handle(&self, face: u32) -> Handle {
        Handle(self.g.peek_u32(face + 8))
    }

    /// Calls context method name with args the way the dispatcher does: (ret_code, eax, call).
    fn call(&self, name: &str, args: &[u32]) -> (u32, u32, NdllCallV2) {
        let id = METHODS
            .iter()
            .position(|m| m.iface.starts_with("ID3D11DeviceContext") && m.name == name)
            .unwrap() as u16;
        let esp = self.at(0x800);
        let mut w = vec![self.dev.context.unwrap().1];
        w.extend_from_slice(args);
        self.words(0x804, &w);
        let mut c = NdllCallV2 {
            teb32: u64::from(self.base),
            esp: u64::from(esp),
            ..Default::default()
        };
        let rc = super::super::methods::call(&self.g, id, &mut c, false).unwrap();
        (rc, c.eax, c)
    }

    fn commands(&self) -> u64 {
        self.with(|w| w.rec.stats().commands)
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors D3D11_TEXTURE2D_DESC fields for test fixtures"
    )]
    fn try_texture(
        &self,
        w: u32,
        h: u32,
        mips: u32,
        format: u32,
        usage: u32,
        bind: u32,
        cpu: u32,
        init: Option<&[u8]>,
    ) -> Result<u32, u32> {
        self.words(
            0x4_0000,
            &[w, h, mips, 1, format, 1, 0, usage, bind, cpu, 0],
        );
        let init_ptr = match init {
            Some(bytes) => {
                let row = crate::format::row_pitch(format, w);
                self.g.poke(self.at(0x5_0000), bytes);
                self.words(0x4_0100, &[self.at(0x5_0000), row, 0]);
                self.at(0x4_0100)
            }
            None => 0,
        };
        let out = self.at(0x4_0200);
        let rc = crate::resource::create_texture(
            &TABLE,
            &self.g,
            self.dev.device,
            2,
            self.at(0x4_0000),
            init_ptr,
            out,
        )
        .unwrap();
        if rc == hr::S_OK {
            Ok(self.g.peek_u32(out))
        } else {
            Err(rc)
        }
    }

    /// Calls an ID3D11Device3 method through `ctx::methods::call` with `this = device_face`.
    fn call_dev3(&self, name: &str, args: &[u32]) -> (u32, u32, NdllCallV2) {
        let id = METHODS
            .iter()
            .position(|m| m.iface == "ID3D11Device3" && m.name == name)
            .unwrap() as u16;
        let esp = self.at(0x800);
        let mut w = vec![self.dev.device_face];
        w.extend_from_slice(args);
        self.words(0x804, &w);
        let mut c = NdllCallV2 {
            teb32: u64::from(self.base),
            esp: u64::from(esp),
            ..Default::default()
        };
        let rc = super::super::methods::call(&self.g, id, &mut c, false).unwrap();
        (rc, c.eax, c)
    }

    fn recorded_ops(&self, f: impl FnOnce()) -> Vec<crate::recorder::TestOp> {
        let n = self.with(|w| w.rec.test_ops.len());
        f();
        self.with(|w| w.rec.test_ops[n..].to_vec())
    }

    fn res_id(&self, face: u32) -> u32 {
        let h = self.handle(face);
        self.with(|w| resource_info(&w.objs, Some(h)).id)
    }

    fn public_count(&self, face: u32) -> u32 {
        let count_addr = self.g.peek_u32(face + 4);
        self.g.peek_u32(count_addr)
    }
}

#[test]
fn map_of_a_dynamic_buffer_is_its_region_in_the_guest_pool() {
    let r = Rig::new();
    let face = r.buffer(64 << 10, USAGE_DYNAMIC, 0x1, CPU_WRITE, 7);
    let h = r.handle(face);
    let id = r.with(|w| {
        let Some(Obj::Buffer(b)) = w.objs.get(h, Kind::Buffer) else {
            panic!()
        };
        let (id, desc) = (b.id, b.desc);
        let dm = DynMem::new(
            id,
            (desc.size as usize).next_multiple_of(gc::BUFFER_MEMORY_ALIGN as usize),
            None,
        );
        let Some(Obj::Buffer(b)) = w.objs.get_mut(h, Kind::Buffer) else {
            panic!()
        };
        b.ctx.dynamic = Some(dm);
        id
    });
    let out = r.at(0x4_0300);
    let (rc, eax, _) = r.call("Map", &[face, 0, MAP_WRITE_DISCARD, 0, out]);
    assert_eq!((rc, eax), (ret_code::RETURN, hr::S_OK));
    let data = r.g.peek_u32(out);
    assert!(
        (r.at(0x20_0000)..r.at(0x30_0000)).contains(&data),
        "in the dynamic pool region"
    );
    assert_eq!(
        r.g.host(data) % gc::BUFFER_MEMORY_ALIGN,
        0,
        "the executor's address is page-aligned (the guest's too where guest memory is host memory)"
    );
    assert_eq!(r.g.peek_u32(out + 4), 64 << 10, "RowPitch");
    assert_eq!(
        r.g.peek(data, 4),
        vec![7; 4],
        "the first map starts from the contents"
    );
    let host = r.with(|w| match w.objs.get(h, Kind::Buffer) {
        Some(Obj::Buffer(b)) => b.ctx.dynamic.as_ref().unwrap().current().unwrap() as usize,
        _ => 0,
    });
    assert_eq!(
        host as u64,
        r.g.host(data),
        "the executor reads where the app writes"
    );
    r.g.poke(data, &[1, 2, 3, 4]);
    let before = r.commands();
    assert_eq!(r.call("Unmap", &[face, 0]).0, ret_code::RETURN);
    let supports = r.with(|w| w.rec.supports_buffer_memory());
    assert_eq!(
        r.commands() > before,
        supports,
        "BufferMemory on the first Unmap"
    );
    let (_, eax, _) = r.call("Map", &[face, 0, MAP_WRITE_DISCARD, 0, out]);
    assert_eq!(eax, hr::S_OK);
    assert_ne!(r.g.peek_u32(out), data, "DISCARD renames");
    let second = r.g.peek_u32(out);
    let (_, eax, _) = r.call("Map", &[face, 0, MAP_WRITE_NO_OVERWRITE, 0, out]);
    assert_eq!(
        (eax, r.g.peek_u32(out)),
        (hr::S_OK, second),
        "NO_OVERWRITE keeps the region"
    );
    let _ = id;
    let left = xfer_mem::free_bytes(r.at(0x20_0000));
    r.with(|w| {
        let Some(Obj::Buffer(b)) = w.objs.get_mut(h, Kind::Buffer) else {
            panic!()
        };
        let mut st = std::mem::take(&mut b.ctx);
        st.retire(&mut w.dev.xfer, w.rec);
        w.rec.flush();
    });
    assert!(
        xfer_mem::free_bytes(r.at(0x20_0000)) >= left,
        "regions go back once retired"
    );
}

#[test]
fn map_of_a_staging_texture_copies_through_the_readback_region() {
    let r = Rig::new();
    let face = r.texture(
        16,
        4,
        crate::resdesc::USAGE_STAGING,
        0,
        CPU_READ | CPU_WRITE,
    );
    let h = r.handle(face);
    let out = r.at(0x4_0300);
    let (rc, eax, _) = r.call("Map", &[face, 0, MAP_READ, 0, out]);
    assert_eq!((rc, eax), (ret_code::RETURN, hr::S_OK));
    let data = r.g.peek_u32(out);
    assert!(
        (r.at(0x10_0000)..r.at(0x20_0000)).contains(&data),
        "in the readback region"
    );
    assert_eq!((r.g.peek_u32(out + 4), r.g.peek_u32(out + 8)), (64, 256));
    let shadow = r.with(|w| match w.objs.get(h, Kind::Texture2D) {
        Some(Obj::Texture(t)) => t.shadow.clone(),
        _ => Vec::new(),
    });
    assert_eq!(r.g.peek(data, 256), shadow, "the app sees the shadow");
    assert_eq!(r.call("Unmap", &[face, 0]).0, ret_code::RETURN);
    assert_eq!(
        xfer_mem::free_bytes(r.at(0x10_0000)),
        0x10_0000,
        "the block is freed"
    );
    // WRITE: the app's bytes reach the shadow and the GPU at Unmap
    let (_, eax, _) = r.call("Map", &[face, 0, MAP_WRITE, 0, out]);
    assert_eq!(eax, hr::S_OK);
    let data = r.g.peek_u32(out);
    r.g.poke(data + 64, &[0xab; 64]);
    let ops = r.with(|w| w.rec.test_ops.len());
    assert_eq!(r.call("Unmap", &[face, 0]).0, ret_code::RETURN);
    let (id, row1, op) = r.with(|w| match w.objs.get(h, Kind::Texture2D) {
        Some(Obj::Texture(t)) => (
            t.id,
            t.shadow[64..128].to_vec(),
            w.rec.test_ops.get(ops).cloned(),
        ),
        _ => panic!(),
    });
    assert_eq!(row1, vec![0xab; 64]);
    assert!(
        matches!(op, Some(crate::recorder::TestOp::Update(i, 0, None, _)) if i == id),
        "{op:?}"
    );
    // a map type the usage does not allow, and a bad subresource
    let (_, eax, _) = r.call("Map", &[face, 0, MAP_WRITE_DISCARD, 0, out]);
    assert_eq!(eax, hr::E_INVALIDARG);
    let (_, eax, _) = r.call("Map", &[face, 5, MAP_READ, 0, out]);
    assert_eq!(eax, hr::E_INVALIDARG);
}

#[test]
fn a_read_only_mapped_out_pointer_faults_before_anything_maps() {
    let r = Rig::new();
    let face = r.texture(16, 4, crate::resdesc::USAGE_STAGING, 0, CPU_READ);
    let out = r.at(0x3_0000 + 0x10_0000 - 0x10);
    r.g.protect(out, 16);
    let (rc, _, c) = r.call("Map", &[face, 0, MAP_READ, 0, out]);
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
    assert_eq!(
        xfer_mem::free_bytes(r.at(0x10_0000)),
        0x10_0000,
        "nothing mapped"
    );
    let (_, eax, _) = r.call("Unmap", &[face, 0]);
    assert_eq!(eax, 0);
}

#[test]
fn a_fault_in_an_update_source_records_nothing() {
    let r = Rig::new();
    let face = r.buffer(256, USAGE_DEFAULT, 0x1, 0, 0);
    let h = r.handle(face);
    let src = r.at(0x30_0000);
    r.g.poke(src, &[9; 0x1000]);
    r.g.unmap(src + 0x1000, 0x1000);
    let before = r.commands();
    // bytes 0xf80..0x1080 of the source: the last 0x80 are unmapped
    let (rc, _, c) = r.call("UpdateSubresource", &[face, 0, 0, src + 0xf80, 0, 0]);
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
    assert_eq!(r.commands(), before, "nothing recorded");
    let shadow = |r: &Rig| {
        r.with(|w| match w.objs.get(h, Kind::Buffer) {
            Some(Obj::Buffer(b)) => b.shadow.clone(),
            _ => Vec::new(),
        })
    };
    assert_eq!(shadow(&r), vec![0; 256]);
    // a box inside the mapped bytes: copied, recorded, kept in the shadow
    let b = r.at(0x4_0400);
    r.words(0x4_0400, &[16, 0, 0, 48, 1, 1]);
    let ops = r.with(|w| w.rec.test_ops.len());
    assert_eq!(
        r.call("UpdateSubresource", &[face, 0, b, src, 0, 0]).0,
        ret_code::RETURN
    );
    let s = shadow(&r);
    assert_eq!((&s[16..48], s[15], s[48]), (&[9u8; 32][..], 0, 0));
    let id = r.with(|w| match w.objs.get(h, Kind::Buffer) {
        Some(Obj::Buffer(b)) => b.id,
        _ => 0,
    });
    let op = r.with(|w| w.rec.test_ops.get(ops).cloned());
    assert_eq!(
        op,
        Some(crate::recorder::TestOp::UpdateBuffer(id, 16, vec![9; 16]))
    );
}

#[test]
fn copies_issue_read_aheads_and_evict_the_least_recent() {
    let r = Rig::new();
    let src = r.texture(16, 4, USAGE_DEFAULT, 0x8, 0);
    let dsts: Vec<u32> = (0..READ_AHEAD_ENTRIES + 1)
        .map(|_| r.texture(16, 4, crate::resdesc::USAGE_STAGING, 0, CPU_READ))
        .collect();
    if !r.with(|w| w.rec.supports_readback_memory()) {
        return;
    }
    for d in &dsts {
        assert_eq!(r.call("CopyResource", &[*d, src]).0, ret_code::RETURN);
    }
    let ids: Vec<u32> = dsts
        .iter()
        .map(|d| r.with(|w| resource_info(&w.objs, Some(r.handle(*d))).id))
        .collect();
    r.with(|w| {
        let e = &w.dev.xfer.ahead.entries;
        assert_eq!(e.len(), READ_AHEAD_ENTRIES);
        assert!(!e.contains_key(&(ids[0], 0)), "the oldest went");
        assert!(e.contains_key(&(ids[READ_AHEAD_ENTRIES], 0)));
    });
    // the drain completes fences at submission: a Map(READ) takes the read-ahead
    let out = r.at(0x4_0300);
    let last = *dsts.last().unwrap();
    let (rc, eax, _) = r.call("Map", &[last, 0, MAP_READ, 0, out]);
    assert_eq!((rc, eax), (ret_code::RETURN, hr::S_OK));
    r.with(|w| {
        let a = &w.dev.xfer.ahead.entries[&(ids[READ_AHEAD_ENTRIES], 0)];
        assert_eq!(a.fence, 0, "consumed");
    });
}

#[test]
fn staging_texture_objects_can_be_built_by_hand() {
    // the shape and shadow geometry World-level code relies on
    let r = Rig::new();
    let (h, t) = r.with(|w| {
        let id = w.rec.create_texture2d(Default::default(), &[]);
        let desc = Tex {
            dims: 2,
            width: 8,
            height: 2,
            depth: 1,
            mips: 1,
            array: 1,
            format: RGBA8,
            samples: 1,
            usage: 3,
            cpu: CPU_READ,
            ..Default::default()
        };
        let obj = Obj::Texture(Box::new(Texture {
            id,
            desc,
            pitch: 32,
            backbuffer: false,
            shadow: vec![5; 64],
            ctx: Default::default(),
        }));
        let h = w
            .objs
            .alloc(Kind::Texture2D, obj, Default::default())
            .unwrap();
        (h, resource_info(&w.objs, Some(h)))
    });
    assert_eq!((t.dim, t.cpu_read, t.mappable), (DIM_TEX2D, true, true));
    assert_eq!(t.shape.unwrap().sub(0).row_bytes, 32);
    r.with(|w| {
        assert_eq!(
            with_shadow(&mut w.objs, h, |d, p, _, rows| (d.len(), p, rows)),
            Some((64, 32, 2))
        );
    });
}

#[test]
fn a_heap_outlives_its_last_detach_while_a_dynamic_range_is_live() {
    let page = crate::dynpool::PAGE;
    let mut mem = vec![0u8; 4 * page + page];
    let host = (mem.as_mut_ptr() as usize).next_multiple_of(page);
    let r = Region {
        base: 0xe000_0000,
        len: 4 * page as u32,
        host,
    };
    assert!(xfer_mem::attach(r));
    let live = xfer_mem::dyn_alloc(r, page).unwrap();
    xfer_mem::detach(r);
    assert!(xfer_mem::attach(r), "attached again: the same heap");
    assert_eq!(
        xfer_mem::free_bytes(r.base),
        3 * page as u64,
        "the retired range is still taken"
    );
    let rest = xfer_mem::dyn_alloc(r, 3 * page).unwrap();
    assert!(xfer_mem::dyn_alloc(r, page).is_none(), "full");
    drop(live);
    assert_eq!(
        xfer_mem::free_bytes(r.base),
        page as u64,
        "the late free went back to the heap in use"
    );
    xfer_mem::detach(r);
    assert_eq!(xfer_mem::free_bytes(r.base), page as u64, "kept for rest");
    drop(rest);
    assert_eq!(xfer_mem::free_bytes(r.base), 0, "gone with its last range");
    assert!(xfer_mem::attach(r), "a fresh heap");
    assert_eq!(xfer_mem::free_bytes(r.base), 4 * page as u64);
    xfer_mem::detach(r);
    drop(mem);
}

#[test]
fn a_device_whose_attach_failed_detaches_only_what_attached() {
    let other = Region {
        base: 0xe100_0000,
        len: 0x1_0000,
        host: 0,
    };
    let readback = Region {
        base: 0xe200_0000,
        len: 0x1_0000,
        host: 0,
    };
    assert!(xfer_mem::attach(other));
    let r = Rig::new();
    r.with(|w| {
        let mut x = Xfer::default();
        let overlap = Region {
            len: 0x2_0000,
            ..other
        };
        // SAFETY: nothing maps from these regions (the test only attaches and retires).
        assert!(!unsafe { x.attach(overlap, readback, 0xb000, false) });
        assert_eq!((x.dynpool, x.readback), (Region::default(), readback));
        x.retire(w.rec);
    });
    assert_eq!(xfer_mem::free_bytes(other.base), 0x1_0000, "still attached");
    assert_eq!(xfer_mem::free_bytes(readback.base), 0, "detached");
    xfer_mem::detach(other);
    assert_eq!(xfer_mem::free_bytes(other.base), 0);
}

#[test]
fn a_second_map_whose_open_block_faults_changes_nothing() {
    let r = Rig::new();
    let face = r.texture(
        16,
        4,
        crate::resdesc::USAGE_STAGING,
        0,
        CPU_READ | CPU_WRITE,
    );
    let out = r.at(0x4_0300);
    let (_, eax, _) = r.call("Map", &[face, 0, MAP_WRITE, 0, out]);
    assert_eq!(eax, hr::S_OK);
    let data = r.g.peek_u32(out);
    r.g.unmap(data, 256);
    let before = (r.commands(), r.with(|w| w.dev.xfer.maps.len()));
    let (rc, _, c) = r.call("Map", &[face, 0, MAP_READ, 0, out]);
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
    assert_eq!(
        (r.commands(), r.with(|w| w.dev.xfer.maps.len())),
        before,
        "nothing read back, the first map kept"
    );
    let block = r.with(|w| w.dev.xfer.maps.first().and_then(|m| m.block));
    assert_eq!(block.map(|b| b.0), Some(data));
}

/// Runs f with VMMATE_D3D_UPD_FAST forced to fast on this thread.
fn with_upd_fast<R>(fast: bool, f: impl FnOnce() -> R) -> R {
    let t = &crate::ctx::xfer_methods::UPD_FAST_TEST;
    t.with(|c| c.set(Some(fast)));
    let r = f();
    t.with(|c| c.set(None));
    r
}

fn shadow_of(r: &Rig, face: u32) -> Vec<u8> {
    let h = r.handle(face);
    r.with(|w| match w.objs.get(h, w.objs.kind(h).unwrap()) {
        Some(Obj::Buffer(b)) => b.shadow.clone(),
        Some(Obj::Texture(t)) => t.shadow.clone(),
        _ => Vec::new(),
    })
}

/// The recorder ops, commands and shadows of buffer and texture updates (whole, boxed, over
/// UPD_FAST_MAX, and a short one after a long one through the grown scratch) in one arm.
fn update_trace(fast: bool) -> (Vec<crate::recorder::TestOp>, u64, Vec<Vec<u8>>) {
    with_upd_fast(fast, || {
        let r = Rig::new();
        let cb = r.buffer(256, USAGE_DEFAULT, 0x4, 0, 0);
        let small = r.texture(16, 4, USAGE_DEFAULT, 0x8, 0);
        let big = r.texture(64, 32, USAGE_DEFAULT, 0x8, 0);
        let src = r.at(0x30_0000);
        let pattern: Vec<u8> = (0..0x4000u32).map(|i| (i * 7 % 253) as u8).collect();
        r.g.poke(src, &pattern);
        let (ops0, cmds0) = (r.with(|w| w.rec.test_ops.len()), r.commands());
        let b = r.at(0x4_0400);
        r.words(0x4_0400, &[16, 0, 0, 48, 1, 1]);
        let calls: [(u32, u32, u32); 5] = [
            (cb, 0, 0),
            (big, 0, 256),
            (cb, b, 0),
            (small, 0, 64),
            (cb, 0, 0),
        ];
        for (i, (face, bx, pitch)) in calls.into_iter().enumerate() {
            let at = src + 0x10 * i as u32;
            assert_eq!(
                r.call("UpdateSubresource", &[face, 0, bx, at, pitch, 0]).0,
                ret_code::RETURN,
                "call {i}"
            );
        }
        let ops = r.with(|w| w.rec.test_ops[ops0..].to_vec());
        let shadows = [cb, small, big].map(|f| shadow_of(&r, f)).to_vec();
        (ops, r.commands() - cmds0, shadows)
    })
}

#[test]
fn updates_record_the_same_stream_in_both_arms_of_the_fast_switch() {
    let (on, off) = (update_trace(true), update_trace(false));
    assert_eq!(on.0.len(), 5, "{:?}", on.0);
    assert_eq!(on, off);
    let src: Vec<u8> = (0..0x4000u32).map(|i| (i * 7 % 253) as u8).collect();
    // the last whole update of the constant buffer, read from 0x40, after the 8 KB texture
    // update grew the scratch: exactly its own 256 bytes
    assert_eq!(on.2[0], src[0x40..0x140]);
    let small: Vec<u8> = (0..4)
        .flat_map(|r| src[0x30 + r * 64..][..64].to_vec())
        .collect();
    assert_eq!(on.2[1], small);
    let big: Vec<u8> = (0..32)
        .flat_map(|r| src[0x10 + r * 256..][..256].to_vec())
        .collect();
    assert_eq!(on.2[2], big);
}

#[test]
fn a_fault_in_an_update_source_records_nothing_in_either_arm() {
    for fast in [true, false] {
        with_upd_fast(fast, || {
            let r = Rig::new();
            let face = r.buffer(256, USAGE_DEFAULT, 0x4, 0, 0);
            let tex = r.texture(64, 32, USAGE_DEFAULT, 0x8, 0);
            let src = r.at(0x30_0000);
            r.g.poke(src, &[9; 0x1000]);
            r.g.unmap(src + 0x1000, 0x1000);
            let before = r.commands();
            for (f, at) in [(face, src + 0xf80), (tex, src)] {
                let (rc, _, c) = r.call("UpdateSubresource", &[f, 0, 0, at, 0, 0]);
                assert_eq!(
                    (rc, c.target),
                    (ret_code::TAIL, u64::from(TAILS.av)),
                    "fast {fast}"
                );
            }
            assert_eq!(r.commands(), before, "nothing recorded, fast {fast}");
            assert_eq!(shadow_of(&r, face), vec![0; 256]);
            // the context is usable after a fault taken under the lock
            r.g.poke(src, &[5; 256]);
            assert_eq!(
                r.call("UpdateSubresource", &[face, 0, 0, src, 0, 0]).0,
                ret_code::RETURN
            );
            assert_eq!(shadow_of(&r, face), vec![5; 256]);
        });
    }
}

/// Runs f with VMMATE_D3D_UPD_DIRECT forced on this thread.
fn with_upd_direct<R>(direct: bool, f: impl FnOnce() -> R) -> R {
    let t = &crate::ctx::xfer_methods::UPD_DIRECT_TEST;
    t.with(|c| c.set(Some(direct)));
    let r = f();
    t.with(|c| c.set(None));
    r
}

/// The recorder's own copy of inline constant buffer face.
fn inline_of(r: &Rig, face: u32) -> Vec<u8> {
    let h = r.handle(face);
    r.with(|w| {
        let id = crate::ctx::xfer::resource_info(&w.objs, Some(h)).id;
        assert!(w.rec.is_inline(id), "an inline constant buffer");
        w.rec.inline_bytes(id, 0, usize::MAX).to_vec()
    })
}

#[test]
fn updates_record_the_same_stream_in_both_arms_of_the_direct_switch() {
    let on = with_upd_direct(true, || update_trace(true));
    let off = with_upd_direct(false, || update_trace(true));
    assert_eq!(on.0.len(), 5, "{:?}", on.0);
    assert_eq!(on, off);
}

#[test]
fn a_direct_update_lands_once_in_the_inline_copy_and_the_shadow_without_the_scratch() {
    for direct in [true, false] {
        // a fresh thread: the scratch starts empty
        std::thread::spawn(move || {
            with_upd_fast(true, || {
                with_upd_direct(direct, || {
                    let r = Rig::new();
                    let cb = r.buffer(256, USAGE_DEFAULT, 0x4, 0, 0);
                    let src = r.at(0x30_0000);
                    let pattern: Vec<u8> = (0..0x200u32).map(|i| (i * 13 % 251) as u8).collect();
                    r.g.poke(src, &pattern);
                    let b = r.at(0x4_0400);
                    r.words(0x4_0400, &[32, 0, 0, 96, 1, 1]);
                    for (bx, at) in [(0, src), (b, src + 0x100)] {
                        let (rc, _, _) = r.call("UpdateSubresource", &[cb, 0, bx, at, 0, 0]);
                        assert_eq!(rc, ret_code::RETURN, "direct {direct}");
                    }
                    let mut want = pattern[..256].to_vec();
                    want[32..96].copy_from_slice(&pattern[0x100..0x140]);
                    assert_eq!(inline_of(&r, cb), want, "direct {direct}");
                    assert_eq!(shadow_of(&r, cb), want, "direct {direct}");
                    let scratch = crate::ctx::xfer_methods::SCRATCH.with(|s| s.borrow().len());
                    assert_eq!(scratch, if direct { 0 } else { 256 }, "direct {direct}");
                })
            })
        })
        .join()
        .unwrap();
    }
}

#[test]
fn a_fault_in_a_direct_update_leaves_the_shadow_and_records_no_command() {
    with_upd_fast(true, || {
        with_upd_direct(true, || {
            let r = Rig::new();
            let cb = r.buffer(256, USAGE_DEFAULT, 0x4, 0, 0);
            let src = r.at(0x30_0000);
            r.g.poke(src, &[3; 0x1000]);
            r.g.unmap(src + 0x1000, 0x1000);
            assert_eq!(
                r.call("UpdateSubresource", &[cb, 0, 0, src, 0, 0]).0,
                ret_code::RETURN
            );
            let before = r.commands();
            let (rc, _, c) = r.call("UpdateSubresource", &[cb, 0, 0, src + 0xf80, 0, 0]);
            assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
            assert_eq!(r.commands(), before);
            assert_eq!(shadow_of(&r, cb), vec![3; 256]);
            // what the recorder holds is what the next draw sends; the test guest writes
            // nothing before it faults
            assert_eq!(inline_of(&r, cb), vec![3; 256]);
        })
    })
}

#[test]
fn a_buffer_the_cpu_reads_or_a_vertex_buffer_takes_the_scratch_path() {
    with_upd_fast(true, || {
        with_upd_direct(true, || {
            let r = Rig::new();
            let vb = r.buffer(256, USAGE_DEFAULT, 0x1, 0, 0);
            let src = r.at(0x30_0000);
            r.g.poke(src, &[7; 256]);
            let before = r.commands();
            assert_eq!(
                r.call("UpdateSubresource", &[vb, 0, 0, src, 0, 0]).0,
                ret_code::RETURN
            );
            assert!(
                r.commands() > before,
                "a vertex buffer's update is a command"
            );
        })
    })
}

/// Port of caps11_tests.rs::default_textures_map_null_and_take_write_and_read:
/// default SRV texture with CPU access requires `caps11_next`, maps with a null pointer, takes
/// WriteToSubresource and ReadFromSubresource (implicit and explicit), ignores a bad box, uploads
/// on Unmap, and refuses staging null maps.
#[test]
fn default_textures_map_null_and_take_write_and_read() {
    use crate::recorder::TestOp;
    use crate::resdesc::{BIND_SRV, USAGE_STAGING};

    let rw = CPU_READ | CPU_WRITE;
    let cur = Rig::with_opts(false, true);
    assert_eq!(
        cur.try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_SRV, rw, None),
        Err(hr::E_INVALIDARG),
        "caps11 current refuses default texture with CPU access"
    );

    let r = Rig::with_opts(true, true);
    let t = r
        .try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_SRV, rw, None)
        .expect("default texture with CPU access");
    assert_eq!(
        r.try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_RTV, rw, None),
        Err(hr::E_INVALIDARG),
        "render targets keep the old rules"
    );

    let src: Vec<u8> = (0u8..16).collect(); // 2x2 texels, row pitch 8
    let src_addr = r.at(0x6_0000);
    let dst_addr = r.at(0x6_0100);
    let box_addr = r.at(0x6_0200);
    let bad_box_addr = r.at(0x6_0220);
    r.g.poke(src_addr, &src);
    r.words(0x6_0200, &[1, 1, 0, 3, 3, 1]);
    r.words(0x6_0220, &[1, 1, 0, 5, 3, 1]);

    // not mapped: implicit map, write and unmap
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, box_addr, src_addr, 8, 16])
            .0,
        ret_code::RETURN
    );
    assert!(
        r.with(|w| w.dev.xfer.maps.is_empty()),
        "implicit map cleaned up"
    );

    // explicit null Map(READ_WRITE)
    assert_eq!(
        r.call("Map", &[t, 0, MAP_READ_WRITE, 0, 0]).1,
        hr::S_OK,
        "map with a null pointer"
    );
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, box_addr, src_addr, 8, 16])
            .0,
        ret_code::RETURN
    );
    r.g.poke(dst_addr, &[0u8; 16]);
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 8, 16, t, 0, box_addr])
            .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 16), src);

    // a box off the subresource reads nothing
    r.g.poke(dst_addr, &[0xaau8; 16]);
    assert_eq!(
        r.call_dev3(
            "ReadFromSubresource",
            &[dst_addr, 8, 16, t, 0, bad_box_addr]
        )
        .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 16), vec![0xaa; 16]);

    // Unmap uploads the whole subresource
    let tid = r.res_id(t);
    let ops = r.recorded_ops(|| {
        assert_eq!(r.call("Unmap", &[t, 0]).0, ret_code::RETURN);
    });
    let [TestOp::Update(i, 0, None, _)] = ops.as_slice() else {
        panic!("{ops:?}");
    };
    assert_eq!(*i, tid);
    // the texels landed at (1,1)..(3,3) of the shadow Unmap uploads (Drain runs no command, so a later READ map
    // reads zeros back; the live --d3d11-rwsub check reads the GPU's copy)
    let mut want = vec![0u8; 64];
    want[20..28].copy_from_slice(&src[..8]);
    want[36..44].copy_from_slice(&src[8..]);
    let th = r.handle(t);
    let shadow = r.with(|w| with_shadow(&mut w.objs, th, |d, _, _, _| d.to_vec()));
    assert_eq!(shadow, Some(want));

    // a staging texture never maps with a null pointer
    let st = r
        .try_texture(4, 4, 1, RGBA8, USAGE_STAGING, 0, rw, None)
        .expect("staging");
    assert_eq!(r.call("Map", &[st, 0, MAP_READ, 0, 0]).1, hr::E_INVALIDARG);
}

/// Port of caps11_tests.rs::default_texture_write_and_read_on_a_mip_and_by_map_type:
/// subresource != 0, null MAP_WRITE direct upload + no-op Read + empty Unmap, implicit boxed
/// Write recording exact TestOps, and null MAP_READ refusing writes.
#[test]
fn default_texture_write_and_read_on_a_mip_and_by_map_type() {
    use crate::recorder::TestOp;
    use crate::resdesc::BIND_SRV;

    let r = Rig::with_opts(true, true);
    let t = r
        .try_texture(
            4,
            4,
            2,
            RGBA8,
            USAGE_DEFAULT,
            BIND_SRV,
            CPU_READ | CPU_WRITE,
            None,
        )
        .expect("2-mip default texture");
    let tid = r.res_id(t);

    let src: Vec<u8> = (1u8..=16).collect(); // mip 1: 2x2 texels, row pitch 8
    let src_addr = r.at(0x6_0000);
    let dst_addr = r.at(0x6_0100);
    let box_addr = r.at(0x6_0200);
    r.g.poke(src_addr, &src);

    assert_eq!(r.call("Map", &[t, 1, MAP_WRITE, 0, 0]).1, hr::S_OK);
    let whole = gc::Box3 {
        left: 0,
        top: 0,
        front: 0,
        right: 2,
        bottom: 2,
        back: 1,
    };
    let ops = r.recorded_ops(|| {
        assert_eq!(
            r.call_dev3("WriteToSubresource", &[t, 1, 0, src_addr, 8, 16])
                .0,
            ret_code::RETURN
        );
    });
    assert_eq!(
        ops,
        [TestOp::Ordered, TestOp::Update(tid, 1, Some(whole), src)]
    );

    // a WRITE map does not read
    r.g.poke(dst_addr, &[0u8; 16]);
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 8, 16, t, 1, 0])
            .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 16), vec![0u8; 16]);

    // and Unmap uploads nothing more
    let ops = r.recorded_ops(|| {
        assert_eq!(r.call("Unmap", &[t, 1]).0, ret_code::RETURN);
    });
    assert_eq!(ops, []);

    // without a map: an implicit WRITE map uploads the box alone
    r.words(0x6_0200, &[1, 0, 0, 2, 1, 1]);
    let one = [9u8, 8, 7, 6];
    r.g.poke(src_addr, &one);
    let bx = gc::Box3 {
        left: 1,
        top: 0,
        front: 0,
        right: 2,
        bottom: 1,
        back: 1,
    };
    let ops = r.recorded_ops(|| {
        assert_eq!(
            r.call_dev3("WriteToSubresource", &[t, 1, box_addr, src_addr, 4, 4])
                .0,
            ret_code::RETURN
        );
    });
    assert_eq!(
        ops,
        [
            TestOp::Ordered,
            TestOp::Update(tid, 1, Some(bx), one.to_vec())
        ]
    );
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()));

    // READ: reads, never writes
    assert_eq!(r.call("Map", &[t, 0, MAP_READ, 0, 0]).1, hr::S_OK);
    r.g.poke(src_addr, &[0xeeu8; 64]);
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, 0, src_addr, 16, 64])
            .0,
        ret_code::RETURN
    );
    r.g.poke(dst_addr, &[0u8; 64]);
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 16, 64, t, 0, 0])
            .0,
        ret_code::RETURN
    );
    assert!(
        r.g.peek(dst_addr, 64).iter().all(|&b| b != 0xee),
        "a READ map took a write"
    );
    let ops = r.recorded_ops(|| {
        assert_eq!(r.call("Unmap", &[t, 0]).0, ret_code::RETURN);
    });
    assert_eq!(ops, []);
}

/// Block-compressed (BC1) WriteToSubresource and ReadFromSubresource: block-aligned boxes work on
/// mip 0 and mip 1; boxes off block boundaries do nothing.
#[test]
fn rw_subresource_block_compressed_bc1() {
    use crate::recorder::TestOp;
    use crate::resdesc::BIND_SRV;

    let r = Rig::with_opts(true, true);
    let t = r
        .try_texture(
            8,
            8,
            2,
            BC1,
            USAGE_DEFAULT,
            BIND_SRV,
            CPU_READ | CPU_WRITE,
            None,
        )
        .expect("BC1 default texture");
    let tid = r.res_id(t);
    let src_addr = r.at(0x6_0000);
    let dst_addr = r.at(0x6_0100);
    let box_addr = r.at(0x6_0200);
    let bad_box_addr = r.at(0x6_0220);

    let blk = [0x12u8, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0];
    r.g.poke(src_addr, &blk);
    r.words(0x6_0200, &[4, 0, 0, 8, 4, 1]); // one 4x4 block at x=4..8, y=0..4
    r.words(0x6_0220, &[1, 0, 0, 4, 4, 1]); // left off a 4-texel block boundary

    assert_eq!(r.call("Map", &[t, 0, MAP_READ_WRITE, 0, 0]).1, hr::S_OK);
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, box_addr, src_addr, 8, 8])
            .0,
        ret_code::RETURN
    );
    r.g.poke(dst_addr, &[0u8; 8]);
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 8, 8, t, 0, box_addr])
            .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 8), blk);

    // unaligned box is ignored and leaves dst untouched
    r.g.poke(dst_addr, &[0x55u8; 8]);
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 8, 8, t, 0, bad_box_addr])
            .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 8), vec![0x55; 8]);
    assert_eq!(r.call("Unmap", &[t, 0]).0, ret_code::RETURN);

    // mip 1 (4x4 = 1 block): implicit Write uploads the block directly
    let ops = r.recorded_ops(|| {
        assert_eq!(
            r.call_dev3("WriteToSubresource", &[t, 1, 0, src_addr, 8, 8])
                .0,
            ret_code::RETURN
        );
    });
    let whole1 = gc::Box3 {
        left: 0,
        top: 0,
        front: 0,
        right: 4,
        bottom: 4,
        back: 1,
    };
    assert_eq!(
        ops,
        [
            TestOp::Ordered,
            TestOp::Update(tid, 1, Some(whole1), blk.to_vec())
        ]
    );
}

/// Edge cases for WriteToSubresource and ReadFromSubresource: zero and huge pitches, boxes at
/// u32::MAX, null src/dst/resource, foreign/wrong-device resource, unmapped guest memory (AV with
/// no map left behind), staging/immutable/plain-default textures, caps11 "current", and a device
/// whose immediate context has not been created yet.
#[test]
fn rw_subresource_edge_cases_faults_and_lazy_context() {
    use crate::recorder::TestOp;
    use crate::resdesc::{BIND_SRV, USAGE_STAGING};

    let rw = CPU_READ | CPU_WRITE;
    let r = Rig::with_opts(true, true);
    let t = r
        .try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_SRV, rw, None)
        .expect("default RW texture");

    let src_addr = r.at(0x6_0000);
    let dst_addr = r.at(0x6_0100);
    let box_addr = r.at(0x6_0200);
    let unmapped = r.at(0x30_0000);
    r.g.unmap(unmapped, 0x1000);

    // 1 and 2 run inside one READ_WRITE map: an implicit READ map would read back from Drain,
    // which runs no command
    assert_eq!(r.call("Map", &[t, 0, MAP_READ_WRITE, 0, 0]).1, hr::S_OK);

    // 1. Zero pitches: single-row box copies cleanly; multi-row box repeats row 0 without panic
    r.words(0x6_0200, &[0, 0, 0, 2, 1, 1]);
    let row0 = [1u8, 2, 3, 4, 5, 6, 7, 8];
    r.g.poke(src_addr, &row0);
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, box_addr, src_addr, 0, 0])
            .0,
        ret_code::RETURN
    );
    r.g.poke(dst_addr, &[0u8; 8]);
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 0, 0, t, 0, box_addr])
            .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 8), row0);

    r.words(0x6_0200, &[0, 0, 0, 2, 2, 1]);
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, box_addr, src_addr, 0, 0])
            .0,
        ret_code::RETURN
    );
    r.g.poke(dst_addr, &[0u8; 16]);
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 0, 0, t, 0, box_addr])
            .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 8), row0);

    // 2. Huge pitches (u32::MAX): single-row box succeeds (offset 0, never allocates from pitches);
    // multi-row box faults cleanly without leaving a map behind
    r.words(0x6_0200, &[0, 0, 0, 2, 1, 1]);
    assert_eq!(
        r.call_dev3(
            "WriteToSubresource",
            &[t, 0, box_addr, src_addr, u32::MAX, u32::MAX]
        )
        .0,
        ret_code::RETURN
    );
    r.g.poke(dst_addr, &[0u8; 8]);
    assert_eq!(
        r.call_dev3(
            "ReadFromSubresource",
            &[dst_addr, u32::MAX, u32::MAX, t, 0, box_addr]
        )
        .0,
        ret_code::RETURN
    );
    assert_eq!(r.g.peek(dst_addr, 8), row0);
    assert_eq!(r.call("Unmap", &[t, 0]).0, ret_code::RETURN);

    r.words(0x6_0200, &[0, 0, 0, 2, 2, 1]);
    let before = r.commands();
    let (rc, _, c) = r.call_dev3(
        "WriteToSubresource",
        &[t, 0, box_addr, src_addr, u32::MAX, 0],
    );
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
    assert_eq!(r.commands(), before);
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()));

    let (rc, _, c) = r.call_dev3(
        "ReadFromSubresource",
        &[dst_addr, u32::MAX, 0, t, 0, box_addr],
    );
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()));

    // 3. Box at u32::MAX: box_span rejects before reading app memory (no AV even with unmapped src)
    for bad in [
        [u32::MAX, 0, 0, u32::MAX, 1, 1],
        [0, 0, 0, u32::MAX, u32::MAX, u32::MAX],
    ] {
        r.words(0x6_0200, &bad);
        let before = r.commands();
        assert_eq!(
            r.call_dev3("WriteToSubresource", &[t, 0, box_addr, unmapped, 16, 64])
                .0,
            ret_code::RETURN,
            "box {bad:?} rejected before reading src"
        );
        assert_eq!(r.commands(), before);
        assert_eq!(
            r.call_dev3("ReadFromSubresource", &[unmapped, 16, 64, t, 0, box_addr])
                .0,
            ret_code::RETURN,
            "box {bad:?} rejected before writing dst"
        );
        assert!(r.with(|w| w.dev.xfer.maps.is_empty()));
    }

    // 4. Null src, null dst, null resource, foreign/wrong-device resource
    let before = r.commands();
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, 0, 0, 16, 64]).0,
        ret_code::RETURN
    );
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[0, 16, 64, t, 0, 0]).0,
        ret_code::RETURN
    );
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[0, 0, 0, src_addr, 16, 64])
            .0,
        ret_code::RETURN
    );
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 16, 64, 0, 0, 0])
            .0,
        ret_code::RETURN
    );
    let other = Rig::with_opts(true, true);
    let foreign = other
        .try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_SRV, rw, None)
        .unwrap();
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[foreign, 0, 0, src_addr, 16, 64])
            .0,
        ret_code::RETURN
    );
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 16, 64, foreign, 0, 0])
            .0,
        ret_code::RETURN
    );
    assert_eq!(r.commands(), before);

    // 5. Source / destination in unmapped guest memory: AV tail, nothing recorded, no map left
    let before = r.commands();
    let (rc, _, c) = r.call_dev3("WriteToSubresource", &[t, 0, 0, unmapped, 16, 64]);
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
    assert_eq!(r.commands(), before);
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()));
    assert_eq!(xfer_mem::free_bytes(r.at(0x10_0000)), 0x10_0000);

    let (rc, _, c) = r.call_dev3("ReadFromSubresource", &[unmapped, 16, 64, t, 0, 0]);
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.av)));
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()));
    assert_eq!(xfer_mem::free_bytes(r.at(0x10_0000)), 0x10_0000);

    // 6. Staging, immutable, and plain default textures: ignored as on x64
    let st = r
        .try_texture(4, 4, 1, RGBA8, USAGE_STAGING, 0, rw, None)
        .expect("staging");
    let imm_init = vec![0x42u8; 64];
    let imm = r
        .try_texture(
            4,
            4,
            1,
            RGBA8,
            USAGE_IMMUTABLE,
            BIND_SRV,
            0,
            Some(&imm_init),
        )
        .expect("immutable");
    let plain = r
        .try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_SRV, 0, None)
        .expect("plain default");
    for tex in [st, imm, plain] {
        let before = r.commands();
        r.g.poke(src_addr, &[0x77u8; 64]);
        assert_eq!(
            r.call_dev3("WriteToSubresource", &[tex, 0, 0, src_addr, 16, 64])
                .0,
            ret_code::RETURN
        );
        assert_eq!(r.commands(), before);
        r.g.poke(dst_addr, &[0xccu8; 64]);
        assert_eq!(
            r.call_dev3("ReadFromSubresource", &[dst_addr, 16, 64, tex, 0, 0])
                .0,
            ret_code::RETURN
        );
        assert_eq!(r.g.peek(dst_addr, 64), vec![0xcc; 64]);
        assert!(r.with(|w| w.dev.xfer.maps.is_empty()));
    }

    // 7. caps11 "current" does nothing (even with unmapped pointers)
    let cur = Rig::with_opts(false, true);
    let cur_plain = cur
        .try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_SRV, 0, None)
        .unwrap();
    let cur_unmapped = cur.at(0x30_0000);
    cur.g.unmap(cur_unmapped, 0x1000);
    let before = cur.commands();
    assert_eq!(
        cur.call_dev3(
            "WriteToSubresource",
            &[cur_plain, 0, cur_unmapped, cur_unmapped, 16, 64]
        )
        .0,
        ret_code::RETURN
    );
    assert_eq!(
        cur.call_dev3(
            "ReadFromSubresource",
            &[cur_unmapped, 16, 64, cur_plain, 0, cur_unmapped]
        )
        .0,
        ret_code::RETURN
    );
    assert_eq!(cur.commands(), before);

    // 8. Device without an immediate context yet: creates it lazily with public count 0 and
    // leaves device public count unchanged; GetImmediateContext later exposes the same context.
    let lazy = Rig::with_opts(true, false);
    let lt = lazy
        .try_texture(4, 4, 1, RGBA8, USAGE_DEFAULT, BIND_SRV, rw, None)
        .expect("lazy device RW texture");
    let dev_before = lazy.public_count(lazy.dev.device_face);
    let lsrc = lazy.at(0x6_0000);
    let ldst = lazy.at(0x6_0100);
    let pattern: Vec<u8> = (0u8..64).collect();
    lazy.g.poke(lsrc, &pattern);
    let ltid = lazy.res_id(lt);
    let ops = lazy.recorded_ops(|| {
        assert_eq!(
            lazy.call_dev3("WriteToSubresource", &[lt, 0, 0, lsrc, 16, 64])
                .0,
            ret_code::RETURN
        );
    });
    assert!(
        matches!(ops.as_slice(), [TestOp::Ordered, TestOp::Update(i, 0, Some(_), d)] if *i == ltid && *d == pattern[..16]),
        "{ops:?}"
    );
    assert_eq!(
        lazy.public_count(lazy.dev.device_face),
        dev_before,
        "device public count unchanged"
    );
    lazy.g.poke(ldst, &[0xbbu8; 64]);
    assert_eq!(
        lazy.call_dev3("ReadFromSubresource", &[ldst, 16, 64, lt, 0, 0])
            .0,
        ret_code::RETURN
    );
    assert_ne!(lazy.g.peek(ldst, 64), vec![0xbb; 64], "the box was read");
    assert_eq!(lazy.public_count(lazy.dev.device_face), dev_before);
    let imm_out = lazy.at(0x6_0400);
    crate::devquery::get_immediate_context(&TABLE, &lazy.g, lazy.dev.device, imm_out).unwrap();
    let ctx_face = lazy.g.peek_u32(imm_out);
    assert_ne!(ctx_face, 0);
    assert_eq!(lazy.public_count(ctx_face), 1);
    assert_eq!(lazy.public_count(lazy.dev.device_face), dev_before + 1);
}

/// A retry of WriteToSubresource and ReadFromSubresource after a fence Stop leaves no stale
/// implicit map and no leaked readback block, and succeeds when retried from the start.
#[test]
fn rw_subresource_retry_after_fence_stop_leaves_no_stale_map() {
    use crate::recorder::TestOp;
    use crate::resdesc::BIND_SRV;

    let r = Rig::with_opts(true, true);
    let t = r
        .try_texture(
            4,
            4,
            1,
            RGBA8,
            USAGE_DEFAULT,
            BIND_SRV,
            CPU_READ | CPU_WRITE,
            None,
        )
        .expect("default RW texture");

    let src_addr = r.at(0x6_0000);
    let dst_addr = r.at(0x6_0100);
    let pattern: Vec<u8> = (10u8..74).collect();
    r.g.poke(src_addr, &pattern);

    // Fence Stop during implicit WriteToSubresource, then retry
    MAP_NULL_FENCE_STOP.with(|c| c.set(Some(41)));
    let before = r.commands();
    let (rc, _, c) = r.call_dev3("WriteToSubresource", &[t, 0, 0, src_addr, 16, 64]);
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.wait)));
    assert_eq!(r.commands(), before, "nothing recorded before fence wait");
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()), "no stale map");
    assert_eq!(
        xfer_mem::free_bytes(r.at(0x10_0000)),
        0x10_0000,
        "no leaked readback block"
    );

    let ops = r.recorded_ops(|| {
        assert_eq!(
            r.call_dev3("WriteToSubresource", &[t, 0, 0, src_addr, 16, 64])
                .0,
            ret_code::RETURN
        );
    });
    assert!(
        matches!(ops.as_slice(), [TestOp::Ordered, TestOp::Update(_, 0, Some(_), d)] if *d == pattern[..16]),
        "the retry writes once: {ops:?}"
    );
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()));
    assert_eq!(xfer_mem::free_bytes(r.at(0x10_0000)), 0x10_0000);

    // Fence Stop during implicit ReadFromSubresource, then retry
    r.g.poke(dst_addr, &[0xbbu8; 64]);
    MAP_NULL_FENCE_STOP.with(|c| c.set(Some(42)));
    let (rc, _, c) = r.call_dev3("ReadFromSubresource", &[dst_addr, 16, 64, t, 0, 0]);
    assert_eq!((rc, c.target), (ret_code::TAIL, u64::from(TAILS.wait)));
    assert_eq!(
        r.g.peek(dst_addr, 64),
        vec![0xbb; 64],
        "dst untouched on fence wait"
    );
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()), "no stale map");
    assert_eq!(xfer_mem::free_bytes(r.at(0x10_0000)), 0x10_0000);

    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst_addr, 16, 64, t, 0, 0])
            .0,
        ret_code::RETURN
    );
    assert_ne!(
        r.g.peek(dst_addr, 64),
        vec![0xbb; 64],
        "the retry reads the box"
    );
    assert!(r.with(|w| w.dev.xfer.maps.is_empty()));
    assert_eq!(xfer_mem::free_bytes(r.at(0x10_0000)), 0x10_0000);
}

/// The immediate context may go between finding it and taking the lock: the copy runs again on a new
/// one instead of doing nothing.
#[test]
fn rw_subresource_survives_the_immediate_context_going() {
    use crate::recorder::TestOp;
    use crate::resdesc::BIND_SRV;

    let r = Rig::with_opts(true, false);
    let t = r
        .try_texture(
            4,
            4,
            1,
            RGBA8,
            USAGE_DEFAULT,
            BIND_SRV,
            CPU_READ | CPU_WRITE,
            None,
        )
        .expect("default RW texture");
    let (src, dst) = (r.at(0x6_0000), r.at(0x6_0100));
    let pattern: Vec<u8> = (10u8..74).collect();
    r.g.poke(src, &pattern);
    r.g.poke(dst, &[0xbbu8; 64]);
    let gone = || super::super::call::DROP_IMMEDIATE.with(|c| c.set(true));
    // the first copy makes the context, so there is one to record on
    gone();
    assert_eq!(
        r.call_dev3("WriteToSubresource", &[t, 0, 0, src, 16, 64]).0,
        ret_code::RETURN
    );
    let ops = r.with(|w| w.rec.test_ops.clone());
    assert!(
        matches!(ops.last(), Some(TestOp::Update(_, 0, Some(_), d)) if *d == pattern[..16]),
        "{ops:?}"
    );
    gone();
    assert_eq!(
        r.call_dev3("ReadFromSubresource", &[dst, 16, 64, t, 0, 0])
            .0,
        ret_code::RETURN
    );
    assert_ne!(r.g.peek(dst, 64), vec![0xbb; 64], "the box was read");
}

/// A DISCARD that waits for a busy region stops once the device was removed (the fence may never
/// complete, so the wait stub's retry would go on for ever), and gets a region of its own: the
/// GPU may still read the busy ones.
#[test]
fn a_discard_on_a_removed_device_neither_waits_nor_reuses_a_busy_region() {
    use crate::recorder::{Mapping, Recorder};
    let len = gc::BUFFER_MEMORY_ALIGN as usize;
    let mut r = Recorder::new_host().expect("recorder");
    let mut dm = DynMem::new(1, len, None);
    let mut alloc = |n| Mapping::host(n);
    let mut busy = std::collections::HashSet::new();
    for id in 0..xfer_mem::DYN_VERSIONS as u32 {
        assert_eq!(dm.decide(&mut r, true), Ok(()));
        let p = dm.map(&mut r, None, true, &[], &mut alloc).expect("region");
        assert!(busy.insert(p), "in flight");
        r.destroy(100 + id);
        r.flush();
    }
    let f = dm.decide(&mut r, true).expect_err("every region is busy");
    assert_eq!(dm.decide(&mut r, true), Err(f), "the retry waits on");
    let (base, size) = r.ring_memory();
    // SAFETY: the recorder's own ring, alive in this scope; it has no other consumer.
    let c = unsafe { vmmate_gpucmd::Consumer::attach(base, size) }.expect("consumer");
    c.set_gpu_removed();
    assert_eq!(dm.decide(&mut r, true), Ok(()), "no wait after a removal");
    let p = dm.map(&mut r, None, true, &[], &mut alloc).expect("region");
    assert!(busy.insert(p), "a busy region was handed out");
    assert_eq!(r.completed_fence(), 0);
}
