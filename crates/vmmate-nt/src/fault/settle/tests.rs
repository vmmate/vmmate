// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! A model of the suspend-wait handshake (docs/designs/k6-threads-signals.md §12.4): the target's
//! context sync event as the server keeps it, targets that answer late, never, die or are resumed
//! first, and suspenders that wait through [super::settle]. The server's rule is
//! [super::vmm_suspend_wait_wanted] itself; how the server gathers its flags, and the hand-kept C
//! copies (header defines, struct vmm_settle_ops, the reply-data contract), are checked against
//! the header and the lane patch text.

use super::*;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

const STATUS_SUCCESS: u32 = 0;
const STATUS_PENDING: u32 = 0x103;
const STATUS_ACCESS_DENIED: u32 = 0xc000_0022;

/// The target's context sync event, with the context's status beside it: pending until its
/// suspended select (STATUS_SUCCESS) or its death (STATUS_ACCESS_DENIED, cleanup_thread) signals it.
struct Obj {
    state: Mutex<(bool, u32)>,
    cv: Condvar,
}

impl Default for Obj {
    fn default() -> Obj {
        Obj {
            state: Mutex::new((false, STATUS_PENDING)),
            cv: Condvar::new(),
        }
    }
}

impl Obj {
    fn finish(&self, status: u32) {
        *self.state.lock().unwrap() = (true, status);
        self.cv.notify_all();
    }
    fn signal(&self) {
        self.finish(STATUS_SUCCESS);
    }
    fn status(&self) -> u32 {
        self.state.lock().unwrap().1
    }
}

/// A suspender's handle on one object: NtWaitForSingleObject, and NtClose dropping its reference.
struct Model {
    obj: Option<Arc<Obj>>,
    closed: u32,
    /// The status seen through the handle when the wait ended.
    seen: u32,
    /// Runs as the wait starts (a suspension of the waiter itself lands in its wait syscall).
    on_wait: Option<Box<dyn FnMut() + Send>>,
}

impl Model {
    fn new(obj: &Arc<Obj>) -> Model {
        Model {
            obj: Some(obj.clone()),
            closed: 0,
            seen: STATUS_PENDING,
            on_wait: None,
        }
    }
}

impl Waiter for Model {
    fn wait(&mut self, _handle: u32, timeout: i64) -> u32 {
        if let Some(f) = self.on_wait.as_mut() {
            f();
        }
        assert!(timeout < 0, "relative timeouts only");
        let obj = self.obj.as_ref().expect("wait after close");
        let d = Duration::from_nanos((-timeout) as u64 * 100);
        let g = obj.state.lock().unwrap();
        let (g, _) = obj.cv.wait_timeout_while(g, d, |s| !s.0).unwrap();
        self.seen = g.1;
        if g.0 { STATUS_WAIT_0 } else { STATUS_TIMEOUT }
    }
    fn close(&mut self, _handle: u32) {
        assert!(self.obj.take().is_some(), "closed twice");
        self.closed += 1;
    }
}

#[test]
fn waits_until_the_target_answers() {
    // an emulated target reaches its next block entry 5 ms after the signal: the call returns
    // only then, well inside the budget, and the wait is recorded
    let obj = Arc::new(Obj::default());
    let o = obj.clone();
    let t = thread::spawn(move || {
        thread::sleep(Duration::from_millis(5));
        o.signal();
    });
    let mut m = Model::new(&obj);
    let t0 = Instant::now();
    assert_eq!(settle(7, 1000, &mut m), SETTLED);
    let dt = t0.elapsed();
    assert!(
        dt >= Duration::from_millis(5) && dt < Duration::from_millis(900),
        "{dt:?}"
    );
    assert_eq!(m.seen, STATUS_SUCCESS);
    assert_eq!(m.closed, 1);
    assert!(stats().wait_max_ns >= 5_000_000);
    t.join().unwrap();
}

