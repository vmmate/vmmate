// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The owner's local timer table (docs/designs/inproc-msgqueue-afd.md §5b.14, §5d A8). Pure: time
//! comes in as Mach ticks from the caller and every call runs under the dispatcher lock, so the
//! rules are tested without a process around them. They follow server/queue.c: `set_win_timer`'s
//! id rules, `find_expired_timer`'s filter and `restart_timer`'s catch-up.

/// Timers per thread; more go to the server (rule 14).
pub const MAX: usize = 64;

#[derive(Clone, Copy)]
struct T {
    win: u32,
    msg: u32,
    id: u64,
    lparam: u64,
    /// Period in Mach ticks, never 0 in a used entry.
    rate: u64,
    /// Next expiry in Mach ticks.
    due: u64,
    used: bool,
    /// QS_TIMER's changed bit was raised for this expiry.
    notified: bool,
}

const ID_TOP: u64 = 0xbfff;
const ID_BOTTOM: u64 = 0x8000;

const EMPTY: T = T {
    win: 0,
    msg: 0,
    id: 0,
    lparam: 0,
    rate: 0,
    due: 0,
    used: false,
    notified: false,
};

/// What [`Table::find`] answers with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fired {
    pub win: u32,
    pub msg: u32,
    pub id: u64,
    pub lparam: u64,
}

/// What [`Table::take`] hands over: one timer, with the time left until it is due.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Taken {
    pub win: u32,
    pub msg: u32,
    pub id: u64,
    pub lparam: u64,
    pub rate: u64,
    /// Ticks until the expiry, 0 when it is due.
    pub left: u64,
}

pub struct Table {
    t: [T; MAX],
    n: u32,
    /// The next thread timer id. The server's allocator (`queue->next_timer_id`, 0x7fff down to
    /// 0x101) cannot see this table, so local ids have a range of their own: a thread timer past
    /// [`MAX`] goes to the server and must not get an id that is in use here.
    next_id: u64,
}

impl Table {
    /// All zero bytes, so the static table of every thread stays in bss. Unusable until
    /// [`Table::clear`], which binding an area does first.
    pub const fn zeroed() -> Table {
        Table {
            t: [EMPTY; MAX],
            n: 0,
            next_id: 0,
        }
    }

    pub const fn new() -> Table {
        Table {
            t: [EMPTY; MAX],
            n: 0,
            next_id: ID_TOP,
        }
    }

    pub fn clear(&mut self) {
        *self = Table::new();
    }

    fn find_key(&self, win: u32, msg: u32, id: u64) -> Option<usize> {
        self.t
            .iter()
            .position(|t| t.used && t.win == win && t.msg == msg && t.id == id)
    }

    /// Whether this table holds the key (rule 14: a SetTimer for it goes to this table).
    pub fn has(&self, win: u32, msg: u32, id: u64) -> bool {
        self.find_key(win, msg, id).is_some()
    }

    /// `set_win_timer`: a window timer keeps its id and replaces its key; a thread timer (`win`
    /// 0) reuses a key that exists and otherwise gets a fresh id, ignoring the asked one. `None`:
    /// the table is full, the server takes it.
    pub fn set(
        &mut self,
        win: u32,
        msg: u32,
        id: u64,
        lparam: u64,
        rate: u64,
        now: u64,
    ) -> Option<u64> {
        let rate = rate.max(1);
        let (slot, id) = match self.find_key(win, msg, id) {
            Some(i) if win != 0 || id != 0 => (i, id),
            _ => {
                let slot = self.t.iter().position(|t| !t.used)?;
                (slot, if win != 0 { id } else { self.fresh_id(msg)? })
            }
        };
        if !self.t[slot].used {
            self.n += 1;
        }
        self.t[slot] = T {
            win,
            msg,
            id,
            lparam,
            rate,
            due: now.saturating_add(rate),
            used: true,
            notified: false,
        };
        Some(id)
    }

    fn fresh_id(&mut self, msg: u32) -> Option<u64> {
        // MAX + 1 tries find a free id among at most MAX used ones
        for _ in 0..=MAX {
            let id = self.next_id;
            self.next_id -= 1;
            if self.next_id < ID_BOTTOM {
                self.next_id = ID_TOP;
            }
            if self.find_key(0, msg, id).is_none() {
                return Some(id);
            }
        }
        None
    }

