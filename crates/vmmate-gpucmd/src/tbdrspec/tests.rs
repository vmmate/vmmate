use super::*;
use std::vec;

const RT: u64 = 1;
const K: Key = Key {
    parent: RT,
    view: 10,
    aspect: ASPECT_COLOR,
};

fn att(load: LoadUse) -> Attach {
    Attach {
        key: K,
        sig: 7,
        load,
        bytes: 100,
        eligible: true,
        resident: 400,
        substitutable: true,
        pinned: false,
    }
}

/// One frame whose pass clears K and stores it (the next frame's clear proves it dead).
fn dead_frame(p: &mut Policy) -> Decision {
    let d = p.attach(&att(LoadUse::Overwrite));
    p.frame();
    d
}

#[test]
fn modes() {
    assert_eq!(Mode::parse(None), Mode::Exact, "exact by default");
    assert_eq!(Mode::parse(Some("exact")), Mode::Exact);
    assert_eq!(Mode::parse(Some("0")), Mode::Off);
    assert_eq!(Mode::parse(Some("log")), Mode::Log);
    assert_eq!(Mode::parse(Some("stores")), Mode::Stores);
    assert_eq!(Mode::parse(Some(" 1 ")), Mode::On);
    assert_eq!(Mode::parse(Some("on")), Mode::On);
    assert!(!Mode::Exact.observes() && !Mode::Exact.applies() && !Mode::Exact.memoryless());
    assert!(!Mode::Log.applies() && Mode::Stores.applies() && !Mode::Stores.memoryless());
    assert!(Mode::On.memoryless() && !Mode::Off.observes());
    assert!(Mode::Exact.lean_placed());
    assert!(Mode::Log.lean_placed());
    assert!(Mode::Stores.lean_placed());
    assert!(Mode::On.lean_placed());
    assert!(!Mode::Off.lean_placed());
}

#[test]
fn off_learns_nothing() {
    let mut p = Policy::new(Mode::Off);
    for _ in 0..10 {
        assert_eq!(dead_frame(&mut p), Decision::default());
    }
    assert_eq!(p.take_stats(), Stats::default());
}

#[test]
fn exact_guesses_nothing() {
    let mut p = Policy::new(Mode::Exact);
    for _ in 0..10 {
        assert_eq!(dead_frame(&mut p), Decision::default());
    }
    assert_eq!(p.take_stats(), Stats::default());
}

#[test]
fn predicts_after_min_streak_and_counts_hits() {
    let mut p = Policy::new(Mode::Stores);
    // frame 0 stores (unknown); frames 1 and 2 prove the stores before them dead, so frame
    // 2's own store is predicted
    assert!(!dead_frame(&mut p).dont_care);
    assert!(!dead_frame(&mut p).dont_care);
    assert!(dead_frame(&mut p).dont_care);
    let s = p.take_stats();
    assert_eq!((s.dead_stores, s.dead_bytes, s.spec_stores), (2, 200, 1));
    assert!(dead_frame(&mut p).dont_care);
    assert!(dead_frame(&mut p).dont_care);
    let s = p.take_stats();
    assert_eq!(
        (s.spec_stores, s.spec_bytes, s.hits, s.misses),
        (2, 200, 2, 0)
    );
    assert!(p.speculated(RT));
}

#[test]
fn a_read_after_the_encoder_is_a_miss_and_stops_that_texture() {
    let mut p = Policy::new(Mode::Stores);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    assert!(p.attach(&att(LoadUse::Overwrite)).dont_care);
    let r = p.read(RT, ASPECT_ALL, false, |_| false);
    assert!(r.miss && r.first_miss && !r.disabled_all);
    assert_eq!(p.take_stats().misses, 1);
    for _ in 0..5 {
        assert!(!dead_frame(&mut p).dont_care);
    }
    // a second texture's miss is counted, not logged again
    let k2 = Key {
        parent: 2,
        view: 20,
        aspect: ASPECT_COLOR,
    };
    for _ in 0..4 {
        p.attach(&Attach {
            key: k2,
            ..att(LoadUse::Overwrite)
        });
        p.frame();
    }
    let r = p.read(2, ASPECT_ALL, false, |_| false);
    assert!(r.miss && !r.first_miss);
}

