//! vmmate's composition: the Windows.UI.Composition object model that WinRT-era desktop apps
//! create through `Windows.UI.Composition.Core.CompositorController` (for example Paint.NET 5's
//! Direct2D controls) and `ICompositorDesktopInterop`. Wine's
//! dcomp.dll is a stub (no classes, DCompositionCreateDevice* E_NOTIMPL), so Paint.NET 5 exited
//! with CLASS_E_CLASSNOTAVAILABLE right after opening an image (docs/designs/composition.md).
//!
//! Served here: the activation factories of `Windows.UI.Composition.Core.CompositorController`
//! and `Windows.UI.Composition.Compositor`; Compositor (sprite and container visuals, colour and
//! surface brushes), Visual/ContainerVisual/SpriteVisual, CompositionColorBrush,
//! CompositionSurfaceBrush, the swap-chain surface of ICompositorInterop, DesktopWindowTarget of
//! ICompositorDesktopInterop, IClosable everywhere. A commit computes, per target, where each
//! visible swap chain shows ([`logic`]) and hands that to the swap chain (Wine's dxgi, lane patch
//! 0005: IVmmCompositionSwapChain), which then presents straight into the target window: no
//! compositor copy (phase 1, "direct flip"). Every other export forwards to Wine's dcomp,
//! installed beside this DLL as dcomp_wine.dll (build.rs), and DllGetActivationFactory hands
//! other class ids to it.

pub mod exports;
pub mod logic;

#[cfg(windows)]
mod com;
#[cfg(windows)]
mod device;
#[cfg(windows)]
mod sys;

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    #[cfg(not(windows))]
    /// Wine's dcomp.spec of the pinned tree: `$VMMATE_WINE_SRC/dlls/dcomp/dcomp.spec`, else the pristine
    /// CrossOver tree that scripts/engine-patch-check.sh and linux-pregate.sh unpack.
    fn wine_spec() -> (std::path::PathBuf, String) {
        let path = std::env::var_os("VMMATE_WINE_SRC")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                    .join(".vmmate/cache/cx-sources-26.3.0-pristine/wine")
            })
            .join("dlls/dcomp/dcomp.spec");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!(
                "{}: {e} (the pinned Wine tree: scripts/engine-patch-check.sh unpacks it; or set VMMATE_WINE_SRC)",
                path.display()
            )
        });
        (path, text)
    }

    /// (named exports, ordinal-only exports) of a .spec file.
    fn spec_exports(spec: &str) -> (BTreeSet<String>, BTreeSet<u16>) {
        let (mut named, mut ordinals) = (BTreeSet::new(), BTreeSet::new());
        for line in spec.lines().map(str::trim) {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut words = line.split_whitespace();
            let ordinal = words.next().unwrap_or_default();
            let _kind = words.next();
            let name = words.find(|w| !w.starts_with('-')).unwrap_or("@");
            let name = name.split('(').next().unwrap_or(name);
            if name == "@" {
                ordinals.insert(
                    ordinal
                        .parse()
                        .expect("an ordinal-only export names its ordinal"),
                );
            } else {
                named.insert(name.to_string());
            }
        }
        (named, ordinals)
    }

    #[test]
    fn spec_parser() {
        let (named, ordinals) = spec_exports(
            "1017 stub @\n\n@ stdcall -private DllCanUnloadNow()\n@ stub DwmFlush\n# x\n",
        );
        assert_eq!(ordinals, BTreeSet::from([1017]));
        assert_eq!(
            named,
            BTreeSet::from(["DllCanUnloadNow".into(), "DwmFlush".into()])
        );
    }

    // the host's pinned tree: not reachable from the Windows build's run under Wine
    #[cfg(not(windows))]
    #[test]
    fn exports_match_wine_spec() {
        // scripts/check-public.sh sets this on a computer without the pinned Wine source
        if std::env::var_os("VMMATE_CHECK_NO_WINE_SOURCE").is_some_and(|v| v == "1") {
            eprintln!("SKIP: no Wine source here (engine/fetch-source.sh fetches it)");
            return;
        }
        let (path, spec) = wine_spec();
        let (named, ordinals) = spec_exports(&spec);
        let ours: Vec<&str> = super::exports::IMPLEMENTED
            .iter()
            .chain(super::exports::FORWARDED)
            .copied()
            .collect();
        let ours_set: BTreeSet<String> = ours.iter().map(|s| s.to_string()).collect();
        assert_eq!(ours_set.len(), ours.len(), "an export listed twice");
        assert_eq!(ours_set, named, "named exports vs {}", path.display());
        let ord: BTreeSet<u16> = super::exports::FORWARDED_ORDINALS.iter().copied().collect();
        assert_eq!(ord.len(), super::exports::FORWARDED_ORDINALS.len());
        assert_eq!(ord, ordinals, "ordinal-only exports vs {}", path.display());
    }
}
