use super::*;

fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |k| {
        pairs
            .iter()
            .find(|(n, _)| *n == k)
            .map(|(_, v)| v.to_string())
    }
}

const P60: u64 = 16_666_667;

fn disp(grid: Grid, panel: Panel, max_hz: u32) -> Display {
    Display {
        grid,
        panel,
        max_hz,
    }
}

fn grid60() -> Grid {
    Grid {
        period_ns: P60,
        last_ns: 1_000_000_000,
    }
}

#[test]
fn fg_switches_are_off_unless_named() {
    assert_eq!(Fg::from_lookup(lookup(&[])), Fg::default());
    assert_eq!(Fg::current(), Fg::default(), "the test process sets none");
    assert_eq!(Fg::default().label(), "");
    let off = Fg::from_lookup(lookup(&[
        (ENV_DEPTH, "flat"),
        (ENV_LATENCY, "0"),
        (ENV_CAP, ""),
        (ENV_HUD, "yes"),
        (ENV_PANEL, "fixed"),
    ]));
    assert_eq!(off, Fg::default());
    let on = Fg::from_lookup(lookup(&[
        (ENV_DEPTH, " Auto "),
        (ENV_LATENCY, "jit"),
        (ENV_CAP, "1"),
        (ENV_HUD, "keep"),
        (ENV_PANEL, "VRR"),
    ]));
    assert_eq!(
        on,
        Fg {
            depth_auto: true,
            jit: true,
            cap: true,
            hud_keep: true,
            panel: Panel::Variable
        }
    );
    assert_eq!(
        on.label(),
        "depth=auto latency=jit cap=half hud=keep panel=vrr"
    );
}

#[test]
fn grid_finds_the_next_vblank_both_ways() {
    let g = grid60();
    assert_eq!(g.at_or_after(1_000_000_000), 1_000_000_000);
    assert_eq!(g.at_or_after(1_000_000_001), 1_000_000_000 + P60);
    assert_eq!(
        g.at_or_after(1_000_000_000 + 3 * P60),
        1_000_000_000 + 3 * P60
    );
    // before the last vblank: the grid continues backwards
    assert_eq!(g.at_or_after(1_000_000_000 - P60 - 5), 1_000_000_000 - P60);
    let zero = Grid {
        period_ns: 0,
        last_ns: 5,
    };
    assert_eq!(zero.at_or_after(77), 77);
}

/// Real images every `interval` ns from t0 through the cadence on a 60 Hz fixed panel: the
/// schedules of the last `n` of them.
fn run(c: &mut Cadence, interval: u64, n: usize, panel: Panel) -> Vec<Option<Schedule>> {
    let mut out = Vec::new();
    for i in 0..n as u64 {
        let t = 2_000_000_000 + i * interval;
        out.push(c.on_real(t, t + 1_000_000, disp(grid60(), panel, 60), 30, 3_000_000));
    }
    out
}

#[test]
fn fixed_panel_generates_only_at_the_integer_cadence() {
    // 30 FPS on 60 Hz: every real image gets one, on the vblank grid, the real one a refresh later
    let mut c = Cadence::new();
    let s = run(&mut c, 2 * P60, 10, Panel::Fixed);
    assert!(s[0].is_none(), "the first image has no predecessor");
    for x in &s[1..] {
        let x = x.expect("30 FPS generates");
        assert_eq!(x.phase, 0.5);
        assert_eq!((x.gen_at - 1_000_000_000) % P60, 0, "on the grid");
        assert_eq!(x.real_at - x.gen_at, P60);
    }
    // a generated image never shares a vblank with the real image before it
    for w in s[1..].windows(2) {
        let (a, b) = (w[0].unwrap(), w[1].unwrap());
        assert!(b.gen_at >= a.real_at + P60, "{a:?} {b:?}");
    }
    // the generated image is shown no earlier than now + lead
    let x = s[5].unwrap();
    let now = 2_000_000_000 + 5 * 2 * P60 + 1_000_000;
    assert!(x.gen_at >= now + 3_000_000 && x.gen_at < now + 3_000_000 + P60);
    // 40 and 50 FPS sit between refreshes: nothing (judder otherwise); 60 FPS: nothing
    for fps in [40u64, 50, 60, 90] {
        let mut c = Cadence::new();
        assert!(
            run(&mut c, 1_000_000_000 / fps, 20, Panel::Fixed)
                .iter()
                .all(Option::is_none),
            "{fps}"
        );
    }
}

