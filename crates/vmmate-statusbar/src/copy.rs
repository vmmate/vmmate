//! Every user-facing sentence, word for word from the UI design spec (1B-3B, 2A-2B, 7A-7B),
//! and the general-public app flow: menu items in title case
//! with an ellipsis when they ask for more (HIG), no "environment" or "prefix" (an app is an
//! app).

use crate::backend::FailureKind;

pub const APP: &str = vmmate_brand::NAME;

// 1B menu
pub const MENU_CONNECT_AGENT: &str = "Connect AI Agent…";
pub const AGENT_TITLE: &str = "Let Claude Code use your Windows apps?";
pub const AGENT_COPY: &str = "Copy";
pub fn agent_text(command: &str) -> String {
    format!(
        "You need this only if you use Claude Code on this Mac. Copy the command, paste it in Terminal and press Return. Then quit Claude Code and open it again.\n\n{command}"
    )
}
pub const TERMINAL_TITLE: &str = "Use VMMate in Terminal";
pub const MENU_COPY_DIAG: &str = "Copy Diagnostics";
pub const MENU_REPORT: &str = "Report a Problem…";
pub const MENU_ABOUT: &str = "About VMMate";
pub const MENU_INSTALL_APP: &str = "Install Windows App…";
pub const MENU_ALL_APPS: &str = "Show All Apps";
pub const MENU_SETTINGS: &str = "Settings…";
/// Apps listed in the menu itself; the rest are in the window ("Show All Apps").
pub const MENU_APPS_MAX: usize = 10;
pub const MENU_QUIT: &str = "Quit VMMate";

// 2A status lines
pub const ST_READY: &str = "Ready";
pub const ST_SETTING_UP: &str = "Setting up…";
pub const ST_NEEDS_ATTENTION: &str = "Needs attention";
pub const ST_NEEDS_ROSETTA: &str = "Needs Rosetta";
pub const ST_CANT_RUN: &str = "Can’t run safely";
pub const ST_UPDATE: &str = "Update available";

pub fn st_setting_up_pct(pct: u32) -> String {
    format!("Setting up… {pct}%")
}
/// The Windows bases are being brought up to a new engine in the background (after an update).
pub fn st_base_refresh(done: u64, total: u64) -> String {
    if total > 1 {
        format!("Updating Windows ({} of {total})…", (done + 1).min(total))
    } else {
        "Updating Windows…".into()
    }
}

// 1A
pub const READY_NOTIFICATION: &str = "VMMate is ready — install a Windows app from the menu bar";

// 2A window texts
pub const W_CHECKING_MAC: &str = "Checking this Mac…";
pub const W_SETUP_TITLE: &str = "Setting Up VMMate";
pub const W_SETUP_SUBTITLE: &str =
    "This happens once. You can close this window; VMMate keeps going in the menu bar.";
pub const W_SETUP_BLOCKED_TITLE: &str = "VMMate Can’t Start Yet";
pub const W_CHECK_AGAIN: &str = "Check Again";
pub const W_ROSETTA_TITLE: &str = "VMMate Needs Rosetta";
pub const W_ROSETTA_BODY: &str =
    "Rosetta is Apple’s free translation layer. VMMate uses it to run Windows apps on this Mac.";
pub const W_INSTALL_ROSETTA: &str = "Install Rosetta (Apple, free)";
pub const W_ROSETTA_INSTALLING: &str = "Installing Rosetta…";
pub const ROSETTA_CONFIRM_TITLE: &str = "Install Rosetta?";
pub const ROSETTA_CONFIRM_BODY: &str = "Apple’s installer adds Rosetta to this Mac. Installing it means you agree to Apple’s software license agreement for Rosetta.";
pub const ROSETTA_CONFIRM_OK: &str = "Agree and Install";
pub const MOVE_TITLE: &str = "Move VMMate to Applications";
pub const MOVE_BODY: &str = "Drag VMMate to your Applications folder, then open it from there.";
pub const MOVE_OPEN: &str = "Open Applications Folder";
pub const MOVE_QUIT: &str = "Quit";
pub const STEP_DOWNLOADING: &str = "Downloading";
pub const STEP_CHECKING: &str = "Checking download";
pub const STEP_PREPARING: &str = "Preparing (one time, about 20 s)";
pub const STEP_SELFTEST: &str = "Checking the safety sandbox";
pub const STEP_WAITING_NETWORK: &str = "Waiting for the network…";
pub const SELFTEST_FAILED: &str = "VMMate can’t confirm its safety sandbox on this Mac, so it won’t open Windows apps. Restart the Mac and open VMMate again. If this stays, choose Report a Problem… in the VMMate menu.";

pub fn step_downloading_detail(done: u64, total: u64, eta_s: Option<u64>) -> Option<String> {
    if total == 0 {
        return None;
    }
    let mb = |b: u64| b / 1_000_000;
    let eta = match eta_s {
        Some(s) if s < 90 => format!(", about {} s", s.max(1)),
        Some(s) => format!(", about {} min", s.div_ceil(60)),
        None => String::new(),
    };
    Some(format!("{} of {} MB{eta}", mb(done), mb(total)))
}

pub fn step_downloading(done: u64, total: u64, eta_s: Option<u64>) -> String {
    match step_downloading_detail(done, total, eta_s) {
        Some(detail) => format!("{STEP_DOWNLOADING} ({detail})"),
        None => STEP_DOWNLOADING.into(),
    }
}

pub fn issue_text(i: &crate::backend::Issue) -> String {
    use crate::backend::Issue::*;
    match i {
        NotAppleSilicon => "Use a Mac with Apple silicon: VMMate needs an M-series Mac.".into(),
        MacosTooOld { have, need } => {
            format!(
                "Update macOS: VMMate needs macOS {need} or later, and this Mac has macOS {have}."
            )
        }
        Disk { need, have } => {
            // rounded up and down: the two never read the same
            const TENTH: u64 = 100_000_000;
            format!(
                "Free up space: VMMate needs {}, and {} is available.",
                gb(need.div_ceil(TENTH) * TENTH),
                gb(have / TENTH * TENTH)
            )
        }
    }
}

/// "2.1 GB" (decimal GB, one place, as Finder shows sizes).
/// A download's size: whole megabytes below 1 GB.
pub fn download_size(bytes: u64) -> String {
    if bytes < 1_000_000_000 {
        format!("{} MB", bytes.div_ceil(1_000_000))
    } else {
        gb(bytes)
    }
}
pub fn gb(bytes: u64) -> String {
    let tenths = (bytes + 50_000_000) / 100_000_000;
    if bytes >= 1_000_000_000 || tenths >= 1 {
        format!("{}.{} GB", tenths / 10, tenths % 10)
    } else {
        format!("{} MB", bytes.div_ceil(1_000_000))
    }
}

// Shared actions and labels
pub const DONE: &str = "Done";
pub const DETAILS: &str = "Details";

// 2B failures
pub const TECH_DETAILS: &str = "Technical Details";
pub const TRY_AGAIN: &str = "Try Again";

// Updates (docs/designs/updater.md)
pub const MENU_INSTALL_UPDATE: &str = "Update Available — Install and Relaunch";
pub const MENU_CHECK_UPDATES: &str = "Check for Updates…";
pub const MENU_COMPONENTS: &str = "Microsoft Components…";

/// The NVIDIA GPU a game is shown so its own DLSS option works (docs/designs/perfmode.md PM4).
pub fn menu_nvidia_mode(m: crate::prefs::NvidiaIdent) -> &'static str {
    match m {
        crate::prefs::NvidiaIdent::Off => "Off",
        crate::prefs::NvidiaIdent::Auto => "Automatic",
        crate::prefs::NvidiaIdent::On => "On",
    }
}

