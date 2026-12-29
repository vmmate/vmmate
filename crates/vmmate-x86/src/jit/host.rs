//! The host OS under the JIT, one view for macOS and Linux (aarch64): the signal machine
//! context (general registers [`ss`], SIMD/FP registers [`ns`], fault syndrome [`esr`] and
//! address [`far`]), the code cache's W^X toggle and instruction-cache flush, and a few thread
//! and process calls.
//!
//! macOS is the product: its items are the kernel's `__darwin_mcontext64` fields and libSystem
//! calls, unchanged. Linux is for testing the JIT off the Mac (aarch64 hosts and qemu-user):
//! `struct sigcontext`'s general registers have the order and size of
//! Darwin's thread state, so [`Ss`] overlays them with Darwin's field names; [`Ns`] is the
//! fpsimd record, with Darwin's names. The syndrome comes from the esr record; where none is
//! written (qemu-user writes none) it is rebuilt from the siginfo and the faulting instruction
//! ([`synth_esr`]).

#[cfg(target_os = "macos")]
mod os {
    /// The signal's machine context (a pointer to the kernel's `__darwin_mcontext64`).
    pub(crate) type Mc = libc::mcontext_t;
    pub(crate) type Ss = libc::__darwin_arm_thread_state64;
    pub(crate) type Ns = libc::__darwin_arm_neon_state64;

    /// # Safety
    /// `ctx` is the ucontext the kernel passed to a signal handler of this thread.
    #[inline(always)]
    pub(crate) unsafe fn from_ctx(ctx: *mut libc::c_void, _info: *const libc::siginfo_t) -> Mc {
        // SAFETY: the caller's contract.
        unsafe { (*(ctx as *mut libc::ucontext_t)).uc_mcontext }
    }

    /// # Safety
    /// `mc` is a live signal context of this thread (for every accessor below).
    #[inline(always)]
    pub(crate) unsafe fn ss(mc: Mc) -> *mut Ss {
        // SAFETY: the caller's contract.
        unsafe { &raw mut (*mc).__ss }
    }

    #[inline(always)]
    pub(crate) unsafe fn ns(mc: Mc) -> *mut Ns {
        // SAFETY: the caller's contract.
        unsafe { &raw mut (*mc).__ns }
    }

    #[inline(always)]
    pub(crate) unsafe fn esr(mc: Mc) -> u32 {
        // SAFETY: the caller's contract.
        unsafe { (*mc).__es.__esr }
    }

    #[inline(always)]
    pub(crate) unsafe fn far(mc: Mc) -> u64 {
        // SAFETY: the caller's contract.
        unsafe { (*mc).__es.__far }
    }

    /// # Safety
    /// A fault signal's siginfo.
    #[inline(always)]
    pub(crate) unsafe fn si_addr(info: *const libc::siginfo_t) -> u64 {
        // SAFETY: the caller's contract.
        unsafe { (*info).si_addr as u64 }
    }

    unsafe extern "C" {
        fn pthread_jit_write_protect_np(enabled: libc::c_int);
        fn sys_icache_invalidate(start: *mut libc::c_void, len: usize);
    }

    /// The per-thread W^X toggle of MAP_JIT memory: true makes it execute-only on this thread.
    #[inline(always)]
    pub(crate) fn jit_write_protect(on: bool) {
        // SAFETY: the per-thread toggle; no memory is touched.
        unsafe { pthread_jit_write_protect_np(on as libc::c_int) };
    }

    /// # Safety
    /// `at..at+len` is mapped.
    #[inline(always)]
    pub(crate) unsafe fn icache_invalidate(at: usize, len: usize) {
        // SAFETY: the caller's contract.
        unsafe { sys_icache_invalidate(at as *mut libc::c_void, len) };
    }

    /// mmap flag of the code caches.
    pub(crate) const MAP_JIT: libc::c_int = libc::MAP_JIT;

