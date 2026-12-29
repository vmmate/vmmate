//! Log lines in Wine's debug format (`pid:tid:class:mvdesktop:function message`), written
//! where Wine writes its own (`__wine_dbg_write`: the unix stderr of the run).
//!
//! `trace` lines are on only when `WINEDEBUG` enables the `mvdesktop` channel for this
//! program (`+mvdesktop`, `explorer.exe:+mvdesktop` or `+all`); errors are always written.

use std::fmt::Arguments;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

static TRACE: AtomicBool = AtomicBool::new(false);
static SINK: OnceLock<fn(&str)> = OnceLock::new();

pub fn init(winedebug: Option<&str>, sink: fn(&str)) {
    TRACE.store(winedebug.is_some_and(trace_enabled), Ordering::Relaxed);
    let _ = SINK.set(sink);
}

/// Whether a WINEDEBUG value turns on the `mvdesktop` trace channel (Wine's syntax:
/// `[class][+|-]channel`, optionally `program:`-scoped; the last match wins).
pub fn trace_enabled(winedebug: &str) -> bool {
    let mut on = false;
    for item in winedebug.split(',') {
        let item = match item.split_once(':') {
            Some((prog, rest)) => {
                if !prog.eq_ignore_ascii_case("explorer.exe") {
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
        if !(class.is_empty() || class == "trace") || !(chan == "mvdesktop" || chan == "all") {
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
        "{:04x}:{:04x}:{class}:mvdesktop:{func} {args}\n",
        ids.0, ids.1
    );
    match SINK.get() {
        Some(f) => f(&s),
        None => eprint!("{s}"),
    }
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
        assert!(trace_enabled("+mvdesktop"));
        assert!(trace_enabled("err+all,trace+mvdesktop"));
        assert!(trace_enabled("+all"));
        assert!(trace_enabled("explorer.exe:+mvdesktop"));
        assert!(!trace_enabled("services.exe:+mvdesktop"));
        assert!(!trace_enabled("+mvdesktop,-mvdesktop"));
        assert!(!trace_enabled("warn+mvdesktop"));
        assert!(!trace_enabled(""));
    }
}
