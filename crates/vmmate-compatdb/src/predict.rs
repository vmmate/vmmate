//! A query -> a verdict: our tested result when the title or file is in the database, else a
//! prediction from what the file shows. A prediction is never "Works".

use serde::Serialize;

use crate::db::{Db, Entry, Verdict};
use crate::inspect::{Facts, kernel_anti_cheat};
use crate::norm;

/// Lowest title similarity that counts as a match (typed titles, version-resource names).
const TITLE_MIN: f32 = 0.5;
/// File-name stems are noisier (`npp.8.9.8.1.portable.x64`): a higher bar.
const FILE_MIN: f32 = 0.6;
/// Two entries this close are a tie.
const TIE: f32 = 0.05;
const MAX_CANDIDATES: usize = 5;
/// File names that say nothing about the app: never matched by name alone.
const GENERIC_STEMS: &[&str] = &[
    "setup",
    "install",
    "installer",
    "launcher",
    "game",
    "start",
    "run",
    "main",
    "app",
    "client",
    "update",
    "updater",
    "uninstall",
    "bootstrapper",
    "autorun",
    "play",
];

pub(crate) fn generic(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name);
    GENERIC_STEMS.contains(&stem)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Query<'a> {
    /// What the person typed.
    pub title: Option<&'a str>,
    /// The picked file's name (no folder needed).
    pub file_name: Option<&'a str>,
    /// The file's sha256 (lower-case hex), when it was hashed.
    pub sha256: Option<&'a str>,
    pub facts: Option<&'a Facts>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// Our own test result.
    Tested,
    /// Static inspection of the file only.
    Predicted,
    /// A public list of anti-cheat titles (AreWeAntiCheatYet), not our test.
    AntiCheatList,
    /// Nothing to go on.
    None,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Matched {
    pub id: String,
    pub name: String,
    pub kind: String,
    /// "sha256" (the exact installer we tested), "file_name", "product_name", "title",
    /// "file_stem" (the file's name without its extension, matched as a title) or
    /// "anti_cheat_list" (AreWeAntiCheatYet's list; `id` is `steam:<appid>` when known).
    pub how: &'static str,
    pub score: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Candidate {
    pub id: String,
    pub name: String,
    pub verdict: Verdict,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Answer {
    pub verdict: Verdict,
    /// "Works" etc., as shown ("Blocked by anti-cheat" for a doesnt_work_yet caused by
    /// anti-cheat).
    pub label: &'static str,
    pub source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched: Option<Matched>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tested: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Plain sentences: why, and what to expect.
    pub notes: Vec<String>,
    /// Stable codes for agents: fails, installer_fails, gaps, needs_network, anti_cheat,
    /// driver, cpu, library, d3d12, vulkan, opengl, dotnet, wpf, launcher, installer, not_windows,
    /// several_versions, other_version, other_arch, name_only, similar_titles, steam_refund,
    /// not_tested.
    pub reasons: Vec<String>,
    /// Other close entries (an ambiguous title, or other versions).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<Candidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<Facts>,
}

fn cand(e: &Entry) -> Candidate {
    Candidate {
        id: e.id.clone(),
        name: e.name.clone(),
        verdict: e.verdict,
    }
}

/// Entries by similarity to `q` (best first, at least `min`).
fn ranked<'d>(db: &'d Db, q: &[String], min: f32) -> Vec<(f32, &'d Entry)> {
    if q.is_empty() {
        return vec![];
    }
    let mut v: Vec<(f32, &Entry)> = db
        .entries
        .iter()
        .zip(&db.keys)
        .map(|(e, keys)| {
            let s = keys
                .iter()
                .map(|k| norm::score(q, k))
                .fold(0.0f32, f32::max);
            (s, e)
        })
        .filter(|(s, _)| *s >= min)
        .collect();
    v.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    v
}

enum TitleHit<'d> {
    None,
    One(&'d Entry, f32, Vec<Candidate>),
    /// Tied entries with different verdicts: we will not guess.
    Ambiguous(Vec<Candidate>),
    /// Only entries tested at another version than the query names.
    OtherVersion(Vec<Candidate>),
}

/// Version-like runs in a title ("3.0.2", "26.04"), at most a few.
fn versions(s: &str) -> Vec<&str> {
    s.split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .map(|v| v.trim_matches('.'))
        .filter(|v| v.contains('.') && v.len() <= 32)
        .take(4)
        .collect()
}

/// The name has `v` as a whole version (not "3.0.2" inside "13.0.2").
#[cfg(test)]
fn has_version(name: &str, v: &str) -> bool {
    versions(name)
        .iter()
        .any(|n| *n == v || n.starts_with(&format!("{v}.")))
}

#[cfg(test)]
pub(crate) fn has_version_for_test(name: &str, v: &str) -> bool {
    has_version(name, v)
}

/// A dotted version as numbers: "26.04" -> [26, 4]; at most 6 parts, None without two.
fn parse_version(v: &str) -> Option<Vec<u64>> {
    let parts: Vec<u64> = v
        .split('.')
        .take(6)
        .map_while(|p| p.parse::<u64>().ok())
        .collect();
    (parts.len() >= 2).then_some(parts)
}

/// How a version the query shows relates to the version an entry was tested at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rel {
    /// The query names a different major or minor version ("Firefox 3.6" vs 157.0.1).
    Other,
    /// Nothing to compare (no version on one side).
    NoInfo,
    /// Same major.minor, a different build after it.
    Patch,
    /// Equal as far as both go ("8.9" and 8.9.8.1).
    Same,
}