    /// This thread's Mach port name (no reference taken).
    pub(crate) fn thread_port() -> u32 {
        // SAFETY: our own thread.
        unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) }
    }

    /// Fill `out` with random bytes.
    pub(crate) fn random_bytes(out: &mut [u8]) {
        // SAFETY: writes exactly `out`.
        unsafe { libc::arc4random_buf(out.as_mut_ptr().cast(), out.len()) };
    }

    /// The text of the loaded image holding `addr` (its __TEXT segment, which starts at the
    /// image's Mach-O header): [start, end), or None. Not async-signal-safe (dladdr).
    pub(crate) fn image_text(addr: usize) -> Option<(u64, u64)> {
        /// mach_header_64's fields up to ncmds (libc's own struct is deprecated).
        #[repr(C)]
        struct Header {
            magic: u32,
            cputype: i32,
            cpusubtype: i32,
            filetype: u32,
            ncmds: u32,
            sizeofcmds: u32,
            flags: u32,
            reserved: u32,
        }
        // SAFETY: dladdr fills `d`; a loaded image's header and load commands are mapped.
        unsafe {
            let mut d: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(addr as *const libc::c_void, &mut d) == 0 || d.dli_fbase.is_null() {
                return None;
            }
            let mh = d.dli_fbase as *const Header;
            if (*mh).magic != libc::MH_MAGIC_64 {
                return None;
            }
            let mut lc = mh.add(1) as *const u8;
            for _ in 0..(*mh).ncmds {
                let c = lc as *const libc::load_command;
                if (*c).cmd == libc::LC_SEGMENT_64 {
                    let s = &*(lc as *const libc::segment_command_64);
                    if s.segname[..7].iter().map(|&b| b as u8).eq(*b"__TEXT\0") {
                        let start = mh as u64;
                        return Some((start, start + s.vmsize));
                    }
                }
                lc = lc.add((*c).cmdsize as usize);
            }
            None
        }
    }
}

#[cfg(target_os = "linux")]
mod os {
    /// The signal's machine context, its fpsimd record and its fault syndrome (read or
    /// rebuilt once, in [`from_ctx`]).
    #[derive(Clone, Copy)]
    pub(crate) struct Mc {
        mc: *mut libc::mcontext_t,
        ns: *mut Ns,
        esr: u32,
    }

