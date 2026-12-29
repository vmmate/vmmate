//! The database format (`data/compatdb.json`, written by scripts/build-compatdb.py).
//!
//! Format 2 adds an optional `card` to game entries: the scorecard of the public games list
//! (scripts/scorecard.py; v1 plan "Scorecard": label, Steam and game failures, median FPS, the
//! slowest second, first frame and hitches on a first and a cached run, CrossOver's label and
//! FPS). The reader takes format 1 and 2. Raising the number before v1 is safe for the bundled DB:
//! every build carries its own. It is not free for signed DB updates: the rc builds testers hold
//! (rc12 and older) read format 1 only, refuse a format-2 update and keep their built-in DB, and
//! vmmate-update stores the envelope and raises its version floor before the DB is parsed, so such
//! a build would refuse every later update of the same channel. So no format-2 `compatdb.json` is
//! published on the feed until every tester has a format-2 build (docs/designs/release-v1.md).
//! Once v1 ships, every change must be additive under format 2: new optional fields only. Entries
//! and the file keep refusing unknown fields (they could carry actions); a card ignores unknown
//! fields and a card that does not parse is dropped with its entry kept, so new card fields reach
//! old clients as nothing rather than as a refused DB.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, OnceLock, RwLock};

use serde::{Deserialize, Serialize};

use crate::norm;
use crate::profile::{Profile, Skipped};

/// The format the builder writes. Format 2 adds `profiles` (docs/designs/no-bottles.md §3.2)
/// and the games' optional `card`; this build reads it and every format from [`MIN_FORMAT`] on.
pub const FORMAT: u32 = 2;
/// The oldest format this build still reads (format 1: no `profiles`, no `card`).
pub const MIN_FORMAT: u32 = 1;
/// Largest DB accepted (the bundled one is ~50 KB).
pub const MAX_DB_BYTES: usize = 8 << 20;
pub const MAX_ENTRIES: usize = 20_000;
/// Longest string kept from the DB (names, notes).
const MAX_TEXT: usize = 400;
/// Longest short field kept (ids, codes, dates, file names).
const MAX_SHORT: usize = 128;
/// Largest number kept on a card (FPS, seconds, milliseconds, hitches per minute); anything
/// larger, negative or not finite is dropped.
const MAX_CARD_NUMBER: f64 = 1_000_000.0;
pub const MAX_OVERRIDES: usize = 4096;
const MAX_KINDS: usize = 64;

/// What a person sees: four buckets, as Steam Deck Verified does.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Tested on vmmate's current engine and it works.
    Works,
    /// It works, with named gaps.
    WorksWithNotes,
    /// Tested and it fails, or the file needs something vmmate cannot do.
    DoesntWorkYet,
    /// Not tested; what the file shows is in the notes.
    Unknown,
}

impl Verdict {
    /// The words the status bar shows.
    pub fn label(self) -> &'static str {
        match self {
            Verdict::Works => "Works",
            Verdict::WorksWithNotes => "Works with notes",
            Verdict::DoesntWorkYet => "Problem found",
            Verdict::Unknown => "Unknown",
        }
    }
}

/// One tested app or game. Data only (security audit M2): names, verdicts, notes and hashes; no
/// field ever drives an action (no environment variables, DLL overrides, URLs or recipe steps),
/// and unknown fields are refused so a newer file cannot slip any in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub id: String,
    pub name: String,
    /// "app", "game" or "launcher" (a store client: Steam, Epic, ...).
    pub kind: String,
    #[serde(default)]
    pub category: Option<String>,
    pub verdict: Verdict,
    #[serde(default)]
    pub notes: Vec<String>,
    #[serde(default)]
    pub reasons: Vec<String>,
    /// Date of the result (YYYY-MM-DD).
    #[serde(default)]
    pub tested: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub api: Option<String>,
    #[serde(default)]
    pub installer: Option<String>,
    /// Program file names (lower case).
    #[serde(default)]
    pub exe: Vec<String>,
    /// Installer/archive file names we tested (lower case).
    #[serde(default)]
    pub files: Vec<String>,
    /// sha256 (lower-case hex) of the installers we tested.
    #[serde(default)]
    pub sha256: Vec<String>,
    /// The game's scorecard (format 2; games only: kind or category "game", the latter an app-suite
    /// game). Lenient: a card that does not parse is dropped, the entry stays.
    #[serde(
        default,
        deserialize_with = "lenient_card",
        skip_serializing_if = "Option::is_none"
    )]
    pub card: Option<Card>,
}

