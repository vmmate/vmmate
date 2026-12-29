//! The AppKit side: one panel or alert per frame from the broker.

use std::cell::{Cell, RefCell};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::PathBuf;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSApplication, NSApplicationActivationPolicy, NSButton, NSOpenPanel, NSSavePanel,
};
use objc2_foundation::{NSArray, NSString, NSURL};
use vmmate_filewire::unix as wire;
use vmmate_filewire::{Kind, PanelSpec, Record};

/// The broker's end of the socketpair.
const SOCK: RawFd = 3;
/// NSModalResponseOK.
const OK: isize = 1;

thread_local! {
    /// "Show Windows Files…" was pressed in the panel on screen.
    static WANT_WINE: Cell<bool> = const { Cell::new(false) };
    /// The panel on screen, for that button's action.
    static SHOWN: RefCell<Option<Retained<NSSavePanel>>> = const { RefCell::new(None) };
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements; Target has no ivars and no Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "VMMFilePanelTarget"]
    struct Target;

    impl Target {
        #[unsafe(method(showWindowsFiles:))]
        fn show_windows_files(&self, _sender: Option<&AnyObject>) {
            WANT_WINE.set(true);
            SHOWN.with_borrow(|p| {
                if let Some(p) = p {
                    // SAFETY: NSSavePanel's cancel: action, sent from the main thread.
                    let _: () = unsafe { msg_send![&**p, cancel: Option::<&AnyObject>::None] };
                }
            });
        }
    }
);

impl Target {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        // SAFETY: NSObject's init.
        unsafe { msg_send![super(this), init] }
    }
}

fn ns(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

fn reply(kind: &str, fields: &[(&str, &str)], fd: Option<RawFd>) -> bool {
    let mut r = Record::new();
    r.put("kind", kind);
    for (k, v) in fields {
        r.put(k, v);
    }
    wire::send(SOCK, &r, fd).is_ok()
}

fn activate(mtm: MainThreadMarker) {
    #[allow(
        deprecated,
        reason = "a background helper must come forward for the panel; the cooperative activate() may not"
    )]
    NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
}

/// Run the broker's frames until its socket closes. Exit status 0, or 2 without a socket.
pub fn run() -> i32 {
    // SAFETY: F_GETFD on a descriptor number; an error says it is not open.
    if unsafe { libc::fcntl(SOCK, libc::F_GETFD) } < 0 {
        eprintln!("vmmate-filepanel: started without the broker's socket (descriptor 3)");
        return 2;
    }
    let Some(mtm) = MainThreadMarker::new() else {
        return 2;
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    app.finishLaunching();
    let target = Target::new(mtm);
    let mut created: Option<(PathBuf, OwnedFd)> = None;
    loop {
        let rec = match wire::recv(SOCK) {
            Ok(Some((rec, _))) => rec,
            Ok(None) => return 0,
            Err(e) => {
                eprintln!("vmmate-filepanel: {e}");
                return 1;
            }
        };
        let ok = match rec.get("op") {
            Some("open" | "save") => match PanelSpec::from_record(&rec) {
                Some(spec) if spec.kind == Kind::Open => show_open(mtm, &spec, &target),
                Some(spec) => show_save(mtm, &spec, &target, &mut created),
                None => reply("error", &[("why", "bad panel request")], None),
            },
            Some("alert") => {
                let buttons: Vec<&str> = rec.all("button").collect();
                let i = alert(
                    mtm,
                    rec.get("title").unwrap_or(""),
                    rec.get("text").unwrap_or(""),
                    &buttons,
                );
                reply("button", &[("index", &i.to_string())], None)
            }
            Some("remove_created") => {
                let removed = created
                    .take()
                    .is_some_and(|(p, fd)| wire::remove_created(&p, &fd).unwrap_or(false));
                reply("removed", &[("ok", if removed { "1" } else { "0" })], None)
            }
            Some("refuse" | "create") => true,
            _ => reply("error", &[("why", "unknown request")], None),
        };
        if !ok {
            return 1;
        }
    }
}

fn alert(mtm: MainThreadMarker, title: &str, text: &str, buttons: &[&str]) -> usize {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns(title));
    a.setInformativeText(&ns(text));
    for b in buttons {
        a.addButtonWithTitle(&ns(b));
    }
    activate(mtm);
    // NSAlertFirstButtonReturn = 1000
    (a.runModal() - 1000).max(0) as usize
}

