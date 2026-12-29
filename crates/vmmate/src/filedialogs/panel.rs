//! The panel the broker shows: the trait the broker is generic over, the real one (the AppKit
//! helper `vmmate-filepanel` over a socketpair on its descriptor 3), and a scripted one for crate
//! tests and, in builds with the `file-dialogs-script` feature only, engine tests
//! (`VMMATE_FILE_DIALOGS_SCRIPT`), so no test ever puts a panel on the person's screen.

use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

use vmmate_filewire::unix as wire;
use vmmate_filewire::{Kind, PanelSpec, Record};

/// One file the person picked, opened by the process that ran the panel.
#[derive(Debug)]
pub struct Pick {
    pub fd: OwnedFd,
    /// The descriptor may write (a write-back still follows the rules and the person's yes).
    pub writable: bool,
    /// The panel's process made this file (a new Save target).
    pub created: bool,
}

/// What a panel ended with.
#[derive(Debug)]
pub enum Shown {
    Picked(Vec<Pick>),
    Cancel,
    /// "Show Windows Files…": Wine's dialog takes the call.
    Wine,
    /// The pick broke a rule before anything was made; the person reads why, then picks again.
    Refused(String),
    /// The panel could not run (no helper, it crashed): Wine's dialog takes the call.
    Failed(String),
}

/// The broker's view of a panel. One dialog: any number of `show` and `alert` calls, then `end`.
pub trait Panel {
    /// Show `spec`. A Save target is judged by `precheck` (by its path, before it exists or is
    /// opened); a reason refuses it.
    fn show(
        &mut self,
        spec: &PanelSpec,
        precheck: &mut dyn FnMut(&Path) -> Option<String>,
    ) -> Shown;
    /// An alert; the index of the button pressed, None when no answer came.
    fn alert(&mut self, title: &str, text: &str, buttons: &[&str]) -> Option<usize>;
    /// The last Save target this panel made was refused after all: remove it if it is still
    /// empty and still that file.
    fn remove_created(&mut self);
    /// The dialog is over.
    fn end(&mut self);
}

/// The helper binary next to the controller: `vmmate-filepanel` (the app bundle's file), or in
/// a debug build the cargo target dir's.
pub fn helper_exe() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent()?;
    let mut c = vec![dir.join("vmmate-filepanel")];
    if cfg!(debug_assertions) {
        c.push(dir.join("../debug/vmmate-filepanel"));
        c.push(dir.join("../release/vmmate-filepanel"));
    }
    c.into_iter().find(|p| p.is_file())
}

/// The real panel: one helper process per dialog.
pub struct HelperPanel {
    exe: PathBuf,
    err_log: PathBuf,
    sock: Option<OwnedFd>,
    /// The broker's directory and nonce: a stop request ends a panel that is up.
    stop: Option<(PathBuf, String)>,
}

impl HelperPanel {
    pub fn new(exe: PathBuf, err_log: PathBuf, stop: Option<(PathBuf, String)>) -> Self {
        Self {
            exe,
            err_log,
            sock: None,
            stop,
        }
    }

    /// The helper's next frame. While the person takes, the broker's stop request is checked
    /// every half second; on one the socket closes, which ends the helper and its panel.
    fn recv(&mut self, s: std::os::fd::RawFd) -> Result<Option<(Record, Option<OwnedFd>)>, String> {
        loop {
            match wire::readable(s, 500) {
                Ok(true) => return wire::recv(s).map_err(|e| format!("panel helper: {e}")),
                Ok(false) => {}
                Err(e) => return Err(format!("panel helper: {e}")),
            }
            if let Some((dir, nonce)) = &self.stop
                && crate::egress::stop_requested(dir, nonce)
            {
                self.sock = None;
                return Err("the broker is stopping".into());
            }
        }
    }

