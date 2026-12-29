//! The NVIDIA identity and DLSS front ends of a game launch (docs/designs/perfmode.md PM4).
//!
//! One decision function ([`apply_nvidia`]) sets both `VMMATE_UPSCALE_FRONTENDS` and
//! `VMMATE_UPSCALE_NGX` per launch from:
//! - kill switches (`VMMATE_UPSCALE_FRONTENDS=0`, `VMMATE_UPSCALE=off`, `VMMATE_UPSCALE_NGX=0`);
//! - the game's own recorded answer in `nvidia-games.json` (`vmmate_store::dlssask`, written by
//!   the menu-bar app from the person's click, and cleared from `On` to `NotNow` by the person's
//!   `nvidia_set("off")`: `On` turns both front ends and identity on for a game launch; `Off`
//!   keeps identity off; `NotNow` defers to the global setting);
//! - the person's global setting in `nvidia-ident.json` (off by default, auto, on), where a
//!   chosen `auto` (with `profile::dlss_signal` found) or `on` (for a game) also turns the front
//!   ends on for that launch.
//!
//! Where neither a per-game answer nor a global choice turns the identity on and the front ends
//! would not have been on before, they stay off. [`dlss_offer`] reports when an unanswered game
//! launch qualifies for the menu-bar app's first-launch question and launch notice.

use super::*;
use crate::profile::{DlssSignal, GameEvidence};
use vmmate_store::dlssask::Answer as DlssAnswer;

/// The person's setting, in the controller's home (`nvidia_set`; the status-bar app's "Offer DLSS
/// in Games (Reports an NVIDIA GPU)" menu).
pub const NVIDIA_FILE: &str = "nvidia-ident.json";

/// The largest setting file read; a bigger one is damaged (off), as in the status-bar app.
const NVIDIA_FILE_MAX: u64 = 4096;

/// The setting while the person has chosen none: off
/// (NVIDIA licenses DLSS to game makers for systems with NVIDIA GPUs; the person can still
/// choose auto or on, and a choice already saved is kept). The status-bar app's default
/// (vmmate-statusbar `prefs::DEFAULT_NVIDIA`) is the same.
pub const DEFAULT_NVIDIA: NvidiaMode = NvidiaMode::Off;

/// The controller's front-ends switch (`1` turns front ends on for game launches; `0` kills them).
const FRONTENDS: &str = "VMMATE_UPSCALE_FRONTENDS";

/// The controller's own A/B switch: `0` never serves (the kill switch), `1` serves wherever the
/// front ends serve unless the person chose off, even a launch that is not a game or ships no DLSS
/// (so a test probe works).
const NGX: &str = "VMMATE_UPSCALE_NGX";

/// The notice carried in a launch result when an unanswered game launch qualifies for the DLSS
/// offer and started with it off.
pub const DLSS_OFFER_NOTICE: &str = "This game can use Apple's upscaling through its DLSS option. It started with that off. The person can turn it on for this game in VMMate.";

/// The person's setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NvidiaMode {
    /// No launch sees an NVIDIA GPU.
    Off,
    /// A game launch sees one when the game ships DLSS itself (`profile::dlss_signal`).
    Auto,
    /// Every game launch sees one.
    On,
}

impl NvidiaMode {
    pub fn parse(s: &str) -> Option<NvidiaMode> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" => Some(NvidiaMode::Off),
            "auto" => Some(NvidiaMode::Auto),
            "on" => Some(NvidiaMode::On),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            NvidiaMode::Off => "off",
            NvidiaMode::Auto => "auto",
            NvidiaMode::On => "on",
        }
    }
}

#[derive(Serialize, Deserialize)]
struct NvidiaFile {
    mode: NvidiaMode,
}

/// The setting a launch decides with, and whether the person chose it (their file) or it is
/// [`DEFAULT_NVIDIA`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NvidiaSetting {
    pub mode: NvidiaMode,
    pub chosen: bool,
}

/// Inputs to [`dlss_offer`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct DlssOfferCheck {
    pub setting: NvidiaSetting,
    pub answer: Option<DlssAnswer>,
    pub evidence: GameEvidence,
    pub our_d3d: bool,
    pub upscale_off: bool,
    pub store_client: bool,
}

/// Whether `exe` names a known store client executable (Steam, Battle.net, Epic, EA, Ubisoft,
/// GOG).
pub(crate) fn is_store_client_exe(exe: &str) -> bool {
    let Some(base) = exe.rsplit(['\\', '/']).next() else {
        return false;
    };
    vmmate_storeguard::store::SPECS
        .iter()
        .flat_map(vmmate_storeguard::store::Spec::exe_names)
        .any(|n| base.eq_ignore_ascii_case(n))
}