// Settings window (VMMate Settings)
pub const SETTINGS_TITLE: &str = "VMMate Settings";
pub const SET_GROUP_GENERAL: &str = "General";
pub const SET_GROUP_APPS: &str = "Windows Apps";
pub const SET_GROUP_ADVANCED: &str = "Advanced";
pub const SET_OPEN_AT_LOGIN_DETAIL: &str = "Starts VMMate in the menu bar when you log in.";
pub const SET_AUTO_UPDATE_DETAIL: &str = "Checks once a day for new versions.";
pub const SET_INTERNET: &str = "Allow internet access";
pub const SET_INTERNET_DETAIL: &str =
    "For apps you install from now on. They can’t reach other devices on your local network.";
pub const SET_NVIDIA: &str = "Offer DLSS in games";
pub const SET_NVIDIA_DETAIL: &str = "Reports an NVIDIA graphics card, so some games show a DLSS option. Automatic does this only for games that include DLSS.";
pub const SET_OPEN_WITH: &str = "Open .exe and .msi files with VMMate";
pub const SET_OPEN_WITH_DETAIL: &str =
    "When you double-click one in the Finder. macOS may ask you to confirm.";
pub const SET_OPEN_WITH_BTN: &str = "Use VMMate";
pub const OPEN_WITH_ASKING: &str = "macOS is still asking\nAnswer its question about .exe or .msi files first. If you can’t see it, move your other windows aside.";
pub const OPEN_WITH_DONE: &str =
    "VMMate opens .exe and .msi files\nDouble-click one in the Finder to install or open it.";
pub const SET_TERMINAL: &str = "Use VMMate in Terminal";
pub const SET_TERMINAL_DETAIL: &str =
    "Only for people who work in Terminal. Your Windows apps don’t need it.";
pub const SET_TERMINAL_BTN: &str = "Turn On";
pub const SET_DIAG: &str = "Diagnostics";
pub const SET_DIAG_DETAIL: &str =
    "Saves crash reports and logs for support in one file. It stays on this Mac until you send it.";
pub const SET_DIAG_BTN: &str = "Save…";
pub const SET_DATA: &str = "VMMate data";
pub const SET_DATA_DETAIL: &str = "Deletes your Windows apps and everything saved in them, their launchers, your settings and VMMate’s own Windows files.";
pub const SET_DATA_BTN: &str = "Remove…";

pub const AUTO_UPDATE: &str = "Check for updates automatically";
pub const UPDATE_INSTALL: &str = "Install and Relaunch";
pub const UPDATE_LATER: &str = "Later";
pub const UP_TO_DATE: &str = "VMMate is up to date";
pub const UPDATE_BUSY: &str =
    "VMMate is busy\nA change or setup is in progress. Install the update when it has finished.";
pub const UPDATE_INSTALLING: &str = "An app is being installed\nFinish or cancel it first.";
pub const UPDATE_APPS_OPEN_TITLE: &str = "Quit the Windows apps open in VMMate?";
pub const UPDATE_APPS_OPEN_BODY: &str =
    "Installing the update stops them. Save your work in them first.";
pub const UPDATE_APPS_OPEN_OK: &str = "Quit Apps and Update";
pub const RELAUNCH_BY_HAND: &str =
    "Update installed\nQuit VMMate and open it again to start the new version.";

/// Split a `"Title\nBody"` alert message into its title and informative text.
pub fn split_alert(text: &str) -> (&str, &str) {
    match text.split_once('\n') {
        Some((title, body)) => (title.trim(), body.trim()),
        None => (text.trim(), ""),
    }
}

pub fn update_available(o: &crate::backend::UpdateOffer) -> String {
    let notes = o.notes.trim();
    format!(
        "VMMate {} is available\n{} download.{}",
        o.version,
        download_size(o.size),
        if notes.is_empty() {
            String::new()
        } else {
            format!("\n\n{notes}")
        }
    )
}
pub fn update_step(s: crate::backend::UpdateStep) -> String {
    use crate::backend::UpdateStep::*;
    match s {
        Starting => "Preparing the update…".into(),
        Downloading { done, total } if total > 0 => format!(
            "Downloading the update… {}%",
            (done.min(total) * 100 / total)
        ),
        Downloading { .. } => "Downloading the update…".into(),
        Verifying => "Checking the update…".into(),
        Stopping => "Stopping Windows apps…".into(),
        Installing => "Installing the update…".into(),
    }
}
/// A reason from the updater as the start of a sentence (its first letter upper case).
fn sentence(e: &str) -> String {
    let mut c = e.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}
/// Turn a raw curl error from the updater into plain words; other reasons pass unchanged.
fn update_reason(e: &str) -> std::borrow::Cow<'_, str> {
    if !e.contains("curl") {
        return std::borrow::Cow::Borrowed(e);
    }
    let code = e.split_once("curl exit ").and_then(|(_, rest)| {
        let n = rest.bytes().take_while(u8::is_ascii_digit).count();
        rest[..n].parse::<u32>().ok()
    });
    let plain = match code {
        Some(5 | 6 | 7 | 28 | 35 | 52 | 55 | 56 | 60) => {
            "VMMate couldn’t reach the update server. Check your internet connection and try again"
        }
        Some(22) => "The update server has a problem right now. Try again later",
        Some(23) => {
            "VMMate couldn’t save the download. Make sure this Mac has enough free space and try again"
        }
        _ => "The download didn’t finish. Try again later",
    };
    std::borrow::Cow::Borrowed(plain)
}
pub fn update_check_failed(e: &str) -> String {
    format!(
        "Couldn’t check for updates\n{}.",
        sentence(&update_reason(e))
    )
}
pub fn internet_failed(e: &str) -> String {
    format!("Internet access wasn’t changed\n{}.", sentence(e))
}
pub fn updates_off(e: &str) -> String {
    format!(
        "Updates aren’t available in this copy of VMMate\n{}.",
        sentence(e)
    )
}
pub fn update_failed(e: &str) -> String {
    format!(
        "The update wasn’t installed\n{}. This copy of VMMate keeps working as before.",
        sentence(&update_reason(e))
    )
}
pub fn updated_to(v: &str) -> String {
    format!("VMMate was updated to {v}")
}
pub fn update_rolled_back(v: &str, reason: &str) -> String {
    format!("VMMate went back to version {v}\nThe update couldn’t start ({reason}).")
}

pub fn failure_headline(k: FailureKind) -> &'static str {
    match k {
        FailureKind::DownloadFailed => "Couldn’t download",
        FailureKind::EngineBlocked => "VMMate’s Windows engine couldn’t start",
        FailureKind::Sandbox => "VMMate can’t run safely on this Mac yet",
        FailureKind::Unexpected => SETUP_FAILED,
    }
}

/// A setup step failed for a reason with no own headline.
pub const SETUP_FAILED: &str = "VMMate couldn’t finish setting up";

// 7B
pub const OPEN_AT_LOGIN: &str = "Open at login";
pub const REMOVE_DATA: &str = "Remove VMMate Data…";
pub const REMOVE_DATA_TITLE: &str = "Remove all VMMate data?";
pub const REMOVE_OK: &str = "Remove";

// Apps vmmate can't run as they should (release-v1 R3)
pub const APP_NOT_SUPPORTED: &str = "Known problem";
pub fn not_supported_anticheat(name: &str) -> String {
    format!("Blocked by {name} anti-cheat")
}

