//! Single runtime switch registry (docs/designs/switch-registry.md).
//!
//! Each registered switch is declared once here with its suffix (without the `VMMATE_` prefix),
//! its default mode, and whether Wine C code (`engine/**`) reads it. Readers call
//! `vmmate_switches::<IDENT>.on()` / `.value_in(...)` / `.value_kill_in(...)` using the fully
//! qualified path so `scripts/switch-plumbing.py` can track engine-side reads without string
//! literals.

/// How a switch behaves when evaluated as a boolean or raw value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Default {
    /// Enabled by default; disabled iff set to exactly `"0"`.
    On,
    /// Disabled by default; enabled iff set to exactly `"1"`.
    Off,
    /// Multi-valued or mode switch; callers inspect the raw value via [`Switch::value_in`] or
    /// [`Switch::value_kill_in`].
    Value,
}

/// One registered runtime environment switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Switch {
    /// Suffix after `VMMATE_` (for example `"PRESENT_INPROC"`).
    pub suffix: &'static str,
    /// Default evaluation mode.
    pub default: Default,
    /// Whether Wine C code (`engine/**`) reads this switch directly.
    pub c_reader: bool,
}

impl Switch {
    /// Canonical `VMMATE_<suffix>` variable name.
    pub fn vmmate_name(&self) -> String {
        format!("VMMATE_{}", self.suffix)
    }

    /// Raw value from `get` for `VMMATE_<suffix>`.
    pub fn value_in(&self, mut get: impl FnMut(&str) -> Option<String>) -> Option<String> {
        get(&self.vmmate_name())
    }

    /// Raw value from the current process environment ([`Self::value_in`]).
    pub fn value(&self) -> Option<String> {
        self.value_in(|k| std::env::var(k).ok())
    }

    /// Raw value from `get` (identical to [`Self::value_in`]).
    pub fn value_kill_in(&self, get: impl FnMut(&str) -> Option<String>) -> Option<String> {
        self.value_in(get)
    }

    /// Raw value from the current process environment ([`Self::value_kill_in`]).
    pub fn value_kill(&self) -> Option<String> {
        self.value_kill_in(|k| std::env::var(k).ok())
    }

    /// Boolean evaluation:
    /// - [`Default::On`]: `false` iff the value is exactly `"0"`.
    /// - [`Default::Off`]: `true` iff the value is exactly `"1"`.
    /// - [`Default::Value`]: triggers a `debug_assert!` in debug builds and treats the switch
    ///   as [`Default::Off`] in release builds (never panics in release).
    pub fn on_in(&self, mut get: impl FnMut(&str) -> Option<String>) -> bool {
        match self.default {
            Default::On => get(&self.vmmate_name()).as_deref() != Some("0"),
            Default::Off => get(&self.vmmate_name()).as_deref() == Some("1"),
            Default::Value => {
                debug_assert!(
                    false,
                    "Switch::on_in called on Default::Value switch {}",
                    self.suffix
                );
                get(&self.vmmate_name()).as_deref() == Some("1")
            }
        }
    }

    /// Boolean evaluation from the current process environment ([`Self::on_in`]).
    pub fn on(&self) -> bool {
        self.on_in(|k| std::env::var(k).ok())
    }

    /// Explicit `"1"` or `"0"` string for controller export to Wine C readers.
    pub fn export_bool_in(&self, get: impl FnMut(&str) -> Option<String>) -> &'static str {
        if self.on_in(get) { "1" } else { "0" }
    }

    /// Explicit `"1"` or `"0"` string from the current process environment.
    pub fn export_bool(&self) -> &'static str {
        self.export_bool_in(|k| std::env::var(k).ok())
    }
}

/// PR1 in-process hosted CAMetalLayer presentation (`docs/designs/present-inproc.md`).
pub const PRESENT_INPROC: Switch = Switch {
    suffix: "PRESENT_INPROC",
    default: Default::On,
    c_reader: false,
};

/// CN1 calm menu-bar crash notices (`docs/designs/crash-notice.md`).
pub const CRASH_NOTICE: Switch = Switch {
    suffix: "CRASH_NOTICE",
    default: Default::On,
    c_reader: false,
};

/// TIER3 umbrella switch (`0` kills STATEMAP/FLAGS2/YWB/UNIT; `1` enables all unless killed).
pub const X86_FUNC: Switch = Switch {
    suffix: "X86_FUNC",
    default: Default::Value,
    c_reader: false,
};

