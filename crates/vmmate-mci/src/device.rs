//! What each MCI command does on a CD audio device, from Microsoft's MCI command reference
//! (MCI_PLAY, MCI_SEEK, MCI_STOP, MCI_PAUSE, MCI_RESUME, MCI_STATUS, MCI_SET, MCI_INFO,
//! MCI_GETDEVCAPS) and the observable behaviour Windows' own CD audio device shows in Wine's
//! winmm:mcicda test. Playback itself is a [`Player`] (waveOut on Windows, a fake in tests).
//!
//! Notifications: a device has at most one pending notification, the one of a running play.
//! A play that ends by itself posts MCI_NOTIFY_SUCCESSFUL to it (the player does); a command
//! that ends the play (stop, pause, seek, another play, close) posts MCI_NOTIFY_ABORTED; any
//! other command with MCI_NOTIFY first posts MCI_NOTIFY_SUPERSEDED to it.

use crate::disc::{Disc, Segment};
use crate::msf::{self, TimeFormat};

pub type Hwnd = usize;

pub mod mci {
    //! mmsystem.h / mmddk.h values.
    pub const NOTIFY: u32 = 0x1;
    pub const WAIT: u32 = 0x2;
    pub const FROM: u32 = 0x4;
    pub const TO: u32 = 0x8;
    pub const TRACK: u32 = 0x10;

    pub const NOTIFY_SUCCESSFUL: u16 = 1;
    pub const NOTIFY_SUPERSEDED: u16 = 2;
    pub const NOTIFY_ABORTED: u16 = 4;

    pub const OPEN_ELEMENT: u32 = 0x200;
    pub const OPEN_ELEMENT_ID: u32 = 0x800;

    pub const SEEK_TO_START: u32 = 0x100;
    pub const SEEK_TO_END: u32 = 0x200;

    pub const STATUS_ITEM: u32 = 0x100;
    pub const STATUS_START: u32 = 0x200;
    pub const STATUS_LENGTH: u32 = 1;
    pub const STATUS_POSITION: u32 = 2;
    pub const STATUS_NUMBER_OF_TRACKS: u32 = 3;
    pub const STATUS_MODE: u32 = 4;
    pub const STATUS_MEDIA_PRESENT: u32 = 5;
    pub const STATUS_TIME_FORMAT: u32 = 6;
    pub const STATUS_READY: u32 = 7;
    pub const STATUS_CURRENT_TRACK: u32 = 8;
    pub const CDA_STATUS_TYPE_TRACK: u32 = 0x4001;
    pub const CDA_TRACK_AUDIO: u32 = 1088;
    pub const CDA_TRACK_OTHER: u32 = 1089;

    pub const INFO_PRODUCT: u32 = 0x100;
    pub const INFO_FILE: u32 = 0x200;
    pub const INFO_MEDIA_UPC: u32 = 0x400;
    pub const INFO_MEDIA_IDENTITY: u32 = 0x800;
    pub const INFO_NAME: u32 = 0x1000;
    pub const INFO_COPYRIGHT: u32 = 0x2000;

    pub const GETDEVCAPS_ITEM: u32 = 0x100;
    pub const GETDEVCAPS_CAN_RECORD: u32 = 1;
    pub const GETDEVCAPS_HAS_AUDIO: u32 = 2;
    pub const GETDEVCAPS_HAS_VIDEO: u32 = 3;
    pub const GETDEVCAPS_DEVICE_TYPE: u32 = 4;
    pub const GETDEVCAPS_USES_FILES: u32 = 5;
    pub const GETDEVCAPS_COMPOUND_DEVICE: u32 = 6;
    pub const GETDEVCAPS_CAN_EJECT: u32 = 7;
    pub const GETDEVCAPS_CAN_PLAY: u32 = 8;
    pub const GETDEVCAPS_CAN_SAVE: u32 = 9;

    pub const SET_DOOR_OPEN: u32 = 0x100;
    pub const SET_DOOR_CLOSED: u32 = 0x200;
    pub const SET_TIME_FORMAT: u32 = 0x400;
    pub const SET_AUDIO: u32 = 0x800;
    pub const SET_VIDEO: u32 = 0x1000;
    pub const SET_ON: u32 = 0x2000;
    pub const SET_OFF: u32 = 0x4000;