// Save Diagnostics (release checklist R6)
pub const DIAG_TITLE: &str = "Save Diagnostics";
pub const DIAG_SAVE: &str = "Save";
pub const DIAG_INTRO: &str = "VMMate collects what support needs to find a problem: versions, crash reports and logs. It stays on this Mac until you send it to someone yourself.";
/// The preview's text under "Details" is cut here (the whole text is in the saved folder).
pub const DIAG_DETAILS_MAX: usize = 32 * 1024;
pub const DIAG_DETAILS_CUT: &str = "… (the rest is in the saved folder)";
pub const DIAG_FAILED: &str = "VMMate couldn’t collect its diagnostics";
pub const DIAG_SAVE_FAILED: &str = "VMMate couldn’t save its diagnostics";
pub fn diag_preview(listing: &str) -> String {
    format!("{DIAG_INTRO}\n\n{listing}")
}
pub fn diag_saved(zip: &str) -> String {
    format!(
        "Diagnostics saved\nSaved as {zip}. It is selected in Finder: attach it to your message to support. Nothing was sent."
    )
}
// Report a Problem… (report.rs)
/// `app`: the program's name, when it goes into the report.
pub fn report_title(app: Option<&str>) -> String {
    match app {
        Some(a) => format!("Report a problem with {a}?"),
        None => "Report a problem?".into(),
    }
}
pub fn report_body(app: Option<&str>) -> String {
    format!(
        "A form opens on GitHub with {}your VMMate version, macOS version, Mac model, chip and memory filled in. GitHub receives these details when the page opens, even if you don’t submit the form. Reports are public and need a free GitHub account.\n\nTo add details, choose Settings… in the VMMate menu, then Save… next to Diagnostics: it makes a file you can look through and attach.",
        if app.is_some() { "this name, " } else { "" }
    )
}
pub const REPORT_OPEN: &str = "Open Form";
pub fn remove_confirm(size: u64, home: &str) -> String {
    remove_text(size, home, "login item and settings")
}
/// [`remove_confirm`] when a licence key is saved.
pub fn remove_confirm_with_key(size: u64, home: &str) -> String {
    remove_text(
        size,
        home,
        "login item, settings and your saved license key (you can enter it again from the email)",
    )
}
fn remove_text(size: u64, home: &str, last: &str) -> String {
    format!(
        "Deletes {home} ({}): the Windows engine, your Windows apps and their data, saved diagnostics and updates, launchers in Applications › VMMate, the ~/.zprofile PATH line, its vmmate command link, {last}. This can’t be undone. Other files on your Mac stay untouched. To uninstall, quit VMMate afterwards and move it to the Trash.",
        gb(size)
    )
}

// The general-public app flow
pub const APPS_TITLE: &str = "Windows Apps";
pub const APPS_EMPTY_TITLE: &str = "No Windows Apps Yet";
pub const APPS_EMPTY: &str =
    "Install one from its .exe or .msi file. You can also drop the file here.";
pub const APPS_HINT: &str = "Open an app from the VMMate menu, or add it to your Applications folder to open it from the Dock.";
pub const INSTALL_BUTTON: &str = "Install Windows App…";
pub const PICK_INSTALLER: &str = "Choose a Windows installer or program (.exe or .msi)";
pub const APP_OPEN: &str = "Open";
pub const APP_STOP: &str = "Quit";
/// The confirm alert's button (and the alert's question names the app).
pub const APP_FORCE_STOP: &str = "Force Quit";
/// "Force Quit <App>…": offered only after a graceful Quit left the app open; it asks first
/// (wording shared with the presenter lane, 2026-10-28).
pub fn force_quit_item(name: &str) -> String {
    format!("Force Quit {name}…")
}
pub fn force_quit_title(name: &str) -> String {
    format!("Force quit {name}?")
}
pub const FORCE_QUIT_BODY: &str = "Unsaved changes will be lost.";
/// The window's app rows: shorter titles, the row names the app.
pub const ROW_FORCE_QUIT: &str = "Force Quit…";
pub const APP_REMOVE: &str = "Remove…";
pub const APP_ADD_LAUNCHER: &str = "Add to Applications Folder";
pub const APP_SHOW_LAUNCHER: &str = "Show in Applications Folder";
pub const APP_SHOW_FILES: &str = "Show Files in Finder";
pub fn no_app_files(name: &str, can_open: bool) -> String {
    let title = format!("VMMate couldn’t find {name}’s files");
    if can_open {
        format!("{title}\nIf the app was just added, open it once and try again.")
    } else {
        title
    }
}
pub fn app_files_unchecked(name: &str) -> String {
    format!("VMMate couldn’t check all of {name}’s files\nOpen only files you saved yourself.")
}
pub const APP_RUNNING: &str = "Running";
pub const APP_OPENING: &str = "Opening…";
pub const APP_STOPPING: &str = "Quitting…";
pub const APP_REMOVING: &str = "Removing…";
pub const APP_ADDING: &str = "Adding to Applications…";
pub const APP_ASKING: &str =
    "Still open. It may be asking something in its window: answer it there, or choose Force Quit.";
pub const APP_WAITING_CONSENT: &str = "Waiting for your answer";
pub fn app_background_after_quit(name: &str, programs: &[String]) -> String {
    if programs.is_empty() {
        format!(
            "{name}'s windows are closed, but a background process is still running. Choose Force Quit to end it."
        )
    } else {
        format!(
            "{name}'s windows are closed. Still running: {}. Choose Force Quit to end it.",
            programs.join(", ")
        )
    }
}
pub fn app_starter_ended(name: &str, code: i64) -> String {
    format!("{name} ended with code {code} and showed no window.")
}
pub const INSTALL_NOT_READY: &str =
    "VMMate is still setting up\nInstall the app when setup has finished.";
pub const INSTALL_BUSY: &str =
    "Another app is being installed\nInstall this one when it has finished.";
// A file opened from the Finder
pub const OPENED_OPEN: &str = "Open";
pub const OPENED_CANCEL_ALL: &str = "Cancel All";
pub const OPENED_UPDATING: &str =
    "VMMate is being updated\nOpen the file again when the update has finished.";
pub const OPENED_OTHER: &str = "VMMate can’t open this file\nIt opens Windows installers and programs (.exe and .msi). Check that the file is still there.";
pub fn opened_gone(name: &str) -> String {
    format!("“{name}” is no longer there. Open it again.")
}
pub fn opened_too_many(max: usize) -> String {
    format!(
        "Too many files at once\nVMMate takes {max} at a time. Open the others when these are done."
    )
}
pub fn opened_waits_setup(name: &str) -> String {
    format!("VMMate isn’t ready yet\n“{name}” is next when setup has finished.")
}
pub fn opened_waits_install(name: &str) -> String {
    format!("Another app is being installed\nVMMate asks about “{name}” when it has finished.")
}
pub fn opened_title(name: &str) -> String {
    format!("Open “{name}” in VMMate?")
}
/// `more`: how many other files wait for their question.
pub fn opened_text(folder: &str, downloaded: bool, more: usize) -> String {
    let mark = if downloaded {
        " macOS marked it as downloaded."
    } else {
        ""
    };
    let wait = match more {
        0 => String::new(),
        1 => "\n\n1 more file is waiting.".into(),
        n => format!("\n\n{n} more files are waiting."),
    };
    format!(
        "It’s in {folder}.{mark} Open it only if you trust where it came from.\n\nAn installer opens its own windows next. A program is added to your Windows apps and opened. VMMate takes only this file. If it needs others from its folder, look for its installer.{wait}"
    )
}
/// [`opened_text`] when the folder-copy question is enabled.
pub fn opened_text_folder(folder: &str, downloaded: bool, more: usize) -> String {
    let mark = if downloaded {
        " macOS marked it as downloaded."
    } else {
        ""
    };
    let wait = match more {
        0 => String::new(),
        1 => "\n\n1 more file is waiting.".into(),
        n => format!("\n\n{n} more files are waiting."),
    };
    format!(
        "It’s in {folder}.{mark} Open it only if you trust where it came from.\n\nAn installer opens its own windows next. A program is added to your Windows apps and opened. VMMate asks before it copies anything else from the folder.{wait}"
    )
}

pub const FOLDER_COPY: &str = "Copy Folder";
pub const FOLDER_ONLY_FILE: &str = "Only This File";

/// Decimal byte size as shown in the folder-copy question ("850 KB", "12 MB", "1.2 GB").
pub fn folder_size(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        let tenths = (bytes + 50_000_000) / 100_000_000;
        format!("{}.{} GB", tenths / 10, tenths % 10)
    } else if bytes >= 1_000_000 {
        let mb = (bytes + 500_000) / 1_000_000;
        if mb >= 1000 {
            "1.0 GB".into()
        } else {
            format!("{mb} MB")
        }
    } else if bytes == 0 {
        "0 KB".into()
    } else {
        let kb = bytes.div_ceil(1_000);
        if kb >= 1000 {
            "1 MB".into()
        } else {
            format!("{kb} KB")
        }
    }
}