#[test]
fn a_read_while_the_encoder_lingers_revives_without_a_miss() {
    let mut p = Policy::new(Mode::Stores);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    p.take_stats();
    assert!(p.attach(&att(LoadUse::Overwrite)).dont_care);
    let mut asked = vec![];
    let r = p.read(RT, ASPECT_ALL, false, |k| {
        asked.push(k);
        true
    });
    assert_eq!(asked, vec![K]);
    assert!(!r.miss);
    let s = p.take_stats();
    assert_eq!((s.spec_stores, s.revived, s.misses), (0, 1, 0));
    // learned live: no prediction next frame
    p.frame();
    assert!(!p.attach(&att(LoadUse::Overwrite)).dont_care);
}

#[test]
fn a_load_of_a_predicted_store_is_a_miss() {
    let mut p = Policy::new(Mode::Stores);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    assert!(p.attach(&att(LoadUse::Overwrite)).dont_care);
    p.frame();
    let d = p.attach(&att(LoadUse::Load));
    assert!(d.miss.miss && d.miss.first_miss && !d.dont_care);
    assert_eq!(p.take_stats().misses, 1);
    p.frame();
    for _ in 0..4 {
        assert!(!dead_frame(&mut p).dont_care);
    }
}

#[test]
fn exact_kills_take_the_credit() {
    let mut p = Policy::new(Mode::Stores);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    assert!(p.attach(&att(LoadUse::Overwrite)).dont_care);
    p.exact_kill(K);
    p.overwrite(K);
    let s = p.take_stats();
    // frame 2's prediction (hit at this attach) stays; this one is the exact path's
    assert_eq!((s.spec_stores, s.hits, s.dead_stores), (1, 1, 2));
    // an exact-dead store read later is no miss either
    p.frame();
    p.attach(&att(LoadUse::Overwrite));
    p.exact_kill(K);
    assert!(!p.read(RT, ASPECT_ALL, false, |_| false).miss);
}

#[test]
fn revive_turns_a_prediction_back_into_a_store() {
    let mut p = Policy::new(Mode::Stores);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    assert!(p.attach(&att(LoadUse::Overwrite)).dont_care);
    assert!(p.revive(K));
    assert!(!p.revive(K));
    assert!(!p.read(RT, ASPECT_ALL, false, |_| false).miss);
}

#[test]
fn signature_or_ordinal_changes_do_not_predict() {
    let mut p = Policy::new(Mode::Stores);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    assert!(
        !p.attach(&Attach {
            sig: 8,
            ..att(LoadUse::Overwrite)
        })
        .dont_care
    );
    // ordinal 0 predicted, ordinal 1 (a second store of K in the frame) unknown
    let mut q = Policy::new(Mode::Stores);
    for _ in 0..3 {
        dead_frame(&mut q);
    }
    assert!(q.attach(&att(LoadUse::Overwrite)).dont_care);
    assert!(!q.attach(&att(LoadUse::Overwrite)).dont_care);
}

#[test]
fn pinned_textures_never_speculate() {
    let mut p = Policy::new(Mode::On);
    p.read(RT, ASPECT_ALL, true, |_| false);
    for _ in 0..6 {
        let d = dead_frame(&mut p);
        assert!(!d.dont_care && !d.memoryless);
    }
    assert_eq!(p.take_stats().transients, 0);
}

#[test]
fn log_mode_counts_without_memoryless() {
    let mut p = Policy::new(Mode::Log);
    for _ in 0..6 {
        assert!(!dead_frame(&mut p).memoryless);
    }
    let s = p.take_stats();
    assert!(s.spec_stores > 0 && s.dead_stores > 0);
    assert_eq!((s.transients, s.transient_bytes), (1, 400));
    assert!(!p.transient(RT));
}

#[test]
fn transient_then_memoryless_then_fallback_on_read() {
    let mut p = Policy::new(Mode::On);
    let mut became = vec![];
    for _ in 0..3 {
        p.attach(&att(LoadUse::Overwrite));
        became.extend(p.frame());
    }
    assert_eq!(became, vec![RT]);
    assert!(p.transient(RT));
    let d = p.attach(&att(LoadUse::Overwrite));
    assert!(d.dont_care && d.memoryless && !d.fallback);
    assert_eq!(p.take_stats().memoryless, 1);
    p.frame();
    let r = p.read(RT, ASPECT_ALL, false, |_| false);
    assert!(r.fallback && r.miss);
    assert!(!p.transient(RT));
    let d = p.attach(&att(LoadUse::Overwrite));
    assert!(!d.memoryless && !d.dont_care);
}

