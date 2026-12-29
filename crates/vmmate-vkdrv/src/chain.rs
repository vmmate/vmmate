//! `pNext` chains from the app: walked with a bound, read by `sType` before any other field, never
//! written. A chain that must change is copied up to its last changed node, with sizes from vk.xml
//! (`CHAIN_SIZES`); a node without a known size ahead of a change stops the copy.

use core::ffi::c_void;

use crate::vk::{BaseIn, CHAIN_SIZES};

/// Links walked before a chain counts as cyclic or hostile.
pub const MAX_LINKS: usize = 64;

/// The nodes of the chain that starts at `head`, in order.
///
/// # Safety
/// `head` is null or the start of a chain of valid `VkBaseInStructure`s (the app's promise).
pub unsafe fn nodes(head: *const c_void) -> Result<Vec<*const BaseIn>, String> {
    let mut out = Vec::new();
    let mut p = head.cast::<BaseIn>();
    while !p.is_null() {
        if out.len() == MAX_LINKS {
            return Err(format!(
                "a pNext chain longer than {MAX_LINKS} links (cyclic?)"
            ));
        }
        out.push(p);
        // SAFETY: p is a node of the app's chain (caller's contract); only its header is read.
        p = unsafe { (*p).p_next };
    }
    Ok(out)
}

/// The first node of type `s_type` in the chain at `head` (bounded walk).
///
/// # Safety
/// As [`nodes`].
pub unsafe fn find(head: *const c_void, s_type: i32) -> Option<*const BaseIn> {
    let mut p = head.cast::<BaseIn>();
    for _ in 0..MAX_LINKS {
        if p.is_null() {
            return None;
        }
        // SAFETY: as in nodes().
        let n = unsafe { &*p };
        if n.s_type == s_type {
            return Some(p);
        }
        p = n.p_next;
    }
    None
}

/// The size of a chain node vk.xml knows.
pub fn size_of_stype(s_type: i32) -> Option<usize> {
    CHAIN_SIZES
        .binary_search_by_key(&s_type, |e| e.0)
        .ok()
        .map(|i| CHAIN_SIZES[i].1)
}

/// What happens to one node of a chain being rebuilt.
pub enum Edit {
    Keep,
    Drop,
    /// Copied, then changed by the closure (which gets the copy's bytes, header included).
    Change(fn(&mut [u8])),
}

/// A rebuilt chain: owned copies of the changed prefix, linked to the untouched rest of the app's chain.
pub struct Rebuilt {
    _copies: Vec<Box<[u64]>>,
    pub head: *const c_void,
}