fn relation(q: &[u64], e: &[u64]) -> Rel {
    let n = q.len().min(e.len());
    if q[..n] == e[..n] {
        Rel::Same
    } else if q[..2] == e[..2] {
        Rel::Patch
    } else {
        Rel::Other
    }
}

/// The version an entry was tested at: the first dotted version in its name.
fn entry_version(e: &Entry) -> Option<Vec<u64>> {
    versions(&e.name).into_iter().find_map(parse_version)
}

/// What a query says about versions, and the best relation of any of them to `e`.
struct QueryVersions {
    /// From the typed title or the file name.
    text: Vec<Vec<u64>>,
    /// The file's own ProductVersion, with the product it names.
    file: Option<(Vec<u64>, Vec<String>)>,
}

impl QueryVersions {
    fn new(raw: &str, facts: Option<&Facts>) -> Self {
        let file = facts.and_then(|f| {
            let v = parse_version(versions(f.product_version.as_deref()?).first()?)?;
            let mut product = Vec::new();
            for s in [&f.product_name, &f.file_description].into_iter().flatten() {
                product.extend(norm::tokens(s));
            }
            Some((v, product))
        });
        QueryVersions {
            text: versions(raw)
                .into_iter()
                .filter_map(parse_version)
                .collect(),
            file,
        }
    }

    /// The versions the query shows that can be compared with `e`'s. The file's own version
    /// counts only when the file names this product (its first word): a game exported with
    /// Godot carries the game's version, not Godot's.
    fn for_entry(&self, e: &Entry) -> Vec<&[u64]> {
        let mut qs: Vec<&[u64]> = self.text.iter().map(Vec::as_slice).collect();
        if let Some((v, product)) = &self.file
            && let Some(brand) = norm::tokens(&e.name).into_iter().next()
            && product.contains(&brand)
        {
            qs.push(v);
        }
        qs
    }

    fn rel(&self, e: &Entry) -> Rel {
        let Some(ev) = entry_version(e) else {
            return Rel::NoInfo;
        };
        self.for_entry(e)
            .into_iter()
            .map(|q| relation(q, &ev))
            .max()
            .unwrap_or(Rel::NoInfo)
    }