impl Runtime {
    /// The person's setting: no file is no choice (the default); a file that cannot be read or
    /// parsed fails closed to the person's off, logged, so a damaged file never serves. A link at
    /// that name (dangling or not) is damaged: opened with O_NOFOLLOW, so only a missing name is
    /// no choice.
    pub(crate) fn nvidia_setting(&self) -> NvidiaSetting {
        use std::os::unix::fs::OpenOptionsExt;
        let path = self.home.join(NVIDIA_FILE);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path);
        let bytes = match file {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return NvidiaSetting {
                    mode: DEFAULT_NVIDIA,
                    chosen: false,
                };
            }
            Err(e) => Err(e.to_string()),
            Ok(f) => match f.metadata() {
                Ok(m) if !m.is_file() => Err("not a regular file".into()),
                Err(e) => Err(e.to_string()),
                Ok(_) => {
                    let mut b = Vec::new();
                    std::io::Read::read_to_end(
                        &mut std::io::Read::take(f, NVIDIA_FILE_MAX + 1),
                        &mut b,
                    )
                    .map_err(|e| e.to_string())
                    .and_then(|_| {
                        if b.len() as u64 > NVIDIA_FILE_MAX {
                            Err(format!("over {NVIDIA_FILE_MAX} bytes"))
                        } else {
                            Ok(b)
                        }
                    })
                }
            },
        };
        match bytes
            .and_then(|b| serde_json::from_slice::<NvidiaFile>(&b).map_err(|e| e.to_string()))
        {
            Ok(f) => NvidiaSetting {
                mode: f.mode,
                chosen: true,
            },
            Err(e) => {
                eprintln!(
                    "vmmate: {} unreadable ({e}): NVIDIA GPU for DLSS games off",
                    path.display()
                );
                NvidiaSetting {
                    mode: NvidiaMode::Off,
                    chosen: true,
                }
            }
        }
    }

    /// `nvidia_set`: the person's setting (`off`, `auto`, `on`), from each game's next launch.
    /// The person's alone, as the network default: refused to an agent.
    ///
    /// Choosing `off` first changes every `"on"` in `nvidia-games.json` to `"not_now"` so earlier
    /// per-game grants do not stay active after turning DLSS off globally (a per-game `"on"` saved
    /// afterwards still wins for that game).
    pub fn nvidia_set(&self, mode: &str) -> Result<Value> {
        if self.serves_agent() {
            return Err(Error::PolicyViolation(
                "the NVIDIA GPU for DLSS games is the person's setting (the status-bar app or `vmmate call nvidia_set`)".into(),
            ));
        }
        let mode = NvidiaMode::parse(mode)
            .ok_or_else(|| Error::InvalidArgument("mode: off, auto or on".into()))?;
        if mode == NvidiaMode::Off {
            vmmate_store::dlssask::clear_on(&self.home)
                .map_err(|e| Error::io("clear per-game DLSS answers", e))?;
        }
        let bytes = serde_json::to_vec_pretty(&NvidiaFile { mode })
            .map_err(|e| Error::io("serialize", e.into()))?;
        write_durable(&self.home.join(NVIDIA_FILE), &bytes)?;
        Ok(json!({"nvidia": mode.word(), "applies": "from each game's next launch"}))
    }

    /// Record `(id, exe)` in `nvidia-seen.json` when a real launch served the NVIDIA identity
    /// through the global `auto` or `on` setting. Failure is logged and never fails the launch.
    pub(super) fn note_seen_for_launch(
        &self,
        id: &str,
        exe: &str,
        decision: &NvidiaDecision,
        our_d3d: bool,
        launcher: bool,
    ) {
        if !decision.served_by_global || !our_d3d || launcher || is_store_client_exe(exe) {
            return;
        }
        if let Err(e) = vmmate_store::dlssask::note_seen(&self.home, id, exe) {
            eprintln!("vmmate: {}: {e}", vmmate_store::dlssask::SEEN_FILE);
        }
    }

    /// Whether an unanswered launch of `(id, exe)` qualifies for the first-launch DLSS offer.
    pub(crate) fn dlss_offer_for(
        &self,
        id: &str,
        dir: &Path,
        exe: &str,
        our_d3d: bool,
        upscale_off: bool,
        launcher: bool,
    ) -> bool {
        let setting = self.nvidia_setting();
        let answer = vmmate_store::dlssask::get(&self.home, id, exe);
        let store_client = launcher || is_store_client_exe(exe);
        if setting.chosen || answer.is_some() || !our_d3d || upscale_off || store_client {
            return false;
        }
        let evidence = crate::profile::game_evidence(dir, exe);
        dlss_offer(
            DlssOfferCheck {
                setting,
                answer,
                evidence,
                our_d3d,
                upscale_off,
                store_client,
            },
            || crate::profile::dlss_signal(dir, exe),
        )
    }
}

/// Result of [`apply_nvidia`] / [`apply_nvidia_under`]: the launch's log line and whether the
/// NVIDIA identity was served through the global `auto` or `on` setting (for `nvidia-seen.json`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NvidiaDecision {
    pub line: String,
    pub served_by_global: bool,
}

/// Decide both `VMMATE_UPSCALE_FRONTENDS` and `VMMATE_UPSCALE_NGX` for launch `cmd`
/// ([`ngx_wanted`] and `sync_upscalers` then follow the pushed variables).
///
/// Order:
/// - kill switches (`VMMATE_UPSCALE_FRONTENDS=0` in controller env, `VMMATE_UPSCALE=off` on the
///   launch, or `VMMATE_UPSCALE_NGX=0` in controller env): never;
/// - the game's own answer `On` with `GameEvidence::Game`: front ends and identity on for this
///   launch, whatever the global mode;
/// - the game's own answer `Off`: identity off;
/// - `NotNow`: no effect here, the global rules decide;
/// - global rules: the person's chosen `Off` is never; `VMMATE_UPSCALE_NGX=1` serves wherever
///   front ends already serve; `Off` default is never; non-game is never; `On` serves for a game
///   (and turns front ends on when chosen); `Auto` serves when `signal` is found (and turns front
///   ends on when chosen).
///
/// Returns the launch's log line and whether global `auto` or `on` served the identity. Caveat: a
/// joined launch that is not served, next to a running served game in the same environment, still
/// finds the DLLs in system32 (`sync_upscalers` removes nothing while the environment is busy);
/// its `VMMATE_UPSCALE_NGX=0` keeps the real vendor (its vmmate_d3d serves no identity).
pub(super) fn apply_nvidia(
    cmd: &mut EngineCmd,
    setting: NvidiaSetting,
    answer: Option<DlssAnswer>,
    evidence: GameEvidence,
    signal: impl FnOnce() -> DlssSignal,
) -> NvidiaDecision {
    apply_nvidia_under(cmd, setting, answer, evidence, signal, &|k| {
        std::env::var(k).ok()
    })
}

