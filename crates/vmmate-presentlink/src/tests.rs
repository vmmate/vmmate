use super::*;

const S: u64 = 1_000_000_000;
const MS: u64 = 1_000_000;

fn ok() -> Eligible {
    Eligible {
        switch: true,
        zero_copy: true,
        plain: true,
        in_process: true,
        other_layer: false,
        sole: true,
    }
}

fn hosting(id: u32) -> Presenter {
    Presenter {
        fresh: true,
        hosted: Some(id),
    }
}

const LIVE: Presenter = Presenter {
    fresh: true,
    hosted: None,
};

#[test]
fn switch_is_on_unless_exactly_zero() {
    assert!(!switch_on(Some("0")), "the kill switch");
    for v in [None, Some("1"), Some(""), Some("true"), Some("1 ")] {
        assert!(switch_on(v), "{v:?}");
    }
}

#[test]
fn offer_needs_the_flag_and_a_nonzero_id() {
    assert_eq!(offer_of(FLAG_LAYER_OFFER, 7), Some(7));
    assert_eq!(offer_of(FLAG_LAYER_OFFER | 1 | 4, 7), Some(7));
    assert_eq!(offer_of(1 | 2 | 4, 7), None);
    assert_eq!(offer_of(FLAG_LAYER_OFFER, 0), None);
}

#[test]
fn ack_round_trips_and_rejects_bad_files() {
    let a = Ack {
        presenter_pid: 4242,
        heartbeat_ns: 0x1234_5678_9abc,
        hosted: vec![(0x10_0001, 77), (0x20_0002, 0xffff_fff0)],
    };
    let b = a.encode();
    assert_eq!(b.len(), 24 + 2 * 16);
    assert_eq!(Ack::decode(&b), Ok(a.clone()));
    assert_eq!(Ack::decode(&b[..23]), Err(AckError::Short));
    assert_eq!(Ack::decode(&b[..b.len() - 1]), Err(AckError::Short));
    let mut m = b.clone();
    m[0] = b'X';
    assert_eq!(Ack::decode(&m), Err(AckError::Magic));
    let mut v = b.clone();
    v[4] = 2;
    assert_eq!(Ack::decode(&v), Err(AckError::Version));
    let mut c = b.clone();
    c[12..16].copy_from_slice(&65u32.to_le_bytes());
    assert_eq!(Ack::decode(&c), Err(AckError::Count));
    let mut huge = b;
    huge[12..16].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(Ack::decode(&huge), Err(AckError::Count));
    // trailing bytes are ignored
    let mut t = a.encode();
    t.extend_from_slice(&[1, 2, 3]);
    assert_eq!(Ack::decode(&t), Ok(a));
}

#[test]
fn ack_keeps_at_most_64_entries() {
    let a = Ack {
        presenter_pid: 1,
        heartbeat_ns: 1,
        hosted: (0..100).map(|i| (i, i as u32 + 1)).collect(),
    };
    let b = a.encode();
    assert_eq!(b.len(), ACK_MAX_BYTES);
    let d = Ack::decode(&b).unwrap();
    assert_eq!(d.hosted.len(), MAX_ENTRIES);
    assert_eq!(d.hosted[63], (63, 64));
}

#[test]
fn ack_freshness_and_lookup() {
    let a = Ack {
        presenter_pid: 1,
        heartbeat_ns: 10 * S,
        hosted: vec![(5, 50), (6, 60)],
    };
    assert!(a.fresh(10 * S));
    assert!(a.fresh(12 * S));
    assert!(!a.fresh(12 * S + 1));
    assert!(!a.fresh(10 * S - 1), "a heartbeat in the future is stale");
    assert_eq!(a.hosted_id(6), Some(60));
    assert_eq!(a.hosted_id(7), None);
    let p = Presenter::from_ack(Some(&a), 5, 10 * S + 500 * MS);
    assert_eq!(p, hosting(50));
    assert_eq!(
        Presenter::from_ack(Some(&a), 5, 13 * S),
        Presenter::default()
    );
    assert_eq!(Presenter::from_ack(None, 5, 10 * S), Presenter::default());
}

