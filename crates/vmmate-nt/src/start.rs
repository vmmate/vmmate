// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K5.5: process start, what a pre-started loader (a "spare") does before its
//! claim (docs/designs/k5-sections.md §18).
//!
//! A spare has loaded ntdll.so and waits for the program it becomes. After the claim, Wine's
//! `__wine_main` first parks the main thread in a Core Foundation run loop (`apple_main_thread`):
//! `MPTaskIsPreemptive` (Multiprocessing Services' main-thread record, whose first use creates the
//! process's os_log state, about 0.9 ms) and `CFNotificationCenterGetDistributedCenter`; and
//! `init_locale` asks Core Foundation for the current locale and the preferred languages when no
//! `LANG`/`LC_*` names one (about 2 ms the first time in a process: the locale cache, the
//! preferences daemon). Both are process-wide one-time initialisations that depend on nothing the
//! claim brings (the main thread is the spare's own main thread; the locale comes from the user's
//! preferences, not from the environment), so the spare does them while it waits and the program's
//! start finds them done. The locale is warmed only when the spare's own environment names no
//! locale, as the claim's environment normally does not either (it is the creator's).
//!
//! Switch: `VMMATE_NT_OFF=spare_warm`.

use crate::family::Family;

/// What to warm: Multiprocessing Services and the distributed notification center.
pub const WARM_APPLE: u32 = 1;
/// The Core Foundation locale and preferred languages.
pub const WARM_LOCALE: u32 = 2;

/// Is the locale left to Core Foundation by Wine's `init_locale` with these variables? Any
/// non-empty `LC_ALL` names one (even `C`, which Wine reads as en-US); so does a `LANG` other than
/// `C`/`POSIX`; otherwise `LC_CTYPE` and `LC_MESSAGES` both must. A wrong guess only warms in vain
/// or not at all.
pub fn locale_from_cf(get: &dyn Fn(&str) -> Option<&'static [u8]>) -> bool {
    let set = |k: &str| get(k).is_some_and(|v| !v.is_empty() && v != b"C" && v != b"POSIX");
    let all = get("LC_ALL").is_some_and(|v| !v.is_empty());
    !(all || set("LANG") || (set("LC_CTYPE") && set("LC_MESSAGES")))
}

/// Decides the warm-up (pure; tested).
pub fn decide(cfg: &crate::config::Config, get: &dyn Fn(&str) -> Option<&'static [u8]>) -> u32 {
    if !cfg.routes_to_rust(b"spare_warm", Family::Proc) {
        return 0;
    }
    WARM_APPLE | if locale_from_cf(get) { WARM_LOCALE } else { 0 }
}

fn getenv(k: &str) -> Option<&'static [u8]> {
    let mut name = [0u8; 32];
    if k.len() >= name.len() {
        return None;
    }
    name[..k.len()].copy_from_slice(k.as_bytes());
    // SAFETY: a NUL-terminated name; the value lives as long as the environment is not changed,
    // and the spare changes nothing before its claim.
    unsafe {
        let v = libc::getenv(name.as_ptr().cast());
        (!v.is_null()).then(|| core::ffi::CStr::from_ptr(v).to_bytes())
    }
}

/// The spare's warm-up before it waits (`WARM_*` bits; 0: none).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_nt_spare_warm() -> u32 {
    decide(crate::config(), &getenv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn env(
        vars: &'static [(&'static str, &'static str)],
    ) -> impl Fn(&str) -> Option<&'static [u8]> {
        move |k| vars.iter().find(|v| v.0 == k).map(|v| v.1.as_bytes())
    }

    #[test]
    fn warm_up_follows_the_switch_and_the_locale_variables() {
        let none = env(&[]);
        assert_eq!(decide(&Config::default(), &none), WARM_APPLE | WARM_LOCALE);
        let lang = env(&[("LANG", "en_NZ.UTF-8")]);
        assert_eq!(decide(&Config::default(), &lang), WARM_APPLE);
        assert_eq!(
            decide(&Config::default(), &env(&[("LANG", "")])),
            WARM_APPLE | WARM_LOCALE,
            "an empty LANG names nothing"
        );
        assert_eq!(
            decide(&Config::default(), &env(&[("LC_ALL", "C")])),
            WARM_APPLE,
            "Wine reads LC_ALL=C as en-US"
        );
        assert_eq!(
            decide(&Config::default(), &env(&[("LANG", "C")])),
            WARM_APPLE | WARM_LOCALE,
            "LANG=C leaves the locale to Core Foundation"
        );
        assert_eq!(
            decide(&Config::default(), &env(&[("LC_CTYPE", "de_DE.UTF-8")])),
            WARM_APPLE | WARM_LOCALE,
            "the user locale (LC_MESSAGES) still comes from Core Foundation"
        );
        assert_eq!(
            decide(
                &Config::default(),
                &env(&[("LC_CTYPE", "de_DE.UTF-8"), ("LC_MESSAGES", "de_DE.UTF-8")])
            ),
            WARM_APPLE
        );
        let off = Config::from_env(&env(&[("VMMATE_NT_OFF", "spare_warm")]));
        assert_eq!(decide(&off, &none), 0);
        let proc_off = Config::from_env(&env(&[("VMMATE_NT_PROC", "0")]));
        assert_eq!(decide(&proc_off, &none), 0);
        let nt_off = Config::from_env(&env(&[("VMMATE_NT", "0")]));
        assert_eq!(decide(&nt_off, &none), 0);
    }
}
