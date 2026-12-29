//! "Add to Mac Steam" end to end on a fake Mac Steam folder (macsteam.rs).

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use crate::macsteam::{self, Ctx, Error, Item, Probe};
use crate::shortcuts::{Shortcut, Shortcuts};
use crate::steam::Art;
use crate::vdf::{self, Value};

const JPEG: &[u8] = include_bytes!("../testdata/tiny.jpg");

/// Answers in order, then the last one forever.
struct Seq(RefCell<Vec<Option<bool>>>);

impl Seq {
    fn closed() -> Seq {
        Seq(RefCell::new(vec![Some(false)]))
    }
}

impl Probe for Seq {
    fn steam_running(&self) -> Option<bool> {
        let mut v = self.0.borrow_mut();
        if v.len() > 1 { v.remove(0) } else { v[0] }
    }
}

struct Fx {
    dir: PathBuf,
}

impl Drop for Fx {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fx {
    fn new(tag: &str, accounts: &[&str]) -> Fx {
        let dir = std::env::temp_dir().join(format!(
            "vmmate-macsteam-tx-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for a in accounts {
            std::fs::create_dir_all(dir.join("Steam/userdata").join(a).join("config")).unwrap();
        }
        std::fs::create_dir_all(dir.join("Applications/vmmate")).unwrap();
        std::fs::create_dir_all(dir.join("cache")).unwrap();
        std::fs::write(dir.join("cache/480p.jpg"), JPEG).unwrap();
        Fx { dir }
    }

    fn ctx<'a>(&self, probe: &'a dyn Probe) -> Ctx<'a> {
        Ctx {
            steam_root: self.dir.join("Steam"),
            state_dir: self.dir.join("state"),
            probe,
            now: 1_762_646_400,
        }
    }

    fn item(&self, n: u64) -> Item {
        let launcher = self.dir.join(format!("Applications/vmmate/Game {n}.app"));
        std::fs::create_dir_all(launcher.join("Contents")).unwrap();
        Item {
            app_id: format!("s1-steam-{n}"),
            name: format!("Game {n}"),
            launcher,
            art: Art {
                portrait: Some(self.dir.join("cache/480p.jpg")),
                root: Some(self.dir.clone()),
                ..Art::default()
            },
        }
    }

    fn file(&self, acc: &str) -> PathBuf {
        self.dir
            .join("Steam/userdata")
            .join(acc)
            .join("config/shortcuts.vdf")
    }

    fn grid(&self, acc: &str) -> PathBuf {
        self.dir
            .join("Steam/userdata")
            .join(acc)
            .join("config/grid")
    }

    fn backups(&self, acc: &str) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(self.dir.join("state/backups").join(acc))
            .map(|r| r.flatten().map(|e| e.path()).collect())
            .unwrap_or_default();
        v.sort();
        v
    }
}

fn theirs() -> Vec<u8> {
    vdf::write(&[(
        b"shortcuts".to_vec(),
        Value::Map(vec![(
            b"0".to_vec(),
            Value::Map(vec![
                (b"appid".to_vec(), Value::I32(-77)),
                (b"AppName".to_vec(), Value::Str(b"Emulator".to_vec())),
                (
                    b"Exe".to_vec(),
                    Value::Str(b"\"/Applications/Emu.app\"".to_vec()),
                ),
                (b"custom".to_vec(), Value::U64(9)),
            ]),
        )]),
    )])
}

fn exes(p: &Path) -> Vec<String> {
    Shortcuts::parse(&std::fs::read(p).unwrap())
        .unwrap()
        .exes()
        .into_iter()
        .map(|e| String::from_utf8(e).unwrap())
        .collect()
}

#[test]
fn stamps_are_utc() {
    assert_eq!(macsteam::stamp(0), "19700101T000000Z");
    assert_eq!(macsteam::stamp(1_762_646_400), "20251109T000000Z");
    assert_eq!(macsteam::stamp(951_782_400 + 3661), "20000229T010101Z");
}