    /// `restart_timer` for one key, which [`Table::find`] answered without removing. Not expired
    /// any more (another thread changed it since), or gone: nothing to do.
    pub fn restart(&mut self, win: u32, msg: u32, id: u64, now: u64) {
        if let Some(i) = self.find_key(win, msg, id)
            && self.t[i].due <= now
        {
            let t = &mut self.t[i];
            let missed = (now - t.due) / t.rate + 1;
            t.due = t.due.saturating_add(missed.saturating_mul(t.rate));
            t.notified = false;
        }
    }

    /// `kill_win_timer`: whether it was here.
    pub fn kill(&mut self, win: u32, msg: u32, id: u64) -> bool {
        match self.find_key(win, msg, id) {
            Some(i) => {
                self.t[i].used = false;
                self.n -= 1;
                true
            }
            None => false,
        }
    }

    /// Removes one timer for the server to take over, any one; `None` when the table is empty.
    pub fn take(&mut self, now: u64) -> Option<Taken> {
        let t = self.t.iter_mut().find(|t| t.used)?;
        t.used = false;
        self.n -= 1;
        Some(Taken {
            win: t.win,
            msg: t.msg,
            id: t.id,
            lparam: t.lparam,
            rate: t.rate,
            left: t.due.saturating_sub(now),
        })
    }

    /// Replaces a key this table holds with the caller's period, for another thread's SetTimer.
    pub fn update(
        &mut self,
        win: u32,
        msg: u32,
        id: u64,
        lparam: u64,
        rate: u64,
        now: u64,
    ) -> bool {
        match self.find_key(win, msg, id) {
            Some(i) => {
                let rate = rate.max(1);
                let t = &mut self.t[i];
                t.lparam = lparam;
                t.rate = rate;
                t.due = now.saturating_add(rate);
                t.notified = false;
                true
            }
            None => false,
        }
    }

    /// The earliest expiry, `u64::MAX` with no timers. An expired timer stays the earliest until
    /// retrieved, so a peek that filters it out takes the lock again; rare enough.
    pub fn next_due(&self) -> u64 {
        self.t
            .iter()
            .filter(|t| t.used)
            .map(|t| t.due)
            .min()
            .unwrap_or(u64::MAX)
    }

    /// The earliest expiry of a timer that has not raised its changed bit yet: what a sleeping
    /// owner must wake for. An expired timer it already reported does not end a wait on the
    /// changed mask, as on the server, where QS_TIMER's changed bit is set once per expiry.
    pub fn next_unnotified(&self) -> u64 {
        self.t
            .iter()
            .filter(|t| t.used && !t.notified)
            .map(|t| t.due)
            .min()
            .unwrap_or(u64::MAX)
    }

    /// Raises the changed bit for each new expiry: `(any expired, any newly expired)`. These are
    /// QS_TIMER's wake and changed sources.
    pub fn poll(&mut self, now: u64) -> (bool, bool) {
        let (mut any, mut new) = (false, false);
        for t in self.t.iter_mut().filter(|t| t.used && t.due <= now) {
            any = true;
            if !t.notified {
                t.notified = true;
                new = true;
            }
        }
        (any, new)
    }

    /// `find_expired_timer`: the earliest expired timer matching the filter. `win` compares
    /// exactly, without children, as on the server. A `remove` restarts it (one pending WM_TIMER
    /// per timer: missed periods coalesce).
    pub fn find(
        &mut self,
        win: u32,
        first: u32,
        last: u32,
        remove: bool,
        now: u64,
    ) -> Option<Fired> {
        let mut best: Option<usize> = None;
        for (i, t) in self.t.iter().enumerate() {
            if !t.used || t.due > now || (win != 0 && t.win != win) || t.msg < first || t.msg > last
            {
                continue;
            }
            if best.is_none_or(|b| t.due < self.t[b].due) {
                best = Some(i);
            }
        }
        let t = self.t[best?];
        if remove {
            self.restart(t.win, t.msg, t.id, now);
        }
        Some(Fired {
            win: t.win,
            msg: t.msg,
            id: t.id,
            lparam: t.lparam,
        })
    }
}