    /// A version the query shows that is not the tested one, as text.
    fn shown(&self, e: &Entry) -> Option<String> {
        let ev = entry_version(e)?;
        self.for_entry(e)
            .into_iter()
            .find(|q| relation(q, &ev) != Rel::Same)
            .map(|q| q.iter().map(u64::to_string).collect::<Vec<_>>().join("."))
    }
}

/// The picked file is a program built for another CPU than the one we tested (an installer's
/// stub says nothing about the app's).
fn other_arch(e: &Entry, f: Option<&Facts>) -> Option<String> {
    let f = f?;
    if f.installer.is_some() || f.dll || f.format != "pe" {
        return None;
    }
    let m = f.machine.as_deref()?;
    let want = e.arch.as_deref()?;
    fn family(a: &str) -> &str {
        match a {
            "arm64" | "arm64ec" | "arm64x" => "arm64",
            "amd64" | "x86_64" => "x64",
            "i386" | "i686" => "x86",
            a => a,
        }
    }
    (family(m) != family(&want.to_ascii_lowercase())).then(|| m.to_string())
}

fn by_title<'d>(db: &'d Db, q: &[String], min: f32, qv: &QueryVersions) -> TitleHit<'d> {
    let mut r = ranked(db, q, min);
    // entries tested at another version than the query names are not answers, only candidates
    let other: Vec<Candidate> = r
        .iter()
        .filter(|(_, e)| qv.rel(e) == Rel::Other)
        .take(MAX_CANDIDATES)
        .map(|(_, e)| cand(e))
        .collect();
    r.retain(|(_, e)| qv.rel(e) != Rel::Other);
    if r.is_empty() && !other.is_empty() {
        return TitleHit::OtherVersion(other);
    }
    // a version in the query picks among equally named entries ("Audacity 3.0.2")
    if let Some(&(best, _)) = r.first() {
        let pick: Vec<usize> = r
            .iter()
            .enumerate()
            .filter(|(_, (s, e))| best - s <= TIE && qv.rel(e) == Rel::Same)
            .map(|(i, _)| i)
            .collect();
        if let [i] = pick.as_slice() {
            let hit = r.remove(*i);
            r.insert(0, (best + 1.0, hit.1));
        }
    }
    let Some(&(best, top)) = r.first() else {
        return TitleHit::None;
    };
    let tied: Vec<&Entry> = r
        .iter()
        .filter(|(s, _)| best - s <= TIE)
        .map(|(_, e)| *e)
        .collect();
    let others: Vec<Candidate> = r
        .iter()
        .skip(1)
        .take(MAX_CANDIDATES)
        .map(|(_, e)| cand(e))
        .collect();
    if tied.iter().all(|e| e.verdict == top.verdict) {
        TitleHit::One(top, best, others)
    } else {
        TitleHit::Ambiguous(tied.iter().take(MAX_CANDIDATES).map(|e| cand(e)).collect())
    }
}

fn tested(e: &Entry, how: &'static str, score: f32, others: Vec<Candidate>) -> Answer {
    let mut reasons = e.reasons.clone();
    if !others.is_empty() && others.iter().any(|c| c.name != e.name) && how != "sha256" {
        // other versions or close titles exist; say so without changing the verdict
        reasons.push("similar_titles".into());
    }
    Answer {
        verdict: e.verdict,
        label: e.verdict.label(),
        source: Source::Tested,
        matched: Some(Matched {
            id: e.id.clone(),
            name: e.name.clone(),
            kind: e.kind.clone(),
            how,
            score,
        }),
        tested: e.tested.clone(),
        engine: e.engine.clone(),
        notes: e.notes.clone(),
        reasons,
        candidates: if how == "sha256" { vec![] } else { others },
        file: None,
    }
}

fn add(a: &mut Answer, reason: &str, note: String) {
    if !a.reasons.iter().any(|r| r == reason) {
        a.reasons.push(reason.into());
    }
    if !a.notes.contains(&note) {
        a.notes.push(note);
    }
}