#[test]
fn no_mac_steam_and_open_steam_change_nothing() {
    let fx = Fx::new("refuse", &[]);
    let p = Seq::closed();
    assert_eq!(
        macsteam::sync(&fx.ctx(&p), &[fx.item(1)], true),
        Err(Error::NoMacSteam)
    );
    let fx = Fx::new("refuse2", &["42"]);
    let open = Seq(RefCell::new(vec![Some(true)]));
    assert_eq!(
        macsteam::sync(&fx.ctx(&open), &[fx.item(1)], true),
        Err(Error::SteamRunning)
    );
    let unknown = Seq(RefCell::new(vec![None]));
    assert_eq!(
        macsteam::sync(&fx.ctx(&unknown), &[fx.item(1)], true),
        Err(Error::SteamUnknown)
    );
    assert!(!fx.file("42").exists());
    assert!(!fx.dir.join("state").exists());
}

#[test]
fn add_to_a_persons_file_then_undo_restores_it_exactly() {
    let fx = Fx::new("undo", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq::closed();
    let (a, b) = (fx.item(1), fx.item(2));
    let r = macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], true).unwrap();
    assert_eq!(r.accounts, ["42"]);
    assert_eq!(r.added, ["s1-steam-1", "s1-steam-2"]);
    assert_eq!(r.art, 2);
    assert_eq!(r.backups.len(), 1);
    assert_eq!(std::fs::read(&r.backups[0]).unwrap(), theirs());
    let e = exes(&fx.file("42"));
    assert_eq!(e[0], "\"/Applications/Emu.app\"");
    assert_eq!(e[1], format!("\"{}\"", a.launcher.display()));
    // the person's entry is byte-identical inside the new file
    let id = Shortcut::for_launcher(&a.name, &a.launcher).appid();
    let art = fx.grid("42").join(format!("{id}p.png"));
    assert!(std::fs::read(&art).unwrap().starts_with(b"\x89PNG"));
    // a second sync changes nothing and takes no backup
    let r2 = macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], false).unwrap();
    assert!(r2.added.is_empty() && r2.removed.is_empty() && r2.backups.is_empty());
    let st = macsteam::status(&fx.ctx(&p));
    assert_eq!(st.added, ["s1-steam-1", "s1-steam-2"]);
    assert!(st.can_undo && st.mac_steam);
    let u = macsteam::undo(&fx.ctx(&p)).unwrap();
    assert!(u.restored);
    assert_eq!(std::fs::read(fx.file("42")).unwrap(), theirs());
    assert!(!art.exists());
    assert!(!macsteam::status(&fx.ctx(&p)).can_undo);
}

#[test]
fn undo_without_a_file_before_removes_it() {
    let fx = Fx::new("nofile", &["42"]);
    let p = Seq::closed();
    macsteam::sync(&fx.ctx(&p), &[fx.item(1)], true).unwrap();
    assert!(fx.file("42").exists());
    assert!(macsteam::undo(&fx.ctx(&p)).unwrap().restored);
    assert!(!fx.file("42").exists());
}

#[test]
fn undo_after_the_person_changed_the_file_removes_only_ours() {
    let fx = Fx::new("partial", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq::closed();
    let a = fx.item(1);
    macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    // the person adds their own game in Steam afterwards
    let mut s = Shortcuts::parse(&std::fs::read(fx.file("42")).unwrap()).unwrap();
    s.add(&Shortcut::for_launcher(
        "Mine",
        Path::new("/Applications/Mine.app"),
    ));
    std::fs::write(fx.file("42"), s.bytes()).unwrap();
    let u = macsteam::undo(&fx.ctx(&p)).unwrap();
    assert!(!u.restored);
    assert_eq!(
        exes(&fx.file("42")),
        ["\"/Applications/Emu.app\"", "\"/Applications/Mine.app\""]
    );
}

#[test]
fn an_entry_the_person_removed_comes_back_only_when_asked() {
    let fx = Fx::new("declined", &["42"]);
    let p = Seq::closed();
    let (a, b) = (fx.item(1), fx.item(2));
    macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], true).unwrap();
    let mut s = Shortcuts::parse(&std::fs::read(fx.file("42")).unwrap()).unwrap();
    let sa = Shortcut::for_launcher(&a.name, &a.launcher);
    assert_eq!(s.remove(&[(sa.exe.clone(), sa.appid())]), 1);
    std::fs::write(fx.file("42"), s.bytes()).unwrap();
    let r = macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], false).unwrap();
    assert!(r.added.is_empty());
    assert_eq!(r.declined, ["s1-steam-1"]);
    assert_eq!(macsteam::status(&fx.ctx(&p)).declined, ["s1-steam-1"]);
    let r = macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], true).unwrap();
    assert_eq!(r.added, ["s1-steam-1"]);
}

