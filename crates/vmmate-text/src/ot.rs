// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-text/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/gdi32/uniscribe/opentype.c
//   Copyright 2012 CodeWeavers, Aric Stewart
// - dlls/gdi32/uniscribe/usp10_internal.h
//   Copyright 2010 CodeWeavers, Aric Stewart
//! OpenType GSUB/GPOS/GDEF/cmap as Wine's opentype.c applies them, parsed once per font face.
//!
//! An [`OtFace`] holds a face's raw tables and compiles what Wine re-reads on every call:
//! coverage and class tables become binary-searchable arrays, pair kerning becomes sorted
//! per-glyph maps, lookups are compiled on first use, and the script/language/feature lists
//! Wine keeps in its ScriptCache are built once (lazily per script and language) and shared by
//! every thread through the face's `Arc`. Behaviour (selection order, Wine's quirks) is Wine's;
//! malformed or truncated tables never read outside the table.

mod gpos;
mod gsub;
mod layout;
mod table;

use std::collections::HashMap;
use std::sync::OnceLock;

pub(crate) use gpos::{GposMetrics, GposRun};
pub use gsub::{GSUB_E_NOFEATURE, GSUB_E_NOGLYPH};
#[cfg(test)]
pub(crate) use layout::ops_scope_with;
pub(crate) use layout::{SCANS_PER_OP, ops_spent, take_ops};
/// A fresh table's compile allowance in bytes (benches).
#[cfg(test)]
pub(crate) fn budget_total(table_len: usize) -> i64 {
    layout::Budget::new(table_len).left()
}
use layout::{Budget, ClassDef, Rd};
pub use layout::{
    EXHAUSTED_BUFFER, EXHAUSTED_COMPILE, EXHAUSTED_OPS, EXHAUSTED_STEPS, EXHAUSTED_UNSHAPED,
    OpsScope, exhausted_names, grown_ops, note_exhausted, ops_budget, ops_remaining, ops_scope,
    peek_exhausted, set_exhausted, take_exhausted,
};
#[cfg(test)]
pub(crate) use layout::{NO_SHARE, ops_left};

use crate::types::{
    E_INVALIDARG, E_OUTOFMEMORY, HRESULT, S_OK, SCRIPT_GLYPHPROP, USP_E_SCRIPT_NOT_IN_FONT,
};

/// `FEATURE_ALL_TABLES`
pub const FEATURE_ALL_TABLES: u8 = 0;
/// `FEATURE_GSUB_TABLE`
pub const FEATURE_GSUB_TABLE: u8 = 1;
/// `FEATURE_GPOS_TABLE`
pub const FEATURE_GPOS_TABLE: u8 = 2;

const TAG_DFLT: u32 = crate::types::ms_tag(b"dflt");

/// A feature of a language system (`LoadedFeature`): its lookups are read from the table on use.
#[derive(Debug)]
pub struct LoadedFeature {
    pub tag: u32,
    /// [`FEATURE_GSUB_TABLE`] or [`FEATURE_GPOS_TABLE`].
    pub table_type: u8,
    /// Absolute offset of the Feature table in its GSUB/GPOS.
    feature: i64,
    pub lookup_count: u16,
}

#[derive(Debug, Default)]
struct LoadedLanguage {
    tag: u32,
    /// LangSys offsets in GSUB / GPOS.
    table: [Option<i64>; 2],
    features: OnceLock<Features>,
}

/// A language's features in Wine's order, and per tag the first of them for each table type
/// (index 0: any table, 1: GSUB, 2: GPOS): Wine's linear `find` per query cost O(features) and
/// a hostile font declares 65535 (75 ms for one 48-character string analysis).
#[derive(Debug, Default)]
struct Features {
    list: Box<[LoadedFeature]>,
    first: HashMap<u32, [u32; 3]>,
}

#[derive(Debug, Default)]
struct Languages {
    default: LoadedLanguage,
    list: Vec<LoadedLanguage>,
    /// tag -> first index in `list`
    index: HashMap<u32, usize>,
}

#[derive(Debug)]
struct LoadedScript {
    tag: u32,
    /// Script table offsets in GSUB / GPOS.
    table: [Option<i64>; 2],
    languages: OnceLock<Languages>,
}

/// A face's OpenType layout data, compiled once and shared (`Send + Sync`).
pub struct OtFace {
    gsub: Option<gsub::Gsub>,
    gpos: Option<gpos::Gpos>,
    gdef: Option<Box<[u8]>>,
    gdef_classes: Option<ClassDef>,
    /// cmap format 12 groups (start, end, start glyph) in table order.
    cmap12: Option<Box<[(u32, u32, u32)]>>,
    scripts: Vec<LoadedScript>,
    /// tag -> first index in `scripts` (Wine's linear search)
    script_index: HashMap<u32, usize>,
}