#[test]
fn a_transient_attached_without_substitution_falls_back() {
    let mut p = Policy::new(Mode::On);
    for _ in 0..4 {
        dead_frame(&mut p);
    }
    assert!(p.transient(RT));
    let d = p.attach(&Attach {
        substitutable: false,
        ..att(LoadUse::Overwrite)
    });
    assert!(d.fallback && d.dont_care && !d.memoryless);
    assert!(!p.transient(RT));
    // and a load of a transient falls back at once
    let mut q = Policy::new(Mode::On);
    for _ in 0..4 {
        dead_frame(&mut q);
    }
    assert!(q.attach(&att(LoadUse::Load)).fallback);
}

#[test]
fn ineligible_textures_are_never_transient() {
    let mut p = Policy::new(Mode::On);
    for _ in 0..6 {
        p.attach(&Attach {
            eligible: false,
            ..att(LoadUse::Overwrite)
        });
        assert!(p.frame().is_empty());
    }
}

#[test]
fn too_many_missed_textures_turn_it_all_off() {
    let mut p = Policy::new(Mode::Stores);
    let mut all = false;
    for t in 0..u64::from(MAX_MISSED) {
        let key = Key {
            parent: 100 + t,
            view: 1,
            aspect: ASPECT_COLOR,
        };
        for _ in 0..4 {
            p.attach(&Attach {
                key,
                ..att(LoadUse::Overwrite)
            });
            p.frame();
        }
        all |= p.read(100 + t, ASPECT_ALL, false, |_| false).disabled_all;
    }
    assert!(all && p.disabled());
    for _ in 0..4 {
        assert!(!dead_frame(&mut p).dont_care);
    }
}

#[test]
fn overwrite_all_resolves_every_view() {
    let mut p = Policy::new(Mode::Log);
    let k2 = Key {
        parent: RT,
        view: 11,
        aspect: ASPECT_COLOR,
    };
    p.attach(&att(LoadUse::Overwrite));
    p.attach(&Attach {
        key: k2,
        ..att(LoadUse::Overwrite)
    });
    p.overwrite_all(RT);
    assert_eq!(p.take_stats().dead_stores, 2);
    assert_eq!(p.keys_of(RT), &[K, k2]);
    p.forget(RT);
    assert!(p.keys_of(RT).is_empty());
}

#[test]
fn bounded_tables() {
    let mut p = Policy::new(Mode::Log);
    for t in 0..(MAX_PARENTS as u64 + 10) {
        p.attach(&Attach {
            key: Key {
                parent: t,
                view: 0,
                aspect: ASPECT_COLOR,
            },
            ..att(LoadUse::Overwrite)
        });
    }
    assert_eq!(p.parents.len(), MAX_PARENTS);
    assert_eq!(
        p.read(MAX_PARENTS as u64 + 5, ASPECT_ALL, true, |_| false),
        Read::default()
    );
    for v in 0..(MAX_KEYS_PER_PARENT as u64 + 5) {
        p.attach(&Attach {
            key: Key {
                parent: 0,
                view: v + 1,
                aspect: ASPECT_COLOR,
            },
            ..att(LoadUse::Overwrite)
        });
    }
    assert_eq!(p.keys_of(0).len(), MAX_KEYS_PER_PARENT);
    for _ in 0..(MAX_ORDINALS + 4) {
        p.attach(&att(LoadUse::Overwrite));
    }
    assert!(p.keys[&K].hist.len() <= MAX_ORDINALS);
}

#[test]
fn command_uses() {
    let mut got = vec![];
    ext_uses(&Ext::CopyResource { dst: 2, src: 3 }, |u| got.push(u));
    ext_uses(
        &Ext::Readback {
            resource: 4,
            subresource: 0,
            src_box: None,
            offset: 0,
            len: 0,
            row_pitch: 0,
            depth_pitch: 0,
        },
        |u| got.push(u),
    );
    core_uses(
        &Cmd::Present {
            texture: 5,
            hwnd: 0,
            sync_interval: 0,
            flags: 0,
        },
        |u| got.push(u),
    );
    ext_uses(&Ext::Discard { id: 6 }, |u| got.push(u));
    assert_eq!(
        got,
        vec![Use::Read(3), Use::OverwriteAll(2), Use::Pin(4), Use::Pin(5)]
    );
}

#[test]
fn placed_format_views() {
    assert!(placed_needs_format_views(27, false)); // R8G8B8A8_TYPELESS
    assert!(!placed_needs_format_views(28, false)); // R8G8B8A8_UNORM
    assert!(placed_needs_format_views(45, true)); // D24_UNORM_S8_UINT
    assert!(!placed_needs_format_views(10, false)); // R16G16B16A16_FLOAT
    // X8 and aliased render targets / UAVs read through swizzled views, which need no usage
    assert!(!placed_needs_format_views(88, false)); // B8G8R8X8_UNORM
    assert!(dxgi_typeless(39) && !dxgi_typeless(41)); // R32_TYPELESS, R32_FLOAT
}