/// [`apply_nvidia`] with the controller's environment given.
pub(super) fn apply_nvidia_under(
    cmd: &mut EngineCmd,
    setting: NvidiaSetting,
    answer: Option<DlssAnswer>,
    evidence: GameEvidence,
    signal: impl FnOnce() -> DlssSignal,
    get: &dyn Fn(&str) -> Option<String>,
) -> NvidiaDecision {
    cmd.env.retain(|(k, _)| k != FRONTENDS && k != NGX);
    let has = |key: &str, val: &str| cmd.env.iter().any(|(k, v)| k == key && v == val);
    let upscale_off = has("VMMATE_UPSCALE", "off");
    let temporal = has("VMMATE_UPSCALE", "temporal");
    let ctrl_fe = get(FRONTENDS).map(|v| v.trim().to_string());
    let fe_kill = ctrl_fe.as_deref() == Some("0");
    let fe_env = ctrl_fe.as_deref() == Some("1");
    let forced = get(NGX)
        .map(|v| v.trim().to_string())
        .filter(|v| v == "0" || v == "1");
    let ngx_kill = forced.as_deref() == Some("0");
    let ngx_force = forced.as_deref() == Some("1");
    let base_fe = evidence == GameEvidence::Game && !upscale_off && fe_env;
    let kill = fe_kill || upscale_off || ngx_kill;

    let mut why = format!(
        "setting {}{}",
        setting.mode.word(),
        if setting.chosen { "" } else { " default" }
    );
    let mut read = None;
    let mut turn_fe_on = false;
    let mut served_by_global = false;

    let served = if kill {
        false
    } else if answer == Some(DlssAnswer::On) && evidence == GameEvidence::Game {
        why.push_str(", this game's answer on");
        turn_fe_on = true;
        true
    } else if answer == Some(DlssAnswer::Off) {
        why.push_str(", this game's answer off");
        false
    } else {
        let person_off = setting.chosen && setting.mode == NvidiaMode::Off;
        if person_off {
            false
        } else if ngx_force && (base_fe || temporal) {
            true
        } else if evidence != GameEvidence::Game {
            false
        } else {
            match setting.mode {
                NvidiaMode::Off => false,
                NvidiaMode::On => {
                    if setting.chosen {
                        turn_fe_on = true;
                        served_by_global = true;
                        true
                    } else {
                        let ok = base_fe || temporal;
                        served_by_global = ok;
                        ok
                    }
                }
                NvidiaMode::Auto => {
                    if setting.chosen || base_fe || temporal {
                        let found = read.insert(signal()).found();
                        if found {
                            served_by_global = true;
                            if setting.chosen {
                                turn_fe_on = true;
                            }
                        }
                        found
                    } else {
                        false
                    }
                }
            }
        }
    };

    if fe_kill {
        why.push_str(&format!(", controller {FRONTENDS}=0"));
    }
    if let Some(v) = &forced {
        why.push_str(&format!(", controller {NGX}={v}"));
    }

    let frontends_on = base_fe || turn_fe_on;
    if frontends_on {
        cmd.env.push((FRONTENDS.into(), "1".into()));
    }
    let game = match evidence {
        GameEvidence::Game => "game",
        GameEvidence::NotGame => "not a game",
        GameEvidence::Unknown => "unknown",
    };
    let serves = frontends_on || temporal;
    if !serves {
        let line = if let Some(s) = read {
            format!(
                "vmmate: nvidia identity real vendor ({why}, game {game}, signal {})",
                s.text()
            )
        } else {
            format!("vmmate: nvidia identity real vendor ({why}, front ends off)")
        };
        return NvidiaDecision {
            line,
            served_by_global: false,
        };
    }
    cmd.env
        .push((NGX.into(), if served { "1" } else { "0" }.into()));
    NvidiaDecision {
        line: format!(
            "vmmate: nvidia identity {} ({why}, game {game}, signal {})",
            if served { "served" } else { "real vendor" },
            read.map_or_else(|| "not read".into(), |s| s.text())
        ),
        served_by_global: served && served_by_global,
    }
}

/// Whether an unanswered launch qualifies for the first-launch DLSS question/notice.
pub(crate) fn dlss_offer(check: DlssOfferCheck, signal: impl FnOnce() -> DlssSignal) -> bool {
    dlss_offer_under(check, signal, &|k| std::env::var(k).ok())
}

/// [`dlss_offer`] with the controller's environment given.
pub(crate) fn dlss_offer_under(
    check: DlssOfferCheck,
    signal: impl FnOnce() -> DlssSignal,
    get: &dyn Fn(&str) -> Option<String>,
) -> bool {
    if check.evidence != GameEvidence::Game
        || check.answer.is_some()
        || check.setting.chosen
        || !check.our_d3d
        || check.upscale_off
        || check.store_client
    {
        return false;
    }
    if get(FRONTENDS).is_some_and(|v| v.trim() == "0") || get(NGX).is_some_and(|v| v.trim() == "0")
    {
        return false;
    }
    signal().found()
}

#[cfg(test)]
mod tests {
    use super::super::tests::{NoEngine, test_runtime};
    use super::*;
    use std::cell::Cell;

    fn cmd(env: &[(&str, &str)]) -> EngineCmd {
        EngineCmd {
            program: PathBuf::from("wine"),
            args: vec![],
            env: env
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        }
    }