impl std::fmt::Debug for OtFace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OtFace")
            .field("gsub", &self.gsub.as_ref().map(|t| t.data.len()))
            .field("gpos", &self.gpos.as_ref().map(|t| t.data.len()))
            .field("gdef", &self.gdef.as_ref().map(|t| t.len()))
            .field("cmap12_groups", &self.cmap12.as_ref().map(|g| g.len()))
            .field("scripts", &self.scripts.len())
            .finish()
    }
}

/// `load_CMAP_format12_table`: the first (3, 10) encoding whose subtable is format 12.
fn parse_cmap12(data: &[u8]) -> Option<Box<[(u32, u32, u32)]>> {
    let rd = Rd(data);
    for i in 0..i64::from(rd.u16(2)) {
        let rec = 4 + 8 * i;
        if rd.u16(rec) == 3 && rd.u16(rec + 2) == 10 {
            let f = i64::from(rd.u32(rec + 4));
            if rd.u16(f) == 12 {
                let n = rd.fit(f + 16, rd.u32(f + 12) as usize, 12);
                return Some(
                    (0..n as i64)
                        .map(|k| {
                            (
                                rd.u32(f + 16 + 12 * k),
                                rd.u32(f + 20 + 12 * k),
                                rd.u32(f + 24 + 12 * k),
                            )
                        })
                        .collect(),
                );
            }
        }
    }
    None
}

/// Wine's (CRT) `bsearch` over the cmap groups with `compare_group`.
fn cmap12_find(groups: &[(u32, u32, u32)], c: u32) -> Option<&(u32, u32, u32)> {
    let (mut min, mut max) = (0isize, groups.len() as isize - 1);
    while min <= max {
        let cur = min + (max - min) / 2;
        let g = &groups[cur as usize];
        if c < g.0 {
            max = cur - 1;
        } else if c > g.1 {
            min = cur + 1;
        } else {
            return Some(g);
        }
    }
    None
}

/// `usp10_script_cache_add_script_list`: merges one table's ScriptList into `scripts`.
fn add_script_list(
    scripts: &mut Vec<LoadedScript>,
    index: &mut HashMap<u32, usize>,
    which: usize,
    rd: Rd,
) {
    let list = i64::from(rd.u16(4));
    let count = rd.u16(list);
    let initial = scripts.len();
    // records past the table (they would read zeros) are not loaded (a 4-byte list
    // declaring 65535 scripts allocated 13 MB)
    for i in 0..rd.fit(list + 2, usize::from(count), 6) as i64 {
        let rec = list + 2 + 6 * i;
        let tag = rd.tag(rec);
        let off = list + i64::from(rd.u16(rec + 4));
        // Wine's `position` over the whole list (the first script of the tag): the index keeps
        // the first one (it was O(scripts^2) for a GPOS after a GSUB)
        let found = if initial != 0 {
            index.get(&tag).copied()
        } else {
            None
        };
        let idx = found.unwrap_or_else(|| {
            scripts.push(LoadedScript {
                tag,
                table: [None; 2],
                languages: OnceLock::new(),
            });
            index.entry(tag).or_insert(scripts.len() - 1);
            scripts.len() - 1
        });
        scripts[idx].table[which] = Some(off);
    }
}

impl OtFace {
    /// Takes the raw tables as GetFontData returns them (`None` when GDI_ERROR).
    #[must_use]
    pub fn new(
        gsub: Option<Vec<u8>>,
        gpos: Option<Vec<u8>>,
        gdef: Option<Vec<u8>>,
        cmap: Option<Vec<u8>>,
    ) -> OtFace {
        let gsub = gsub.map(gsub::Gsub::new);
        let gpos = gpos.map(gpos::Gpos::new);
        let gdef_classes = gdef.as_deref().and_then(|d| {
            let rd = Rd(d);
            let off = rd.u16(4);
            (off != 0).then(|| ClassDef::parse(rd, i64::from(off), &Budget::new(d.len())))
        });
        let mut scripts = Vec::new();
        let mut script_index = HashMap::new();
        if let Some(t) = &gsub {
            add_script_list(&mut scripts, &mut script_index, 0, t.rd());
        }
        if let Some(t) = &gpos {
            add_script_list(&mut scripts, &mut script_index, 1, t.rd());
        }
        OtFace {
            gsub,
            gpos,
            gdef: gdef.map(Vec::into_boxed_slice),
            gdef_classes,
            cmap12: cmap.as_deref().and_then(parse_cmap12),
            scripts,
            script_index,
        }
    }

