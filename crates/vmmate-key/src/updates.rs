//! Which new versions a license key includes (`VMMATE_LICENCE`).

use crate::{State, Versions};

impl State {
    /// Last day included by the saved key when a version built on UTC `day` needs a renewal;
    /// `None` when it installs without one. A version without a day counts as included.
    pub fn renewal(&self, day: Option<u16>, security_fix: bool) -> Option<u16> {
        if security_fix {
            return None;
        }
        match self {
            State::Licensed(key) => match key.versions {
                Versions::Until(last) if day.is_some_and(|d| !key.covers(d)) => Some(last),
                Versions::Until(_) | Versions::Lifetime => None,
            },
            State::NotStarted | State::Trial { .. } | State::Ended | State::KeyUnreadable => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Key;

    fn key(versions: Versions) -> Key {
        Key {
            order: [1; 10],
            bought: 20_500,
            versions,
        }
    }

    #[test]
    fn renewal_checks_day_security_fix_and_every_state() {
        let last = 20_900;
        let timed = State::Licensed(key(Versions::Until(last)));
        assert_eq!(timed.renewal(Some(last - 1), false), None);
        assert_eq!(timed.renewal(Some(last), false), None, "included last day");
        assert_eq!(
            timed.renewal(Some(last + 1), false),
            Some(last),
            "day after"
        );
        assert_eq!(timed.renewal(None, false), None, "no day");
        for day in [Some(last + 1), None] {
            assert_eq!(timed.renewal(day, true), None, "security fix stays free");
        }

        let lifetime = State::Licensed(key(Versions::Lifetime));
        for day in [Some(u16::MAX), None] {
            assert_eq!(lifetime.renewal(day, false), None);
            assert_eq!(lifetime.renewal(day, true), None);
        }

        for other in [
            State::NotStarted,
            State::Trial { days_left: 14 },
            State::Trial { days_left: 1 },
            State::Ended,
            State::KeyUnreadable,
        ] {
            assert_eq!(other.renewal(Some(last + 1), false), None, "{other:?}");
            assert_eq!(other.renewal(None, true), None, "{other:?}");
        }
    }
}
