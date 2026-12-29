// SPDX-License-Identifier: LGPL-2.1-or-later
//! Direct and recorded streams reach Wine's thunks with the same arguments, in the same order, while
//! the app's memory is scribbled over after every call (docs/designs/vk-batch.md 4, item 4).
mod common;

use common::*;
use std::ffi::c_void;
use std::ptr::null;
use vmmate_vkrec::rec::Mode;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn u32(&mut self) -> u32 {
        self.next() as u32
    }
    fn chance(&mut self, k: u64) -> bool {
        self.below(k) == 0
    }
}

fn rect(r: &mut Rng) -> VkRect2D {
    VkRect2D {
        offset: [r.u32() as i32, r.u32() as i32],
        extent: [r.u32(), r.u32()],
    }
}

fn sample_locations(r: &mut Rng, a: &mut App) -> *const c_void {
    let n = 1 + r.below(4) as usize;
    let locs: Vec<VkSampleLocationEXT> = (0..n)
        .map(|_| VkSampleLocationEXT {
            x: r.u32() as f32,
            y: r.u32() as f32,
        })
        .collect();
    let p = a.slice(&locs);
    a.put(VkSampleLocationsInfoEXT {
        sType: ST_SAMPLE_LOCATIONS_INFO_EXT,
        pNext: null(),
        sampleLocationsPerPixel: r.u32(),
        sampleLocationGridSize: [r.u32() & 0xff, r.u32() & 0xff],
        sampleLocationsCount: n as u32,
        pSampleLocations: p,
    })
    .cast()
}

fn device_group(r: &mut Rng, a: &mut App) -> *const c_void {
    let n = r.below(3) as usize;
    let areas: Vec<VkRect2D> = (0..n).map(|_| rect(r)).collect();
    let p = if n == 0 {
        null()
    } else {
        a.slice(&areas).cast_const()
    };
    a.put(VkDeviceGroupRenderPassBeginInfo {
        sType: ST_DEVICE_GROUP_RENDER_PASS_BEGIN_INFO,
        pNext: null(),
        deviceMask: r.u32(),
        deviceRenderAreaCount: n as u32,
        pDeviceRenderAreas: p,
    })
    .cast()
}

fn sample_info(r: &mut Rng, a: &mut App) -> VkSampleLocationsInfoEXT {
    let p = sample_locations(r, a);
    // SAFETY: just built.
    unsafe { *p.cast::<VkSampleLocationsInfoEXT>() }
}

fn rp_sample_locations(r: &mut Rng, a: &mut App, next: *const c_void) -> *const c_void {
    let mut lists = [null(), null()];
    let mut counts = [0u32; 2];
    for k in 0..2 {
        let n = r.below(3) as usize;
        let v: Vec<VkAttachmentSampleLocationsEXT> = (0..n)
            .map(|_| VkAttachmentSampleLocationsEXT {
                index: r.u32(),
                sampleLocationsInfo: sample_info(r, a),
            })
            .collect();
        counts[k] = n as u32;
        if n != 0 {
            lists[k] = a.slice(&v).cast_const();
        }
    }
    a.put(VkRenderPassSampleLocationsBeginInfoEXT {
        sType: ST_RENDER_PASS_SAMPLE_LOCATIONS_BEGIN_INFO_EXT,
        pNext: next,
        attachmentInitialSampleLocationsCount: counts[0],
        pAttachmentInitialSampleLocations: lists[0],
        postSubpassSampleLocationsCount: counts[1],
        pPostSubpassSampleLocations: lists[1],
    })
    .cast()
}

fn attachment(r: &mut Rng) -> VkRenderingAttachmentInfo {
    VkRenderingAttachmentInfo {
        sType: ST_RENDERING_ATTACHMENT_INFO,
        pNext: null(),
        imageView: r.next(),
        imageLayout: r.u32(),
        resolveMode: r.u32(),
        resolveImageView: r.next(),
        resolveImageLayout: r.u32(),
        loadOp: r.u32(),
        storeOp: r.u32(),
        clearValue: [r.u32(), r.u32(), r.u32(), r.u32()],
    }
}