/// A tested game's scorecard as the public games list shows it (docs/compat/README.md). Display
/// data only: text and numbers, no field drives an action. Unknown fields are ignored (not kept),
/// so a newer DB can add card fields under format 2.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Card {
    /// "Runs", "Runs with gaps", "Doesn't run yet", "Not tested" or "Not tested: Steam failed
    /// before the game started".
    pub label: String,
    /// Steam's own failure (Steam did not start or sign in), apart from the game's.
    #[serde(default)]
    pub steam_failure: Option<String>,
    /// Where the game itself failed, in plain words.
    #[serde(default)]
    pub game_failure: Option<String>,
    #[serde(default)]
    pub fps_median: Option<f64>,
    /// The 1st percentile of the one-per-second FPS readings over the measured scene (roughly its
    /// slowest second; not a percentile of frame times).
    #[serde(default)]
    pub fps_slowest_second: Option<f64>,
    /// The first run in a fresh install.
    #[serde(default)]
    pub first_run: Option<RunCard>,
    /// A later run in the same install (caches and compiled shaders kept).
    #[serde(default)]
    pub cached_run: Option<RunCard>,
    /// The settings the game was measured at.
    #[serde(default)]
    pub settings: Option<String>,
    #[serde(default)]
    pub engine_build: Option<String>,
    /// CrossOver 26.3 on the same scene, when it was run.
    #[serde(default)]
    pub crossover: Option<CrossoverCard>,
}

/// One kind of run (first or cached) on a card.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunCard {
    #[serde(default)]
    pub runs: u32,
    /// Seconds from launch to the first frame.
    #[serde(default)]
    pub first_frame_s: Option<f64>,
    /// Frames over twice the median frame time and 25 ms, per minute (vmmate only).
    #[serde(default)]
    pub hitches_per_min: Option<f64>,
    /// The longest frame time once frames flow, in milliseconds (vmmate only).
    #[serde(default)]
    pub longest_hitch_ms: Option<f64>,
}

/// CrossOver's part of a card.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CrossoverCard {
    pub label: String,
    #[serde(default)]
    pub fps_median: Option<f64>,
    #[serde(default)]
    pub fps_slowest_second: Option<f64>,
}

/// How one installer kind did in our runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindStats {
    pub tested: u32,
    pub installed: u32,
}

/// A per-program runtime override (apps/compat/*.json), shown as a note.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Override {
    pub exe: String,
    pub note: String,
}

/// A title whose anti-cheat keeps it from running on a Mac, from the AreWeAntiCheatYet list
/// (MIT; docs/compat/awacy). A label only.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AntiCheatTitle {
    pub name: String,
    pub anti_cheat: Vec<String>,
    /// "denied" (the publisher refuses anything but Windows), "broken" (it does not work under a
    /// compatibility layer), "linux_only" (enabled for Linux/Proton only: a Linux module).
    pub status: String,
    /// Steam store id, when it is sold on Steam.
    #[serde(default)]
    pub steam: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    format: u32,
    /// The builder's record of its inputs (not used).
    #[serde(default)]
    #[allow(
        dead_code,
        reason = "declared so deny_unknown_fields accepts the builder's output"
    )]
    generated_from: Vec<String>,
    /// Monotonic (YYYYMMDD00 of the newest result by default): orders signed DB updates.
    #[serde(default)]
    version: u64,
    #[serde(default)]
    newest_result: Option<String>,
    #[serde(default)]
    installer_kinds: BTreeMap<String, KindStats>,
    #[serde(default)]
    overrides: Vec<Override>,
    #[serde(default)]
    anti_cheat_titles: Vec<AntiCheatTitle>,
    entries: Vec<Entry>,
    /// Per-title and engine-family profiles (format 2). Parsed one by one: a profile this build
    /// cannot read is skipped and reported, the rest of the DB still loads (review Q1).
    #[serde(default)]
    profiles: Vec<serde_json::Value>,
}