    pub const STRING_OFFSET: u32 = 512;
    pub const DEVTYPE_CD_AUDIO: u32 = STRING_OFFSET + 4;
    pub const MODE_STOP: u32 = STRING_OFFSET + 13;
    pub const MODE_PLAY: u32 = STRING_OFFSET + 14;
    pub const FALSE: u32 = STRING_OFFSET + 19;
    pub const TRUE: u32 = STRING_OFFSET + 20;
    pub const FORMAT_RETURN_BASE: u32 = STRING_OFFSET + 21;

    pub const RESOURCE_RETURNED: u32 = 0x0001_0000;
    pub const COLONIZED3_RETURN: u32 = 0x0002_0000;
    pub const COLONIZED4_RETURN: u32 = 0x0004_0000;
    pub const RESOURCE_DRIVER: u32 = 0x0010_0000;

    pub const ERR_BASE: u32 = 256;
    pub const ERR_HARDWARE: u32 = ERR_BASE + 6;
    pub const ERR_OUT_OF_MEMORY: u32 = ERR_BASE + 8;
    pub const ERR_PARAM_OVERFLOW: u32 = ERR_BASE + 12;
    pub const ERR_MISSING_PARAMETER: u32 = ERR_BASE + 17;
    pub const ERR_UNSUPPORTED_FUNCTION: u32 = ERR_BASE + 18;
    pub const ERR_UNRECOGNIZED_COMMAND: u32 = ERR_BASE + 5;
    pub const ERR_OUTOFRANGE: u32 = ERR_BASE + 26;
    pub const ERR_FLAGS_NOT_COMPATIBLE: u32 = ERR_BASE + 28;
    pub const ERR_BAD_TIME_FORMAT: u32 = ERR_BASE + 37;
    pub const ERR_INVALID_FILE: u32 = ERR_BASE + 40;
    pub const ERR_NULL_PARAMETER_BLOCK: u32 = ERR_BASE + 41;
    pub const ERR_NO_IDENTITY: u32 = ERR_BASE + 94;

    pub const fn resource(value: u32, string: u32) -> u32 {
        (value & 0xffff) | string << 16
    }
}

/// What a player is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing started (or stopped): the device's own position holds.
    Idle,
    Playing(u32),
    Paused(u32),
    /// The play reached its end at this position.
    Done(u32),
}

/// Audio output for one open device.
pub trait Player {
    /// Plays `plan` (non-empty, in order) and ends at `end`; `notify` is the play's pending
    /// notification, which the player posts MCI_NOTIFY_SUCCESSFUL to when it ends by itself.
    fn start(&mut self, plan: Vec<Segment>, end: u32, notify: Option<Hwnd>) -> Result<(), u32>;
    /// Stops; the position reached, and the pending notification (not posted).
    fn stop(&mut self) -> (Option<u32>, Option<Hwnd>);
    /// Pauses a running play; its pending notification (not posted).
    fn pause(&mut self) -> Option<Hwnd>;
    /// Resumes a paused play.
    fn resume(&mut self) -> bool;
    fn state(&self) -> State;
    /// Replaces the pending notification; the old one (not posted).
    fn set_notify(&mut self, notify: Option<Hwnd>) -> Option<Hwnd>;
    /// Blocks until the play ends or is stopped.
    fn wait(&mut self);
    fn mute(&mut self, left: bool, right: bool);
}

/// One open CD audio device.
pub struct Device<P: Player> {
    pub disc: Disc,
    pub fmt: TimeFormat,
    pos: u32,
    pub player: P,
    muted: (bool, bool),
    /// Notifications to post (window, status), in order; the caller drains it.
    pub out: Vec<(Hwnd, u16)>,
}

type R<T> = Result<T, u32>;

impl<P: Player> Device<P> {
    pub fn new(disc: Disc, player: P) -> Self {
        let pos = disc.first();
        Device {
            disc,
            fmt: TimeFormat::Msf,
            pos,
            player,
            muted: (false, false),
            out: vec![],
        }
    }

    /// The current position (and whether a play is running and not paused).
    pub fn position(&mut self) -> (u32, bool) {
        match self.player.state() {
            State::Idle => (self.pos, false),
            State::Playing(p) => (p, true),
            State::Paused(p) | State::Done(p) => {
                self.pos = p;
                (p, false)
            }
        }
    }