#[test]
fn offer_host_keepalive_and_layer_only_presents() {
    let mut l = AppLink::default();
    let mut made = 0;
    let s = l.step(S, ok(), LIVE, || {
        made += 1;
        Some(9)
    });
    assert_eq!(
        (s.action, s.event, s.release),
        (Action::Both, Some(Event::Offer), false)
    );
    assert_eq!(l.offered(), Some(9));
    // not hosted yet: both, no second create
    let s = l.step(S + 16 * MS, ok(), LIVE, || panic!("created twice"));
    assert_eq!((s.action, s.event), (Action::Both, None));
    assert_eq!(made, 1);
    // the presenter hosts another id (a stale one): still waiting
    let s = l.step(S + 32 * MS, ok(), hosting(8), || None);
    assert_eq!(s.action, Action::Both);
    // hosted
    let s = l.step(S + 48 * MS, ok(), hosting(9), || None);
    assert_eq!((s.action, s.event), (Action::Layer, Some(Event::Host)));
    for i in 1..60 {
        let s = l.step(S + 48 * MS + i * 16 * MS, ok(), hosting(9), || None);
        assert_eq!((s.action, s.event), (Action::Layer, None), "present {i}");
    }
    // one frame copy a second while hosted
    let s = l.step(2 * S + 48 * MS, ok(), hosting(9), || None);
    assert_eq!((s.action, s.event), (Action::Both, None));
    let s = l.step(2 * S + 64 * MS, ok(), hosting(9), || None);
    assert_eq!(s.action, Action::Layer);
    assert_eq!(l.offered(), Some(9));
}

#[test]
fn a_stale_ack_goes_back_to_frame_copies_and_rehosts() {
    let mut l = AppLink {
        state: State::Hosted { id: 3, frame_at: S },
    };
    let s = l.step(S + MS, ok(), Presenter::default(), || None);
    assert_eq!(
        (s.action, s.event, s.release),
        (Action::Both, Some(Event::Stale), false)
    );
    assert_eq!(
        l.state,
        State::Offered {
            id: 3,
            since: S + MS
        }
    );
    // a restarted presenter hosts the same id again
    let s = l.step(S + 2 * MS, ok(), hosting(3), || None);
    assert_eq!((s.action, s.event), (Action::Layer, Some(Event::Host)));
    // the presenter drops the id (window unhosted) while fresh: stale too
    let s = l.step(S + 3 * MS, ok(), LIVE, || None);
    assert_eq!(s.event, Some(Event::Stale));
}

#[test]
fn an_unanswered_offer_is_withdrawn_drained_then_retried() {
    let mut l = AppLink::default();
    l.step(S, ok(), LIVE, || Some(4));
    let s = l.step(S + 2_999 * MS, ok(), LIVE, || None);
    assert_eq!(s.action, Action::Both);
    let s = l.step(4 * S, ok(), LIVE, || None);
    assert_eq!(
        (s.action, s.event, s.withdraw, s.release),
        (Action::Frame, Some(Event::Refuse), true, false)
    );
    assert_eq!(l.offered(), None);
    assert!(l.holds_layer(), "the context outlives the withdrawal");
    let s = l.step(4 * S + 499 * MS, ok(), LIVE, || None);
    assert!(!s.release);
    let s = l.step(4 * S + 500 * MS, ok(), LIVE, || None);
    assert_eq!((s.action, s.event, s.release), (Action::Frame, None, true));
    assert!(!l.holds_layer());
    let s = l.step(33 * S, ok(), LIVE, || panic!("retried early"));
    assert_eq!((s.action, s.event), (Action::Frame, None));
    let s = l.step(34 * S, ok(), LIVE, || Some(5));
    assert_eq!((s.action, s.event), (Action::Both, Some(Event::Offer)));
    assert_eq!(l.offered(), Some(5));
}

#[test]
fn no_offer_without_a_live_presenter_or_when_not_eligible() {
    let mut l = AppLink::default();
    let s = l.step(S, ok(), Presenter::default(), || panic!("offered headless"));
    assert_eq!((s.action, s.event), (Action::Frame, None));
    for e in [
        Eligible {
            switch: false,
            ..ok()
        },
        Eligible {
            zero_copy: false,
            ..ok()
        },
        Eligible {
            plain: false,
            ..ok()
        },
        Eligible {
            in_process: false,
            ..ok()
        },
        Eligible {
            other_layer: true,
            ..ok()
        },
        Eligible {
            sole: false,
            ..ok()
        },
    ] {
        let s = l.step(S, e, LIVE, || panic!("offered for {e:?}"));
        assert_eq!((s.action, s.event), (Action::Frame, None), "{e:?}");
    }
    assert_eq!(l.state, State::Idle);
    assert!(!l.holds_layer());
}