#[test]
fn an_answer_before_the_wait_returns_at_once() {
    let obj = Arc::new(Obj::default());
    obj.signal(); // the target was in a native wait: its handler answered before the reply came back
    let mut m = Model::new(&obj);
    let t0 = Instant::now();
    assert_eq!(settle(7, 1000, &mut m), SETTLED);
    assert!(t0.elapsed() < Duration::from_millis(500));
    assert_eq!(m.closed, 1);
}

#[test]
fn a_target_that_never_answers_costs_the_budget_once() {
    // the suspender holds what the target needs to reach its safe point, or the target runs with
    // SIGUSR1 blocked: the wait ends at the budget, the call still succeeds, the handle goes
    let obj = Arc::new(Obj::default());
    let before = stats().timed_out;
    let mut m = Model::new(&obj);
    let t0 = Instant::now();
    assert_eq!(settle(7, 30, &mut m), TIMED_OUT);
    let dt = t0.elapsed();
    assert!(
        dt >= Duration::from_millis(30) && dt < Duration::from_secs(5),
        "{dt:?}"
    );
    assert_eq!(m.seen, STATUS_PENDING);
    assert_eq!(m.closed, 1);
    assert!(stats().timed_out > before);
}

#[test]
fn a_target_that_dies_while_pending_ends_the_wait() {
    // the context belongs to the target (one reference); the suspender's handle is the other. The
    // target dies mid-wait: cleanup_thread marks the context STATUS_ACCESS_DENIED, signals it and
    // drops its reference. The handle keeps the event alive, the wait ends with the death status,
    // and the close frees it
    let ctx = Arc::new(Obj::default());
    let weak: Weak<Obj> = Arc::downgrade(&ctx);
    let mut m = Model::new(&ctx);
    let started = Arc::new((Mutex::new(false), Condvar::new()));
    let s = started.clone();
    let t = thread::spawn(move || {
        let (l, cv) = &*s;
        let g = l.lock().unwrap();
        drop(cv.wait_while(g, |w| !*w).unwrap());
        thread::sleep(Duration::from_millis(3));
        ctx.finish(STATUS_ACCESS_DENIED);
        drop(ctx);
    });
    m.on_wait = Some(Box::new(move || {
        *started.0.lock().unwrap() = true;
        started.1.notify_all();
    }));
    assert_eq!(settle(7, 1000, &mut m), SETTLED);
    t.join().unwrap();
    assert_eq!(m.seen, STATUS_ACCESS_DENIED);
    assert_eq!(m.closed, 1);
    assert!(
        weak.upgrade().is_none(),
        "the event outlived the last handle"
    );
}

#[test]
fn a_resume_before_the_answer_still_ends_the_wait() {
    // another thread resumes the target before it answered: the deferred signal still reaches the
    // safe point, wait_suspend's select reports the context (signalled) and returns at once (the
    // count is 0), so the target runs on and is not left suspended
    #[derive(Default)]
    struct Target {
        count: u32,
        log: Vec<&'static str>,
        ran_on: bool,
    }
    let obj = Arc::new(Obj::default());
    let tg = Arc::new(Mutex::new(Target::default()));
    {
        let mut g = tg.lock().unwrap();
        g.count += 1;
        g.log.push("suspend");
    }
    let resumer = {
        let tg = tg.clone();
        thread::spawn(move || {
            let mut g = tg.lock().unwrap();
            g.count -= 1;
            g.log.push("resume");
        })
    };
    let target = {
        let (tg, obj) = (tg.clone(), obj.clone());
        thread::spawn(move || {
            resumer.join().unwrap();
            thread::sleep(Duration::from_millis(4)); // the next block entry
            let mut g = tg.lock().unwrap();
            g.log.push("answer");
            obj.signal();
            g.ran_on = g.count == 0;
        })
    };
    let mut m = Model::new(&obj);
    assert_eq!(settle(7, 1000, &mut m), SETTLED);
    target.join().unwrap();
    let g = tg.lock().unwrap();
    assert_eq!(g.log, ["suspend", "resume", "answer"]);
    assert!(g.ran_on && g.count == 0);
    assert_eq!(m.closed, 1);
}