#[test]
fn memoryless_can_be_refused_or_stopped() {
    let mut p = Policy::new(Mode::On);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    assert!(p.tracked(RT) && !p.tracked(99));
    assert!(p.transient(RT));
    assert!(p.keep_resident(RT));
    assert!(!p.transient(RT) && !p.keep_resident(RT));
    // a dirty frame, then three clean ones make it transient again
    for _ in 0..4 {
        dead_frame(&mut p);
    }
    assert!(p.transient(RT));
    assert_eq!(p.stop_memoryless(), vec![RT]);
    assert_eq!(p.mode, Mode::Stores);
    for _ in 0..4 {
        let d = dead_frame(&mut p);
        assert!(d.dont_care && !d.memoryless);
    }
    assert!(!p.transient(RT));
}

#[test]
fn heap_writes_pin_the_named_objects() {
    let words: [u32; 8] = [1, 40, 0, 0, 2, 41, 16, 64];
    let entries = crate::List::Slice(&words);
    let mut got = vec![];
    ext_uses(
        &Ext::HeapWrite {
            heap: 9,
            first: 0,
            entries,
        },
        |u| got.push(u),
    );
    assert_eq!(got, vec![Use::Pin(40), Use::Pin(41)]);
}

#[test]
fn created_placed_and_shared_textures_are_pinned() {
    // A pin on an object the command creates applies after the command ran
    let mut got = vec![];
    ext_uses(&Ext::OpenSharedTexture { id: 3, key: 9 }, |u| got.push(u));
    ext_uses(&Ext::ShareTexture { id: 4, key: 9 }, |u| got.push(u));
    ext_uses(
        &Ext::Place {
            resource: 5,
            heap: 1,
            offset: 0,
            size: 64,
        },
        |u| got.push(u),
    );
    assert_eq!(got, vec![Use::PinCreated(3), Use::Pin(4)]);
    // placed and sparse textures are pinned by their attachment
    let mut p = Policy::new(Mode::On);
    for _ in 0..6 {
        let d = p.attach(&Attach {
            pinned: true,
            ..att(LoadUse::Overwrite)
        });
        assert!(!d.dont_care && !d.memoryless);
        assert!(p.frame().is_empty());
    }
    assert!(p.pinned(RT) && !p.transient(RT));
    // a pin that lands on a transient texture makes it resident again
    let mut q = Policy::new(Mode::On);
    for _ in 0..4 {
        dead_frame(&mut q);
    }
    assert!(q.transient(RT));
    let d = q.attach(&Attach {
        pinned: true,
        ..att(LoadUse::Overwrite)
    });
    assert!(d.fallback && !d.dont_care && !q.transient(RT));
}

#[test]
fn a_load_through_another_view_reads_every_view() {
    // Drawn through one view (sRGB), loaded through another (UNORM)
    let k2 = Key {
        parent: RT,
        view: 11,
        aspect: ASPECT_COLOR,
    };
    let mut p = Policy::new(Mode::Stores);
    for _ in 0..6 {
        assert!(!p.attach(&att(LoadUse::Overwrite)).dont_care);
        let d = p.attach(&Attach {
            key: k2,
            ..att(LoadUse::Load)
        });
        assert_eq!(d.miss, Read::default());
        p.frame();
    }
    assert_eq!(p.take_stats().misses, 0);
    // a load through a view that no longer fits the table still reads the others
    let mut q = Policy::new(Mode::Stores);
    for v in 0..MAX_KEYS_PER_PARENT as u64 {
        q.attach(&Attach {
            key: Key {
                parent: RT,
                view: 100 + v,
                aspect: ASPECT_COLOR,
            },
            ..att(LoadUse::Overwrite)
        });
    }
    q.take_stats();
    for _ in 0..3 {
        q.frame();
        q.attach(&Attach {
            key: Key {
                parent: RT,
                view: 100,
                aspect: ASPECT_COLOR,
            },
            ..att(LoadUse::Overwrite)
        });
    }
    assert!(q.speculated(RT));
    let d = q.attach(&att(LoadUse::Load));
    assert!(d.miss.miss && !q.speculated(RT));
}