/// What the file shows, as notes (and a verdict where it decides: anti-cheat, a driver, a CPU
/// vmmate does not run). `predicted`: no tested result gave the verdict. `block`: what the file
/// shows may override the verdict (always, except for the exact installer we tested: a renamed
/// or rebuilt file is not the one we ran).
fn file_notes(db: &Db, a: &mut Answer, f: &Facts, predicted: bool, block: bool) {
    let mut blocked = false;
    if f.format == "other" {
        add(
            a,
            "not_windows",
            "this is not a Windows program or installer VMMate can check".into(),
        );
    }
    if let Some(m) = &f.machine
        && !matches!(m.as_str(), "x86" | "x64" | "arm64" | "arm64ec" | "arm64x")
    {
        add(
            a,
            "cpu",
            format!("it is built for a processor VMMate does not run ({m})"),
        );
        blocked = true;
    }
    if f.subsystem == Some("native") {
        add(
            a,
            "driver",
            "it is a Windows driver; VMMate does not load drivers".into(),
        );
        blocked = true;
    }
    for ac in &f.anti_cheat {
        let why = if kernel_anti_cheat(ac) {
            format!("it uses {ac} anti-cheat, which needs a Windows kernel driver")
        } else {
            format!(
                "it uses {ac} anti-cheat, whose maker supports it only on Windows (and on Linux when a game opts in); protected online modes will not start"
            )
        };
        add(a, "anti_cheat", why);
        blocked = true;
    }
    if f.dll && f.subsystem != Some("native") {
        add(
            a,
            "library",
            "this is a library (DLL), not a program: check the program that uses it".into(),
        );
    }
    for g in &f.graphics {
        let note = match *g {
            "d3d12" => {
                "it uses Direct3D 12 (VMMate runs it on Metal; some features, such as tessellation, are not done yet)"
            }
            "vulkan" => "it uses Vulkan",
            "opengl" => "it uses OpenGL",
            "d3d11" => "it uses Direct3D 11",
            "d3d10" => "it uses Direct3D 10",
            "d3d9" => "it uses Direct3D 9",
            "d3d8" | "ddraw" => "it uses an old Direct3D/DirectDraw version",
            _ => continue,
        };
        add(a, g, note.into());
    }
    if f.dotnet {
        add(a, "dotnet", "it is a .NET program".into());
    }
    if f.wpf {
        add(a, "wpf", "its window is WPF".into());
    }
    for l in &f.launchers {
        let name = match *l {
            "steam" => "Steam",
            "epic" => "Epic Online Services",
            "ubisoft" => "Ubisoft Connect",
            "rockstar" => "the Rockstar launcher",
            _ => continue,
        };
        add(
            a,
            "launcher",
            format!("it needs {name} (the launcher has to run and sign in)"),
        );
    }
    if let Some(k) = f.installer {
        let what = match k {
            "nsis" => "an NSIS installer",
            "inno" => "an Inno Setup installer",
            "installshield" => "an InstallShield installer",
            "wix-burn" => "a WiX bundle installer",
            "7z-sfx" => "a 7-Zip self-extracting archive",
            "msi" => "a Windows Installer package (.msi)",
            "zip" => "a zip archive",
            _ => "an installer",
        };
        let stats = db.installer_kinds.get(k).map(|s| {
            format!(
                "; {} of {} such installers we tested installed",
                s.installed, s.tested
            )
        });
        add(
            a,
            "installer",
            format!("it is {what}{}", stats.unwrap_or_default()),
        );
        if predicted {
            add(
                a,
                "not_tested",
                "the app inside is checked once it is installed".into(),
            );
        }
    }
    if block && blocked {
        a.verdict = Verdict::DoesntWorkYet;
        a.label = a.verdict.label();
    }
}

