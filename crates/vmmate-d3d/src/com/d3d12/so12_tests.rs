//! D3D12 stream output (`VMMATE_D3D12_SO=1`, crate::so12; docs/designs/d3d12-streamout.md): the
//! switch-off behaviour (runs anywhere a device opens) and the M-SO1 probes, which need the GPU
//! executor at protocol `MINOR_SO12` and the switch on: the DXIL probe shaders of
//! crates/vmmate-dxil/tests/so stream into D3D12 targets whose BufferFilledSize words, SO
//! statistics and bytes are checked against the shaders' math.

use super::objects::D12Device;
use super::*;

macro_rules! cso {
    ($n:literal) => {
        include_bytes!(concat!("../../../../vmmate-dxil/tests/so/so-", $n, ".cso"))
    };
}

fn device12() -> ID3D12Device {
    D12Device::create(None).expect("our D3D12 device")
}

fn so_heap_desc() -> D3D12_QUERY_HEAP_DESC {
    D3D12_QUERY_HEAP_DESC {
        Type: D3D12_QUERY_HEAP_TYPE_SO_STATISTICS,
        Count: 4,
        NodeMask: 0,
    }
}

/// Switch off (`VMMATE_D3D12_SO=0`): SO statistics heaps stay E_NOTIMPL and SOSetTargets records
/// nothing.
#[test]
fn stream_output_is_off_by_default() {
    if crate::so12::enabled() {
        eprintln!(
            "stream_output_is_off_by_default: skipped: VMMATE_D3D12_SO is on (=0 turns it off)"
        );
        return;
    }
    let dev = device12();
    let mut qh: Option<ID3D12QueryHeap> = None;
    // SAFETY: a valid description and out pointer.
    let r = unsafe { dev.CreateQueryHeap(&so_heap_desc(), &mut qh) };
    assert_eq!(r.err().map(|e| e.code()), Some(E_NOTIMPL));
    // SAFETY: plain creation calls with valid arguments.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    // SAFETY: as above.
    let list: ID3D12GraphicsCommandList =
        unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
            .expect("list");
    let v = D3D12_STREAM_OUTPUT_BUFFER_VIEW {
        BufferLocation: 0x1000,
        SizeInBytes: 64,
        BufferFilledSizeLocation: 0x2000,
    };
    // SAFETY: one view; the list records nothing for it.
    unsafe {
        list.SOSetTargets(0, Some(&[v]));
        list.Close().expect("close");
    }
}

