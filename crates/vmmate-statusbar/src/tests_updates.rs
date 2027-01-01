//! Tests for update choice by license, renewal checks, UI state, copy and action tags (VMMATE_LICENCE).

use std::path::Path;

use vmmate_key::{Key, Licence, SavedKey, Versions};

use crate::backend::{Preflight, SelfTest, UpdateCheck, UpdateError, UpdateOffer, UpdateStep};
use crate::copy;
use crate::fixtures;
use crate::model::{Action, App, Effect, Msg, POLL_MS};
use crate::prefs::Prefs;
use crate::view::{self, El, Icon, MenuId};

const DAY: u64 = 86_400;
const LAST_DAY: u16 = 20_900;
const NOW_S: u64 = (LAST_DAY as u64 + 10) * DAY;
const ORDER: [u8; 10] = [0x39, 0x7d, 0x7b, 0x95, 0x94, 0xff, 0x50, 0x13, 0x5a, 0xea];

fn ready() -> App {
    let mut a = App::new(
        Prefs {
            launched: true,
            setup_done: true,
            auto_update: false,
            ..Prefs::default()
        },
        Path::new("/Applications/vmmate.app/Contents/MacOS/vmmate"),
        '.',
        1_000,
    );
    a.wall_s = NOW_S;
    a.update(Msg::Launched);
    a.update(Msg::Preflight(Preflight::default()));
    a.update(Msg::SetupDone(Ok(SelfTest {
        passed: true,
        diagnostics: String::new(),
    })));
    a
}

fn key(versions: Versions) -> Key {
    Key {
        order: ORDER,
        bought: 20_535,
        versions,
    }
}

fn licensed(versions: Versions) -> Licence {
    Licence {
        key: SavedKey::Good(key(versions)),
        trial_started: None,
    }
}

fn offer_built(day: u16, security_fix: bool) -> UpdateOffer {
    UpdateOffer {
        day: Some(day),
        security_fix,
        ..fixtures::offer()
    }
}

/// `newest` with an older version from the key's last day and one from the day before.
fn with_earlier(newest: UpdateOffer) -> UpdateOffer {
    let older = |version: &str, build, day| UpdateOffer {
        version: version.into(),
        build,
        ..offer_built(day, false)
    };
    UpdateOffer {
        earlier: vec![
            older("0.1.9", 202610201200, LAST_DAY),
            older("0.1.8", 202610191200, LAST_DAY - 1),
        ],
        ..newest
    }
}

#[test]
fn a_late_customer_gets_the_newest_version_the_key_includes() {
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(LAST_DAY)))));
    let offer = with_earlier(offer_built(LAST_DAY + 1, false));
    let fx = a.update(Msg::UpdateChecked {
        manual: true,
        result: UpdateCheck::Available(offer.clone()),
    });
    assert!(fx.contains(&Effect::OfferUpdate(copy::update_available(
        &offer.earlier[0]
    ))));
    assert_eq!(a.update_choice(), Some((&offer.earlier[0], None)));
    assert!(a.update_ready());
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::InstallUpdate { force_stop: false }]
    );

    // A renewed key, a lifetime key and a trial get the newest version.
    for lic in [
        licensed(Versions::Until(LAST_DAY + 365)),
        licensed(Versions::Lifetime),
        Licence {
            key: SavedKey::None,
            trial_started: Some(NOW_S),
        },
    ] {
        a.update(Msg::LicenceRead(Some(lic)));
        assert_eq!(a.update_choice(), Some((&offer, None)), "{lic:?}");
    }

    // A key that ended before all of them: the newest version and its last day.
    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(
        LAST_DAY - 2,
    )))));
    assert_eq!(a.update_choice(), Some((&offer, Some(LAST_DAY - 2))));
    assert!(!a.update_ready());

    // A needed security fix: the newest version that has it, whatever the key includes.
    let fixed = with_earlier(offer_built(LAST_DAY + 1, true));
    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(LAST_DAY)))));
    a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(fixed.clone()),
    });
    assert_eq!(a.update_choice(), Some((&fixed, None)));
}

fn has_banner(a: &App) -> bool {
    view::screen(a)
        .els
        .iter()
        .any(|e| matches!(e, El::Banner { .. }))
}