/// "12,345".
fn thousands(n: u64) -> String {
    match n / 1000 {
        0 => n.to_string(),
        k => format!("{},{:03}", thousands(k), n % 1000),
    }
}

pub fn folder_title(folder: &str) -> String {
    let folder = crate::apps::shown_file(folder);
    format!("Copy the whole folder “{folder}”?")
}

pub fn folder_text(file: &str, look: &vmmate_fscopy::folder::Look) -> String {
    let file = crate::apps::shown_file(file);
    let files_word = if look.files == 1 {
        "1 file".to_string()
    } else {
        format!("{} files", thousands(look.files))
    };
    let size = folder_size(look.bytes);
    let mut out = format!(
        "“{file}” has other files beside it. If the program needs them, copy the folder. The folder has {files_word} ({size}). VMMate copies it. The program can read everything in the copy. Your folder stays as it is."
    );
    if look.skipped_n == 1 {
        out.push_str("\n\n");
        if let Some(name) = look.skipped.first() {
            out.push_str(&format!(
                "1 link isn’t copied: {}",
                crate::apps::shown_file(name)
            ));
        } else {
            out.push_str("1 link isn’t copied");
        }
    } else if look.skipped_n > 1 {
        out.push_str("\n\n");
        let shown: Vec<String> = look
            .skipped
            .iter()
            .take(3)
            .map(|s| crate::apps::shown_file(s))
            .collect();
        out.push_str(&format!(
            "{} links and special files aren’t copied: {}",
            look.skipped_n,
            shown.join(", ")
        ));
        let more = look.skipped_n.saturating_sub(shown.len() as u64);
        if more > 0 {
            out.push_str(&format!(" and {more} more"));
        }
    }
    out
}

pub fn folder_refused_title(folder: &str) -> String {
    let folder = crate::apps::shown_file(folder);
    format!("The folder “{folder}” can’t be copied")
}

pub fn folder_refusal_reason(why: &vmmate_fscopy::folder::Refusal) -> String {
    use vmmate_fscopy::folder::Refusal::*;
    match why {
        TooManyFiles => "It has more than 100,000 files.".into(),
        TooLarge => "It’s larger than 16 GB.".into(),
        TooDeep => "Its folders are nested too deeply.".into(),
        NotDownloaded => {
            "Some of its files are still in the cloud. Download the folder in the Finder, then try again."
                .into()
        }
        BadName(x) => format!("Windows can’t use the name “{}”.", crate::apps::shown_file(x)),
        SameName(x) => format!(
            "It has two files whose names differ only in capital letters: “{}”.",
            crate::apps::shown_file(x)
        ),
        Unreadable(x) => format!(
            "VMMate isn’t allowed to read “{}”. You can allow it in System Settings > Privacy & Security > Files & Folders.",
            crate::apps::shown_file(x)
        ),
        Changed | NoSpace(_) | Failed(_) => "It couldn’t be read.".into(),
    }
}

pub fn folder_refused_text(file: &str, why: &vmmate_fscopy::folder::Refusal) -> String {
    let file = crate::apps::shown_file(file);
    format!(
        "{} VMMate can take only “{file}”. That’s enough if the program doesn’t need the other files.",
        folder_refusal_reason(why)
    )
}

pub fn folder_copy_error(why: &vmmate_fscopy::folder::Refusal) -> String {
    use vmmate_fscopy::folder::Refusal::*;
    match why {
        Changed => {
            "The folder changed while it was being copied. Nothing was installed. Try again.".into()
        }
        NoSpace(needed) => format!(
            "There isn’t enough free space to copy the folder ({} needed).",
            folder_size(*needed)
        ),
        Failed(_) => "The folder couldn’t be copied. Nothing was installed.".into(),
        other => folder_refusal_reason(other),
    }
}
pub const INSTALL_PREPARING: &str = "Getting ready…";
pub const INSTALL_CHECKING: &str = "Checking the file…";
pub const INSTALL_ANYWAY: &str = "Install Anyway";
pub fn paused_headline(name: &str) -> String {
    format!("{name} has a known problem")
}
pub fn paused_headline_anti_cheat(name: &str) -> String {
    format!("{name} is blocked by anti-cheat")
}
fn install_notes(w: &crate::model::WillRun) -> Vec<&str> {
    w.notes
        .iter()
        .map(String::as_str)
        .filter(|n| !n.is_empty() && *n != crate::model::UNTESTED_NOTE)
        .take(3)
        .collect()
}
/// Why an install was paused: up to three notes as sentences, and whether the file was listed.
pub fn paused_text(w: &crate::model::WillRun) -> String {
    let notes = install_notes(w);
    let mut out = String::new();
    if !notes.is_empty() {
        out.push_str(&sentence(&notes.join("; ")));
        out.push('.');
    }
    if w.listed {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str("Source: AreWeAntiCheatYet’s anti-cheat list.");
    }
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(if w.label == vmmate_compatdb::ANTI_CHEAT_LABEL {
        "Nothing has been installed."
    } else {
        "Nothing has been installed yet. You can still try."
    });
    out
}
pub const INSTALL_INSTALLER_OPEN: &str =
    "The installer is open in its own window. Follow its steps; VMMate waits until it closes.";
pub const INSTALL_FINDING: &str = "Finding the installed app…";
pub const INSTALL_CANCEL: &str = "Cancel";
pub const INSTALL_CANCELLING: &str = "Cancelling…";
pub const INSTALL_DONE_HINT: &str = "It’s in the VMMate menu.";
/// "Add Steam" (block LS1, docs/designs/store-steam1.md; with VMMATE_STORE_STEAM1=1).
pub const MENU_ADD_STEAM: &str = "Add Steam…";
pub const STEAM: &str = "Steam";
pub const STORE_DOWNLOADING: &str = "Downloading Steam from Valve…";
pub const STORE_SETTING_UP: &str = "Setting up Steam…";
pub const STORE_FIRST_START: &str =
    "Steam is updating itself. The first start takes a few minutes.";
pub const STORE_READY: &str = "Steam is ready to sign in";
/// Steam came up signed in already (its home window, not its sign-in window).
pub const STORE_SIGNED_IN: &str = "Steam is ready";
pub const STORE_SIGN_IN_HINT: &str = "Sign in using Steam’s own window. VMMate doesn’t record or store your password. Steam’s agreements and each game’s license are yours to read and accept there.";
pub const STORE_TRY_AGAIN: &str = "Try Again";
pub const STORE_UNAVAILABLE: &str = "Add Steam isn’t available in this version of VMMate.";
pub const A_STORE_STARTED: &str = "Adding Steam";
pub const INSTALL_ANOTHER: &str = "Choose Another File…";
pub const QUIT_INSTALL: &str = "Quit and stop installing?";
pub const QUIT_INSTALL_BODY: &str = "If the app isn’t installed yet, nothing will be kept.";
pub const QUIT_INSTALL_OK: &str = "Stop Installing and Quit";
pub const REMOVE_INSTALLING: &str =
    "An app is being installed\nRemove VMMate data when it has finished.";
pub const CANCEL: &str = "Cancel";
pub const REMOVE_APP_OK: &str = "Remove";

