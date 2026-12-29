// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-dsound/LICENSE)
// The logic fuzz entry point, shared by fuzz_targets/logic.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
//
// The app-reachable dsound model with no audio device: speaker configurations
// (SetSpeakerConfig, any u32), device channel counts and masks, volume and pan in the ranges
// SetVolume/SetPan accept and amplitudes back to volume, the gain matrix for every channel pair,
// the 3D model over any listener and buffer parameters (floats included), the mixer's timing and
// run-ahead adaptation, and position notifications (any offsets, SetNotificationPositions does
// not check them) for any play position, advance and buffer length.
use vmmate_dsound::logic::*;

struct In<'a>(&'a [u8]);

impl In<'_> {
    fn u8(&mut self) -> u8 {
        let Some((&b, t)) = self.0.split_first() else {
            return 0;
        };
        self.0 = t;
        b
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    fn f32(&mut self) -> f32 {
        let v = self.u32();
        // half the time a plain value, so the model's arithmetic runs on finite inputs
        if v & 1 != 0 {
            f32::from_bits(v)
        } else {
            (v as i32 >> 8) as f32 / 256.0
        }
    }
    fn v3(&mut self) -> Vec3 {
        Vec3::new(self.f32(), self.f32(), self.f32())
    }
}

pub fn run(data: &[u8]) {
    let mut i = In(data);
    let config = match i.u8() % 4 {
        0 => i.u32(),
        1 => speaker_combined(
            [1, 2, 3, 4, 6, 9][usize::from(i.u8() % 6)],
            u32::from(i.u8()),
        ),
        2 => find_speaker_config(Some(i.u32()), u32::from(i.u8() % 10)),
        _ => find_speaker_config(None, 0),
    };
    let sp = Speakers::parse(config);
    assert!(sp.count >= 1 && sp.count <= 6 && sp.num.iter().all(|&n| n < 6));
    let _ = speaker_mask(config);
    let dev_ch = usize::from(i.u8() % 8) + 1;
    let in_ch = usize::from(i.u8() % 10);
    let flags = i.u32();

    let mut vp = VolPan {
        vol: -((i.u32() % 10_001) as i32),
        pan: (i.u32() % 20_001) as i32 - 10_000,
        ..VolPan::default()
    };
    vp.recalc();
    let _ = gains(flags, &vp, in_ch, dev_ch);
    let mut amp = vp;
    for a in amp.amp.iter_mut() {
        *a = u32::from(i.u8()) << (i.u8() % 17);
    }
    amp.from_amp();
    assert!(amp.vol >= DSBVOLUME_MIN && amp.pan >= DSBPAN_LEFT);
    let _ = channel_map(in_ch, dev_ch);

    let l = Listener {
        position: i.v3(),
        velocity: i.v3(),
        front: i.v3(),
        top: i.v3(),
        distance_factor: i.f32(),
        rolloff_factor: i.f32(),
        doppler_factor: i.f32(),
        ..Listener::default()
    };
    let b = Buffer3d {
        position: i.v3(),
        velocity: i.v3(),
        inside_cone: i.u32() % 361,
        outside_cone: i.u32() % 361,
        cone_orientation: i.v3(),
        cone_outside_volume: -((i.u32() % 10_001) as i32),
        min_distance: i.f32(),
        max_distance: i.f32(),
        mode: u32::from(i.u8() % 3),
        ..Buffer3d::default()
    };
    let freq3d = DSBFREQUENCY_MIN + i.u32() % (DSBFREQUENCY_MAX - DSBFREQUENCY_MIN + 1);
    let r = calc_3d(&b, vp.vol, freq3d, flags, &l, &sp, dev_ch, vp);
    if let Some(f) = r.freq {
        assert!(f == freq3d || (DSBFREQUENCY_MIN..=DSBFREQUENCY_MAX).contains(&f));
    }
    let _ = gains(flags | DSBCAPS_CTRL3D, &r.volpan, in_ch, dev_ch);

    let rate = 8000 + i.u32() % 184_001;
    let acbuf = i.u32() % (rate * 2);
    let lat = i64::from(i.u32() % 10_000_000);
    let c = classic_timing(rate, lat, acbuf);
    assert!(c.ac_frames <= acbuf);
    let period = lowlat_period_frames(rate);
    let t = lowlat_timing(rate, period, acbuf);
    let mut track = AheadTrack::default();
    let mut ac = t.ac_frames;
    for _ in 0..usize::from(i.u8()) {
        let (queued, pad) = (i.u32() % (acbuf + 1), i.u32() % (acbuf + 1));
        ac = adapt_ahead(
            ac,
            t.frag_frames,
            t.ac_frames,
            acbuf,
            queued,
            pad,
            &mut track,
        );
        assert!(ac <= acbuf.max(t.ac_frames));
        let _ = grow_ahead(ac, t.frag_frames, acbuf, queued, pad);
    }

    let buflen = match i.u8() % 3 {
        0 => i.u32(),
        1 => DSBSIZE_MIN.max(i.u32() % (1 << 20)),
        _ => DSBSIZE_MAX,
    };
    let mut list: Vec<(u32, usize)> = (0..usize::from(i.u8() % 64))
        .map(|k| {
            (
                if i.u8() < 16 {
                    DSBPN_OFFSETSTOP
                } else {
                    i.u32() % buflen.saturating_add(2)
                },
                k,
            )
        })
        .collect();
    sort_notifies(&mut list);
    let offs: Vec<u32> = list.iter().map(|n| n.0).collect();
    let mut out = Vec::new();
    for _ in 0..8 {
        let (pos, len, stopped) = (i.u32() % buflen.max(1), i.u32(), i.u8() & 1 != 0);
        out.clear();
        check_events(&offs, pos, len, buflen, stopped, &mut out);
        assert!(out.iter().all(|&k| k < offs.len()));
    }
}
