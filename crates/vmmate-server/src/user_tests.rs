// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The user mirror against a model of the wineserver's window property, atom and hook code (a
//! second port of `get_window_property`, `get_window_properties`, `get_hook_info`,
//! `start_hook_chain`, `finish_hook_chain`, `set_property`, `remove_hook` and the user handle
//! table from `server/window.c`, `server/hook.c`, `server/atom.c` and `server/user.c`, written
//! separately from the reader): random windows, properties, atoms, hooks and hook chains with
//! the server's invalidation rules (patch 0049), and reads with random reply sizes. Every read
//! the mirror serves must equal the model's reply; chains counted in process must keep
//! removed hooks exactly as the server's own counts do. The engine probe (tests/engine/
//! wmread.c) is the oracle against Wine itself.

use crate::layout::View;
use crate::tests::{Rng, casemap, lower};
use crate::user::*;
use crate::user_reader::*;
use crate::user_writer::*;
use core::sync::atomic::Ordering;
use std::collections::BTreeMap;

struct Mapping(*mut u8, usize);
impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: mapped in `mapping`.
        unsafe { libc::munmap(self.0.cast(), self.1) };
    }
}
fn mapping(len: usize) -> Mapping {
    // SAFETY: anonymous zeroed mapping.
    let p = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        )
    };
    assert_ne!(p, libc::MAP_FAILED);
    Mapping(p.cast(), len)
}

fn u16s(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}
fn bytes(v: &[u16]) -> Vec<u8> {
    v.iter().flat_map(|c| c.to_le_bytes()).collect()
}

const PID_A: u32 = 0x20;
const PID_B: u32 = 0x24;
const THREADS: [(u32, u32); 4] = [(0x30, PID_A), (0x34, PID_A), (0x38, PID_B), (0x3c, PID_B)];

#[derive(Clone)]
enum Obj {
    Win(Win),
    Hook(u32), // hook id (model hooks map)
}
#[derive(Clone, Default)]
struct Win {
    full: u32,
    /// the server's array: (type, atom, data); type 0 = free entry
    props: Vec<(u16, u32, u64)>,
}

#[derive(Clone)]
struct Hook {
    handle: u32,
    proc_: u64,
    pid: u32,
    tid: u32,
    flags: u32,
    evmin: i32,
    evmax: i32,
    unicode: u32,
    module: Vec<u16>,
    index: usize,
    /// None: the global table; Some(tid): that thread's queue table
    table: Option<u32>,
}

#[derive(Default)]
struct Model {
    /// user handle table: index -> (generation, object)
    handles: Vec<(u16, Option<Obj>)>,
    free: Vec<usize>,
    atoms: Vec<Option<(Vec<u16>, u32)>>,
    /// hook chains: (table, index) -> hook ids in list order (newest first)
    chains: BTreeMap<(Option<u32>, usize), Vec<u32>>,
    hooks: BTreeMap<u32, Hook>,
    next_hook: u32,
    /// server-side chain counts per (table, index)
    counts: BTreeMap<(Option<u32>, usize), u32>,
    queue_tables: Vec<u32>,
    global_table: bool,
    cm: Vec<u16>,
}

