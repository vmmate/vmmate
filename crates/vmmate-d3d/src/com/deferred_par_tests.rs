//! `VMMATE_D3D11_DEFERRED_PAR` under Wine (docs/designs/d3d11-deferred-par.md): the same
//! deferred lists (recorded on their own threads) and the same immediate-context frames give
//! the same effects in the device's stream with the switch off (closures replayed) and on
//! (chunks spliced): draws and dispatches with every binding and constant they run with,
//! the contents of in-place dynamic buffers, uploads, copies and clears. Pass splits, restated
//! state and the order of clears and uploads between two draws are not differences.

use std::collections::BTreeMap;

use vmmate_gpucmd::cmd::{Data, LoadAction};
use vmmate_gpucmd::{Any, Cmd as G, Ext};

use super::*;

const VS: [u32; 120] = [
    0x43425844, 0x4fb19b86, 0x955fa240, 0x1a630688, 0x24eb9db4, 0x00000001, 0x000001e0, 0x00000006,
    0x00000038, 0x00000084, 0x000000d0, 0x00000134, 0x00000178, 0x000001ac, 0x53414e58, 0x00000044,
    0x00000044, 0xfffe0200, 0x00000020, 0x00000024, 0x00240000, 0x00240000, 0x00240000, 0x00240000,
    0x00240000, 0xfffe0200, 0x0200001f, 0x80000005, 0x900f0000, 0x02000001, 0xc00f0000, 0x80e40000,
    0x0000ffff, 0x50414e58, 0x00000044, 0x00000044, 0xfffe0200, 0x00000020, 0x00000024, 0x00240000,
    0x00240000, 0x00240000, 0x00240000, 0x00240000, 0xfffe0200, 0x0200001f, 0x80000005, 0x900f0000,
    0x02000001, 0xc00f0000, 0x80e40000, 0x0000ffff, 0x396e6f41, 0x0000005c, 0x0000005c, 0xfffe0200,
    0x00000034, 0x00000028, 0x00240000, 0x00240000, 0x00240000, 0x00240000, 0x00240001, 0x00000000,
    0xfffe0200, 0x0200001f, 0x80000005, 0x900f0000, 0x04000004, 0xc0030000, 0x90ff0000, 0xa0e40000,
    0x90e40000, 0x02000001, 0xc00c0000, 0x90e40000, 0x0000ffff, 0x52444853, 0x0000003c, 0x00010040,
    0x0000000f, 0x0300005f, 0x001010f2, 0x00000000, 0x04000067, 0x001020f2, 0x00000000, 0x00000001,
    0x05000036, 0x001020f2, 0x00000000, 0x00101e46, 0x00000000, 0x0100003e, 0x4e475349, 0x0000002c,
    0x00000001, 0x00000008, 0x00000020, 0x00000000, 0x00000000, 0x00000003, 0x00000000, 0x00000f0f,
    0x49534f50, 0x4e4f4954, 0xababab00, 0x4e47534f, 0x0000002c, 0x00000001, 0x00000008, 0x00000020,
    0x00000000, 0x00000001, 0x00000003, 0x00000000, 0x0000000f, 0x505f5653, 0x5449534f, 0x004e4f49,
];
const PS: [u32; 39] = [
    0x43425844, 0x237a8398, 0xe7b34c17, 0xa28c91a4, 0xb3614d73, 0x00000001, 0x0000009c, 0x00000003,
    0x0000002c, 0x0000003c, 0x0000004c, 0x4e475349, 0x00000008, 0x00000000, 0x00000008, 0x4e47534f,
    0x00000008, 0x00000000, 0x00000008, 0x58454853, 0x00000048, 0x00000050, 0x00000012, 0x0100086a,
    0x0400189c, 0x0011e000, 0x00000000, 0x00003333, 0x0a0000ad, 0x0011e000, 0x00000000, 0x00004002,
    0x00000000, 0x00000000, 0x00000000, 0x00000000, 0x00004001, 0x00000001, 0x0100003e,
];

fn fnv(b: &[u8]) -> u64 {
    b.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &x| {
        (h ^ u64::from(x)).wrapping_mul(0x100_0000_01b3)
    })
}

/// The reference consumer's state and effects (see the module docs).
#[derive(Default)]
struct Fold {
    st: BTreeMap<String, String>,
    out: Vec<String>,
    /// Effects since the last draw or dispatch (sorted when one comes).
    run: Vec<String>,
}

