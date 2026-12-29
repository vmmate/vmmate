use super::*;

const SERVER: u32 = 1;
const EVENT: u32 = 2;

/// A process on a simulated clock: the class registers at `reg` (ms), the server process exits at
/// `exit`, `squat` keeps the event set (another process setting it), `ask_ms` is an ask's cost.
#[derive(Default)]
struct Sim {
    t: u32,
    reg: Option<u32>,
    exit: Option<u32>,
    squat: bool,
    no_event: bool,
    no_process: bool,
    start_fails: Option<Hresult>,
    ask_ms: u32,
    event: bool,
    reset_at: u32,
    asks: u32,
    starts: u32,
    closed: Vec<u32>,
}

impl Sim {
    fn registered_by(&self, t: u32) -> bool {
        self.reg.is_some_and(|r| r <= t)
    }

    /// When the event is (or becomes) set at or after `self.t`.
    fn event_signal(&self) -> Option<u32> {
        if self.squat {
            return Some(self.t);
        }
        let r = self.reg?;
        (r >= self.reset_at).then_some(r.max(self.t))
    }
}

impl Host for Sim {
    type H = u32;

    fn ask(&mut self) -> bool {
        self.asks += 1;
        self.t += self.ask_ms;
        self.registered_by(self.t)
    }

    fn start(&mut self) -> Result<Option<u32>, Hresult> {
        self.starts += 1;
        match self.start_fails {
            Some(hr) => Err(hr),
            None => Ok((!self.no_process).then_some(SERVER)),
        }
    }

    fn create_event(&mut self) -> Option<u32> {
        if self.no_event {
            return None;
        }
        self.event = true;
        self.reset_at = self.t;
        Some(EVENT)
    }

    fn reset(&mut self, e: u32) {
        assert_eq!(e, EVENT);
        self.reset_at = self.t;
    }

    fn wait(&mut self, ms: u32, handles: &[u32]) -> Option<usize> {
        if handles.is_empty() {
            self.t += 1;
            return None;
        }
        let deadline = self.t + ms;
        let hit = handles
            .iter()
            .enumerate()
            .filter_map(|(i, &h)| {
                let at = match h {
                    SERVER => self.exit.map(|x| x.max(self.t)),
                    _ => self.event_signal(),
                }?;
                (at <= deadline).then_some((at, i))
            })
            .min();
        match hit {
            Some((at, i)) => {
                self.t = at;
                Some(i)
            }
            None => {
                self.t = deadline;
                None
            }
        }
    }

    fn close(&mut self, h: u32) {
        self.closed.push(h);
    }

    fn now(&mut self) -> u32 {
        self.t
    }
}

#[test]
fn a_running_server_is_asked_once_and_no_event_is_made() {
    let mut s = Sim {
        reg: Some(0),
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), S_OK);
    assert_eq!((s.asks, s.starts, s.event), (1, 0, false));
    assert!(s.closed.is_empty());
}

#[test]
fn the_registration_wakes_the_activator_at_once() {
    let mut s = Sim {
        reg: Some(37),
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), S_OK);
    assert_eq!(
        (s.asks, s.starts, s.t),
        (2, 1, 37),
        "one ask before the start, one at the wake"
    );
    s.closed.sort_unstable();
    assert_eq!(s.closed, [SERVER, EVENT]);
}

#[test]
fn without_an_event_the_loop_is_0208s_10_ms_poll() {
    let mut s = Sim {
        reg: Some(37),
        no_event: true,
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), S_OK);
    assert_eq!((s.asks, s.t), (5, 40), "asks at 0, 10, 20, 30 and 40 ms");
    assert_eq!(s.closed, [SERVER]);
}

#[test]
fn a_missed_wake_is_caught_by_the_100_ms_ask() {
    // the class registers at 5 ms but the event is never set (a reset raced it, or the server's
    // combase has no glue): the timed ask finds it
    struct Missed(Sim);
    impl Host for Missed {
        type H = u32;
        fn ask(&mut self) -> bool {
            self.0.asks += 1;
            self.0.t >= 5
        }
        fn start(&mut self) -> Result<Option<u32>, Hresult> {
            self.0.start()
        }
        fn create_event(&mut self) -> Option<u32> {
            self.0.create_event()
        }
        fn reset(&mut self, e: u32) {
            self.0.reset(e)
        }
        fn wait(&mut self, ms: u32, _: &[u32]) -> Option<usize> {
            self.0.t += ms;
            None
        }
        fn close(&mut self, h: u32) {
            self.0.close(h)
        }
        fn now(&mut self) -> u32 {
            self.0.t
        }
    }
    let mut m = Missed(Sim::default());
    assert_eq!(activate(&mut m), S_OK);
    assert_eq!((m.0.asks, m.0.t), (2, REGISTERED_POLL_MS));
}