/// TIER3 WP-A per-instruction state records (`0` or non-`"1"` disables unless `X86_FUNC=1`).
pub const X86_STATEMAP: Switch = Switch {
    suffix: "X86_STATEMAP",
    default: Default::Value,
    c_reader: false,
};

/// TIER3 WP-B pending arithmetic flags (`0` or non-`"1"` disables unless `X86_FUNC=1`).
pub const X86_FLAGS2: Switch = Switch {
    suffix: "X86_FLAGS2",
    default: Default::Value,
    c_reader: false,
};

/// TIER3 WP-C deferred YMM upper-half writeback (`0` or non-`"1"` disables unless `X86_FUNC=1`).
pub const X86_YWB: Switch = Switch {
    suffix: "X86_YWB",
    default: Default::Value,
    c_reader: false,
};

/// TIER3 WP-E hot-entry function units (`1`, `1,<cap>`, or `0`).
pub const X86_UNIT: Switch = Switch {
    suffix: "X86_UNIT",
    default: Default::Value,
    c_reader: false,
};

/// Enable per-launch D3D log (`d3d.log`) and shader dump diagnostics.
pub const D3D_DIAG: Switch = Switch {
    suffix: "D3D_DIAG",
    default: Default::Off,
    c_reader: false,
};

/// The list of .NET programs that run with write-or-execute protection off
/// (apps/compat/dotnet-wx.json; `0` turns the list off for every program).
pub const DOTNET_WXOFF: Switch = Switch {
    suffix: "DOTNET_WXOFF",
    default: Default::On,
    c_reader: false,
};

/// G24 live DXGI memory budget and change notification events (`0` kills).
pub const DXGI_BUDGET_LIVE: Switch = Switch {
    suffix: "DXGI_BUDGET_LIVE",
    default: Default::On,
    c_reader: false,
};

/// GR1 Direct3D / DXGI gamma ramp support (`0` kills).
pub const GAMMA: Switch = Switch {
    suffix: "GAMMA",
    default: Default::On,
    c_reader: false,
};

/// D3D GPU timestamp queries via Metal stage-boundary counters (`0` kills).
pub const GPU_TIMESTAMPS: Switch = Switch {
    suffix: "GPU_TIMESTAMPS",
    default: Default::On,
    c_reader: false,
};

/// Diagnostic fence event trace recorder (`1` enables).
pub const FENCE_TRACE: Switch = Switch {
    suffix: "FENCE_TRACE",
    default: Default::Off,
    c_reader: false,
};

/// OPT-X64 FLAGS2 inside x64 hot-entry function units (`x64_config` only; i386 stays off; exact
/// `"0"` disables).
pub const X86_UNIT_FLAGS2: Switch = Switch {
    suffix: "X86_UNIT_FLAGS2",
    default: Default::On,
    c_reader: false,
};

/// OPT-X64 x64 hot-entry unit back-edge heat threshold (`x64_config` only, i386 stays `0`):
/// trimmed `u16`, `0` disables the gate, unset/invalid/`> 4096` falls back to `16` (not clamped).
pub const X86_UNIT_HEAT: Switch = Switch {
    suffix: "X86_UNIT_HEAT",
    default: Default::Value,
    c_reader: false,
};

/// Lower x86 `PAUSE` to `ISB`: explicit `VMMATE_X86_PAUSE_ISB` overrides (`"1"` on, anything
/// else off); when unset, falls back to `VMMATE_SPIN_PARK` (on unless trimmed `"0"`, ASCII
/// case-insensitive `"off"`, or exact `"yield"`; `"spin"` leaves x86 on).
pub const X86_PAUSE_ISB: Switch = Switch {
    suffix: "X86_PAUSE_ISB",
    default: Default::Value,
    c_reader: false,
};

/// Plain counter read for a block's first `RDTSC`, gated by `VMMATE_X86_FENCE_LITE` (exact
/// `"0"` disables).
pub const X86_RDTSC_PLAIN: Switch = Switch {
    suffix: "X86_RDTSC_PLAIN",
    default: Default::On,
    c_reader: false,
};

/// OPT-X64 MMX self-loops keep MMX copies in pool registers across the back edge (with MMXWARM
/// and MMXR; exact `"0"` disables).
pub const X86_MMXLOOP: Switch = Switch {
    suffix: "X86_MMXLOOP",
    default: Default::On,
    c_reader: false,
};