#[test]
fn pins_survive_a_full_table() {
    // A pin is never dropped for want of room
    let mut p = Policy::new(Mode::Stores);
    for t in 0..MAX_PARENTS as u64 {
        p.attach(&Attach {
            key: Key {
                parent: 1000 + t,
                view: 0,
                aspect: ASPECT_COLOR,
            },
            ..att(LoadUse::Overwrite)
        });
    }
    p.read(RT, ASPECT_ALL, true, |_| false);
    assert!(p.pinned(RT) && !p.tracked(RT));
    p.forget(1000);
    for _ in 0..6 {
        assert!(!dead_frame(&mut p).dont_care);
    }
    assert!(p.tracked(RT) && p.pinned(RT));
    // forgetting the texture (its identity is reused) drops the pin
    p.forget(RT);
    assert!(!p.pinned(RT));
}

#[test]
fn turning_it_all_off_releases_the_transients() {
    // The transients become resident again when speculation stops
    let mut p = Policy::new(Mode::On);
    for _ in 0..3 {
        dead_frame(&mut p);
    }
    assert!(p.transient(RT));
    let mut all = Read::default();
    for t in 0..u64::from(MAX_MISSED) {
        let key = Key {
            parent: 100 + t,
            view: 1,
            aspect: ASPECT_COLOR,
        };
        for _ in 0..4 {
            p.attach(&Attach {
                key,
                eligible: false,
                ..att(LoadUse::Overwrite)
            });
            p.frame();
        }
        let r = p.read(100 + t, ASPECT_ALL, false, |_| false);
        all.disabled_all |= r.disabled_all;
    }
    assert!(all.disabled_all && !p.transient(RT));
    assert_eq!(p.take_released(), vec![RT]);
    assert!(p.take_released().is_empty());
    for _ in 0..4 {
        let d = dead_frame(&mut p);
        assert!(!d.dont_care && !d.memoryless);
    }
    assert!(p.take_released().is_empty() && !p.transient(RT));
}

#[test]
fn census_follows_each_store_to_its_next_use() {
    let mut p = Policy::new(Mode::Log);
    assert!(p.take_census().is_empty(), "off by default");
    p.set_census(true);
    // sig 7 clears and stores K; the next frame's clear proves it dead, then a load reads it
    dead_frame(&mut p);
    dead_frame(&mut p);
    let c = p.take_census();
    assert_eq!(
        c[&7],
        SigUse {
            attaches: 2,
            loaded_bytes: 0,
            stored_bytes: 200,
            read_bytes: 0,
            dead_bytes: 100,
            exact_bytes: 0,
            spec_bytes: 0,
        }
    );
    let mut b = att(LoadUse::Load);
    b.sig = 8;
    p.attach(&b);
    let c = p.take_census();
    assert_eq!((c[&8].loaded_bytes, c[&8].stored_bytes), (100, 100));
    assert_eq!(
        c[&7].read_bytes, 100,
        "sig 7's pending store was read by sig 8's load"
    );
    // an exact kill: overwritten and not stored
    p.exact_kill(K);
    p.attach(&att(LoadUse::Overwrite));
    assert_eq!(p.take_census()[&8].exact_bytes, 100);
    p.set_census(false);
    p.attach(&att(LoadUse::Overwrite));
    assert!(p.take_census().is_empty());
}

#[test]
fn a_clear_depth_load_stencil_pass_predicts_the_dead_depth_store() {
    let kd = Key {
        parent: RT,
        view: 101,
        aspect: ASPECT_DEPTH,
    };
    let ks = Key {
        parent: RT,
        view: 102,
        aspect: ASPECT_STENCIL,
    };
    let group = [
        Attach {
            key: kd,
            bytes: 400,
            ..att(LoadUse::Overwrite)
        },
        Attach {
            key: ks,
            bytes: 100,
            ..att(LoadUse::Load)
        },
    ];

    // With aspect-aware mode ON (`VMMATE_TBDR_ASPECT=1`), stencil's Load does not resolve
    // depth's pending store of the same encoder, so depth predicts dead after MIN_STREAK frames
    // and the census counts depth's dead/spec bytes accurately.
    let mut p = Policy::new(Mode::Stores);
    p.set_aspect_aware(true);
    p.set_census(true);
    let mut decs = Vec::new();
    for _ in 0..=(MIN_STREAK as usize) {
        p.attach_group(&group, &mut decs);
        assert!(!decs[1].miss.miss, "stencil load must not miss depth");
        p.frame();
    }
    assert!(
        decs[0].dont_care,
        "depth store in D32S8 CL pass must be predicted dead after MIN_STREAK frames"
    );
    assert!(!decs[1].dont_care, "loaded stencil store stays live");
    // One more frame confirms depth is a hit and census records dead+spec bytes, not depth reads.
    p.attach_group(&group, &mut decs);
    assert!(decs[0].dont_care && !decs[1].miss.miss);
    let s = p.take_stats();
    assert_eq!((s.hits, s.misses), (1, 0));
    let c = p.take_census();
    // 3 previous frames resolved: depth had 2 dead (800) + 1 spec (400); stencil had 3 reads (300).
    assert_eq!(c[&7].dead_bytes, 800);
    assert_eq!(c[&7].spec_bytes, 400);
    assert_eq!(c[&7].read_bytes, 300);

    // With aspect-aware mode OFF (default = main), the old self-clobber behaviour is unchanged.
    let mut off = Policy::new(Mode::Stores);
    assert!(!off.aspect_aware());
    for _ in 0..=(MIN_STREAK as usize + 1) {
        off.attach_group(&group, &mut decs);
        off.frame();
    }
    assert!(
        !decs[0].dont_care,
        "with switch off, old single-phase behaviour is unchanged"
    );
}

