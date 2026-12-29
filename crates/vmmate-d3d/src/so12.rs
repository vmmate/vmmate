//! D3D12 stream output, the platform-independent part (docs/designs/d3d12-streamout.md section 4.1): the
//! SOSetTargets slot state, the pipeline's stream-output checks and the SO statistics query layout.
//! The COM layer (`com/d3d12`) copies the app's structs in and records; the executor runs it
//! (vmmate-gpu `so12.rs`, protocol `vmmate_gpucmd::cmd::MINOR_SO12`). Switch `VMMATE_D3D12_SO`
//! (default on; `=0`: pipelines with a stream-output declaration draw without it, SOSetTargets is
//! a no-op and SO statistics heaps are E_NOTIMPL, as before).

use std::sync::OnceLock;

/// `VMMATE_D3D12_SO` (on unless `=0`).
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D12_SO"))
}

/// D3D12_SO_BUFFER_SLOT_COUNT.
pub const SLOTS: usize = 4;

/// D3D12_ROOT_SIGNATURE_FLAG_ALLOW_STREAM_OUTPUT.
pub const ALLOW_STREAM_OUTPUT: u32 = 0x40;

/// D3D12_STREAM_OUTPUT_BUFFER_VIEW (GPU virtual addresses; 0: none).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct View {
    pub location: u64,
    pub size: u64,
    pub filled: u64,
}

/// SOSetTargets(`start`, `n`, `views`) on the list's slots: a null `views` unbinds the `n` slots
/// from `start`. Err (the call is dropped, as the debug layer reports it): slots past 3, or a view
/// count that does not match `n`.
pub fn set_targets(
    slots: &mut [View; SLOTS],
    start: u32,
    n: u32,
    views: Option<&[View]>,
) -> Result<(), &'static str> {
    let end = start
        .checked_add(n)
        .filter(|&e| e as usize <= SLOTS)
        .ok_or("SOSetTargets past slot 3")?;
    if views.is_some_and(|v| v.len() != n as usize) {
        return Err("SOSetTargets: view count does not match");
    }
    for (k, s) in (start..end).enumerate() {
        slots[s as usize] = views.map_or(View::default(), |v| v[k]);
    }
    Ok(())
}

/// The view as the executor binds it: None unbound (a null BufferLocation). The executor writes
/// whole 4-byte components, so the size rounds down to them. Err: an address the executor cannot
/// bind (D3D12 requires 4-byte alignment of both); the slot is then unbound.
pub fn bindable(v: &View) -> Result<Option<View>, &'static str> {
    if v.location == 0 {
        return Ok(None);
    }
    if !v.location.is_multiple_of(4) {
        return Err("SOSetTargets: BufferLocation is not 4-byte aligned: slot unbound");
    }
    if !v.filled.is_multiple_of(4) {
        return Err("SOSetTargets: BufferFilledSizeLocation is not 4-byte aligned: slot unbound");
    }
    Ok(Some(View {
        size: v.size & !3,
        ..*v
    }))
}