#[test]
fn a_server_that_exits_in_its_first_second_ends_the_wait() {
    let mut s = Sim {
        exit: Some(50),
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), E_NOINTERFACE);
    assert_eq!(s.t, 50);
    s.closed.sort_unstable();
    assert_eq!(s.closed, [SERVER, EVENT]);
}

#[test]
fn a_server_exit_after_its_first_second_waits_to_the_30_s_bound() {
    let mut s = Sim {
        exit: Some(1500),
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), E_NOINTERFACE);
    assert!(
        (BOUND_MS..BOUND_MS + REGISTERED_POLL_MS).contains(&s.t),
        "{}",
        s.t
    );
    assert_eq!(
        s.closed.iter().filter(|&&h| h == SERVER).count(),
        1,
        "dropped once, at 1 s"
    );
    assert!(s.closed.contains(&EVENT));
}

#[test]
fn a_failed_start_returns_its_failure_and_closes_the_event() {
    let hr = 0x8008_0005_u32 as i32;
    let mut s = Sim {
        start_fails: Some(hr),
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), hr);
    assert_eq!((s.asks, s.closed.as_slice()), (1, &[EVENT][..]));
}

#[test]
fn a_squatter_costs_asks_but_cannot_end_the_wait_early() {
    let mut s = Sim {
        squat: true,
        ask_ms: 1,
        no_process: true,
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), E_NOINTERFACE);
    assert!(
        s.t >= BOUND_MS,
        "ended at {} ms, before the 30 s bound",
        s.t
    );
    assert!(s.asks > MAXTRIES, "every wake asked again: {}", s.asks);
}

#[test]
fn the_squatter_is_still_answered_when_the_server_registers() {
    let mut s = Sim {
        squat: true,
        ask_ms: 1,
        reg: Some(200),
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), S_OK);
    assert_eq!(s.t, 200);
}

#[test]
fn without_an_event_maxtries_bounds_the_asks() {
    let mut s = Sim {
        no_event: true,
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), E_NOINTERFACE);
    assert_eq!(s.asks, MAXTRIES);
}

#[test]
fn a_service_with_no_process_handle_still_wakes_on_the_event() {
    let mut s = Sim {
        reg: Some(120),
        no_process: true,
        ..Sim::default()
    };
    assert_eq!(activate(&mut s), S_OK);
    assert_eq!(
        (s.asks, s.t),
        (3, 120),
        "asks at 0, at the 100 ms safety net and at the wake"
    );
    assert_eq!(s.closed, [EVENT]);
}

#[test]
fn the_bound_survives_the_tick_count_wrapping() {
    struct Wrap(Sim);
    impl Host for Wrap {
        type H = u32;
        fn ask(&mut self) -> bool {
            self.0.asks += 1;
            false
        }
        fn start(&mut self) -> Result<Option<u32>, Hresult> {
            Ok(None)
        }
        fn create_event(&mut self) -> Option<u32> {
            Some(EVENT)
        }
        fn reset(&mut self, _: u32) {}
        fn wait(&mut self, ms: u32, _: &[u32]) -> Option<usize> {
            self.0.t = self.0.t.wrapping_add(ms);
            None
        }
        fn close(&mut self, h: u32) {
            self.0.close(h)
        }
        fn now(&mut self) -> u32 {
            self.0.t
        }
    }
    let start = u32::MAX - 5_000;
    let mut w = Wrap(Sim {
        t: start,
        ..Sim::default()
    });
    assert_eq!(activate(&mut w), E_NOINTERFACE);
    let took = w.0.t.wrapping_sub(start);
    assert!(
        (BOUND_MS..BOUND_MS + REGISTERED_POLL_MS).contains(&took),
        "{took}"
    );
}

#[test]
fn the_event_name_is_the_class_guid_as_stringfromguid2_writes_it() {
    // ShellWindows {9BA05972-F6A8-11CF-A442-00A0C90A8F39}, as a GUID lies in memory
    let clsid = [
        0x72, 0x59, 0xa0, 0x9b, 0xa8, 0xf6, 0xcf, 0x11, 0xa4, 0x42, 0x00, 0xa0, 0xc9, 0x0a, 0x8f,
        0x39,
    ];
    let name = event_name(&clsid);
    let text = String::from_utf16(&name[..NAME_UNITS - 1]).unwrap();
    assert_eq!(
        text,
        "Global\\vmmate-com-registered-{9BA05972-F6A8-11CF-A442-00A0C90A8F39}"
    );
    assert_eq!(name[NAME_UNITS - 1], 0);
}