#[test]
fn a_depth_srv_does_not_miss_a_predicted_stencil_store() {
    let kd = Key {
        parent: RT,
        view: 101,
        aspect: ASPECT_DEPTH,
    };
    let ks = Key {
        parent: RT,
        view: 102,
        aspect: ASPECT_STENCIL,
    };
    let group = [
        Attach {
            key: kd,
            bytes: 400,
            ..att(LoadUse::Overwrite)
        },
        Attach {
            key: ks,
            bytes: 100,
            ..att(LoadUse::Overwrite)
        },
    ];

    // With aspect-aware mode ON (`VMMATE_TBDR_ASPECT=1`), a depth-only SRV read leaves
    // stencil's predicted store intact, while a stencil SRV or ASPECT_ALL read still misses.
    let mut p = Policy::new(Mode::Stores);
    p.set_aspect_aware(true);
    let mut decs = Vec::new();
    // Frame 0..=MIN_STREAK: depth is read by a depth SRV every frame, stencil is overwritten
    // every frame -> stencil predicts dead, depth stays live.
    for _ in 0..=(MIN_STREAK as usize) {
        p.attach_group(&group, &mut decs);
        let r = p.read(RT, ASPECT_DEPTH, false, |_| false);
        assert!(
            !r.miss,
            "depth-only SRV read must not miss predicted stencil store"
        );
        p.frame();
    }
    assert!(!decs[0].dont_care, "depth is read every frame");
    assert!(
        decs[1].dont_care,
        "stencil predicted dead despite depth SRV"
    );
    // Now a stencil SRV read after the encoder ended DOES miss stencil.
    p.attach_group(&group, &mut decs);
    assert!(decs[1].dont_care);
    let r_stencil = p.read(RT, ASPECT_STENCIL, false, |_| false);
    assert!(r_stencil.miss && r_stencil.first_miss);

    // An ASPECT_ALL read (copy/resolve/readback/unknown) still misses stencil.
    let mut p_all = Policy::new(Mode::Stores);
    p_all.set_aspect_aware(true);
    for _ in 0..=(MIN_STREAK as usize) {
        p_all.attach_group(&group, &mut decs);
        p_all.frame();
    }
    p_all.attach_group(&group, &mut decs);
    assert!(decs[1].dont_care);
    assert!(p_all.read(RT, ASPECT_ALL, false, |_| false).miss);

    // With aspect-aware mode OFF (default = main), the old aspect-blind miss is unchanged.
    let mut off = Policy::new(Mode::Stores);
    for _ in 0..=(MIN_STREAK as usize) {
        off.attach_group(&group, &mut decs);
        off.frame();
    }
    off.attach_group(&group, &mut decs);
    assert!(decs[1].dont_care);
    assert!(
        off.read(RT, ASPECT_DEPTH, false, |_| false).miss,
        "with switch off, Policy::read stays aspect-blind"
    );
}

#[test]
fn same_encoder_colour_clear_and_load_do_not_self_clobber() {
    let k0 = Key {
        parent: RT,
        view: 201,
        aspect: ASPECT_COLOR,
    };
    let k1 = Key {
        parent: RT,
        view: 202,
        aspect: ASPECT_COLOR,
    };
    let group = [
        Attach {
            key: k0,
            bytes: 200,
            ..att(LoadUse::Overwrite)
        },
        Attach {
            key: k1,
            bytes: 200,
            ..att(LoadUse::Load)
        },
    ];
    let mut p = Policy::new(Mode::Stores);
    p.set_aspect_aware(true);
    let mut decs = Vec::new();
    // Frame 0 installs k0 and k1; neither self-resolves within the encoder.
    p.attach_group(&group, &mut decs);
    assert!(p.keys[&k0].pending.is_some());
    assert!(p.keys[&k1].pending.is_some());
    // Cross-encoder colour Load of k1 STILL reads prior k0 (any-view colour rule preserved).
    let mut q = Policy::new(Mode::Stores);
    q.set_aspect_aware(true);
    for _ in 0..6 {
        q.attach_group(&[group[0]], &mut decs);
        assert!(!decs[0].dont_care);
        q.attach_group(&[group[1]], &mut decs);
        assert!(!decs[0].miss.miss);
        q.frame();
    }
    assert_eq!(q.take_stats().misses, 0);
}