/// What every panel shares: title, message, extensions, start folder, the Windows button.
fn common(p: &NSSavePanel, spec: &PanelSpec, target: &Target, mtm: MainThreadMarker) {
    p.setTitle(Some(&ns(&spec.title)));
    p.setMessage(Some(&ns(&spec.message)));
    if !spec.exts.is_empty() {
        let exts: Vec<Retained<NSString>> = spec.exts.iter().map(|e| ns(e)).collect();
        #[allow(
            deprecated,
            reason = "allowedContentTypes takes UTType, which needs the uniform-type-identifiers binding this crate does not depend on"
        )]
        p.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&exts)));
    }
    if let Some(d) = &spec.start_dir {
        p.setDirectoryURL(Some(&NSURL::fileURLWithPath(&ns(d))));
    }
    // SAFETY: the target outlives the panel (it lives for the whole run); the selector exists.
    let b = unsafe {
        NSButton::buttonWithTitle_target_action(
            &ns("Show Windows Files\u{2026}"),
            Some(target),
            Some(sel!(showWindowsFiles:)),
            mtm,
        )
    };
    p.setAccessoryView(Some(&b));
}

/// Run `p` modally; None for "Show Windows Files…", else whether the person chose.
fn run_modal(p: &Retained<NSSavePanel>, mtm: MainThreadMarker) -> Option<bool> {
    WANT_WINE.set(false);
    SHOWN.set(Some(p.clone()));
    activate(mtm);
    let r = p.runModal();
    SHOWN.set(None);
    if WANT_WINE.get() {
        return None;
    }
    Some(r == OK)
}

fn show_open(mtm: MainThreadMarker, spec: &PanelSpec, target: &Target) -> bool {
    let p = NSOpenPanel::openPanel(mtm);
    p.setCanChooseFiles(true);
    p.setCanChooseDirectories(false);
    p.setAllowsMultipleSelection(spec.multi);
    p.setResolvesAliases(true);
    common(&p, spec, target, mtm);
    p.setAccessoryViewDisclosed(true);
    let sp: Retained<NSSavePanel> = Retained::into_super(p.clone());
    match run_modal(&sp, mtm) {
        None => return reply("wine", &[], None),
        Some(false) => return reply("cancel", &[], None),
        Some(true) => {}
    }
    for url in p.URLs().to_vec() {
        let Some(path) = url.to_file_path() else {
            if !reply(
                "pick_failed",
                &[("why", "The pick is not a file on this Mac.")],
                None,
            ) {
                return false;
            }
            continue;
        };
        let sent = match wire::open_pick(&path) {
            Ok((fd, w)) => reply(
                "pick",
                &[("writable", if w { "1" } else { "0" }), ("created", "0")],
                Some(fd.as_raw_fd()),
            ),
            Err(e) => reply("pick_failed", &[("why", &open_error(&e))], None),
        };
        if !sent {
            return false;
        }
    }
    reply("done", &[], None)
}

fn open_error(e: &std::io::Error) -> String {
    if e.raw_os_error() == Some(libc::ELOOP) {
        // ELOOP: O_NOFOLLOW_ANY met a link on the way
        "The file's location goes through a symbolic link; choose the file at its real place."
            .into()
    } else {
        format!("The file could not be opened ({e}).")
    }
}

fn show_save(
    mtm: MainThreadMarker,
    spec: &PanelSpec,
    target: &Target,
    created: &mut Option<(PathBuf, OwnedFd)>,
) -> bool {
    let p = NSSavePanel::savePanel(mtm);
    p.setCanCreateDirectories(true);
    common(&p, spec, target, mtm);
    if !spec.default_name.is_empty() {
        p.setNameFieldStringValue(&ns(&spec.default_name));
    }
    match run_modal(&p, mtm) {
        None => return reply("wine", &[], None),
        Some(false) => return reply("cancel", &[], None),
        Some(true) => {}
    }
    let Some(path) = p.URL().and_then(|u| u.to_file_path()) else {
        return reply(
            "pick_failed",
            &[("why", "The place is not on this Mac.")],
            None,
        ) && reply("done", &[], None);
    };
    if !reply("save_target", &[("path", &path.to_string_lossy())], None) {
        return false;
    }
    match wire::recv(SOCK) {
        Ok(Some((r, _))) if r.get("op") == Some("create") => {}
        // refused: the broker shows why and asks again
        Ok(Some((r, _))) if r.get("op") == Some("refuse") => return true,
        _ => return false,
    }
    match wire::create_target(&path) {
        Ok((fd, made)) => {
            if made {
                *created = fd.try_clone().ok().map(|d| (path.clone(), d));
            }
            reply(
                "pick",
                &[("writable", "1"), ("created", if made { "1" } else { "0" })],
                Some(fd.as_raw_fd()),
            ) && reply("done", &[], None)
        }
        Err(e) => {
            reply("pick_failed", &[("why", &open_error(&e))], None) && reply("done", &[], None)
        }
    }
}