/// OPT-X64 14-register vector pool `v18..v31` (exact `"0"` disables).
pub const X86_VRA: Switch = Switch {
    suffix: "X86_VRA",
    default: Default::On,
    c_reader: false,
};

/// Carrier form written at once for a `RET` (raw default on; exact `"0"` disables). Process log
/// gate needs `NZCV_CARRIER` and `FEAT_FlagM`; actual use also needs active state records and
/// `FLAGS2` (`RET` needs a pending or kept form).
pub const X86_CARRIER_REC: Switch = Switch {
    suffix: "X86_CARRIER_REC",
    default: Default::On,
    c_reader: false,
};

/// Exact `B.cond` retargeting in `Jit::patch_slot` (exact `"0"` disables).
pub const X86_BCOND_EXACT: Switch = Switch {
    suffix: "X86_BCOND_EXACT",
    default: Default::On,
    c_reader: false,
};

/// Hoist `ring_pop` before `state_canon` and inline `carrier_out` in `Op::Ret` (default on;
/// exact `"0"` disables).
pub const X86_RET_HOIST: Switch = Switch {
    suffix: "X86_RET_HOIST",
    default: Default::On,
    c_reader: false,
};

/// Pure-ARM64 `stub_materialize` fast path (exact `"0"` disables).
pub const X86_STUB_MAT: Switch = Switch {
    suffix: "X86_STUB_MAT",
    default: Default::On,
    c_reader: false,
};

/// Backward `BL` to strict `pure_ret_leaf` skips entry poll (exact `"0"` disables).
pub const X86_LEAF_POLL: Switch = Switch {
    suffix: "X86_LEAF_POLL",
    default: Default::On,
    c_reader: false,
};

/// Trim filled-IC miss path and omit dead `bits32` `EC_MAP` check (exact `"0"`
/// disables).
pub const X86_IC_MISS_TRIM: Switch = Switch {
    suffix: "X86_IC_MISS_TRIM",
    default: Default::On,
    c_reader: false,
};

/// Guarded monomorphic-IC leaf inlining at hot `CallInd` sites (exact `"0"`
/// disables).
pub const X86_IC_CALLINL: Switch = Switch {
    suffix: "X86_IC_CALLINL",
    default: Default::On,
    c_reader: false,
};

/// Per-site J4 guard-miss deopt threshold (`u32`, trimmed; unset or non-numeric falls back to
/// `64`, capped at `1 << 30`, `0` disables deopt only).
pub const X86_IC_CALLINL_DEOPT: Switch = Switch {
    suffix: "X86_IC_CALLINL_DEOPT",
    default: Default::Value,
    c_reader: false,
};

/// x64 translation-cache tier-up in `process_jit` (exact `"0"` disables).
pub const X86_TC_TIERUP: Switch = Switch {
    suffix: "X86_TC_TIERUP",
    default: Default::On,
    c_reader: false,
};

/// Deferred x86 NaN checking runs (exact `"0"` disables).
pub const X86_NAN_DEFER: Switch = Switch {
    suffix: "X86_NAN_DEFER",
    default: Default::On,
    c_reader: false,
};

/// Inline ARM64EC transition path on x64 (`wow` overrides false on i386; exact `"0"` disables).
pub const X86_INLINE_EC: Switch = Switch {
    suffix: "X86_INLINE_EC",
    default: Default::On,
    c_reader: false,
};

/// i386 bound native DLL entries (exact `"0"` disables).
pub const X86_NDLL_DIRECT: Switch = Switch {
    suffix: "X86_NDLL_DIRECT",
    default: Default::On,
    c_reader: false,
};

/// i386 bound native DLL continuation path (exact `"0"` disables).
pub const X86_NDLL_DIRECT_CONT: Switch = Switch {
    suffix: "X86_NDLL_DIRECT_CONT",
    default: Default::On,
    c_reader: false,
};

/// x64 heap import fast path (exact `"0"` disables).
pub const X86_X64_HEAP: Switch = Switch {
    suffix: "X86_X64_HEAP",
    default: Default::On,
    c_reader: false,
};

/// D3D off-thread CS worker spin mode (`Spin::Short` by default, exact `"0"` selects `Spin::Old`;
/// forwarded by controller `D3D_DIGIT_SWITCHES`).
pub const D3D_CS_SPIN: Switch = Switch {
    suffix: "D3D_CS_SPIN",
    default: Default::Value,
    c_reader: false,
};