    #[cfg(not(test))]
    fn connect(&mut self) -> Result<std::os::fd::RawFd, String> {
        if let Some(s) = &self.sock {
            return Ok(s.as_raw_fd());
        }
        let (ours, theirs) = wire::pair().map_err(|e| format!("socketpair: {e}"))?;
        let err = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.err_log)
            .map_err(|e| format!("{}: {e}", self.err_log.display()))?;
        #[allow(
            clippy::disallowed_methods,
            reason = "the panel helper is the controller's own AppKit program outside every sandbox (file-dialogs.md); its argv carries no guest input"
        )]
        let mut cmd = std::process::Command::new(&self.exe);
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(err);
        let argv = crate::policy::command_argv(&cmd);
        // no privacy rights of the launcher; its own pick is the only right it gets
        crate::policy::disclaim_exec_fd3(
            &mut cmd,
            &self.exe,
            &argv,
            &crate::policy::inherited_env(),
            false,
            Some(crate::policy::high_dup(std::os::fd::AsFd::as_fd(&theirs))),
        );
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("start {}: {e}", self.exe.display()))?;
        drop(theirs);
        // it exits when its socket closes ([`Panel::end`]); reap it then
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        let raw = ours.as_raw_fd();
        self.sock = Some(ours);
        Ok(raw)
    }

    #[cfg(test)]
    fn connect(&mut self) -> Result<std::os::fd::RawFd, String> {
        // crate tests never start the helper (no panel on the person's screen)
        let _ = (&self.exe, &self.err_log);
        Err("no panel helper in crate tests".into())
    }

    fn fail(&mut self, why: String) -> Shown {
        self.sock = None;
        Shown::Failed(why)
    }
}

impl Panel for HelperPanel {
    fn show(
        &mut self,
        spec: &PanelSpec,
        precheck: &mut dyn FnMut(&Path) -> Option<String>,
    ) -> Shown {
        let s = match self.connect() {
            Ok(s) => s,
            Err(e) => return self.fail(e),
        };
        if let Err(e) = wire::send(s, &spec.to_record(), None) {
            return self.fail(format!("send: {e}"));
        }
        let mut picks = Vec::new();
        let mut failed: Option<String> = None;
        loop {
            let (rec, fd) = match self.recv(s) {
                Ok(Some(f)) => f,
                Ok(None) => return self.fail("the panel helper ended".into()),
                Err(e) => return self.fail(e),
            };
            match rec.get("kind").unwrap_or("") {
                "save_target" if spec.kind == Kind::Save => {
                    let p = Path::new(rec.get("path").unwrap_or(""));
                    let mut reply = Record::new();
                    if let Some(why) = precheck(p) {
                        reply.put("op", "refuse").put("why", &why);
                        let _ = wire::send(s, &reply, None);
                        return Shown::Refused(why);
                    }
                    reply.put("op", "create");
                    if let Err(e) = wire::send(s, &reply, None) {
                        return self.fail(format!("send: {e}"));
                    }
                }
                "pick" => match fd {
                    Some(fd) if picks.len() < vmmate_filewire::MAX_PICKS => picks.push(Pick {
                        fd,
                        writable: rec.get("writable") == Some("1"),
                        created: rec.get("created") == Some("1"),
                    }),
                    Some(_) => {}
                    None => return self.fail("a pick came without its file".into()),
                },
                "pick_failed" => {
                    failed.get_or_insert_with(|| {
                        rec.get("why")
                            .unwrap_or("the file could not be opened")
                            .to_string()
                    });
                }
                "done" => {
                    return match failed {
                        Some(why) => Shown::Refused(why),
                        None if picks.is_empty() => Shown::Cancel,
                        None => Shown::Picked(picks),
                    };
                }
                "cancel" => return Shown::Cancel,
                "wine" => return Shown::Wine,
                "error" => {
                    let why = rec.get("why").unwrap_or("panel error").to_string();
                    return self.fail(why);
                }
                _ => return self.fail("the panel helper said something unexpected".into()),
            }
        }
    }

    fn alert(&mut self, title: &str, text: &str, buttons: &[&str]) -> Option<usize> {
        let s = self.connect().ok()?;
        let mut r = Record::new();
        r.put("op", "alert").put("title", title).put("text", text);
        for b in buttons {
            r.put("button", b);
        }
        wire::send(s, &r, None).ok()?;
        match self.recv(s) {
            Ok(Some((rec, _))) if rec.get("kind") == Some("button") => {
                rec.get("index").and_then(|i| i.parse().ok())
            }
            _ => {
                self.sock = None;
                None
            }
        }
    }