fn update_menu_entry(a: &App) -> Option<view::MenuEntry> {
    view::menu(a)
        .into_iter()
        .find(|e| e.id == MenuId::InstallUpdate)
}

#[test]
fn expired_key_shows_renewal_without_nagging() {
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(LAST_DAY)))));
    let offer = offer_built(LAST_DAY + 1, false);

    // Manual check refreshes the licence first while licensing is active.
    assert_eq!(
        a.update(Msg::Act(Action::CheckUpdates)),
        vec![Effect::ReadLicence, Effect::CheckUpdates { manual: true }]
    );

    // Manual check offers renewal instead of install.
    let fx = a.update(Msg::UpdateChecked {
        manual: true,
        result: UpdateCheck::Available(offer.clone()),
    });
    assert!(fx.contains(&Effect::OfferRenewal(copy::update_renewal(
        &offer, LAST_DAY
    ))));
    assert!(!fx.iter().any(|e| matches!(e, Effect::OfferUpdate(_))));
    assert_eq!(a.update_renewal(), Some(LAST_DAY));
    assert!(!a.update_ready());

    // No banner, normal icon and status, normal (not bold) enabled menu entry.
    assert_eq!(view::icon(&a), Icon::Idle);
    assert_eq!(view::status_line(&a), copy::ST_READY);
    assert!(!has_banner(&a));
    let item = update_menu_entry(&a).expect("renewal menu item");
    assert_eq!(item.title, copy::MENU_UPDATE_RENEWAL);
    assert!(item.enabled);
    assert!(!item.bold);

    // InstallUpdate emits only OfferRenewal and does not start an install.
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::OfferRenewal(copy::update_renewal(&offer, LAST_DAY))]
    );
    assert_eq!(a.updating, None);

    // UpdateStopConfirmed must not install when a renewal is needed.
    assert!(a.update(Msg::UpdateStopConfirmed).is_empty());
    assert_eq!(a.updating, None);

    // Automatic check stays silent.
    let mut auto = ready();
    auto.update(Msg::LicenceRead(Some(licensed(Versions::Until(LAST_DAY)))));
    let fx = auto.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(offer),
    });
    assert!(!fx.iter().any(|e| matches!(
        e,
        Effect::OfferRenewal(_) | Effect::OfferUpdate(_) | Effect::Alert(_)
    )));
    assert_eq!(auto.update_renewal(), Some(LAST_DAY));
}

#[test]
fn included_last_day_uses_normal_update_path() {
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(LAST_DAY)))));
    let offer = offer_built(LAST_DAY, false);

    let fx = a.update(Msg::UpdateChecked {
        manual: true,
        result: UpdateCheck::Available(offer.clone()),
    });
    assert!(fx.contains(&Effect::OfferUpdate(copy::update_available(&offer))));
    assert_eq!(a.update_renewal(), None);
    assert!(a.update_ready());
    assert_eq!(view::icon(&a), Icon::Update);
    assert_eq!(view::status_line(&a), copy::ST_UPDATE);
    assert!(has_banner(&a));
    let item = update_menu_entry(&a).expect("install menu item");
    assert_eq!(item.title, copy::MENU_INSTALL_UPDATE);
    assert!(item.enabled);
    assert!(item.bold);
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::InstallUpdate { force_stop: false }]
    );
}