impl Fold {
    fn effect(&mut self, e: String) {
        self.run.push(e);
    }
    fn work(&mut self, what: String, compute: bool) {
        self.run.sort();
        self.out.append(&mut self.run);
        let state: Vec<String> = self
            .st
            .iter()
            .filter(|(k, _)| k.starts_with("mem") || k.starts_with("cs") == compute)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        self.out.push(format!("{what} | {}", state.join(" ")));
    }
    fn set(&mut self, k: String, v: String, empty: bool) {
        if empty {
            self.st.remove(&k);
        } else {
            self.st.insert(k, v);
        }
    }
    fn take(&mut self) -> Vec<String> {
        self.run.sort();
        self.out.append(&mut self.run);
        std::mem::take(&mut self.out)
    }
    fn record(&mut self, a: &Any<'_>, heap: &[u8]) {
        let pre = |s: vmmate_gpucmd::cmd::ShaderStage| {
            if s == vmmate_gpucmd::cmd::ShaderStage::Compute {
                "cs".to_string()
            } else {
                format!("{s:?}.")
            }
        };
        match a {
            Any::Core(G::BeginPass { colors, depth }) => {
                self.st
                    .retain(|k, _| k.starts_with("cs") || k.starts_with("mem"));
                let rtvs: Vec<u32> = colors.iter().map(|c| c.rtv).collect();
                self.st
                    .insert("pass".into(), format!("{rtvs:?} {}", depth.dsv));
                for c in colors.iter().filter(|c| c.load == LoadAction::Clear) {
                    self.effect(format!("clear {} {:?}", c.rtv, c.clear));
                }
            }
            Any::Core(G::EndPass) => {
                self.st.remove("pass");
            }
            Any::Core(G::ClearRenderTargetView { rtv, color }) => {
                self.effect(format!("clear {rtv} {color:?}"))
            }
            Any::Core(G::UpdateSubresource {
                id,
                subresource,
                dst_box,
                data,
                ..
            }) => {
                let bytes = match *data {
                    Data::Inline(b) => b,
                    Data::Heap { offset, len } => heap
                        .get(offset as usize..(offset + len) as usize)
                        .unwrap_or(&[]),
                    Data::None => &[],
                };
                self.effect(format!(
                    "update {id} {subresource} {dst_box:?} {:x}",
                    fnv(bytes)
                ));
            }
            Any::Core(G::SetVertexBuffers {
                start_slot,
                buffers,
            }) => {
                for (i, b) in buffers.iter().enumerate() {
                    let k = format!("vb{}", *start_slot as usize + i);
                    self.set(k, format!("{b:?}"), b.buffer == 0);
                }
            }
            Any::Core(G::SetConstantBuffer {
                stage,
                slot,
                buffer,
                offset,
                size,
            }) => {
                let k = format!("{}cb{slot}", pre(*stage));
                self.set(k, format!("{buffer}+{offset}:{size}"), *buffer == 0);
            }
            Any::Core(G::SetConstantBytes { stage, slot, bytes }) => {
                let k = format!("{}cb{slot}", pre(*stage));
                self.set(k, format!("bytes {:x}", fnv(bytes)), false);
            }
            Any::Core(G::SetShaderResources {
                stage,
                start_slot,
                views,
            }) => {
                for (i, v) in views.iter().enumerate() {
                    let k = format!("{}srv{}", pre(*stage), *start_slot as usize + i);
                    self.set(k, v.to_string(), v == 0);
                }
            }
            Any::Core(
                c @ (G::SetState { .. }
                | G::SetDynamic { .. }
                | G::SetIndexBuffer { .. }
                | G::SetViewports { .. }
                | G::SetScissors { .. }),
            ) => {
                let s = format!("{c:?}");
                let k = s
                    .split(|c: char| !c.is_alphanumeric())
                    .next()
                    .unwrap_or_default();
                self.st.insert(k.to_string(), s);
            }
            Any::Core(c @ (G::Draw { .. } | G::DrawIndexed { .. })) => {
                self.work(format!("{c:?}"), false)
            }
            Any::Core(G::Fence { .. } | G::Present { .. }) => {}
            Any::Core(c) => self.effect(format!("{c:?}")),
            Any::Ext(Ext::BufferMemory { buffer, addr, len }) => {
                // SAFETY: producer memory of the buffer, live until its fence (the drain runs
                // before that fence completes).
                let b = unsafe { std::slice::from_raw_parts(*addr as *const u8, *len as usize) };
                self.st
                    .insert(format!("mem{buffer}"), format!("{:x}", fnv(b)));
            }
            Any::Ext(Ext::SetComputeShader { shader }) => {
                self.set("cs.shader".into(), shader.to_string(), *shader == 0)
            }
            Any::Ext(e @ (Ext::Dispatch { .. } | Ext::DispatchIndirect { .. })) => {
                self.work(format!("{e:?}"), true)
            }
            Any::Ext(
                e @ (Ext::CopyResource { .. }
                | Ext::CopySubresourceRegion { .. }
                | Ext::Discard { .. }),
            ) => self.effect(format!("{e:?}")),
            Any::Ext(_) => {}
        }
    }
}

