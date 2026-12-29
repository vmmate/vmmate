//! Which of installer intel's silent steps the controller runs (`Runtime::install_silent`,
//! `VMMATE_INSTALLER_INTEL=1`, docs/designs/installer-intel.md): only a sure installer's own
//! steps, never an uninstaller's, each checked by [`crate::fetch::substitute`] before any runs.

use vmmate_compatdb::Installer;

/// The commands to run for `inst` (the installer at `file`, a C:\\ path), or why it opens with
/// its windows instead.
pub(crate) fn silent_plan(
    inst: &Installer,
    file: &str,
) -> Result<Vec<(String, Vec<String>)>, String> {
    // intel already marks uninstallers not sure; kept here as well, so a change
    // there can never make the controller remove an app unattended
    if inst.flavor == Some("uninstaller") {
        return Err("an uninstaller: it never runs unattended".into());
    }
    if !inst.sure || inst.silent.is_empty() {
        return Err(inst
            .note
            .unwrap_or("no documented unattended mode for this installer: open it with its windows")
            .into());
    }
    let cmds: Vec<(String, Vec<String>)> = inst
        .silent
        .iter()
        .map(|s| (s.program.clone(), s.args.clone()))
        .collect();
    // refused steps run nothing (the scratch folder is made later: a placeholder checks the shape)
    if let Some(e) = cmds
        .iter()
        .find_map(|(p, a)| crate::fetch::substitute(p, a, file, Some("C:\\x")).err())
    {
        return Err(e.to_string());
    }
    Ok(cmds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_compatdb::Step;

    /// The installer's copy in the environment (a name with spaces, as people's files have).
    const F: &str = "C:\\vmmate\\install\\My Setup 1.0.exe";

    fn seed(name: &str) -> Vec<u8> {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fuzz/seeds/installer_intel")
            .join(name);
        std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    fn sure(program: &str, args: &[&str]) -> Installer {
        Installer {
            kind: "iexpress",
            silent: vec![Step {
                program: program.into(),
                args: args.iter().map(|a| (*a).into()).collect(),
            }],
            sure: true,
            ..Installer::default()
        }
    }

    /// Every sure plan intel makes from the committed installer seeds passes the step check, and
    /// each program it becomes is a C:\\ path the runner takes.
    #[test]
    fn intel_plans_of_the_seeds_run_only_checked_paths() {
        let dir = Some("C:\\windows\\temp\\vmmate-install-1-2-3");
        let mut sure_kinds = vec![];
        for name in [
            "burn",
            "chainer",
            "iexpress",
            "inno",
            "inno-old",
            "inno-unins",
            "installshield",
            "msi",
            "msi-long-refs",
            "nsis",
            "sfx7z",
            "program",
            "apphost",
        ] {
            let Some(inst) = vmmate_compatdb::installer_intel(&seed(name)).installer else {
                continue;
            };
            let Ok(cmds) = silent_plan(&inst, F) else {
                continue;
            };
            sure_kinds.push(inst.kind);
            for (p, a) in cmds {
                let (prog, _) = crate::fetch::substitute(&p, &a, F, dir).unwrap();
                crate::engine::dos_to_host(std::path::Path::new("/env"), &prog)
                    .unwrap_or_else(|e| panic!("{name}: {prog}: {e}"));
            }
        }
        // the seeds' sure kinds (installshield's installscript-msi and the 7z SFX are not sure)
        for k in ["wix-burn", "ms-chainer", "iexpress", "inno", "msi", "nsis"] {
            assert!(sure_kinds.contains(&k), "{k}: {sure_kinds:?}");
        }
    }

    /// A program under `{dir}` comes from the file's bytes (IExpress `RUNPROGRAM`): anything
    /// that leaves the scratch folder, or is not an .exe/.msi, is refused before a step runs.
    #[test]
    fn a_step_outside_the_scratch_folder_runs_nothing() {
        for (p, a) in [
            ("{dir}\\..\\..\\windows\\system32\\cmd.exe", &[][..]),
            ("{dir}\\C:\\x.exe", &[][..]),
            ("{dir}\\run.bat", &[][..]),
            ("{dir}\\a b.exe", &[][..]),
            ("C:\\windows\\system32\\cmd.exe", &["/c", "x"][..]),
            ("{file}", &["/T:{dir}\\..\\x"][..]),
            ("{file}", &["/D={env}"][..]),
        ] {
            let e = silent_plan(&sure(p, a), F).unwrap_err();
            assert!(e.contains("refused"), "{p} {a:?}: {e}");
        }
        // with a good second step, a bad first one still refuses the whole plan
        let mut two = sure("{file}", &["/Q", "/T:{dir}"]);
        two.silent.push(Step {
            program: "{dir}\\..\\x.exe".into(),
            args: vec![],
        });
        assert!(silent_plan(&two, F).is_err());
        assert_eq!(
            silent_plan(&sure("{dir}\\DXSETUP.exe", &["/silent"]), F)
                .unwrap()
                .len(),
            1
        );
    }

    /// An uninstaller stays interactive even when its steps look sure; not sure or no steps too.
    #[test]
    fn uninstallers_and_unsure_installers_open_with_their_windows() {
        let mut u = sure("{file}", &["/S"]);
        u.kind = "nsis";
        u.flavor = Some("uninstaller");
        assert!(silent_plan(&u, F).unwrap_err().contains("uninstaller"));
        let mut n = sure("{file}", &["/S"]);
        n.sure = false;
        n.note = Some("a guess");
        assert_eq!(silent_plan(&n, F).unwrap_err(), "a guess");
        let mut e = sure("{file}", &[]);
        e.silent.clear();
        assert!(silent_plan(&e, F).is_err());
        // the NSIS seed is a sure installer: marked an uninstaller, the guard alone refuses it
        let mut nsis = vmmate_compatdb::installer_intel(&seed("nsis"))
            .installer
            .unwrap();
        nsis.flavor = Some("uninstaller");
        assert!(silent_plan(&nsis, F).is_err());
        // an Inno uninstaller (unins000.exe) is no installer for intel: nothing to run silently
        let unins = vmmate_compatdb::installer_intel(&seed("inno-unins")).installer;
        assert!(unins.is_none_or(|i| silent_plan(&i, F).is_err()));
    }
}