impl Model {
    fn alloc(&mut self, obj: Obj) -> u32 {
        let i = if let Some(i) = self.free.pop() {
            let g = self.handles[i].0.wrapping_add(1);
            self.handles[i].0 = if g == 0 || g == 0xffff { 1 } else { g };
            self.handles[i].1 = Some(obj);
            i
        } else {
            self.handles.push((1, Some(obj)));
            self.handles.len() - 1
        };
        ((i as u32) << 1) + 0x20 + ((self.handles[i].0 as u32) << 16)
    }
    fn release(&mut self, i: usize) {
        self.handles[i].1 = None;
        self.free.push(i);
    }
    /// `handle_to_entry`
    fn entry(&self, h: u32) -> Option<usize> {
        let i = handle_index(h)? as usize;
        let (g, o) = self.handles.get(i)?;
        o.as_ref()?;
        let hg = (h >> 16) as u16;
        (hg == 0 || hg == 0xffff || hg == *g).then_some(i)
    }
    fn win(&self, h: u32) -> Option<&Win> {
        match &self.handles[self.entry(h)?].1 {
            Some(Obj::Win(w)) => Some(w),
            _ => None,
        }
    }
    fn hook_by_handle(&self, h: u32) -> Option<u32> {
        match &self.handles[self.entry(h)?].1 {
            Some(Obj::Hook(id)) => Some(*id),
            _ => None,
        }
    }
    fn same(&self, a: &[u16], b: &[u16]) -> bool {
        a.len() == b.len()
            && a.iter()
                .zip(b)
                .all(|(x, y)| lower(&self.cm, *x) == lower(&self.cm, *y))
    }
    /// `find_atom` (global table): Ok(atom) or Err(status)
    fn find_atom(&self, name: &[u16]) -> Result<u32, u32> {
        if name.is_empty() {
            return Err(0xc000_0033);
        }
        if name.len() > 255 {
            return Err(0xc000_000d);
        }
        if name[0] == b'#' as u16 {
            let mut ret = 0u32;
            let mut ok = true;
            for &d in &name[1..] {
                if !(b'0' as u16..=b'9' as u16).contains(&d) {
                    ok = false;
                    break;
                }
                ret = ret * 10 + (d - b'0' as u16) as u32;
                if ret >= 0xc000 {
                    ok = false;
                    break;
                }
            }
            if ok && ret != 0 {
                return Ok(ret);
            }
        }
        for (i, a) in self.atoms.iter().enumerate() {
            if let Some((n, _)) = a
                && self.same(n, name)
            {
                return Ok(0xc000 + i as u32);
            }
        }
        Err(STATUS_OBJECT_NAME_NOT_FOUND)
    }
    /// `add_atom`: (atom, table changed)
    fn add_atom(&mut self, name: &[u16]) -> (u32, bool) {
        if let Ok(a) = self.find_atom(name) {
            if a >= 0xc000 {
                self.atoms[(a - 0xc000) as usize].as_mut().unwrap().1 += 1;
            }
            return (a, false);
        }
        let i = (1..self.atoms.len())
            .find(|&i| self.atoms[i].is_none())
            .unwrap_or_else(|| {
                self.atoms.push(None);
                self.atoms.len() - 1
            });
        self.atoms[i] = Some((name.to_vec(), 1));
        (0xc000 + i as u32, true)
    }
    /// `release_atom` / `delete_atom`: table changed?
    fn release_atom(&mut self, atom: u32) -> bool {
        if atom < 0xc000 {
            return false;
        }
        let i = (atom - 0xc000) as usize;
        let Some(Some((_, c))) = self.atoms.get_mut(i) else {
            return false;
        };
        *c -= 1;
        if *c == 0 {
            self.atoms[i] = None;
            return true;
        }
        false
    }
    /// `get_window_property`: (status, data)
    fn get_prop(&self, h: u32, atom: u32, name: &[u16]) -> Option<(u32, u64)> {
        let w = self.win(h)?;
        let atom = if !name.is_empty() {
            match self.find_atom(name) {
                Ok(a) => a,
                Err(e) => return Some((e, 0)),
            }
        } else {
            atom
        };
        if atom == 0 {
            return Some((0, 0));
        }
        Some((
            0,
            w.props
                .iter()
                .find(|p| p.0 != 0 && p.1 == atom)
                .map_or(0, |p| p.2),
        ))
    }
    fn run_here(h: &Hook, pid: u32, tid: u32) -> bool {
        !((h.pid != 0 && h.pid != pid)
            || (h.flags & WINEVENT_SKIPOWNPROCESS != 0 && h.pid == pid)
            || (h.tid != 0 && h.tid != tid)
            || (h.flags & WINEVENT_SKIPOWNTHREAD != 0 && h.tid == tid))
    }
    /// first valid hook of `ids` (and whether the server would post an out-of-context event)
    fn first_valid(&self, ids: &[u32], pid: u32, tid: u32, event: i32) -> (Option<u32>, bool) {
        let mut posted = false;
        for id in ids {
            let h = &self.hooks[id];
            if h.proc_ != 0 && Self::run_here(h, pid, tid) && event >= h.evmin && event <= h.evmax {
                if h.flags & WINEVENT_INCONTEXT != 0 {
                    return (Some(*id), posted);
                }
                posted = true;
            }
        }
        (None, posted)
    }
    fn chain(&self, t: Option<u32>, index: usize) -> Vec<u32> {
        self.chains.get(&(t, index)).cloned().unwrap_or_default()
    }
    fn has_table(&self, t: Option<u32>) -> bool {
        match t {
            None => self.global_table,
            Some(tid) => self.queue_tables.contains(&tid),
        }
    }
    /// `get_hook_info`: (found hook or none, posted)
    fn hook_info(
        &self,
        pid: u32,
        tid: u32,
        h: u32,
        next: bool,
        event: i32,
    ) -> Option<(Option<u32>, bool)> {
        let id = self.hook_by_handle(h)?;
        let hk = &self.hooks[&id];
        if hk.tid != 0 && hk.tid != tid {
            return None; // error
        }
        if !next {
            return Some((Some(id), false));
        }
        let ch = self.chain(hk.table, hk.index);
        let pos = ch.iter().position(|x| *x == id).unwrap();
        let (f, posted) = self.first_valid(&ch[pos + 1..], pid, tid, event);
        if f.is_some() || hk.table.is_none() || !self.global_table {
            return Some((f, posted));
        }
        let (g, p2) = self.first_valid(&self.chain(None, hk.index), pid, tid, event);
        Some((g, posted || p2))
    }
    /// `start_hook_chain` lookup: (hook, posted)
    fn hook_start(&self, pid: u32, tid: u32, index: usize, event: i32) -> (Option<u32>, bool) {
        let (f, p) = if self.has_table(Some(tid)) {
            self.first_valid(&self.chain(Some(tid), index), pid, tid, event)
        } else {
            (None, false)
        };
        if f.is_some() {
            return (f, p);
        }
        let (g, p2) = if self.global_table {
            self.first_valid(&self.chain(None, index), pid, tid, event)
        } else {
            (None, false)
        };
        (g, p || p2)
    }
}

struct World {
    m: Model,
    w: Writer,
    r: Reader,
    rng: Rng,
    /// per thread: started chains (index, counted in process)
    stacks: BTreeMap<u32, Vec<(usize, bool)>>,
    served: [u64; 6],
    asked: [u64; 6],
    /// K9d: WinEvent starts served (no hook, a hook)
    winevent_served: [u64; 2],
}

impl World {
    fn tid_pid(&mut self) -> (u32, u32) {
        let (t, p) = THREADS[self.rng.below(THREADS.len())];
        (t, p)
    }
    // ---- the server's publishing (what patch 0049 does after a read it served itself)
    fn publish_props(&mut self, h: u32) {
        let Some(i) = self.m.entry(h) else { return };
        let Some(Obj::Win(win)) = self.m.handles[i].1.clone() else {
            return;
        };
        let props: Vec<PropIn> = win
            .props
            .iter()
            .filter(|p| p.0 != 0)
            .map(|p| PropIn {
                data: p.2,
                atom: p.1,
                type_: p.0 as u32,
            })
            .collect();
        self.w.publish_props(win.full, &props);
    }
    fn publish_atoms(&mut self) {
        let names: Vec<(u32, Vec<u8>)> = self
            .m
            .atoms
            .iter()
            .enumerate()
            .filter_map(|(i, a)| a.as_ref().map(|(n, _)| (0xc000 + i as u32, bytes(n))))
            .collect();
        let atoms: Vec<AtomIn> = names
            .iter()
            .map(|(a, n)| AtomIn {
                name: n.as_ptr(),
                atom: *a,
                len: n.len() as u32,
            })
            .collect();
        // SAFETY: valid entries.
        unsafe { self.w.publish_atoms(&atoms) };
    }
    fn publish_hooks(&mut self, tid: u32) {
        // patch 0049's vmm_publish_hooks: a current record is kept
        if self.w.has_current_hooks(tid) {
            return;
        }
        let mut list = vec![];
        for (t, table) in [(0u16, Some(tid)), (1u16, None)] {
            if !self.m.has_table(table) {
                continue;
            }
            for x in 0..NB_HOOKS {
                for id in self.m.chain(table, x) {
                    list.push((t, self.m.hooks[&id].clone()));
                }
            }
        }
        let mods: Vec<Vec<u8>> = list.iter().map(|(_, h)| bytes(&h.module)).collect();
        let hooks: Vec<HookIn> = list
            .iter()
            .zip(&mods)
            .map(|((t, h), m)| HookIn {
                proc_: h.proc_,
                module: m.as_ptr(),
                handle: h.handle,
                pid: h.pid,
                tid: h.tid,
                flags: h.flags,
                event_min: h.evmin,
                event_max: h.evmax,
                unicode: h.unicode,
                module_len: m.len() as u32,
                table: *t,
                index: h.index as u16,
                pad: 0,
            })
            .collect();
        let flags = (self.m.has_table(Some(tid)) as u32) * HF_QUEUE
            + (self.m.global_table as u32) * HF_GLOBAL;
        // SAFETY: valid entries.
        unsafe { self.w.publish_hooks(tid, &hooks, flags) };
    }