#[test]
fn losing_eligibility_withdraws_the_offer_and_drains() {
    for start in [
        State::Offered { id: 2, since: S },
        State::Hosted { id: 2, frame_at: S },
    ] {
        let mut l = AppLink { state: start };
        let s = l.step(
            S + MS,
            Eligible {
                plain: false,
                ..ok()
            },
            hosting(2),
            || None,
        );
        assert_eq!(
            (s.action, s.event, s.withdraw, s.release),
            (Action::Frame, Some(Event::Withdraw), true, false)
        );
        assert_eq!(l.offered(), None);
        assert!(matches!(l.state, State::Draining { .. }));
        let s = l.step(S + 501 * MS, ok(), hosting(2), || {
            panic!("re-offered while draining")
        });
        assert!(s.release);
        assert!(matches!(l.state, State::Refused { .. }));
        // offered again after REOFFER (2 s), not RETRY
        let s = l.step(S + MS + 1_999 * MS, ok(), LIVE, || {
            panic!("re-offered early")
        });
        assert_eq!(s.action, Action::Frame);
        let s = l.step(S + MS + 2 * S, ok(), LIVE, || Some(6));
        assert_eq!(s.event, Some(Event::Offer));
    }
}

#[test]
fn a_failed_create_never_retries() {
    let mut l = AppLink::default();
    let s = l.step(S, ok(), LIVE, || None);
    assert_eq!(
        (s.action, s.event, s.release),
        (Action::Frame, Some(Event::Fail), true)
    );
    let s = l.step(1000 * S, ok(), LIVE, || panic!("retried a failed window"));
    assert_eq!((s.action, s.event), (Action::Frame, None));
    let mut z = AppLink::default();
    assert_eq!(z.step(S, ok(), LIVE, || Some(0)).event, Some(Event::Fail));
}

#[test]
fn ack_cache_rereads_every_poll_interval() {
    let mut c = AckCache::default();
    let mut reads = 0;
    let mut read = |n: u64| {
        reads += 1;
        Some(Ack {
            presenter_pid: n as u32,
            ..Ack::default()
        })
    };
    assert_eq!(c.get(S, || read(1)).map(|a| a.presenter_pid), Some(1));
    assert_eq!(
        c.get(S + 99 * MS, || read(2)).map(|a| a.presenter_pid),
        Some(1)
    );
    assert_eq!(
        c.get(S + 100 * MS, || read(3)).map(|a| a.presenter_pid),
        Some(3)
    );
    // a clock that went backwards (another origin) rereads
    assert_eq!(c.get(S, || read(4)).map(|a| a.presenter_pid), Some(4));
    assert!(c.get(S + 200 * MS, || None).is_none());
    assert_eq!(reads, 3);
}

#[test]
fn layer_frame_is_the_swap_chain_rect_on_the_surface() {
    // a root swap chain at the surface's origin
    assert_eq!(
        layer_frame((100, 50), (100, 50), (1920, 1080), (1920, 1080)),
        Some([0, 0, 1920, 1080])
    );
    // a child swap chain inside the frame
    assert_eq!(
        layer_frame((110, 80), (100, 50), (640, 480), (1920, 1080)),
        Some([10, 30, 640, 480])
    );
    // larger than the surface: clipped
    assert_eq!(
        layer_frame((100, 50), (100, 50), (4000, 4000), (1920, 1080)),
        Some([0, 0, 1920, 1080])
    );
    // starting left of / above the surface
    assert_eq!(
        layer_frame((90, 40), (100, 50), (100, 100), (1920, 1080)),
        Some([0, 0, 90, 90])
    );
    // entirely off it
    assert_eq!(
        layer_frame((5000, 50), (100, 50), (100, 100), (1920, 1080)),
        None
    );
    assert_eq!(
        layer_frame((-500, 50), (100, 50), (100, 100), (1920, 1080)),
        None
    );
    assert_eq!(
        layer_frame((100, 50), (100, 50), (0, 100), (1920, 1080)),
        None
    );
    // extreme coordinates do not overflow
    assert_eq!(
        layer_frame(
            (i32::MAX, i32::MAX),
            (i32::MIN, i32::MIN),
            (u32::MAX, u32::MAX),
            (64, 64)
        ),
        None
    );
    assert_eq!(
        layer_frame(
            (i32::MIN, i32::MIN),
            (i32::MAX, i32::MAX),
            (u32::MAX, u32::MAX),
            (64, 64)
        ),
        None
    );
}

