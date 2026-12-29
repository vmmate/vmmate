//! The load plan: given PE images (bytes), a search order and an API-set map, compute what a
//! loader does and in which order (map, bind, publish, initialise), as data a later
//! integration executes. Pure and deterministic: no I/O, no clocks, no hash-order iteration.
//!
//! Ordering rules (see docs/designs/rust-loader.md and [`crate::verify`]):
//! 1. **Map** in discovery order: depth-first pre-order over static imports in import order
//!    (the order Windows' and Wine's `InLoadOrderModuleList` show), then forwarder targets.
//! 2. **Bind** every module of a load unit only after the unit's whole closure is mapped
//!    (binding needs the dependencies' export tables, not their bindings, so cycles are fine).
//! 3. **Publish** (make visible) only after the whole unit is bound, dependencies first. Nothing
//!    can find a module whose imports or whose dependencies' imports are unbound.
//! 4. **Init** (TLS callbacks, then `DllMain(PROCESS_ATTACH)`): dependency-first DFS from the
//!    unit root with an in-progress mark, the order Wine's `process_attach` and the classic
//!    Windows loader produce; a back edge (cycle) is reported and broken there.
//! 5. Process start: exe + ntdll are pre-mapped; the bootstrap set (kernel32) is loaded through a
//!    public `LdrLoadDll` frame (in-process hooks such as Firefox's public launcher in
//!    mozilla-central, browser/app/winlauncher, see it); then the exe's imports.

use std::collections::{HashMap, HashSet};

use crate::apiset::{ApiSet, ApiSetMap};
use crate::error::Error;
use crate::exports::{Export, Exports, ForwardSymbol};
use crate::image::Pe;
use crate::imports::{DelayImports, ImportRef, Imports};

pub type ModuleId = u32;

/// One loader action. `Map`/`Premapped` include relocation; `Bind` includes the static TLS slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// Mapped by the kernel/runtime before the loader runs (exe, ntdll): not hookable.
    Premapped(ModuleId),
    /// Entering / leaving the public `LdrLoadDll` entry point (hooks on it observe the load).
    EnterLoadFrame,
    LeaveLoadFrame,
    /// Map the image (NtMapViewOfSection: observable by hooks) and apply relocations.
    Map(ModuleId),
    /// Resolve and write every IAT slot; allocate the static TLS slot.
    Bind(ModuleId),
    /// Insert into the PEB module lists / name index: from now on others can find it.
    Publish(ModuleId),
    /// TLS callbacks then DllMain(PROCESS_ATTACH) (for the exe: TLS callbacks only).
    Init(ModuleId),
    /// Jump to the exe's entry point.
    RunEntry(ModuleId),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Diagnostic {
    MissingDll {
        importer: ModuleId,
        name: Box<str>,
    },
    ApiSetUnresolved {
        importer: ModuleId,
        name: Box<str>,
    },
    BadName {
        importer: ModuleId,
        name: Box<str>,
    },
    BadImage {
        name: Box<str>,
        error: Error,
    },
    WrongMachine {
        name: Box<str>,
        machine: u16,
    },
    BadTable {
        module: ModuleId,
        error: Error,
    },
    /// Wine binds a stub here; Windows fails the load (STATUS_ENTRYPOINT_NOT_FOUND).
    MissingSymbol {
        importer: ModuleId,
        dll: ModuleId,
        symbol: Box<str>,
    },
    ForwardTooDeep {
        importer: ModuleId,
        dll: ModuleId,
    },
    ImportCycle {
        from: ModuleId,
        to: ModuleId,
    },
    TooManyModules,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_modules: usize,
    pub max_forward_depth: u32,
    /// MissingSymbol diagnostics recorded per importer (the count is always exact).
    pub max_symbol_diags: u32,
    /// Thunks resolved per module (descriptors can share one long thunk list: bound the work).
    pub max_thunks_per_module: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_modules: 4096,
            max_forward_depth: 16,
            max_symbol_diags: 8,
            max_thunks_per_module: 1 << 20,
        }
    }
}

