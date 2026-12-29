// Exports of vmmate's dcomp.dll (included by build.rs and by lib.rs as `exports`): every export of Wine's
// dcomp.spec is either implemented here or forwarded to dcomp_wine.dll (Wine's dcomp, installed beside it), by
// name or, for Wine's ordinal-only stubs, by ordinal. The test `exports_match_wine_spec` compares this with the
// spec of the pinned Wine tree, so an export Wine adds cannot be missed.

/// Exports implemented in this DLL.
pub const IMPLEMENTED: &[&str] = &[
    "DCompositionCreateDevice",
    "DllCanUnloadNow",
    "DllGetActivationFactory",
];

/// Named exports forwarded to dcomp_wine.dll (`name=dcomp_wine.name`).
pub const FORWARDED: &[&str] = &[
    "CompileEffectDescription",
    "CreateEffectDescription",
    "DCompositionAttachMouseDragToHwnd",
    "DCompositionAttachMouseWheelToHwnd",
    "DCompositionCreateDevice2",
    "DCompositionCreateDevice3",
    "DCompositionCreateSurfaceHandle",
    "DeserializeEffectDescription",
    "DllGetClassObject",
    "DwmEnableMMCSS",
    "DwmFlush",
    "DwmpEnableDDASupport",
    "SerializeEffectDescription",
];

/// Ordinal-only exports forwarded by ordinal (`@N NONAME`, to `dcomp_wine.#N`).
pub const FORWARDED_ORDINALS: &[u16] =
    &[1017, 1019, 1028, 1031, 1033, 1038, 1039, 1040, 1041, 1042];