#[test]
fn a_non_fresh_ack_is_still_read_at_most_every_poll_interval() {
    let mut c = AckCache::default();
    let mut reads = 0;
    let stale = Ack {
        heartbeat_ns: 0,
        ..Ack::default()
    };
    for i in 0..1000 {
        let now = 10 * S + i * MS;
        let p = Presenter::from_ack(
            c.get(now, || {
                reads += 1;
                Some(stale.clone())
            }),
            1,
            now,
        );
        assert!(!p.fresh);
    }
    // one second of 1 kHz Presents: ack reads at 10/s, not one per Present
    assert_eq!(reads, 10);
}

#[test]
fn two_swap_chains_in_one_window_offer_once_and_not_again() {
    let mut l = AppLink::default();
    let mut c = SwapChains::default();
    let mut events = Vec::new();
    let step = |l: &mut AppLink, c: &mut SwapChains, ev: &mut Vec<Event>, now: u64, hwnd: u64| {
        let e = Eligible {
            sole: c.sole(now, hwnd),
            ..ok()
        };
        ev.extend(l.step(now, e, LIVE, || Some(9)).event);
    };
    let count = |v: &[Event], e: Event| v.iter().filter(|&&x| x == e).count();
    // A alone, then B joins: one offer, withdrawn once, then never offered again in 20 s
    step(&mut l, &mut c, &mut events, S, 1);
    for i in 0..2500u64 {
        step(&mut l, &mut c, &mut events, S + 8 * MS * (i + 1), 1 + i % 2);
    }
    assert_eq!(events, [Event::Offer, Event::Withdraw]);
    assert!(c.shared(S + 20 * S));
    // B stops: once A has presented alone for SOLE_QUIET, A is offered again
    let end = S + 8 * MS * 2500;
    for i in 1..=800u64 {
        step(&mut l, &mut c, &mut events, end + 8 * MS * i, 1);
    }
    assert_eq!(count(&events, Event::Offer), 2);
}

#[test]
fn a_draining_link_expires_on_a_timer_without_a_present() {
    let mut l = AppLink::default();
    l.step(S, ok(), LIVE, || Some(4));
    let lost = Eligible {
        plain: false,
        ..ok()
    };
    assert!(l.step(S + MS, lost, LIVE, || None).withdraw);
    assert!(!l.expire(S + MS + DRAIN.as_nanos() as u64 - 1));
    assert!(l.expire(S + MS + DRAIN.as_nanos() as u64));
    assert!(matches!(l.state, State::Refused { .. }));
    // nothing left to release at the next Present
    assert!(!l.step(S + 2 * S, lost, LIVE, || None).release);
}

#[test]
fn host_link_keeps_the_host_while_a_replaced_frame_lacks_the_offer() {
    let mut h = HostLink::default();
    assert_eq!(h.step(S, Some(7), false), HostAction::Host(7));
    assert_eq!(h.step(S + 10 * MS, None, true), HostAction::None);
    assert_eq!(h.step(S + 900 * MS, None, true), HostAction::None);
    assert_eq!(h.step(S + 920 * MS, Some(7), true), HostAction::None);
    assert_eq!(h.step(3 * S, None, true), HostAction::None);
    assert_eq!(h.step(4 * S - 1, None, true), HostAction::None);
    assert_eq!(h.step(4 * S, None, true), HostAction::Unhost);
    assert_eq!(h.step(5 * S, Some(8), false), HostAction::Host(8));
    assert_eq!(h.step(5 * S + MS, None, false), HostAction::Unhost);
    assert_eq!(h.step(6 * S, Some(9), false), HostAction::Host(9));
}

#[test]
fn layer_position_is_bottom_left_in_pixels() {
    assert_eq!(
        layer_position([0, 0, 1920, 1080], 1080),
        [0.0, 0.0, 1920.0, 1080.0]
    );
    assert_eq!(
        layer_position([10, 30, 640, 480], 1080),
        [10.0, 570.0, 640.0, 480.0]
    );
}

