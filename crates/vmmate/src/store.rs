//! `vmmate store add <store>` (block LS1, docs/designs/store-steam1.md): the menu-bar app's
//! "Add Steam" and the same step from a terminal. The flow is `vmmate_store::flow` (plain Rust,
//! tested on any host); this module adapts the controller's tools (through the resident
//! controller, so the client stays up after the command ends), adds the app's icon and record
//! as `apps install` does, and prints progress lines. Only with `VMMATE_STORE_STEAM1=1`.

use std::io::Write as _;

use serde_json::{Value, json};

use crate::apps::AppTools;
use crate::recipe::Cancel;
use crate::setup::Failure;

pub const CLI_USAGE: &str = "\
USAGE:
  vmmate store add steam [--base B] [--json]
      Add the Windows Steam client in an environment of its own: Valve's installer (checked
      against its sha256 pin), a silent install, then Steam's first start on this Mac. Sign in
      in Steam's own window; VMMate doesn't record or store your password and accepts no agreement
      for you. Needs VMMATE_STORE_STEAM1=1.";

struct Adapter<'a>(&'a dyn AppTools);

impl vmmate_store::Tools for Adapter<'_> {
    fn call(&self, tool: &str, args: Value) -> Result<Value, vmmate_store::Failure> {
        self.0
            .call(tool, args)
            .map_err(|f| vmmate_store::Failure::new(&f.kind, f.message))
    }
}

/// Add `store` with `tools` (the CLI's: the resident controller's): the store flow, then the app's
/// icon and its record beside the app list (`apps::write_record`).
pub fn add(
    store: &'static vmmate_store::Store,
    tools: &dyn AppTools,
    opts: &vmmate_store::flow::Options,
    cancel: &Cancel,
    say: &(dyn Fn(Value) + Sync),
) -> Result<Value, Failure> {
    let mut v =
        vmmate_store::flow::add(store, &Adapter(tools), opts, &|| cancel.is_cancelled(), say)
            .map_err(|f| Failure::new(&f.kind, f.message))?;
    let env = v["env"].as_str().unwrap_or_default().to_string();
    let dir = std::path::PathBuf::from(
        v.as_object_mut()
            .and_then(|o| o.remove("dir"))
            .and_then(|d| d.as_str().map(str::to_string))
            .unwrap_or_default(),
    );
    let found = vec![crate::apps::Found {
        name: store.name.to_string(),
        exe: store.exe.to_string(),
    }];
    let apps =
        crate::apps::app_entries(&opts.home, &env, &dir, &found, &mut Default::default(), say);
    crate::apps::write_record(&opts.home, &env, &apps);
    v["apps"] = json!(apps);
    Ok(v)
}

/// `vmmate store …`.
pub fn cli(
    args: &[String],
    open: impl FnOnce() -> crate::error::Result<crate::runtime::Runtime>,
) -> u8 {
    let usage = |m: &str| {
        eprintln!("vmmate store: {m}\n{CLI_USAGE}");
        2
    };
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            println!("{CLI_USAGE}");
            return 0;
        }
        Some("add") => {}
        Some(o) => return usage(&format!("unknown command {o:?}")),
        None => return usage("missing command"),
    }
    let (mut id, mut base, mut json_out) = (None::<String>, None::<String>, false);
    let mut it = args[1..].iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => json_out = true,
            "--base" => match it.next() {
                Some(b) => base = Some(b.clone()),
                None => return usage("--base needs a value"),
            },
            s if id.is_none() && !s.starts_with("--") => id = Some(s.to_string()),
            o => return usage(&format!("unknown argument {o:?}")),
        }
    }
    let Some(id) = id else {
        return usage("missing the store (steam)");
    };
    // SAFETY: isatty only inspects the descriptor.
    let lines = json_out || unsafe { libc::isatty(1) } != 1;
    let fail = |f: Failure| {
        if lines {
            println!("{}", json!({"error": f.json()}));
        } else {
            eprintln!("vmmate store: {} ({})", f.message, f.kind);
        }
        1
    };
    let Some(store) = vmmate_store::find(&id, vmmate_store::steam1_enabled()) else {
        return fail(Failure::new(
            "not_supported",
            format!(
                "no store {id:?} in this build (Add Steam needs {}=1)",
                vmmate_store::SWITCH
            ),
        ));
    };
    let emit = |v: Value| {
        let mut o = std::io::stdout().lock();
        if lines {
            let _ = writeln!(o, "{v}");
        } else if let Some(s) = v["step"].as_str() {
            let t = match s {
                "environment" => format!("environment {}", v["env"].as_str().unwrap_or("")),
                "fetching" => format!("downloading {} from its publisher", store.name),
                "fetched" => format!(
                    "installer checked (sha256 {})",
                    v["sha256"].as_str().unwrap_or("")
                ),
                "installing" => format!("installing {}", store.name),
                "first_run" => format!("starting {} on this Mac", store.name),
                "updating" => format!(
                    "{} is updating itself (a few minutes the first time)",
                    store.name
                ),
                "sign_in" => vmmate_store::flow::SIGN_IN_MESSAGE.to_string(),
                _ => s.to_string(),
            };
            let _ = writeln!(o, "{t}");
        }
        let _ = o.flush();
    };
    let rt = match open() {
        Ok(r) => r,
        Err(e) => return fail(Failure::from(e)),
    };
    let home = crate::default_home();
    // refused before anything is downloaded
    if let Err(e) = crate::trial::check(&home, rt.serves_agent(), "launch", &json!({})) {
        return fail(Failure::from(e));
    }
    let defaulted = base.is_none();
    let requested = base.unwrap_or_else(|| crate::setup::DEFAULT_WINDOWS_BASE.to_string());
    let base = crate::layers::install_base(
        &home,
        &requested,
        &crate::profile::engine_identity(rt.engine_install_root()),
    );
    if defaulted
        && let Err(e) = rt
            .check_person_default_base(&requested)
            .and_then(|()| rt.check_person_default_base(&base))
    {
        return fail(Failure::from(e));
    }
    let opts = vmmate_store::flow::Options::new(&base, &home, vmmate_store::Cef::from_env());
    let tools = crate::apps::Forwarding::new(&rt, home);
    match add(store, &tools, &opts, &Cancel::with_sigint(), &emit) {
        Ok(v) => {
            if lines {
                println!("{}", json!({"result": v}));
            } else {
                println!(
                    "{} added in environment {}",
                    store.name,
                    v["env"].as_str().unwrap_or("")
                );
            }
            0
        }
        Err(f) => fail(f),
    }
}
