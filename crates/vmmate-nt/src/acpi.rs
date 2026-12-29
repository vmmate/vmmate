// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The `ACPI` and `FIRM` firmware table providers of `SystemFirmwareTableInformation`
//! (`EnumSystemFirmwareTables` / `GetSystemFirmwareTable`; docs/designs/perf-quickwins.md §7).
//!
//! A Mac has no ACPI, so the tables are synthesised from the facts ntdll already reports, and
//! they agree with them:
//! - **FACP** (FADT, revision 6, ACPI 6.5 layout, 276 bytes): hardware-reduced (no PM timer, SCI,
//!   FACS or legacy blocks), `X_DSDT` pointing at a synthetic address.
//! - **APIC** (MADT, revision 5): one Local APIC per logical processor with APIC ID = processor
//!   number (what the x86 emulator's CPUID leaves 1 and 0xB report, vmmate-x86 `current_cpu`),
//!   one I/O APIC, one Local APIC NMI for all processors. An x86 view: the programs that parse it
//!   are emulated x86 code whose CPUID shows an x86 topology.
//! - **SRAT** (revision 3): every processor and all memory (`hw.memsize`) in proximity domain 0,
//!   the single NUMA node engine patch 0243 reports.
//! - **DSDT** (revision 2): an empty `\_SB` scope.
//!
//! Enumeration lists the signatures as Windows does (4 bytes each, so a little-endian DWORD:
//! C code writes `'PCAF'` for FACP). The processor count comes from ntdll (`NumberOfProcessors`,
//! detected at run time on any M1-M6 core mix, `WINENCPU` included), so nothing assumes the
//! test machine. `FIRM` (the legacy BIOS ROM regions): a UEFI machine without them, so the
//! enumeration succeeds empty and a Get finds nothing.
//!
//! Pure builder, no allocation, no statics: each call writes into a stack buffer and copies.

/// `'ACPI'` and `'FIRM'` as ntdll's `ProviderSignature`.
pub const ACPI: u32 = 0x4143_5049;
pub const FIRM: u32 = 0x4649_524D;

/// `SYSTEM_FIRMWARE_TABLE_ACTION`.
pub const ACTION_ENUMERATE: u32 = 0;
pub const ACTION_GET: u32 = 1;

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_NOT_IMPLEMENTED: u32 = 0xC000_0002;
pub const STATUS_BUFFER_TOO_SMALL: u32 = 0xC000_0023;
pub const STATUS_NOT_FOUND: u32 = 0xC000_0225;

/// Processors described (type-0 Local APIC entries hold an 8-bit APIC ID; 255 is broadcast).
pub const MAX_CPUS: u32 = 254;
/// The largest table: SRAT with MAX_CPUS processor entries and one memory entry.
pub const MAX_TABLE: usize = SRAT_HEAD + MAX_CPUS as usize * 16 + 40;

const HEADER: usize = 36;
const FADT_LEN: usize = 276;
const SRAT_HEAD: usize = 48;
const OEM_ID: &[u8; 6] = b"VMMATE";
const OEM_TABLE_ID: &[u8; 8] = b"VMMATEFW";
const CREATOR_ID: &[u8; 4] = b"VMMT";
/// Synthetic physical address of the DSDT (FADT `DSDT` / `X_DSDT`); nothing maps it.
pub const DSDT_ADDR: u32 = 0x7FF0_0000;
const LAPIC_ADDR: u32 = 0xFEE0_0000;
const IOAPIC_ADDR: u32 = 0xFEC0_0000;

/// FADT flags: WBINVD, HW_REDUCED_ACPI, LOW_POWER_S0_IDLE_CAPABLE.
pub const FADT_FLAGS: u32 = 1 | (1 << 20) | (1 << 21);

pub const fn sig(s: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*s)
}

/// The tables in enumeration order.
pub const TABLES: [u32; 4] = [sig(b"FACP"), sig(b"APIC"), sig(b"SRAT"), sig(b"DSDT")];

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// The common header with length and checksum filled in last ([`finish`]).
fn header(b: &mut [u8], s: u32, revision: u8) {
    put32(b, 0, s);
    b[8] = revision;
    b[10..16].copy_from_slice(OEM_ID);
    b[16..24].copy_from_slice(OEM_TABLE_ID);
    put32(b, 24, 1); // OEM revision
    b[28..32].copy_from_slice(CREATOR_ID);
    put32(b, 32, 1); // creator revision
}