/// What a pipeline's stream-output declaration becomes.
#[derive(Debug, PartialEq, Eq)]
pub enum Pso {
    /// Created with stream output.
    Run,
    /// Created without it (logged once with the reason): draws rasterize, nothing is written.
    Skip(&'static str),
    /// E_INVALIDARG.
    Invalid(&'static str),
}

/// The checks before a pipeline's stream output is created: `root_flags` of its root signature
/// (None: none given), each entry's stream, whether it has tessellation.
pub fn pso(root_flags: Option<u32>, streams: impl IntoIterator<Item = u32>, tess: bool) -> Pso {
    if root_flags.is_some_and(|f| f & ALLOW_STREAM_OUTPUT == 0) {
        return Pso::Invalid("stream output under a root signature without ALLOW_STREAM_OUTPUT");
    }
    if streams.into_iter().any(|s| s != 0) {
        return Pso::Skip(
            "stream output to streams 1-3 is not supported yet: pipeline drawn without it",
        );
    }
    if tess {
        return Pso::Skip(
            "stream output after tessellation is not supported yet: pipeline drawn without it",
        );
    }
    Pso::Run
}

/// Bytes per SO statistics query in its heap's buffer: the begin words (primitives needed,
/// written), then the end words.
pub const QUERY_BYTES: u64 = 16;

/// D3D12_QUERY_TYPE_SO_STATISTICS_STREAM0..3: the stream.
pub fn query_stream(ty: i32) -> Option<u32> {
    (4..=7).contains(&ty).then(|| (ty - 4) as u32)
}

/// Where BeginQuery (`end` false) or EndQuery puts query `index`'s words.
pub fn query_offset(index: u32, end: bool) -> u64 {
    u64::from(index) * QUERY_BYTES + if end { 8 } else { 0 }
}

/// ResolveQueryData of `n` queries from `start` of a `count`-query heap into byte `off` of a
/// `dst_len`-byte buffer: (heap byte offset, destination offset). Err: dropped (the debug layer's
/// errors: queries past the heap, an offset not a multiple of 8, results past the buffer).
pub fn resolve(
    count: u32,
    start: u32,
    n: u32,
    dst_len: u64,
    off: u64,
) -> Result<u64, &'static str> {
    if n == 0 || start.checked_add(n).is_none_or(|e| e > count) {
        return Err("ResolveQueryData (SO statistics) past the heap: dropped");
    }
    if !off.is_multiple_of(8) {
        return Err("ResolveQueryData (SO statistics) offset not 8-byte aligned: dropped");
    }
    if off
        .checked_add(u64::from(n) * QUERY_BYTES)
        .is_none_or(|e| e > dst_len)
    {
        return Err("ResolveQueryData (SO statistics) past its destination: dropped");
    }
    Ok(query_offset(start, false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recorder::Recorder;
    use std::sync::{Arc, Mutex};
    use vmmate_gpucmd::{Any, Consumer, Ext, encode_record};

    fn view(location: u64) -> View {
        View {
            location,
            size: 4096,
            filled: 0x9000,
        }
    }

    #[test]
    fn set_targets_follows_d3d12_slots() {
        let mut s = [View::default(); SLOTS];
        set_targets(&mut s, 1, 2, Some(&[view(0x1000), view(0x2000)])).unwrap();
        assert_eq!(
            s,
            [View::default(), view(0x1000), view(0x2000), View::default()]
        );
        // a null pViews unbinds those slots only
        set_targets(&mut s, 2, 1, None).unwrap();
        assert_eq!(
            s,
            [
                View::default(),
                view(0x1000),
                View::default(),
                View::default()
            ]
        );
        // past slot 3, or wrapping: dropped, the slots unchanged
        assert!(set_targets(&mut s, 3, 2, None).is_err());
        assert!(set_targets(&mut s, u32::MAX, 2, None).is_err());
        assert!(set_targets(&mut s, 0, 2, Some(&[view(4)])).is_err());
        assert_eq!(s[1], view(0x1000));
        set_targets(&mut s, 0, 0, None).unwrap();
        assert_eq!(s[1], view(0x1000));
    }

    #[test]
    fn views_bind_aligned_or_not_at_all() {
        assert_eq!(bindable(&View::default()), Ok(None));
        let v = View {
            location: 0x1000,
            size: 4099,
            filled: 0,
        };
        // the executor's own word when BufferFilledSizeLocation is 0; whole components only
        assert_eq!(bindable(&v).unwrap().unwrap().size, 4096);
        assert!(
            bindable(&View {
                location: 0x1002,
                ..v
            })
            .is_err()
        );
        assert!(
            bindable(&View {
                filled: 0x2002,
                ..v
            })
            .is_err()
        );
        assert_eq!(bindable(&View { size: 3, ..v }).unwrap().unwrap().size, 0);
    }

    #[test]
    fn pipeline_checks() {
        assert_eq!(pso(Some(ALLOW_STREAM_OUTPUT | 1), [0, 0], false), Pso::Run);
        assert_eq!(pso(None, [0], false), Pso::Run);
        assert!(matches!(pso(Some(1), [0], false), Pso::Invalid(_)));
        // the root signature check comes first: E_INVALIDARG whatever the streams
        assert!(matches!(pso(Some(0), [1], true), Pso::Invalid(_)));
        assert!(matches!(
            pso(Some(ALLOW_STREAM_OUTPUT), [0, 2], false),
            Pso::Skip(_)
        ));
        assert!(matches!(
            pso(Some(ALLOW_STREAM_OUTPUT), [0], true),
            Pso::Skip(_)
        ));
    }

    #[test]
    fn query_layout_and_resolve_ranges() {
        assert_eq!(query_stream(4), Some(0));
        assert_eq!(query_stream(7), Some(3));
        assert_eq!(query_stream(3), None);
        assert_eq!(query_stream(8), None);
        assert_eq!((query_offset(3, false), query_offset(3, true)), (48, 56));
        assert_eq!(query_offset(u32::MAX, true), u64::from(u32::MAX) * 16 + 8);
        assert_eq!(resolve(8, 2, 6, 96, 0), Ok(32));
        assert!(resolve(8, 2, 7, 1 << 20, 0).is_err());
        assert!(resolve(8, u32::MAX, 2, 1 << 20, 0).is_err());
        assert!(resolve(8, 0, 0, 1 << 20, 0).is_err());
        assert!(resolve(8, 0, 1, 1 << 20, 4).is_err());
        assert_eq!(resolve(8, 0, 2, 40, 8), Ok(0));
        assert_eq!(
            resolve(8, 0, 2, 39, 8),
            Err("ResolveQueryData (SO statistics) past its destination: dropped")
        );
        assert!(resolve(8, 0, 1, u64::MAX, u64::MAX - 7).is_err());
    }

    /// A recorder whose consumer advertises protocol 1.`minor`, and the records it consumed.
    fn recorder_v(minor: u16) -> (Recorder, Arc<Mutex<Vec<Vec<u8>>>>) {
        let mut r = Recorder::new_host().expect("recorder");
        let (base, len) = r.ring_memory();
        // SAFETY: the ring outlives the kick hook (owned by the same recorder).
        let mut c = unsafe { Consumer::attach(base, len) }.expect("consumer");
        c.advertise_minor(minor);
        let log: Arc<Mutex<Vec<Vec<u8>>>> = Arc::default();
        let l = log.clone();
        r.set_kick(Box::new(move || {
            loop {
                let (bytes, fence) = match c.next_any() {
                    None => break,
                    Some(rec) => {
                        let cmd = rec.expect("valid command");
                        let fence = match cmd {
                            Any::Core(vmmate_gpucmd::Cmd::Fence { value }) => Some(value),
                            _ => None,
                        };
                        (encode_record(&cmd), fence)
                    }
                };
                l.lock().unwrap().push(bytes);
                if let Some(v) = fence {
                    c.signal_fence(v);
                }
            }
        }));
        (r, log)
    }

    fn exts(log: &Arc<Mutex<Vec<Vec<u8>>>>) -> Vec<String> {
        log.lock()
            .unwrap()
            .iter()
            .filter_map(|b| match vmmate_gpucmd::decode_any_record(b).ok()? {
                Any::Ext(
                    e @ (Ext::SetStreamOutputTargets12 { .. }
                    | Ext::StreamOutputQuery { .. }
                    | Ext::ResolveStreamOutputQueries { .. }),
                ) => Some(format!("{e:?}")),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn recorder_sends_so12_only_to_a_consumer_that_runs_it() {
        let minor = vmmate_gpucmd::cmd::MINOR_SO12;
        let (mut r, log) = recorder_v(minor - 1);
        assert!(!r.executes_so12());
        assert!(!r.so_targets12([(7, 0, 64, 0, 0); 4]));
        assert!(!r.so_query(7, 0));
        assert!(!r.resolve_so_queries((7, 0), 1, (8, 0), false));
        r.flush();
        assert!(exts(&log).is_empty());

        let (mut r, log) = recorder_v(minor);
        assert!(r.executes_so12());
        let mut t = [(0, 0, 0, 0, 0); 4];
        t[1] = (7, 256, 4096, 8, 12);
        assert!(r.so_targets12(t));
        assert!(r.so_query(9, 16));
        assert!(r.resolve_so_queries((9, 16), 2, (10, 8), true));
        r.flush();
        let got = exts(&log);
        let want = [
            format!(
                "{:?}",
                Ext::SetStreamOutputTargets12 {
                    buffers: [0, 7, 0, 0],
                    offsets: [0, 256, 0, 0],
                    sizes: [0, 4096, 0, 0],
                    filled: [0, 8, 0, 0],
                    filled_offsets: [0, 12, 0, 0],
                }
            ),
            format!(
                "{:?}",
                Ext::StreamOutputQuery {
                    buffer: 9,
                    offset: 16
                }
            ),
            format!(
                "{:?}",
                Ext::ResolveStreamOutputQueries {
                    src: 9,
                    src_offset: 16,
                    count: 2,
                    dst: 10,
                    dst_offset: 8,
                    zero: true,
                }
            ),
        ];
        assert_eq!(got, want);
    }
}