    fn var(c: &EngineCmd, key: &str) -> Vec<String> {
        c.env
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.to_string_lossy().into_owned())
            .collect()
    }

    fn ngx(c: &EngineCmd) -> Vec<String> {
        var(c, NGX)
    }

    fn fe(c: &EngineCmd) -> Vec<String> {
        var(c, FRONTENDS)
    }

    fn set(mode: NvidiaMode, chosen: bool) -> NvidiaSetting {
        NvidiaSetting { mode, chosen }
    }

    struct Outcome {
        ngx: Vec<String>,
        fe: Vec<String>,
        wanted: bool,
        line: String,
        served_by_global: bool,
        read: bool,
    }

    fn decide_with(
        pre: &[(&str, &str)],
        setting: NvidiaSetting,
        answer: Option<DlssAnswer>,
        evidence: GameEvidence,
        signal: DlssSignal,
        ctrl: &[(&str, &str)],
    ) -> Outcome {
        let mut c = cmd(pre);
        let read = Cell::new(false);
        let get = |k: &str| {
            ctrl.iter()
                .find(|(ck, _)| *ck == k)
                .map(|(_, v)| (*v).to_string())
        };
        let dec = apply_nvidia_under(
            &mut c,
            setting,
            answer,
            evidence,
            || {
                read.set(true);
                signal
            },
            &get,
        );
        Outcome {
            ngx: ngx(&c),
            fe: fe(&c),
            wanted: ngx_wanted(&c),
            line: dec.line,
            served_by_global: dec.served_by_global,
            read: read.get(),
        }
    }

    /// Auto: a game without DLSS keeps the real vendor; a game shipping DLSS gets NGX; a
    /// non-game never does and its files are not read.
    #[test]
    fn auto_serves_only_games_that_ship_dlss() {
        let auto = set(NvidiaMode::Auto, true);
        let fe1 = &[(FRONTENDS, "1")];
        let o = decide_with(&[], auto, None, GameEvidence::Game, DlssSignal::None, fe1);
        assert_eq!(o.ngx, ["0"]);
        assert!(!o.wanted && o.read);
        assert_eq!(
            o.line,
            "vmmate: nvidia identity real vendor (setting auto, game game, signal none)"
        );
        let file = DlssSignal::File("nvngx_dlss.dll".into());
        let o = decide_with(&[], auto, None, GameEvidence::Game, file.clone(), fe1);
        assert_eq!(o.ngx, ["1"]);
        assert!(o.wanted);
        assert!(
            o.line.ends_with("signal file nvngx_dlss.dll)"),
            "{}",
            o.line
        );
        let o = decide_with(
            &[],
            auto,
            None,
            GameEvidence::Game,
            DlssSignal::Import("_nvngx.dll".into()),
            fe1,
        );
        assert_eq!((o.ngx, o.wanted), (vec!["1".to_string()], true));
        let o = decide_with(&[], auto, None, GameEvidence::Game, DlssSignal::Budget, fe1);
        assert_eq!(o.ngx, ["0"]);
        assert!(o.line.ends_with("signal budget)"), "{}", o.line);
        for e in [GameEvidence::NotGame, GameEvidence::Unknown] {
            let pre = [("VMMATE_UPSCALE", "temporal")];
            let o = decide_with(&pre, auto, None, e, file.clone(), &[]);
            assert_eq!(o.ngx, ["0"], "{e:?}");
            assert!(!o.wanted && !o.read, "{e:?}");
            assert!(o.line.contains("signal not read"), "{}", o.line);
        }
    }

    /// The person's off always wins (the controller's force included); the controller's 0 beats
    /// on; with no choice made the default off can be forced (a test probe).
    #[test]
    fn off_always_wins_and_the_controller_switches() {
        let dlss = || DlssSignal::File("nvngx_dlss.dll".into());
        for (setting, ctrl) in [
            (set(NvidiaMode::Off, true), &[(FRONTENDS, "1")][..]),
            (
                set(NvidiaMode::Off, true),
                &[(FRONTENDS, "1"), (NGX, "1")][..],
            ),
            (
                set(NvidiaMode::On, true),
                &[(FRONTENDS, "1"), (NGX, "0")][..],
            ),
            (
                set(NvidiaMode::Auto, true),
                &[(FRONTENDS, "1"), (NGX, "0")][..],
            ),
            (set(NvidiaMode::Off, false), &[(FRONTENDS, "1")][..]),
        ] {
            let o = decide_with(&[], setting, None, GameEvidence::Game, dlss(), ctrl);
            assert_eq!(o.ngx, ["0"], "{setting:?} {ctrl:?}");
            assert!(!o.wanted && !o.read, "{setting:?} {ctrl:?}");
        }
        let o = decide_with(
            &[],
            set(NvidiaMode::Off, false),
            None,
            GameEvidence::Game,
            DlssSignal::None,
            &[(FRONTENDS, "1"), (NGX, " 1 ")],
        );
        assert_eq!(o.ngx, ["1"]);
        assert!(o.wanted);
        assert_eq!(
            o.line,
            "vmmate: nvidia identity served (setting off default, controller VMMATE_UPSCALE_NGX=1, game game, signal not read)"
        );
        // the force is an A/B switch: any program where the front ends serve
        let temporal = [("VMMATE_UPSCALE", "temporal")];
        let o = decide_with(
            &temporal,
            set(NvidiaMode::Auto, true),
            None,
            GameEvidence::Unknown,
            DlssSignal::None,
            &[(NGX, "1")],
        );
        assert_eq!((o.ngx, o.wanted), (vec!["1".to_string()], true));
        // another value is no switch
        let o = decide_with(
            &[],
            set(NvidiaMode::Off, false),
            None,
            GameEvidence::Game,
            DlssSignal::None,
            &[(FRONTENDS, "1"), (NGX, "yes")],
        );
        assert_eq!(o.ngx, ["0"]);
    }

    /// Chosen Auto (with signal) and On (with Game) turn front ends on; non-games and default Off
    /// without front ends stay off and drop stale env values.
    #[test]
    fn chosen_auto_and_on_turn_front_ends_on() {
        let dlss = DlssSignal::File("nvngx_dlss.dll".into());
        // Chosen On turns front ends on for a game even without VMMATE_UPSCALE_FRONTENDS in env.
        let o = decide_with(
            &[],
            set(NvidiaMode::On, true),
            None,
            GameEvidence::Game,
            DlssSignal::None,
            &[],
        );
        assert_eq!(o.fe, ["1"]);
        assert_eq!(o.ngx, ["1"]);
        assert!(o.wanted && !o.read);

        // Chosen Auto turns front ends on when signal is found, leaves them off when not found.
        let o = decide_with(
            &[],
            set(NvidiaMode::Auto, true),
            None,
            GameEvidence::Game,
            dlss.clone(),
            &[],
        );
        assert_eq!(o.fe, ["1"]);
        assert_eq!(o.ngx, ["1"]);
        assert!(o.wanted && o.read);

        let o = decide_with(
            &[],
            set(NvidiaMode::Auto, true),
            None,
            GameEvidence::Game,
            DlssSignal::None,
            &[],
        );
        assert!(o.fe.is_empty());
        assert!(o.ngx.is_empty());
        assert!(!o.wanted && o.read);

        // NotGame stays off even with chosen On; stale NGX / FRONTENDS values are dropped.
        for pre in [
            &[][..],
            &[("VMMATE_UPSCALE", "spatial")][..],
            &[(FRONTENDS, "1"), (NGX, "1")][..],
        ] {
            let o = decide_with(
                pre,
                set(NvidiaMode::On, true),
                None,
                GameEvidence::NotGame,
                dlss.clone(),
                &[],
            );
            assert!(
                o.fe.is_empty() && o.ngx.is_empty() && !o.wanted && !o.read,
                "{pre:?}"
            );
            assert_eq!(
                o.line,
                "vmmate: nvidia identity real vendor (setting on, front ends off)"
            );
        }
    }

    /// Decision table for per-game answers, global modes, kill switches, and non-games.
    #[test]
    fn per_game_answer_decision_table() {
        let dlss = || DlssSignal::File("nvngx_dlss.dll".into());

        // Answer On with global Off default turns front ends and identity on.
        let o = decide_with(
            &[],
            set(DEFAULT_NVIDIA, false),
            Some(DlssAnswer::On),
            GameEvidence::Game,
            DlssSignal::None,
            &[],
        );
        assert_eq!(o.fe, ["1"]);
        assert_eq!(o.ngx, ["1"]);
        assert!(o.wanted && !o.read);
        assert!(
            o.line.contains("this game's answer on"),
            "log names answer: {}",
            o.line
        );

        // Answer On also beats person's chosen Off.
        let o = decide_with(
            &[],
            set(NvidiaMode::Off, true),
            Some(DlssAnswer::On),
            GameEvidence::Game,
            DlssSignal::None,
            &[],
        );
        assert_eq!(o.fe, ["1"]);
        assert_eq!(o.ngx, ["1"]);
        assert!(o.wanted);
        assert!(o.line.contains("this game's answer on"), "{}", o.line);

        // Answer Off beats global On (without front ends: leaves front ends off too).
        let o = decide_with(
            &[],
            set(NvidiaMode::On, true),
            Some(DlssAnswer::Off),
            GameEvidence::Game,
            dlss(),
            &[],
        );
        assert!(o.fe.is_empty());
        assert!(o.ngx.is_empty());
        assert!(!o.wanted && !o.read);
        assert!(o.line.contains("this game's answer off"), "{}", o.line);

        // Answer Off beats global On even when controller env requests front ends.
        let o = decide_with(
            &[],
            set(NvidiaMode::On, true),
            Some(DlssAnswer::Off),
            GameEvidence::Game,
            dlss(),
            &[(FRONTENDS, "1")],
        );
        assert_eq!(o.fe, ["1"]);
        assert_eq!(o.ngx, ["0"]);
        assert!(!o.wanted);
        assert!(o.line.contains("this game's answer off"), "{}", o.line);

        // NotNow with default mode is off and pushes nothing.
        let o = decide_with(
            &[],
            set(DEFAULT_NVIDIA, false),
            Some(DlssAnswer::NotNow),
            GameEvidence::Game,
            dlss(),
            &[],
        );
        assert!(o.fe.is_empty() && o.ngx.is_empty() && !o.wanted && !o.read);

        // NotNow with chosen Auto is served (and turns front ends on).
        let o = decide_with(
            &[],
            set(NvidiaMode::Auto, true),
            Some(DlssAnswer::NotNow),
            GameEvidence::Game,
            dlss(),
            &[],
        );
        assert_eq!(o.fe, ["1"]);
        assert_eq!(o.ngx, ["1"]);
        assert!(o.wanted && o.read);
        assert!(!o.line.contains("this game's answer"), "{}", o.line);

        // Each kill switch beats answer On.
        for (pre, ctrl, label) in [
            (&[][..], &[(FRONTENDS, "0")][..], "FRONTENDS=0"),
            (
                &[("VMMATE_UPSCALE", "off")][..],
                &[][..],
                "VMMATE_UPSCALE=off",
            ),
            (&[][..], &[(NGX, "0")][..], "NGX=0"),
            (
                &[("VMMATE_UPSCALE", "temporal")][..],
                &[(FRONTENDS, "0")][..],
                "FRONTENDS=0 + temporal",
            ),
            (
                &[][..],
                &[(FRONTENDS, "1"), (NGX, "0")][..],
                "FRONTENDS=1 + NGX=0",
            ),
        ] {
            let o = decide_with(
                pre,
                set(NvidiaMode::On, true),
                Some(DlssAnswer::On),
                GameEvidence::Game,
                dlss(),
                ctrl,
            );
            assert!(!o.wanted && !o.read, "{label}: {}", o.line);
            assert!(
                o.ngx.is_empty() || o.ngx == ["0"],
                "{label}: ngx={:?}",
                o.ngx
            );
        }

        // NotGame with answer On stays off.
        let o = decide_with(
            &[],
            set(NvidiaMode::Off, false),
            Some(DlssAnswer::On),
            GameEvidence::NotGame,
            dlss(),
            &[],
        );
        assert!(o.fe.is_empty() && o.ngx.is_empty() && !o.wanted && !o.read);

        // No answer and default mode: exact same variables as before.
        let o = decide_with(
            &[],
            set(DEFAULT_NVIDIA, false),
            None,
            GameEvidence::Game,
            dlss(),
            &[],
        );
        assert!(o.fe.is_empty() && o.ngx.is_empty() && !o.wanted && !o.read);
        let o = decide_with(
            &[],
            set(DEFAULT_NVIDIA, false),
            None,
            GameEvidence::Game,
            dlss(),
            &[(FRONTENDS, "1")],
        );
        assert_eq!(o.fe, ["1"]);
        assert_eq!(o.ngx, ["0"]);
        assert!(!o.wanted && !o.read);
        let o = decide_with(
            &[("VMMATE_UPSCALE", "temporal")],
            set(DEFAULT_NVIDIA, false),
            None,
            GameEvidence::Game,
            dlss(),
            &[],
        );
        assert!(o.fe.is_empty());
        assert_eq!(o.ngx, ["0"]);
        assert!(!o.wanted && !o.read);
    }

    /// Offer conditions: true only when every condition holds; signal is not read when a cheap
    /// check already rejects.
    #[test]
    fn dlss_offer_conditions() {
        let base = DlssOfferCheck {
            setting: set(DEFAULT_NVIDIA, false),
            answer: None,
            evidence: GameEvidence::Game,
            our_d3d: true,
            upscale_off: false,
            store_client: false,
        };
        let dlss = || DlssSignal::File("nvngx_dlss.dll".into());
        let no_env = |_: &str| None;

        assert!(dlss_offer_under(base, dlss, &no_env));
        assert!(!dlss_offer_under(base, || DlssSignal::None, &no_env));
        assert!(!dlss_offer_under(base, || DlssSignal::Budget, &no_env));

        for (c, label) in [
            (
                DlssOfferCheck {
                    evidence: GameEvidence::NotGame,
                    ..base
                },
                "NotGame",
            ),
            (
                DlssOfferCheck {
                    evidence: GameEvidence::Unknown,
                    ..base
                },
                "Unknown",
            ),
            (
                DlssOfferCheck {
                    answer: Some(DlssAnswer::On),
                    ..base
                },
                "answer On",
            ),
            (
                DlssOfferCheck {
                    answer: Some(DlssAnswer::Off),
                    ..base
                },
                "answer Off",
            ),
            (
                DlssOfferCheck {
                    answer: Some(DlssAnswer::NotNow),
                    ..base
                },
                "answer NotNow",
            ),
            (
                DlssOfferCheck {
                    setting: set(NvidiaMode::Off, true),
                    ..base
                },
                "chosen Off",
            ),
            (
                DlssOfferCheck {
                    setting: set(NvidiaMode::Auto, true),
                    ..base
                },
                "chosen Auto",
            ),
            (
                DlssOfferCheck {
                    setting: set(NvidiaMode::On, true),
                    ..base
                },
                "chosen On",
            ),
            (
                DlssOfferCheck {
                    our_d3d: false,
                    ..base
                },
                "not our d3d",
            ),
            (
                DlssOfferCheck {
                    upscale_off: true,
                    ..base
                },
                "upscale off",
            ),
            (
                DlssOfferCheck {
                    store_client: true,
                    ..base
                },
                "store client",
            ),
        ] {
            let called = Cell::new(false);
            let got = dlss_offer_under(
                c,
                || {
                    called.set(true);
                    dlss()
                },
                &no_env,
            );
            assert!(!got && !called.get(), "{label}");
        }

        // Kill switches in controller env also suppress the offer without reading signal.
        for key in [FRONTENDS, NGX] {
            let called = Cell::new(false);
            let got = dlss_offer_under(
                base,
                || {
                    called.set(true);
                    dlss()
                },
                &|k| (k == key).then(|| "0".to_string()),
            );
            assert!(!got && !called.get(), "kill {key}=0");
        }

        assert!(is_store_client_exe(
            "C:\\Program Files (x86)\\Steam\\steam.exe"
        ));
        assert!(is_store_client_exe(
            "C:\\Program Files (x86)\\Epic Games\\Launcher\\Portal\\Binaries\\Win64\\EpicGamesLauncher.exe"
        ));
        assert!(!is_store_client_exe("C:\\Games\\Control\\Control.exe"));
    }

    /// A launch's command reads the person's setting and returns the line it logs; without the
    /// front ends (the default) nothing is pushed. Runs only without the controller's own upscale
    /// switches in this process.
    #[test]
    fn a_launch_reads_the_setting_and_returns_its_line() {
        if [
            "VMMATE_UPSCALE_FRONTENDS",
            "VMMATE_UPSCALE",
            "VMMATE_PERFMODE",
        ]
        .iter()
        .any(|k| std::env::var_os(k).is_some())
        {
            return;
        }
        let (rt, id, _dir, root) = test_runtime("nvidia-launch");
        let meta = rt.meta(&id).unwrap();
        let line = |rt: &Runtime| {
            let (cmd, _, _, _, dec) = rt
                .run_command(
                    &id,
                    &meta,
                    "C:\\app.exe",
                    &[],
                    &RunOptions::default(),
                    None,
                    None,
                )
                .unwrap();
            assert!(ngx(&cmd).is_empty(), "{}", dec.line);
            dec.line
        };
        assert_eq!(
            line(&rt),
            "vmmate: nvidia identity real vendor (setting off default, front ends off)"
        );
        rt.nvidia_set("off").unwrap();
        assert_eq!(
            line(&rt),
            "vmmate: nvidia identity real vendor (setting off, front ends off)"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn pe_importing(dlls: &[&str]) -> Vec<u8> {
        let mut body = vec![0u8; 0x800];
        let mut names = Vec::new();
        for (i, d) in dlls.iter().enumerate() {
            let name_rva = 0x1800 + names.len() as u32;
            names.extend_from_slice(d.as_bytes());
            names.push(0);
            let thunk_rva = 0x1400 + (i as u32) * 16;
            let o = i * 20;
            body[o..o + 4].copy_from_slice(&thunk_rva.to_le_bytes());
            body[o + 12..o + 16].copy_from_slice(&name_rva.to_le_bytes());
            body[o + 16..o + 20].copy_from_slice(&thunk_rva.to_le_bytes());
            let t = 0x400 + i * 16;
            body[t..t + 8].copy_from_slice(&((1u64 << 63) | 1).to_le_bytes());
        }
        body.extend_from_slice(&names);
        let lfanew = 0x40usize;
        let opt_size = 112 + 16 * 8;
        let st = lfanew + 24 + opt_size;
        let raw = 0x200usize;
        let mut v = vec![0u8; raw + body.len().div_ceil(0x200) * 0x200];
        v[..2].copy_from_slice(b"MZ");
        v[0x3c..0x40].copy_from_slice(&(lfanew as u32).to_le_bytes());
        v[lfanew..lfanew + 4].copy_from_slice(b"PE\0\0");
        let fh = lfanew + 4;
        let w16 = |v: &mut Vec<u8>, o: usize, x: u16| v[o..o + 2].copy_from_slice(&x.to_le_bytes());
        let w32 = |v: &mut Vec<u8>, o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
        w16(&mut v, fh, 0x8664);
        w16(&mut v, fh + 2, 1);
        w16(&mut v, fh + 16, opt_size as u16);
        w16(&mut v, fh + 18, 0x22);
        let o = fh + 20;
        w16(&mut v, o, 0x20b);
        v[o + 24..o + 32].copy_from_slice(&0x1_4000_0000u64.to_le_bytes());
        w32(&mut v, o + 32, 0x1000);
        w32(&mut v, o + 36, 0x200);
        w32(
            &mut v,
            o + 56,
            0x1000 + (body.len() as u32).div_ceil(0x1000) * 0x1000,
        );
        w32(&mut v, o + 60, 0x200);
        w16(&mut v, o + 68, 2);
        w32(&mut v, o + 108, 16);
        if !dlls.is_empty() {
            w32(&mut v, o + 120, 0x1000);
            w32(&mut v, o + 124, (dlls.len() as u32 + 1) * 20);
        }
        v[st..st + 5].copy_from_slice(b".data");
        w32(&mut v, st + 8, body.len() as u32);
        w32(&mut v, st + 12, 0x1000);
        w32(&mut v, st + 16, body.len().div_ceil(0x200) as u32 * 0x200);
        w32(&mut v, st + 20, raw as u32);
        v[raw..raw + body.len()].copy_from_slice(&body);
        v
    }

    /// An agent's controller never writes `nvidia-games.json`, and a person's recorded answer
    /// applies to the agent's launches as well.
    #[test]
    fn agent_launch_never_writes_dlss_answers_and_respects_saved_answer() {
        if [
            "VMMATE_UPSCALE_FRONTENDS",
            "VMMATE_UPSCALE",
            "VMMATE_UPSCALE_NGX",
            "VMMATE_PERFMODE",
        ]
        .iter()
        .any(|k| std::env::var_os(k).is_some())
        {
            return;
        }
        let (rt, id, dir, root) = test_runtime("nvidia-agent-dlss");
        let agent = Runtime::open(
            rt.home().to_path_buf(),
            Box::new(NoEngine(root.join("engine"))),
            Helpers::default(),
        )
        .unwrap();
        agent.serve_agent();

        // A game with a DLSS DLL in its folder.
        let gdir = dir.join("drive_c/Games/Demo");
        std::fs::create_dir_all(&gdir).unwrap();
        std::fs::write(gdir.join("nvngx_dlss.dll"), b"dll").unwrap();
        std::fs::write(
            gdir.join("demo.exe"),
            pe_importing(&["KERNEL32.dll", "d3d12.dll"]),
        )
        .unwrap();
        let exe = "C:\\Games\\Demo\\demo.exe";
        let meta = agent.meta(&id).unwrap();
        assert_eq!(crate::profile::game_evidence(&dir, exe), GameEvidence::Game);
        assert!(agent.dlss_offer_for(&id, &dir, exe, true, false, false));

        let (cmd, _, _, _, dec) = agent
            .run_command(&id, &meta, exe, &[], &RunOptions::default(), None, None)
            .unwrap();
        assert!(
            !rt.home().join(vmmate_store::dlssask::FILE).exists(),
            "agent launch must never create nvidia-games.json"
        );
        assert!(ngx(&cmd).is_empty(), "{}", dec.line);

        // Person saves On in the menu-bar app: agent's launch gets it too.
        vmmate_store::dlssask::set(rt.home(), &id, exe, DlssAnswer::On).unwrap();
        assert!(!agent.dlss_offer_for(&id, &dir, exe, true, false, false));
        let (cmd, _, _, _, dec) = agent
            .run_command(&id, &meta, exe, &[], &RunOptions::default(), None, None)
            .unwrap();
        assert_eq!(fe(&cmd), ["1"], "{}", dec.line);
        assert_eq!(ngx(&cmd), ["1"], "{}", dec.line);
        assert!(ngx_wanted(&cmd), "{}", dec.line);
        assert!(dec.line.contains("this game's answer on"), "{}", dec.line);

        let _ = std::fs::remove_dir_all(&root);
    }

    /// The setting file: the default without one, off with a damaged or unreadable one (880 row
    /// 437 N2), the person's choice round trips, a bad word is refused, and an agent can never
    /// set it.
    #[test]
    fn the_setting_is_the_persons_and_round_trips() {
        let (rt, _id, _dir, root) = test_runtime("nvidia-set");
        assert_eq!(rt.nvidia_setting(), set(DEFAULT_NVIDIA, false));
        assert_eq!(DEFAULT_NVIDIA, NvidiaMode::Off, "off by default");
        for m in [NvidiaMode::Auto, NvidiaMode::On, NvidiaMode::Off] {
            let v = rt.nvidia_set(&m.word().to_ascii_uppercase()).unwrap();
            assert_eq!(v["nvidia"], m.word());
            assert_eq!(rt.nvidia_setting(), set(m, true));
        }
        assert!(matches!(
            rt.nvidia_set("maybe"),
            Err(Error::InvalidArgument(_))
        ));
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        std::fs::write(rt.home().join(NVIDIA_FILE), b"{\"mode\": \"turbo\"}").unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        std::fs::remove_file(rt.home().join(NVIDIA_FILE)).unwrap();
        std::fs::create_dir(rt.home().join(NVIDIA_FILE)).unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        std::fs::remove_dir(rt.home().join(NVIDIA_FILE)).unwrap();
        let mut big = br#"{"mode": "on"}"#.to_vec();
        big.resize(NVIDIA_FILE_MAX as usize + 1, b' ');
        std::fs::write(rt.home().join(NVIDIA_FILE), &big).unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        big.truncate(NVIDIA_FILE_MAX as usize);
        std::fs::write(rt.home().join(NVIDIA_FILE), &big).unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::On, true));
        std::fs::remove_file(rt.home().join(NVIDIA_FILE)).unwrap();
        let fifo = std::ffi::CString::new(
            rt.home()
                .join(NVIDIA_FILE)
                .into_os_string()
                .into_encoded_bytes(),
        )
        .unwrap();
        // SAFETY: fifo is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        std::fs::remove_file(rt.home().join(NVIDIA_FILE)).unwrap();
        assert_eq!(rt.nvidia_setting(), set(DEFAULT_NVIDIA, false));
        // a link there, dangling or to a valid "on" file, is damaged: off, not the default
        let link = rt.home().join(NVIDIA_FILE);
        std::os::unix::fs::symlink(root.join("no-such-file"), &link).unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        std::fs::remove_file(&link).unwrap();
        let on = root.join("nvidia-on.json");
        std::fs::write(&on, b"{\"mode\": \"on\"}").unwrap();
        std::os::unix::fs::symlink(&on, &link).unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        std::fs::remove_file(&link).unwrap();
        assert_eq!(rt.nvidia_setting(), set(DEFAULT_NVIDIA, false));
        let agent = Runtime::open(
            rt.home().to_path_buf(),
            Box::new(NoEngine(root.join("engine"))),
            Helpers::default(),
        )
        .unwrap();
        agent.serve_agent();
        assert!(matches!(
            agent.nvidia_set("on"),
            Err(Error::PolicyViolation(_))
        ));
        assert_eq!(rt.nvidia_setting(), set(DEFAULT_NVIDIA, false));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn nvidia_set_off_clears_per_game_on_before_writing_mode() {
        use std::os::unix::fs::PermissionsExt;
        use vmmate_store::dlssask;

        let (rt, id, _dir, root) = test_runtime("nvidia-off-clears");
        let g1 = "C:\\Games\\One\\one.exe";
        let g2 = "C:\\Games\\Two\\two.exe";
        let g3 = "C:\\Games\\Three\\three.exe";

        // Missing nvidia-games.json: nvidia_set("off") writes mode and creates no games file.
        rt.nvidia_set("off").unwrap();
        assert!(!rt.home().join(dlssask::FILE).exists());

        dlssask::set(rt.home(), &id, g1, DlssAnswer::On).unwrap();
        dlssask::set(rt.home(), &id, g2, DlssAnswer::Off).unwrap();
        dlssask::set(rt.home(), &id, g3, DlssAnswer::NotNow).unwrap();

        // auto and on change no per-game answers.
        rt.nvidia_set("auto").unwrap();
        assert_eq!(dlssask::get(rt.home(), &id, g1), Some(DlssAnswer::On));
        rt.nvidia_set("on").unwrap();
        assert_eq!(dlssask::get(rt.home(), &id, g1), Some(DlssAnswer::On));

        // Agent calling nvidia_set("off") is refused before clear_on runs.
        let agent = Runtime::open(
            rt.home().to_path_buf(),
            Box::new(NoEngine(root.join("engine"))),
            Helpers::default(),
        )
        .unwrap();
        agent.serve_agent();
        assert!(matches!(
            agent.nvidia_set("off"),
            Err(Error::PolicyViolation(_))
        ));
        assert_eq!(dlssask::get(rt.home(), &id, g1), Some(DlssAnswer::On));
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::On, true));

        // Person's off clears On -> NotNow and keeps Off / NotNow.
        rt.nvidia_set("off").unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        assert_eq!(dlssask::get(rt.home(), &id, g1), Some(DlssAnswer::NotNow));
        assert_eq!(dlssask::get(rt.home(), &id, g2), Some(DlssAnswer::Off));
        assert_eq!(dlssask::get(rt.home(), &id, g3), Some(DlssAnswer::NotNow));

        // A per-game On made AFTER Off still wins for that game.
        dlssask::set(rt.home(), &id, g1, DlssAnswer::On).unwrap();
        let o = decide_with(
            &[],
            rt.nvidia_setting(),
            dlssask::get(rt.home(), &id, g1),
            GameEvidence::Game,
            DlssSignal::None,
            &[],
        );
        assert!(o.wanted);

        // An I/O error in clear_on fails nvidia_set and leaves the mode unchanged.
        rt.nvidia_set("auto").unwrap();
        std::fs::set_permissions(rt.home(), std::fs::Permissions::from_mode(0o500)).unwrap();
        let err = rt.nvidia_set("off");
        std::fs::set_permissions(rt.home(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(err.is_err());
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Auto, true));
        assert_eq!(dlssask::get(rt.home(), &id, g1), Some(DlssAnswer::On));

        // Damaged nvidia-games.json is left untouched and does not fail nvidia_set("off").
        std::fs::write(rt.home().join(dlssask::FILE), b"{damaged").unwrap();
        rt.nvidia_set("off").unwrap();
        assert_eq!(rt.nvidia_setting(), set(NvidiaMode::Off, true));
        assert_eq!(
            std::fs::read(rt.home().join(dlssask::FILE)).unwrap(),
            b"{damaged"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn per_game_off_beats_global_auto_and_on_and_global_served_notes_seen() {
        use vmmate_store::dlssask;
        let dlss = || DlssSignal::File("nvngx_dlss.dll".into());

        // Per-game Off beats BOTH chosen Auto and chosen On (with or without controller front ends).
        for (mode, ctrl) in [
            (NvidiaMode::Auto, &[][..]),
            (NvidiaMode::Auto, &[(FRONTENDS, "1")][..]),
            (NvidiaMode::On, &[][..]),
            (NvidiaMode::On, &[(FRONTENDS, "1")][..]),
        ] {
            let o = decide_with(
                &[],
                set(mode, true),
                Some(DlssAnswer::Off),
                GameEvidence::Game,
                dlss(),
                ctrl,
            );
            assert!(!o.wanted && !o.served_by_global, "{mode:?} {ctrl:?}");
            assert!(o.line.contains("this game's answer off"), "{}", o.line);
        }

        // served_by_global is true only when global Auto or On served the identity.
        let o_auto = decide_with(
            &[],
            set(NvidiaMode::Auto, true),
            None,
            GameEvidence::Game,
            dlss(),
            &[],
        );
        assert!(o_auto.wanted && o_auto.served_by_global);

        let o_on = decide_with(
            &[],
            set(NvidiaMode::On, true),
            Some(DlssAnswer::NotNow),
            GameEvidence::Game,
            DlssSignal::None,
            &[],
        );
        assert!(o_on.wanted && o_on.served_by_global);

        let o_game_on = decide_with(
            &[],
            set(NvidiaMode::Auto, true),
            Some(DlssAnswer::On),
            GameEvidence::Game,
            dlss(),
            &[],
        );
        assert!(o_game_on.wanted && !o_game_on.served_by_global);

        let o_forced = decide_with(
            &[],
            set(NvidiaMode::Off, false),
            None,
            GameEvidence::Game,
            DlssSignal::None,
            &[(FRONTENDS, "1"), (NGX, "1")],
        );
        assert!(o_forced.wanted && !o_forced.served_by_global);

        // note_seen_for_launch records only global-served real-D3D non-launcher non-store launches,
        // and never fails on a damaged nvidia-seen.json.
        let (rt, id, _dir, root) = test_runtime("nvidia-seen");
        let exe = "C:\\Games\\Broken\\broken.exe";
        let global_dec = NvidiaDecision {
            line: String::new(),
            served_by_global: true,
        };
        let other_dec = NvidiaDecision {
            line: String::new(),
            served_by_global: false,
        };
        rt.note_seen_for_launch(&id, exe, &other_dec, true, false);
        rt.note_seen_for_launch(&id, exe, &global_dec, false, false);
        rt.note_seen_for_launch(&id, exe, &global_dec, true, true);
        rt.note_seen_for_launch(
            &id,
            "C:\\Program Files (x86)\\Steam\\steam.exe",
            &global_dec,
            true,
            false,
        );
        assert!(!rt.home().join(dlssask::SEEN_FILE).exists());

        rt.note_seen_for_launch(&id, exe, &global_dec, true, false);
        assert!(dlssask::seen(rt.home()).contains(&vmmate_store::gamefile::key(&id, exe)));

        // Damaged nvidia-seen.json: logged, never panics, leaves file untouched.
        std::fs::write(rt.home().join(dlssask::SEEN_FILE), b"{bad").unwrap();
        rt.note_seen_for_launch(&id, "C:\\Games\\Other\\other.exe", &global_dec, true, false);
        assert_eq!(
            std::fs::read(rt.home().join(dlssask::SEEN_FILE)).unwrap(),
            b"{bad"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