#[test]
fn an_uninstalled_game_leaves_mac_steam() {
    let fx = Fx::new("uninstall", &["42"]);
    let p = Seq::closed();
    let (a, b) = (fx.item(1), fx.item(2));
    macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], true).unwrap();
    let id = Shortcut::for_launcher(&a.name, &a.launcher).appid();
    assert!(fx.grid("42").join(format!("{id}p.png")).exists());
    std::fs::remove_dir_all(&a.launcher).unwrap();
    let r = macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], false).unwrap();
    assert_eq!(r.removed, ["s1-steam-1"]);
    assert_eq!(
        exes(&fx.file("42")),
        [format!("\"{}\"", b.launcher.display())]
    );
    assert!(!fx.grid("42").join(format!("{id}p.png")).exists());
    // not wanted any more: removed too
    let r = macsteam::sync(&fx.ctx(&p), &[], false).unwrap();
    assert_eq!(r.removed, ["s1-steam-2"]);
    assert!(exes(&fx.file("42")).is_empty());
}

#[test]
fn a_damaged_file_is_never_written() {
    let fx = Fx::new("damaged", &["42", "43"]);
    std::fs::write(fx.file("42"), b"\x00shortcuts\x00\x01trunc").unwrap();
    let p = Seq::closed();
    let e = macsteam::sync(&fx.ctx(&p), &[fx.item(1)], true).unwrap_err();
    assert!(
        matches!(e, Error::Damaged { ref account, .. } if account == "42"),
        "{e:?}"
    );
    assert_eq!(
        std::fs::read(fx.file("42")).unwrap(),
        b"\x00shortcuts\x00\x01trunc"
    );
    // the other account was not changed either
    assert!(!fx.file("43").exists());
    #[cfg(unix)]
    {
        std::fs::remove_file(fx.file("42")).unwrap();
        std::os::unix::fs::symlink("/etc/hosts", fx.file("42")).unwrap();
        assert!(matches!(
            macsteam::sync(&fx.ctx(&p), &[fx.item(1)], true),
            Err(Error::Damaged { .. })
        ));
    }
}

#[test]
fn steam_opening_mid_write_aborts_the_change() {
    let fx = Fx::new("race", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq(RefCell::new(vec![Some(false), Some(true)]));
    let a = fx.item(1);
    assert_eq!(
        macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true),
        Err(Error::SteamRunning)
    );
    assert_eq!(std::fs::read(fx.file("42")).unwrap(), theirs());
    let id = Shortcut::for_launcher(&a.name, &a.launcher).appid();
    assert!(!fx.grid("42").join(format!("{id}p.png")).exists());
    let leftovers: Vec<_> = std::fs::read_dir(fx.file("42").parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".vmmate-"))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn the_persons_own_grid_art_wins() {
    let fx = Fx::new("ownart", &["42"]);
    let a = fx.item(1);
    let id = Shortcut::for_launcher(&a.name, &a.launcher).appid();
    std::fs::create_dir_all(fx.grid("42")).unwrap();
    std::fs::write(fx.grid("42").join(format!("{id}p.jpg")), b"mine").unwrap();
    let p = Seq::closed();
    let r = macsteam::sync(&fx.ctx(&p), &[a], true).unwrap();
    assert_eq!(r.art, 0);
    assert!(!fx.grid("42").join(format!("{id}p.png")).exists());
    macsteam::undo(&fx.ctx(&p)).unwrap();
    assert_eq!(
        std::fs::read(fx.grid("42").join(format!("{id}p.jpg"))).unwrap(),
        b"mine"
    );
}