/// A COM pointer moved to a recording thread (D3D11 deferred contexts are free-threaded
/// objects used by one thread at a time).
struct Raw(usize);
// SAFETY: see the type.
unsafe impl Send for Raw {}

/// One run: a fresh device, lists recorded (two on threads), three frames executing them.
/// Returns the effects and (spliced, serial, steps) Executes counted by the switch.
/// What a run measured besides its effects.
struct Seen {
    /// Executes (spliced, replayed) and steps on the immediate context, counted by the switch.
    counts: (u64, u64, u64),
    /// Steps recorded at marks and at cuts, submits made before a splice.
    cuts: (u64, u64, u64),
    /// Commands in the device's stream.
    commands: u64,
    /// The in-place regions the 32 KiB dynamic buffer grew to.
    regions: usize,
}

fn run(mode: u8) -> (Vec<String>, Seen) {
    use super::deferred::par::{TEST_MODE, test_counts, test_cuts};
    TEST_MODE.store(mode, Ordering::SeqCst);
    let before = test_counts();
    let cuts0 = test_cuts();
    // the in-process drain even on the Mac: the capturing kick below must be the ring's only
    // consumer (replacing an executor's kick detaches it while its async thread still runs)
    crate::com::NO_EXECUTOR.set(true);
    let (d, c) = super::release_tests::device();
    crate::com::NO_EXECUTOR.set(false);
    let (gpu, _) = device_gpu(&d).expect("our device");
    // a consumer that reads buffers in place (protocol 1.4): dynamic buffers get DynMem
    let (base, len) = rec(&gpu, |r| r.ring_memory()).expect("ring");
    // SAFETY: the device's ring, live while the device is; only the header's minor is written.
    unsafe { vmmate_gpucmd::Consumer::attach(base, len) }
        .expect("consumer")
        .advertise_minor(4);
    let fold: Arc<Mutex<Fold>> = Arc::default();
    let sink = fold.clone();
    let kick = rec(&gpu, |r| {
        r.drain_kick_with(move |a, heap| sink.lock().unwrap().record(a, heap))
    })
    .flatten()
    .expect("capturing kick");
    let _ = rec(&gpu, |r| r.set_kick(kick));
    let bytes = |w: &[u32]| -> Vec<u8> { w.iter().flat_map(|x| x.to_le_bytes()).collect() };
    let (vs_b, ps_b) = (bytes(&VS), bytes(&PS));
    let buf = |size: u32, usage: D3D11_USAGE, bind: D3D11_BIND_FLAG, cpu: u32| -> ID3D11Buffer {
        let desc = D3D11_BUFFER_DESC {
            ByteWidth: size,
            Usage: usage,
            BindFlags: bind.0 as u32,
            CPUAccessFlags: cpu,
            ..Default::default()
        };
        let mut b = None;
        // SAFETY: a valid description and out pointer.
        unsafe { d.CreateBuffer(&desc, None, Some(&mut b)) }.expect("buffer");
        b.expect("buffer")
    };
    let w = D3D11_CPU_ACCESS_WRITE.0 as u32;
    let draw_cb = buf(256, D3D11_USAGE_DYNAMIC, D3D11_BIND_CONSTANT_BUFFER, w);
    let frame_cb = buf(256, D3D11_USAGE_DEFAULT, D3D11_BIND_CONSTANT_BUFFER, 0);
    let dyn_vb = buf(32 << 10, D3D11_USAGE_DYNAMIC, D3D11_BIND_VERTEX_BUFFER, w);
    let small_vb = buf(4096, D3D11_USAGE_DYNAMIC, D3D11_BIND_VERTEX_BUFFER, w);
    let def_vb = buf(1024, D3D11_USAGE_DEFAULT, D3D11_BIND_VERTEX_BUFFER, 0);
    let rt = |i: u32| -> (ID3D11Texture2D, ID3D11RenderTargetView) {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 32 + i,
            Height: 32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let (mut t, mut v) = (None, None);
        // SAFETY: valid descriptions and out pointers.
        unsafe {
            d.CreateTexture2D(&desc, None, Some(&mut t))
                .expect("texture");
            d.CreateRenderTargetView(t.as_ref().unwrap(), None, Some(&mut v))
                .expect("rtv");
        }
        (t.unwrap(), v.unwrap())
    };
    let (tex0, rtv0) = rt(0);
    let (_tex1, rtv1) = rt(1);
    let (mut vs, mut ps, mut il) = (None, None, None);
    let elems = [D3D11_INPUT_ELEMENT_DESC {
        SemanticName: windows_core::s!("POSITION"),
        SemanticIndex: 0,
        Format: DXGI_FORMAT_R32G32B32_FLOAT,
        InputSlot: 0,
        AlignedByteOffset: 0,
        InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
        InstanceDataStepRate: 0,
    }];
    let mut ev = None;
    let mut ts = None;
    // SAFETY: plain creation calls with valid bytecode and descriptions.
    unsafe {
        d.CreateVertexShader(&vs_b, None, Some(&mut vs))
            .expect("vs");
        d.CreatePixelShader(&ps_b, None, Some(&mut ps)).expect("ps");
        d.CreateInputLayout(&elems, &vs_b, Some(&mut il))
            .expect("layout");
        d.CreateQuery(
            &D3D11_QUERY_DESC {
                Query: D3D11_QUERY_EVENT,
                MiscFlags: 0,
            },
            Some(&mut ev),
        )
        .expect("event query");
        d.CreateQuery(
            &D3D11_QUERY_DESC {
                Query: D3D11_QUERY_TIMESTAMP,
                MiscFlags: 0,
            },
            Some(&mut ts),
        )
        .expect("timestamp query");
    }
    let (vs, ps, il, ev, ts) = (
        vs.unwrap(),
        ps.unwrap(),
        il.unwrap(),
        ev.unwrap(),
        ts.unwrap(),
    );
    let mut pred = None;
    // SAFETY: as above.
    unsafe {
        d.CreatePredicate(
            &D3D11_QUERY_DESC {
                Query: D3D11_QUERY_OCCLUSION_PREDICATE,
                MiscFlags: 0,
            },
            Some(&mut pred),
        )
    }
    .expect("predicate");
    let pred = pred.unwrap();
    let deferred = || -> ID3D11DeviceContext {
        let mut dc = None;
        // SAFETY: a valid out pointer.
        unsafe { d.CreateDeferredContext(0, Some(&mut dc)) }.expect("deferred");
        dc.expect("deferred")
    };
    let map_write = |dc: &ID3D11DeviceContext, b: &ID3D11Buffer, ty, at: usize, v: u8, n: usize| {
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: the map holds the buffer's ByteWidth bytes; at + n is inside it.
        unsafe {
            dc.Map(b, 0, ty, 0, Some(&mut m)).expect("map");
            (m.pData as *mut u8).add(at).write_bytes(v, n);
            dc.Unmap(b, 0);
        }
    };
    // common bindings of a list
    let bind = |dc: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView, vb: &ID3D11Buffer| {
        // SAFETY: plain COM calls on live objects.
        unsafe {
            dc.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            dc.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: 32.0,
                Height: 32.0,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            dc.IASetInputLayout(&il);
            dc.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            dc.IASetVertexBuffers(0, 1, Some(&Some(vb.clone())), Some(&12), Some(&0));
            dc.VSSetShader(&vs, None);
            dc.PSSetShader(&ps, None);
            dc.VSSetConstantBuffers(0, Some(&[Some(draw_cb.clone()), Some(frame_cb.clone())]));
        }
    };
    let lists: Vec<ID3D11CommandList> = std::thread::scope(|s| {
        let rec_a = || {
            let dc = deferred();
            bind(&dc, &rtv0, &def_vb);
            // SAFETY: plain COM calls on live objects.
            unsafe {
                // a query outside a pass: a step at a mark (inside one, at a cut)
                dc.End(&ev);
                dc.ClearRenderTargetView(&rtv0, &[0.25, 0.5, 0.75, 1.0]);
                for i in 0..4u8 {
                    map_write(&dc, &draw_cb, D3D11_MAP_WRITE_DISCARD, 0, 10 + i, 256);
                    dc.Draw(3, u32::from(i));
                }
                dc.UpdateSubresource(&def_vb, 0, None, [7u8; 1024].as_ptr().cast(), 0, 0);
                dc.Draw(6, 0);
                dc.End(&ts);
                map_write(&dc, &draw_cb, D3D11_MAP_WRITE_DISCARD, 0, 99, 256);
                dc.Draw(3, 9);
                // a texture upload (a step at a cut)
                let px = [0x40u8; 32 * 4 * 4];
                let bx = D3D11_BOX {
                    left: 0,
                    top: 4,
                    front: 0,
                    right: 32,
                    bottom: 8,
                    back: 1,
                };
                dc.UpdateSubresource(&tex0, 0, Some(&bx), px.as_ptr().cast(), 32 * 4, 0);
                dc.Draw(3, 1);
                dc.End(&ev);
            }
            let mut l = None;
            // SAFETY: a valid out pointer.
            unsafe { dc.FinishCommandList(false, Some(&mut l)) }.expect("list a");
            l.expect("list a")
        };
        let rec_b = || {
            let dc = deferred();
            bind(&dc, &rtv1, &dyn_vb);
            let mut out = Vec::new();
            // SAFETY: plain COM calls on live objects.
            unsafe {
                dc.ClearRenderTargetView(&rtv1, &[1.0, 0.0, 0.0, 1.0]);
                map_write(&dc, &dyn_vb, D3D11_MAP_WRITE_DISCARD, 0, 3, 32 << 10);
                map_write(&dc, &draw_cb, D3D11_MAP_WRITE_DISCARD, 0, 20, 256);
                dc.Draw(3, 0);
                // more renames than a splice adds regions for: the last ones at cuts
                for i in 0..30u8 {
                    map_write(&dc, &dyn_vb, D3D11_MAP_WRITE_DISCARD, 0, 100 + i, 32 << 10);
                    dc.Draw(3, 0);
                }
                map_write(&dc, &dyn_vb, D3D11_MAP_WRITE_NO_OVERWRITE, 4096, 4, 4096);
                map_write(&dc, &draw_cb, D3D11_MAP_WRITE_DISCARD, 0, 21, 256);
                dc.Draw(3, 341);
                map_write(&dc, &small_vb, D3D11_MAP_WRITE_DISCARD, 0, 5, 4096);
                dc.IASetVertexBuffers(0, 1, Some(&Some(small_vb.clone())), Some(&12), Some(&0));
                dc.Draw(3, 0);
                let mut l = None;
                // the next list starts with this one's state
                dc.FinishCommandList(true, Some(&mut l)).expect("list b");
                out.push(l.expect("list b"));
                // reads the frame's constants and the inherited bindings only
                dc.Draw(6, 0);
                map_write(&dc, &draw_cb, D3D11_MAP_WRITE_DISCARD, 0, 22, 256);
                dc.Draw(3, 3);
                let mut l = None;
                dc.FinishCommandList(false, Some(&mut l)).expect("list b2");
                out.push(l.expect("list b2"));
            }
            out
        };
        let a = s.spawn(move || Raw(rec_a().into_raw() as usize));
        let b = s.spawn(move || {
            rec_b()
                .into_iter()
                .map(|l| Raw(l.into_raw() as usize))
                .collect::<Vec<_>>()
        });
        let mut v = vec![a.join().expect("thread a")];
        v.extend(b.join().expect("thread b"));
        // SAFETY: references the threads handed over.
        v.into_iter()
            .map(|Raw(p)| unsafe { ID3D11CommandList::from_raw(p as *mut c_void) })
            .collect()
    });
    // a serial list (predication)
    let serial = {
        let dc = deferred();
        bind(&dc, &rtv0, &def_vb);
        // SAFETY: plain COM calls on live objects.
        unsafe {
            dc.SetPredication(&pred, false);
            dc.SetPredication(None, false);
            dc.Draw(3, 0);
            let mut l = None;
            dc.FinishCommandList(false, Some(&mut l))
                .expect("serial list");
            l.expect("serial list")
        }
    };
    // a list binding stream-output targets (replayed: they outlast it on the consumer)
    let so_buf = buf(4096, D3D11_USAGE_DEFAULT, D3D11_BIND_STREAM_OUTPUT, 0);
    let so_list = {
        let dc = deferred();
        bind(&dc, &rtv0, &def_vb);
        // SAFETY: plain COM calls on live objects; the arrays outlive the calls.
        unsafe {
            dc.SOSetTargets(
                1,
                Some([Some(so_buf.clone())].as_ptr()),
                Some([0u32].as_ptr()),
            );
            dc.Draw(3, 0);
            let mut l = None;
            dc.FinishCommandList(true, Some(&mut l)).expect("so list");
            let first = l.expect("so list");
            // the next list starts with those targets bound (restored): it replays too
            dc.Draw(3, 3);
            dc.SOSetTargets(0, None, None);
            dc.Draw(3, 6);
            let mut l = None;
            dc.FinishCommandList(false, Some(&mut l))
                .expect("so list 2");
            [first, l.expect("so list 2")]
        }
    };
    for frame in 0..3u8 {
        // SAFETY: plain COM calls on live objects.
        unsafe {
            c.UpdateSubresource(&frame_cb, 0, None, [frame + 1; 256].as_ptr().cast(), 0, 0);
            c.ExecuteCommandList(&lists[0], false);
            // the immediate context's own work, with its own state (cleared after list a)
            bind(&c, &rtv1, &def_vb);
            map_write(&c, &draw_cb, D3D11_MAP_WRITE_DISCARD, 0, 50 + frame, 256);
            c.Draw(3, 0);
            c.ExecuteCommandList(&lists[1], true);
            // restored: the same bindings again
            c.Draw(6, 0);
            // a predicate set here: replayed (it would skip the list's steps, not its draws)
            c.SetPredication(&pred, false);
            c.ExecuteCommandList(&lists[2], true);
            c.SetPredication(None, false);
            c.ExecuteCommandList(&lists[2], false);
            c.ExecuteCommandList(&lists[0], true);
            c.Draw(3, 0);
            c.ExecuteCommandList(&serial, false);
            c.ExecuteCommandList(&so_list[0], true);
            c.ExecuteCommandList(&so_list[1], true);
            c.Flush();
        }
    }
    // the list with 24 renames of the dynamic buffer, again and again with nothing submitted
    for _ in 0..6 {
        // SAFETY: plain COM calls on live objects.
        unsafe { c.ExecuteCommandList(&lists[1], true) };
    }
    let regions = dyn_vb
        .cast::<ID3D11Resource>()
        .ok()
        .and_then(|r| {
            let b = fastcast::of::<Buffer, _>(&r)?;
            Some(b.dynamic.as_ref()?.lock().ok()?.versions.len())
        })
        .unwrap_or(0);
    // SAFETY: as above.
    unsafe { c.Flush() };
    // Flush is a hint that kicks only past a command count: submit a fence to drain it all
    let _ = rec(&gpu, |r| r.flush());
    let commands = rec(&gpu, |r| r.stats().commands).unwrap_or(0);
    let got = fold.lock().unwrap().take();
    let (after, cuts1) = (test_counts(), test_cuts());
    TEST_MODE.store(0, Ordering::SeqCst);
    (
        got,
        Seen {
            counts: (after.0 - before.0, after.1 - before.1, after.2 - before.2),
            cuts: (cuts1.0 - cuts0.0, cuts1.1 - cuts0.1, cuts1.2 - cuts0.2),
            commands,
            regions,
        },
    )
}