    fn abort(&mut self) {
        let (at, n) = self.player.stop();
        if let Some(at) = at {
            self.pos = at;
        }
        if let Some(h) = n {
            self.out.push((h, mci::NOTIFY_ABORTED));
        }
    }

    /// A successful command's own notification (MCI_NOTIFY): the pending one is superseded.
    fn done(&mut self, flags: u32, cb: Hwnd) -> u32 {
        if flags & mci::NOTIFY != 0 {
            if let Some(h) = self.player.set_notify(None) {
                self.out.push((h, mci::NOTIFY_SUPERSEDED));
            }
            self.out.push((cb, mci::NOTIFY_SUCCESSFUL));
        }
        0
    }

    /// A position given in the current time format, if it is one on this disc.
    fn abs(&self, v: u32) -> R<u32> {
        let p = match self.fmt {
            TimeFormat::Msf => msf::from_msf(v),
            TimeFormat::Ms => Some(msf::ms_to_frames(v)),
            TimeFormat::Tmsf => msf::from_tmsf(v)
                .and_then(|(t, off)| self.disc.track(t).map(|tr| tr.start.saturating_add(off))),
        };
        p.filter(|&p| self.disc.valid(p)).ok_or(mci::ERR_OUTOFRANGE)
    }

    /// A position in the current time format, with the return flags winmm formats it by.
    fn pos_value(&self, p: u32) -> (u32, u32) {
        match self.fmt {
            TimeFormat::Msf => (msf::to_msf(p), mci::COLONIZED3_RETURN),
            TimeFormat::Ms => (msf::pos_to_ms(p), 0),
            TimeFormat::Tmsf => {
                let t = self.disc.track_at(p);
                let off = p.saturating_sub(self.disc.track(t).map_or(p, |tr| tr.start));
                (msf::to_tmsf(t, off), mci::COLONIZED4_RETURN)
            }
        }
    }

    /// A length: MSF in both MSF and TMSF (a length has no track).
    fn len_value(&self, frames: u32) -> (u32, u32) {
        match self.fmt {
            TimeFormat::Ms => (msf::len_to_ms(frames), 0),
            _ => (msf::to_msf(frames), mci::COLONIZED3_RETURN),
        }
    }

    pub fn open(&mut self, flags: u32, element: Option<&[u16]>, cb: Hwnd) -> u32 {
        if flags & mci::OPEN_ELEMENT != 0 && flags & mci::OPEN_ELEMENT_ID == 0 {
            // a drive, "X:" (Windows refuses "X:\" too)
            let ok = element.is_some_and(|e| {
                e.len() == 2
                    && e[1] == u16::from(b':')
                    && (e[0] as u8 as char).is_ascii_alphabetic()
                    && e[0] < 0x80
            });
            if !ok {
                return mci::ERR_INVALID_FILE;
            }
        }
        self.done(flags, cb)
    }

    pub fn close(&mut self, flags: u32, cb: Hwnd) -> u32 {
        self.abort();
        self.done(flags, cb)
    }

    pub fn play(&mut self, flags: u32, from: u32, to: u32, cb: Hwnd) -> u32 {
        let (cur, playing) = self.position();
        let from_v = if flags & mci::FROM != 0 {
            self.abs(from)
        } else {
            Ok(cur)
        };
        let to_v = if flags & mci::TO != 0 {
            self.abs(to)
        } else {
            Ok(self.disc.last())
        };
        let (from, to) = match (from_v, to_v) {
            (Ok(f), Ok(t)) if f <= t => (f, t),
            (Err(e), _) | (_, Err(e)) => return e,
            _ => return mci::ERR_OUTOFRANGE,
        };
        let notify = (flags & mci::NOTIFY != 0).then_some(cb);
        // "play" alone while playing goes on playing; while paused it resumes
        if flags & (mci::FROM | mci::TO) == 0 {
            let paused = matches!(self.player.state(), State::Paused(_));
            if playing || (paused && self.player.resume()) {
                // a new notification supersedes the pending one; without one it stays pending
                if notify.is_some()
                    && let Some(old) = self.player.set_notify(notify)
                {
                    self.out.push((old, mci::NOTIFY_SUPERSEDED));
                }
                if flags & mci::WAIT != 0 {
                    self.player.wait();
                }
                return 0;
            }
        }
        self.abort();
        self.pos = from;
        let plan = self.disc.plan(from, to);
        if plan.is_empty() {
            // data tracks only: nothing plays, the command succeeds
            if let Some(cb) = notify {
                self.out.push((cb, mci::NOTIFY_SUCCESSFUL));
            }
            return 0;
        }
        if let Err(e) = self.player.start(plan, to, notify) {
            return e;
        }
        self.player.mute(self.muted.0, self.muted.1);
        if flags & mci::WAIT != 0 {
            self.player.wait();
        }
        0
    }

