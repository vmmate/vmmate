//! The resolver (docs/designs/no-bottles.md §3.1 item 3): a pure function from the DB, a
//! program's facts, the engine build and the layers above the DB to the settings a launch uses,
//! each with where it came from.
//!
//! Layers, lowest first: (1) the controller's global defaults (whatever is left unset here),
//! (2) the engine-family profile, (3) the title profile (after the profile it inherits),
//! then the caller's layers in order: (4) local learned records, (5) the person's override,
//! (6) explicit call arguments.

use serde::{Deserialize, Serialize};

use crate::Db;
use crate::facts::{DirProbe, ExeFacts};
use crate::profile::{
    D3d12Choice, D3dA8, DllRule, PerfMode, PresentFilter, Profile, Range, Renderer, Switch,
    UPSCALE_SCALES, Upscale, parse_version,
};

/// A partial set of choices: one layer. `None`/empty = this layer says nothing. Also the
/// shape of the person's override in the controller's local record (deserialized strictly).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d11: Option<Renderer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d12: Option<D3d12Choice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d9: Option<Renderer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d8: Option<Renderer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ddraw: Option<Renderer>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d_ec: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upscale: Option<Upscale>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upscale_scale: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perfmode: Option<PerfMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub present_filter: Option<PresentFilter>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d_a8: Option<D3dA8>,
    /// Replaces a lower layer's args.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    /// Per DLL name: a higher layer's rule replaces a lower one's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dll: Vec<DllRule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mod_loaders: Option<bool>,
    /// Added to the lower layers' (a set).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<String>,
    /// Per switch kind: a higher layer's replaces a lower one's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<Switch>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launcher: Option<bool>,
}

fn auto_none<T: PartialEq + Default>(v: T) -> Option<T> {
    (v != T::default()).then_some(v)
}

impl Settings {
    /// The same bounds a DB profile's values get (local records and a person's override are
    /// deserialized strictly but did not pass [`crate::profile`]'s checks).
    pub fn check(&self) -> Result<(), String> {
        use crate::profile::{
            MAX_ARGS, MAX_DLLS, MAX_RUNTIMES, MAX_SWITCHES, arg_token_ok, dll_rule_allowed,
        };
        if self.dll.len() > MAX_DLLS
            || self.runtimes.len() > MAX_RUNTIMES
            || self.switches.len() > MAX_SWITCHES
        {
            return Err("too many values".into());
        }
        if self
            .runtimes
            .iter()
            .any(|r| !crate::profile::slug_ok(r) || r.contains(':'))
        {
            return Err("runtimes are catalogue ids".into());
        }
        if let Some(s) = self.upscale_scale
            && !UPSCALE_SCALES.contains(&s)
        {
            return Err("upscale_scale is a percentage of 50-99".into());
        }
        if let Some(d) = self.dll.iter().find(|d| !dll_rule_allowed(&d.name, d.mode)) {
            return Err(format!("dll {:?} is not one a profile may choose", d.name));
        }
        if let Some(a) = &self.args
            && (a.len() > MAX_ARGS || !a.iter().all(|t| arg_token_ok(t)))
        {
            return Err("args are at most 16 printable tokens of 128 bytes".into());
        }
        Ok(())
    }

    /// A profile's own choices, and the switch texts this build does not know.
    pub fn of(p: &Profile) -> (Settings, Vec<String>) {
        let g = p.graphics.clone().unwrap_or_default();
        let mut unknown = vec![];
        let switches = p
            .switches
            .iter()
            .filter_map(|s| {
                let sw = Switch::parse(s);
                if sw.is_none() {
                    unknown.push(format!("{}: switch {s:?}", p.id));
                }
                sw
            })
            .collect();
        (
            Settings {
                d3d11: auto_none(g.d3d11),
                d3d12: auto_none(g.d3d12),
                d3d9: auto_none(g.d3d9),
                d3d8: auto_none(g.d3d8),
                ddraw: auto_none(g.ddraw),
                d3d_ec: g.d3d_ec,
                upscale: g.upscale,
                upscale_scale: g.upscale_scale,
                perfmode: g.perfmode,
                present_filter: g.present_filter,
                d3d_a8: g.d3d_a8,
                args: p
                    .args
                    .as_ref()
                    .map(|a| a.append.clone())
                    .filter(|a| !a.is_empty()),
                dll: p.dll.clone(),
                mod_loaders: p.mod_loaders,
                runtimes: p.runtimes.clone(),
                switches,
                launcher: p.launcher,
            },
            unknown,
        )
    }
}