#[test]
fn the_most_recent_account_is_chosen() {
    let fx = Fx::new("recent", &["42", "43"]);
    std::fs::create_dir_all(fx.dir.join("Steam/config")).unwrap();
    // 76561197960265771 = account 43
    std::fs::write(
        fx.dir.join("Steam/config/loginusers.vdf"),
        "\"users\"\n{\n\t\"76561197960265770\"\n\t{\n\t\t\"MostRecent\"\t\t\"0\"\n\t}\n\t\"76561197960265771\"\n\t{\n\t\t\"MostRecent\"\t\t\"1\"\n\t}\n}\n",
    )
    .unwrap();
    assert_eq!(macsteam::accounts(&fx.dir.join("Steam")), ["43"]);
    std::fs::remove_file(fx.dir.join("Steam/config/loginusers.vdf")).unwrap();
    assert_eq!(macsteam::accounts(&fx.dir.join("Steam")), ["42", "43"]);
}

#[test]
fn backups_are_private_and_bounded() {
    use std::os::unix::fs::PermissionsExt as _;
    let fx = Fx::new("backups", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq::closed();
    for i in 0..30 {
        let a = fx.item(i);
        macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    }
    let b = fx.backups("42");
    // 20 newest plus the pristine copy
    assert_eq!(b.len(), 21);
    assert!(b.iter().any(|x| std::fs::read(x).unwrap() == theirs()));
    let mode = std::fs::metadata(&b[0]).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let dmode = std::fs::metadata(fx.dir.join("state/backups/42"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dmode, 0o700);
    assert!(macsteam::undo(&fx.ctx(&p)).unwrap().restored);
    assert_eq!(std::fs::read(fx.file("42")).unwrap(), theirs());
}

#[test]
fn an_account_written_before_a_refusal_stays_in_the_ledger() {
    let fx = Fx::new("partial-accounts", &["42", "43"]);
    // closed at the start and for account 42's rename; open by account 43's
    let p = Seq(RefCell::new(vec![Some(false), Some(false), Some(true)]));
    let a = fx.item(1);
    assert_eq!(
        macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true),
        Err(Error::SteamRunning)
    );
    assert_eq!(
        exes(&fx.file("42")),
        [format!("\"{}\"", a.launcher.display())]
    );
    assert!(!fx.file("43").exists());
    let closed = Seq::closed();
    assert_eq!(macsteam::status(&fx.ctx(&closed)).added, ["s1-steam-1"]);
    // undo finds it
    assert!(macsteam::undo(&fx.ctx(&closed)).unwrap().restored);
    assert!(!fx.file("42").exists());
}

#[test]
fn undo_after_the_person_added_a_game_between_two_syncs_keeps_it() {
    let fx = Fx::new("between", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq::closed();
    let (a, b) = (fx.item(1), fx.item(2));
    macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    let mut s = Shortcuts::parse(&std::fs::read(fx.file("42")).unwrap()).unwrap();
    s.add(&Shortcut::for_launcher(
        "Mine",
        Path::new("/Applications/Mine.app"),
    ));
    std::fs::write(fx.file("42"), s.bytes()).unwrap();
    // vmmate writes again: the file is then exactly what it wrote
    macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], false).unwrap();
    let u = macsteam::undo(&fx.ctx(&p)).unwrap();
    assert!(!u.restored);
    assert_eq!(
        exes(&fx.file("42")),
        ["\"/Applications/Emu.app\"", "\"/Applications/Mine.app\""]
    );
}