#[test]
fn cadence_floor_has_hysteresis_and_gaps_reset() {
    // 25 FPS on 60 Hz is in the band (2.4 is not; 28 is) but below the 30 floor
    let mut c = Cadence::new();
    assert!(
        run(&mut c, 1_000_000_000 / 25, 10, Panel::Fixed)
            .iter()
            .all(Option::is_none)
    );
    // on at 30, kept at 28 (within 10 %)
    let mut c = Cadence::new();
    assert!(run(&mut c, 33_333_333, 5, Panel::Fixed)[4].is_some());
    let mut t = 2_000_000_000 + 4 * 33_333_333;
    let mut kept = 0;
    for _ in 0..10 {
        t += 35_714_286;
        kept += c
            .on_real(t, t, disp(grid60(), Panel::Fixed, 60), 30, 0)
            .is_some() as u32;
    }
    assert_eq!(kept, 10, "28 FPS stays on once active");
    // a pause restarts the cadence: no image across it, none for the next one either
    t += GAP_NS + 1;
    assert!(
        c.on_real(t, t, disp(grid60(), Panel::Fixed, 60), 30, 0)
            .is_none()
    );
    assert_eq!(c.interval_ns(), None);
    // a reset forgets everything
    c.reset();
    assert!(
        c.on_real(t + 1, t + 1, disp(grid60(), Panel::Fixed, 60), 30, 0)
            .is_none()
    );
}

#[test]
fn variable_panel_doubles_any_base_up_to_its_top_rate() {
    let g120 = Grid {
        period_ns: 8_333_333,
        last_ns: 0,
    };
    for (fps, generates) in [
        (40u64, true),
        (45, true),
        (60, true),
        (90, false),
        (110, false),
    ] {
        let mut c = Cadence::new();
        let mut last = None;
        for i in 0..10u64 {
            let t = 1_000_000_000 + i * (1_000_000_000 / fps);
            last = c.on_real(t, t, disp(g120, Panel::Variable, 120), 30, 2_000_000);
        }
        assert_eq!(last.is_some(), generates, "{fps} FPS on 120 Hz VRR");
        if let Some(s) = last {
            // the real image half an interval after the generated one, off the grid
            let half = 1_000_000_000 / fps / 2;
            assert!((s.real_at - s.gen_at).abs_diff(half) < 2_000_000, "{fps}");
        }
    }
}

#[test]
fn generator_choice_needs_caps_and_the_midpoint() {
    assert_eq!(
        choose(Interp::Auto, true, 0.5),
        Gen::Flow,
        "auto: flow until E1"
    );
    assert_eq!(choose(Interp::Flow, true, 0.5), Gen::Flow);
    assert_eq!(choose(Interp::MetalFx, true, 0.5), Gen::MetalFx);
    assert_eq!(choose(Interp::MetalFx, true, 0.54), Gen::MetalFx);
    assert_eq!(
        choose(Interp::MetalFx, true, 0.4),
        Gen::Flow,
        "not the midpoint"
    );
    assert_eq!(
        choose(Interp::MetalFx, false, 0.5),
        Gen::Flow,
        "no MetalFX FI here (M1?)"
    );
}