/// A directory of candidate images, keyed by lower-case file name.
#[derive(Clone, Debug, Default)]
pub struct Dir<'a> {
    pub name: Box<str>,
    files: HashMap<Box<[u8]>, &'a [u8]>,
}

impl<'a> Dir<'a> {
    pub fn new(name: &str) -> Self {
        Dir {
            name: name.into(),
            files: HashMap::new(),
        }
    }
    pub fn insert(&mut self, file_name: &str, bytes: &'a [u8]) {
        self.files
            .insert(file_name.to_ascii_lowercase().into_bytes().into(), bytes);
    }
    pub fn len(&self) -> usize {
        self.files.len()
    }
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }
    fn get(&self, name: &[u8]) -> Option<&'a [u8]> {
        self.files.get(name).copied()
    }
}

/// Where and how to look for images.
pub struct Config<'a, 'c> {
    pub dirs: &'c [Dir<'a>],
    /// Directory indices in search order for ordinary names.
    pub search: Vec<usize>,
    /// Directory index KnownDLLs come from (System32).
    pub system: usize,
    /// Lower-case names always loaded from `system` (Windows' KnownDLLs).
    pub known_dlls: Vec<Box<[u8]>>,
    pub apiset: &'c ApiSetMap,
    pub limits: Limits,
}

#[derive(Clone, Debug)]
pub struct Module<'a> {
    /// Lower-case base name, e.g. `kernel32.dll`.
    pub name: Box<str>,
    pub dir: usize,
    pub pe: Pe<'a>,
    /// Static import DLL names per descriptor (`None`: an unused descriptor Wine skips).
    import_names: Vec<Option<&'a [u8]>>,
    /// Resolved module per descriptor.
    imports: Vec<Option<ModuleId>>,
    /// Edges: static imports (import order, deduplicated), then forwarder targets.
    pub deps: Vec<ModuleId>,
    /// Delay-loaded DLL names as written (loaded lazily through `LdrLoadDll`).
    pub delay: Vec<&'a [u8]>,
    pub tls_slot: Option<u32>,
    pub tls_callbacks: u32,
    pub bound_symbols: u32,
    pub forwarded_symbols: u32,
    pub missing_symbols: u32,
    analyzed: bool,
    bound: bool,
    published: bool,
    initialized: bool,
    init_in_progress: bool,
}

enum Found {
    Loaded(ModuleId),
    NotLoaded,
    Unloadable,
}

enum Sym<'a> {
    Name { hint: Option<u16>, name: &'a [u8] },
    Ordinal(u32),
}

#[derive(Default)]
struct Analysis<'a> {
    bound: u32,
    forwarded: u32,
    missing: u32,
    new_deps: Vec<ModuleId>,
    pending: Vec<&'a [u8]>,
    missing_syms: Vec<(ModuleId, Box<str>)>,
    errors: Vec<Error>,
    too_deep: Vec<ModuleId>,
}

/// Normalise an import/forwarder DLL name: trim trailing spaces, append `.dll` when there is no
/// extension, lower-case. Paths are rejected (imports name files, not paths).
fn normalize<'b>(raw: &[u8], buf: &'b mut [u8; 264]) -> Option<&'b [u8]> {
    let mut n = raw.len();
    while n > 0 && raw[n - 1] == b' ' {
        n -= 1;
    }
    let raw = &raw[..n];
    if raw.is_empty()
        || raw.len() > 256
        || raw
            .iter()
            .any(|&c| c == b'\\' || c == b'/' || c == b':' || c < 0x20)
    {
        return None;
    }
    let mut len = raw.len();
    crate::read::lower_into(raw, &mut buf[..])?;
    if !raw.contains(&b'.') {
        buf[len..len + 4].copy_from_slice(b".dll");
        len += 4;
    }
    Some(&buf[..len])
}

fn lossy(b: &[u8]) -> Box<str> {
    String::from_utf8_lossy(b).into()
}

