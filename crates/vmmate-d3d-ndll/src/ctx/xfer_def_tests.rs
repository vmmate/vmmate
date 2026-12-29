//! Crate tests of the transfer family on a deferred context: a list's copies, updates, maps and
//! discards, executed on the immediate context, record the same stream as the same calls made there
//! between two ClearStates (the i686 serial path), and the deferred Map rules.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_d3d_w64abi::{NdllCallV2, methods::METHODS, ret_code};

use super::xfer_mem::{DynMem, Region};
use super::*;
use crate::ctx::call::{self, Tails};
use crate::device::{Created, create_device};
use crate::exec::Drain;
use crate::guest::Arena;
use crate::slab::Slab;
use crate::table::{DomainState, TABLE};

const RGBA8: u32 = 28;
const TAILS: Tails = Tails {
    wait: 0x5000_0000,
    av: 0x5000_0010,
    wake: 0x5000_0020,
    tls: [1, 2],
    slots: 0x10_1000,
};
const OUT: u32 = 0x4_0300;
const SRC: u32 = 0x6_0000;

static NEXT: AtomicU32 = AtomicU32::new(0);

struct Rig {
    g: Arena,
    dev: Created,
    base: u32,
    lines: Arc<Mutex<Option<Vec<String>>>>,
}

impl Rig {
    fn new(caps11_next: bool) -> Rig {
        Rig::sized(caps11_next, 0x40_0000)
    }