#[test]
fn depth_pick_takes_the_busiest_target_of_the_image_size() {
    let mut d = DepthPick::new();
    let full = (1920, 1080);
    // a shadow map: more draws, other size
    d.clear(7, (2048, 2048), 1.0);
    d.bind(7, (2048, 2048));
    for _ in 0..50 {
        d.draw();
    }
    // the main depth, reversed Z (cleared to 0)
    d.clear(3, full, 0.0);
    d.bind(3, full);
    for _ in 0..20 {
        d.draw();
    }
    // a small full-size pass
    d.clear(4, full, 1.0);
    d.bind(4, full);
    d.draw();
    assert_eq!(
        d.take(full),
        Some(DepthChoice {
            id: 3,
            reversed: true
        })
    );
    // next frame: the binding of 4 stays, its clear does not (unknown convention: none)
    d.draw();
    assert_eq!(d.take(full), None);
    // a conventional depth cleared to 1
    d.clear(4, full, 1.0);
    d.draw();
    assert_eq!(
        d.take(full),
        Some(DepthChoice {
            id: 4,
            reversed: false
        })
    );
    // nothing of the size, or no draws: none
    d.clear(9, (640, 480), 1.0);
    assert_eq!(d.take(full), None);
    // id 0 is no target; at most DEPTH_SEEN tracked, the rest ignored without growth
    d.bind(0, full);
    d.draw();
    for id in 1..=20 {
        d.clear(id, full, 1.0);
    }
    d.bind(20, full);
    d.draw();
    assert_eq!(d.take(full), None, "20 was never tracked");
}

#[test]
fn limiter_caps_between_one_and_two_refreshes_on_fixed_panels() {
    let fg = Fg {
        cap: true,
        ..Fg::default()
    };
    let mut l = Limiter::new();
    let mut t = 1_000_000_000u64;
    // the app works 22 ms per frame (45 FPS): capped to sync 2
    for _ in 0..5 {
        l.exit(t, 0);
        t += 22_000_000;
        l.enter(t);
    }
    assert_eq!(l.sync(&fg, 1, P60), 2);
    assert!(l.capped());
    // stays capped while the work stays inside the release band (32 ms is 1.92 refreshes)
    for _ in 0..5 {
        l.exit(t, 0);
        t += 32_000_000;
        l.enter(t);
    }
    assert_eq!(l.sync(&fg, 1, P60), 2);
    // lighter work (10 ms): released, the app runs at the refresh again
    for _ in 0..30 {
        l.exit(t, 0);
        t += 10_000_000;
        l.enter(t);
    }
    assert_eq!(l.sync(&fg, 1, P60), 1);
    // off, or a variable panel: never capped
    let mut l2 = l.clone();
    l2.busy = Some(22_000_000.0);
    assert_eq!(l2.sync(&Fg::default(), 1, P60), 1);
    let vrr = Fg {
        cap: true,
        panel: Panel::Variable,
        ..Fg::default()
    };
    assert_eq!(l2.sync(&vrr, 1, P60), 1);
}

#[test]
fn limiter_starts_the_next_frame_just_in_time() {
    let jit = Fg {
        jit: true,
        ..Fg::default()
    };
    let mut l = Limiter::new();
    assert_eq!(l.wake_at(&jit, 0, P60, P60), None, "no measurement yet");
    l.exit(1_000_000_000, 0);
    l.enter(1_000_000_000 + 5_000_000);
    assert_eq!(l.busy_ns(), Some(5_000_000));
    // next frame due 30 ms from now, 5 ms of work: wake 30 - 5.5 - 2 ms from now
    let now = 2_000_000_000;
    let w = l.wake_at(&jit, now, now + 30_000_000, 40_000_000).unwrap();
    assert_eq!(w, now + 30_000_000 - 7_500_000);
    // bounded by max_sleep, never in the past, off without the switch
    assert_eq!(
        l.wake_at(&jit, now, now + 30_000_000, 10_000_000),
        Some(now + 10_000_000)
    );
    assert_eq!(l.wake_at(&jit, now, now + 6_000_000, P60), None);
    assert_eq!(l.wake_at(&Fg::default(), now, now + 30_000_000, P60), None);
    // work rises at once, falls slowly; a pause forgets it
    l.exit(now, 1_000);
    l.enter(now + 15_000_000);
    assert_eq!(l.busy_ns(), Some(10_000_000));
    l.exit(now + 20_000_000, 0);
    l.enter(now + 21_000_000);
    assert_eq!(l.busy_ns(), Some(9_100_000));
    assert_eq!(l.slept_ns(), 1_000);
    l.exit(now, 0);
    l.enter(now + GAP_NS + 1);
    assert_eq!(l.busy_ns(), None);
}