#[test]
fn other_licence_states_and_security_fixes_use_normal_update_path() {
    let cases = [
        (
            "lifetime",
            licensed(Versions::Lifetime),
            offer_built(LAST_DAY + 100, false),
        ),
        (
            "trial",
            Licence {
                key: SavedKey::None,
                trial_started: Some(NOW_S - 3 * DAY),
            },
            offer_built(LAST_DAY + 100, false),
        ),
        (
            "not started",
            Licence {
                key: SavedKey::None,
                trial_started: None,
            },
            offer_built(LAST_DAY + 100, false),
        ),
        (
            "ended",
            Licence {
                key: SavedKey::None,
                trial_started: Some(NOW_S - 20 * DAY),
            },
            offer_built(LAST_DAY + 100, false),
        ),
        (
            "unreadable",
            Licence {
                key: SavedKey::Unreadable,
                trial_started: None,
            },
            offer_built(LAST_DAY + 100, false),
        ),
        (
            "security fix",
            licensed(Versions::Until(LAST_DAY)),
            offer_built(LAST_DAY + 100, true),
        ),
    ];

    for (name, lic, offer) in cases {
        let mut a = ready();
        a.update(Msg::LicenceRead(Some(lic)));
        let fx = a.update(Msg::UpdateChecked {
            manual: true,
            result: UpdateCheck::Available(offer.clone()),
        });
        assert!(
            fx.contains(&Effect::OfferUpdate(copy::update_available(&offer))),
            "{name}: {fx:?}"
        );
        assert_eq!(a.update_renewal(), None, "{name}");
        assert!(a.update_ready(), "{name}");
        assert_eq!(view::icon(&a), Icon::Update, "{name}");
        assert_eq!(view::status_line(&a), copy::ST_UPDATE, "{name}");
        assert!(has_banner(&a), "{name}");
        let item = update_menu_entry(&a).expect(name);
        assert_eq!(item.title, copy::MENU_INSTALL_UPDATE, "{name}");
        assert!(item.bold, "{name}");
        assert_eq!(
            a.update(Msg::Act(Action::InstallUpdate)),
            vec![Effect::InstallUpdate { force_stop: false }],
            "{name}"
        );
    }
}

#[test]
fn renewed_key_allows_installing_same_offer() {
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(LAST_DAY)))));
    let offer = offer_built(LAST_DAY + 30, false);
    a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(offer.clone()),
    });
    assert_eq!(a.update_renewal(), Some(LAST_DAY));
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::OfferRenewal(copy::update_renewal(&offer, LAST_DAY))]
    );

    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(
        LAST_DAY + 365,
    )))));
    assert_eq!(a.update_renewal(), None);
    assert!(a.update_ready());
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::InstallUpdate { force_stop: false }]
    );
}

#[test]
fn update_done_needs_renewal_handles_known_and_stale_licence() {
    // Known renewal date: OfferRenewal.
    let mut a = ready();
    a.update(Msg::LicenceRead(Some(licensed(Versions::Until(LAST_DAY)))));
    let offer = offer_built(LAST_DAY + 1, false);
    a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(offer.clone()),
    });
    a.updating = Some(UpdateStep::Starting);
    assert_eq!(
        a.update(Msg::UpdateDone(Err(UpdateError::NeedsRenewal))),
        vec![Effect::OfferRenewal(copy::update_renewal(&offer, LAST_DAY))]
    );
    assert_eq!(a.updating, None);

    // Model state does not see a renewal (e.g. file changed on disk): ReadLicence + plain alert.
    let mut b = ready();
    b.update(Msg::LicenceRead(Some(licensed(Versions::Until(
        LAST_DAY + 100,
    )))));
    b.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(offer),
    });
    b.updating = Some(UpdateStep::Starting);
    assert_eq!(
        b.update(Msg::UpdateDone(Err(UpdateError::NeedsRenewal))),
        vec![
            Effect::ReadLicence,
            Effect::Alert(copy::UPDATE_NEEDS_RENEWAL.into()),
        ]
    );
    assert_eq!(b.updating, None);
}

#[test]
fn an_update_pauses_the_check_for_running_apps() {
    let mut a = ready();
    a.apps = vec![fixtures::sample_apps().remove(0)];
    a.update(Msg::UpdateChecked {
        manual: false,
        result: UpdateCheck::Available(fixtures::offer()),
    });
    a.update(Msg::MenuOpened);
    a.update(Msg::Running(Some(vec![a.apps[0].env.clone()])));
    let polls = |fx: &[Effect]| fx.contains(&Effect::PollRunning);
    let now = a.now_ms + POLL_MS;
    assert!(polls(&a.update(Msg::Tick(now))), "every 5 s without one");
    a.update(Msg::Act(Action::InstallUpdate));
    assert_eq!(a.updating, Some(UpdateStep::Starting));
    // the check that was under way answers and plans the next one
    let env = a.apps[0].env.clone();
    a.update(Msg::Running(Some(vec![env])));
    for i in 1..=3 {
        assert!(!polls(&a.update(Msg::Tick(now + i * POLL_MS))));
    }
    assert!(!polls(&a.update(Msg::MenuOpened)));

    for end in [
        Msg::UpdateDone(Err(UpdateError::Failed("x".into()))),
        Msg::UpdateDone(Err(UpdateError::AppsOpen)),
        Msg::UpdateDone(Err(UpdateError::NeedsRenewal)),
    ] {
        a.updating = Some(UpdateStep::Stopping);
        a.polling = true;
        assert!(polls(&a.update(end.clone())), "{end:?}: checked again");
    }
}