/// Length and checksum (every byte of the table sums to 0 mod 256).
fn finish(b: &mut [u8], len: usize) -> usize {
    put32(b, 4, len as u32);
    b[9] = 0;
    let sum = b[..len].iter().fold(0u8, |a, &x| a.wrapping_add(x));
    b[9] = 0u8.wrapping_sub(sum);
    len
}

/// The byte sum of a table (0 for a valid one).
pub fn checksum(t: &[u8]) -> u8 {
    t.iter().fold(0u8, |a, &x| a.wrapping_add(x))
}

fn fadt(b: &mut [u8]) -> usize {
    header(b, sig(b"FACP"), 6);
    // FIRMWARE_CTRL / X_FIRMWARE_CTRL stay 0: hardware-reduced, no FACS
    put32(b, 40, DSDT_ADDR);
    b[45] = 0; // Preferred_PM_Profile: unspecified
    // SCI_INT, SMI_CMD, the PM1/PM2/PM_TMR/GPE blocks and their lengths: 0 (none)
    put16(b, 109, 0x0004); // IAPC_BOOT_ARCH: VGA not present
    put32(b, 112, FADT_FLAGS);
    b[131] = 5; // FADT minor version (ACPI 6.5)
    put64(b, 140, DSDT_ADDR as u64);
    finish(b, FADT_LEN)
}

fn madt(b: &mut [u8], ncpu: u32) -> usize {
    header(b, sig(b"APIC"), 5);
    put32(b, 36, LAPIC_ADDR);
    put32(b, 40, 0); // flags: no dual 8259
    let mut at = 44;
    for i in 0..ncpu {
        b[at] = 0; // Processor Local APIC
        b[at + 1] = 8;
        b[at + 2] = i as u8; // ACPI processor UID
        b[at + 3] = i as u8; // APIC ID
        put32(b, at + 4, 1); // enabled
        at += 8;
    }
    b[at] = 1; // I/O APIC
    b[at + 1] = 12;
    b[at + 2] = ncpu as u8; // its ID, after the processors'
    b[at + 3] = 0;
    put32(b, at + 4, IOAPIC_ADDR);
    put32(b, at + 8, 0); // global system interrupt base
    at += 12;
    b[at] = 4; // Local APIC NMI
    b[at + 1] = 6;
    b[at + 2] = 0xFF; // all processors
    put16(b, at + 3, 0);
    b[at + 5] = 1; // LINT1
    at += 6;
    finish(b, at)
}

fn srat(b: &mut [u8], ncpu: u32, mem: u64) -> usize {
    header(b, sig(b"SRAT"), 3);
    put32(b, 36, 1); // reserved, 1 for compatibility
    let mut at = SRAT_HEAD;
    for i in 0..ncpu {
        b[at] = 0; // Processor Local APIC/SAPIC Affinity
        b[at + 1] = 16;
        b[at + 2] = 0; // proximity domain [7:0]
        b[at + 3] = i as u8; // APIC ID
        put32(b, at + 4, 1); // enabled
        // SAPIC EID, proximity domain [31:8], clock domain: 0
        at += 16;
    }
    if mem != 0 {
        b[at] = 1; // Memory Affinity
        b[at + 1] = 40;
        put32(b, at + 2, 0); // proximity domain
        put64(b, at + 8, 0); // base
        put64(b, at + 16, mem); // length
        put32(b, at + 28, 1); // enabled
        at += 40;
    }
    finish(b, at)
}

fn dsdt(b: &mut [u8]) -> usize {
    header(b, sig(b"DSDT"), 2);
    // Scope (\_SB_) {}: ScopeOp, PkgLength 6, NameString "\_SB_"
    b[HEADER..HEADER + 7].copy_from_slice(&[0x10, 0x06, 0x5C, b'_', b'S', b'B', b'_']);
    finish(b, HEADER + 7)
}