    // ---- changes, with the server's invalidation rules
    fn create_window(&mut self) {
        let h = self.m.alloc(Obj::Win(Win::default()));
        let i = self.m.entry(h).unwrap();
        if let Some(Obj::Win(w)) = &mut self.m.handles[i].1 {
            w.full = h;
        }
    }
    fn some_window(&mut self) -> Option<u32> {
        let wins: Vec<u32> = self
            .m
            .handles
            .iter()
            .filter_map(|(_, o)| match o {
                Some(Obj::Win(w)) => Some(w.full),
                _ => None,
            })
            .collect();
        (!wins.is_empty()).then(|| wins[self.rng.below(wins.len())])
    }
    fn some_name(&mut self) -> Vec<u16> {
        let names = [
            "Alpha",
            "ALPHA",
            "beta",
            "Gamma",
            "CC32SubclassInfo",
            "#12",
            "#0",
            "#49152",
            "Ωmega",
            "ωMEGA",
            "x",
        ];
        u16s(names[self.rng.below(names.len())])
    }
    fn set_prop(&mut self) {
        let Some(h) = self.some_window() else { return };
        let data = self.rng.next();
        let (atom, ty) = if self.rng.below(2) == 0 {
            let n = self.some_name();
            let (a, changed) = self.m.add_atom(&n);
            if changed {
                self.w.invalidate(key_of(KIND_ATOMS, 0));
            }
            (a, PROP_TYPE_STRING as u16)
        } else {
            (
                [3u32, 7, 0xc000 + self.rng.below(6) as u32][self.rng.below(3)],
                PROP_TYPE_ATOM as u16,
            )
        };
        // set_property
        let i = self.m.entry(h).unwrap();
        let mut grabbed = false;
        let mut table_changed = false;
        if let Some(Obj::Win(w)) = self.m.handles[i].1.clone() {
            let mut w = w;
            let mut free = None;
            let mut done = false;
            for (k, p) in w.props.iter_mut().enumerate() {
                if p.0 == 0 {
                    free = Some(k);
                    continue;
                }
                if p.1 == atom {
                    p.0 = ty;
                    p.2 = data;
                    done = true;
                    break;
                }
            }
            if !done {
                // grab_atom
                let ok = atom < 0xc000
                    || self
                        .m
                        .atoms
                        .get((atom - 0xc000) as usize)
                        .is_some_and(|a| a.is_some());
                if ok {
                    if atom >= 0xc000 {
                        self.m.atoms[(atom - 0xc000) as usize].as_mut().unwrap().1 += 1;
                    }
                    grabbed = true;
                    match free {
                        Some(k) => w.props[k] = (ty, atom, data),
                        None => w.props.push((ty, atom, data)),
                    }
                }
            }
            self.m.handles[i].1 = Some(Obj::Win(w));
        }
        let _ = grabbed;
        if ty == PROP_TYPE_STRING as u16 {
            table_changed |= self.m.release_atom(atom); // the request's own add_atom
        }
        if table_changed {
            self.w.invalidate(key_of(KIND_ATOMS, 0));
        }
        self.w
            .invalidate(key_of(KIND_PROPS, handle_index(h).unwrap()));
    }
    fn remove_prop(&mut self) {
        let Some(h) = self.some_window() else { return };
        let i = self.m.entry(h).unwrap();
        let Some(Obj::Win(mut w)) = self.m.handles[i].1.clone() else {
            return;
        };
        let live: Vec<usize> = (0..w.props.len()).filter(|&k| w.props[k].0 != 0).collect();
        if live.is_empty() {
            return;
        }
        let k = live[self.rng.below(live.len())];
        let atom = w.props[k].1;
        w.props[k].0 = 0;
        self.m.handles[i].1 = Some(Obj::Win(w));
        if self.m.release_atom(atom) {
            self.w.invalidate(key_of(KIND_ATOMS, 0));
        }
        self.w
            .invalidate(key_of(KIND_PROPS, handle_index(h).unwrap()));
    }
    fn destroy_window(&mut self) {
        let Some(h) = self.some_window() else { return };
        let i = self.m.entry(h).unwrap();
        let Some(Obj::Win(w)) = self.m.handles[i].1.clone() else {
            return;
        };
        let mut changed = false;
        for p in &w.props {
            if p.0 != 0 {
                changed |= self.m.release_atom(p.1);
            }
        }
        if changed {
            self.w.invalidate(key_of(KIND_ATOMS, 0));
        }
        self.m.release(i);
        self.w.invalidate(key_of(KIND_PROPS, i as u32));
    }
    fn global_atom(&mut self) {
        let n = self.some_name();
        if self.rng.below(2) == 0 {
            if self.m.add_atom(&n).1 {
                self.w.invalidate(key_of(KIND_ATOMS, 0));
            }
        } else if let Ok(a) = self.m.find_atom(&n)
            && self.m.release_atom(a)
        {
            self.w.invalidate(key_of(KIND_ATOMS, 0));
        }
    }
    fn hook_changed(&mut self, table: Option<u32>) {
        match table {
            None => self.w.hooks_all_changed(),
            Some(t) => self.w.invalidate(key_of(KIND_HOOKS, t)),
        }
    }
    fn add_hook(&mut self) {
        let (tid, pid) = self.tid_pid();
        let global = self.rng.below(3) == 0;
        let index = [0usize, 2, 5, 5, 5, 8, 14, 15, 16][self.rng.below(9)];
        let table = if global { None } else { Some(tid) };
        let flags = if index == 16 && self.rng.below(2) == 0 {
            [0, WINEVENT_SKIPOWNPROCESS, WINEVENT_SKIPOWNTHREAD][self.rng.below(3)]
        } else {
            WINEVENT_INCONTEXT
                | if self.rng.below(8) == 0 {
                    [WINEVENT_SKIPOWNTHREAD, WINEVENT_SKIPOWNPROCESS][self.rng.below(2)]
                } else {
                    0
                }
        };
        let id = self.m.next_hook;
        self.m.next_hook += 1;
        let handle = self.m.alloc(Obj::Hook(id));
        let module = if self.rng.below(2) == 0 {
            u16s("C:\\windows\\hookdll.dll")
        } else {
            vec![]
        };
        let (evmin, evmax) = if index == 16 {
            [(0x8000, 0x80ff), (0x8001, 0x8001), (-1, 0x7fffffff)][self.rng.below(3)]
        } else {
            (-1, 0x7fffffff)
        };
        let hk = Hook {
            handle,
            proc_: 0x1000 + id as u64,
            pid: if global && self.rng.below(2) == 0 {
                pid
            } else {
                0
            },
            tid: if global { 0 } else { tid },
            flags,
            evmin,
            evmax,
            unicode: self.rng.below(2) as u32,
            module,
            index,
            table,
        };
        self.m.hooks.insert(id, hk);
        if global {
            self.m.global_table = true;
        } else if !self.m.queue_tables.contains(&tid) {
            self.m.queue_tables.push(tid);
        }
        self.m
            .chains
            .entry((table, index))
            .or_default()
            .insert(0, id);
        self.hook_changed(table);
    }
    /// chain (table, index) in use: server counts plus the client-counted chains
    fn in_use(&self, table: Option<u32>, index: usize) -> bool {
        let server = *self.m.counts.get(&(table, index)).unwrap_or(&0);
        let local: u32 = match table {
            Some(t) => self.w.local_chains(t, index),
            None => THREADS
                .iter()
                .map(|(t, _)| self.w.local_chains(*t, index))
                .sum(),
        };
        server + local > 0
    }
    fn free_hook(&mut self, id: u32) {
        let h = self.m.hooks.remove(&id).unwrap();
        self.m
            .chains
            .get_mut(&(h.table, h.index))
            .unwrap()
            .retain(|x| *x != id);
        let i = self.m.entry(h.handle).unwrap();
        self.m.release(i);
        self.w.invalidate(key_of(KIND_PROPS, i as u32)); // free_user_entry
        self.hook_changed(h.table);
    }
    fn remove_hook(&mut self) {
        let live: Vec<u32> = self
            .m
            .hooks
            .iter()
            .filter(|(_, h)| h.proc_ != 0)
            .map(|(k, _)| *k)
            .collect();
        if live.is_empty() {
            return;
        }
        let id = live[self.rng.below(live.len())];
        let (table, index) = (self.m.hooks[&id].table, self.m.hooks[&id].index);
        // the record goes first, then the in-use check (patch 0049's order)
        self.hook_changed(table);
        if self.in_use(table, index) {
            self.m.hooks.get_mut(&id).unwrap().proc_ = 0;
        } else {
            self.free_hook(id);
        }
    }
    /// `release_hook_chain` without the decrement: free the chain's dead hooks if unused
    fn free_dead(&mut self, table: Option<u32>, index: usize) {
        if self.in_use(table, index) {
            return;
        }
        let dead: Vec<u32> = self
            .m
            .chain(table, index)
            .into_iter()
            .filter(|id| self.m.hooks[id].proc_ == 0)
            .collect();
        for id in dead {
            self.free_hook(id);
        }
    }
    fn server_start(&mut self, tid: u32, pid: u32, index: usize) -> bool {
        let (f, _) = self.m.hook_start(pid, tid, index, -1);
        if f.is_none() {
            return false;
        }
        for t in [Some(tid), None] {
            if self.m.has_table(t) {
                *self.m.counts.entry((t, index)).or_default() += 1;
            }
        }
        true
    }
    fn server_finish(&mut self, tid: u32, index: usize) {
        for t in [Some(tid), None] {
            if self.m.has_table(t) {
                // a table created after the start has no count: the server's error, no change
                let c = self.m.counts.entry((t, index)).or_default();
                *c = c.saturating_sub(1);
                self.free_dead(t, index);
            }
        }
    }
    fn server_local_finish(&mut self, tid: u32, index: usize) {
        for t in [Some(tid), None] {
            if self.m.has_table(t) {
                self.free_dead(t, index);
            }
        }
    }