#[test]
fn a_new_baseline_after_everything_was_removed() {
    let fx = Fx::new("rebase", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq::closed();
    let a = fx.item(1);
    macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    macsteam::sync(&fx.ctx(&p), &[], false).unwrap();
    // the person adds a game, then vmmate adds again: undo goes back to the file with their game
    let mut s = Shortcuts::parse(&std::fs::read(fx.file("42")).unwrap()).unwrap();
    s.add(&Shortcut::for_launcher(
        "Mine",
        Path::new("/Applications/Mine.app"),
    ));
    let mine = s.bytes();
    std::fs::write(fx.file("42"), &mine).unwrap();
    macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    assert!(macsteam::undo(&fx.ctx(&p)).unwrap().restored);
    assert_eq!(std::fs::read(fx.file("42")).unwrap(), mine);
}

#[test]
fn a_damaged_ledger_or_pristine_copy_is_never_trusted() {
    let fx = Fx::new("ledger", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq::closed();
    let a = fx.item(1);
    macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    // the pristine copy changed behind vmmate's back: undo removes only its entries
    let pristine = fx.backups("42")[0].clone();
    std::fs::write(&pristine, b"junk").unwrap();
    assert!(!macsteam::undo(&fx.ctx(&p)).unwrap().restored);
    assert_eq!(std::fs::read(fx.file("42")).unwrap(), theirs());
    // a damaged ledger: refused, not overwritten
    std::fs::write(fx.dir.join("state/ledger.json"), b"{trunc").unwrap();
    assert!(matches!(
        macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true),
        Err(Error::Io(_))
    ));
    assert!(matches!(macsteam::undo(&fx.ctx(&p)), Err(Error::Io(_))));
    assert_eq!(
        std::fs::read(fx.dir.join("state/ledger.json")).unwrap(),
        b"{trunc"
    );
}

#[test]
fn undo_with_the_file_gone_just_forgets() {
    let fx = Fx::new("gone", &["42"]);
    let p = Seq::closed();
    macsteam::sync(&fx.ctx(&p), &[fx.item(1)], true).unwrap();
    std::fs::remove_dir_all(fx.dir.join("Steam/userdata/42/config")).unwrap();
    macsteam::undo(&fx.ctx(&p)).unwrap();
    assert!(!macsteam::status(&fx.ctx(&p)).can_undo);
}

#[test]
fn a_sync_of_its_own_touches_only_accounts_already_added_to() {
    let fx = Fx::new("scoped", &["42", "43"]);
    std::fs::create_dir_all(fx.dir.join("Steam/config")).unwrap();
    let recent = |id64: &str| {
        std::fs::write(
            fx.dir.join("Steam/config/loginusers.vdf"),
            format!("\"users\" {{ \"{id64}\" {{ \"MostRecent\" \"1\" }} }}"),
        )
        .unwrap();
    };
    // 76561197960265770 = account 42
    recent("76561197960265770");
    let p = Seq::closed();
    let (a, b) = (fx.item(1), fx.item(2));
    macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    // the person switches to account 43; a game is installed: only 42 follows
    recent("76561197960265771");
    let r = macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], false).unwrap();
    assert_eq!(r.accounts, ["42"]);
    assert_eq!(r.added, ["s1-steam-2"]);
    assert!(!fx.file("43").exists());
    // an explicit Add reaches 43
    let r = macsteam::sync(&fx.ctx(&p), &[a.clone(), b.clone()], true).unwrap();
    assert_eq!(r.accounts, ["43"]);
    assert_eq!(exes(&fx.file("43")).len(), 2);
    // with nothing added anywhere, a sync of its own writes nothing
    let fx2 = Fx::new("scoped2", &["42"]);
    let r = macsteam::sync(&fx2.ctx(&p), &[fx2.item(1)], false).unwrap();
    assert!(r.accounts.is_empty() && r.added.is_empty());
    assert!(!fx2.file("42").exists());
}

/// Closed; on its second question (just before the rename) it notes what the ledger says.
struct Peek {
    calls: RefCell<u32>,
    ledger: PathBuf,
    seen: RefCell<Option<String>>,
}

impl Probe for Peek {
    fn steam_running(&self) -> Option<bool> {
        *self.calls.borrow_mut() += 1;
        if *self.calls.borrow() == 2 {
            *self.seen.borrow_mut() = std::fs::read_to_string(&self.ledger).ok();
        }
        Some(false)
    }
}

