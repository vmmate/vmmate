// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! Setting and resetting msync events from the native server, exactly as a Wine client does
//! for `NtSetEvent` / `NtResetEvent`. That client is msync (Copyright (C) 2018 Zebediah Figura,
//! 2023 Marc-Aurel Zent, LGPL-2.1-or-later: `dlls/ntdll/unix/msync.c` and `server/msync.c` as
//! published in CodeWeavers' CrossOver source):
//! the event is a 16-byte record in a shared page the wineserver hands out as a Mach memory
//! entry through its bootstrap port `wine-<config dir inode>-msync`; setting it is an atomic
//! exchange of `signaled`, a shared ulock wake of every waiter on the record and, when the
//! record says several threads wait, a header-only message to the wineserver's pump.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, Ordering};

type MachPort = u32;
type KernReturn = i32;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MachMsgHeader {
    bits: u32,
    size: u32,
    remote_port: MachPort,
    local_port: MachPort,
    voucher_port: MachPort,
    id: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MapRequest {
    header: MachMsgHeader,
    entry: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PortDescriptor {
    name: MachPort,
    pad1: u32,
    // pad2: u16, disposition: u8, type: u8 (mach_msg_port_descriptor_t bit fields)
    bits: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MapReply {
    header: MachMsgHeader,
    descriptor_count: u32,
    descriptor: PortDescriptor,
    trailer: [u8; 32],
}

unsafe extern "C" {
    static mach_task_self_: MachPort;
    fn task_get_special_port(task: MachPort, which: i32, port: *mut MachPort) -> KernReturn;
    fn bootstrap_look_up(bp: MachPort, name: *const libc::c_char, sp: *mut MachPort) -> KernReturn;
    fn mach_port_allocate(task: MachPort, right: u32, name: *mut MachPort) -> KernReturn;
    fn mach_port_insert_right(
        task: MachPort,
        name: MachPort,
        poly: MachPort,
        poly_type: u32,
    ) -> KernReturn;
    fn mach_port_deallocate(task: MachPort, name: MachPort) -> KernReturn;
    fn mach_port_mod_refs(task: MachPort, name: MachPort, right: u32, delta: i32) -> KernReturn;
    fn mach_msg(
        msg: *mut MachMsgHeader,
        option: i32,
        send_size: u32,
        rcv_size: u32,
        rcv_name: MachPort,
        timeout: u32,
        notify: MachPort,
    ) -> KernReturn;
    fn mach_vm_map(
        target: MachPort,
        address: *mut u64,
        size: u64,
        mask: u64,
        flags: i32,
        object: MachPort,
        offset: u64,
        copy: i32,
        cur: i32,
        max: i32,
        inherit: u32,
    ) -> KernReturn;
    fn __ulock_wake(operation: u32, addr: *mut core::ffi::c_void, wake_value: u64) -> i32;
}

const TASK_BOOTSTRAP_PORT: i32 = 4;
const MACH_PORT_RIGHT_RECEIVE: u32 = 1;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_SEND_MSG: i32 = 1;
const MACH_RCV_MSG: i32 = 2;
const MACH_SEND_TIMEOUT: i32 = 0x10;
const MACH_RCV_TIMEOUT: i32 = 0x100;
const VM_FLAGS_ANYWHERE: i32 = 1;
const VM_PROT_DEFAULT: i32 = 3;
const VM_INHERIT_NONE: u32 = 2;
const UL_COMPARE_AND_WAIT_SHARED: u32 = 3;
const ULF_WAKE_ALL: u32 = 0x100;

fn bits(remote: u32, local: u32) -> u32 {
    remote | (local << 8)
}

pub struct Msync {
    port: MachPort,
    pagesize: usize,
    pages: HashMap<usize, usize>,
}

impl Msync {
    /// Look the wineserver's msync port up (`name` as Wine builds it).
    pub fn connect(name: &str, pagesize: usize) -> Option<Msync> {
        let cname = std::ffi::CString::new(name).ok()?;
        let mut bp: MachPort = 0;
        let mut port: MachPort = 0;
        // SAFETY: plain Mach calls with out-parameters on our stack.
        unsafe {
            if task_get_special_port(mach_task_self_, TASK_BOOTSTRAP_PORT, &mut bp) != 0 {
                return None;
            }
            if bootstrap_look_up(bp, cname.as_ptr(), &mut port) != 0 {
                return None;
            }
        }
        if pagesize == 0 || !pagesize.is_power_of_two() {
            return None;
        }
        Some(Msync {
            port,
            pagesize,
            pages: HashMap::new(),
        })
    }

    /// The mapping of shm page `entry` (requested from the wineserver once).
    fn page(&mut self, entry: usize) -> Option<usize> {
        if let Some(&a) = self.pages.get(&entry) {
            return Some(a);
        }
        // SAFETY: Mach messaging with buffers on our stack, as ntdll's request_shm_from_server.
        unsafe {
            let task = mach_task_self_;
            let mut reply_port: MachPort = 0;
            if mach_port_allocate(task, MACH_PORT_RIGHT_RECEIVE, &mut reply_port) != 0 {
                return None;
            }
            if mach_port_insert_right(task, reply_port, reply_port, MACH_MSG_TYPE_MAKE_SEND) != 0 {
                mach_port_mod_refs(task, reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
                return None;
            }
            #[repr(C)]
            union Buf {
                req: MapRequest,
                rep: MapReply,
            }
            let mut buf = Buf {
                rep: MapReply::default(),
            };
            buf.req = MapRequest {
                header: MachMsgHeader {
                    bits: bits(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_COPY_SEND),
                    size: core::mem::size_of::<MapRequest>() as u32,
                    remote_port: self.port,
                    local_port: reply_port,
                    voucher_port: 0,
                    id: 0,
                },
                entry: entry as i32,
            };
            let kr = mach_msg(
                &mut buf.req.header,
                MACH_SEND_MSG | MACH_RCV_MSG | MACH_SEND_TIMEOUT | MACH_RCV_TIMEOUT,
                core::mem::size_of::<MapRequest>() as u32,
                core::mem::size_of::<MapReply>() as u32,
                reply_port,
                5000,
                0,
            );
            let mut addr: u64 = 0;
            let mut ok = false;
            if kr == 0 {
                let mem = buf.rep.descriptor.name;
                let kr2 = mach_vm_map(
                    task,
                    &mut addr,
                    self.pagesize as u64,
                    0,
                    VM_FLAGS_ANYWHERE,
                    mem,
                    0,
                    0,
                    VM_PROT_DEFAULT,
                    VM_PROT_DEFAULT,
                    VM_INHERIT_NONE,
                );
                ok = kr2 == 0;
                mach_port_deallocate(task, mem);
            }
            mach_port_mod_refs(task, reply_port, MACH_PORT_RIGHT_RECEIVE, -1);
            mach_port_deallocate(task, reply_port);
            if !ok {
                return None;
            }
            self.pages.insert(entry, addr as usize);
            Some(addr as usize)
        }
    }

    fn record(&mut self, idx: u32) -> Option<*mut i32> {
        let off = idx as usize * 16;
        let base = self.page(off / self.pagesize)?;
        Some((base + off % self.pagesize) as *mut i32)
    }

    /// `msync_set_event_obj`
    pub fn set_event(&mut self, idx: u32) {
        let Some(rec) = self.record(idx) else { return };
        // SAFETY: `rec` points to a 16-byte record in a mapped shm page.
        unsafe {
            let signaled = &*(rec as *const AtomicI32);
            if signaled.swap(1, Ordering::SeqCst) == 0 {
                __ulock_wake(UL_COMPARE_AND_WAIT_SHARED | ULF_WAKE_ALL, rec.cast(), 0);
                let multiple = &*(rec.add(3) as *const AtomicI32);
                if multiple.load(Ordering::SeqCst) != 0 {
                    let mut h = MachMsgHeader {
                        bits: bits(MACH_MSG_TYPE_COPY_SEND, 0),
                        size: core::mem::size_of::<MachMsgHeader>() as u32,
                        remote_port: self.port,
                        local_port: 0,
                        voucher_port: 0,
                        id: idx as i32,
                    };
                    mach_msg(
                        &mut h,
                        MACH_SEND_MSG | MACH_SEND_TIMEOUT,
                        h.size,
                        0,
                        0,
                        1000,
                        0,
                    );
                }
            }
        }
    }

    /// `msync_reset_event_obj`
    pub fn reset_event(&mut self, idx: u32) {
        let Some(rec) = self.record(idx) else { return };
        // SAFETY: as above.
        unsafe { (*(rec as *const AtomicI32)).store(0, Ordering::SeqCst) };
    }
}