/// Resets the test switch however the test ends.
struct Reset;
impl Drop for Reset {
    fn drop(&mut self) {
        super::deferred::par::TEST_MODE.store(0, Ordering::SeqCst);
    }
}

/// The cut counts below are per-buffer DynMem's: a pooled dynamic buffer's writes are steps at cuts
/// (`par_write`), so the pool is off here; [`deferred_lists_spliced_with_the_dynamic_pool`] checks
/// the effects with it on.
#[test]
fn deferred_lists_spliced_give_the_replayed_effects() {
    let _devices = crate::com::test_devices::exclusive();
    let _reset = Reset;
    crate::dynpool::force(Some(false));
    let _pool = PoolReset;
    let (want, off) = run(1);
    assert_eq!(
        off.counts,
        (0, 0, 0),
        "switch off: nothing spliced or counted"
    );
    assert_eq!(off.cuts, (0, 0, 0), "switch off: no steps recorded");
    let draws = want.iter().filter(|e| e.starts_with("Draw")).count();
    assert!(draws >= 3 * 50, "{draws} draws: {want:#?}");
    let (got, s) = run(2);
    let on = s.counts;
    eprintln!(
        "deferred_lists_spliced_give_the_replayed_effects: {} effects, {draws} draws; on: {} spliced, {} serial, {} steps on the immediate context ({} recorded at marks, {} at cuts), {} submits before a splice; commands {} replayed, {} spliced; dynamic buffer regions {} replayed, {} spliced",
        want.len(),
        on.0,
        on.1,
        on.2,
        s.cuts.0,
        s.cuts.1,
        s.cuts.2,
        off.commands,
        s.commands,
        off.regions,
        s.regions
    );
    for (i, (a, b)) in want.iter().zip(&got).enumerate() {
        assert_eq!(a, b, "effect {i}");
    }
    assert_eq!(want.len(), got.len());
    assert_eq!(on.0, 3 * 4 + 6, "every chunk spliced");
    assert_eq!(
        on.1,
        3 * 4,
        "the predicated list, the Execute under a predicate, the stream-output list and the one restoring its targets replayed"
    );
    assert_eq!(
        s.cuts.0, 1,
        "list a's query outside a pass: a step at a mark"
    );
    assert_eq!(
        s.cuts.1,
        31 - 24 + 1 + 2,
        "steps at cuts: list b's renames past the cap and its 4 KiB vertex buffer write, list a's two queries inside a pass"
    );
    assert!(s.cuts.2 >= 1, "the re-executed renames submitted first");
    assert!(
        s.regions <= super::DYN_VERSIONS_SPLICE,
        "{} regions",
        s.regions
    );
}