fn base(source: Source) -> Answer {
    Answer {
        verdict: Verdict::Unknown,
        label: Verdict::Unknown.label(),
        source,
        matched: None,
        tested: None,
        engine: None,
        notes: vec![],
        reasons: vec![],
        candidates: vec![],
        file: None,
    }
}

fn ambiguous(c: Vec<Candidate>) -> Answer {
    let mut a = base(Source::None);
    add(
        &mut a,
        "several_versions",
        "several tested apps or versions match, with different results: pick one".into(),
    );
    a.candidates = c;
    a
}

/// Lower a "Works" to "Works with notes", saying why.
fn cap(a: &mut Answer, reason: &str, note: String) {
    if a.verdict == Verdict::Works {
        a.verdict = Verdict::WorksWithNotes;
        a.label = a.verdict.label();
    }
    add(a, reason, note);
}

/// Only other versions of the app were tested: no verdict, those versions as candidates.
fn other_version(c: Vec<Candidate>, shown: Option<String>) -> Answer {
    let mut a = base(Source::None);
    let names: Vec<&str> = c.iter().map(|c| c.name.as_str()).collect();
    let this = shown.map(|v| format!(" (this is {v})")).unwrap_or_default();
    add(
        &mut a,
        "other_version",
        format!("VMMate tested other versions{this}: {}", names.join(", ")),
    );
    a.candidates = c;
    a
}

/// A tested entry the query matched (not by sha256): check what the query says about its
/// version and CPU. `by_name`: matched by the file's name only, which earns "Works" only when
/// the file's version agrees with the tested one.
fn checked(
    e: &Entry,
    how: &'static str,
    score: f32,
    others: Vec<Candidate>,
    qv: &QueryVersions,
    facts: Option<&Facts>,
    by_name: bool,
) -> Answer {
    let rel = qv.rel(e);
    if rel == Rel::Other {
        return other_version(vec![cand(e)], qv.shown(e));
    }
    let mut a = tested(e, how, score, others);
    if rel == Rel::Patch {
        let v = qv.shown(e).unwrap_or_default();
        cap(
            &mut a,
            "other_version",
            format!("VMMate tested {}; this is version {v}", e.name),
        );
    }
    if let Some(m) = other_arch(e, facts) {
        cap(
            &mut a,
            "other_arch",
            format!(
                "VMMate tested the {} build; this file is built for {m}",
                e.arch.as_deref().unwrap_or("other")
            ),
        );
    } else if by_name && rel != Rel::Same {
        cap(
            &mut a,
            "name_only",
            format!(
                "matched to {} by its file name only; its version could not be confirmed",
                e.name
            ),
        );
    }
    a
}