impl Default for Table {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WM_TIMER: u32 = 0x113;
    const WM_SYSTIMER: u32 = 0x118;

    #[test]
    fn a_window_timer_keeps_its_id_and_replaces_its_key() {
        let mut t = Table::new();
        assert_eq!(t.set(5, WM_TIMER, 7, 0, 100, 0), Some(7));
        assert_eq!(t.set(5, WM_TIMER, 7, 9, 50, 10), Some(7));
        assert_eq!(t.n, 1);
        assert_eq!(t.next_due(), 60);
        assert!(t.find(5, 0, u32::MAX, false, 59).is_none());
        assert_eq!(
            t.find(5, 0, u32::MAX, false, 60),
            Some(Fired {
                win: 5,
                msg: WM_TIMER,
                id: 7,
                lparam: 9
            })
        );
    }

    #[test]
    fn a_window_timer_with_id_zero_stays_zero() {
        let mut t = Table::new();
        assert_eq!(t.set(5, WM_TIMER, 0, 0, 10, 0), Some(0));
        assert_eq!(t.set(5, WM_TIMER, 0, 0, 10, 0), Some(0));
        assert_eq!(t.n, 1);
    }

    #[test]
    fn a_thread_timer_gets_a_fresh_id_unless_the_key_exists() {
        let mut t = Table::new();
        let a = t.set(0, WM_TIMER, 0, 0, 10, 0).unwrap();
        assert_eq!(a, ID_TOP);
        // an id nobody has: the server ignores it and allocates
        let b = t.set(0, WM_TIMER, 42, 0, 10, 0).unwrap();
        assert_eq!(b, ID_TOP - 1);
        // an id that exists: reused
        assert_eq!(t.set(0, WM_TIMER, a, 0, 10, 0), Some(a));
        assert_eq!(t.n, 2);
    }

    #[test]
    fn thread_timer_ids_stay_out_of_the_servers_range_and_skip_used_ones() {
        let mut t = Table::new();
        t.next_id = ID_BOTTOM;
        assert_eq!(t.set(0, WM_TIMER, 0, 0, 10, 0), Some(ID_BOTTOM));
        assert_eq!(t.next_id, ID_TOP);
        t.set(0, WM_TIMER, 0, 0, 10, 0);
        t.next_id = ID_BOTTOM;
        assert_eq!(t.set(0, WM_TIMER, 0, 0, 10, 0), Some(ID_TOP - 1));
    }

    #[test]
    fn a_full_table_refuses_and_a_kill_makes_room() {
        let mut t = Table::new();
        for i in 0..MAX as u64 {
            assert!(t.set(5, WM_TIMER, i + 1, 0, 10, 0).is_some());
        }
        assert_eq!(t.set(5, WM_TIMER, 1000, 0, 10, 0), None);
        assert_eq!(
            t.set(5, WM_TIMER, 1, 0, 20, 0),
            Some(1),
            "an existing key still works"
        );
        assert!(t.kill(5, WM_TIMER, 2));
        assert!(!t.kill(5, WM_TIMER, 2));
        assert!(t.set(5, WM_TIMER, 1000, 0, 10, 0).is_some());
    }

