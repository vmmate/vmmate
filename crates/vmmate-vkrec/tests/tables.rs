// SPDX-License-Identifier: LGPL-2.1-or-later
//! The generated tables: coverage of Wine's 277 vkCmd* ids, structural soundness, and the layouts of
//! the hand-written mirrors (docs/designs/vk-batch.md 4, items 2-3; the layouts against Wine's own
//! headers are scripts/gen-vkrec.py --c-check's).
mod common;

use common::*;
use vmmate_vkrec::cmds::{
    CMDS, FALLBACK_WHY, KINDS, NAMES, STRUCT_NAMES, STRUCTS, STYPES, UNIX_COUNT, VK_CMD_COUNT,
};
use vmmate_vkrec::desc::{Count, Kind, Ptr, Reason, What};

fn kind(name: &str) -> Kind {
    KINDS[id(name) as usize]
}

#[test]
fn every_vkcmd_is_recorded_or_falls_back_with_a_reason() {
    let cmds: Vec<usize> = (0..UNIX_COUNT)
        .filter(|&i| NAMES[i].starts_with("vkCmd"))
        .collect();
    assert_eq!(cmds.len(), VK_CMD_COUNT);
    assert_eq!(VK_CMD_COUNT, 277, "Wine 11.0's enum unix_call");
    let mut rec = 0;
    let mut fb = 0;
    for &i in &cmds {
        match KINDS[i] {
            Kind::Record(c) => {
                assert!((c as usize) < CMDS.len());
                rec += 1;
            }
            Kind::Fallback(r) => {
                assert!(
                    FALLBACK_WHY
                        .iter()
                        .any(|(n, why)| *n == NAMES[i] && !why.is_empty()),
                    "{} has a reason",
                    NAMES[i]
                );
                assert!((r as usize) < Reason::COUNT);
                fb += 1;
            }
            k => panic!("{} is {k:?}", NAMES[i]),
        }
    }
    assert_eq!(rec, CMDS.len());
    assert_eq!(fb, FALLBACK_WHY.len());
    assert_eq!(
        (rec, fb),
        (249, 28),
        "a change in coverage is a decision: update this line on purpose"
    );
    // nothing that is not a vkCmd* is recorded
    for i in 0..UNIX_COUNT {
        if !NAMES[i].starts_with("vkCmd") {
            assert!(
                !matches!(KINDS[i], Kind::Record(_) | Kind::Fallback(_)),
                "{}",
                NAMES[i]
            );
        }
    }
}

#[test]
fn the_lifetime_calls_are_where_wine_has_them() {
    for (name, k) in [
        ("vkBeginCommandBuffer", Kind::Begin),
        ("vkEndCommandBuffer", Kind::End),
        ("vkResetCommandBuffer", Kind::Reset),
        ("vkFreeCommandBuffers", Kind::Free),
        ("vkQueuePresentKHR", Kind::Present),
        ("vkResetCommandPool", Kind::ResetPool),
    ] {
        assert_eq!(kind(name), k);
        assert_eq!(KINDS.iter().filter(|&&x| x == k).count(), 1, "{name}");
    }
    assert_eq!(
        &NAMES[..3],
        [
            "init",
            "is_available_instance_function",
            "is_available_device_function"
        ]
    );
    for direct in [
        "vkQueueSubmit",
        "vkQueueSubmit2",
        "vkCreateDevice",
        "vkAllocateCommandBuffers",
    ] {
        assert_eq!(kind(direct), Kind::Direct, "{direct}");
    }
}

