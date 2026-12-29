//! Log lines in Wine's debug format (`pid:tid:class:mvsvchost:function message`), written
//! where Wine writes its own (the unix stderr of the run that booted the environment).
//!
//! `trace` lines are on only when `WINEDEBUG` enables the `mvsvchost` channel (or `+all`; Wine's own svchost.exe has a `svchost` channel), the
//! same switch as every Wine channel. Errors and gaps are always written; a gap line uses
//! Wine's "call to unimplemented function" wording so VMMate's gap analyzer reports it.

use std::fmt::Arguments;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static TRACE: AtomicBool = AtomicBool::new(false);
/// Where lines go (`__wine_dbg_output` inside Wine, stderr elsewhere).
static SINK: OnceLock<fn(&str)> = OnceLock::new();

pub fn init(winedebug: Option<&str>, sink: fn(&str)) {
    TRACE.store(winedebug.is_some_and(trace_enabled), Ordering::Relaxed);
    let _ = SINK.set(sink);
}

/// Whether a WINEDEBUG value turns on the `mvsvchost` trace channel (Wine's syntax:
/// `[class][+|-]channel`, optionally `program:`-scoped; the last match wins).
pub fn trace_enabled(winedebug: &str) -> bool {
    let mut on = false;
    for item in winedebug.split(',') {
        let item = match item.split_once(':') {
            Some((prog, rest)) => {
                if !prog.eq_ignore_ascii_case("services.exe") {
                    continue;
                }
                rest
            }
            None => item,
        };
        let Some(i) = item.find(['+', '-']) else {
            continue;
        };
        let (class, chan) = (&item[..i], &item[i + 1..]);
        if !(class.is_empty() || class == "trace") || !(chan == "mvsvchost" || chan == "all") {
            continue;
        }
        on = item.as_bytes()[i] == b'+';
    }
    on
}

pub fn trace_on() -> bool {
    TRACE.load(Ordering::Relaxed)
}

pub fn line(class: &str, func: &str, args: Arguments) {
    let ids = crate::sys_ids();
    let s = format!(
        "{:04x}:{:04x}:{class}:mvsvchost:{func} {args}\n",
        ids.0, ids.1
    );
    match SINK.get() {
        Some(f) => f(&s),
        None => eprint!("{s}"),
    }
}

/// A call outside the implemented subset (docs/designs/rust-services.md: never a silent
/// success). `what` is `interface.Function`.
pub fn gap(iface: &str, what: &str) {
    line(
        "fixme",
        "gap",
        format_args!("call to unimplemented function {iface}.{what}"),
    );
}

/// [`gap`], once per distinct call (a client repeating an unsupported request does not
/// flood the log); at most 256 distinct gaps are remembered.
pub fn gap_once(iface: &str, what: &str) {
    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let key = format!("{iface}.{what}");
    {
        let Ok(mut seen) = SEEN.lock() else { return };
        if seen.contains(&key) || seen.len() >= 256 {
            return;
        }
        seen.push(key);
    }
    gap(iface, what);
}

#[macro_export]
macro_rules! trace {
    ($func:expr, $($t:tt)*) => {
        if $crate::log::trace_on() {
            $crate::log::line("trace", $func, format_args!($($t)*))
        }
    };
}

#[macro_export]
macro_rules! err {
    ($func:expr, $($t:tt)*) => {
        $crate::log::line("err", $func, format_args!($($t)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn winedebug_switches_the_channel() {
        assert!(trace_enabled("+mvsvchost"));
        assert!(trace_enabled("err+all,+service,trace+mvsvchost"));
        assert!(trace_enabled("+all"));
        assert!(trace_enabled("services.exe:+mvsvchost"));
        assert!(!trace_enabled("rpcss.exe:+mvsvchost"));
        assert!(!trace_enabled("err+all,+service"));
        assert!(!trace_enabled("+mvsvchost,-mvsvchost"));
        assert!(!trace_enabled("warn+mvsvchost"));
        assert!(!trace_enabled("-all"));
        assert!(!trace_enabled(""));
    }
}