/// Build table `id` into `b` (at least [`MAX_TABLE`] bytes, zeroed); its length, or None.
pub fn table(id: u32, ncpu: u32, mem: u64, b: &mut [u8]) -> Option<usize> {
    let ncpu = ncpu.clamp(1, MAX_CPUS);
    match &id.to_le_bytes() {
        b"FACP" => Some(fadt(b)),
        b"APIC" => Some(madt(b, ncpu)),
        b"SRAT" => Some(srat(b, ncpu, mem)),
        b"DSDT" => Some(dsdt(b)),
        _ => None,
    }
}

/// One `SystemFirmwareTableInformation` request for the `ACPI` or `FIRM` provider: the status,
/// and in `*len` the table buffer length needed (also on STATUS_BUFFER_TOO_SMALL). `out` gets the
/// data only when it fits in `cap`. STATUS_NOT_IMPLEMENTED for any other provider or action
/// (ntdll keeps its own RSMB).
pub fn query(
    provider: u32,
    action: u32,
    id: u32,
    ncpu: u32,
    mem: u64,
    out: &mut [u8],
) -> (u32, u32) {
    let fits = |need: usize, out: &mut [u8], data: &[u8]| {
        if need > out.len() {
            return (STATUS_BUFFER_TOO_SMALL, need as u32);
        }
        out[..need].copy_from_slice(&data[..need]);
        (STATUS_SUCCESS, need as u32)
    };
    match (provider, action) {
        (ACPI, ACTION_ENUMERATE) => {
            let mut ids = [0u8; TABLES.len() * 4];
            for (i, t) in TABLES.iter().enumerate() {
                ids[i * 4..i * 4 + 4].copy_from_slice(&t.to_le_bytes());
            }
            fits(ids.len(), out, &ids)
        }
        (ACPI, ACTION_GET) => {
            let mut b = [0u8; MAX_TABLE];
            match table(id, ncpu, mem, &mut b) {
                Some(n) => fits(n, out, &b),
                None => (STATUS_NOT_FOUND, 0),
            }
        }
        (FIRM, ACTION_ENUMERATE) => (STATUS_SUCCESS, 0),
        (FIRM, ACTION_GET) => (STATUS_NOT_FOUND, 0),
        _ => (STATUS_NOT_IMPLEMENTED, 0),
    }
}

#[cfg(target_os = "macos")]
fn host_memsize() -> u64 {
    let mut v: u64 = 0;
    let mut len = core::mem::size_of::<u64>();
    // SAFETY: NUL-terminated name, an 8-byte buffer for the 64-bit value.
    let r = unsafe {
        libc::sysctlbyname(
            c"hw.memsize".as_ptr(),
            (&mut v as *mut u64).cast(),
            &mut len,
            core::ptr::null_mut(),
            0,
        )
    };
    if r == 0 && len == 8 { v } else { 0 }
}

#[cfg(not(target_os = "macos"))]
fn host_memsize() -> u64 {
    0
}