    // ---- reads: served answers must be the model's
    fn read_prop(&mut self) {
        let h = match self.some_window() {
            Some(h) if self.rng.below(8) != 0 => {
                // sometimes a truncated or wildcard generation
                match self.rng.below(4) {
                    0 => h & 0xffff,
                    1 => (h & 0xffff) | 0xffff_0000,
                    _ => h,
                }
            }
            _ => 0x20 + 2 * self.rng.below(40) as u32 + ((self.rng.below(3) as u32) << 16),
        };
        let by_name = self.rng.below(2) == 0;
        let name = if by_name { self.some_name() } else { vec![] };
        let atom = [3u32, 7, 0, 0xc000 + self.rng.below(6) as u32][self.rng.below(4)];
        let nb = bytes(&name);
        let mut c = UserCall::new(OP_GET_PROP);
        c.handle = h;
        c.atom = atom;
        c.name = nb.as_ptr();
        c.namelen = nb.len() as u32;
        let want = self.m.get_prop(h, atom, &name);
        self.asked[0] += 1;
        if self.r.serve(&mut c) {
            self.served[0] += 1;
            let want = want.expect("served a property of a handle the server rejects");
            assert_eq!(
                (c.error, c.r_data),
                want,
                "GetProp {h:#x} {name:?} atom {atom:#x}"
            );
        } else {
            self.publish_props(h);
            if by_name && !self.w.has(key_of(KIND_ATOMS, 0)) {
                self.publish_atoms();
            }
        }
    }
    /// K9b: `find_atom` from the atoms record must be the model's (or a miss, which republishes as the
    /// server's handler does)
    fn read_find_atom(&mut self) {
        let mut name = self.some_name();
        match self.rng.below(10) {
            0 => name.clear(),
            1 => name = vec![b'x' as u16; 256],
            2 => name = vec![b'y' as u16; 255],
            _ => {}
        }
        let mut nb = bytes(&name);
        if self.rng.below(8) == 0 {
            nb.push(0x41); // an odd byte count: cut to whole characters
        }
        let mut c = UserCall::new(OP_FIND_ATOM);
        c.name = nb.as_ptr();
        c.namelen = nb.len() as u32;
        let want = self.m.find_atom(&name);
        self.asked[5] += 1;
        if self.r.serve(&mut c) {
            self.served[5] += 1;
            assert!(
                !name.is_empty() && name.len() <= 255,
                "served {name:?}: the server's status"
            );
            match want {
                Ok(a) => assert_eq!((c.error, c.r_data), (0, a as u64), "find_atom {name:?}"),
                Err(e) => assert_eq!(c.error, e, "find_atom {name:?}"),
            }
        } else if !self.w.has(key_of(KIND_ATOMS, 0)) {
            self.publish_atoms();
        }
    }
    fn read_props(&mut self) {
        let Some(h) = self.some_window() else { return };
        let max = [0u32, 16, 40, 64, 1024][self.rng.below(5)];
        let mut buf = vec![0xaau8; max as usize];
        let mut c = UserCall::new(OP_GET_PROPS);
        c.handle = h;
        c.reply = buf.as_mut_ptr();
        c.reply_max = max;
        self.asked[1] += 1;
        if self.r.serve(&mut c) {
            self.served[1] += 1;
            let w = self.m.win(h).unwrap();
            let live: Vec<_> = w.props.iter().filter(|p| p.0 != 0).collect();
            assert_eq!(c.r_total as usize, live.len());
            let n = live.len().min(max as usize / 16);
            assert_eq!(c.reply_size as usize, n * 16);
            for (k, p) in live.iter().take(n).enumerate() {
                let e = &buf[k * 16..k * 16 + 16];
                assert_eq!(u32::from_le_bytes(e[0..4].try_into().unwrap()), p.1);
                assert_eq!(
                    u32::from_le_bytes(e[4..8].try_into().unwrap()),
                    (p.0 == PROP_TYPE_STRING as u16) as u32
                );
                assert_eq!(u64::from_le_bytes(e[8..16].try_into().unwrap()), p.2);
            }
        } else {
            self.publish_props(h);
        }
    }
    fn check_hook_reply(&self, c: &UserCall, buf: &[u8], hook: Option<u32>, truncate: bool) {
        match hook {
            None => {
                assert_eq!(
                    (c.r_handle, c.r_proc, c.r_unicode, c.reply_size),
                    (0, 0, 0, 0)
                );
            }
            Some(id) => {
                let h = &self.m.hooks[&id];
                assert_eq!(c.r_handle, h.handle);
                assert_eq!(c.r_proc, h.proc_);
                assert_eq!(c.r_unicode, h.unicode as i32);
                assert_eq!((c.r_pid, c.r_tid), (0, 0));
                let m = bytes(&h.module);
                let n = if truncate {
                    m.len().min(c.reply_max as usize)
                } else {
                    m.len()
                };
                assert_eq!(c.reply_size as usize, n);
                assert_eq!(&buf[..n], &m[..n]);
            }
        }
    }
    /// K9d: a WinEvent event: in or out of the hooks' ranges (EVENT_MIN is the one other hooks get)
    fn winevent(&mut self) -> i32 {
        [-1, 0x8000, 0x8001, 0x80ff, 0x8100][self.rng.below(5)]
    }
    fn event_for(&mut self, handle: u32) -> i32 {
        match self.m.hook_by_handle(handle) {
            Some(id) if self.m.hooks[&id].index == 16 => self.winevent(),
            _ => -1,
        }
    }
    fn read_hook_info(&mut self) {
        let (tid, pid) = self.tid_pid();
        let handles: Vec<u32> = self.m.hooks.values().map(|h| h.handle).collect();
        if handles.is_empty() {
            return;
        }
        let h = handles[self.rng.below(handles.len())];
        let next = self.rng.below(4) != 0;
        let mut buf = vec![0u8; 520];
        let mut c = UserCall::new(OP_HOOK_INFO);
        c.handle = h;
        c.get_next = next as i32;
        c.event = self.event_for(h);
        c.tid = tid;
        c.pid = pid;
        c.reply = buf.as_mut_ptr();
        c.reply_max = [518u32, 10, 0][self.rng.below(3)];
        let want = self.m.hook_info(pid, tid, h, next, c.event);
        self.asked[2] += 1;
        if self.r.serve(&mut c) {
            self.served[2] += 1;
            let (hook, posted) = want.expect("served hook info the server rejects");
            assert!(!posted, "served a walk that posts an out-of-context event");
            if let Some(id) = hook {
                assert_eq!(c.r_id, self.m.hooks[&id].index as i32 + WH_MINHOOK);
            }
            self.check_hook_reply(&c, &buf, hook, true);
        } else {
            self.publish_hooks(tid);
        }
    }
    fn start_chain(&mut self) {
        let (tid, pid) = self.tid_pid();
        let index = [0usize, 2, 5, 5, 5, 8, 14, 15, 16][self.rng.below(9)];
        let mut buf = vec![0u8; 520];
        let mut c = UserCall::new(OP_HOOK_START);
        c.id = index as i32 + WH_MINHOOK;
        c.event = if index == 16 { self.winevent() } else { -1 };
        c.tid = tid;
        c.pid = pid;
        c.reply = buf.as_mut_ptr();
        c.reply_max = 518;
        let (want, posted) = self.m.hook_start(pid, tid, index, c.event);
        self.asked[3] += 1;
        if self.r.serve(&mut c) {
            self.served[3] += 1;
            if index == 16 {
                self.winevent_served[usize::from(want.is_some())] += 1;
            }
            assert!(!posted, "served a start that posts an out-of-context event");
            self.check_hook_reply(&c, &buf, want, false);
            assert_eq!(c.local == 1, want.is_some());
            if c.local == 1 {
                self.stacks.entry(tid).or_default().push((index, true));
            }
        } else {
            if self.server_start(tid, pid, index) {
                self.stacks.entry(tid).or_default().push((index, false));
            }
            self.publish_hooks(tid);
        }
    }
    fn finish_chain(&mut self) {
        let (tid, _) = self.tid_pid();
        let Some((index, local)) = self.stacks.get_mut(&tid).and_then(|s| s.pop()) else {
            return;
        };
        self.asked[4] += 1;
        if local {
            if self.r.hook_finish(tid, index) {
                self.server_local_finish(tid, index);
            } else {
                self.served[4] += 1;
                // nothing left to free: the model agrees
                for t in [Some(tid), None] {
                    if !self.in_use(t, index) {
                        assert!(
                            self.m
                                .chain(t, index)
                                .iter()
                                .all(|id| self.m.hooks[id].proc_ != 0)
                        );
                    }
                }
            }
        } else {
            self.server_finish(tid, index);
        }
    }
}