    pub fn seek(&mut self, flags: u32, to: u32, cb: Hwnd) -> u32 {
        let n = [mci::SEEK_TO_START, mci::SEEK_TO_END, mci::TO]
            .iter()
            .filter(|&&f| flags & f != 0)
            .count();
        if n == 0 {
            return mci::ERR_MISSING_PARAMETER;
        }
        if n > 1 {
            return mci::ERR_FLAGS_NOT_COMPATIBLE;
        }
        let at = if flags & mci::SEEK_TO_START != 0 {
            self.disc.start_of_audio()
        } else if flags & mci::SEEK_TO_END != 0 {
            self.disc.last()
        } else {
            match self.abs(to) {
                Ok(p) => p,
                Err(e) => return e,
            }
        };
        self.abort();
        self.pos = at;
        self.done(flags, cb)
    }

    pub fn stop(&mut self, flags: u32, cb: Hwnd) -> u32 {
        self.abort();
        self.done(flags, cb)
    }

    pub fn pause(&mut self, flags: u32, cb: Hwnd) -> u32 {
        if let State::Playing(_) = self.player.state()
            && let Some(h) = self.player.pause()
        {
            self.out.push((h, mci::NOTIFY_ABORTED));
        }
        self.done(flags, cb)
    }

    pub fn resume(&mut self, flags: u32, cb: Hwnd) -> u32 {
        if !matches!(self.player.state(), State::Paused(_)) || !self.player.resume() {
            return mci::ERR_HARDWARE;
        }
        self.done(flags, cb)
    }

    /// MCI_STATUS: (dwReturn, return flags).
    pub fn status(&mut self, flags: u32, item: u32, track: u32, cb: Hwnd) -> R<(u32, u32)> {
        if flags & mci::STATUS_ITEM == 0 {
            return Err(mci::ERR_MISSING_PARAMETER);
        }
        let has_track = flags & mci::TRACK != 0;
        if has_track && flags & mci::STATUS_START != 0 {
            return Err(mci::ERR_FLAGS_NOT_COMPATIBLE);
        }
        let tr = |d: &Disc| {
            if has_track {
                d.track(track)
                    .map(|_| track)
                    .ok_or(mci::ERR_OUTOFRANGE)
                    .map(Some)
            } else {
                Ok(None)
            }
        };
        let (pos, playing) = self.position();
        let boolean = |b: bool| {
            (
                mci::resource(u32::from(b), if b { mci::TRUE } else { mci::FALSE }),
                mci::RESOURCE_RETURNED,
            )
        };
        let v = match item {
            mci::STATUS_LENGTH => match tr(&self.disc)? {
                Some(n) => self.len_value(self.disc.track_len(n).unwrap_or(0)),
                None => self.len_value(self.disc.length()),
            },
            mci::STATUS_POSITION => {
                if flags & mci::STATUS_START != 0 {
                    self.pos_value(self.disc.first())
                } else {
                    match tr(&self.disc)? {
                        Some(n) => self.pos_value(self.disc.track(n).map_or(pos, |t| t.start)),
                        None => self.pos_value(pos),
                    }
                }
            }
            mci::STATUS_NUMBER_OF_TRACKS => (self.disc.count(), 0),
            mci::STATUS_MODE => {
                // a paused CD reads as stopped (it still resumes), as Windows' device reports it
                let m = if playing {
                    mci::MODE_PLAY
                } else {
                    mci::MODE_STOP
                };
                (mci::resource(m, m), mci::RESOURCE_RETURNED)
            }
            mci::STATUS_MEDIA_PRESENT | mci::STATUS_READY => boolean(true),
            mci::STATUS_TIME_FORMAT => {
                let f = self.fmt.mci();
                (
                    mci::resource(f, mci::FORMAT_RETURN_BASE + f),
                    mci::RESOURCE_RETURNED,
                )
            }
            mci::STATUS_CURRENT_TRACK => (self.disc.track_at(pos), 0),
            mci::CDA_STATUS_TYPE_TRACK => {
                let n = tr(&self.disc)?.ok_or(mci::ERR_MISSING_PARAMETER)?;
                let t = if self.disc.track(n).is_some_and(|t| t.audio()) {
                    mci::CDA_TRACK_AUDIO
                } else {
                    mci::CDA_TRACK_OTHER
                };
                (
                    mci::resource(t, t),
                    mci::RESOURCE_RETURNED | mci::RESOURCE_DRIVER,
                )
            }
            _ => return Err(mci::ERR_UNSUPPORTED_FUNCTION),
        };
        self.done(flags, cb);
        Ok(v)
    }