pub fn st_installing(name: &str) -> String {
    format!("Installing {name}…")
}
/// Strip a trailing `.exe` or `.msi` extension when only the file name is known.
pub fn display_install_name(name: &str) -> &str {
    for ext in [".exe", ".msi", ".EXE", ".MSI"] {
        if let Some(stem) = name.strip_suffix(ext)
            && !stem.is_empty()
        {
            return stem;
        }
    }
    if let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
        && (ext.eq_ignore_ascii_case("exe") || ext.eq_ignore_ascii_case("msi"))
    {
        return stem;
    }
    name
}
/// Note on the install screen for a known problem or automatic setup.
pub fn install_note(w: &crate::model::WillRun) -> String {
    let mut s = if w.verdict == vmmate_compatdb::Verdict::DoesntWorkYet {
        let notes = install_notes(w);
        if notes.is_empty() {
            String::new()
        } else {
            let head = if w.label == vmmate_compatdb::ANTI_CHEAT_LABEL {
                "Blocked by anti-cheat"
            } else {
                "Known problem"
            };
            format!("{head}: {}.", notes.join("; "))
        }
    } else {
        String::new()
    };
    if let Some(r) = &w.setup {
        if !s.is_empty() {
            s.push(' ');
        }
        s.push_str(&setup_line(r));
    }
    s
}

/// A runtime as the person reads it (docs/designs/no-bottles.md §3.9): the VC++ bundles are
/// one "Microsoft Visual C++ runtime" whatever their machine; an id this app does not know
/// shows the controller's name for it (`app`), else a plain "Windows runtime".
pub fn runtime_name<'a>(id: &str, app: &'a str) -> std::borrow::Cow<'a, str> {
    match id {
        "vcredist-x64" | "vcredist-x86" | "vcredist-arm64" => "Microsoft Visual C++ runtime".into(),
        "webview2" => "Microsoft Edge WebView2 Runtime".into(),
        _ if !app.trim().is_empty() => app.trim().into(),
        "dotnet48" => ".NET Framework".into(),
        "directx-jun2010" | "directx-jun2010-x64" => "DirectX".into(),
        "xna40" => "Microsoft XNA Framework".into(),
        _ => "Windows runtime".into(),
    }
}

/// The download size of a catalogue runtime, for the install line (the controller's pins:
/// crates/vmmate/src/fetch.rs; Open shows the controller's own figure).
pub fn runtime_bytes(id: &str) -> Option<u64> {
    match id {
        "vcredist-x64" => Some(25_635_768),
        "vcredist-x86" => Some(13_953_392),
        "vcredist-arm64" => Some(11_722_336),
        "webview2" => Some(214_090_448),
        "directx-jun2010" | "directx-jun2010-x64" => Some(100_275_120),
        _ => None,
    }
}

/// "25 MB" (whole megabytes, at least 1).
pub fn megabytes(bytes: u64) -> String {
    format!("{} MB", (bytes / 1_000_000).max(1))
}

/// The app row while its Open updates the app's Windows files first.
pub const APP_UPDATING_WINDOWS: &str = "Updating Windows files, about 30 seconds…";

/// The app row while its Open installs a runtime first (or updates Windows files).
pub fn app_installing_runtime(id: &str, app: &str, bytes: Option<u64>) -> String {
    if id == crate::backend::WINDOWS_UPDATE_ID {
        return APP_UPDATING_WINDOWS.into();
    }
    let name = runtime_name(id, app);
    match bytes {
        Some(b) => format!("Installing {name} ({}, once)…", megabytes(b)),
        None => format!("Installing {name} (once)…"),
    }
}

/// The row's Cancel while Open installs a runtime first: that install is rolled back (a runtime
/// that finished before it stays, so this copy promises no more than that).
pub const APP_CANCEL_SETUP: &str = "Cancel";
pub const APP_CANCELLING_SETUP: &str = "Cancelling…";
pub fn a_app_setup_cancelled(name: &str) -> String {
    format!("{name} wasn’t opened. The install was cancelled.")
}
pub fn a_app_windows_update_cancelled(name: &str) -> String {
    format!(
        "{name} wasn't opened. The update of its Windows files was stopped; it starts again when you open it."
    )
}
/// An app put back the way it was before a change (`vmmate apps rollback` / `app_rollback`, R2;
/// copy only: Reset App waits on a decision). `trigger`: why the snapshot was taken
/// (`installer`, `engine`, `changed`; none: before a runtime install).
pub fn app_rolled_back(name: &str, trigger: Option<&str>) -> String {
    match trigger {
        Some("installer") => {
            format!("{name} is back the way it was before the last installer ran.")
        }
        Some("engine") => format!("{name} is back the way it was before VMMate’s last update."),
        Some("changed") => format!("{name} is back the way it was a day or more ago."),
        _ => format!("{name} is back the way it was before the last install."),
    }
}
pub fn app_rollback_none(name: &str) -> String {
    format!("There’s no earlier version of {name} to go back to.")
}
pub fn app_rollback_failed(name: &str) -> String {
    format!("{name} couldn’t be put back, so it’s unchanged. Try again.")
}
/// Open failed and the app needs a runtime vmmate can't install: the honest reason, not
/// "try again".
pub fn app_needs_runtime(name: &str, id: &str, app: &str) -> String {
    format!(
        "{name} needs {}\nVMMate can’t install it.",
        runtime_name(id, app)
    )
}

/// A controller message as the person may read it under "Technical details": vmmate's words,
/// not its internals (docs/designs/no-bottles.md §3.9). Whole words only; a word inside a path or
/// a file name stays, or the path would no longer be one.
pub fn plain_details(text: &str) -> String {
    const WORDS: [(&str, &str); 7] = [
        ("environments", "apps"),
        ("environment", "app"),
        ("prefixes", "app folders"),
        ("prefix", "app folder"),
        ("bottles", "apps"),
        ("bottle", "app"),
        ("wineserver", "Windows engine"),
    ];
    let bytes = text.as_bytes();
    let part_of_name =
        |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'\\');
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    'next: while i < bytes.len() {
        let left_ok = i == 0 || !part_of_name(bytes[i - 1]);
        if left_ok {
            let words = WORDS.iter().copied().chain([("wine", "Windows engine")]);
            for (word, plain) in words {
                let end = i + word.len();
                let hit = bytes
                    .get(i..end)
                    .is_some_and(|b| b.eq_ignore_ascii_case(word.as_bytes()));
                // a sentence's own full stop still ends the word
                let right_ok = hit
                    && match bytes.get(end) {
                        None => true,
                        Some(b'.') => bytes
                            .get(end + 1)
                            .is_none_or(|b| !b.is_ascii_alphanumeric()),
                        Some(&b) => !part_of_name(b),
                    };
                if right_ok {
                    out.push_str(plain);
                    i = end;
                    continue 'next;
                }
            }
        }
        // whole characters: `i` moves over one UTF-8 sequence
        let n = text[i..].chars().next().map_or(1, char::len_utf8);
        out.push_str(&text[i..i + n]);
        i += n;
    }
    out
}

/// The install screen's line for a title vmmate has a profile for: what it does by itself.
pub fn setup_line(runtimes: &[String]) -> String {
    let mut needs: Vec<String> = vec![];
    for id in runtimes {
        let n = runtime_name(id, "");
        let t = match runtime_bytes(id) {
            Some(b) => format!("{n} ({}, once)", megabytes(b)),
            None => format!("{n} (once)"),
        };
        if !needs.contains(&t) {
            needs.push(t);
        }
    }
    if needs.is_empty() {
        "Set up automatically for this title.".into()
    } else {
        format!(
            "Set up automatically for this title. Needs {}.",
            needs.join(" and ")
        )
    }
}