    /// `struct sigcontext`'s `regs[31], sp, pc, pstate`, named as Darwin's thread state.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct Ss {
        pub __x: [u64; 29],
        pub __fp: u64,
        pub __lr: u64,
        pub __sp: u64,
        pub __pc: u64,
        pub __cpsr: u32,
        pub __pad: u32,
    }

    /// The fpsimd record of the signal frame (`struct fpsimd_context`), named as Darwin's.
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(crate) struct Ns {
        head: [u32; 2],
        pub __fpsr: u32,
        pub __fpcr: u32,
        pub __v: [u128; 32],
    }

    const FPSIMD_MAGIC: u32 = 0x4650_8001;
    const ESR_MAGIC: u32 = 0x4553_5201;
    /// Offset of `__reserved` in the kernel's sigcontext (16-byte aligned after pstate; the
    /// libc crate's field is private).
    const RESERVED: usize = 288;
    const _: () = assert!(std::mem::offset_of!(libc::mcontext_t, pstate) == 272);
    const _: () = assert!(std::mem::offset_of!(libc::mcontext_t, regs) == 8);
    const _: () = assert!(std::mem::size_of::<Ss>() == 33 * 8 + 8);
    const _: () = assert!(std::mem::offset_of!(Ns, __v) == 16);

    /// Where a frame has no fpsimd record (never from Linux, which writes it first): reads see
    /// zeros, writes go nowhere that matters.
    static mut NO_NS: Ns = Ns {
        head: [0; 2],
        __fpsr: 0,
        __fpcr: 0,
        __v: [0; 32],
    };

    /// # Safety
    /// `ctx` is the ucontext the kernel passed to a signal handler of this thread, `info` its
    /// siginfo or null.
    pub(crate) unsafe fn from_ctx(ctx: *mut libc::c_void, info: *const libc::siginfo_t) -> Mc {
        // SAFETY: the caller's contract; the records lie inside the frame's __reserved area,
        // each header naming its size (the walk stops at the terminator or the area's end).
        unsafe {
            let mc = &raw mut (*(ctx as *mut libc::ucontext_t)).uc_mcontext;
            let base = (mc as *mut u8).add(RESERVED);
            let (mut ns, mut esr) = (&raw mut NO_NS, None);
            let mut off = 0usize;
            while off + 8 <= 4096 {
                let magic = *(base.add(off) as *const u32);
                let size = *(base.add(off + 4) as *const u32) as usize;
                if magic == 0 || size < 8 || off + size > 4096 {
                    break;
                }
                match magic {
                    FPSIMD_MAGIC => ns = base.add(off) as *mut Ns,
                    ESR_MAGIC => esr = Some(*(base.add(off + 8) as *const u64) as u32),
                    _ => {}
                }
                off += size;
            }
            let esr = match esr {
                Some(e) => e,
                None if info.is_null() => 0,
                None => {
                    let sig = (*info).si_signo;
                    let pc = (*mc).pc;
                    let addr = (*info).si_addr() as u64;
                    // (not at an instruction fetch fault: the word at pc is what faulted)
                    let word = (addr != pc && matches!(sig, libc::SIGSEGV | libc::SIGBUS))
                        .then(|| *(pc as *const u32));
                    super::synth_esr(sig, (*info).si_code, addr, pc, word)
                }
            };
            Mc { mc, ns, esr }
        }
    }

    /// # Safety
    /// `mc` is a live signal context of this thread (for every accessor below).
    #[inline(always)]
    pub(crate) unsafe fn ss(mc: Mc) -> *mut Ss {
        // SAFETY: the caller's contract; Ss overlays regs..pstate (asserted above).
        unsafe { (&raw mut (*mc.mc).regs).cast() }
    }

    #[inline(always)]
    pub(crate) unsafe fn ns(mc: Mc) -> *mut Ns {
        mc.ns
    }

    #[inline(always)]
    pub(crate) unsafe fn esr(mc: Mc) -> u32 {
        mc.esr
    }

    #[inline(always)]
    pub(crate) unsafe fn far(mc: Mc) -> u64 {
        // SAFETY: the caller's contract.
        unsafe { (*mc.mc).fault_address }
    }

    /// # Safety
    /// A fault signal's siginfo.
    #[inline(always)]
    pub(crate) unsafe fn si_addr(info: *const libc::siginfo_t) -> u64 {
        // SAFETY: the caller's contract.
        unsafe { (*info).si_addr() as u64 }
    }

    /// Linux maps the code caches read-write-execute: no per-thread toggle.
    #[inline(always)]
    pub(crate) fn jit_write_protect(_on: bool) {}

    unsafe extern "C" {
        /// libgcc / compiler-rt: clean the data cache and invalidate the instruction cache.
        fn __clear_cache(start: *mut libc::c_char, end: *mut libc::c_char);
    }

    /// # Safety
    /// `at..at+len` is mapped.
    #[inline(always)]
    pub(crate) unsafe fn icache_invalidate(at: usize, len: usize) {
        // SAFETY: the caller's contract.
        unsafe { __clear_cache(at as *mut libc::c_char, (at + len) as *mut libc::c_char) };
    }

    pub(crate) const MAP_JIT: libc::c_int = 0;

    /// This thread's kernel id (in the slot macOS gives the Mach port; the on-demand dump that
    /// reads it is macOS-only).
    pub(crate) fn thread_port() -> u32 {
        // SAFETY: no arguments.
        unsafe { libc::gettid() as u32 }
    }

    pub(crate) fn random_bytes(out: &mut [u8]) {
        let mut n = 0;
        while n < out.len() {
            // SAFETY: writes inside `out[n..]`.
            let r = unsafe { libc::getrandom(out[n..].as_mut_ptr().cast(), out.len() - n, 0) };
            if r > 0 {
                n += r as usize;
            } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                panic!("vmmate-x86: getrandom failed");
            }
        }
    }

    /// The text of the loaded object holding `addr` (its executable PT_LOAD segment):
    /// [start, end), or None. Not async-signal-safe (dl_iterate_phdr).
    pub(crate) fn image_text(addr: usize) -> Option<(u64, u64)> {
        struct Find {
            addr: u64,
            found: Option<(u64, u64)>,
        }
        unsafe extern "C" fn each(
            info: *mut libc::dl_phdr_info,
            _: usize,
            data: *mut libc::c_void,
        ) -> libc::c_int {
            // SAFETY: dl_iterate_phdr's object and our Find.
            unsafe {
                let (info, f) = (&*info, &mut *(data as *mut Find));
                for k in 0..info.dlpi_phnum as usize {
                    let ph = &*info.dlpi_phdr.add(k);
                    let lo = info.dlpi_addr + ph.p_vaddr;
                    if ph.p_type == libc::PT_LOAD
                        && ph.p_flags & libc::PF_X != 0
                        && (lo..lo + ph.p_memsz).contains(&f.addr)
                    {
                        f.found = Some((lo, lo + ph.p_memsz));
                        return 1;
                    }
                }
            }
            0
        }
        let mut f = Find {
            addr: addr as u64,
            found: None,
        };
        // SAFETY: `each` reads the objects' headers and writes only `f`.
        unsafe { libc::dl_iterate_phdr(Some(each), (&raw mut f).cast()) };
        f.found
    }
}