#[test]
fn depth_read_still_makes_transient_d32s8_resident() {
    let kd = Key {
        parent: RT,
        view: 101,
        aspect: ASPECT_DEPTH,
    };
    let ks = Key {
        parent: RT,
        view: 102,
        aspect: ASPECT_STENCIL,
    };
    let group = [
        Attach {
            key: kd,
            bytes: 400,
            ..att(LoadUse::Overwrite)
        },
        Attach {
            key: ks,
            bytes: 100,
            ..att(LoadUse::Overwrite)
        },
    ];
    let mut p = Policy::new(Mode::On);
    p.set_aspect_aware(true);
    let mut decs = Vec::new();
    for _ in 0..MIN_TRANSIENT {
        p.attach_group(&group, &mut decs);
        p.frame();
    }
    assert!(p.transient(RT));
    // A depth-only SRV read must still force the memoryless texture back to resident storage.
    let r = p.read(RT, ASPECT_DEPTH, false, |_| false);
    assert!(r.fallback && !p.transient(RT));
}

#[test]
fn srv_and_uav_commands_emit_read_view() {
    let views = [10u32, 11];
    let mut got = vec![];
    core_uses(
        &Cmd::SetShaderResources {
            stage: crate::cmd::ShaderStage::Pixel,
            start_slot: 0,
            views: crate::List::Slice(&views),
        },
        |u| got.push(u),
    );
    ext_uses(
        &Ext::SetUnorderedAccessViews {
            stage: crate::cmd::ShaderStage::Compute,
            start_slot: 0,
            views: crate::List::Slice(&views),
            counts: crate::List::Slice(&[]),
        },
        |u| got.push(u),
    );
    assert_eq!(
        got,
        vec![
            Use::ReadView(10),
            Use::ReadView(11),
            Use::ReadView(10),
            Use::ReadView(11),
        ]
    );
}

#[test]
fn duplicate_key_in_attach_group_does_not_drop_pending_or_miss_read() {
    let mut p = Policy::new(Mode::Stores);
    p.set_aspect_aware(true);
    p.set_census(true);
    let mut decs = Vec::new();
    // Warm K at ordinal 0 to MIN_STREAK while ordinal 1 has streak 0.
    for _ in 0..=(MIN_STREAK as usize) {
        p.attach_group(&[att(LoadUse::Overwrite)], &mut decs);
        p.frame();
    }
    p.take_stats();
    p.take_census();
    // Now attach K twice in the same encoder (duplicate MRT binding).
    let dup = [att(LoadUse::Overwrite), att(LoadUse::Overwrite)];
    p.attach_group(&dup, &mut decs);
    // Neither slot may silently speculate DontCare while the other overwrites ks.pending.
    assert!(
        !decs[0].dont_care && !decs[1].dont_care,
        "duplicate key in one encoder must not split dont_care across slots: {decs:?}"
    );
    assert_eq!(
        p.keys[&K].ordinal, 1,
        "duplicate key must not advance ordinal twice"
    );
    let r = p.read(RT, ASPECT_COLOR, false, |_| false);
    assert!(!r.miss);
    let s = p.take_stats();
    assert_eq!(s.spec_stores, 0);
    let c = p.take_census();
    assert_eq!(c[&7].stored_bytes, 100);
    assert_eq!(c[&7].read_bytes, 100);
}