/// Builds the plan step by step. Inspect `steps`, `modules` and `diags` afterwards.
pub struct Planner<'a, 'c> {
    cfg: &'c Config<'a, 'c>,
    pub modules: Vec<Module<'a>>,
    by_name: HashMap<Box<[u8]>, ModuleId>,
    unloadable: HashSet<Box<[u8]>>,
    pub steps: Vec<Step>,
    pub diags: Vec<Diagnostic>,
    pub main: Option<ModuleId>,
    pub bootstrap: Vec<ModuleId>,
    machine: Option<u16>,
    tls_next: u32,
    /// A static import (not a forwarder) of some unit could not be loaded: Windows fails it.
    pub failed: bool,
}

impl<'a, 'c> Planner<'a, 'c> {
    pub fn new(cfg: &'c Config<'a, 'c>) -> Self {
        Planner {
            cfg,
            modules: Vec::new(),
            by_name: HashMap::new(),
            unloadable: HashSet::new(),
            steps: Vec::new(),
            diags: Vec::new(),
            main: None,
            bootstrap: Vec::new(),
            machine: None,
            tls_next: 0,
            failed: false,
        }
    }

    pub fn module(&self, name: &str) -> Option<ModuleId> {
        self.by_name
            .get(name.to_ascii_lowercase().as_bytes())
            .copied()
    }

    /// Dependency graph as plain vectors (for [`crate::verify::check`]).
    pub fn graph(&self) -> Vec<Vec<ModuleId>> {
        self.modules.iter().map(|m| m.deps.clone()).collect()
    }

    pub fn verify(&self) -> Vec<crate::verify::Violation> {
        crate::verify::check(&self.graph(), self.main, &self.bootstrap, &self.steps)
    }

    /// Steps of one kind, in plan order (e.g. the map order or init order).
    pub fn order(&self, pick: fn(&Step) -> Option<ModuleId>) -> Vec<ModuleId> {
        self.steps.iter().filter_map(pick).collect()
    }

    pub fn names(&self, ids: &[ModuleId]) -> Vec<&str> {
        ids.iter()
            .map(|&i| &*self.modules[i as usize].name)
            .collect()
    }

    fn add_module(
        &mut self,
        name: &[u8],
        dir: usize,
        pe: Pe<'a>,
        premapped: bool,
    ) -> Option<ModuleId> {
        if self.modules.len() >= self.cfg.limits.max_modules {
            self.diags.push(Diagnostic::TooManyModules);
            return None;
        }
        let id = self.modules.len() as ModuleId;
        let mut import_names = Vec::new();
        for d in Imports::new(&pe) {
            match d {
                Ok(d) => {
                    // Wine skips descriptors whose first thunk is 0 ("unused import").
                    let used = matches!(d.thunks(&pe).next(), Some(Ok(_)));
                    import_names.push(used.then_some(d.dll));
                }
                Err(e) => {
                    self.diags.push(Diagnostic::BadTable {
                        module: id,
                        error: e,
                    });
                    break;
                }
            }
        }
        let mut delay = Vec::new();
        for d in DelayImports::new(&pe) {
            match d {
                Ok(d) => delay.push(d.dll),
                Err(e) => {
                    self.diags.push(Diagnostic::BadTable {
                        module: id,
                        error: e,
                    });
                    break;
                }
            }
        }
        let (mut tls_slot, mut tls_callbacks) = (None, 0);
        match crate::tls::parse(&pe) {
            Ok(Some(t)) => {
                tls_slot = Some(self.tls_next);
                self.tls_next += 1;
                tls_callbacks = t.callbacks.len() as u32;
            }
            Ok(None) => {}
            Err(e) => self.diags.push(Diagnostic::BadTable {
                module: id,
                error: e,
            }),
        }
        let n = import_names.len();
        self.modules.push(Module {
            name: lossy(name),
            dir,
            pe,
            import_names,
            imports: vec![None; n],
            deps: Vec::new(),
            delay,
            tls_slot,
            tls_callbacks,
            bound_symbols: 0,
            forwarded_symbols: 0,
            missing_symbols: 0,
            analyzed: false,
            bound: false,
            published: false,
            initialized: false,
            init_in_progress: false,
        });
        self.by_name.insert(name.into(), id);
        self.steps.push(if premapped {
            Step::Premapped(id)
        } else {
            Step::Map(id)
        });
        Some(id)
    }