pub(crate) use os::*;

/// si_code values (the same on Linux and macOS; the libc crate lacks them for Linux).
#[cfg(test)]
const SEGV_MAPERR: i32 = 1;
pub(crate) const SEGV_ACCERR: i32 = 2;
pub(crate) const BUS_ADRALN: i32 = 1;

/// ESR_EL1 for a fault signal whose frame carries no esr record: the exception class
/// (instruction abort at `addr == pc`, else data abort), WnR from the instruction `word` at
/// `pc`, and a fault status from `si_code` (translation for SEGV_MAPERR, permission for
/// SEGV_ACCERR, alignment for BUS_ADRALN). 0 for other signals: no FP-trap class is made up
/// (qemu-user and most Linux hosts do not trap float exceptions).
#[cfg_attr(
    target_os = "macos",
    allow(dead_code, reason = "macOS frames always carry the ESR")
)]
pub(crate) fn synth_esr(sig: i32, code: i32, addr: u64, pc: u64, word: Option<u32>) -> u32 {
    const IL: u32 = 1 << 25;
    const TRANSLATION_L3: u32 = 0x07;
    const PERMISSION_L3: u32 = 0x0f;
    const ALIGNMENT: u32 = 0x21;
    const EXTERNAL: u32 = 0x10;
    let status = match (sig, code) {
        (libc::SIGSEGV, SEGV_ACCERR) => PERMISSION_L3,
        (libc::SIGSEGV, _) => TRANSLATION_L3,
        (libc::SIGBUS, BUS_ADRALN) => ALIGNMENT,
        (libc::SIGBUS, _) => EXTERNAL,
        _ => return 0,
    };
    if addr == pc {
        return 0x20 << 26 | IL | status;
    }
    let wnr = word.is_some_and(is_store) as u32;
    0x24 << 26 | IL | wnr << 6 | status
}

/// Does the A64 instruction `w` write memory (a store, or an atomic read-modify-write)?
/// Loads, prefetches and non-memory instructions are false.
#[cfg_attr(
    target_os = "macos",
    allow(dead_code, reason = "macOS frames always carry the ESR")
)]
pub(crate) fn is_store(w: u32) -> bool {
    // SVE stores (op0 = 0010, bits 31:29 = 111: ST1*, STNT1, ST2-4, STR): glibc's memcpy and
    // memset take them on SVE hosts (Neoverse V1 under qemu), and the interpreter writes guest
    // memory through them
    if w >> 25 & 0xf == 0b0010 {
        return w >> 29 == 0b111;
    }
    // loads and stores: op0 = x1x0 (bit 27 set, bit 25 clear)
    if w & 0x0a00_0000 != 0x0800_0000 {
        return false;
    }
    let bit = |n: u32| w >> n & 1 != 0;
    let simd = bit(26);
    match w >> 27 & 7 {
        // exclusive / ordered (CAS and CASP write whatever they compare) and SIMD structures
        0b001 => (!simd && bit(23) && bit(21)) || !bit(22),
        // load literal (bit 24 clear); RCpc unscaled LDAPUR/STLUR: opc 00 stores
        0b011 => bit(24) && !bit(23) && !bit(22),
        // pairs
        0b101 => !bit(22),
        // single registers
        _ => {
            let atomic = !bit(24) && bit(21) && w >> 10 & 3 == 0 && !simd;
            if atomic {
                // LDAPR (A=1, R=0, o3:opc = 1100) is the only plain load there
                return !(w >> 12 & 0xf == 0b1100 && bit(23) && !bit(22));
            }
            !bit(22) && (simd || !bit(23))
        }
    }
}