pub fn installing_title(name: &str) -> String {
    format!("Installing {}", display_install_name(name))
}
pub fn installed_headline(names: &[String]) -> String {
    match names {
        [one] => format!("{one} is installed"),
        many => format!("{} apps are installed: {}", many.len(), many.join(", ")),
    }
}
pub fn open_app_button(name: &str) -> String {
    format!("Open {name}")
}
pub const NO_SPACE_TITLE: &str = "Free up space";
/// Headline and explanation of an install that ended without an app.
pub fn install_failed(e: &crate::backend::InstallError) -> (String, String) {
    use crate::backend::InstallError as E;
    match e {
        E::NotSupported(m) => ("VMMate can’t install this file".into(), plain_details(m)),
        E::NothingInstalled => (
            "No app was installed".into(),
            "The installer closed without installing an app VMMate can open. If you closed it early, try again. If it asked for more files or another disk, look for a version that comes as one file.".into(),
        ),
        E::InstallerFailed(_) => (
            "The installer stopped before it finished".into(),
            "Nothing was kept.".into(),
        ),
        E::Cancelled => ("Installation cancelled".into(), "Nothing was kept.".into()),
        E::NeedsLicence => (LICENCE_ENDED_TITLE.into(), LICENCE_ENDED_BODY.into()),
        E::Other(m) if no_space(m).is_some() => (
            NO_SPACE_TITLE.into(),
            no_space(m).unwrap_or_default(),
        ),
        E::Other(_) => (
            "VMMate couldn’t install this app".into(),
            "Nothing was kept.".into(),
        ),
    }
}
pub fn remove_app_title(name: &str) -> String {
    format!("Remove “{name}”?")
}
pub fn remove_app_body(name: &str, also: &[String]) -> String {
    let mut s = format!(
        "{name} and everything saved inside it, such as its settings and the files you made in it, will be deleted. This can’t be undone. Files on your Mac aren’t touched."
    );
    if !also.is_empty() {
        s.push_str(&format!(
            " {} {} installed with it and will be removed too.",
            also.join(", "),
            if also.len() == 1 { "was" } else { "were" }
        ));
    }
    s
}
pub fn app_open_failed(name: &str) -> String {
    format!(
        "{name} couldn’t open\nTry again. If it still doesn’t open, check that your Mac has free disk space. If it came from a ZIP or a folder, it may need the files beside it. Choose Install Windows App… again, pick the program in its folder, then choose Copy Folder if VMMate asks. If there’s an installer for it, use that."
    )
}
/// The controller's own plain words when an Open failed on the update of the app's Windows files
/// (without the technical cause): never the general advice of [`app_open_failed`].
pub fn windows_update_failed(details: &str) -> Option<String> {
    const STARTS: [&str; 4] = [
        "VMMate couldn't finish updating this app's Windows files",
        "VMMate couldn't update this app's Windows files",
        "VMMate couldn't repair this app's Windows files",
        "Updating this app's Windows files needs",
    ];
    let at = STARTS.iter().find_map(|s| details.find(s))?;
    let text = details[at..].split(" Cause: ").next()?;
    Some(text.chars().filter(|c| !c.is_control()).take(500).collect())
}
/// The controller's own words when the Mac is too full to open or install anything.
pub fn no_space(details: &str) -> Option<String> {
    let at = details.find(vmmate_brand::NO_SPACE)?;
    let text = &details[at + vmmate_brand::NO_SPACE.len()..];
    Some(text.chars().filter(|c| !c.is_control()).take(300).collect())
}
pub fn app_stop_failed(name: &str) -> String {
    format!("{name} couldn’t quit\nTry again, or choose Force Quit.")
}
pub fn app_remove_failed(name: &str) -> String {
    format!("{name} couldn’t be removed\nQuit it, then try again.")
}
pub fn launcher_made(name: &str) -> String {
    format!(
        "{name} added to Applications\n{name} is in your Applications folder, under VMMate. Drag it to the Dock to keep it there."
    )
}
// ---- Store games and Mac Steam (block LS2) ----
pub const MENU_ADD_MAC_STEAM: &str = "Add Games to Mac Steam";
pub const MENU_UNDO_MAC_STEAM: &str = "Remove Games from Mac Steam";
pub const MAC_STEAM_REMOVED: &str =
    "VMMate’s games were removed from Mac Steam\nThe rest of your Steam library is as it was.";
/// "Add Games to Mac Steam" worked: `n` games were added now.
pub fn mac_steam_added(n: usize) -> String {
    match n {
        0 => "Your games are already in Mac Steam".into(),
        1 => "1 game was added to Mac Steam\nOpen Steam to find it in your library.".into(),
        n => format!("{n} games were added to Mac Steam\nOpen Steam to find them in your library."),
    }
}
/// Why Mac Steam was not changed (a `vmmate macsteam` error kind).
pub fn mac_steam_failed(kind: &str) -> String {
    match kind {
        "steam_running" => "Quit Steam, then try again\nVMMate changes Steam’s game list only while Steam is closed.".into(),
        "no_mac_steam" => "Steam for Mac isn’t set up yet\nInstall it, sign in once, then try again.".into(),
        "damaged" => "Steam’s game list couldn’t be read\nVMMate left your non-Steam games list as it was.".into(),
        _ => "Mac Steam couldn’t be changed\nTry again.".into(),
    }
}
/// A Windows app's one crash notice (a notification, never a dialog): its name and where the
/// details are (the crash report or the log, in vmmate's data folder).
pub fn crash_notice(name: &str, details: &str) -> String {
    format!("{name} closed unexpectedly. Details: {details}")
}
/// Store games got their Mac apps (a notification).
pub fn store_launchers_made(names: &[String]) -> String {
    match names {
        [one] => format!("{one} is in your Applications folder, under VMMate."),
        _ => format!(
            "{} games are in your Applications folder, under VMMate.",
            names.len()
        ),
    }
}
pub fn launcher_failed(name: &str) -> String {
    format!("{name} couldn’t be added to your Applications folder\nTry again.")
}
pub const REMOVE_DATA_FAILED: &str = "Some of VMMate’s data couldn’t be removed\nQuit the Windows apps that are open, then try again.";
/// "Use VMMate in Terminal": what was done, and what the person does next.
pub fn path_added(link: &str, line_added: bool) -> String {
    if line_added {
        format!(
            "Open a new Terminal window to use the vmmate command.\n\nVMMate added a link at {link} and one line to ~/.zprofile that puts ~/.local/bin on your PATH."
        )
    } else {
        format!(
            "Open a new Terminal window to use the vmmate command.\n\nVMMate added a link at {link}."
        )
    }
}
pub const PATH_FAILED: &str =
    "VMMate couldn’t add its Terminal command. Your Windows apps work as before.";
pub const A_INSTALL_STARTED: &str = "Installing the app";
pub fn a_app_running(name: &str) -> String {
    format!("{name} is open")
}
pub fn a_app_stopped(name: &str) -> String {
    format!("{name} has quit")
}
pub fn a_app_removed(name: &str) -> String {
    format!("{name} removed")
}

// 6A announcements
pub const A_SETUP_DONE: &str = "VMMate setup finished";

pub const UPDATE_BANNER: &str = "An update for VMMate is available.";

// Microsoft component consent
pub const CONSENT_TITLE: &str = "Some Windows apps need files from Microsoft";
pub const CONSENT_TERMS: &str = "Read the Terms…";
pub const CONSENT_NOT_NOW: &str = "Not Now";
pub const CONSENT_AGREE: &str = "Agree and Install";
pub const CONSENT_WEBVIEW2_TERMS_NOTE: &str =
    "Read the Terms opens Microsoft's WebView2 page, which shows them when you choose a download.";
pub const CONSENT_DIRECTX_TERMS_NOTE: &str =
    "Read the Terms opens Microsoft's download page for this runtime.";
pub const CONSENT_SAVE_FAILED: &str =
    "VMMate couldn't save your answer. Nothing was agreed or installed.";

pub fn consent_app_needs(app: &str, c: vmmate_store::consent::Component) -> String {
    match c {
        vmmate_store::consent::Component::DirectX => {
            format!("{app} uses effects that need the {}.", c.name())
        }
        _ => format!("{app} needs the {}.", c.name()),
    }
}

