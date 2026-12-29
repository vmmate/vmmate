// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The dispatcher: which system calls Rust serves, decided per call when ntdll.so (table 0) and
//! win32u.so (table 1) install their tables.
//!
//! Wine's dispatcher calls `ServiceTable[index]` through one indirect call. Installing a table
//! here copies it into this crate's storage, puts the Rust handler of every served call in its
//! slot and points the live table at the copy. So:
//! - a call Rust does not serve costs exactly what it cost before: its slot still holds Wine's
//!   function (zero added instructions);
//! - a served call runs its Rust handler directly from the dispatcher;
//! - a served call whose arguments the handler does not support (or with a forced fallback)
//!   calls Wine's function: one more indirect call (`Entry::wine`).
//!
//! Handlers are matched by name, never by number, and each checks the argument size the table
//! declares, so a Wine update that renumbers or reshapes a call leaves it on Wine and says so.
//! No table is touched with `VMMATE_NT=0` or when nothing is served.

use crate::abi::{self, MAX_ENTRIES, SystemServiceTable};
use crate::config::Config;
use crate::family::Family;
use crate::log::{self, Bytes};
use crate::stats;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicUsize, Ordering};

/// Entry flags (`Entry::flags`), read by handlers on every call: 0 = plain Rust.
pub const F_FALLBACK: u8 = 1;
pub const F_VERIFY: u8 = 2;
pub const F_COUNT: u8 = 4;

/// One served system call. Declared as a `static` next to its handler and listed in
/// [`crate::ENTRIES`].
pub struct Entry {
    pub name: &'static str,
    pub family: Family,
    /// 0 = ntdll, 1 = win32u.
    pub table: u8,
    /// Arguments (the table's argument bytes / 8 must match).
    pub nargs: u8,
    /// Safe to run twice (Wine and Rust) in verify mode.
    pub verifiable: bool,
    /// The Rust handler, an `extern "C" fn` with the system call's signature.
    pub handler: Handler,
    /// Installed only when it returns true (a default-off feature's switch, [`Entry::gated`]).
    pub gate: Option<fn(&Config) -> bool>,
    /// Wine's function from the original table (0 until installed).
    pub wine: AtomicUsize,
    /// Installed id + 1 (0 = not installed).
    pub id: AtomicU32,
    pub flags: AtomicU8,
}

/// A handler's address (`f as *const ()`).
#[derive(Clone, Copy)]
pub struct Handler(pub *const ());
// SAFETY: a code address.
unsafe impl Sync for Handler {}

impl Entry {
    pub const fn new(
        name: &'static str,
        family: Family,
        table: u8,
        nargs: u8,
        verifiable: bool,
        handler: Handler,
    ) -> Entry {
        Entry {
            name,
            family,
            table,
            nargs,
            verifiable,
            handler,
            gate: None,
            wine: AtomicUsize::new(0),
            id: AtomicU32::new(0),
            flags: AtomicU8::new(0),
        }
    }

    /// The same entry, installed only when `gate` holds for the configuration.
    pub const fn gated(self, gate: fn(&Config) -> bool) -> Entry {
        Entry {
            gate: Some(gate),
            ..self
        }
    }

    #[inline(always)]
    pub fn flags(&self) -> u8 {
        self.flags.load(Ordering::Relaxed)
    }

    /// The system-call id, if installed.
    pub fn installed_id(&self) -> Option<u32> {
        self.id.load(Ordering::Relaxed).checked_sub(1)
    }

    /// Wine's function, typed by the caller as the system call's `extern "C" fn` type.
    ///
    /// # Safety
    /// `F` must be the system call's function-pointer type, and the entry installed.
    #[inline(always)]
    pub unsafe fn wine<F: Copy>(&self) -> F {
        const { assert!(core::mem::size_of::<F>() == core::mem::size_of::<usize>()) };
        let p = self.wine.load(Ordering::Relaxed);
        // SAFETY: caller contract; `p` is the original table's pointer for this call.
        unsafe { core::mem::transmute_copy::<usize, F>(&p) }
    }