/// Answer a query.
pub fn verdict(db: &Db, q: &Query) -> Answer {
    let facts = q.facts;
    let mut by_hash = false;
    let mut a = (|| {
        if let Some(h) = q.sha256 {
            let h = h.to_ascii_lowercase();
            if let Some(e) = db.entries.iter().find(|e| e.sha256.contains(&h)) {
                by_hash = true;
                return Some(tested(e, "sha256", 1.0, vec![]));
            }
        }
        if let Some(n) = q.file_name {
            let base = n.rsplit(['/', '\\']).next().unwrap_or(n).to_lowercase();
            let hits: Vec<&Entry> = if generic(&base) {
                vec![]
            } else {
                db.entries
                    .iter()
                    .filter(|e| e.files.contains(&base) || e.exe.contains(&base))
                    .collect()
            };
            if let [e] = hits.as_slice() {
                let qv = QueryVersions::new(&base, facts);
                return Some(checked(e, "file_name", 1.0, vec![], &qv, facts, true));
            }
        }
        // (text the versions are read from, tokens, how, threshold, matched by file name)
        let mut tries: Vec<(String, Vec<String>, &'static str, f32, bool)> = vec![];
        if let Some(f) = facts {
            let ver = f.product_version.clone().unwrap_or_default();
            for s in [&f.product_name, &f.file_description].into_iter().flatten() {
                tries.push((
                    format!("{s} {ver}"),
                    norm::tokens(s),
                    "product_name",
                    TITLE_MIN,
                    false,
                ));
            }
        }
        if let Some(t) = q.title {
            tries.push((t.to_string(), norm::tokens(t), "title", TITLE_MIN, false));
        }
        if let Some(n) = q.file_name {
            let base = n.rsplit(['/', '\\']).next().unwrap_or(n);
            tries.push((
                base.to_string(),
                norm::file_tokens(base),
                "file_stem",
                FILE_MIN,
                true,
            ));
        }
        for (raw, toks, how, min, by_name) in tries {
            let qv = QueryVersions::new(&raw, facts);
            match by_title(db, &toks, min, &qv) {
                TitleHit::One(e, s, others) => {
                    return Some(checked(e, how, s.min(1.0), others, &qv, facts, by_name));
                }
                TitleHit::Ambiguous(c) => return Some(ambiguous(c)),
                TitleHit::OtherVersion(c) => {
                    let shown = c
                        .first()
                        .and_then(|c| db.entries.iter().find(|e| e.id == c.id))
                        .and_then(|e| qv.shown(e));
                    return Some(other_version(c, shown));
                }
                TitleHit::None => {}
            }
        }
        None
    })()
    .unwrap_or_else(|| {
        let mut a = base(if facts.is_some() {
            Source::Predicted
        } else {
            Source::None
        });
        add(
            &mut a,
            "not_tested",
            "VMMate has not tested this yet".into(),
        );
        a
    });
    if a.matched.is_none() {
        anti_cheat_list(db, &mut a, q);
    }
    if let Some(f) = facts {
        if a.source == Source::None {
            a.source = Source::Predicted;
        }
        let predicted = !matches!(a.source, Source::Tested | Source::AntiCheatList);
        file_notes(db, &mut a, f, predicted, !by_hash);
        if let Some(exe) = q
            .file_name
            .map(|n| n.rsplit(['/', '\\']).next().unwrap_or(n).to_lowercase())
        {
            for o in db.overrides.iter().filter(|o| o.exe == exe) {
                if !a.notes.contains(&o.note) {
                    a.notes.push(o.note.clone());
                }
            }
        }
        a.file = Some(f.clone());
    }
    finish(&mut a, facts);
    a
}

/// Anti-cheat list names that are ordinary words or other programs' names too (`atlas.exe`,
/// `heat.exe`, `squad.exe`): never matched from a file, only from a typed title search.
const COMMON_AC_NAMES: &[&str] = &[
    "argo",
    "ashfall",
    "atlas",
    "blockade",
    "boundary",
    "bots",
    "caliber",
    "concord",
    "deceit",
    "decimated",
    "dominance",
    "forefront",
    "gigantic",
    "heat",
    "insurgency",
    "lifeless",
    "lightning",
    "lineage",
    "loadout",
    "marathon",
    "polygon",
    "predecessor",
    "rend",
    "rust",
    "scavengers",
    "squad",
    "synced",
    "trickster",
    "undawn",
    "travia",
    "midair",
    "crowz",
];

/// A name too short or too common to say which program a file is: under 5 letters, or one of
/// [`COMMON_AC_NAMES`].
fn weak_ac_name(k: &[String]) -> bool {
    let len: usize = k.iter().map(|t| t.chars().count()).sum();
    len < 5 || (k.len() == 1 && COMMON_AC_NAMES.contains(&k[0].as_str()))
}

/// A title on the anti-cheat list (exact name, version and remarks aside): "Blocked by
/// anti-cheat", from the list, with its anti-cheat named. Only when no tested entry matched.
/// A typed title alone (a search, which pauses nothing) matches any listed name. With a file,
/// names must identify it: the version resource's product name first; the file's bare stem only
/// when the file carries no product name or description, and then only a multi-word stem or a
/// single word of 6+ letters; weak names ([`weak_ac_name`]) never match from a file.
fn anti_cheat_list(db: &Db, a: &mut Answer, q: &Query) {
    let with_file = q.file_name.is_some() || q.facts.is_some();
    // (name, must be a strong name)
    let mut names: Vec<(String, bool)> = vec![];
    if let Some(t) = q.title {
        names.push((t.to_string(), with_file));
    }
    if let Some(f) = q.facts {
        names.extend(f.product_name.iter().map(|p| (p.clone(), true)));
    }
    let identified = q
        .facts
        .is_some_and(|f| f.product_name.is_some() || f.file_description.is_some());
    if let (Some(n), false) = (q.file_name, identified) {
        let base = n.rsplit(['/', '\\']).next().unwrap_or(n);
        let stem = base.rsplit_once('.').map_or(base, |(s, _)| s);
        let k = norm::exact_key(stem);
        let strong_stem = k.len() > 1 || k.first().is_some_and(|t| t.chars().count() >= 6);
        if strong_stem && !generic(&stem.to_lowercase()) {
            names.push((stem.to_string(), true));
        }
    }
    for (n, strong) in names {
        let k = norm::exact_key(&n);
        if k.is_empty() || (strong && weak_ac_name(&k)) {
            continue;
        }
        let Some(i) = db.ac_keys.iter().position(|x| *x == k) else {
            continue;
        };
        let t = &db.anti_cheat_titles[i];
        a.verdict = Verdict::DoesntWorkYet;
        a.label = ANTI_CHEAT_LABEL;
        a.source = Source::AntiCheatList;
        a.matched = Some(Matched {
            id: t
                .steam
                .as_ref()
                .map_or_else(|| format!("ac:{}", t.name), |s| format!("steam:{s}")),
            name: t.name.clone(),
            kind: "game".into(),
            how: "anti_cheat_list",
            score: 1.0,
        });
        a.reasons.retain(|r| r != "not_tested");
        a.notes.retain(|n| n != "VMMate has not tested this yet");
        let ac = t.anti_cheat.join(", ");
        let why = match t.status.as_str() {
            "linux_only" => format!(
                "it uses {ac} anti-cheat, which its publisher enabled only for Windows and for Linux through Steam's Proton; that Linux module cannot run on a Mac"
            ),
            "denied" => {
                format!("it uses {ac} anti-cheat, and its publisher allows it only on Windows")
            }
            _ => format!("it uses {ac} anti-cheat, which does not run outside Windows"),
        };
        add(a, "anti_cheat", why);
        add(
            a,
            "anti_cheat_list",
            "from AreWeAntiCheatYet's public list, not a VMMate test; VMMate never works around anti-cheat".into(),
        );
        if t.steam.is_some() && !a.reasons.iter().any(|r| r == "steam") {
            a.reasons.push("steam".into());
        }
        return;
    }
}

/// What anti-cheat and Steam add to an answer: "Blocked by anti-cheat" as its own label (the
/// verdict stays doesnt_work_yet), and for a Steam game that does not work yet or is untested,
/// Steam's refund window.
fn finish(a: &mut Answer, facts: Option<&Facts>) {
    if a.verdict == Verdict::DoesntWorkYet && a.reasons.iter().any(|r| r == "anti_cheat") {
        a.label = ANTI_CHEAT_LABEL;
    }
    let steam = facts.is_some_and(|f| f.launchers.contains(&"steam"))
        || a.reasons.iter().any(|r| r == "steam");
    if steam && (a.verdict == Verdict::DoesntWorkYet || a.source != Source::Tested) {
        add(
            a,
            "steam_refund",
            "bought on Steam? Steam refunds a game within 14 days of purchase when it was played for less than 2 hours".into(),
        );
    }
}

/// The label of a "Problem found" caused by anti-cheat.
pub const ANTI_CHEAT_LABEL: &str = "Blocked by anti-cheat";
