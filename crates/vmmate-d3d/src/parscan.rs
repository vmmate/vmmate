//! The parallel replay's pre-scan (`VMMATE_D3D12_PARALLEL`, docs/designs/d3d12-parallel.md
//! sections 3 and 10): which recorded D3D12 commands keep their list on the queue thread.
//! Host-testable: the COM side (`com/d3d12/parallel.rs`) maps each command to an [`Op`].
//!
//! A worker replays a list earlier than the queue thread would, so it may only read what no
//! earlier list of the Execute can change: GPU memory through GPU commands in stream order, and
//! upload-heap memory on the CPU (the GPU never writes it, D3D12 forbids it as a copy
//! destination, and the app may not write it while work that reads it is pending). Readback
//! and CPU-visible custom memory are written by GPU work and by serial lists' CPU paths (query
//! results, readback copies) during the Execute, and reading GPU memory on the CPU is a
//! staging copy and Map(READ): those stay on the queue thread.
//!
//! This assumes a valid app. An invalid one that copies into an upload buffer (D3D12 refuses it
//! as a copy destination, our replay does it as a CPU memcpy) in an earlier serial list of the
//! same Execute could see a worker read the old bytes; the debug layer reports such a copy.

/// Where a resource's bytes live, as the replay reads them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mem {
    /// GPU memory (no CPU mapping).
    Gpu,
    /// An upload heap's CPU memory.
    Upload,
    /// Readback or CPU-visible custom memory (GPU-writable CPU memory).
    Cpu,
}

/// Why a list replays on the queue thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// Fewer commands than [`MIN_CMDS`]: the hand-off costs more than it saves.
    Small,
    Query,
    StreamOutput,
    Predication,
    Upscale,
    /// ExecuteIndirect reading GPU-written (or GPU) memory on the CPU.
    Indirect,
    /// A copy or resolve into or out of CPU memory other than an upload heap's.
    CpuCopy,
}

/// [`Why`] names, by discriminant (the summary line).
pub const WHY_NAMES: [&str; 7] = [
    "small",
    "query",
    "stream output",
    "predication",
    "upscale",
    "indirect",
    "CPU copy",
];

/// Lists shorter than this replay on the queue thread.
pub const MIN_CMDS: usize = 32;

/// A recorded command as the pre-scan sees it.
pub enum Op<'a, T> {
    /// Needs the queue thread whatever it touches.
    Serial(Why),
    /// ExecuteIndirect: `gpu_read` when the GPU reads the arguments in place (the plain
    /// dispatch signature without a count buffer); where the arguments and the count live.
    Indirect {
        gpu_read: bool,
        args: Mem,
        count: Option<Mem>,
    },
    /// CopyBufferRegion, CopyResource, CopyTextureRegion (a buffer footprint is its buffer).
    Copy { dst: Mem, src: Mem },
    /// ResolveSubresource.
    Resolve { dst: Mem, src: Mem },
    /// A bundle's commands.
    Bundle(&'a [T]),
    /// Anything else (state, draws, dispatches, clears, barriers...).
    Other,
}

/// Why `op` keeps its list on the queue thread (None: a worker may replay it).
pub fn why<T>(op: Op<'_, T>, classify: &impl Fn(&T) -> Op<'_, T>) -> Option<Why> {
    use Mem::*;
    match op {
        Op::Serial(w) => Some(w),
        Op::Indirect {
            gpu_read,
            args,
            count,
        } => {
            // read on the CPU: only upload memory is safe to read early. Read by the GPU: the
            // plain dispatch path still copies a non-in-place CPU buffer (`Replay::sync`)
            let ok = if gpu_read {
                matches!(args, Gpu | Upload)
            } else {
                args == Upload && count.is_none_or(|c| c == Upload)
            };
            (!ok).then_some(Why::Indirect)
        }
        Op::Copy { dst, src } => {
            (!(dst == Gpu && matches!(src, Gpu | Upload))).then_some(Why::CpuCopy)
        }
        Op::Resolve { dst, src } => (!(dst == Gpu && src == Gpu)).then_some(Why::CpuCopy),
        Op::Bundle(cmds) => cmds.iter().find_map(|c| why(classify(c), classify)),
        Op::Other => None,
    }
}