pub fn consent_body(c: vmmate_store::consent::Component, waiting: bool) -> String {
    match c {
        vmmate_store::consent::Component::VisualCpp => format!(
            "VMMate will download the {} from Microsoft (about 40 MB) and install it for your Windows apps. Microsoft's license terms apply.",
            c.name()
        ),
        vmmate_store::consent::Component::WebView2 => format!(
            "VMMate will download the {} from Microsoft (about 214 MB) and install it for your Windows apps. Microsoft's license terms apply.",
            c.name()
        ),
        vmmate_store::consent::Component::DirectX => {
            let target = if waiting {
                "this game"
            } else {
                "games that need it"
            };
            format!(
                "VMMate will download the {} from Microsoft (about 100 MB) and install it for {target}. Microsoft's license terms apply.",
                c.name()
            )
        }
    }
}

pub fn consent_not_now_note(c: vmmate_store::consent::Component) -> &'static str {
    match c {
        vmmate_store::consent::Component::VisualCpp => {
            "If you choose Not Now, VMMate keeps working, but apps that need these files won’t open, or will show an error about a missing file such as VCRUNTIME140.dll. You can change this later in VMMate's menu, under Microsoft Components."
        }
        vmmate_store::consent::Component::WebView2 => {
            "If you choose Not Now, VMMate keeps working, but apps that show web pages inside their window will stay blank or won’t open. You can change this later in VMMate's menu, under Microsoft Components."
        }
        vmmate_store::consent::Component::DirectX => {
            "If you choose Not Now, the game still starts, but it can stop with an error about an effect or shader file. You can change this later in VMMate's menu, under Microsoft Components."
        }
    }
}

pub fn app_lacks(name: &str, c: vmmate_store::consent::Component) -> String {
    format!(
        "{name} needs the {}. You can install it in VMMate's menu, under Microsoft Components.",
        c.name()
    )
}

// Per-game DLSS question
pub const DLSS_ASK_BODY: &str = "This game can use Apple's upscaling through its DLSS option. VMMate will report an NVIDIA graphics card to this game.";
pub const DLSS_ASK_NEXT_TIME: &str = "It applies the next time you start the game.";
pub const DLSS_ALL: &str = "Turn On for All DLSS Games";
pub const DLSS_THIS_GAME: &str = "Only This Game";
pub const DLSS_NOT_NOW: &str = "Not Now";
pub const APP_OFFER_DLSS: &str = "Offer DLSS in This Game";
pub const DLSS_SAVE_FAILED_OPEN: &str =
    "VMMate couldn't save your DLSS choice. The game will start with DLSS off.";
pub const DLSS_SAVE_FAILED: &str = "VMMate couldn't save your DLSS choice.";

// Licence (VMMATE_LICENCE)
pub const LICENCE_BUY_URL: &str = "https://vmmate.com/buy";
pub const LICENCE_LOST_URL: &str = "https://vmmate.com/lost-key";
pub const LICENCE_ENDED_TITLE: &str = "Your trial has ended";
pub const LICENCE_ENDED_BODY: &str = "Get a license to open Windows apps again, or enter the key you already have. Your apps and their files stay on this Mac.";
pub fn licence_trial_title(days: u64) -> String {
    if days == 1 {
        "1 day left in your trial".into()
    } else {
        format!("{days} days left in your trial")
    }
}
pub const LICENCE_TRIAL_BODY: &str = "Everything works during the trial. You can get a license now, or enter the key you already have.";
pub fn licence_not_started_title() -> String {
    format!("Try VMMate for {} days", vmmate_key::TRIAL_DAYS)
}
pub const LICENCE_NOT_STARTED_BODY: &str = "The trial starts when you open your first Windows app or installer. You can also get a license now, or enter the key you already have.";
pub const LICENCE_BUY_NOTE: &str = "Get License opens a page in your browser.";
pub const LICENCE_BUY: &str = "Get License…";
pub const LICENCE_ENTER: &str = "Enter Key…";
pub const LICENCE_NOT_NOW: &str = "Not Now";
pub const LICENCE_KEY_TITLE: &str = "Enter your license key";
pub const LICENCE_KEY_BODY: &str =
    "Copy the key from the email or from the page you saw after ordering, and paste it here.";
pub const LICENCE_KEY_PLACEHOLDER: &str = "VMMATE-…";
pub const LICENCE_KEY_A11Y: &str = "License key";
pub const LICENCE_KEY_PRIVATE: &str = "Your Mac checks the key itself. Nothing is sent.";
pub const LICENCE_KEY_USE: &str = "Use Key";
pub const LICENCE_KEY_FIND: &str = "Find My Key";
pub const LICENCE_KEY_CANCEL: &str = CANCEL;
pub fn licence_problem(p: &crate::model::LicenceProblem) -> &'static str {
    use crate::model::LicenceProblem;
    match p {
        LicenceProblem::Incomplete => "This key isn’t complete. Copy it again from the email.",
        LicenceProblem::NotGenuine => "This key isn’t right. Copy it again from the email.",
        LicenceProblem::NewerVersion => {
            "This key needs a newer version of VMMate. Choose Check for Updates… in the VMMate menu."
        }
        LicenceProblem::NotSaved => {
            "The key is right, but VMMate couldn’t save it. Make sure this Mac has free space and try again."
        }
    }
}
pub const LICENCE_THANKS_TITLE: &str = "Thank you";
pub fn licence_thanks(key: &vmmate_key::Key) -> String {
    match key.versions {
        vmmate_key::Versions::Lifetime => {
            "VMMate is licensed, and all new versions are included. Use the same key on all your own Macs.".into()
        }
        vmmate_key::Versions::Until(day) => format!(
            "VMMate is licensed, with new versions until {}. It keeps working after that day. Use the same key on all your own Macs.",
            vmmate_key::date_text(day)
        ),
    }
}
pub fn licence_notice(days: u64) -> String {
    if days == 1 {
        "1 day left in your VMMate trial. To get a license or enter a key, open Settings.".into()
    } else {
        format!(
            "{days} days left in your VMMate trial. To get a license or enter a key, open Settings."
        )
    }
}
pub const SET_GROUP_LICENCE: &str = "License";
pub const SET_LICENCE: &str = "VMMate license";
pub const SET_LICENCE_TRIAL_BTN: &str = LICENCE_BUY;
pub const SET_LICENCE_KEY_BTN: &str = LICENCE_ENTER;
pub fn licence_status(state: &vmmate_key::State, today: u16) -> String {
    use vmmate_key::{State, Versions};
    match state {
        State::NotStarted => format!(
            "Your {}-day trial starts when you open your first Windows app or installer.",
            vmmate_key::TRIAL_DAYS
        ),
        State::Trial { days_left } => format!("{}.", licence_trial_title(*days_left)),
        State::Ended => "Your trial has ended.".into(),
        State::Licensed(key) => {
            let line = match key.versions {
                Versions::Lifetime => "Lifetime license, all new versions included".into(),
                Versions::Until(day) if key.covers(today) => {
                    format!(
                        "Licensed, new versions until {}",
                        vmmate_key::date_text(day)
                    )
                }
                Versions::Until(day) => format!(
                    "Licensed. New versions were included until {}, and VMMate keeps working.",
                    vmmate_key::date_text(day)
                ),
            };
            format!("{line}\nOrder {}", key.order_text())
        }
        State::KeyUnreadable => {
            "VMMate can’t read the saved key. Enter it again. Until then your apps keep opening."
                .into()
        }
    }
}

// Paid update renewal (VMMATE_LICENCE)
pub const LICENCE_RENEW_URL: &str = "https://vmmate.com/renew";
pub const UPDATE_RENEW: &str = "Renew…";
pub const MENU_UPDATE_RENEWAL: &str = "New Version Needs a Renewal…";
pub const UPDATE_NEEDS_RENEWAL: &str =
    "This version needs a renewal\nYour key doesn’t include it. This copy of VMMate keeps working.";