/// One resolved value and the layer it came from ("default", "engine:unity",
/// "title:hogwarts-legacy", "local", "override", "call").
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Field<T> {
    pub value: T,
    pub from: String,
}

/// What a launch uses, per field with provenance. Unset fields: the controller's defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Resolved {
    /// The title profile that applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Which match key decided it: "sha256", "store", "version_info", "dir_has", "exe".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<&'static str>,
    /// Title profiles that tied at the top: none of them applied (no guessing).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ambiguous: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_family: Option<&'static str>,
    /// The engine-family profile that applied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_profile: Option<String>,
    /// Profiles that matched but are scoped to other engine builds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub out_of_scope: Vec<String>,
    /// Switches this build does not know (ignored).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d11: Option<Field<Renderer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d12: Option<Field<D3d12Choice>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d9: Option<Field<Renderer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d8: Option<Field<Renderer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ddraw: Option<Field<Renderer>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d_ec: Option<Field<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upscale: Option<Field<Upscale>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upscale_scale: Option<Field<u8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perfmode: Option<Field<PerfMode>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub present_filter: Option<Field<PresentFilter>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub d3d_a8: Option<Field<D3dA8>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Field<Vec<String>>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dll: Vec<Field<DllRule>>,
    /// Mod-loader detection (proxy DLLs next to the exe load native first): off unless a layer
    /// turns it on (a program that ships its own old dbghelp/winhttp/dsound keeps Wine's).
    pub mod_loaders: Field<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runtimes: Vec<Field<String>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub switches: Vec<Field<Switch>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launcher: Option<Field<bool>>,
}

impl Default for Field<bool> {
    fn default() -> Self {
        Field {
            value: false,
            from: "default".into(),
        }
    }
}

impl Resolved {
    /// Lay `s` (from `from`) over what is resolved so far.
    pub fn apply(&mut self, from: &str, s: &Settings) {
        fn set<T: Clone>(slot: &mut Option<Field<T>>, v: &Option<T>, from: &str) {
            if let Some(v) = v {
                *slot = Some(Field {
                    value: v.clone(),
                    from: from.to_string(),
                });
            }
        }
        set(&mut self.d3d11, &s.d3d11, from);
        set(&mut self.d3d12, &s.d3d12, from);
        set(&mut self.d3d9, &s.d3d9, from);
        set(&mut self.d3d8, &s.d3d8, from);
        set(&mut self.ddraw, &s.ddraw, from);
        set(&mut self.d3d_ec, &s.d3d_ec, from);
        set(&mut self.upscale, &s.upscale, from);
        set(&mut self.upscale_scale, &s.upscale_scale, from);
        set(&mut self.perfmode, &s.perfmode, from);
        set(&mut self.present_filter, &s.present_filter, from);
        set(&mut self.d3d_a8, &s.d3d_a8, from);
        set(&mut self.args, &s.args, from);
        set(&mut self.launcher, &s.launcher, from);
        if let Some(m) = s.mod_loaders {
            self.mod_loaders = Field {
                value: m,
                from: from.to_string(),
            };
        }
        for d in &s.dll {
            self.dll.retain(|f| f.value.name != d.name);
            self.dll.push(Field {
                value: d.clone(),
                from: from.to_string(),
            });
        }
        for r in &s.runtimes {
            if !self.runtimes.iter().any(|f| &f.value == r) {
                self.runtimes.push(Field {
                    value: r.clone(),
                    from: from.to_string(),
                });
            }
        }
        for sw in &s.switches {
            self.switches.retain(|f| f.value.kind() != sw.kind());
            self.switches.push(Field {
                value: sw.clone(),
                from: from.to_string(),
            });
        }
    }

    /// Whether anything is set (an empty DB and no layers give `false`: today's defaults).
    pub fn sets_anything(&self) -> bool {
        self.d3d11.is_some()
            || self.d3d12.is_some()
            || self.d3d9.is_some()
            || self.d3d8.is_some()
            || self.ddraw.is_some()
            || self.d3d_ec.is_some()
            || self.upscale.is_some()
            || self.upscale_scale.is_some()
            || self.perfmode.is_some()
            || self.present_filter.is_some()
            || self.d3d_a8.is_some()
            || self.args.is_some()
            || !self.dll.is_empty()
            || self.mod_loaders.value
            || !self.runtimes.is_empty()
            || !self.switches.is_empty()
            || self.launcher.is_some()
    }
}