    pub fn set(&mut self, flags: u32, time_format: u32, audio: u32, cb: Hwnd) -> u32 {
        let any = mci::SET_DOOR_OPEN
            | mci::SET_DOOR_CLOSED
            | mci::SET_TIME_FORMAT
            | mci::SET_AUDIO
            | mci::SET_VIDEO;
        if flags & any == 0 {
            return mci::ERR_MISSING_PARAMETER;
        }
        if flags & mci::SET_DOOR_OPEN != 0 && flags & mci::SET_DOOR_CLOSED != 0 {
            return mci::ERR_FLAGS_NOT_COMPATIBLE;
        }
        let fmt = if flags & mci::SET_TIME_FORMAT != 0 {
            match TimeFormat::from_mci(time_format) {
                Some(f) => Some(f),
                None => return mci::ERR_BAD_TIME_FORMAT,
            }
        } else {
            None
        };
        let on_off = flags & (mci::SET_ON | mci::SET_OFF);
        if flags & mci::SET_AUDIO != 0 {
            if on_off == mci::SET_ON | mci::SET_OFF {
                return mci::ERR_FLAGS_NOT_COMPATIBLE;
            }
            if on_off == 0 {
                return mci::ERR_MISSING_PARAMETER;
            }
            if audio > 2 {
                return mci::ERR_OUTOFRANGE;
            }
        }
        if let Some(f) = fmt {
            self.fmt = f;
        }
        if flags & mci::SET_AUDIO != 0 {
            let off = on_off == mci::SET_OFF;
            if audio != 2 {
                self.muted.0 = off;
            }
            if audio != 1 {
                self.muted.1 = off;
            }
            self.player.mute(self.muted.0, self.muted.1);
        }
        if flags & mci::SET_DOOR_OPEN != 0 {
            self.abort();
        }
        self.done(flags, cb)
    }

    /// MCI_INFO: the string to return.
    pub fn info(&mut self, flags: u32, cb: Hwnd) -> R<String> {
        let s = if flags & mci::INFO_PRODUCT != 0 {
            "CD Audio".to_string()
        } else if flags & mci::INFO_MEDIA_UPC != 0 {
            return Err(mci::ERR_NO_IDENTITY);
        } else if flags & mci::INFO_MEDIA_IDENTITY != 0 {
            format!("{:08X}", self.disc.id())
        } else if flags & (mci::INFO_FILE | mci::INFO_NAME | mci::INFO_COPYRIGHT) != 0 {
            return Err(mci::ERR_UNSUPPORTED_FUNCTION);
        } else {
            return Err(mci::ERR_MISSING_PARAMETER);
        };
        self.done(flags, cb);
        Ok(s)
    }