pub fn update_renewal(o: &crate::backend::UpdateOffer, last_day: u16) -> String {
    format!(
        "VMMate {} is available\nThis version needs a renewal. Your key includes new versions until {}.\n\nWithout a renewal, this copy of VMMate keeps working, and security fixes stay free.",
        o.version,
        vmmate_key::date_text(last_day)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rc6 QA m4: the unconfigured updater's message says "this copy of vmmate" once.
    #[test]
    #[cfg(target_os = "macos")]
    fn updates_off_says_this_copy_once() {
        let home = std::path::Path::new("/nonexistent/vmmate-home");
        let cfg = vmmate_update::Config::release_with(home, None, false);
        let reasons = [
            "no update signing key is built in".to_string(),
            "no update address is set".to_string(),
        ];
        for e in reasons.iter().chain(cfg.configured().err().as_ref()) {
            let m = updates_off(e);
            assert_eq!(m.matches("this copy").count(), 1, "{m}");
        }
        assert_eq!(
            updates_off("no update signing key is built in"),
            "Updates aren’t available in this copy of VMMate\nNo update signing key is built in."
        );
    }

    #[test]
    fn sizes_and_eta() {
        assert_eq!(gb(2_100_000_000), "2.1 GB");
        assert_eq!(gb(800_000_000), "0.8 GB");
        assert_eq!(
            step_downloading(340_000_000, 798_000_000, Some(110)),
            "Downloading (340 of 798 MB, about 2 min)"
        );
        assert_eq!(
            step_downloading(1, 798_000_000, Some(20)),
            "Downloading (0 of 798 MB, about 20 s)"
        );
        assert_eq!(
            step_downloading_detail(340_000_000, 798_000_000, Some(110)).as_deref(),
            Some("340 of 798 MB, about 2 min")
        );
        assert_eq!(step_downloading_detail(0, 0, None), None);
    }

    #[test]
    fn disk_issue_matches_spec_example() {
        let t = issue_text(&crate::backend::Issue::Disk {
            need: 2_100_000_000,
            have: 800_000_000,
        });
        assert_eq!(
            t,
            "Free up space: VMMate needs 2.1 GB, and 0.8 GB is available."
        );
    }

    #[test]
    fn a_full_disk_is_named_not_guessed() {
        let issue = |need, have| issue_text(&crate::backend::Issue::Disk { need, have });
        assert_eq!(
            issue(1 << 30, (1 << 30) - 1),
            "Free up space: VMMate needs 1.1 GB, and 1.0 GB is available."
        );
        let e = "disk quota: Not enough free space: VMMate needs 1.1 GB, and this Mac has 0.6 GB. Free some space and try again.";
        let plain = "VMMate needs 1.1 GB, and this Mac has 0.6 GB. Free some space and try again.";
        assert_eq!(no_space(e).as_deref(), Some(plain));
        assert_eq!(no_space("disk quota: other"), None);
        let (title, body) = install_failed(&crate::backend::InstallError::Other(format!(
            "disk_quota: {e}"
        )));
        assert_eq!((title.as_str(), body.as_str()), (NO_SPACE_TITLE, plain));
    }

    #[test]
    fn update_wording() {
        use crate::backend::UpdateStep;
        assert_eq!(
            update_step(UpdateStep::Downloading {
                done: 88_000_000,
                total: 176_000_000
            }),
            "Downloading the update… 50%"
        );
        let o = crate::fixtures::offer();
        let text = update_available(&o);
        let (title, body) = split_alert(&text);
        assert_eq!(title, "VMMate 0.2.0 is available");
        assert!(body.starts_with(&format!("{} download.", download_size(o.size))));
        assert_eq!(download_size(210_000_000), "210 MB");
        assert_eq!(download_size(1_200_000_000), "1.2 GB");
    }

    #[test]
    fn install_name_strips_exe_and_msi_extensions() {
        assert_eq!(display_install_name("putty.exe"), "putty");
        assert_eq!(display_install_name("inkscape-1.4.4.MSI"), "inkscape-1.4.4");
        assert_eq!(display_install_name("Steam"), "Steam");
        assert_eq!(display_install_name(".exe"), ".exe");
        assert_eq!(installing_title("putty.exe"), "Installing putty");
    }

    #[test]
    fn remove_confirm_is_concise_and_keeps_all_facts() {
        let text = remove_confirm(2_400_000_000, "/Users/you/.vmmate");
        let words = text.split_whitespace().count();
        assert!(words <= 65, "remove_confirm has {words} words:\n{text}");
        for fact in [
            "/Users/you/.vmmate",
            "2.4 GB",
            "Windows engine",
            "Windows apps",
            "diagnostics",
            "updates",
            "Applications › VMMate",
            "~/.zprofile",
            "its vmmate command link",
            "login item",
            "settings",
            "can’t be undone",
            "Other files on your Mac",
        ] {
            assert!(text.contains(fact), "missing {fact:?} in {text}");
        }
        assert!(
            text.ends_with("To uninstall, quit VMMate afterwards and move it to the Trash."),
            "{text}"
        );
    }

    #[test]
    fn rollback_wording_has_no_jargon() {
        assert_eq!(
            app_rolled_back("PuTTY", Some("installer")),
            "PuTTY is back the way it was before the last installer ran."
        );
        let all = [
            app_rolled_back("A", Some("installer")),
            app_rolled_back("A", Some("engine")),
            app_rolled_back("A", Some("changed")),
            app_rolled_back("A", None),
            app_rollback_none("A"),
            app_rollback_failed("A"),
        ];
        for t in &all {
            let lower = t.to_lowercase();
            for w in [
                "bottle",
                "prefix",
                "environment",
                "wine",
                "snapshot",
                "runtime",
            ] {
                assert!(!lower.contains(w), "{w:?} in {t}");
            }
        }
    }

    #[test]
    fn update_errors_rewrite_curl_reasons() {
        let e6 =
            "download failed (curl exit 6): curl: (6) Could not resolve host: updates.vmmate.com";
        assert_eq!(
            update_check_failed(e6),
            "Couldn’t check for updates\nVMMate couldn’t reach the update server. Check your internet connection and try again."
        );
        assert_eq!(
            update_failed(e6),
            "The update wasn’t installed\nVMMate couldn’t reach the update server. Check your internet connection and try again. This copy of VMMate keeps working as before."
        );

        for (raw, want) in [
            (
                e6,
                "VMMate couldn’t reach the update server. Check your internet connection and try again.",
            ),
            (
                "download failed (curl exit 22): curl: (22) The requested URL returned error: 503",
                "The update server has a problem right now. Try again later.",
            ),
            (
                "download failed (curl exit 23): curl: (23) Failure writing output to destination",
                "VMMate couldn’t save the download. Make sure this Mac has enough free space and try again.",
            ),
            (
                "download failed (curl exit 18): curl: (18) transfer closed with outstanding read data remaining",
                "The download didn’t finish. Try again later.",
            ),
            (
                "curl: No such file",
                "The download didn’t finish. Try again later.",
            ),
        ] {
            let check = update_check_failed(raw);
            let install = update_failed(raw);
            assert_eq!(check, format!("Couldn’t check for updates\n{want}"));
            assert_eq!(
                install,
                format!(
                    "The update wasn’t installed\n{want} This copy of VMMate keeps working as before."
                )
            );
            assert!(!check.to_lowercase().contains("curl"), "{check}");
            assert!(!install.to_lowercase().contains("curl"), "{install}");
        }

        for code in [5, 7, 28, 35, 52, 55, 56, 60] {
            let raw = format!("download failed (curl exit {code}): curl: ({code}) failed");
            let check = update_check_failed(&raw);
            let install = update_failed(&raw);
            assert!(
                check.contains("VMMate couldn’t reach the update server."),
                "{check}"
            );
            assert!(
                install.contains("VMMate couldn’t reach the update server."),
                "{install}"
            );
            assert!(!check.to_lowercase().contains("curl"), "{check}");
            assert!(!install.to_lowercase().contains("curl"), "{install}");
        }

        let plain = "the signature does not match";
        assert_eq!(
            update_check_failed(plain),
            "Couldn’t check for updates\nThe signature does not match."
        );
        assert_eq!(
            update_failed(plain),
            "The update wasn’t installed\nThe signature does not match. This copy of VMMate keeps working as before."
        );
    }
}
