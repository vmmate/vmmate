// The coremsg_logic fuzz entry point, shared by fuzz_targets/coremsg_logic.rs (libFuzzer) and
// tests/fuzz_bodies/main.rs (the host driver over fixed seeds). The bytes are a sequence of what
// the queue's callers do (crates/vmmate-coremsg/src/com.rs): TryEnqueue with any priority, the
// WM_RUN batch, a failed post, ShutdownQueueAsync, the close and its actions, handler
// registration and removal with any token, the per-thread map, and the options and TimeSpan
// conversions from app values. Each is checked against a plain model of the documented order.
use std::collections::VecDeque;
use vmmate_coremessaging::logic::*;

struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn u8(&mut self) -> Option<u8> {
        let (&b, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(b)
    }
    fn i32(&mut self) -> Option<i32> {
        let b = self.0.get(..4)?;
        let v = i32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        self.0 = &self.0[4..];
        Some(v)
    }
    fn i64(&mut self) -> Option<i64> {
        let b = self.0.get(..8)?;
        let v = i64::from_le_bytes(b.try_into().ok()?);
        self.0 = &self.0[8..];
        Some(v)
    }
}

/// Run order: high (>= 10), normal, low (<= -10); first in, first out within each.
fn lane(p: i32) -> usize {
    if p >= PRIORITY_HIGH {
        0
    } else if p <= PRIORITY_LOW {
        2
    } else {
        1
    }
}

fn drain(model: &mut [VecDeque<u32>; 3]) -> Vec<u32> {
    model.iter_mut().flat_map(|l| l.drain(..)).collect()
}