/// The address space as Linux reports it (`/proc/self/maps`; qemu-user emulates the file for its
/// guest): the Linux side of smc.rs's Mach region queries and of the readability probes.
#[cfg(target_os = "linux")]
pub(crate) mod maps {
    /// One line of `/proc/self/maps`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct Entry {
        pub start: u64,
        pub end: u64,
        /// PROT_* bits.
        pub prot: i32,
        /// File offset of `start`.
        pub off: u64,
        /// (device, inode) of the backing object; 0 for anonymous private memory.
        pub dev: u64,
        pub inode: u64,
        /// A MAP_SHARED mapping (`s` in the permissions).
        pub shared: bool,
    }

    /// The hex number at `line[*i..]` up to `stop` (consumed); None when empty or unterminated.
    fn hex(line: &[u8], i: &mut usize, stop: u8) -> Option<u64> {
        let s = *i;
        let mut v = 0u64;
        while *i < line.len() && line[*i] != stop {
            v = v.checked_mul(16)? + (line[*i] as char).to_digit(16)? as u64;
            *i += 1;
        }
        (*i > s && *i < line.len()).then(|| {
            *i += 1;
            v
        })
    }

    /// Parse one line's leading fields (`start-end perms offset major:minor inode`).
    pub(crate) fn parse(line: &[u8]) -> Option<Entry> {
        let mut i = 0;
        let start = hex(line, &mut i, b'-')?;
        let end = hex(line, &mut i, b' ')?;
        let perms = line.get(i..i + 4)?;
        i += 5;
        let mut prot = 0;
        for (k, (c, bit)) in [
            (b'r', libc::PROT_READ),
            (b'w', libc::PROT_WRITE),
            (b'x', libc::PROT_EXEC),
        ]
        .into_iter()
        .enumerate()
        {
            if perms[k] == c {
                prot |= bit;
            }
        }
        let off = hex(line, &mut i, b' ')?;
        let major = hex(line, &mut i, b':')?;
        let minor = hex(line, &mut i, b' ')?;
        let mut inode = 0u64;
        while i < line.len() && line[i].is_ascii_digit() {
            inode = inode.checked_mul(10)? + (line[i] - b'0') as u64;
            i += 1;
        }
        Some(Entry {
            start,
            end,
            prot,
            off,
            dev: major << 32 | minor,
            inode,
            shared: perms[3] == b's',
        })
    }

    /// The entry holding `addr`, or the first one above it; None past the last one.
    /// Async-signal-safe: open/read/close and buffers on the stack (smc's fault path asks).
    pub(crate) fn entry_at(addr: u64) -> Option<Entry> {
        // SAFETY: a NUL-terminated path; the descriptor is ours and closed below.
        let fd = unsafe {
            libc::open(
                c"/proc/self/maps".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // (small: smc's fault path calls this on a signal stack, std's 16 KB one on a thread
        // that never set its own; a 4 KB buffer overflowed it in a debug build)
        let mut buf = [0u8; 512];
        // the leading fields of the line being read (paths after them are cut)
        let mut line = [0u8; 160];
        let (mut n, mut found) = (0usize, None);
        'read: loop {
            // SAFETY: reads into our buffer.
            let got = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if got <= 0 {
                break;
            }
            for &c in &buf[..got as usize] {
                if c != b'\n' {
                    if n < line.len() {
                        line[n] = c;
                        n += 1;
                    }
                    continue;
                }
                let e = parse(&line[..n]);
                n = 0;
                if let Some(e) = e
                    && e.end > addr
                {
                    found = Some(e);
                    break 'read;
                }
            }
        }
        // SAFETY: our descriptor.
        unsafe { libc::close(fd) };
        found
    }

    /// Is the byte at `addr` readable? The kernel reads it for a write(2) into a pipe and
    /// fails with EFAULT instead of faulting (process_vm_readv would do, but qemu-user lacks
    /// it). The pipe is the process's, non-blocking; each successful probe takes its byte back.
    pub(crate) fn readable(addr: u64) -> bool {
        static PIPE: std::sync::OnceLock<[libc::c_int; 2]> = std::sync::OnceLock::new();
        let p = PIPE.get_or_init(|| {
            let mut p = [-1; 2];
            // SAFETY: writes the two descriptors.
            if unsafe { libc::pipe2(p.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) } != 0 {
                panic!("vmmate-x86: pipe2 failed");
            }
            p
        });
        // SAFETY: the kernel reads one byte at addr or fails; our byte buffer.
        unsafe {
            if libc::write(p[1], addr as *const libc::c_void, 1) != 1 {
                return false;
            }
            let mut b = 0u8;
            libc::read(p[0], (&raw mut b).cast(), 1);
        }
        true
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parse_reads_the_leading_fields() {
            let e = parse(b"7f12a000-7f12c000 rw-s 00004000 fe:01 123456    /dev/shm/x").unwrap();
            assert_eq!(
                e,
                Entry {
                    start: 0x7f12_a000,
                    end: 0x7f12_c000,
                    prot: libc::PROT_READ | libc::PROT_WRITE,
                    off: 0x4000,
                    dev: 0xfe << 32 | 1,
                    inode: 123_456,
                    shared: true,
                }
            );
            let a = parse(b"400000-47b000 r-xp 00000000 00:00 0").unwrap();
            assert_eq!(
                (a.prot, a.shared, a.inode),
                (libc::PROT_READ | libc::PROT_EXEC, false, 0)
            );
            assert!(parse(b"garbage").is_none());
        }

        #[test]
        fn entry_at_and_readable_see_our_own_mappings() {
            // SAFETY: a fresh mapping of ours, unmapped below.
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    0x4000,
                    libc::PROT_READ,
                    libc::MAP_PRIVATE | libc::MAP_ANON,
                    -1,
                    0,
                )
            } as u64;
            assert!(readable(p));
            let e = entry_at(p).unwrap();
            assert!(
                e.start <= p && e.end > p && e.prot & libc::PROT_READ != 0,
                "{e:?}"
            );
            // SAFETY: our mapping.
            unsafe { libc::mprotect(p as *mut libc::c_void, 0x4000, libc::PROT_NONE) };
            assert!(!readable(p));
            assert_eq!(entry_at(p).unwrap().prot, 0);
            // SAFETY: our mapping.
            unsafe { libc::munmap(p as *mut libc::c_void, 0x4000) };
            assert!(!readable(p));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_store_classifies_the_jits_memory_forms() {
        let stores = [
            0xf900_0020, // str x0, [x1]
            0xb900_0020, // str w0, [x1]
            0x3800_0020, // sturb w0, [x1]
            0xa9bf_7bfd, // stp x29, x30, [sp, #-16]!
            0x889f_fc20, // stlr w0, [x1]
            0x8800_7c20, // stxr w0, w0, [x1]
            0x88a0_7c41, // cas w0, w1, [x2]
            0xb820_0041, // ldadd w0, w1, [x2]
            0xb820_8041, // swp w0, w1, [x2]
            0x3c80_0000, // stur q0, [x0]
            0x3d80_0000, // str q0, [x0]
            0xfd00_0000, // str d0, [x0]
            0x9900_0020, // stlur w0, [x1]
            0x4c00_7000, // st1 {v0.16b}, [x0]
            0xe401_e401, // st1b {z1.b}, p1, [x0, x1] (SVE, glibc's memcpy)
            0xe580_4000, // str z0, [x0]
        ];
        let loads = [
            0xf940_0020, // ldr x0, [x1]
            0xb940_0020, // ldr w0, [x1]
            0x3880_0020, // ldursb x0, [x1]
            0xa9c1_7bfd, // ldp x29, x30, [sp, #16]!
            0x88df_fc20, // ldar w0, [x1]
            0x885f_7c20, // ldxr w0, [x1]
            0xb8bf_c020, // ldapr w0, [x1]
            0x3dc0_0000, // ldr q0, [x0]
            0xfd40_0000, // ldr d0, [x0]
            0x9940_0020, // ldapur w0, [x1]
            0x5800_0040, // ldr x0, #8 (literal)
            0x4c40_7000, // ld1 {v0.16b}, [x0]
            0xa400_4000, // ld1b {z0.b}, p0/z, [x0, x0] (SVE)
            0x8580_4000, // ldr z0, [x0]
            0xd503_201f, // nop
            0x8b02_0020, // add x0, x1, x2
        ];
        for w in stores {
            assert!(is_store(w), "{w:#010x} is a store");
        }
        for w in loads {
            assert!(!is_store(w), "{w:#010x} is not a store");
        }
    }

    #[test]
    fn synth_esr_matches_the_fields_the_handlers_read() {
        let w = synth_esr(
            libc::SIGSEGV,
            SEGV_ACCERR,
            0x1000,
            0x2000,
            Some(0xf900_0020),
        );
        assert_eq!((w >> 26, w & 1 << 6 != 0, w & 0x3f), (0x24, true, 0x0f));
        let r = synth_esr(
            libc::SIGSEGV,
            SEGV_MAPERR,
            0x1000,
            0x2000,
            Some(0xf940_0020),
        );
        assert_eq!((r >> 26, r & 1 << 6, r & 0x3f), (0x24, 0, 0x07));
        let x = synth_esr(libc::SIGSEGV, SEGV_MAPERR, 0x2000, 0x2000, None);
        assert_eq!(x >> 26, 0x20);
        let a = synth_esr(libc::SIGBUS, BUS_ADRALN, 0x1001, 0x2000, Some(0x88df_fc20));
        assert_eq!((a >> 26, a & 0x3f), (0x24, 0x21));
        assert_eq!(synth_esr(libc::SIGFPE, 0, 0, 0, None), 0);
    }
}