#[test]
fn host_link_hosts_rehosts_and_unhosts() {
    let mut h = HostLink::default();
    assert_eq!(h.step(S, None, false), HostAction::None);
    assert_eq!(h.step(S, Some(7), false), HostAction::Host(7));
    assert_eq!(h.step(S + MS, Some(7), false), HostAction::None);
    assert_eq!(h.step(S + 2 * MS, Some(8), false), HostAction::Host(8));
    assert_eq!(h.hosted, Some(8));
    assert_eq!(h.step(S + 3 * MS, None, false), HostAction::Unhost);
    assert_eq!(h.step(S + 4 * MS, None, false), HostAction::None);
    assert_eq!(h.step(S + 5 * MS, Some(8), false), HostAction::Host(8));
    // id 0 is no offer
    assert_eq!(h.step(S + 7 * MS, Some(0), false), HostAction::Unhost);
    assert_eq!(h.step(S + 8 * MS, Some(0), false), HostAction::None);
}

#[test]
fn host_link_limits_changes_per_second_but_never_unhosting() {
    let mut h = HostLink::default();
    for i in 0..4u32 {
        assert_eq!(
            h.step(S + u64::from(i) * MS, Some(i + 1), false),
            HostAction::Host(i + 1)
        );
    }
    // a fifth id in the same second is ignored
    assert_eq!(h.step(S + 10 * MS, Some(99), false), HostAction::None);
    assert_eq!(h.hosted, Some(4));
    assert_eq!(h.step(S + 11 * MS, None, false), HostAction::Unhost);
    assert_eq!(h.step(S + 12 * MS, Some(5), false), HostAction::None);
    // the next second allows it again
    assert_eq!(h.step(2 * S, Some(5), false), HostAction::Host(5));
}