    /// Counts a call served by Rust (`F_COUNT` set).
    #[cold]
    pub fn count(&self, which: usize) {
        if let Some(id) = self.installed_id() {
            stats::bump(id, which);
        }
    }

    /// Records a verify difference: counted, and logged for the first few.
    #[cold]
    pub fn verify_diff(&self, what: core::fmt::Arguments) {
        static LOGGED: AtomicU32 = AtomicU32::new(0);
        self.count(stats::VDIFF);
        if LOGGED.fetch_add(1, Ordering::Relaxed) < 64 {
            log::line(format_args!("verify {}: {}", self.name, what));
        }
    }
}

/// A Wine system call a handler calls itself: its function in the original table, recorded by
/// [`resolve_imports`] (listed in [`crate::IMPORTS`]). Matched by name and argument count, as
/// entries are; unresolved, a handler does without it.
pub struct Import {
    pub name: &'static str,
    /// 0 = ntdll, 1 = win32u.
    pub table: u8,
    pub nargs: u8,
    addr: AtomicUsize,
}

impl Import {
    pub const fn new(name: &'static str, table: u8, nargs: u8) -> Import {
        Import {
            name,
            table,
            nargs,
            addr: AtomicUsize::new(0),
        }
    }

    /// Wine's function, typed by the caller as the system call's `extern "C" fn` type, once
    /// resolved.
    ///
    /// `F` must be the system call's function-pointer type (the import's signature).
    #[inline]
    pub fn get<F: Copy>(&self) -> Option<F> {
        const { assert!(core::mem::size_of::<F>() == core::mem::size_of::<usize>()) };
        let p = self.addr.load(Ordering::Relaxed);
        // SAFETY: a nonzero `p` is the original table's function for this call; `F` is its type
        // (caller contract above).
        (p != 0).then(|| unsafe { core::mem::transmute_copy::<usize, F>(&p) })
    }
}