/// A loaded database with each entry's title keys (normalized token sets).
#[derive(Clone, Debug, Default)]
pub struct Db {
    pub version: u64,
    pub newest_result: Option<String>,
    pub installer_kinds: BTreeMap<String, KindStats>,
    pub overrides: Vec<Override>,
    pub anti_cheat_titles: Vec<AntiCheatTitle>,
    pub entries: Vec<Entry>,
    pub(crate) keys: Vec<Vec<Vec<String>>>,
    /// Each anti-cheat title's tokens (sorted), for exact matching.
    pub(crate) ac_keys: Vec<Vec<String>>,
    /// Profiles (format 2) and the ones left out, with why.
    pub profiles: Vec<Profile>,
    pub skipped_profiles: Vec<Skipped>,
    /// Profile index by id, title profiles by exe name, and title profiles without an exe key.
    by_id: HashMap<String, u32>,
    by_exe: HashMap<String, Vec<u32>>,
    no_exe: Vec<u32>,
}

static BUNDLED: &[u8] = include_bytes!("../data/compatdb.json");
static CURRENT: RwLock<Option<Arc<Db>>> = RwLock::new(None);

fn bundled_arc() -> &'static Arc<Db> {
    static DB: OnceLock<Arc<Db>> = OnceLock::new();
    DB.get_or_init(|| Arc::new(Db::parse(BUNDLED).unwrap_or_default()))
}

fn clip(s: &mut String) {
    clip_to(s, MAX_TEXT);
}

fn clip_short(s: &mut String) {
    clip_to(s, MAX_SHORT);
}