/// D3D off-thread CS short-spin duration in microseconds (`u64`, default `4`, capped at `200`,
/// `0` parks immediately in `Spin::Short`; forwarded by controller `D3D_DIGIT_SWITCHES`).
pub const D3D_CS_SPIN_US: Switch = Switch {
    suffix: "D3D_CS_SPIN_US",
    default: Default::Value,
    c_reader: false,
};

/// D3D off-thread CS single unpark per worker park (exact `"0"` disables; forwarded by
/// controller `D3D_DIGIT_SWITCHES`).
pub const D3D_CS_WAKE1: Switch = Switch {
    suffix: "D3D_CS_WAKE1",
    default: Default::On,
    c_reader: false,
};

/// D3D off-thread CS lock-word sleep and 1 s idle worker park (exact `"0"` disables; forwarded
/// by controller `D3D_DIGIT_SWITCHES`).
pub const D3D_CS_PARK: Switch = Switch {
    suffix: "D3D_CS_PARK",
    default: Default::On,
    c_reader: false,
};

/// NT render-thread QoS (`vmmate-nt` byte parser trims whitespace and disables on `"0"` or ASCII
/// case-insensitive `"off"`, so generic exact-`"0"` `Default::On` would be wrong; distinct from
/// `VMMATE_NT_UNFAIR_LOCK`).
pub const RENDER_QOS: Switch = Switch {
    suffix: "RENDER_QOS",
    default: Default::Value,
    c_reader: false,
};

/// Test-only switch allowing an MCP controller's agent environments to use the internet without
/// asking the person (`=1` enables; controller-only, read once, never forwarded to children).
pub const AGENT_INTERNET_TEST: Switch = Switch {
    suffix: "AGENT_INTERNET_TEST",
    default: Default::Off,
    c_reader: false,
};

/// OpenGL depth-texture feedback barrier on Apple's tile-based GPU (`0` kills).
pub const GL_FEEDBACK: Switch = Switch {
    suffix: "GL_FEEDBACK",
    default: Default::On,
    c_reader: false,
};

/// Hand over when a launched starter exits normally, track background leftovers, and report
/// surviving children from `run` (`0` = the old behaviour everywhere).
pub const STARTER_EXIT: Switch = Switch {
    suffix: "STARTER_EXIT",
    default: Default::On,
    c_reader: false,
};

/// Route every Vulkan launch through the `vmmate-vkdrv` interposer by default (`0` disables;
/// per-program `vk_layer:off` overrides).
pub const VK_LAYER: Switch = Switch {
    suffix: "VK_LAYER",
    default: Default::On,
    c_reader: false,
};

/// Licence keys and the trial in a development build (`=1` enables; off by default). Read it only
/// through `vmmate_key::on`: VMMate's own release always has them, whatever the variable says.
pub const LICENCE: Switch = Switch {
    suffix: "LICENCE",
    default: Default::Off,
    c_reader: false,
};

/// Every switch registered in this crate.
pub const ALL: &[&Switch] = &[
    &PRESENT_INPROC,
    &CRASH_NOTICE,
    &X86_FUNC,
    &X86_STATEMAP,
    &X86_FLAGS2,
    &X86_YWB,
    &X86_UNIT,
    &D3D_DIAG,
    &DOTNET_WXOFF,
    &DXGI_BUDGET_LIVE,
    &GAMMA,
    &GPU_TIMESTAMPS,
    &FENCE_TRACE,
    &X86_UNIT_FLAGS2,
    &X86_UNIT_HEAT,
    &X86_PAUSE_ISB,
    &X86_RDTSC_PLAIN,
    &X86_MMXLOOP,
    &X86_VRA,
    &X86_CARRIER_REC,
    &X86_BCOND_EXACT,
    &X86_RET_HOIST,
    &X86_STUB_MAT,
    &X86_LEAF_POLL,
    &X86_IC_MISS_TRIM,
    &X86_IC_CALLINL,
    &X86_IC_CALLINL_DEOPT,
    &X86_TC_TIERUP,
    &X86_NAN_DEFER,
    &X86_INLINE_EC,
    &X86_NDLL_DIRECT,
    &X86_NDLL_DIRECT_CONT,
    &X86_X64_HEAP,
    &D3D_CS_SPIN,
    &D3D_CS_SPIN_US,
    &D3D_CS_WAKE1,
    &D3D_CS_PARK,
    &RENDER_QOS,
    &AGENT_INTERNET_TEST,
    &GL_FEEDBACK,
    &STARTER_EXIT,
    &VK_LAYER,
    &LICENCE,
];

#[cfg(test)]
mod tests;