#[test]
fn the_hot_commands_are_recorded() {
    for name in [
        "vkCmdDraw",
        "vkCmdDrawIndexed",
        "vkCmdDrawIndirect",
        "vkCmdDrawIndexedIndirect",
        "vkCmdDrawIndirectCount",
        "vkCmdDrawIndexedIndirectCount",
        "vkCmdDispatch",
        "vkCmdDispatchIndirect",
        "vkCmdBindPipeline",
        "vkCmdBindDescriptorSets",
        "vkCmdBindDescriptorSets2",
        "vkCmdBindVertexBuffers",
        "vkCmdBindVertexBuffers2",
        "vkCmdBindIndexBuffer",
        "vkCmdBindIndexBuffer2",
        "vkCmdPushConstants",
        "vkCmdPushConstants2",
        "vkCmdSetViewport",
        "vkCmdSetScissor",
        "vkCmdSetViewportWithCount",
        "vkCmdSetScissorWithCount",
        "vkCmdSetBlendConstants",
        "vkCmdSetDepthBias",
        "vkCmdSetStencilReference",
        "vkCmdSetCullMode",
        "vkCmdSetPrimitiveTopology",
        "vkCmdSetDepthTestEnable",
        "vkCmdBeginRenderPass",
        "vkCmdBeginRenderPass2",
        "vkCmdNextSubpass",
        "vkCmdEndRenderPass",
        "vkCmdEndRenderPass2",
        "vkCmdBeginRendering",
        "vkCmdEndRendering",
        "vkCmdPipelineBarrier",
        "vkCmdPipelineBarrier2",
        "vkCmdCopyBuffer",
        "vkCmdCopyBuffer2",
        "vkCmdCopyImage",
        "vkCmdCopyBufferToImage",
        "vkCmdCopyBufferToImage2",
        "vkCmdCopyImageToBuffer",
        "vkCmdBlitImage",
        "vkCmdBlitImage2",
        "vkCmdResolveImage",
        "vkCmdClearColorImage",
        "vkCmdClearDepthStencilImage",
        "vkCmdClearAttachments",
        "vkCmdFillBuffer",
        "vkCmdUpdateBuffer",
        "vkCmdBeginQuery",
        "vkCmdEndQuery",
        "vkCmdResetQueryPool",
        "vkCmdWriteTimestamp",
        "vkCmdWriteTimestamp2",
        "vkCmdCopyQueryPoolResults",
        "vkCmdSetEvent",
        "vkCmdWaitEvents",
        "vkCmdWaitEvents2",
        "vkCmdBeginDebugUtilsLabelEXT",
        "vkCmdEndDebugUtilsLabelEXT",
        "vkCmdInsertDebugUtilsLabelEXT",
        "vkCmdBeginTransformFeedbackEXT",
        "vkCmdBindTransformFeedbackBuffersEXT",
    ] {
        assert!(
            matches!(kind(name), Kind::Record(_)),
            "{name} is {:?}",
            kind(name)
        );
    }
    for (name, r) in [
        ("vkCmdExecuteCommands", Reason::Lifetime),
        // their thunks unwrap another command buffer or a VkDeviceMemory
        ("vkCmdPreprocessGeneratedCommandsEXT", Reason::Lifetime),
        ("vkCmdBindTileMemoryQCOM", Reason::Lifetime),
        ("vkCmdPushDescriptorSet", Reason::NoAutoValidity),
        ("vkCmdSetPerformanceMarkerINTEL", Reason::ReturnsValue),
        ("vkCmdDrawMultiEXT", Reason::NoAutoValidity),
        ("vkCmdBuildAccelerationStructuresKHR", Reason::UnionPtr),
    ] {
        assert_eq!(kind(name), Kind::Fallback(r), "{name}");
    }
}

fn check_ptrs(owner: &str, size: u32, ptrs: &[Ptr]) {
    for p in ptrs {
        assert!(
            p.off % 8 == 0 && p.off + 8 <= size,
            "{owner}: pointer at {}",
            p.off
        );
        match p.count {
            Count::Field32(o) => assert!(o + 4 <= size, "{owner}: count at {o}"),
            Count::Field64(o) => assert!(o + 8 <= size, "{owner}: count at {o}"),
            Count::Fixed(n) => assert!(n > 0),
            Count::One => {}
        }
        match p.what {
            What::Struct(i) => assert!((i as usize) < STRUCTS.len(), "{owner}"),
            What::Bytes(n) => assert!(n > 0, "{owner}"),
            What::Next => assert_eq!(p.count, Count::One),
            What::CStr => {}
        }
    }
}

