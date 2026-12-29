use super::*;

/// MicrosoftEdgeUpdate's /handoff call on its IGoogleUpdate3 proxy, and
/// Chromium's ConfigureProxyBlanket / app-bound encryption's IElevator blanket: the same arguments.
fn edge() -> SetArgs<'static> {
    SetArgs {
        authn_svc: RPC_C_AUTHN_DEFAULT,
        authz_svc: RPC_C_AUTHZ_DEFAULT,
        principal: Principal::Default,
        authn_level: RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
        imp_level: RPC_C_IMP_LEVEL_IMPERSONATE,
        auth_info: 0,
        capabilities: EOAC_DYNAMIC_CLOAKING,
    }
}

/// Upstream Omaha's SetProxyBlanketAllowImpersonate (common/update3_utils.cc).
fn omaha() -> SetArgs<'static> {
    SetArgs {
        authn_level: RPC_C_AUTHN_LEVEL_DEFAULT,
        capabilities: EOAC_DEFAULT,
        ..edge()
    }
}

#[test]
fn edges_blanket_is_accepted_and_resolved() {
    let b = apply(&Blanket::process_default(), &edge()).unwrap();
    assert_eq!(
        b,
        Blanket {
            authn_svc: RPC_C_AUTHN_WINNT,
            authz_svc: RPC_C_AUTHZ_NONE,
            principal: None,
            authn_level: RPC_C_AUTHN_LEVEL_PKT_PRIVACY,
            imp_level: RPC_C_IMP_LEVEL_IMPERSONATE,
            auth_info: 0,
            capabilities: EOAC_DYNAMIC_CLOAKING,
        }
    );
    let b = apply(&Blanket::process_default(), &omaha()).unwrap();
    assert_eq!(b.authn_level, RPC_C_AUTHN_LEVEL_CONNECT);
    assert_eq!(b.imp_level, RPC_C_IMP_LEVEL_IMPERSONATE);
    assert_eq!(b.capabilities, EOAC_NONE);
}

#[test]
fn invalid_arguments_are_refused_as_windows_does() {
    let d = Blanket::process_default();
    let bad = [
        SetArgs {
            authn_svc: 0xdead_beef,
            ..edge()
        },
        SetArgs {
            authz_svc: 7,
            ..edge()
        },
        SetArgs {
            authn_level: 7,
            ..edge()
        },
        SetArgs {
            imp_level: 5,
            ..edge()
        },
        SetArgs {
            capabilities: 0x2,
            ..edge()
        },
        SetArgs {
            capabilities: 0x1000,
            ..edge()
        },
        SetArgs {
            capabilities: EOAC_STATIC_CLOAKING | EOAC_DYNAMIC_CLOAKING,
            ..edge()
        },
        SetArgs {
            auth_info: 0x1000,
            ..edge()
        },
        SetArgs {
            auth_info: 0x1000,
            capabilities: EOAC_STATIC_CLOAKING,
            ..edge()
        },
        SetArgs {
            authn_svc: RPC_C_AUTHN_WINNT,
            authn_level: RPC_C_AUTHN_LEVEL_NONE,
            ..edge()
        },
    ];
    for (i, a) in bad.iter().enumerate() {
        assert_eq!(apply(&d, a), Err(E_INVALIDARG), "case {i}: {a:?}");
    }
    let good = [
        SetArgs {
            auth_info: COLE_DEFAULT,
            ..edge()
        },
        SetArgs {
            auth_info: 0x1000,
            capabilities: EOAC_MUTUAL_AUTH,
            ..edge()
        },
        SetArgs {
            capabilities: SET_BLANKET_CAPS & !EOAC_STATIC_CLOAKING,
            ..edge()
        },
        SetArgs {
            authn_svc: RPC_C_AUTHN_GSS_NEGOTIATE,
            authz_svc: RPC_C_AUTHZ_NAME,
            ..edge()
        },
        SetArgs {
            authn_svc: RPC_C_AUTHN_NONE,
            authn_level: RPC_C_AUTHN_LEVEL_NONE,
            ..edge()
        },
        SetArgs {
            authn_level: RPC_C_AUTHN_LEVEL_NONE,
            ..edge()
        },
        SetArgs {
            imp_level: RPC_C_IMP_LEVEL_DELEGATE,
            ..edge()
        },
    ];
    for (i, a) in good.iter().enumerate() {
        assert!(apply(&d, a).is_ok(), "case {i}: {a:?}");
    }
}