    fn remove_created(&mut self) {
        let Some(s) = self.sock.as_ref().map(AsRawFd::as_raw_fd) else {
            return;
        };
        let mut r = Record::new();
        r.put("op", "remove_created");
        if wire::send(s, &r, None).is_ok() {
            let _ = self.recv(s);
        }
    }

    fn end(&mut self) {
        // closing the socket ends the helper
        self.sock = None;
    }
}

/// A panel that answers from a script, one line per `show`: `cancel`, `wine`,
/// `open <path>[\t<path>...]`, `save <path>`; an `alert` takes a following `button <n>` line (else
/// 0). The broker's own process opens the files, as the helper would; every alert is recorded.
#[cfg(any(test, feature = "file-dialogs-script"))]
pub struct Scripted {
    pub lines: std::collections::VecDeque<String>,
    pub alerts: Vec<String>,
    pub shown: Vec<PanelSpec>,
    created: Option<(PathBuf, OwnedFd)>,
    pub ended: usize,
    /// Runs inside each alert, while it is "on screen" (tests: a revoke meanwhile).
    pub on_alert: Option<Box<dyn FnMut()>>,
}

#[cfg(any(test, feature = "file-dialogs-script"))]
impl Scripted {
    pub fn new<I: IntoIterator<Item = S>, S: Into<String>>(lines: I) -> Self {
        Self {
            lines: lines.into_iter().map(Into::into).collect(),
            alerts: Vec::new(),
            shown: Vec::new(),
            created: None,
            ended: 0,
            on_alert: None,
        }
    }

    /// From the file `VMMATE_FILE_DIALOGS_SCRIPT` names (engine tests).
    #[cfg(feature = "file-dialogs-script")]
    pub fn from_file(p: &Path) -> std::io::Result<Self> {
        Ok(Self::new(
            std::fs::read_to_string(p)?.lines().map(str::to_string),
        ))
    }
}

#[cfg(any(test, feature = "file-dialogs-script"))]
impl Panel for Scripted {
    fn show(
        &mut self,
        spec: &PanelSpec,
        precheck: &mut dyn FnMut(&Path) -> Option<String>,
    ) -> Shown {
        self.shown.push(spec.clone());
        let Some(line) = self.lines.pop_front() else {
            return Shown::Cancel;
        };
        let (op, rest) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match op {
            "cancel" => Shown::Cancel,
            "wine" => Shown::Wine,
            "open" => {
                let mut picks = Vec::new();
                for p in rest.split('\t') {
                    match wire::open_pick(Path::new(p)) {
                        Ok((fd, writable)) => picks.push(Pick {
                            fd,
                            writable,
                            created: false,
                        }),
                        Err(e) => {
                            return Shown::Refused(format!("The file could not be opened ({e})."));
                        }
                    }
                }
                Shown::Picked(picks)
            }
            "save" => {
                if let Some(why) = precheck(Path::new(rest)) {
                    return Shown::Refused(why);
                }
                match wire::create_target(Path::new(rest)) {
                    Ok((fd, created)) => {
                        if created && let Ok(dup) = fd.try_clone() {
                            self.created = Some((PathBuf::from(rest), dup));
                        }
                        Shown::Picked(vec![Pick {
                            fd,
                            writable: true,
                            created,
                        }])
                    }
                    Err(e) => Shown::Refused(format!("The file could not be made ({e}).")),
                }
            }
            _ => Shown::Failed(format!("bad script line {line:?}")),
        }
    }

    fn alert(&mut self, title: &str, text: &str, _buttons: &[&str]) -> Option<usize> {
        self.alerts.push(format!("{title}: {text}"));
        if let Some(f) = &mut self.on_alert {
            f();
        }
        match self.lines.front().and_then(|l| l.strip_prefix("button ")) {
            Some(n) => {
                let n = n.trim().parse().ok();
                self.lines.pop_front();
                n
            }
            None => Some(0),
        }
    }

    fn remove_created(&mut self) {
        if let Some((p, fd)) = self.created.take() {
            let _ = wire::remove_created(&p, &fd);
        }
    }

    fn end(&mut self) {
        self.created = None;
        self.ended += 1;
    }
}
