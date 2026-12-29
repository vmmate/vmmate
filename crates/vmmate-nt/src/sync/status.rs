// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! NT status codes and access rights K3 returns and checks (ntstatus.h / winnt.h values, as
//! documented by Microsoft).
#![allow(
    dead_code,
    reason = "a table of NT status and access values; not every one is used"
)]

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_WAIT_0: u32 = 0;
pub const STATUS_ABANDONED_WAIT_0: u32 = 0x80;
pub const STATUS_USER_APC: u32 = 0xC0;
pub const STATUS_ALERTED: u32 = 0x101;
pub const STATUS_TIMEOUT: u32 = 0x102;
pub const STATUS_PENDING: u32 = 0x103;
pub const STATUS_NO_YIELD_PERFORMED: u32 = 0x4000_0024;
pub const STATUS_TIMER_RESUME_IGNORED: u32 = 0x4000_0025;
pub const STATUS_INVALID_INFO_CLASS: u32 = 0xC000_0003;
pub const STATUS_INFO_LENGTH_MISMATCH: u32 = 0xC000_0004;
pub const STATUS_INVALID_HANDLE: u32 = 0xC000_0008;
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
pub const STATUS_NO_MEMORY: u32 = 0xC000_0017;
/// k9g: the server refuses a feed ring's detach or put-front while a data packet is in it.
pub const STATUS_DEVICE_BUSY: u32 = 0x8000_0011;
pub const STATUS_ACCESS_DENIED: u32 = 0xC000_0022;
pub const STATUS_OBJECT_TYPE_MISMATCH: u32 = 0xC000_0024;
pub const STATUS_INVALID_PARAMETER_MIX: u32 = 0xC000_0030;
pub const STATUS_MUTANT_NOT_OWNED: u32 = 0xC000_0046;
pub const STATUS_SEMAPHORE_LIMIT_EXCEEDED: u32 = 0xC000_0047;
pub const STATUS_NOT_IMPLEMENTED: u32 = 0xC000_0002;
pub const STATUS_INSUFFICIENT_RESOURCES: u32 = 0xC000_009A;
pub const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;
pub const STATUS_INVALID_PARAMETER_1: u32 = 0xC000_00EF;
pub const STATUS_MUTANT_LIMIT_EXCEEDED: u32 = 0xC000_0191;
pub const STATUS_HANDLE_NOT_CLOSABLE: u32 = 0xC000_0235;

/// Not an NT status: "this handle is a promoted local object; continue Wine's code with the
/// server handle written to the out parameter" (the C hooks of patch 0064 and the served
/// entries forward on it). Bit 29 (customer) set, never produced by Windows or Wine.
pub const VMM_FORWARD: u32 = 0xE1D0_0F0D;

pub const DELETE: u32 = 0x0001_0000;
pub const READ_CONTROL: u32 = 0x0002_0000;
pub const SYNCHRONIZE: u32 = 0x0010_0000;
pub const STANDARD_RIGHTS_REQUIRED: u32 = 0x000F_0000;
pub const STANDARD_RIGHTS_ALL: u32 = 0x001F_0000;
pub const ACCESS_SYSTEM_SECURITY: u32 = 0x0100_0000;
pub const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
pub const GENERIC_ALL: u32 = 0x1000_0000;
pub const GENERIC_EXECUTE: u32 = 0x2000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const GENERIC_READ: u32 = 0x8000_0000;

/// EVENT/SEMAPHORE/MUTANT/TIMER_QUERY_STATE.
pub const QUERY_STATE: u32 = 1;
/// EVENT/SEMAPHORE/TIMER_MODIFY_STATE.
pub const MODIFY_STATE: u32 = 2;
pub const EVENT_ALL_ACCESS: u32 = STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 3;
pub const SEMAPHORE_ALL_ACCESS: u32 = STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 3;
pub const MUTANT_ALL_ACCESS: u32 = STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 1;
pub const TIMER_ALL_ACCESS: u32 = STANDARD_RIGHTS_REQUIRED | SYNCHRONIZE | 3;

/// `DUPLICATE_CLOSE_SOURCE`, `DUPLICATE_SAME_ACCESS`, `DUPLICATE_SAME_ATTRIBUTES`.
pub const DUPLICATE_CLOSE_SOURCE: u32 = 1;
pub const DUPLICATE_SAME_ACCESS: u32 = 2;
pub const DUPLICATE_SAME_ATTRIBUTES: u32 = 4;

/// `OBJECT_ATTRIBUTES.Attributes` bits.
pub const OBJ_PROTECT_CLOSE: u32 = 0x01;
pub const OBJ_INHERIT: u32 = 0x02;
pub const OBJ_PERMANENT: u32 = 0x10;
pub const OBJ_EXCLUSIVE: u32 = 0x20;
pub const OBJ_CASE_INSENSITIVE: u32 = 0x40;
pub const OBJ_OPENIF: u32 = 0x80;
pub const OBJ_OPENLINK: u32 = 0x100;
pub const OBJ_KERNEL_HANDLE: u32 = 0x200;
pub const OBJ_FORCE_ACCESS_CHECK: u32 = 0x400;
