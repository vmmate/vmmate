//! vmmate-present: the on-screen presenter of a headless (winemagic) environment, and the
//! user-visible desktop of a presented one (display "desktop").
//!
//! winemagic keeps every top-level window of an environment in a frame file that any process
//! of the environment can draw into (crates/vmmate-display; this is what makes Chromium's
//! cross-process presents work, which winemac cannot show), and its title, styles, owner,
//! activations and icon in a side file (`winmeta`). This native arm64 program shows each
//! visible frame as a real Mac window of the right kind and sends what the person at the Mac
//! does in it (mouse, keyboard, moving, resizing, closing, focus) as `inputwire` records on
//! stdout, which the controller connects to the environment's input pump
//! (`helper.exe NUL input`). When `VMMATE_PRESENT_PASTE` is on (the default), it also notes
//! `NSPasteboard.changeCount` on window focus (`ClipMark`) and, only inside Edit > Paste
//! (Command-V), reads plain text from the Mac clipboard and sends it ahead of Ctrl+V. It never
//! reads anything else of the environment or the Mac, writes nothing but those records, keeps
//! nothing (a person may type or paste a password), and exits when the pump goes (stdout
//! closed) or the frames directory goes.
//!
//! Usage (started by the controller):
//!   vmmate-present --frames <dir> [--scale <pixels per point>] [--name <app name>] [--icon <file>]
//!                   [--icon-dark <file>] [--monogram] [--icon-later <file> --icon-dark-later <file>]
//!                   [--dock-art]
//!   vmmate-present --screen      (prints the main screen's geometry as JSON)

#[cfg(target_os = "macos")]
mod app;
#[cfg(target_os = "macos")]
mod hidden;
#[cfg(target_os = "macos")]
mod host;
#[allow(dead_code, reason = "shared wire module; decode is the pump's side")]
#[path = "../../vmmate-helper/src/inputwire.rs"]
mod inputwire;
mod map;
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "used by app.rs on macOS")
)]
mod paste;
mod quit;
#[cfg(target_os = "macos")]
mod surface;
#[cfg(target_os = "macos")]
mod tray;

/// Parsed arguments.
#[derive(Debug)]
struct Parsed {
    frames: std::path::PathBuf,
    scale: f64,
    name: String,
    /// The Dock icon (an image file the controller made from the program's icon: an .icns
    /// with every size), absolute.
    icon: Option<std::path::PathBuf>,
    /// Its dark-appearance variant (`--icon-dark`), absolute.
    icon_dark: Option<std::path::PathBuf>,
    /// No program icon: draw the name's initial (`--monogram`).
    monogram: bool,
    /// Files the controller may fill with the program's icon after the launch, absolute.
    icon_later: Option<std::path::PathBuf>,
    icon_dark_later: Option<std::path::PathBuf>,
    /// The icons it renders itself (a window's, the monogram) in art mode (`--dock-art`, the
    /// controller's art mode, on unless VMMATE_DOCK_ART=0).
    dock_art: bool,
}