mod files {
    use super::super::file::*;
    use super::super::*;
    use std::os::fd::AsRawFd;

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("presentlink-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn written_acks_read_back_and_replace_each_other() {
        let d = tmpdir("rw");
        let fd = open_dir(&d).unwrap();
        assert_eq!(read_ack(&d), None);
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
        assert!(!pid_alive(u32::MAX));
        let a = Ack {
            presenter_pid: 7,
            heartbeat_ns: now_ns(),
            hosted: vec![(1, 2)],
        };
        write_ack_at(fd.as_raw_fd(), &a).unwrap();
        assert_eq!(read_ack(&d), Some(a.clone()));
        let b = Ack {
            hosted: vec![],
            ..a
        };
        write_ack_at(fd.as_raw_fd(), &b).unwrap();
        assert_eq!(read_ack_at(fd.as_raw_fd()), Some(b));
        assert!(!d.join(ACK_TMP).exists());
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(d.join(ACK_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        remove_ack_at(fd.as_raw_fd());
        assert_eq!(read_ack(&d), None);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn links_fifos_and_oversize_files_are_refused() {
        let d = tmpdir("bad");
        let fd = open_dir(&d).unwrap();
        let good = Ack {
            presenter_pid: 1,
            heartbeat_ns: 5,
            hosted: vec![(3, 4)],
        };
        let elsewhere = d.join("elsewhere");
        std::fs::write(&elsewhere, good.encode()).unwrap();
        // a link at the ack's name is not followed by the reader
        std::os::unix::fs::symlink(&elsewhere, d.join(ACK_FILE)).unwrap();
        assert_eq!(read_ack(&d), None);
        // the writer replaces the link instead of writing through it
        write_ack_at(
            fd.as_raw_fd(),
            &Ack {
                presenter_pid: 9,
                ..good.clone()
            },
        )
        .unwrap();
        assert_eq!(std::fs::read(&elsewhere).unwrap(), good.encode());
        assert_eq!(read_ack(&d).map(|a| a.presenter_pid), Some(9));
        // a link planted at the temporary name is removed, not followed
        std::os::unix::fs::symlink(&elsewhere, d.join(ACK_TMP)).unwrap();
        write_ack_at(fd.as_raw_fd(), &good).unwrap();
        assert_eq!(std::fs::read(&elsewhere).unwrap(), good.encode());
        // oversize
        std::fs::remove_file(d.join(ACK_FILE)).unwrap();
        std::fs::write(d.join(ACK_FILE), vec![0u8; ACK_MAX_BYTES + 1]).unwrap();
        assert_eq!(read_ack(&d), None);
        // a FIFO does not block the reader
        std::fs::remove_file(d.join(ACK_FILE)).unwrap();
        let p = std::ffi::CString::new(d.join(ACK_FILE).as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid path.
        assert_eq!(unsafe { libc::mkfifo(p.as_ptr(), 0o600) }, 0);
        assert_eq!(read_ack(&d), None);
        // garbage
        std::fs::remove_file(d.join(ACK_FILE)).unwrap();
        std::fs::write(d.join(ACK_FILE), b"not an ack at all, no").unwrap();
        assert_eq!(read_ack(&d), None);
        // the directory itself as a link
        let link = d.with_extension("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&d, &link).unwrap();
        assert!(open_dir(&link).is_err());
        std::fs::remove_file(&link).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn heartbeats_are_written_in_place_only_into_our_own_file() {
        let d = tmpdir("hb");
        let fd = open_dir(&d).unwrap();
        let a = Ack {
            presenter_pid: 3,
            heartbeat_ns: 100,
            hosted: vec![(1, 2), (3, 4)],
        };
        let len = a.encode().len();
        assert!(!write_heartbeat_at(fd.as_raw_fd(), len, 200), "no file yet");
        write_ack_at(fd.as_raw_fd(), &a).unwrap();
        use std::os::unix::fs::MetadataExt;
        let ino = std::fs::metadata(d.join(ACK_FILE)).unwrap().ino();
        assert!(write_heartbeat_at(fd.as_raw_fd(), len, 200));
        let got = read_ack(&d).unwrap();
        assert_eq!((got.heartbeat_ns, got.hosted), (200, a.hosted.clone()));
        assert_eq!(
            std::fs::metadata(d.join(ACK_FILE)).unwrap().ino(),
            ino,
            "same file"
        );
        assert!(!write_heartbeat_at(fd.as_raw_fd(), len + 16, 300));
        let victim = d.join("victim");
        std::fs::write(&victim, a.encode()).unwrap();
        std::fs::remove_file(d.join(ACK_FILE)).unwrap();
        std::fs::hard_link(&victim, d.join(ACK_FILE)).unwrap();
        assert!(!write_heartbeat_at(fd.as_raw_fd(), len, 400));
        assert_eq!(std::fs::read(&victim).unwrap(), a.encode());
        std::fs::remove_file(d.join(ACK_FILE)).unwrap();
        std::os::unix::fs::symlink(&victim, d.join(ACK_FILE)).unwrap();
        assert!(!write_heartbeat_at(fd.as_raw_fd(), len, 400));
        std::fs::remove_file(d.join(ACK_FILE)).unwrap();
        std::fs::write(d.join(ACK_FILE), vec![7u8; len]).unwrap();
        assert!(!write_heartbeat_at(fd.as_raw_fd(), len, 400));
        assert_eq!(std::fs::read(&victim).unwrap(), a.encode());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_clock_moves_forward() {
        let a = now_ns();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(now_ns() > a);
    }
}

#[test]
fn refusal_names_the_first_rule_that_fails() {
    assert_eq!(ok().refusal(), None);
    assert!(ok().all());
    let geometry = Eligible {
        plain: false,
        ..ok()
    };
    assert_eq!(geometry.refusal(), Some(GEOMETRY));
    let two = Eligible {
        zero_copy: false,
        sole: false,
        ..ok()
    };
    assert_eq!(
        two.refusal(),
        Some("not zero-copy (format or multisampled)")
    );
    assert!(!two.all());
    let shared = Eligible {
        sole: false,
        ..ok()
    };
    assert_eq!(
        shared.refusal(),
        Some("a second swap chain presents into the window")
    );
}

#[test]
fn route_log_switch() {
    assert!(!why_on(None, false));
    assert!(why_on(None, true), "on with boundary stats");
    assert!(why_on(Some("1"), false));
    assert!(!why_on(Some("0"), true), "=0 wins over stats");
    assert!(why_on(Some("x"), true));
}

#[test]
fn route_log_writes_a_line_per_change_of_reason() {
    let mut l = WhyLog::default();
    assert_eq!(
        l.note(1, None),
        Note::Quiet,
        "eligible from the start: nothing to say"
    );
    assert_eq!(l.note(2, Some("scaled with bars")), Note::Line);
    assert_eq!(
        l.note(2, Some("scaled with bars")),
        Note::Quiet,
        "same reason: quiet"
    );
    assert_eq!(l.note(2, Some("hidden")), Note::Line);
    assert_eq!(l.note(2, None), Note::Line, "hosted at last");
    assert_eq!(l.note(2, None), Note::Quiet);
    assert_eq!(
        l.note(3, Some("hidden")),
        Note::Line,
        "windows are kept apart"
    );
}

#[test]
fn route_log_is_bounded() {
    let mut l = WhyLog::default();
    let mut notes = Vec::new();
    for i in 0..(u64::from(WHY_LINES) * 2) {
        notes.push(l.note(7, Some(if i % 2 == 0 { "a" } else { "b" })));
    }
    let lines = notes.iter().filter(|n| **n == Note::Line).count();
    assert_eq!(
        lines, WHY_LINES as usize,
        "a flipping window stops at the cap"
    );
    assert_eq!(
        notes.iter().filter(|n| **n == Note::Capped).count(),
        1,
        "one line says the log stopped"
    );
    assert_eq!(notes[WHY_LINES as usize], Note::Capped);
    let mut l = WhyLog::default();
    for w in 0..(MAX_ENTRIES as u64 + 10) {
        assert_eq!(l.note(w, Some("hidden")), Note::Line);
    }
    assert_eq!(l.last.len(), MAX_ENTRIES);
    assert_eq!(
        l.note(0, Some("hidden")),
        Note::Line,
        "the oldest window was forgotten"
    );
}

#[test]
fn link_why_follows_the_state() {
    let not = Eligible {
        sole: false,
        ..ok()
    };
    let mut l = AppLink::default();
    assert_eq!(
        l.why(&ok(), &Presenter::default()),
        Some("no presenter (no fresh ack, no doorbell reader)")
    );
    assert_eq!(l.why(&not, &LIVE), not.refusal());
    l.step(S, ok(), LIVE, || Some(5));
    assert_eq!(
        l.why(&ok(), &LIVE),
        Some("offered, waiting for the presenter's ack")
    );
    l.step(S + MS, ok(), hosting(5), || panic!("offered twice"));
    assert_eq!(l.why(&ok(), &hosting(5)), None, "hosted");
    l.step(S + 2 * MS, not, hosting(5), || None);
    assert_eq!(
        l.why(&not, &hosting(5)),
        not.refusal(),
        "withdrawn: the rule"
    );
    assert_eq!(
        l.why(&ok(), &hosting(5)),
        Some("offer refused or withdrawn, waiting to offer again")
    );
    let failed = AppLink {
        state: State::Failed,
    };
    assert_eq!(
        failed.why(&ok(), &LIVE),
        Some("no layer or remote context on this system")
    );
}

#[test]
fn a_crop_keeps_the_on_surface_part_and_places_the_whole_image_inside_it() {
    // 400x300 at (-100, 50) on a 200x200 surface whose top-left is the screen's origin
    let c = crop_frame((-100, 50), (0, 0), (400, 300), (200, 200)).unwrap();
    assert_eq!(c.clip, [0, 50, 200, 150], "the part on the surface");
    assert_eq!(
        c.image,
        [-100, 0, 400, 300],
        "100 px left of the clip, flush with its top"
    );
    // bottom-left origin inside the 150 px high root: the image's top is the root's top
    assert_eq!(crop_position(c.image, 150), [-100.0, -150.0, 400.0, 300.0]);
    // wholly on the surface: the image is the clip
    let w = crop_frame((10, 20), (0, 0), (50, 40), (200, 200)).unwrap();
    assert_eq!(w.clip, [10, 20, 50, 40]);
    assert_eq!(w.image, [0, 0, 50, 40]);
    assert_eq!(crop_position(w.image, 40), [0.0, 0.0, 50.0, 40.0]);
    // a surface that is not at the screen's origin, the image past its right and bottom edges
    let r = crop_frame((150, 180), (100, 100), (300, 300), (200, 120)).unwrap();
    assert_eq!(r.clip, [50, 80, 150, 40]);
    assert_eq!(r.image, [0, 0, 300, 300]);
    assert_eq!(crop_position(r.image, 40), [0.0, -260.0, 300.0, 300.0]);
    // nothing on the surface
    assert_eq!(crop_frame((300, 0), (0, 0), (50, 50), (200, 200)), None);
    assert_eq!(crop_frame((-50, 0), (0, 0), (50, 50), (200, 200)), None);
}