fn world(seed: u64, map: &Mapping, rw: &Mapping) -> World {
    let cm = casemap();
    // SAFETY: fresh mappings.
    let w = unsafe { Writer::init(map.0, TOTAL_SIZE, rw.0, RW_SIZE, 7, &cm, 1) }.unwrap();
    let r = Reader::new(
        View {
            base: map.0,
            size: TOTAL_SIZE,
        },
        View {
            base: rw.0,
            size: RW_SIZE,
        },
        7,
    )
    .unwrap();
    let mut m = Model {
        cm,
        next_hook: 1,
        ..Default::default()
    };
    m.atoms.push(None); // 0xc000 reserved
    m.add_atom(&u16s("CC32SubclassInfo"));
    World {
        m,
        w,
        r,
        rng: Rng(seed),
        stacks: BTreeMap::new(),
        served: [0; 6],
        asked: [0; 6],
        winevent_served: [0; 2],
    }
}

#[test]
fn mirror_matches_model() {
    let mut we = [0u64; 2]; // K9d: WinEvent starts served (no hook, a hook), all seeds
    for seed in [1u64, 2, 3, 0x5eed, 0xdead_beef, 42] {
        let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
        let mut wd = world(seed, &map, &rw);
        wd.w.view()
            .a32(H_FEATURES)
            .store(FEAT_ATOMS | FEAT_WINEVENT, Ordering::Release);
        for _ in 0..12 {
            wd.create_window();
        }
        for _ in 0..8000 {
            match wd.rng.below(26) {
                0 => wd.create_window(),
                1 => wd.destroy_window(),
                2..=4 => wd.set_prop(),
                5 => wd.remove_prop(),
                6 => wd.global_atom(),
                7 => wd.add_hook(),
                8 => wd.remove_hook(),
                9..=12 => wd.read_prop(),
                13 => wd.read_props(),
                14..=16 => wd.read_hook_info(),
                17..=19 => wd.start_chain(),
                24 | 25 => wd.read_find_atom(),
                _ => wd.finish_chain(),
            }
        }
        // finish every started chain; then nothing dead may remain
        let tids: Vec<u32> = wd.stacks.keys().copied().collect();
        for t in tids {
            while let Some((index, local)) = wd.stacks.get_mut(&t).unwrap().pop() {
                if local {
                    if wd.r.hook_finish(t, index) {
                        wd.server_local_finish(t, index);
                    }
                } else {
                    wd.server_finish(t, index);
                }
            }
        }
        assert!(
            wd.m.hooks.values().all(|h| h.proc_ != 0),
            "seed {seed}: a dead hook outlived its chains"
        );
        for (t, _) in THREADS {
            for x in 0..NB_HOOKS {
                assert_eq!(wd.w.local_chains(t, x), 0);
            }
        }
        we[0] += wd.winevent_served[0];
        we[1] += wd.winevent_served[1];
        for k in [0, 1, 2, 3, 5] {
            assert!(
                wd.served[k] * 8 > wd.asked[k],
                "seed {seed}: op {k} served {} of {}",
                wd.served[k],
                wd.asked[k]
            );
        }
    }
    assert!(we[0] > 0 && we[1] > 0, "WinEvent starts served {we:?}");
}

