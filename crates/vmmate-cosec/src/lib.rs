//! vmmate-cosec: the client security blanket of a COM proxy (`IClientSecurity` on Wine's proxy
//! manager), asked by combase's glue (engine/patches-lane, `VMMATE_COSEC=1`) instead of Wine's
//! `ProxyCliSec_*` stubs, which return E_NOTIMPL (docs/designs/proxy-client-security.md).
//!
//! Omaha-based updaters (Microsoft Edge Update, Google Update's legacy client) call
//! `CoSetProxyBlanket` on the proxy of their local server and treat every failure except
//! E_NOINTERFACE as fatal, so Edge's MSI ends with 1627 on Wine. On Windows the call records the
//! blanket for that interface proxy and the RPC runtime applies it to the binding. Wine's COM
//! transport is ncalrpc only (combase rpc.c), where the authentication level and impersonation level
//! change nothing Wine's server side checks, so recording the blanket and answering as Windows does
//! is the whole behaviour: no call takes a different path.
//!
//! The blanket is kept per interface proxy (the pointer the caller passes, as Windows keeps it per
//! IPID), keyed by its proxy manager, and dropped when the glue reports the manager destroyed. A
//! private copy (`CopyProxy`) is a new interface proxy that the glue builds with Wine's own proxy
//! machinery; it starts with the default blanket, as Windows documents.
//!
//! [`comreg`]: the same module also serves combase's out-of-process activation (glue patch 0276),
//! which waits for its server's class registration instead of polling RpcSs.

use std::collections::BTreeMap;
use std::sync::Mutex;

pub type Hresult = i32;

pub const S_OK: Hresult = 0;
pub const E_NOTIMPL: Hresult = 0x8000_4001_u32 as i32;
pub const E_NOINTERFACE: Hresult = 0x8000_4002_u32 as i32;
pub const E_OUTOFMEMORY: Hresult = 0x8007_000E_u32 as i32;
pub const E_INVALIDARG: Hresult = 0x8007_0057_u32 as i32;

/// The ABI version the glue checks (`vmmate_cosec_version`).
pub const ABI_VERSION: u32 = 1;

/// Authentication services (rpcdce.h). `RPC_C_AUTHN_DEFAULT` asks COM to negotiate.
pub const RPC_C_AUTHN_NONE: u32 = 0;
pub const RPC_C_AUTHN_GSS_NEGOTIATE: u32 = 9;
pub const RPC_C_AUTHN_WINNT: u32 = 10;
pub const RPC_C_AUTHN_GSS_SCHANNEL: u32 = 14;
pub const RPC_C_AUTHN_GSS_KERBEROS: u32 = 16;
pub const RPC_C_AUTHN_DIGEST: u32 = 21;
pub const RPC_C_AUTHN_DEFAULT: u32 = u32::MAX;

/// Authorization services (rpcdce.h).
pub const RPC_C_AUTHZ_NONE: u32 = 0;
pub const RPC_C_AUTHZ_NAME: u32 = 1;
pub const RPC_C_AUTHZ_DCE: u32 = 2;
pub const RPC_C_AUTHZ_DEFAULT: u32 = u32::MAX;

/// Authentication levels (rpcdce.h): DEFAULT 0, then NONE 1 ..= PKT_PRIVACY 6.
pub const RPC_C_AUTHN_LEVEL_DEFAULT: u32 = 0;
pub const RPC_C_AUTHN_LEVEL_NONE: u32 = 1;
pub const RPC_C_AUTHN_LEVEL_CONNECT: u32 = 2;
pub const RPC_C_AUTHN_LEVEL_PKT_PRIVACY: u32 = 6;

/// Impersonation levels (rpcdce.h): DEFAULT 0, then ANONYMOUS 1 ..= DELEGATE 4.
pub const RPC_C_IMP_LEVEL_DEFAULT: u32 = 0;
pub const RPC_C_IMP_LEVEL_IDENTIFY: u32 = 2;
pub const RPC_C_IMP_LEVEL_IMPERSONATE: u32 = 3;
pub const RPC_C_IMP_LEVEL_DELEGATE: u32 = 4;

/// EOLE_AUTHENTICATION_CAPABILITIES (objidl.idl).
pub const EOAC_NONE: u32 = 0;
pub const EOAC_MUTUAL_AUTH: u32 = 0x1;
pub const EOAC_STATIC_CLOAKING: u32 = 0x20;
pub const EOAC_DYNAMIC_CLOAKING: u32 = 0x40;
pub const EOAC_ANY_AUTHORITY: u32 = 0x80;
pub const EOAC_MAKE_FULLSIC: u32 = 0x100;
pub const EOAC_DEFAULT: u32 = 0x800;
/// The only capabilities SetBlanket accepts (IClientSecurity::SetBlanket, dwCapabilities).
pub const SET_BLANKET_CAPS: u32 = EOAC_MUTUAL_AUTH
    | EOAC_STATIC_CLOAKING
    | EOAC_DYNAMIC_CLOAKING
    | EOAC_ANY_AUTHORITY
    | EOAC_MAKE_FULLSIC
    | EOAC_DEFAULT;