    #[must_use]
    /// Compiles every lookup: (GSUB lookups, bytes left), (GPOS lookups, bytes left, type 1-6
    /// lookups without a first-subtable table) (tests).
    #[cfg(test)]
    #[allow(clippy::type_complexity, reason = "a test report")]
    pub(crate) fn compile_all(&self) -> (Option<(usize, i64)>, Option<(usize, i64, usize)>) {
        (
            self.gsub.as_ref().map(gsub::Gsub::compile_all_lookups),
            self.gpos.as_ref().map(gpos::Gpos::compile_all_lookups),
        )
    }

    pub fn has_gsub(&self) -> bool {
        self.gsub.is_some()
    }
    #[must_use]
    pub fn has_gpos(&self) -> bool {
        self.gpos.is_some()
    }
    #[must_use]
    pub fn has_gdef(&self) -> bool {
        self.gdef.is_some()
    }

    /// The glyph of a supplementary-plane character from cmap format 12 (the part of
    /// `OpenType_CMAP_GetGlyphIndex` past the BMP); None when not mapped.
    #[must_use]
    pub fn cmap12_glyph(&self, utf32: u32) -> Option<u16> {
        let g = cmap12_find(self.cmap12.as_deref()?, utf32)?;
        Some((g.2.wrapping_add(utf32 - g.0)) as u16)
    }

    /// The GDEF glyph class of `glyph` (`OT_get_glyph_class` on GlyphClassDef; 0 without one).
    #[must_use]
    pub fn gdef_class(&self, glyph: u16) -> u16 {
        self.gdef_classes.as_ref().map_or(0, |c| c.class(glyph))
    }

    /// `OpenType_GDEF_UpdateGlyphProps`
    pub fn gdef_update_glyph_props(
        &self,
        glyphs: &[u16],
        log_clust: &[u16],
        props: &mut [SCRIPT_GLYPHPROP],
    ) {
        let n_chars = log_clust.len();
        for (i, (&glyph, p)) in glyphs.iter().zip(props.iter_mut()).enumerate() {
            let mut char_count = 0;
            let k = crate::shape::find_glyph_in_log_clust(log_clust, i as u16);
            if k >= 0 {
                let mut k = k as usize;
                while k < n_chars && usize::from(log_clust[k]) == i {
                    char_count += 1;
                    k += 1;
                }
            }
            let (start, diac, zero) = match self.gdef_class(glyph) {
                3 => (0, 1, 1),
                4 => (0, 0, 0),
                _ => (1, 0, 0),
            };
            p.sva.set_fClusterStart(start);
            p.sva.set_fDiacritic(diac);
            p.sva.set_fZeroWidth(zero);
            if char_count == 0 {
                p.sva.set_fClusterStart(0);
            }
        }
    }

    /// `OpenType_apply_GSUB_lookup` (GSUB_E_NOGLYPH without a GSUB table).
    pub fn apply_gsub_lookup(
        &self,
        lookup_index: u32,
        glyphs: &mut [u16],
        glyph_index: i32,
        write_dir: i32,
        glyph_count: &mut i32,
    ) -> i32 {
        match &self.gsub {
            Some(t) => t.apply_lookup(lookup_index, glyphs, glyph_index, write_dir, glyph_count),
            None => GSUB_E_NOGLYPH,
        }
    }

    /// `OpenType_apply_GPOS_lookup` (1 without a GPOS table). `run.gdef_classes` is filled
    /// from this face.
    /// See `Gpos::first_sub`.
    pub(crate) fn gpos_first_sub(&self, lookup_index: u32) -> Option<&[u16]> {
        self.gpos.as_ref()?.first_sub(lookup_index)
    }

    /// See `Gpos::lookup_info`.
    pub(crate) fn gpos_lookup_info(&self, lookup_index: u32) -> Option<(u16, usize)> {
        self.gpos.as_ref()?.lookup_info(lookup_index)
    }

    pub(crate) fn apply_gpos_lookup(
        &self,
        run: &GposRun,
        advance: &mut [i32],
        lookup_index: u32,
        glyph_index: u32,
        goffset: &mut [crate::types::GOFFSET],
    ) -> u32 {
        match &self.gpos {
            Some(t) => {
                let run = GposRun {
                    gdef_classes: self.gdef_classes.as_ref(),
                    ..*run
                };
                t.apply_lookup(&run, advance, lookup_index, glyph_index, goffset)
            }
            None => 1,
        }
    }