#[test]
fn full_key_table_forces_transient_texture_resident() {
    // Both single-phase attach and two-phase attach_group must untransient a texture when a
    // 33rd key overflows MAX_KEYS_PER_PARENT (otherwise Metal renders into Purgeable::Empty).
    for aspect_aware in [false, true] {
        let mut p = Policy::new(Mode::On);
        p.set_aspect_aware(aspect_aware);
        let mut decs = Vec::new();
        for _ in 0..MIN_TRANSIENT {
            for v in 0..MAX_KEYS_PER_PARENT as u64 {
                let a = Attach {
                    key: Key {
                        parent: RT,
                        view: 1000 + v,
                        aspect: ASPECT_COLOR,
                    },
                    ..att(LoadUse::Overwrite)
                };
                if aspect_aware {
                    p.attach_group(&[a], &mut decs);
                } else {
                    p.attach(&a);
                }
            }
            p.frame();
        }
        assert!(p.transient(RT), "aspect_aware={aspect_aware}");
        let overflow = Attach {
            key: Key {
                parent: RT,
                view: 9999,
                aspect: ASPECT_COLOR,
            },
            ..att(LoadUse::Overwrite)
        };
        let d = if aspect_aware {
            p.attach_group(&[overflow], &mut decs);
            decs[0]
        } else {
            p.attach(&overflow)
        };
        assert!(
            d.fallback && !d.memoryless && !p.transient(RT),
            "overflowing MAX_KEYS_PER_PARENT must force resident (aspect_aware={aspect_aware}): {d:?}"
        );
    }
}

#[test]
fn transient_parent_memoryless_is_coherent_across_sibling_attachments() {
    let kd = Key {
        parent: RT,
        view: 101,
        aspect: ASPECT_DEPTH,
    };
    let ks = Key {
        parent: RT,
        view: 102,
        aspect: ASPECT_STENCIL,
    };
    let mut p = Policy::new(Mode::On);
    p.set_aspect_aware(true);
    let mut decs = Vec::new();
    // Depth reaches MIN_STREAK and parent becomes transient (MIN_TRANSIENT clean frames).
    for _ in 0..MIN_TRANSIENT {
        p.attach_group(
            &[Attach {
                key: kd,
                bytes: 400,
                ..att(LoadUse::Overwrite)
            }],
            &mut decs,
        );
        p.frame();
    }
    assert!(p.transient(RT));
    p.take_stats();
    // Now attach depth (predicted & substitutable) alongside stencil (not predicted yet).
    // Parent cannot be memoryless; neither sibling may claim memoryless or bump stats.memoryless.
    p.attach_group(
        &[
            Attach {
                key: kd,
                bytes: 400,
                ..att(LoadUse::Overwrite)
            },
            Attach {
                key: ks,
                bytes: 100,
                ..att(LoadUse::Overwrite)
            },
        ],
        &mut decs,
    );
    assert!(
        !decs[0].memoryless && !decs[1].memoryless,
        "siblings of one parent must agree on memoryless: {decs:?}"
    );
    assert!(
        decs[0].fallback || decs[1].fallback,
        "transient parent must fall back to resident: {decs:?}"
    );
    assert!(!p.transient(RT));
    assert_eq!(p.take_stats().memoryless, 0);
}

#[test]
fn abort_parent_pessimizes_pending_transient_and_streaks() {
    for aspect_aware in [false, true] {
        let kd = Key {
            parent: RT,
            view: 101,
            aspect: ASPECT_DEPTH,
        };
        let ks = Key {
            parent: RT,
            view: 102,
            aspect: ASPECT_STENCIL,
        };
        let group = [
            Attach {
                key: kd,
                bytes: 400,
                ..att(LoadUse::Overwrite)
            },
            Attach {
                key: ks,
                bytes: 100,
                ..att(LoadUse::Overwrite)
            },
        ];
        let mut p = Policy::new(Mode::On);
        p.set_aspect_aware(aspect_aware);
        let mut decs = Vec::new();
        for _ in 0..MIN_TRANSIENT {
            p.attach_group(&group, &mut decs);
            p.frame();
        }
        assert!(p.transient(RT));
        // Simulate a pass whose attach_group ran before Metal returned nil.
        p.attach_group(&group, &mut decs);
        assert!(decs[0].dont_care && decs[0].memoryless);
        assert!(p.keys[&kd].pending.is_some());

        // Conservative pessimization on failure: clears transient, pending stores, and streaks,
        // and pins RT so no later pass (even with shifted ordinals) can speculate DontCare or
        // memoryless on it.
        assert!(p.abort_parent(RT));
        assert!(!p.transient(RT));
        assert!(p.keys[&kd].pending.is_none());
        assert!(p.keys[&ks].pending.is_none());

        p.attach_group(&group, &mut decs);
        assert!(!decs[0].dont_care && !decs[0].memoryless);
        assert!(!decs[1].dont_care && !decs[1].memoryless);
        p.frame();
        p.attach_group(&group, &mut decs);
        assert!(!decs[0].dont_care && !decs[0].memoryless);
    }
}