#[test]
fn two_threads_suspending_each_other_both_return() {
    // A suspends B while B suspends A: each one's SIGUSR1 lands in its own wait syscall, whose
    // handler reports the context (the other's wait ends) and stays suspended until resumed; in the
    // model each wait answers its own object as it starts. Neither may cost the budget
    let a = Arc::new(Obj::default());
    let b = Arc::new(Obj::default());
    let run = |mine: Arc<Obj>, theirs: Arc<Obj>| {
        thread::spawn(move || {
            let mut m = Model::new(&theirs);
            let me = mine.clone();
            m.on_wait = Some(Box::new(move || me.signal()));
            let t0 = Instant::now();
            let r = settle(7, 2000, &mut m);
            (r, t0.elapsed(), m.closed, mine.status())
        })
    };
    let ta = run(a.clone(), b.clone());
    let tb = run(b, a);
    for (r, dt, closed, mine) in [ta.join().unwrap(), tb.join().unwrap()] {
        assert_eq!(r, SETTLED);
        assert!(
            dt < Duration::from_millis(1000),
            "{dt:?}: a mutual wait ran into the budget"
        );
        assert_eq!(closed, 1);
        assert_eq!(mine, STATUS_SUCCESS, "each wait reported its own context");
    }
}

#[test]
fn budget_zero_only_closes() {
    let obj = Arc::new(Obj::default());
    let mut m = Model::new(&obj);
    m.on_wait = Some(Box::new(|| panic!("no wait when off")));
    assert_eq!(settle(7, 0, &mut m), SETTLED);
    assert_eq!(m.closed, 1);
}

struct Failing(u32);

impl Waiter for Failing {
    fn wait(&mut self, _handle: u32, _timeout: i64) -> u32 {
        0xc000_0008 // STATUS_INVALID_HANDLE
    }
    fn close(&mut self, _handle: u32) {
        self.0 += 1;
    }
}

#[test]
fn a_failed_wait_closes_and_counts() {
    let before = stats().failed;
    let mut w = Failing(0);
    assert_eq!(settle(7, 50, &mut w), FAILED);
    assert_eq!(w.0, 1);
    assert!(stats().failed > before);
}

#[test]
fn server_gives_a_handle_only_when_the_wait_can_end() {
    use super::want::*;
    let base = PENDING | STARTED | INIT_DONE;
    assert_eq!(vmm_suspend_wait_wanted(base), 1);
    // self-suspend: the caller's own handler stops it before it reads the reply
    assert_eq!(vmm_suspend_wait_wanted(base | SELF), 0);
    // nested: already suspended (its context is in), nothing to wait for
    assert_eq!(vmm_suspend_wait_wanted(STARTED | INIT_DONE), 0);
    // not started yet, or its process still initialising (stop_thread sent no signal)
    assert_eq!(vmm_suspend_wait_wanted(PENDING | INIT_DONE), 0);
    assert_eq!(vmm_suspend_wait_wanted(PENDING | STARTED), 0);
}

const HEADER: &str = include_str!("../../../../../engine/nt/vmmate_nt.h");
const PATCH: &str = include_str!(
    "../../../../../engine/patches-arm64ec/0062-ntdll-server-ole352-suspend-settle.patch"
);