fn clip_to(s: &mut String, max: usize) {
    if s.len() > max {
        let mut n = max;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
}

fn lenient_card<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Card>, D::Error> {
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

fn clip_number(n: &mut Option<f64>) {
    if n.is_some_and(|x| !x.is_finite() || !(0.0..=MAX_CARD_NUMBER).contains(&x)) {
        *n = None;
    }
}

fn clip_run(r: &mut RunCard) {
    for n in [
        &mut r.first_frame_s,
        &mut r.hitches_per_min,
        &mut r.longest_hitch_ms,
    ] {
        clip_number(n);
    }
}

/// Clip a card like every other field: bounded strings, sane numbers.
fn clip_card(c: &mut Card) {
    clip_short(&mut c.label);
    for o in [&mut c.steam_failure, &mut c.game_failure, &mut c.settings]
        .into_iter()
        .flatten()
    {
        clip(o);
    }
    if let Some(b) = &mut c.engine_build {
        clip_short(b);
    }
    clip_number(&mut c.fps_median);
    clip_number(&mut c.fps_slowest_second);
    c.first_run.iter_mut().for_each(clip_run);
    c.cached_run.iter_mut().for_each(clip_run);
    if let Some(x) = &mut c.crossover {
        clip_short(&mut x.label);
        clip_number(&mut x.fps_median);
        clip_number(&mut x.fps_slowest_second);
    }
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

impl Db {
    /// Parse and check a database file (the built-in one: no profile is gated).
    pub fn parse(bytes: &[u8]) -> Result<Db, String> {
        Db::parse_with(bytes, None)
    }

    /// Parse a DB update for an app of build `app_build` (`CFBundleVersion`; 0 = a
    /// development build, every profile applies): a profile whose `min_app_build` is above it
    /// is skipped and named (`needs_app_build`), the built-in DB's profile of that id answers
    /// instead, and the update's profiles lose their `args` (command-line tokens come only from
    /// the DB built into the signed app: a leaked DB key must not reach a program's command line).
    pub fn parse_update(bytes: &[u8], app_build: u64) -> Result<Db, String> {
        Db::parse_with(
            bytes,
            Some(&crate::profile::Update {
                app_build,
                built_in: &Db::bundled().profiles,
            }),
        )
    }

    fn parse_with(bytes: &[u8], update: Option<&crate::profile::Update>) -> Result<Db, String> {
        if bytes.len() > MAX_DB_BYTES {
            return Err("compat database too large".into());
        }
        let f: File = serde_json::from_slice(bytes).map_err(|e| format!("compat database: {e}"))?;
        if !(MIN_FORMAT..=FORMAT).contains(&f.format) {
            return Err(format!(
                "compat database format {} (this build reads {MIN_FORMAT} to {FORMAT})",
                f.format
            ));
        }
        if f.profiles.len() > crate::profile::MAX_PROFILES {
            return Err("compat database has too many profiles".into());
        }
        if f.entries.len() > MAX_ENTRIES {
            return Err("compat database has too many entries".into());
        }
        let mut entries = f.entries;
        for e in &mut entries {
            if e.id.is_empty() || e.name.is_empty() {
                return Err("compat database: an entry without id or name".into());
            }
            clip(&mut e.name);
            clip_short(&mut e.id);
            clip_short(&mut e.kind);
            for o in [
                &mut e.category,
                &mut e.tested,
                &mut e.engine,
                &mut e.arch,
                &mut e.api,
                &mut e.installer,
            ]
            .into_iter()
            .flatten()
            {
                clip_short(o);
            }
            e.notes.truncate(16);
            e.notes.iter_mut().for_each(clip);
            e.reasons.truncate(16);
            e.reasons.iter_mut().for_each(clip_short);
            for v in [&mut e.exe, &mut e.files] {
                v.truncate(16);
                v.iter_mut().for_each(|s| {
                    clip_short(s);
                    *s = s.to_lowercase();
                });
            }
            e.sha256.truncate(16);
            e.sha256
                .iter_mut()
                .for_each(|s| *s = s.to_ascii_lowercase());
            if !e.sha256.iter().all(|s| is_hex64(s)) {
                return Err(format!("compat database: {}: bad sha256", e.id));
            }
            if f.format < 2 || (e.kind != "game" && e.category.as_deref() != Some("game")) {
                e.card = None;
            }
            e.card.iter_mut().for_each(clip_card);
        }
        let mut overrides = f.overrides;
        if overrides.len() > MAX_OVERRIDES {
            return Err("compat database has too many overrides".into());
        }
        for o in &mut overrides {
            clip_short(&mut o.exe);
            o.exe = o.exe.to_lowercase();
            clip(&mut o.note);
        }
        let mut installer_kinds = f.installer_kinds;
        if installer_kinds.len() > MAX_KINDS {
            return Err("compat database has too many installer kinds".into());
        }
        installer_kinds.retain(|k, _| k.len() <= MAX_SHORT);
        let mut newest_result = f.newest_result;
        if let Some(n) = &mut newest_result {
            clip_short(n);
        }
        let mut acs = f.anti_cheat_titles;
        if acs.len() > MAX_ENTRIES {
            return Err("compat database has too many anti-cheat titles".into());
        }
        for t in &mut acs {
            clip(&mut t.name);
            clip_short(&mut t.status);
            t.anti_cheat.truncate(8);
            t.anti_cheat.iter_mut().for_each(clip_short);
            if let Some(id) = &mut t.steam {
                clip_short(id);
            }
        }
        let ac_keys = acs.iter().map(|t| norm::exact_key(&t.name)).collect();
        let keys = entries.iter().map(norm::entry_keys).collect();
        let (profiles, skipped_profiles) = crate::profile::parse_all(f.profiles, update);
        let mut by_id = HashMap::new();
        let mut by_exe: HashMap<String, Vec<u32>> = HashMap::new();
        let mut no_exe = vec![];
        for (i, p) in profiles.iter().enumerate() {
            let i = i as u32;
            by_id.insert(p.id.clone(), i);
            if p.is_engine() {
                continue;
            }
            if p.matches.exe.is_empty() {
                no_exe.push(i);
            }
            for e in &p.matches.exe {
                let v = by_exe.entry(e.clone()).or_default();
                if !v.contains(&i) {
                    v.push(i);
                }
            }
        }
        Ok(Db {
            profiles,
            skipped_profiles,
            by_id,
            by_exe,
            no_exe,
            anti_cheat_titles: acs,
            ac_keys,
            version: f.version,
            newest_result,
            installer_kinds,
            overrides,
            entries,
            keys,
        })
    }

    /// The profile with this id.
    pub fn profile(&self, id: &str) -> Option<&Profile> {
        self.by_id
            .get(id)
            .and_then(|&i| self.profiles.get(i as usize))
    }

    /// The title profiles that may match a program named `exe` (lower case): the ones listing
    /// that name, then the ones without an exe key (store ids, sha256). An index lookup, no scan
    /// of the whole DB.
    pub fn title_candidates<'a>(&'a self, exe: &str) -> impl Iterator<Item = &'a Profile> + 'a {
        self.by_exe
            .get(exe)
            .into_iter()
            .flatten()
            .chain(self.no_exe.iter())
            .filter_map(|&i| self.profiles.get(i as usize))
    }

    /// The title profile of DB entry `entry` (its verdict's id), if the DB has one: what the
    /// install screen calls "Set up automatically for this title". A scan of the profiles
    /// (tens to a few hundred), once per picked file.
    pub fn profile_for_entry(&self, entry: &str) -> Option<&Profile> {
        self.profiles
            .iter()
            .find(|p| p.id.starts_with("title:") && p.entry.as_deref() == Some(entry))
    }

    /// Whether a title profile without an exe name matches on something read from the program
    /// file itself (product, company, version, sha256): only then does a program no profile
    /// names need more than [`crate::facts::without_file`] to resolve.
    pub fn title_needs_file(&self) -> bool {
        self.no_exe
            .iter()
            .filter_map(|&i| self.profiles.get(i as usize))
            .any(|p| {
                let m = &p.matches;
                m.product.is_some()
                    || m.company.is_some()
                    || m.version.is_some()
                    || !m.sha256.is_empty()
            })
    }

    /// Every exe name a title profile lists (the library scan's filter, §3.6).
    pub fn profile_exe_names(&self) -> impl Iterator<Item = &str> {
        self.by_exe.keys().map(String::as_str)
    }

    /// The database built into this binary (parsed once). Empty if it were ever unreadable
    /// (a unit test proves the shipped one parses).
    pub fn bundled() -> &'static Db {
        bundled_arc()
    }

    /// The entry with this id (a match's [`crate::Matched`] id).
    pub fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.id == id)
    }

    pub fn bundled_bytes() -> &'static [u8] {
        BUNDLED
    }

    /// The database answers come from: a verified signed update newer than the built-in one
    /// ([`Db::use_update`]), else the built-in one.
    pub fn current() -> Arc<Db> {
        if let Ok(g) = CURRENT.read()
            && let Some(d) = g.as_ref()
        {
            return Arc::clone(d);
        }
        Arc::clone(bundled_arc())
    }

    /// Answer from `bytes` (a DB update whose signature vmmate-update has verified) from now on,
    /// when it parses and is newer than the built-in DB, read for an app of build `app_build`
    /// ([`Db::parse_update`]). Otherwise nothing changes and the built-in DB keeps answering.
    /// Returns the version in use.
    pub fn use_update(bytes: &[u8], app_build: u64) -> Result<u64, String> {
        let d = Db::parse_update(bytes, app_build)?;
        let built_in = Db::bundled().version;
        if d.version <= built_in {
            return Err(format!(
                "compat database update {} is not newer than the built-in {built_in}",
                d.version
            ));
        }
        let v = d.version;
        if let Ok(mut g) = CURRENT.write() {
            *g = Some(Arc::new(d));
        }
        Ok(v)
    }

    /// Back to the built-in DB (a stored update stopped verifying).
    pub fn use_built_in() {
        if let Ok(mut g) = CURRENT.write() {
            *g = None;
        }
    }
}