/// `COLE_DEFAULT_PRINCIPAL` and `COLE_DEFAULT_AUTHINFO` are `(void *)-1`.
pub const COLE_DEFAULT: usize = usize::MAX;

/// MSHCTX_DIFFERENTMACHINE: the only destination context whose transport is not ncalrpc.
pub const MSHCTX_DIFFERENTMACHINE: u32 = 2;

/// Longest server principal name taken, in UTF-16 units without the terminator (the
/// UNICODE_STRING limit). The caller's string is unbounded on Windows; a longer one is refused.
pub const MAX_PRINCIPAL: usize = 32767;

/// What the glue found `pProxy` to be, from the proxy manager's interface list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Not one of this object's interface proxies: a local interface (IMarshal, IClientSecurity) or
    /// a foreign pointer.
    NotProxy,
    /// The object's IUnknown (the proxy manager's controlling unknown).
    Unknown,
    /// An interface proxy of the object.
    Interface,
}

impl Kind {
    #[must_use]
    pub fn from_abi(kind: u32) -> Kind {
        match kind {
            1 => Kind::Unknown,
            2 => Kind::Interface,
            _ => Kind::NotProxy,
        }
    }
}

/// One proxy's security blanket, in the resolved form QueryBlanket returns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blanket {
    pub authn_svc: u32,
    pub authz_svc: u32,
    pub principal: Option<Vec<u16>>,
    pub authn_level: u32,
    pub imp_level: u32,
    /// The caller's RPC_AUTH_IDENTITY_HANDLE, returned as given (Windows returns the pointer, not a copy).
    pub auth_info: usize,
    pub capabilities: u32,
}

impl Blanket {
    /// A proxy's blanket before any SetBlanket: the process default with no CoInitializeSecurity
    /// (Wine's is a stub), i.e. the machine defaults (LegacyAuthenticationLevel CONNECT,
    /// LegacyImpersonationLevel IDENTIFY), negotiated to NTLM for a local server, no principal.
    #[must_use]
    pub const fn process_default() -> Blanket {
        Blanket {
            authn_svc: RPC_C_AUTHN_WINNT,
            authz_svc: RPC_C_AUTHZ_NONE,
            principal: None,
            authn_level: RPC_C_AUTHN_LEVEL_CONNECT,
            imp_level: RPC_C_IMP_LEVEL_IDENTIFY,
            auth_info: 0,
            capabilities: EOAC_NONE,
        }
    }
}

/// SetBlanket's server principal argument.
#[derive(Clone, Copy, Debug)]
pub enum Principal<'a> {
    /// COLE_DEFAULT_PRINCIPAL: COM picks one; a local server has none.
    Default,
    /// NULL: the previous principal is kept (SetBlanket documentation).
    Keep,
    Name(&'a [u16]),
}

/// SetBlanket's arguments, the principal already read.
#[derive(Clone, Copy, Debug)]
pub struct SetArgs<'a> {
    pub authn_svc: u32,
    pub authz_svc: u32,
    pub principal: Principal<'a>,
    pub authn_level: u32,
    pub imp_level: u32,
    pub auth_info: usize,
    pub capabilities: u32,
}

fn known_authn(svc: u32) -> bool {
    matches!(
        svc,
        RPC_C_AUTHN_NONE
            | RPC_C_AUTHN_GSS_NEGOTIATE
            | RPC_C_AUTHN_WINNT
            | RPC_C_AUTHN_GSS_SCHANNEL
            | RPC_C_AUTHN_GSS_KERBEROS
            | RPC_C_AUTHN_DIGEST
            | RPC_C_AUTHN_DEFAULT
    )
}