#[test]
fn every_descriptor_stays_inside_its_parent() {
    for (i, c) in CMDS.iter().enumerate() {
        assert!(
            c.size >= 8,
            "a command's params start with its VkCommandBuffer"
        );
        check_ptrs(&format!("cmd {i}"), c.size, c.ptrs);
    }
    for (i, s) in STRUCTS.iter().enumerate() {
        check_ptrs(STRUCT_NAMES[i], s.size, s.ptrs);
    }
    for w in STYPES.windows(2) {
        assert!(w[0].0 < w[1].0, "sorted, unique");
    }
    for &(_, i) in STYPES.iter() {
        let s = &STRUCTS[i as usize];
        assert!(s.size >= 16);
        assert!(
            s.ptrs.iter().any(|p| p.off == 8 && p.what == What::Next),
            "{} chains on",
            STRUCT_NAMES[i as usize]
        );
    }
}

fn struct_size(name: &str) -> usize {
    STRUCTS[STRUCT_NAMES
        .iter()
        .position(|n| *n == name)
        .unwrap_or_else(|| panic!("{name}"))]
    .size as usize
}

fn cmd_size(name: &str) -> usize {
    let Kind::Record(i) = kind(name) else {
        panic!("{name}")
    };
    CMDS[i as usize].size as usize
}

#[test]
fn the_test_mirrors_have_the_tables_layouts() {
    use std::mem::size_of;
    for (n, s) in [
        ("VkBufferImageCopy", size_of::<VkBufferImageCopy>()),
        ("VkMemoryBarrier2", size_of::<VkMemoryBarrier2>()),
        (
            "VkBufferMemoryBarrier2",
            size_of::<VkBufferMemoryBarrier2>(),
        ),
        ("VkImageMemoryBarrier2", size_of::<VkImageMemoryBarrier2>()),
        ("VkDependencyInfo", size_of::<VkDependencyInfo>()),
        (
            "VkSampleLocationsInfoEXT",
            size_of::<VkSampleLocationsInfoEXT>(),
        ),
        ("VkRenderingInfo", size_of::<VkRenderingInfo>()),
        (
            "VkRenderingAttachmentInfo",
            size_of::<VkRenderingAttachmentInfo>(),
        ),
        (
            "VkDeviceGroupRenderPassBeginInfo",
            size_of::<VkDeviceGroupRenderPassBeginInfo>(),
        ),
        ("VkRenderPassBeginInfo", size_of::<VkRenderPassBeginInfo>()),
        ("VkDebugUtilsLabelEXT", size_of::<VkDebugUtilsLabelEXT>()),
        (
            "VkAttachmentSampleLocationsEXT",
            size_of::<VkAttachmentSampleLocationsEXT>(),
        ),
        (
            "VkRenderPassSampleLocationsBeginInfoEXT",
            size_of::<VkRenderPassSampleLocationsBeginInfoEXT>(),
        ),
    ] {
        assert_eq!(struct_size(n), s, "{n}");
    }
    for (n, s) in [
        ("vkCmdDraw", size_of::<PDraw>()),
        ("vkCmdCopyBufferToImage", size_of::<PCopyBufferToImage>()),
        ("vkCmdPipelineBarrier2", size_of::<PPipelineBarrier2>()),
        ("vkCmdPushConstants", size_of::<PPushConstants>()),
        ("vkCmdUpdateBuffer", size_of::<PUpdateBuffer>()),
        ("vkCmdBeginRendering", size_of::<PBeginRendering>()),
        ("vkCmdBeginRenderPass", size_of::<PBeginRenderPass>()),
        ("vkCmdBindVertexBuffers2", size_of::<PBindVertexBuffers2>()),
        ("vkCmdSetViewport", size_of::<PSetViewport>()),
        ("vkCmdSetBlendConstants", size_of::<PSetBlendConstants>()),
        ("vkCmdBeginDebugUtilsLabelEXT", size_of::<PDebugLabel>()),
    ] {
        assert_eq!(cmd_size(n), s, "{n}");
    }
    assert_eq!(
        vmmate_vkrec::cmds::BEGIN_RESULT,
        std::mem::offset_of!(PBegin, result)
    );
    assert_eq!(
        vmmate_vkrec::cmds::END_RESULT,
        std::mem::offset_of!(PEnd, result)
    );
    assert_eq!(
        vmmate_vkrec::cmds::FREE_COUNT,
        std::mem::offset_of!(PFree, commandBufferCount)
    );
    assert_eq!(
        vmmate_vkrec::cmds::FREE_BUFFERS,
        std::mem::offset_of!(PFree, pCommandBuffers)
    );
}