    /// Resolve a (normalised, API-set-mapped) name to a candidate image on the search path.
    fn locate(&mut self, name: &[u8]) -> Option<(usize, Pe<'a>)> {
        let known = self.cfg.known_dlls.iter().any(|k| **k == *name);
        let system = [self.cfg.system];
        let order: &[usize] = if known { &system } else { &self.cfg.search };
        for &d in order {
            let Some(bytes) = self.cfg.dirs.get(d).and_then(|dir| dir.get(name)) else {
                continue;
            };
            match Pe::parse(bytes) {
                Ok(pe) => {
                    // An x86-64 process also loads ARM64X hybrids, through their ARM64EC view
                    // (machine AMD64, EC exports): the system DLLs of an ARM64EC engine
                    // (arm64-wine.md §9).
                    let pe = match self.machine {
                        Some(crate::image::machine::AMD64) => {
                            crate::arm64x::ec_view(&pe).unwrap_or(pe)
                        }
                        _ => pe,
                    };
                    if self.machine.is_some_and(|m| m != pe.machine) {
                        // Windows skips images of the wrong architecture and keeps searching.
                        self.diags.push(Diagnostic::WrongMachine {
                            name: lossy(name),
                            machine: pe.machine,
                        });
                        continue;
                    }
                    return Some((d, pe));
                }
                Err(error) => {
                    self.diags.push(Diagnostic::BadImage {
                        name: lossy(name),
                        error,
                    });
                    return None;
                }
            }
        }
        None
    }

