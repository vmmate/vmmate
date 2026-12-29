//! Invariant checker for any loader step sequence (ours, or a model of Wine's / Windows').
//!
//! The invariants are the loader-ordering rules VMMate guarantees (docs/designs/rust-loader.md):
//! - **Bind after map:** a module's imports are bound only once every dependency is mapped.
//! - **Visibility:** a module becomes visible (PEB lists, `GetModuleHandle`,
//!   `LdrGetDllHandle`) only after it *and everything it can reach* are bound, so code that finds
//!   it can call into it.
//! - **Init order:** `DllMain`/TLS callbacks run after the module is visible and after its
//!   dependencies are initialised (dependencies on a cycle excepted).
//! - **Hookable bootstrap (as Firefox's public launcher in mozilla-central,
//!   browser/app/winlauncher, requires):** every image mapping that in-process hooks can observe
//!   *outside* a public `LdrLoadDll` frame happens after the bootstrap set (kernel32 and its
//!   closure) is visible.

use crate::plan::{ModuleId, Step};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Violation {
    UnknownModule(Step),
    Twice(Step),
    BindBeforeDepMapped {
        module: ModuleId,
        dep: ModuleId,
    },
    /// Visible while its own imports are unbound.
    PublishUnbound {
        module: ModuleId,
    },
    /// Visible while a module it can reach is unbound.
    PublishClosureUnbound {
        module: ModuleId,
        unbound: ModuleId,
    },
    InitUnpublished {
        module: ModuleId,
    },
    InitBeforeDep {
        module: ModuleId,
        dep: ModuleId,
    },
    /// An observable mapping outside any load frame before the bootstrap set is ready.
    MapOutsideFrameBeforeBootstrap {
        module: ModuleId,
    },
    EntryBeforeInit {
        module: ModuleId,
    },
    UnbalancedFrame,
}

#[derive(Clone, Copy, Default)]
struct St {
    mapped: bool,
    bound: bool,
    published: bool,
    init: bool,
}

fn reaches(deps: &[Vec<ModuleId>], from: ModuleId, to: ModuleId) -> bool {
    let mut seen = vec![false; deps.len()];
    let mut stack = vec![from];
    while let Some(m) = stack.pop() {
        if m == to {
            return true;
        }
        if std::mem::replace(&mut seen[m as usize], true) {
            continue;
        }
        stack.extend(
            deps[m as usize]
                .iter()
                .copied()
                .filter(|&d| (d as usize) < deps.len()),
        );
    }
    false
}

/// The bootstrap set is ready when each member is visible and it and its closure are bound.
fn bootstrap_ready(deps: &[Vec<ModuleId>], st: &[St], bootstrap: &[ModuleId]) -> bool {
    let n = deps.len();
    let mut seen = vec![false; n];
    let mut stack: Vec<ModuleId> = Vec::new();
    for &b in bootstrap {
        if (b as usize) >= n || !st[b as usize].published {
            return false;
        }
        stack.push(b);
    }
    while let Some(m) = stack.pop() {
        if (m as usize) >= n || std::mem::replace(&mut seen[m as usize], true) {
            continue;
        }
        if !st[m as usize].bound {
            return false;
        }
        stack.extend_from_slice(&deps[m as usize]);
    }
    true
}