    /// MCI_GETDEVCAPS: (dwReturn, return flags).
    pub fn caps(&mut self, flags: u32, item: u32, cb: Hwnd) -> R<(u32, u32)> {
        if flags & mci::GETDEVCAPS_ITEM == 0 {
            return Err(mci::ERR_MISSING_PARAMETER);
        }
        let b = match item {
            mci::GETDEVCAPS_CAN_RECORD
            | mci::GETDEVCAPS_HAS_VIDEO
            | mci::GETDEVCAPS_USES_FILES
            | mci::GETDEVCAPS_COMPOUND_DEVICE
            | mci::GETDEVCAPS_CAN_SAVE => false,
            mci::GETDEVCAPS_HAS_AUDIO | mci::GETDEVCAPS_CAN_EJECT | mci::GETDEVCAPS_CAN_PLAY => {
                true
            }
            mci::GETDEVCAPS_DEVICE_TYPE => {
                self.done(flags, cb);
                return Ok((
                    mci::resource(mci::DEVTYPE_CD_AUDIO, mci::DEVTYPE_CD_AUDIO),
                    mci::RESOURCE_RETURNED,
                ));
            }
            _ => return Err(mci::ERR_UNSUPPORTED_FUNCTION),
        };
        self.done(flags, cb);
        Ok((
            mci::resource(u32::from(b), if b { mci::TRUE } else { mci::FALSE }),
            mci::RESOURCE_RETURNED,
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::disc::{FileKind, Media};
    use mci::*;
    use std::path::PathBuf;

    /// A player whose clock the test moves.
    #[derive(Default)]
    pub struct Fake {
        pub plan: Vec<Segment>,
        pub end: u32,
        pub notify: Option<Hwnd>,
        pub at: Option<u32>,
        pub paused: bool,
        pub done: bool,
        pub posted: Vec<(Hwnd, u16)>,
        pub mute: (bool, bool),
    }

    impl Fake {
        /// Moves the play `frames` on; at its end it posts its notification.
        pub fn advance(&mut self, frames: u32) {
            if let (Some(at), false, false) = (self.at, self.paused, self.done) {
                let n = at + frames;
                if n >= self.end {
                    self.at = Some(self.end);
                    self.done = true;
                    if let Some(h) = self.notify.take() {
                        self.posted.push((h, NOTIFY_SUCCESSFUL));
                    }
                } else {
                    self.at = Some(n);
                }
            }
        }
    }

    impl Player for Fake {
        fn start(&mut self, plan: Vec<Segment>, end: u32, notify: Option<Hwnd>) -> Result<(), u32> {
            self.at = Some(plan[0].at);
            self.plan = plan;
            self.end = end;
            self.notify = notify;
            self.paused = false;
            self.done = false;
            Ok(())
        }
        fn stop(&mut self) -> (Option<u32>, Option<Hwnd>) {
            let at = self.at.take();
            self.paused = false;
            self.done = false;
            (at, self.notify.take())
        }
        fn pause(&mut self) -> Option<Hwnd> {
            self.paused = true;
            self.notify.take()
        }
        fn resume(&mut self) -> bool {
            let was = self.paused;
            self.paused = false;
            was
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
        fn mute(&mut self, l: bool, r: bool) {
            self.mute = (l, r);
        }
    }

    fn audio() -> Media {
        Media::Audio {
            file: PathBuf::from("t.wav"),
            kind: FileKind::Wav,
            start: 0,
            held: u64::MAX,
        }
    }

    /// data 60 s, audio 10 s, audio 20 s
    pub fn dev() -> Device<Fake> {
        let d =
            Disc::from_lengths(vec![(4500, Media::Data), (750, audio()), (1500, audio())]).unwrap();
        Device::new(d, Fake::default())
    }

    const W: Hwnd = 0x42;

    #[test]
    fn initial_status() {
        let mut d = dev();
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_TIME_FORMAT, 0, 0),
            Ok((resource(2, FORMAT_RETURN_BASE + 2), RESOURCE_RETURNED))
        );
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_POSITION, 0, 0),
            Ok((2 << 8, COLONIZED3_RETURN))
        );
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_MODE, 0, 0),
            Ok((resource(MODE_STOP, MODE_STOP), RESOURCE_RETURNED))
        );
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_NUMBER_OF_TRACKS, 0, 0),
            Ok((3, 0))
        );
        assert_eq!(
            d.status(STATUS_ITEM | STATUS_START | TRACK, STATUS_POSITION, 1, 0),
            Err(ERR_FLAGS_NOT_COMPATIBLE)
        );
        assert_eq!(d.status(NOTIFY | WAIT, 0, 0, 0), Err(ERR_MISSING_PARAMETER));
        assert_eq!(
            d.status(STATUS_ITEM, CDA_STATUS_TYPE_TRACK, 0, 0),
            Err(ERR_MISSING_PARAMETER)
        );
        assert_eq!(
            d.status(STATUS_ITEM | TRACK, CDA_STATUS_TYPE_TRACK, 1, 0)
                .unwrap()
                .0
                & 0xffff,
            CDA_TRACK_OTHER
        );
        assert_eq!(
            d.status(STATUS_ITEM | TRACK, CDA_STATUS_TYPE_TRACK, 3, 0)
                .unwrap()
                .0
                & 0xffff,
            CDA_TRACK_AUDIO
        );
        assert_eq!(
            d.status(STATUS_ITEM | TRACK, CDA_STATUS_TYPE_TRACK, 4, 0),
            Err(ERR_OUTOFRANGE)
        );
        assert_eq!(
            d.status(STATUS_ITEM, 0x99, 0, 0),
            Err(ERR_UNSUPPORTED_FUNCTION)
        );
        assert_eq!(
            d.caps(GETDEVCAPS_ITEM, 0x4001, 0),
            Err(ERR_UNSUPPORTED_FUNCTION)
        );
        assert_eq!(
            d.caps(GETDEVCAPS_ITEM, GETDEVCAPS_DEVICE_TYPE, 0)
                .unwrap()
                .0
                & 0xffff,
            DEVTYPE_CD_AUDIO
        );
        assert_eq!(d.set(SET_TIME_FORMAT, 1, 0, 0), ERR_BAD_TIME_FORMAT);
        assert_eq!(d.set(SET_TIME_FORMAT, 0, 0, 0), 0);
        // 00:02:00 in milliseconds
        assert_eq!(
            d.status(STATUS_ITEM | STATUS_START, STATUS_POSITION, 0, 0),
            Ok((2001, 0))
        );
        assert!(d.out.is_empty());
    }

    #[test]
    fn play_ranges() {
        let mut d = dev();
        // to before from, and before the first track
        assert_eq!(d.play(FROM | TO, 2 << 8, 1 << 8, W), ERR_OUTOFRANGE);
        assert_eq!(d.resume(0, 0), ERR_HARDWARE);
        assert_eq!(d.seek(WAIT, 0, 0), ERR_MISSING_PARAMETER);
        assert_eq!(
            d.seek(SEEK_TO_START | SEEK_TO_END, 0, 0),
            ERR_FLAGS_NOT_COMPATIBLE
        );
        assert_eq!(d.seek(SEEK_TO_START | NOTIFY, 0, W), 0);
        assert_eq!(d.out, vec![(W, NOTIFY_SUCCESSFUL)]);
        d.out.clear();
        // seek to start skips the data track
        assert_eq!(d.position().0, 4650);
        // a play of the data track alone: succeeds, nothing plays
        assert_eq!(d.play(FROM | TO, 2 << 8, msf::to_msf(4500), 0), 0);
        assert_eq!(d.player.state(), State::Idle);
        // the last track's position + length is a valid seek target, one more frame is not
        let last = 5400 + 1499;
        assert_eq!(d.seek(TO, msf::to_msf(last), 0), 0);
        assert_eq!(d.seek(TO, msf::to_msf(last + 1), 0), ERR_OUTOFRANGE);
        d.set(SET_TIME_FORMAT, TimeFormat::TMSF, 0, 0);
        assert_eq!(d.play(FROM | TO, msf::to_tmsf(3, 75), 1, 0), ERR_OUTOFRANGE);
        assert_eq!(d.play(FROM | TO, 2, 3, 0), 0);
        assert_eq!(
            d.player.plan,
            vec![Segment {
                track: 1,
                at: 4650,
                frames: 750,
                file_frame: 0,
                audible: 750
            }]
        );
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_POSITION, 0, 0),
            Ok((2, COLONIZED4_RETURN))
        );
        // lengths stay MSF in TMSF
        assert_eq!(
            d.status(STATUS_ITEM | TRACK, STATUS_LENGTH, 3, 0),
            Ok((msf::to_msf(1499), COLONIZED3_RETURN))
        );
        assert_eq!(d.play(FROM, 9, 0, 0), ERR_OUTOFRANGE);
    }

    #[test]
    fn notifications() {
        let mut d = dev();
        d.set(SET_TIME_FORMAT, TimeFormat::TMSF, 0, 0);
        // play, pause (aborts), resume, play alone (goes on), stop
        assert_eq!(d.play(FROM | NOTIFY, 2, 0, W), 0);
        d.player.advance(100);
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_MODE, 0, 0).unwrap().0 & 0xffff,
            MODE_PLAY
        );
        assert_eq!(d.pause(0, 0), 0);
        assert_eq!(d.out, vec![(W, NOTIFY_ABORTED)]);
        d.out.clear();
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_MODE, 0, 0).unwrap().0 & 0xffff,
            MODE_STOP
        );
        assert_eq!(d.resume(0, 0), 0);
        assert_eq!(d.play(0, 0, 0, 0), 0);
        assert_eq!(d.player.state(), State::Playing(4750));
        assert_eq!(d.stop(NOTIFY, W), 0);
        assert_eq!(d.out, vec![(W, NOTIFY_SUCCESSFUL)]);
        d.out.clear();
        assert_eq!(d.position(), (4750, false));
        // a seek aborts a play
        d.play(FROM | NOTIFY, 2, 0, W);
        d.seek(TO, 1, 0);
        assert_eq!(d.out, vec![(W, NOTIFY_ABORTED)]);
        assert_eq!(d.position(), (150, false));
        d.out.clear();
        // a play that ends by itself notifies success (the player posts it)
        d.play(FROM | TO | NOTIFY, 2, 2 | 21 << 24, W);
        d.player.advance(30);
        assert_eq!(d.player.posted, vec![(W, NOTIFY_SUCCESSFUL)]);
        assert_eq!(d.position(), (4671, false));
        // a command with notify supersedes a running play's
        d.play(FROM | NOTIFY, 2, 0, 7);
        d.status(STATUS_ITEM | NOTIFY, STATUS_MODE, 0, W).unwrap();
        assert_eq!(d.out, vec![(7, NOTIFY_SUPERSEDED), (W, NOTIFY_SUCCESSFUL)]);
        d.out.clear();
        // a new play aborts the old one; close aborts
        d.play(FROM | NOTIFY, 2, 0, 8);
        d.play(FROM | NOTIFY, 3, 0, 9);
        d.close(0, 0);
        assert_eq!(d.out, vec![(8, NOTIFY_ABORTED), (9, NOTIFY_ABORTED)]);
    }

    #[test]
    fn current_track_and_wait() {
        let mut d = dev();
        d.set(SET_TIME_FORMAT, TimeFormat::TMSF, 0, 0);
        assert_eq!(d.play(FROM | TO | WAIT, 3, msf::to_tmsf(3, 1499), 0), 0);
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_CURRENT_TRACK, 0, 0),
            Ok((3, 0))
        );
        assert_eq!(
            d.status(STATUS_ITEM, STATUS_MODE, 0, 0).unwrap().0 & 0xffff,
            MODE_STOP
        );
    }

    #[test]
    fn info_open_and_set() {
        let mut d = dev();
        assert_eq!(
            d.info(INFO_PRODUCT | INFO_MEDIA_IDENTITY, 0).unwrap(),
            "CD Audio"
        );
        assert_eq!(d.info(INFO_MEDIA_UPC, 0), Err(ERR_NO_IDENTITY));
        assert_eq!(d.info(INFO_MEDIA_IDENTITY, 0).unwrap().len(), 8);
        assert_eq!(d.info(0, 0), Err(ERR_MISSING_PARAMETER));
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(d.open(OPEN_ELEMENT, Some(&w("d:")), 0), 0);
        assert_eq!(d.open(OPEN_ELEMENT, Some(&w("d:\\")), 0), ERR_INVALID_FILE);
        assert_eq!(d.open(OPEN_ELEMENT, Some(&w("\\")), 0), ERR_INVALID_FILE);
        assert_eq!(d.open(OPEN_ELEMENT, None, 0), ERR_INVALID_FILE);
        assert_eq!(d.set(0, 0, 0, 0), ERR_MISSING_PARAMETER);
        assert_eq!(
            d.set(SET_AUDIO | SET_ON | SET_OFF, 0, 0, 0),
            ERR_FLAGS_NOT_COMPATIBLE
        );
        assert_eq!(d.set(SET_AUDIO | SET_OFF, 0, 1, 0), 0);
        assert_eq!(d.muted, (true, false));
        assert_eq!(d.set(SET_VIDEO | SET_ON, 0, 0, 0), 0);
        assert_eq!(
            d.set(SET_DOOR_OPEN | SET_DOOR_CLOSED, 0, 0, 0),
            ERR_FLAGS_NOT_COMPATIBLE
        );
    }
}