#[test]
fn removed_hook_in_a_local_chain_stays_until_the_chain_ends() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(9, &map, &rw);
    let (tid, pid) = THREADS[0];
    // one thread hook, WH_CALLWNDPROC (index 5), published
    let id = wd.m.next_hook;
    wd.m.next_hook += 1;
    let handle = wd.m.alloc(Obj::Hook(id));
    wd.m.hooks.insert(
        id,
        Hook {
            handle,
            proc_: 0x4000,
            pid: 0,
            tid,
            flags: WINEVENT_INCONTEXT,
            evmin: -1,
            evmax: i32::MAX,
            unicode: 1,
            module: vec![],
            index: 5,
            table: Some(tid),
        },
    );
    wd.m.queue_tables.push(tid);
    wd.m.chains.insert((Some(tid), 5), vec![id]);
    wd.publish_hooks(tid);
    let mut buf = [0u8; 16];
    let mut c = UserCall::new(OP_HOOK_START);
    (c.id, c.event, c.tid, c.pid, c.reply, c.reply_max) = (4, -1, tid, pid, buf.as_mut_ptr(), 16);
    assert!(wd.r.serve(&mut c) && c.local == 1 && c.r_handle == handle);
    assert_eq!(wd.w.local_chains(tid, 5), 1);
    // the hook procedure unhooks itself: the server must keep it (dead) while the chain runs
    wd.hook_changed(Some(tid));
    assert!(wd.in_use(Some(tid), 5));
    wd.m.hooks.get_mut(&id).unwrap().proc_ = 0;
    // CallNextHookEx from it: a miss (record dropped), the server answers; then published
    let mut c2 = UserCall::new(OP_HOOK_INFO);
    (c2.handle, c2.get_next, c2.event, c2.tid, c2.pid) = (handle, 1, -1, tid, pid);
    assert!(!wd.r.serve(&mut c2));
    wd.publish_hooks(tid);
    assert!(wd.r.serve(&mut c2) && c2.r_handle == 0, "no next hook");
    // the chain ends: the server must be told, and then frees the hook
    assert!(wd.r.hook_finish(tid, 5));
    assert_eq!(wd.w.local_chains(tid, 5), 0);
    wd.server_local_finish(tid, 5);
    assert!(wd.m.hooks.is_empty());
    // a new start finds nothing (record dropped by the free, republished)
    wd.publish_hooks(tid);
    let mut c3 = UserCall::new(OP_HOOK_START);
    (c3.id, c3.event, c3.tid, c3.pid) = (4, -1, tid, pid);
    assert!(wd.r.serve(&mut c3) && c3.local == 0 && c3.r_proc == 0);
    assert_eq!(wd.w.local_chains(tid, 5), 0);
}

#[test]
fn hook_generation_and_thread_reset() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(11, &map, &rw);
    let (tid, pid) = THREADS[1];
    wd.publish_hooks(tid);
    let mut c = UserCall::new(OP_HOOK_START);
    (c.id, c.event, c.tid, c.pid) = (4, -1, tid, pid);
    assert!(wd.r.serve(&mut c) && c.local == 0);
    wd.w.hooks_all_changed();
    assert!(
        !wd.r.serve(&mut c),
        "a global hook change makes every hook record stale"
    );
    wd.publish_hooks(tid);
    assert!(wd.r.serve(&mut c));
    wd.w.thread_reset(tid);
    assert!(!wd.r.serve(&mut c), "a thread's end drops its record");
    // ids without a slot or never served
    let mut c4 = UserCall::new(OP_HOOK_START);
    (c4.id, c4.event, c4.tid, c4.pid) = (WH_WINEVENT, 0x8001, tid, pid);
    wd.publish_hooks(tid);
    assert!(!wd.r.serve(&mut c4), "no FEAT_WINEVENT: the request path");
    wd.w.view()
        .a32(H_FEATURES)
        .store(FEAT_WINEVENT, Ordering::Release);
    assert!(
        wd.r.serve(&mut c4) && c4.local == 0,
        "FEAT_WINEVENT: no hook, served"
    );
    wd.w.view().a32(H_FEATURES).store(0, Ordering::Release);
    c4.id = WH_KEYBOARD_LL;
    assert!(!wd.r.serve(&mut c4));
    c4.id = 4;
    c4.tid = (RW_SLOTS as u32) << 2;
    assert!(!wd.r.serve(&mut c4), "a thread id beyond the slots");
}