/// `VMMATE_D3D_DYNPOOL` (on since the all-on build) under the splice: the same effects as the
/// replay, and every chunk spliced.
#[test]
fn deferred_lists_spliced_with_the_dynamic_pool() {
    let _devices = crate::com::test_devices::exclusive();
    let _reset = Reset;
    crate::dynpool::force(Some(true));
    let _pool = PoolReset;
    let (want, _) = run(1);
    let (got, s) = run(2);
    for (i, (a, b)) in want.iter().zip(&got).enumerate() {
        assert_eq!(a, b, "effect {i}");
    }
    assert_eq!(want.len(), got.len());
    assert_eq!(s.counts.0, 3 * 4 + 6, "every chunk spliced");
}

/// Gives the dynamic pool back to the environment's switch however the test ends.
struct PoolReset;
impl Drop for PoolReset {
    fn drop(&mut self) {
        crate::dynpool::force(None);
    }
}

#[test]
fn deferred_contexts_have_no_chunk_with_the_switch_off() {
    let _devices = crate::com::test_devices::shared();
    let _reset = Reset;
    super::deferred::par::TEST_MODE.store(1, Ordering::SeqCst);
    let (d, _c) = super::release_tests::device();
    let mut dc = None;
    // SAFETY: a valid out pointer.
    unsafe { d.CreateDeferredContext(0, Some(&mut dc)) }.expect("deferred");
    let dc = dc.expect("deferred");
    let def = dc
        .cast_object_ref::<Deferred>()
        .expect("our deferred context");
    assert!(def.par.is_none());
    // SAFETY: plain COM calls.
    unsafe { dc.Draw(3, 0) };
    let mut l = None;
    // SAFETY: a valid out pointer.
    unsafe { dc.FinishCommandList(false, Some(&mut l)) }.expect("list");
    let l = l.expect("list");
    assert!(
        l.cast_object_ref::<CommandList>()
            .expect("ours")
            .par
            .is_none()
    );
}

#[test]
fn deferred_par_defaults_to_mode_2_with_zero_the_kill_switch() {
    use super::deferred::par::mode_of;
    assert_eq!(mode_of(None), 2);
    assert_eq!(mode_of(Some("2")), 2);
    assert_eq!(mode_of(Some("1")), 1);
    assert_eq!(mode_of(Some("0")), 0);
}