#[test]
fn the_ledger_names_an_entry_before_the_file_has_it() {
    let fx = Fx::new("ledger-first", &["42"]);
    let p = Peek {
        calls: RefCell::new(0),
        ledger: fx.dir.join("state/ledger.json"),
        seen: RefCell::new(None),
    };
    macsteam::sync(&fx.ctx(&p), &[fx.item(1)], true).unwrap();
    let seen = p
        .seen
        .borrow()
        .clone()
        .expect("ledger written before the rename");
    assert!(seen.contains("s1-steam-1"));
    assert_eq!(exes(&fx.file("42")).len(), 1);
    // refused at the rename: file and ledger both as they were
    let fx = Fx::new("ledger-undo", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let racy = Seq(RefCell::new(vec![Some(false), Some(true)]));
    assert_eq!(
        macsteam::sync(&fx.ctx(&racy), &[fx.item(1)], true),
        Err(Error::SteamRunning)
    );
    assert_eq!(std::fs::read(fx.file("42")).unwrap(), theirs());
    assert!(!macsteam::status(&fx.ctx(&Seq::closed())).can_undo);
}

#[test]
fn undo_leaves_a_hand_added_duplicate() {
    let fx = Fx::new("dup", &["42"]);
    let p = Seq::closed();
    let a = fx.item(1);
    macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    // the person adds the same launcher by hand under another name
    let mut s = Shortcuts::parse(&std::fs::read(fx.file("42")).unwrap()).unwrap();
    let mine = Shortcut::for_launcher("My copy", &a.launcher);
    let mut top = vdf::parse(&s.bytes()).unwrap();
    if let Value::Map(list) = &mut top[0].1 {
        list.push((b"1".to_vec(), mine.value()));
    }
    s = Shortcuts::parse(&vdf::write(&top)).unwrap();
    std::fs::write(fx.file("42"), s.bytes()).unwrap();
    let u = macsteam::undo(&fx.ctx(&p)).unwrap();
    assert!(!u.restored);
    let left = Shortcuts::parse(&std::fs::read(fx.file("42")).unwrap()).unwrap();
    assert_eq!(left.len(), 1);
    assert!(left.has(&mine.exe, mine.appid()));
}

#[test]
fn backups_within_one_second_keep_their_order() {
    let fx = Fx::new("same-second", &["42"]);
    std::fs::write(fx.file("42"), theirs()).unwrap();
    let p = Seq::closed();
    for i in 0..12 {
        macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&fx.item(i)), true).unwrap();
    }
    let b = fx.backups("42");
    let names: Vec<String> = b
        .iter()
        .map(|x| x.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names[0], "shortcuts-20251109T000000Z-000.vdf");
    assert_eq!(names[11], "shortcuts-20251109T000000Z-011.vdf");
    // name order is the order taken: the first is the pristine copy
    assert_eq!(std::fs::read(&b[0]).unwrap(), theirs());
}

#[test]
fn art_behind_a_folder_swapped_for_a_link_is_not_read() {
    let fx = Fx::new("art-link", &["42"]);
    let p = Seq::closed();
    let mut a = fx.item(1);
    // the art's folder is a link now (it was a real folder when the client was read)
    std::fs::create_dir_all(fx.dir.join("elsewhere")).unwrap();
    std::fs::write(fx.dir.join("elsewhere/480p.jpg"), JPEG).unwrap();
    std::fs::remove_dir_all(fx.dir.join("cache")).unwrap();
    std::os::unix::fs::symlink(fx.dir.join("elsewhere"), fx.dir.join("cache")).unwrap();
    let r = macsteam::sync(&fx.ctx(&p), std::slice::from_ref(&a), true).unwrap();
    assert_eq!(r.art, 0);
    // a path outside the root, or no root: nothing read
    a.art.portrait = Some(fx.dir.join("elsewhere/480p.jpg"));
    a.art.root = Some(fx.dir.join("cache"));
    let b = fx.item(2);
    let mut b2 = b.clone();
    b2.art = a.art.clone();
    assert_eq!(
        macsteam::sync(&fx.ctx(&p), &[a.clone(), b2], true)
            .unwrap()
            .art,
        0
    );
}
