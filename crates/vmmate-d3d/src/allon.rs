//! Switches on by default since the all-on build: each is on unless its
//! variable is exactly `0`, its kill switch. docs/release/all-on-switches.md lists every switch the
//! build turned on, with its evidence, and is the bisect map for the test pass.

/// On unless `v` is exactly `0` (unset, `1` and every other value are on).
pub(crate) fn on_value(v: Option<&str>) -> bool {
    v != Some("0")
}

/// [`on_value`] of `name` in the process environment.
pub(crate) fn on(name: &str) -> bool {
    on_value(std::env::var(name).ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::on_value;

    /// Each switch the all-on build turned on here, and the source that reads it.
    const READS: &[(&str, &str)] = &[
        ("VMMATE_D3D_DYNPOOL", include_str!("dynpool.rs")),
        ("VMMATE_D3D9_LOCK_NOWAIT", include_str!("d3d9/mod.rs")),
        ("VMMATE_GPU_KICK_ASYNC", include_str!("com.rs")),
        ("VMMATE_RING_SPACE_WAIT", include_str!("com.rs")),
        (
            "VMMATE_D3D12_GPU_INDIRECT",
            include_str!("com/d3d12/list.rs"),
        ),
        ("VMMATE_D3D12_NYI2", include_str!("com/d3d12/ue1.rs")),
        ("VMMATE_D3D12_MESH", include_str!("com/d3d12/objects.rs")),
        ("VMMATE_D3D12_SO", include_str!("so12.rs")),
        ("VMMATE_D3D9_CAPS", include_str!("d3d9/core.rs")),
        ("VMMATE_D3D9_COMPAT", include_str!("d3d9/core.rs")),
        ("VMMATE_D3D9_DRAW_MEMO", include_str!("d3d9/core.rs")),
        ("VMMATE_D3D9_DRAW_REPLAY", include_str!("d3d9/core.rs")),
        ("VMMATE_D3D9_FPU_SETUP", include_str!("d3d9/mod.rs")),
        ("VMMATE_D3D_SHARED_FENCE", include_str!("com/shared.rs")),
        ("VMMATE_D3D_NT_KEEPALIVE", include_str!("com/shared.rs")),
        (
            "VMMATE_D3D12_COALESCE_SUBMIT",
            include_str!("com/d3d12/queue.rs"),
        ),
        ("VMMATE_D3D11ON12", include_str!("com/d3d12/on12.rs")),
        ("VMMATE_D3D12_TILED", include_str!("com/d3d12/tiled.rs")),
        ("VMMATE_D3D_TALLY_BATCH", include_str!("com/refs.rs")),
        ("VMMATE_D3D11_LIST_REFS", include_str!("com/refs.rs")),
        ("VMMATE_I686_GLUE", include_str!("com/fastcast.rs")),
        ("VMMATE_D3D12_RASTER", include_str!("com/hostcaps.rs")),
        ("VMMATE_GPU_OCCLUSION", include_str!("recorder.rs")),
        ("VMMATE_D3D_UNLOCKED_WAIT", include_str!("unlocked_wait.rs")),
        ("VMMATE_D3D11_READBACK2", include_str!("readback2.rs")),
        ("VMMATE_D3D11_REQUIRE_EXECUTOR", include_str!("com.rs")),
    ];

    #[test]
    fn on_unless_exactly_zero() {
        assert!(on_value(None));
        assert!(on_value(Some("1")));
        assert!(on_value(Some("")));
        assert!(on_value(Some("2")));
        assert!(!on_value(Some("0")));
        assert!(on_value(Some(" 0")), "only an exact 0 is the kill switch");
    }

    #[test]
    fn every_switch_reads_through_on_value() {
        for (name, src) in READS {
            let quoted = format!("\"{name}\"");
            let lines: Vec<&str> = src.lines().collect();
            let read = lines.iter().enumerate().any(|(i, l)| {
                l.contains(&quoted)
                    && !l.trim_start().starts_with("//")
                    && lines[i.saturating_sub(3)..(i + 2).min(lines.len())]
                        .iter()
                        .any(|p| p.contains("allon::on") || p.contains("switch_on("))
            });
            assert!(
                read,
                "{name} is read through crate::allon (default on, 0 off)"
            );
        }
    }
}