/// Rebuild the chain at `head` with `edit` deciding each node. Nodes after the last changed or dropped
/// one stay the app's own; the ones before it are copied (their sizes must be known).
///
/// # Safety
/// As [`nodes`]; the result borrows the app's chain, so it must not outlive the call it is built for.
pub unsafe fn rebuild(head: *const c_void, edit: impl Fn(i32) -> Edit) -> Result<Rebuilt, String> {
    // SAFETY: caller's contract.
    let list = unsafe { nodes(head) }?;
    // SAFETY: every node in list is a valid header.
    let kinds: Vec<(i32, Edit)> = list
        .iter()
        .map(|&n| unsafe { (*n).s_type })
        .map(|s| (s, edit(s)))
        .collect();
    let Some(last) = kinds.iter().rposition(|(_, e)| !matches!(e, Edit::Keep)) else {
        return Ok(Rebuilt {
            _copies: vec![],
            head,
        });
    };
    let rest: *const c_void = list.get(last + 1).map_or(core::ptr::null(), |p| p.cast());
    let mut copies: Vec<Box<[u64]>> = Vec::new();
    for (i, (s_type, e)) in kinds.iter().enumerate().take(last + 1) {
        if matches!(e, Edit::Drop) {
            continue;
        }
        let size = size_of_stype(*s_type)
            .ok_or_else(|| format!("cannot copy the chain: sType {s_type} (no size known) before a node that must change"))?;
        let mut buf = vec![0u64; size.div_ceil(8)].into_boxed_slice();
        // SAFETY: the node is a valid struct of type s_type, whose size vk.xml gives; buf holds size bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                list[i].cast::<u8>(),
                buf.as_mut_ptr().cast::<u8>(),
                size,
            )
        };
        if let Edit::Change(f) = e {
            // SAFETY: buf is size bytes long and 8-aligned.
            f(unsafe { core::slice::from_raw_parts_mut(buf.as_mut_ptr().cast::<u8>(), size) });
        }
        copies.push(buf);
    }
    // link: each copy's pNext to the next copy, the last one's to the untouched rest
    for k in 0..copies.len() {
        let next: *const c_void = copies.get(k + 1).map_or(rest, |b| b.as_ptr().cast());
        // SAFETY: every copy starts with a VkBaseOutStructure header.
        unsafe {
            (*copies[k].as_mut_ptr().cast::<crate::vk::BaseOut>()).p_next = next.cast_mut().cast()
        };
    }
    let head = copies.first().map_or(rest, |b| b.as_ptr().cast());
    Ok(Rebuilt {
        _copies: copies,
        head,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vk::*;

    #[test]
    fn a_cyclic_chain_is_refused_not_followed() {
        let mut a = BaseIn {
            s_type: 1,
            p_next: core::ptr::null(),
        };
        let b = BaseIn {
            s_type: 2,
            p_next: &a,
        };
        a.p_next = &b;
        // SAFETY: a and b form a (cyclic) chain of valid headers.
        let r = unsafe { nodes((&raw const a).cast()) };
        assert!(r.unwrap_err().contains("cyclic"));
        // SAFETY: as above.
        assert!(unsafe { find((&raw const a).cast(), 99) }.is_none());
    }

    #[test]
    fn rebuild_copies_the_prefix_drops_and_keeps_the_tail_untouched() {
        let tail = ProvokingVertexFeatures {
            s_type: 49, // Vulkan11Features: known size, but our struct is shorter, so never copied here
            p_next: core::ptr::null_mut(),
            provoking_vertex_last: 1,
            transform_feedback_preserves_provoking_vertex: 0,
        };
        let pv = ProvokingVertexFeatures {
            s_type: PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT,
            p_next: (&raw const tail).cast_mut().cast(),
            provoking_vertex_last: 1,
            transform_feedback_preserves_provoking_vertex: 0,
        };
        let mut f = Features([0; FEATURE_COUNT]);
        f.0[F_GEOMETRY_SHADER] = 1;
        let f2 = Features2 {
            s_type: PHYSICAL_DEVICE_FEATURES_2,
            p_next: (&raw const pv).cast_mut().cast(),
            features: f,
        };
        fn clear_gs(b: &mut [u8]) {
            let at = core::mem::offset_of!(Features2, features) + F_GEOMETRY_SHADER * 4;
            b[at..at + 4].copy_from_slice(&0u32.to_ne_bytes());
        }
        // SAFETY: f2 -> pv -> tail is a valid chain on this stack frame.
        let r = unsafe {
            rebuild((&raw const f2).cast(), |s| match s {
                PHYSICAL_DEVICE_FEATURES_2 => Edit::Change(clear_gs),
                PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT => Edit::Drop,
                _ => Edit::Keep,
            })
        }
        .unwrap();
        assert_ne!(r.head, (&raw const f2).cast(), "the changed node is a copy");
        // SAFETY: r.head is our copy of a Features2.
        let c = unsafe { &*r.head.cast::<Features2>() };
        assert_eq!(c.features.0[F_GEOMETRY_SHADER], 0);
        assert_eq!(
            c.p_next.cast_const(),
            (&raw const tail).cast(),
            "pv dropped, tail linked as is"
        );
        assert_eq!(
            f2.features.0[F_GEOMETRY_SHADER], 1,
            "the app's struct is untouched"
        );
        assert_eq!(pv.p_next.cast_const(), (&raw const tail).cast());
    }

    #[test]
    fn an_unknown_node_ahead_of_a_change_stops_the_copy() {
        let pv = ProvokingVertexFeatures {
            s_type: PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT,
            p_next: core::ptr::null_mut(),
            provoking_vertex_last: 1,
            transform_feedback_preserves_provoking_vertex: 0,
        };
        let odd = BaseIn {
            s_type: 0x7fff_0001,
            p_next: (&raw const pv).cast(),
        };
        // SAFETY: odd -> pv is a valid chain.
        let r = unsafe {
            rebuild((&raw const odd).cast(), |s| {
                if s == PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT {
                    Edit::Drop
                } else {
                    Edit::Keep
                }
            })
        };
        assert!(r.err().unwrap().contains("2147418113"));
        // nothing to change: the app's own head, nothing copied
        // SAFETY: as above.
        let r = unsafe { rebuild((&raw const odd).cast(), |_| Edit::Keep) }.unwrap();
        assert_eq!(r.head, (&raw const odd).cast());
    }

    #[test]
    fn the_size_table_is_sorted_and_knows_the_nodes_we_change() {
        assert!(CHAIN_SIZES.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(
            size_of_stype(PHYSICAL_DEVICE_FEATURES_2),
            Some(SIZE_VkPhysicalDeviceFeatures2)
        );
        assert_eq!(
            size_of_stype(PHYSICAL_DEVICE_PROVOKING_VERTEX_FEATURES_EXT),
            Some(SIZE_VkPhysicalDeviceProvokingVertexFeaturesEXT)
        );
        assert_eq!(
            size_of_stype(PIPELINE_RASTERIZATION_PROVOKING_VERTEX_STATE_CREATE_INFO_EXT),
            Some(SIZE_VkPipelineRasterizationProvokingVertexStateCreateInfoEXT)
        );
    }
}
