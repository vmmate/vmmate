// SPDX-License-Identifier: GPL-3.0-or-later
// The MCI command script the cue and msf fuzz bodies run on a disc (included by both): every
// time-format conversion, position and play range an app can name, through the device's
// command semantics over a fake player whose clock the input moves.
use vmmate_mcicda::device::{Device, Hwnd, Player, State, mci};
use vmmate_mcicda::disc::{Disc, Segment};
use vmmate_mcicda::msf;

#[derive(Default)]
struct FuzzPlayer {
    plan: Vec<Segment>,
    end: u32,
    notify: Option<Hwnd>,
    at: Option<u32>,
    paused: bool,
    done: bool,
}

impl FuzzPlayer {
    fn advance(&mut self, frames: u32) {
        if let (Some(at), false, false) = (self.at, self.paused, self.done) {
            let n = at.saturating_add(frames);
            if n >= self.end {
                self.at = Some(self.end);
                self.done = true;
                self.notify = None;
            } else {
                self.at = Some(n);
            }
        }
    }
}

impl Player for FuzzPlayer {
    fn start(&mut self, plan: Vec<Segment>, end: u32, notify: Option<Hwnd>) -> Result<(), u32> {
        // the waveOut player starts at the plan's first stretch and reads each segment's track
        assert!(!plan.is_empty(), "play started with an empty plan");
        assert!(
            plan.iter().all(|g| g.frames > 0 && g.audible <= g.frames),
            "bad segment {plan:?}"
        );
        self.at = Some(plan[0].at);
        self.plan = plan;
        self.end = end;
        self.notify = notify;
        self.paused = false;
        self.done = false;
        Ok(())
    }
    fn stop(&mut self) -> (Option<u32>, Option<Hwnd>) {
        self.paused = false;
        self.done = false;
        (self.at.take(), self.notify.take())
    }
    fn pause(&mut self) -> Option<Hwnd> {
        self.paused = true;
        self.notify.take()
    }
    fn resume(&mut self) -> bool {
        std::mem::replace(&mut self.paused, false)
    }
    fn state(&self) -> State {
        match self.at {
            None => State::Idle,
            Some(p) if self.done => State::Done(p),
            Some(p) if self.paused => State::Paused(p),
            Some(p) => State::Playing(p),
        }
    }
    fn set_notify(&mut self, n: Option<Hwnd>) -> Option<Hwnd> {
        std::mem::replace(&mut self.notify, n)
    }
    fn wait(&mut self) {
        let end = self.end;
        self.advance(end);
    }
    fn mute(&mut self, _: bool, _: bool) {}
}

const FLAGS: [u32; 12] = [
    mci::NOTIFY,
    mci::WAIT,
    mci::FROM,
    mci::TO,
    mci::TRACK,
    mci::SEEK_TO_START,
    mci::SEEK_TO_END,
    mci::STATUS_ITEM,
    mci::STATUS_START,
    mci::SET_TIME_FORMAT,
    mci::SET_AUDIO,
    mci::SET_ON,
];

/// The disc's own invariants, then up to 64 commands from the script bytes (an op byte, a flag
/// byte and two u32 LE values each).
fn mci_script(disc: Disc, script: &[u8]) {
    assert!(!disc.tracks.is_empty() && disc.tracks.len() <= 99);
    assert!(disc.first() <= disc.last() && disc.last() < disc.leadout);
    let _ = (disc.id(), disc.length(), disc.start_of_audio());
    for n in 0..=disc.count() + 1 {
        let _ = (disc.track(n), disc.track_len(n));
    }
    let mut dev = Device::new(disc, FuzzPlayer::default());
    let (first, last) = (dev.disc.first(), dev.disc.last());
    let interesting = |v: u32, k: u8| match k % 8 {
        0 => v,
        1 => msf::to_msf(v % (last + 2)),
        2 => msf::to_tmsf(v & 0xff, v >> 8),
        3 => msf::pos_to_ms(v % (last + 2)),
        4 => last,
        5 => last.wrapping_add(1),
        6 => u32::MAX,
        _ => first,
    };
    for c in script.as_chunks::<10>().0.iter().take(64) {
        let (op, fb) = (c[0], c[1]);
        let flags = FLAGS
            .iter()
            .enumerate()
            .filter(|(i, _)| fb >> (i % 8) & 1 != 0 && (*i < 8) == (op & 0x80 == 0))
            .fold(0, |f, (_, &b)| f | b);
        let a = interesting(u32::from_le_bytes([c[2], c[3], c[4], c[5]]), op >> 3);
        let b = interesting(u32::from_le_bytes([c[6], c[7], c[8], c[9]]), op >> 5);
        let cb: Hwnd = 0x42;
        match op % 10 {
            0 => {
                let _ = dev.play(flags, a, b, cb);
            }
            1 => {
                let _ = dev.seek(flags, a, cb);
            }
            2 => {
                let _ = dev.stop(flags, cb);
            }
            3 => {
                let _ = dev.pause(flags, cb);
            }
            4 => {
                let _ = dev.resume(flags, cb);
            }
            5 => {
                let item =
                    [1, 2, 3, 4, 5, 6, 7, 8, mci::CDA_STATUS_TYPE_TRACK, a][usize::from(c[2] % 10)];
                let _ = dev.status(
                    flags | (mci::STATUS_ITEM * u32::from(c[3] & 1)),
                    item,
                    b,
                    cb,
                );
            }
            6 => {
                let fmt = [
                    msf::TimeFormat::MILLISECONDS,
                    msf::TimeFormat::MSF,
                    msf::TimeFormat::TMSF,
                    a,
                ][usize::from(c[2] % 4)];
                let _ = dev.set(flags | mci::SET_TIME_FORMAT, fmt, b % 4, cb);
            }
            7 => {
                let _ = dev.info(u32::from(fb) << 8, cb);
                let _ = dev.caps(flags | mci::GETDEVCAPS_ITEM, a % 12, cb);
            }
            8 => dev.player.advance(a),
            _ => {
                let _ = dev.close(flags, cb);
            }
        }
        let (pos, _) = dev.position();
        let _ = dev.disc.track_at(pos);
        dev.out.clear();
    }
}