/// Whether list `cmds` may replay on a worker (Err: why not), each command mapped by
/// `classify`.
pub fn eligible<T>(cmds: &[T], classify: impl Fn(&T) -> Op<'_, T>) -> Result<(), Why> {
    if cmds.len() < MIN_CMDS {
        return Err(Why::Small);
    }
    cmds.iter()
        .find_map(|c| why(classify(c), &classify))
        .map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::Mem::*;
    use super::*;

    /// A stand-in for the recorded commands.
    enum C {
        Draw,
        Query,
        Indirect(bool, Mem, Option<Mem>),
        Copy(Mem, Mem),
        Resolve(Mem, Mem),
        Bundle(Vec<C>),
    }

    fn classify(c: &C) -> Op<'_, C> {
        match c {
            C::Draw => Op::Other,
            C::Query => Op::Serial(Why::Query),
            C::Indirect(g, a, n) => Op::Indirect {
                gpu_read: *g,
                args: *a,
                count: *n,
            },
            C::Copy(d, s) => Op::Copy { dst: *d, src: *s },
            C::Resolve(d, s) => Op::Resolve { dst: *d, src: *s },
            C::Bundle(b) => Op::Bundle(b),
        }
    }

    fn list(c: C) -> Vec<C> {
        let mut l: Vec<C> = (0..MIN_CMDS).map(|_| C::Draw).collect();
        l.insert(MIN_CMDS / 2, c);
        l
    }

    fn one(c: C) -> Result<(), Why> {
        eligible(&list(c), classify)
    }

    #[test]
    fn short_lists_and_queue_commands_stay_serial() {
        let short: Vec<C> = (0..MIN_CMDS - 1).map(|_| C::Draw).collect();
        assert_eq!(eligible(&short, classify), Err(Why::Small));
        assert_eq!(one(C::Draw), Ok(()));
        assert_eq!(one(C::Query), Err(Why::Query));
    }

    #[test]
    fn indirect_reads_only_upload_memory_on_a_worker() {
        let mems = [Gpu, Upload, Cpu];
        for args in mems {
            // the GPU reads the arguments in place: GPU or upload memory
            let want = if args == Cpu {
                Err(Why::Indirect)
            } else {
                Ok(())
            };
            assert_eq!(
                one(C::Indirect(true, args, None)),
                want,
                "gpu-read {args:?}"
            );
            for count in [None, Some(Gpu), Some(Upload), Some(Cpu)] {
                let ok = args == Upload && count.is_none_or(|c| c == Upload);
                let want = if ok { Ok(()) } else { Err(Why::Indirect) };
                assert_eq!(
                    one(C::Indirect(false, args, count)),
                    want,
                    "cpu-read {args:?} {count:?}"
                );
            }
        }
    }

    #[test]
    fn copies_write_gpu_memory_from_gpu_or_upload_memory() {
        let mems = [Gpu, Upload, Cpu];
        for dst in mems {
            for src in mems {
                let ok = dst == Gpu && src != Cpu;
                let want = if ok { Ok(()) } else { Err(Why::CpuCopy) };
                assert_eq!(one(C::Copy(dst, src)), want, "copy {dst:?} <- {src:?}");
                let ok = dst == Gpu && src == Gpu;
                let want = if ok { Ok(()) } else { Err(Why::CpuCopy) };
                assert_eq!(
                    one(C::Resolve(dst, src)),
                    want,
                    "resolve {dst:?} <- {src:?}"
                );
            }
        }
    }

    #[test]
    fn bundles_are_scanned_recursively() {
        let ok = C::Bundle(vec![
            C::Draw,
            C::Copy(Gpu, Upload),
            C::Indirect(false, Upload, None),
        ]);
        assert_eq!(one(ok), Ok(()));
        let deep = C::Bundle(vec![C::Draw, C::Bundle(vec![C::Draw, C::Copy(Cpu, Gpu)])]);
        assert_eq!(one(deep), Err(Why::CpuCopy));
        let counted = C::Bundle(vec![C::Indirect(false, Upload, Some(Gpu))]);
        assert_eq!(one(counted), Err(Why::Indirect));
    }

    #[test]
    fn the_first_serial_command_names_the_reason() {
        let mut l = list(C::Copy(Gpu, Cpu));
        l.push(C::Query);
        assert_eq!(eligible(&l, classify), Err(Why::CpuCopy));
        assert_eq!(WHY_NAMES[Why::CpuCopy as usize], "CPU copy");
        assert_eq!(WHY_NAMES[Why::Small as usize], "small");
    }
}
