//! vmmate's appxdeploymentclient.dll: the `Windows.Management.Deployment.PackageManager` runtime
//! class.
//!
//! Why: a runtime class answers QueryInterface for every interface its contract version lists,
//! and cppwinrt (and C#/WRL projections) rely on that: `consume_IPackageManagerN` calls
//! `QueryInterface(IID_IPackageManagerN)` without checking the result and then calls through the
//! pointer. Wine's PackageManager answers only IPackageManager and IPackageManager2, so callers
//! such as Office's installer (`ProvisionPackageForAllUsersAsync` through IPackageManager6)
//! read through NULL and faulted.
//!
//! What: on the 64-bit faces (aarch64, ARM64EC) DllGetActivationFactory serves PackageManager
//! with one object that answers IUnknown, IInspectable, IAgileObject and IPackageManager, 2, 3,
//! 5, 6, 8, 9 and 10 (the IIDs in [`IIDS`]; 4, 7, 11 and 12 are not yet listed). Every interface
//! method is an honest E_NOTIMPL: there is no AppX deployment service, nothing is found,
//! installed, staged or provisioned. Callers see a failed call (cppwinrt throws hresult_error,
//! which callers catch), never a NULL interface.
//!
//! The generic method stubs take only `this`: x64, arm64 and ARM64EC calls are caller-cleaned, so
//! one stub serves any arity; the vtable has [`METHOD_SLOTS`] method slots (more than any
//! IPackageManagerN declares) so no call reads past it. Methods whose signature is known
//! ([`OUT_ARG`]: IPackageManager and IPackageManager2 from the Windows metadata, and
//! IPackageManager6::ProvisionPackageForAllUsersAsync) also write NULL to
//! their `[out, retval]` pointer, so a caller that reads it after the failure sees no stale value.
//! The object is agile through IAgileObject only: it has no IMarshal and no free-threaded
//! marshaler (COM's standard marshaling of an agile in-process object is not needed by callers,
//! which use it on the creating apartment or through the agile reference). The i386 face declines (Wine's object):
//! stdcall stubs would need each method's exact argument size. Other classes and every other
//! export go to Wine's DLL, installed beside this one as appxdeploymentclient_wine.dll.

#![cfg_attr(
    not(windows),
    allow(unused, reason = "the exports exist on Windows targets only")
)]

/// A GUID in its Windows memory layout.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

impl Guid {
    pub const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
        Guid { d1, d2, d3, d4 }
    }
}