    #[test]
    fn the_key_includes_the_message() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, 10, 0);
        t.set(5, WM_SYSTIMER, 1, 0, 10, 0);
        assert_eq!(t.n, 2);
        assert!(t.kill(5, WM_SYSTIMER, 1));
        assert!(t.has(5, WM_TIMER, 1));
    }

    #[test]
    fn peek_without_remove_leaves_it_expired_and_remove_coalesces_missed_periods() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, 10, 0);
        assert!(t.find(0, 0, u32::MAX, false, 35).is_some());
        assert!(t.find(0, 0, u32::MAX, false, 35).is_some());
        assert!(t.find(0, 0, u32::MAX, true, 35).is_some());
        assert_eq!(
            t.next_due(),
            40,
            "the next multiple of the period after now"
        );
        assert!(t.find(0, 0, u32::MAX, true, 35).is_none());
    }

    #[test]
    fn an_expiry_exactly_at_now_moves_past_now() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, 10, 0);
        assert!(t.find(0, 0, u32::MAX, true, 10).is_some());
        assert_eq!(t.next_due(), 20);
    }

    #[test]
    fn the_filter_compares_the_window_exactly_and_the_range() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, 10, 0);
        assert!(t.find(6, 0, u32::MAX, false, 10).is_none());
        assert!(t.find(5, WM_TIMER + 1, u32::MAX, false, 10).is_none());
        assert!(t.find(5, 0, WM_TIMER - 1, false, 10).is_none());
        assert!(t.find(5, WM_TIMER, WM_TIMER, false, 10).is_some());
    }

    #[test]
    fn the_earliest_expiry_comes_first() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, 30, 0);
        t.set(5, WM_TIMER, 2, 0, 10, 0);
        t.set(5, WM_TIMER, 3, 0, 20, 0);
        assert_eq!(t.find(0, 0, u32::MAX, true, 40).unwrap().id, 2);
        assert_eq!(t.find(0, 0, u32::MAX, true, 40).unwrap().id, 3);
        assert_eq!(t.find(0, 0, u32::MAX, true, 40).unwrap().id, 1);
    }

    #[test]
    fn the_changed_bit_rises_once_per_expiry() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, 10, 0);
        assert_eq!(t.poll(5), (false, false));
        assert_eq!(t.next_unnotified(), 10);
        assert_eq!(t.poll(10), (true, true));
        assert_eq!(t.poll(11), (true, false));
        assert_eq!(
            t.next_unnotified(),
            u64::MAX,
            "reported: a changed wait does not end for it"
        );
        t.find(0, 0, u32::MAX, true, 11);
        assert_eq!(t.poll(11), (false, false));
        assert_eq!(t.poll(20), (true, true));
    }

    #[test]
    fn a_foreign_update_only_touches_a_key_that_is_here() {
        let mut t = Table::new();
        assert!(!t.update(5, WM_TIMER, 1, 0, 10, 0));
        t.set(5, WM_TIMER, 1, 0, 10, 0);
        t.poll(10);
        assert!(t.update(5, WM_TIMER, 1, 3, 50, 10));
        assert_eq!(t.next_due(), 60);
        assert_eq!(t.poll(60), (true, true));
    }

    #[test]
    fn a_huge_period_saturates_instead_of_wrapping() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, u64::MAX, 10);
        assert_eq!(t.next_due(), u64::MAX);
        assert!(t.find(0, 0, u32::MAX, true, u64::MAX).is_some());
    }

    #[test]
    fn take_hands_over_every_timer_with_the_time_left() {
        let mut t = Table::new();
        let now = 1000;
        t.set(5, 0x113, 1, 77, 100, now).unwrap();
        t.set(6, 0x118, 2, 0, 400, now).unwrap();
        // the first is due, the second has time left
        let mut got = [t.take(1200).unwrap(), t.take(1200).unwrap()];
        got.sort_by_key(|x| x.win);
        assert_eq!(
            got[0],
            Taken {
                win: 5,
                msg: 0x113,
                id: 1,
                lparam: 77,
                rate: 100,
                left: 0
            }
        );
        assert_eq!(got[1].left, 200);
        assert_eq!(got[1].rate, 400);
        assert_eq!(t.take(1200), None);
        assert_eq!(t.next_due(), u64::MAX);
        assert!(
            !t.kill(5, 0x113, 1),
            "gone from here: a kill asks the server"
        );
    }

    #[test]
    fn the_zeroed_table_becomes_a_new_one_when_cleared() {
        let mut t = Table::zeroed();
        assert_eq!(t.next_due(), u64::MAX);
        t.clear();
        assert_eq!(t.set(0, 0x113, 0, 0, 10, 0), Some(ID_TOP));
    }

    #[test]
    fn a_rate_of_zero_cannot_divide_by_zero() {
        let mut t = Table::new();
        t.set(5, WM_TIMER, 1, 0, 0, 0);
        assert!(t.find(0, 0, u32::MAX, true, 5).is_some());
    }
}