    /// Map an import name for `importer` to its target name (API sets applied), lower-case.
    fn target_name<'b>(
        &self,
        raw: &[u8],
        importer: Option<ModuleId>,
        buf: &'b mut [u8; 264],
    ) -> Result<&'b [u8], Diagnostic> {
        let imp = importer.unwrap_or(0);
        let bad = |d: fn(ModuleId, Box<str>) -> Diagnostic| d(imp, lossy(raw));
        let n = normalize(raw, buf)
            .ok_or_else(|| bad(|importer, name| Diagnostic::BadName { importer, name }))?
            .len();
        let host = importer.map_or(&b""[..], |i| self.modules[i as usize].name.as_bytes());
        match self.cfg.apiset.resolve(&buf[..n], host) {
            ApiSet::NotApiSet => Ok(&buf[..n]),
            ApiSet::Target(t) if t.len() <= buf.len() => {
                buf[..t.len()].copy_from_slice(t);
                Ok(&buf[..t.len()])
            }
            ApiSet::Target(_) => Err(bad(|importer, name| Diagnostic::BadName { importer, name })),
            ApiSet::Missing | ApiSet::NoHost => Err(bad(|importer, name| {
                Diagnostic::ApiSetUnresolved { importer, name }
            })),
        }
    }

    fn find_loaded(&self, raw: &[u8], importer: ModuleId) -> Found {
        let mut buf = [0u8; 264];
        match self.target_name(raw, Some(importer), &mut buf) {
            Ok(n) => match self.by_name.get(n) {
                Some(&id) => Found::Loaded(id),
                None if self.unloadable.contains(n) => Found::Unloadable,
                None => Found::NotLoaded,
            },
            Err(_) => Found::Unloadable,
        }
    }

    /// Find or create the module for an import name. `Ok((id, new))`.
    fn load_name(&mut self, raw: &[u8], importer: Option<ModuleId>) -> Option<(ModuleId, bool)> {
        let mut buf = [0u8; 264];
        let name = match self.target_name(raw, importer, &mut buf) {
            Ok(n) => n,
            Err(d) => {
                self.diags.push(d);
                return None;
            }
        };
        if let Some(&id) = self.by_name.get(name) {
            return Some((id, false));
        }
        if self.unloadable.contains(name) {
            return None;
        }
        let name: Box<[u8]> = name.into();
        let Some((dir, pe)) = self.locate(&name) else {
            self.diags.push(Diagnostic::MissingDll {
                importer: importer.unwrap_or(0),
                name: lossy(&name),
            });
            self.unloadable.insert(name);
            return None;
        };
        self.add_module(&name, dir, pe, false).map(|id| (id, true))
    }

    /// Depth-first pre-order mapping of `root`'s static-import closure; appends new modules to
    /// `unit`. Iterative (untrusted graphs must not overflow the stack).
    fn discover(&mut self, root: ModuleId, unit: &mut Vec<ModuleId>) {
        let mut stack: Vec<(ModuleId, usize)> = vec![(root, 0)];
        while let Some(top) = stack.last_mut() {
            let (m, i) = *top;
            let names = &self.modules[m as usize].import_names;
            if i >= names.len() {
                stack.pop();
                continue;
            }
            top.1 += 1;
            let Some(raw) = names[i] else { continue };
            match self.load_name(raw, Some(m)) {
                Some((dep, new)) => {
                    self.modules[m as usize].imports[i] = Some(dep);
                    if new {
                        unit.push(dep);
                        stack.push((dep, 0));
                    }
                }
                None => self.failed = true,
            }
        }
    }

    fn resolve_symbol(
        &self,
        importer: ModuleId,
        dll: ModuleId,
        sym: Sym<'a>,
        exports: Option<&Exports<'_, 'a>>,
        a: &mut Analysis<'a>,
    ) {
        let (mut cur, mut sym) = (dll, sym);
        let mut owned;
        let mut ex = exports;
        for depth in 0..=self.cfg.limits.max_forward_depth {
            if ex.is_none() {
                owned = match Exports::new(&self.modules[cur as usize].pe) {
                    Ok(e) => e,
                    Err(e) => {
                        a.errors.push(e);
                        a.missing += 1;
                        return;
                    }
                };
                ex = owned.as_ref();
            }
            let Some(e) = ex else {
                a.missing += 1;
                a.missing_syms.push((cur, sym_name(&sym)));
                return;
            };
            let r = match sym {
                Sym::Name { hint, name } => e.by_name(name, hint),
                Sym::Ordinal(o) => e.by_ordinal(o),
            };
            match r {
                Err(err) => {
                    a.errors.push(err);
                    a.missing += 1;
                    return;
                }
                Ok(None) => {
                    a.missing += 1;
                    a.missing_syms.push((cur, sym_name(&sym)));
                    return;
                }
                Ok(Some(Export::Rva(_))) => {
                    a.bound += 1;
                    if depth > 0 {
                        a.forwarded += 1;
                    }
                    return;
                }
                Ok(Some(Export::Forward { dll: fdll, symbol })) => {
                    match self.find_loaded(fdll, importer) {
                        Found::Loaded(t) => {
                            if t != importer && !a.new_deps.contains(&t) {
                                a.new_deps.push(t);
                            }
                            cur = t;
                            sym = match symbol {
                                ForwardSymbol::Name(n) => Sym::Name {
                                    hint: None,
                                    name: n,
                                },
                                ForwardSymbol::Ordinal(o) => Sym::Ordinal(o as u32),
                            };
                            ex = None;
                        }
                        Found::NotLoaded => {
                            a.pending.push(fdll);
                            return;
                        }
                        Found::Unloadable => {
                            a.missing += 1;
                            a.missing_syms.push((cur, lossy(fdll)));
                            return;
                        }
                    }
                }
            }
        }
        a.too_deep.push(dll);
        a.missing += 1;
    }

    /// Resolve every import of `m` against its (mapped) dependencies, following forwarders.
    fn analyze(&self, m: ModuleId) -> Analysis<'a> {
        let md = &self.modules[m as usize];
        let pe = &md.pe;
        let mut a = Analysis::default();
        let mut budget = self.cfg.limits.max_thunks_per_module;
        for (i, desc) in Imports::new(pe).enumerate() {
            let desc = match desc {
                Ok(d) => d,
                Err(e) => {
                    a.errors.push(e);
                    break;
                }
            };
            let Some(dep) = md.imports.get(i).copied().flatten() else {
                continue;
            };
            let dpe = &self.modules[dep as usize].pe;
            let exports = match Exports::new(dpe) {
                Ok(e) => e,
                Err(e) => {
                    a.errors.push(e);
                    continue;
                }
            };
            for t in desc.thunks(pe) {
                let t = match t {
                    Ok(t) => t,
                    Err(e) => {
                        a.errors.push(e);
                        break;
                    }
                };
                if budget == 0 {
                    a.errors.push(Error::Limit("thunks per module"));
                    return a;
                }
                budget -= 1;
                let sym = match t.what {
                    ImportRef::Ordinal(o) => Sym::Ordinal(o as u32),
                    ImportRef::Name { hint, name } => Sym::Name {
                        hint: Some(hint),
                        name,
                    },
                };
                match &exports {
                    Some(e) => self.resolve_symbol(m, dep, sym, Some(e), &mut a),
                    None => {
                        a.missing += 1;
                        a.missing_syms.push((dep, sym_name(&sym)));
                    }
                }
            }
        }
        a
    }

    /// Analyse every module of the unit (loading forwarder targets as they appear).
    fn analyze_unit(&mut self, unit: &mut Vec<ModuleId>) {
        let mut q = 0;
        while q < unit.len() {
            let m = unit[q];
            loop {
                let a = self.analyze(m);
                if a.pending.is_empty() {
                    self.apply_analysis(m, a);
                    break;
                }
                for raw in a.pending {
                    match self.load_name(raw, Some(m)) {
                        Some((id, true)) => {
                            unit.push(id);
                            self.discover(id, unit);
                        }
                        Some((_, false)) => {}
                        None => {
                            // Remember the failure so the re-analysis treats it as missing.
                            let mut buf = [0u8; 264];
                            if let Ok(n) = self.target_name(raw, Some(m), &mut buf) {
                                let n: Box<[u8]> = n.into();
                                self.unloadable.insert(n);
                            } else {
                                self.unloadable.insert(raw.to_ascii_lowercase().into());
                            }
                        }
                    }
                }
            }
            q += 1;
        }
    }

    fn apply_analysis(&mut self, m: ModuleId, a: Analysis<'a>) {
        let cap = self.cfg.limits.max_symbol_diags as usize;
        for e in a.errors {
            self.diags.push(Diagnostic::BadTable {
                module: m,
                error: e,
            });
        }
        for (dll, symbol) in a.missing_syms.into_iter().take(cap) {
            self.diags.push(Diagnostic::MissingSymbol {
                importer: m,
                dll,
                symbol,
            });
        }
        for dll in a.too_deep {
            self.diags
                .push(Diagnostic::ForwardTooDeep { importer: m, dll });
        }
        let md = &mut self.modules[m as usize];
        let mut deps: Vec<ModuleId> = Vec::with_capacity(md.imports.len() + a.new_deps.len());
        for d in md.imports.iter().flatten().chain(a.new_deps.iter()) {
            if *d != m && !deps.contains(d) {
                deps.push(*d);
            }
        }
        md.deps = deps;
        md.bound_symbols = a.bound;
        md.forwarded_symbols = a.forwarded;
        md.missing_symbols = a.missing;
        md.analyzed = true;
    }

    /// Post-order over deps from `roots`, restricted to modules not yet bound.
    fn bind_order(&self, roots: &[ModuleId]) -> Vec<ModuleId> {
        let mut out = Vec::new();
        let mut seen = vec![false; self.modules.len()];
        for &r in roots {
            if seen[r as usize] {
                continue;
            }
            seen[r as usize] = true;
            let mut stack = vec![(r, 0usize)];
            while let Some(top) = stack.last_mut() {
                let (m, i) = *top;
                let deps = &self.modules[m as usize].deps;
                if i < deps.len() {
                    top.1 += 1;
                    let d = deps[i];
                    if !seen[d as usize] && !self.modules[d as usize].bound {
                        seen[d as usize] = true;
                        stack.push((d, 0));
                    }
                } else {
                    stack.pop();
                    if !self.modules[m as usize].bound {
                        out.push(m);
                    }
                }
            }
        }
        out
    }

    /// Wine/Windows-classic `process_attach`: dependency-first DFS with an in-progress mark.
    fn init_from(&mut self, root: ModuleId) {
        if self.modules[root as usize].initialized || self.modules[root as usize].init_in_progress {
            return;
        }
        self.modules[root as usize].init_in_progress = true;
        let mut stack = vec![(root, 0usize)];
        while let Some(top) = stack.last_mut() {
            let (m, i) = *top;
            if i < self.modules[m as usize].deps.len() {
                top.1 += 1;
                let d = self.modules[m as usize].deps[i];
                let dm = &self.modules[d as usize];
                if dm.initialized {
                    continue;
                }
                if dm.init_in_progress {
                    self.diags.push(Diagnostic::ImportCycle { from: m, to: d });
                    continue;
                }
                self.modules[d as usize].init_in_progress = true;
                stack.push((d, 0));
            } else {
                stack.pop();
                let md = &mut self.modules[m as usize];
                md.init_in_progress = false;
                md.initialized = true;
                self.steps.push(Step::Init(m));
            }
        }
    }

    /// Map (already done for `roots`), analyse, bind, publish and optionally initialise a unit.
    fn run_unit(&mut self, roots: &[ModuleId], mut unit: Vec<ModuleId>, init: bool) {
        for &r in roots {
            if unit.contains(&r) {
                self.discover(r, &mut unit);
            }
        }
        self.analyze_unit(&mut unit);
        let order = self.bind_order(roots);
        for &m in &order {
            self.modules[m as usize].bound = true;
            self.steps.push(Step::Bind(m));
        }
        for &m in &order {
            if !self.modules[m as usize].published {
                self.modules[m as usize].published = true;
                self.steps.push(Step::Publish(m));
            }
        }
        if init {
            for &r in roots {
                self.init_from(r);
            }
        }
    }

    /// Plan process start for `exe`: pre-mapped exe + ntdll, the bootstrap set (normally
    /// `["kernel32.dll"]`) through a load frame, then the exe's static imports and its entry.
    pub fn process_init(
        &mut self,
        exe_name: &str,
        exe: &'a [u8],
        ntdll: &str,
        bootstrap: &[&str],
    ) -> Result<ModuleId, Error> {
        let pe = Pe::parse(exe)?;
        self.machine = Some(pe.machine);
        let exe_key = exe_name.to_ascii_lowercase();
        let main = self
            .add_module(exe_key.as_bytes(), usize::MAX, pe, true)
            .ok_or(Error::Limit("modules"))?;
        self.main = Some(main);
        // The exe is listed first (its base is in the PEB anyway); its imports bind later.
        self.modules[main as usize].published = true;
        self.steps.push(Step::Publish(main));

        let mut buf = [0u8; 264];
        let nt = normalize(ntdll.as_bytes(), &mut buf)
            .ok_or(Error::Malformed("ntdll name"))?
            .to_vec();
        let (dir, npe) = self
            .locate(&nt)
            .ok_or(Error::Malformed("ntdll not found"))?;
        let nt_id = self
            .add_module(&nt, dir, npe, true)
            .ok_or(Error::Limit("modules"))?;
        self.run_unit(&[nt_id], vec![nt_id], false);

        for b in bootstrap {
            self.steps.push(Step::EnterLoadFrame);
            if let Some((id, new)) = self.load_name(b.as_bytes(), None) {
                self.bootstrap.push(id);
                self.run_unit(&[id], if new { vec![id] } else { vec![] }, true);
            } else {
                self.failed = true;
            }
            self.steps.push(Step::LeaveLoadFrame);
        }
        // ntdll is initialised as kernel32's dependency; make sure it is even without one.
        self.init_from(nt_id);

        self.run_unit(&[main], vec![main], true);
        self.steps.push(Step::RunEntry(main));
        Ok(main)
    }

    /// Plan a runtime `LoadLibrary(name)` (also what a delay-load or forwarder load does).
    pub fn load_library(&mut self, name: &str) -> Option<ModuleId> {
        self.steps.push(Step::EnterLoadFrame);
        let r = self.load_name(name.as_bytes(), None);
        if let Some((id, new)) = r {
            self.run_unit(&[id], if new { vec![id] } else { vec![] }, true);
        }
        self.steps.push(Step::LeaveLoadFrame);
        r.map(|(id, _)| id)
    }
}

fn sym_name(s: &Sym<'_>) -> Box<str> {
    match s {
        Sym::Name { name, .. } => lossy(name),
        Sym::Ordinal(o) => format!("#{o}").into(),
    }
}