#[test]
fn licensing_off_ignores_the_days() {
    let mut a = ready();
    assert!(a.licence.is_none());
    assert_eq!(
        a.update(Msg::Act(Action::CheckUpdates)),
        vec![Effect::CheckUpdates { manual: true }]
    );
    let offer = with_earlier(offer_built(LAST_DAY + 1, false));
    let fx = a.update(Msg::UpdateChecked {
        manual: true,
        result: UpdateCheck::Available(offer.clone()),
    });
    assert!(fx.contains(&Effect::OfferUpdate(copy::update_available(&offer))));
    assert_eq!(a.update_renewal(), None);
    assert!(a.update_ready());
    assert_eq!(view::icon(&a), Icon::Update);
    assert_eq!(view::status_line(&a), copy::ST_UPDATE);
    assert!(has_banner(&a));
    let item = update_menu_entry(&a).expect("install menu item");
    assert_eq!(item.title, copy::MENU_INSTALL_UPDATE);
    assert!(item.bold);
    assert_eq!(
        a.update(Msg::Act(Action::InstallUpdate)),
        vec![Effect::InstallUpdate { force_stop: false }]
    );
}

#[test]
fn licence_renew_action_and_stable_action_tags() {
    let mut a = ready();
    assert_eq!(
        a.update(Msg::Act(Action::LicenceRenew)),
        vec![Effect::OpenUrl(copy::LICENCE_RENEW_URL)]
    );

    // Old action tag positions stay unchanged; LicenceRenew is appended at the end.
    assert_eq!(Action::CopyDiagnostics.tag(), 0);
    assert_eq!(Action::CheckUpdates.tag(), 1);
    assert_eq!(Action::InstallUpdate.tag(), 2);
    assert_eq!(Action::LicenceWindow.tag(), 37);
    assert_eq!(Action::LicenceDone.tag(), 44);
    assert_eq!(Action::LicenceRenew.tag(), 45);
    assert_eq!(Action::OpenWithVmmate.tag(), 46);
    assert_eq!(Action::ALL.len(), 47);
    assert_eq!(Action::ALL[45], Action::LicenceRenew);
    for (i, &act) in Action::ALL.iter().enumerate() {
        assert_eq!(act.tag(), i as isize);
        assert_eq!(Action::from_tag(act.tag()), Some(act));
    }
}

#[test]
fn renewal_copy_matches_wording() {
    assert_eq!(copy::LICENCE_RENEW_URL, "https://vmmate.com/renew");
    assert_eq!(copy::UPDATE_RENEW, "Renew…");
    assert_eq!(copy::MENU_UPDATE_RENEWAL, "New Version Needs a Renewal…");
    assert_eq!(
        copy::UPDATE_NEEDS_RENEWAL,
        "This version needs a renewal\nYour key doesn’t include it. This copy of VMMate keeps working."
    );
    let offer = offer_built(LAST_DAY + 1, false);
    let text = copy::update_renewal(&offer, LAST_DAY);
    let want = format!(
        "VMMate {} is available\nThis version needs a renewal. Your key includes new versions until {}.\n\nWithout a renewal, this copy of VMMate keeps working, and security fixes stay free.",
        offer.version,
        vmmate_key::date_text(LAST_DAY)
    );
    assert_eq!(text, want);
    assert!(!text.contains("  "));
    assert!(!text.contains(" \n"));
    let (title, body) = copy::split_alert(&text);
    assert_eq!(title, "VMMate 0.2.0 is available");
    assert!(body.contains("security fixes stay free"));
}