#[test]
fn property_names_compare_like_the_server() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(12, &map, &rw);
    wd.create_window();
    let h = wd.some_window().unwrap();
    let (a, _) = wd.m.add_atom(&u16s("Straße-Ж"));
    let i = wd.m.entry(h).unwrap();
    if let Some(Obj::Win(w)) = &mut wd.m.handles[i].1 {
        w.props.push((PROP_TYPE_STRING as u16, a, 99));
    }
    wd.publish_props(h);
    wd.publish_atoms();
    for (name, want) in [
        ("STRASSE-Ж", None),
        ("straße-ж", Some((0, 99))),
        ("STRAßE-Ж", Some((0, 99))),
        ("CC32SUBCLASSINFO", Some((0, 0))),
        ("nope", Some((STATUS_OBJECT_NAME_NOT_FOUND, 0))),
    ] {
        let nb = bytes(&u16s(name));
        let mut c = UserCall::new(OP_GET_PROP);
        (c.handle, c.name, c.namelen) = (h, nb.as_ptr(), nb.len() as u32);
        assert!(wd.r.serve(&mut c), "{name}");
        assert_eq!(
            Some((c.error, c.r_data)),
            want.or(Some((STATUS_OBJECT_NAME_NOT_FOUND, 0))),
            "{name}"
        );
    }
    // an odd byte count is cut to whole characters (get_req_unicode_str); one byte = no name
    let nb = bytes(&u16s("straße-ж"));
    let mut c = UserCall::new(OP_GET_PROP);
    (c.handle, c.name, c.namelen, c.atom) = (h, nb.as_ptr(), nb.len() as u32 + 1, 0);
    assert!(wd.r.serve(&mut c) && c.r_data == 99);
    (c.namelen, c.atom) = (1, a);
    assert!(wd.r.serve(&mut c) && c.r_data == 99);
}

#[test]
fn corrupt_mappings_are_misses() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(13, &map, &rw);
    for _ in 0..3 {
        wd.create_window();
    }
    for _ in 0..20 {
        wd.set_prop();
        wd.add_hook();
    }
    let wins: Vec<u32> = (0..3).filter_map(|_| wd.some_window()).collect();
    for &h in &wins {
        wd.publish_props(h);
    }
    wd.publish_atoms();
    for (t, _) in THREADS {
        wd.publish_hooks(t);
    }
    let used = wd.w.view().ld32(W_BUMP) as usize;
    let mut rng = Rng(99);
    let mut buf = [0u8; 600];
    for _ in 0..30_000 {
        let at = HEAP_OFF + rng.below(used.max(1));
        // SAFETY: inside the mapping.
        unsafe { *map.0.add(at) = rng.next() as u8 };
        let op = [OP_GET_PROP, OP_GET_PROPS, OP_HOOK_INFO, OP_HOOK_START][rng.below(4)];
        let nb = bytes(&u16s("Alpha"));
        let mut c = UserCall::new(op);
        c.handle = wins[rng.below(wins.len())];
        c.name = nb.as_ptr();
        c.namelen = if rng.below(2) == 0 {
            nb.len() as u32
        } else {
            0
        };
        c.atom = 7;
        c.reply = buf.as_mut_ptr();
        c.reply_max = buf.len() as u32;
        c.id = 4;
        c.event = -1;
        c.get_next = 1;
        (c.tid, c.pid) = THREADS[rng.below(4)];
        if wd.r.serve(&mut c) {
            assert!(c.reply_size <= c.reply_max);
            if c.local == 1 {
                let _ = wd.r.hook_finish(c.tid, 5);
            }
        }
    }
}

#[test]
fn find_atom_needs_the_feature() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(5, &map, &rw);
    wd.publish_atoms();
    let nb = bytes(&u16s("cc32subclassinfo"));
    let mut c = UserCall::new(OP_FIND_ATOM);
    (c.name, c.namelen) = (nb.as_ptr(), nb.len() as u32);
    assert!(!wd.r.serve(&mut c), "no FEAT_ATOMS: the request path");
    wd.w.view()
        .a32(H_FEATURES)
        .store(FEAT_ATOMS, Ordering::Release);
    assert!(
        wd.r.serve(&mut c) && c.error == 0 && c.r_data == 0xc001,
        "found, folded"
    );
    let nb = bytes(&u16s("#12"));
    (c.name, c.namelen) = (nb.as_ptr(), nb.len() as u32);
    assert!(
        wd.r.serve(&mut c) && c.error == 0 && c.r_data == 12,
        "an integer atom"
    );
    let nb = bytes(&u16s("nope"));
    (c.name, c.namelen) = (nb.as_ptr(), nb.len() as u32);
    assert!(wd.r.serve(&mut c) && c.error == STATUS_OBJECT_NAME_NOT_FOUND);
    wd.w.invalidate(key_of(KIND_ATOMS, 0));
    assert!(!wd.r.serve(&mut c), "a dropped record: the request path");
}