/// Builds one random call in a's memory; returns its name and params.
fn op(r: &mut Rng, a: &mut App, cb: *mut FakeCb) -> (&'static str, *mut c_void) {
    match r.below(26) {
        0..=3 => {
            let p = a.put(PDraw {
                cb,
                vertexCount: r.u32(),
                instanceCount: r.u32(),
                firstVertex: r.u32(),
                firstInstance: r.u32(),
            });
            ("vkCmdDraw", p.cast())
        }
        4 | 5 => {
            let n = 1 + r.below(6) as usize;
            let regions: Vec<VkBufferImageCopy> = (0..n)
                .map(|_| VkBufferImageCopy {
                    bufferOffset: r.next(),
                    bufferRowLength: r.u32(),
                    bufferImageHeight: r.u32(),
                    imageSubresource: VkImageSubresourceLayers {
                        aspectMask: r.u32(),
                        mipLevel: r.u32(),
                        baseArrayLayer: r.u32(),
                        layerCount: r.u32(),
                    },
                    imageOffset: [r.u32() as i32, r.u32() as i32, r.u32() as i32],
                    imageExtent: [r.u32(), r.u32(), r.u32()],
                })
                .collect();
            let pr = a.slice(&regions);
            let p = a.put(PCopyBufferToImage {
                cb,
                srcBuffer: r.next(),
                dstImage: r.next(),
                dstImageLayout: r.u32(),
                regionCount: n as u32,
                pRegions: pr,
            });
            ("vkCmdCopyBufferToImage", p.cast())
        }
        6..=8 => {
            let nm = r.below(3) as usize;
            let nb = r.below(3) as usize;
            let ni = r.below(4) as usize;
            let mem: Vec<VkMemoryBarrier2> = (0..nm)
                .map(|_| VkMemoryBarrier2 {
                    sType: ST_MEMORY_BARRIER_2,
                    pNext: null(),
                    srcStageMask: r.next(),
                    srcAccessMask: r.next(),
                    dstStageMask: r.next(),
                    dstAccessMask: r.next(),
                })
                .collect();
            let buf: Vec<VkBufferMemoryBarrier2> = (0..nb)
                .map(|_| VkBufferMemoryBarrier2 {
                    sType: ST_BUFFER_MEMORY_BARRIER_2,
                    pNext: null(),
                    srcStageMask: r.next(),
                    srcAccessMask: r.next(),
                    dstStageMask: r.next(),
                    dstAccessMask: r.next(),
                    srcQueueFamilyIndex: r.u32(),
                    dstQueueFamilyIndex: r.u32(),
                    buffer: r.next(),
                    offset: r.next(),
                    size: r.next(),
                })
                .collect();
            let mut img = Vec::new();
            for _ in 0..ni {
                let next = if r.chance(2) {
                    sample_locations(r, a)
                } else {
                    null()
                };
                img.push(VkImageMemoryBarrier2 {
                    sType: ST_IMAGE_MEMORY_BARRIER_2,
                    pNext: next,
                    srcStageMask: r.next(),
                    srcAccessMask: r.next(),
                    dstStageMask: r.next(),
                    dstAccessMask: r.next(),
                    oldLayout: r.u32(),
                    newLayout: r.u32(),
                    srcQueueFamilyIndex: r.u32(),
                    dstQueueFamilyIndex: r.u32(),
                    image: r.next(),
                    subresourceRange: [r.u32(), r.u32(), r.u32(), r.u32(), r.u32()],
                });
            }
            // a count of 0 with a dangling pointer: nothing may read it
            let dangling = 0x10 as *const _;
            let pm = if nm == 0 {
                dangling
            } else {
                a.slice(&mem).cast_const()
            };
            let pb = if nb == 0 {
                null()
            } else {
                a.slice(&buf).cast_const()
            };
            let pi = if ni == 0 {
                null()
            } else {
                a.slice(&img).cast_const()
            };
            let d = a.put(VkDependencyInfo {
                sType: ST_DEPENDENCY_INFO,
                pNext: null(),
                dependencyFlags: r.u32(),
                memoryBarrierCount: nm as u32,
                pMemoryBarriers: pm,
                bufferMemoryBarrierCount: nb as u32,
                pBufferMemoryBarriers: pb,
                imageMemoryBarrierCount: ni as u32,
                pImageMemoryBarriers: pi,
            });
            let p = a.put(PPipelineBarrier2 {
                cb,
                pDependencyInfo: d,
            });
            ("vkCmdPipelineBarrier2", p.cast())
        }
        9 | 10 => {
            let n = 4 * (1 + r.below(32) as usize);
            let v: Vec<u8> = (0..n).map(|_| r.u32() as u8).collect();
            let pv = a.slice(&v);
            let p = a.put(PPushConstants {
                cb,
                layout: r.next(),
                stageFlags: r.u32(),
                offset: r.u32(),
                size: n as u32,
                pValues: pv,
            });
            ("vkCmdPushConstants", p.cast())
        }
        11 => {
            let n = 4 * (1 + r.below(64) as usize);
            let v: Vec<u8> = (0..n).map(|_| r.u32() as u8).collect();
            let pv = a.slice(&v);
            let p = a.put(PUpdateBuffer {
                cb,
                dstBuffer: r.next(),
                dstOffset: r.next(),
                dataSize: n as u64,
                pData: pv,
            });
            ("vkCmdUpdateBuffer", p.cast())
        }
        12 | 13 => {
            let n = r.below(4) as usize;
            let colors: Vec<VkRenderingAttachmentInfo> = (0..n).map(|_| attachment(r)).collect();
            let pc = if n == 0 {
                null()
            } else {
                a.slice(&colors).cast_const()
            };
            let depth = if r.chance(2) {
                a.put(attachment(r)).cast_const()
            } else {
                null()
            };
            let next = if r.chance(2) {
                device_group(r, a)
            } else {
                null()
            };
            let info = a.put(VkRenderingInfo {
                sType: ST_RENDERING_INFO,
                pNext: next,
                flags: r.u32(),
                renderArea: rect(r),
                layerCount: r.u32(),
                viewMask: r.u32(),
                colorAttachmentCount: n as u32,
                pColorAttachments: pc,
                pDepthAttachment: depth,
                pStencilAttachment: null(),
            });
            let p = a.put(PBeginRendering {
                cb,
                pRenderingInfo: info,
            });
            ("vkCmdBeginRendering", p.cast())
        }
        14 | 15 => {
            let n = r.below(5) as usize;
            let clears: Vec<[u32; 4]> = (0..n)
                .map(|_| [r.u32(), r.u32(), r.u32(), r.u32()])
                .collect();
            let pc = if n == 0 {
                null()
            } else {
                a.slice(&clears).cast_const()
            };
            // a chain of up to two members, the second with arrays of structs that embed a chained struct
            let mut next = if r.chance(3) {
                device_group(r, a)
            } else {
                null()
            };
            if r.chance(2) {
                next = rp_sample_locations(r, a, next);
            }
            let info = a.put(VkRenderPassBeginInfo {
                sType: ST_RENDER_PASS_BEGIN_INFO,
                pNext: next,
                renderPass: r.next(),
                framebuffer: r.next(),
                renderArea: rect(r),
                clearValueCount: n as u32,
                pClearValues: pc,
            });
            let p = a.put(PBeginRenderPass {
                cb,
                pRenderPassBegin: info,
                contents: r.u32(),
            });
            ("vkCmdBeginRenderPass", p.cast())
        }
        16 | 17 => {
            let n = 1 + r.below(4) as usize;
            let v: Vec<u64> = (0..4 * n).map(|_| r.next()).collect();
            let pb = a.slice(&v[..n]);
            let po = a.slice(&v[n..2 * n]);
            let ps = if r.chance(2) {
                a.slice(&v[2 * n..3 * n]).cast_const()
            } else {
                null()
            };
            let pt = if r.chance(2) {
                a.slice(&v[3 * n..]).cast_const()
            } else {
                null()
            };
            let p = a.put(PBindVertexBuffers2 {
                cb,
                firstBinding: r.u32(),
                bindingCount: n as u32,
                pBuffers: pb,
                pOffsets: po,
                pSizes: ps,
                pStrides: pt,
            });
            ("vkCmdBindVertexBuffers2", p.cast())
        }
        18 | 19 => {
            let n = 1 + r.below(3) as usize;
            let v: Vec<VkViewport> = (0..n)
                .map(|_| VkViewport {
                    v: [0; 6].map(|_: u8| r.u32() as f32),
                })
                .collect();
            let pv = a.slice(&v);
            let p = a.put(PSetViewport {
                cb,
                firstViewport: r.u32(),
                viewportCount: n as u32,
                pViewports: pv,
            });
            ("vkCmdSetViewport", p.cast())
        }
        20 => {
            let c = a.slice(&[
                r.u32() as f32,
                r.u32() as f32,
                r.u32() as f32,
                r.u32() as f32,
            ]);
            let p = a.put(PSetBlendConstants {
                cb,
                blendConstants: c,
            });
            ("vkCmdSetBlendConstants", p.cast())
        }
        21 | 22 => {
            let name: String = (0..r.below(40))
                .map(|_| (b'a' + r.below(26) as u8) as char)
                .collect();
            let s = a.cstr(&name);
            let l = a.put(VkDebugUtilsLabelEXT {
                sType: ST_DEBUG_UTILS_LABEL_EXT,
                pNext: null(),
                pLabelName: s,
                color: [r.u32() as f32, 0.5, 0.25, 1.0],
            });
            let p = a.put(PDebugLabel { cb, pLabelInfo: l });
            ("vkCmdBeginDebugUtilsLabelEXT", p.cast())
        }
        23 => {
            let p = a.put(PDebugLabel {
                cb,
                pLabelInfo: null(),
            });
            ("vkCmdEndDebugUtilsLabelEXT", p.cast())
        }
        _ => {
            // a fallback in the middle of the stream
            let n = 1 + r.below(3) as usize;
            let v: Vec<u64> = (0..n).map(|_| r.next()).collect();
            let pv = a.slice(&v);
            let p = a.put(PExecuteCommands {
                cb,
                commandBufferCount: n as u32,
                pCommandBuffers: pv,
            });
            ("vkCmdExecuteCommands", p.cast())
        }
    }
}