/// The blanket after SetBlanket(`a`) on a proxy whose blanket is `cur`, or the HRESULT Windows
/// refuses the arguments with.
///
/// # Errors
/// E_INVALIDARG for an unknown authentication or authorization service (Wine's conformance test:
/// 0xdeadbeef), a level outside the constants, capabilities outside SET_BLANKET_CAPS, both
/// cloaking flags, an identity together with cloaking, or level NONE with an authentication
/// service other than NONE (all documented).
pub fn apply(cur: &Blanket, a: &SetArgs) -> Result<Blanket, Hresult> {
    let authz_ok = matches!(
        a.authz_svc,
        RPC_C_AUTHZ_NONE | RPC_C_AUTHZ_NAME | RPC_C_AUTHZ_DCE | RPC_C_AUTHZ_DEFAULT
    );
    let both_cloaks = EOAC_STATIC_CLOAKING | EOAC_DYNAMIC_CLOAKING;
    let identity = a.auth_info != 0 && a.auth_info != COLE_DEFAULT;
    if !known_authn(a.authn_svc)
        || !authz_ok
        || a.authn_level > RPC_C_AUTHN_LEVEL_PKT_PRIVACY
        || a.imp_level > RPC_C_IMP_LEVEL_DELEGATE
        || a.capabilities & !SET_BLANKET_CAPS != 0
        || a.capabilities & both_cloaks == both_cloaks
        || (identity && a.capabilities & both_cloaks != 0)
        || (a.authn_level == RPC_C_AUTHN_LEVEL_NONE
            && !matches!(a.authn_svc, RPC_C_AUTHN_NONE | RPC_C_AUTHN_DEFAULT))
    {
        return Err(E_INVALIDARG);
    }
    let def = Blanket::process_default();
    let authn_svc = match (a.authn_svc, a.authn_level) {
        (RPC_C_AUTHN_DEFAULT, RPC_C_AUTHN_LEVEL_NONE) => RPC_C_AUTHN_NONE,
        (RPC_C_AUTHN_DEFAULT, _) => def.authn_svc,
        (s, _) => s,
    };
    let authn_level = match (authn_svc, a.authn_level) {
        (RPC_C_AUTHN_NONE, _) => RPC_C_AUTHN_LEVEL_NONE,
        (_, RPC_C_AUTHN_LEVEL_DEFAULT) => def.authn_level,
        (_, l) => l,
    };
    Ok(Blanket {
        authn_svc,
        authz_svc: match a.authz_svc {
            RPC_C_AUTHZ_DEFAULT => def.authz_svc,
            s => s,
        },
        principal: match a.principal {
            Principal::Default => def.principal,
            Principal::Keep => cur.principal.clone(),
            Principal::Name(n) => Some(n.to_vec()),
        },
        authn_level,
        imp_level: match a.imp_level {
            RPC_C_IMP_LEVEL_DEFAULT => def.imp_level,
            l => l,
        },
        auth_info: if identity { a.auth_info } else { 0 },
        capabilities: if a.capabilities & EOAC_DEFAULT != 0 {
            def.capabilities | (a.capabilities & !EOAC_DEFAULT)
        } else {
            a.capabilities
        },
    })
}

/// SetBlanket's and QueryBlanket's checks of the proxy itself.
///
/// # Errors
/// E_INVALIDARG for NULL; E_NOINTERFACE for a local interface (Wine's conformance test of Windows:
/// IMarshal on the proxy); E_NOTIMPL for a proxy to another machine, which Wine cannot reach.
pub fn check_target(proxy_null: bool, kind: Kind, dest_ctx: u32) -> Result<(), Hresult> {
    if proxy_null {
        return Err(E_INVALIDARG);
    }
    if kind == Kind::NotProxy {
        return Err(E_NOINTERFACE);
    }
    if dest_ctx == MSHCTX_DIFFERENTMACHINE {
        return Err(E_NOTIMPL);
    }
    Ok(())
}

/// CopyProxy's checks: as check_target, and IUnknown cannot be copied (CopyProxy documentation:
/// local interfaces such as IUnknown cannot be copied).
///
/// # Errors
/// As check_target; E_INVALIDARG also for a NULL out pointer and for IUnknown.
pub fn check_copy(
    proxy_null: bool,
    out_null: bool,
    kind: Kind,
    dest_ctx: u32,
) -> Result<(), Hresult> {
    if out_null {
        return Err(E_INVALIDARG);
    }
    check_target(proxy_null, kind, dest_ctx)?;
    if kind == Kind::Unknown {
        return Err(E_INVALIDARG);
    }
    Ok(())
}

/// The blankets of every live interface proxy that had one set, by (proxy manager, interface proxy).
pub struct Registry {
    map: Mutex<BTreeMap<(usize, usize), Blanket>>,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    #[must_use]
    pub const fn new() -> Registry {
        Registry {
            map: Mutex::new(BTreeMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(usize, usize), Blanket>> {
        self.map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[must_use]
    pub fn get(&self, manager: usize, proxy: usize) -> Blanket {
        self.lock()
            .get(&(manager, proxy))
            .cloned()
            .unwrap_or_else(Blanket::process_default)
    }

    /// Apply SetBlanket's arguments to the proxy's blanket, atomically.
    ///
    /// # Errors
    /// As `apply`; the stored blanket is unchanged then.
    pub fn set(&self, manager: usize, proxy: usize, a: &SetArgs) -> Result<(), Hresult> {
        let mut map = self.lock();
        let next = apply(
            map.get(&(manager, proxy))
                .unwrap_or(&Blanket::process_default()),
            a,
        )?;
        map.insert((manager, proxy), next);
        Ok(())
    }

    /// A new interface proxy (a copy) starts with the default blanket.
    pub fn reset(&self, manager: usize, proxy: usize) {
        self.lock().remove(&(manager, proxy));
    }

    /// The proxy manager is being destroyed: its interface proxies go with it.
    pub fn forget(&self, manager: usize) {
        let mut map = self.lock();
        let keys: Vec<_> = map
            .range((manager, 0)..=(manager, usize::MAX))
            .map(|(k, _)| *k)
            .collect();
        for k in keys {
            map.remove(&k);
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The process's blankets (the DLL's exports use it).
pub static REGISTRY: Registry = Registry::new();

pub mod comreg;

#[cfg(windows)]
pub mod win;

#[cfg(test)]
mod tests;