/// Records the original functions of `imports` from table `index` (before [`install`] replaces
/// any slot, so an import is always Wine's own function).
///
/// # Safety
/// As [`install`]: `table` is the live service table with `service_limit` entries and argument
/// bytes, and `names` holds `service_limit` NUL-terminated names (or NULLs).
pub unsafe fn resolve_imports(
    index: usize,
    table: *const SystemServiceTable,
    names: *const *const libc::c_char,
    imports: &[&'static Import],
) -> u32 {
    if index >= 2 || table.is_null() || names.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let t = unsafe { &*table };
    let limit = t.service_limit.min(MAX_ENTRIES);
    // SAFETY: caller contract: `limit` names.
    let names = unsafe { core::slice::from_raw_parts(names, limit) };
    let mut found = 0;
    for imp in imports.iter().filter(|i| i.table as usize == index) {
        let Some(i) = (0..limit).find(|&i| {
            !names[i].is_null()
                // SAFETY: NUL-terminated name from Wine's generated table.
                && unsafe { core::ffi::CStr::from_ptr(names[i]) }.to_bytes() == imp.name.as_bytes()
        }) else {
            continue;
        };
        // SAFETY: the table's argument bytes and functions, `limit` of each.
        let (arg_bytes, f) = unsafe { (*t.argument_table.add(i), *t.service_table.add(i)) };
        if arg_bytes as usize == imp.nargs as usize * 8 && f != 0 {
            let _ = imp
                .addr
                .compare_exchange(0, f, Ordering::Relaxed, Ordering::Relaxed);
            found += 1;
        }
    }
    found
}

struct Copies(UnsafeCell<[[usize; MAX_ENTRIES]; 2]>);
// SAFETY: each table's copy is written only while installing it (once per process, before its
// pointer is published) and read only by the dispatcher afterwards.
unsafe impl Sync for Copies {}
static COPIES: Copies = Copies(UnsafeCell::new([[0; MAX_ENTRIES]; 2]));
static INSTALLED: [AtomicU8; 2] = [AtomicU8::new(0), AtomicU8::new(0)];

/// What one install did (for the log line and tests).
#[derive(Default, Debug, PartialEq, Eq)]
pub struct Summary {
    pub served: u32,
    pub off: u32,
    pub missing: u32,
    pub mismatched: u32,
}

/// Installs table `index` (`table` as the dispatcher reads it, `names` its system calls' names).
///
/// # Safety
/// `table` is the live service table with `service_limit` entries and argument bytes, and
/// `names` holds `service_limit` NUL-terminated names (or NULLs); no system call of this table
/// runs on another thread unless it can see either table (both stay valid forever).
pub unsafe fn install(
    index: usize,
    table: *mut SystemServiceTable,
    names: *const *const libc::c_char,
    cfg: &Config,
    entries: &[&'static Entry],
) -> Summary {
    let mut sum = Summary::default();
    if index >= 2 || table.is_null() || names.is_null() {
        return sum;
    }
    if INSTALLED[index].swap(1, Ordering::AcqRel) != 0 {
        return sum;
    }
    // SAFETY: caller contract.
    let t = unsafe { &mut *table };
    let limit = t.service_limit.min(MAX_ENTRIES);
    // SAFETY: caller contract: `limit` names.
    let names = unsafe { core::slice::from_raw_parts(names, limit) };
    let name_of = |i: usize| -> &[u8] {
        let p = names[i];
        if p.is_null() {
            b""
        } else {
            // SAFETY: NUL-terminated name from Wine's generated table.
            unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes()
        }
    };
    for i in 0..limit {
        let id = abi::syscall_id(index as u32, i as u32);
        stats::name(id, name_of(i));
        crate::trace::name(id, name_of(i));
        crate::obj::note_name(id, name_of(i));
    }
    // SAFETY: only this install writes copy `index` (INSTALLED guard).
    let copy = unsafe { &mut (*COPIES.0.get())[index] };
    let mut copied = false;
    for e in entries.iter().filter(|e| e.table as usize == index) {
        let Some(i) = (0..limit).find(|&i| name_of(i) == e.name.as_bytes()) else {
            sum.missing += 1;
            log::line(format_args!(
                "{} is not in table {index}: left to Wine",
                e.name
            ));
            continue;
        };
        // SAFETY: the table's argument bytes, `limit` of them.
        let arg_bytes = unsafe { *t.argument_table.add(i) };
        if arg_bytes as usize != e.nargs as usize * 8 {
            sum.mismatched += 1;
            log::line(format_args!(
                "{} takes {} argument bytes in this Wine, {} expected: left to Wine",
                e.name,
                arg_bytes,
                e.nargs as usize * 8
            ));
            continue;
        }
        if !cfg.routes_to_rust(e.name.as_bytes(), e.family) || e.gate.is_some_and(|g| !g(cfg)) {
            sum.off += 1;
            continue;
        }
        if !copied {
            // SAFETY: `limit` entries of the live table.
            unsafe { core::ptr::copy_nonoverlapping(t.service_table, copy.as_mut_ptr(), limit) };
            copied = true;
        }
        let id = abi::syscall_id(index as u32, i as u32);
        e.wine.store(copy[i], Ordering::Relaxed);
        e.id.store(id + 1, Ordering::Relaxed);
        let mut flags = 0;
        let mut route = stats::ROUTE_RUST;
        if cfg.forced_fallback(e.name.as_bytes()) {
            flags |= F_FALLBACK;
            route = stats::ROUTE_FALLBACK;
        } else if e.verifiable && cfg.verifies(e.name.as_bytes(), e.family) {
            flags |= F_VERIFY;
            route = stats::ROUTE_VERIFY;
        }
        if stats::enabled() {
            flags |= F_COUNT;
        }
        e.flags.store(flags, Ordering::Relaxed);
        stats::route(id, route);
        copy[i] = e.handler.0 as usize;
        sum.served += 1;
    }
    if copied {
        // Publish: the dispatcher loads ServiceTable on every call.
        // SAFETY: an aligned pointer-sized field of the live table.
        let slot = unsafe { &*(&raw mut t.service_table as *const AtomicPtr<usize>) };
        slot.store(copy.as_mut_ptr(), Ordering::Release);
    }
    if cfg.log {
        log::line(format_args!(
            "table {index}: {limit} calls, {} served by Rust, {} switched off, {} missing, {} mismatched{}",
            sum.served,
            sum.off,
            sum.missing,
            sum.mismatched,
            if cfg.enabled { "" } else { " (VMMATE_NT=0)" }
        ));
        for e in entries
            .iter()
            .filter(|e| e.table as usize == index && e.installed_id().is_some())
        {
            log::line(format_args!(
                "  {} -> Rust{}",
                Bytes(e.name.as_bytes()),
                flag_text(e.flags())
            ));
        }
    }
    sum
}

fn flag_text(f: u8) -> &'static str {
    if f & F_FALLBACK != 0 {
        " (forced fallback to Wine)"
    } else if f & F_VERIFY != 0 {
        " (verified against Wine)"
    } else {
        ""
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::config::Config;
    use std::sync::Mutex;

    /// `install` works on process-wide state (one install per table per process, as in
    /// ntdll.so): tests that install take this lock and reset that state first.
    pub(crate) static INSTALL_LOCK: Mutex<()> = Mutex::new(());

    fn reset(entries: &[&Entry]) {
        for i in &INSTALLED {
            i.store(0, Ordering::SeqCst);
        }
        for e in entries {
            e.wine.store(0, Ordering::SeqCst);
            e.id.store(0, Ordering::SeqCst);
            e.flags.store(0, Ordering::SeqCst);
        }
    }

    extern "C" fn wine_a() -> u32 {
        1
    }
    extern "C" fn wine_b(_: u64) -> u32 {
        2
    }
    extern "C" fn wine_c(_: u64, _: u64) -> u32 {
        3
    }
    extern "C" fn rust_b(_: u64) -> u32 {
        20
    }
    extern "C" fn rust_c(_: u64, _: u64) -> u32 {
        30
    }
    extern "C" fn rust_d() -> u32 {
        40
    }

    static B: Entry = Entry::new(
        "NtB",
        Family::Time,
        0,
        1,
        true,
        Handler(rust_b as *const ()),
    );
    static C: Entry = Entry::new(
        "NtC",
        Family::Wait,
        0,
        2,
        false,
        Handler(rust_c as *const ()),
    );
    /// Not in the table.
    static D: Entry = Entry::new(
        "NtD",
        Family::Time,
        0,
        0,
        true,
        Handler(rust_d as *const ()),
    );
    /// Wrong argument count.
    static C1: Entry = Entry::new(
        "NtC",
        Family::Time,
        0,
        1,
        true,
        Handler(rust_b as *const ()),
    );
    /// win32u's table.
    static U: Entry = Entry::new(
        "NtUserB",
        Family::Wm,
        1,
        1,
        true,
        Handler(rust_b as *const ()),
    );

    fn io_on(c: &Config) -> bool {
        c.io_stats
    }
    /// Installed only when its gate holds.
    static GB: Entry = Entry::new(
        "NtB",
        Family::Time,
        0,
        1,
        false,
        Handler(rust_b as *const ()),
    )
    .gated(io_on);

    #[test]
    fn a_gated_entry_is_installed_only_when_its_gate_holds() {
        let _g = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let all: [&'static Entry; 1] = [&GB];
        for (vars, served) in [
            (&[][..], false),
            (&[("VMMATE_IO_STATS", "1")][..], true),
            (&[("VMMATE_IO_STATS", "1"), ("VMMATE_NT", "0")][..], false),
        ] {
            reset(&all);
            let mut f = fake(&[c"NtA", c"NtB", c"NtC"]);
            let sum = run(&mut f, 0, &cfg(vars), &all);
            assert_eq!((sum.served, sum.off), (served as u32, !served as u32));
            assert_eq!(GB.installed_id().is_some(), served);
            assert_eq!(
                f.table.service_table == f.funcs.as_mut_ptr(),
                !served,
                "an entry left off keeps Wine's table"
            );
        }
        reset(&all);
    }

    struct Fake {
        funcs: Vec<usize>,
        args: Vec<u8>,
        names: Vec<*const libc::c_char>,
        table: SystemServiceTable,
    }

    fn fake(names: &[&'static core::ffi::CStr]) -> Box<Fake> {
        let funcs = vec![
            wine_a as *const () as usize,
            wine_b as *const () as usize,
            wine_c as *const () as usize,
        ];
        let mut f = Box::new(Fake {
            funcs,
            args: vec![0, 8, 16],
            names: names.iter().map(|n| n.as_ptr()).collect(),
            table: SystemServiceTable {
                service_table: core::ptr::null_mut(),
                counter_table: core::ptr::null_mut(),
                service_limit: 3,
                argument_table: core::ptr::null(),
            },
        });
        f.table.service_table = f.funcs.as_mut_ptr();
        f.table.argument_table = f.args.as_ptr();
        f
    }

    fn cfg(vars: &'static [(&'static str, &'static str)]) -> Config {
        Config::from_env(&|k| {
            vars.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.as_bytes())
        })
    }

    fn run(f: &mut Fake, index: usize, c: &Config, entries: &[&'static Entry]) -> Summary {
        // SAFETY: a live fake table of 3 entries with 3 names.
        unsafe { install(index, &mut f.table, f.names.as_ptr(), c, entries) }
    }

    /// Imports are resolved by name and argument count from the original table, before an
    /// install puts a Rust handler in the same slot.
    #[test]
    fn imports_are_wines_functions() {
        let _g = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static IB: Import = Import::new("NtB", 0, 1);
        static IC_WRONG: Import = Import::new("NtC", 0, 1);
        static IU: Import = Import::new("NtB", 1, 1);
        static IMISSING: Import = Import::new("NtZ", 0, 0);
        let imports: [&'static Import; 4] = [&IB, &IC_WRONG, &IU, &IMISSING];
        let all: [&'static Entry; 1] = [&B];
        reset(&all);
        let mut f = fake(&[c"NtA", c"NtB", c"NtC"]);
        // SAFETY: a live fake table of 3 entries with 3 names.
        let found = unsafe { resolve_imports(0, &f.table, f.names.as_ptr(), &imports) };
        assert_eq!(found, 1);
        run(&mut f, 0, &cfg(&[]), &all);
        assert!(
            B.installed_id().is_some(),
            "the import's slot is served by Rust now"
        );
        let g = IB.get::<extern "C" fn(u64) -> u32>().expect("resolved");
        assert_eq!(g(0), 2, "Wine's function, not the Rust handler");
        // SAFETY: as above; the slot now holds the Rust handler.
        let again = unsafe { resolve_imports(0, &f.table, f.names.as_ptr(), &imports) };
        assert_eq!(again, 1);
        let g = IB.get::<extern "C" fn(u64) -> u32>().expect("resolved");
        assert_eq!(g(0), 2, "the first resolution wins");
        assert!(IC_WRONG.get::<extern "C" fn(u64) -> u32>().is_none());
        assert!(IU.get::<extern "C" fn(u64) -> u32>().is_none());
        assert!(IMISSING.get::<extern "C" fn() -> u32>().is_none());
        // SAFETY: a null table is refused before anything is read.
        let none = unsafe { resolve_imports(0, core::ptr::null(), f.names.as_ptr(), &imports) };
        assert_eq!(none, 0);
        reset(&all);
    }

    #[test]
    fn served_calls_replace_only_their_slots() {
        let _g = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let all: [&'static Entry; 4] = [&B, &C, &D, &U];
        reset(&all);
        let mut f = fake(&[c"NtA", c"NtB", c"NtC"]);
        let sum = run(&mut f, 0, &cfg(&[]), &all);
        assert_eq!(
            sum,
            Summary {
                served: 2,
                off: 0,
                missing: 1,
                mismatched: 0
            }
        );
        let live = f.table.service_table;
        assert_ne!(
            live,
            f.funcs.as_mut_ptr(),
            "the live table points at the copy"
        );
        // SAFETY: the copy has 3 valid entries.
        let slots = unsafe { core::slice::from_raw_parts(live, 3) };
        assert_eq!(
            slots,
            &[
                wine_a as *const () as usize,
                rust_b as *const () as usize,
                rust_c as *const () as usize
            ]
        );
        // the original table is untouched (other threads may still read it)
        assert_eq!(
            f.funcs,
            vec![
                wine_a as *const () as usize,
                wine_b as *const () as usize,
                wine_c as *const () as usize
            ]
        );
        assert_eq!(B.wine.load(Ordering::Relaxed), wine_b as *const () as usize);
        assert_eq!(B.installed_id(), Some(1));
        assert_eq!(C.installed_id(), Some(2));
        assert_eq!(D.installed_id(), None);
        assert_eq!(B.flags(), 0);
        // SAFETY: B is installed and its Wine function has this signature.
        let wb: extern "C" fn(u64) -> u32 = unsafe { B.wine() };
        assert_eq!(wb(0), 2);
        // a second install of the same table is ignored
        assert_eq!(run(&mut f, 0, &cfg(&[]), &all), Summary::default());
        // win32u's table: only its own entries
        let mut w = fake(&[c"NtUserA", c"NtUserB", c"NtUserC"]);
        assert_eq!(run(&mut w, 1, &cfg(&[]), &all).served, 1);
        assert_eq!(U.installed_id(), Some(0x1001));
    }

    #[test]
    fn kill_switches_leave_the_table_alone() {
        let _g = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let all: [&'static Entry; 2] = [&B, &C];
        let cases: [&'static [(&'static str, &'static str)]; 4] = [
            &[("VMMATE_NT", "0")],
            &[("VMMATE_NT_TIME", "0"), ("VMMATE_NT_WAIT", "0")],
            &[("VMMATE_NT_OFF", "NtB,NtC")],
            &[("VMMATE_NT_ONLY", "NtX")],
        ];
        for vars in cases {
            reset(&all);
            let mut f = fake(&[c"NtA", c"NtB", c"NtC"]);
            let orig = f.funcs.as_mut_ptr();
            let sum = run(&mut f, 0, &cfg(vars), &all);
            assert_eq!((sum.served, sum.off), (0, 2), "{vars:?}");
            assert_eq!(f.table.service_table, orig, "{vars:?}");
            assert_eq!(B.installed_id(), None);
        }
    }

    #[test]
    fn mismatched_arguments_stay_on_wine_and_flags_follow_the_config() {
        let _g = INSTALL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let all: [&'static Entry; 2] = [&B, &C1];
        reset(&all);
        let mut f = fake(&[c"NtA", c"NtB", c"NtC"]);
        let sum = run(&mut f, 0, &cfg(&[("VMMATE_NT_FALLBACK", "NtB")]), &all);
        assert_eq!(
            sum,
            Summary {
                served: 1,
                off: 0,
                missing: 0,
                mismatched: 1
            }
        );
        assert_eq!(B.flags() & F_FALLBACK, F_FALLBACK);
        assert_eq!(C1.installed_id(), None);
        let all: [&'static Entry; 2] = [&B, &C];
        reset(&all);
        let mut f = fake(&[c"NtA", c"NtB", c"NtC"]);
        run(&mut f, 0, &cfg(&[("VMMATE_NT_VERIFY", "all")]), &all);
        assert_eq!(B.flags() & F_VERIFY, F_VERIFY);
        assert_eq!(C.flags() & F_VERIFY, 0, "not verifiable: plain Rust");
        reset(&all);
    }
}