    /// The lookup indices of `feature` (read from its table like Wine's `feature->lookups`).
    pub fn feature_lookups<'a>(
        &'a self,
        feature: &'a LoadedFeature,
    ) -> impl Iterator<Item = u16> + 'a {
        let rd = self.table_rd(feature.table_type);
        (0..i64::from(feature.lookup_count)).map(move |j| rd.u16(feature.feature + 4 + 2 * j))
    }

    fn table_rd(&self, table_type: u8) -> Rd<'_> {
        let t = if table_type == FEATURE_GPOS_TABLE {
            self.gpos.as_ref().map(|t| &t.data)
        } else {
            self.gsub.as_ref().map(|t| &t.data)
        };
        Rd(t.map_or(&[][..], |d| &d[..]))
    }

    fn script(&self, tag: u32) -> Option<&LoadedScript> {
        self.scripts.get(*self.script_index.get(&tag)?)
    }

    /// `_initialize_language_cache`
    fn languages<'a>(&'a self, s: &'a LoadedScript) -> &'a Languages {
        s.languages.get_or_init(|| {
            let mut langs = Languages::default();
            for (which, rd) in [
                (0, self.table_rd(FEATURE_GSUB_TABLE)),
                (1, self.table_rd(FEATURE_GPOS_TABLE)),
            ] {
                let Some(list) = s.table[which] else { continue };
                let dflt = rd.u16(list);
                if dflt != 0 {
                    langs.default.tag = TAG_DFLT;
                    langs.default.table[which] = Some(list + i64::from(dflt));
                }
                let count = rd.u16(list + 2);
                let initial = langs.list.len();
                for i in 0..rd.fit(list + 4, usize::from(count), 6) as i64 {
                    let rec = list + 4 + 6 * i;
                    let tag = rd.tag(rec);
                    let off = list + i64::from(rd.u16(rec + 4));
                    let found = if initial != 0 {
                        langs.index.get(&tag).copied()
                    } else {
                        None
                    };
                    let idx = found.unwrap_or_else(|| {
                        langs.list.push(LoadedLanguage {
                            tag,
                            ..Default::default()
                        });
                        langs.index.entry(tag).or_insert(langs.list.len() - 1);
                        langs.list.len() - 1
                    });
                    langs.list[idx].table[which] = Some(off);
                }
            }
            langs
        })
    }

    /// `_initialize_feature_cache`
    fn features<'a>(&'a self, l: &'a LoadedLanguage) -> &'a [LoadedFeature] {
        &self.feature_set(l).list
    }

    fn feature_set<'a>(&'a self, l: &'a LoadedLanguage) -> &'a Features {
        l.features.get_or_init(|| {
            let mut v = Vec::new();
            for (which, table_type) in [(0, FEATURE_GSUB_TABLE), (1, FEATURE_GPOS_TABLE)] {
                let Some(lang) = l.table[which] else { continue };
                let rd = self.table_rd(table_type);
                let feature_list = i64::from(rd.u16(6));
                let count = rd.u16(lang + 4);
                v.reserve(rd.fit(lang + 6, usize::from(count), 2));
                for i in 0..rd.fit(lang + 6, usize::from(count), 2) as i64 {
                    let record = feature_list + 2 + 6 * i64::from(rd.u16(lang + 6 + 2 * i));
                    let feature = feature_list + i64::from(rd.u16(record + 4));
                    v.push(LoadedFeature {
                        tag: rd.tag(record),
                        table_type,
                        feature,
                        lookup_count: rd.u16(feature + 2),
                    });
                }
            }
            let mut first: HashMap<u32, [u32; 3]> = HashMap::new();
            for (i, f) in v.iter().enumerate().rev() {
                let e = first.entry(f.tag).or_insert([u32::MAX; 3]);
                e[0] = i as u32;
                e[usize::from(f.table_type).min(2)] = i as u32;
            }
            Features {
                list: v.into_boxed_slice(),
                first,
            }
        })
    }

    /// The language a feature query reads (`OpenType_GetFontFeatureTags`' selection).
    fn feature_language(
        &self,
        script_tag: u32,
        language_tag: u32,
    ) -> Result<Option<&LoadedLanguage>, ()> {
        let s = self.script(script_tag).ok_or(())?;
        let langs = self.languages(s);
        let d = &langs.default;
        if d.tag != language_tag || (d.table[0].is_none() && d.table[1].is_none()) {
            return Ok(langs.index.get(&language_tag).map(|&i| &langs.list[i]));
        }
        Ok(Some(d))
    }

    /// The feature `OpenType_GetFontFeatureTags(..., searchingFor = feature, tableType, ...)`
    /// returns through its `LoadedFeature **` (None when it finds none).
    #[must_use]
    pub fn find_feature(
        &self,
        script_tag: u32,
        language_tag: u32,
        feature: u32,
        table_type: u8,
    ) -> Option<&LoadedFeature> {
        let lang = self.feature_language(script_tag, language_tag).ok()??;
        let set = self.feature_set(lang);
        if table_type > FEATURE_GPOS_TABLE {
            return None;
        }
        let i = set.first.get(&feature)?[usize::from(table_type)];
        set.list.get(i as usize)
    }

    /// `OpenType_GetFontScriptTags`: fills `tags` (at most `max_tags` and its length), sets
    /// `count`.
    pub fn script_tags(
        &self,
        searching_for: u32,
        max_tags: i32,
        tags: &mut [u32],
        count: &mut i32,
    ) -> HRESULT {
        *count = self.scripts.len() as i32;
        if searching_for != 0 {
            let Some(s) = self.script(searching_for) else {
                return USP_E_SCRIPT_NOT_IN_FONT;
            };
            if let Some(t) = tags.first_mut() {
                *t = s.tag;
            }
            *count = 1;
            return S_OK;
        }
        let rc = if max_tags < *count {
            E_OUTOFMEMORY
        } else {
            S_OK
        };
        let n = usize::try_from(max_tags.min(*count)).unwrap_or(0);
        for (t, s) in tags.iter_mut().zip(&self.scripts).take(n) {
            *t = s.tag;
        }
        rc
    }

    /// `OpenType_GetFontLanguageTags`
    pub fn language_tags(
        &self,
        script_tag: u32,
        searching_for: u32,
        max_tags: i32,
        tags: &mut [u32],
        count: &mut i32,
    ) -> HRESULT {
        let Some(s) = self.script(script_tag) else {
            return E_INVALIDARG;
        };
        let langs = self.languages(s);
        let n = langs.list.len() as i32;
        let mut rc = if searching_for == 0 && max_tags < n {
            E_OUTOFMEMORY
        } else if searching_for != 0 {
            E_INVALIDARG
        } else {
            S_OK
        };
        *count = n;
        let mut put = |i: i32, v: u32| {
            if let Some(t) = usize::try_from(i).ok().and_then(|i| tags.get_mut(i)) {
                *t = v;
            }
        };
        let mut i = 0;
        while i < n {
            let l = &langs.list[i as usize];
            if i < max_tags {
                put(i, l.tag);
            }
            if searching_for != 0 && searching_for == l.tag {
                put(0, l.tag);
                *count = 1;
                rc = S_OK;
                break;
            }
            i += 1;
        }
        if langs.default.table[0].is_some() {
            if i < max_tags {
                put(i, langs.default.tag);
            }
            if searching_for != 0 && rc < 0 {
                put(0, langs.default.tag);
            }
            *count += 1;
        }
        rc
    }

    /// `OpenType_GetFontFeatureTags` with `searchingFor` 0 (enumeration).
    #[allow(clippy::too_many_arguments, reason = "Wine's argument list")]
    pub fn feature_tags(
        &self,
        script_tag: u32,
        language_tag: u32,
        filtered: bool,
        table_type: u8,
        max_tags: i32,
        tags: &mut [u32],
        count: &mut i32,
    ) -> HRESULT {
        let lang = match self.feature_language(script_tag, language_tag) {
            Err(()) => {
                *count = 0;
                return if filtered { E_INVALIDARG } else { S_OK };
            }
            Ok(None) => {
                *count = 0;
                return S_OK;
            }
            Ok(Some(l)) => l,
        };
        let feats = self.features(lang);
        *count = if table_type != 0 {
            feats.iter().filter(|f| f.table_type == table_type).count() as i32
        } else {
            feats.len() as i32
        };
        let rc = if max_tags < *count {
            E_OUTOFMEMORY
        } else {
            S_OK
        };
        for (i, f) in feats.iter().enumerate() {
            if (i as i64) < i64::from(max_tags)
                && (table_type == 0 || f.table_type == table_type)
                && let Some(t) = tags.get_mut(i)
            {
                *t = f.tag;
            }
        }
        rc
    }
}

#[cfg(test)]
pub(crate) mod tests;