/// K9d (k9-server-trips.md §7): a WinEvent walk is served only up to an out-of-context hook,
/// which the server must post to its owner.
#[test]
fn winevent_walk_stops_at_an_out_of_context_hook() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(13, &map, &rw);
    wd.w.view()
        .a32(H_FEATURES)
        .store(FEAT_WINEVENT, Ordering::Release);
    let (tid, pid) = THREADS[0];
    // global chain WH_WINEVENT (index 16): in-context [0x8000, 0x80ff], then out-of-context [0x8001, 0x8001]
    let mut ids = vec![];
    for (flags, evmin, evmax) in [(WINEVENT_INCONTEXT, 0x8000, 0x80ff), (0, 0x8001, 0x8001)] {
        let id = wd.m.next_hook;
        wd.m.next_hook += 1;
        let handle = wd.m.alloc(Obj::Hook(id));
        wd.m.hooks.insert(
            id,
            Hook {
                handle,
                proc_: 0x5000 + id as u64,
                pid: 0,
                tid: 0,
                flags,
                evmin,
                evmax,
                unicode: 1,
                module: u16s("C:\\windows\\a11y.dll"),
                index: 16,
                table: None,
            },
        );
        ids.push((id, handle));
    }
    wd.m.global_table = true;
    wd.m.chains
        .insert((None, 16), ids.iter().map(|x| x.0).collect());
    wd.publish_hooks(tid);
    let mut buf = [0u8; 64];
    let start = |wd: &World, event: i32, buf: &mut [u8; 64]| {
        let mut c = UserCall::new(OP_HOOK_START);
        (c.id, c.event, c.tid, c.pid, c.reply, c.reply_max) =
            (WH_WINEVENT, event, tid, pid, buf.as_mut_ptr(), 64);
        (wd.r.serve(&mut c), c)
    };
    // event 0x8002: only the in-context hook matches; its next finds nothing
    let (ok, c) = start(&wd, 0x8002, &mut buf);
    assert!(ok && c.local == 1 && c.r_handle == ids[0].1);
    assert!(
        !wd.r.hook_finish(tid, 16),
        "nothing to free: the finish stays local"
    );
    let mut n = UserCall::new(OP_HOOK_INFO);
    (n.handle, n.get_next, n.event, n.tid, n.pid) = (ids[0].1, 1, 0x8002, tid, pid);
    assert!(wd.r.serve(&mut n) && n.r_handle == 0 && n.r_proc == 0);
    // event 0x8001: the next is out of context: the server walks it (and posts)
    n.event = 0x8001;
    assert!(!wd.r.serve(&mut n));
    // out-of-context first (chain reordered): the start itself goes to the server, uncounted
    wd.m.chains.insert((None, 16), vec![ids[1].0, ids[0].0]);
    wd.hook_changed(None);
    wd.publish_hooks(tid);
    let (ok, _) = start(&wd, 0x8001, &mut buf);
    assert!(!ok);
    assert_eq!(wd.w.local_chains(tid, 16), 0);
    // an event no hook takes: served, no hook
    let (ok, c) = start(&wd, 0x9000, &mut buf);
    assert!(ok && c.local == 0 && c.r_proc == 0);
}

/// K9d review: WINEVENT_SKIPOWNTHREAD and WINEVENT_SKIPOWNPROCESS hooks of the calling thread or
/// process are skipped by a served walk (as the server's `run_hook_in_thread`), others are not;
/// and the "H miss" description finds a hook by handle.
#[test]
fn winevent_walk_skips_own_thread_and_process() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(15, &map, &rw);
    wd.w.view()
        .a32(H_FEATURES)
        .store(FEAT_WINEVENT, Ordering::Release);
    let (tid, pid) = THREADS[0];
    // the server's set_hook records the setter's thread/process for SKIPOWN* (filters of
    // `run_hook_in_thread`): [skip own thread (ours), skip own process (ours), skip own thread
    // with no thread recorded (runs), plain]
    let (mut ids, mut hids) = (vec![], vec![]);
    for (flags, htid, hpid) in [
        (WINEVENT_SKIPOWNTHREAD, tid, 0),
        (WINEVENT_SKIPOWNPROCESS, 0, pid),
        (WINEVENT_SKIPOWNTHREAD, 0, 0),
        (0, 0, pid),
    ] {
        let id = wd.m.next_hook;
        wd.m.next_hook += 1;
        let handle = wd.m.alloc(Obj::Hook(id));
        wd.m.hooks.insert(
            id,
            Hook {
                handle,
                proc_: 0x6000 + id as u64,
                pid: hpid,
                tid: htid,
                flags: flags | WINEVENT_INCONTEXT,
                evmin: 0,
                evmax: 0x7fff_ffff,
                unicode: 1,
                module: u16s("C:\\windows\\a11y.dll"),
                index: 16,
                table: None,
            },
        );
        ids.push(handle);
        hids.push(id);
    }
    wd.m.global_table = true;
    wd.m.chains.insert((None, 16), hids);
    wd.publish_hooks(tid);
    let mut buf = [0u8; 64];
    let mut c = UserCall::new(OP_HOOK_START);
    (c.id, c.event, c.tid, c.pid, c.reply, c.reply_max) =
        (WH_WINEVENT, 5, tid, pid, buf.as_mut_ptr(), 64);
    assert!(wd.r.serve(&mut c) && c.local == 1);
    assert_eq!(
        c.r_handle, ids[2],
        "own-thread and own-process skips passed over"
    );
    let mut n = UserCall::new(OP_HOOK_INFO);
    (n.handle, n.get_next, n.event, n.tid, n.pid) = (ids[2], 1, 5, tid, pid);
    assert!(wd.r.serve(&mut n) && n.r_handle == ids[3]);
    let _ = wd.r.hook_finish(tid, 16);
    // the miss description by handle (index unknown) names that hook's entry, index 16
    let mut out = [0u8; 512];
    let k = wd.r.hook_describe(tid, None, ids[3], &mut out);
    let text = core::str::from_utf8(&out[..k]).unwrap();
    assert!(text.contains("[i16 ") && text.ends_with(" ok"), "{text}");
    assert_eq!(text.matches("[i").count(), 1, "{text}");
}

/// K9d: a global hook change leaves the thread's record in the table but stale; the server
/// must see it as missing and publish again (it used to skip the publish for good).
#[test]
fn stale_hook_record_is_republished() {
    let (map, rw) = (mapping(TOTAL_SIZE), mapping(RW_SIZE));
    let mut wd = world(14, &map, &rw);
    let (tid, pid) = THREADS[2];
    wd.publish_hooks(tid);
    assert!(wd.w.has_current_hooks(tid));
    let mut c = UserCall::new(OP_HOOK_START);
    (c.id, c.event, c.tid, c.pid) = (3, -1, tid, pid); // WH_GETMESSAGE
    assert!(wd.r.serve(&mut c));
    wd.w.hooks_all_changed();
    assert!(
        wd.w.has(key_of(KIND_HOOKS, tid)),
        "the record is still in the table"
    );
    assert!(!wd.w.has_current_hooks(tid), "but of an old generation");
    assert!(!wd.r.serve(&mut c));
    wd.publish_hooks(tid);
    assert!(
        wd.w.has_current_hooks(tid) && wd.r.serve(&mut c),
        "republished, served again"
    );
}