/// Text compared without case and with runs of spaces as one.
fn norm_text(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn in_scope(p: &Profile, build: u64) -> bool {
    match &p.engines {
        None => true,
        Some(r) => Range::parse(r).is_some_and(|r| r.has_build(build)),
    }
}

/// (tier, key count) when every key `p` names holds for `f`; tier: 5 sha256, 4 store id,
/// 3 version info, 2 dir_has, 1 exe.
fn score(p: &Profile, f: &ExeFacts, probe: &dyn DirProbe) -> Option<(u8, u8, &'static str)> {
    let m = &p.matches;
    let mut keys = 0u8;
    let mut tier = (0u8, "exe");
    let mut bump = |t: u8, name: &'static str| {
        keys += 1;
        if t > tier.0 {
            tier = (t, name);
        }
    };
    if !m.exe.is_empty() {
        if !m.exe.contains(&f.exe) {
            return None;
        }
        bump(1, "exe");
    }
    if !m.sha256.is_empty() {
        if !f.sha256.as_ref().is_some_and(|h| m.sha256.contains(h)) {
            return None;
        }
        bump(5, "sha256");
    }
    for (want, have) in [(&m.steam_appid, f.steam_appid), (&m.gog_id, f.gog_id)] {
        if !want.is_empty() {
            if !have.is_some_and(|h| want.contains(&h)) {
                return None;
            }
            bump(4, "store");
        }
    }
    if !m.epic.is_empty() {
        if !f.epic.as_ref().is_some_and(|e| m.epic.contains(e)) {
            return None;
        }
        bump(4, "store");
    }
    for (want, have) in [(&m.product, &f.product), (&m.company, &f.company)] {
        if let Some(w) = want {
            if !have
                .as_deref()
                .is_some_and(|h| norm_text(h) == norm_text(w))
            {
                return None;
            }
            bump(3, "version_info");
        }
    }
    if let Some(v) = &m.version {
        let ok = Range::parse(v).is_some_and(|r| {
            f.file_version
                .as_deref()
                .and_then(parse_version)
                .is_some_and(|fv| r.contains(&fv))
        });
        if !ok {
            return None;
        }
        bump(3, "version_info");
    }
    if !m.dir_has.is_empty() {
        if !m.dir_has.iter().all(|d| probe.has(d)) {
            return None;
        }
        bump(2, "dir_has");
    }
    (keys > 0).then_some((tier.0, keys, tier.1))
}

/// Resolve the settings for the program `f` on engine build `engine_build`. `upper`: the layers
/// above the DB, lowest first, as (source, settings): local learned records, the person's
/// override, the call's own arguments.
pub fn resolve(
    db: &Db,
    f: &ExeFacts,
    probe: &dyn DirProbe,
    engine_build: u64,
    upper: &[(&str, &Settings)],
) -> Resolved {
    let mut r = Resolved {
        engine_family: f.engine_family,
        ..Resolved::default()
    };
    // (2) the engine family
    if let Some(fam) = f.engine_family
        && let Some(p) = db.profile(&format!("engine:{fam}"))
    {
        if in_scope(p, engine_build) {
            let (s, unknown) = Settings::of(p);
            r.apply(&p.id, &s);
            r.ignored.extend(unknown);
            r.engine_profile = Some(p.id.clone());
        } else {
            r.out_of_scope.push(p.id.clone());
        }
    }
    // (3) the title: the best-scoring profile whose keys all hold
    let mut best: Option<(u8, u8)> = None;
    let mut top: Vec<(&Profile, &'static str)> = vec![];
    for p in db.title_candidates(&f.exe) {
        let Some((tier, keys, by)) = score(p, f, probe) else {
            continue;
        };
        if !in_scope(p, engine_build) {
            r.out_of_scope.push(p.id.clone());
            continue;
        }
        match best {
            Some(b) if (tier, keys) < b => {}
            Some(b) if (tier, keys) == b => top.push((p, by)),
            _ => {
                best = Some((tier, keys));
                top = vec![(p, by)];
            }
        }
    }
    if top.len() > 1 {
        let mut ids: Vec<String> = top.iter().map(|(p, _)| p.id.clone()).collect();
        ids.sort();
        r.ambiguous = ids;
    } else if let Some((p, by)) = top.first() {
        if let Some(parent) = p.inherits.as_deref().and_then(|i| db.profile(i))
            && r.engine_profile.as_deref() != Some(parent.id.as_str())
            && in_scope(parent, engine_build)
        {
            let (s, unknown) = Settings::of(parent);
            r.apply(&parent.id, &s);
            r.ignored.extend(unknown);
        }
        let (s, unknown) = Settings::of(p);
        r.apply(&p.id, &s);
        r.ignored.extend(unknown);
        r.title = Some(p.id.clone());
        r.matched_by = Some(by);
    }
    // (4)-(6)
    for (from, s) in upper {
        r.apply(from, s);
    }
    r
}