/// ntdll (`enum_firmware_info` / `get_firmware_info`): one request for the `ACPI` or `FIRM`
/// provider, `ncpu` = the `NumberOfProcessors` it reports. Returns the NTSTATUS; `*len` = the
/// table buffer length needed. STATUS_NOT_IMPLEMENTED: not ours (ntdll answers itself).
///
/// # Safety
/// `out` points to `cap` writable bytes (or is null with `cap` 0); `len` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_acpi_query(
    provider: u32,
    action: u32,
    id: u32,
    ncpu: u32,
    out: *mut u8,
    cap: u32,
    len: *mut u32,
) -> u32 {
    if len.is_null() {
        return STATUS_NOT_IMPLEMENTED;
    }
    let buf: &mut [u8] = if out.is_null() || cap == 0 {
        &mut []
    } else {
        // SAFETY: the caller's buffer holds `cap` bytes.
        unsafe { core::slice::from_raw_parts_mut(out, cap as usize) }
    };
    let mem = if provider == ACPI && action == ACTION_GET && id == sig(b"SRAT") {
        host_memsize()
    } else {
        0
    };
    let (status, need) = query(provider, action, id, ncpu, mem, buf);
    // SAFETY: checked non-null; the caller's u32.
    unsafe { *len = need };
    status
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(id: &[u8; 4], ncpu: u32, mem: u64) -> std::vec::Vec<u8> {
        let mut out = std::vec![0u8; MAX_TABLE];
        let (st, n) = query(ACPI, ACTION_GET, sig(id), ncpu, mem, &mut out);
        assert_eq!(st, STATUS_SUCCESS);
        out.truncate(n as usize);
        out
    }

    fn u32_at(t: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(t[at..at + 4].try_into().unwrap())
    }
    fn u64_at(t: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(t[at..at + 8].try_into().unwrap())
    }

    fn valid(t: &[u8], s: &[u8; 4]) {
        assert_eq!(&t[0..4], s);
        assert_eq!(u32_at(t, 4) as usize, t.len(), "{s:?} length");
        assert!(t.len() >= HEADER);
        assert_eq!(checksum(t), 0, "{s:?} checksum");
        assert_eq!(&t[10..16], b"VMMATE");
        assert!(t[0..4].iter().all(|c| c.is_ascii_uppercase()));
    }

    #[test]
    fn enumerate_lists_the_four_tables_as_le_dwords() {
        let mut out = [0u8; 16];
        let (st, n) = query(ACPI, ACTION_ENUMERATE, 0, 8, 0, &mut out);
        assert_eq!((st, n), (STATUS_SUCCESS, 16));
        assert_eq!(&out, b"FACPAPICSRATDSDT");
        assert_eq!(u32_at(&out, 0), 0x5043_4146); // 'PCAF' in C
        let mut small = [0u8; 4];
        assert_eq!(
            query(ACPI, ACTION_ENUMERATE, 0, 8, 0, &mut small),
            (STATUS_BUFFER_TOO_SMALL, 16)
        );
        assert_eq!(
            query(ACPI, ACTION_ENUMERATE, 0, 8, 0, &mut []),
            (STATUS_BUFFER_TOO_SMALL, 16)
        );
    }

    #[test]
    fn every_table_is_valid_for_any_core_count() {
        for ncpu in [1, 2, 8, 10, 12, 14, 24, 32, 64, 200, MAX_CPUS] {
            for t in TABLES {
                let s = t.to_le_bytes();
                let tb = get(&s, ncpu, 24 << 30);
                valid(&tb, &s);
            }
        }
    }

    #[test]
    fn fadt_layout() {
        let t = get(b"FACP", 8, 0);
        assert_eq!(t.len(), 276);
        assert_eq!(t[8], 6);
        assert_eq!(t[131], 5);
        assert_eq!(u32_at(&t, 112), FADT_FLAGS);
        assert_ne!(u32_at(&t, 112) & (1 << 20), 0, "hardware reduced");
        assert_eq!(u32_at(&t, 76), 0, "no PM timer");
        assert_eq!(u32_at(&t, 36), 0, "no FACS");
        assert_eq!(u32_at(&t, 40), DSDT_ADDR);
        assert_eq!(u64_at(&t, 140), DSDT_ADDR as u64);
    }

    #[test]
    fn madt_has_one_enabled_lapic_per_cpu_with_its_number() {
        for ncpu in [1u32, 8, 10, 24] {
            let t = get(b"APIC", ncpu, 0);
            assert_eq!(t.len(), 44 + 8 * ncpu as usize + 12 + 6);
            assert_eq!(u32_at(&t, 36), 0xFEE0_0000);
            let (mut at, mut lapics, mut ioapic) = (44, 0u32, 0);
            while at < t.len() {
                let (ty, l) = (t[at], t[at + 1] as usize);
                assert!(l >= 2 && at + l <= t.len());
                match ty {
                    0 => {
                        assert_eq!(t[at + 3] as u32, lapics, "APIC ID = processor number");
                        assert_eq!(u32_at(&t, at + 4) & 1, 1);
                        lapics += 1;
                    }
                    1 => {
                        ioapic += 1;
                        assert_eq!(t[at + 2] as u32, ncpu, "I/O APIC ID after the processors");
                    }
                    4 => assert_eq!(t[at + 2], 0xFF),
                    _ => panic!("entry type {ty}"),
                }
                at += l;
            }
            assert_eq!((lapics, ioapic), (ncpu, 1));
        }
    }

    #[test]
    fn srat_one_node_with_all_cpus_and_memory() {
        let mem = 16u64 << 30;
        let t = get(b"SRAT", 10, mem);
        assert_eq!(t.len(), 48 + 16 * 10 + 40);
        assert_eq!(u32_at(&t, 36), 1);
        let mut at = 48;
        for i in 0..10u8 {
            assert_eq!((t[at], t[at + 1], t[at + 2], t[at + 3]), (0, 16, 0, i));
            assert_eq!(u32_at(&t, at + 4), 1);
            assert_eq!(&t[at + 9..at + 12], &[0, 0, 0], "domain [31:8]");
            at += 16;
        }
        assert_eq!((t[at], t[at + 1]), (1, 40));
        assert_eq!(u32_at(&t, at + 2), 0, "domain 0");
        assert_eq!(u64_at(&t, at + 8), 0, "base");
        assert_eq!(u64_at(&t, at + 16), mem, "length");
        assert_eq!(u32_at(&t, at + 28), 1, "enabled");
        // no memory facts: processors only, still valid
        let t = get(b"SRAT", 4, 0);
        assert_eq!(t.len(), 48 + 64);
        valid(&t, b"SRAT");
    }

    #[test]
    fn dsdt_is_an_empty_sb_scope() {
        let t = get(b"DSDT", 8, 0);
        assert_eq!(&t[36..], &[0x10, 0x06, b'\\', b'_', b'S', b'B', b'_']);
    }

    #[test]
    fn sizes_unknown_ids_and_other_providers() {
        let mut small = [0u8; 100];
        assert_eq!(
            query(ACPI, ACTION_GET, sig(b"FACP"), 8, 0, &mut small),
            (STATUS_BUFFER_TOO_SMALL, 276)
        );
        assert!(
            small.iter().all(|&b| b == 0),
            "nothing written when it does not fit"
        );
        assert_eq!(
            query(ACPI, ACTION_GET, sig(b"HPET"), 8, 0, &mut small),
            (STATUS_NOT_FOUND, 0)
        );
        assert_eq!(
            query(ACPI, ACTION_GET, 0, 8, 0, &mut small),
            (STATUS_NOT_FOUND, 0)
        );
        assert_eq!(
            query(FIRM, ACTION_ENUMERATE, 0, 8, 0, &mut small),
            (STATUS_SUCCESS, 0)
        );
        assert_eq!(
            query(FIRM, ACTION_GET, 0xC0000, 8, 0, &mut small),
            (STATUS_NOT_FOUND, 0)
        );
        assert_eq!(
            query(sig(b"RSMB"), ACTION_GET, 0, 8, 0, &mut small),
            (STATUS_NOT_IMPLEMENTED, 0)
        );
        assert_eq!(
            query(ACPI, 7, 0, 8, 0, &mut small),
            (STATUS_NOT_IMPLEMENTED, 0)
        );
        // 0 and too many processors clamp
        assert_eq!(get(b"APIC", 0, 0).len(), 44 + 8 + 18);
        assert_eq!(get(b"APIC", 1000, 0).len(), 44 + 8 * MAX_CPUS as usize + 18);
    }

    #[test]
    fn ffi_entry() {
        let mut out = [0u8; 300];
        let mut len = 0u32;
        // SAFETY: valid buffers.
        let st = unsafe {
            vmm_acpi_query(
                ACPI,
                ACTION_GET,
                sig(b"FACP"),
                8,
                out.as_mut_ptr(),
                300,
                &mut len,
            )
        };
        assert_eq!((st, len), (STATUS_SUCCESS, 276));
        // SAFETY: null buffer with cap 0 asks for the size.
        let st = unsafe {
            vmm_acpi_query(
                ACPI,
                ACTION_GET,
                sig(b"SRAT"),
                8,
                core::ptr::null_mut(),
                0,
                &mut len,
            )
        };
        assert_eq!(st, STATUS_BUFFER_TOO_SMALL);
        #[cfg(target_os = "macos")]
        assert_eq!(len, 48 + 16 * 8 + 40, "hw.memsize gives a memory entry");
    }
}