#[test]
fn defaults_resolve_and_level_none_means_no_authentication() {
    let d = Blanket::process_default();
    let b = apply(
        &d,
        &SetArgs {
            authn_level: RPC_C_AUTHN_LEVEL_NONE,
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(
        (b.authn_svc, b.authn_level),
        (RPC_C_AUTHN_NONE, RPC_C_AUTHN_LEVEL_NONE)
    );
    let b = apply(
        &d,
        &SetArgs {
            authn_svc: RPC_C_AUTHN_NONE,
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(
        (b.authn_svc, b.authn_level),
        (RPC_C_AUTHN_NONE, RPC_C_AUTHN_LEVEL_NONE)
    );
    let b = apply(
        &d,
        &SetArgs {
            imp_level: RPC_C_IMP_LEVEL_DEFAULT,
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(b.imp_level, RPC_C_IMP_LEVEL_IDENTIFY);
    let b = apply(
        &d,
        &SetArgs {
            capabilities: EOAC_DEFAULT | EOAC_MUTUAL_AUTH,
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(b.capabilities, EOAC_MUTUAL_AUTH);
    let b = apply(
        &d,
        &SetArgs {
            auth_info: 0x1234_0000,
            capabilities: 0,
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(b.auth_info, 0x1234_0000);
    let b = apply(
        &b,
        &SetArgs {
            auth_info: COLE_DEFAULT,
            capabilities: 0,
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(b.auth_info, 0);
}

#[test]
fn null_principal_keeps_the_previous_one_and_default_clears_it() {
    let name: Vec<u16> = "host/server".encode_utf16().collect();
    let d = Blanket::process_default();
    let b = apply(
        &d,
        &SetArgs {
            principal: Principal::Name(&name),
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(b.principal.as_deref(), Some(&name[..]));
    let kept = apply(
        &b,
        &SetArgs {
            principal: Principal::Keep,
            ..edge()
        },
    )
    .unwrap();
    assert_eq!(kept.principal.as_deref(), Some(&name[..]));
    let cleared = apply(&b, &edge()).unwrap();
    assert_eq!(cleared.principal, None);
}

#[test]
fn targets_follow_windows_answers() {
    assert_eq!(check_target(true, Kind::Interface, 0), Err(E_INVALIDARG));
    assert_eq!(check_target(false, Kind::NotProxy, 0), Err(E_NOINTERFACE));
    assert_eq!(
        check_target(false, Kind::Interface, MSHCTX_DIFFERENTMACHINE),
        Err(E_NOTIMPL)
    );
    assert_eq!(check_target(false, Kind::Interface, 0), Ok(()));
    assert_eq!(check_target(false, Kind::Unknown, 1), Ok(()));
    assert_eq!(
        check_target(false, Kind::from_abi(9), 0),
        Err(E_NOINTERFACE)
    );

    assert_eq!(
        check_copy(false, true, Kind::Interface, 0),
        Err(E_INVALIDARG)
    );
    assert_eq!(
        check_copy(true, false, Kind::Interface, 0),
        Err(E_INVALIDARG)
    );
    assert_eq!(
        check_copy(false, false, Kind::Unknown, 0),
        Err(E_INVALIDARG)
    );
    assert_eq!(
        check_copy(false, false, Kind::NotProxy, 0),
        Err(E_NOINTERFACE)
    );
    assert_eq!(check_copy(false, false, Kind::Interface, 0), Ok(()));
}

#[test]
fn blankets_are_per_interface_proxy_and_go_with_their_manager() {
    let r = Registry::new();
    r.set(0x100, 0x110, &edge()).unwrap();
    assert_eq!(
        r.get(0x100, 0x110).authn_level,
        RPC_C_AUTHN_LEVEL_PKT_PRIVACY
    );
    assert_eq!(r.get(0x100, 0x120), Blanket::process_default());
    assert_eq!(r.get(0x200, 0x110), Blanket::process_default());

    assert_eq!(
        r.set(
            0x100,
            0x110,
            &SetArgs {
                imp_level: 9,
                ..edge()
            }
        ),
        Err(E_INVALIDARG)
    );
    assert_eq!(
        r.get(0x100, 0x110).imp_level,
        RPC_C_IMP_LEVEL_IMPERSONATE,
        "a refused set changes nothing"
    );

    r.set(0x100, 0x120, &omaha()).unwrap();
    r.set(0x200, 0x210, &edge()).unwrap();
    r.set(0xff, usize::MAX, &edge()).unwrap();
    r.set(0x101, 0, &edge()).unwrap();
    assert_eq!(r.len(), 5);
    r.forget(0x100);
    assert_eq!(r.len(), 3);
    assert_eq!(r.get(0x100, 0x110), Blanket::process_default());
    assert_eq!(
        r.get(0x200, 0x210).authn_level,
        RPC_C_AUTHN_LEVEL_PKT_PRIVACY
    );
    assert_eq!(
        r.get(0xff, usize::MAX).authn_level,
        RPC_C_AUTHN_LEVEL_PKT_PRIVACY
    );
    r.reset(0x200, 0x210);
    assert_eq!(r.get(0x200, 0x210), Blanket::process_default());
}

#[test]
fn concurrent_sets_never_tear_a_blanket() {
    let r = std::sync::Arc::new(Registry::new());
    let threads: Vec<_> = (0..8)
        .map(|t| {
            let r = r.clone();
            std::thread::spawn(move || {
                for i in 0..500 {
                    let a = if (t + i) % 2 == 0 { edge() } else { omaha() };
                    r.set(1, i % 4, &a).unwrap();
                    let b = r.get(1, i % 4);
                    assert!(
                        b == apply(&Blanket::process_default(), &edge()).unwrap()
                            || b == apply(&Blanket::process_default(), &omaha()).unwrap()
                    );
                }
                r.forget(2);
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(r.len(), 4);
}