/// The added lines of the lane patch's hunks for `file`.
fn added(file: &str) -> String {
    let start = PATCH
        .find(&format!("+++ b/{file}\n"))
        .unwrap_or_else(|| panic!("{file} not in the lane patch"));
    let rest = &PATCH[start..];
    let end = rest[4..].find("\n--- a/").map_or(rest.len(), |i| i + 4);
    rest[..end]
        .lines()
        .skip(1)
        .filter_map(|l| l.strip_prefix('+'))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The server's flags and the results are the header's VMM_SWANT_* and VMM_SETTLE_* defines (a
/// hand-kept copy in C).
#[test]
fn header_flags_match() {
    use super::want::*;
    let define = |name: &str| -> u32 {
        let line = HEADER
            .lines()
            .find(|l| l.split_whitespace().nth(1) == Some(name) && l.starts_with("#define"))
            .unwrap_or_else(|| panic!("{name} not in vmmate_nt.h"));
        line.split_whitespace().nth(2).unwrap().parse().unwrap()
    };
    for (name, v) in [
        ("VMM_SWANT_SELF", SELF),
        ("VMM_SWANT_PENDING", PENDING),
        ("VMM_SWANT_STARTED", STARTED),
        ("VMM_SWANT_INIT_DONE", INIT_DONE),
        ("VMM_SETTLE_SETTLED", SETTLED),
        ("VMM_SETTLE_TIMED_OUT", TIMED_OUT),
        ("VMM_SETTLE_FAILED", FAILED),
    ] {
        assert_eq!(define(name), v, "{name}");
    }
    assert_eq!(HEADER.matches("#define VMM_SWANT_").count(), 4);
}

/// The server gathers each flag from the target exactly as settle.rs documents it, after a
/// successful suspend and only with reply room, and hands out the context's sync event, never the
/// context object.
#[test]
fn server_gathers_each_flag_from_the_target() {
    let server = added("server/thread.c");
    for gathered in [
        "(thread == current ? VMM_SWANT_SELF : 0)",
        "(thread->context->status == STATUS_PENDING ? VMM_SWANT_PENDING : 0)",
        "(thread->unix_tid != -1 ? VMM_SWANT_STARTED : 0)",
        "(is_process_init_done( thread->process ) ? VMM_SWANT_INIT_DONE : 0)",
    ] {
        assert_eq!(server.matches(gathered).count(), 1, "{gathered}");
    }
    assert_eq!(
        server.matches("VMM_SWANT_").count(),
        HEADER.matches("#define VMM_SWANT_").count(),
        "every flag gathered once, none the header lacks"
    );
    assert!(server.contains(
        "!get_error() && get_reply_max_size() >= sizeof(obj_handle_t) && thread->context &&"
    ));
    assert!(
        server.contains("alloc_handle( current->process, thread->context->sync, SYNCHRONIZE, 0 )")
    );
    assert!(!server.contains("alloc_handle( current->process, thread->context,"));
}

/// The event handed out is a sync object of no type, which no client held before: signal_object
/// (SELECT_SIGNAL_AND_WAIT) refuses such objects before their signal op, which checks no access
/// (event_sync_signal, msync off) or asserts and aborts the server (inproc_sync_signal, msync
/// on; the engine's wineserver is built with asserts). suspack's "sigsync" case
/// shows the client side on an engine.
#[test]
fn signal_object_refuses_a_sync_of_no_type() {
    let server = added("server/thread.c");
    let refuse = "if (obj->ops->type == &no_type) set_error( STATUS_OBJECT_TYPE_MISMATCH );";
    let signal =
        "else ret = obj->ops->signal( obj, get_handle_access( current->process, handle ), -1 );";
    let (r, s) = (server.find(refuse), server.find(signal));
    assert!(
        r.is_some() && s.is_some() && r < s,
        "signal_object must refuse a no_type object before its signal op"
    );
}

/// struct vmm_settle_ops (header and ntdll's table) against [SettleOps], and the reply-data
/// contract (one obj_handle_t) on both sides of the lane patch: protocol.def does not carry it.
#[test]
fn settle_ops_match() {
    let s = HEADER
        .find("struct vmm_settle_ops\n{")
        .expect("struct vmm_settle_ops");
    let body = &HEADER[s..s + HEADER[s..].find("};").unwrap()];
    let fields: Vec<&str> = body
        .lines()
        .skip(2)
        .map(|l| l.split("/*").next().unwrap().trim())
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        fields,
        [
            "uint32_t size;",
            "uint32_t (*wait)(void *cx, uint32_t handle, int64_t timeout);",
            "void (*close)(void *cx, uint32_t handle);",
        ]
    );
    assert_eq!(core::mem::offset_of!(SettleOps, size), 0);
    assert_eq!(
        core::mem::offset_of!(SettleOps, wait),
        core::mem::size_of::<usize>()
    );
    assert_eq!(
        core::mem::offset_of!(SettleOps, close),
        2 * core::mem::size_of::<usize>()
    );
    assert_eq!(
        core::mem::size_of::<SettleOps>(),
        3 * core::mem::size_of::<usize>()
    );

    let ntdll = added("dlls/ntdll/unix/thread.c");
    assert!(
        ntdll.contains(
            "static uint32_t vmm_settle_wait( void *cx, uint32_t handle, int64_t timeout )"
        )
    );
    assert!(ntdll.contains("static void vmm_settle_close( void *cx, uint32_t handle )"));
    assert!(ntdll.contains("sizeof(struct vmm_settle_ops), vmm_settle_wait, vmm_settle_close"));
    assert!(ntdll.contains("obj_handle_t wait = 0;"));
    assert!(ntdll.contains("wine_server_set_reply( req, &wait, sizeof(wait) );"));
    assert!(ntdll.contains("wine_server_reply_size( reply ) != sizeof(wait)"));
    let server = added("server/thread.c");
    assert!(server.contains("obj_handle_t wait = alloc_handle("));
    assert!(server.contains("set_reply_data( &wait, sizeof(wait) );"));
}

#[test]
fn switch_values() {
    assert_eq!(parse(None, None), 0);
    assert_eq!(parse(Some(b"0"), Some(b"50")), 0);
    assert_eq!(parse(Some(b"verify"), None), 0);
    assert_eq!(parse(Some(b"1"), None), DEFAULT_MS);
    assert_eq!(parse(Some(b"on"), None), DEFAULT_MS);
    assert_eq!(parse(Some(b"1"), Some(b" 250 ")), 250);
    assert_eq!(parse(Some(b"1"), Some(b"0")), DEFAULT_MS);
    assert_eq!(parse(Some(b"1"), Some(b"5001")), DEFAULT_MS);
    assert_eq!(parse(Some(b"1"), Some(b"x")), DEFAULT_MS);
}

static FFI_CALLS: AtomicU32 = AtomicU32::new(0);

unsafe extern "C" fn ffi_wait(_cx: *mut c_void, handle: u32, timeout: i64) -> u32 {
    assert_eq!(handle, 0x44);
    assert!(timeout < 0);
    FFI_CALLS.fetch_add(1, Ordering::Relaxed);
    STATUS_WAIT_0
}

unsafe extern "C" fn ffi_close(_cx: *mut c_void, handle: u32) {
    assert_eq!(handle, 0x44);
    FFI_CALLS.fetch_add(0x100, Ordering::Relaxed);
}

#[test]
fn ffi_table_size_checked() {
    // too short to hold `close` (its last field): refused before any call, counted
    let short = SettleOps {
        size: 4,
        wait: ffi_wait,
        close: ffi_close,
    };
    let (before, failed) = (FFI_CALLS.load(Ordering::Relaxed), stats().failed);
    // SAFETY: a valid table (too short: refused before any call).
    let r = unsafe { vmm_suspend_settle(0x44, &short, core::ptr::null_mut()) };
    assert_eq!(r, FAILED);
    assert_eq!(FFI_CALLS.load(Ordering::Relaxed) - before, 0);
    assert!(stats().failed > failed);
    let ok = SettleOps {
        size: core::mem::size_of::<SettleOps>() as u32,
        ..short
    };
    let before = FFI_CALLS.load(Ordering::Relaxed);
    set_budget(10);
    // SAFETY: a valid static-like table whose callbacks take any cx.
    let r = unsafe { vmm_suspend_settle(0x44, &ok, core::ptr::null_mut()) };
    assert_eq!(r, SETTLED);
    assert_eq!(FFI_CALLS.load(Ordering::Relaxed) - before, 0x101);
    set_budget(0);
}