fn committed(dev: &ID3D12Device, ty: D3D12_HEAP_TYPE, width: u64) -> ID3D12Resource {
    let hp = D3D12_HEAP_PROPERTIES {
        Type: ty,
        ..Default::default()
    };
    let state = match ty {
        D3D12_HEAP_TYPE_UPLOAD => D3D12_RESOURCE_STATE_GENERIC_READ,
        D3D12_HEAP_TYPE_READBACK => D3D12_RESOURCE_STATE_COPY_DEST,
        _ => D3D12_RESOURCE_STATE_COMMON,
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: width,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut r: Option<ID3D12Resource> = None;
    // SAFETY: valid arguments and out pointer.
    unsafe { dev.CreateCommittedResource(&hp, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut r) }
        .expect("CreateCommittedResource");
    r.expect("resource")
}

fn map(r: &ID3D12Resource) -> *mut u8 {
    let mut p = std::ptr::null_mut();
    // SAFETY: a mappable buffer, whole range.
    unsafe { r.Map(0, None, Some(&mut p)) }.expect("Map");
    p.cast()
}

/// One probe: the shaders, the declaration (stream 0), the vertices drawn, the word's value
/// before the draw, and what the target, the word and the statistics must hold after it.
struct Probe {
    name: &'static str,
    gs: Option<&'static [u8]>,
    decl: Vec<(windows_core::PCSTR, u8)>,
    stride: u32,
    vertices: u32,
    word: u32,
    /// The written primitives, each as its words (compared as a set for appending shaders).
    expect: Vec<Vec<u32>>,
    ordered: bool,
    filled: u32,
    /// (NumPrimitivesWritten, PrimitivesStorageNeeded).
    stats: (u64, u64),
}

const TEXCOORD: windows_core::PCSTR = windows_core::s!("TEXCOORD");
const VID: windows_core::PCSTR = windows_core::s!("VID");
const COLOR: windows_core::PCSTR = windows_core::s!("COLOR");

/// Vertex `i` of the probes: uv (i, 10 + i), SV_VertexID i (vs_main: color (uv, vid, 1)).
fn uv(i: u32) -> [f32; 2] {
    [i as f32, 10.0 + i as f32]
}

fn probes() -> Vec<Probe> {
    let f = |x: f32| x.to_bits();
    let vs_prim = |p: u32| {
        (0..3)
            .flat_map(|k| {
                let i = p * 3 + k;
                [f(uv(i)[0]), f(uv(i)[1]), i]
            })
            .collect::<Vec<u32>>()
    };
    let gs_fixed_prim = |p: u32| {
        (0..3)
            .flat_map(|k| {
                let i = p * 3 + k;
                [
                    f(uv(i)[0]),
                    f(uv(i)[1]),
                    f(i as f32),
                    f(p as f32),
                    f(uv(i)[0]),
                    f(uv(i)[1]),
                ]
            })
            .collect::<Vec<u32>>()
    };
    let varying_prim = |p: u32| {
        (0..3)
            .flat_map(|k| {
                let i = p * 3 + k;
                [f(uv(i)[0]), f(uv(i)[1]), f(i as f32), f(1.0)]
            })
            .collect::<Vec<u32>>()
    };
    vec![
        Probe {
            name: "VS-only",
            gs: None,
            decl: vec![(TEXCOORD, 2), (VID, 1)],
            stride: 12,
            vertices: 6,
            word: 0,
            expect: (0..2).map(vs_prim).collect(),
            ordered: true,
            filled: 72,
            stats: (2, 2),
        },
        Probe {
            name: "GS fixed",
            gs: Some(cso!("gs_fixed")),
            decl: vec![(COLOR, 4), (TEXCOORD, 2)],
            stride: 24,
            vertices: 6,
            word: 0,
            expect: (0..2).map(gs_fixed_prim).collect(),
            ordered: true,
            filled: 144,
            stats: (2, 2),
        },
        Probe {
            name: "GS varying (append)",
            gs: Some(cso!("gs_varying")),
            decl: vec![(COLOR, 4)],
            stride: 16,
            vertices: 18,
            word: 0,
            expect: [1, 3, 3, 5].into_iter().map(varying_prim).collect(),
            ordered: false,
            filled: 192,
            stats: (4, 4),
        },
        // an app word past the view (placed memory is not zeroed): the target is full, nothing
        // is written and the word is pulled down to the view's size
        Probe {
            name: "garbage word",
            gs: None,
            decl: vec![(TEXCOORD, 2), (VID, 1)],
            stride: 12,
            vertices: 6,
            word: 0xffff_fff0,
            expect: Vec::new(),
            ordered: true,
            filled: 4096,
            stats: (0, 2),
        },
    ]
}

/// M-SO1: the DXIL probes stream into D3D12 targets (SOSetTargets before SetPipelineState),
/// with an SO statistics query around each draw, all resolved on the GPU.
#[test]
fn stream_output_probes_write_d3d12_targets() {
    let test = "stream_output_probes_write_d3d12_targets";
    if !crate::com::executor_or_skip(test) {
        return;
    }
    if !crate::so12::enabled() {
        eprintln!("{test}: skipped: VMMATE_D3D12_SO=0");
        return;
    }
    let dev = device12();
    let (runs, in_order) = dev
        .cast_object_ref::<D12Device>()
        .ok()
        .and_then(|d| {
            rec(&d.core.gpu, |r| {
                (r.executes_so12(), r.streams_so12_in_order())
            })
        })
        .unwrap_or((false, false));
    if !runs {
        eprintln!("{test}: skipped: the engine's GPU executor does not run D3D12 stream output");
        return;
    }
    if !in_order {
        eprintln!("{test}: skipped: the engine's GPU executor is older than protocol 1.36");
        return;
    }
    let param = D3D12_ROOT_PARAMETER1 {
        ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
        Anonymous: D3D12_ROOT_PARAMETER1_0 {
            Constants: D3D12_ROOT_CONSTANTS {
                ShaderRegister: 0,
                RegisterSpace: 0,
                Num32BitValues: 4,
            },
        },
        ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
    };
    let root = |flags: D3D12_ROOT_SIGNATURE_FLAGS| {
        let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
            Version: D3D_ROOT_SIGNATURE_VERSION_1_1,
            Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
                Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                    NumParameters: 1,
                    pParameters: &param,
                    NumStaticSamplers: 0,
                    pStaticSamplers: std::ptr::null(),
                    Flags: D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT | flags,
                },
            },
        };
        // SAFETY: a valid description whose pointers outlive the call.
        let blob = unsafe { root_signature_model(&desc) }
            .expect("model")
            .serialize()
            .expect("serialize");
        // SAFETY: plain creation call with valid arguments.
        unsafe { dev.CreateRootSignature::<ID3D12RootSignature>(0, &blob) }.expect("root sig")
    };
    let rs = root(D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT);
    let no_so = root(D3D12_ROOT_SIGNATURE_FLAGS(0));
    let elements = [
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: windows_core::s!("POSITION"),
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32B32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 0,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
        D3D12_INPUT_ELEMENT_DESC {
            SemanticName: TEXCOORD,
            SemanticIndex: 0,
            Format: DXGI_FORMAT_R32G32_FLOAT,
            InputSlot: 0,
            AlignedByteOffset: 12,
            InputSlotClass: D3D12_INPUT_CLASSIFICATION_PER_VERTEX_DATA,
            InstanceDataStepRate: 0,
        },
    ];
    let code = |c: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: c.as_ptr().cast(),
        BytecodeLength: c.len(),
    };
    let vs = cso!("vs_main");
    // SAFETY: plain creation calls with valid arguments.
    let q: ID3D12CommandQueue =
        unsafe { dev.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default()) }.expect("queue");
    // SAFETY: as above.
    let fence: ID3D12Fence = unsafe { dev.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.expect("fence");
    // SAFETY: as above.
    let alloc: ID3D12CommandAllocator =
        unsafe { dev.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT) }.expect("alloc");
    let mut qh: Option<ID3D12QueryHeap> = None;
    // SAFETY: a valid description and out pointer.
    unsafe { dev.CreateQueryHeap(&so_heap_desc(), &mut qh) }.expect("SO statistics heap");
    let qh = qh.expect("heap");
    const SIZE: u64 = 4096;
    let vb = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 18 * 20);
    let init = committed(&dev, D3D12_HEAP_TYPE_UPLOAD, 256);
    let target = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, SIZE);
    let word = committed(&dev, D3D12_HEAP_TYPE_DEFAULT, 256);
    let back = committed(&dev, D3D12_HEAP_TYPE_READBACK, SIZE + 256);
    // SAFETY: 18 vertices of 20 bytes in the upload mapping.
    unsafe {
        let p = map(&vb).cast::<f32>();
        for i in 0..18u32 {
            let v = [i as f32, 0.5, 0.0, uv(i)[0], uv(i)[1]];
            std::ptr::copy_nonoverlapping(v.as_ptr(), p.add(i as usize * 5), 5);
        }
    }
    let (initp, backp) = (map(&init), map(&back));
    for (k, p) in probes().into_iter().enumerate() {
        let decl: Vec<D3D12_SO_DECLARATION_ENTRY> = p
            .decl
            .iter()
            .map(|&(name, count)| D3D12_SO_DECLARATION_ENTRY {
                Stream: 0,
                SemanticName: name,
                SemanticIndex: 0,
                StartComponent: 0,
                ComponentCount: count,
                OutputSlot: 0,
            })
            .collect();
        let strides = [p.stride];
        let desc = |sig: &ID3D12RootSignature| D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(sig.clone())),
            VS: code(vs),
            GS: p.gs.map_or(D3D12_SHADER_BYTECODE::default(), code),
            StreamOutput: D3D12_STREAM_OUTPUT_DESC {
                pSODeclaration: decl.as_ptr(),
                NumEntries: decl.len() as u32,
                pBufferStrides: strides.as_ptr(),
                NumStrides: 1,
                RasterizedStream: D3D12_SO_NO_RASTERIZED_STREAM,
            },
            SampleMask: u32::MAX,
            RasterizerState: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: elements.as_ptr(),
                NumElements: elements.len() as u32,
            },
            PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        // SAFETY: a valid description whose pointers outlive the call.
        let refused =
            unsafe { dev.CreateGraphicsPipelineState::<ID3D12PipelineState>(&desc(&no_so)) };
        assert_eq!(
            refused.err().map(|e| e.code()),
            Some(E_INVALIDARG),
            "{}: a root signature without ALLOW_STREAM_OUTPUT",
            p.name
        );
        // SAFETY: as above.
        let pso = unsafe { dev.CreateGraphicsPipelineState::<ID3D12PipelineState>(&desc(&rs)) }
            .unwrap_or_else(|e| panic!("{}: CreateGraphicsPipelineState: {e}", p.name));
        // SAFETY: 256 bytes of the upload mapping; the GPU is done with it (fence).
        unsafe {
            std::ptr::write_bytes(initp, 0, 256);
            initp.cast::<u32>().write(p.word);
        }
        // SAFETY: as above.
        let list: ID3D12GraphicsCommandList =
            unsafe { dev.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None) }
                .expect("list");
        let scale = [1.0f32; 4];
        // SAFETY: live objects; every range inside its buffer; waits for the fence.
        unsafe {
            list.CopyBufferRegion(&word, 0, &init, 0, 256);
            list.CopyBufferRegion(&target, 0, &init, 4, 252);
            list.SOSetTargets(
                0,
                Some(&[D3D12_STREAM_OUTPUT_BUFFER_VIEW {
                    BufferLocation: target.GetGPUVirtualAddress(),
                    SizeInBytes: SIZE,
                    BufferFilledSizeLocation: word.GetGPUVirtualAddress(),
                }]),
            );
            list.SetPipelineState(&pso);
            list.SetGraphicsRootSignature(&rs);
            list.SetGraphicsRoot32BitConstants(0, 4, scale.as_ptr().cast(), 0);
            list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            list.IASetVertexBuffers(
                0,
                Some(&[D3D12_VERTEX_BUFFER_VIEW {
                    BufferLocation: vb.GetGPUVirtualAddress(),
                    SizeInBytes: 18 * 20,
                    StrideInBytes: 20,
                }]),
            );
            list.BeginQuery(&qh, D3D12_QUERY_TYPE_SO_STATISTICS_STREAM0, 1);
            list.DrawInstanced(p.vertices, 1, 0, 0);
            list.EndQuery(&qh, D3D12_QUERY_TYPE_SO_STATISTICS_STREAM0, 1);
            list.CopyBufferRegion(&back, 0, &target, 0, SIZE);
            list.CopyBufferRegion(&back, SIZE, &word, 0, 4);
            list.ResolveQueryData(
                &qh,
                D3D12_QUERY_TYPE_SO_STATISTICS_STREAM0,
                1,
                1,
                &back,
                SIZE + 16,
            );
            list.ResolveQueryData(
                &qh,
                D3D12_QUERY_TYPE_SO_STATISTICS_STREAM2,
                1,
                1,
                &back,
                SIZE + 32,
            );
            list.Close().expect("close");
            q.ExecuteCommandLists(&[Some(list.cast().expect("list"))]);
            let v = k as u64 + 1;
            q.Signal(&fence, v).expect("signal");
            fence
                .SetEventOnCompletion(v, HANDLE::default())
                .expect("wait");
        }
        // SAFETY: SIZE + 256 bytes of the readback mapping; the GPU is done (fence).
        let got =
            unsafe { std::slice::from_raw_parts(backp.cast::<u32>(), (SIZE as usize + 256) / 4) };
        let at = SIZE as usize / 4;
        assert_eq!(got[at], p.filled, "{}: BufferFilledSize", p.name);
        let stats = |w: usize| {
            (
                u64::from(got[w]) | u64::from(got[w + 1]) << 32,
                u64::from(got[w + 2]) | u64::from(got[w + 3]) << 32,
            )
        };
        assert_eq!(
            stats(at + 4),
            p.stats,
            "{}: SO statistics (written, needed)",
            p.name
        );
        assert_eq!(stats(at + 8), (0, 0), "{}: stream 2 statistics", p.name);
        let words = p.expect.first().map_or(0, Vec::len);
        let mut prims: Vec<Vec<u32>> = (0..p.expect.len())
            .map(|i| got[i * words..(i + 1) * words].to_vec())
            .collect();
        let mut want = p.expect.clone();
        if !p.ordered {
            prims.sort();
            want.sort();
        }
        assert_eq!(prims, want, "{}: the targets' primitives", p.name);
        let end = p.expect.len() * words;
        assert!(
            got[end..at].iter().all(|&w| w == 0),
            "{}: nothing past the primitives",
            p.name
        );
    }
}