pub const IID_IUNKNOWN: Guid = Guid::new(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
pub const IID_IINSPECTABLE: Guid = Guid::new(
    0xaf86e2e0,
    0xb12d,
    0x4c6a,
    [0x9c, 0x5a, 0xd7, 0xaa, 0x65, 0x10, 0x1e, 0x90],
);
pub const IID_IAGILEOBJECT: Guid = Guid::new(
    0x94ea2b94,
    0xe9cc,
    0x49e0,
    [0xc0, 0xff, 0xee, 0x64, 0xca, 0x8f, 0x5b, 0x90],
);
pub const IID_IACTIVATIONFACTORY: Guid = Guid::new(0x35, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

/// The PackageManager interfaces served, in order (index = the interface's slot in the object).
pub const IIDS: [(&str, Guid); 8] = [
    (
        "IPackageManager",
        Guid::new(
            0x9a7d4b65,
            0x5e8f,
            0x4fc7,
            [0xa2, 0xe5, 0x7f, 0x69, 0x25, 0xcb, 0x8b, 0x53],
        ),
    ),
    (
        "IPackageManager2",
        Guid::new(
            0xf7aad08d,
            0x0840,
            0x46f2,
            [0xb5, 0xd8, 0xca, 0xd4, 0x76, 0x93, 0xa0, 0x95],
        ),
    ),
    (
        "IPackageManager3",
        Guid::new(
            0xdaad9948,
            0x36f1,
            0x41a7,
            [0x91, 0x88, 0xbc, 0x26, 0x3e, 0x0d, 0xcb, 0x72],
        ),
    ),
    (
        "IPackageManager5",
        Guid::new(
            0x711f3117,
            0x1afd,
            0x4313,
            [0x97, 0x8c, 0x9b, 0xb6, 0xe1, 0xb8, 0x64, 0xa7],
        ),
    ),
    (
        "IPackageManager6",
        Guid::new(
            0x0847e909,
            0x53cd,
            0x4e4f,
            [0x83, 0x2e, 0x57, 0xd1, 0x80, 0xf6, 0xe4, 0x47],
        ),
    ),
    (
        "IPackageManager8",
        Guid::new(
            0xb8575330,
            0x1298,
            0x4ee2,
            [0x80, 0xee, 0x7f, 0x65, 0x9c, 0x5d, 0x27, 0x82],
        ),
    ),
    (
        "IPackageManager9",
        Guid::new(
            0x1aa79035,
            0xcc71,
            0x4b2e,
            [0x80, 0xa6, 0xc7, 0x04, 0x1d, 0x85, 0x79, 0xa7],
        ),
    ),
    (
        "IPackageManager10",
        Guid::new(
            0xa7d7d07e,
            0x2e66,
            0x4093,
            [0xae, 0xd5, 0xe0, 0x93, 0xed, 0x87, 0xb3, 0xbb],
        ),
    ),
];

pub const CLASS_NAME: &str = "Windows.Management.Deployment.PackageManager";

/// Method slots after IInspectable's six (IPackageManager declares 16, IPackageManager2 10, the
/// later ones fewer; 64 leaves room for any interface added later).
pub const METHOD_SLOTS: usize = 64;

/// Per interface (index into [`IIDS`]), per method (index after IInspectable's six): the
/// 1-based position after `this` of the `[out, retval]` pointer, 0 when the method has none or
/// its signature is not verified (then the generic stub runs and writes nothing).
/// IPackageManager / IPackageManager2: Windows.Management.Deployment metadata (the IDL argument
/// order); IPackageManager6 method 0 is ProvisionPackageForAllUsersAsync(HSTRING, op**).
pub const OUT_ARG: [&[u8]; IIDS.len()] = [
    // AddPackageAsync, UpdatePackageAsync, RemovePackageAsync, StagePackageAsync,
    // RegisterPackageAsync, FindPackages, FindPackagesByUserSecurityId,
    // FindPackagesByNamePublisher, FindPackagesByUserSecurityIdNamePublisher, FindUsers,
    // SetPackageState (no out), FindPackageByPackageFullName, CleanupPackageForUserAsync,
    // FindPackagesByPackageFamilyName, FindPackagesByUserSecurityIdPackageFamilyName,
    // FindPackageByUserSecurityIdPackageFullName
    &[4, 4, 2, 3, 4, 1, 2, 3, 4, 2, 0, 2, 3, 2, 3, 3],
    // RemovePackageWithOptionsAsync, StagePackageWithOptionsAsync, RegisterPackageByFullNameAsync,
    // FindPackagesWithPackageTypes, ...ByUserSecurityIdWithPackageTypes,
    // ...ByNamePublisherWithPackageTypes, ...ByUserSecurityIdNamePublisherWithPackageTypes,
    // ...ByPackageFamilyNameWithPackageTypes, ...ByUserSecurityIdPackageFamilyNameWithPackageTypes,
    // StageUserDataAsync
    &[3, 4, 4, 2, 3, 4, 5, 3, 4, 2],
    &[],
    &[],
    &[2],
    &[],
    &[],
    &[],
];

/// The `[out, retval]` position of method `n` of interface `i` (0: none or not verified).
pub const fn out_arg(i: usize, n: usize) -> u8 {
    if i < OUT_ARG.len() && n < OUT_ARG[i].len() {
        OUT_ARG[i][n]
    } else {
        0
    }
}

/// IPackageManager's method index (after IInspectable) of FindPackagesByNamePublisher.
pub const PM1_FIND_BY_NAME_PUBLISHER: usize = 7;

/// FindPackagesByNamePublisher's result: E_POINTER without an out pointer, E_INVALIDARG without
/// a name or a publisher (Windows' documented checks), else E_NOTIMPL (no repository).
pub fn find_by_name_publisher_hr(name: bool, publisher: bool, out: bool) -> i32 {
    if !out {
        0x8000_4003_u32 as i32
    } else if !name || !publisher {
        0x8007_0057_u32 as i32
    } else {
        0x8000_4001_u32 as i32
    }
}

/// What QueryInterface on the PackageManager object answers for `iid`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Qi {
    /// IUnknown, IInspectable, IAgileObject: the primary interface (COM identity).
    Primary,
    /// IIDS[i] (the interface pointer at the object's `ifaces[i]`).
    Iface(usize),
    No,
}

pub fn qi(iid: &Guid) -> Qi {
    if *iid == IID_IUNKNOWN || *iid == IID_IINSPECTABLE || *iid == IID_IAGILEOBJECT {
        return Qi::Primary;
    }
    match IIDS.iter().position(|(_, g)| g == iid) {
        Some(i) => Qi::Iface(i),
        None => Qi::No,
    }
}

/// Whether DllGetActivationFactory serves `class` itself (else Wine's DLL does).
pub fn serves(class: &[u16]) -> bool {
    cfg!(not(target_arch = "x86")) && class.iter().copied().eq(CLASS_NAME.encode_utf16())
}

#[cfg(test)]
mod tests;

#[cfg(windows)]
mod com;

#[cfg(windows)]
vmmate_modrt::exports! {
    module APPX = "appxdeploymentclient";
    fn DllGetActivationFactory(class: *mut core::ffi::c_void, out: *mut *mut core::ffi::c_void) -> i32
        => com::get_activation_factory;
    fn DllCanUnloadNow() -> i32 => com::can_unload_now;
}