    /// A rig whose arena guest is len bytes (at most 0xf0_0000: the rigs are 16 MiB apart).
    fn sized(caps11_next: bool, len: usize) -> Rig {
        call::set_tails(TAILS);
        let base = 0x0800_0000 + NEXT.fetch_add(1, Ordering::Relaxed) * 0x100_0000;
        let g = Arena::new(base, len);
        let dir = (0..200).map(|i| 0x7000_0000 + 4 * i).collect();
        let slab = Arc::new(Mutex::new(Slab::new(base + 0x3000, 0x3_d000, dir).unwrap()));
        let dev = create_device(&TABLE, &g, &slab, &Drain, 0xb000, 0, true).unwrap();
        let lines: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
        let r = Rig {
            g,
            dev,
            base,
            lines,
        };
        let region = |off: u32| Region {
            base: base + off,
            len: 0x10_0000,
            host: r.g.host(base + off) as usize,
        };
        let (dynpool, readback) = (region(0x20_0000), region(0x10_0000));
        r.with(|w| {
            // SAFETY: the arena's memory lives as long as the process's tests use the regions.
            assert!(unsafe { w.dev.xfer.attach(dynpool, readback, 0xb000, caps11_next) });
            let sink = r.lines.clone();
            let kick = w
                .rec
                .drain_kick_with(move |a, _| {
                    if let Some(l) = sink.lock().unwrap().as_mut() {
                        l.push(format!("{a:?}"));
                    }
                })
                .unwrap();
            w.rec.set_kick(kick);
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

    fn flush(&self) {
        self.with(|w| w.rec.flush());
    }

    /// Flushes what came before and captures what follows.
    fn capture(&self) {
        self.flush();
        *self.lines.lock().unwrap() = Some(Vec::new());
    }

    /// What was captured, host addresses numbered by first appearance (they differ per rig).
    fn stream(&self) -> Vec<String> {
        self.flush();
        let lines = self.lines.lock().unwrap().take().unwrap();
        let mut seen: HashMap<String, usize> = HashMap::new();
        lines
            .into_iter()
            .map(|l| {
                let mut out = String::new();
                let mut rest = l.as_str();
                while let Some(i) = rest.find("addr: ") {
                    let (head, tail) = rest.split_at(i + 6);
                    out.push_str(head);
                    let n = tail.bytes().take_while(u8::is_ascii_digit).count();
                    let k = seen.len();
                    let k = *seen.entry(tail[..n].to_string()).or_insert(k);
                    out.push_str(&format!("A{k}"));
                    rest = &tail[n..];
                }
                out.push_str(rest);
                out
            })
            .collect()
    }

    fn imm(&self) -> u32 {
        self.dev.context.unwrap().1
    }

    fn deferred(&self) -> u32 {
        let out = self.at(OUT);
        assert_eq!(
            crate::queries::create_deferred_context(&TABLE, &self.g, self.dev.device, 0, out),
            Ok(0)
        );
        self.g.peek_u32(out)
    }

    /// A buffer (size, usage, bind, cpu) holding bytes fill.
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

    /// A w x h RGBA8 2D texture (one mip).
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

    /// The buffer behind face maps in place from the dynamic pool (W3b's CreateBuffer hook).
    fn in_place(&self, face: u32) {
        let h = self.handle(face);
        self.with(|w| {
            let Some(Obj::Buffer(b)) = w.objs.get_mut(h, Kind::Buffer) else {
                panic!()
            };
            let len = (b.desc.size as usize).next_multiple_of(gc::BUFFER_MEMORY_ALIGN as usize);
            b.ctx.dynamic = Some(DynMem::new(b.id, len, None));
        });
    }

    /// Context method name on the context behind face, the way the dispatcher calls it: eax.
    fn call(&self, face: u32, name: &str, args: &[u32]) -> u32 {
        let id = METHODS
            .iter()
            .position(|m| m.iface.starts_with("ID3D11DeviceContext") && m.name == name)
            .unwrap() as u16;
        let mut w = vec![face];
        w.extend_from_slice(args);
        self.words(0x804, &w);
        let mut c = NdllCallV2 {
            teb32: u64::from(self.base),
            esp: u64::from(self.at(0x800)),
            ..Default::default()
        };
        let rc = crate::ctx::methods::call(&self.g, id, &mut c, false).unwrap();
        assert_eq!(rc, ret_code::RETURN, "{name}");
        c.eax
    }

    fn finish(&self, d: u32) -> u32 {
        assert_eq!(self.call(d, "FinishCommandList", &[0, self.at(OUT)]), 0);
        self.g.peek_u32(self.at(OUT))
    }

    /// Map(ty) of face's sub on ctx: (hr, data, row pitch).
    fn map(&self, ctx: u32, face: u32, sub: u32, ty: u32) -> (u32, u32, u32) {
        let out = self.at(OUT);
        self.words(OUT, &[0, 0, 0]);
        let h = self.call(ctx, "Map", &[face, sub, ty, 0, out]);
        (h, self.g.peek_u32(out), self.g.peek_u32(out + 4))
    }
}

/// Runs calls on a deferred context of rig a, finishes and executes the list on a's immediate
/// context, and the same calls on rig b's immediate context between two ClearStates: the two
/// captured streams.
fn both(
    make: impl Fn(&Rig) -> Vec<u32>,
    calls: impl Fn(&Rig, u32, &[u32]),
    caps: bool,
) -> (Vec<String>, Vec<String>) {
    let a = Rig::new(caps);
    let objs = make(&a);
    let d = a.deferred();
    calls(&a, d, &objs);
    let l = a.finish(d);
    a.capture();
    a.call(a.imm(), "ExecuteCommandList", &[l, 0]);
    let got = a.stream();

    let b = Rig::new(caps);
    let objs = make(&b);
    b.capture();
    b.call(b.imm(), "ClearState", &[]);
    calls(&b, b.imm(), &objs);
    b.call(b.imm(), "ClearState", &[]);
    (got, b.stream())
}

#[test]
fn copies_and_updates_replay_as_the_immediate_calls() {
    let make = |r: &Rig| {
        vec![
            r.buffer(256, USAGE_DEFAULT, 0x1, 0, 1),
            r.buffer(256, USAGE_DEFAULT, 0x1, 0, 2),
            r.texture(16, 8, USAGE_DEFAULT, 0x8, 0),
            r.texture(16, 8, USAGE_DEFAULT, 0x8, 0),
        ]
    };
    let calls = |r: &Rig, c: u32, o: &[u32]| {
        r.call(c, "CopyResource", &[o[0], o[1]]);
        r.words(0x4_1000, &[16, 0, 0, 80, 1, 1]);
        r.call(
            c,
            "CopySubresourceRegion",
            &[o[1], 0, 32, 0, 0, o[0], 0, r.at(0x4_1000)],
        );
        r.call(c, "CopyResource", &[o[3], o[2]]);
        let bytes: Vec<u8> = (0..64u8).collect();
        r.g.poke(r.at(SRC), &bytes);
        r.words(0x4_1000, &[8, 0, 0, 40, 1, 1]);
        r.call(
            c,
            "UpdateSubresource",
            &[o[0], 0, r.at(0x4_1000), r.at(SRC), 0, 0],
        );
        // the copy is the list's: what the app writes to its memory afterwards is not
        r.g.poke(r.at(SRC), &[0xee; 64]);
        let rows: Vec<u8> = (0..4 * 64u32).map(|i| (i * 7) as u8).collect();
        r.g.poke(r.at(SRC + 0x100), &rows);
        r.words(0x4_1000, &[2, 1, 0, 6, 5, 1]);
        r.call(
            c,
            "UpdateSubresource",
            &[o[2], 0, r.at(0x4_1000), r.at(SRC + 0x100), 64, 0],
        );
        r.g.poke(r.at(SRC + 0x100), &[0xee; 256]);
        r.call(c, "UpdateSubresource", &[o[0], 0, 0, 0, 0, 0]);
    };
    let (got, want) = both(make, calls, false);
    assert!(
        want.iter().any(|l| l.contains("CopySubresourceRegion")),
        "{want:?}"
    );
    assert!(
        want.iter()
            .filter(|l| l.contains("UpdateSubresource"))
            .count()
            >= 2,
        "{want:?}"
    );
    assert_eq!(got, want);
}

#[test]
fn a_discard_then_no_overwrite_replays_as_the_immediate_maps() {
    for in_place in [false, true] {
        let make = |r: &Rig| {
            let b = r.buffer(4096, USAGE_DYNAMIC, 0x1, CPU_WRITE, 3);
            if in_place {
                r.in_place(b);
            }
            let t = r.texture(8, 4, USAGE_DYNAMIC, 0x8, CPU_WRITE);
            // created on the executor before the capture (an update before that folds into the
            // creation)
            let (sb, st) = (
                r.buffer(4096, USAGE_DEFAULT, 0x1, 0, 0),
                r.texture(8, 4, USAGE_DEFAULT, 0x8, 0),
            );
            r.call(r.imm(), "CopyResource", &[sb, b]);
            r.call(r.imm(), "CopyResource", &[st, t]);
            vec![b, t]
        };
        let calls = |r: &Rig, c: u32, o: &[u32]| {
            let (h, data, pitch) = r.map(c, o[0], 0, MAP_WRITE_DISCARD);
            assert_eq!((h, pitch), (hr::S_OK, 4096));
            r.g.poke(data, &(0..4096u32).map(|i| i as u8).collect::<Vec<_>>());
            r.call(c, "Unmap", &[o[0], 0]);
            let (h, data, _) = r.map(c, o[0], 0, MAP_WRITE_NO_OVERWRITE);
            assert_eq!(h, hr::S_OK);
            assert_eq!(
                r.g.peek(data + 100, 2),
                vec![100, 101],
                "the discard's bytes"
            );
            r.g.poke(data + 200, &[9; 70]);
            r.call(c, "Unmap", &[o[0], 0]);
            let (h, data, pitch) = r.map(c, o[1], 0, MAP_WRITE_DISCARD);
            assert_eq!((h, pitch), (hr::S_OK, 32));
            r.g.poke(
                data,
                &(0..128u32).map(|i| (i * 3) as u8).collect::<Vec<_>>(),
            );
            r.call(c, "Unmap", &[o[1], 0]);
        };
        let (got, want) = both(make, calls, false);
        let buffer_writes = want
            .iter()
            .filter(|l| l.contains("id: 1,") || l.contains("buffer: 1,"))
            .count();
        // in place, the executor reads the pool (a BufferMemory only where it supports one)
        assert!(in_place || buffer_writes >= 2, "{in_place} {want:?}");
        assert_eq!(got, want, "in place: {in_place}");
    }
}

#[test]
fn deferred_maps_take_only_a_discard_and_a_no_overwrite_after_it() {
    let r = Rig::new(true);
    let d = r.deferred();
    let dynbuf = r.buffer(256, USAGE_DYNAMIC, 0x1, CPU_WRITE, 0);
    let dyntex = r.texture(8, 4, USAGE_DYNAMIC, 0x8, CPU_WRITE);
    let plain = r.buffer(256, USAGE_DEFAULT, 0x1, 0, 0);
    let inval = hr::E_INVALIDARG;
    assert_eq!(
        r.map(d, dynbuf, 0, MAP_WRITE_NO_OVERWRITE).0,
        inval,
        "no discard yet"
    );
    assert_eq!(r.map(d, dynbuf, 0, MAP_WRITE).0, inval);
    assert_eq!(
        r.map(d, plain, 0, MAP_WRITE_DISCARD).0,
        inval,
        "not dynamic"
    );
    assert_eq!(
        r.map(d, dyntex, 0, MAP_WRITE_NO_OVERWRITE).0,
        inval,
        "a texture under next"
    );
    assert_eq!(
        r.call(d, "Map", &[dynbuf, 0, MAP_WRITE_DISCARD, 0, 0]),
        inval,
        "no out"
    );
    assert_eq!(
        r.call(d, "Map", &[0, 0, MAP_WRITE_DISCARD, 0, r.at(OUT)]),
        hr::E_POINTER
    );
    let (h, data, _) = r.map(d, dynbuf, 0, MAP_WRITE_DISCARD);
    assert_eq!(h, hr::S_OK);
    assert_eq!(r.g.peek(data, 4), vec![0; 4], "a discard starts from zeros");
    r.call(d, "Unmap", &[dynbuf, 0]);
    assert_eq!(r.map(d, dynbuf, 0, MAP_WRITE_NO_OVERWRITE).0, hr::S_OK);
    r.call(d, "Unmap", &[dynbuf, 0]);
    let l = r.finish(d);
    assert_eq!(
        r.map(d, dynbuf, 0, MAP_WRITE_NO_OVERWRITE).0,
        inval,
        "a new list needs its own discard"
    );
    let free = |r: &Rig| r.with(|w| xfer_mem::free_bytes(w.dev.xfer.readback.base));
    let before = free(&r);
    let (_, _, _) = r.map(d, dynbuf, 0, MAP_WRITE_DISCARD);
    assert!(free(&r) < before, "the open map holds a block");
    let _ = r.finish(d);
    assert_eq!(
        free(&r),
        before,
        "a map left open at Finish gives its block back"
    );
    let _ = l;
}

#[test]
fn discards_record_only_under_caps_next() {
    let make = |r: &Rig| vec![r.texture(16, 8, USAGE_DEFAULT, 0x8 | 0x20, 0)];
    let calls = |r: &Rig, c: u32, o: &[u32]| {
        r.call(c, "DiscardResource", &[o[0]]);
        r.call(c, "SetResourceMinLOD", &[o[0], 0]);
    };
    for caps in [false, true] {
        let (got, want) = both(make, calls, caps);
        if caps {
            assert_eq!(got, want);
        } else {
            let b = Rig::new(false);
            make(&b);
            b.capture();
            b.call(b.imm(), "ClearState", &[]);
            b.call(b.imm(), "ClearState", &[]);
            assert_eq!(got, b.stream(), "nothing recorded without next");
        }
    }
}

/// Rows 0x30_0000 apart from SPREAD (a span past SCRATCH_KEEP for a 256-byte box), with the guest
/// between the first two unmapped: the update reads its rows alone.
const SPREAD: u32 = 0x40_0000;
const SPREAD_PITCH: u32 = 0x30_0000;

#[test]
fn a_spread_out_update_reads_only_its_rows_and_records_the_packed_upload() {
    let rows: Vec<Vec<u8>> = (0..4u8)
        .map(|r| (0..64u8).map(|i| i.wrapping_mul(3) ^ r).collect())
        .collect();
    let rig = || {
        let r = Rig::sized(false, 0xf0_0000);
        let face = r.texture(16, 4, USAGE_DEFAULT, 0x8, 0);
        for (k, row) in rows.iter().enumerate() {
            r.g.poke(r.at(SPREAD + k as u32 * SPREAD_PITCH), row);
        }
        r.g.unmap(r.at(SPREAD + 0x1000), 0x10_0000);
        r.g.poke(r.at(SRC), &rows.concat());
        (r, face)
    };
    let update = |r: &Rig, c: u32, face: u32, src: u32, pitch: u32| {
        r.call(c, "UpdateSubresource", &[face, 0, 0, r.at(src), pitch, 0]);
    };
    // deferred, replayed
    let (a, face) = rig();
    let d = a.deferred();
    update(&a, d, face, SPREAD, SPREAD_PITCH);
    let l = a.finish(d);
    a.capture();
    a.call(a.imm(), "ExecuteCommandList", &[l, 0]);
    let deferred = a.stream();
    // immediate, between ClearStates as the list's replay is
    let immediate = |src: u32, pitch: u32| {
        let (b, face) = rig();
        b.capture();
        b.call(b.imm(), "ClearState", &[]);
        update(&b, b.imm(), face, src, pitch);
        b.call(b.imm(), "ClearState", &[]);
        b.stream()
    };
    let spread = immediate(SPREAD, SPREAD_PITCH);
    let packed = immediate(SRC, 64);
    assert!(
        packed.iter().any(|l| l.contains("UpdateSubresource")),
        "{packed:?}"
    );
    assert_eq!(
        spread, packed,
        "the same upload as the rows packed by the app"
    );
    assert_eq!(deferred, packed);
}

#[test]
fn a_clear_view_past_the_rectangle_cap_is_dropped_unread() {
    let r = Rig::new(true);
    let face = r.texture(16, 8, USAGE_DEFAULT, 0x8 | 0x20, 0);
    r.words(0x4_1100, &[0; 4]);
    let rects = r.at(0x30_0000);
    r.g.unmap(rects, 0x1000);
    r.capture();
    let eax = r.call(
        r.imm(),
        "ClearView",
        &[
            face,
            r.at(0x4_1100),
            rects,
            crate::ctx::xfer_methods::CLEAR_RECTS_MAX + 1,
        ],
    );
    assert_eq!(eax, 0);
    assert_eq!(
        r.stream(),
        Vec::<String>::new(),
        "nothing read, nothing recorded"
    );
}