pub fn run(data: &[u8]) {
    let mut b = Bytes(data);
    let mut life: Life<u32, u32> = Life::default();
    let mut model: [VecDeque<u32>; 3] = Default::default();
    let (mut posted, mut closed) = (false, false);
    let mut actions: Vec<u32> = vec![];
    let mut next = 0u32;
    let mut handlers: Handlers<u32> = Handlers::default();
    let mut hmodel: Vec<(i64, u32)> = vec![];
    let mut last_token = 0i64;
    let mut threads: ThreadMap<u32> = ThreadMap::new();
    let mut tmodel: Vec<(u32, u32)> = vec![];
    for _ in 0..512 {
        let Some(op) = b.u8() else { break };
        next += 1;
        match op % 12 {
            0 | 1 => {
                // TryEnqueue, with any DispatcherQueuePriority value
                let p = match b.u8().unwrap_or(0) % 4 {
                    0 => PRIORITY_NORMAL,
                    1 => PRIORITY_HIGH,
                    2 => PRIORITY_LOW,
                    _ => b.i32().unwrap_or(i32::MIN),
                };
                let r = life.enqueue(p, next);
                let want = if closed {
                    Enqueued::Refused
                } else if posted {
                    Enqueued::Joined
                } else {
                    Enqueued::Post
                };
                assert_eq!(r, want);
                if !closed {
                    model[lane(p)].push_back(next);
                    posted = true;
                }
            }
            2 => {
                // WM_RUN: the whole batch in run order
                assert_eq!(life.batch(), drain(&mut model));
                posted = false;
            }
            3 => {
                life.post_failed();
                posted = false;
            }
            4 => {
                let r = life.request_shutdown(next);
                if closed {
                    assert_eq!(r, Some(next), "a closed queue keeps a shutdown action");
                } else {
                    assert_eq!(r, None);
                    actions.push(next);
                }
            }
            5 => {
                // nothing accepted is dropped: the close hands back what never ran
                assert_eq!(life.close(), drain(&mut model));
                closed = true;
                posted = false;
                assert!(life.closed());
            }
            6 => assert_eq!(life.take_actions(), std::mem::take(&mut actions)),
            7 => {
                let t = handlers.add(next);
                assert!(t > last_token && t != 0, "token {t} reused or zero");
                last_token = t;
                hmodel.push((t, next));
            }
            8 => {
                // remove with a known token or any value (unknown: S_OK, nothing removed)
                let tok = match b.u8().unwrap_or(0) {
                    x if x < 0x80 && !hmodel.is_empty() => hmodel[usize::from(x) % hmodel.len()].0,
                    _ => b.i64().unwrap_or(0),
                };
                let want = hmodel
                    .iter()
                    .position(|(t, _)| *t == tok)
                    .map(|i| hmodel.remove(i).1);
                assert_eq!(handlers.remove(tok), want);
            }
            9 => {
                if b.u8().unwrap_or(0) & 1 == 0 {
                    let all: Vec<u32> = handlers.iter().copied().collect();
                    assert_eq!(all, hmodel.iter().map(|(_, h)| *h).collect::<Vec<_>>());
                } else {
                    assert_eq!(
                        handlers.take_all(),
                        hmodel.drain(..).map(|(_, h)| h).collect::<Vec<_>>()
                    );
                }
                assert_eq!(handlers.len(), hmodel.len());
                assert_eq!(handlers.is_empty(), hmodel.is_empty());
            }
            10 => {
                let tid = u32::from(b.u8().unwrap_or(0) % 8);
                match b.u8().unwrap_or(0) % 3 {
                    0 => {
                        let fresh = !tmodel.iter().any(|(t, _)| *t == tid);
                        assert_eq!(threads.insert(tid, next), fresh, "one queue per thread");
                        if fresh {
                            tmodel.push((tid, next));
                        }
                    }
                    1 => {
                        let want = tmodel
                            .iter()
                            .position(|(t, _)| *t == tid)
                            .map(|i| tmodel.remove(i).1);
                        assert_eq!(threads.remove_where(|t, _| t == tid), want);
                    }
                    _ => {
                        let want = tmodel.iter().find(|(t, _)| *t == tid).map(|(_, q)| q);
                        assert_eq!(threads.get(tid), want);
                    }
                }
                assert_eq!(threads.len(), tmodel.len());
                assert_eq!(threads.is_empty(), tmodel.is_empty());
            }
            _ => {
                // the app's values: DispatcherQueueOptions, a TimeSpan, a class id
                let (Some(size), Some(tt), Some(ap)) = (b.i32(), b.i32(), b.i32()) else {
                    break;
                };
                let size = size as u32 % 16;
                let r = check_options(size, tt % 4, ap % 4);
                let (tt, ap) = (tt % 4, ap % 4);
                let ok = size == OPTIONS_SIZE && (DQTAT_COM_NONE..=DQTAT_COM_STA).contains(&ap);
                let want = match tt {
                    DQTYPE_THREAD_CURRENT if ok => Some(Thread::Current),
                    DQTYPE_THREAD_DEDICATED if ok => Some(Thread::Dedicated(ap)),
                    _ => None,
                };
                assert_eq!(r, want);
                if let Some(span) = b.i64() {
                    let ms = timer_ms(span);
                    // rounded up to whole milliseconds, 1..=USER_TIMER_MAXIMUM
                    let exact = (i128::from(span.max(0)) + 9_999) / 10_000;
                    assert_eq!(
                        i128::from(ms),
                        exact.clamp(1, 0x7fff_fffe),
                        "timer_ms({span})"
                    );
                }
                let n = usize::from(b.u8().unwrap_or(0) % 48);
                let class: Vec<u16> = (0..n)
                    .map(|i| {
                        let c = b.u8().unwrap_or(0);
                        if c < 0xc0 {
                            CLASS_QUEUE.encode_utf16().nth(i).unwrap_or(0)
                        } else {
                            u16::from(c)
                        }
                    })
                    .collect();
                let s = String::from_utf16(&class).ok();
                let want = match s.as_deref() {
                    Some(CLASS_QUEUE) => Some(Factory::Queue),
                    Some(CLASS_CONTROLLER) => Some(Factory::Controller),
                    _ => None,
                };
                assert_eq!(factory_for(&class), want);
            }
        }
    }
    // whatever is left still comes back on close
    if !closed {
        assert_eq!(life.close(), drain(&mut model));
    }
}