/// Check `steps` against the dependency graph `deps` (`deps[m]` = modules `m` imports from,
/// including forwarder targets). `main` is the process image (visible from the start: its base
/// is in the PEB anyway); `bootstrap` is the set that must be visible before unframed mappings.
pub fn check(
    deps: &[Vec<ModuleId>],
    main: Option<ModuleId>,
    bootstrap: &[ModuleId],
    steps: &[Step],
) -> Vec<Violation> {
    let n = deps.len();
    let mut st = vec![St::default(); n];
    let mut out = Vec::new();
    let mut frame = 0i64;
    let ok = |m: ModuleId| (m as usize) < n;
    for &step in steps {
        match step {
            Step::EnterLoadFrame => frame += 1,
            Step::LeaveLoadFrame => {
                frame -= 1;
                if frame < 0 {
                    out.push(Violation::UnbalancedFrame);
                    frame = 0;
                }
            }
            Step::Premapped(m) | Step::Map(m) => {
                if !ok(m) {
                    out.push(Violation::UnknownModule(step));
                    continue;
                }
                if st[m as usize].mapped {
                    out.push(Violation::Twice(step));
                }
                st[m as usize].mapped = true;
                if matches!(step, Step::Map(_))
                    && frame == 0
                    && !bootstrap_ready(deps, &st, bootstrap)
                {
                    out.push(Violation::MapOutsideFrameBeforeBootstrap { module: m });
                }
            }
            Step::Bind(m) => {
                if !ok(m) {
                    out.push(Violation::UnknownModule(step));
                    continue;
                }
                if st[m as usize].bound {
                    out.push(Violation::Twice(step));
                }
                for &d in &deps[m as usize] {
                    if ok(d) && !st[d as usize].mapped {
                        out.push(Violation::BindBeforeDepMapped { module: m, dep: d });
                    }
                }
                st[m as usize].bound = true;
            }
            Step::Publish(m) => {
                if !ok(m) {
                    out.push(Violation::UnknownModule(step));
                    continue;
                }
                if st[m as usize].published {
                    out.push(Violation::Twice(step));
                }
                if Some(m) != main {
                    if !st[m as usize].bound {
                        out.push(Violation::PublishUnbound { module: m });
                    } else {
                        let mut seen = vec![false; n];
                        let mut stack: Vec<ModuleId> = deps[m as usize].clone();
                        while let Some(d) = stack.pop() {
                            if !ok(d) || std::mem::replace(&mut seen[d as usize], true) {
                                continue;
                            }
                            if !st[d as usize].bound && Some(d) != main {
                                out.push(Violation::PublishClosureUnbound {
                                    module: m,
                                    unbound: d,
                                });
                                break;
                            }
                            stack.extend_from_slice(&deps[d as usize]);
                        }
                    }
                }
                st[m as usize].published = true;
            }
            Step::Init(m) => {
                if !ok(m) {
                    out.push(Violation::UnknownModule(step));
                    continue;
                }
                if st[m as usize].init {
                    out.push(Violation::Twice(step));
                }
                if !st[m as usize].published {
                    out.push(Violation::InitUnpublished { module: m });
                }
                for &d in &deps[m as usize] {
                    if ok(d) && d != m && !st[d as usize].init && !reaches(deps, d, m) {
                        out.push(Violation::InitBeforeDep { module: m, dep: d });
                    }
                }
                st[m as usize].init = true;
            }
            Step::RunEntry(m) => {
                if !ok(m) {
                    out.push(Violation::UnknownModule(step));
                    continue;
                }
                if !st[m as usize].init {
                    out.push(Violation::EntryBeforeInit { module: m });
                }
            }
        }
    }
    if frame != 0 {
        out.push(Violation::UnbalancedFrame);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_publish_before_bind_and_init_order() {
        // 0 = exe, 1 = a (imports 2), 2 = b
        let deps = vec![vec![1], vec![2], vec![]];
        let good = [
            Step::Premapped(0),
            Step::Publish(0),
            Step::Map(1),
            Step::Map(2),
            Step::Bind(2),
            Step::Bind(1),
            Step::Bind(0),
            Step::Publish(2),
            Step::Publish(1),
            Step::Init(2),
            Step::Init(1),
            Step::Init(0),
            Step::RunEntry(0),
        ];
        assert_eq!(check(&deps, Some(0), &[], &good), vec![]);
        let bad = [
            Step::Premapped(0),
            Step::Map(1),
            Step::Publish(1),
            Step::Map(2),
            Step::Init(1),
        ];
        let v = check(&deps, Some(0), &[], &bad);
        assert!(v.contains(&Violation::PublishUnbound { module: 1 }));
        assert!(v.contains(&Violation::InitBeforeDep { module: 1, dep: 2 }));
    }

    #[test]
    fn cycles_may_init_in_either_order() {
        let deps = vec![vec![1], vec![0]];
        let s = [
            Step::Map(0),
            Step::Map(1),
            Step::Bind(0),
            Step::Bind(1),
            Step::Publish(0),
            Step::Publish(1),
            Step::Init(1),
            Step::Init(0),
        ];
        let v = check(&deps, None, &[], &s);
        assert_eq!(v, vec![]);
    }
}