/// One recording of the stream with this seed: (the thunk log, unix transitions, fallbacks issued).
fn run(mode: Mode, seed: u64, len: usize) -> (Vec<(u32, u64)>, u64, u64) {
    reset_thread();
    let rec = recorder(mode);
    let mut cb = FakeCb::new();
    let mut r = Rng(seed);
    let mut fallbacks = 0;
    assert_eq!(begin(&rec, &mut cb), 0);
    for _ in 0..len {
        let mut a = App::new();
        let (name, p) = op(&mut r, &mut a, &mut *cb);
        if name == "vkCmdExecuteCommands" {
            fallbacks += 1;
        }
        // SAFETY: p is name's params struct in a's memory.
        unsafe { rec.call(id(name), p) };
        a.scribble();
    }
    assert_eq!(
        end(&rec, &mut cb),
        (0, 0),
        "End returns the End thunk's status and result"
    );
    free_cbs(&rec, &[&mut *cb]);
    rec.drain();
    let t = TRANSITIONS.get();
    assert_eq!(BAD.get(), 0);
    assert_eq!(ALLOCS.get(), 0, "every chunk and state freed");
    (take_log(), t, fallbacks)
}

#[test]
fn recorded_streams_reach_the_thunks_like_direct_ones() {
    let mut recorded_calls = 0;
    for seed in 1..400u64 {
        let len = 1 + (seed as usize * 7919) % 90;
        let (direct, td, fb) = run(Mode::Off, seed, len);
        let (batch, tb, fb2) = run(Mode::Batch, seed, len);
        assert_eq!(fb, fb2);
        assert_eq!(direct.len(), batch.len(), "seed {seed}");
        for (k, (d, b)) in direct.iter().zip(&batch).enumerate() {
            assert_eq!(
                d,
                b,
                "seed {seed} call {k}: {} direct, {} recorded",
                vmmate_vkrec::cmds::NAMES[d.0 as usize],
                vmmate_vkrec::cmds::NAMES[b.0 as usize]
            );
        }
        // Begin, End, Free and every op one transition each when direct; recorded: Begin, Free, and
        // one per fallback or End
        assert_eq!(td, 3 + len as u64, "seed {seed}");
        assert_eq!(tb, 3 + fb, "seed {seed}");
        recorded_calls += len as u64 - fb;
    }
    assert!(recorded_calls > 10_000, "{recorded_calls}");
}

#[test]
fn count_mode_counts_and_records_nothing() {
    let (direct, td, _) = run(Mode::Off, 77, 50);
    let (count, tc, _) = run(Mode::Count, 77, 50);
    assert_eq!(direct, count);
    assert_eq!(td, tc);
}