/// None when malformed.
fn parse(args: &[String]) -> Option<Parsed> {
    let mut frames = None;
    let mut scale = 1.0;
    let mut name = String::from("Windows app");
    let mut icon = None;
    let mut icon_dark = None;
    let mut monogram = false;
    let mut icon_later = None;
    let mut icon_dark_later = None;
    let mut dock_art = false;
    let mut it = args.iter();
    let abs = |s: &String| {
        let p = std::path::PathBuf::from(s);
        p.is_absolute().then_some(p)
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--frames" => frames = Some(std::path::PathBuf::from(it.next()?)),
            "--scale" => {
                scale = it.next()?.parse::<f64>().ok()?;
                if !(1.0..=4.0).contains(&scale) {
                    return None;
                }
            }
            "--name" => {
                // a menu title: no control characters, bounded
                name = it
                    .next()?
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect();
            }
            "--icon" => {
                let p = std::path::PathBuf::from(it.next()?);
                if !p.is_absolute() {
                    return None;
                }
                icon = Some(p);
            }
            "--icon-dark" => {
                let p = std::path::PathBuf::from(it.next()?);
                if !p.is_absolute() {
                    return None;
                }
                icon_dark = Some(p);
            }
            "--monogram" => monogram = true,
            "--icon-later" => icon_later = Some(abs(it.next()?)?),
            "--icon-dark-later" => icon_dark_later = Some(abs(it.next()?)?),
            "--dock-art" => dock_art = true,
            _ => return None,
        }
    }
    Some(Parsed {
        frames: frames?,
        scale,
        name,
        icon,
        icon_dark,
        monogram,
        icon_later,
        icon_dark_later,
        dock_art,
    })
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(all(target_os = "macos", feature = "test-hooks"))]
    if let [flag, name, out] = args.as_slice()
        && flag == "--monogram-glyph"
    {
        std::process::exit(app::write_monogram_glyph(name, std::path::Path::new(out)));
    }
    if args.as_slice() == ["--screen"] {
        #[cfg(target_os = "macos")]
        std::process::exit(app::screen());
        #[cfg(not(target_os = "macos"))]
        std::process::exit(2);
    }
    let Some(Parsed {
        frames,
        scale,
        name,
        icon,
        icon_dark,
        monogram,
        icon_later,
        icon_dark_later,
        dock_art,
    }) = parse(&args)
    else {
        eprintln!(
            "usage: vmmate-present --frames <dir> [--scale <1..4>] [--name <app>] [--icon <file>] [--icon-dark <file>] [--monogram] [--icon-later <file> --icon-dark-later <file>] [--dock-art] | --screen"
        );
        std::process::exit(2);
    };
    #[cfg(target_os = "macos")]
    std::process::exit(app::run(app::Options {
        frames,
        scale,
        name,
        icon,
        icon_dark,
        monogram,
        icon_later,
        icon_dark_later,
        dock_art,
    }));
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (
            frames,
            scale,
            name,
            icon,
            icon_dark,
            monogram,
            icon_later,
            icon_dark_later,
            dock_art,
        );
        eprintln!("vmmate-present needs macOS");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn a(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn arguments() {
        let p = parse(&a(&["--frames", "/x"])).unwrap();
        assert_eq!(
            (p.frames.to_str().unwrap(), p.scale, p.name.as_str(), p.icon),
            ("/x", 1.0, "Windows app", None)
        );
        let p = parse(&a(&["--frames", "/x", "--scale", "2", "--name", "Ste\nam"])).unwrap();
        assert_eq!((p.scale, p.name.as_str()), (2.0, "Steam"));
        let p = parse(&a(&["--frames", "/x", "--icon", "/h/icons/a.icns"])).unwrap();
        assert_eq!(
            p.icon.as_deref(),
            Some(std::path::Path::new("/h/icons/a.icns"))
        );
        assert!(
            parse(&a(&["--frames", "/x", "--icon", "a.icns"])).is_none(),
            "relative"
        );
        assert!(parse(&a(&["--frames", "/x", "--icon"])).is_none());
        let p = parse(&a(&[
            "--frames",
            "/x",
            "--icon-dark",
            "/h/d.icns",
            "--monogram",
        ]))
        .unwrap();
        assert_eq!(
            (p.icon_dark.as_deref(), p.monogram),
            (Some(std::path::Path::new("/h/d.icns")), true)
        );
        assert!(
            parse(&a(&["--frames", "/x", "--icon-dark", "d.icns"])).is_none(),
            "relative"
        );
        assert!(!parse(&a(&["--frames", "/x"])).unwrap().monogram);
        assert!(!parse(&a(&["--frames", "/x"])).unwrap().dock_art);
        assert!(
            parse(&a(&["--frames", "/x", "--dock-art"]))
                .unwrap()
                .dock_art
        );
        let p = parse(&a(&[
            "--frames",
            "/x",
            "--icon-later",
            "/l.icns",
            "--icon-dark-later",
            "/d.icns",
        ]))
        .unwrap();
        assert_eq!(
            (p.icon_later.as_deref(), p.icon_dark_later.as_deref()),
            (
                Some(std::path::Path::new("/l.icns")),
                Some(std::path::Path::new("/d.icns"))
            )
        );
        assert!(
            parse(&a(&["--frames", "/x", "--icon-later", "l.icns"])).is_none(),
            "relative"
        );
        assert!(parse(&a(&["--frames"])).is_none());
        assert!(parse(&a(&["--scale", "2"])).is_none(), "no frames");
        assert!(parse(&a(&["--frames", "/x", "--scale", "9"])).is_none());
        assert!(parse(&a(&["--frames", "/x", "--bogus"])).is_none());
    }
}
